use super::vt::Vt;
use super::{Program, ProgramReport};
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::{Notify, broadcast};
/// The most a host is believed about its screen: a watcher reads the
/// length from the socket before the bytes.
pub const MAX_SCREEN: usize = 8 << 20;
/// Changes a watcher or attached viewer may fall behind by before it is
/// resynced from the host's screen snapshot instead.
pub const BACKLOG: usize = 2048;
const OUTPUT_BATCH_BYTES: usize = 32 * 1024;
const OUTPUT_BATCH_WINDOW: std::time::Duration = std::time::Duration::from_millis(6);
const HISTORY: usize = 512;
fn dimension(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN)
}

#[derive(Clone)]
pub enum Change {
    Size(u16, u16),
    Output(Arc<[u8]>),
}

/// The latest fit a watcher asked for, and which watcher asked.
#[derive(Clone, Copy)]
struct Fit {
    watcher: u64,
    rows: u16,
    cols: u16,
}

/// The session's screen as the host keeps it, and those watching it.
pub struct Screen {
    parser: Mutex<ScreenState>,
    changes: broadcast::Sender<Change>,
    fit: Mutex<Option<Fit>>,
    /// A new fit was asked for, or the viewer left: the latest applies.
    fit_due: Notify,
    watchers: AtomicU64,
    /// When the TUI last wrote anything ([`super::observed_at`]).
    pub started: u64,
    last_output: AtomicU64,
    pub viewed_at: AtomicU64,
    /// Counts what changes the screen: output and resizes.
    revision: AtomicU64,
    /// What the program last said of its state ([`super::emulation`]).
    program: Mutex<Option<ProgramReport>>,
}

struct ScreenState {
    vt: Vt,
    pending: Vec<u8>,
    until: Option<tokio::time::Instant>,
}

impl Screen {
    pub fn next_watcher(&self) -> u64 {
        self.watchers.fetch_add(1, Ordering::Relaxed)
    }

    pub fn new(rows: u16, cols: u16) -> Self {
        let started = super::observed_at();
        Self {
            parser: Mutex::new(ScreenState {
                vt: Vt::new(dimension(rows), dimension(cols), HISTORY),
                pending: Vec::new(),
                until: None,
            }),
            changes: broadcast::channel(BACKLOG).0,
            fit: Mutex::new(None),
            fit_due: Notify::new(),
            watchers: AtomicU64::new(0),
            started,
            last_output: AtomicU64::new(started),
            viewed_at: AtomicU64::new(0),
            revision: AtomicU64::new(0),
            program: Mutex::new(None),
        }
    }

    fn fit_slot(&self) -> MutexGuard<'_, Option<Fit>> {
        self.fit.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// The size the latest watcher still watching asked the session to
    /// be, rows then columns.
    pub fn wanted_fit(&self) -> Option<(u16, u16)> {
        self.fit_slot().map(|fit| (fit.rows, fit.cols))
    }

    /// Until a fit may be due: a watcher asked for one, or [`Self::refit`].
    pub async fn fit_due(&self) {
        self.fit_due.notified().await;
    }

    /// The latest fit applies again: the viewer that held the size left.
    pub fn refit(&self) {
        self.fit_due.notify_one();
    }

