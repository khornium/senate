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
//! A control plane that speaks protocol v12 serves a node's event streams
//! and its own requests ([`Client::node_call`]) on one multiplexed
//! connection (`node_api_mux`, [`serve_mux`]): many streams interleaved in
//! bounded frames, each one's flow bounded by the node's credit, long
//! frames gzipped, kept alive both ways. A node then holds one connection
//! for every committee stream of every agent it runs, not one each, and a
//! listing of every machine's sessions costs one gzipped answer, not a
//! handshake and the whole listing plain.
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
                client.node_api_stream(request, permit, &connecting).await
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
        let timeout = timeout.max(HANDSHAKE);
        // On the multiplexed connection: no handshake, and the answer
        // gzipped; a control plane from before it is asked the old way.
        let asked = tokio::time::timeout(timeout, async {
            let Some(mux) = self.node_mux().await? else {
                return Ok(None);
            };
            let _slot = self.node_mux.calls.acquire().await?;
            mux.call(request, user_verified, caller_is_agent)
                .await
                .map(Some)
        })
        .await
        .context("remote machine connection timed out")??;
        if let Some(reply) = asked {
            return Ok(reply);
        }
        let call = Call::NodeRequest {
            request: Box::new(request.clone()),
            user_verified,
            caller_is_agent,
        };
        match self.call(call, false, timeout).await?.1 {
            Reply::App { reply } => Ok(reply),
            _ => bail!("unexpected remote reply"),
        }
    }
}

// A compute node's multiplexed connection (protocol v12, `node_api_mux`).
//
// After the `stream` reply both sides write frames: a ten-byte header
// (kind, flags, the stream's id and the payload's length, big-endian) and
// the payload. The node opens a stream with `OPEN` (what it is, JSON), its
// body in `DATA` frames and `END`; the control plane answers an API
// request with `HEAD` (an [`ApiResponseHead`]), `DATA` frames as the body
// comes and `END`, and one of the node's own requests with `DATA` frames
// of its [`Reply`] and `END`. `RESET` ends a stream early, from either
// side: the node's when its reader went away, so the control plane drops
// the stream's upstream at once. A data frame carries at most
// [`MUX_CHUNK`] bytes, so a long body never holds the others back, and is
// gzipped (`GZIPPED`) when that saves anything; the control plane sends a
// stream at most [`MUX_WINDOW`] data frames more than the node granted with
// `CREDIT`, so a slow reader costs a bounded buffer and never stalls the
// connection. Each side writes `PING` every [`KEEPALIVE`]; one that hears
// nothing for [`SILENCE_LIMIT`] takes the connection for dead, and every
// stream on it fails, so its reader connects again.

/// The plain bytes a data frame carries at most.
const MUX_CHUNK: usize = 64 * 1024;
/// The longest payload a frame has on the wire: a head, or a chunk.
const MUX_MAX_FRAME: usize = MAX_HEAD + 1024;
/// A frame's header: kind, flags, stream id, payload length.
const MUX_HEADER: usize = 10;
/// How many data frames the control plane sends a stream ahead of the
/// node's credit.
const MUX_WINDOW: u32 = 32;
/// The most streams open at once on one multiplexed connection: a node's
/// event streams, its other requests and its own requests.
pub(crate) const MAX_MUX_STREAMS: usize = MAX_STREAMS + 2 * MAX_SHORT;
/// The frames the control plane reads ahead of its dispatch.
const MUX_READ_AHEAD: usize = 64;
/// A frame's payload is gzipped.
const GZIPPED: u8 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Open = 1,
    Data = 2,
    End = 3,
    Reset = 4,
    Credit = 5,
    Ping = 6,
    Head = 7,
}

impl Kind {
    fn of(byte: u8) -> Option<Self> {
        Some(match byte {
            1 => Self::Open,
            2 => Self::Data,
            3 => Self::End,
            4 => Self::Reset,
            5 => Self::Credit,
            6 => Self::Ping,
            7 => Self::Head,
            _ => return None,
        })
    }
}

/// One frame of a multiplexed connection.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Frame {
    kind: Kind,
    flags: u8,
    id: u32,
    payload: Vec<u8>,
}

impl Frame {
    fn new(kind: Kind, id: u32, payload: Vec<u8>) -> Self {
        Self {
            kind,
            flags: 0,
            id,
            payload,
        }
    }

    /// `chunk` (at most [`MUX_CHUNK`]) as a data frame, gzipped when
    /// `gzip`, it is long enough and that saves anything.
    fn data(id: u32, chunk: &[u8], gzip: bool) -> Self {
        if gzip
            && chunk.len() >= pack::MIN_PACKED
            && let Ok(packed) = deflated(chunk)
            && packed.len() < chunk.len()
        {
            return Self {
                kind: Kind::Data,
                flags: GZIPPED,
                id,
                payload: packed,
            };
        }
        Self::new(Kind::Data, id, chunk.to_vec())
    }

    fn json<T: Serialize>(kind: Kind, id: u32, value: &T) -> anyhow::Result<Self> {
        let payload = serde_json::to_vec(value)?;
        ensure!(payload.len() <= MAX_HEAD, "a stream's head is too large");
        Ok(Self::new(kind, id, payload))
    }

    fn credit(id: u32, granted: u32) -> Self {
        Self::new(Kind::Credit, id, granted.to_be_bytes().to_vec())
    }

    fn reset(id: u32, message: &str) -> Self {
        let message: String = message.chars().take(512).collect();
        Self::new(Kind::Reset, id, message.into_bytes())
    }

    /// Its payload as sent: unpacked, at most [`MUX_CHUNK`].
    fn plain(self) -> anyhow::Result<Vec<u8>> {
        if self.flags & GZIPPED == 0 {
            return Ok(self.payload);
        }
        pack::gunzip(&self.payload, MUX_CHUNK)
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(MUX_HEADER + self.payload.len());
        bytes.push(self.kind as u8);
        bytes.push(self.flags);
        bytes.extend_from_slice(&self.id.to_be_bytes());
        bytes.extend_from_slice(&(self.payload.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&self.payload);
        bytes
    }
}

/// `bytes` gzipped as a data frame carries them: harder than
/// [`pack::gzip`], for a frame is packed once and may cross a slow link.
fn deflated(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(
        Vec::with_capacity(bytes.len() / 4),
        flate2::Compression::default(),
    );
    encoder.write_all(bytes)?;
    Ok(encoder.finish()?)
}

/// The next frame on `reader`.
async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> anyhow::Result<Frame> {
    let mut header = [0u8; MUX_HEADER];
    reader.read_exact(&mut header).await?;
    let kind = Kind::of(header[0]).context("an unknown frame on the node's connection")?;
    let id = u32::from_be_bytes([header[2], header[3], header[4], header[5]]);
    let len = u32::from_be_bytes([header[6], header[7], header[8], header[9]]) as usize;
    ensure!(
        len <= MUX_MAX_FRAME,
        "a frame too large on the node's connection"
    );
    let mut payload = vec![0; len];
    reader.read_exact(&mut payload).await?;
    Ok(Frame {
        kind,
        flags: header[1],
        id,
        payload,
    })
}

/// Write the frames `frames` gives to `writer`, and a `PING` every
/// `keepalive`, until `frames` ends.
async fn write_frames<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut frames: tokio::sync::mpsc::UnboundedReceiver<Frame>,
    keepalive: Duration,
) -> anyhow::Result<()> {
    let mut ping = tokio::time::interval_at(Instant::now() + keepalive, keepalive);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            frame = frames.recv() => {
                let Some(frame) = frame else {
                    let _ = writer.shutdown().await;
                    return Ok(());
                };
                writer.write_all(&frame.encode()).await?;
                // What else is ready goes in the same flush.
                for _ in 0..64 {
                    let Ok(frame) = frames.try_recv() else { break };
                    writer.write_all(&frame.encode()).await?;
                }
                writer.flush().await?;
            }
            _ = ping.tick() => {
                writer.write_all(&Frame::new(Kind::Ping, 0, Vec::new()).encode()).await?;
                writer.flush().await?;
            }
        }
    }
}

