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
//! A control plane that speaks protocol v8 also serves many requests on
//! one connection (`node_api_pool`, [`serve_pooled`]): after each request
//! it writes a [`PooledResponseHead`] that says how long the body is, then
//! the body whole, gzipped when the node asked for that and it saves
//! anything; then it waits for the node's next request. One that also
//! reads gzipped request bodies says so on each response
//! ([`REQ_GZIP_SUPPORTED`]), and the node then sends a large body on that
//! connection gzipped ([`REQ_ENCODING`]). A node sends its
//! requests other than event streams that way, so a burst of them costs one
//! handshake, not one each. An event stream keeps a connection of its own,
//! and a control plane from before v8 gets one connection per request, as
//! it always did.
//!
//! [`transport`] is the node's side: an in-process transport for the
//! daemon's [`crate::client::ApiClient`], as a hosted Senate's own bridge
//! is, so nothing listens on the node for it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use futures::FutureExt;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use super::{
    Call, Client, Closed, HANDSHAKE, Pipe, RemoteStream, Reply, closed_early, pack, read_message,
    send, session,
};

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
/// The largest response body a pooled connection carries: it comes whole.
pub(crate) const MAX_POOLED_BODY: usize = 64 * 1024 * 1024;
/// How long the control plane reads a response's body for a pooled
/// connection, at most.
const POOLED_BODY_READ: Duration = Duration::from_secs(120);
/// How long the control plane keeps a pooled connection with no request.
const POOL_IDLE_SERVED: Duration = Duration::from_secs(120);
/// How long a node keeps a pooled connection idle: well within the
/// control plane's own wait, so it is not closed while being reused.
const POOL_IDLE: Duration = Duration::from_secs(50);
/// The most idle pooled connections a node keeps.
const MAX_POOL_IDLE: usize = 4;
/// The encoding a gzipped body is named by.
const GZIP: &str = "gzip";
/// A pooled request's header, between a node and its control plane only:
/// its body is gzipped (`gzip`). Sent only on a connection whose control
/// plane said it reads that; never passed on to the server.
const REQ_ENCODING: &str = "x-senate-node-req-enc";
/// A pooled response's header, between a control plane and its node only:
/// the control plane reads gzipped request bodies ([`REQ_ENCODING`]). A
/// node from before it leaves an unknown `x-` header be.
const REQ_GZIP_SUPPORTED: &str = "x-senate-node-req-gzip";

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

/// A response's head on a pooled connection: `body` bytes follow, then
/// the connection is ready for the next request. `encoding`: the body is
/// gzipped (`"gzip"`), only when the node asked for that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PooledResponseHead {
    pub status: u16,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    pub body: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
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

