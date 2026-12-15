//! The app's multiplexed request session (protocol v6), and the keepalive
//! of its long streams.
//!
//! A single `app_call` costs a TCP connection and a TLS handshake each. A
//! session (`app_session`) keeps one mutually authenticated connection and
//! carries many requests on it at once, as NDJSON frames that each name
//! their request's `id`; the machine answers each in its own time, by id,
//! admitted and audited exactly as a single `app_call` is.
//!
//! Either side writes a `keepalive` frame after [`KEEPALIVE`] without
//! writing anything else, and calls the connection dead after
//! [`SILENCE_LIMIT`] without reading anything: a phone moving from Wi-Fi to
//! cellular, or a NAT or proxy that drops idle flows, is found out within
//! half a minute instead of when a request times out. A peer from before
//! 0.37.2 keeps alive every 25 seconds: a reader allows it
//! [`LEGACY_SILENCE_LIMIT`] until it has seen the peer keep the faster
//! cadence ([`Silence`]). Nothing on the wire changed for that. A v6 client's long streams
//! (`app_watch`, `timeline_watch`, `activity_watch`) get the machine's half
//! of that as blank lines between whole lines ([`relay`]).
//!
//! A machine from before v6 closes a session call unanswered; the client
//! ([`AppSession`]) then makes single `app_call`s for a while.
//!
//! A v9 session (`gzip`) packs each long frame both ways, and a v9 stream
//! its long lines ([`super::pack::pack_line`]): a frame is checked against
//! its limit as JSON first, and goes packed only when that is shorter. A
//! packed frame is one buffer, so a keepalive never comes inside one. A
//! machine from before v9 closes a packed call unanswered; the client
//! then opens a v6 session for a while.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use futures::stream::{FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use super::pack::{pack_line, unpack_line};
use super::telemetry::{self, LinkMetricsSnapshot, SLOW, SLOW_TURN, TARGET};
use super::{
    Client, Closed, HANDSHAKE, MAX_APP_REQUEST, MAX_REPLY, Pipe, locked, read_line, read_message,
    refused,
};
use crate::ipc::{self, Request};

/// How long either side of a session, or the machine on a v6 stream, stays
/// quiet before it writes a keepalive.
pub const KEEPALIVE: Duration = Duration::from_secs(10);
/// How long a session or v6 stream may stay silent before its reader
/// calls the connection dead: two keepalives missed, and a margin.
pub const SILENCE_LIMIT: Duration = Duration::from_secs(25);
/// The silence a reader allows a peer from before 0.37.2, which keeps
/// alive every 25 seconds: what [`SILENCE_LIMIT`] was. A reader with the
/// default timing allows it until the peer is seen keeping [`KEEPALIVE`]
/// ([`Silence`]); a stream's reader that cannot tell should allow it too.
pub const LEGACY_SILENCE_LIMIT: Duration = Duration::from_secs(60);
/// A keepalive read sooner than this after the frame before it comes from
/// a peer keeping [`KEEPALIVE`]: one from before keeps 25 seconds.
const FAST_CADENCE: Duration = Duration::from_secs(17);
/// A call that waited this long with nothing read on its connection the
/// while ends that connection as dead when it times out or is given up:
/// the next call makes another instead of waiting out the silence.
pub(super) const CALL_STALL: Duration = Duration::from_secs(5);
/// The most requests one session runs at once; another is refused.
pub(super) const MAX_IN_FLIGHT: usize = 16;
/// How long a machine that closed a v6 call unanswered is taken for an
/// older one before it is asked again.
pub(super) const LEGACY_RETRY: Duration = Duration::from_secs(600);

/// How long a reader waits for its peer's next frame: `silence`, or with
/// the default timing ([`SILENCE_LIMIT`]) a pre-0.37.2 peer's
/// [`LEGACY_SILENCE_LIMIT`] until that peer is seen keeping [`KEEPALIVE`]:
/// a keepalive read within [`FAST_CADENCE`] of the frame before it. A peer
/// writes its keepalive a cadence after its own last write, which is the
/// reader's last read, so an older peer's never comes that soon.
pub(crate) struct Silence {
    strict: Duration,
    fast: bool,
    last: tokio::time::Instant,
}

impl Silence {
    pub(crate) fn new(silence: Duration) -> Self {
        Self {
            strict: silence,
            fast: silence != SILENCE_LIMIT,
            last: tokio::time::Instant::now(),
        }
    }

    /// How long the next read may take.
    pub(crate) fn limit(&self) -> Duration {
        if self.fast {
            self.strict
        } else {
            LEGACY_SILENCE_LIMIT
        }
    }

    /// A frame was read; `keepalive` when it was one.
    pub(crate) fn heard(&mut self, keepalive: bool) {
        let now = tokio::time::Instant::now();
        if keepalive && !self.fast && now.duration_since(self.last) <= FAST_CADENCE {
            self.fast = true;
        }
        self.last = now;
    }
}

/// A frame from the device.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Up {
    Call {
        id: u64,
        request: Box<Request>,
        /// As for a single `app_call`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        user_verified: bool,
    },
    Keepalive {},
}

/// A frame from the machine.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Down {
    /// The daemon's reply to request `id`, as the local socket gives it.
    Reply {
        id: u64,
        reply: ipc::Reply,
    },
    /// Request `id` was not served (the reason, as a single call's).
    Refused {
        id: u64,
        message: String,
    },
    Keepalive {},
}

/// `frame` as one NDJSON line no longer than `limit`.
pub(super) fn line<T: Serialize>(frame: &T, limit: usize) -> anyhow::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(frame)?;
    anyhow::ensure!(bytes.len() < limit, "remote message too large");
    bytes.push(b'\n');
    Ok(bytes)
}

/// A frame of a session whose long frames are packed when `packed` (v9):
/// read whole and unpacked to at most what a plain one may be.
async fn read_frame<T, S>(reader: &mut Pipe<S>, limit: usize, packed: bool) -> anyhow::Result<T>
where
    T: serde::de::DeserializeOwned,
    S: AsyncRead + Unpin,
{
    if !packed {
        return read_message(reader, limit).await;
    }
    let line = read_line(reader, limit).await?;
    // A plain line is shorter than `limit` with its newline.
    let frame = unpack_line(line, reader, limit - 1).await?;
    Ok(serde_json::from_slice(&frame)?)
}

/// Write each line from `lines` whole, and `keepalive` after `every`
/// without another. Ends when the senders are gone or a write fails.
pub(super) async fn write_lines<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut lines: mpsc::Receiver<Vec<u8>>,
    every: Duration,
    keepalive: &[u8],
) {
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let bytes = tokio::select! {
            next = lines.recv() => match next {
                Some(bytes) => bytes,
                None => break,
            },
            _ = tick.tick() => keepalive.to_vec(),
        };
        let written = tokio::time::timeout(HANDSHAKE, async {
            writer.write_all(&bytes).await?;
            writer.flush().await
        })
        .await;
        if !matches!(written, Ok(Ok(()))) {
            break;
        }
        tick.reset();
    }
}