/// How often a multiplexed connection says it is alive, and how long a
/// side waits to hear from the other before it takes it for dead.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MuxTiming {
    pub keepalive: Duration,
    pub silence: Duration,
}

impl Default for MuxTiming {
    fn default() -> Self {
        Self {
            keepalive: super::KEEPALIVE,
            silence: super::SILENCE_LIMIT,
        }
    }
}

/// What a node opens a stream for: its head; the body follows in data
/// frames.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum MuxOpen {
    /// A Senate API request, as [`serve`] reads one: its body is the
    /// request's.
    Api { head: ApiHead },
    /// One of the node's own requests, as [`Call::NodeRequest`]: its body
    /// is the request, JSON; the answer a [`Reply`], JSON.
    Call {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        user_verified: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        caller_is_agent: bool,
    },
}

impl MuxOpen {
    /// The longest body the stream may have.
    fn limit(&self) -> usize {
        match self {
            Self::Api { .. } => MAX_BODY,
            Self::Call { .. } => super::MAX_APP_REQUEST,
        }
    }
}

/// On the control plane: one stream of a multiplexed connection, its
/// request whole, answered, its answer written as data frames as far as
/// `credits` allow.
async fn serve_stream<A, AF, C, CF>(
    (id, open, body): (u32, MuxOpen, Vec<u8>),
    credits: Arc<Semaphore>,
    out: tokio::sync::mpsc::UnboundedSender<Frame>,
    gzip: bool,
    (api, call): (&A, &C),
) where
    A: Fn(ApiRequest) -> AF,
    AF: Future<Output = Result<reqwest::Response, String>>,
    C: Fn(crate::ipc::Request, bool, bool) -> CF,
    CF: Future<Output = Reply>,
{
    let sender = MuxSender {
        id,
        credits,
        out,
        gzip,
    };
    let served = match open {
        MuxOpen::Api { head } => sender.api(head, body, api).await,
        MuxOpen::Call {
            user_verified,
            caller_is_agent,
        } => {
            let reply = match serde_json::from_slice::<crate::ipc::Request>(&body) {
                Ok(request) => call(request, user_verified, caller_is_agent).await,
                Err(_) => Reply::Refused {
                    message: "the request did not read".into(),
                },
            };
            sender.reply(&reply).await
        }
    };
    // The node is told, so its stream does not wait on.
    if let Err(error) = served {
        let _ = sender.send(Frame::reset(id, &format!("{error:#}")));
    }
}

/// One stream's way out on the control plane: its frames, as far as the
/// node's credit allows.
struct MuxSender {
    id: u32,
    credits: Arc<Semaphore>,
    out: tokio::sync::mpsc::UnboundedSender<Frame>,
    gzip: bool,
}

impl MuxSender {
    fn send(&self, frame: Frame) -> anyhow::Result<()> {
        self.out
            .send(frame)
            .map_err(|_| anyhow::anyhow!("the node's connection is closed"))
    }

    /// `bytes` as data frames, each when the node has granted it.
    async fn data(&self, bytes: &[u8]) -> anyhow::Result<()> {
        for chunk in bytes.chunks(MUX_CHUNK) {
            self.credits.acquire().await?.forget();
            self.send(Frame::data(self.id, chunk, self.gzip))?;
        }
        Ok(())
    }

    async fn reply(&self, reply: &Reply) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec(reply)?;
        if bytes.len() >= super::MAX_REPLY {
            return self.send(Frame::reset(self.id, "the reply is too large"));
        }
        self.data(&bytes).await?;
        self.send(Frame::new(Kind::End, self.id, Vec::new()))
    }

    async fn whole(
        &self,
        status: u16,
        headers: Vec<(String, String)>,
        body: &[u8],
    ) -> anyhow::Result<()> {
        self.send(Frame::json(
            Kind::Head,
            self.id,
            &ApiResponseHead { status, headers },
        )?)?;
        self.data(body).await?;
        self.send(Frame::new(Kind::End, self.id, Vec::new()))
    }

    /// A Senate API request sent on by `api`, as [`serve`] does: its
    /// response's head, then its body as it comes (an event stream's each
    /// time some comes, another's in whole chunks).
    async fn api<A, AF>(&self, head: ApiHead, body: Vec<u8>, api: &A) -> anyhow::Result<()>
    where
        A: Fn(ApiRequest) -> AF,
        AF: Future<Output = Result<reqwest::Response, String>>,
    {
        let method = match check(&head) {
            Ok(method) => method,
            Err(message) => {
                let (status, headers, body) = refusal(403, &message)?;
                return self.whole(status, headers, &body).await;
            }
        };
        let request = ApiRequest {
            method,
            headers: request_headers(&head),
            path: head.path,
            body,
        };
        let mut response = match api(request).await {
            Ok(response) => response,
            Err(message) => {
                let (status, headers, body) = refusal(502, &message)?;
                return self.whole(status, headers, &body).await;
            }
        };
        let streamed = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|kind| kind.contains("text/event-stream"));
        let head = ApiResponseHead {
            status: response.status().as_u16(),
            headers: response_headers(&response),
        };
        self.send(Frame::json(Kind::Head, self.id, &head)?)?;
        let mut pending = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    pending.extend_from_slice(&chunk);
                    if streamed || pending.len() >= MUX_CHUNK {
                        let whole = if streamed {
                            pending.len()
                        } else {
                            pending.len() - pending.len() % MUX_CHUNK
                        };
                        self.data(&pending[..whole]).await?;
                        pending.drain(..whole);
                    }
                }
                Ok(None) => {
                    self.data(&pending).await?;
                    return self.send(Frame::new(Kind::End, self.id, Vec::new()));
                }
                Err(error) => return self.send(Frame::reset(self.id, &error.to_string())),
            }
        }
    }
}

