//! A detached terminal owner. The daemon records the session's identity, but
//! only this process holds the master PTY and its child.

pub(crate) mod activity;
pub(crate) mod conpty;
pub(crate) mod control;
pub mod diagnostics;
pub(crate) mod dnd;
mod emulation;
pub(crate) mod evidence;
mod input;
mod keyboard;
pub(crate) mod keys;
pub(crate) mod look;
#[cfg(unix)]
pub(crate) mod paste;
/// Pastes and uploads go into a host's directory, which has no local unix drop
/// directory implementation on Windows yet.
#[cfg(windows)]
pub(crate) mod paste {
    use std::ffi::OsStr;
    use std::io;
    use std::path::{Path, PathBuf};

    fn unsupported() -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, super::HOSTED_UNSUPPORTED)
    }

    #[allow(dead_code)]
    pub(crate) enum Incoming<'a> {
        File(&'a mut dyn io::Read),
        Archive(&'a mut dyn io::Read),
    }

    pub(crate) fn store_drop(_: &Path, _: &OsStr, _: Incoming<'_>) -> io::Result<PathBuf> {
        Err(unsupported())
    }

    pub(crate) fn session_directory(_: &crate::Paths, _: &str) -> io::Result<PathBuf> {
        Err(unsupported())
    }

    pub(crate) fn remove_session_drops(_: &crate::Paths, _: &str) -> io::Result<()> {
        Ok(())
    }

    pub(crate) fn open_session_file(
        _: &crate::Paths,
        _: &str,
        _: Option<&Path>,
        _: &Path,
    ) -> io::Result<(std::fs::File, String, u64)> {
        Err(unsupported())
    }
}
mod picker;
pub mod prompt;
pub mod scratch;
mod scroll;
mod terminal;

/// What a terminal sends on for `bytes` typed or pasted into it, for a
/// test elsewhere.
#[cfg(all(test, unix))]
pub(crate) fn paste_for_test(bytes: &[u8]) -> Vec<u8> {
    terminal::paste_for_test(bytes)
}
pub(crate) mod title;
pub mod view;
mod vt;
pub(crate) mod watch;

use crate::fsmode::{DirBuilderExt, OpenOptionsExt};
#[cfg(unix)]
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use std::time::Instant;

use crate::local::{Listener as UnixListener, Stream as UnixStream};
use anyhow::{Context, bail, ensure};
#[cfg(unix)]
use pty_process::{OwnedWritePty, Size};
use senate_core::EventId;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::broadcast;

use crate::host_approval::observed_at;
use crate::ipc::{self, HostedModel, HostedRuntime, Request};
pub mod codex_backend;

#[cfg(unix)]
use crate::paths::SOCKET_PATH_LIMIT;
use crate::paths::{HOME_ENV, Paths};

use emulation::{Colors, Emulation, Scheme};
pub use picker::{Choice, pick, pick_in, pick_session};
pub use terminal::{Busy, attach};
pub use terminal::{
    TakenOver, TakeoverUnsupported, attach_local, attach_local_with, attach_remote,
    attach_through_daemon,
};

pub(crate) const START_TIMEOUT: Duration = Duration::from_secs(10);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);
pub(crate) const IO_CHUNK: usize = 8192;
/// The host's greeting. A host from before terminal colours greets with
/// [`ATTACHED_PLAIN`] and takes only resize and key frames.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) const ATTACHED: u8 = 2;
/// The viewer uses its main screen and sends its size before the snapshot.
pub(crate) const ATTACHED_NATIVE: u8 = 3;
/// Native viewer with focus-based write-lock handoff (`FOCUS` frames).
pub(crate) const ATTACHED_SHARED: u8 = 4;
#[cfg_attr(windows, allow(dead_code))]
pub(crate) const ATTACHED_PLAIN: u8 = 1;
pub(crate) const BUSY: u8 = 0;
/// A viewer answered [`BUSY`] with this to take the session from the
/// terminal that holds it (`senate attach --takeover`). The host then
/// greets it as it greets any viewer. A host from before takeover closes
/// the connection after `BUSY`, and the viewer reads that end.
pub(crate) const TAKEOVER: u8 = 5;
/// How long a refused viewer has to ask for [`TAKEOVER`].
const TAKEOVER_WAIT: Duration = Duration::from_secs(2);
/// The last thing a host sends a terminal another one took the session
/// from, before closing it: an OSC that no terminal shows, so a viewer
/// from before takeover draws nothing for it. A viewer that knows it says
/// what happened and does not reconnect.
pub(crate) const TAKEN_OVER: &[u8] = b"\x1b]6973;senate;taken-over\x07";
pub(crate) const RESIZE: u8 = 1;
pub(crate) const KEYS: u8 = 2;
/// What the viewer's terminal says about its colours, as JSON.
pub(crate) const COLORS: u8 = 3;
/// Focus change from a viewer: 1 byte (`1` = focused / acquire write lock,
/// `0` = unfocused / release write lock).
pub(crate) const FOCUS: u8 = 4;
/// DECSET 1004: ask the viewer's terminal to report focus-in (`CSI I`) and
/// focus-out (`CSI O`) so unfocused attachments yield the write lock.
const ENABLE_FOCUS_REPORTING: &[u8] = b"\x1b[?1004h";

pub(in crate::host) struct PtyWriter {
    kind: PtyWriterKind,
}

enum PtyWriterKind {
    #[cfg(unix)]
    Unix(OwnedWritePty),
    #[cfg(windows)]
    Windows(conpty::WriteHalf),
    #[cfg(test)]
    Test(Arc<Mutex<Vec<u8>>>),
}

#[cfg(unix)]
impl From<OwnedWritePty> for PtyWriter {
    fn from(inner: OwnedWritePty) -> Self {
        Self {
            kind: PtyWriterKind::Unix(inner),
        }
    }
}

#[cfg(windows)]
impl From<conpty::WriteHalf> for PtyWriter {
    fn from(inner: conpty::WriteHalf) -> Self {
        Self {
            kind: PtyWriterKind::Windows(inner),
        }
    }
}

impl PtyWriter {
    #[cfg(test)]
    fn test_sink() -> (Self, Arc<Mutex<Vec<u8>>>) {
        let buf = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                kind: PtyWriterKind::Test(Arc::clone(&buf)),
            },
            buf,
        )
    }

    async fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        match &mut self.kind {
            #[cfg(unix)]
            PtyWriterKind::Unix(inner) => inner.write_all(bytes).await,
            #[cfg(windows)]
            PtyWriterKind::Windows(inner) => inner.write_all(bytes).await,
            #[cfg(test)]
            PtyWriterKind::Test(buf) => {
                buf.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(bytes);
                Ok(())
            }
        }
    }

    fn resize(&self, rows: u16, cols: u16) -> anyhow::Result<()> {
        match &self.kind {
            #[cfg(unix)]
            PtyWriterKind::Unix(inner) => {
                inner.resize(Size::new(rows, cols))?;
                Ok(())
            }
            #[cfg(windows)]
            PtyWriterKind::Windows(inner) => {
                inner.resize(rows, cols)?;
                Ok(())
            }
            #[cfg(test)]
            PtyWriterKind::Test(_) => Ok(()),
        }
    }
}

/// The TUI's side of the PTY, shared by the output pump, which answers for
/// an absent viewer, and the relay of an attached one.
struct Tty {
    write: tokio::sync::Mutex<PtyWriter>,
    emulation: Mutex<Emulation>,
    output_gate: tokio::sync::Mutex<()>,
    attached: AtomicBool,
    /// The screen as watchers are shown it, at the PTY's size.
    screen: Arc<watch::Screen>,
    /// Someone looks for the attached terminal: it rings and flashes its
    /// title ([`title::FLASH_ON`]).
    find: tokio::sync::Notify,
}

impl Tty {
    fn new(write: impl Into<PtyWriter>, scheme: Scheme, rows: u16, cols: u16) -> Self {
        Self {
            write: tokio::sync::Mutex::new(write.into()),
            emulation: Mutex::new(Emulation::new(scheme)),
            output_gate: tokio::sync::Mutex::new(()),
            attached: AtomicBool::new(false),
            screen: Arc::new(watch::Screen::new(rows, cols)),
            find: tokio::sync::Notify::new(),
        }
    }

    #[cfg(unix)]
    async fn output(&self, bytes: &[u8]) -> Vec<u8> {
        self.process_output(bytes, false).await
    }

    async fn process_output(&self, bytes: &[u8], batch: bool) -> Vec<u8> {
        let _gate = self.output_gate.lock().await;
        let (answer, display, program) = {
            let mut emulation = self.emulation();
            let (answer, display) = emulation.route(bytes);
            (answer, display, emulation.take_program())
        };
        if let Some(status) = program {
            tracing::debug!(state = ?status.as_ref().map(|s| s.state), kind = ?status.as_ref().and_then(|s| s.kind.as_deref()), "program status");
            self.screen.report_program(status.map(|s| s.state));
        }
        if !answer.is_empty() {
            self.screen.flush_output();
            // A native terminal may answer DA as soon as the viewer sees
            // it. Send virtual replies first so DA still closes the probe.
            let write = async { self.write.lock().await.write_all(&answer).await };
            match tokio::time::timeout(Duration::from_millis(250), write).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::debug!(%error, "answering a coding TUI terminal query"),
                Err(_) => tracing::debug!("the coding TUI did not take its terminal's answer"),
            }
        }
        if !display.is_empty() {
            self.screen
                .process_output(&display, batch.then(tokio::time::Instant::now));
        }
        display
    }

    /// Set the PTY's size, the viewer's doing or a watcher's fit; watchers
    /// are told.
    async fn resize(&self, rows: u16, cols: u16) -> anyhow::Result<()> {
        let write = self.write.lock().await;
        if self.screen.size() != (rows, cols) {
            write.resize(rows, cols)?;
            self.screen.resize(rows, cols);
        }
        Ok(())
    }

    /// Fit the PTY to what watchers last asked, whenever that may be due,
    /// as long as no viewer is attached: an attached viewer's size wins.
    async fn fit(&self) -> anyhow::Result<()> {
        loop {
            self.screen.fit_due().await;
            if self.attached.load(Ordering::Acquire) {
                continue;
            }
            if let Some((rows, cols)) = self.screen.wanted_fit()
                && (rows, cols) != self.screen.size()
            {
                self.resize(rows, cols).await?;
            }
        }
    }

    #[cfg(target_os = "macos")]
    async fn follow_appearance(&self) {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let scheme = emulation::system_scheme().await;
            let mut write = self.write.lock().await;
            let report = self.emulation().system(scheme);
            if !report.is_empty() {
                let _ = tokio::time::timeout(Duration::from_millis(250), write.write_all(&report))
                    .await;
            }
        }
    }

    fn emulation(&self) -> MutexGuard<'_, Emulation> {
        self.emulation
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

pub(crate) fn directory(paths: &Paths, id: &EventId) -> PathBuf {
    hosts(paths).join(id.to_string())
}

fn hosts(paths: &Paths) -> PathBuf {
    paths.home().join("hosts")
}

pub fn socket(paths: &Paths, id: &EventId) -> PathBuf {
    directory(paths, id).join("tty")
}

/// Host-owned facts that outlive a bridge restart. Raw terminal bytes
/// never enter this record.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct ViewerActivity {
    pub attached: bool,
    pub input_at: u64,
    pub detached_at: u64,
    /// The attached viewer's terminal device (`/dev/ttys012`), when it said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tty: Option<String>,
    /// Whether a viewer left a line typed but not submitted ([`Viewer`]'s
    /// draft): only whether, never the text. The daemon holds what can
    /// wait while it stands ([`crate::daemon`]'s dialogue hold).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub draft: bool,
}

// An attached terminal only stands in for a person who has used it in
// the last three minutes. Leaving an attachment open cannot hide a prompt.
const VIEWER_IDLE_NS: u64 = 3 * 60 * 1_000_000_000;

impl ViewerActivity {
    /// Whether a person sits at this viewer: attached and typed into it
    /// within the last three minutes.
    pub(crate) fn attended(&self, now: u64) -> bool {
        self.unattended_since(now).is_none()
    }

    /// When this viewer stopped counting as attended, if it has.
    pub(crate) fn unattended_since(&self, now: u64) -> Option<u64> {
        if self.attached && self.input_at > self.detached_at {
            let idle_at = self.input_at.saturating_add(VIEWER_IDLE_NS);
            return (now >= idle_at).then_some(idle_at);
        }
        Some(self.detached_at)
    }
}

pub(crate) fn viewer_activity(paths: &Paths, id: &EventId) -> Option<ViewerActivity> {
    let data = std::fs::read(directory(paths, id).join("viewer.json")).ok()?;
    serde_json::from_slice(&data).ok()
}

pub(crate) fn approval_candidate(paths: &Paths, id: &EventId) -> PathBuf {
    directory(paths, id).join("approval-candidate")
}

struct Viewer {
    path: PathBuf,
    activity: ViewerActivity,
    dirty: bool,
    /// Whether a viewer left a line typed but not submitted. Kept only in
    /// memory: the idle nudge must never be typed onto it.
    draft: input::Draft,
}

impl Viewer {
    fn lock(viewer: &Mutex<Self>) -> MutexGuard<'_, Self> {
        viewer.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn record(&mut self) {
        self.dirty = false;
        let saved = (|| -> anyhow::Result<()> {
            let staged = self.path.with_extension("tmp");
            std::fs::write(&staged, serde_json::to_vec(&self.activity)?)?;
            std::fs::rename(staged, &self.path)?;
            Ok(())
        })();
        if let Err(error) = saved {
            let _ = std::fs::remove_file(&self.path);
            tracing::warn!(%error, path = %self.path.display(), "recording activity of the terminal viewer");
        }
    }

    fn input(&mut self, at: u64) {
        if at > self.activity.input_at {
            self.activity.input_at = at;
            self.dirty = true;
        }
    }
}

fn open_lock(dir: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join("owner"))
}

/// The operating system releases this lock even if the host crashes.
pub(crate) fn running(paths: &Paths, id: &EventId) -> io::Result<bool> {
    let file = match crate::fsmode::no_follow(OpenOptions::new().read(true))
        .open(directory(paths, id).join("owner"))
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// A host can outlive a daemon that stops during a launch.
/// Its lock still occupies a slot while it waits for registration.
pub(crate) fn running_ids(paths: &Paths) -> io::Result<Vec<EventId>> {
    let entries = match std::fs::read_dir(hosts(paths)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => return Err(error),
    };
    let mut live = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(id) = name.to_str().and_then(|name| name.parse().ok())
            && running(paths, &id)?
        {
            live.push(id);
        }
    }
    Ok(live)
}

/// Removes the directory of every host that is not running, except those
/// `keep` names (a launch still starting): what `senate session prune`
/// clears. Returns the ids removed.
pub(crate) fn remove_ended(
    paths: &Paths,
    keep: impl Fn(&EventId) -> bool,
) -> io::Result<Vec<EventId>> {
    let entries = match std::fs::read_dir(hosts(paths)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => return Err(error),
    };
    let mut removed = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<EventId>().ok())
        else {
            continue;
        };
        if !entry.file_type()?.is_dir() || keep(&id) {
            continue;
        }
        if remove_if_ended(&entry.path())? {
            removed.push(id);
        }
    }
    Ok(removed)
}

/// Removes the directory of the host `id` unless it runs: what a cleanup
/// clears for a session it forgets. Whether it removed one.
pub(crate) fn remove_ended_host(paths: &Paths, id: &EventId) -> io::Result<bool> {
    remove_if_ended(&directory(paths, id))
}

/// Removes a host's directory, `path`, unless its host holds its lock.
fn remove_if_ended(path: &Path) -> io::Result<bool> {
    // Held while removing: a host taking it now waits, then finds it gone.
    let _lock = match File::open(path.join("owner")) {
        Ok(file) => match file.try_lock() {
            Ok(()) => Some(file),
            Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Remove abandoned, old launch directories. A live lock or a recent
/// directory can belong to a launch at any point in its startup.
pub(crate) fn prune_abandoned(paths: &Paths, age: Duration) -> io::Result<()> {
    let entries = match std::fs::read_dir(hosts(paths)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let known_id = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.parse::<EventId>().is_ok());
        if !known_id || !entry.file_type()?.is_dir() {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.elapsed().ok())
            .is_some_and(|elapsed| elapsed >= age);
        if !old {
            continue;
        }
        let path = entry.path();
        remove_if_ended(&path)?;
    }
    Ok(())
}

/// The daemon selects this native identity before the TUI is started.
pub struct SessionCommand<'a> {
    pub session_id: &'a str,
    pub program: &'a Path,
    pub resume: bool,
    pub codex_remote: Option<&'a str>,
    pub codex_lease: Option<&'a Path>,
    /// The senator's alias, shown by the TUI as the session's own name.
    pub name: Option<&'a str>,
    /// The model and effort the TUI is started with.
    pub model: &'a HostedModel,
    /// The review mode the TUI is started in, from the person's
    /// configuration ([`crate::review_mode`]); `None`: the runtime's own.
    pub review_mode: Option<crate::review_mode::ReviewMode>,
    /// See [`prompt::QUIET`].
    pub prompt_quiet: Duration,
    /// Started by a test's daemon: the test's process, which the host is
    /// not to outlive ([`crate::testenv::OWNER_ENV`]).
    pub test_owner: Option<u32>,
}

pub(crate) const READY: u8 = 1;
pub(crate) const PUBLISHED: u8 = 1;
const VIEW_TICKET_TTL: Duration = Duration::from_secs(5);

#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct ViewTicket {
    pub peer: crate::kernel_process::BoundProcess,
    pub writable: bool,
    pub nonce: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<diagnostics::AttemptId>,
}

pub(super) struct Admission {
    paths: Paths,
    daemon: DaemonIdentity,
    admitted: Mutex<crate::kernel_process::BoundProcess>,
    tickets: Mutex<Vec<(Instant, ViewTicket)>>,
}

impl Admission {
    #[cfg(unix)]
    fn peer(stream: &UnixStream) -> Option<u32> {
        let credentials = stream.peer_cred().ok()?;
        if credentials.uid() != rustix::process::geteuid().as_raw() {
            return None;
        }
        u32::try_from(credentials.pid()?).ok()
    }

