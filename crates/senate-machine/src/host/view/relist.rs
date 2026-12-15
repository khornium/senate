//! When `senate watch` asks for the session listing again.
//!
//! It used to ask every two seconds. On a compute node each listing is
//! the control plane's answer for every machine's sessions, so two open
//! watches cost a listing a second across the network. Now the local
//! daemon's `watch` stream ([`crate::ipc::Request::Watch`]) says when the
//! sessions change, and the listing is asked shortly after (a burst of
//! changes asks once); while that stream is up the listing is still asked
//! every [`HEALTHY`] in case a change elsewhere was not announced here, and
//! every [`DISCONNECTED`] while it is down.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use crate::ipc::WatchEvent;

/// How often a listing with no event stream (another machine's) is asked.
pub(super) const POLL: Duration = Duration::from_secs(2);
/// How often the listing is asked while the event stream is up.
pub(super) const HEALTHY: Duration = Duration::from_secs(30);
/// How often it is asked while the event stream is down.
pub(super) const DISCONNECTED: Duration = Duration::from_secs(5);
/// How long after a change the listing is asked: a burst asks once.
pub(super) const DEBOUNCE: Duration = Duration::from_millis(250);
/// The least time between two listings a session change asks for.
pub(super) const CHANGE_GAP: Duration = Duration::from_secs(1);
/// The least time between two listings committee activity asks for (an
/// inbox's attention): it comes far more often than a session changes.
pub(super) const ACTIVITY_GAP: Duration = Duration::from_secs(5);
/// How long the event stream waits before it connects again, at first and
/// at most.
const BACKOFF: (Duration, Duration) = (Duration::from_millis(250), Duration::from_secs(5));

/// What an event says about the listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Wake {
    /// The sessions (or their prompts) changed, or events were missed.
    Change,
    /// Committee activity: an inbox's attention may have changed.
    Activity,
}

impl Wake {
    /// What `event` says about the listing, if anything.
    pub(super) fn of(event: &WatchEvent) -> Option<Self> {
        match event {
            WatchEvent::Sessions
            | WatchEvent::ApprovalRequested(_)
            | WatchEvent::ApprovalResolved { .. }
            | WatchEvent::Roles
            | WatchEvent::Lagged { .. } => Some(Self::Change),
            WatchEvent::Inbox { .. } | WatchEvent::ForPerson { .. } => Some(Self::Activity),
            WatchEvent::Status(_) | WatchEvent::ConferencesChanged => None,
        }
    }

    fn gap(self) -> Duration {
        match self {
            Self::Change => CHANGE_GAP,
            Self::Activity => ACTIVITY_GAP,
        }
    }
}

/// When the listing is next asked.
#[derive(Debug, Clone)]
pub(super) struct Schedule {
    /// When it was last asked.
    last: Instant,
    /// When a change asks for it, if one did.
    woken: Option<Instant>,
}

impl Schedule {
    /// A listing just asked.
    pub(super) fn new(now: Instant) -> Self {
        Self {
            last: now,
            woken: None,
        }
    }

    /// An event `wake` came at `now`.
    pub(super) fn wake(&mut self, wake: Wake, now: Instant) {
        let at = (now + DEBOUNCE).max(self.last + wake.gap());
        self.woken = Some(self.woken.map_or(at, |woken| woken.min(at)));
    }

    /// When the listing is next asked: `events` is `None` without an event
    /// stream, else whether it is up.
    pub(super) fn due(&self, events: Option<bool>) -> Instant {
        let every = match events {
            None => POLL,
            Some(true) => HEALTHY,
            Some(false) => DISCONNECTED,
        };
        let periodic = self.last + every;
        self.woken.map_or(periodic, |woken| woken.min(periodic))
    }

    /// The listing was asked at `now`.
    pub(super) fn asked(&mut self, now: Instant) {
        self.last = now;
        self.woken = None;
    }

    /// Ask it as soon as possible.
    pub(super) fn now(&mut self, now: Instant) {
        self.woken = Some(now);
    }
}

