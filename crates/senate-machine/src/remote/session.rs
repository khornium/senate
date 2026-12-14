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
//! cellular, or a NAT or proxy that drops idle flows, is found out within a
//! minute instead of when a request times out. A v6 client's long streams
//! (`app_watch`, `timeline_watch`, `activity_watch`) get the machine's half
//! of that as blank lines between whole lines ([`relay`]).
//!
//! A machine from before v6 closes a session call unanswered; the client
//! ([`AppSession`]) then makes single `app_call`s for a while.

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

use super::{
    Client, Closed, HANDSHAKE, MAX_APP_REQUEST, MAX_REPLY, Pipe, locked, read_message, refused,
};
use crate::ipc::{self, Request};

/// How long either side of a session, or the machine on a v6 stream, stays
/// quiet before it writes a keepalive.
pub const KEEPALIVE: Duration = Duration::from_secs(25);
/// How long a session or v6 stream may stay silent before its reader
/// calls the connection dead: two keepalives missed, and a margin.
pub const SILENCE_LIMIT: Duration = Duration::from_secs(60);
/// The most requests one session runs at once; another is refused.
pub(super) const MAX_IN_FLIGHT: usize = 16;
/// How long a machine that closed a v6 call unanswered is taken for an
/// older one before it is asked again.
pub(super) const LEGACY_RETRY: Duration = Duration::from_secs(600);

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
/// once. Returns when the device closes the connection or goes silent
/// for `silence`, after the calls it made are answered.
pub(super) async fn serve<R, W, H, F>(
    reader: R,
    writer: W,
    (every, silence): (Duration, Duration),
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
        while let Ok(Ok(frame)) =
            tokio::time::timeout(silence, read_message::<Up, _>(&mut reader, MAX_APP_REQUEST)).await
        {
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
        line(&frame, MAX_REPLY).or_else(|_| {
            line(
                &Down::Refused {
                    id,
                    message: "the reply is too large for a paired device".into(),
                },
                MAX_REPLY,
            )
        })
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
/// without one: what a v6 client reads to know the stream is alive.
/// Ends at the end of `from` (everything passed on) or a failed write.
pub(super) async fn relay<R, W>(from: R, mut to: W, every: Duration) -> std::io::Result<()>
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
                    put(&mut to, &pending).await?;
                    pending.clear();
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
    up: mpsc::Sender<Vec<u8>>,
    pending: Pending,
    closed: Arc<AtomicBool>,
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
    fn start<S>(stream: S, every: Duration, silence: Duration) -> Self
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (up, lines) = mpsc::channel(MAX_IN_FLIGHT * 2);
        let pending = Pending::default();
        let closed = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(drive(
            stream,
            lines,
            pending.clone(),
            closed.clone(),
            (every, silence),
        ))
        .abort_handle();
        Self {
            up,
            pending,
            closed,
            task,
        }
    }

    fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    async fn call(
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
            Err(elapsed) => Err(CallError::Failed(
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
    pending: Pending,
    closed: Arc<AtomicBool>,
    (every, silence): (Duration, Duration),
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (reader, writer) = tokio::io::split(stream);
    let keepalive = line(&Up::Keepalive {}, MAX_APP_REQUEST).unwrap_or_default();
    let reading = async {
        let mut reader = Pipe::new(reader);
        loop {
            let frame =
                tokio::time::timeout(silence, read_message::<Down, _>(&mut reader, MAX_REPLY))
                    .await;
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
        let stream = self.client().open_session().await?;
        let conn = Arc::new(Conn::start(stream, self.timing.0, self.timing.1));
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
        let _turn = self
            .turns
            .acquire()
            .await
            .context("the remote session is closed")?;
        for _ in 0..2 {
            let conn = match self.connection().await {
                Ok(conn) => conn,
                Err(error) if error.is::<Closed>() => {
                    // A machine from before sessions: one call each.
                    client.mark_legacy();
                    return client.app_call(request, user_verified, timeout).await;
                }
                Err(error) => return Err(error),
            };
            match conn.call(id, frame.clone(), timeout).await {
                Ok(reply) => return Ok(reply),
                Err(CallError::Failed(error)) => return Err(error),
                // Lost before it went out: on a new connection.
                Err(CallError::NotSent) => self.forget(&conn),
            }
        }
        bail!("the connection to the remote machine was lost")
    }

    /// Drop `conn` if it is still the one kept.
    fn forget(&self, conn: &Arc<Conn>) {
        let mut kept = locked(&self.conn);
        if kept.as_ref().is_some_and(|kept| Arc::ptr_eq(kept, conn)) {
            kept.take();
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
        timing: (Duration, Duration),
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
            (KEEPALIVE, SILENCE_LIMIT),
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
        let conn = Arc::new(Conn::start(device, KEEPALIVE, SILENCE_LIMIT));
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
            (KEEPALIVE, SILENCE_LIMIT),
            |request, _| match request {
                Request::Ping => Err("device has no app_control grant".into()),
                _ => Ok(reply(serde_json::json!("fine"))),
            },
            |_| Duration::ZERO,
        ));
        let conn = Conn::start(device, KEEPALIVE, SILENCE_LIMIT);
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
                (KEEPALIVE, SILENCE_LIMIT),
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
        for _ in 0..4 {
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
    async fn a_silent_machine_is_called_dead_and_its_waiters_fail() {
        let (device, host) = tokio::io::duplex(1 << 16);
        let conn = Conn::start(device, KEEPALIVE, SILENCE_LIMIT);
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
        assert!(started.elapsed() <= SILENCE_LIMIT + Duration::from_secs(1));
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
            (KEEPALIVE, SILENCE_LIMIT),
            |_, _| Ok(reply(serde_json::json!(null))),
            |_| Duration::from_secs(10),
        ));
        let conn = Arc::new(Conn::start(device, KEEPALIVE, SILENCE_LIMIT));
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
        let relayed = tokio::spawn(relay(lines, out, KEEPALIVE));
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
}