    /// The pipe's client, checked at accept to run as this user.
    #[cfg(windows)]
    fn peer(stream: &UnixStream) -> Option<u32> {
        Some(stream.peer_pid())
    }

    async fn is_daemon(&self, stream: &UnixStream, host: &EventId) -> bool {
        if !self.daemon.admits(&self.paths, stream).await {
            return false;
        }
        if let Some(pid) = Self::peer(stream)
            && let Ok(candidate) = DaemonIdentity::capture(pid)
        {
            let mut admitted = self.admitted.lock().unwrap_or_else(|e| e.into_inner());
            if *admitted != candidate.process
                && write_protocol(&self.paths, host, &candidate.process).is_ok()
            {
                *admitted = candidate.process;
            }
        }
        true
    }

    fn grant(&self, ticket: ViewTicket) -> bool {
        let mut tickets = self
            .tickets
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        tickets.retain(|(expires, _)| *expires > now);
        if tickets.len() >= 64 {
            return false;
        }
        tickets.push((now + VIEW_TICKET_TTL, ticket));
        true
    }

    async fn viewer(&self, stream: &mut UnixStream, writable: bool) -> Option<ViewTicket> {
        let pid = Self::peer(stream)?;
        let eligible = self
            .tickets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .any(|(expires, ticket)| {
                *expires > Instant::now()
                    && ticket.writable == writable
                    && ticket.peer.pid == pid
                    && ticket.peer.live()
            });
        if !eligible {
            return None;
        }
        let mut nonce = [0u8; 32];
        if !tokio::time::timeout(Duration::from_secs(1), stream.read_exact(&mut nonce))
            .await
            .is_ok_and(|read| read.is_ok())
        {
            return None;
        }
        let mut tickets = self
            .tickets
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        tickets.retain(|(expires, _)| *expires > now);
        let nonce = hex::encode(nonce);
        let index = tickets.iter().position(|(_, ticket)| {
            ticket.writable == writable
                && ticket.nonce == nonce
                && ticket.peer.pid == pid
                && ticket.peer.live()
        })?;
        Some(tickets.swap_remove(index).1)
    }
}

const HOST_PROTOCOL: u32 = 1;

#[derive(serde::Deserialize, serde::Serialize)]
struct HostProtocol {
    version: u32,
    started_by: String,
    daemon: crate::kernel_process::BoundProcess,
}

fn write_protocol(
    paths: &Paths,
    host: &EventId,
    daemon: &crate::kernel_process::BoundProcess,
) -> anyhow::Result<()> {
    let dir = directory(paths, host);
    let mut file = tempfile::NamedTempFile::new_in(&dir)?;
    serde_json::to_writer(
        &mut file,
        &HostProtocol {
            version: HOST_PROTOCOL,
            started_by: env!("CARGO_PKG_VERSION").into(),
            daemon: daemon.clone(),
        },
    )?;
    file.persist(dir.join("host-protocol.json"))?;
    Ok(())
}

fn read_protocol(paths: &Paths, id: &EventId) -> Option<HostProtocol> {
    let bytes = std::fs::read(directory(paths, id).join("host-protocol.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(crate) fn protocol_version(paths: &Paths, id: &EventId) -> Option<u32> {
    read_protocol(paths, id).map(|protocol| protocol.version)
}

pub(crate) fn health(paths: &Paths, id: &EventId) -> Option<ipc::HostHealth> {
    if let Some(protocol) = read_protocol(paths, id) {
        let outdated = protocol.version < HOST_PROTOCOL;
        let daemon_unverified =
            protocol.daemon.pid != std::process::id() || !protocol.daemon.live();
        return (outdated || daemon_unverified).then_some(ipc::HostHealth {
            started_by: protocol.started_by,
            outdated,
            daemon_unverified,
        });
    }
    let dir = directory(paths, id);
    (!dir.join("host-protocol.json").exists() && !dir.join("host-process").exists()).then(|| {
        ipc::HostHealth {
            started_by: "an unrecorded host version".into(),
            outdated: true,
            daemon_unverified: false,
        }
    })
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct DaemonIdentity {
    pub process: crate::kernel_process::BoundProcess,
    executable: PathBuf,
    #[serde(default)]
    hardened_linux: bool,
    #[serde(default)]
    signed_mac: bool,
}

impl DaemonIdentity {
    pub(super) fn capture(pid: u32) -> io::Result<Self> {
        use crate::kernel_process;
        let process =
            kernel_process::BoundProcess::capture(kernel_process::inspect(pid)?.identity)?;
        let executable = kernel_process::executable(pid)?;
        #[cfg(target_os = "linux")]
        let hardened_linux = crate::linux_scope::available();
        #[cfg(not(target_os = "linux"))]
        let hardened_linux = false;
        #[cfg(target_os = "macos")]
        let signed_mac = crate::app_confirmation::macos::signed_daemon(pid);
        #[cfg(not(target_os = "macos"))]
        let signed_mac = false;
        Ok(Self {
            process,
            executable,
            hardened_linux,
            signed_mac,
        })
    }

    pub(super) async fn admits(&self, paths: &Paths, peer: &UnixStream) -> bool {
        let Some(pid) = Admission::peer(peer) else {
            return false;
        };
        if self.process.live() {
            return pid == self.process.pid;
        }
        let Ok(candidate) = Self::capture(pid) else {
            return false;
        };
        let Ok(Ok(bridge)) = tokio::time::timeout(
            Duration::from_millis(300),
            UnixStream::connect(paths.socket()),
        )
        .await
        else {
            return false;
        };
        if Admission::peer(&bridge) != Some(pid) || !candidate.process.live() {
            return false;
        }
        #[cfg(target_os = "macos")]
        if self.signed_mac
            || candidate.signed_mac
            || crate::app_confirmation::macos::has_daemon_pin(paths.home())
        {
            return crate::app_confirmation::macos::trusted_helper(paths.home(), pid)
                && candidate.process.live();
        }
        #[cfg(target_os = "linux")]
        if self.hardened_linux || candidate.hardened_linux {
            use crate::linux_scope::Peer;
            let outside = |socket| {
                Peer::capture(socket, pid)
                    .ok()
                    .and_then(|peer| peer.classify())
                    == Some((pid, false))
            };
            if !outside(peer) || !outside(&bridge) {
                return false;
            }
        }
        // Compare the executable paths captured from the kernel. A service
        // upgrade can atomically replace the file at the installed path.
        candidate.executable == self.executable && candidate.process.live()
    }
}

fn viewer_address(socket: &Path) -> anyhow::Result<(Paths, EventId)> {
    let dir = socket.parent().context("missing host directory")?;
    let host = dir
        .file_name()
        .and_then(|name| name.to_str())
        .context("missing host identifier")?
        .parse()?;
    let home = dir
        .parent()
        .and_then(Path::parent)
        .context("missing Senate home")?;
    Ok((Paths::new(home), host))
}

pub(crate) async fn open_viewer(
    socket: &Path,
    writable: bool,
    trace: Option<diagnostics::Trace<'_>>,
) -> anyhow::Result<UnixStream> {
    use diagnostics::Failure;
    let (paths, host) = viewer_address(socket).context(Failure("invalid_host_address"))?;
    if let Some(trace) = trace {
        trace.event("broker_request", serde_json::json!({ "host": host }));
    }
    let result: Result<String, _> = ipc::request(
        &paths.socket(),
        &ipc::Request::OpenViewer {
            host,
            writable,
            attempt_id: trace.map(|trace| trace.id),
        },
        Duration::from_secs(1),
        Duration::from_secs(20),
    )
    .await;
    let stream = match result {
        Ok(nonce) => connect_viewer(socket, &nonce).await,
        Err(error) => {
            let category = match &error {
                ipc::ClientError::Remote(error) if error.code == ipc::codes::NOT_A_PERSON => {
                    "auth_refused"
                }
                ipc::ClientError::Remote(error)
                    if error.code == ipc::codes::VIEWER_HOST_UNREACHABLE =>
                {
                    "host_unreachable"
                }
                ipc::ClientError::Remote(_) => "broker_refused",
                ipc::ClientError::Connect { .. } => "daemon_unreachable",
                ipc::ClientError::Timeout => "broker_timeout",
                _ => "broker_ipc_failed",
            };
            return Err(error).context(Failure(category));
        }
    }
    .context(Failure("host_unreachable"))?;
    if let Some(trace) = trace {
        trace.event("socket_connected", serde_json::Value::Null);
    }
    Ok(stream)
}

/// Connect an integration fixture that owns the host's launching process.
#[doc(hidden)]
pub async fn open_fixture_viewer(socket: &Path, writable: bool) -> anyhow::Result<UnixStream> {
    let (paths, host) = viewer_address(socket)?;
    ensure!(
        cfg!(debug_assertions) && crate::testenv::confined(socket),
        "outside a host fixture"
    );
    let nonce = control::grant_viewer(&paths, &host, std::process::id(), writable, None)
        .await
        .map_err(|error| anyhow::anyhow!("{}", error.message))?;
    connect_viewer(socket, &nonce).await
}

pub(crate) async fn connect_viewer(socket: &Path, nonce: &str) -> anyhow::Result<UnixStream> {
    let mut stream = UnixStream::connect(socket).await?;
    stream.write_all(&hex::decode(nonce)?).await?;
    Ok(stream)
}
pub const HOSTED_CLAUDE_ENV: &str = "SENATE_HOSTED_CLAUDE";
/// The host of a Senate-hosted agy, for its hooks: agy picks its own
/// conversation ID once it starts, and its first SessionStart hook names
/// it to the daemon with this host ID.
pub const HOSTED_AGY_ENV: &str = "SENATE_HOSTED_AGY";
/// A new hosted agy starts with this prompt. It is Senate's own fixed text:
/// what the senator is asked to do comes as a Senate request, delivered by
/// its hooks before the model call.
pub const AGY_SEED: &str = "You are a senator in Senate, started by Senate in a terminal of its own. \
Read your Senate inbox now (the senate MCP server's inbox tool) and act on what it asks; \
answer each request in its thread.";

pub(crate) fn preflight(paths: &Paths, id: &EventId, program: &Path) -> anyhow::Result<PathBuf> {
    let dir = directory(paths, id);
    let socket = socket(paths, id);
    ensure!(
        crate::testenv::confined(&socket),
        "terminal host socket is outside the test directory"
    );
    #[cfg(unix)]
    ensure!(
        socket.as_os_str().len() <= SOCKET_PATH_LIMIT,
        "host socket path is too long: {}; use a shorter {HOME_ENV}",
        socket.display()
    );
    let parent = dir.parent().context("missing host directory parent")?;
    match std::fs::DirBuilder::new().mode(0o700).create(parent) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = std::fs::symlink_metadata(parent)?;
            #[cfg(unix)]
            let private = metadata.permissions().mode() & 0o777 == 0o700;
            // The home's DACL, inherited, keeps it the person's.
            #[cfg(windows)]
            let private = true;
            ensure!(
                metadata.is_dir() && private,
                "{} must be a private directory (0700)",
                parent.display()
            );
        }
        Err(e) => return Err(e.into()),
    }

    #[cfg(unix)]
    let executable = |path: &Path| {
        path.is_file() && rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
    };
    #[cfg(windows)]
    let executable = |path: &Path| {
        std::fs::metadata(path).is_ok_and(|meta| crate::fsmode::runnable(path, &meta))
    };
    let found =
        if program.components().count() == 1 && program.file_name() == Some(program.as_os_str()) {
            std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths)
                .map(|path| path.join(program))
                .find(|path| executable(path))
        } else {
            executable(program).then(|| program.to_owned())
        };
    // Make the path absolute while retaining symlinks, since executable
    // shims can dispatch on the name under which they were invoked.
    std::path::absolute(
        found.with_context(|| format!("coding TUI executable not found: {}", program.display()))?,
    )
    .context("resolve the coding TUI executable")
}

pub(crate) fn start(
    host_binary: &Path,
    paths: &Paths,
    id: &EventId,
    runtime: HostedRuntime,
    cwd: &Path,
    session: &SessionCommand<'_>,
    before_spawn: impl FnOnce(&mut Command) -> anyhow::Result<()>,
) -> anyhow::Result<(Child, File)> {
    let dir = directory(paths, id);
    #[cfg(target_os = "linux")]
    let mut command = crate::linux_scope::command(host_binary, id);
    #[cfg(not(target_os = "linux"))]
    let mut command = Command::new(host_binary);
    #[cfg(windows)]
    {
        // Background `senate session-host` owns a ConPTY, not the caller's console.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .arg("session-host")
        .arg(id.to_string())
        .arg(crate::session::Runtime::from(runtime).as_str())
        .arg(cwd)
        .arg(session.session_id)
        .arg("--program")
        .arg(session.program)
        .env(HOME_ENV, paths.home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    if let Some(owner) = session.test_owner {
        command.env(crate::testenv::OWNER_ENV, owner.to_string());
    }
    if session.resume {
        command.arg("--resume");
    }
    if let Some(remote) = session.codex_remote {
        command.arg("--codex-remote").arg(remote);
    }
    if let Some(lease) = session.codex_lease {
        command.arg("--codex-lease").arg(lease);
    }
    if let Some(name) = session.name {
        command.arg("--name").arg(name);
    }
    if let Some(model) = &session.model.model {
        command.arg(format!("--model={model}"));
    }
    if let Some(effort) = &session.model.effort {
        command.arg(format!("--effort={effort}"));
    }
    if !session.model.acp.is_empty() {
        command.arg(format!(
            "--acp={}",
            serde_json::to_string(&session.model.acp)?
        ));
    }
    if let Some(mode) = session.review_mode {
        command.arg(format!("--review-mode={mode}"));
    }
    command.arg(format!(
        "--prompt-quiet-ms={}",
        session.prompt_quiet.as_millis()
    ));

    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let spawn = || -> anyhow::Result<(Child, File)> {
        File::create(dir.join("unpublished"))?;
        let path = dir.join("errors");
        let log = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let errors = File::open(path)?;
        before_spawn(&mut command)?;
        let child = command
            .stderr(log)
            .spawn()
            .context("start Senate terminal host")?;
        Ok((child, errors))
    };
    match spawn() {
        Ok(child) => Ok(child),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            Err(e)
        }
    }
}

/// Why a hosted session cannot start on this machine.
#[cfg(windows)]
pub(crate) const HOSTED_UNSUPPORTED: &str =
    "hosted sessions are not supported on Windows yet: run the coding agent in your own terminal";

struct RemoveDirectory(PathBuf);

impl Drop for RemoveDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(windows)]
struct StdinPublication(tokio::sync::mpsc::Receiver<io::Result<u8>>);

#[cfg(windows)]
impl StdinPublication {
    fn open() -> Self {
        use std::io::Read as _;
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        std::thread::Builder::new()
            .name("senate-host-pub".into())
            .spawn(move || {
                let mut byte = [0u8; 1];
                let res = std::io::stdin().read_exact(&mut byte).map(|()| byte[0]);
                let _ = tx.blocking_send(res);
            })
            .ok();
        Self(rx)
    }

    async fn read_u8(&mut self) -> io::Result<u8> {
        self.0
            .recv()
            .await
            .unwrap_or_else(|| Err(io::Error::new(io::ErrorKind::UnexpectedEof, "stdin closed")))
    }
}

struct HostedChild {
    #[cfg(unix)]
    inner: Child,
    #[cfg(unix)]
    pid: Pid,
    #[cfg(windows)]
    inner: conpty::Child,
}

impl HostedChild {
    fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        self.inner.try_wait()
    }

    async fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        self.inner.wait().await
    }

    async fn stop_group(&mut self) -> anyhow::Result<()> {
        #[cfg(unix)]
        {
            stop_group(&mut self.inner, self.pid).await
        }
        #[cfg(windows)]
        {
            self.inner
                .terminate_group()
                .await
                .context("stop the coding TUI job")
        }
    }
}

struct PtyReader {
    #[cfg(unix)]
    inner: pty_process::OwnedReadPty,
    #[cfg(windows)]
    inner: conpty::ReadHalf,
}

impl PtyReader {
    async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf).await
    }
}

#[cfg(unix)]
async fn shutdown_signal() -> anyhow::Result<tokio::sync::mpsc::Receiver<()>> {
    let mut sigterm = signal(SignalKind::terminate())?;
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        if sigterm.recv().await.is_some() {
            let _ = tx.send(()).await;
        }
    });
    Ok(rx)
}

#[cfg(windows)]
async fn shutdown_signal() -> anyhow::Result<tokio::sync::mpsc::Receiver<()>> {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = tx.send(()).await;
        }
    });
    Ok(rx)
}