/// Serve a session on a connection the machine has accepted: each call
/// is `handle`d (admitted, run and audited by the caller; `Err` is a
/// refusal's message) and answered by id, at most [`MAX_IN_FLIGHT`] at
/// once; long frames packed both ways when `packed` (v9). Returns when the
/// device closes the connection or goes silent for `silence`, or sends a
/// frame it may not, after the calls it made are answered.
pub(super) async fn serve<R, W, H, F>(
    reader: R,
    writer: W,
    (every, silence, packed): (Duration, Duration, bool),
    handle: H,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    H: Fn(Box<Request>, bool) -> F,
    F: Future<Output = Result<ipc::Reply, String>>,
{
    let (frames_tx, mut frames) = mpsc::channel::<Up>(MAX_IN_FLIGHT);
    let (down, lines) = mpsc::channel::<Vec<u8>>(MAX_IN_FLIGHT * 2);
    let keepalive = line(&Down::Keepalive {}, MAX_REPLY).unwrap_or_default();
    let reading = async move {
        let mut reader = Pipe::new(reader);
        let mut silence = Silence::new(silence);
        while let Ok(Ok(frame)) = tokio::time::timeout(
            silence.limit(),
            read_frame::<Up, _>(&mut reader, MAX_APP_REQUEST, packed),
        )
        .await
        {
            silence.heard(matches!(frame, Up::Keepalive {}));
            if frames_tx.send(frame).await.is_err() {
                break;
            }
        }
    };
    let writing = write_lines(writer, lines, every, &keepalive);
    let answer = |id: u64, outcome: Result<ipc::Reply, String>| {
        let frame = match outcome {
            Ok(reply) => Down::Reply { id, reply },
            Err(message) => Down::Refused { id, message },
        };
        let plain = line(&frame, MAX_REPLY).or_else(|_| {
            line(
                &Down::Refused {
                    id,
                    message: "the reply is too large for a paired device".into(),
                },
                MAX_REPLY,
            )
        });
        if packed { plain.map(pack_line) } else { plain }
    };
    let working = async move {
        let mut work = FuturesUnordered::new();
        loop {
            tokio::select! {
                frame = frames.recv() => match frame {
                    Some(Up::Call { id, request, user_verified }) => {
                        if work.len() >= MAX_IN_FLIGHT {
                            let busy = Err("too many requests at once on this session".to_owned());
                            if let Ok(bytes) = answer(id, busy) {
                                let _ = down.send(bytes).await;
                            }
                        } else {
                            let call = handle(request, user_verified);
                            work.push(async move { (id, call.await) });
                        }
                    }
                    Some(Up::Keepalive {}) => {}
                    None => break,
                },
                Some((id, outcome)) = work.next(), if !work.is_empty() => {
                    if let Ok(bytes) = answer(id, outcome) {
                        let _ = down.send(bytes).await;
                    }
                }
            }
        }
        // Gone or silent: what it asked still finishes, as a single call
        // whose device left would.
        while let Some((id, outcome)) = work.next().await {
            if let Ok(bytes) = answer(id, outcome) {
                let _ = down.send(bytes).await;
            }
        }
    };
    tokio::join!(reading, writing, working);
}

/// Pass the daemon's stream lines on whole, and a blank line after `every`
/// without one: what a v6 client reads to know the stream is alive. Each
/// long line goes packed when `packed` (v9), header and bytes in one
/// write. Ends at the end of `from` (everything passed on) or a failed
/// write.
pub(super) async fn relay<R, W>(
    from: R,
    mut to: W,
    every: Duration,
    packed: bool,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    async fn put(to: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> std::io::Result<()> {
        tokio::time::timeout(HANDSHAKE, async {
            to.write_all(bytes).await?;
            to.flush().await
        })
        .await
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))?
    }

    let mut from = BufReader::new(from);
    // Kept across the select: `read_until` adds to it where it left off.
    let mut pending = Vec::new();
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            read = from.read_until(b'\n', &mut pending) => {
                if read? == 0 {
                    if !pending.is_empty() {
                        put(&mut to, &pending).await?;
                    }
                    return Ok(());
                }
                if pending.last() == Some(&b'\n') {
                    if packed {
                        put(&mut to, &pack_line(std::mem::take(&mut pending))).await?;
                    } else {
                        put(&mut to, &pending).await?;
                        pending.clear();
                    }
                    tick.reset();
                }
            }
            _ = tick.tick() => {
                // Never inside a line.
                if pending.is_empty() {
                    put(&mut to, b"\n").await?;
                }
            }
        }
    }
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<ipc::Reply, String>>>>>;

/// One open session connection, on the client.
struct Conn {
    /// Its long frames go packed both ways (v9).
    packed: bool,
    up: mpsc::Sender<Vec<u8>>,
    pending: Pending,
    closed: Arc<AtomicBool>,
    /// When it opened, and when it last read a frame (milliseconds after).
    opened: tokio::time::Instant,
    heard: Arc<AtomicU64>,
    task: tokio::task::AbortHandle,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Why a call on a connection failed.
enum CallError {
    /// The connection was gone before the call went out: safe to make
    /// again on another one.
    NotSent,
    /// No answer within the call's time.
    TimedOut(anyhow::Error),
    Failed(anyhow::Error),
}

/// Forgets a call's waiter however its future ends.
struct Waiter<'a>(&'a Pending, u64);

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        locked(self.0).remove(&self.1);
    }
}

impl Conn {
    fn start<S>(stream: S, every: Duration, silence: Duration, packed: bool) -> Self
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (up, lines) = mpsc::channel(MAX_IN_FLIGHT * 2);
        let pending = Pending::default();
        let closed = Arc::new(AtomicBool::new(false));
        let opened = tokio::time::Instant::now();
        let heard = Arc::new(AtomicU64::new(0));
        let task = tokio::spawn(drive(
            stream,
            lines,
            (pending.clone(), closed.clone()),
            (opened, heard.clone()),
            (every, silence, packed),
        ))
        .abort_handle();
        Self {
            packed,
            up,
            pending,
            closed,
            opened,
            heard,
            task,
        }
    }

    fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// How long it has read nothing (counted from when it opened).
    fn quiet_for(&self) -> Duration {
        let heard = self.opened + Duration::from_millis(self.heard.load(Ordering::Acquire));
        tokio::time::Instant::now().saturating_duration_since(heard)
    }

    /// `frame` as it goes on this connection: packed on a v9 one.
    fn wire(&self, frame: Vec<u8>) -> Vec<u8> {
        if self.packed { pack_line(frame) } else { frame }
    }

    /// Call `id`, its `frame` a plain line (packed here on a v9
    /// connection).
    #[cfg(test)]
    async fn call(
        &self,
        id: u64,
        frame: Vec<u8>,
        timeout: Duration,
    ) -> Result<ipc::Reply, CallError> {
        self.call_wire(id, self.wire(frame), timeout).await
    }

    /// Call `id`, its `frame` as it goes on this connection ([`Self::wire`]).
    async fn call_wire(
        &self,
        id: u64,
        frame: Vec<u8>,
        timeout: Duration,
    ) -> Result<ipc::Reply, CallError> {
        let (answer, answered) = oneshot::channel();
        locked(&self.pending).insert(id, answer);
        let _waiter = Waiter(&self.pending, id);
        // Checked after the waiter is in: a connection that ends from now
        // on drops it, and the wait below ends at once.
        if self.closed() || self.up.send(frame).await.is_err() {
            return Err(CallError::NotSent);
        }
        match tokio::time::timeout(timeout, answered).await {
            Ok(Ok(Ok(reply))) => Ok(reply),
            Ok(Ok(Err(message))) => Err(CallError::Failed(refused(&message).into())),
            Ok(Err(_)) => Err(CallError::Failed(anyhow!(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "the connection to the remote machine was lost",
            )))),
            Err(elapsed) => Err(CallError::TimedOut(
                anyhow::Error::new(elapsed).context("the remote machine did not answer in time"),
            )),
        }
    }
}