    /// The PTY's size as the screen is kept at, rows then columns.
    pub fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.parser().vt.screen().size();
        (rows.get(), cols.get())
    }

    /// `watcher` asks for the session to be `rows` × `cols`.
    pub fn ask_fit(&self, watcher: u64, rows: u16, cols: u16) {
        *self.fit_slot() = Some(Fit {
            watcher,
            rows,
            cols,
        });
        self.fit_due.notify_one();
    }

    /// `watcher` left: what it asked for no longer stands.
    pub fn forget_fit(&self, watcher: u64) {
        let mut slot = self.fit_slot();
        if slot.is_some_and(|fit| fit.watcher == watcher) {
            *slot = None;
        }
    }

    fn parser(&self) -> MutexGuard<'_, ScreenState> {
        self.parser
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn output(&self, bytes: &[u8]) {
        self.process_output(bytes, None);
    }

    pub fn process_output(&self, bytes: &[u8], now: Option<tokio::time::Instant>) {
        let mut parser = self.parser();
        parser.vt.process(bytes);
        self.revision.fetch_add(1, Ordering::AcqRel);
        self.last_output
            .store(super::observed_at(), Ordering::Release);
        if let Some(now) = now {
            if parser.until.is_some_and(|until| now < until) {
                parser.pending.extend_from_slice(bytes);
                if parser.pending.len() >= OUTPUT_BATCH_BYTES {
                    self.send_pending(&mut parser);
                }
                return;
            }
            parser.until = Some(now + OUTPUT_BATCH_WINDOW);
        }
        self.send_pending(&mut parser);
        let _ = self.changes.send(Change::Output(bytes.into()));
    }

    fn send_pending(&self, parser: &mut ScreenState) {
        if !parser.pending.is_empty() {
            let _ = self
                .changes
                .send(Change::Output(parser.pending.as_slice().into()));
            parser.pending.clear();
        }
    }

    pub fn output_deadline(&self) -> Option<tokio::time::Instant> {
        let parser = self.parser();
        parser.until.filter(|_| !parser.pending.is_empty())
    }

    pub fn flush_output(&self) {
        self.send_pending(&mut self.parser());
    }

    /// The PTY is `rows` × `cols` now.
    pub fn resize(&self, rows: u16, cols: u16) {
        let mut parser = self.parser();
        self.send_pending(&mut parser);
        parser.until = None;
        parser.vt.set_size(dimension(rows), dimension(cols));
        self.revision.fetch_add(1, Ordering::AcqRel);
        let _ = self.changes.send(Change::Size(rows, cols));
    }

    /// A number that changes whenever [`Self::rows`] may: the TUI wrote, or
    /// the screen was resized.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// What the program last said of its state, and since when.
    pub fn program(&self) -> Option<ProgramReport> {
        *self
            .program
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// The program reported `state`, or withdrew its report. A repeated
    /// state keeps the time it was first reported.
    pub fn report_program(&self, state: Option<Program>) {
        let mut slot = self
            .program
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if slot.map(|report| report.state) != state {
            *slot = state.map(|state| ProgramReport {
                state,
                at: super::observed_at(),
            });
        }
    }

    /// When the TUI last wrote anything.
    pub fn last_output(&self) -> u64 {
        self.last_output.load(Ordering::Acquire)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_last_output(&self, at: u64) {
        self.last_output.store(at, Ordering::Release);
    }

    /// Whether the program asked for application cursor keys, which
    /// changes what an arrow key sends ([`super::keys`]).
    #[cfg_attr(windows, allow(dead_code))]
    pub fn application_cursor(&self) -> bool {
        self.parser().vt.screen().application_cursor()
    }

    /// The text of each row of the screen, top to bottom. Kept in memory
    /// only, for [`super::prompt`].
    pub fn rows(&self) -> Vec<String> {
        let parser = self.parser();
        let (_, cols) = parser.vt.screen().size();
        parser.vt.screen().rows(0, cols.get()).collect()
    }

    /// The screen as it is, and every change after it.
    pub fn join(&self) -> (Mirror, broadcast::Receiver<Change>) {
        let mut parser = self.parser();
        self.send_pending(&mut parser);
        let mirror = Mirror {
            vt: Vt::from_screen(parser.vt.screen().clone(), parser.vt.autowrap()),
        };
        (mirror, self.changes.subscribe())
    }
}
/// One thing a host says to a watcher.
pub enum Frame {
    Size(u16, u16),
    Screen(Vec<u8>),
    Output(Vec<u8>),
}

/// Withhold a TUI's synchronized frame from the visible mirror until
/// its end, including when the watch socket splits either bracket. A
/// missing end cannot freeze the display or grow an unbounded buffer.
#[derive(Default)]
pub struct SyncFrames {
    partial: Vec<u8>,
    held: Vec<u8>,
    deadline: Option<tokio::time::Instant>,
}

impl SyncFrames {
    const MAX_BYTES: usize = 256 * 1024;
    const TIMEOUT: Duration = Duration::from_millis(150);

    pub fn deadline(&self) -> Option<tokio::time::Instant> {
        self.deadline
    }

    pub fn finish(&mut self, mirror: &mut Mirror) -> bool {
        self.deadline = None;
        if self.held.is_empty() {
            return false;
        }
        mirror.vt.process(&self.held);
        self.held.clear();
        true
    }

    pub fn apply(&mut self, mirror: &mut Mirror, frame: &Frame) -> bool {
        match frame {
            Frame::Output(bytes) => self.output(mirror, bytes),
            Frame::Screen(_) => {
                // The new snapshot supersedes bytes from the old stream.
                *self = Self::default();
                mirror.apply(frame);
                true
            }
            Frame::Size(..) => {
                self.finish(mirror);
                mirror.apply(frame);
                true
            }
        }
    }

    fn output(&mut self, mirror: &mut Mirror, bytes: &[u8]) -> bool {
        use super::emulation::{BEGIN_SYNC, END_SYNC};
        let mut prefix = std::mem::take(&mut self.partial);
        let data = if prefix.is_empty() {
            bytes
        } else {
            prefix.extend_from_slice(bytes);
            &prefix
        };
        let mut changed = false;
        let mut start = 0;
        let mut seek = 0;
        while let Some(offset) = data[seek..].iter().position(|&byte| byte == 0x1b) {
            let at = seek + offset;
            let rest = &data[at..];
            if rest.starts_with(BEGIN_SYNC) {
                changed |= self.write(mirror, &data[start..at]);
                self.deadline
                    .get_or_insert_with(|| tokio::time::Instant::now() + Self::TIMEOUT);
                start = at + BEGIN_SYNC.len();
                seek = start;
            } else if rest.starts_with(END_SYNC) {
                changed |= self.write(mirror, &data[start..at]);
                changed |= self.finish(mirror);
                start = at + END_SYNC.len();
                seek = start;
            } else if BEGIN_SYNC.starts_with(rest) || END_SYNC.starts_with(rest) {
                self.partial.extend_from_slice(rest);
                return changed | self.write(mirror, &data[start..at]);
            } else {
                seek = at + 1;
            }
        }
        changed | self.write(mirror, &data[start..])
    }

    fn write(&mut self, mirror: &mut Mirror, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return false;
        }
        if self.deadline.is_some() && bytes.len() <= Self::MAX_BYTES - self.held.len() {
            self.held.extend_from_slice(bytes);
            return false;
        }
        self.finish(mirror);
        mirror.vt.process(bytes);
        true
    }
}