pub async fn run(
    paths: &Paths,
    id: &EventId,
    runtime: HostedRuntime,
    cwd: &Path,
    session: &SessionCommand<'_>,
) -> anyhow::Result<()> {
    let daemon = DaemonIdentity::capture(crate::kernel_process::parent_id())
        .context("bind the terminal host to its launching daemon")?;
    let admission = Arc::new(Admission {
        paths: paths.clone(),
        admitted: Mutex::new(daemon.process.clone()),
        daemon,
        tickets: Mutex::default(),
    });
    #[cfg(unix)]
    if let Err(error) = crate::fd::cap_host_limit() {
        tracing::warn!(%error, "could not lower the terminal host file descriptor limit");
    }
    #[cfg(unix)]
    let mut publication = tokio::net::unix::pipe::Receiver::from_owned_fd(
        rustix::io::fcntl_dupfd_cloexec(std::io::stdin(), 3)?,
    )
    .context("open the daemon publication pipe")?;
    #[cfg(windows)]
    let mut publication = StdinPublication::open();
    let dir = directory(paths, id);
    let mut backend_lease = match session.codex_lease {
        Some(path) => {
            let lease = UnixStream::connect(path)
                .await
                .context("acquire dedicated Codex backend")?;
            Some(lease)
        }
        None => None,
    };
    #[cfg(windows)]
    let codex_grant = if let Some(lease) = &mut backend_lease {
        Some(
            codex_backend::read_lease_endpoint(lease)
                .await
                .context("read dedicated Codex WebSocket credentials")?,
        )
    } else {
        None
    };
    #[cfg(unix)]
    let codex_grant: Option<codex_backend::LeaseEndpoint> = None;
    // Declare cleanup before opening/locking `owner` so Rust drops `file`
    // before removing the host directory (required on Windows).
    let cleanup = RemoveDirectory(dir.clone());
    let file = open_lock(&dir).context("own the host directory")?;
    file.lock().context("lock the host directory")?;
    #[cfg(unix)]
    rustix::process::setsid().context("detach the Senate terminal host")?;
    // As session leader the host leads its own process group, under its pid.
    std::fs::write(dir.join(HOST_PID), std::process::id().to_string())
        .context("record the host's process ID")?;
    let process = crate::kernel_process::inspect(std::process::id())?;
    let process = crate::kernel_process::BoundProcess::capture(process.identity)?;
    serde_json::to_writer(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("host-process"))?,
        &process,
    )?;
    write_protocol(paths, id, &admission.daemon.process)?;
    let mut terminate = shutdown_signal().await?;
    let socket = socket(paths, id);
    let listener = UnixListener::bind(&socket).context("listen for terminal attachments")?;
    #[cfg(unix)]
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    // The control socket has the same path length as the checked tty socket.
    let controls = control::listen(paths, id).context("listen for terminal stop requests")?;
    let viewer = Mutex::new(Viewer {
        path: dir.join("viewer.json"),
        activity: ViewerActivity::default(),
        dirty: false,
        draft: input::Draft::default(),
    });
    Viewer::lock(&viewer).record();
    let (rows, cols) = (24, 80);
    let scheme = emulation::system_scheme().await;
    let codex_override = codex_grant
        .as_ref()
        .map(|grant| (grant.ws_url.as_str(), grant.token.as_str()));

    let launch = LaunchContext {
        runtime,
        cwd,
        session,
        id,
        dir: &dir,
        codex_override,
        scheme,
    };

    #[cfg(unix)]
    let (mut child, mut pty_read, pty_write, pid_raw) = {
        let (pty, pts) = pty_process::open()?;
        pty.resize(Size::new(rows, cols))?;
        let child = runtime_command(&launch)?
            .spawn(pts)
            .context("start coding TUI on its PTY")?;
        let pid_raw = child.id().context("the coding TUI has no process ID")?;
        let pid = i32::try_from(pid_raw)
            .ok()
            .and_then(Pid::from_raw)
            .context("the coding TUI has an invalid process ID")?;
        let (pty_read, pty_write) = pty.into_split();
        (
            HostedChild { inner: child, pid },
            PtyReader { inner: pty_read },
            PtyWriter::from(pty_write),
            pid_raw,
        )
    };
    #[cfg(windows)]
    let (mut child, mut pty_read, pty_write, pid_raw) = {
        let program = match runtime {
            HostedRuntime::Codex => {
                crate::delivery::codex::native_program(session.program.to_path_buf())
            }
            _ => session.program.to_path_buf(),
        };
        let cmd = configure_runtime_command(conpty::Command::new(&program), &launch)?;
        let job_name = crate::win_scope::host_job_name(paths.home(), &id.to_string());
        let (pty_read, pty_write, child) = conpty::spawn(&cmd, rows, cols, Some(&job_name))
            .context("start coding TUI on its ConPTY")?;
        let pid_raw = child.id().context("the coding TUI has no process ID")?;
        (
            HostedChild { inner: child },
            PtyReader { inner: pty_read },
            PtyWriter::from(pty_write),
            pid_raw,
        )
    };

    if let Some(lease) = &mut backend_lease {
        lease
            .write_u32(pid_raw)
            .await
            .context("register the dedicated Codex TUI")?;
    }
    if let Ok(owner) = crate::kernel_process::inspect(pid_raw)
        .and_then(|process| crate::kernel_process::BoundProcess::capture(process.identity))
    {
        std::fs::write(dir.join("actor"), serde_json::to_vec(&owner)?)
            .context("record the terminal actor's process identity")?;
    }
    std::fs::write(dir.join(CHILD_PID), pid_raw.to_string())
        .context("record the coding TUI's process ID")?;
    writeln!(&file, "{pid_raw}")?;
    let tty = Arc::new(Tty::new(pty_write, scheme, rows, cols));
    // Watchers come and go beside the one viewer; see `watch`.
    let watch_socket = dir.join(watch::SOCKET);
    let watchers = UnixListener::bind(&watch_socket).context("listen for terminal watchers")?;
    #[cfg(unix)]
    std::fs::set_permissions(&watch_socket, std::fs::Permissions::from_mode(0o600))?;
    // A slow or disconnected viewer must never stop the PTY being drained.
    let (output, _) = broadcast::channel(64);
    let mut startup_output = output.subscribe();
    let feed = output.clone();
    let pump = tokio::spawn({
        let tty = tty.clone();
        async move {
            let mut buf = [0; IO_CHUNK];
            loop {
                let deadline = tty.screen.output_deadline();
                let result = tokio::select! {
                    biased;
                    () = tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)), if deadline.is_some() => {
                        tty.screen.flush_output();
                        continue;
                    }
                    result = pty_read.read(&mut buf) => result,
                };
                let Ok(n @ 1..) = result else {
                    break;
                };
                // A TUI asks its terminal for its colours as it starts,
                // before anyone can have attached to answer.
                let display = tty.process_output(&buf[..n], true).await;
                if !display.is_empty() {
                    let _ = feed.send(display);
                }
            }
            tty.screen.flush_output();
        }
    });

    // Catch early argument/bootstrap exits without storing terminal data on disk.
    tokio::select! {
        biased;
        status = child.wait() => {
            let mut detail = tokio::time::timeout(Duration::from_millis(50), startup_output.recv())
                .await.ok().and_then(Result::ok).unwrap_or_default();
            detail.truncate(4096);
            while let Ok(bytes) = startup_output.try_recv() {
                let open = 4096_usize.saturating_sub(detail.len());
                detail.extend_from_slice(&bytes[..bytes.len().min(open)]);
            }
            let detail: String = String::from_utf8_lossy(&detail).chars()
                .filter(|ch| !ch.is_control() || *ch == '\n').collect();
            bail!("the coding TUI exited during startup ({}): {}", status?, detail.trim());
        }
        _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        _ = terminate.recv() => return child.stop_group().await,
        _ = vanished(&dir) => return child.stop_group().await,
    }
    drop(startup_output);
    if let Some(status) = child.try_wait().context("check coding TUI startup")? {
        bail!("the coding TUI exited during startup ({status})");
    }

    let ready = {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&[READY]).and_then(|()| stdout.flush())
    };
    if let Err(error) = ready {
        child.stop_group().await?;
        return Err(error).context("report host readiness");
    }
    let published = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(20), publication.read_u8()) =>
            matches!(result, Ok(Ok(PUBLISHED))),
        status = child.wait() => bail!("the coding TUI exited before publication ({})", status?),
        _ = terminate.recv() => false,
        _ = vanished(&dir) => false,
    };
    if !published {
        child.stop_group().await?;
        bail!("the daemon did not acknowledge publication");
    }
    // This is a host-local record for a restarted daemon. Failure to remove
    // it is diagnostic; the daemon's publication byte is the authority.
    if let Err(error) = std::fs::remove_file(dir.join("unpublished")) {
        tracing::warn!(%error, "clearing the host's startup marker");
    }

    #[cfg(target_os = "macos")]
    let appearance = tokio::spawn({
        let tty = tty.clone();
        async move { tty.follow_appearance().await }
    });
    let mut stop = None;
    let result = tokio::select! {
        biased;
        status = child.wait() => status.context("wait for the coding TUI").and_then(|status| {
            ensure!(status.success(), "the coding TUI exited with {status}");
            Ok(())
        }),
        _ = terminate.recv() => child.stop_group().await,
        _ = async {
            match &mut backend_lease {
                Some(lease) => { let _ = lease.read_u8().await; }
                None => std::future::pending().await,
            }
        } => {
            tracing::warn!(%id, "the dedicated Codex backend exited; stopping its terminal");
            child.stop_group().await
        }
        _ = vanished(&dir) => {
            tracing::warn!(dir = %dir.display(), "the host's directory is gone; stopping its TUI");
            child.stop_group().await
        }
        served = serve(&listener, &tty, &viewer, &admission) => served,
        served = watch::serve(&watchers, &tty.screen, &admission) => served,
        prompted = prompt::watch(&dir, &tty.screen, session.prompt_quiet) => prompted,
        marked = activity::watch(&dir, &tty.screen) => marked,
        fitted = tty.fit() => fitted,
        peer = control::next_stop(&controls, &viewer, &tty, paths, id, &admission) => {
            stop = Some(peer);
            child.stop_group().await
        }
    };
    pump.abort();
    #[cfg(target_os = "macos")]
    appearance.abort();
    // The runtime's normal SessionEnd hook usually gets there first. A
    // crash or stop without that hook must also retire this session.
    let end = Request::HostedSessionEnd {
        session_id: session.session_id.to_owned(),
        host_id: id.clone(),
    };
    let mut recorded = false;
    for _ in 0..if stop.is_some() { 2 } else { 1 } {
        match ipc::request::<serde_json::Value>(
            &paths.socket(),
            &end,
            Duration::from_millis(300),
            Duration::from_secs(2),
        )
        .await
        {
            Ok(_) => {
                recorded = true;
                break;
            }
            Err(error) => {
                tracing::debug!(%error, %id, "notifying the daemon that a terminal host ended")
            }
        }
    }
    if let Some(peer) = stop {
        // Returning from stop means the owner lock and capacity are free.
        // Drop the file lock before removing the directory (required on Windows).
        drop(file);
        drop(cleanup);
        control::acknowledge(peer, result.is_ok(), recorded).await;
    }
    result
}

/// Every reasoning level a runtime may name, lowest first.
pub const EFFORT_LEVELS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Codex's standard speed: the tier every model runs.
pub const STANDARD_SPEED: &str = "default";

/// The offered effort nearest `requested`: the lowest offered at or above
/// it, else the highest offered (Orca's rule: never quietly think less
/// than asked when more is on offer). `None` when nothing offered is a
/// level, or `requested` is none.
pub fn nearest_effort<'a>(requested: &str, offered: &[&'a str]) -> Option<&'a str> {
    let rank = |level: &str| EFFORT_LEVELS.iter().position(|l| *l == level);
    let wanted = rank(requested)?;
    let mut ranked: Vec<(usize, &str)> = offered
        .iter()
        .filter_map(|level| Some((rank(level)?, *level)))
        .collect();
    ranked.sort();
    ranked
        .iter()
        .find(|(r, _)| *r >= wanted)
        .or(ranked.last())
        .map(|(_, level)| *level)
}

/// `effort`, if `offered` has it; else the nearest offered, or none when
/// nothing is offered, with a warning for the change.
fn fit_effort(
    who: &str,
    effort: &str,
    offered: &[&str],
    warnings: &mut Vec<String>,
) -> Option<String> {
    if offered.contains(&effort) {
        return Some(effort.to_owned());
    }
    match nearest_effort(effort, offered) {
        Some(applied) => {
            warnings.push(format!(
                "{who} has no effort {effort:?}; using {applied:?} (offers: {})",
                offered.join(", ")
            ));
            Some(applied.to_owned())
        }
        None => {
            warnings.push(format!(
                "{who} takes no effort; dropped {effort:?}, it runs at its own default"
            ));
            None
        }
    }
}

impl HostedRuntime {
    /// Reasoning efforts offered by the hosted CLI. Codex uses the
    /// intersection of its installed app-server's model/list catalog.
    pub fn efforts(self) -> &'static [&'static str] {
        match self {
            // agy: `agy --help` (1.5.14).
            Self::Claude | Self::Agy => &["low", "medium", "high", "xhigh", "max"],
            // An ACP agent offers its own settings as session config options.
            Self::Acp => &[],
            // Shared by every model in the installed Codex CLI catalog.
            // Wire effort values and per-model choices are broader.
            Self::Codex => &["low", "medium", "high", "xhigh"],
        }
    }
}

impl HostedModel {
    /// A choice as given: a blank value is no choice, leaving the
    /// runtime's default.
    pub fn new(model: Option<String>, effort: Option<String>, speed: Option<String>) -> Self {
        let given = |value: Option<String>| {
            value
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        Self {
            model: given(model),
            effort: given(effort),
            speed: given(speed),
            verification_warning: None,
            acp: Default::default(),
        }
    }

    /// With `acp` as how to start an ACP agent.
    #[must_use]
    pub fn with_acp(mut self, acp: crate::ipc::AcpLaunch) -> Self {
        self.acp = acp;
        self
    }

    /// Refuse an effort `runtime` does not document, naming the ones it
    /// does, and a speed for any runtime but Codex. A model name, and
    /// which speeds Codex offers, are the runtime's to judge.
    pub fn check(&self, runtime: HostedRuntime) -> Result<(), String> {
        let name = crate::session::Runtime::from(runtime).as_str();
        if runtime != HostedRuntime::Acp && !self.acp.is_empty() {
            return Err(format!(
                "{name} takes no ACP command, agent or permission mode; only acp does"
            ));
        }
        if runtime == HostedRuntime::Acp && !self.acp.command.is_empty() && self.acp.agent.is_some()
        {
            return Err("give an ACP command or an agent name, not both".into());
        }
        match (&self.effort, &self.speed) {
            (Some(effort), _) if runtime.efforts().is_empty() => Err(format!(
                "{name} does not take an effort ({effort:?}); the agent sets its own"
            )),
            (Some(effort), _) if !runtime.efforts().contains(&effort.as_str()) => Err(format!(
                "{name} does not take the effort {effort:?}; use one of: {}",
                runtime.efforts().join(", ")
            )),
            (_, Some(speed)) if runtime != HostedRuntime::Codex => Err(format!(
                "{name} does not take a speed ({speed:?}); only codex does"
            )),
            _ => Ok(()),
        }
    }

    /// What a launch refuses outright: what [`Self::check`] refuses of an
    /// ACP command, and an effort that is no reasoning level at all (a
    /// typo, not a level some runtime lacks). A level the runtime does not
    /// offer, or a speed it does not take, is fitted ([`Self::fit`]).
    pub fn check_launch(&self, runtime: HostedRuntime) -> Result<(), String> {
        Self {
            effort: None,
            speed: None,
            ..self.clone()
        }
        .check(runtime)?;
        match &self.effort {
            Some(effort) if !EFFORT_LEVELS.contains(&effort.as_str()) => {
                let offered = match runtime.efforts() {
                    [] => EFFORT_LEVELS,
                    offered => offered,
                };
                Err(format!(
                    "unknown effort {effort:?}; {} takes: {}",
                    crate::session::Runtime::from(runtime).as_str(),
                    offered.join(", ")
                ))
            }
            _ => Ok(()),
        }
    }

    /// Fit the choice to what `runtime` takes, instead of refusing it: an
    /// effort it does not offer becomes the nearest one it does
    /// ([`nearest_effort`]), an effort for a runtime that takes none and a
    /// speed for any runtime but Codex are dropped. One warning per change,
    /// naming what was asked and what runs.
    pub fn fit(&mut self, runtime: HostedRuntime) -> Vec<String> {
        let name = crate::session::Runtime::from(runtime).as_str();
        let mut warnings = Vec::new();
        if let Some(effort) = self.effort.take() {
            self.effort = fit_effort(name, &effort, runtime.efforts(), &mut warnings);
        }
        if runtime != HostedRuntime::Codex
            && let Some(speed) = self.speed.take()
        {
            warnings.push(format!(
                "{name} takes no speed; dropped {speed:?} (only codex has speeds)"
            ));
        }
        warnings
    }

    /// Fit a Codex choice to what its model lists in Codex's `model/list`
    /// catalog; a list the catalog leaves out is taken as unknown, and the
    /// choice passes for Codex to judge. A speed the model does not list
    /// runs at standard speed (`default`), as Codex's own clients fall back.
    pub fn fit_codex(
        &mut self,
        model: &str,
        efforts: Option<&[String]>,
        tiers: Option<&[String]>,
    ) -> Vec<String> {
        let mut warnings = Vec::new();
        if let (Some(effort), Some(offered)) = (&self.effort, efforts) {
            let offered: Vec<&str> = offered.iter().map(String::as_str).collect();
            self.effort = fit_effort(&format!("codex {model}"), effort, &offered, &mut warnings);
        }
        if let (Some(speed), Some(tiers)) = (&self.speed, tiers)
            && speed != STANDARD_SPEED
        {
            let wire = crate::delivery::codex::AppServer::service_tier(self).unwrap_or(speed);
            if !tiers.iter().any(|tier| tier == wire || tier == speed) {
                let offered = std::iter::once(STANDARD_SPEED)
                    .chain(tiers.iter().map(|tier| match tier.as_str() {
                        "priority" => "fast",
                        other => other,
                    }))
                    .collect::<Vec<_>>()
                    .join(", ");
                warnings.push(format!(
                    "codex {model} has no speed {speed:?}; running at standard speed \
                     ({STANDARD_SPEED:?}; offers: {offered})"
                ));
                self.speed = Some(STANDARD_SPEED.into());
            }
        }
        warnings
    }

    /// `self`, with what `other` sets in its place.
    #[must_use]
    pub fn overridden_by(&self, other: &Self) -> Self {
        Self {
            model: other.model.clone().or_else(|| self.model.clone()),
            effort: other.effort.clone().or_else(|| self.effort.clone()),
            speed: other.speed.clone().or_else(|| self.speed.clone()),
            verification_warning: None,
            acp: if other.acp.is_empty() {
                self.acp.clone()
            } else {
                other.acp.clone()
            },
        }
    }

    pub fn is_default(&self) -> bool {
        self.model.is_none() && self.effort.is_none() && self.speed.is_none()
    }

    /// How a listing shows it: `default` for the runtime's own model, the
    /// effort after a slash and the speed in parentheses (`opus/high`,
    /// `default/high`, `gpt-6.2-sol/high (ultrafast)`).
    pub fn label(&self) -> String {
        let mut label = self.model.as_deref().unwrap_or("default").to_owned();
        if let Some(effort) = &self.effort {
            label = format!("{label}/{effort}");
        }
        if let Some(speed) = &self.speed {
            label = format!("{label} ({speed})");
        }
        label
    }

    /// Claude and agy take their settings on the command line. Hosted
    /// Codex takes them on the app-server thread, never on its remote TUI.
    fn runtime_args(&self, runtime: HostedRuntime) -> Vec<String> {
        if matches!(runtime, HostedRuntime::Codex | HostedRuntime::Acp) {
            return Vec::new();
        }
        self.model
            .iter()
            .map(|model| format!("--model={model}"))
            .chain(
                self.effort
                    .iter()
                    .map(|effort| format!("--effort={effort}")),
            )
            .collect()
    }
}

trait HostCommand: Sized {
    fn arg<S: AsRef<std::ffi::OsStr>>(self, arg: S) -> Self;
    fn args<I, S>(self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>;
    fn current_dir<P: AsRef<Path>>(self, dir: P) -> Self;
    fn env<K: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(self, key: K, val: V) -> Self;
    fn env_remove<K: AsRef<std::ffi::OsStr>>(self, key: K) -> Self;
}

#[cfg(unix)]
impl HostCommand for pty_process::Command {
    fn arg<S: AsRef<std::ffi::OsStr>>(self, arg: S) -> Self {
        Self::arg(self, arg)
    }