/// The local daemon's event stream, kept open in the background: connected
/// again with backoff when it ends.
pub(super) struct Events {
    woken: Arc<Notify>,
    wake: Arc<std::sync::Mutex<Option<Wake>>>,
    up: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Events {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Events {
    /// Follow the daemon's events at `socket`.
    pub(super) fn follow(socket: PathBuf) -> Self {
        let woken = Arc::new(Notify::new());
        let wake = Arc::new(std::sync::Mutex::new(None));
        let up = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(run(socket, woken.clone(), wake.clone(), up.clone()));
        Self {
            woken,
            wake,
            up,
            task,
        }
    }

    /// Whether the stream is up now.
    pub(super) fn up(&self) -> bool {
        self.up.load(Ordering::Acquire)
    }

    /// The next event that says something about the listing: a change
    /// outranks activity that came with it.
    pub(super) async fn next(&self) -> Wake {
        loop {
            self.woken.notified().await;
            if let Some(wake) = lock(&self.wake).take() {
                return wake;
            }
        }
    }
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn note(wake: &std::sync::Mutex<Option<Wake>>, woken: &Notify, event: Wake) {
    let mut pending = lock(wake);
    *pending = Some(match *pending {
        Some(Wake::Change) => Wake::Change,
        _ => event,
    });
    woken.notify_one();
}

async fn run(
    socket: PathBuf,
    woken: Arc<Notify>,
    wake: Arc<std::sync::Mutex<Option<Wake>>>,
    up: Arc<AtomicBool>,
) {
    let mut backoff = BACKOFF.0;
    let mut connected_before = false;
    loop {
        let opened = async {
            crate::ipc::IpcClient::connect(&socket, Duration::from_secs(2))
                .await?
                .watch(false, Duration::from_secs(5))
                .await
        }
        .await;
        match opened {
            Ok(mut stream) => {
                up.store(true, Ordering::Release);
                backoff = BACKOFF.0;
                // Changes while it was down were not announced.
                if connected_before {
                    note(&wake, &woken, Wake::Change);
                }
                connected_before = true;
                while let Ok(Some(event)) = stream.next().await {
                    if let Some(event) = Wake::of(&event) {
                        note(&wake, &woken, event);
                    }
                }
                up.store(false, Ordering::Release);
            }
            // The daemon will not stream to this caller: the listing is
            // asked on the clock alone.
            Err(crate::ipc::ClientError::Remote(error)) => {
                tracing::debug!(error = %error.message, "watch: no session events; relisting on the clock");
                return;
            }
            Err(_) => {}
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(BACKOFF.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_listing_is_asked_on_the_clock_by_how_the_event_stream_is() {
        let t = Instant::now();
        let schedule = Schedule::new(t);
        assert_eq!(schedule.due(None), t + POLL);
        assert_eq!(schedule.due(Some(true)), t + HEALTHY);
        assert_eq!(schedule.due(Some(false)), t + DISCONNECTED);
    }

    #[test]
    fn a_change_asks_soon_once_for_a_burst_and_never_too_often() {
        let t = Instant::now();
        let mut schedule = Schedule::new(t);
        // Long after the last listing: a debounce away.
        let later = t + Duration::from_secs(10);
        schedule.wake(Wake::Change, later);
        schedule.wake(Wake::Change, later + Duration::from_millis(100));
        assert_eq!(schedule.due(Some(true)), later + DEBOUNCE);
        schedule.asked(later + DEBOUNCE);
        assert_eq!(schedule.due(Some(true)), later + DEBOUNCE + HEALTHY);
        // Right after a listing: not before the gap.
        let soon = later + DEBOUNCE + Duration::from_millis(10);
        schedule.wake(Wake::Change, soon);
        assert_eq!(schedule.due(Some(true)), later + DEBOUNCE + CHANGE_GAP);
    }

    #[test]
    fn activity_asks_less_often_than_a_change() {
        let t = Instant::now();
        let mut schedule = Schedule::new(t);
        schedule.wake(Wake::Activity, t + Duration::from_millis(10));
        assert_eq!(schedule.due(Some(true)), t + ACTIVITY_GAP);
        schedule.wake(Wake::Change, t + Duration::from_millis(20));
        assert_eq!(schedule.due(Some(true)), t + CHANGE_GAP);
        schedule.now(t + Duration::from_millis(30));
        assert_eq!(schedule.due(Some(true)), t + Duration::from_millis(30));
    }

    #[test]
    fn which_events_wake_the_listing() {
        assert_eq!(Wake::of(&WatchEvent::Sessions), Some(Wake::Change));
        assert_eq!(
            Wake::of(&WatchEvent::Lagged { missed: 3 }),
            Some(Wake::Change)
        );
        assert_eq!(Wake::of(&WatchEvent::ConferencesChanged), None);
    }

    /// A daemon that answers `watch` and then writes what `events` gives,
    /// one connection after another; each accepted connection is counted.
    #[cfg(unix)]
    async fn fake_daemon(
        socket: &std::path::Path,
        mut events: tokio::sync::mpsc::Receiver<Option<WatchEvent>>,
    ) -> Arc<std::sync::atomic::AtomicUsize> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = accepted.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                count.fetch_add(1, Ordering::SeqCst);
                let (read, mut write) = stream.into_split();
                let mut lines = tokio::io::BufReader::new(read).lines();
                let request = lines.next_line().await.unwrap().unwrap_or_default();
                assert!(request.contains("watch"), "{request}");
                write
                    .write_all(b"{\"ok\":true,\"result\":null}\n")
                    .await
                    .unwrap();
                // `None`: end this connection.
                while let Some(Some(event)) = events.recv().await {
                    let mut line = serde_json::to_vec(&event).unwrap();
                    line.push(b'\n');
                    write.write_all(&line).await.unwrap();
                }
            }
        });
        accepted
    }

    #[cfg(unix)]
    async fn within<F: std::future::Future>(what: &str, future: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(5), future)
            .await
            .unwrap_or_else(|_| panic!("timed out: {what}"))
    }

    /// A session change on the daemon's stream wakes the listing; when the
    /// stream ends it is down, connects again, and says changes may have
    /// been missed.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_daemons_events_wake_the_listing_and_it_reconnects() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("d.sock");
        let (send, events) = tokio::sync::mpsc::channel(8);
        let accepted = fake_daemon(&socket, events).await;
        let watch = Events::follow(socket);
        within("up", async {
            while !watch.up() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        send.send(Some(WatchEvent::ConferencesChanged))
            .await
            .unwrap();
        send.send(Some(WatchEvent::Sessions)).await.unwrap();
        assert_eq!(within("a change", watch.next()).await, Wake::Change);
        // The connection ends: down, then up again with a change.
        send.send(None).await.unwrap();
        within("reconnect", async {
            while accepted.load(Ordering::SeqCst) < 2 || !watch.up() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert_eq!(within("missed changes", watch.next()).await, Wake::Change);
    }
}
