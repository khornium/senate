//! Compute nodes (protocol v7): a machine that runs sessions for a control
//! plane it is paired with under the `node` grant.
//!
//! The node dials out. It holds one mutually authenticated connection to
//! the control plane, `node_session`, and keeps it up with the session's
//! keepalive ([`KEEPALIVE`], [`SILENCE_LIMIT`]): a laptop behind NAT, or
//! one whose address changes, stays reachable for as long as it can reach
//! the control plane. On it the node says what it is and runs
//! ([`NodeUp::Hello`], [`NodeUp::SessionsUpdated`]) and the control plane
//! sends it calls ([`NodeDown::Call`]), each answered by its id.
//!
//! A stream (a session's timeline, a terminal) cannot share the tunnel. The
//! control plane asks for one ([`NodeDown::OpenStream`]) and the node opens
//! it as a connection of its own, `node_stream`, naming the one-time id it
//! was given. The control plane splices it to the client that waits for it
//! only when the same device opens it within [`STREAM_TTL`]. The node first
//! writes whether it serves the stream (a `stream` or `refused` reply, as
//! a terminal's), then the stream itself.
//!
//! The node keeps deciding for itself: its trusted repositories, its
//! session limit and review modes, and a writable attach's confirmation are
//! its own, as for any of its person's requests.
//!
//! [`NodeConnector`] is the node's side: it connects, reconnects with
//! backoff, and serves what the control plane asks through a
//! [`NodeHandler`].

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Semaphore, mpsc, watch};

use super::{
    ATTACH_HANDSHAKE, Call, Client, HANDSHAKE, MAX_REPLY, Pipe, Reply, read_message, send, session,
};
use crate::ipc::{self, LocalSessionRow, NodeProfile, Request, SessionRow};

pub use super::session::{KEEPALIVE, SILENCE_LIMIT};

/// How long the control plane waits for a node to open a stream it asked
/// for; the stream's id is good for that long, and once.
pub const STREAM_TTL: Duration = Duration::from_secs(15);
/// How often a node looks at its sessions when nothing told it they
/// changed: a change it hosts wakes it at once ([`NodeHandler::changed`]),
/// so this only bounds what no event announces.
pub const NODE_REFRESH: Duration = Duration::from_secs(60);
/// How far a session's `typed_secs_ago` may drift from its last sent value
/// (aged by the time since) and still be the same keystroke: the listing
/// counts whole seconds.
const TYPED_SLACK: u64 = 2;
/// The most calls a node runs at once; another is refused.
pub(crate) const MAX_NODE_CALLS: usize = 16;
/// The most reverse streams a node keeps open at once.
pub(crate) const MAX_NODE_STREAMS: usize = 32;
/// A tunnel that stayed up this long starts the backoff over.
const STABLE: Duration = Duration::from_secs(30);

/// A frame from the node.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeUp {
    /// The first frame: what the node is and runs.
    Hello {
        os: String,
        arch: String,
        version: String,
        #[serde(default)]
        profiles: Vec<NodeProfile>,
        #[serde(default)]
        trusted_repos: Vec<String>,
        #[serde(default)]
        sessions: Vec<SessionRow>,
        #[serde(default)]
        local_sessions: Vec<LocalSessionRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hardware: Option<String>,
        /// The node sends its sessions gzipped ([`NodeUp::SessionsPacked`])
        /// once the control plane says it reads them
        /// ([`NodeDown::PackSessions`]). Sent only when true: a v7 control
        /// plane leaves it unread and never says so.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        packed: bool,
    },
    /// Its sessions now.
    SessionsUpdated {
        #[serde(default)]
        sessions: Vec<SessionRow>,
        #[serde(default)]
        local_sessions: Vec<LocalSessionRow>,
    },
    /// Its sessions now, as [`NodeUp::SessionsUpdated`]'s JSON, gzipped and
    /// in base64: only after [`NodeDown::PackSessions`].
    SessionsPacked {
        gzip: String,
    },
    /// The node's reply to call `id`, as its local socket gives it.
    Reply {
        id: u64,
        reply: ipc::Reply,
    },
    /// Call `id` was not served.
    Refused {
        id: u64,
        message: String,
    },
    Keepalive {},
}