/// Run a session connection: frames out as they come (and keepalives),
/// answers to their waiters. Ends at the first failure either way, or
/// after `silence` with nothing read, and fails every call still waiting.
async fn drive<S>(
    stream: S,
    lines: mpsc::Receiver<Vec<u8>>,
    (pending, closed): (Pending, Arc<AtomicBool>),
    (opened, heard): (tokio::time::Instant, Arc<AtomicU64>),
    (every, silence, packed): (Duration, Duration, bool),
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (reader, writer) = tokio::io::split(stream);
    let keepalive = line(&Up::Keepalive {}, MAX_APP_REQUEST).unwrap_or_default();
    let reading = async {
        let mut reader = Pipe::new(reader);
        let mut silence = Silence::new(silence);
        loop {
            let frame = tokio::time::timeout(
                silence.limit(),
                read_frame::<Down, _>(&mut reader, MAX_REPLY, packed),
            )
            .await;
            if let Ok(Ok(frame)) = &frame {
                silence.heard(matches!(frame, Down::Keepalive {}));
                heard.store(telemetry::ms(opened.elapsed()), Ordering::Release);
            }
            let (id, outcome) = match frame {
                Ok(Ok(Down::Reply { id, reply })) => (id, Ok(reply)),
                Ok(Ok(Down::Refused { id, message })) => (id, Err(message)),
                Ok(Ok(Down::Keepalive {})) => continue,
                _ => break,
            };
            if let Some(waiter) = locked(&pending).remove(&id) {
                let _ = waiter.send(outcome);
            }
        }
    };
    let writing = write_lines(writer, lines, every, &keepalive);
    tokio::select! {
        () = reading => {}
        () = writing => {}
    }
    closed.store(true, Ordering::Release);
    locked(&pending).clear();
}

/// A paired machine's app requests over one long connection, made again
/// when it is lost: concurrent calls share it, each answered by its id. A
/// machine from before protocol v6 gets single `app_call`s instead.
pub struct AppSession {
    client: Mutex<Client>,
    conn: Mutex<Option<Arc<Conn>>>,
    /// One connection is opened at a time; the others wait for it.
    opening: tokio::sync::Mutex<()>,
    /// Counts [`AppSession::reset`]s: a connection opened across one is
    /// not kept.
    epoch: AtomicU64,
    next: AtomicU64,
    /// The machine runs [`MAX_IN_FLIGHT`] at once and refuses more: the
    /// rest wait here for their turn instead.
    turns: tokio::sync::Semaphore,
    timing: (Duration, Duration),
}

impl AppSession {
    pub fn new(client: Client) -> Self {
        Self::with_timing(client, KEEPALIVE, SILENCE_LIMIT)
    }

    fn with_timing(client: Client, every: Duration, silence: Duration) -> Self {
        Self {
            client: Mutex::new(client),
            conn: Mutex::new(None),
            opening: tokio::sync::Mutex::new(()),
            epoch: AtomicU64::new(0),
            next: AtomicU64::new(1),
            turns: tokio::sync::Semaphore::new(MAX_IN_FLIGHT),
            timing: (every, silence),
        }
    }

    /// The machine's client, for the calls a session does not carry
    /// (terminals, streams).
    pub fn client(&self) -> Client {
        locked(&self.client).clone()
    }

    /// Where the machine is reached.
    pub fn at(&self) -> SocketAddr {
        locked(&self.client).at()
    }

    /// Reach the machine at `at` from now on; reconnects on the next call
    /// when it changed.
    pub fn set_endpoint(&self, at: SocketAddr) -> bool {
        {
            let mut client = locked(&self.client);
            if client.at() == at {
                return false;
            }
            *client = client.with_endpoint(at);
        }
        self.reset();
        true
    }

    /// Drop the connection (it may be dead without a word): the next call
    /// makes another. Calls already on it finish there.
    pub fn reset(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        locked(&self.conn).take();
    }

    /// Whether a session connection is open now.
    pub fn connected(&self) -> bool {
        self.live().is_some()
    }

    /// Whether the open session connection packs its long frames (v9).
    pub fn packed(&self) -> bool {
        self.live().is_some_and(|conn| conn.packed)
    }

    fn live(&self) -> Option<Arc<Conn>> {
        locked(&self.conn)
            .as_ref()
            .filter(|conn| !conn.closed())
            .cloned()
    }

    async fn connection(&self) -> anyhow::Result<Arc<Conn>> {
        if let Some(conn) = self.live() {
            return Ok(conn);
        }
        let _opening = self.opening.lock().await;
        if let Some(conn) = self.live() {
            return Ok(conn);
        }
        let epoch = self.epoch.load(Ordering::Acquire);
        // One kept but closed: it died under the session.
        let lost = locked(&self.conn).is_some();
        let client = self.client();
        let (stream, packed) = client.open_session().await?;
        let conn = Arc::new(Conn::start(stream, self.timing.0, self.timing.1, packed));
        if lost {
            client.stats().reconnected();
        }
        if self.epoch.load(Ordering::Acquire) == epoch {
            *locked(&self.conn) = Some(conn.clone());
        }
        Ok(conn)
    }

