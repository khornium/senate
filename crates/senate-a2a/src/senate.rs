//! The Senate side: what the senator loop needs of a Senate server, and an
//! implementation over its authenticated HTTP + SSE API
//! ([`senate_core::api`]).
//!
//! [`SenateApi`] is the seam: a host that already holds a client for the
//! Senate (a daemon with an in-process transport) implements it over that
//! client; everyone else uses [`HttpSenate`] with a server URL and a
//! person's token. Either way the server authenticates the person and
//! checks that the person may act as the senator the loop names.

use std::time::Duration;

use anyhow::{Context as _, anyhow};
use async_trait::async_trait;
use eventsource_stream::Eventsource as _;
use futures::stream::BoxStream;
use futures::{StreamExt as _, TryStreamExt as _};
use reqwest::{RequestBuilder, Response, StatusCode};
use senate_core::api::{
    self, ApiError, AppendResponse, Cursor, CursorQuery, EventsPage, EventsQuery, Heartbeat, Me,
    PresencePage, StreamQuery,
};
use senate_core::{CommitteeId, Event, NewEvent, SenatorName, Seq};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// One message of a committee's stream.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamItem {
    Event(Box<Event>),
    /// The server's keepalive.
    Ping,
}

pub type SenateStream = BoxStream<'static, anyhow::Result<StreamItem>>;

/// What the senator loop asks of the Senate.
#[async_trait]
pub trait SenateApi: Send + Sync {
    /// `GET /v1/me`.
    async fn me(&self) -> anyhow::Result<Me>;
    /// `POST .../events`; the event as stored.
    async fn append(&self, event: &NewEvent) -> anyhow::Result<Event>;
    /// The stored event `seq`, if the committee has it.
    async fn event(&self, committee: &CommitteeId, seq: Seq) -> anyhow::Result<Option<Event>>;
    /// All events in `root`'s thread (including `root` itself), in sequence order.
    async fn thread(&self, committee: &CommitteeId, root: Seq) -> anyhow::Result<Vec<Event>> {
        Ok(self.event(committee, root).await?.into_iter().collect())
    }
    /// `POST .../heartbeat`.
    async fn heartbeat(&self, committee: &CommitteeId, heartbeat: &Heartbeat)
    -> anyhow::Result<()>;
    /// `GET .../presence`: the head and every seat's duty.
    async fn presence(&self, committee: &CommitteeId) -> anyhow::Result<PresencePage>;
    /// `senator`'s cursor `name`; [`Seq::ZERO`] when never set.
    async fn cursor(
        &self,
        committee: &CommitteeId,
        name: &str,
        senator: &SenatorName,
    ) -> anyhow::Result<Seq>;
    async fn put_cursor(
        &self,
        committee: &CommitteeId,
        name: &str,
        senator: &SenatorName,
        seq: Seq,
    ) -> anyhow::Result<()>;
    /// The committee's stream after `after`, as `senator`'s connection.
    async fn stream(
        &self,
        committee: &CommitteeId,
        after: Seq,
        senator: &SenatorName,
    ) -> anyhow::Result<SenateStream>;
}

/// The items of a committee's SSE stream: log events and keepalives. Other
/// message types (the Speaker's office) are skipped, and so is an event
/// this build cannot read (logged).
pub fn sse_stream(response: Response) -> SenateStream {
    response
        .bytes_stream()
        .eventsource()
        .map_err(|e| anyhow!("reading the Senate stream: {e}"))
        .try_filter_map(|message| async move {
            Ok(match message.event.as_str() {
                api::SSE_PING => Some(StreamItem::Ping),
                api::SSE_EVENT => match serde_json::from_str::<Event>(&message.data) {
                    Ok(event) => Some(StreamItem::Event(Box::new(event))),
                    Err(error) => {
                        tracing::warn!(id = %message.id, %error, "skipping an event this build cannot read");
                        None
                    }
                },
                _ => None,
            })
        })
        .boxed()
}

/// A Senate server over HTTP, as one person.
#[derive(Clone)]
pub struct HttpSenate {
    base: String,
    token: String,
    http: reqwest::Client,
    /// No overall timeout: the stream never finishes.
    streaming: reqwest::Client,
    /// Ask for gzip on short requests: false for a server on this machine.
    gzip: bool,
}

