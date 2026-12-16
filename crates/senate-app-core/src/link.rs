//! The app's connection to the developer-machine daemon (`senated
//! --machine`), and the [`Driver`] that keeps a [`Model`] current from it.
//!
//! A [`Link`] reaches the daemon one of two ways: its socket on this
//! machine (`bridge.sock`), or a paired Mac over the local network (the
//! remote listener's protocol v5, mutually authenticated TLS with pinned
//! keys). Either way the requests and their replies are the bridge's IPC
//! types, line for line: the Mac serves a paired device's request as the
//! signed app's own, within the device's grant. A Mac that speaks protocol
//! v9 sends the long ones gzipped, and they are unpacked here
//! ([`remote::unpack_line`]).
//!
//! Requests use the bridge's own clients ([`ipc::request`],
//! [`remote::Client`]). The streams are read here: `watch` answers once and
//! then keeps writing [`WatchEvent`] lines.
//!
//! Nothing here knows about a UI; the FFI facade (and the tests) are a
//! [`Sink`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use senate_core::alias::KnownAliases;
use senate_core::{CommitteeId, Locale, SenatorName};
use senate_machine::approvals::Approval;
use senate_machine::ipc::{
    self, ActivityBatch, ApprovalsReply, ApproveReply, ClientError, DocketReply, InboxReply,
    MAX_LINE, Posted, Reply, Request, SessionRow, SessionSelector, SessionsReply, TimelineUpdate,
    WatchEvent,
};
use senate_machine::local::Stream as UnixStream;
use senate_machine::remote::{self, AppStream, Credentials};
use senate_machine::transfer;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::model::{Action, Effects, Failure, Model, Notice, Offline, ReadOf, Refresh, message};

/// How often `sessions` is read at most while the daemon keeps saying it
/// changed.
const SESSIONS_EVERY: Duration = Duration::from_millis(300);
/// How many of the driver's own reads (a status sweep's, a line's) are on
/// their way at once: a sweep of ~20 reads takes a few round trips instead
/// of twenty, and a paired Mac's request session (16 in flight) keeps room
/// for what the person taps meanwhile. `sessions` reads outside it, one at
/// a time.
pub const REFRESH_CONCURRENCY: usize = 4;
/// A request slower than this is logged (`senate::link`, warn).
const SLOW_CALL: Duration = Duration::from_millis(500);
/// The diagnostics target of the link: connects, sweeps, slow requests.
const LOG: &str = "senate::link";
/// The least time between two snapshots handed to the sink while the model
/// keeps changing: one frame in two or three, sooner than a person sees.
pub const PUBLISH_EVERY: Duration = Duration::from_millis(40);
/// How often the aliases are read again on a status sweep.
const ALIASES_EVERY: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Local reads.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Ops that append to the server's log through the daemon.
const WRITE_TIMEOUT: Duration = Duration::from_secs(20);
/// A pause: the daemon's own wait for the checkpoint, and a margin.
const PAUSE_TIMEOUT: Duration = Duration::from_secs(senate_machine::ipc::PAUSE_TIMEOUT_SECS + 45);
/// Ensuring the default secretary may start it: as long as a spawn.
const SPAWN_TIMEOUT: Duration =
    Duration::from_secs(senate_machine::host::REQUEST_TIMEOUT.as_secs() + 15);
/// Installing a release: a download of up to a few hundred MiB, its
/// checks and the swap, on the daemon's side.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(20 * 60);

tokio::task_local! {
    /// The person verified themselves on this device (Face ID, Touch ID)
    /// for the request being made: a paired Mac serves a Speaker-level
    /// request only so. The local daemon confirms on its own and ignores it.
    pub static USER_VERIFIED: bool;
}

/// Where the daemon is.
#[derive(Debug, Clone)]
pub enum Link {
    /// Its socket on this machine.
    Local(PathBuf),
    /// A paired Mac over the network.
    Remote(Arc<RemoteLink>),
}

/// A paired Mac: one long connection for the app's requests (protocol
/// v6, made again when lost; single calls to an older Mac), whose address
/// can change.
pub struct RemoteLink {
    session: remote::AppSession,
    /// The Mac it is, whatever its address: its pinned certificate.
    identity: String,
}

impl std::fmt::Debug for RemoteLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RemoteLink({})", self.session.at())
    }
}

impl RemoteLink {
    pub(crate) fn client(&self) -> remote::Client {
        self.session.client()
    }

    /// Drop the request connection: the next request makes another.
    pub fn reset(&self) {
        self.session.reset();
    }

    /// Whether the request connection is open now.
    pub fn session_connected(&self) -> bool {
        self.session.connected()
    }

    /// Whether the open request connection packs its long frames (a Mac
    /// that speaks protocol v9).
    pub fn session_packed(&self) -> bool {
        self.session.packed()
    }
}

/// A file read on this machine's socket, as a byte stream.
struct LocalFile(ipc::FileStream);

impl AsyncRead for LocalFile {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(self.0.body()).poll_read(cx, buf)
    }
}

/// A remote failure as the local client's: a refusal is the daemon's,
/// a connection that fails is a daemon not running there.
fn remote_error(at: std::net::SocketAddr, error: anyhow::Error) -> ClientError {
    if let Some(refused) = error.downcast_ref::<remote::Refused>() {
        return ClientError::Remote(ipc::IpcError::new("remote_refused", refused.0.clone()));
    }
    if error
        .chain()
        .any(|cause| cause.is::<tokio::time::error::Elapsed>())
    {
        return ClientError::Timeout;
    }
    if let Some(io) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
        && matches!(
            io.kind(),
            std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::HostUnreachable
                | std::io::ErrorKind::NetworkUnreachable
                | std::io::ErrorKind::AddrNotAvailable
        )
    {
        return ClientError::Connect {
            path: PathBuf::from(at.to_string()),
            source: std::io::Error::new(io.kind(), io.to_string()),
        };
    }
    ClientError::Protocol(format!("{error:#}"))
}

