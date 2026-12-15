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
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
};
use tokio::sync::{Semaphore, mpsc, watch};

use super::{
    ATTACH_HANDSHAKE, Call, Client, HANDSHAKE, MAX_REPLY, Pipe, Reply, pack, read_message, send,
    session, telemetry,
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
/// How long a node gathers its sessions' changes before it lists them
/// again: a burst of hooks from many sessions at once is one listing, and
/// a busy node lists at most four times a second.
pub(crate) const SESSIONS_DEBOUNCE: Duration = Duration::from_millis(250);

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
        /// The node reads and writes gzipped frames ([`tunnel_frame`]) and
        /// gzipped timeline streams once the control plane says it does
        /// ([`NodeDown::EnableBinaryPack`]). Sent only when true: an older
        /// control plane leaves it unread and never says so.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        binary_pack: bool,
        /// The node serves a session's drops and file reads on reverse
        /// streams ([`NodeStreamTarget::SessionDrop`],
        /// [`NodeStreamTarget::SessionFileRead`], protocol v10). Sent only
        /// when true; an older node is never asked for one.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        drops: bool,
        /// The node serves `update_status` and `update_apply` calls. Sent
        /// only when true: an older node, which would drop its tunnel on a
        /// request it does not know, is never sent one.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        update: bool,
        /// Its own `[update] remote` is in force: an official Developer ID
        /// signed macOS install whose person confirmed it. The node checks
        /// this again on every `update_apply`; this is only what the
        /// control plane shows.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        update_remote: bool,
        /// A newer release the node knows of, from its own last check.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        update_available: Option<String>,
        /// Where the node's update stands
        /// ([`crate::update::UpdatePhase::name`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        update_phase: Option<String>,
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
    /// Either side may now send a frame gzipped ([`tunnel_frame`]), and
    /// the control plane asks for timeline streams gzipped: sent only to a
    /// node whose hello said `binary_pack`, as an older node refuses it,
    /// and in place of [`NodeDown::PackSessions`].
    EnableBinaryPack {},
    Keepalive {},
}

/// What a reverse stream serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeStreamTarget {
    /// One session's timeline as it grows: the lines `timeline_watch`
    /// writes on the local socket. `gzip`: a large line goes packed
    /// ([`pack_lines`]); asked only of a node that said `binary_pack`.
    TimelineWatch {
        session_id: String,
        after: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        gzip: bool,
    },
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
    /// A drop for one of the node's sessions, for the person: once the
    /// node accepts, `head.wire_size` bytes go down, and the node answers
    /// with a local IPC reply line, the staged path (protocol v10; asked
    /// only of a node that said `drops`).
    SessionDrop { head: crate::transfer::DropHead },
    /// A file of one of the node's sessions, for the person: once the node
    /// accepts, a local IPC reply line with its
    /// [`crate::transfer::FileHead`], then its bytes (protocol v10).
    SessionFileRead {
        session_id: String,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u64>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        gzip: bool,
    },
}