    fn args<I, S>(self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        Self::args(self, args)
    }

    fn current_dir<P: AsRef<Path>>(self, dir: P) -> Self {
        Self::current_dir(self, dir)
    }

    fn env<K: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(self, key: K, val: V) -> Self {
        Self::env(self, key, val)
    }

    fn env_remove<K: AsRef<std::ffi::OsStr>>(self, key: K) -> Self {
        Self::env_remove(self, key)
    }
}

#[cfg(windows)]
impl HostCommand for conpty::Command {
    fn arg<S: AsRef<std::ffi::OsStr>>(self, arg: S) -> Self {
        Self::arg(self, arg)
    }

    fn args<I, S>(self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        Self::args(self, args)
    }

    fn current_dir<P: AsRef<Path>>(self, dir: P) -> Self {
        Self::current_dir(self, dir)
    }

    fn env<K: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(self, key: K, val: V) -> Self {
        Self::env(self, key, val)
    }

    fn env_remove<K: AsRef<std::ffi::OsStr>>(self, key: K) -> Self {
        Self::env_remove(self, key)
    }
}

const CODEX_WS_TOKEN_ENV: &str = "SENATE_CODEX_WS_TOKEN";

struct LaunchContext<'a> {
    runtime: HostedRuntime,
    cwd: &'a Path,
    session: &'a SessionCommand<'a>,
    id: &'a EventId,
    dir: &'a Path,
    codex_override: Option<(&'a str, &'a str)>,
    scheme: Scheme,
}

/// The session's review mode in `runtime`'s own flags
/// ([`crate::review_mode`]). Codex has none here: its remote terminal
/// follows its app-server thread, where the daemon sets the mode.
fn review_args(session: &SessionCommand<'_>, runtime: HostedRuntime) -> Vec<String> {
    session
        .review_mode
        .map(|mode| mode.runtime_args(runtime))
        .unwrap_or_default()
}

fn configure_runtime_command<C: HostCommand>(cmd: C, ctx: &LaunchContext<'_>) -> anyhow::Result<C> {
    let LaunchContext {
        runtime,
        cwd,
        session,
        id,
        dir,
        codex_override,
        scheme,
    } = *ctx;
    let command = match runtime {
        HostedRuntime::Codex => {
            let (remote, token) = match codex_override {
                Some((ws_url, token)) => (ws_url, Some(token)),
                None => (
                    session
                        .codex_remote
                        .context("missing Codex app-server address")?,
                    None,
                ),
            };
            let canonical_cwd = codex_backend::canonical_plain_path(cwd);
            let cmd = cmd.args(["resume", "--remote", remote]);
            let cmd = match token {
                Some(token) => cmd
                    .args(["--remote-auth-token-env", CODEX_WS_TOKEN_ENV])
                    .env(CODEX_WS_TOKEN_ENV, token),
                None => cmd,
            };
            cmd.args(["-c", "check_for_update_on_startup=false"])
                .arg("-c")
                .arg(codex_backend::projects_trust_override(cwd))
                .arg("--cd")
                .arg(&canonical_cwd)
                .args(session.model.runtime_args(runtime))
                .arg("--")
                .arg(session.session_id)
        }
        HostedRuntime::Claude => {
            // Seed Claude Code's per-project workspace trust in ~/.claude.json
            // so hosted sessions in trusted repos/worktrees do not stall on the
            // interactive "Quick safety check" dialog. Best-effort; never blocks
            // launch if the file is unavailable or outside test confinement.
            if let Err(err) = ensure_claude_workspace_trusted(cwd) {
                tracing::debug!(error = %err, cwd = %cwd.display(), "skipped Claude workspace trust pre-seeding");
            }
            // Claude merges this overlay with its other settings. Only a
            // Senate-hosted Claude session runs these observer hooks.
            let settings = dir.join("approval-hooks.json");
            let exe = std::env::current_exe()?;
            let hook_cmd = crate::install::hook_command(&exe.to_string_lossy(), "hosted-approval");
            #[cfg(unix)]
            let hook_cmd = format!("{hook_cmd} >/dev/null 2>&1 || :");
            let hook = |matcher: &str| {
                serde_json::json!([{
                    "matcher": matcher, "hooks": [{
                        "type": "command", "timeout": 4,
                        "command": hook_cmd
                    }]
                }])
            };
            let overlay = serde_json::json!({"hooks": {
                "PermissionRequest": hook("*"),
                "Notification": hook("permission_prompt"),
                "PostToolUse": hook("*"),
                "PostToolUseFailure": hook("*"),
            }});
            std::fs::write(&settings, serde_json::to_vec(&overlay)?)?;
            let flag = if session.resume {
                "--resume"
            } else {
                "--session-id"
            };
            let command = cmd
                .arg(format!("{flag}={}", session.session_id))
                .arg("--settings")
                .arg(settings)
                .args(session.model.runtime_args(runtime))
                .args(review_args(session, runtime));
            // Claude Code shows this in its prompt and the window title, so
            // an attached terminal says which senator it is.
            match session.name {
                Some(name) => command.arg(format!("--name={name}")),
                None => command,
            }
        }
        // agy has no flag that names a new conversation: a new one starts
        // from Senate's seed prompt and names itself to the daemon through
        // its first hook; a restored one resumes by its ID.
        HostedRuntime::Agy => {
            let command = match crate::session::Runtime::Agy.native_id(session.session_id) {
                Some(conversation) if session.resume => {
                    cmd.arg(format!("--conversation={conversation}"))
                }
                _ => cmd.arg(format!("--prompt-interactive={AGY_SEED}")),
            };
            let settings = dir.join("agy-settings.json");
            std::fs::write(&settings, serde_json::to_vec(&agy_settings(cwd))?)?;
            command
                .arg("--settings")
                .arg(settings)
                .args(session.model.runtime_args(runtime))
                .args(review_args(session, runtime))
        }
        // The program is Senate itself: `senate session acp` owns the ACP
        // connection and draws the terminal UI on this PTY.
        HostedRuntime::Acp => {
            let acp = &session.model.acp;
            let mut command = cmd
                .args(["session", "acp", "--session"])
                .arg(session.session_id);
            if session.resume {
                command = command.arg("--resume");
            }
            if let Some(agent) = &acp.agent {
                command = command.arg("--agent").arg(agent);
            }
            if let Some(mode) = acp.permission_mode {
                command = command.arg("--permission-mode").arg(mode.as_str());
            }
            if acp.trust_senate_tools {
                command = command.arg("--trust-senate-tools");
            }
            if acp.command.is_empty() {
                command
            } else {
                command.arg("--").args(&acp.command)
            }
        }
    };
    let command = match runtime {
        HostedRuntime::Claude => command
            .env(HOSTED_CLAUDE_ENV, id.to_string())
            .env_remove(HOSTED_AGY_ENV),
        HostedRuntime::Agy => command
            .env(HOSTED_AGY_ENV, id.to_string())
            .env_remove(HOSTED_CLAUDE_ENV),
        HostedRuntime::Codex | HostedRuntime::Acp => command
            .env_remove(HOSTED_CLAUDE_ENV)
            .env_remove(HOSTED_AGY_ENV),
    };
    let command = command
        .current_dir(cwd)
        .env("TERM", "xterm-256color")
        // The daemon's own environment has no terminal in it (launchd gives
        // it none), and no viewer exists yet to ask. The PTY relays bytes
        // unchanged, so advertise 24-bit colour: without it the TUIs fall
        // back to the 256-colour palette and their themes look wrong.
        .env("COLORTERM", "truecolor")
        // Advertise dark/light background via COLORFGBG too: syntax highlighters
        // inside hosted TUIs (such as agy) often read it once at startup and
        // fall back to a light palette on a dark terminal when it is absent.
        .env("COLORFGBG", scheme.colorfgbg())
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CLAUDE_CODE_MESSAGING_SOCKET")
        .env_remove("CLAUDE_CODE_MESSAGING_TOKEN")
        .env_remove("CLAUDE_PID")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove(crate::agent::AGENT_ENV)
        .env_remove(crate::companion::ENV_COMPANION)
        .env_remove(crate::companion::ENV_SESSION);
    Ok(ensure_utf8_locale(command))
}

/// Under macOS `launchd` (and minimal service managers), `LANG` / `LC_CTYPE`
/// are unset, leaving hosted TUIs in the `C` locale where macOS `pbcopy`
/// decodes UTF-8 as MacRoman. Default to UTF-8 when no locale var is set.
#[allow(unused_mut)]
fn ensure_utf8_locale<C: HostCommand>(mut command: C) -> C {
    #[cfg(unix)]
    {
        let has_locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
        if !has_locale {
            command = command.env("LANG", "en_US.UTF-8").env("LC_CTYPE", "UTF-8");
        }
    }
    command
}

#[cfg(unix)]
fn runtime_command(ctx: &LaunchContext<'_>) -> anyhow::Result<pty_process::Command> {
    let command = configure_runtime_command(pty_process::Command::new(ctx.session.program), ctx)?;
    Ok(command.kill_on_drop(true))
}

/// A hosted agy's settings for its session only, never saved by agy: the
/// directory it was spawned in is a trusted workspace, so agy does not stop
/// at its trust question with nobody at the terminal. agy takes each key
/// of these in place of its global one, so inside this session only this
/// directory is trusted. agy matches the real path (`/private/tmp/…`, not
/// `/tmp/…`).
fn agy_settings(cwd: &Path) -> serde_json::Value {
    let dir = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_owned());
    serde_json::json!({ "trustedWorkspaces": [dir] })
}

/// Resolve Claude Code's user config file (`$CLAUDE_CONFIG_DIR/.claude.json`
/// or `~/.claude.json`).
fn claude_user_config_path() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("CLAUDE_CONFIG_DIR")
        && !dir.trim().is_empty()
    {
        return Some(PathBuf::from(dir).join(".claude.json"));
    }
    dirs::home_dir().map(|h| h.join(".claude.json"))
}

/// Mark `cwd` (and its canonical real path, if different) as trusted in
/// Claude Code's `.claude.json` (`projects.<path>.hasTrustDialogAccepted = true`),
/// preserving all other keys and writing atomically under an advisory lock.
fn ensure_claude_workspace_trusted(cwd: &Path) -> anyhow::Result<()> {
    let Some(path) = claude_user_config_path() else {
        return Ok(());
    };
    if !crate::testenv::confined(&path) {
        return Ok(());
    }
    ensure_claude_workspace_trusted_at(&path, cwd)
}