/// A frame from the control plane.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeDown {
    /// Run `request` on the node. The control plane admitted it: for the
    /// person (`user_verified` when the person confirmed it with Face ID or
    /// Touch ID, or in person on the control plane), or for one of its
    /// agents (`caller_is_agent`).
    Call {
        id: u64,
        request: Box<Request>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        user_verified: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        caller_is_agent: bool,
    },
    /// Open a `node_stream` connection with `stream_id` and serve `target`
    /// on it.
    OpenStream {
        stream_id: String,
        target: NodeStreamTarget,
    },
    /// The control plane reads [`NodeUp::SessionsPacked`]: sent only to a
    /// node whose hello said it sends them, as an older node refuses it.
    PackSessions {},
    Keepalive {},
}

/// What a reverse stream serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeStreamTarget {
    /// One session's timeline as it grows: the lines `timeline_watch`
    /// writes on the local socket.
    TimelineWatch { session_id: String, after: u64 },
    /// A writable terminal, as a paired device's `attach`.
    Attach {
        session: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        user_verified: bool,
    },
    /// A read-only terminal, as a paired device's `watch`.
    Watch {
        session: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        report_views: bool,
    },
}

impl NodeStreamTarget {
    /// The session it is of.
    pub fn session(&self) -> &str {
        match self {
            Self::TimelineWatch { session_id, .. } => session_id,
            Self::Attach { session, .. } | Self::Watch { session, .. } => session,
        }
    }

    /// How long the node may take to say whether it serves it: a writable
    /// attach may wait for its person's confirmation there.
    pub(crate) fn readiness(&self) -> Duration {
        terminal_readiness(matches!(self, Self::Attach { .. }))
    }
}

/// How long a terminal's access check may take: a writable attach may wait
/// for its person's confirmation.
pub(crate) fn terminal_readiness(attach: bool) -> Duration {
    if attach { ATTACH_HANDSHAKE } else { HANDSHAKE }
}

/// What a node says of itself in its [`NodeUp::Hello`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeHello {
    pub os: String,
    pub arch: String,
    pub version: String,
    pub profiles: Vec<NodeProfile>,
    pub trusted_repos: Vec<String>,
    pub hardware: Option<String>,
}

impl NodeHello {
    /// This build's OS, architecture and version, with `profiles` and
    /// `trusted_repos`.
    pub fn this_machine(profiles: Vec<NodeProfile>, trusted_repos: Vec<String>) -> Self {
        Self {
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            profiles,
            trusted_repos,
            hardware: crate::hardware::this_machine(),
        }
    }
}

/// A node's sessions, as its `sessions` lists them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeSessions {
    #[serde(default)]
    pub sessions: Vec<SessionRow>,
    #[serde(default)]
    pub local_sessions: Vec<LocalSessionRow>,
}

impl NodeSessions {
    /// Whether `self`, listed `elapsed` after `last`, says nothing `last`
    /// did not: each session's `typed_secs_ago` grows with the clock, so it
    /// is the same keystroke when it is `last`'s aged by `elapsed`.
    pub(crate) fn unchanged_since(&self, last: &Self, elapsed: Duration) -> bool {
        let elapsed = elapsed.as_secs();
        self.local_sessions == last.local_sessions
            && self.sessions.len() == last.sessions.len()
            && self.sessions.iter().zip(&last.sessions).all(|(now, then)| {
                let typed = match (now.typed_secs_ago, then.typed_secs_ago) {
                    (None, None) => true,
                    (Some(now), Some(then)) => {
                        now.abs_diff(then.saturating_add(elapsed)) <= TYPED_SLACK
                    }
                    _ => false,
                };
                typed
                    && SessionRow {
                        typed_secs_ago: None,
                        ..now.clone()
                    } == SessionRow {
                        typed_secs_ago: None,
                        ..then.clone()
                    }
            })
    }

    /// As a [`NodeUp::SessionsPacked`] frame.
    pub(crate) fn packed(&self) -> anyhow::Result<NodeUp> {
        use base64::Engine;
        let json = serde_json::to_vec(self)?;
        let gzip = super::pack::gzip(&json)?;
        Ok(NodeUp::SessionsPacked {
            gzip: base64::engine::general_purpose::STANDARD.encode(gzip),
        })
    }