/// On the control plane: serve the requests a node sends on `stream`
/// (after its `stream` reply) one after another, each answered by
/// `forward`, until the node closes it or sends nothing for
/// [`POOL_IDLE_SERVED`]. Each response's body is read whole, at most
/// [`MAX_POOLED_BODY`], and gzipped when `gzip` and that saves anything;
/// with `gzip`, each response also says gzipped request bodies are read
/// ([`REQ_GZIP_SUPPORTED`]). A request body gzipped ([`REQ_ENCODING`]) is
/// unpacked, at most [`MAX_BODY`], before it is forwarded.
pub(crate) async fn serve_pooled<S, F, Fut>(
    stream: &mut Pipe<S>,
    gzip: bool,
    forward: F,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Fn(ApiRequest) -> Fut,
    Fut: Future<Output = Result<reqwest::Response, String>>,
{
    loop {
        let head = match tokio::time::timeout(
            POOL_IDLE_SERVED,
            read_message::<ApiHead, _>(stream, MAX_HEAD),
        )
        .await
        {
            Err(_) => return Ok(()),
            Ok(Err(error)) if closed_early(&error) => return Ok(()),
            Ok(Err(error)) => return Err(error),
            Ok(Ok(head)) => head,
        };
        let method = check(&head);
        if head.body > MAX_BODY {
            bail!("request body too large");
        }
        let mut body = vec![0; head.body];
        tokio::time::timeout(REQUEST_READ, stream.read_exact(&mut body))
            .await
            .context("the node's request did not arrive in time")??;
        let (head, body) = unpacked_request(head, body);
        let (status, mut headers, body) = match (method, body) {
            (Err(message), _) => refusal(403, &message)?,
            (Ok(_), Err(message)) => refusal(400, &message)?,
            (Ok(method), Ok(body)) => {
                let request = ApiRequest {
                    method,
                    headers: request_headers(&head),
                    path: head.path,
                    body,
                };
                match forward(request).await {
                    Err(message) => refusal(502, &message)?,
                    Ok(response) => {
                        let status = response.status().as_u16();
                        let headers = response_headers(&response);
                        let body = tokio::time::timeout(POOLED_BODY_READ, whole_body(response))
                            .await
                            .context("the Senate server's response did not end in time")??;
                        (status, headers, body)
                    }
                }
            }
        };
        if gzip {
            headers.push((REQ_GZIP_SUPPORTED.to_owned(), "1".to_owned()));
        }
        let (body, encoding) = match gzip && body.len() >= pack::MIN_PACKED {
            true => match pack::gzip(&body) {
                Ok(packed) if packed.len() < body.len() => (packed, Some(GZIP.to_owned())),
                _ => (body, None),
            },
            false => (body, None),
        };
        let head = PooledResponseHead {
            status,
            headers,
            body: body.len(),
            encoding,
        };
        tokio::time::timeout(HANDSHAKE, send(stream, &head)).await??;
        stream.write_all(&body).await?;
        stream.flush().await?;
    }
}

/// A pooled request's head and body as the node meant them: a body it
/// gzipped ([`REQ_ENCODING`]) unpacked, at most [`MAX_BODY`], and that
/// header taken out. `Err`: the body does not unpack.
fn unpacked_request(mut head: ApiHead, body: Vec<u8>) -> (ApiHead, Result<Vec<u8>, String>) {
    let mut gzipped = false;
    let mut unknown = None;
    head.headers.retain(|(name, value)| {
        if !name.eq_ignore_ascii_case(REQ_ENCODING) {
            return true;
        }
        match value.as_str() {
            GZIP => gzipped = true,
            other => unknown = Some(other.to_owned()),
        }
        false
    });
    let body = match (unknown, gzipped) {
        (Some(other), _) => Err(format!("unknown request body encoding ({other})")),
        (None, true) => pack::gunzip(&body, MAX_BODY)
            .map_err(|error| format!("the gzipped request body did not read: {error}")),
        (None, false) => Ok(body),
    };
    if let Ok(body) = &body {
        head.body = body.len();
    }
    (head, body)
}

/// `body` gzipped for a control plane that reads that, with the head that
/// says so, when it is large enough and that saves anything.
fn packed_request(head: &ApiHead, body: &[u8]) -> Option<(ApiHead, Vec<u8>)> {
    if body.len() < pack::MIN_PACKED {
        return None;
    }
    let packed = pack::gzip(body)
        .ok()
        .filter(|packed| packed.len() < body.len())?;
    let mut head = head.clone();
    head.headers
        .push((REQ_ENCODING.to_owned(), GZIP.to_owned()));
    head.body = packed.len();
    Some((head, packed))
}

/// A response's headers, but for the connection's own.
fn response_headers(response: &reqwest::Response) -> Vec<(String, String)> {
    response
        .headers()
        .iter()
        .filter(|(name, _)| !hop_by_hop(name.as_str()))
        .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_owned())))
        .collect()
}

/// A response's status, headers and whole body, for a pooled connection.
type Whole = (u16, Vec<(String, String)>, Vec<u8>);

/// A refusal's status, headers and Senate API error body.
fn refusal(status: u16, message: &str) -> anyhow::Result<Whole> {
    let body = serde_json::json!({ "code": "node_api_refused", "message": message });
    Ok((
        status,
        vec![("content-type".into(), "application/json".into())],
        serde_json::to_vec(&body)?,
    ))
}

/// `response`'s body whole, at most [`MAX_POOLED_BODY`].
async fn whole_body(mut response: reqwest::Response) -> anyhow::Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            body.len() + chunk.len() <= MAX_POOLED_BODY,
            "the Senate server's response is too large for a pooled connection"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// On the node: send one request (`head`, `body`) on pooled connection