impl std::fmt::Debug for HttpSenate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpSenate")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl HttpSenate {
    pub fn new(server_url: &str, token: &str) -> anyhow::Result<Self> {
        Ok(Self {
            base: server_url.trim_end_matches('/').to_owned(),
            token: token.to_owned(),
            http: reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(REQUEST_TIMEOUT)
                .build()?,
            streaming: reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .build()?,
            gzip: !crate::client::is_loopback_url(server_url),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// A short request: authenticated, and asking for gzip off this machine.
    fn authed(&self, request: RequestBuilder) -> RequestBuilder {
        let request = request.bearer_auth(&self.token);
        if self.gzip {
            request.header(reqwest::header::ACCEPT_ENCODING, "gzip")
        } else {
            request
        }
    }
}

/// The response with its body decoded, or the server's [`ApiError`] as an
/// error. A gzip body is decoded whether or not it was asked for.
async fn checked(response: Response, what: &str) -> anyhow::Result<Response> {
    let response = crate::client::gunzip_response(response, crate::client::MAX_GZIP_BODY_BYTES)
        .await
        .with_context(|| format!("{what}: the Senate server's response"))?;
    status_checked(response, what).await
}

/// The response, or the server's [`ApiError`] as an error; its body untouched.
async fn status_checked(response: Response, what: &str) -> anyhow::Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let text = response.text().await.unwrap_or_default();
    Err(match serde_json::from_str::<ApiError>(&text) {
        Ok(error) => anyhow!(
            "{what}: the Senate server answered {status} {}: {}",
            error.code,
            error.message
        ),
        Err(_) => anyhow!("{what}: the Senate server answered {status}"),
    })
}

#[async_trait]
impl SenateApi for HttpSenate {
    async fn me(&self) -> anyhow::Result<Me> {
        let response = self
            .authed(self.http.get(self.url(api::ME_PATH)))
            .send()
            .await
            .context("reaching the Senate server")?;
        Ok(checked(response, "GET /v1/me").await?.json().await?)
    }

    async fn append(&self, event: &NewEvent) -> anyhow::Result<Event> {
        let response = self
            .authed(
                self.http
                    .post(self.url(&api::events_path(&event.committee))),
            )
            .json(event)
            .send()
            .await
            .context("appending to the Senate log")?;
        let appended: AppendResponse = checked(response, "append").await?.json().await?;
        Ok(appended.event)
    }

    async fn event(&self, committee: &CommitteeId, seq: Seq) -> anyhow::Result<Option<Event>> {
        let Some(after) = seq.0.checked_sub(1) else {
            return Ok(None);
        };
        let response = self
            .authed(self.http.get(self.url(&api::events_path(committee))))
            .query(&EventsQuery {
                after: Seq(after),
                limit: Some(1),
            })
            .send()
            .await
            .context("reading the Senate log")?;
        let page: EventsPage = checked(response, "events").await?.json().await?;
        Ok(page.events.into_iter().find(|e| e.seq == seq))
    }

    async fn thread(&self, committee: &CommitteeId, root: Seq) -> anyhow::Result<Vec<Event>> {
        const PAGE_LIMIT: usize = 500;
        let Some(mut after) = root.0.checked_sub(1) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        loop {
            let response = self
                .authed(self.http.get(self.url(&api::events_path(committee))))
                .query(&EventsQuery {
                    after: Seq(after),
                    limit: Some(PAGE_LIMIT),
                })
                .send()
                .await
                .context("reading the Senate thread")?;
            let page: EventsPage = checked(response, "events").await?.json().await?;
            let count = page.events.len();
            let last_seq = page.events.last().map(|e| e.seq.0);
            for event in page.events {
                if event.seq == root || event.thread == Some(root) {
                    out.push(event);
                }
            }
            if count < PAGE_LIMIT {
                break;
            }
            let Some(next_after) = last_seq else {
                break;
            };
            if next_after <= after {
                break;
            }
            after = next_after;
        }
        Ok(out)
    }

    async fn heartbeat(
        &self,
        committee: &CommitteeId,
        heartbeat: &Heartbeat,
    ) -> anyhow::Result<()> {
        let response = self
            .authed(self.http.post(self.url(&api::heartbeat_path(committee))))
            .json(heartbeat)
            .send()
            .await
            .context("sending a heartbeat")?;
        checked(response, "heartbeat").await?;
        Ok(())
    }

    async fn presence(&self, committee: &CommitteeId) -> anyhow::Result<PresencePage> {
        let response = self
            .authed(self.http.get(self.url(&api::presence_path(committee))))
            .send()
            .await
            .context("reading presence")?;
        Ok(checked(response, "presence").await?.json().await?)
    }

    async fn cursor(
        &self,
        committee: &CommitteeId,
        name: &str,
        senator: &SenatorName,
    ) -> anyhow::Result<Seq> {
        let response = self
            .authed(self.http.get(self.url(&api::cursor_path(committee, name))))
            .query(&CursorQuery {
                senator: Some(senator.clone()),
                peek: false,
            })
            .send()
            .await
            .context("reading a cursor")?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(Seq::ZERO);
        }
        let cursor: Cursor = checked(response, "cursor").await?.json().await?;
        Ok(cursor.seq)
    }

    async fn put_cursor(
        &self,
        committee: &CommitteeId,
        name: &str,
        senator: &SenatorName,
        seq: Seq,
    ) -> anyhow::Result<()> {
        let response = self
            .authed(self.http.put(self.url(&api::cursor_path(committee, name))))
            .query(&CursorQuery {
                senator: Some(senator.clone()),
                peek: false,
            })
            .json(&Cursor { seq })
            .send()
            .await
            .context("writing a cursor")?;
        checked(response, "cursor").await?;
        Ok(())
    }

    async fn stream(
        &self,
        committee: &CommitteeId,
        after: Seq,
        senator: &SenatorName,
    ) -> anyhow::Result<SenateStream> {
        // Never gzip: an event stream is read as it arrives.
        let response = self
            .streaming
            .get(self.url(&api::stream_path(committee)))
            .bearer_auth(&self.token)
            .query(&StreamQuery {
                after,
                senator: Some(senator.clone()),
            })
            .header("Accept", "text/event-stream")
            .header("Last-Event-ID", after.to_string())
            .send()
            .await
            .context("opening the committee stream")?;
        Ok(sse_stream(status_checked(response, "stream").await?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::fixture;

    fn committee() -> CommitteeId {
        "refund-v2".parse().unwrap()
    }

    fn senator() -> SenatorName {
        "claude".parse().unwrap()
    }

    #[test]
    fn gzip_is_asked_for_only_off_this_machine() {
        for (url, gzip) in [
            ("http://127.0.0.1:8765", false),
            ("http://localhost:8765/", false),
            ("http://[::1]:8765", false),
            ("https://senate.example", true),
        ] {
            assert_eq!(HttpSenate::new(url, "t").unwrap().gzip, gzip, "{url}");
        }
    }

    #[tokio::test]
    async fn short_requests_ask_for_and_decode_gzip() {
        let cursor = serde_json::to_vec(&Cursor { seq: Seq(42) }).unwrap();
        let (url, seen) =
            fixture::serve("application/json", fixture::gzip(&cursor), Some("gzip")).await;
        let mut senate = HttpSenate::new(&url, "t").unwrap();
        // As a server elsewhere would be.
        senate.gzip = true;
        let seq = senate
            .cursor(&committee(), "read", &senator())
            .await
            .unwrap();
        assert_eq!(seq, Seq(42));
        assert_eq!(seen.lock().unwrap()[0].1.as_deref(), Some("gzip"));

        // On loopback nothing is asked for, but gzip is still read.
        let local = HttpSenate::new(&url, "t").unwrap();
        let seq = local
            .cursor(&committee(), "read", &senator())
            .await
            .unwrap();
        assert_eq!(seq, Seq(42));
        assert_eq!(seen.lock().unwrap()[1].1, None);
    }

    #[tokio::test]
    async fn a_gzip_bomb_is_refused() {
        let bomb = fixture::gzip(&vec![b' '; crate::client::MAX_GZIP_BODY_BYTES + 1]);
        let (url, _) = fixture::serve("application/json", bomb, Some("gzip")).await;
        let error = HttpSenate::new(&url, "t")
            .unwrap()
            .cursor(&committee(), "read", &senator())
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("decompression bomb"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn the_stream_never_asks_for_gzip() {
        let (url, seen) = fixture::serve(
            "text/event-stream",
            b"event: ping\ndata: \n\n".to_vec(),
            None,
        )
        .await;
        let mut senate = HttpSenate::new(&url, "t").unwrap();
        senate.gzip = true;
        let mut stream = senate
            .stream(&committee(), Seq::ZERO, &senator())
            .await
            .unwrap();
        assert!(matches!(stream.next().await, Some(Ok(StreamItem::Ping))));
        assert_eq!(seen.lock().unwrap()[0].1, None);
    }
}