    /// What a [`NodeUp::SessionsPacked`] frame holds, no larger unpacked
    /// than a frame may be.
    pub(crate) fn unpacked(gzip: &str) -> anyhow::Result<Self> {
        use base64::Engine;
        let gzip = base64::engine::general_purpose::STANDARD.decode(gzip)?;
        Ok(serde_json::from_slice(&super::pack::gunzip(
            &gzip, MAX_REPLY,
        )?)?)
    }
}

/// A connection either side can read and write.
pub trait Duplex: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Duplex for T {}

/// A reverse stream's connection, on the node.
pub type NodeConn = Box<dyn Duplex>;

/// A reverse stream the control plane accepted, before the node says
/// whether it serves it.
pub struct NodeStreamConn {
    stream: NodeConn,
}

impl NodeStreamConn {
    pub fn new(stream: NodeConn) -> Self {
        Self { stream }
    }

    /// Serve it: what follows on the returned connection is the stream.
    pub async fn accept(mut self) -> anyhow::Result<tokio::io::BufReader<NodeConn>> {
        tokio::time::timeout(HANDSHAKE, send(&mut self.stream, &Reply::Stream)).await??;
        Ok(Pipe::new(self.stream))
    }

    /// Refuse it, saying why.
    pub async fn refuse(mut self, message: &str) {
        let refused = Reply::Refused {
            message: message.to_owned(),
        };
        let _ = tokio::time::timeout(HANDSHAKE, send(&mut self.stream, &refused)).await;
    }
}

/// What a node serves for its control plane. A daemon in node mode
/// implements it on its own front; a test, with fixtures.
pub trait NodeHandler: Send + Sync + 'static {
    /// What the node says of itself when its tunnel opens.
    fn hello(&self) -> impl Future<Output = NodeHello> + Send;

    /// Its sessions now.
    fn sessions(&self) -> impl Future<Output = NodeSessions> + Send;

    /// Returns when its sessions may have changed: by default after
    /// [`NODE_REFRESH`].
    fn changed(&self) -> impl Future<Output = ()> + Send {
        tokio::time::sleep(NODE_REFRESH)
    }

    /// Run a call the control plane admitted. `Err` refuses it.
    fn call(
        &self,
        request: Request,
        user_verified: bool,
        caller_is_agent: bool,
    ) -> impl Future<Output = Result<ipc::Reply, String>> + Send;

    /// Serve a reverse stream: accept or refuse it, then serve it until
    /// either side ends it.
    fn stream(
        &self,
        target: NodeStreamTarget,
        conn: NodeStreamConn,
    ) -> impl Future<Output = ()> + Send;
}

/// `frame` as one NDJSON line, within the node protocol's limit.
pub(crate) fn frame<T: Serialize>(frame: &T) -> anyhow::Result<Vec<u8>> {
    session::line(frame, MAX_REPLY)
}

/// The next frame on a tunnel.
pub(crate) async fn read_frame<T: DeserializeOwned, S: AsyncRead + Unpin>(
    stream: &mut Pipe<S>,
) -> anyhow::Result<T> {
    read_message(stream, MAX_REPLY).await
}

/// Write each line from `lines` whole, and `keepalive` after `every`
/// without another. Ends when the senders are gone or a write fails.
pub(crate) async fn write_frames<W: AsyncWrite + Unpin>(
    writer: W,
    lines: mpsc::Receiver<Vec<u8>>,
    every: Duration,
    keepalive: &[u8],
) {
    session::write_lines(writer, lines, every, keepalive).await;
}

