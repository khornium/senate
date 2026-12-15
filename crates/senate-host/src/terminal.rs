//! Terminal emulation, keyboard, snapshots and prompt signals.
use serde::{Deserialize, Serialize};

pub mod emulation;
pub mod input;
pub mod keyboard;
pub mod keys;
pub mod prompt;
pub mod screen;
pub mod scroll;
mod vt;

/// An observation time shared by the host, hooks and daemon on this machine.
/// A host ID never survives a reboot, so different boots cannot mix times.
#[cfg(unix)]
pub fn observed_at() -> u64 {
    use rustix::time::{ClockId, clock_gettime};
    let now = clock_gettime(ClockId::Monotonic);
    (now.tv_sec as u64) * 1_000_000_000 + now.tv_nsec as u64
}

/// The performance counter is one system-wide monotonic clock on Windows.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn observed_at() -> u64 {
    use windows_sys::Win32::System::Performance::{
        QueryPerformanceCounter, QueryPerformanceFrequency,
    };
    let (mut count, mut frequency) = (0i64, 0i64);
    // SAFETY: two writable integers; both calls cannot fail on XP and later.
    unsafe {
        QueryPerformanceCounter(&mut count);
        QueryPerformanceFrequency(&mut frequency);
    }
    (i128::from(count) * 1_000_000_000 / i128::from(frequency.max(1))) as u64
}
/// What a hosted program says of itself: `OSC 7501` structured status, or
/// an `OSC 9;4` progress hint ([`emulation`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Program {
    Idle,
    Working,
    Done,
    /// Waiting on a person: a permission, a question, a login.
    Blocked,
    /// The turn ended in an error.
    Error,
}

/// A program's latest report, as the host keeps it and records it beside
/// its output marker. `at` is when the state was first reported, on
/// [`observed_at`]'s clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramReport {
    pub state: Program,
    pub at: u64,
}

use crate::pty::{PtyReader, PtyWriter};
use emulation::{Emulation, Scheme};
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::sync::broadcast;
/// The TUI's side of the PTY, shared by the output pump, which answers for
/// an absent viewer, and the relay of an attached one.
pub struct Tty {
    pub write: tokio::sync::Mutex<PtyWriter>,
    emulation: Mutex<Emulation>,
    output_gate: tokio::sync::Mutex<()>,
    pub attached: AtomicBool,
    /// The screen as watchers are shown it, at the PTY's size.
    pub screen: Arc<screen::Screen>,
    /// Someone looks for the attached terminal: it rings and flashes its
    /// title when requested.
    pub find: tokio::sync::Notify,
}

impl Tty {
    #[cfg(feature = "test-support")]
    pub async fn block_output(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.output_gate.lock().await
    }

    /// Subscribe between complete output batches, with a consistent screen,
    /// mode and keyboard snapshot. Rejoining after lag preserves scrollback.
    pub async fn join(
        &self,
        resync: bool,
    ) -> (
        screen::Mirror,
        broadcast::Receiver<screen::Change>,
        Vec<u8>,
        Vec<u8>,
    ) {
        let _gate = self.output_gate.lock().await;
        let mut emulation = self.emulation();
        let (mirror, output) = self.screen.join();
        let modes = if resync {
            emulation.resync()
        } else {
            emulation.attach()
        };
        (mirror, output, modes, emulation.keyboard_preamble())
    }

    /// Continuously drain PTY output, including when no viewer is attached.
    /// A slow startup observer cannot block terminal replies or screen updates.
    pub async fn drain(self: Arc<Self>, mut reader: PtyReader, feed: broadcast::Sender<Vec<u8>>) {
        let mut buf = [0; 8192];
        loop {
            let deadline = self.screen.output_deadline();
            let result = tokio::select! {
                biased;
                () = tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)), if deadline.is_some() => {
                    self.screen.flush_output();
                    continue;
                }
                result = reader.read(&mut buf) => result,
            };
            let Ok(n @ 1..) = result else {
                break;
            };
            // A TUI asks its terminal for its colours as it starts,
            // before anyone can have attached to answer.
            let display = self.process_output(&buf[..n], true).await;
            if !display.is_empty() {
                let _ = feed.send(display);
            }
        }
        self.screen.flush_output();
    }

    pub fn new(write: impl Into<PtyWriter>, scheme: Scheme, rows: u16, cols: u16) -> Self {
        Self {
            write: tokio::sync::Mutex::new(write.into()),
            emulation: Mutex::new(Emulation::new(scheme)),
            output_gate: tokio::sync::Mutex::new(()),
            attached: AtomicBool::new(false),
            screen: Arc::new(screen::Screen::new(rows, cols)),
            find: tokio::sync::Notify::new(),
        }
    }

    pub async fn output(&self, bytes: &[u8]) -> Vec<u8> {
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
    pub async fn resize(&self, rows: u16, cols: u16) -> anyhow::Result<()> {
        let write = self.write.lock().await;
        if self.screen.size() != (rows, cols) {
            write.resize(rows, cols)?;
            self.screen.resize(rows, cols);
        }
        Ok(())
    }

    /// Fit the PTY to what watchers last asked, whenever that may be due,
    /// as long as no viewer is attached: an attached viewer's size wins.
    pub async fn fit(&self) -> anyhow::Result<()> {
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
    pub async fn follow_appearance(&self) {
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

    pub fn emulation(&self) -> MutexGuard<'_, Emulation> {
        self.emulation
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}