fn ensure_claude_workspace_trusted_at(path: &Path, cwd: &Path) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock_path = path.with_extension("json.senate.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    lock_file.lock()?;
    let result = (|| -> anyhow::Result<()> {
        let mut root: serde_json::Value = match std::fs::read_to_string(path) {
            Ok(text) if !text.trim().is_empty() => serde_json::from_str(&text)?,
            Ok(_) => serde_json::json!({}),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
            Err(e) => return Err(e.into()),
        };
        let Some(root_obj) = root.as_object_mut() else {
            return Ok(());
        };
        let projects = root_obj
            .entry("projects")
            .or_insert_with(|| serde_json::json!({}));
        let Some(projects_obj) = projects.as_object_mut() else {
            return Ok(());
        };
        let canonical = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_owned());
        let mut keys = vec![canonical.to_string_lossy().into_owned()];
        let raw = cwd.to_string_lossy().into_owned();
        if !keys.contains(&raw) {
            keys.push(raw);
        }
        let mut changed = false;
        for key in keys {
            let entry = projects_obj
                .entry(key)
                .or_insert_with(|| serde_json::json!({}));
            if let Some(obj) = entry.as_object_mut()
                && obj.get("hasTrustDialogAccepted").and_then(|v| v.as_bool()) != Some(true)
            {
                obj.insert(
                    "hasTrustDialogAccepted".to_owned(),
                    serde_json::Value::Bool(true),
                );
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
        let bytes = serde_json::to_vec_pretty(&root)?;
        let tmp = path.with_extension(format!("json.senate.tmp.{}", std::process::id()));
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    let _ = lock_file.unlock();
    result
}

/// How often a host checks that its directory is still there.
const DIRECTORY_POLL: Duration = Duration::from_secs(1);

/// Resolves once the host's directory is gone: its home was deleted (a
/// test's temporary home, a removed `SENATE_HOME`), or someone removed the
/// directory. Without it nobody can attach to the host, stop it or see it
/// running, so the host stops its TUI and exits.
///
/// The host does not watch its daemon: a hosted session is meant to
/// outlive a daemon restart, which finds it again by its directory and
/// lock (`senate session resume`).
async fn vanished(dir: &Path) {
    // Started for a test: the test's process ending is the same to this
    // host as its home being deleted, which an aborted test never does.
    let test_owner = crate::testenv::owner();
    loop {
        tokio::time::sleep(DIRECTORY_POLL).await;
        if let Err(error) = std::fs::symlink_metadata(dir)
            && error.kind() == io::ErrorKind::NotFound
        {
            return;
        }
        if test_owner.is_some_and(|pid| !crate::session::pid_alive(pid)) {
            return;
        }
    }
}

#[cfg(unix)]
async fn stop_group(child: &mut Child, pid: Pid) -> anyhow::Result<()> {
    fn send(pid: Pid, signal: Signal) -> rustix::io::Result<()> {
        match kill_process_group(pid, signal) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(error) => Err(error),
        }
    }
    // pty-process creates the TUI's own session and process group.
    // Keep the leader unreaped until both signals have gone to that group.
    let signals = async {
        send(pid, Signal::TERM)?;
        tokio::time::sleep(Duration::from_millis(350)).await;
        send(pid, Signal::KILL)
    }
    .await;
    if let Err(error) = signals {
        // macOS can return EPERM for a group containing only the unreaped
        // leader. Reap it and confirm the group is gone before accepting it.
        if error != rustix::io::Errno::PERM
            || child.try_wait()?.is_none()
            || test_kill_process_group(pid) != Err(rustix::io::Errno::SRCH)
        {
            return Err(error).context("signal the coding TUI group");
        }
    }
    child.wait().await.context("stop the coding TUI group")?;
    Ok(())
}

pub(crate) fn actor_owner(
    paths: &Paths,
    id: &EventId,
) -> Option<crate::kernel_process::BoundProcess> {
    serde_json::from_slice(&std::fs::read(directory(paths, id).join("actor")).ok()?).ok()
}

pub(crate) fn mark_shared_codex_thread(paths: &Paths, id: &EventId) -> io::Result<()> {
    File::create(directory(paths, id).join("shared-codex")).map(drop)
}

pub(crate) fn host_owner(
    paths: &Paths,
    id: &EventId,
) -> Option<crate::kernel_process::BoundProcess> {
    serde_json::from_slice(&std::fs::read(directory(paths, id).join("host-process")).ok()?).ok()
}

pub(crate) fn clear_shared_codex_thread(paths: &Paths, id: &EventId) -> io::Result<()> {
    match std::fs::remove_file(directory(paths, id).join("shared-codex")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(crate) fn shares_codex_thread(paths: &Paths, id: &EventId) -> bool {
    directory(paths, id).join("shared-codex").exists()
}

pub(crate) fn awaiting_publication(paths: &Paths, id: &EventId) -> bool {
    directory(paths, id).join("unpublished").exists()
}

pub(crate) fn unverified_switch(paths: &Paths, id: &EventId) -> Option<String> {
    std::fs::read_to_string(directory(paths, id).join("unverified-switch")).ok()
}

pub(crate) fn unbound_context(paths: &Paths, id: &EventId) -> Option<String> {
    std::fs::read_to_string(directory(paths, id).join("unbound-context")).ok()
}

/// What `senate session list` says of one host.
pub(crate) struct HostFacts {
    pub(crate) output_at: Option<i64>,
    pub(crate) input_at: Option<i64>,
    pub(crate) viewed_at: Option<i64>,
    pub(crate) running: bool,
    /// When it started: its owner lock's last write, the TUI's pid.
    pub(crate) started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub(crate) attached: bool,
    /// Seconds since a person last typed into it.
    pub(crate) typed_secs_ago: Option<u64>,
    /// The attached viewer's terminal device, when it said.
    pub(crate) viewer_tty: Option<String>,
    /// How long its TUI has written nothing to its terminal
    /// ([`activity`]); `None` when its host does not say.
    pub(crate) quiet_for: Option<Duration>,
    /// What its program last said of its state, and since when (Unix
    /// milliseconds).
    pub(crate) program: Option<(evidence::Program, i64)>,
}

pub(crate) fn facts(paths: &Paths, id: &EventId) -> io::Result<HostFacts> {
    let running = running(paths, id)?;
    if !running {
        return Ok(HostFacts {
            output_at: None,
            input_at: None,
            viewed_at: None,
            running,
            started_at: None,
            attached: false,
            typed_secs_ago: None,
            viewer_tty: None,
            quiet_for: None,
            program: None,
        });
    }
    let started_at = std::fs::metadata(directory(paths, id).join("owner"))
        .and_then(|meta| meta.modified())
        .ok()
        .map(chrono::DateTime::<chrono::Utc>::from);
    let viewer = viewer_activity(paths, id).unwrap_or_default();
    let typed_secs_ago = (viewer.input_at > 0)
        .then(|| observed_at().saturating_sub(viewer.input_at) / 1_000_000_000);
    let marker = activity::marker(paths, id);
    let output = marker.map(|m| m.at).filter(|&at| at != 0);
    Ok(HostFacts {
        output_at: marker
            .filter(|m| !m.startup)
            .and_then(|m| activity::wall_time(m.at)),
        input_at: activity::wall_time(viewer.input_at),
        viewed_at: if viewer.attached {
            Some(chrono::Utc::now().timestamp_millis())
        } else {
            activity::wall_time(viewer.detached_at.max(marker.map_or(0, |m| m.viewed)))
        },
        running,
        started_at,
        attached: viewer.attached,
        typed_secs_ago,
        viewer_tty: viewer.attached.then_some(viewer.tty).flatten(),
        quiet_for: output.map(|at| Duration::from_nanos(observed_at().saturating_sub(at))),
        program: marker
            .and_then(|m| m.program)
            .and_then(|report| Some((report.state, activity::wall_time(report.at)?))),
    })
}

#[derive(Default)]
pub(crate) struct HostStatus {
    pub(crate) hosted: BTreeMap<String, Option<String>>,
    pub(crate) unbound: BTreeMap<String, String>,
    pub(crate) viewer_unavailable: BTreeSet<String>,
    pub(crate) codex_unavailable: BTreeSet<String>,
    pub(crate) health: BTreeMap<String, ipc::HostHealth>,
}

pub(crate) fn status(
    paths: &Paths,
    store: &crate::state::Store,
    sessions: &[crate::session::Session],
) -> Result<HostStatus, crate::state::StoreError> {
    let mut status = HostStatus::default();
    for session in sessions {
        if let Some(id) = store.session_host(&session.session_id)?
            && running(paths, &id)?
        {
            if let Some(health) = health(paths, &id) {
                status.health.insert(session.session_id.clone(), health);
            }
            status.hosted.insert(
                session.session_id.clone(),
                unverified_switch(paths, &id).filter(|new| new != &session.session_id),
            );
            if let Some(native) = unbound_context(paths, &id) {
                status.unbound.insert(session.session_id.clone(), native);
            }
            if !awaiting_publication(paths, &id) && viewer_activity(paths, &id).is_none() {
                status.viewer_unavailable.insert(session.session_id.clone());
            }
            // Read-only status can open a database from before dedicated backends.
            if session.runtime == crate::session::Runtime::Codex
                && matches!(store.codex_backend(&session.session_id), Ok(Some(backend)) if backend == id)
                && codex_backend::unavailable(paths, &id)
            {
                status.codex_unavailable.insert(session.session_id.clone());
            }
        }
    }
    Ok(status)
}

pub(crate) fn note_unverified_switch(paths: &Paths, id: &EventId, session: &str) -> io::Result<()> {
    std::fs::write(directory(paths, id).join("unverified-switch"), session)
}

pub(crate) fn note_unbound_context(paths: &Paths, id: &EventId, session: &str) -> io::Result<()> {
    std::fs::write(directory(paths, id).join("unbound-context"), session)
}

pub(crate) fn clear_context_reports(paths: &Paths, id: &EventId) {
    let dir = directory(paths, id);
    for file in ["unverified-switch", "unbound-context"] {
        if let Err(error) = std::fs::remove_file(dir.join(file))
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, %id, file, "clearing a hosted Claude context report");
        }
    }
}

/// The file in a host's directory naming the host's own process (and
/// process group) ID.
const HOST_PID: &str = "host-pid";
/// Separate from `owner` (which holds an OS mandatory byte-range lock on
/// Windows) so monitoring readers never contend with the exclusive lock.
const CHILD_PID: &str = "child-pid";

#[cfg(unix)]
fn recorded_pid(dir: &Path, file: &str) -> Option<Pid> {
    std::fs::read_to_string(dir.join(file))
        .ok()
        .and_then(|pid| pid.trim().parse::<i32>().ok())
        .and_then(Pid::from_raw)
}

/// Ends host `id`, which no session on record owns: asks it to stop (it
/// stops its TUI's group and removes its directory), and kills both
/// groups if it is still running after `grace`. Nothing to do for a host
/// that is not running.
#[cfg(windows)]
pub(crate) async fn terminate(paths: &Paths, id: &EventId, grace: Duration) -> io::Result<()> {
    if !running(paths, id)? {
        return Ok(());
    }
    let job_name = crate::win_scope::host_job_name(paths.home(), &id.to_string());
    if let Ok(job) = crate::win::JobObject::open(&job_name) {
        let _ = job.terminate(1);
    }
    if let Some(pid) = host_pid(paths, id) {
        let _ = crate::win::terminate_pid(pid, 1);
    }
    let deadline = tokio::time::Instant::now() + grace;
    while running(paths, id)? {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) async fn terminate(paths: &Paths, id: &EventId, grace: Duration) -> io::Result<()> {
    if !running(paths, id)? {
        return Ok(());
    }
    let dir = directory(paths, id);
    if let Some(host) = recorded_pid(&dir, HOST_PID) {
        let _ = rustix::process::kill_process(host, Signal::TERM);
    }
    let deadline = tokio::time::Instant::now() + grace;
    while running(paths, id)? {
        if tokio::time::Instant::now() >= deadline {
            for file in ["owner", HOST_PID] {
                if let Some(pid) = recorded_pid(&dir, file) {
                    let _ = kill_process_group(pid, Signal::KILL);
                }
            }
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// Kills every host under `paths`' home at once, with its TUI: each TUI's
/// process group, then each host's. No graceful stop, no record of it:
/// this is for a test's temporary home as the test ends (a test harness
/// calls it when dropped, even when the test panics), not for a person's
/// sessions, which `senate session stop` ends.
#[cfg(windows)]
pub fn kill_all(paths: &Paths) {
    let Ok(entries) = std::fs::read_dir(hosts(paths)) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(id) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        if !running(paths, &id).unwrap_or(false) {
            continue;
        }
        let job_name = crate::win_scope::host_job_name(paths.home(), &id.to_string());
        if let Ok(job) = crate::win::JobObject::open(&job_name) {
            let _ = job.terminate(1);
        }
        if let Some(pid) = host_pid(paths, &id) {
            let _ = crate::win::terminate_pid(pid, 1);
        }
    }
}

#[cfg(unix)]
pub fn kill_all(paths: &Paths) {
    let Ok(entries) = std::fs::read_dir(hosts(paths)) else {
        return;
    };
    for entry in entries.flatten() {
        // Only a host that still holds its lock: the pids it recorded are
        // its own, not ones the system has since given to someone else.
        let Some(id) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        if !running(paths, &id).unwrap_or(false) {
            continue;
        }
        let dir = entry.path();
        for file in ["owner", HOST_PID] {
            let pid = std::fs::read_to_string(dir.join(file))
                .ok()
                .and_then(|pid| pid.trim().parse::<i32>().ok())
                .and_then(Pid::from_raw);
            if let Some(pid) = pid {
                // Gone already (ESRCH) is what was wanted.
                let _ = kill_process_group(pid, Signal::KILL);
            }
        }
    }
}

/// The host process's own pid, as it recorded it.
pub(crate) fn host_pid(paths: &Paths, id: &EventId) -> Option<u32> {
    std::fs::read_to_string(directory(paths, id).join(HOST_PID))
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid > 0)
}

pub(crate) fn child_pid(paths: &Paths, id: &EventId) -> Option<u32> {
    let dir = directory(paths, id);
    std::fs::read_to_string(dir.join(CHILD_PID))
        .ok()
        .or_else(|| std::fs::read_to_string(dir.join("owner")).ok())?
        .trim()
        .parse()
        .ok()
}

async fn accept(listener: &UnixListener) -> UnixStream {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => return stream,
            Err(error) => {
                tracing::warn!(%error, "accepting a terminal host connection");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

#[derive(Default)]
struct WriterLockState {
    next_id: u64,
    active: Option<u64>,
    active_focused: bool,
    clients: usize,
    /// Attachments another terminal took the session from
    /// ([`WriterLock::take_over`]), until their relays end.
    evicted: BTreeSet<u64>,
}

/// Coordinates the single writer lock across attached terminals.
///
/// An actively focused terminal holds exclusive write ownership; once it
/// reports focus-out (`FOCUS 0`), another terminal may attach or take over on
/// focus-in / keystroke while the unfocused viewer stays connected read-only.
#[derive(Default)]
struct WriterLock {
    state: Mutex<WriterLockState>,
    /// Woken when an attachment is evicted ([`Self::take_over`]).
    evictions: tokio::sync::Notify,
}

impl WriterLock {
    fn lock(&self) -> std::sync::MutexGuard<'_, WriterLockState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Admits a new client as the focused writer whoever holds the lock
    /// (`senate attach --takeover`), and evicts the attachment that held
    /// it: its relay says so to its terminal and ends ([`Self::evicted`]).
    /// Returns the new client's id and the evicted one's, if any.
    fn take_over(&self) -> (u64, Option<u64>) {
        let (id, evicted) = {
            let mut state = self.lock();
            let evicted = state.active.take();
            if let Some(evicted) = evicted {
                state.evicted.insert(evicted);
            }
            state.next_id += 1;
            let id = state.next_id;
            state.active = Some(id);
            state.active_focused = true;
            state.clients += 1;
            (id, evicted)
        };
        if evicted.is_some() {
            self.evictions.notify_waiters();
        }
        (id, evicted)
    }

    fn is_evicted(&self, id: u64) -> bool {
        self.lock().evicted.contains(&id)
    }

    /// Resolves once `id` has been evicted by [`Self::take_over`].
    async fn evicted(&self, id: u64) {
        loop {
            let notified = self.evictions.notified();
            let mut notified = std::pin::pin!(notified);
            // Registered before the check, so an eviction between the two
            // still wakes it.
            notified.as_mut().enable();
            if self.is_evicted(id) {
                return;
            }
            notified.await;
        }
    }

    fn try_admit(&self) -> Option<u64> {
        let mut state = self.lock();
        if state.active.is_some() && state.active_focused {
            return None;
        }
        state.next_id += 1;
        let id = state.next_id;
        state.active = Some(id);
        state.active_focused = true;
        state.clients += 1;
        Some(id)
    }

    fn is_writer(&self, id: u64) -> bool {
        self.lock().active == Some(id)
    }

    /// Updates focus for `id`. Returns `true` if `id` newly became the active
    /// writer (so the caller should re-apply its terminal size).
    fn on_focus(&self, id: u64, focused: bool) -> bool {
        let mut state = self.lock();
        if state.evicted.contains(&id) {
            return false;
        }
        if focused {
            let was_writer = state.active == Some(id);
            state.active = Some(id);
            state.active_focused = true;
            !was_writer
        } else {
            if state.active == Some(id) {
                state.active_focused = false;
            }
            false
        }
    }

    /// Ensures `id` may write keystrokes. A standby client takes over when the
    /// previous writer is unfocused or gone. Returns `(allowed, became_writer)`.
    fn ensure_writer(&self, id: u64) -> (bool, bool) {
        let mut state = self.lock();
        if state.evicted.contains(&id) {
            return (false, false);
        }
        if state.active == Some(id) {
            state.active_focused = true;
            return (true, false);
        }
        if state.active.is_none() || !state.active_focused {
            state.active = Some(id);
            state.active_focused = true;
            return (true, true);
        }
        (false, false)
    }

    /// Releases `id` on disconnect. Returns `true` when no attached clients remain.
    fn release(&self, id: u64) -> bool {
        let mut state = self.lock();
        state.clients = state.clients.saturating_sub(1);
        state.evicted.remove(&id);
        if state.active == Some(id) {
            state.active = None;
            state.active_focused = false;
        }
        state.clients == 0
    }
}

async fn serve(
    listener: &UnixListener,
    tty: &Tty,
    viewer: &Mutex<Viewer>,
    admission: &Admission,
) -> anyhow::Result<()> {
    use futures::StreamExt;
    use futures::stream::FuturesUnordered;

    let writer_lock = WriterLock::default();
    let mut relays = FuturesUnordered::new();
    // Viewers told BUSY, given a moment to answer TAKEOVER.
    let mut refused = FuturesUnordered::new();
    let lock_ref = &writer_lock;
    let relay = |id: u64, stream: UnixStream, trace| async move {
        let result = relay_shared(id, stream, tty, viewer, lock_ref, trace).await;
        let reason = if lock_ref.is_evicted(id) {
            "taken_over"
        } else {
            match &result {
                Ok(()) => "viewer_closed",
                Err(error) => diagnostics::category(error),
            }
        };
        if let Some(trace) = trace {
            trace.event("detach", serde_json::json!({"reason": reason}));
        }
        id
    };
    let mark_attached = || {
        {
            let mut viewer = Viewer::lock(viewer);
            viewer.activity.attached = true;
            viewer.record();
        }
        tty.attached.store(true, Ordering::Release);
    };

    loop {
        tokio::select! {
            biased;
            Some(id) = relays.next(), if !relays.is_empty() => {
                if writer_lock.release(id) {
                    tty.attached.store(false, Ordering::Release);
                    {
                        let mut write = tty.write.lock().await;
                        let report = tty.emulation().detach();
                        if !report.is_empty() {
                            let _ = tokio::time::timeout(
                                Duration::from_millis(250),
                                write.write_all(&report),
                            )
                            .await;
                        }
                    }
                    // The viewer held the size; what watchers asked for applies again.
                    tty.screen.refit();
                    let mut viewer = Viewer::lock(viewer);
                    viewer.activity.attached = false;
                    viewer.activity.detached_at = observed_at();
                    viewer.activity.tty = None;
                    viewer.record();
                }
            }
            Some(asked) = refused.next(), if !refused.is_empty() => {
                let Some((stream, ticket)) = asked else {
                    continue;
                };
                let ticket: ViewTicket = ticket;
                let (id, evicted) = writer_lock.take_over();
                let trace = ticket
                    .attempt_id
                    .map(|attempt_id| diagnostics::Trace::new(&admission.paths, attempt_id, "host"));
                if let Some(trace) = trace {
                    trace.event("viewer_admitted", serde_json::json!({
                        "takeover": true, "evicted": evicted.is_some(),
                    }));
                }
                mark_attached();
                relays.push(relay(id, stream, trace));
            }
            mut stream = accept(listener) => {
                let Some(ticket) = admission.viewer(&mut stream, true).await else {
                    continue;
                };
                let Some(id) = writer_lock.try_admit() else {
                    let replied = tokio::time::timeout(
                        Duration::from_millis(50),
                        stream.write_all(&[BUSY]),
                    )
                    .await
                    .is_ok_and(|result| result.is_ok());
                    if let Some(id) = ticket.attempt_id {
                        diagnostics::Trace::new(&admission.paths, id, "host").event("reply", serde_json::json!({
                            "reply": "BUSY", "outcome": "busy", "sent": replied,
                        }));
                    }
                    // The one who asked can now see which terminal has it.
                    tty.find.notify_one();
                    if replied {
                        // A viewer from before takeover closes now; one
                        // that asked for it answers TAKEOVER.
                        refused.push(async move {
                            let answer = tokio::time::timeout(TAKEOVER_WAIT, stream.read_u8()).await;
                            matches!(answer, Ok(Ok(TAKEOVER))).then_some((stream, ticket))
                        });
                    }
                    continue;
                };
                let trace: Option<diagnostics::Trace<'_>> = ticket
                    .attempt_id
                    .map(|attempt_id| diagnostics::Trace::new(&admission.paths, attempt_id, "host"));
                if let Some(trace) = trace {
                    trace.event("viewer_admitted", serde_json::Value::Null);
                }
                mark_attached();
                relays.push(relay(id, stream, trace));
            }
        }
    }
}

#[cfg(test)]
async fn relay(
    stream: UnixStream,
    tty: &Tty,
    viewer: &Mutex<Viewer>,
    trace: Option<diagnostics::Trace<'_>>,
) -> anyhow::Result<()> {
    let lock = WriterLock::default();
    let id = lock.try_admit().expect("fresh lock admits first client");
    relay_shared(id, stream, tty, viewer, &lock, trace).await
}

async fn relay_shared(
    id: u64,
    mut stream: UnixStream,
    tty: &Tty,
    viewer: &Mutex<Viewer>,
    writer_lock: &WriterLock,
    trace: Option<diagnostics::Trace<'_>>,
) -> anyhow::Result<()> {
    use diagnostics::Failure;
    stream
        .write_u8(ATTACHED_SHARED)
        .await
        .context(Failure("attach_reply_write_failed"))?;
    if let Some(trace) = trace {
        trace.event("reply", serde_json::json!({"reply": "ATTACHED_SHARED"}));
    }
    let (rows, cols) = tokio::time::timeout(Duration::from_secs(3), async {
        ensure!(
            stream.read_u8().await? == RESIZE,
            "attachment must start with its terminal size"
        );
        attachment_size(&mut stream).await
    })
    .await
    .context(Failure("initial_resize_timeout"))?
    .map_err(|error| {
        let reason = if error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::UnexpectedEof)
        {
            "early_eof"
        } else {
            "initial_resize_failed"
        };
        error.context(Failure(reason))
    })?;
    if let Some(trace) = trace {
        trace.event("initial_resize_received", serde_json::Value::Null);
    }
    let mut last_size = (rows, cols);
    let (mut output, initial_screen) = tokio::time::timeout(Duration::from_secs(3), async {
        if writer_lock.is_writer(id) {
            tty.resize(rows, cols).await?;
        }
        // Subscribe alongside the snapshot and the modes, between complete
        // output batches and their virtual replies.
        let (mirror, output, modes, keyboard) = {
            let _gate = tty.output_gate.lock().await;
            let mut emulation = tty.emulation();
            let (mirror, output) = tty.screen.join();
            let modes = emulation.attach();
            let keyboard = emulation.keyboard_preamble();
            (mirror, output, modes, keyboard)
        };
        let initial_screen = async {
            stream.write_all(&modes).await?;
            stream.write_all(&mirror.attach_snapshot()).await?;
            stream.write_all(&keyboard).await?;
            stream.write_all(ENABLE_FOCUS_REPORTING).await
        }
        .await;
        Ok::<_, anyhow::Error>((output, initial_screen))
    })
    .await
    .context(Failure("initial_screen_timeout"))?
    .context(Failure("initial_screen_failed"))?;
    if let Some(trace) = trace {
        trace.event("initial_screen", serde_json::json!({
            "outcome": if initial_screen.is_ok() { "sent" } else { "initial_screen_write_failed" },
        }));
    }
    let (mut input, mut screen) = stream.into_split();
    let mut classify = input::Input::default();
    let cursor = std::sync::Mutex::new(input::CursorQueries::default());
    let from_terminal = async {
        let mut keys = [0; IO_CHUNK];
        let mut writes = tokio::time::interval(Duration::from_millis(100));
        writes.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let deadline = classify.deadline();
            let dirty = Viewer::lock(viewer).dirty;
            let mut tag = [0];
            let len = tokio::select! {
                biased;
                _ = writes.tick(), if dirty => {
                    Viewer::lock(viewer).record();
                    continue;
                }
                _ = tokio::time::sleep(Duration::from_nanos(deadline.unwrap_or_default().saturating_sub(observed_at()))), if deadline.is_some() => {
                    if let Some(at) = classify.expire(observed_at()) {
                        Viewer::lock(viewer).input(at);
                    }
                    continue;
                }
                len = input.read(&mut tag) => len?,
            };
            if len == 0 {
                return Ok(());
            }
            match tag[0] {
                RESIZE => {
                    let (rows, cols) = attachment_size(&mut input).await?;
                    last_size = (rows, cols);
                    if writer_lock.is_writer(id) {
                        tty.resize(rows, cols).await?;
                    }
                }
                COLORS => {
                    // The viewer's terminal describing itself: no one typed.
                    let n = usize::from(input.read_u16().await?);
                    ensure!(n <= keys.len(), "oversized terminal colours");
                    input.read_exact(&mut keys[..n]).await?;
                    let colors: Colors = serde_json::from_slice(&keys[..n])
                        .context("unreadable terminal colours")?;
                    if writer_lock.is_writer(id) {
                        {
                            let mut viewer = Viewer::lock(viewer);
                            viewer.activity.tty = colors.tty.clone();
                            viewer.dirty = true;
                        }
                        let mut write = tty.write.lock().await;
                        let report = tty.emulation().viewer(colors);
                        if !report.is_empty() {
                            write.write_all(&report).await?;
                        }
                    }
                }
                KEYS => {
                    let n = usize::from(input.read_u16().await?);
                    ensure!(n <= keys.len(), "oversized terminal input");
                    input.read_exact(&mut keys[..n]).await?;
                    let (allowed, became_writer) = writer_lock.ensure_writer(id);
                    if became_writer {
                        tty.resize(last_size.0, last_size.1).await?;
                    }
                    if allowed {
                        forward_keys(tty, viewer, &cursor, &mut classify, &keys[..n]).await?;
                    }
                }
                FOCUS => {
                    let focused = input.read_u8().await? != 0;
                    if writer_lock.on_focus(id, focused) {
                        tty.resize(last_size.0, last_size.1).await?;
                    }
                }
                _ => bail!("unknown terminal input frame"),
            }
        }
    };
    let to_terminal = async {
        // The agent's own title sequences are kept from the viewer: its
        // terminal shows the session's name for the whole attachment.
        let mut titles = title::TitleFilter::default();
        let mut flash_until: Option<tokio::time::Instant> = None;
        loop {
            let change = tokio::select! {
                biased;
                () = writer_lock.evicted(id) => {
                    // Another terminal took the session: say so, last.
                    // Its own terminal restores itself when it reads this.
                    let _ = tokio::time::timeout(Duration::from_secs(1), screen.write_all(TAKEN_OVER)).await;
                    return Ok(());
                }
                () = tty.find.notified() => {
                    if flash_until.is_none() {
                        tokio::time::timeout(Duration::from_secs(3), screen.write_all(title::FLASH_ON))
                            .await??;
                    }
                    flash_until = Some(tokio::time::Instant::now() + title::FLASH_FOR);
                    continue;
                }
                () = tokio::time::sleep_until(flash_until.unwrap_or_else(tokio::time::Instant::now)), if flash_until.is_some() => {
                    flash_until = None;
                    tokio::time::timeout(Duration::from_secs(3), screen.write_all(title::FLASH_OFF))
                        .await??;
                    continue;
                }
                change = output.recv() => change,
            };
            match change {
                Ok(watch::Change::Output(bytes)) => {
                    cursor
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .output(&bytes, observed_at());
                    let bytes = titles.filter(&bytes);
                    tokio::time::timeout(Duration::from_secs(3), screen.write_all(&bytes))
                        .await??;
                }
                // The terminal already resized itself. The TUI gets the
                // PTY resize signal and paints what changed.
                Ok(watch::Change::Size(..)) => {}
                // A burst outpaced the broadcast buffer (for example a TUI's
                // resize repaint). Resync the live viewport in place instead
                // of dropping the viewer.
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    if let Some(trace) = trace {
                        trace.event("viewer_lagged", serde_json::json!({"skipped": skipped}));
                    }
                    titles = title::TitleFilter::default();
                    *cursor.lock().unwrap_or_else(|error| error.into_inner()) =
                        input::CursorQueries::default();
                    let (mirror, fresh, modes, keyboard) = {
                        let _gate = tty.output_gate.lock().await;
                        let mut emulation = tty.emulation();
                        let (mirror, output) = tty.screen.join();
                        let modes = emulation.resync();
                        let keyboard = emulation.keyboard_preamble();
                        (mirror, output, modes, keyboard)
                    };
                    output = fresh;
                    let snapshot = mirror.resync_snapshot();
                    tokio::time::timeout(Duration::from_secs(3), async {
                        screen.write_all(&modes).await?;
                        screen.write_all(&snapshot).await?;
                        screen.write_all(&keyboard).await?;
                        screen.write_all(ENABLE_FOCUS_REPORTING).await
                    })
                    .await??;
                }
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            }
        }
    };
    let result = 'attachment: {
        let mut from_terminal = std::pin::pin!(from_terminal);
        let result: anyhow::Result<()> = match initial_screen {
            Ok(()) => tokio::select! {
                biased;
                result = from_terminal.as_mut() => break 'attachment result,
                result = to_terminal => result,
            },
            Err(error) => Err(error.into()),
        };
        // A viewer can close just after writing its last KEYS. A write can
        // fail during the initial replay or while forwarding live output.
        // Read complete queued frames before recording detach in either case.
        let disconnected = result.as_ref().err().is_some_and(|error| {
            error.downcast_ref::<io::Error>().is_some_and(|error| {
                matches!(
                    error.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                )
            })
        });
        if disconnected {
            tokio::time::timeout(Duration::from_secs(1), from_terminal)
                .await
                .unwrap_or(result)
        } else {
            result
        }
    };
    if let Some(at) = classify.finish() {
        Viewer::lock(viewer).input(at);
    }
    // The enclosing attachment records its detach and the final input in
    // one snapshot. While attached, input snapshots are coalesced.
    result
}

async fn attachment_size(
    input: &mut (impl tokio::io::AsyncRead + Unpin),
) -> anyhow::Result<(u16, u16)> {
    let rows = input.read_u16().await?;
    let cols = input.read_u16().await?;
    ensure!(rows > 0 && cols > 0, "invalid attachment dimensions");
    Ok((rows, cols))
}

async fn forward_keys(
    tty: &Tty,
    viewer: &Mutex<Viewer>,
    cursor: &Mutex<input::CursorQueries>,
    classify: &mut input::Input,
    keys: &[u8],
) -> anyhow::Result<()> {
    // Use the same order as a nudge: the PTY write lock comes before
    // observing the draft. Both state and bytes then have one order.
    let mut write = tty.write.lock().await;
    // Timestamp before forwarding: these keys can cause the next prompt,
    // whose episode they must not clear.
    let at = observed_at();
    {
        let mut queries = cursor.lock().unwrap_or_else(|error| error.into_inner());
        let mut viewer = Viewer::lock(viewer);
        if let Some(human_at) = classify.observe(keys, at, &mut queries) {
            viewer.input(human_at);
        }
        // A single selection key answering an on-screen choice/modal prompt
        // when no draft is present is not text left in the composer.
        let answering_modal = !viewer.draft.pending()
            && input::is_modal_choice_key(keys)
            && prompt::looks_like_prompt(&tty.screen.rows());
        if !answering_modal {
            // Terminal reports are escape sequences, which the draft passes over.
            viewer.draft.observe(keys);
        }
        // Whether a draft stands is recorded for the daemon; the text is not.
        let pending = viewer.draft.pending();
        if viewer.activity.draft != pending {
            viewer.activity.draft = pending;
            viewer.dirty = true;
        }
    }
    let mut translated = Vec::new();
    let mut stripped = None;
    if let Some(scheme) = classify.take_viewer_scheme() {
        let mut emulation = tty.emulation();
        if emulation.translates_viewer_scheme() {
            stripped = Some(strip_scheme_reports(keys));
        }
        translated = emulation.viewer_scheme(scheme);
    }
    let to_write = stripped.as_deref().unwrap_or(keys);
    if !to_write.is_empty() {
        write.write_all(to_write).await?;
    }
    if !translated.is_empty() {
        write.write_all(&translated).await?;
    }
    Ok(())
}

/// Remove `CSI ? 997 ; 1|2 n` colour-scheme notifications when translating them
/// into OSC 10/11 replies for a TUI that did not enable mode 2031.
fn strip_scheme_reports(bytes: &[u8]) -> Vec<u8> {
    const DARK: &[u8] = b"\x1b[?997;1n";
    const LIGHT: &[u8] = b"\x1b[?997;2n";
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(DARK) {
            i += DARK.len();
        } else if bytes[i..].starts_with(LIGHT) {
            i += LIGHT.len();
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    #[test]
    fn replacement_daemon_fixture_process() -> anyhow::Result<()> {
        use std::io::Read as _;
        use std::os::unix::net::{UnixListener, UnixStream};
        let Some(home) = std::env::var_os("SENATE_DAEMON_HANDOFF_FIXTURE") else {
            return Ok(());
        };
        let paths = Paths::new(&home);
        let _bridge = UnixListener::bind(paths.socket())?;
        let _control = UnixStream::connect(paths.home().join("control"))?;
        let _ = std::io::stdin().read(&mut [0])?;
        Ok(())
    }

    #[tokio::test]
    async fn advisory_host_admits_a_live_replacement_of_the_same_executable() -> anyhow::Result<()>
    {
        #[cfg(target_os = "macos")]
        if crate::app_confirmation::strict_identity() {
            return Ok(()); // this fixture executable is not the signed release daemon
        }
        let home = tempfile::tempdir_in("/tmp")?;
        let paths = Paths::new(home.path());
        let listener = UnixListener::bind(home.path().join("control"))?;
        let start = || {
            let mut command = tokio::process::Command::new(std::env::current_exe()?);
            command
                .args(["--exact", "host::tests::replacement_daemon_fixture_process"])
                .env("SENATE_DAEMON_HANDOFF_FIXTURE", home.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .kill_on_drop(true);
            command.spawn()
        };
        let mut original = start()?;
        let (peer, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await??;
        let owner = DaemonIdentity::capture(original.id().context("original daemon PID")?)?;
        assert!(owner.admits(&paths, &peer).await);
        assert!(!owner.admits(&paths, &UnixStream::pair()?.0).await);
        drop(original.stdin.take());
        assert!(original.wait().await?.success());
        std::fs::remove_file(paths.socket())?;
        let mut replacement = start()?;
        let (peer, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await??;
        assert!(owner.admits(&paths, &peer).await);
        #[cfg(target_os = "macos")]
        {
            let mut signed = owner.clone();
            signed.signed_mac = true;
            assert!(!signed.admits(&paths, &peer).await);
        }
        let mut wrong_executable = owner;
        wrong_executable.executable = home.path().join("another-installation");
        assert!(!wrong_executable.admits(&paths, &peer).await);
        drop(replacement.stdin.take());
        assert!(replacement.wait().await?.success());
        Ok(())
    }

    #[test]
    fn protocol_health_reports_current_host_as_healthy() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let paths = Paths::new(home.path());
        let id = EventId::new();
        let host = directory(&paths, &id);
        std::fs::create_dir_all(&host)?;
        assert!(health(&paths, &id).unwrap().outdated);
        std::fs::write(host.join("host-process"), b"generation marker")?;
        assert!(health(&paths, &id).is_none());
        let owner = DaemonIdentity::capture(std::process::id())?;
        write_protocol(&paths, &id, &owner.process)?;
        assert!(health(&paths, &id).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn viewer_ticket_requires_its_process_and_mode_and_is_consumed() -> anyhow::Result<()> {
        let bind = |pid| {
            crate::kernel_process::inspect(pid)
                .and_then(|process| crate::kernel_process::BoundProcess::capture(process.identity))
        };
        let peer = bind(std::process::id())?;
        let dir = tempfile::tempdir()?;
        let daemon = DaemonIdentity::capture(std::os::unix::process::parent_id())?;
        let admission = Admission {
            paths: Paths::new(dir.path()),
            admitted: Mutex::new(daemon.process.clone()),
            daemon,
            tickets: Mutex::default(),
        };
        let socket = dir.path().join("test.sock");
        let listener = UnixListener::bind(&socket)?;
        let (mut sender, (mut receiver, _)) =
            tokio::try_join!(UnixStream::connect(&socket), listener.accept(),)?;
        assert!(!admission.is_daemon(&receiver, &EventId::new()).await);
        assert!(admission.viewer(&mut receiver, false).await.is_none());

        let nonce = [37; 32];
        assert!(admission.grant(ViewTicket {
            peer,
            writable: false,
            nonce: hex::encode(nonce),
            attempt_id: None,
        }));
        assert!(admission.viewer(&mut receiver, true).await.is_none());
        sender.write_all(&nonce).await?;
        assert!(admission.viewer(&mut receiver, false).await.is_some());
        assert!(admission.viewer(&mut receiver, false).await.is_none());
        Ok(())
    }
    use super::*;

    fn choice(model: Option<&str>, effort: Option<&str>) -> HostedModel {
        HostedModel::new(model.map(str::to_owned), effort.map(str::to_owned), None)
    }

    #[tokio::test]
    async fn virtual_answers_precede_displayed_device_attributes() -> anyhow::Result<()> {
        let (pty, _pts) = pty_process::open()?;
        let (_, write) = pty.into_split();
        let tty = Arc::new(Tty::new(write, Scheme::Light, 24, 80));
        tty.emulation().attach();
        tty.emulation().viewer(Colors {
            device_attributes: true,
            ..Colors::default()
        });
        let (_, mut viewer) = tty.screen.join();
        let blocked = tty.write.lock().await;
        let output = tokio::spawn({
            let tty = tty.clone();
            async move { tty.output(b"\x1b]11;?\x07\x1b[c").await }
        });
        tokio::task::yield_now().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(20), viewer.recv())
                .await
                .is_err()
        );
        drop(blocked);
        assert_eq!(output.await?, b"\x1b[c");
        assert!(
            matches!(viewer.recv().await?, watch::Change::Output(bytes) if bytes.as_ref() == b"\x1b[c")
        );
        Ok(())
    }

    #[test]
    fn a_model_and_effort_become_each_runtimes_own_flags() {
        let both = choice(Some("opus"), Some("high"));
        assert_eq!(
            both.runtime_args(HostedRuntime::Claude),
            ["--model=opus", "--effort=high"]
        );
        assert!(both.runtime_args(HostedRuntime::Codex).is_empty());
        // The daemon folds an agy effort into its model variant before
        // launch (`resolve_agy`): agy then gets the variant alone, since
        // `--model=gemini-4-carbon-high --effort=max` makes it run its
        // default model. With no model, the effort goes to agy's default.
        assert_eq!(
            choice(Some("gemini-4-carbon-high"), None).runtime_args(HostedRuntime::Agy),
            ["--model=gemini-4-carbon-high"]
        );
        assert_eq!(
            choice(None, Some("high")).runtime_args(HostedRuntime::Agy),
            ["--effort=high"]
        );
        // Neither set, or set blank: the runtime keeps its own default.
        for none in [choice(None, None), choice(Some("  "), Some(""))] {
            assert!(none.is_default());
            assert!(none.runtime_args(HostedRuntime::Claude).is_empty());
            assert!(none.runtime_args(HostedRuntime::Codex).is_empty());
        }
    }

    #[test]
    fn a_speed_is_codexs_alone_and_passes_through_unjudged() {
        let speed = |value: &str| HostedModel::new(None, None, Some(value.to_owned()));
        // Codex judges its own tiers, including ones Senate never heard of.
        for value in ["fast", "ultrafast", "flex", "default", "warp"] {
            speed(value).check(HostedRuntime::Codex).unwrap();
            assert!(!speed(value).is_default());
        }
        for runtime in [HostedRuntime::Claude, HostedRuntime::Agy] {
            let error = speed("fast").check(runtime).unwrap_err();
            assert!(
                error.ends_with("does not take a speed (\"fast\"); only codex does"),
                "{error}"
            );
            // Claude and agy get nothing on the command line for it.
            assert!(speed("fast").runtime_args(runtime).is_empty());
        }
        assert!(HostedModel::new(None, None, Some(" ".into())).is_default());
        // A restore keeps the recorded speed unless it names another.
        let recorded =
            HostedModel::new(Some("sol".into()), Some("high".into()), Some("fast".into()));
        assert_eq!(
            recorded
                .overridden_by(&choice(None, Some("low")))
                .speed
                .as_deref(),
            Some("fast")
        );
        assert_eq!(
            recorded.overridden_by(&speed("ultrafast")).speed.as_deref(),
            Some("ultrafast")
        );
        assert_eq!(recorded.label(), "sol/high (fast)");
        assert_eq!(speed("ultrafast").label(), "default (ultrafast)");
    }

    #[test]
    fn an_effort_the_runtime_does_not_document_is_refused_by_name() {
        // Each runtime's own levels pass, and a model name is never judged.
        for effort in ["low", "medium", "high", "xhigh", "max"] {
            choice(Some("anything-at-all"), Some(effort))
                .check(HostedRuntime::Claude)
                .unwrap();
        }
        for effort in HostedRuntime::Codex.efforts() {
            choice(None, Some(effort))
                .check(HostedRuntime::Codex)
                .unwrap();
        }
        let error = choice(None, Some("minimal"))
            .check(HostedRuntime::Claude)
            .unwrap_err();
        assert_eq!(
            error,
            "claude does not take the effort \"minimal\"; use one of: low, medium, high, xhigh, max"
        );
        let error = choice(None, Some("extreme"))
            .check(HostedRuntime::Codex)
            .unwrap_err();
        assert!(
            error.starts_with("codex does not take the effort \"extreme\""),
            "{error}"
        );
        assert!(error.contains("low, medium, high, xhigh"), "{error}");
        assert_eq!(
            HostedRuntime::Codex.efforts(),
            ["low", "medium", "high", "xhigh"]
        );
        for effort in ["none", "minimal", "max", "ultra", "persistent"] {
            assert!(
                choice(None, Some(effort))
                    .check(HostedRuntime::Codex)
                    .is_err()
            );
        }
        choice(Some("opus"), None)
            .check(HostedRuntime::Claude)
            .unwrap();
    }

    #[test]
    fn nearest_effort_prefers_the_next_level_up_then_the_highest() {
        let claude = HostedRuntime::Claude.efforts();
        let codex = HostedRuntime::Codex.efforts();
        assert_eq!(nearest_effort("high", claude), Some("high"));
        // Below the lowest offered: the lowest.
        assert_eq!(nearest_effort("minimal", claude), Some("low"));
        assert_eq!(nearest_effort("none", codex), Some("low"));
        // Above the highest offered: the highest.
        assert_eq!(nearest_effort("max", codex), Some("xhigh"));
        // Between two: the one above, never less thought than asked.
        assert_eq!(nearest_effort("medium", &["low", "high"]), Some("high"));
        assert_eq!(nearest_effort("high", &[]), None);
        assert_eq!(nearest_effort("bogus", claude), None);
    }

    #[test]
    fn a_launch_fits_effort_and_speed_to_the_runtime_with_warnings() {
        let full = |effort: &str, speed: &str| {
            HostedModel::new(Some("m".into()), Some(effort.into()), Some(speed.into()))
        };
        // Claude: its own effort stays, a speed is dropped, not refused.
        let mut claude = full("high", "fast");
        let warnings = claude.fit(HostedRuntime::Claude);
        assert_eq!(claude.effort.as_deref(), Some("high"));
        assert_eq!(claude.speed, None);
        assert_eq!(
            warnings,
            ["claude takes no speed; dropped \"fast\" (only codex has speeds)"]
        );
        // agy: the same for a speed; minimal clamps up to low.
        let mut agy = full("minimal", "ultrafast");
        let warnings = agy.fit(HostedRuntime::Agy);
        assert_eq!(agy.effort.as_deref(), Some("low"));
        assert_eq!(agy.speed, None);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].contains("\"minimal\"") && warnings[0].contains("using \"low\""),
            "{warnings:?}"
        );
        // Codex: max clamps to its ceiling, xhigh; its speed stays.
        let mut codex = full("max", "fast");
        let warnings = codex.fit(HostedRuntime::Codex);
        assert_eq!(codex.effort.as_deref(), Some("xhigh"));
        assert_eq!(codex.speed.as_deref(), Some("fast"));
        assert_eq!(
            warnings,
            ["codex has no effort \"max\"; using \"xhigh\" (offers: low, medium, high, xhigh)"]
        );
        // ACP sets its own effort: dropped.
        let mut acp = HostedModel::new(None, Some("high".into()), None);
        let warnings = acp.fit(HostedRuntime::Acp);
        assert_eq!(acp.effort, None);
        assert!(
            warnings[0].starts_with("acp takes no effort"),
            "{warnings:?}"
        );
        // What each runtime takes as asked is left alone, without a word.
        let mut fine = full("xhigh", "flex");
        assert!(fine.fit(HostedRuntime::Codex).is_empty());
        assert_eq!(fine, full("xhigh", "flex"));
    }

    #[test]
    fn a_launch_refuses_only_what_is_no_effort_at_all() {
        // A level some runtime lacks, or a speed, is fitted later.
        for runtime in [
            HostedRuntime::Claude,
            HostedRuntime::Codex,
            HostedRuntime::Agy,
        ] {
            for effort in EFFORT_LEVELS {
                choice(None, Some(effort)).check_launch(runtime).unwrap();
            }
            HostedModel::new(None, None, Some("fast".into()))
                .check_launch(runtime)
                .unwrap();
        }
        HostedModel::new(None, Some("high".into()), None)
            .check_launch(HostedRuntime::Acp)
            .unwrap();
        // A typo is refused, naming what the runtime takes.
        let error = choice(None, Some("extreme"))
            .check_launch(HostedRuntime::Codex)
            .unwrap_err();
        assert_eq!(
            error,
            "unknown effort \"extreme\"; codex takes: low, medium, high, xhigh"
        );
        // An ACP launch's own rules still hold.
        let mut acp_on_claude = choice(None, None);
        acp_on_claude.acp.agent = Some("gemini".into());
        assert!(acp_on_claude.check_launch(HostedRuntime::Claude).is_err());
    }

    #[test]
    fn a_codex_launch_fits_its_models_catalog() {
        let list = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let efforts = list(&["low", "medium", "high"]);
        let tiers = list(&["priority"]);
        let fit = |effort: &str, speed: &str| {
            let mut choice = HostedModel::new(None, Some(effort.into()), Some(speed.into()));
            let warnings = choice.fit_codex("gpt-6-sol", Some(&efforts), Some(&tiers));
            (choice, warnings)
        };
        // Listed: as asked. `fast` is the catalog's `priority`.
        let (choice, warnings) = fit("high", "fast");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            (choice.effort.as_deref(), choice.speed.as_deref()),
            (Some("high"), Some("fast"))
        );
        assert!(fit("medium", "default").1.is_empty());
        // Unlisted: the model's nearest effort, and standard speed.
        let (choice, warnings) = fit("xhigh", "ultrafast");
        assert_eq!(choice.effort.as_deref(), Some("high"));
        assert_eq!(choice.speed.as_deref(), Some(STANDARD_SPEED));
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[1].contains("no speed \"ultrafast\"")
                && warnings[1].contains("offers: default, fast"),
            "{warnings:?}"
        );
        // A list the catalog leaves out is Codex's to judge.
        let mut unknown = HostedModel::new(None, Some("xhigh".into()), Some("warp".into()));
        assert!(unknown.fit_codex("gpt-6-sol", None, None).is_empty());
        assert_eq!(unknown.speed.as_deref(), Some("warp"));
    }

    #[test]
    fn a_choice_is_labelled_and_overridden_field_by_field() {
        assert_eq!(choice(None, None).label(), "default");
        assert_eq!(choice(Some("opus"), None).label(), "opus");
        assert_eq!(choice(Some("opus"), Some("high")).label(), "opus/high");
        assert_eq!(choice(None, Some("high")).label(), "default/high");
        let recorded = choice(Some("opus"), Some("high"));
        assert_eq!(recorded.overridden_by(&choice(None, None)), recorded);
        assert_eq!(
            recorded.overridden_by(&choice(None, Some("low"))),
            choice(Some("opus"), Some("low"))
        );
        assert_eq!(
            recorded.overridden_by(&choice(Some("sonnet"), None)),
            choice(Some("sonnet"), Some("high"))
        );
    }

    async fn begin_viewer(viewer: &mut UnixStream, rows: u8, cols: u8) {
        assert_eq!(viewer.read_u8().await.unwrap(), ATTACHED_SHARED);
        viewer.write_all(&[RESIZE, 0, rows, 0, cols]).await.unwrap();
    }

    async fn viewer_output(viewer: &mut UnixStream, marker: &[u8]) -> Vec<u8> {
        let mut seen = Vec::new();
        let mut buf = [0; 256];
        tokio::time::timeout(Duration::from_secs(3), async {
            while !seen.windows(marker.len()).any(|part| part == marker) {
                let n = viewer.read(&mut buf).await.unwrap();
                assert_ne!(n, 0, "closed before {marker:?}");
                seen.extend_from_slice(&buf[..n]);
            }
        })
        .await
        .unwrap_or_else(|_| panic!("did not see {marker:?} in {seen:?}"));
        seen
    }

    #[tokio::test]
    async fn attach_passes_through_only_the_tuis_mouse_and_screen_modes() {
        let (pty, _pts) = pty_process::open().unwrap();
        let (_read, write) = pty.into_split();
        let tty = Tty::new(write, Scheme::Light, 3, 40);
        tty.output(b"historic-0\r\nhistoric-1\r\nhistoric-2\r\nlive-0\r\nlive-1\r\nlive-2")
            .await;
        let (_, mut changes) = tty.screen.join();
        let dir = tempfile::tempdir().unwrap();
        let activity = Mutex::new(Viewer {
            path: dir.path().join("viewer.json"),
            activity: ViewerActivity::default(),
            dirty: false,
            draft: input::Draft::default(),
        });
        let (host, mut viewer) = UnixStream::pair().unwrap();
        let check = async {
            begin_viewer(&mut viewer, 3, 40).await;
            let attach = viewer_output(&mut viewer, b"live-2").await;
            assert!(attach.windows(10).any(|part| part == b"historic-0"));
            assert!(!attach.windows(5).any(|part| part == b"?1000"));
            assert!(!attach.windows(6).any(|part| part == b"?1049h"));
            let live = b"\x1b[?1002;1006h\x1b[?1049hALT\x1b[?1049l\x1b[?1002;1006lMAIN";
            tty.output(live).await;
            let updates = viewer_output(&mut viewer, b"MAIN").await;
            assert_eq!(
                updates,
                b"\x1b[?1002;1006h\x1b[?1049h\x1b[=0uALT\x1b[=0u\x1b[?1049l\x1b[=0u\x1b[?1002;1006lMAIN"
            );

            viewer.write_all(&[RESIZE, 0, 4, 0, 50]).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                while tty.screen.size() != (4, 50) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let first_resize = loop {
                if let watch::Change::Size(rows, cols) = changes.try_recv().unwrap() {
                    break (rows, cols);
                }
            };
            assert_eq!(
                first_resize,
                (4, 50),
                "the attach must not resize to a temporary geometry"
            );
            tty.output(b"post-resize").await;
            assert_eq!(
                viewer_output(&mut viewer, b"post-resize").await,
                b"post-resize"
            );
            viewer.shutdown().await.unwrap();
        };
        let (result, ()) = tokio::join!(relay(host, &tty, &activity, None), check);
        result.unwrap();
    }

    #[tokio::test]
    async fn losing_viewer_output_does_not_drop_an_in_flight_key_frame() -> anyhow::Result<()> {
        let (pty, _pts) = pty_process::open()?;
        let (_, write) = pty.into_split();
        let tty = Tty::new(write, Scheme::Light, 3, 40);
        tty.output(b"ready").await;
        let viewer = Mutex::new(Viewer {
            path: PathBuf::new(),
            activity: ViewerActivity::default(),
            dirty: false,
            draft: input::Draft::default(),
        });
        let (host, mut client) = UnixStream::pair()?;
        let mut relay = std::pin::pin!(relay(host, &tty, &viewer, None));
        tokio::select! {
            () = async {
                begin_viewer(&mut client, 3, 40).await;
                viewer_output(&mut client, b"ready").await;
            } => {}
            result = relay.as_mut() => panic!("attachment closed during setup: {result:?}"),
        }
        // Let the relay wait on the body, then queue the last input and
        // close the viewer before the reactor polls the pending read.
        client.write_all(&[KEYS, 0, 5]).await?;
        assert!(futures::poll!(relay.as_mut()).is_pending());
        assert_eq!(client.try_write(b"draft")?, 5);
        drop(client);
        tty.output(b"redraw").await;
        relay.await?;
        assert!(Viewer::lock(&viewer).draft.pending());
        // Only whether a draft stands is recorded for the daemon.
        assert!(Viewer::lock(&viewer).activity.draft);
        Ok(())
    }

    #[tokio::test]
    async fn losing_the_initial_replay_preserves_queued_keys() -> anyhow::Result<()> {
        let (pty, _pts) = pty_process::open()?;
        let (_, write) = pty.into_split();
        let tty = Tty::new(write, Scheme::Light, 3, 40);
        let viewer = Mutex::new(Viewer {
            path: PathBuf::new(),
            activity: ViewerActivity::default(),
            dirty: false,
            draft: input::Draft::default(),
        });
        let (host, mut client) = UnixStream::pair()?;
        // Prevent the initial replay from starting until the viewer has
        // sent a complete key frame and disconnected.
        let replay_gate = tty.output_gate.lock().await;
        let detach = async {
            begin_viewer(&mut client, 3, 40).await;
            client.write_all(&[KEYS, 0, 1, b'x']).await?;
            drop(client);
            drop(replay_gate);
            Ok::<_, anyhow::Error>(())
        };
        let (relay, detach) = tokio::join!(relay(host, &tty, &viewer, None), detach);
        detach?;
        assert!(
            Viewer::lock(&viewer).draft.pending(),
            "initial replay failure lost the queued key: {relay:?}"
        );
        relay
    }

    #[tokio::test]
    async fn a_lagging_attachment_resyncs_in_place_without_disconnecting() {
        let (pty, _pts) = pty_process::open().unwrap();
        let (_read, write) = pty.into_split();
        let tty = Tty::new(write, Scheme::Light, 3, 40);
        tty.output(b"opening").await;
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let trace_id = diagnostics::AttemptId::new();
        let trace = diagnostics::Trace::new(&paths, trace_id, "host");
        let activity = Mutex::new(Viewer {
            path: dir.path().join("viewer.json"),
            activity: ViewerActivity::default(),
            dirty: false,
            draft: input::Draft::default(),
        });
        let (host, mut viewer) = UnixStream::pair().unwrap();
        let lag = async {
            begin_viewer(&mut viewer, 3, 40).await;
            viewer_output(&mut viewer, b"opening").await;
            // Enter synchronized output before the burst, then leave it during
            // the skipped gap so resync must clear stale modes.
            tty.output(b"\x1b[?2026h\x1b[?1000h").await;
            // Exceed BACKLOG (2048) synchronously so relay cannot drain the
            // broadcast queue before lagging.
            for row in 0..2500 {
                tty.screen.output(format!("\r\nrow-{row:04}").as_bytes());
            }
            tty.output(b"\x1b[?1000l\x1b[?2026l\r\nrow-final").await;
            let output = viewer_output(&mut viewer, b"row-final").await;
            assert!(output.windows(8).any(|w| w == b"\x1b[?2026l"));
            assert!(!output.windows(8).any(|w| w == b"row-0000"));
            tty.output(b"\r\ncontinued").await;
            assert!(
                viewer_output(&mut viewer, b"continued")
                    .await
                    .ends_with(b"\r\ncontinued")
            );
            viewer.shutdown().await.unwrap();
        };
        let (result, ()) = tokio::join!(relay(host, &tty, &activity, Some(trace)), lag);
        result.unwrap();

        let log = std::fs::read_to_string(paths.home().join("viewer-diagnostics.jsonl")).unwrap();
        assert!(
            log.lines().any(|line| {
                let entry: serde_json::Value = serde_json::from_str(line).unwrap();
                entry["attempt_id"] == trace_id.to_string()
                    && entry["phase"] == "viewer_lagged"
                    && entry["detail"]["skipped"].as_u64().is_some_and(|n| n > 0)
            }),
            "expected viewer_lagged diagnostic event in {log}"
        );
    }

    #[tokio::test]
    async fn a_viewer_can_answer_a_tui_query_without_reporting_human_input() {
        let (pty, _pts) = pty_process::open().unwrap();
        let (_read, write) = pty.into_split();
        let tty = Tty::new(write, Scheme::Light, 24, 80);
        tty.screen.output(b"\x1b[?1049hSTART");
        let dir = tempfile::tempdir().unwrap();
        let activity = Mutex::new(Viewer {
            path: dir.path().join("viewer.json"),
            activity: ViewerActivity::default(),
            dirty: false,
            draft: input::Draft::default(),
        });
        let (host, mut viewer) = UnixStream::pair().unwrap();
        let view_only = async {
            begin_viewer(&mut viewer, 24, 80).await;
            viewer_output(&mut viewer, b"START").await;
            tty.screen.output(b"\x1b[6n");
            assert!(
                viewer_output(&mut viewer, b"\x1b[6n")
                    .await
                    .ends_with(b"\x1b[6n")
            );
            viewer
                // The emulator's cursor position report, split into frames.
                .write_all(b"\x01\0\x18\0P\x02\0\x02\x1b[\x02\0\x042;34")
                .await
                .unwrap();
            viewer.write_all(&[KEYS, 0, 1, b'R']).await.unwrap();
            viewer.shutdown().await.unwrap();
        };
        let _ = tokio::join!(relay(host, &tty, &activity, None), view_only);
        assert_eq!(Viewer::lock(&activity).activity.input_at, 0);

        let (host, mut viewer) = UnixStream::pair().unwrap();
        let with_input = async {
            begin_viewer(&mut viewer, 24, 80).await;
            viewer.write_all(&[KEYS, 0, 1, b'x']).await.unwrap();
            viewer.shutdown().await.unwrap();
        };
        let _ = tokio::join!(relay(host, &tty, &activity, None), with_input);
        assert_ne!(Viewer::lock(&activity).activity.input_at, 0);
    }

    #[test]
    fn an_attached_viewer_counts_as_attended_only_during_recent_human_activity() {
        let mut viewer = ViewerActivity {
            attached: true,
            detached_at: 10,
            input_at: 9,
            tty: None,
            draft: false,
        };
        assert_eq!(
            viewer.unattended_since(11),
            Some(10),
            "input from a previous attachment"
        );
        viewer.input_at = 12;
        assert_eq!(viewer.unattended_since(12 + VIEWER_IDLE_NS - 1), None);
        assert_eq!(
            viewer.unattended_since(12 + VIEWER_IDLE_NS),
            Some(12 + VIEWER_IDLE_NS)
        );
        assert_eq!(
            viewer.unattended_since(12 + VIEWER_IDLE_NS + 1),
            Some(12 + VIEWER_IDLE_NS)
        );
    }

    #[test]
    fn an_unregistered_owner_lock_counts_until_the_host_exits() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::new(home.path());
        assert!(running_ids(&paths).unwrap().is_empty());

        let id = EventId::new();
        let dir = directory(&paths, &id);
        std::fs::create_dir_all(&dir).unwrap();
        let owner = open_lock(&dir).unwrap();
        owner.try_lock().unwrap();

        let dead = directory(&paths, &EventId::new());
        std::fs::create_dir_all(&dead).unwrap();
        drop(open_lock(&dead).unwrap());
        for host in [&dir, &dead] {
            let drops = host.join("drops");
            std::fs::create_dir(&drops).unwrap();
            std::fs::write(drops.join("attachment"), b"payload").unwrap();
        }

        assert_eq!(running_ids(&paths).unwrap(), std::slice::from_ref(&id));
        prune_abandoned(&paths, Duration::ZERO).unwrap();
        assert!(dir.join("drops").join("attachment").is_file());
        assert!(!dead.exists());
        // Other tests can be forking while we run. Unlock explicitly so
        // a descriptor inherited briefly before exec cannot delay release.
        owner.unlock().unwrap();
        owner.lock_shared().unwrap();
        assert!(
            !running(&paths, &id).unwrap(),
            "concurrent readers are not a live owner"
        );
        owner.unlock().unwrap();
        assert!(running_ids(&paths).unwrap().is_empty());
    }

    #[tokio::test]
    async fn attach_takeover_displaces_the_attached_terminal_cleanly() -> anyhow::Result<()> {
        let bind = |pid| {
            crate::kernel_process::inspect(pid)
                .and_then(|process| crate::kernel_process::BoundProcess::capture(process.identity))
        };
        let dir = tempfile::tempdir()?;
        let daemon = DaemonIdentity::capture(std::os::unix::process::parent_id())?;
        let admission = Admission {
            paths: Paths::new(dir.path()),
            admitted: Mutex::new(daemon.process.clone()),
            daemon,
            tickets: Mutex::default(),
        };
        let ticket = |n: u8| {
            assert!(admission.grant(ViewTicket {
                peer: bind(std::process::id()).unwrap(),
                writable: true,
                nonce: hex::encode([n; 32]),
                attempt_id: None,
            }));
            [n; 32]
        };
        let (sink, _written) = PtyWriter::test_sink();
        let tty = Tty::new(sink, Scheme::Light, 24, 80);
        tty.screen.output(b"banner");
        let viewer = Mutex::new(Viewer {
            path: dir.path().join("viewer.json"),
            activity: ViewerActivity::default(),
            dirty: false,
            draft: input::Draft::default(),
        });
        let socket = dir.path().join("tty.sock");
        let listener = UnixListener::bind(&socket)?;
        let (one, two, three) = (ticket(1), ticket(2), ticket(3));
        let clients = async {
            // The first terminal attaches and holds the session, focused.
            let mut first = UnixStream::connect(&socket).await?;
            first.write_all(&one).await?;
            begin_viewer(&mut first, 24, 80).await;
            viewer_output(&mut first, b"banner").await;
            // A plain attach is refused, and closes as an older viewer does.
            let mut plain = UnixStream::connect(&socket).await?;
            plain.write_all(&two).await?;
            assert_eq!(plain.read_u8().await?, BUSY);
            drop(plain);
            // --takeover answers BUSY and is greeted as any viewer.
            let mut second = UnixStream::connect(&socket).await?;
            second.write_all(&three).await?;
            assert_eq!(second.read_u8().await?, BUSY);
            second.write_u8(TAKEOVER).await?;
            begin_viewer(&mut second, 30, 100).await;
            viewer_output(&mut second, b"banner").await;
            // The first is told, last, and closed.
            let mut rest = Vec::new();
            tokio::time::timeout(Duration::from_secs(3), first.read_to_end(&mut rest)).await??;
            assert!(rest.ends_with(TAKEN_OVER), "{rest:?}");
            // The new terminal types into the session.
            second.write_all(&[KEYS, 0, 2, b'h', b'i']).await?;
            anyhow::Ok(())
        };
        tokio::select! {
            served = serve(&listener, &tty, &viewer, &admission) => panic!("serve ended: {served:?}"),
            result = clients => result?,
        }
        assert!(Viewer::lock(&viewer).activity.attached);
        Ok(())
    }
}