/// A watcher's copy of a session's screen, at the session's own size.
pub struct Mirror {
    vt: Vt,
}

impl Default for Mirror {
    fn default() -> Self {
        Self {
            vt: Vt::new(dimension(24), dimension(80), HISTORY),
        }
    }
}

impl Mirror {
    pub fn screen(&self) -> &vt100::Screen {
        self.vt.screen()
    }

    pub fn live(&mut self) -> bool {
        self.scroll(-isize::MAX)
    }

    pub fn scroll(&mut self, rows: isize) -> bool {
        let screen = self.vt.screen_mut();
        !screen.alternate_screen() && super::scroll::move_by(screen, rows)
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        self.vt.set_size(dimension(rows), dimension(cols));
    }

    pub fn output(&mut self, bytes: &[u8]) {
        self.live();
        self.vt.process(bytes);
    }

    /// The main screen of `screen`, to be read or replayed from.
    fn primary(screen: &vt100::Screen) -> Vt {
        let mut primary = Vt::from_screen(screen.clone(), true);
        if screen.alternate_screen() {
            primary.process(b"\x1b[?47l");
        }
        primary
    }

    /// Paint a real terminal once. Lines go through the terminal's main
    /// screen so that its ordinary history holds them, even when the TUI
    /// currently shows its alternate screen.
    pub fn attach_snapshot(&self) -> Vec<u8> {
        let screen = self.screen();
        let mut primary = Self::primary(screen);
        let live = primary.screen().contents_formatted();
        let history = primary.screen_mut();
        let (rows, cols) = history.size();
        let mut output = b"\x1b[0m\x1b[9999;1H".to_vec();
        let mut offset = history.scrollback_len();
        while offset > 0 {
            history.set_scrollback(offset);
            let count = offset.min(usize::from(rows.get()));
            for row in history.rows(0, cols.get()).take(count) {
                output.extend_from_slice(row.as_bytes());
                output.extend_from_slice(b"\r\n");
            }
            offset -= count;
        }
        // The separator and last history row have already moved up one
        // line. Push them entirely into scrollback before painting live.
        for _ in 1..rows.get() {
            output.extend_from_slice(b"\r\n");
        }
        output.extend_from_slice(live.as_bytes());
        if screen.alternate_screen() {
            output.extend_from_slice(b"\x1b[?1049h");
            output.extend_from_slice(screen.contents_formatted().as_bytes());
        }
        // Reporting modes are replayed separately by Emulation. The keypad
        // and cursor modes come from the screen emulator.
        self.append_terminal_modes(&mut output);
        output
    }