/// `stream` and read its response whole; the connection is then ready for
/// the next. Returns the response, and whether it says the control plane
/// reads gzipped request bodies ([`REQ_GZIP_SUPPORTED`]).
pub(crate) async fn exchange_pooled<S>(
    stream: &mut Pipe<S>,
    head: &ApiHead,
    body: &[u8],
) -> anyhow::Result<(reqwest::Response, bool)>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    send(stream, head).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    let reply: PooledResponseHead = read_message(stream, MAX_HEAD)
        .await
        .context("the control plane did not answer the request")?;
    ensure!(
        reply.body <= MAX_POOLED_BODY,
        "the control plane's response is too large"
    );
    let mut bytes = vec![0; reply.body];
    stream.read_exact(&mut bytes).await?;
    let bytes = match reply.encoding.as_deref() {
        None => bytes,
        Some(GZIP) => pack::gunzip(&bytes, MAX_POOLED_BODY)?,
        Some(other) => bail!("the control plane's response is in an unknown encoding ({other})"),
    };
    let mut response = http::Response::builder().status(reply.status);
    let mut req_gzip = false;
    for (name, value) in &reply.headers {
        if name.eq_ignore_ascii_case(REQ_GZIP_SUPPORTED) {
            req_gzip = true;
            continue;
        }
        response = response.header(name.as_str(), value.as_str());
    }
    let response = response
        .body(reqwest::Body::from(bytes))
        .context("the control plane's response head")?
        .into();
    Ok((response, req_gzip))
}