#[cfg(test)]
mod relay_tests {
    use super::*;

    async fn test_pair() -> (UnixStream, UnixStream) {
        #[cfg(unix)]
        {
            UnixStream::pair().unwrap()
        }
        #[cfg(windows)]
        {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("relay.sock");
            let listener = UnixListener::bind(&sock).unwrap();
            let (server, client) = tokio::join!(listener.accept(), UnixStream::connect(&sock));
            (server.unwrap().0, client.unwrap())
        }
    }

    #[tokio::test]
    async fn relay_sends_initial_screen_resizes_and_forwards_keys() {
        let (sink, written) = PtyWriter::test_sink();
        let tty = Tty::new(sink, Scheme::Light, 24, 80);
        tty.screen.output(b"banner");
        let viewer = Mutex::new(Viewer {
            path: PathBuf::new(),
            activity: ViewerActivity::default(),
            dirty: false,
            draft: input::Draft::default(),
        });
        let (server, mut client) = test_pair().await;

        let client_task = async {
            assert_eq!(client.read_u8().await.unwrap(), ATTACHED_SHARED);
            let mut init = Vec::new();
            init.push(RESIZE);
            init.extend_from_slice(&30u16.to_be_bytes());
            init.extend_from_slice(&100u16.to_be_bytes());
            client.write_all(&init).await.unwrap();

            let mut initial = [0u8; 512];
            let mut got = Vec::new();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while tokio::time::Instant::now() < deadline {
                match tokio::time::timeout(Duration::from_millis(100), client.read(&mut initial))
                    .await
                {
                    Ok(Ok(n)) if n > 0 => {
                        got.extend_from_slice(&initial[..n]);
                        if got.windows(6).any(|w| w == b"banner") {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            assert!(
                got.windows(6).any(|w| w == b"banner"),
                "initial screen did not include banner: {got:?}"
            );

            let keys = b"hello";
            let mut frame = vec![KEYS];
            frame.extend_from_slice(&(keys.len() as u16).to_be_bytes());
            frame.extend_from_slice(keys);
            client.write_all(&frame).await.unwrap();

            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while tokio::time::Instant::now() < deadline {
                if written.lock().unwrap().as_slice() == keys {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(written.lock().unwrap().as_slice(), keys);
            drop(client);
        };

        let (res, ()) = tokio::join!(relay(server, &tty, &viewer, None), client_task);
        res.unwrap();
    }

    #[derive(Default)]
    struct RecordedCommand {
        args: Vec<String>,
        current_dir: Option<PathBuf>,
        envs: std::collections::BTreeMap<String, Option<String>>,
    }

    impl HostCommand for RecordedCommand {
        fn arg<S: AsRef<std::ffi::OsStr>>(mut self, arg: S) -> Self {
            self.args.push(arg.as_ref().to_string_lossy().into_owned());
            self
        }

        fn args<I, S>(mut self, args: I) -> Self
        where
            I: IntoIterator<Item = S>,
            S: AsRef<std::ffi::OsStr>,
        {
            for arg in args {
                self.args.push(arg.as_ref().to_string_lossy().into_owned());
            }
            self
        }

        fn current_dir<P: AsRef<Path>>(mut self, dir: P) -> Self {
            self.current_dir = Some(dir.as_ref().to_path_buf());
            self
        }

        fn env<K: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(
            mut self,
            key: K,
            val: V,
        ) -> Self {
            self.envs.insert(
                key.as_ref().to_string_lossy().into_owned(),
                Some(val.as_ref().to_string_lossy().into_owned()),
            );
            self
        }

        fn env_remove<K: AsRef<std::ffi::OsStr>>(mut self, key: K) -> Self {
            self.envs
                .insert(key.as_ref().to_string_lossy().into_owned(), None);
            self
        }
    }

    #[test]
    fn codex_tui_command_suppresses_update_prompt_and_canonicalizes_cd() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(".senate");
        std::fs::create_dir_all(&dir).unwrap();
        let canonical = codex_backend::canonical_plain_path(&dir);
        let model = HostedModel::default();
        let session = SessionCommand {
            program: Path::new("codex"),
            session_id: "thread-123",
            name: Some("reviewer"),
            resume: true,
            codex_remote: Some("unix:///tmp/codex.sock"),
            codex_lease: None,
            model: &model,
            review_mode: None,
            prompt_quiet: Duration::from_secs(1),
            test_owner: None,
        };
        let id = EventId::new();

        // Unix PTY path (socket remote, no bearer token override)
        let unix_cmd = configure_runtime_command(
            RecordedCommand::default(),
            &LaunchContext {
                runtime: HostedRuntime::Codex,
                cwd: &dir,
                session: &session,
                id: &id,
                dir: temp.path(),
                codex_override: None,
                scheme: Scheme::Dark,
            },
        )
        .unwrap();
        assert_eq!(
            unix_cmd.envs.get("COLORFGBG").and_then(Option::as_deref),
            Some("15;0")
        );
        let unix_trust = codex_backend::projects_trust_override(&dir);
        assert_eq!(
            unix_cmd.args,
            vec![
                "resume",
                "--remote",
                "unix:///tmp/codex.sock",
                "-c",
                "check_for_update_on_startup=false",
                "-c",
                &unix_trust,
                "--cd",
                &canonical.to_string_lossy(),
                "--",
                "thread-123",
            ]
        );

        // Windows ConPTY path (ws:// remote + bearer token env + verbatim \\?\ prefix stripped)
        let win_raw = Path::new(r"\\?\C:\Users\alice\.senate");
        let win_cmd = configure_runtime_command(
            RecordedCommand::default(),
            &LaunchContext {
                runtime: HostedRuntime::Codex,
                cwd: win_raw,
                session: &session,
                id: &id,
                dir: temp.path(),
                codex_override: Some(("ws://127.0.0.1:45700", "ws-secret")),
                scheme: Scheme::Light,
            },
        )
        .unwrap();
        assert_eq!(
            win_cmd.envs.get("COLORFGBG").and_then(Option::as_deref),
            Some("0;15")
        );
        let win_trust =
            codex_backend::projects_trust_override(Path::new(r"\\?\C:\Users\alice\.senate"));
        assert_eq!(
            win_cmd.args,
            vec![
                "resume",
                "--remote",
                "ws://127.0.0.1:45700",
                "--remote-auth-token-env",
                CODEX_WS_TOKEN_ENV,
                "-c",
                "check_for_update_on_startup=false",
                "-c",
                &win_trust,
                "--cd",
                r"C:\Users\alice\.senate",
                "--",
                "thread-123",
            ]
        );
        assert_eq!(
            win_cmd
                .envs
                .get(CODEX_WS_TOKEN_ENV)
                .and_then(Option::as_deref),
            Some("ws-secret")
        );
    }

    #[test]
    fn claude_workspace_trust_seeds_and_preserves_existing_claude_json() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join(".claude.json");
        let repo = dir.path().join("vellux");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            &config,
            r#"{"theme":"dark","projects":{"/existing":{"allowedTools":["Bash"]}}}"#,
        )
        .unwrap();

        ensure_claude_workspace_trusted_at(&config, &repo).unwrap();

        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(parsed["theme"], "dark");
        assert_eq!(parsed["projects"]["/existing"]["allowedTools"][0], "Bash");
        let canonical = std::fs::canonicalize(&repo).unwrap();
        assert_eq!(
            parsed["projects"][canonical.to_string_lossy().as_ref()]["hasTrustDialogAccepted"],
            true
        );
    }

    #[cfg(unix)]
    #[test]
    fn codex_tui_command_resolves_symlinked_cwd_for_cd() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real-proj");
        std::fs::create_dir_all(&real).unwrap();
        let link = temp.path().join("sym-proj");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let canonical = codex_backend::canonical_plain_path(&real);
        let model = HostedModel::default();
        let session = SessionCommand {
            program: Path::new("codex"),
            session_id: "thread-sym",
            name: None,
            resume: false,
            codex_remote: Some("unix:///tmp/codex.sock"),
            codex_lease: None,
            model: &model,
            review_mode: None,
            prompt_quiet: Duration::from_secs(1),
            test_owner: None,
        };
        let id = EventId::new();
        let cmd = configure_runtime_command(
            RecordedCommand::default(),
            &LaunchContext {
                runtime: HostedRuntime::Codex,
                cwd: &link,
                session: &session,
                id: &id,
                dir: temp.path(),
                codex_override: None,
                scheme: Scheme::Dark,
            },
        )
        .unwrap();
        let cd_pos = cmd.args.iter().position(|a| a == "--cd").unwrap();
        assert_eq!(cmd.args[cd_pos + 1], canonical.to_string_lossy());
    }

    /// Every review mode on every runtime, new and resumed: Claude and agy
    /// are told on their command line; Codex's terminal is told nothing (its
    /// app-server thread carries the mode), and no mode ever becomes a flag
    /// that skips review.
    #[test]
    fn a_review_mode_becomes_each_runtimes_own_flag() {
        use crate::review_mode::ReviewMode::{self, AcceptEdits, Auto, Manual, Plan};
        let temp = tempfile::tempdir().unwrap();
        let model = HostedModel::default();
        let id = EventId::new();
        let args = |runtime: HostedRuntime, review_mode: Option<ReviewMode>, resume: bool| {
            let session = SessionCommand {
                program: Path::new("tui"),
                // A restored agy is named by its conversation.
                session_id: "agy:0a1b2c3d-0000-4000-8000-000000000001",
                name: None,
                resume,
                codex_remote: Some("unix:///tmp/codex.sock"),
                codex_lease: None,
                model: &model,
                review_mode,
                prompt_quiet: Duration::from_secs(1),
                test_owner: None,
            };
            configure_runtime_command(
                RecordedCommand::default(),
                &LaunchContext {
                    runtime,
                    cwd: temp.path(),
                    session: &session,
                    id: &id,
                    dir: temp.path(),
                    codex_override: None,
                    scheme: Scheme::Dark,
                },
            )
            .unwrap()
            .args
        };
        let expected: [(HostedRuntime, ReviewMode, Option<&str>); 12] = [
            (HostedRuntime::Claude, Plan, Some("--permission-mode=plan")),
            (
                HostedRuntime::Claude,
                Manual,
                Some("--permission-mode=manual"),
            ),
            (
                HostedRuntime::Claude,
                AcceptEdits,
                Some("--permission-mode=acceptEdits"),
            ),
            (HostedRuntime::Claude, Auto, Some("--permission-mode=auto")),
            (HostedRuntime::Agy, Plan, Some("--mode=plan")),
            (HostedRuntime::Agy, Manual, None),
            (HostedRuntime::Agy, AcceptEdits, Some("--mode=accept-edits")),
            (HostedRuntime::Agy, Auto, Some("--mode=auto")),
            (HostedRuntime::Codex, Plan, None),
            (HostedRuntime::Codex, Manual, None),
            (HostedRuntime::Codex, AcceptEdits, None),
            (HostedRuntime::Codex, Auto, None),
        ];
        let is_mode_flag = |arg: &String| {
            arg.starts_with("--permission-mode")
                || arg.starts_with("--mode")
                || arg.starts_with("--approve")
                || arg.starts_with("--ask-for-approval")
                || arg.starts_with("--sandbox")
                || arg.starts_with("--dangerously")
                || arg == "-a"
                || arg == "-s"
        };
        for resume in [false, true] {
            for (runtime, mode, flag) in expected {
                let plain = args(runtime, None, resume);
                // Unset: no mode flag at all, the runtime keeps its default.
                assert!(!plain.iter().any(is_mode_flag), "{runtime:?}: {plain:?}");
                let with = args(runtime, Some(mode), resume);
                let added: Vec<&String> = with.iter().filter(|arg| !plain.contains(arg)).collect();
                assert_eq!(
                    added,
                    flag.iter().collect::<Vec<_>>(),
                    "{mode} on {runtime:?} (resume: {resume})"
                );
                assert_eq!(
                    with.iter().filter(|arg| is_mode_flag(arg)).count(),
                    usize::from(flag.is_some()),
                    "{with:?}"
                );
            }
        }
        // ACP's own `--permission-mode` is its profile's, never this.
        let acp = args(HostedRuntime::Acp, Some(Auto), false);
        assert!(!acp.iter().any(is_mode_flag), "{acp:?}");
    }

    #[test]
    fn strip_scheme_reports_removes_only_theme_notifications() {
        assert_eq!(strip_scheme_reports(b"\x1b[?997;2n"), b"");
        assert_eq!(strip_scheme_reports(b"a\x1b[?997;1nb\x1b[?997;2nc"), b"abc");
        assert_eq!(strip_scheme_reports(b"\x1b[Ahello"), b"\x1b[Ahello");
    }

    #[test]
    fn writer_lock_hands_off_when_unfocused_and_rejects_while_focused() {
        let lock = WriterLock::default();
        let app = lock.try_admit().expect("first client admitted");
        assert!(lock.is_writer(app));
        // While app is focused, a second client is refused (BUSY).
        assert!(lock.try_admit().is_none());

        // App loses focus -> releases write lock; terminal can now attach.
        assert!(!lock.on_focus(app, false));
        let term = lock
            .try_admit()
            .expect("terminal admitted after app unfocused");
        assert!(lock.is_writer(term));
        assert!(!lock.is_writer(app));

        // While terminal is focused, standby app's stray keys are dropped.
        assert_eq!(lock.ensure_writer(app), (false, false));

        // Terminal loses focus -> app regains focus and takes over cleanly.
        assert!(!lock.on_focus(term, false));
        assert!(lock.on_focus(app, true));
        assert!(lock.is_writer(app));
        assert!(!lock.is_writer(term));

        // App disconnects -> terminal is still connected so not the last client.
        assert!(!lock.release(app));
        // Typing in terminal reacquires write lock.
        assert_eq!(lock.ensure_writer(term), (true, true));
        // Terminal disconnects -> last client.
        assert!(lock.release(term));
    }

    #[test]
    fn a_takeover_evicts_the_focused_writer_for_good() {
        let lock = WriterLock::default();
        let first = lock.try_admit().expect("first client admitted");
        assert!(lock.try_admit().is_none());
        let (second, evicted) = lock.take_over();
        assert_eq!(evicted, Some(first));
        assert!(lock.is_writer(second) && lock.is_evicted(first));
        // The displaced terminal can neither type nor focus its way back.
        assert_eq!(lock.ensure_writer(first), (false, false));
        assert!(!lock.on_focus(first, true));
        assert!(lock.is_writer(second));
        // Its relay ends; the new writer is still attached.
        assert!(!lock.release(first));
        assert!(!lock.is_evicted(first));
        assert!(lock.release(second));
        // With nobody attached, a takeover is a plain attach.
        assert_eq!(lock.take_over().1, None);
    }
}
