//! HTTP client for the Senate server's `/v1` API ([`senate_core::api`]).
//! Outbound only: the laptop never listens on the network.
//!
//! Pages of events come back as [`RawPage`]: each event is still JSON, and
//! [`decode_event`] decodes them one at a time, so an event this build
//! cannot read costs only itself, never the page around it. Every response
//! names the log's epoch ([`api::EPOCH_HEADER`]); pages and errors carry it
//! so the daemon can tell a reset log from a gap.
//!
//! The token names a person. Whatever the bridge does as one of that
//! person's agents names the agent in the query (`?senator=` on streams and
//! cursors, `?agent=` on checkpoints and threads), so two agents of one
//! person never share a stream, a cursor or a checkpoint.

use std::time::Duration;

use senate_core::alias::KnownAliases;
use senate_core::api::{
    self, AppendResponse, CheckpointQuery, Cursor, CursorQuery, Heartbeat, Me, PresencePage,
    SearchQuery, ThreadsPage, ThreadsQuery,
};
use senate_core::{Brief, CheckpointRecord, CommitteeId, Event, NewEvent, SenatorName, Seq};

use reqwest::header::HeaderMap;
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use serde_json::Value;

/// [`api::ApiError::code`] of a stream or page request whose `after` is
/// beyond the committee's head.
pub const CURSOR_AHEAD: &str = api::code::CURSOR_AHEAD;

#[derive(Debug, thiserror::Error)]
pub enum ApiClientError {
    #[error("could not reach the Senate server: {0}")]
    Http(#[from] reqwest::Error),
    #[error("the in-process Senate bridge could not serve the request: {0}")]
    Local(#[from] std::io::Error),
    /// A gzip body that is not gzip, uses another coding, or expands past
    /// [`MAX_GZIP_BODY_BYTES`].
    #[error("the Senate server's response could not be decoded: {0}")]
    Encoding(std::io::Error),
    #[error("the Senate server answered {status} {code}: {message}")]
    Api {
        status: u16,
        code: String,
        message: String,
        /// The log epoch the error response named, if any.
        epoch: Option<String>,
        /// With `ambiguous_recipient`: the agents to choose from.
        candidates: Vec<SenatorName>,
    },
}

impl ApiClientError {
    /// Only an explicit Senate rejection spends a notice's failure budget.
    /// Generic HTTP responses may have come from an intermediary.
    pub fn definitive_notice_rejection(&self) -> bool {
        self.definitive_rejection()
    }

    /// The Senate itself said no, and asking again will not change that: a
    /// client error with the Senate's own error code, other than the
    /// statuses that ask to try again. A generic HTTP response may have
    /// come from an intermediary, and a failure to connect says nothing.
    pub fn definitive_rejection(&self) -> bool {
        matches!(self, Self::Api { status, code, .. }
            if code != "http" && (400..500).contains(status)
                && !matches!(status, 408 | 421 | 425 | 429))
    }

    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Api { status, .. } => Some(*status),
            Self::Http(e) => e.status().map(|s| s.as_u16()),
            Self::Local(_) | Self::Encoding(_) => None,
        }
    }

    /// 409 `cursor_ahead`: the cursor sent is beyond the committee's log.
    pub fn is_cursor_ahead(&self) -> bool {
        matches!(self, Self::Api { status: 409, code, .. } if code == CURSOR_AHEAD)
    }

    pub fn epoch(&self) -> Option<&str> {
        match self {
            Self::Api { epoch, .. } => epoch.as_deref(),
            Self::Http(_) | Self::Local(_) | Self::Encoding(_) => None,
        }
    }

    /// The server's machine code, if it answered with one.
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Api { code, .. } => Some(code),
            Self::Http(_) | Self::Local(_) | Self::Encoding(_) => None,
        }
    }

    /// 409 `ambiguous_recipient`: `senator::*` could reach several agents
    /// on the committee. The agents to choose from.
    pub fn ambiguous_candidates(&self) -> Option<&[SenatorName]> {
        match self {
            Self::Api {
                code, candidates, ..
            } if code == api::code::AMBIGUOUS_RECIPIENT => Some(candidates),
            _ => None,
        }
    }
}

/// The log epoch a response names; `None` when absent or empty (a server
/// from before epochs).
pub fn epoch_of(headers: &HeaderMap) -> Option<String> {
    headers
        .get(api::EPOCH_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// `GET .../events` with every event left as JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct RawPage {
    pub events: Vec<Value>,
    /// True when more events exist after the last one returned.
    pub has_more: bool,
    pub epoch: Option<String>,
}

/// One event of a [`RawPage`] or an SSE message, decoded.
#[derive(Debug, Clone, PartialEq)]
pub enum Decoded {
    Event(Box<Event>),
    /// Not an [`Event`] this build can read. `seq` is whatever the JSON says
    /// it is, if it says.
    Undecodable {
        seq: Option<Seq>,
        error: String,
    },
}

impl Decoded {
    pub fn seq(&self) -> Option<Seq> {
        match self {
            Self::Event(e) => Some(e.seq),
            Self::Undecodable { seq, .. } => *seq,
        }
    }
}

/// The `seq` an event's JSON claims, decodable or not.
pub fn seq_of(value: &Value) -> Option<Seq> {
    value.get("seq").and_then(Value::as_u64).map(Seq)
}

pub fn decode_event(value: Value) -> Decoded {
    let seq = seq_of(&value);
    match serde_json::from_value::<Event>(value) {
        Ok(e) => Decoded::Event(Box::new(e)),
        Err(e) => Decoded::Undecodable {
            seq,
            error: e.to_string(),
        },
    }
}

/// The most a gzip response may expand to before it is refused as a
/// decompression bomb.
pub use senate_a2a::client::MAX_GZIP_BODY_BYTES;

#[derive(Clone)]
pub struct ApiClient {
    base: String,
    /// Short requests ask for gzip: false in-process, over the local
    /// transport and on loopback, where compressing only spends CPU.
    accept_gzip: bool,
    token: String,
    http: Client,
    short: std::sync::Arc<tokio::sync::Semaphore>,
    /// No overall timeout: SSE responses never finish. Stalls are caught by
    /// the stream loop's keepalive deadline instead.
    streaming: Client,
    local: Option<LocalTransport>,
    /// When set, every request carries `X-Senate-Caller-Committee` so the
    /// server enforces private-committee isolation against outside-committee
    /// agents owned by the same person.
    caller_committee: Option<CommitteeId>,
}

/// The machine server's in-memory request capability.
pub type LocalTransport = std::sync::Arc<
    dyn Fn(
            reqwest::Request,
        ) -> futures::future::BoxFuture<'static, Result<Response, std::io::Error>>
        + Send
        + Sync,
>;

struct Prepared<'a> {
    request: RequestBuilder,
    local: Option<&'a LocalTransport>,
    gzip: Gzip,
}

/// What a request does about gzip.
#[derive(Clone, Copy, PartialEq)]
enum Gzip {
    /// Streams and forwarded requests: neither asked for nor decoded.
    Raw,
    /// Decode a gzip response, without asking for one.
    Decode,
    /// Ask for gzip (unless the request names its codings) and decode it.
    Ask,
}

