//! A compute node's way to its control plane's Senate server (protocol v7,
//! `node_api`).
//!
//! The control plane's server listens on loopback only (or in the same
//! process), and its credential never leaves that machine. A node's daemon
//! still needs the Senate: its hooks, MCP tools and committee streams talk
//! to the control plane's. So each of its API requests goes over the
//! node's mutually authenticated connection, one request to a connection:
//! the node writes the request's head ([`ApiHead`]) and its body; the
//! control plane checks the path (`/v1/…` only), leaves out any credential
//! the node sent, sends the request to its server as its own, and writes
//! back the response's head ([`ApiResponseHead`]) and then its body as it
//! comes, a committee's event stream included, until it ends.
//!
//! [`transport`] is the node's side: an in-process transport for the
//! daemon's [`crate::client::ApiClient`], as a hosted Senate's own bridge
//! is, so nothing listens on the node for it.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Semaphore;

use super::{Call, Client, HANDSHAKE, Pipe, Reply, read_message, send};

/// The longest head either side writes.
const MAX_HEAD: usize = 64 * 1024;
/// The largest request body a node sends.
pub(crate) const MAX_BODY: usize = 4 * 1024 * 1024;
/// How long the control plane waits for a request's head and body.
const REQUEST_READ: Duration = Duration::from_secs(30);
/// The most event streams a node keeps open through its control plane at
/// once; another waits for one to end.
pub(crate) const MAX_STREAMS: usize = 64;
/// The most other requests a node has in flight at once; another waits.
pub(crate) const MAX_SHORT: usize = 24;
/// The most connections a node opens at once, within what its control
/// plane admits from one address while their handshakes run.
const MAX_CONNECTING: usize = 8;

/// A request's head, as the node writes it; `body` bytes follow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ApiHead {
    pub method: String,
    /// The path and query: `/v1/…`.
    pub path: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body: usize,
}

/// A response's head, as the control plane writes it; the body follows
/// until the connection ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ApiResponseHead {
    pub status: u16,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
}

/// Headers that belong to one connection, not to the request or response:
/// never passed on.
fn hop_by_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
    )
}

/// A request the control plane will send to its server: a known method,
/// and a path under `/v1/` with nothing that could leave it.
pub(crate) fn check(head: &ApiHead) -> Result<reqwest::Method, String> {
    let method = match head.method.as_str() {
        "GET" => reqwest::Method::GET,
        "POST" => reqwest::Method::POST,
        "PUT" => reqwest::Method::PUT,
        "PATCH" => reqwest::Method::PATCH,
        "DELETE" => reqwest::Method::DELETE,
        "HEAD" => reqwest::Method::HEAD,
        _ => return Err("method not allowed".into()),
    };
    let path = head.path.split('?').next().unwrap_or_default();
    let clean = path.starts_with("/v1/")
        && !path.contains("//")
        && !path.contains('\\')
        && !path.contains('#')
        && !path.split('/').any(|segment| matches!(segment, "." | ".."))
        && !path.to_ascii_lowercase().contains("%2e")
        && !path.to_ascii_lowercase().contains("%2f")
        && head
            .path
            .chars()
            .all(|ch| ch.is_ascii_graphic() && ch != '#');
    if !clean {
        return Err("only the Senate API (/v1/…) is reached this way".into());
    }
    if head.body > MAX_BODY {
        return Err("request body too large".into());
    }
    Ok(method)
}

/// The request's headers, but for a credential and the connection's own.
pub(crate) fn request_headers(head: &ApiHead) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in &head.headers {
        if hop_by_hop(name) || name.eq_ignore_ascii_case("authorization") {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
            reqwest::header::HeaderValue::from_str(value),
        ) {
            headers.append(name, value);
        }
    }
    headers
}

/// A request the control plane read off a node's connection.
pub(crate) struct ApiRequest {
    pub method: reqwest::Method,
    pub path: String,
    pub headers: reqwest::header::HeaderMap,
    pub body: Vec<u8>,
}

/// On the control plane: read one request off `stream` (after its
/// `stream` reply), have `forward` answer it, and write the answer back,
/// the body as it comes, until it ends.
pub(crate) async fn serve<S, F, Fut>(stream: &mut Pipe<S>, forward: F) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(ApiRequest) -> Fut,
    Fut: Future<Output = Result<reqwest::Response, String>>,
{
    let read = async {
        let head: ApiHead = read_message(stream, MAX_HEAD).await?;
        let method = check(&head);
        if head.body > MAX_BODY {
            bail!("request body too large");
        }
        let mut body = vec![0; head.body];
        stream.read_exact(&mut body).await?;
        anyhow::Ok((head, method, body))
    };
    let (head, method, body) = tokio::time::timeout(REQUEST_READ, read)
        .await
        .context("the node's request did not arrive in time")??;
    let response = match method {
        Ok(method) => {
            forward(ApiRequest {
                method,
                headers: request_headers(&head),
                path: head.path,
                body,
            })
            .await
        }
        Err(message) => {
            return refuse(stream, 403, &message).await;
        }
    };
    let mut response = match response {
        Ok(response) => response,
        Err(message) => return refuse(stream, 502, &message).await,
    };
    let headers = response
        .headers()
        .iter()
        .filter(|(name, _)| !hop_by_hop(name.as_str()))
        .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_owned())))
        .collect();
    let head = ApiResponseHead {
        status: response.status().as_u16(),
        headers,
    };
    tokio::time::timeout(HANDSHAKE, send(stream, &head)).await??;
    while let Some(chunk) = response.chunk().await? {
        stream.write_all(&chunk).await?;
        stream.flush().await?;
    }
    stream.shutdown().await?;
    Ok(())
}