/// A stream the control plane is still reading the request of.
struct Opening {
    open: MuxOpen,
    body: Vec<u8>,
}

/// On the control plane: serve a node's multiplexed connection (after its
/// `stream` reply) until it closes, falls silent for `timing.silence`, or
/// breaks the protocol: each API request answered by `api`, each of its own
/// by `call`, every stream at once, at most [`MAX_MUX_STREAMS`]. A stream
/// the node resets is dropped at once, its upstream with it.
pub(super) async fn serve_mux<S, A, AF, C, CF>(
    stream: Pipe<S>,
    gzip: bool,
    timing: MuxTiming,
    api: A,
    call: C,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    A: Fn(ApiRequest) -> AF,
    AF: Future<Output = Result<reqwest::Response, String>>,
    C: Fn(crate::ipc::Request, bool, bool) -> CF,
    CF: Future<Output = Reply>,
{
    let (mut reader, writer) = tokio::io::split(stream);
    let (out, frames_out) = tokio::sync::mpsc::unbounded_channel();
    let (frames_in, mut incoming) = tokio::sync::mpsc::channel(MUX_READ_AHEAD);
    let reading = async move {
        loop {
            let frame = match tokio::time::timeout(timing.silence, read_frame(&mut reader)).await {
                Err(_) => {
                    tracing::warn!(target: super::telemetry::TARGET, "node mux silent; closing it");
                    return Ok(());
                }
                Ok(Err(error)) if closed_early(&error) => return Ok(()),
                Ok(Err(error)) => return Err(error),
                Ok(Ok(frame)) => frame,
            };
            if frames_in.send(frame).await.is_err() {
                return Ok(());
            }
        }
    };
    let writing = write_frames(writer, frames_out, timing.keepalive);
    let dispatching = async {
        let mut opening: std::collections::HashMap<u32, Opening> = Default::default();
        // A stream being answered: how to drop it when the node resets it
        // (`None`: it runs to its end, its answer dropped), and its credit.
        let mut live: std::collections::HashMap<
            u32,
            (Option<futures::future::AbortHandle>, Arc<Semaphore>),
        > = Default::default();
        let mut tasks = futures::stream::FuturesUnordered::new();
        loop {
            let frame = tokio::select! {
                frame = incoming.recv() => match frame {
                    Some(frame) => frame,
                    None => return Ok(()),
                },
                Some(id) = futures::StreamExt::next(&mut tasks), if !tasks.is_empty() => {
                    live.remove(&id);
                    continue;
                }
            };
            let id = frame.id;
            match frame.kind {
                Kind::Ping => {}
                Kind::Head => bail!("the node sent a response head"),
                Kind::Open => {
                    ensure!(
                        !opening.contains_key(&id) && !live.contains_key(&id),
                        "the node opened stream {id} twice"
                    );
                    if opening.len() + tasks.len() >= MAX_MUX_STREAMS {
                        let _ = out.send(Frame::reset(id, "too many streams at once"));
                        continue;
                    }
                    match serde_json::from_slice::<MuxOpen>(&frame.payload) {
                        Ok(open) => {
                            opening.insert(
                                id,
                                Opening {
                                    open,
                                    body: Vec::new(),
                                },
                            );
                        }
                        Err(_) => {
                            let _ = out.send(Frame::reset(id, "the stream's head did not read"));
                        }
                    }
                }
                Kind::Data => {
                    let Some(stream) = opening.get_mut(&id) else {
                        continue;
                    };
                    let limit = stream.open.limit();
                    match frame.plain() {
                        Ok(bytes) if stream.body.len() + bytes.len() <= limit => {
                            stream.body.extend_from_slice(&bytes);
                        }
                        _ => {
                            opening.remove(&id);
                            let _ = out.send(Frame::reset(
                                id,
                                "the request body is too large or does not read",
                            ));
                        }
                    }
                }
                Kind::End => {
                    let Some(Opening { open, body }) = opening.remove(&id) else {
                        continue;
                    };
                    // Only a read is dropped midway when the node resets
                    // it: anything else (a post, a spawn) runs to its end,
                    // as it does when a connection of its own closes.
                    let droppable = matches!(
                        &open,
                        MuxOpen::Api { head } if matches!(head.method.as_str(), "GET" | "HEAD")
                    );
                    let credits = Arc::new(Semaphore::new(MUX_WINDOW as usize));
                    let (abort, registration) = futures::future::AbortHandle::new_pair();
                    let task = serve_stream(
                        (id, open, body),
                        credits.clone(),
                        out.clone(),
                        gzip,
                        (&api, &call),
                    );
                    tasks.push(futures::FutureExt::map(
                        futures::future::Abortable::new(task, registration),
                        move |_| id,
                    ));
                    live.insert(id, (droppable.then_some(abort), credits));
                }
                Kind::Reset => {
                    opening.remove(&id);
                    match live.remove(&id) {
                        Some((Some(abort), _)) => abort.abort(),
                        // Its answer has nowhere to go: it ends unsent.
                        Some((None, credits)) => credits.close(),
                        None => {}
                    }
                }
                Kind::Credit => {
                    let granted = <[u8; 4]>::try_from(frame.payload.as_slice())
                        .map(u32::from_be_bytes)
                        .unwrap_or_default();
                    if let Some((_, credits)) = live.get(&id) {
                        credits.add_permits(granted.min(MUX_WINDOW) as usize);
                    }
                }
            }
        }
    };
    tokio::select! {
        result = reading => result,
        result = writing => result,
        result = dispatching => result,
    }
}

/// What reaches one of the node's streams.
#[derive(Debug)]
enum Incoming {
    Head(ApiResponseHead),
    Data(bytes::Bytes),
    End,
    Reset(String),
}

/// A multiplexed connection's state the node's reader shares.
#[derive(Default)]
struct MuxShared {
    streams: Mutex<std::collections::HashMap<u32, tokio::sync::mpsc::Sender<Incoming>>>,
    dead: std::sync::atomic::AtomicBool,
    writer: Mutex<Option<tokio::task::AbortHandle>>,
}

impl MuxShared {
    /// The connection is lost: every stream on it fails.
    fn lose(&self) {
        self.dead.store(true, Ordering::Release);
        super::locked(&self.streams).clear();
        if let Some(writer) = super::locked(&self.writer).take() {
            writer.abort();
        }
    }
}

struct MuxInner {
    out: tokio::sync::mpsc::UnboundedSender<Frame>,
    shared: Arc<MuxShared>,
    next: std::sync::atomic::AtomicU32,
    gzip: bool,
    reader: tokio::task::AbortHandle,
}

impl Drop for MuxInner {
    fn drop(&mut self) {
        // The writer ends when `out` is dropped, closing the connection.
        self.reader.abort();
    }
}

/// The node's side of a multiplexed connection to its control plane:
/// cheap to clone, every clone the same connection.
#[derive(Clone)]
pub(crate) struct Mux {
    inner: Arc<MuxInner>,
}

/// The node's multiplexed connection was lost.
fn mux_lost() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::ConnectionAborted,
        "the connection to the control plane was lost",
    )
}