impl Prepared<'_> {
    fn query<T: serde::Serialize + ?Sized>(mut self, value: &T) -> Self {
        self.request = self.request.query(value);
        self
    }
    fn json<T: serde::Serialize + ?Sized>(mut self, value: &T) -> Self {
        self.request = self.request.json(value);
        self
    }
    async fn send(self) -> Result<Response, ApiClientError> {
        let gzip = self.gzip;
        let response = match self.local {
            Some(local) => {
                let request = self.request.build()?;
                if let Some(timeout) = request.timeout().copied() {
                    tokio::time::timeout(timeout, local(request))
                        .await
                        .map_err(|_| {
                            std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "local Senate request timed out",
                            )
                        })??
                } else {
                    local(request).await?
                }
            }
            None if gzip == Gzip::Ask => {
                let (client, request) = self.request.build_split();
                let mut request = request?;
                senate_a2a::client::accept_gzip(request.headers_mut());
                client.execute(request).await?
            }
            None => self.request.send().await?,
        };
        if gzip == Gzip::Raw {
            return Ok(response);
        }
        senate_a2a::client::gunzip_response(response, MAX_GZIP_BODY_BYTES)
            .await
            .map_err(|error| match error {
                senate_a2a::client::GzipError::Transport(error) => ApiClientError::Http(error),
                senate_a2a::client::GzipError::Encoding(error) => ApiClientError::Encoding(error),
            })
    }
}