/// Answer a request the control plane will not send with `status` and a
/// Senate API error body.
async fn refuse<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut Pipe<S>,
    status: u16,
    message: &str,
) -> anyhow::Result<()> {
    let head = ApiResponseHead {
        status,
        headers: vec![("content-type".into(), "application/json".into())],
    };
    tokio::time::timeout(HANDSHAKE, send(stream, &head)).await??;
    let body = serde_json::json!({ "code": "node_api_refused", "message": message });
    stream.write_all(&serde_json::to_vec(&body)?).await?;
    stream.shutdown().await?;
    Ok(())
}

/// On the node: send `request` on `stream` (accepted for `node_api`) and
/// return the response, its body read as it comes. `permit` is held until
/// the body ends.
pub(crate) async fn exchange<S>(
    mut stream: Pipe<S>,
    request: reqwest::Request,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
) -> anyhow::Result<reqwest::Response>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let body = match request.body() {
        None => Vec::new(),
        Some(body) => body
            .as_bytes()
            .context("a node's API request needs a buffered body")?
            .to_vec(),
    };
    ensure!(body.len() <= MAX_BODY, "request body too large");
    let url = request.url();
    let mut path = url.path().to_owned();
    if let Some(query) = url.query() {
        path.push('?');
        path.push_str(query);
    }
    let head = ApiHead {
        method: request.method().as_str().to_owned(),
        path,
        headers: request
            .headers()
            .iter()
            .filter(|(name, _)| !hop_by_hop(name.as_str()))
            .filter(|(name, _)| *name != reqwest::header::AUTHORIZATION)
            .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_owned())))
            .collect(),
        body: body.len(),
    };
    send(&mut stream, &head).await?;
    stream.write_all(&body).await?;
    stream.flush().await?;
    let reply: ApiResponseHead = read_message(&mut stream, MAX_HEAD)
        .await
        .context("the control plane did not answer the request")?;
    let mut response = http::Response::builder().status(reply.status);
    for (name, value) in &reply.headers {
        response = response.header(name.as_str(), value.as_str());
    }
    let chunks = futures::stream::unfold(
        (stream, permit, false),
        |(mut stream, permit, done)| async move {
            if done {
                return None;
            }
            let mut buffer = vec![0; 16 * 1024];
            match stream.read(&mut buffer).await {
                Ok(0) => None,
                Ok(n) => {
                    buffer.truncate(n);
                    Some((Ok(bytes::Bytes::from(buffer)), (stream, permit, false)))
                }
                Err(error) => Some((Err(error), (stream, permit, true))),
            }
        },
    );
    Ok(response
        .body(reqwest::Body::wrap_stream(chunks))
        .context("the control plane's response head")?
        .into())
}

/// Whether `request` asks for an event stream: it holds its connection.
fn is_stream(request: &reqwest::Request) -> bool {
    request
        .headers()
        .get(reqwest::header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| accept.contains("text/event-stream"))
        || request.url().path().ends_with("/stream")
}

/// The node's daemon's way to its control plane's Senate server, through
/// `client`: each request on a `node_api` connection of its own, at most
/// [`MAX_STREAMS`] event streams and [`MAX_SHORT`] other requests at once
/// (more wait), so the control plane's budget for the node is never
/// exceeded.
pub fn transport(client: Client) -> crate::client::LocalTransport {
    let streams = Arc::new(Semaphore::new(MAX_STREAMS));
    let short = Arc::new(Semaphore::new(MAX_SHORT));
    let connecting = Arc::new(Semaphore::new(MAX_CONNECTING));
    Arc::new(move |request: reqwest::Request| {
        let (client, connecting) = (client.clone(), connecting.clone());
        let slots = if is_stream(&request) {
            streams.clone()
        } else {
            short.clone()
        };
        Box::pin(async move {
            let permit = slots.acquire_owned().await.map_err(std::io::Error::other)?;
            client
                .node_api(request, permit, &connecting)
                .await
                .map_err(|error| std::io::Error::other(format!("{error:#}")))
        })
    })
}

impl Client {
    /// Send one API request to the control plane's Senate server through
    /// `node_api` ([`transport`]).
    pub(crate) async fn node_api(
        &self,
        request: reqwest::Request,
        permit: tokio::sync::OwnedSemaphorePermit,
        connecting: &Semaphore,
    ) -> anyhow::Result<reqwest::Response> {
        let opening = connecting.acquire().await?;
        let (stream, reply) = self.call(Call::NodeApi {}, false, HANDSHAKE).await?;
        drop(opening);
        ensure!(matches!(reply, Reply::Stream), "unexpected remote reply");
        exchange(stream, request, Some(permit)).await
    }
}