impl Mux {
    /// Run the node's side of a multiplexed connection on `stream`, after
    /// the control plane's `stream` reply.
    pub(crate) fn start<S>(stream: Pipe<S>, gzip: bool, timing: MuxTiming) -> Self
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (mut reader, writer) = tokio::io::split(stream);
        let (out, frames) = tokio::sync::mpsc::unbounded_channel();
        let shared = Arc::new(MuxShared::default());
        let lost = shared.clone();
        let writing = tokio::spawn(async move {
            if let Err(error) = write_frames(writer, frames, timing.keepalive).await {
                tracing::debug!(target: super::telemetry::TARGET, error = %format!("{error:#}"), "node mux write failed");
            }
            lost.lose();
        });
        *super::locked(&shared.writer) = Some(writing.abort_handle());
        let (state, weak) = (shared.clone(), out.downgrade());
        let reading = tokio::spawn(async move {
            let ended = loop {
                match tokio::time::timeout(timing.silence, read_frame(&mut reader)).await {
                    Err(_) => break anyhow::anyhow!("the control plane fell silent"),
                    Ok(Err(error)) => break error,
                    Ok(Ok(frame)) => {
                        if let Err(error) = deliver(&state, &weak, frame) {
                            break error;
                        }
                    }
                }
            };
            tracing::info!(target: super::telemetry::TARGET, reason = %format!("{ended:#}"), "node mux lost");
            state.lose();
        });
        Self {
            inner: Arc::new(MuxInner {
                out,
                shared,
                next: std::sync::atomic::AtomicU32::new(1),
                gzip,
                reader: reading.abort_handle(),
            }),
        }
    }

    /// Whether the connection still works.
    pub(crate) fn alive(&self) -> bool {
        !self.inner.shared.dead.load(Ordering::Acquire) && !self.inner.out.is_closed()
    }

    /// Open a stream: `open`, then `body`.
    fn open(&self, open: &MuxOpen, body: &[u8]) -> anyhow::Result<MuxStream> {
        ensure!(self.alive(), mux_lost());
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = tokio::sync::mpsc::channel(MUX_WINDOW as usize + 2);
        super::locked(&self.inner.shared.streams).insert(id, tx);
        let stream = MuxStream {
            id,
            rx,
            mux: self.inner.clone(),
            ended: false,
            consumed: 0,
        };
        let mut frames = vec![Frame::json(Kind::Open, id, open)?];
        frames.extend(
            body.chunks(MUX_CHUNK)
                .map(|chunk| Frame::data(id, chunk, self.inner.gzip)),
        );
        frames.push(Frame::new(Kind::End, id, Vec::new()));
        for frame in frames {
            self.inner.out.send(frame).map_err(|_| mux_lost())?;
        }
        Ok(stream)
    }

    /// Send `request` to the control plane's Senate server and return its
    /// response, the body read as it comes; `permit` is held until it ends
    /// or is dropped, and dropping the body resets the stream.
    pub(crate) async fn api(
        &self,
        request: reqwest::Request,
        permit: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> anyhow::Result<reqwest::Response> {
        let (head, body) = head_of(&request)?;
        let mut stream = self.open(&MuxOpen::Api { head }, &body)?;
        let reply = match stream.next().await? {
            Incoming::Head(head) => head,
            _ => bail!("the control plane did not answer the request"),
        };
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
                match stream.next().await {
                    Ok(Incoming::Data(bytes)) => Some((Ok(bytes), (stream, permit, false))),
                    Ok(Incoming::End) => None,
                    Ok(_) => Some((
                        Err(std::io::Error::other("a second head on one stream")),
                        (stream, permit, true),
                    )),
                    Err(error) => Some((Err(error), (stream, permit, true))),
                }
            },
        );
        Ok(response
            .body(reqwest::Body::wrap_stream(chunks))
            .context("the control plane's response head")?
            .into())
    }

    /// One of the node's own requests, as [`Client::node_call`] sends it.
    pub(crate) async fn call(
        &self,
        request: &crate::ipc::Request,
        user_verified: bool,
        caller_is_agent: bool,
    ) -> anyhow::Result<crate::ipc::Reply> {
        let body = serde_json::to_vec(request)?;
        ensure!(body.len() <= super::MAX_APP_REQUEST, "request too large");
        let open = MuxOpen::Call {
            user_verified,
            caller_is_agent,
        };
        let mut stream = self.open(&open, &body)?;
        let mut bytes = Vec::new();
        loop {
            match stream.next().await? {
                Incoming::Data(chunk) => {
                    ensure!(
                        bytes.len() + chunk.len() <= super::MAX_REPLY,
                        "the control plane's reply is too large"
                    );
                    bytes.extend_from_slice(&chunk);
                }
                Incoming::End => break,
                _ => bail!("unexpected remote reply"),
            }
        }
        match serde_json::from_slice(&bytes)? {
            Reply::App { reply } => Ok(reply),
            Reply::Refused { message } => Err(super::refused(&message).into()),
            _ => bail!("unexpected remote reply"),
        }
    }

    /// How many streams are open on it.
    #[cfg(test)]
    fn open_streams(&self) -> usize {
        super::locked(&self.inner.shared.streams).len()
    }
}

/// One frame from the control plane to its stream, on the node.
fn deliver(
    shared: &MuxShared,
    out: &tokio::sync::mpsc::WeakUnboundedSender<Frame>,
    frame: Frame,
) -> anyhow::Result<()> {
    let id = frame.id;
    let (incoming, last) = match frame.kind {
        Kind::Ping => return Ok(()),
        Kind::Open | Kind::Credit => bail!("the control plane opened a stream"),
        Kind::Head => (
            Incoming::Head(serde_json::from_slice(&frame.payload)?),
            false,
        ),
        Kind::Data => (Incoming::Data(frame.plain()?.into()), false),
        Kind::End => (Incoming::End, true),
        Kind::Reset => (
            Incoming::Reset(String::from_utf8_lossy(&frame.payload).into_owned()),
            true,
        ),
    };
    let mut streams = super::locked(&shared.streams);
    let Some(stream) = streams.get(&id) else {
        return Ok(());
    };
    match stream.try_send(incoming) {
        Ok(()) if !last => {}
        Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
            streams.remove(&id);
        }
        // Past what the node granted: the stream ends.
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
            streams.remove(&id);
            if let Some(out) = out.upgrade() {
                let _ = out.send(Frame::reset(id, "past the granted window"));
            }
        }
    }
    Ok(())
}