    /// Repaint the live viewport after a viewer lagged behind the output
    /// stream, without replaying scrollback into the terminal's history.
    pub fn resync_snapshot(&self) -> Vec<u8> {
        let screen = self.screen();
        let mut output = b"\x1b[?1049;1047;47l\x1b[?6l\x1b[r\x1b[?7h\x1b[0m".to_vec();
        if screen.alternate_screen() {
            output.extend_from_slice(b"\x1b[?1049h");
        }
        output.extend_from_slice(screen.contents_formatted().as_bytes());
        output.extend_from_slice(if screen.hide_cursor() {
            b"\x1b[?25l"
        } else {
            b"\x1b[?25h"
        });
        self.append_terminal_modes(&mut output);
        output
    }

    fn append_terminal_modes(&self, output: &mut Vec<u8>) {
        let screen = self.screen();
        output.extend_from_slice(if screen.application_keypad() {
            b"\x1b="
        } else {
            b"\x1b>"
        });
        output.extend_from_slice(if screen.application_cursor() {
            b"\x1b[?1h"
        } else {
            b"\x1b[?1l"
        });
        let style = match screen.cursor_style() {
            vt100::CursorStyle::Default => 0,
            vt100::CursorStyle::BlinkBlock => 1,
            vt100::CursorStyle::SteadyBlock => 2,
            vt100::CursorStyle::BlinkUnderline => 3,
            vt100::CursorStyle::SteadyUnderline => 4,
            vt100::CursorStyle::BlinkVerticalBar => 5,
            vt100::CursorStyle::SteadyVerticalBar => 6,
        };
        output.extend_from_slice(format!("\x1b[{style} q").as_bytes());
        output.extend_from_slice(self.vt.modes_formatted());
    }

    /// The screen as escape codes, and additional modes tracked by the parser.
    pub fn snapshot(&self) -> Vec<u8> {
        let mut bytes = self.screen_snapshot();
        bytes.extend_from_slice(self.vt.modes_formatted());
        bytes
    }