impl NodeStreamTarget {
    /// Its name in the log.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::TimelineWatch { .. } => "timeline_watch",
            Self::Attach { .. } => "attach",
            Self::Watch { .. } => "watch",
            Self::SessionDrop { .. } => "session_drop",
            Self::SessionFileRead { .. } => "session_file_read",
        }
    }

    /// The session it is of.
    pub fn session(&self) -> &str {
        match self {
            Self::TimelineWatch { session_id, .. } | Self::SessionFileRead { session_id, .. } => {
                session_id
            }
            Self::Attach { session, .. } | Self::Watch { session, .. } => session,
            Self::SessionDrop { head } => &head.session_id,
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
    /// It serves `update_status` and `update_apply` ([`NodeUp::Hello`]'s
    /// `update`): `false` for an older node, which is never sent either.
    pub update: bool,
    /// Its own `[update] remote` is in force.
    pub update_remote: bool,
    pub update_available: Option<String>,
    pub update_phase: Option<String>,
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
            update: true,
            update_remote: false,
            update_available: None,
            update_phase: None,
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

/// What marks a packed frame or line: `:gz <N>\n`, then `N` gzipped bytes.
/// JSON never starts with it.
const PACKED: &[u8] = b":gz ";

/// `plain` (without its newline) as `:gz <N>\n` and its `N` gzipped bytes,
/// one buffer, when it is at least [`pack::MIN_PACKED`] and that is
/// shorter than its line.
fn packed_line(plain: &[u8]) -> Option<Vec<u8>> {
    if plain.len() < pack::MIN_PACKED {
        return None;
    }
    let gzip = pack::gzip(plain).ok()?;
    let mut out = format!(":gz {}\n", gzip.len()).into_bytes();
    if out.len() + gzip.len() > plain.len() {
        return None;
    }
    out.extend_from_slice(&gzip);
    Some(out)
}

/// `frame` as the tunnel carries it, within the node protocol's limit
/// unpacked: one NDJSON line or, when `binary` (both sides said they read
/// it) and it saves anything, packed. One buffer either way, so a
/// keepalive never comes between a packed frame's head and its bytes.
pub(crate) fn tunnel_frame<T: Serialize>(frame: &T, binary: bool) -> anyhow::Result<Vec<u8>> {
    let mut plain = serde_json::to_vec(frame)?;
    ensure!(plain.len() < MAX_REPLY, "remote message too large");
    if binary && let Some(packed) = packed_line(&plain) {
        return Ok(packed);
    }
    plain.push(b'\n');
    Ok(plain)
}

/// The next frame on a tunnel, plain only.
pub(crate) async fn read_frame<T: DeserializeOwned, S: AsyncRead + Unpin>(
    stream: &mut Pipe<S>,
) -> anyhow::Result<T> {
    read_message(stream, MAX_REPLY).await
}

/// The next frame on a tunnel, packed ([`tunnel_frame`]) too when
/// `binary`, and whether it came packed. Packed, it may unpack to no more
/// than a frame may be.
pub(crate) async fn read_tunnel_frame<T: DeserializeOwned, S: AsyncRead + Unpin>(
    stream: &mut Pipe<S>,
    binary: bool,
) -> anyhow::Result<(T, bool)> {
    let line = read_line(stream, MAX_REPLY).await?;
    if binary && let Some(gzip) = read_packed(stream, &line, MAX_REPLY).await? {
        return Ok((
            serde_json::from_slice(&pack::gunzip(&gzip, MAX_REPLY)?)?,
            true,
        ));
    }
    Ok((serde_json::from_slice(&line)?, false))
}

/// One `\n`-terminated line of at most `limit` bytes, its newline kept.
async fn read_line<S: AsyncBufRead + Unpin>(
    stream: &mut S,
    limit: usize,
) -> anyhow::Result<Vec<u8>> {
    let mut line = Vec::new();
    let n = (&mut *stream)
        .take(u64::try_from(limit)? + 1)
        .read_until(b'\n', &mut line)
        .await?;
    if n == 0 {
        return Err(super::Closed.into());
    }
    ensure!(
        n <= limit && line.last() == Some(&b'\n'),
        "invalid remote message framing"
    );
    Ok(line)
}

/// When `line` is a packed one's head, its gzipped bytes (at most
/// `limit`), read off `stream`.
async fn read_packed<S: AsyncRead + Unpin>(
    stream: &mut S,
    line: &[u8],
    limit: usize,
) -> anyhow::Result<Option<Vec<u8>>> {
    let Some(len) = line.strip_prefix(PACKED) else {
        return Ok(None);
    };
    let len: usize = std::str::from_utf8(len)?
        .strip_suffix('\n')
        .context("invalid packed framing")?
        .parse()
        .context("invalid packed framing")?;
    ensure!(len <= limit, "a packed frame is too large");
    let mut gzip = vec![0; len];
    stream.read_exact(&mut gzip).await?;
    Ok(Some(gzip))
}

/// On the node: copy the `\n`-terminated lines `from` gives to `to`, each
/// one large enough and at most [`ipc::MAX_LINE`] packed ([`packed_line`])
/// when that is shorter, until `from` ends: a gzipped timeline stream.
pub(crate) async fn pack_lines<R, W>(mut from: R, mut to: W) -> anyhow::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut line = Vec::new();
    loop {
        line.clear();
        if from.read_until(b'\n', &mut line).await? == 0 {
            break;
        }
        let packed = match line.strip_suffix(b"\n") {
            Some(plain) if plain.len() <= ipc::MAX_LINE => packed_line(plain),
            _ => None,
        };
        to.write_all(packed.as_deref().unwrap_or(&line)).await?;
        to.flush().await?;
    }
    Ok(())
}

/// On the control plane: copy a gzipped timeline stream from `from` to
/// `to` as the plain lines it stands for, until `from` ends: a packed line
/// is unpacked (at most [`ipc::MAX_LINE`]), any other passed on, each at
/// most a line's limit.
pub(crate) async fn unpack_lines<R, W>(mut from: R, mut to: W) -> anyhow::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    loop {
        let mut line = match read_line(&mut from, ipc::MAX_LINE + 1).await {
            Ok(line) => line,
            Err(error) if error.is::<super::Closed>() => return Ok(()),
            Err(error) => return Err(error),
        };
        if let Some(gzip) = read_packed(&mut from, &line, ipc::MAX_LINE).await? {
            line = pack::gunzip(&gzip, ipc::MAX_LINE)?;
            line.push(b'\n');
        }
        to.write_all(&line).await?;
        to.flush().await?;
    }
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
    // Whether the control plane reads packed sessions, and gzipped
    // frames: it says so. A call's reply is sent from a task of its own.
    let mut packing = false;
    let binary = Arc::new(AtomicBool::new(false));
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
        binary_pack: true,
        drops: true,
        update: hello.update,
        update_remote: hello.update_remote,
        update_available: hello.update_available,
        update_phase: hello.update_phase,
    })?)
    .await
    .context("the compute node tunnel closed")?;
    connected.store(true, Ordering::SeqCst);
    tracing::info!("compute node tunnel up");
    let keepalive = frame(&NodeUp::Keepalive {})?;
    let calls = Arc::new(Semaphore::new(MAX_NODE_CALLS));
    let streams = Arc::new(Semaphore::new(MAX_NODE_STREAMS));
    // The control plane's frames are read on their own: a frame is never
    // cut off half read when the node's sessions change, and the silence
    // is counted from the last frame, not the last change.
    let (frames_tx, mut frames) = mpsc::channel::<anyhow::Result<NodeDown>>(MAX_NODE_CALLS);
    let _reader = {
        let binary = binary.clone();
        let mut silence = session::Silence::new(silence);
        AbortOnDrop(tokio::spawn(async move {
            let mut reader = Pipe::new(reader);
            loop {
                let next = tokio::time::timeout(
                    silence.limit(),
                    read_tunnel_frame::<NodeDown, _>(&mut reader, binary.load(Ordering::SeqCst)),
                )
                .await;
                let frame = match next {
                    Ok(Ok((frame, _))) => frame,
                    Ok(Err(error)) => {
                        let _ = frames_tx.send(Err(error)).await;
                        return;
                    }
                    Err(_) => {
                        let silent = anyhow::anyhow!("the control plane went silent");
                        let _ = frames_tx.send(Err(silent)).await;
                        return;
                    }
                };
                silence.heard(matches!(frame, NodeDown::Keepalive {}));
                // Said before the next frame is read: it may come gzipped.
                if matches!(frame, NodeDown::EnableBinaryPack {}) {
                    binary.store(true, Ordering::SeqCst);
                }
                if frames_tx.send(Ok(frame)).await.is_err() {
                    return;
                }
            }
        }))
    };
    let reading = async {
        // Since when changes wait to be listed.
        let mut dirty: Option<tokio::time::Instant> = None;
        loop {
            tokio::select! {
                next = frames.recv() => match next {
                    Some(Ok(NodeDown::Call { id, request, user_verified, caller_is_agent })) => {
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
                        let (handler, up, binary) = (handler.clone(), up.clone(), binary.clone());
                        tokio::spawn(async move {
                            let started = tokio::time::Instant::now();
                            let op = super::app::kind(&request);
                            let outcome = handler.call(*request, user_verified, caller_is_agent).await;
                            let answer = match outcome {
                                Ok(reply) => NodeUp::Reply { id, reply },
                                Err(message) => NodeUp::Refused { id, message },
                            };
                            let bytes = tunnel_frame(&answer, binary.load(Ordering::SeqCst))
                                .or_else(|_| frame(&NodeUp::Refused {
                                    id,
                                    message: "the reply is too large for the node tunnel".into(),
                                }));
                            let total = started.elapsed();
                            let bytes_wire = bytes.as_ref().map_or(0, Vec::len);
                            if total > telemetry::SLOW {
                                tracing::warn!(target: telemetry::TARGET, op, total_ms = telemetry::ms(total), bytes_wire, via_node = true, "rpc");
                            } else {
                                tracing::debug!(target: telemetry::TARGET, op, total_ms = telemetry::ms(total), bytes_wire, via_node = true, "rpc");
                            }
                            if let Ok(bytes) = bytes {
                                let _ = up.send(bytes).await;
                            }
                            drop(permit);
                        });
                    }
                    Some(Ok(NodeDown::OpenStream { stream_id, target })) => {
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
                    Some(Ok(NodeDown::PackSessions {})) => packing = true,
                    // The reader took it already.
                    Some(Ok(NodeDown::EnableBinaryPack {} | NodeDown::Keepalive {})) => {}
                    Some(Err(error)) => return Err(error),
                    None => return Ok(()),
                },
                // Changes that come while one waits are listed with it.
                () = handler.changed() => {
                    dirty.get_or_insert_with(tokio::time::Instant::now);
                }
                () = async {
                    match dirty {
                        Some(since) => tokio::time::sleep_until(since + SESSIONS_DEBOUNCE).await,
                        None => std::future::pending().await,
                    }
                } => {
                    dirty = None;
                    let started = tokio::time::Instant::now();
                    let now = handler.sessions().await;
                    let build = started.elapsed();
                    // An idle node's listing differs only in how long ago
                    // someone typed: nothing to send.
                    let changed = !now.unchanged_since(&last, last_at.elapsed());
                    let mut bytes_raw = 0;
                    if changed {
                        let binary = binary.load(Ordering::SeqCst);
                        let bytes = sessions_frame(&now, packing, binary)?;
                        bytes_raw = bytes.len();
                        if up.send(bytes).await.is_err() {
                            return Ok(());
                        }
                    }
                    log_fanout(&now, build, bytes_raw, changed);
                    if changed {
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

/// Aborts its task when dropped: a tunnel's reader ends with the tunnel.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Log a node's listing: how many rows, how many running, how long it
/// took to build and how large it went (nothing when unchanged).
fn log_fanout(sessions: &NodeSessions, build: Duration, bytes_raw: usize, changed: bool) {
    let rows = sessions.sessions.len() + sessions.local_sessions.len();
    let running = sessions
        .sessions
        .iter()
        .filter(|row| row.is_running())
        .count();
    let build_ms = telemetry::ms(build);
    if build > telemetry::SLOW_FANOUT {
        tracing::warn!(target: telemetry::TARGET, rows, running, build_ms, bytes_raw, changed, "sessions_fanout");
    } else {
        tracing::debug!(target: telemetry::TARGET, rows, running, build_ms, bytes_raw, changed, "sessions_fanout");
    }
}

/// `sessions` as the frame the control plane reads: gzipped whole when it
/// reads gzipped frames (`binary`), else packed when it reads that; either
/// only when it saves anything.
fn sessions_frame(sessions: &NodeSessions, packing: bool, binary: bool) -> anyhow::Result<Vec<u8>> {
    let updated = NodeUp::SessionsUpdated {
        sessions: sessions.sessions.clone(),
        local_sessions: sessions.local_sessions.clone(),
    };
    if binary {
        return tunnel_frame(&updated, true);
    }
    let plain = frame(&updated);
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
    let started = tokio::time::Instant::now();
    let opened = client
        .call(Call::NodeStream { stream_id }, false, HANDSHAKE)
        .await;
    let (kind, open_ms) = (target.kind(), telemetry::ms(started.elapsed()));
    if opened.is_err() || started.elapsed() > telemetry::SLOW {
        tracing::warn!(target: telemetry::TARGET, kind, via_node = true, open_ms, ok = opened.is_ok(), "stream_open");
    } else {
        tracing::debug!(target: telemetry::TARGET, kind, via_node = true, open_ms, "stream_open");
    }
    match opened {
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

/// A packed frame that unpacks to one byte more than a frame may be.
#[cfg(test)]
pub(crate) fn bomb_for_test() -> Vec<u8> {
    let bomb = pack::gzip(&vec![b' '; MAX_REPLY + 1]).unwrap();
    let mut frame = format!(":gz {}\n", bomb.len()).into_bytes();
    frame.extend_from_slice(&bomb);
    frame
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
        let plain = sessions_frame(&big, false, false)?;
        let packed = sessions_frame(&big, true, false)?;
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
            serde_json::from_slice(&sessions_frame(&small, true, false)?)?,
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

    /// A large timeline page, as a cross-node `Reply` carries it.
    fn big_reply() -> ipc::Reply {
        ipc::Reply::ok(&serde_json::json!({
            "items": (0..400)
                .map(|i| serde_json::json!({
                    "seq": i,
                    "role": "assistant",
                    "text": format!("a line of the transcript, number {i}, much like the others"),
                }))
                .collect::<Vec<_>>(),
        }))
    }

    /// The bytes `frames` make on a tunnel, read back with `binary`.
    async fn read_back<T: DeserializeOwned>(
        frames: &[Vec<u8>],
        binary: bool,
    ) -> Vec<anyhow::Result<(T, bool)>> {
        let mut wire = Pipe::new(std::io::Cursor::new(frames.concat()));
        let mut out = Vec::new();
        loop {
            match read_tunnel_frame::<T, _>(&mut wire, binary).await {
                Err(error) if error.is::<super::super::Closed>() => return out,
                Err(error) => {
                    out.push(Err(error));
                    return out;
                }
                Ok(frame) => out.push(Ok(frame)),
            }
        }
    }

    /// With binary packing on, a large reply, call or listing goes as
    /// `:gz <N>` and its raw gzipped bytes: several times smaller than its
    /// line, no base64, and read back whole between plain frames.
    #[tokio::test]
    async fn large_frames_go_gzipped_raw_between_plain_ones() -> anyhow::Result<()> {
        let reply = NodeUp::Reply {
            id: 9,
            reply: big_reply(),
        };
        let plain = tunnel_frame(&reply, false)?;
        assert_eq!(plain, frame(&reply)?);
        let packed = tunnel_frame(&reply, true)?;
        assert!(packed.starts_with(b":gz "));
        assert!(
            packed.len() * 3 < plain.len(),
            "{} vs {}",
            packed.len(),
            plain.len()
        );
        // The head says exactly how many raw bytes follow: no base64.
        let head_end = packed.iter().position(|b| *b == b'\n').unwrap();
        let len: usize = std::str::from_utf8(&packed[4..head_end])?.parse()?;
        assert_eq!(head_end + 1 + len, packed.len());
        assert_eq!(
            pack::gunzip(&packed[head_end + 1..], MAX_REPLY)?,
            &plain[..plain.len() - 1]
        );

        let keepalive = tunnel_frame(&NodeUp::Keepalive {}, true)?;
        assert_eq!(
            keepalive, b"{\"type\":\"keepalive\"}\n",
            "small frames stay plain"
        );
        let frames = [
            keepalive.clone(),
            packed.clone(),
            keepalive.clone(),
            packed.clone(),
        ];
        let read = read_back::<NodeUp>(&frames, true).await;
        assert_eq!(read.len(), 4);
        for (i, frame) in read.into_iter().enumerate() {
            let (frame, was_packed) = frame?;
            assert_eq!(was_packed, i % 2 == 1);
            if was_packed {
                let NodeUp::Reply { id: 9, reply } = frame else {
                    panic!("not the reply");
                };
                assert_eq!(
                    serde_json::to_value(reply)?,
                    serde_json::to_value(big_reply())?
                );
            }
        }
        // A reader that did not turn packing on refuses the frame.
        assert!(read_back::<NodeUp>(&[packed], false).await[0].is_err());

        // A call down to the node.
        let call = NodeDown::Call {
            id: 4,
            request: Box::new(Request::Checkpoint {
                session: Default::default(),
                summary: None,
                progress: Some("progress, done and to do. ".repeat(200)),
                decisions: None,
                open: None,
                push: false,
                id: None,
            }),
            user_verified: true,
            caller_is_agent: false,
        };
        let (plain, packed) = (tunnel_frame(&call, false)?, tunnel_frame(&call, true)?);
        assert!(
            packed.len() * 3 < plain.len(),
            "{} vs {}",
            packed.len(),
            plain.len()
        );
        let read = read_back::<NodeDown>(&[packed], true).await;
        let Ok((
            NodeDown::Call {
                id: 4,
                request,
                user_verified: true,
                ..
            },
            true,
        )) = &read[0]
        else {
            panic!("not the call: {:?}", read[0].as_ref().err());
        };
        let NodeDown::Call { request: sent, .. } = &call else {
            unreachable!();
        };
        assert_eq!(request, sent);

        // A listing, gzipped whole rather than base64 in JSON.
        let big = listing(
            (0..40)
                .map(|i| row(&format!("s{i}"), "a transcript title", Some(i)))
                .collect(),
        );
        let plain = sessions_frame(&big, false, false)?;
        let base64 = sessions_frame(&big, true, false)?;
        let raw = sessions_frame(&big, true, true)?;
        assert!(
            raw.len() * 3 < plain.len(),
            "{} vs {}",
            raw.len(),
            plain.len()
        );
        assert!(
            raw.len() < base64.len(),
            "{} vs {}",
            raw.len(),
            base64.len()
        );
        let read = read_back::<NodeUp>(&[raw], true).await;
        let Ok((
            NodeUp::SessionsUpdated {
                sessions,
                local_sessions,
            },
            true,
        )) = &read[0]
        else {
            panic!("not the listing");
        };
        assert_eq!(&listing(sessions.clone()), &big);
        assert!(local_sessions.is_empty());
        // Small, it stays a plain line.
        let small = sessions_frame(&listing(Vec::new()), true, true)?;
        assert!(small.starts_with(b"{"));
        Ok(())
    }

    /// A packed frame may not stand for more than a frame may be, nor say
    /// it is longer than that, nor be anything but gzip.
    #[tokio::test]
    async fn a_packed_frame_too_large_or_malformed_is_refused() -> anyhow::Result<()> {
        // Unpacks past the limit.
        let bomb = pack::gzip(&vec![b' '; MAX_REPLY + 1])?;
        let mut frame = format!(":gz {}\n", bomb.len()).into_bytes();
        frame.extend_from_slice(&bomb);
        let error = read_back::<NodeUp>(&[frame], true)
            .await
            .remove(0)
            .unwrap_err();
        assert!(error.to_string().contains("too large"), "{error}");
        // Says it is longer than a frame may be.
        let huge = format!(":gz {}\n", MAX_REPLY + 1).into_bytes();
        assert!(read_back::<NodeUp>(&[huge], true).await[0].is_err());
        // Not a length, or not gzip.
        assert!(read_back::<NodeUp>(&[b":gz x\n".to_vec()], true).await[0].is_err());
        let mut junk = b":gz 8\n".to_vec();
        junk.extend_from_slice(b"not gzip");
        assert!(read_back::<NodeUp>(&[junk], true).await[0].is_err());
        // Too large to send at all, packed or not.
        let over = NodeUp::Refused {
            id: 1,
            message: " ".repeat(MAX_REPLY),
        };
        assert!(tunnel_frame(&over, true).is_err());
        Ok(())
    }

    /// A node says it serves update calls only when it does; a hello from
    /// before (0.37.x) reads as not serving them, so it is never sent one.
    #[test]
    fn the_update_capability_is_said_only_when_true() -> anyhow::Result<()> {
        let older: NodeUp = serde_json::from_value(serde_json::json!({
            "type": "hello", "os": "macos", "arch": "aarch64", "version": "0.37.2",
            "packed": true, "binary_pack": true, "drops": true
        }))?;
        assert!(matches!(
            older,
            NodeUp::Hello {
                update: false,
                update_remote: false,
                update_available: None,
                update_phase: None,
                ..
            }
        ));
        let this = NodeHello::this_machine(Vec::new(), Vec::new());
        assert!(this.update, "this build serves update calls");
        assert!(!this.update_remote, "remote updates are off by default");
        let hello = |update: bool, remote: bool| NodeUp::Hello {
            os: "macos".into(),
            arch: "aarch64".into(),
            version: "0.38.0".into(),
            profiles: Vec::new(),
            trusted_repos: Vec::new(),
            sessions: Vec::new(),
            local_sessions: Vec::new(),
            hardware: None,
            packed: true,
            binary_pack: true,
            drops: true,
            update,
            update_remote: remote,
            update_available: None,
            update_phase: None,
        };
        let quiet = serde_json::to_value(hello(false, false))?;
        for key in [
            "update",
            "update_remote",
            "update_available",
            "update_phase",
        ] {
            assert!(quiet.get(key).is_none(), "{key}");
        }
        let said = serde_json::to_value(hello(true, true))?;
        assert_eq!(said["update"], true);
        assert_eq!(said["update_remote"], true);
        Ok(())
    }

    /// The hello says the node packs whole frames only when it does, and
    /// one from before reads as not doing so; the control plane's word for
    /// it is a frame of its own; a timeline asks for gzip only when true.
    #[test]
    fn binary_packing_is_said_only_when_true() -> anyhow::Result<()> {
        let hello = |binary_pack| NodeUp::Hello {
            os: "macos".into(),
            arch: "aarch64".into(),
            version: "1".into(),
            profiles: Vec::new(),
            trusted_repos: Vec::new(),
            sessions: Vec::new(),
            local_sessions: Vec::new(),
            hardware: None,
            packed: true,
            binary_pack,
            drops: false,
            update: false,
            update_remote: false,
            update_available: None,
            update_phase: None,
        };
        assert!(
            serde_json::to_value(hello(false))?
                .get("binary_pack")
                .is_none()
        );
        assert_eq!(serde_json::to_value(hello(true))?["binary_pack"], true);
        let v8: NodeUp = serde_json::from_value(serde_json::json!({
            "type": "hello", "os": "macos", "arch": "aarch64", "version": "0.35.1", "packed": true
        }))?;
        assert!(matches!(
            v8,
            NodeUp::Hello {
                packed: true,
                binary_pack: false,
                ..
            }
        ));
        assert_eq!(
            serde_json::to_value(NodeDown::EnableBinaryPack {})?,
            serde_json::json!({"type": "enable_binary_pack"})
        );
        let plain = NodeStreamTarget::TimelineWatch {
            session_id: "s".into(),
            after: 3,
            gzip: false,
        };
        assert_eq!(
            serde_json::to_value(&plain)?,
            serde_json::json!({"kind": "timeline_watch", "session_id": "s", "after": 3})
        );
        let gzip: NodeStreamTarget = serde_json::from_value(serde_json::json!({
            "kind": "timeline_watch", "session_id": "s", "after": 3, "gzip": true
        }))?;
        assert!(matches!(
            gzip,
            NodeStreamTarget::TimelineWatch { gzip: true, .. }
        ));
        Ok(())
    }

    /// A gzipped timeline stream: each large line packed, each small one
    /// plain, and the control plane's side gives back the plain lines as
    /// they were, one by one as they come.
    #[tokio::test]
    async fn a_gzipped_timeline_stream_reads_back_as_its_lines() -> anyhow::Result<()> {
        let big = format!("{{\"items\":\"{}\"}}\n", "a timeline item. ".repeat(500));
        let small = "{\"live\":1}\n".to_owned();
        let lines = [big.clone(), small.clone(), big.clone(), small.clone()].concat();
        let mut packed = Vec::new();
        pack_lines(lines.as_bytes(), &mut packed).await?;
        assert!(
            packed.len() * 3 < lines.len(),
            "{} vs {}",
            packed.len(),
            lines.len()
        );
        assert!(packed.starts_with(b":gz "));
        let mut unpacked = Vec::new();
        unpack_lines(packed.as_slice(), &mut unpacked).await?;
        assert_eq!(String::from_utf8(unpacked)?, lines);

        // Live: each line reaches the client as soon as it is written.
        let (node, hub) = tokio::io::duplex(1 << 16);
        let (mut timeline, lines_in) = tokio::io::duplex(1 << 16);
        let packing = tokio::spawn(pack_lines(tokio::io::BufReader::new(lines_in), node));
        let (client, mut seen) = tokio::io::duplex(1 << 16);
        let relay = tokio::spawn(unpack_lines(tokio::io::BufReader::new(hub), client));
        let mut seen_lines = tokio::io::BufReader::new(&mut seen);
        for line in [&big, &small, &big] {
            timeline.write_all(line.as_bytes()).await?;
            let mut got = String::new();
            tokio::time::timeout(Duration::from_secs(5), seen_lines.read_line(&mut got)).await??;
            assert_eq!(&got, line);
        }
        drop(timeline);
        packing.await??;
        relay.await??;

        // A packed line may not stand for more than a line may be.
        let bomb = pack::gzip(&vec![b' '; ipc::MAX_LINE + 1])?;
        let mut wire = format!(":gz {}\n", bomb.len()).into_bytes();
        wire.extend_from_slice(&bomb);
        assert!(
            unpack_lines(wire.as_slice(), tokio::io::sink())
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_control_plane_reads_the_nodes_word_before_the_stream() {
        let target = NodeStreamTarget::TimelineWatch {
            session_id: "s".into(),
            after: 0,
            gzip: false,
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