/// One of the node's streams on a multiplexed connection: dropped before
/// its end, it resets the stream, so the control plane drops its side.
struct MuxStream {
    id: u32,
    rx: tokio::sync::mpsc::Receiver<Incoming>,
    mux: Arc<MuxInner>,
    ended: bool,
    consumed: u32,
}

impl MuxStream {
    /// What comes next on the stream: a reset or a lost connection is an
    /// error.
    async fn next(&mut self) -> std::io::Result<Incoming> {
        let Some(incoming) = self.rx.recv().await else {
            self.ended = true;
            return Err(mux_lost());
        };
        match &incoming {
            Incoming::Data(_) => {
                self.consumed += 1;
                if self.consumed >= MUX_WINDOW / 2 {
                    let _ = self.mux.out.send(Frame::credit(self.id, self.consumed));
                    self.consumed = 0;
                }
            }
            Incoming::End => self.ended = true,
            Incoming::Reset(message) => {
                self.ended = true;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    format!("the control plane ended the stream: {message}"),
                ));
            }
            Incoming::Head(_) => {}
        }
        Ok(incoming)
    }
}

impl Drop for MuxStream {
    fn drop(&mut self) {
        if !self.ended {
            super::locked(&self.mux.shared.streams).remove(&self.id);
            let _ = self.mux.out.send(Frame::reset(self.id, "cancelled"));
        }
    }
}

/// A node's multiplexed connection to its control plane, opened when first
/// needed and again when lost, and whether the control plane is taken for
/// one from before it (protocol v12). One that answered it once in this
/// process is not taken for an older one when a later call closes
/// unanswered: that is the connection's failure.
pub(crate) struct MuxSlot {
    conn: tokio::sync::Mutex<Option<Mux>>,
    before_mux: Mutex<Option<Instant>>,
    proven: std::sync::atomic::AtomicBool,
    opened: AtomicUsize,
    /// The node's own requests in flight at once on it.
    calls: Arc<Semaphore>,
}

impl Default for MuxSlot {
    fn default() -> Self {
        Self {
            conn: tokio::sync::Mutex::default(),
            before_mux: Mutex::default(),
            proven: Default::default(),
            opened: AtomicUsize::new(0),
            calls: Arc::new(Semaphore::new(MAX_SHORT)),
        }
    }
}

impl MuxSlot {
    fn before_mux(&self) -> bool {
        super::locked(&self.before_mux).is_some_and(|until| Instant::now() < until)
    }

    /// The live connection, or one `open` makes; `None`: a control plane
    /// from before it, to be asked the old way. Only one is opened at
    /// once: a burst of streams after a reconnect waits for it.
    pub(crate) async fn get<F, Fut>(&self, open: F) -> anyhow::Result<Option<Mux>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<Mux>>,
    {
        if self.before_mux() {
            return Ok(None);
        }
        let mut conn = self.conn.lock().await;
        if let Some(mux) = conn.as_ref().filter(|mux| mux.alive()) {
            return Ok(Some(mux.clone()));
        }
        *conn = None;
        if self.before_mux() {
            return Ok(None);
        }
        match open().await {
            Ok(mux) => {
                self.proven.store(true, Ordering::Release);
                self.opened.fetch_add(1, Ordering::Relaxed);
                *conn = Some(mux.clone());
                Ok(Some(mux))
            }
            Err(error) if error.is::<Closed>() && self.proven.load(Ordering::Acquire) => {
                tracing::warn!(target: super::telemetry::TARGET, mode = "v12", "remote peer closed a call unanswered; keeping its protocol");
                Ok(None)
            }
            Err(error) if error.is::<Closed>() => {
                tracing::warn!(target: super::telemetry::TARGET, mode = "v11", "remote peer downgraded");
                *super::locked(&self.before_mux) = Some(Instant::now() + session::LEGACY_RETRY);
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// How many multiplexed connections were opened.
    #[cfg(test)]
    pub(crate) fn opened(&self) -> usize {
        self.opened.load(Ordering::Relaxed)
    }
}

impl Client {
    /// The node's multiplexed connection to its control plane; `None`: one
    /// from before it.
    async fn node_mux(&self) -> anyhow::Result<Option<Mux>> {
        self.node_mux
            .get(|| async {
                let (stream, reply) = self
                    .call(Call::NodeApiMux { gzip: true }, false, HANDSHAKE)
                    .await?;
                ensure!(matches!(reply, Reply::Stream), "unexpected remote reply");
                Ok(Mux::start(stream, true, MuxTiming::default()))
            })
            .await
    }

    /// An event stream on the node's multiplexed connection, or on a
    /// connection of its own for a control plane from before it.
    pub(crate) async fn node_api_stream(
        &self,
        request: reqwest::Request,
        permit: tokio::sync::OwnedSemaphorePermit,
        connecting: &Semaphore,
    ) -> anyhow::Result<reqwest::Response> {
        if let Some(mux) = self.node_mux().await? {
            return mux.api(request, Some(permit)).await;
        }
        self.node_api(request, permit, connecting).await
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

    // ---- The multiplexed connection (protocol v12) ----

    /// Counts what is read off the wrapped connection.
    struct Counted<S> {
        inner: S,
        read: Arc<AtomicUsize>,
    }

    impl<S: AsyncRead + Unpin> AsyncRead for Counted<S> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let before = buf.filled().len();
            let polled = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
            self.read
                .fetch_add(buf.filled().len() - before, Ordering::SeqCst);
            polled
        }
    }

    impl<S: AsyncWrite + Unpin> AsyncWrite for Counted<S> {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
        }
        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    /// Counts the upstream event streams the control plane holds open.
    struct Upstream(Arc<AtomicUsize>);

    impl Upstream {
        fn new(live: &Arc<AtomicUsize>) -> Self {
            live.fetch_add(1, Ordering::SeqCst);
            Self(live.clone())
        }
    }

    impl Drop for Upstream {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    async fn within<F: Future>(what: &str, future: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(5), future)
            .await
            .unwrap_or_else(|_| panic!("timed out: {what}"))
    }

    async fn until(what: &str, ok: impl Fn() -> bool) {
        within(what, async {
            while !ok() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
    }

    /// An event stream whose upstream is counted in `live`: an event that
    /// names its path, then nothing until it is dropped.
    fn event_stream(path: &str, live: &Arc<AtomicUsize>) -> Result<reqwest::Response, String> {
        let guard = Upstream::new(live);
        let first = bytes::Bytes::from(format!("data: {path}\n\n"));
        let body = futures::StreamExt::map(
            futures::StreamExt::chain(
                futures::stream::once(async move { Ok::<_, std::io::Error>(first) }),
                futures::stream::pending(),
            ),
            move |chunk| {
                let _held = &guard;
                chunk
            },
        );
        let response = http::Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .body(reqwest::Body::wrap_stream(body))
            .map_err(|e| e.to_string())?;
        Ok(response.into())
    }

    /// A control plane's listener whose every connection is served as a
    /// multiplexed one: `api` and `call` answer, every accepted TCP
    /// connection counted.
    async fn mux_listener<A, AF, C, CF>(api: A, call: C) -> (std::net::SocketAddr, Arc<AtomicUsize>)
    where
        A: Fn(ApiRequest) -> AF + Clone + Send + Sync + 'static,
        AF: Future<Output = Result<reqwest::Response, String>> + Send,
        C: Fn(crate::ipc::Request, bool, bool) -> CF + Clone + Send + Sync + 'static,
        CF: Future<Output = Reply> + Send,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = accepted.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                let (api, call) = (api.clone(), call.clone());
                tokio::spawn(async move {
                    let _ =
                        serve_mux(Pipe::new(socket), true, MuxTiming::default(), api, call).await;
                });
            }
        });
        (at, accepted)
    }