/// On the control plane: wait on `stream` (the client's end of a reverse
/// stream the node opened) for the node's word on `target`, at most its
/// readiness time. `Ok`: the stream follows on the returned connection.
pub(crate) async fn await_ready<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    target: &NodeStreamTarget,
) -> Result<tokio::io::BufReader<S>, String> {
    let mut stream = Pipe::new(stream);
    match tokio::time::timeout(
        target.readiness(),
        read_message::<Reply, _>(&mut stream, MAX_REPLY),
    )
    .await
    {
        Ok(Ok(Reply::Stream)) => Ok(stream),
        Ok(Ok(Reply::Refused { message })) => Err(super::refused(&message).0),
        Ok(Ok(_)) => Err("the machine answered the stream unexpectedly".into()),
        Ok(Err(_)) => Err("the machine closed the stream".into()),
        Err(_) => Err("the machine did not answer the stream in time".into()),
    }
}

/// The node's side: hold the tunnel to the control plane `client` reaches,
/// make it again after a backoff when it is lost, and serve what comes on
/// it with `handler`.
pub struct NodeConnector<H> {
    client: Client,
    handler: Arc<H>,
    timing: (Duration, Duration),
    backoff: (Duration, Duration),
    status: Arc<AtomicBool>,
}

impl<H: NodeHandler> NodeConnector<H> {
    pub fn new(client: Client, handler: Arc<H>) -> Self {
        Self {
            client,
            handler,
            timing: (KEEPALIVE, SILENCE_LIMIT),
            backoff: (Duration::from_secs(1), Duration::from_secs(60)),
            status: Arc::default(),
        }
    }

    /// Keep `connected` true while the tunnel is up (from its hello until
    /// it is lost), false otherwise.
    pub fn with_status(mut self, connected: Arc<AtomicBool>) -> Self {
        self.status = connected;
        self
    }

    /// Keepalive every `every`, and the tunnel called dead after `silence`.
    pub fn with_timing(mut self, every: Duration, silence: Duration) -> Self {
        self.timing = (every, silence);
        self
    }

    /// The first wait before connecting again, doubled up to `max`.
    pub fn with_backoff(mut self, first: Duration, max: Duration) -> Self {
        self.backoff = (first, max.max(first));
        self
    }

    /// Run until `shutdown` turns true (or its sender is gone).
    pub async fn run(self, mut shutdown: watch::Receiver<bool>) {
        let (first, max) = self.backoff;
        let mut delay = first;
        loop {
            let started = tokio::time::Instant::now();
            let result = tokio::select! {
                result = serve_tunnel(&self.client, &self.handler, self.timing, &self.status) => result,
                _ = shutdown.wait_for(|stopping| *stopping) => {
                    self.status.store(false, Ordering::SeqCst);
                    return;
                }
            };
            self.status.store(false, Ordering::SeqCst);
            match result {
                Ok(()) => tracing::info!("compute node tunnel closed; connecting again"),
                Err(error) => {
                    tracing::warn!(%error, "compute node tunnel failed; connecting again");
                }
            }
            if started.elapsed() >= STABLE {
                delay = first;
            }
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                _ = shutdown.wait_for(|stopping| *stopping) => return,
            }
            delay = (delay * 2).min(max);
        }
    }
}

/// One tunnel: open it, say hello, and serve it until it is lost (closed,
/// failed, or silent for `silence`). Calls and streams it started go on.
pub async fn run_node_session<H: NodeHandler>(
    client: &Client,
    handler: &Arc<H>,
    timing: (Duration, Duration),
) -> anyhow::Result<()> {
    serve_tunnel(client, handler, timing, &AtomicBool::new(false)).await
}