impl Link {
    /// The daemon's socket on this machine.
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self::Local(socket.into())
    }

    /// A paired Mac, with the keys the app keeps for it.
    pub fn remote(credentials: &Credentials) -> anyhow::Result<Self> {
        let identity = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            credentials.cert.hash(&mut hasher);
            format!("remote:{:016x}", hasher.finish())
        };
        Ok(Self::Remote(Arc::new(RemoteLink {
            session: remote::AppSession::new(remote::Client::from_credentials(credentials)?),
            identity,
        })))
    }

    /// The local socket, for a local link.
    pub fn socket(&self) -> Option<&Path> {
        match self {
            Self::Local(socket) => Some(socket),
            Self::Remote(_) => None,
        }
    }

    /// Where the daemon is, for a log line.
    pub fn describe(&self) -> String {
        match self {
            Self::Local(socket) => socket.display().to_string(),
            Self::Remote(remote) => remote.session.at().to_string(),
        }
    }

    /// Which daemon this is, whatever address it is reached at: its socket
    /// here, a paired Mac's pinned certificate there. What the model shows
    /// of one daemon is not shown as another's.
    pub fn identity(&self) -> String {
        match self {
            Self::Local(socket) => format!("local:{}", socket.display()),
            Self::Remote(remote) => remote.identity.clone(),
        }
    }

    /// Reach a paired Mac at another address from now on (found again on
    /// the network). Its pinned key still decides whether it is the one.
    /// Nothing for a local link.
    pub fn update_endpoint(&self, at: std::net::SocketAddr) -> bool {
        let Self::Remote(remote) = self else {
            return false;
        };
        remote.session.set_endpoint(at)
    }

    /// One request: on a fresh connection here, on the paired Mac's
    /// request session there.
    pub async fn call<T: DeserializeOwned>(&self, request: &Request) -> Result<T, ClientError> {
        let mut timeout = match request {
            Request::Answer { .. }
            | Request::Take { .. }
            | Request::Task { .. }
            | Request::Stop { .. }
            | Request::Hibernate { .. }
            | Request::Restore { .. }
            | Request::Say { .. }
            | Request::Conference(
                ipc::ConferenceRequest::Convene { .. }
                | ipc::ConferenceRequest::Rsvp { .. }
                | ipc::ConferenceRequest::Signoff { .. }
                | ipc::ConferenceRequest::Escalate { .. }
                | ipc::ConferenceRequest::Start { .. }
                | ipc::ConferenceRequest::Post { .. }
                | ipc::ConferenceRequest::Adjourn { .. },
            )
            | Request::ProposalResolve { .. }
            | Request::AgendaPut { .. }
            | Request::OrderRunNow { .. }
            | Request::OrderStatePut { .. }
            | Request::OrderMatterDelete { .. }
            | Request::OrderTokenManage { .. }
            | Request::UpdatePolicyConfirm { .. } => WRITE_TIMEOUT,
            Request::UpdateApply { .. } => UPDATE_TIMEOUT,
            // It waits for the agent's checkpoint (30 s by default) and snapshot.
            Request::Pause { .. } => PAUSE_TIMEOUT,
            Request::EnsureSecretary
            | Request::Spawn { .. }
            | Request::Resume { .. }
            | Request::Wake { .. } => SPAWN_TIMEOUT,
            _ => READ_TIMEOUT,
        };
        // A request that waits on purpose (for the person, a checkpoint, a
        // spawn) is not slow when it takes long.
        let waits = senate_machine::app_confirmation::required(request)
            || timeout != READ_TIMEOUT && timeout != WRITE_TIMEOUT;
        if senate_machine::app_confirmation::required(request) {
            timeout += Duration::from_secs(65);
        }
        let started = Instant::now();
        let result = self.call_inner(request, timeout).await;
        let elapsed = started.elapsed();
        if !waits && elapsed >= SLOW_CALL {
            tracing::warn!(
                target: LOG,
                kind = request_kind(request),
                link = %self.describe(),
                elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                ok = result.is_ok(),
                "slow request"
            );
        }
        result
    }

    async fn call_inner<T: DeserializeOwned>(
        &self,
        request: &Request,
        timeout: Duration,
    ) -> Result<T, ClientError> {
        match self {
            Self::Local(socket) => ipc::request(socket, request, CONNECT_TIMEOUT, timeout).await,
            Self::Remote(remote) => {
                let verified = USER_VERIFIED.try_with(|v| *v).unwrap_or(false);
                let at = remote.session.at();
                let reply = remote
                    .session
                    .call(request, verified, CONNECT_TIMEOUT + timeout)
                    .await
                    .map_err(|e| remote_error(at, e))?;
                match (reply.ok, reply.result, reply.error) {
                    (true, result, _) => serde_json::from_value(result.unwrap_or(Value::Null))
                        .map_err(|e| ClientError::Protocol(e.to_string())),
                    (false, _, Some(e)) => Err(ClientError::Remote(e)),
                    (false, _, None) => Err(ClientError::Protocol("error without detail".into())),
                }
            }
        }
    }

    /// Open a stream: `request` on its own connection, whose lines follow.
    async fn open(&self, request: &Request) -> Result<WatchStream, ClientError> {
        let mut idle = None;
        let mut packed = false;
        let reader: Box<dyn AsyncRead + Send + Unpin> =
            match self {
                Self::Local(socket) => {
                    let mut stream =
                        match tokio::time::timeout(CONNECT_TIMEOUT, UnixStream::connect(socket))
                            .await
                        {
                            Ok(Ok(s)) => s,
                            Ok(Err(source)) => {
                                return Err(ClientError::Connect {
                                    path: socket.clone(),
                                    source,
                                });
                            }
                            Err(_) => return Err(ClientError::Timeout),
                        };
                    // Through `request_line`, like every other request: the
                    // daemon serves a stream only to a caller it can identify,
                    // and that is where the app's proof is attached.
                    let line = ipc::request_line(socket, request).await?;
                    stream.write_all(&line).await?;
                    Box::new(stream)
                }
                Self::Remote(remote) => {
                    let stream = match request {
                        Request::Watch { .. } => AppStream::Watch,
                        Request::TimelineWatch { session_id, after } => AppStream::Timeline {
                            session_id: session_id.clone(),
                            after: *after,
                        },
                        Request::ActivityWatch { committees, after } => AppStream::Activity {
                            committees: committees.clone(),
                            after: after.clone(),
                        },
                        _ => return Err(ClientError::Protocol("not a stream".into())),
                    };
                    let client = remote.client();
                    let (stream, mode) = client
                        .app_stream_packed(stream)
                        .await
                        .map_err(|e| remote_error(client.at(), e))?;
                    // A Mac from before 0.37.2 sends keepalives every 25 s;
                    // allow 60 s until a fast (10 s) keepalive proves 25 s is safe.
                    idle = mode.kept_alive().then_some(remote::LEGACY_SILENCE_LIMIT);
                    packed = mode.packed();
                    Box::new(stream)
                }
            };
        Ok(WatchStream {
            reader: BufReader::new(reader),
            idle,
            last_read: tokio::time::Instant::now(),
            packed,
        })
    }

    /// Stage one file's `bytes` as `name` for session `session_id`, on
    /// whichever machine runs it, gzipped on the way when that is shorter.
    /// `from_terminal`: a paste into a terminal, which a paired device's
    /// `attach` grant allows too. `progress` is told the bytes sent.
    pub(crate) async fn session_drop(
        &self,
        session_id: String,
        name: String,
        bytes: &[u8],
        from_terminal: bool,
        mut progress: impl FnMut(u64, u64) + Send,
    ) -> Result<String, ClientError> {
        match self {
            Self::Local(socket) => {
                let (body, gzip) = transfer::pack_bytes(bytes);
                let head = transfer::DropHead {
                    session_id,
                    name,
                    kind: transfer::DropKind::File,
                    wire_size: body.len() as u64,
                    gzip,
                };
                let (total, wire) = (bytes.len() as u64, body.len().max(1) as u64);
                ipc::IpcClient::connect(socket, CONNECT_TIMEOUT)
                    .await?
                    .session_upload(head, &mut &body[..], |sent| {
                        progress(sent * total / wire, total)
                    })
                    .await
            }
            Self::Remote(link) => {
                let client = link.client();
                client
                    .session_drop_bytes(session_id, name, bytes, from_terminal, progress)
                    .await
                    .map_err(|e| remote_error(client.at(), e))
            }
        }
    }

    /// Stage the file or folder at `path` on this device for session
    /// `session_id`: a folder (a macOS package too) goes as a gzipped tar,
    /// packed into a temporary file first, never whole in memory; a file
    /// streams from disk. `progress` is told the bytes sent of the total
    /// (a folder's files' bytes, or the file's).
    pub(crate) async fn session_drop_path(
        &self,
        session_id: String,
        path: PathBuf,
        from_terminal: bool,
        mut report: impl FnMut(u64, u64) + Send,
    ) -> Result<String, ClientError> {
        let prepared =
            tokio::task::spawn_blocking(move || transfer::Prepared::from_path(&path, |_| {}))
                .await
                .map_err(|e| ClientError::Protocol(e.to_string()))?
                .map_err(|e| ClientError::Protocol(e.to_string()))?;
        match self {
            Self::Local(socket) => {
                let head = prepared.head(session_id);
                let total = prepared.plain_size.max(prepared.wire_size);
                let wire = prepared.wire_size.max(1);
                let mut body = tokio::fs::File::from_std(prepared.body);
                ipc::IpcClient::connect(socket, CONNECT_TIMEOUT)
                    .await?
                    .session_upload(head, &mut body, |sent| report(sent * total / wire, total))
                    .await
            }
            Self::Remote(link) => {
                let client = link.client();
                client
                    .session_drop_stream(session_id, prepared, from_terminal, report)
                    .await
                    .map_err(|e| remote_error(client.at(), e))
            }
        }
    }

    /// Open `path` of session `session_id` for reading, on whichever
    /// machine runs it: its head, and the stream its bytes follow on.
    /// Refused before any byte when it is larger than `max_bytes`.
    pub(crate) async fn session_file_read(
        &self,
        session_id: String,
        path: String,
        max_bytes: Option<u64>,
    ) -> Result<(transfer::FileHead, Box<dyn AsyncRead + Send + Unpin>), ClientError> {
        match self {
            Self::Local(socket) => {
                let stream = ipc::IpcClient::connect(socket, CONNECT_TIMEOUT)
                    .await?
                    .session_file_read(session_id, path, max_bytes)
                    .await?;
                let head = stream.head.clone();
                Ok((head, Box::new(LocalFile(stream))))
            }
            Self::Remote(link) => {
                let client = link.client();
                let (head, stream) = client
                    .session_file_read(session_id, path, max_bytes, true)
                    .await
                    .map_err(|e| remote_error(client.at(), e))?;
                Ok((head, Box::new(stream)))
            }
        }
    }

    /// Open a `watch` stream.
    pub async fn watch(&self) -> Result<WatchStream, ClientError> {
        let mut stream = self.open(&Request::Watch { app: true }).await?;
        let first = tokio::time::timeout(READ_TIMEOUT, stream.content_line())
            .await
            .map_err(|_| ClientError::Timeout)??
            .ok_or_else(|| ClientError::Protocol("connection closed".into()))?;
        let reply: Reply =
            serde_json::from_str(&first).map_err(|e| ClientError::Protocol(e.to_string()))?;
        match (reply.ok, reply.error) {
            (true, _) => Ok(stream),
            (false, Some(e)) => Err(ClientError::Remote(e)),
            (false, None) => Err(ClientError::Protocol("error without detail".into())),
        }
    }
}