    /// One of the app's requests, answered as the local socket answers it
    /// (as [`Client::app_call`]). `timeout` covers the daemon's work.
    pub async fn call(
        &self,
        request: &Request,
        user_verified: bool,
        timeout: Duration,
    ) -> anyhow::Result<ipc::Reply> {
        let timeout = timeout.max(HANDSHAKE);
        let client = self.client();
        if client.legacy() {
            return client.app_call(request, user_verified, timeout).await;
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let frame = line(
            &Up::Call {
                id,
                request: Box::new(request.clone()),
                user_verified,
            },
            MAX_APP_REQUEST,
        )
        .context("the request is too large for the remote machine")?;
        let asked = tokio::time::Instant::now();
        let _turn = self
            .turns
            .acquire()
            .await
            .context("the remote session is closed")?;
        let mut rpc = Rpc {
            wait_turn: asked.elapsed(),
            bytes_raw: frame.len(),
            bytes_wire: frame.len(),
            packed: false,
            in_flight: self.in_flight(),
        };
        for _ in 0..2 {
            let conn = match self.connection().await {
                Ok(conn) => conn,
                Err(error) if error.is::<Closed>() => {
                    // A machine from before sessions: one call each.
                    client.mark_legacy();
                    return client.app_call(request, user_verified, timeout).await;
                }
                Err(error) => {
                    self.log_rpc(request, &rpc, asked.elapsed(), "connect_failed");
                    return Err(error);
                }
            };
            let wire = conn.wire(frame.clone());
            rpc.bytes_wire = wire.len();
            rpc.packed = conn.packed;
            let sent = tokio::time::Instant::now();
            let mut waiting = Stall {
                session: self,
                conn: &conn,
                sent,
                settled: false,
            };
            let outcome = conn.call_wire(id, wire, timeout).await;
            waiting.settled = true;
            match outcome {
                Ok(reply) => {
                    client.stats().rtt_sample(sent.elapsed());
                    self.log_rpc(request, &rpc, asked.elapsed(), "ok");
                    return Ok(reply);
                }
                Err(CallError::TimedOut(error)) => {
                    self.stalled(&conn, sent);
                    self.log_rpc(request, &rpc, asked.elapsed(), "timeout");
                    return Err(error);
                }
                Err(CallError::Failed(error)) => {
                    self.log_rpc(request, &rpc, asked.elapsed(), "failed");
                    return Err(error);
                }
                // Lost before it went out: on a new connection.
                Err(CallError::NotSent) => {
                    self.forget(&conn);
                }
            }
        }
        bail!("the connection to the remote machine was lost")
    }

    /// Drop `conn` if it is still the one kept: whether it was.
    fn forget(&self, conn: &Arc<Conn>) -> bool {
        let mut kept = locked(&self.conn);
        if kept.as_ref().is_some_and(|kept| Arc::ptr_eq(kept, conn)) {
            kept.take();
            return true;
        }
        false
    }

    /// A call `sent` on `conn` ended unanswered: when it waited
    /// [`CALL_STALL`] and nothing came on the connection that while, the
    /// connection is taken for dead and the next call makes another. Calls
    /// already on it finish there.
    fn stalled(&self, conn: &Arc<Conn>, sent: tokio::time::Instant) {
        let quiet = conn.quiet_for();
        if sent.elapsed() < CALL_STALL || quiet < CALL_STALL || !self.forget(conn) {
            return;
        }
        let client = self.client();
        client.stats().reconnected();
        tracing::warn!(
            target: TARGET,
            addr = %client.at(),
            quiet_ms = telemetry::ms(quiet),
            "remote session went quiet under a call; reconnecting"
        );
    }

    /// Calls on the session now.
    fn in_flight(&self) -> usize {
        MAX_IN_FLIGHT.saturating_sub(self.turns.available_permits())
    }

    fn log_rpc(&self, request: &Request, rpc: &Rpc, total: Duration, outcome: &'static str) {
        let slow = total > SLOW || rpc.wait_turn > SLOW_TURN;
        if slow {
            self.client().stats().slow_call();
        }
        macro_rules! rpc {
            ($level:ident) => {
                if tracing::enabled!(target: TARGET, tracing::Level::$level) {
                    tracing::event!(
                        target: TARGET,
                        tracing::Level::$level,
                        op = %super::app::kind(request),
                        wait_turn_ms = telemetry::ms(rpc.wait_turn),
                        total_ms = telemetry::ms(total),
                        bytes_raw = rpc.bytes_raw,
                        bytes_wire = rpc.bytes_wire,
                        packed = rpc.packed,
                        in_flight = rpc.in_flight,
                        outcome,
                        "rpc"
                    );
                }
            };
        }
        if slow || outcome != "ok" {
            rpc!(WARN);
        } else {
            rpc!(DEBUG);
        }
    }

    /// What the link to the machine is like now.
    pub fn metrics(&self) -> LinkMetricsSnapshot {
        let client = self.client();
        let live = self.live();
        let mode = match &live {
            Some(conn) if conn.packed => "v9",
            Some(_) => "v6",
            None if client.legacy() => "v5",
            None => "idle",
        };
        let stats = client.stats();
        LinkMetricsSnapshot {
            addr: client.reached_at(),
            connected: live.is_some(),
            mode,
            rtt_ewma_ms: stats.rtt_ms(),
            last_dial_ms: stats.last_dial_ms(),
            in_flight: self.in_flight(),
            reconnects: stats.reconnects(),
            slow_calls: stats.slow_calls(),
        }
    }
}

/// What an [`AppSession::call`] logs of itself.
struct Rpc {
    wait_turn: Duration,
    bytes_raw: usize,
    bytes_wire: usize,
    packed: bool,
    in_flight: usize,
}

/// A call's wait on its connection: given up unanswered (its future
/// dropped), it may show the connection dead ([`AppSession::stalled`]).
struct Stall<'a> {
    session: &'a AppSession,
    conn: &'a Arc<Conn>,
    sent: tokio::time::Instant,
    settled: bool,
}

impl Drop for Stall<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.session.stalled(self.conn, self.sent);
        }
    }
}