    fn no_call(_: crate::ipc::Request, _: bool, _: bool) -> std::future::Ready<Reply> {
        std::future::ready(Reply::Refused {
            message: "no calls here".into(),
        })
    }

    fn stream_request(i: usize) -> reqwest::Request {
        reqwest::Client::new()
            .get(format!(
                "http://studio.node.invalid/v1/committees/c{i}/stream?senator=a{i}"
            ))
            .header("accept", "text/event-stream")
            .bearer_auth("never-sent")
            .build()
            .unwrap()
    }

    /// Twenty agents' committee streams go over one TCP connection, each
    /// with its own events; one dropped on the node ends its upstream on
    /// the control plane at once, the others still open.
    #[tokio::test]
    async fn twenty_event_streams_share_one_connection_and_a_dropped_one_ends_upstream()
    -> anyhow::Result<()> {
        let live = Arc::new(AtomicUsize::new(0));
        let upstreams = live.clone();
        let (at, accepted) = mux_listener(
            move |request: ApiRequest| {
                let live = upstreams.clone();
                async move {
                    assert!(request.headers.get("authorization").is_none());
                    event_stream(&request.path, &live)
                }
            },
            no_call,
        )
        .await;
        let mux = Mux::start(
            Pipe::new(tokio::net::TcpStream::connect(at).await?),
            true,
            MuxTiming::default(),
        );
        let mut streams = within(
            "twenty streams",
            futures::future::try_join_all((0..20).map(|i| mux.api(stream_request(i), None))),
        )
        .await?;
        for (i, response) in streams.iter_mut().enumerate() {
            assert_eq!(response.status(), 200);
            assert_eq!(response.headers()["content-type"], "text/event-stream");
            let event = within("an event", response.chunk()).await?;
            assert_eq!(
                event.as_deref(),
                Some(format!("data: /v1/committees/c{i}/stream?senator=a{i}\n\n").as_bytes())
            );
        }
        assert_eq!(accepted.load(Ordering::SeqCst), 1, "one TCP connection");
        assert_eq!(live.load(Ordering::SeqCst), 20);
        assert_eq!(mux.open_streams(), 20);

        let started = std::time::Instant::now();
        drop(streams.remove(7));
        until("the dropped stream's upstream to end", || {
            live.load(Ordering::SeqCst) == 19
        })
        .await;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(mux.open_streams(), 19);
        // A new stream still goes over the same connection.
        let mut again = within("another stream", mux.api(stream_request(42), None)).await?;
        assert!(within("its event", again.chunk()).await?.is_some());
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
        drop(streams);
        drop(again);
        until("every upstream to end", || live.load(Ordering::SeqCst) == 0).await;
        Ok(())
    }

    /// A listing of every machine's sessions, repetitive: `rows`
    /// sessions, each its own short ids, the rest alike.
    fn repetitive_listing(rows: usize) -> crate::ipc::Reply {
        let sessions: Vec<_> = (0..rows)
            .map(|i| {
                serde_json::json!({
                    "host_id": format!("01JF{i:022}"),
                    "session_id": format!("session-{i:06}"),
                    "primary": format!("claude-{i:06}"),
                    "alias": format!("worker-{i}"),
                    "committee": "senate",
                    "runtime": "claude",
                    "state": "running",
                    "dir": format!("/Users/someone/.senate/worktrees/senate/branch-{i}"),
                    "tty": format!("/dev/ttys{:03}", i % 1000),
                    "title": "Working on the committee's current task in its worktree",
                    "attention_tier": "idle",
                    "machine": "changeling",
                    "branch": format!("feat/perf-node-bandwidth-{i}"),
                    "model": { "name": "claude-opus-5-5", "effort": "high", "context": "1m" },
                    "delivery": { "mode": "push", "queued": 0 },
                    "host_health": { "state": "healthy", "checked_at": "2026-12-15T12:00:00Z" },
                    "summary": "Reading the committee's log, then the code it names, \
                        before the change the chair asked for; tests and a checkpoint follow \
                        once the change builds and its checks pass on this machine.",
                })
            })
            .collect();
        crate::ipc::Reply::ok(&serde_json::json!({ "sessions": sessions }))
    }