impl Link {
    /// Follow one session's timeline (`timeline_watch`) from after `after`:
    /// its own connection, whose lines are [`TimelineUpdate`]s, the first
    /// one the catch-up. A refusal comes as a reply instead.
    pub async fn timeline_watch(
        &self,
        session_id: &str,
        after: u64,
    ) -> Result<TimelineStream, ClientError> {
        let mut lines = self
            .open(&Request::TimelineWatch {
                session_id: session_id.to_string(),
                after,
            })
            .await?;
        let first = tokio::time::timeout(READ_TIMEOUT, lines.content_line())
            .await
            .map_err(|_| ClientError::Timeout)??
            .ok_or_else(|| ClientError::Protocol("connection closed".into()))?;
        if let Ok(update) = serde_json::from_str::<TimelineUpdate>(&first) {
            return Ok(TimelineStream {
                lines,
                first: Some(update),
            });
        }
        let reply: Reply =
            serde_json::from_str(&first).map_err(|e| ClientError::Protocol(e.to_string()))?;
        Err(match reply.error {
            Some(e) => ClientError::Remote(e),
            None => ClientError::Protocol("timeline_watch: no update".into()),
        })
    }
}

impl Link {
    pub(crate) async fn activity_watch(
        &self,
        request: &Request,
    ) -> Result<ActivityStream, ClientError> {
        let mut lines = self.open(request).await?;
        let first = tokio::time::timeout(READ_TIMEOUT, lines.content_line())
            .await
            .map_err(|_| ClientError::Timeout)??
            .ok_or_else(|| ClientError::Protocol("connection closed".into()))?;
        if let Ok(batch) = serde_json::from_str::<ActivityBatch>(&first) {
            return Ok(ActivityStream {
                lines,
                first: Some(batch),
            });
        }
        Err(serde_json::from_str::<Reply>(&first)
            .ok()
            .and_then(|reply| reply.error)
            .map_or_else(
                || ClientError::Protocol("activity_watch: no batch or refusal".into()),
                ClientError::Remote,
            ))
    }
}

pub(crate) struct ActivityStream {
    lines: WatchStream,
    first: Option<ActivityBatch>,
}

impl ActivityStream {
    pub(crate) async fn next(&mut self) -> Result<Option<ActivityBatch>, ClientError> {
        if let Some(batch) = self.first.take() {
            return Ok(Some(batch));
        }
        self.lines
            .content_line()
            .await?
            .map(|line| {
                serde_json::from_str(&line).map_err(|e| ClientError::Protocol(e.to_string()))
            })
            .transpose()
    }
}