impl Client {
    /// One of the node's own requests, served by its control plane
    /// (`node_request`): answered as the control plane's local socket answers
    /// it, or refused (an error carrying [`super::Refused`]).
    pub async fn node_call(
        &self,
        request: &crate::ipc::Request,
        user_verified: bool,
        caller_is_agent: bool,
        timeout: Duration,
    ) -> anyhow::Result<crate::ipc::Reply> {
        let call = Call::NodeRequest {
            request: Box::new(request.clone()),
            user_verified,
            caller_is_agent,
        };
        match self.call(call, false, timeout.max(HANDSHAKE)).await?.1 {
            Reply::App { reply } => Ok(reply),
            _ => bail!("unexpected remote reply"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(method: &str, path: &str) -> ApiHead {
        ApiHead {
            method: method.into(),
            path: path.into(),
            headers: Vec::new(),
            body: 0,
        }
    }

    #[test]
    fn only_the_senate_api_is_reached() {
        assert!(check(&head("GET", "/v1/me")).is_ok());
        assert!(check(&head("POST", "/v1/committees/a/events?after=3")).is_ok());
        for path in [
            "/",
            "/v2/me",
            "/v1/../admin",
            "/v1/%2e%2e/admin",
            "/v1//me",
            "/v1/a/./b",
            "http://evil/v1/me",
            "/v1/me#x",
            "/v1/a b",
        ] {
            assert!(check(&head("GET", path)).is_err(), "{path}");
        }
        assert!(check(&head("CONNECT", "/v1/me")).is_err());
        let mut big = head("POST", "/v1/me");
        big.body = MAX_BODY + 1;
        assert!(check(&big).is_err());
    }

    #[test]
    fn a_credential_and_connection_headers_are_left_out() {
        let mut request = head("GET", "/v1/me");
        request.headers = vec![
            ("Authorization".into(), "Bearer stolen".into()),
            ("Connection".into(), "close".into()),
            ("Accept".into(), "text/event-stream".into()),
            ("X-Senate-Caller-Committee".into(), "senate".into()),
        ];
        let headers = request_headers(&request);
        assert!(headers.get("authorization").is_none());
        assert!(headers.get("connection").is_none());
        assert_eq!(headers["accept"], "text/event-stream");
        assert_eq!(headers["x-senate-caller-committee"], "senate");
    }

    /// The request goes over whole, the credential left out; the response
    /// comes back chunk by chunk as the server sends it, as a stream does.
    #[tokio::test]
    async fn a_request_and_its_streamed_response_pass_through() -> anyhow::Result<()> {
        let (node, hub) = tokio::io::duplex(1024);
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        let (more_tx, more_rx) = tokio::sync::mpsc::channel::<&'static str>(4);
        let server = tokio::spawn(async move {
            let mut hub = Pipe::new(hub);
            serve(&mut hub, |request| async move {
                let _ = seen_tx.send((
                    request.method.clone(),
                    request.path.clone(),
                    request.headers.get("authorization").is_some(),
                    request.body.clone(),
                ));
                let chunks = futures::stream::unfold(more_rx, |mut rx| async move {
                    let next = rx.recv().await?;
                    Some((Ok::<_, std::io::Error>(bytes::Bytes::from(next)), rx))
                });
                let response = http::Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(reqwest::Body::wrap_stream(chunks))
                    .map_err(|e| e.to_string())?;
                Ok(response.into())
            })
            .await
        });
        let request = reqwest::Client::new()
            .post("http://hub/v1/committees/c/events?after=1")
            .bearer_auth("node-secret")
            .body("hello")
            .build()?;
        let mut response = exchange(Pipe::new(node), request, None).await?;
        let (method, path, had_auth, body) = seen_rx.await?;
        assert_eq!(method, reqwest::Method::POST);
        assert_eq!(path, "/v1/committees/c/events?after=1");
        assert!(!had_auth);
        assert_eq!(body, b"hello");
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        more_tx.send("data: 1\n\n").await?;
        assert_eq!(
            response.chunk().await?.as_deref(),
            Some(&b"data: 1\n\n"[..])
        );
        more_tx.send("data: 2\n\n").await?;
        assert_eq!(
            response.chunk().await?.as_deref(),
            Some(&b"data: 2\n\n"[..])
        );
        drop(more_tx);
        assert_eq!(response.chunk().await?, None);
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn a_path_outside_the_api_is_refused_without_reaching_the_server() -> anyhow::Result<()> {
        let (node, hub) = tokio::io::duplex(1024);
        let server = tokio::spawn(async move {
            let mut hub = Pipe::new(hub);
            serve(&mut hub, |_| async {
                Err("must not be reached".to_owned())
            })
            .await
        });
        let request = reqwest::Client::new()
            .get("http://hub/admin/secrets")
            .build()?;
        let response = exchange(Pipe::new(node), request, None).await?;
        assert_eq!(response.status(), 403);
        assert!(response.text().await?.contains("/v1/"));
        server.await??;
        Ok(())
    }
}