impl std::fmt::Debug for AppSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AppSession({})", self.at())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    fn reply(value: serde_json::Value) -> ipc::Reply {
        ipc::Reply::ok(&value)
    }

    fn status() -> Request {
        Request::Status
    }

    /// A machine's end of a session on `stream`, answering each call with
    /// what `answer` says after `delay` (to show calls overlap).
    async fn machine(
        stream: DuplexStream,
        timing: (Duration, Duration, bool),
        answer: impl Fn(&Request, bool) -> Result<ipc::Reply, String>,
        delay: impl Fn(&Request) -> Duration,
    ) {
        let (reader, writer) = tokio::io::split(stream);
        serve(reader, writer, timing, |request, verified| {
            let outcome = answer(&request, verified);
            let wait = delay(&request);
            async move {
                tokio::time::sleep(wait).await;
                outcome
            }
        })
        .await;
    }

    fn frames(bytes: &[u8]) -> Vec<serde_json::Value> {
        bytes
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect()
    }

    #[test]
    fn frames_are_tagged_and_refuse_unknown_fields() {
        let up: Up = serde_json::from_str(
            r#"{"type":"call","id":7,"request":{"op":"status"},"user_verified":true}"#,
        )
        .unwrap();
        assert!(matches!(
            up,
            Up::Call {
                id: 7,
                user_verified: true,
                ..
            }
        ));
        assert!(matches!(
            serde_json::from_str::<Up>(r#"{"type":"keepalive"}"#).unwrap(),
            Up::Keepalive {}
        ));
        assert!(
            serde_json::from_str::<Up>(
                r#"{"type":"call","id":1,"request":{"op":"status"},"actor":"x"}"#
            )
            .is_err()
        );
        let down = serde_json::to_value(Down::Refused {
            id: 3,
            message: "no".into(),
        })
        .unwrap();
        assert_eq!(down["type"], "refused");
        assert_eq!(down["id"], 3);
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_calls_share_one_connection_and_are_answered_by_id() {
        let (device, host) = tokio::io::duplex(1 << 16);
        let served = tokio::spawn(machine(
            host,
            (KEEPALIVE, SILENCE_LIMIT, false),
            |request, verified| {
                Ok(reply(serde_json::json!({
                    "op": super::super::app::kind(request),
                    "verified": verified,
                })))
            },
            // The first asked is the last answered.
            |request| match request {
                Request::Status => Duration::from_secs(3),
                Request::Ping => Duration::from_secs(2),
                _ => Duration::from_secs(1),
            },
        ));
        let conn = Arc::new(Conn::start(device, KEEPALIVE, SILENCE_LIMIT, false));
        let call = |id: u64, request: Request, verified: bool| {
            let conn = conn.clone();
            async move {
                let frame = line(
                    &Up::Call {
                        id,
                        request: Box::new(request),
                        user_verified: verified,
                    },
                    MAX_APP_REQUEST,
                )
                .unwrap();
                match conn.call(id, frame, Duration::from_secs(30)).await {
                    Ok(reply) => reply.result.unwrap(),
                    Err(_) => panic!("call {id} failed"),
                }
            }
        };
        let started = tokio::time::Instant::now();
        let (a, b, c) = tokio::join!(
            call(1, status(), false),
            call(2, Request::Ping, true),
            call(3, Request::Roster, false),
        );
        assert_eq!(a["op"], "status");
        assert_eq!(b["op"], "ping");
        assert_eq!(b["verified"], true);
        assert_eq!(c["op"], "roster");
        // Answered as they finished, not one after another.
        assert!(started.elapsed() < Duration::from_secs(4));
        drop(conn);
        served.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_is_the_calls_own_and_the_session_goes_on() {
        let (device, host) = tokio::io::duplex(1 << 16);
        let served = tokio::spawn(machine(
            host,
            (KEEPALIVE, SILENCE_LIMIT, false),
            |request, _| match request {
                Request::Ping => Err("device has no app_control grant".into()),
                _ => Ok(reply(serde_json::json!("fine"))),
            },
            |_| Duration::ZERO,
        ));
        let conn = Conn::start(device, KEEPALIVE, SILENCE_LIMIT, false);
        let frame = |id, request| {
            line(
                &Up::Call {
                    id,
                    request: Box::new(request),
                    user_verified: false,
                },
                MAX_APP_REQUEST,
            )
            .unwrap()
        };
        let refused = conn
            .call(1, frame(1, Request::Ping), Duration::from_secs(5))
            .await;
        match refused {
            Err(CallError::Failed(error)) => {
                assert!(error.downcast_ref::<super::super::Refused>().is_some());
                assert!(error.to_string().contains("app_control"));
            }
            _ => panic!("expected a refusal"),
        }
        let fine = conn
            .call(2, frame(2, status()), Duration::from_secs(5))
            .await;
        assert!(matches!(fine, Ok(reply) if reply.ok));
        served.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn keepalives_flow_both_ways_and_leave_the_answers_alone() {
        let (device, host) = tokio::io::duplex(1 << 16);
        // The device's half by hand: one call, then silence but for its
        // own keepalives, while the machine answers late.
        let (host_reader, host_writer) = tokio::io::split(host);
        let served = tokio::spawn(async move {
            serve(
                host_reader,
                host_writer,
                (KEEPALIVE, SILENCE_LIMIT, false),
                |_, _| async {
                    tokio::time::sleep(Duration::from_secs(80)).await;
                    Ok(reply(serde_json::json!("late")))
                },
            )
            .await;
        });
        let (mut reader, mut writer) = tokio::io::split(device);
        writer
            .write_all(
                &line(
                    &Up::Call {
                        id: 9,
                        request: Box::new(status()),
                        user_verified: false,
                    },
                    MAX_APP_REQUEST,
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let keepalive = line(&Up::Keepalive {}, MAX_APP_REQUEST).unwrap();
        let mut seen = Vec::new();
        let mut buf = vec![0; 4096];
        // 100 s: past the silence limit, which the device's keepalives
        // keep the machine from reaching.
        for _ in 0..(100 / KEEPALIVE.as_secs()) {
            tokio::time::sleep(KEEPALIVE).await;
            writer.write_all(&keepalive).await.unwrap();
            while let Ok(Ok(n)) = tokio::time::timeout(
                Duration::from_millis(1),
                tokio::io::AsyncReadExt::read(&mut reader, &mut buf),
            )
            .await
            {
                if n == 0 {
                    break;
                }
                seen.extend_from_slice(&buf[..n]);
            }
        }
        let frames = frames(&seen);
        let keepalives = frames.iter().filter(|f| f["type"] == "keepalive").count();
        assert!(keepalives >= 2, "{frames:?}");
        let answers: Vec<_> = frames.iter().filter(|f| f["type"] == "reply").collect();
        assert_eq!(answers.len(), 1, "{frames:?}");
        assert_eq!(answers[0]["id"], 9);
        assert_eq!(answers[0]["reply"]["result"], "late");
        drop(writer);
        served.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_default_reader_allows_an_older_peers_cadence_until_it_sees_the_faster_one() {
        let mut silence = Silence::new(SILENCE_LIMIT);
        assert_eq!(silence.limit(), LEGACY_SILENCE_LIMIT);
        // A 0.37.1 peer keeps alive every 25 seconds: still allowed.
        tokio::time::sleep(Duration::from_secs(25)).await;
        silence.heard(true);
        assert_eq!(silence.limit(), LEGACY_SILENCE_LIMIT);
        // A frame that is no keepalive says nothing of the cadence.
        tokio::time::sleep(Duration::from_secs(1)).await;
        silence.heard(false);
        assert_eq!(silence.limit(), LEGACY_SILENCE_LIMIT);
        tokio::time::sleep(KEEPALIVE).await;
        silence.heard(true);
        assert_eq!(silence.limit(), SILENCE_LIMIT);
        // A timing of the caller's own is kept as it is.
        let custom = Duration::from_secs(3);
        assert_eq!(Silence::new(custom).limit(), custom);
    }

    #[tokio::test(start_paused = true)]
    async fn a_machine_seen_keeping_alive_then_silent_is_dead_within_the_limit() {
        let (device, host) = tokio::io::duplex(1 << 16);
        let conn = Conn::start(device, KEEPALIVE, SILENCE_LIMIT, false);
        let keepalive = line(&Down::Keepalive {}, MAX_REPLY).unwrap();
        let (_reader, mut writer) = tokio::io::split(host);
        for _ in 0..2 {
            tokio::time::sleep(KEEPALIVE).await;
            writer.write_all(&keepalive).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(!conn.closed());
        let silent = tokio::time::Instant::now();
        while !conn.closed() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(silent.elapsed() <= SILENCE_LIMIT + Duration::from_secs(1));
    }

    /// An [`AppSession`] whose connection is `conn`'s device end.
    async fn session_on(dir: &std::path::Path, device: DuplexStream, packed: bool) -> AppSession {
        let (service, _listener) = super::super::Service::for_test(&dir.join("remote"))
            .await
            .unwrap();
        let (_, credentials) = service
            .grant_for_test("phone", super::super::Scopes::default())
            .unwrap();
        let session = AppSession::new(Client::from_credentials(&credentials).unwrap());
        *locked(&session.conn) = Some(Arc::new(Conn::start(
            device,
            KEEPALIVE,
            SILENCE_LIMIT,
            packed,
        )));
        session
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_that_times_out_on_a_quiet_connection_drops_it() {
        let dir = tempfile::tempdir().unwrap();
        let (device, _host) = tokio::io::duplex(1 << 16);
        let session = session_on(dir.path(), device, false).await;
        assert!(session.connected());
        let error = session.call(&status(), false, HANDSHAKE).await.unwrap_err();
        assert!(format!("{error:#}").contains("did not answer in time"));
        // The next call makes another connection instead of waiting on it.
        assert!(!session.connected());
        let metrics = session.metrics();
        assert_eq!(metrics.reconnects, 1);
        assert_eq!(metrics.slow_calls, 1);
        assert_eq!(metrics.mode, "idle");
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_given_up_on_a_quiet_connection_drops_it_and_a_slow_answer_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let (device, _host) = tokio::io::duplex(1 << 16);
        let session = session_on(dir.path(), device, false).await;
        // Given up after the stall with nothing read: dropped.
        let _ = tokio::time::timeout(
            CALL_STALL + Duration::from_secs(1),
            session.call(&status(), false, Duration::from_secs(60)),
        )
        .await;
        assert!(!session.connected());
        assert_eq!(session.metrics().reconnects, 1);

        // A machine that keeps talking is slow, not dead: its connection
        // is kept when a call is given up.
        let (device, host) = tokio::io::duplex(1 << 16);
        let session = session_on(dir.path(), device, false).await;
        let talking = tokio::spawn(machine(
            host,
            (Duration::from_secs(1), SILENCE_LIMIT, false),
            |_, _| Ok(reply(serde_json::json!({}))),
            |_| Duration::from_secs(30),
        ));
        let _ = tokio::time::timeout(
            CALL_STALL + Duration::from_secs(1),
            session.call(&status(), false, Duration::from_secs(60)),
        )
        .await;
        assert!(session.connected());
        assert_eq!(session.metrics().reconnects, 0);
        talking.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_machine_is_called_dead_and_its_waiters_fail() {
        let (device, host) = tokio::io::duplex(1 << 16);
        let conn = Conn::start(device, KEEPALIVE, SILENCE_LIMIT, false);
        let frame = line(
            &Up::Call {
                id: 1,
                request: Box::new(status()),
                user_verified: false,
            },
            MAX_APP_REQUEST,
        )
        .unwrap();
        // The machine reads but never writes: no answer, no keepalive.
        let _held = host;
        let started = tokio::time::Instant::now();
        let outcome = conn.call(1, frame, Duration::from_secs(300)).await;
        assert!(matches!(outcome, Err(CallError::Failed(_))));
        // Never seen keeping alive, it is allowed an older machine's
        // silence; one seen keeping alive is not
        // (`a_machine_seen_keeping_alive_then_silent_is_dead_within_the_limit`).
        assert!(started.elapsed() <= LEGACY_SILENCE_LIMIT + Duration::from_secs(1));
        assert!(started.elapsed() >= SILENCE_LIMIT);
        assert!(conn.closed());
        // A call on a closed connection never went out: safe to retry.
        let again = line(&Up::Keepalive {}, MAX_APP_REQUEST).unwrap();
        assert!(matches!(
            conn.call(2, again, Duration::from_secs(5)).await,
            Err(CallError::NotSent)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_runs_at_most_its_share_at_once() {
        let (device, host) = tokio::io::duplex(1 << 20);
        let served = tokio::spawn(machine(
            host,
            (KEEPALIVE, SILENCE_LIMIT, false),
            |_, _| Ok(reply(serde_json::json!(null))),
            |_| Duration::from_secs(10),
        ));
        let conn = Arc::new(Conn::start(device, KEEPALIVE, SILENCE_LIMIT, false));
        let calls = (1..=(MAX_IN_FLIGHT as u64 + 1)).map(|id| {
            let conn = conn.clone();
            async move {
                let frame = line(
                    &Up::Call {
                        id,
                        request: Box::new(status()),
                        user_verified: false,
                    },
                    MAX_APP_REQUEST,
                )
                .unwrap();
                conn.call(id, frame, Duration::from_secs(30)).await.is_ok()
            }
        });
        let outcomes = futures::future::join_all(calls).await;
        assert_eq!(outcomes.iter().filter(|ok| **ok).count(), MAX_IN_FLIGHT);
        served.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn the_stream_relay_keeps_lines_whole_and_fills_quiet_with_blank_ones() {
        let (mut daemon, lines) = tokio::io::duplex(1 << 16);
        let (out, mut device) = tokio::io::duplex(1 << 16);
        let relayed = tokio::spawn(relay(lines, out, KEEPALIVE, false));
        daemon.write_all(b"{\"a\":1}\n{\"b\":").await.unwrap();
        // Quiet in the middle of a line: no blank line inside it.
        tokio::time::sleep(KEEPALIVE * 2).await;
        daemon.write_all(b"2}\n").await.unwrap();
        // Then quiet between lines.
        tokio::time::sleep(KEEPALIVE + Duration::from_secs(1)).await;
        daemon.write_all(b"{\"c\":3}\n").await.unwrap();
        drop(daemon);
        relayed.await.unwrap().unwrap();
        let mut seen = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut device, &mut seen)
            .await
            .unwrap();
        assert_eq!(seen, "{\"a\":1}\n{\"b\":2}\n\n{\"c\":3}\n");
    }

    /// A request `len` bytes long or so, that gzip shrinks as JSON does.
    fn answer(body_len: usize, seed: usize) -> Request {
        let mut body = String::new();
        while body.len() < body_len {
            body.push_str(&format!(
                "line {seed}: the quick brown fox and the lazy dog. "
            ));
        }
        serde_json::from_value(serde_json::json!({
            "op": "answer",
            "session": {},
            "thread": seed,
            "body": body,
        }))
        .unwrap()
    }

    fn body(request: &Request) -> Option<&str> {
        match request {
            Request::Answer { body, .. } => Some(body),
            _ => None,
        }
    }

    /// A reply of about `rows` inbox rows: a timeline or an inbox's size.
    fn rows(rows: usize, tag: &str) -> serde_json::Value {
        let rows: Vec<_> = (0..rows)
            .map(|i| {
                serde_json::json!({
                    "seq": i,
                    "committee": "senate",
                    "from": "senator::claude-b5af4b6b",
                    "title": format!("{tag}: row {i}"),
                    "state": "open",
                })
            })
            .collect();
        serde_json::json!({ "tag": tag, "rows": rows })
    }

    /// Copy `from` to `to`, keeping what went by.
    async fn pump(
        mut from: impl AsyncRead + Unpin,
        mut to: impl AsyncWrite + Unpin,
        seen: Arc<Mutex<Vec<u8>>>,
    ) {
        let mut buf = vec![0; 1 << 16];
        loop {
            let n = match tokio::io::AsyncReadExt::read(&mut from, &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            seen.lock().unwrap().extend_from_slice(&buf[..n]);
            if to.write_all(&buf[..n]).await.is_err() {
                break;
            }
        }
        let _ = to.shutdown().await;
    }

    type Wire = Arc<Mutex<Vec<u8>>>;

    /// A device's and a machine's ends of one connection, and what went
    /// up and down it.
    fn tapped() -> (DuplexStream, DuplexStream, Wire, Wire) {
        let (device, near) = tokio::io::duplex(1 << 20);
        let (far, host) = tokio::io::duplex(1 << 20);
        let (up, down) = (Wire::default(), Wire::default());
        let (near_read, near_write) = tokio::io::split(near);
        let (far_read, far_write) = tokio::io::split(far);
        tokio::spawn(pump(near_read, far_write, up.clone()));
        tokio::spawn(pump(far_read, near_write, down.clone()));
        (device, host, up, down)
    }

    /// The frames on a v9 wire, each unpacked, and how many came packed.
    async fn unpacked(wire: &[u8], limit: usize) -> (Vec<serde_json::Value>, usize) {
        let mut reader = BufReader::new(wire);
        let (mut frames, mut packed) = (Vec::new(), 0);
        loop {
            let mut line = Vec::new();
            if reader.read_until(b'\n', &mut line).await.unwrap() == 0 {
                return (frames, packed);
            }
            packed += usize::from(line.starts_with(b":gz "));
            let frame = unpack_line(line, &mut reader, limit).await.unwrap();
            frames.push(serde_json::from_slice(&frame).unwrap());
        }
    }

    fn call_line(id: u64, request: Request) -> Vec<u8> {
        line(
            &Up::Call {
                id,
                request: Box::new(request),
                user_verified: false,
            },
            MAX_APP_REQUEST,
        )
        .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_packed_session_shrinks_long_frames_both_ways_and_leaves_short_ones() {
        let (device, host, up, down) = tapped();
        let served = tokio::spawn(machine(
            host,
            (KEEPALIVE, SILENCE_LIMIT, true),
            |request, _| {
                Ok(reply(match body(request) {
                    // A long answer for a long request: a timeline's size.
                    Some(body) => rows(body.len() / 40, "inbox"),
                    None => serde_json::json!("short"),
                }))
            },
            |_| Duration::ZERO,
        ));
        let conn = Conn::start(device, KEEPALIVE, SILENCE_LIMIT, true);
        let long = answer(64 * 1024, 1);
        let long_line = call_line(1, long.clone());
        let replied = conn
            .call(1, long_line.clone(), Duration::from_secs(5))
            .await
            .unwrap_or_else(|_| panic!("the long call failed"));
        let expected = rows(body(&long).unwrap().len() / 40, "inbox");
        assert_eq!(replied.result.as_ref(), Some(&expected));
        let short = conn
            .call(2, call_line(2, status()), Duration::from_secs(5))
            .await
            .unwrap_or_else(|_| panic!("the short call failed"));
        assert_eq!(short.result, Some(serde_json::json!("short")));
        drop(conn);
        served.await.unwrap();

        // Up: the long call packed, more than three times smaller; the
        // short one as it was.
        let up = up.lock().unwrap().clone();
        let (frames, packed) = unpacked(&up, MAX_APP_REQUEST).await;
        assert_eq!(packed, 1, "{}", String::from_utf8_lossy(&up));
        let calls: Vec<_> = frames.iter().filter(|f| f["type"] == "call").collect();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["request"]["body"], body(&long).unwrap());
        let short_line = call_line(2, status());
        assert!(
            up.ends_with(&short_line) || up.windows(short_line.len()).any(|w| w == short_line),
            "the short call goes plain"
        );
        let long_on_wire = up.len() - short_line.len();
        assert!(
            long_on_wire * 3 < long_line.len(),
            "{long_on_wire} on the wire for {}",
            long_line.len()
        );

        // Down: the long reply packed, the short one plain.
        let down = down.lock().unwrap().clone();
        let (frames, packed) = unpacked(&down, MAX_REPLY).await;
        assert_eq!(packed, 1);
        let replies: Vec<_> = frames.iter().filter(|f| f["type"] == "reply").collect();
        assert_eq!(replies[0]["reply"]["result"], expected);
        let long_reply = line(
            &Down::Reply {
                id: 1,
                reply: reply(expected.clone()),
            },
            MAX_REPLY,
        )
        .unwrap();
        let short_reply = line(
            &Down::Reply {
                id: 2,
                reply: reply(serde_json::json!("short")),
            },
            MAX_REPLY,
        )
        .unwrap();
        assert!(down.ends_with(&short_reply), "the short reply goes plain");
        let long_on_wire = down.len() - short_reply.len();
        assert!(
            long_on_wire * 3 < long_reply.len(),
            "{long_on_wire} on the wire for {}",
            long_reply.len()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn overlapping_packed_calls_and_keepalives_never_tear_a_frame() {
        let (device, host, up, down) = tapped();
        // Keepalives every few milliseconds both ways, answers out of
        // order: they interleave at every frame boundary there is.
        let every = Duration::from_millis(3);
        let served = tokio::spawn(machine(
            host,
            (every, SILENCE_LIMIT, true),
            |request, _| {
                let body = body(request).unwrap_or_default();
                Ok(reply(rows(body.len() / 40, &body[..12])))
            },
            |request| {
                let len = body(request).map_or(0, str::len);
                Duration::from_millis(1 + (len as u64 * 7919) % 40)
            },
        ));
        let conn = Arc::new(Conn::start(device, every, SILENCE_LIMIT, true));
        let calls = (1..=MAX_IN_FLIGHT as u64).map(|id| {
            let conn = conn.clone();
            async move {
                // Long and short ones, each its own.
                let size = if id % 3 == 0 {
                    100
                } else {
                    8 * 1024 * id as usize
                };
                let request = answer(size, id as usize);
                let tag = body(&request).unwrap()[..12].to_owned();
                let expected = rows(body(&request).unwrap().len() / 40, &tag);
                tokio::time::sleep(Duration::from_millis(id * 2)).await;
                match conn
                    .call(id, call_line(id, request), Duration::from_secs(30))
                    .await
                {
                    Ok(reply) => assert_eq!(reply.result, Some(expected), "call {id}"),
                    Err(_) => panic!("call {id} failed"),
                }
            }
        });
        futures::future::join_all(calls).await;
        // Quiet for a while: keepalives only.
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(conn);
        served.await.unwrap();

        let up = up.lock().unwrap().clone();
        let (frames, packed) = unpacked(&up, MAX_APP_REQUEST).await;
        let calls = frames.iter().filter(|f| f["type"] == "call").count();
        let keepalives = frames.iter().filter(|f| f["type"] == "keepalive").count();
        assert_eq!(calls, MAX_IN_FLIGHT);
        assert!(packed >= MAX_IN_FLIGHT * 2 / 3, "{packed} packed");
        assert!(keepalives >= 3, "{keepalives} keepalives up");

        let down = down.lock().unwrap().clone();
        let (frames, packed) = unpacked(&down, MAX_REPLY).await;
        let replies = frames.iter().filter(|f| f["type"] == "reply").count();
        let keepalives = frames.iter().filter(|f| f["type"] == "keepalive").count();
        assert_eq!(replies, MAX_IN_FLIGHT);
        assert!(packed >= MAX_IN_FLIGHT * 2 / 3, "{packed} packed");
        assert!(keepalives >= 3, "{keepalives} keepalives down");
    }

    /// `:gz <N>\n` and gzip of `bytes`.
    fn packed(bytes: &[u8]) -> Vec<u8> {
        let gzip = super::super::pack::gzip(bytes).unwrap();
        let mut framed = format!(":gz {}\n", gzip.len()).into_bytes();
        framed.extend(gzip);
        framed
    }

    #[tokio::test(start_paused = true)]
    async fn a_packed_reply_past_its_limit_ends_the_connection() {
        let (device, host) = tokio::io::duplex(1 << 16);
        let conn = Conn::start(device, KEEPALIVE, SILENCE_LIMIT, true);
        let (host_read, mut host_write) = tokio::io::split(host);
        let mut host_read = BufReader::new(host_read);
        let machine = tokio::spawn(async move {
            let mut call = Vec::new();
            host_read.read_until(b'\n', &mut call).await.unwrap();
            // A few kilobytes that stand for more than any reply may be.
            let mut bomb = br#"{"type":"reply","id":1,"reply":{"ok":true,"result":""#.to_vec();
            bomb.resize(MAX_REPLY + 1, b'a');
            bomb.extend_from_slice(br#""}}"#);
            let bomb = packed(&bomb);
            assert!(bomb.len() < 64 * 1024);
            host_write.write_all(&bomb).await.unwrap();
            // Held open: the device ends it.
            std::future::pending::<()>().await;
        });
        let outcome = conn
            .call(1, call_line(1, status()), Duration::from_secs(30))
            .await;
        assert!(matches!(outcome, Err(CallError::Failed(_))));
        assert!(conn.closed());
        machine.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_packed_call_past_its_limit_or_on_a_plain_session_is_never_served() {
        for (session_packed, frame) in [
            // Past the limit, on a packed session.
            (true, {
                let mut bomb = line(
                    &Up::Call {
                        id: 1,
                        request: Box::new(answer(MAX_APP_REQUEST, 1)),
                        user_verified: false,
                    },
                    usize::MAX,
                )
                .unwrap();
                bomb.pop();
                packed(&bomb)
            }),
            // Within it, on a session that is not packed (v6).
            (false, {
                let mut call = call_line(1, answer(4096, 1));
                call.pop();
                packed(&call)
            }),
        ] {
            let (mut device, host) = tokio::io::duplex(1 << 20);
            let handled = Arc::new(AtomicU64::new(0));
            let (reader, writer) = tokio::io::split(host);
            let count = handled.clone();
            let served = tokio::spawn(async move {
                serve(
                    reader,
                    writer,
                    (KEEPALIVE, SILENCE_LIMIT, session_packed),
                    |_, _| {
                        count.fetch_add(1, Ordering::SeqCst);
                        async { Ok(reply(serde_json::json!(null))) }
                    },
                )
                .await;
            });
            device.write_all(&frame).await.unwrap();
            // And a good call after it, which comes too late.
            device.write_all(&call_line(2, status())).await.unwrap();
            // The machine ends the session at once, not at the silence
            // limit.
            tokio::time::timeout(Duration::from_secs(1), served)
                .await
                .expect("the session goes on")
                .unwrap();
            assert_eq!(
                handled.load(Ordering::SeqCst),
                0,
                "packed: {session_packed}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_packed_relay_packs_long_lines_whole_and_keeps_the_blank_ones() {
        let (mut daemon, lines) = tokio::io::duplex(1 << 20);
        let (out, mut device) = tokio::io::duplex(1 << 20);
        let relayed = tokio::spawn(relay(lines, out, KEEPALIVE, true));
        let catch_up = {
            let mut line = serde_json::to_vec(&rows(2000, "catch-up")).unwrap();
            line.push(b'\n');
            line
        };
        // A long line in two halves, quiet in between: no blank line in it.
        let (first, second) = catch_up.split_at(catch_up.len() / 2);
        daemon.write_all(first).await.unwrap();
        tokio::time::sleep(KEEPALIVE * 2).await;
        daemon.write_all(second).await.unwrap();
        daemon.write_all(b"{\"b\":2}\n").await.unwrap();
        // Then quiet between lines.
        tokio::time::sleep(KEEPALIVE + Duration::from_secs(1)).await;
        daemon.write_all(&catch_up).await.unwrap();
        drop(daemon);
        relayed.await.unwrap().unwrap();
        let mut wire = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut device, &mut wire)
            .await
            .unwrap();
        assert!(
            wire.len() * 3 < catch_up.len() * 2,
            "{} on the wire for {}",
            wire.len(),
            catch_up.len() * 2
        );
        let mut reader = BufReader::new(wire.as_slice());
        let mut seen = Vec::new();
        loop {
            let mut line = Vec::new();
            if reader.read_until(b'\n', &mut line).await.unwrap() == 0 {
                break;
            }
            let was_packed = line.starts_with(b":gz ");
            let line = unpack_line(line, &mut reader, ipc::MAX_LINE).await.unwrap();
            seen.push((was_packed, line));
        }
        let catch_up = catch_up[..catch_up.len() - 1].to_vec();
        assert_eq!(
            seen,
            vec![
                (true, catch_up.clone()),
                (false, b"{\"b\":2}".to_vec()),
                (false, Vec::new()),
                (true, catch_up),
            ]
        );
    }
}