/// `request`'s head and its buffered body, as a node sends them; any
/// credential is left out.
fn head_of(request: &reqwest::Request) -> anyhow::Result<(ApiHead, Vec<u8>)> {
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
    Ok((head, body))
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
    let (head, body) = head_of(&request)?;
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

/// An idle pooled connection: since when, and whether its control plane
/// said it reads gzipped request bodies.
type Idle = (Instant, RemoteStream, bool);

/// A node's idle pooled connections to its control plane, and whether
/// that control plane is taken for one from before them. Whether a
/// control plane reads gzipped request bodies is learned on each
/// connection, from its first response: a connection made after the
/// control plane was replaced by an older one sends them plain.
#[derive(Default)]
pub(crate) struct Pool {
    idle: Mutex<Vec<Idle>>,
    before_pool: Mutex<Option<Instant>>,
    opened: AtomicUsize,
    #[cfg(test)]
    gzipped: AtomicUsize,
}

impl Pool {
    /// An idle connection still open, the most recent first, and whether
    /// it takes gzipped request bodies.
    fn take(&self) -> Option<(RemoteStream, bool)> {
        let mut idle = super::locked(&self.idle);
        while let Some((since, mut stream, req_gzip)) = idle.pop() {
            if since.elapsed() < POOL_IDLE && still_open(&mut stream) {
                return Some((stream, req_gzip));
            }
        }
        None
    }

    /// Keep `stream` for the next request, if there is room.
    fn put(&self, stream: RemoteStream, req_gzip: bool) {
        let mut idle = super::locked(&self.idle);
        if idle.len() < MAX_POOL_IDLE {
            idle.push((Instant::now(), stream, req_gzip));
        }
    }

    /// `head` and `body` as they go on a connection: gzipped when its
    /// control plane reads that (`req_gzip`) and that saves anything.
    fn outgoing(&self, head: &ApiHead, body: &[u8], req_gzip: bool) -> Option<(ApiHead, Vec<u8>)> {
        let packed = req_gzip.then(|| packed_request(head, body)).flatten();
        #[cfg(test)]
        if packed.is_some() {
            self.gzipped.fetch_add(1, Ordering::Relaxed);
        }
        packed
    }

    /// How many request bodies went gzipped.
    #[cfg(test)]
    pub(crate) fn gzipped(&self) -> usize {
        self.gzipped.load(Ordering::Relaxed)
    }

    fn before_pool(&self) -> bool {
        super::locked(&self.before_pool).is_some_and(|until| Instant::now() < until)
    }

    /// Take the control plane for one from before pooled connections for
    /// a while; it is asked again after (it may have been upgraded).
    fn mark_before_pool(&self) {
        *super::locked(&self.before_pool) = Some(Instant::now() + session::LEGACY_RETRY);
    }

    /// How many pooled connections were opened.
    #[cfg(test)]
    pub(crate) fn opened(&self) -> usize {
        self.opened.load(Ordering::Relaxed)
    }
}

/// Whether an idle connection is still open: nothing is due on it, so
/// anything to read now is the control plane closing it.
fn still_open(stream: &mut RemoteStream) -> bool {
    let mut byte = [0u8; 1];
    stream.read(&mut byte).now_or_never().is_none()
}

/// The node's daemon's way to its control plane's Senate server, through
/// `client`: event streams each on a `node_api` connection of its own,
/// other requests on pooled connections ([`serve_pooled`]) or, to a
/// control plane from before them, each on its own; at most
/// [`MAX_STREAMS`] event streams and [`MAX_SHORT`] other requests at once
/// (more wait), so the control plane's budget for the node is never
/// exceeded.
pub fn transport(client: Client) -> crate::client::LocalTransport {
    pooled_transport(client).0
}

/// [`transport`], and its pool.
pub(crate) fn pooled_transport(client: Client) -> (crate::client::LocalTransport, Arc<Pool>) {
    let streams = Arc::new(Semaphore::new(MAX_STREAMS));
    let short = Arc::new(Semaphore::new(MAX_SHORT));
    let connecting = Arc::new(Semaphore::new(MAX_CONNECTING));
    let pool = Arc::new(Pool::default());
    let pooled = pool.clone();
    let transport: crate::client::LocalTransport = Arc::new(move |request: reqwest::Request| {
        let (client, connecting, pool) = (client.clone(), connecting.clone(), pooled.clone());
        let stream = is_stream(&request);
        let slots = if stream {
            streams.clone()
        } else {
            short.clone()
        };
        Box::pin(async move {
            let permit = slots.acquire_owned().await.map_err(std::io::Error::other)?;
            let response = if stream {
                client.node_api(request, permit, &connecting).await
            } else {
                client
                    .node_api_short(request, permit, &connecting, &pool)
                    .await
            };
            response.map_err(|error| std::io::Error::other(format!("{error:#}")))
        })
    });
    (transport, pool)
}

impl Client {
    /// Send one API request other than an event stream to the control
    /// plane's Senate server on a pooled connection, its response gzipped
    /// when that helps; to a control plane from before them, on one of its
    /// own.
    pub(crate) async fn node_api_short(
        &self,
        request: reqwest::Request,
        permit: tokio::sync::OwnedSemaphorePermit,
        connecting: &Semaphore,
        pool: &Pool,
    ) -> anyhow::Result<reqwest::Response> {
        if pool.before_pool() {
            return self.node_api(request, permit, connecting).await;
        }
        let (head, body) = head_of(&request)?;
        if let Some((mut stream, req_gzip)) = pool.take() {
            let packed = pool.outgoing(&head, &body, req_gzip);
            let (sent_head, sent_body) = match &packed {
                Some((head, body)) => (head, body.as_slice()),
                None => (&head, body.as_slice()),
            };
            match exchange_pooled(&mut stream, sent_head, sent_body).await {
                Ok((response, req_gzip)) => {
                    pool.put(stream, req_gzip);
                    return Ok(response);
                }
                // Lost while idle: a request that may be sent again is,
                // on a new connection; another may have reached the server.
                Err(error) if !matches!(head.method.as_str(), "GET" | "HEAD") => {
                    return Err(error);
                }
                Err(_) => {}
            }
        }
        let opening = connecting.acquire().await?;
        let opened = self
            .call(Call::NodeApiPool { gzip: true }, false, HANDSHAKE)
            .await;
        drop(opening);
        match opened {
            Ok((mut stream, Reply::Stream)) => {
                pool.opened.fetch_add(1, Ordering::Relaxed);
                // Its first request goes plain: the control plane has not
                // said yet whether it reads gzipped bodies.
                let (response, req_gzip) = exchange_pooled(&mut stream, &head, &body).await?;
                pool.put(stream, req_gzip);
                drop(permit);
                Ok(response)
            }
            Ok(_) => bail!("unexpected remote reply"),
            // A control plane from before v8 closes on the call.
            Err(error) if error.is::<Closed>() => {
                pool.mark_before_pool();
                self.node_api(request, permit, connecting).await
            }
            Err(error) => Err(error),
        }
    }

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

    /// On a pooled connection the node's requests go one after another,
    /// each response whole with its length said: a large one gzipped when
    /// the node asked, a small one plain, a refused path answered without
    /// reaching the server and without ending the connection.
    #[tokio::test]
    async fn pooled_requests_share_a_connection_and_large_bodies_are_gzipped() -> anyhow::Result<()>
    {
        let big = serde_json::to_vec(&serde_json::json!({
            "rows": (0..400).map(|i| format!("session {i} of a committee")).collect::<Vec<_>>()
        }))?;
        let (node, hub) = tokio::io::duplex(1 << 20);
        let served = big.clone();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let server = tokio::spawn(async move {
            let mut hub = Pipe::new(hub);
            serve_pooled(&mut hub, true, |request| {
                let (served, seen) = (served.clone(), seen.clone());
                async move {
                    super::super::locked(&seen).push(request.path.clone());
                    let body = if request.path == "/v1/big" {
                        served
                    } else {
                        br#"{"small":true}"#.to_vec()
                    };
                    let response = http::Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(reqwest::Body::from(body))
                        .map_err(|e| e.to_string())?;
                    Ok(response.into())
                }
            })
            .await
        });
        let mut node = Pipe::new(node);
        let http = reqwest::Client::new();
        for _ in 0..2 {
            let (head, body) = head_of(&http.get("http://hub/v1/big").build()?)?;
            send(&mut node, &head).await?;
            node.write_all(&body).await?;
            let reply: PooledResponseHead = read_message(&mut node, MAX_HEAD).await?;
            assert_eq!(reply.encoding.as_deref(), Some(GZIP));
            assert!(
                reply.body * 5 < big.len(),
                "{} vs {}",
                reply.body,
                big.len()
            );
            let mut packed = vec![0; reply.body];
            node.read_exact(&mut packed).await?;
            assert_eq!(pack::gunzip(&packed, MAX_POOLED_BODY)?, big);
        }
        let (head, body) = head_of(&http.post("http://hub/v1/small").body("x").build()?)?;
        let (small, _) = exchange_pooled(&mut node, &head, &body).await?;
        assert_eq!(small.status(), 200);
        assert_eq!(small.text().await?, r#"{"small":true}"#);
        let (head, body) = head_of(&http.get("http://hub/admin").build()?)?;
        let (refused, _) = exchange_pooled(&mut node, &head, &body).await?;
        assert_eq!(refused.status(), 403);
        let (head, body) = head_of(&http.get("http://hub/v1/big").build()?)?;
        let (again, _) = exchange_pooled(&mut node, &head, &body).await?;
        assert_eq!(again.bytes().await?.as_ref(), big.as_slice());
        drop(node);
        server.await??;
        assert_eq!(
            *super::super::locked(&asked),
            ["/v1/big", "/v1/big", "/v1/small", "/v1/big"]
        );
        Ok(())
    }

    /// A control plane that gzips its responses says on each that it reads
    /// gzipped request bodies; the node takes that word out of the
    /// response. A large body then goes gzipped and reaches the server
    /// whole and plain, the word for it left out; one that does not unpack,
    /// or unpacks too large, is refused without ending the connection.
    #[tokio::test]
    async fn a_large_request_body_goes_gzipped_once_the_control_plane_reads_it()
    -> anyhow::Result<()> {
        let (node, hub) = tokio::io::duplex(1 << 20);
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let server = tokio::spawn(async move {
            let mut hub = Pipe::new(hub);
            serve_pooled(&mut hub, true, |request| {
                let seen = seen.clone();
                async move {
                    let enc = request
                        .headers
                        .keys()
                        .any(|name| name.as_str().starts_with("x-senate-node-req"));
                    super::super::locked(&seen).push((request.body.clone(), enc));
                    let response = http::Response::builder()
                        .status(200)
                        .body(reqwest::Body::from("ok"))
                        .map_err(|e| e.to_string())?;
                    Ok(response.into())
                }
            })
            .await
        });
        let mut node = Pipe::new(node);
        let http = reqwest::Client::new();
        // The first request: plain, and the control plane's word.
        let (head, body) = head_of(&http.post("http://hub/v1/me").body("first").build()?)?;
        let (first, req_gzip) = exchange_pooled(&mut node, &head, &body).await?;
        assert!(req_gzip);
        assert!(first.headers().get(REQ_GZIP_SUPPORTED).is_none());
        assert_eq!(first.text().await?, "ok");

        let checkpoint = serde_json::to_vec(&serde_json::json!({
            "progress": "## Done\n- the node tunnel packs its frames\n".repeat(200),
            "decisions": "- gzip, not base64\n".repeat(200),
        }))?;
        let (head, body) = head_of(
            &http
                .post("http://hub/v1/committees/c/checkpoints")
                .body(checkpoint.clone())
                .build()?,
        )?;
        let (packed_head, packed) = packed_request(&head, &body).expect("packs");
        assert!(
            packed.len() * 3 < checkpoint.len(),
            "{} vs {}",
            packed.len(),
            checkpoint.len()
        );
        assert_eq!(packed_head.body, packed.len());
        let (response, _) = exchange_pooled(&mut node, &packed_head, &packed).await?;
        assert_eq!(response.status(), 200);
        // Small: not worth it.
        assert!(packed_request(&head, b"{}").is_none());

        // Not gzip, and gzip past a body's limit: refused, the connection
        // still good.
        let mut junk = packed_head.clone();
        junk.body = 8;
        let (refused, _) = exchange_pooled(&mut node, &junk, b"not gzip").await?;
        assert_eq!(refused.status(), 400);
        let bomb = pack::gzip(&vec![b' '; MAX_BODY + 1])?;
        let mut over = packed_head.clone();
        over.body = bomb.len();
        let (refused, _) = exchange_pooled(&mut node, &over, &bomb).await?;
        assert_eq!(refused.status(), 400);
        let mut unknown = head.clone();
        unknown.headers.push((REQ_ENCODING.into(), "br".into()));
        let (refused, _) = exchange_pooled(&mut node, &unknown, &body).await?;
        assert_eq!(refused.status(), 400);
        let (head, body) = head_of(&http.get("http://hub/v1/me").build()?)?;
        let (last, _) = exchange_pooled(&mut node, &head, &body).await?;
        assert_eq!(last.status(), 200);
        drop(node);
        server.await??;
        let asked = super::super::locked(&asked).clone();
        assert_eq!(asked.len(), 3, "only the good requests reached the server");
        assert_eq!(asked[0], (b"first".to_vec(), false));
        assert_eq!(asked[1], (checkpoint, false));
        assert_eq!(asked[2], (Vec::new(), false));
        Ok(())
    }

    /// A control plane that does not gzip (a node that did not ask) says
    /// nothing of request bodies; a node then sends them plain.
    #[tokio::test]
    async fn no_word_of_gzipped_request_bodies_without_gzip() -> anyhow::Result<()> {
        let (node, hub) = tokio::io::duplex(1 << 16);
        let server = tokio::spawn(async move {
            let mut hub = Pipe::new(hub);
            serve_pooled(&mut hub, false, |_| async {
                let response = http::Response::builder()
                    .status(200)
                    .body(reqwest::Body::from("ok"))
                    .map_err(|e| e.to_string())?;
                Ok(response.into())
            })
            .await
        });
        let mut node = Pipe::new(node);
        let (head, body) = head_of(&reqwest::Client::new().get("http://hub/v1/me").build()?)?;
        let (_, req_gzip) = exchange_pooled(&mut node, &head, &body).await?;
        assert!(!req_gzip);
        let pool = Pool::default();
        assert!(pool.outgoing(&head, &vec![b'a'; 4096], false).is_none());
        assert!(pool.outgoing(&head, &vec![b'a'; 4096], true).is_some());
        assert_eq!(pool.gzipped(), 1);
        drop(node);
        server.await??;
        Ok(())
    }

    /// A node that did not ask for gzip gets every body plain.
    #[tokio::test]
    async fn a_pooled_body_stays_plain_unless_asked() -> anyhow::Result<()> {
        let big = vec![b'a'; 64 * 1024];
        let (node, hub) = tokio::io::duplex(1 << 20);
        let served = big.clone();
        let server = tokio::spawn(async move {
            let mut hub = Pipe::new(hub);
            serve_pooled(&mut hub, false, |_| {
                let served = served.clone();
                async move {
                    let response = http::Response::builder()
                        .status(200)
                        .body(reqwest::Body::from(served))
                        .map_err(|e| e.to_string())?;
                    Ok(response.into())
                }
            })
            .await
        });
        let mut node = Pipe::new(node);
        let (head, body) = head_of(&reqwest::Client::new().get("http://hub/v1/me").build()?)?;
        send(&mut node, &head).await?;
        node.write_all(&body).await?;
        let reply: PooledResponseHead = read_message(&mut node, MAX_HEAD).await?;
        assert_eq!(reply.encoding, None);
        assert_eq!(reply.body, big.len());
        drop(node);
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