/// An open `timeline_watch` connection. Dropping it stops watching.
pub struct TimelineStream {
    lines: WatchStream,
    first: Option<TimelineUpdate>,
}

impl TimelineStream {
    /// The next update; `None` when the daemon closed the stream.
    pub async fn next(&mut self) -> Result<Option<TimelineUpdate>, ClientError> {
        if let Some(first) = self.first.take() {
            return Ok(Some(first));
        }
        loop {
            let Some(line) = self.lines.line().await? else {
                return Ok(None);
            };
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<TimelineUpdate>(&line) {
                Ok(update) => return Ok(Some(update)),
                Err(e) => tracing::debug!("skipping timeline line: {e}"),
            }
        }
    }
}

/// An open `watch` connection.
pub struct WatchStream {
    reader: BufReader<Box<dyn AsyncRead + Send + Unpin>>,
    /// How long it may stay silent before it is taken for dead: a paired
    /// Mac that keeps it alive writes a blank line while it is quiet.
    /// Starts at [`remote::LEGACY_SILENCE_LIMIT`] (60 s) for pre-0.37.2 hosts
    /// and tightens to [`remote::SILENCE_LIMIT`] (25 s) once a fast keepalive
    /// arrives within 17 s.
    idle: Option<Duration>,
    last_read: tokio::time::Instant,
    /// A paired Mac packs its long lines (protocol v9): `:gz <N>` and the
    /// gzip of the line after it.
    packed: bool,
}

impl WatchStream {
    /// The next event; `None` when the daemon closed the stream.
    pub async fn next(&mut self) -> Result<Option<WatchEvent>, ClientError> {
        loop {
            let Some(line) = self.line().await? else {
                return Ok(None);
            };
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<WatchEvent>(&line) {
                Ok(event) => return Ok(Some(event)),
                // A newer daemon may add events; skip what this app does
                // not know rather than drop the stream.
                Err(e) => tracing::debug!("skipping watch line: {e}: {line}"),
            }
        }
    }

    /// The next line that says something: keepalives (blank lines) are
    /// skipped.
    async fn content_line(&mut self) -> Result<Option<String>, ClientError> {
        loop {
            match self.line().await? {
                Some(line) if line.trim().is_empty() => continue,
                line => return Ok(line),
            }
        }
    }

    async fn line(&mut self) -> Result<Option<String>, ClientError> {
        let packed = self.packed;
        let reader = &mut self.reader;
        let read = async move {
            let mut buf = Vec::new();
            let limit = u64::try_from(MAX_LINE).unwrap_or(u64::MAX) + 1;
            let n = (&mut *reader)
                .take(limit)
                .read_until(b'\n', &mut buf)
                .await?;
            if n == 0 {
                return Ok(None);
            }
            if buf.last() != Some(&b'\n') {
                return Err(ClientError::Protocol(if buf.len() > MAX_LINE {
                    format!("line longer than {MAX_LINE} bytes")
                } else {
                    "connection closed mid-line".into()
                }));
            }
            if !packed {
                buf.pop();
                return Ok(Some(buf));
            }
            // A packed line's bytes follow its header: read whole, and
            // unpacked to no more than a plain line may be.
            remote::unpack_line(buf, reader, MAX_LINE)
                .await
                .map(Some)
                .map_err(|e| match e.downcast::<std::io::Error>() {
                    Ok(io) => ClientError::Io(io),
                    Err(e) => ClientError::Protocol(format!("{e:#}")),
                })
        };
        let buf = match self.idle {
            // Silent past its keepalives: the connection is gone.
            Some(idle) => tokio::time::timeout(idle, read)
                .await
                .map_err(|_| ClientError::Timeout)??,
            None => read.await?,
        };
        let line = buf
            .map(String::from_utf8)
            .transpose()
            .map_err(|e| ClientError::Protocol(e.to_string()))?;
        if let Some(ref s) = line {
            let now = tokio::time::Instant::now();
            if s.trim().is_empty()
                && self.idle == Some(remote::LEGACY_SILENCE_LIMIT)
                && now.duration_since(self.last_read) <= Duration::from_secs(17)
            {
                self.idle = Some(remote::SILENCE_LIMIT);
            }
            self.last_read = now;
        }
        Ok(line)
    }
}

/// Where the driver's changes go: the tray and the window, or a test.
pub trait Sink: Send + Sync + 'static {
    /// The model changed; re-render. Called with one model at a time, each
    /// later than the one before; after any run of changes, with the model
    /// as the last of them left it.
    fn changed(&self, model: &Model);
    /// A Codex approval is waiting (first sight only).
    fn approval_arrived(&self, _approval: &Approval) {}
    /// Something came back to the person (the app notifies; the daemon
    /// stays quiet while it is connected).
    fn for_person(&self, _committee: &str, _thread: u64, _title: &str, _body: &str) {}
    /// A permission prompt waits in a hosted terminal (first sight only).
    fn prompt_waiting(&self, _row: &SessionRow) {}
}

/// Reconnect delays: doubling from `min` to `max`, reset by a connection.
#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    pub min: Duration,
    pub max: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            min: Duration::from_millis(500),
            max: Duration::from_secs(10),
        }
    }
}

impl Backoff {
    pub fn next(&self, current: Duration) -> Duration {
        (current * 2).clamp(self.min, self.max)
    }
}

/// One read the driver makes to keep the model current: what a
/// [`Refresh`] comes to, read by read. Each is single-flight
/// ([`Driver::request`]): one of a kind on its way at a time, and what asks
/// for it meanwhile is one more read after it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Read {
    Inbox {
        agent: SenatorName,
        committee: CommitteeId,
    },
    Approvals,
    Roster,
    Status,
    Docket,
    Conferences,
    Aliases,
    Proposals(CommitteeId),
    /// After [`SESSIONS_EVERY`], outside [`REFRESH_CONCURRENCY`].
    Sessions,
}

/// A read asked for and not done ([`Driver::request`]).
#[derive(Debug, Default)]
struct Flight {
    /// On its way (else waiting its turn).
    running: bool,
    /// Asked for again while on its way: once more after it.
    again: bool,
    /// How many times it was asked for while on its way, for the log.
    coalesced: u32,
}