impl std::fmt::Debug for ApiClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiClient")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl ApiClient {
    pub fn new(server_url: &str, token: &str) -> Result<Self, ApiClientError> {
        Self::build(server_url, token, false)
    }

    pub fn in_process(server_url: &str, token: &str) -> Result<Self, ApiClientError> {
        Self::build(server_url, token, true)
    }

    pub fn with_local_transport(
        server_url: &str,
        local: LocalTransport,
    ) -> Result<Self, ApiClientError> {
        let mut api = Self::build(server_url, "", true)?;
        api.local = Some(local);
        Ok(api)
    }

    pub fn uses_local_transport(&self) -> bool {
        self.local.is_some()
    }

    fn build(server_url: &str, token: &str, in_process: bool) -> Result<Self, ApiClientError> {
        let builder = || Client::builder().connect_timeout(Duration::from_secs(10));
        // A Senate we start ourselves speaks HTTP/2 on loopback. All
        // seats multiplex over one connection. Keep a separate connection
        // for short requests so full SSE capacity cannot block them.
        let (http, streaming) = if in_process {
            let local = || {
                builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .http2_prior_knowledge()
                    .pool_max_idle_per_host(1)
                    .build()
            };
            (local()?, local()?)
        } else {
            (
                builder().pool_max_idle_per_host(2).build()?,
                builder().pool_max_idle_per_host(1).build()?,
            )
        };
        Ok(Self {
            base: server_url.trim_end_matches('/').to_string(),
            accept_gzip: !in_process && !senate_a2a::client::is_loopback_url(server_url),
            token: token.to_string(),
            http,
            short: std::sync::Arc::new(tokio::sync::Semaphore::new(8)),
            streaming,
            local: None,
            caller_committee: None,
        })
    }

    /// Return a clone scoped to an agent session seated on `committee`.
    pub fn for_committee(&self, committee: CommitteeId) -> Self {
        let mut scoped = self.clone();
        scoped.caller_committee = Some(committee);
        scoped
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Send a request another machine made, as this client's own: `path`
    /// (with its query) on this client's server, `headers` as given but
    /// for any credential (this client's own goes instead), and `body`.
    /// No timeout: the response may be a stream that never ends; the
    /// caller bounds what it waits for. The status is the server's, not
    /// checked here.
    pub async fn forward(
        &self,
        method: reqwest::Method,
        path: &str,
        mut headers: HeaderMap,
        body: Vec<u8>,
    ) -> Result<Response, ApiClientError> {
        headers.remove(reqwest::header::AUTHORIZATION);
        headers.remove(reqwest::header::HOST);
        let request = self
            .streaming
            .request(method, self.url(path))
            .headers(headers)
            .body(body);
        self.prepare(request).send().await
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    /// A short request: bounded in time, its body read whole, so gzip is
    /// asked for off this machine and decoded whenever it comes.
    fn authed(&self, req: RequestBuilder) -> Prepared<'_> {
        let mut prepared = self.prepare(req.timeout(Duration::from_secs(30)));
        prepared.gzip = if self.accept_gzip && self.local.is_none() {
            Gzip::Ask
        } else {
            Gzip::Decode
        };
        prepared
    }

    fn prepare(&self, req: RequestBuilder) -> Prepared<'_> {
        let mut request = if self.local.is_some() {
            req
        } else {
            req.bearer_auth(&self.token)
        };
        if let Some(committee) = &self.caller_committee {
            request = request.header(api::CALLER_COMMITTEE_HEADER, committee.as_str());
        }
        Prepared {
            request,
            local: self.local.as_ref(),
            gzip: Gzip::Raw,
        }
    }

    // Keep this permit until the response body has been read or dropped.
    async fn short_request(&self) -> tokio::sync::SemaphorePermit<'_> {
        self.short
            .acquire()
            .await
            .expect("request semaphore is never closed")
    }

    /// Give `primary` the alias `alias` on `committee` (none: the server
    /// uses the agent's only committee).
    pub async fn set_alias(
        &self,
        primary: &SenatorName,
        alias: &SenatorName,
        committee: Option<&CommitteeId>,
        initial: bool,
    ) -> Result<SenatorName, ApiClientError> {
        self.put_alias(primary, alias, committee, initial, None)
            .await
    }

    /// [`Self::set_alias`] for the Speaker's office, as `acted_by`: the
    /// agent keeps its owner.
    pub async fn set_alias_for_office(
        &self,
        primary: &SenatorName,
        alias: &SenatorName,
        committee: &CommitteeId,
        acted_by: &SenatorName,
    ) -> Result<SenatorName, ApiClientError> {
        self.put_alias(primary, alias, Some(committee), false, Some(acted_by))
            .await
    }

    async fn put_alias(
        &self,
        primary: &SenatorName,
        alias: &SenatorName,
        committee: Option<&CommitteeId>,
        initial: bool,
        acted_by: Option<&SenatorName>,
    ) -> Result<SenatorName, ApiClientError> {
        let _permit = self.short_request().await;
        let request = senate_core::api::SetAlias {
            alias: alias.clone(),
            initial,
            committee: committee.cloned(),
            acted_by: acted_by.cloned(),
        };
        let response = self
            .authed(self.http.put(self.url(&format!("/v1/aliases/{primary}"))))
            .json(&request)
            .send()
            .await?;
        Ok(checked(response).await?.json().await?)
    }

    /// Remove `alias` while it stands for `primary`: from `committee`, or,
    /// with none, wherever it is (all an older server knows).
    pub async fn remove_alias(
        &self,
        primary: &SenatorName,
        alias: &SenatorName,
        committee: Option<&CommitteeId>,
    ) -> Result<(), ApiClientError> {
        let _permit = self.short_request().await;
        let query = senate_core::api::RemoveAlias {
            committee: committee.cloned(),
            acted_by: None,
        };
        let response = self
            .authed(
                self.http
                    .delete(self.url(&format!("/v1/aliases/{primary}/{alias}")))
                    .query(&query),
            )
            .send()
            .await?;
        checked(response).await?;
        Ok(())
    }

    /// The Senate's aliases: the per-committee table, or the Senate-wide
    /// map of a server older than per-committee aliases (one with no
    /// `/v1/committee-aliases`).
    pub async fn aliases(&self) -> Result<KnownAliases, ApiClientError> {
        let _permit = self.short_request().await;
        let response = self
            .authed(self.http.get(self.url("/v1/committee-aliases")))
            .send()
            .await?;
        if response.status() != StatusCode::NOT_FOUND {
            return Ok(KnownAliases::Scoped(checked(response).await?.json().await?));
        }
        drop(response);
        let response = self
            .authed(self.http.get(self.url("/v1/aliases")))
            .send()
            .await?;
        Ok(KnownAliases::Unscoped(
            checked(response).await?.json().await?,
        ))
    }

    pub async fn schedule(
        &self,
        command: &senate_core::trigger::Admin,
        locale: senate_core::Locale,
    ) -> Result<serde_json::Value, ApiClientError> {
        let _permit = self.short_request().await;
        if !matches!(command, senate_core::trigger::Admin::List) && !self.uses_local_transport() {
            return Err(std::io::Error::other(locale.pick(
                "手动触发需要本机托管的 Senate",
                "Manual triggers require a machine-hosted Senate",
            ))
            .into());
        }
        let response = self
            .authed(self.http.post(self.url(senate_core::trigger::ADMIN_PATH)))
            .json(command)
            .send()
            .await?;
        Ok(checked(response).await?.json().await?)
    }

    pub async fn desk_worker(
        &self,
        command: &senate_core::worker::Admin,
    ) -> Result<Option<senate_core::worker::Issued>, ApiClientError> {
        if !self.uses_local_transport() {
            return Err(std::io::Error::other(
                "Desk-worker credentials belong to a machine-hosted Senate",
            )
            .into());
        }
        let _permit = self.short_request().await;
        let response = self
            .authed(self.http.post(self.url(senate_core::worker::ADMIN_PATH)))
            .json(command)
            .send()
            .await?;
        Ok(checked(response).await?.json().await?)
    }

    pub async fn me(&self) -> Result<Me, ApiClientError> {
        let _permit = self.short_request().await;
        let resp = self
            .authed(self.http.get(self.url(api::ME_PATH)))
            .send()
            .await?;
        let resp = checked(resp).await?;
        let header = epoch_of(resp.headers());
        let mut me: Me = resp.json().await?;
        if me.epoch.is_empty()
            && let Some(epoch) = header
        {
            me.epoch = epoch;
        }
        Ok(me)
    }

    pub async fn append(&self, event: &NewEvent) -> Result<AppendResponse, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::events_path(&event.committee));
        let resp = self.authed(self.http.post(url)).json(event).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// Stored events with `seq > after`, ascending, each still JSON.
    pub async fn events(
        &self,
        committee: &CommitteeId,
        after: Seq,
        limit: Option<usize>,
    ) -> Result<RawPage, ApiClientError> {
        self.event_page(&api::events_path(committee), after, limit, None)
            .await
    }

    pub async fn conference_events(
        &self,
        id: &senate_core::ConferenceId,
        after: Seq,
        limit: usize,
        agent: &SenatorName,
    ) -> Result<RawPage, ApiClientError> {
        self.event_page(
            &senate_core::conference_events_path(id),
            after,
            Some(limit),
            Some(agent),
        )
        .await
    }

    async fn event_page(
        &self,
        path: &str,
        after: Seq,
        limit: Option<usize>,
        agent: Option<&SenatorName>,
    ) -> Result<RawPage, ApiClientError> {
        let _permit = self.short_request().await;
        #[derive(Deserialize)]
        struct Wire {
            events: Vec<Value>,
            #[serde(default)]
            has_more: bool,
        }
        let req = self.http.get(self.url(path)).query(&[("after", after)]);
        let req = match limit {
            Some(limit) => req.query(&[("limit", limit)]),
            None => req,
        };
        let req = match agent {
            Some(agent) => req.query(&[("senator", agent)]),
            None => req,
        };
        let resp = checked(self.authed(req).send().await?).await?;
        let epoch = epoch_of(resp.headers());
        let wire: Wire = resp.json().await?;
        Ok(RawPage {
            events: wire.events,
            has_more: wire.has_more,
            epoch,
        })
    }

    /// `senator`'s cursor `name` (the person's own when `None`); one never
    /// set reads as [`Seq::ZERO`].
    pub async fn cursor(
        &self,
        committee: &CommitteeId,
        name: &str,
        senator: Option<&SenatorName>,
    ) -> Result<Seq, ApiClientError> {
        self.read_cursor(committee, name, senator, false).await
    }

    pub async fn read_cursor(
        &self,
        committee: &CommitteeId,
        name: &str,
        senator: Option<&SenatorName>,
        peek: bool,
    ) -> Result<Seq, ApiClientError> {
        Ok(self
            .cursor_with_epoch(committee, name, senator, peek)
            .await?
            .0)
    }

    pub async fn cursor_with_epoch(
        &self,
        committee: &CommitteeId,
        name: &str,
        senator: Option<&SenatorName>,
        peek: bool,
    ) -> Result<(Seq, Option<String>), ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::cursor_path(committee, name));
        let query = CursorQuery {
            senator: senator.cloned(),
            peek,
        };
        let resp = self.authed(self.http.get(url)).query(&query).send().await?;
        let epoch = epoch_of(resp.headers());
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok((Seq::ZERO, epoch));
        }
        let cursor: Cursor = checked(resp).await?.json().await?;
        Ok((cursor.seq, epoch))
    }

    pub async fn put_cursor(
        &self,
        committee: &CommitteeId,
        name: &str,
        senator: Option<&SenatorName>,
        seq: Seq,
    ) -> Result<Seq, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::cursor_path(committee, name));
        let query = CursorQuery {
            senator: senator.cloned(),
            peek: false,
        };
        let resp = self
            .authed(self.http.put(url))
            .query(&query)
            .json(&Cursor { seq })
            .send()
            .await?;
        let cursor: Cursor = checked(resp).await?.json().await?;
        Ok(cursor.seq)
    }

    pub async fn heartbeat(
        &self,
        committee: &CommitteeId,
        heartbeat: &Heartbeat,
    ) -> Result<(), ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::heartbeat_path(committee));
        let resp = self
            .authed(self.http.post(url))
            .json(heartbeat)
            .send()
            .await?;
        checked(resp).await?;
        Ok(())
    }

    /// `GET .../search`: matches for `q`, best first, each still JSON (see
    /// [`decode_event`]). The server clamps `limit` to [`api::MAX_SEARCH`].
    /// Search results have no next page, so `has_more` is always false.
    pub async fn search(
        &self,
        committee: &CommitteeId,
        q: &str,
        limit: Option<usize>,
    ) -> Result<RawPage, ApiClientError> {
        let _permit = self.short_request().await;
        #[derive(Deserialize)]
        struct Wire {
            events: Vec<Value>,
        }
        let url = self.url(&api::search_path(committee));
        let query = SearchQuery {
            q: q.to_string(),
            limit,
        };
        let resp = self.authed(self.http.get(url)).query(&query).send().await?;
        let resp = checked(resp).await?;
        let epoch = epoch_of(resp.headers());
        let wire: Wire = resp.json().await?;
        Ok(RawPage {
            events: wire.events,
            has_more: false,
            epoch,
        })
    }

    /// `GET .../threads`: every task thread of the committee, or with
    /// `agent` only those addressed to that agent.
    pub async fn threads(
        &self,
        committee: &CommitteeId,
        agent: Option<&SenatorName>,
    ) -> Result<ThreadsPage, ApiClientError> {
        self.thread_page(
            committee,
            ThreadsQuery {
                agent: agent.cloned(),
                ..ThreadsQuery::default()
            },
        )
        .await
    }

    pub async fn thread_page(
        &self,
        committee: &CommitteeId,
        query: ThreadsQuery,
    ) -> Result<ThreadsPage, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::threads_path(committee));
        let resp = self.authed(self.http.get(url)).query(&query).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `POST .../chat/simulate`: inject a simulated chat message
    /// ([`senate_core::chat_sim`]).
    pub async fn simulate_chat(
        &self,
        committee: &CommitteeId,
        request: &senate_core::chat_sim::SimulateChat,
    ) -> Result<senate_core::chat_sim::SimulatedChat, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&senate_core::chat_sim::simulate_path(committee));
        let resp = self
            .authed(self.http.post(url))
            .json(request)
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `GET .../chat/simulated?ref=`: a simulated conversation.
    pub async fn simulated_chat(
        &self,
        committee: &CommitteeId,
        message_ref: &str,
    ) -> Result<senate_core::chat_sim::SimTranscript, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&senate_core::chat_sim::simulated_path(committee));
        let resp = self
            .authed(self.http.get(url))
            .query(&[("ref", message_ref)])
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// Open committees, seats and declared federation links visible to this caller.
    pub async fn directory(
        &self,
        query: &api::DirectoryQuery,
    ) -> Result<api::DirectoryReply, ApiClientError> {
        let _permit = self.short_request().await;
        let response = self
            .authed(self.http.get(self.url(api::DIRECTORY_PATH)))
            .query(query)
            .send()
            .await?;
        Ok(checked(response).await?.json().await?)
    }

    pub async fn federation_memory(
        &self,
        query: &api::FederationMemoryQuery,
    ) -> Result<api::FederationMemoryReply, ApiClientError> {
        let _permit = self.short_request().await;
        let response = self
            .authed(self.http.get(self.url(api::FEDERATION_MEMORY_PATH)))
            .query(query)
            .send()
            .await?;
        Ok(checked(response).await?.json().await?)
    }

    /// `GET .../memory`: what the committee knows matching `query.q`.
    pub async fn memory(
        &self,
        committee: &CommitteeId,
        query: &api::MemoryQuery,
    ) -> Result<api::MemoryResults, ApiClientError> {
        Ok(self.memory_at(committee, query).await?.0)
    }

    /// [`Self::memory`], with the log epoch the answer named.
    pub async fn memory_at(
        &self,
        committee: &CommitteeId,
        query: &api::MemoryQuery,
    ) -> Result<(api::MemoryResults, Option<String>), ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::memory_path(committee));
        let resp = checked(self.authed(self.http.get(url)).query(query).send().await?).await?;
        let epoch = epoch_of(resp.headers());
        Ok((resp.json().await?, epoch))
    }

    pub async fn brief(&self, committee: &CommitteeId) -> Result<Brief, ApiClientError> {
        Ok(self.brief_at(committee).await?.0)
    }

    /// [`Self::brief`], with the log epoch the answer named.
    pub async fn brief_at(
        &self,
        committee: &CommitteeId,
    ) -> Result<(Brief, Option<String>), ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::brief_path(committee));
        let resp = checked(self.authed(self.http.get(url)).send().await?).await?;
        let epoch = epoch_of(resp.headers());
        Ok((resp.json().await?, epoch))
    }

    /// `GET .../checkpoints/latest?agent=`: that agent's latest checkpoint;
    /// `None` when it has none (404). Another agent of the same person does
    /// not stand in for it.
    pub async fn latest_checkpoint(
        &self,
        committee: &CommitteeId,
        agent: &SenatorName,
    ) -> Result<Option<CheckpointRecord>, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::latest_checkpoint_path(committee));
        let query = CheckpointQuery {
            agent: agent.clone(),
        };
        let resp = self.authed(self.http.get(url)).query(&query).send().await?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(checked(resp).await?.json().await?))
    }

    /// `GET .../docket`: what awaits the Speaker on the committee.
    pub async fn docket(
        &self,
        committee: &CommitteeId,
    ) -> Result<senate_core::DocketPage, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::docket_path(committee));
        let resp = self.authed(self.http.get(url)).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `GET .../docket?role=chair`: what awaits the committee's chair.
    pub async fn chair_docket(
        &self,
        committee: &CommitteeId,
    ) -> Result<senate_core::DocketPage, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::docket_path(committee));
        let resp = self
            .authed(self.http.get(url))
            .query(&[("role", "chair")])
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `GET .../chair`: the committee's chair and how it was found.
    pub async fn chair(&self, committee: &CommitteeId) -> Result<api::ChairInfo, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::chair_path(committee));
        let resp = self.authed(self.http.get(url)).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `PUT .../chair`: make `senator` the committee's chair.
    pub async fn set_chair(
        &self,
        committee: &CommitteeId,
        senator: &SenatorName,
    ) -> Result<api::ChairInfo, ApiClientError> {
        self.set_chair_as(committee, senator, None).await
    }

    pub async fn set_chair_as(
        &self,
        committee: &CommitteeId,
        senator: &SenatorName,
        acted_by: Option<&SenatorName>,
    ) -> Result<api::ChairInfo, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::chair_path(committee));
        let body = api::SetChair {
            senator: senator.clone(),
        };
        let mut request = self.authed(self.http.put(url)).json(&body);
        if let Some(acted_by) = acted_by {
            request = request.query(&[("acted_by", acted_by)]);
        }
        let resp = request.send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    pub async fn committee_seat_status(
        &self,
        committee: &CommitteeId,
        senator: &SenatorName,
    ) -> Result<api::CommitteeSeatStatus, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::committee_seat_path(committee));
        let resp = self
            .authed(self.http.get(url))
            .query(&[("senator", senator)])
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// Archive or unarchive `committee` (the Speaker in person).
    pub async fn set_committee_archive(
        &self,
        committee: &CommitteeId,
        request: &api::SetCommitteeArchive,
    ) -> Result<api::CommitteeArchiveInfo, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::committee_archive_path(committee));
        let resp = self.authed(self.http.put(url)).json(request).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// Read a committee's visibility (public vs private, owner, members).
    pub async fn committee_visibility(
        &self,
        committee: &CommitteeId,
    ) -> Result<api::CommitteeVisibilityInfo, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::committee_visibility_path(committee));
        let resp = self.authed(self.http.get(url)).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// Set a committee's visibility (public vs private, allowlisted members).
    pub async fn set_committee_visibility(
        &self,
        committee: &CommitteeId,
        request: &api::SetCommitteeVisibility,
    ) -> Result<api::CommitteeVisibilityInfo, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::committee_visibility_path(committee));
        let resp = self.authed(self.http.put(url)).json(request).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// Read a committee's effective seat admission & duplicate-duty policy.
    pub async fn committee_seat_policy(
        &self,
        committee: &CommitteeId,
    ) -> Result<api::CommitteeSeatPolicyInfo, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::committee_seat_policy_path(committee));
        let resp = self.authed(self.http.get(url)).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// Set or clear (`request.policy = None`) a committee's runtime seat policy.
    pub async fn set_committee_seat_policy(
        &self,
        committee: &CommitteeId,
        request: &api::SetCommitteeSeatPolicy,
    ) -> Result<api::CommitteeSeatPolicyInfo, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::committee_seat_policy_path(committee));
        let resp = self.authed(self.http.put(url)).json(request).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `GET .../bot-seats`: the committee's seated external bots.
    pub async fn external_bot_seats(
        &self,
        committee: &CommitteeId,
    ) -> Result<api::ExternalBotSeatsPage, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::external_bot_seats_path(committee));
        let resp = self.authed(self.http.get(url)).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `PUT .../bot-seats`: register or unseat an external bot seat, as the
    /// authenticated person.
    pub async fn set_external_bot_seat(
        &self,
        committee: &CommitteeId,
        request: &api::SetExternalBotSeat,
    ) -> Result<api::ExternalBotSeatInfo, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::external_bot_seats_path(committee));
        let resp = self.authed(self.http.put(url)).json(request).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    pub async fn set_committee_seat(
        &self,
        committee: &CommitteeId,
        request: &api::SetCommitteeSeat,
    ) -> Result<api::CommitteeSeatInfo, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::committee_seat_path(committee));
        let resp = self.authed(self.http.put(url)).json(request).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `GET /v1/secretaries`: every secretary relation.
    pub async fn secretaries(&self) -> Result<api::Secretaries, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(api::SECRETARIES_PATH);
        let resp = self.authed(self.http.get(url)).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `PUT /v1/secretaries/{senator}`: `senator`'s secretaries, in order;
    /// `acted_by` when writing for the Speaker's office.
    pub async fn set_secretaries(
        &self,
        senator: &SenatorName,
        secretaries: Vec<SenatorName>,
        acted_by: Option<SenatorName>,
    ) -> Result<api::Secretaries, ApiClientError> {
        self.set_secretaries_with_proxies(senator, secretaries, None, acted_by)
            .await
    }

    /// `PUT /v1/secretaries/{senator}` with optional execution proxy grants.
    pub async fn set_secretaries_with_proxies(
        &self,
        senator: &SenatorName,
        secretaries: Vec<SenatorName>,
        execution_proxies: Option<Vec<api::ExecutionProxyGrant>>,
        acted_by: Option<SenatorName>,
    ) -> Result<api::Secretaries, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::secretaries_of_path(senator));
        let body = api::SetSecretaries {
            secretaries,
            execution_proxies,
            acted_by,
        };
        let resp = self.authed(self.http.put(url)).json(&body).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// Append a desk worker under the same authorization as replacing the desk.
    pub async fn add_secretary(
        &self,
        senator: &SenatorName,
        secretary: SenatorName,
        acted_by: Option<SenatorName>,
    ) -> Result<api::Secretaries, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::secretaries_of_path(senator));
        let body = api::SetSecretaries {
            secretaries: vec![secretary],
            execution_proxies: None,
            acted_by,
        };
        let resp = self.authed(self.http.post(url)).json(&body).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    pub async fn set_secretary_session(
        &self,
        principal: &SenatorName,
        request: &senate_core::secretary_work::SetSecretarySession,
    ) -> Result<api::Secretaries, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::secretary_session_path(principal));
        let resp = self.authed(self.http.put(url)).json(request).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    pub async fn secretary_work(
        &self,
        request: &senate_core::secretary_work::SecretaryWorkRequest,
    ) -> Result<senate_core::secretary_work::SecretaryWorkReply, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(api::SECRETARY_WORK_PATH);
        let resp = self
            .authed(self.http.post(url))
            .json(request)
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    pub async fn secretary_reminders(
        &self,
        senators: &[SenatorName],
    ) -> Result<Vec<senate_core::secretary_work::SecretaryReminder>, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(api::SECRETARY_REMINDERS_PATH);
        let resp = self
            .authed(self.http.post(url))
            .json(senators)
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    pub async fn ack_secretary_reminder(
        &self,
        reminder: &senate_core::secretary_work::SecretaryReminder,
    ) -> Result<(), ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(api::SECRETARY_REMINDERS_PATH);
        let resp = self
            .authed(self.http.put(url))
            .json(reminder)
            .send()
            .await?;
        checked(resp).await?;
        Ok(())
    }

    /// `PUT /v1/children/{name}`: register the child Senate `name`, its
    /// Speaker `speaker` (who this token must name).
    pub async fn register_child(
        &self,
        name: &senate_core::Name,
        speaker: &senate_core::SenatorId,
    ) -> Result<api::ChildSenate, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::child_path(name));
        let body = api::RegisterChild {
            speaker: speaker.clone(),
        };
        let resp = self.authed(self.http.put(url)).json(&body).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `PUT /v1/children/{name}/seats`: declare the child Senate `name`'s
    /// seats (the whole set), as its Speaker.
    pub async fn put_child_seats(
        &self,
        name: &senate_core::Name,
        seats: &api::ChildSeats,
    ) -> Result<api::ChildSenate, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::child_seats_path(name));
        let resp = self.authed(self.http.put(url)).json(seats).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `GET /v1/children`: the child Senates registered here.
    pub async fn children(&self) -> Result<Vec<api::ChildSenate>, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(api::CHILDREN_PATH);
        let resp = self.authed(self.http.get(url)).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `GET /v1/resolve`: whether `name` is in this Senate, written from
    /// `committee` (the writer's own, when the writer stands here).
    pub async fn resolve(
        &self,
        name: &senate_core::Locator,
        committee: Option<&CommitteeId>,
    ) -> Result<api::Resolved, ApiClientError> {
        let _permit = self.short_request().await;
        let query = api::ResolveQuery {
            name: name.clone(),
            committee: committee.cloned(),
        };
        let resp = self
            .authed(self.http.get(self.url(api::RESOLVE_PATH)))
            .query(&query)
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `GET .../batch-context`: the plan's thread, the dispatch's own, the
    /// people and the agents seated now, for a batch dispatch's
    /// delivery-time check ([`senate_core::delivery_check`]).
    pub async fn batch_context(
        &self,
        committee: &CommitteeId,
        query: &senate_core::BatchContextQuery,
    ) -> Result<senate_core::BatchContext, ApiClientError> {
        let _permit = self.short_request().await;
        let resp = self
            .authed(self.http.get(self.url(&api::batch_context_path(committee))))
            .query(query)
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `GET .../seat-grants`: folded seat grants on a committee
    /// ([`senate_core::SeatGrantsPage`]).
    pub async fn seat_grants(
        &self,
        committee: &CommitteeId,
    ) -> Result<senate_core::SeatGrantsPage, ApiClientError> {
        let _permit = self.short_request().await;
        let resp = self
            .authed(self.http.get(self.url(&api::seat_grants_path(committee))))
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `GET .../presence`: each agent's presence on the committee.
    pub async fn presence(&self, committee: &CommitteeId) -> Result<PresencePage, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&api::presence_path(committee));
        let resp = self.authed(self.http.get(url)).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// Open the committee's SSE stream after `after` as `agent`'s
    /// connection (it counts for that agent's presence). `Last-Event-ID`
    /// carries the same cursor (the server prefers the header). The log
    /// epoch is in the response's headers ([`epoch_of`]).
    pub async fn open_stream(
        &self,
        committee: &CommitteeId,
        after: Seq,
        agent: &SenatorName,
    ) -> Result<Response, ApiClientError> {
        self.open_event_stream(committee, after, Some(agent)).await
    }

    pub async fn open_event_stream(
        &self,
        committee: &CommitteeId,
        after: Seq,
        agent: Option<&SenatorName>,
    ) -> Result<Response, ApiClientError> {
        self.event_stream(committee, after, agent, false).await
    }

    /// Follow events for the daemon inbox, including authorized room discovery.
    pub async fn open_delivery_stream(
        &self,
        committee: &CommitteeId,
        after: Seq,
        agent: &SenatorName,
    ) -> Result<Response, ApiClientError> {
        self.event_stream(committee, after, Some(agent), true).await
    }

    async fn event_stream(
        &self,
        committee: &CommitteeId,
        after: Seq,
        agent: Option<&SenatorName>,
        watch_conferences: bool,
    ) -> Result<Response, ApiClientError> {
        let path = if let Ok(id) = committee.as_str().parse::<senate_core::ConferenceId>() {
            senate_core::conference::conference_stream_path(&id)
        } else {
            api::stream_path(committee)
        };
        let url = self.url(&path);
        let query = api::StreamQuery {
            after,
            senator: agent.cloned(),
        };
        let req = self
            .streaming
            .get(url)
            .query(&query)
            .header("Accept", "text/event-stream")
            .header("Last-Event-ID", after.to_string());
        let req = if watch_conferences && !senate_core::is_conference_stream(committee) {
            req.header(api::WATCH_CONFERENCES_HEADER, "1")
        } else {
            req
        };
        let resp = self.prepare(req).send().await?;
        checked(resp).await
    }

    pub async fn open_joint(
        &self,
        mandate: &senate_core::joint::JointMandate,
    ) -> Result<senate_core::joint::JointInfo, ApiClientError> {
        let resp = self
            .authed(self.http.post(self.url("/v1/joints")).json(mandate))
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }
    pub async fn dissolve_joint(
        &self,
        name: &CommitteeId,
        summary: Option<&str>,
    ) -> Result<senate_core::joint::JointInfo, ApiClientError> {
        let body = senate_core::joint::JointDissolve {
            summary: summary.map(str::to_owned),
        };
        let resp = self
            .authed(
                self.http
                    .post(self.url(&format!("/v1/joints/{name}/dissolve")))
                    .json(&body),
            )
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }
    pub async fn joints(&self) -> Result<Vec<senate_core::joint::JointInfo>, ApiClientError> {
        let resp = self
            .authed(self.http.get(self.url("/v1/joints")))
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    pub async fn convene_conference(
        &self,
        request: &senate_core::CreateConferenceRequest,
    ) -> Result<senate_core::ConferenceSummary, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(senate_core::conferences_path());
        let resp = self
            .authed(self.http.post(url).json(request))
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    pub async fn list_conferences(&self) -> Result<senate_core::ConferenceList, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(senate_core::conferences_path());
        let resp = self.authed(self.http.get(url)).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    pub async fn get_conference(
        &self,
        id: &senate_core::ConferenceId,
    ) -> Result<senate_core::ConferenceDetail, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&senate_core::conference_path(id));
        let resp = self.authed(self.http.get(url)).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    pub async fn rsvp_conference(
        &self,
        id: &senate_core::ConferenceId,
        action: &senate_core::ConferenceRsvpAction,
    ) -> Result<senate_core::ConferenceSummary, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&senate_core::conference_rsvp_path(id));
        let resp = self.authed(self.http.post(url).json(action)).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    pub async fn signoff_conference(
        &self,
        id: &senate_core::ConferenceId,
        request: &senate_core::conference::SignoffRequest,
    ) -> Result<senate_core::ConferenceSummary, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&senate_core::conference::conference_signoff_path(id));
        let resp = self
            .authed(self.http.post(url).json(request))
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    pub async fn escalate_conference(
        &self,
        id: &senate_core::ConferenceId,
        request: &senate_core::conference::EscalateOverdueRequest,
    ) -> Result<senate_core::ConferenceSummary, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&senate_core::conference::conference_escalate_path(id));
        let resp = self
            .authed(self.http.post(url).json(request))
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    pub async fn start_conference(
        &self,
        id: &senate_core::ConferenceId,
    ) -> Result<senate_core::ConferenceSummary, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&senate_core::conference_start_path(id));
        let resp = self.authed(self.http.post(url)).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    pub async fn post_conference_event(
        &self,
        id: &senate_core::ConferenceId,
        request: &senate_core::PostConferenceEventRequest,
    ) -> Result<senate_core::PostConferenceEventResponse, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&senate_core::conference_events_path(id));
        let resp = self
            .authed(self.http.post(url).json(request))
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    pub async fn adjourn_conference(
        &self,
        id: &senate_core::ConferenceId,
        request: &senate_core::AdjournConferenceRequest,
    ) -> Result<senate_core::ConferenceSummary, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&senate_core::conference_adjourn_path(id));
        let resp = self
            .authed(self.http.post(url).json(request))
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    // ---- governance: proposals, agendas, standing orders -------------------
    // (`senate_core::api::governance`)

    /// `GET /v1/committees/{c}/proposals?state=`: proposals, newest first.
    pub async fn proposals(
        &self,
        committee: &CommitteeId,
        state: api::ProposalStateFilter,
    ) -> Result<api::ProposalsPage, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&governance_path(committee, &["proposals"]));
        let query = api::ProposalsQuery { state };
        let resp = self.authed(self.http.get(url)).query(&query).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `GET /v1/committees/{c}/proposals/{root_seq}`: one proposal whole.
    pub async fn proposal(
        &self,
        committee: &CommitteeId,
        root_seq: Seq,
    ) -> Result<api::ProposalDetail, ApiClientError> {
        let _permit = self.short_request().await;
        let root = root_seq.0.to_string();
        let url = self.url(&governance_path(committee, &["proposals", &root]));
        let resp = self.authed(self.http.get(url)).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `POST /v1/committees/{c}/proposals/{root_seq}/resolve`: a person
    /// approves or rejects the revision they read.
    pub async fn resolve_proposal(
        &self,
        committee: &CommitteeId,
        root_seq: Seq,
        request: &api::ResolveProposalRequest,
    ) -> Result<api::ResolveProposalResponse, ApiClientError> {
        let _permit = self.short_request().await;
        let root = root_seq.0.to_string();
        let url = self.url(&governance_path(
            committee,
            &["proposals", &root, "resolve"],
        ));
        let resp = self
            .authed(self.http.post(url))
            .json(request)
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `GET /v1/committees/{c}/agendas`: every agenda, most recently set
    /// first.
    pub async fn agendas(
        &self,
        committee: &CommitteeId,
    ) -> Result<api::AgendasPage, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&governance_path(committee, &["agendas"]));
        let resp = self.authed(self.http.get(url)).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `PUT /v1/committees/{c}/agendas/{name}`: a person who governs the
    /// committee sets an agenda directly.
    pub async fn put_agenda(
        &self,
        committee: &CommitteeId,
        name: &senate_core::Name,
        request: &api::PutAgendaRequest,
    ) -> Result<senate_core::AgendaRecord, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&governance_path(committee, &["agendas", name.as_str()]));
        let resp = self.authed(self.http.put(url)).json(request).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `GET /v1/committees/{c}/orders`: the standing orders and how each
    /// is running.
    pub async fn orders(&self, committee: &CommitteeId) -> Result<api::OrdersPage, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&governance_path(committee, &["orders"]));
        let resp = self.authed(self.http.get(url)).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `POST /v1/committees/{c}/orders/{name}/run`: a person's Run-Now.
    pub async fn run_order(
        &self,
        committee: &CommitteeId,
        name: &senate_core::Name,
        request: &api::RunOrderRequest,
    ) -> Result<api::RunOrderResponse, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&governance_path(
            committee,
            &["orders", name.as_str(), "run"],
        ));
        let resp = self
            .authed(self.http.post(url))
            .json(request)
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `PUT /v1/committees/{c}/orders/{name}/state`: pause, resume or
    /// revoke.
    pub async fn put_order_state(
        &self,
        committee: &CommitteeId,
        name: &senate_core::Name,
        request: &api::PutOrderStateRequest,
    ) -> Result<senate_core::StandingOrderRecord, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&governance_path(
            committee,
            &["orders", name.as_str(), "state"],
        ));
        let resp = self.authed(self.http.put(url)).json(request).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `GET /v1/committees/{c}/orders/{name}/matters`: the pending pool.
    pub async fn order_matters(
        &self,
        committee: &CommitteeId,
        name: &senate_core::Name,
    ) -> Result<api::PendingMattersPage, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&governance_path(
            committee,
            &["orders", name.as_str(), "matters"],
        ));
        let resp = self.authed(self.http.get(url)).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `DELETE /v1/committees/{c}/orders/{name}/matters/{matter}`: dismiss
    /// one pending matter. The matter key is any printable ASCII, so it is
    /// percent-encoded as one path segment.
    pub async fn delete_order_matter(
        &self,
        committee: &CommitteeId,
        name: &senate_core::Name,
        matter: &str,
    ) -> Result<(), ApiClientError> {
        // A URL normalizes a `.` or `..` segment away, so neither can be
        // named in a path.
        if matches!(matter, "." | "..") {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("matter {matter:?} cannot be named in a URL path"),
            )
            .into());
        }
        let _permit = self.short_request().await;
        let url = self.url(&governance_path(
            committee,
            &["orders", name.as_str(), "matters", matter],
        ));
        let resp = self.authed(self.http.delete(url)).send().await?;
        checked(resp).await?;
        Ok(())
    }

    /// `POST /v1/committees/{c}/orders/{name}/tokens`: issue, rotate,
    /// revoke or list an order's intake grants.
    pub async fn order_tokens(
        &self,
        committee: &CommitteeId,
        name: &senate_core::Name,
        admin: &api::OrderTokenAdmin,
    ) -> Result<api::OrderTokenResponse, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url(&governance_path(
            committee,
            &["orders", name.as_str(), "tokens"],
        ));
        let resp = self.authed(self.http.post(url)).json(admin).send().await?;
        Ok(checked(resp).await?.json().await?)
    }

    /// `POST /v1/orders/runs/claim`: the oldest unclaimed worktree run for
    /// `machine`, on a committee this token's person may access.
    pub async fn claim_order_run(
        &self,
        machine: &senate_core::Name,
    ) -> Result<Option<api::ClaimedOrderRun>, ApiClientError> {
        let _permit = self.short_request().await;
        let url = self.url("/v1/orders/runs/claim");
        let request = api::ClaimOrderRunRequest {
            machine: machine.clone(),
        };
        let resp = self
            .authed(self.http.post(url))
            .json(&request)
            .send()
            .await?;
        let page: api::ClaimOrderRunResponse = checked(resp).await?.json().await?;
        Ok(page.run)
    }

    /// `POST /v1/committees/{c}/orders/{name}/runs/{run_id}/complete`.
    pub async fn complete_order_run(
        &self,
        committee: &CommitteeId,
        name: &senate_core::Name,
        run_id: &senate_core::EventId,
        request: &api::CompleteOrderRunRequest,
    ) -> Result<api::CompleteOrderRunResponse, ApiClientError> {
        let _permit = self.short_request().await;
        let run = run_id.to_string();
        let url = self.url(&governance_path(
            committee,
            &["orders", name.as_str(), "runs", &run, "complete"],
        ));
        let resp = self
            .authed(self.http.post(url))
            .json(request)
            .send()
            .await?;
        Ok(checked(resp).await?.json().await?)
    }
}