/// [`run_node_session`], `connected` set once the hello is sent.
async fn serve_tunnel<H: NodeHandler>(
    client: &Client,
    handler: &Arc<H>,
    (every, silence): (Duration, Duration),
    connected: &AtomicBool,
) -> anyhow::Result<()> {
    let (stream, reply) = client
        .call(Call::NodeSession {}, false, HANDSHAKE)
        .await
        .context("open the compute node tunnel")?;
    ensure!(matches!(reply, Reply::Stream), "unexpected remote reply");
    let (reader, writer) = tokio::io::split(stream);
    let (up, lines) = mpsc::channel::<Vec<u8>>(MAX_NODE_CALLS * 2);
    let hello = handler.hello().await;
    let mut last = handler.sessions().await;
    let mut last_at = tokio::time::Instant::now();
    // Whether the control plane reads packed sessions: it says so.
    let mut packing = false;
    up.send(frame(&NodeUp::Hello {
        os: hello.os,
        arch: hello.arch,
        version: hello.version,
        profiles: hello.profiles,
        trusted_repos: hello.trusted_repos,
        sessions: last.sessions.clone(),
        local_sessions: last.local_sessions.clone(),
        hardware: hello.hardware,
        packed: true,
    })?)
    .await
    .context("the compute node tunnel closed")?;
    connected.store(true, Ordering::SeqCst);
    tracing::info!("compute node tunnel up");
    let keepalive = frame(&NodeUp::Keepalive {})?;
    let calls = Arc::new(Semaphore::new(MAX_NODE_CALLS));
    let streams = Arc::new(Semaphore::new(MAX_NODE_STREAMS));
    let reading = async {
        let mut reader = Pipe::new(reader);
        loop {
            tokio::select! {
                next = tokio::time::timeout(silence, read_frame::<NodeDown, _>(&mut reader)) => {
                    match next {
                        Ok(Ok(NodeDown::Call { id, request, user_verified, caller_is_agent })) => {
                            let Ok(permit) = calls.clone().try_acquire_owned() else {
                                let busy = NodeUp::Refused {
                                    id,
                                    message: "too many calls at once on this compute node".into(),
                                };
                                if let Ok(bytes) = frame(&busy) {
                                    let _ = up.send(bytes).await;
                                }
                                continue;
                            };
                            let (handler, up) = (handler.clone(), up.clone());
                            tokio::spawn(async move {
                                let outcome = handler.call(*request, user_verified, caller_is_agent).await;
                                let answer = match outcome {
                                    Ok(reply) => NodeUp::Reply { id, reply },
                                    Err(message) => NodeUp::Refused { id, message },
                                };
                                let bytes = frame(&answer).or_else(|_| frame(&NodeUp::Refused {
                                    id,
                                    message: "the reply is too large for the node tunnel".into(),
                                }));
                                if let Ok(bytes) = bytes {
                                    let _ = up.send(bytes).await;
                                }
                                drop(permit);
                            });
                        }
                        Ok(Ok(NodeDown::OpenStream { stream_id, target })) => {
                            let Ok(permit) = streams.clone().try_acquire_owned() else {
                                tracing::warn!("too many reverse streams open; one was not opened");
                                continue;
                            };
                            let (client, handler) = (client.clone(), handler.clone());
                            tokio::spawn(async move {
                                open_stream(&client, &*handler, stream_id, target).await;
                                drop(permit);
                            });
                        }
                        Ok(Ok(NodeDown::PackSessions {})) => packing = true,
                        Ok(Ok(NodeDown::Keepalive {})) => {}
                        Ok(Err(error)) => return Err(error),
                        Err(_) => anyhow::bail!("the control plane went silent"),
                    }
                }
                () = handler.changed() => {
                    let now = handler.sessions().await;
                    // An idle node's listing differs only in how long ago
                    // someone typed: nothing to send.
                    if !now.unchanged_since(&last, last_at.elapsed()) {
                        if up.send(sessions_frame(&now, packing)?).await.is_err() {
                            return Ok(());
                        }
                        last = now;
                        last_at = tokio::time::Instant::now();
                    }
                }
            }
        }
    };
    let writing = write_frames(writer, lines, every, &keepalive);
    tokio::select! {
        result = reading => result.map_err(|error| {
            if super::closed_early(&error) {
                anyhow::anyhow!("the control plane closed the tunnel")
            } else {
                error
            }
        }),
        () = writing => Ok(()),
    }
}

/// `sessions` as the frame the control plane reads: packed when it reads
/// that and packing saves anything.
fn sessions_frame(sessions: &NodeSessions, packing: bool) -> anyhow::Result<Vec<u8>> {
    let plain = frame(&NodeUp::SessionsUpdated {
        sessions: sessions.sessions.clone(),
        local_sessions: sessions.local_sessions.clone(),
    });
    if !packing
        || plain
            .as_ref()
            .is_ok_and(|line| line.len() < super::pack::MIN_PACKED)
    {
        return plain;
    }
    match (sessions.packed().and_then(|packed| frame(&packed)), plain) {
        (Ok(packed), Ok(plain)) if plain.len() <= packed.len() => Ok(plain),
        (Ok(packed), _) => Ok(packed),
        (Err(_), plain) => plain,
    }
}