/// Keeps a [`Model`] current from the daemon and runs the window's actions.
pub struct Driver<S: Sink> {
    /// Itself, for the tasks it starts.
    this: std::sync::Weak<Self>,
    link: Link,
    /// Cuts a reconnect's wait short ([`Driver::reconnect_now`]).
    wake: tokio::sync::Notify,
    /// Drops the stream and connects again at once ([`Driver::restart`]):
    /// each restart's number, and the wake for a stream being read.
    restarts: std::sync::atomic::AtomicU64,
    restart: tokio::sync::Notify,
    /// When the aliases were last read.
    aliases_read: Mutex<Option<Instant>>,
    model: Mutex<Model>,
    sink: S,
    backoff: Backoff,
    /// The reads asked for and not done, each single-flight.
    flights: Mutex<std::collections::BTreeMap<Read, Flight>>,
    /// The driver's own reads on their way ([`REFRESH_CONCURRENCY`]).
    reads: Arc<tokio::sync::Semaphore>,
    /// One `sessions` read on its way at a time, the driver's or an
    /// action's: never two full lists crossing on a slow link.
    sessions_gate: tokio::sync::Mutex<()>,
    /// Counts connects and disconnects: a `sessions` reply asked for under
    /// another connection than the current one is dropped.
    connection: std::sync::atomic::AtomicU64,
    /// The first status sweep since connecting is still to be timed.
    sweep_pending: std::sync::atomic::AtomicBool,
    /// The model changed since the sink was last handed it.
    dirty: std::sync::atomic::AtomicBool,
    /// Wakes the publisher ([`Driver::publisher`]) when it did.
    publish: tokio::sync::Notify,
    /// When the sink was last handed the model. Held while it is copied and
    /// handed over, so the sink gets one model at a time, in order.
    published: Mutex<Option<tokio::time::Instant>>,
}