/// `/v1/committees/{committee}/<segments…>`, each segment percent-encoded.
fn governance_path(committee: &CommitteeId, segments: &[&str]) -> String {
    let mut path = format!("/v1/committees/{}", encode_segment(committee.as_str()));
    for segment in segments {
        path.push('/');
        path.push_str(&encode_segment(segment));
    }
    path
}

/// One URL path segment: unreserved characters as they are, every other
/// byte as `%XX`, so a matter key with `/`, `?`, `#` or `%` stays one
/// segment.
fn encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

async fn checked(resp: Response) -> Result<Response, ApiClientError> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status().as_u16();
    let epoch = epoch_of(resp.headers());
    let text = resp.text().await.unwrap_or_default();
    Err(match serde_json::from_str::<api::ApiError>(&text) {
        Ok(e) => ApiClientError::Api {
            status,
            code: e.code,
            message: e.message,
            epoch,
            candidates: e.candidates,
        },
        Err(_) => ApiClientError::Api {
            status,
            code: "http".into(),
            message: text.chars().take(200).collect(),
            epoch,
            candidates: Vec::new(),
        },
    })
}

/// Resolve a qualified name nearest first: ask each Senate in `levels`
/// (the writer's own first, then the one above, outward) until one answers
/// for it. The writer stands on `committee` in the first Senate only. The
/// answer is the index of the Senate that answered and what it said;
/// [`Resolved::Elsewhere`](api::Resolved::Elsewhere) with the index past
/// the last when none did. There is no central registry: each Senate
/// answers for itself.
pub async fn resolve_outward(
    levels: &[&ApiClient],
    name: &senate_core::Locator,
    committee: Option<&CommitteeId>,
) -> Result<(usize, api::Resolved), ApiClientError> {
    for (i, level) in levels.iter().enumerate() {
        let standing = if i == 0 { committee } else { None };
        match level.resolve(name, standing).await? {
            api::Resolved::Elsewhere => continue,
            found => return Ok((i, found)),
        }
    }
    Ok((levels.len(), api::Resolved::Elsewhere))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn decoding_is_per_event_and_keeps_the_seq() {
        let good = json!({
            "seq": 3, "committee": "refund-v2", "id": "01JB0000000000000000000000",
            "ts": "2026-10-22T01:14:03Z", "kind": "note", "from": "speaker", "body": "b"
        });
        assert!(matches!(decode_event(good), Decoded::Event(e) if e.seq == Seq(3)));
        let bad = json!({"seq": 4, "committee": "refund-v2", "id": "not-a-ulid"});
        let d = decode_event(bad);
        assert_eq!(d.seq(), Some(Seq(4)));
        assert!(matches!(d, Decoded::Undecodable { .. }));
        assert_eq!(decode_event(json!("junk")).seq(), None);
    }

    #[test]
    fn cursor_ahead_is_recognised() {
        let e = ApiClientError::Api {
            status: 409,
            code: CURSOR_AHEAD.into(),
            message: "x".into(),
            epoch: Some("e2".into()),
            candidates: Vec::new(),
        };
        assert!(e.is_cursor_ahead());
        assert_eq!(e.epoch(), Some("e2"));
        assert_eq!(e.ambiguous_candidates(), None);
        let other = ApiClientError::Api {
            status: 409,
            code: "conflict".into(),
            message: "x".into(),
            epoch: None,
            candidates: Vec::new(),
        };
        assert!(!other.is_cursor_ahead());
    }

    #[test]
    fn an_ambiguous_recipient_carries_its_candidates() {
        let candidates: Vec<SenatorName> =
            vec!["claude".parse().unwrap(), "codex".parse().unwrap()];
        let e = ApiClientError::Api {
            status: 409,
            code: api::code::AMBIGUOUS_RECIPIENT.into(),
            message: "bob has several agents here".into(),
            epoch: None,
            candidates: candidates.clone(),
        };
        assert_eq!(e.ambiguous_candidates(), Some(&candidates[..]));
        assert!(!e.is_cursor_ahead());
    }

    mod gzip {
        use std::io::Write as _;
        use std::sync::{Arc, Mutex};

        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        use super::*;

        fn gzip(bytes: &[u8]) -> Vec<u8> {
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(bytes).unwrap();
            encoder.finish().unwrap()
        }

        /// Each request's head, lowercased.
        type Heads = Arc<Mutex<Vec<String>>>;

        /// An HTTP/1.1 server on loopback answering every request with
        /// `status`, `body` and, when given, `Content-Encoding: encoding`.
        async fn serve(
            status: u16,
            body: Vec<u8>,
            encoding: Option<&'static str>,
        ) -> (String, Heads) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let heads = Heads::default();
            let seen = heads.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        return;
                    };
                    let body = body.clone();
                    let seen = seen.clone();
                    tokio::spawn(async move {
                        let mut head = Vec::new();
                        let mut byte = [0u8; 1];
                        while !head.ends_with(b"\r\n\r\n") {
                            if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                                return;
                            }
                            head.push(byte[0]);
                        }
                        let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
                        let length = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .map_or(0, |n| n.trim().parse::<usize>().unwrap());
                        let mut request_body = vec![0u8; length];
                        socket.read_exact(&mut request_body).await.unwrap();
                        seen.lock().unwrap().push(head);
                        let encoding = encoding
                            .map(|e| format!("content-encoding: {e}\r\n"))
                            .unwrap_or_default();
                        let reply = format!(
                            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                             content-length: {}\r\n{encoding}x-senate-epoch: e1\r\n\
                             connection: close\r\n\r\n",
                            body.len()
                        );
                        socket.write_all(reply.as_bytes()).await.unwrap();
                        socket.write_all(&body).await.unwrap();
                        socket.shutdown().await.unwrap();
                    });
                }
            });
            (url, heads)
        }

        fn asked_gzip(head: &str) -> bool {
            head.lines()
                .any(|line| line.starts_with("accept-encoding:") && line.contains("gzip"))
        }

        fn committee() -> CommitteeId {
            CommitteeId::new("refund-v2").unwrap()
        }

        fn page() -> Vec<u8> {
            serde_json::to_vec(&serde_json::json!({
                "events": (1..=20).map(|seq| serde_json::json!({"seq": seq, "body": "x".repeat(100)})).collect::<Vec<_>>(),
                "has_more": true,
            }))
            .unwrap()
        }

        #[test]
        fn gzip_is_asked_for_only_off_this_machine() {
            let asks = |api: ApiClient| api.accept_gzip;
            assert!(asks(ApiClient::new("https://senate.example", "t").unwrap()));
            assert!(asks(ApiClient::new("http://10.0.0.2:8765/", "t").unwrap()));
            assert!(!asks(ApiClient::new("http://127.0.0.1:8765", "t").unwrap()));
            assert!(!asks(ApiClient::new("http://localhost:8765", "t").unwrap()));
            assert!(!asks(ApiClient::new("http://[::1]:8765", "t").unwrap()));
            assert!(!asks(
                ApiClient::in_process("https://senate.example", "t").unwrap()
            ));
        }

        #[tokio::test]
        async fn a_remote_server_is_asked_for_gzip_and_its_page_decoded() {
            let (url, heads) = serve(200, gzip(&page()), Some("gzip")).await;
            let mut api = ApiClient::new(&url, "t").unwrap();
            // As a server elsewhere would be.
            api.accept_gzip = true;
            let page = api.events(&committee(), Seq(0), None).await.unwrap();
            assert_eq!(page.events.len(), 20);
            assert!(page.has_more);
            assert_eq!(page.epoch.as_deref(), Some("e1"));
            assert!(asked_gzip(&heads.lock().unwrap()[0]));
        }

        #[tokio::test]
        async fn loopback_does_not_ask_but_still_decodes() {
            let (url, heads) = serve(200, gzip(&page()), Some("GZIP")).await;
            let api = ApiClient::new(&url, "t").unwrap();
            let page = api.events(&committee(), Seq(0), None).await.unwrap();
            assert_eq!(page.events.len(), 20);
            assert!(!asked_gzip(&heads.lock().unwrap()[0]));
        }

        #[tokio::test]
        async fn a_gzip_error_body_is_read_as_the_api_error() {
            let error = serde_json::to_vec(&api::ApiError {
                code: CURSOR_AHEAD.into(),
                message: "from another epoch".into(),
                candidates: Vec::new(),
                locators: Vec::new(),
            })
            .unwrap();
            let (url, _) = serve(409, gzip(&error), Some("gzip")).await;
            let error = ApiClient::new(&url, "t")
                .unwrap()
                .events(&committee(), Seq(9), None)
                .await
                .unwrap_err();
            assert!(error.is_cursor_ahead(), "{error}");
            assert_eq!(error.epoch(), Some("e1"));
        }

        #[tokio::test]
        async fn a_gzip_bomb_is_refused() {
            let bomb = gzip(&vec![b' '; MAX_GZIP_BODY_BYTES + 1]);
            let (url, _) = serve(200, bomb, Some("gzip")).await;
            let error = ApiClient::new(&url, "t")
                .unwrap()
                .events(&committee(), Seq(0), None)
                .await
                .unwrap_err();
            assert!(matches!(error, ApiClientError::Encoding(_)), "{error}");
            assert!(error.to_string().contains("decompression bomb"), "{error}");
            assert_eq!(error.status(), None);

            let (url, _) = serve(200, b"{}".to_vec(), Some("br")).await;
            let error = ApiClient::new(&url, "t").unwrap().me().await.unwrap_err();
            assert!(error.to_string().contains("unsupported"), "{error}");
        }

        #[tokio::test]
        async fn the_event_stream_never_asks_for_gzip() {
            let (url, heads) = serve(200, Vec::new(), None).await;
            let mut api = ApiClient::new(&url, "t").unwrap();
            api.accept_gzip = true;
            api.event_stream(&committee(), Seq(0), None, false)
                .await
                .unwrap();
            let heads = heads.lock().unwrap();
            assert!(heads[0].contains("accept: text/event-stream"));
            assert!(!asked_gzip(&heads[0]));
        }

        #[tokio::test]
        async fn forward_passes_requests_and_bodies_through_untouched() {
            let packed = gzip(&page());
            let (url, heads) = serve(200, packed.clone(), Some("gzip")).await;
            let mut api = ApiClient::new(&url, "t").unwrap();
            api.accept_gzip = true;
            // The caller's own codings go as given; none are added.
            let mut asked = HeaderMap::new();
            asked.insert(reqwest::header::ACCEPT_ENCODING, "gzip".parse().unwrap());
            let response = api
                .forward(reqwest::Method::GET, "/v1/x", asked, Vec::new())
                .await
                .unwrap();
            assert_eq!(
                response.headers()[reqwest::header::CONTENT_ENCODING],
                "gzip"
            );
            assert_eq!(response.bytes().await.unwrap(), packed);
            let response = api
                .forward(reqwest::Method::GET, "/v1/x", HeaderMap::new(), Vec::new())
                .await
                .unwrap();
            assert_eq!(response.bytes().await.unwrap(), packed);
            let heads = heads.lock().unwrap();
            assert!(asked_gzip(&heads[0]));
            assert!(!asked_gzip(&heads[1]));
        }

        fn request_line(head: &str) -> &str {
            head.lines().next().unwrap_or_default()
        }

        #[tokio::test]
        async fn governance_calls_hit_the_documented_routes() {
            let (url, heads) = serve(200, br#"{"run":null}"#.to_vec(), None).await;
            let api = ApiClient::new(&url, "t").unwrap();
            let machine = senate_core::Name::new("mbp").unwrap();
            assert_eq!(api.claim_order_run(&machine).await.unwrap(), None);
            let (url, more) = serve(204, Vec::new(), None).await;
            let api = ApiClient::new(&url, "t").unwrap();
            let order = senate_core::Name::new("site-sync").unwrap();
            api.delete_order_matter(&committee(), &order, "issue/42?x#y")
                .await
                .unwrap();
            let heads = heads.lock().unwrap();
            assert_eq!(
                request_line(&heads[0]),
                "post /v1/orders/runs/claim http/1.1"
            );
            let more = more.lock().unwrap();
            assert_eq!(
                request_line(&more[0]),
                "delete /v1/committees/refund-v2/orders/site-sync/matters/issue%2f42%3fx%23y http/1.1"
            );
        }

        #[tokio::test]
        async fn proposals_name_their_state_filter() {
            let page = serde_json::json!({
                "committee": "refund-v2", "head": 9, "proposals": []
            });
            let (url, heads) = serve(200, serde_json::to_vec(&page).unwrap(), None).await;
            let api = ApiClient::new(&url, "t").unwrap();
            let got = api
                .proposals(&committee(), api::ProposalStateFilter::All)
                .await
                .unwrap();
            assert_eq!(got.head, Seq(9));
            assert_eq!(
                request_line(&heads.lock().unwrap()[0]),
                "get /v1/committees/refund-v2/proposals?state=all http/1.1"
            );
        }

        #[tokio::test]
        async fn a_dot_segment_matter_is_refused_before_it_is_sent() {
            let (url, heads) = serve(204, Vec::new(), None).await;
            let api = ApiClient::new(&url, "t").unwrap();
            let order = senate_core::Name::new("o").unwrap();
            for matter in [".", ".."] {
                assert!(
                    api.delete_order_matter(&committee(), &order, matter)
                        .await
                        .is_err()
                );
            }
            assert!(heads.lock().unwrap().is_empty());
        }
    }
}