    /// A listing as a busy cluster's is: `rows` sessions, each with its own
    /// random UUIDs and microsecond timestamps, which do not compress.
    fn realistic_listing(rows: usize) -> crate::ipc::Reply {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            seed
        };
        let mut uuid = || {
            let (a, b) = (random(), random());
            format!(
                "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
                a >> 32,
                (a >> 16) & 0xffff,
                a & 0xffff,
                b >> 48,
                b & 0xffff_ffff_ffff
            )
        };
        let sessions: Vec<_> = (0..rows)
            .map(|i| {
                let ulid: String = format!("{:016x}{:016x}", 0x0193_0000_0000_0000_u64 + i as u64, i * 7919)
                    .chars()
                    .take(26)
                    .collect();
                let (session, senator) = (uuid(), uuid());
                serde_json::json!({
                    "attention_tier": "idle",
                    "host_id": ulid.to_uppercase(),
                    "session_id": session,
                    "primary": format!("claude-{senator}"),
                    "alias": format!("worker-{i}"),
                    "committee": "senate",
                    "runtime": "claude",
                    "working": i % 3 == 0,
                    "last_activity": format!("2026-12-15T{:02}:{:02}:{:02}.{:06}Z", i % 24, i % 60, (i * 7) % 60, i * 104_729 % 1_000_000),
                    "title": format!("Committee task {i}: reading the log, then the code it names"),
                    "dir": format!("/Users/someone/.senate/worktrees/senate/feat-branch-{i}"),
                    "branch": format!("feat/branch-{i}"),
                    "state": "running",
                    "started_at": format!("2026-12-15T{:02}:{:02}:00Z", i % 24, i % 60),
                    "spawned_at": format!("2026-12-15T{:02}:{:02}:00Z", i % 24, i % 60),
                    "tty": format!("/dev/ttys{:03}", i % 1000),
                    "viewer_tty": format!("/dev/ttys{:03}", (i + 1) % 1000),
                    "machine": if i % 2 == 0 { "changeling" } else { "tzeentch" },
                    "prompt": null,
                    "delivery": { "mode": "push", "queued": 0, "last_delivered_seq": 4000 + i },
                    "model": { "name": "claude-opus-5-5", "effort": "high", "context": "1m" },
                    "host_health": { "state": "healthy", "checked_at": "2026-12-15T12:00:00Z", "rss_bytes": 180_000_000 + i * 4096 },
                })
            })
            .collect();
        crate::ipc::Reply::ok(&serde_json::json!({ "sessions": sessions }))
    }

    /// The bytes the node reads for each of two listings asked in turn on
    /// one multiplexed connection, the listing's own size, and how many
    /// TCP connections the control plane accepted.
    async fn listing_over_the_wire(
        listing: crate::ipc::Reply,
    ) -> anyhow::Result<(Vec<usize>, usize, usize)> {
        let plain = serde_json::to_vec(&Reply::App {
            reply: listing.clone(),
        })?
        .len();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let answer = listing.clone();
        let (at, accepted) = mux_listener(
            |_: ApiRequest| async { Err::<reqwest::Response, _>("no API here".to_owned()) },
            move |request: crate::ipc::Request, user_verified, caller_is_agent| {
                super::super::locked(&seen).push((request, user_verified, caller_is_agent));
                std::future::ready(Reply::App {
                    reply: answer.clone(),
                })
            },
        )
        .await;
        let read = Arc::new(AtomicUsize::new(0));
        let tcp = Counted {
            inner: tokio::net::TcpStream::connect(at).await?,
            read: read.clone(),
        };
        let mux = Mux::start(Pipe::new(tcp), true, MuxTiming::default());
        let mut wire = Vec::new();
        for round in 0..2 {
            let before = read.load(Ordering::SeqCst);
            let reply = within(
                "a listing",
                mux.call(&crate::ipc::Request::Sessions, round == 1, false),
            )
            .await?;
            assert_eq!(reply, listing);
            wire.push(read.load(Ordering::SeqCst) - before);
        }
        let asked = super::super::locked(&asked).clone();
        assert_eq!(asked.len(), 2);
        assert!(matches!(
            asked[0],
            (crate::ipc::Request::Sessions, false, false)
        ));
        assert!(matches!(
            asked[1],
            (crate::ipc::Request::Sessions, true, false)
        ));
        Ok((wire, plain, accepted.load(Ordering::SeqCst)))
    }

    /// A node's own request answered over the multiplexed connection: a
    /// repetitive listing of some 300 KB comes gzipped in under 25 KB, and
    /// the next one reuses the connection.
    #[tokio::test]
    async fn a_large_listing_comes_gzipped_and_the_connection_is_reused() -> anyhow::Result<()> {
        let (wire, plain, connections) = listing_over_the_wire(repetitive_listing(366)).await?;
        assert!((280_000..340_000).contains(&plain), "{plain}");
        for bytes in &wire {
            assert!(*bytes < 25 * 1024, "{bytes} bytes on the wire for {plain}");
        }
        assert_eq!(connections, 1, "the connection is reused");
        println!("repetitive listing: {plain} bytes, {wire:?} on the wire");
        Ok(())
    }

    /// A listing whose every row carries random UUIDs and microsecond
    /// timestamps still comes in at a small part of its size.
    #[tokio::test]
    async fn a_high_entropy_listing_still_shrinks_several_times() -> anyhow::Result<()> {
        let (wire, plain, connections) = listing_over_the_wire(realistic_listing(366)).await?;
        assert!((280_000..340_000).contains(&plain), "{plain}");
        for bytes in &wire {
            assert!(
                bytes * 100 < plain * 15,
                "{bytes} bytes on the wire for {plain}"
            );
        }
        assert_eq!(connections, 1);
        println!("realistic listing: {plain} bytes, {wire:?} on the wire");
        Ok(())
    }

    /// A node's own request the node gives up on (its call timed out) is
    /// still carried out on the control plane, as one on a connection of
    /// its own was: a spawn is not cut off midway.
    #[tokio::test]
    async fn a_call_the_node_gives_up_on_still_runs_to_its_end() -> anyhow::Result<()> {
        let release = Arc::new(tokio::sync::Notify::new());
        let done = Arc::new(AtomicUsize::new(0));
        let (wait, finished) = (release.clone(), done.clone());
        let (at, _) = mux_listener(
            |_: ApiRequest| async { Err::<reqwest::Response, _>("no API here".to_owned()) },
            move |_: crate::ipc::Request, _, _| {
                let (wait, finished) = (wait.clone(), finished.clone());
                async move {
                    wait.notified().await;
                    finished.fetch_add(1, Ordering::SeqCst);
                    Reply::App {
                        reply: crate::ipc::Reply::ok(&"spawned"),
                    }
                }
            },
        )
        .await;
        let mux = Mux::start(
            Pipe::new(tokio::net::TcpStream::connect(at).await?),
            true,
            MuxTiming::default(),
        );
        let gave_up = tokio::time::timeout(
            Duration::from_millis(100),
            mux.call(&crate::ipc::Request::Roster, false, false),
        )
        .await;
        assert!(gave_up.is_err());
        until("the node's reset to arrive", || mux.open_streams() == 0).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        release.notify_one();
        until("the call to finish anyway", || {
            done.load(Ordering::SeqCst) == 1
        })
        .await;
        // The connection is still good for the next one.
        release.notify_one();
        let reply = within(
            "the next call",
            mux.call(&crate::ipc::Request::Roster, false, false),
        )
        .await?;
        assert!(reply.ok);
        Ok(())
    }

    /// A refusal comes back as one, as [`Call::NodeRequest`]'s does.
    #[tokio::test]
    async fn a_refused_call_is_refused() -> anyhow::Result<()> {
        let (at, _) = mux_listener(
            |_: ApiRequest| async { Err::<reqwest::Response, _>("no API here".to_owned()) },
            no_call,
        )
        .await;
        let mux = Mux::start(
            Pipe::new(tokio::net::TcpStream::connect(at).await?),
            true,
            MuxTiming::default(),
        );
        let error = within(
            "a refusal",
            mux.call(&crate::ipc::Request::Roster, false, true),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<super::super::Refused>()
                .map(|r| r.0.as_str()),
            Some("no calls here")
        );
        Ok(())
    }

    /// A stream whose reader does not read is sent no more than its window
    /// ahead: its upstream is not drained into memory, and the other
    /// streams on the connection go on. Read, it gets the rest.
    #[tokio::test]
    async fn a_slow_reader_holds_back_only_its_own_stream() -> anyhow::Result<()> {
        let pulled = Arc::new(AtomicUsize::new(0));
        let counted = pulled.clone();
        let (at, accepted) = mux_listener(
            move |request: ApiRequest| {
                let counted = counted.clone();
                async move {
                    if request.path != "/v1/flood" {
                        let response = http::Response::builder()
                            .status(200)
                            .body(reqwest::Body::from("small"))
                            .map_err(|e| e.to_string())?;
                        return Ok(response.into());
                    }
                    let events = futures::stream::unfold(0usize, move |n| {
                        let counted = counted.clone();
                        async move {
                            counted.fetch_add(1, Ordering::SeqCst);
                            let event = format!("data: {n} {}\n\n", "x".repeat(1000));
                            Some((Ok::<_, std::io::Error>(bytes::Bytes::from(event)), n + 1))
                        }
                    });
                    let response = http::Response::builder()
                        .status(200)
                        .header("content-type", "text/event-stream")
                        .body(reqwest::Body::wrap_stream(events))
                        .map_err(|e| e.to_string())?;
                    Ok(response.into())
                }
            },
            no_call,
        )
        .await;
        let mux = Mux::start(
            Pipe::new(tokio::net::TcpStream::connect(at).await?),
            true,
            MuxTiming::default(),
        );
        let http = reqwest::Client::new();
        let mut flood = within(
            "the flood's head",
            mux.api(http.get("http://hub/v1/flood").build()?, None),
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let held = pulled.load(Ordering::SeqCst);
        assert!(
            held <= MUX_WINDOW as usize + 2,
            "{held} events pulled unread"
        );
        // Another stream on the same connection is not held back.
        let small = within(
            "a small request",
            mux.api(http.get("http://hub/v1/me").build()?, None),
        )
        .await?;
        assert_eq!(within("its body", small.text()).await?, "small");
        for n in 0..(3 * MUX_WINDOW as usize) {
            let event = within("an event", flood.chunk()).await?.expect("more");
            assert!(event.starts_with(format!("data: {n} ").as_bytes()));
        }
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
        Ok(())
    }

    /// A control plane that falls silent is taken for gone: the node's
    /// streams on it fail, so their readers connect again.
    #[tokio::test]
    async fn a_silent_control_plane_fails_the_streams() -> anyhow::Result<()> {
        let (node, _hub) = tokio::io::duplex(1 << 16);
        let timing = MuxTiming {
            keepalive: Duration::from_millis(20),
            silence: Duration::from_millis(150),
        };
        let mux = Mux::start(Pipe::new(node), true, timing);
        let request = reqwest::Client::new().get("http://hub/v1/me").build()?;
        let error = within("the silence", mux.api(request, None))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("lost"), "{error:#}");
        assert!(!mux.alive());
        let request = reqwest::Client::new().get("http://hub/v1/me").build()?;
        assert!(mux.api(request, None).await.is_err());
        Ok(())
    }

    /// The control plane hears the node's keepalive while nothing else
    /// goes, and closes a connection that falls silent.
    #[tokio::test]
    async fn the_control_plane_keeps_a_quiet_node_and_closes_a_silent_one() -> anyhow::Result<()> {
        let timing = MuxTiming {
            keepalive: Duration::from_millis(20),
            silence: Duration::from_millis(150),
        };
        let (node, hub) = tokio::io::duplex(1 << 16);
        let served = tokio::spawn(serve_mux(
            Pipe::new(hub),
            true,
            timing,
            |_: ApiRequest| async { Err::<reqwest::Response, _>("unused".to_owned()) },
            no_call,
        ));
        let mux = Mux::start(Pipe::new(node), true, timing);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!served.is_finished(), "the node's keepalive keeps it");
        assert!(mux.alive());

        let (silent, hub) = tokio::io::duplex(1 << 16);
        let served = tokio::spawn(serve_mux(
            Pipe::new(hub),
            true,
            timing,
            |_: ApiRequest| async { Err::<reqwest::Response, _>("unused".to_owned()) },
            no_call,
        ));
        within("the silent node to be closed", served).await??;
        drop(silent);
        Ok(())
    }

    /// Frames from a node that break the protocol end the connection; a
    /// gzipped frame that unpacks past a chunk is refused.
    #[tokio::test]
    async fn frames_are_bounded() -> anyhow::Result<()> {
        let mut wire = Frame::new(Kind::Data, 3, vec![1; 4]).encode();
        wire[6..10].copy_from_slice(&((MUX_MAX_FRAME + 1) as u32).to_be_bytes());
        assert!(read_frame(&mut wire.as_slice()).await.is_err());
        let mut unknown = Frame::new(Kind::Ping, 0, Vec::new()).encode();
        unknown[0] = 99;
        assert!(read_frame(&mut unknown.as_slice()).await.is_err());
        let chunk = vec![b'a'; MUX_CHUNK];
        let frame = Frame::data(1, &chunk, true);
        assert_eq!(frame.flags, GZIPPED);
        assert!(frame.payload.len() < 1024);
        let read = read_frame(&mut frame.encode().as_slice()).await?;
        assert_eq!(read.plain()?, chunk);
        let bomb = Frame {
            kind: Kind::Data,
            flags: GZIPPED,
            id: 1,
            payload: pack::gzip(&vec![b'a'; MUX_CHUNK + 1])?,
        };
        assert!(bomb.plain().is_err());
        assert_eq!(Frame::data(1, b"short", true).flags, 0);
        Ok(())
    }

    /// A control plane from before v12 closes on the call: the node goes
    /// the old way and does not ask again for a while. One that answered
    /// it once is not taken for an older one when a call closes later: the
    /// node goes the old way for that request only.
    #[tokio::test]
    async fn the_old_way_for_a_control_plane_from_before_it_never_after_it_answered()
    -> anyhow::Result<()> {
        let asked = AtomicUsize::new(0);
        let closed = || async {
            asked.fetch_add(1, Ordering::SeqCst);
            Err::<Mux, _>(anyhow::Error::from(Closed))
        };
        let older = MuxSlot::default();
        assert!(older.get(closed).await?.is_none());
        assert!(older.get(closed).await?.is_none());
        assert_eq!(
            asked.load(Ordering::SeqCst),
            1,
            "not asked again for a while"
        );

        let proven = MuxSlot::default();
        let (node, hub) = tokio::io::duplex(1 << 16);
        let mux = proven
            .get(|| async { Ok(Mux::start(Pipe::new(node), true, MuxTiming::default())) })
            .await?
            .expect("a connection");
        assert!(
            proven.get(closed).await?.is_some(),
            "the live one is reused"
        );
        assert_eq!(proven.opened(), 1);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        drop(hub);
        until("the connection to be lost", || !mux.alive()).await;
        assert!(
            proven.get(closed).await?.is_none(),
            "this request the old way"
        );
        assert!(proven.get(closed).await?.is_none());
        assert_eq!(asked.load(Ordering::SeqCst), 3, "asked again each time");
        // Another failure is the dial's: an error, not the old way.
        let failed = || async { Err::<Mux, _>(anyhow::anyhow!("connection refused")) };
        assert!(proven.get(failed).await.is_err());
        Ok(())
    }
}