/// Ends the publisher with the [`Driver::run`] that started it.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<S: Sink> Driver<S> {
    pub fn new(link: Link, sink: S, backoff: Backoff, locale: Locale) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            link,
            wake: tokio::sync::Notify::new(),
            restarts: std::sync::atomic::AtomicU64::new(0),
            restart: tokio::sync::Notify::new(),
            aliases_read: Mutex::new(None),
            model: Mutex::new(Model::new(locale)),
            sink,
            backoff,
            flights: Mutex::default(),
            reads: Arc::new(tokio::sync::Semaphore::new(REFRESH_CONCURRENCY)),
            sessions_gate: tokio::sync::Mutex::new(()),
            connection: std::sync::atomic::AtomicU64::new(0),
            sweep_pending: std::sync::atomic::AtomicBool::new(false),
            dirty: std::sync::atomic::AtomicBool::new(false),
            publish: tokio::sync::Notify::new(),
            published: Mutex::new(None),
        })
    }

    pub fn link(&self) -> &Link {
        &self.link
    }

    pub fn model(&self) -> MutexGuard<'_, Model> {
        // A panic while holding the lock leaves a model that is still
        // readable; keep going with it.
        self.model.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Write texts in another language from now on, and re-render.
    pub fn set_locale(&self, locale: Locale) {
        self.model().locale = locale;
        self.changed();
    }

    /// While offline, try to connect now instead of after the current wait.
    /// Does nothing while connected.
    pub fn reconnect_now(&self) {
        self.wake.notify_one();
    }

    /// Drop the stream, if any, and connect again now: the daemon moved
    /// (a paired Mac's new address), or the connection may be dead without
    /// a word (a phone back from the background).
    pub fn restart(&self) {
        self.restarts
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.restart.notify_waiters();
        self.wake.notify_one();
    }

    /// The model changed: the sink is handed it soon, by the publisher of
    /// a running [`Driver::run`]. At once when nothing was handed over in the
    /// last [`PUBLISH_EVERY`], else when that has passed; changes made
    /// meanwhile go in the same snapshot, so the daemon's bursts (a line
    /// per hook of every session, the reads of a status sweep) cost one
    /// snapshot per [`PUBLISH_EVERY`] and not one each.
    pub fn changed(&self) {
        use std::sync::atomic::Ordering;
        crate::perf::CHANGED.fetch_add(1, Ordering::Relaxed);
        self.dirty.store(true, Ordering::Release);
        if crate::perf::every_change() {
            // The baseline of the measure: every change its own snapshot.
            self.publish_now();
            return;
        }
        self.publish.notify_one();
    }

    /// Hand the model to the sink now, if it changed since it last was:
    /// before a notice about what changed, and at the end of an action, so
    /// both find the state they are about already there.
    pub fn publish_now(&self) {
        let mut published = self.published.lock().unwrap_or_else(|e| e.into_inner());
        // Cleared before the copy: a change after it is in this snapshot or
        // marks the next.
        if !self.dirty.swap(false, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        let model = crate::perf::CLONE.time(|| self.model().clone());
        self.sink.changed(&model);
        *published = Some(tokio::time::Instant::now());
    }

    /// Hands the sink the model when it changed, no sooner than
    /// [`PUBLISH_EVERY`] after the last time: the first change after a quiet
    /// spell goes at once, and the last of a burst is never left out (it
    /// wakes this again while the snapshot before it is still on its way).
    async fn publisher(self: Arc<Self>) {
        loop {
            self.publish.notified().await;
            let last = *self.published.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(wait) = last
                .map(|at| PUBLISH_EVERY.saturating_sub(at.elapsed()))
                .filter(|wait| !wait.is_zero())
            {
                tokio::time::sleep(wait).await;
            }
            self.publish_now();
        }
    }

    /// Hold a `watch` stream for as long as the app runs, reconnecting with
    /// backoff while the daemon is down.
    pub async fn run(self: Arc<Self>) {
        // Its own task: the stream is read while a snapshot is built.
        let publisher = tokio::spawn(Arc::clone(&self).publisher());
        let _publisher = AbortOnDrop(publisher.abort_handle());
        let mut delay = self.backoff.min;
        let identity = self.link.identity();
        // Why the last connection ended, and when it did, for the log.
        let mut last_end: Option<(Offline, Instant)> = None;
        let mut connects: u64 = 0;
        loop {
            let attempt = Instant::now();
            match self.link.watch().await {
                Ok(mut stream) => {
                    delay = self.backoff.min;
                    connects += 1;
                    let connected_at = Instant::now();
                    tracing::info!(
                        target: LOG,
                        link = %self.link.describe(),
                        connect_ms = ms(connected_at - attempt),
                        reconnect = connects > 1,
                        after = ?last_end.as_ref().map(|(reason, _)| reason),
                        offline_ms = last_end.as_ref().map(|(_, at)| ms(at.elapsed())),
                        "connected"
                    );
                    self.connection
                        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    self.sweep_pending
                        .store(true, std::sync::atomic::Ordering::Release);
                    self.model().connected_to(&identity);
                    // A restarted daemon may serve other names.
                    *self.aliases_read.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    self.changed();
                    let epoch = self.restarts.load(std::sync::atomic::Ordering::Acquire);
                    let reason = loop {
                        let restarted = self.restart.notified();
                        if self.restarts.load(std::sync::atomic::Ordering::Acquire) != epoch {
                            break Offline::Closed;
                        }
                        let next = tokio::select! {
                            next = stream.next() => next,
                            () = restarted => break Offline::Closed,
                        };
                        match next {
                            Ok(Some(event)) => {
                                let fx = self.model().apply(event);
                                // A line that only says what to read again
                                // changes nothing to show: the read's own
                                // `changed` follows it. The daemon sends
                                // `sessions` on every hook of every session,
                                // and each built a snapshot to find it was
                                // the one the app has.
                                if fx.touched {
                                    self.changed();
                                }
                                self.effects(fx);
                            }
                            Ok(None) => break Offline::Closed,
                            Err(e) => break Offline::from(&e),
                        }
                    };
                    tracing::info!(
                        target: LOG,
                        link = %self.link.describe(),
                        ?reason,
                        connected_ms = ms(connected_at.elapsed()),
                        "disconnected"
                    );
                    self.connection
                        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    last_end = Some((reason.clone(), Instant::now()));
                    self.model().disconnected(reason);
                    self.changed();
                }
                Err(e) => {
                    let reason = Offline::from(&e);
                    let first = {
                        let mut m = self.model();
                        let first = m.online || m.offline.as_ref() != Some(&reason);
                        m.disconnected(reason);
                        first
                    };
                    if first {
                        tracing::info!(
                            target: LOG,
                            link = %self.link.describe(),
                            attempt_ms = ms(attempt.elapsed()),
                            "daemon unreachable: {e}"
                        );
                        self.changed();
                    }
                }
            }
            tokio::select! {
                () = tokio::time::sleep(delay) => delay = self.backoff.next(delay),
                // Asked to try now: from the shortest wait again.
                () = self.wake.notified() => delay = self.backoff.min,
            }
        }
    }

    fn effects(self: &Arc<Self>, fx: Effects) {
        if !fx.notices.is_empty() {
            // A notice comes after the state that holds what it is about,
            // and as soon as it always did.
            self.publish_now();
        }
        for notice in fx.notices {
            match notice {
                Notice::ApprovalArrived(a) => self.sink.approval_arrived(&a),
                Notice::PromptWaiting(row) => self.sink.prompt_waiting(&row),
                Notice::ForPerson {
                    committee,
                    thread,
                    title,
                    body,
                } => self
                    .sink
                    .for_person(committee.as_str(), thread.0, &title, &body),
            }
        }
        if fx.refresh.is_empty() {
            return;
        }
        // The first status since connecting sets off the sweep that fills
        // the model: timed, for the log.
        let sweep = fx.refresh.contains(&Refresh::Roster)
            && self
                .sweep_pending
                .swap(false, std::sync::atomic::Ordering::AcqRel);
        let reads = self.expand(fx.refresh);
        self.request(reads, sweep.then(Instant::now));
    }

    /// What `refresh` comes to, read by read, each once.
    fn expand(&self, refresh: Vec<Refresh>) -> Vec<Read> {
        let mut reads = Vec::new();
        for r in refresh {
            match r {
                Refresh::Inbox { agent, committee } => reads.push(Read::Inbox { agent, committee }),
                Refresh::AllInboxes => reads.extend(
                    self.model()
                        .targets()
                        .into_iter()
                        .map(|(agent, committee)| Read::Inbox { agent, committee }),
                ),
                Refresh::Approvals => reads.push(Read::Approvals),
                Refresh::Roster => reads.extend([Read::Roster, Read::Status]),
                Refresh::Docket => reads.push(Read::Docket),
                Refresh::Conferences => reads.push(Read::Conferences),
                Refresh::Aliases => reads.push(Read::Aliases),
                Refresh::Sessions => reads.push(Read::Sessions),
                Refresh::Proposals { committee } => match committee {
                    Some(c) => reads.push(Read::Proposals(c)),
                    None => reads.extend(
                        self.model()
                            .governance_committees()
                            .into_iter()
                            .map(Read::Proposals),
                    ),
                },
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        reads.retain(|r| seen.insert(r.clone()));
        reads
    }

    fn flights(&self) -> MutexGuard<'_, std::collections::BTreeMap<Read, Flight>> {
        self.flights.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Make `reads` in the background, single-flight: a read already
    /// waiting its turn covers this ask; one on its way is made once more
    /// after it (never two of a kind at once, so replies never cross);
    /// any other starts. At most [`REFRESH_CONCURRENCY`] of them are on
    /// their way at once, and each is folded and published as it comes.
    /// `sweep`: when the first sweep since connecting began, to log it
    /// once all its reads are done.
    fn request(&self, reads: Vec<Read>, sweep: Option<Instant>) {
        let Some(this) = self.this.upgrade() else {
            return;
        };
        let mut jobs = tokio::task::JoinSet::new();
        {
            let mut flights = self.flights();
            for read in reads {
                match flights.get_mut(&read) {
                    Some(flight) => {
                        crate::perf::COALESCED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if flight.running {
                            flight.again = true;
                            flight.coalesced += 1;
                        }
                    }
                    None => {
                        flights.insert(read.clone(), Flight::default());
                        jobs.spawn(Arc::clone(&this).fly(read));
                    }
                }
            }
        }
        match sweep {
            Some(started) => {
                let ops = jobs.len();
                tokio::spawn(async move {
                    while jobs.join_next().await.is_some() {}
                    tracing::info!(
                        target: LOG,
                        link = %this.link.describe(),
                        ops_count = ops,
                        sweep_ms = ms(started.elapsed()),
                        concurrency = REFRESH_CONCURRENCY,
                        "initial sweep done"
                    );
                });
            }
            None => jobs.detach_all(),
        }
    }

    /// One single-flight read, and again while it was asked for on its way.
    async fn fly(self: Arc<Self>, read: Read) {
        loop {
            let permit = if read == Read::Sessions {
                // What arrives meanwhile is in this read.
                tokio::time::sleep(SESSIONS_EVERY).await;
                None
            } else {
                Arc::clone(&self.reads).acquire_owned().await.ok()
            };
            let coalesced = {
                let mut flights = self.flights();
                let flight = flights.entry(read.clone()).or_default();
                flight.running = true;
                flight.again = false;
                std::mem::take(&mut flight.coalesced)
            };
            self.make(&read, coalesced).await;
            drop(permit);
            self.changed();
            let mut flights = self.flights();
            match flights.get_mut(&read) {
                Some(flight) if flight.again => flight.running = false,
                _ => {
                    flights.remove(&read);
                    return;
                }
            }
        }
    }

    /// Make one read and fold its reply.
    async fn make(&self, read: &Read, coalesced: u32) {
        crate::perf::READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match read {
            Read::Inbox { agent, committee } => {
                self.refresh_inbox(agent.clone(), committee.clone()).await;
            }
            Read::Approvals => match self.link.call::<ApprovalsReply>(&Request::Approvals).await {
                Ok(reply) => {
                    let mut m = self.model();
                    m.set_approvals(reply);
                    m.clear_read(&ReadOf::Approvals);
                }
                Err(e) => self.read_failed(ReadOf::Approvals, &e),
            },
            Read::Roster => {
                if let Ok(roster) = self.link.call(&Request::Roster).await {
                    self.model().roster = roster;
                }
            }
            Read::Status => {
                if let Ok(status) = self
                    .link
                    .call::<senate_machine::ipc::StatusReply>(&Request::Status)
                    .await
                {
                    self.model().status = Some(status);
                }
            }
            Read::Docket => self.refresh_docket().await,
            Read::Conferences => self.refresh_conferences().await,
            Read::Aliases => self.refresh_aliases(false).await,
            Read::Proposals(committee) => self.refresh_proposals(committee).await,
            Read::Sessions => self.read_sessions(coalesced).await,
        }
    }

    /// Make the reads of `what` now, a few at a time, and fold their
    /// replies; returns once all are in.
    pub async fn refresh(&self, what: Refresh) {
        let reads = self.expand(vec![what]);
        match self.this.upgrade() {
            Some(this) => {
                let mut jobs = tokio::task::JoinSet::new();
                for read in reads {
                    let this = Arc::clone(&this);
                    jobs.spawn(async move {
                        let _permit = if read == Read::Sessions {
                            None
                        } else {
                            Arc::clone(&this.reads).acquire_owned().await.ok()
                        };
                        this.make(&read, 0).await;
                    });
                }
                while jobs.join_next().await.is_some() {}
            }
            None => {
                for read in reads {
                    self.make(&read, 0).await;
                }
            }
        }
        self.changed();
    }

    /// Read `aliases` once every few minutes unless forced.
    /// last read is older than `ALIASES_EVERY`. A failure keeps the old
    /// names (an id is still a correct way to show a seat).
    pub async fn refresh_aliases(&self, force: bool) {
        {
            let mut last = self.aliases_read.lock().unwrap_or_else(|e| e.into_inner());
            if !force && last.is_some_and(|at| at.elapsed() < ALIASES_EVERY) {
                return;
            }
            *last = Some(Instant::now());
        }
        match self.link.call::<KnownAliases>(&Request::Aliases).await {
            Ok(aliases) => crate::names::update(|n| n.aliases = Some(aliases)),
            Err(e) => tracing::debug!("reading aliases: {e}"),
        }
    }

    async fn refresh_sessions(&self) {
        self.read_sessions(0).await;
    }

    /// Read `sessions`, one read on its way at a time; a reply asked for
    /// before a reconnect is dropped (the one after it follows).
    /// `coalesced`: the asks this read covers, for the log.
    async fn read_sessions(&self, coalesced: u32) {
        let _gate = self.sessions_gate.lock().await;
        let connection = self.connection.load(std::sync::atomic::Ordering::Acquire);
        let started = Instant::now();
        let reply = self.link.call::<SessionsReply>(&Request::Sessions).await;
        let elapsed = started.elapsed();
        if self.connection.load(std::sync::atomic::Ordering::Acquire) != connection {
            tracing::debug!(
                target: LOG,
                elapsed_ms = ms(elapsed),
                "sessions reply from before a reconnect dropped"
            );
            return;
        }
        match reply {
            Ok(reply) => {
                let rows = reply.rows.len();
                if elapsed >= SLOW_CALL {
                    tracing::info!(target: LOG, rows, elapsed_ms = ms(elapsed), coalesced_dirty = coalesced, "sessions refreshed");
                } else {
                    tracing::debug!(target: LOG, rows, elapsed_ms = ms(elapsed), coalesced_dirty = coalesced, "sessions refreshed");
                }
                let notices = {
                    let mut m = self.model();
                    let notices = m.set_sessions(reply);
                    m.clear_read(&ReadOf::Sessions);
                    notices
                };
                for notice in notices {
                    if let Notice::PromptWaiting(row) = notice {
                        self.sink.prompt_waiting(&row);
                    }
                }
            }
            Err(e) => self.read_failed(ReadOf::Sessions, &e),
        }
    }

    async fn refresh_inbox(&self, agent: SenatorName, committee: CommitteeId) {
        let what = ReadOf::Inbox {
            agent: agent.clone(),
            committee: committee.clone(),
        };
        let request = match (Action::Inbox { agent, committee }).request() {
            Ok(r) => r,
            Err(e) => {
                self.model().last_error = Some(e);
                return;
            }
        };
        match self.link.call::<InboxReply>(&request).await {
            Ok(reply) => {
                let mut m = self.model();
                m.set_inbox(reply);
                m.clear_read(&what);
            }
            Err(e) => self.read_failed(what, &e),
        }
    }

    /// Read `committee`'s open proposals again. A committee whose
    /// proposals cannot be read (no access, an older daemon) shows none;
    /// one that could not be reached keeps what it showed.
    pub(crate) async fn refresh_proposals(&self, committee: &CommitteeId) {
        let request = Request::Proposals {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
            state: senate_core::api::ProposalStateFilter::Open,
        };
        match self
            .link
            .call::<senate_core::api::ProposalsPage>(&request)
            .await
        {
            Ok(page) => {
                let open = page
                    .proposals
                    .into_iter()
                    .filter(|p| p.state == senate_core::ProposalState::Open)
                    .collect();
                self.model().set_proposals(committee.clone(), open);
            }
            Err(ClientError::Remote(e)) => {
                tracing::debug!(%committee, "reading proposals: {e}");
                self.model().set_proposals(committee.clone(), Vec::new());
            }
            Err(e) => tracing::debug!(%committee, "reading proposals: {e}"),
        }
    }

    async fn refresh_docket(&self) {
        if !self.model().presiding() {
            self.model().set_docket(None);
            return;
        }
        let request = Request::Docket {
            session: SessionSelector::default(),
            committee: None,
        };
        match self.link.call::<DocketReply>(&request).await {
            Ok(reply) => {
                let mut m = self.model();
                m.set_docket(Some(reply));
                m.clear_read(&ReadOf::Docket);
            }
            Err(e) => self.read_failed(ReadOf::Docket, &e),
        }
    }

    async fn refresh_conferences(&self) {
        let request = Request::Conference(ipc::ConferenceRequest::List {
            session: SessionSelector::default(),
        });
        if let Ok(reply) = self
            .link
            .call::<senate_core::ConferenceList>(&request)
            .await
        {
            self.model().set_conferences(reply);
        }
    }

    fn read_failed(&self, what: ReadOf, e: &ClientError) {
        tracing::debug!(?what, "read failed: {e}");
        self.model().last_error = Some(Failure::Read {
            what,
            message: message(e),
        });
    }

    /// Run one of the window's actions; returns the daemon's result. The
    /// sink has what the action changed before this returns.
    pub async fn act(&self, action: Action) -> Result<Value, Failure> {
        let request = action.request()?;
        let result = match &action {
            Action::Inbox { agent, committee } => {
                self.refresh_inbox(agent.clone(), committee.clone()).await;
                self.changed();
                self.publish_now();
                return Ok(Value::Null);
            }
            Action::Approvals => {
                self.refresh(Refresh::Approvals).await;
                self.publish_now();
                return Ok(Value::Null);
            }
            Action::Docket => {
                self.refresh(Refresh::Docket).await;
                self.publish_now();
                return Ok(Value::Null);
            }
            Action::Approve { id, .. } => {
                let r = self.link.call::<ApproveReply>(&request).await;
                if r.is_ok() {
                    self.model().approval_answered(id);
                }
                r.map(to_value)
            }
            Action::Answer { .. }
            | Action::Take { .. }
            | Action::Close { .. }
            | Action::Accept { .. }
            | Action::Say { .. } => self.link.call::<Posted>(&request).await.map(to_value),
            Action::MarkRead { .. } => self.link.call::<Value>(&request).await,
            Action::StopSession { .. }
            | Action::RestoreSession { .. }
            | Action::ApproveSession { .. }
            | Action::ResumeSession { .. }
            | Action::PauseSession { .. } => {
                let r = self.link.call::<Value>(&request).await;
                self.refresh_sessions().await;
                r
            }
            Action::SetAlias { .. } => {
                let r = self.link.call::<Value>(&request).await;
                if r.is_ok() {
                    self.refresh_aliases(true).await;
                    self.refresh_sessions().await;
                }
                r
            }
        };
        if let Some(committee) = action.committee() {
            self.refresh_committee(committee).await;
        }
        let result = result.map_err(|e| Failure::Daemon(message(&e)));
        self.model().last_error = result.as_ref().err().cloned();
        self.changed();
        self.publish_now();
        result
    }
}

impl<S: Sink> Driver<S> {
    /// A read that is not state (a thread, the hosted sessions, the roles):
    /// its reply goes back to the caller, nothing is folded.
    pub async fn read<T: DeserializeOwned>(&self, request: &Request) -> Result<T, Failure> {
        self.link
            .call::<T>(request)
            .await
            .map_err(|e| Failure::Daemon(message(&e)))
    }

    pub(crate) async fn refresh_desk(&self) {
        self.refresh_docket().await;
        self.changed();
    }

    pub(crate) async fn refresh_status(&self) {
        if let Ok(reply) = self
            .link
            .call::<senate_machine::ipc::StatusReply>(&Request::Status)
            .await
        {
            self.model().status = Some(reply);
            self.changed();
        }
    }

    /// Re-read every inbox of the primary Senate on `committee`, then
    /// re-render: after an action there, or reading a thread (which marks
    /// it seen).
    pub async fn refresh_committee(&self, committee: &CommitteeId) {
        let agents: Vec<SenatorName> = self
            .model()
            .targets()
            .into_iter()
            .filter(|(_, c)| c == committee)
            .map(|(a, _)| a)
            .collect();
        for agent in agents {
            self.refresh_inbox(agent, committee.clone()).await;
        }
        self.changed();
    }
}

/// A request's `op`, for a log line (`conference`, `inbox`).
fn request_kind(request: &Request) -> String {
    serde_json::to_value(request)
        .ok()
        .and_then(|v| v.get("op").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| "?".into())
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn to_value<T: serde::Serialize>(v: T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_up_to_max() {
        let b = Backoff {
            min: Duration::from_millis(100),
            max: Duration::from_millis(350),
        };
        assert_eq!(
            b.next(Duration::from_millis(100)),
            Duration::from_millis(200)
        );
        assert_eq!(
            b.next(Duration::from_millis(200)),
            Duration::from_millis(350)
        );
        assert_eq!(b.next(Duration::ZERO), Duration::from_millis(100));
    }

    fn stream(wire: Vec<u8>, packed: bool) -> WatchStream {
        WatchStream {
            reader: BufReader::new(Box::new(std::io::Cursor::new(wire))),
            idle: Some(remote::LEGACY_SILENCE_LIMIT),
            last_read: tokio::time::Instant::now(),
            packed,
        }
    }

    #[tokio::test]
    async fn a_packed_stream_reads_whole_lines_and_refuses_one_past_the_limit() {
        let items = vec![r#"{"seq":1,"kind":"assistant_message","text":"a step"}"#; 2000];
        let long = format!(r#"{{"items":[{}]}}"#, items.join(","));
        let mut wire = remote::fake::pack_line(format!("{long}\n").into_bytes());
        assert!(wire.starts_with(b":gz ") && wire.len() * 3 < long.len());
        // A keepalive, a short line as it is, the long one again.
        wire.extend_from_slice(b"\n{\"b\":2}\n");
        wire.extend(remote::fake::pack_line(format!("{long}\n").into_bytes()));
        // A few kilobytes standing for more than any line may be.
        let mut bomb = vec![b' '; MAX_LINE + 1];
        bomb.push(b'\n');
        let bomb = remote::fake::pack_line(bomb);
        assert!(bomb.len() < MAX_LINE / 100);
        wire.extend(&bomb);

        let mut packed = stream(wire.clone(), true);
        assert_eq!(packed.content_line().await.unwrap().unwrap(), long);
        assert_eq!(packed.line().await.unwrap().unwrap(), "");
        assert_eq!(packed.content_line().await.unwrap().unwrap(), r#"{"b":2}"#);
        assert_eq!(packed.content_line().await.unwrap().unwrap(), long);
        match packed.line().await {
            Err(ClientError::Protocol(message)) => {
                assert!(message.contains("too large"), "{message}");
            }
            other => panic!("a bomb read as {other:?}"),
        }

        // A stream that is not packed (an older Mac) takes the header for
        // a line like any other: nothing is unpacked.
        let mut plain = stream(wire, false);
        let header = plain.line().await.unwrap().unwrap();
        assert!(header.starts_with(":gz "), "{header}");

        // Cut short inside a packed line: an error, not a line.
        let cut = remote::fake::pack_line(format!("{long}\n").into_bytes());
        let mut cut = stream(cut[..cut.len() - 5].to_vec(), true);
        assert!(cut.line().await.is_err());
    }
}