/// Open the reverse stream the control plane asked for, and serve it.
async fn open_stream<H: NodeHandler>(
    client: &Client,
    handler: &H,
    stream_id: String,
    target: NodeStreamTarget,
) {
    match client
        .call(Call::NodeStream { stream_id }, false, HANDSHAKE)
        .await
    {
        Ok((stream, Reply::Stream)) => {
            handler
                .stream(target, NodeStreamConn::new(Box::new(stream)))
                .await;
        }
        Ok(_) => tracing::debug!("the control plane answered a reverse stream unexpectedly"),
        Err(error) => tracing::debug!(%error, "the control plane refused a reverse stream"),
    }
}

/// Open reverse stream `stream_id` as a node would, and return what the
/// control plane answered: `Ok` when it accepted it.
#[cfg(test)]
pub(crate) async fn open_stream_for_test(client: &Client, stream_id: &str) -> anyhow::Result<()> {
    let (_stream, reply) = client
        .call(
            Call::NodeStream {
                stream_id: stream_id.to_owned(),
            },
            false,
            HANDSHAKE,
        )
        .await?;
    ensure!(matches!(reply, Reply::Stream), "unexpected remote reply");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_name_their_type_and_leave_out_false_flags() -> anyhow::Result<()> {
        let call = NodeDown::Call {
            id: 7,
            request: Box::new(Request::Sessions),
            user_verified: false,
            caller_is_agent: false,
        };
        let value = serde_json::to_value(&call)?;
        assert_eq!(value["type"], "call");
        assert!(value.get("user_verified").is_none());
        assert!(value.get("caller_is_agent").is_none());
        let open = serde_json::to_value(NodeDown::OpenStream {
            stream_id: "s".into(),
            target: NodeStreamTarget::Attach {
                session: "a".into(),
                user_verified: true,
            },
        })?;
        assert_eq!(open["target"]["kind"], "attach");
        assert_eq!(open["target"]["user_verified"], true);
        let hello: NodeUp = serde_json::from_value(serde_json::json!({
            "type": "hello", "os": "macos", "arch": "aarch64", "version": "1"
        }))?;
        // A v0.35.0 node says nothing of its hardware.
        assert!(
            matches!(hello, NodeUp::Hello { sessions, hardware: None, .. } if sessions.is_empty())
        );
        assert_eq!(
            NodeStreamTarget::Attach {
                session: "a".into(),
                user_verified: false
            }
            .readiness(),
            ATTACH_HANDSHAKE
        );
        Ok(())
    }

    fn row(id: &str, title: &str, typed: Option<u64>) -> SessionRow {
        let mut row: SessionRow = serde_json::from_value(serde_json::json!({
            "host_id": senate_core::EventId::new(),
            "session_id": id,
            "primary": "claude-node",
            "committee": "west",
            "runtime": "claude",
            "state": "running",
            "dir": "/node/work",
            "tty": "/node/tty",
            "title": title,
        }))
        .unwrap();
        row.typed_secs_ago = typed;
        row
    }

    fn listing(rows: Vec<SessionRow>) -> NodeSessions {
        NodeSessions {
            sessions: rows,
            local_sessions: Vec::new(),
        }
    }

    /// An idle node's listing changes only in `typed_secs_ago`, which grows
    /// with the clock: that is no change. A keystroke, or anything else, is.
    #[test]
    fn an_idle_nodes_typed_clock_is_not_a_change() {
        let then = listing(vec![row("a", "t", Some(5)), row("b", "t", None)]);
        let mut row_a = then.sessions[0].clone();
        let row_b = then.sessions[1].clone();
        // Listed again 60s later: 5s became 65s.
        row_a.typed_secs_ago = Some(65);
        let idle = listing(vec![row_a.clone(), row_b.clone()]);
        assert!(idle.unchanged_since(&then, Duration::from_secs(60)));
        // A second's rounding either way is the same keystroke.
        row_a.typed_secs_ago = Some(66);
        let rounded = listing(vec![row_a.clone(), row_b.clone()]);
        assert!(rounded.unchanged_since(&then, Duration::from_secs(60)));
        // The person typed again: the clock went back.
        row_a.typed_secs_ago = Some(1);
        let typed = listing(vec![row_a.clone(), row_b.clone()]);
        assert!(!typed.unchanged_since(&then, Duration::from_secs(60)));
        // Typed for the first time.
        let mut first = row_b.clone();
        first.typed_secs_ago = Some(0);
        let mut aged = then.sessions[0].clone();
        aged.typed_secs_ago = Some(65);
        assert!(
            !listing(vec![aged.clone(), first]).unchanged_since(&then, Duration::from_secs(60))
        );
        // Any other field is a change, as is a session coming or going.
        let mut retitled = aged.clone();
        retitled.title = Some("new".into());
        assert!(
            !listing(vec![retitled, row_b.clone()]).unchanged_since(&then, Duration::from_secs(60))
        );
        assert!(!listing(vec![aged]).unchanged_since(&then, Duration::from_secs(60)));
        assert!(then.unchanged_since(&then, Duration::ZERO));
    }

    /// A listing packs to a fraction of its JSON and back, only once the
    /// control plane said it reads packed listings and only when that is
    /// smaller; a packed body too large unpacked is refused.
    #[test]
    fn a_listing_packs_when_the_control_plane_reads_it() -> anyhow::Result<()> {
        let big = listing(
            (0..40)
                .map(|i| row(&format!("s{i}"), "a transcript title", Some(i)))
                .collect(),
        );
        let plain = sessions_frame(&big, false)?;
        let packed = sessions_frame(&big, true)?;
        assert!(
            packed.len() * 4 < plain.len(),
            "{} vs {}",
            packed.len(),
            plain.len()
        );
        let NodeUp::SessionsPacked { gzip } = serde_json::from_slice(&packed)? else {
            panic!("not packed");
        };
        assert_eq!(NodeSessions::unpacked(&gzip)?, big);
        assert!(matches!(
            serde_json::from_slice(&plain)?,
            NodeUp::SessionsUpdated { .. }
        ));
        // Too small to be worth it.
        let small = listing(Vec::new());
        assert!(matches!(
            serde_json::from_slice(&sessions_frame(&small, true)?)?,
            NodeUp::SessionsUpdated { .. }
        ));
        // Unpacked past a frame's limit.
        use base64::Engine;
        let bomb = super::super::pack::gzip(&vec![b' '; MAX_REPLY + 1])?;
        let bomb = base64::engine::general_purpose::STANDARD.encode(bomb);
        assert!(NodeSessions::unpacked(&bomb).is_err());
        // A hello says the node packs; one from before says nothing and
        // reads as not packing.
        let hello: NodeUp = serde_json::from_value(serde_json::json!({
            "type": "hello", "os": "macos", "arch": "aarch64", "version": "0.35.0"
        }))?;
        assert!(matches!(hello, NodeUp::Hello { packed: false, .. }));
        let pack = serde_json::to_value(NodeDown::PackSessions {})?;
        assert_eq!(pack["type"], "pack_sessions");
        Ok(())
    }

    #[tokio::test]
    async fn the_control_plane_reads_the_nodes_word_before_the_stream() {
        let target = NodeStreamTarget::TimelineWatch {
            session_id: "s".into(),
            after: 0,
        };
        let (mut node, hub) = tokio::io::duplex(1024);
        send(&mut node, &Reply::Stream).await.unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut node, b"{\"line\":1}\n")
            .await
            .unwrap();
        let mut ready = await_ready(hub, &target).await.unwrap();
        let mut line = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut ready, &mut line)
            .await
            .unwrap();
        assert_eq!(line, "{\"line\":1}\n");

        let (mut node, hub) = tokio::io::duplex(1024);
        send(
            &mut node,
            &Reply::Refused {
                message: "no such session".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            await_ready(hub, &target).await.err().unwrap(),
            "no such session"
        );
        let (node, hub) = tokio::io::duplex(1024);
        drop(node);
        assert!(await_ready(hub, &target).await.is_err());
    }
}