    fn screen_snapshot(&self) -> Vec<u8> {
        // Room for the modes after the screen.
        const MAX: usize = MAX_SCREEN - 16;
        let screen = self.screen();
        let state = screen.state_formatted();
        if screen.alternate_screen() {
            let primary = Self {
                vt: Self::primary(screen),
            };
            let mut bytes = primary.screen_snapshot();
            let alternate = [b"\x1b[?1049h", state.as_bytes()].concat();
            if bytes.len() + alternate.len() <= MAX {
                bytes.extend_from_slice(&alternate);
                return bytes;
            }
            return alternate;
        }
        if screen.scrollback_len() > 0 {
            // Replay history through the ordinary screen frame so older viewers
            // still get the same visible screen. The final snapshot restores
            // exact live contents, cursor and attributes.
            let mut capture = String::new();
            let _ = screen.write_contents_formatted_basic(
                &mut capture,
                vt100::capture::BasicFormattedCaptureRange::Full(&mut Default::default()),
            );
            let mut bytes = capture.replace('\n', "\r\n").into_bytes();
            if bytes.len() + state.len() <= MAX {
                bytes.extend_from_slice(state.as_bytes());
                return bytes;
            }
        }
        state.into_bytes()
    }

    /// The session's size, rows then columns.
    pub fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.vt.screen().size();
        (rows.get(), cols.get())
    }

    /// Take in what the host said.
    pub fn apply(&mut self, frame: &Frame) {
        match frame {
            Frame::Size(rows, cols) => self.resize(*rows, *cols),
            Frame::Screen(state) => {
                // Forget what was shown: the screen starts from this.
                let (rows, cols) = self.vt.screen().size();
                self.vt = Vt::new(rows, cols, HISTORY);
                self.vt.process(state);
            }
            Frame::Output(bytes) => self.output(bytes),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn batching_preserves_a_burst_that_overflows_the_unbatched_queue() {
        let batched = Screen::new(24, 80);
        let unbatched = Screen::new(24, 80);
        let (_, mut batched_rx) = batched.join();
        let (_, mut unbatched_rx) = unbatched.join();
        let now = tokio::time::Instant::now();
        let chunk = b"12345678";

        batched.process_output(chunk, Some(now));
        let Ok(Change::Output(first)) = batched_rx.try_recv() else {
            panic!("the first frame must be sent immediately");
        };
        assert_eq!(&*first, chunk);
        unbatched.output(chunk);
        for _ in 0..BACKLOG * 4 {
            batched.process_output(chunk, Some(now));
            unbatched.output(chunk);
        }
        assert!(matches!(
            unbatched_rx.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        for _ in 0..2 {
            let Ok(Change::Output(frame)) = batched_rx.try_recv() else {
                panic!("the size threshold must flush without waiting");
            };
            assert_eq!(&*frame, chunk.repeat(OUTPUT_BATCH_BYTES / chunk.len()));
        }
        assert!(matches!(
            batched_rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert_eq!(batched.rows(), unbatched.rows());
    }

    #[test]
    fn pending_output_precedes_resize_and_is_included_once_in_a_snapshot() {
        let screen = Screen::new(4, 20);
        let (_, mut old) = screen.join();
        let now = tokio::time::Instant::now();
        screen.process_output(b"first", Some(now));
        screen.process_output(b" second", Some(now));
        assert_eq!(screen.output_deadline(), Some(now + OUTPUT_BATCH_WINDOW));
        let (snapshot, mut fresh) = screen.join();
        assert!(snapshot.vt.screen().contents().contains("first second"));
        assert!(matches!(old.try_recv(), Ok(Change::Output(frame)) if &*frame == b"first"));
        assert!(matches!(old.try_recv(), Ok(Change::Output(frame)) if &*frame == b" second"));
        screen.process_output(b" third", Some(now));
        screen.resize(5, 21);
        assert!(matches!(fresh.try_recv(), Ok(Change::Output(frame)) if &*frame == b" third"));
        assert!(matches!(fresh.try_recv(), Ok(Change::Size(5, 21))));
        assert_eq!(screen.output_deadline(), None);
    }
}
