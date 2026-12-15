//! Looking at hosted terminals: one, read-only, or all of them in a grid.
//!
//! Both are the same viewer. Each terminal shown is one watch of its host
//! (`super::watch`): the viewer holds that session's screen at the
//! session's own size and paints as much of it as the tile has room for.
//! A watch carries no input to its host. The message composer uses a
//! separate operator request path.
//!
//! # What a tile shows
//!
//! In the grid, each tile asks its session's host to fit the session to
//! the tile (`super::watch`'s fit), whenever the tile's size changes, so
//! the TUI repaints to fill it. The host does so only while nobody is
//! attached: an attached session keeps its viewer's size, and its tile
//! shows a part of the screen, its left edge and the rows that end at the
//! last line with anything on it (or the cursor's line), since a TUI keeps
//! its prompt and its newest output at the bottom. `senate attach
//! --read-only` asks for no fit: it only looks at the one session.
//!
//! # The grid
//!
//! `senate watch` lays the sessions out in as even a grid as the
//! terminal has room for, each tile at least [`MIN_TILE_COLS`] columns
//! and [`MIN_TILE_ROWS`] rows; when they do not all fit, in pages. Each
//! tile has a header naming its session; a paused or ended one is dimmed.
//! The list of sessions is asked for again every couple of seconds, so
//! sessions come and go as they start and stop.
//!
//! | key | does |
//! | --- | --- |
//! | `/`, Ctrl-P | find a session by name (`finder`) |
//! | arrows, `h` `j` `k` `l` | move to another tile; a count first repeats it (`3j`) |
//! | `gg`, `G` | the first tile, the last; with a count, that tile (`5G`) |
//! | `H` `L`, `[` `]`, PgUp / PgDn | the page before, the page after |
//! | `n`, `N` | the next, the previous tile the last find matches |
//! | Enter, `i` | message the focused senator in Chat |
//! | `o`, or Enter in Terminal | attach to the focused terminal |
//! | 1, 2, d | allow once, allow for the session, or deny a pending Chat approval |
//! | drag, y | copy displayed text, or copy the last raw Chat reply with y |
//! | Enter, `a`, `x` in the Inbox | read an open proposal whole, approve or reject the revision shown (`proposal`) |
//! | Ctrl-K | open or collapse the Secretary composer |
//! | `?` | the keys |
//! | `q`, Ctrl-] | leave |
//!
//! Every key is the viewer's: nothing typed in the grid or the finder
//! reaches a session.
//!
//! `senate attach --read-only` is the one tile, full screen, under one
//! status line. The wheel scrolls main-screen history in the focused tile;
//! Ctrl-] leaves a read-only attach.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::scroll::{self, Mouse};
use super::terminal::{RESET_DISPLAY, RawTerminal, Signals, split_input};
use super::watch::{Mirror, SyncFrames, Watch};
use crate::paths::Paths;

mod brief;
mod conference;
mod control;
mod finder;
mod footer;
pub mod governance;
mod header;
mod proposal;
mod secretary;
mod selection;
mod sidebar;
mod timeline;
use brief::Governance;
use conference::Conferences;
pub use control::remote_request;
use control::{Action, Prompt};
use secretary::Secretary;
pub use secretary::{
    SecretaryBridge, SecretaryCall, SecretaryContext, SecretaryOptions, SecretaryPrompt,
    SecretaryThread, SecretaryUpdate, SenatorTarget,
};
use senate_core::conference::ConferenceState;
use senate_core::{ConferenceDetail, ConferenceId, ConferenceList, Locale};
pub use sidebar::{
    Band, FOCUS_FLOOR, FOCUS_MOST, FOCUS_WINDOW, Headline, Touch, checkpoint_lines, headline,
    summary_line, working_set,
};
use sidebar::{Item, Sidebar};
use timeline::{TimelineSource, TimelineState, TimelineStatus, paint_timeline};
mod relist;
mod widths;
use finder::{Edit, Finder};
use widths::Widths;

/// The least a tile is given, its header row included.
pub const MIN_TILE_COLS: u16 = 40;
pub const MIN_TILE_ROWS: u16 = 10;
/// How often the grid refreshes its briefs, inbox and conferences. Which
/// sessions there are it asks when the daemon says they changed
/// ([`relist`]).
const REFRESH: Duration = Duration::from_secs(2);
/// A note may run over several rows of its tile.
fn wrapped(note: &str, width: usize) -> Vec<String> {
    textwrap::wrap(note, width.max(1))
        .into_iter()
        .map(std::borrow::Cow::into_owned)
        .collect()
}

/// The least time between two paints: a busy session repaints often.
const FRAME: Duration = Duration::from_millis(40);
/// How long one paint may take before the keys are looked at again.
const STUCK: Duration = Duration::from_millis(250);

/// A session state as the viewer presents it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Running,
    Working,
    Idle,
    Sleep(crate::ipc::Hibernation),
    Paused,
    Stopped,
}

impl State {
    fn dim(self) -> bool {
        matches!(self, Self::Paused | Self::Stopped | Self::Sleep(_))
    }

    pub fn label(self, locale: Locale) -> &'static str {
        match self {
            Self::Running => locale.pick("运行中", "running"),
            Self::Working => locale.pick("工作中", "working"),
            Self::Idle => locale.pick("空闲", "idle"),
            Self::Sleep(phase) => phase.label(locale),
            Self::Paused => locale.pick("已暂停", "paused"),
            Self::Stopped => locale.pick("已停止", "stopped"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approval {
    Request { id: String, summary: String },
    Hosted(crate::ipc::HostedPrompt),
}

impl Approval {
    pub fn is_answerable(&self) -> bool {
        match self {
            Self::Request { .. } => true,
            Self::Hosted(p) => !p.screen && p.notice_id.is_some(),
        }
    }

    pub fn is_screen_only(&self) -> bool {
        matches!(self, Self::Hosted(p) if p.screen)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Session {
    pub attention_tier: crate::ipc::AttentionTier,
    pub attention_since: Option<i64>,
    /// What tells this session from every other.
    pub key: String,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The name a command takes for it: its alias, else its senator name.
    pub alias: String,
    /// What the header says of its identity: name, runtime, optional model.
    pub title: String,
    /// The host's attach socket (`tty`).
    pub tty: PathBuf,
    pub state: State,
    pub committee: String,
    pub primary: String,
    pub runtime: String,
    pub chair: bool,
    pub secretary: bool,
    pub pinned: bool,
    pub approval: Option<Approval>,
    /// A running host currently has an interactive viewer.
    pub attached: bool,
}

impl Session {
    /// The host's watch socket, beside its attach socket.
    fn watch_socket(&self) -> PathBuf {
        self.tty.with_file_name(super::watch::SOCKET)
    }
}

/// What a tile has of its session.
#[derive(Default)]
struct Shown {
    received: bool,
    mirror: Option<Mirror>,
    /// Why there is nothing to show, or nothing more.
    note: Option<String>,
}

struct Tile {
    session: Session,
    working_since: Cell<Option<Instant>>,
    shown: Arc<Mutex<Shown>>,
    timeline: Arc<Mutex<TimelineState>>,
    timeline_task: Mutex<Option<JoinHandle<()>>>,
    /// The size this tile asks its session to be fitted to, rows then
    /// columns; `None` for a tile that asks for no fit (a read-only attach).
    fit: Option<tokio::sync::watch::Sender<Option<(u16, u16)>>>,
    watching: JoinHandle<()>,
    viewed: Arc<Notify>,
}

impl Drop for Tile {
    fn drop(&mut self) {
        self.watching.abort();
        if let Some(task) = self
            .timeline_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            task.abort();
        }
    }
}

fn timeline_state(state: &Mutex<TimelineState>) -> MutexGuard<'_, TimelineState> {
    state.lock().unwrap_or_else(|error| error.into_inner())
}

fn shown(shown: &Mutex<Shown>) -> MutexGuard<'_, Shown> {
    shown.lock().unwrap_or_else(|error| error.into_inner())
}

/// What to say when a host has no watch socket: it was started by a build
/// from before sessions could be watched.
pub fn cannot_watch(alias: &str) -> String {
    format!(
        "this session's terminal host was started before sessions could be watched; \
         restart it with `senate session stop {alias}` then `senate session resume {alias}`"
    )
}

/// Where a tile's screen comes from.
#[derive(Clone)]
enum ScreenSource {
    /// The host's own watch socket, on this machine.
    Host,
    /// A paired machine.
    Paired(crate::remote::Client),
    /// This machine's daemon (its socket), which relays the screen from
    /// the machine of its cluster that runs the session.
    Daemon(PathBuf),
}

impl ScreenSource {
    fn is_host(&self) -> bool {
        matches!(self, Self::Host)
    }
}

impl Tile {
    /// Watch `session`; a tile that `fits` asks for its session to be
    /// fitted to it ([`Tile::fit_to`]).
    fn open(
        session: Session,
        changed: Arc<Notify>,
        fits: bool,
        locale: Locale,
        source: ScreenSource,
    ) -> Self {
        let explicit_watch = !fits;
        let chat_only = source.is_host() && session.tty.as_os_str().is_empty();
        let fits = fits && source.is_host() && !chat_only;
        let session_id = session.key.clone();
        let shown_ = Arc::new(Mutex::new(Shown::default()));
        let (fit, mut wanted) = tokio::sync::watch::channel(None);
        let viewed = Arc::new(Notify::new());
        let watching = tokio::spawn({
            let viewed = viewed.clone();
            let state = shown_.clone();
            let socket = session.watch_socket();
            let alias = session.alias.clone();
            let dim = session.state.dim();
            async move {
                if chat_only {
                    shown(&state).note =
                        Some(locale.pick("仅支持对话", "Chat-only session").into());
                    changed.notify_one();
                    return;
                }
                if dim {
                    // Paused or stopped: no terminal to watch until it is resumed.
                    shown(&state).note = Some(if !source.is_host() {
                        "not running on the target machine".into()
                    } else {
                        // Paused or stopped: one verb brings it back.
                        locale.pick("已停止 · r 恢复", "Stopped · r resume").into()
                    });
                    changed.notify_one();
                    return;
                }
                let link = match &source {
                    ScreenSource::Paired(client) => match client.watch_screen(session_id).await {
                        Ok((stream, receipts)) => Watch::remote_viewer(stream, receipts).await,
                        Err(error) => Err(error),
                    },
                    ScreenSource::Daemon(socket) => {
                        match crate::ipc::IpcClient::connect(socket, Duration::from_secs(2)).await {
                            Ok(client) => {
                                match client.session_terminal(session_id, false, true).await {
                                    Ok(stream) => Watch::stream_viewer(stream, true).await,
                                    Err(error) => Err(error.into()),
                                }
                            }
                            Err(error) => Err(error.into()),
                        }
                    }
                    ScreenSource::Host => Watch::open(&socket, explicit_watch).await,
                };
                let note = match link {
                    Ok(mut watch) => {
                        // Kept as long as the watch: dropping it ends it.
                        let mut fitter = watch.fitter();
                        let fitting = async {
                            loop {
                                tokio::select! {
                                    _ = viewed.notified() => {
                                        if let Some(fitter) = fitter.as_mut() && fitter.viewed().await.is_err() {
                                            std::future::pending::<()>().await;
                                        }
                                        continue;
                                    }
                                    Ok(()) = wanted.changed() => {}
                                }
                                let size = *wanted.borrow_and_update();
                                if let (Some(fitter), Some((rows, cols))) = (fitter.as_mut(), size)
                                    && fitter.fit(rows, cols).await.is_err()
                                {
                                    // The host is gone; the reading says so.
                                    std::future::pending::<()>().await;
                                }
                            }
                        };
                        let reading = async {
                            let mut sync = SyncFrames::default();
                            loop {
                                let next = watch.next();
                                tokio::pin!(next);
                                let result = if let Some(deadline) = sync.deadline() {
                                    tokio::select! {
                                        result = &mut next => result,
                                        _ = tokio::time::sleep_until(deadline) => {
                                            if let Some(mirror) = shown(&state).mirror.as_mut()
                                                && sync.finish(mirror)
                                            {
                                                changed.notify_one();
                                            }
                                            // Keep the in-flight frame read: cancelling
                                            // it could discard a partially read packet.
                                            next.await
                                        }
                                    }
                                } else {
                                    next.await
                                };
                                match result {
                                    Ok(Some(frame)) => {
                                        let mut state = shown(&state);
                                        let mirror =
                                            state.mirror.get_or_insert_with(Mirror::default);
                                        if sync.apply(mirror, &frame) {
                                            state.received |=
                                                !matches!(frame, super::watch::Frame::Size(..));
                                            changed.notify_one();
                                        }
                                    }
                                    Ok(None) => break "the session ended".to_owned(),
                                    Err(error) => break format!("the watch broke: {error:#}"),
                                }
                            }
                        };
                        tokio::select! {
                            note = reading => note,
                            () = fitting => unreachable!("fitting never ends"),
                        }
                    }
                    Err(_)
                        if source.is_host()
                            && !socket.exists()
                            && socket.with_file_name("tty").exists() =>
                    {
                        cannot_watch(&alias)
                    }
                    Err(error) => format!("{error:#}"),
                };
                shown(&state).note = Some(note);
                changed.notify_one();
            }
        });
        Self {
            session,
            shown: shown_,
            timeline: Arc::new(Mutex::new(TimelineState::default())),
            timeline_task: Mutex::new(None),
            working_since: Cell::new(None),
            fit: fits.then_some(fit),
            watching,
            viewed,
        }
    }

    fn ensure_timeline(&self, source: Option<&TimelineSource>, changed: &Arc<Notify>) {
        let Some(source) = source else {
            return;
        };
        let mut slot = self.timeline_task.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return;
        }
        *slot = Some(timeline::spawn_watch(
            source.clone(),
            self.session.key.clone(),
            !self.session.state.dim(),
            self.timeline.clone(),
            changed.clone(),
        ));
    }

    /// Ask for the session to be fitted to `rows` × `cols`, when this tile
    /// fits and that is not what it asked for last.
    fn fit_to(&self, rows: u16, cols: u16) {
        if let Some(fit) = &self.fit
            && rows > 0
            && cols > 0
        {
            fit.send_if_modified(|asked| {
                let changed = *asked != Some((rows, cols));
                *asked = Some((rows, cols));
                changed
            });
        }
    }
}

// ----- layout ----------------------------------------------------------------

/// A grid for `count` sessions on a terminal `rows` × `cols`, one row kept
/// for the status line: how many tiles across and down a page.
fn grid(count: usize, rows: u16, cols: u16) -> (u16, u16) {
    let most_across = (cols / MIN_TILE_COLS).max(1);
    let most_down = (rows.saturating_sub(1) / MIN_TILE_ROWS).max(1);
    let count = u16::try_from(count.max(1)).unwrap_or(u16::MAX);
    // As square as it gets: across first, since terminals are wide.
    let mut across = 1;
    while across < most_across && across * across < count {
        across += 1;
    }
    let down = count.div_ceil(across).clamp(1, most_down);
    (across, down)
}

/// Where tile `slot` of a page holding `on_page` sessions is: its top-left
/// corner (0-based) and size. An incomplete row distributes the terminal's
/// width across the tiles present in that row instead of leaving empty cells
/// to their right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rect {
    row: u16,
    col: u16,
    rows: u16,
    cols: u16,
}

fn row_span(r: u16, down: u16, rows: u16) -> (u16, u16) {
    let usable_rows = rows.saturating_sub(1);
    let tile_rows = usable_rows / down;
    let height = if r + 1 == down {
        usable_rows - r * tile_rows
    } else {
        tile_rows
    };
    (r * tile_rows, height)
}

fn rect(slot: u16, on_page: u16, across: u16, down: u16, rows: u16, cols: u16) -> Rect {
    let (r, c) = (slot / across, slot % across);
    let in_row = on_page.saturating_sub(r * across).clamp(1, across);
    let tile_cols = cols / in_row;
    let (row, height) = row_span(r, down, rows);
    Rect {
        row,
        col: c * tile_cols,
        // The last column in the row and the last row take what the division left over.
        rows: height,
        cols: if c + 1 == in_row {
            cols - c * tile_cols
        } else {
            tile_cols
        },
    }
}

// ----- painting --------------------------------------------------------------

#[cfg(test)]
fn paint_width(text: &str) -> usize {
    Widths::WIDEST.of(text)
}

/// `text` cut or padded to at most `width` columns on either terminal.
fn fit(text: &str, width: usize) -> String {
    fit_with(text, width, Widths::WIDEST)
}

/// `text` cut or padded to `width` columns according to the terminal's
/// measured glyph `widths`.
fn fit_with(text: &str, width: usize, widths: Widths) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        if ch.is_control() {
            continue;
        }
        let w = widths.of(ch.encode_utf8(&mut [0; 4]));
        if used + w > width || (w == 0 && used == 0) {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.extend(std::iter::repeat_n(' ', width - used));
    out
}

fn truncate_ellipsis(text: &str, max_width: usize, widths: Widths) -> String {
    if max_width == 0 {
        return String::new();
    }
    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
    if widths.of(&clean) <= max_width {
        return clean;
    }
    let ellipsis = if widths.of("…") <= max_width {
        "…"
    } else {
        "."
    };
    let target = max_width - widths.of(ellipsis);
    let mut out = String::new();
    let mut used = 0;
    for ch in clean.chars() {
        let w = widths.of(ch.encode_utf8(&mut [0; 4]));
        if used + w > target {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push_str(ellipsis);
    out
}

fn at(out: &mut String, row: u16, col: u16) {
    let _ = write!(out, "\x1b[{};{}H", row + 1, col + 1);
}

/// Erase cells without advancing the cursor or wrapping at the right edge.
fn erase(out: &mut String, cols: u16) {
    if cols != 0 {
        let _ = write!(out, "\x1b[{cols}X");
    }
}

fn color(out: &mut String, color: vt100::Color, foreground: bool) {
    let base = if foreground { 38 } else { 48 };
    match color {
        // Each cell style starts with SGR 0, which restores the viewer defaults.
        vt100::Color::Default => {}
        vt100::Color::Idx(n) => {
            let _ = write!(out, ";{base};5;{n}");
        }
        vt100::Color::Rgb(r, g, b) => {
            let _ = write!(out, ";{base};2;{r};{g};{b}");
        }
    }
}

/// The first screen row a body of `rows` rows shows: the rows that end at
/// the last line with anything on it, or the cursor's.
fn top_row(screen: &vt100::Screen, rows: u16) -> u16 {
    let (height, width) = screen.size();
    if screen.scrollback() != 0 {
        return 0;
    }
    let last_written = screen
        .rows(0, width.get())
        .enumerate()
        .filter(|(_, text)| !text.trim().is_empty())
        .map(|(row, _)| u16::try_from(row).unwrap_or(u16::MAX))
        .last()
        .unwrap_or(0);
    let last = last_written.max(screen.cursor_position().0);
    (last + 1)
        .saturating_sub(rows)
        .min(height.get().saturating_sub(rows))
}

/// Hit testing uses the exact rectangles and button columns painted on screen.
struct TileHit {
    key: String,
    area: Rect,
    body: Rect,
    buttons: Vec<(Rect, Key)>,
}

/// A frame is made of positioned, non-overlapping row regions. Compare
/// the rendered bytes of each region, so wide glyph clipping and styling
/// are identical in full and incremental paints.
#[derive(Default)]
struct Frame {
    size: (u16, u16),
    regions: Vec<((u16, u16), String)>,
    viewed: Vec<Arc<Notify>>,
    cursor: Option<(u16, u16)>,
    /// The regions from this one on are painted over the others (the
    /// finder, the help): repainted whenever one before them is.
    overlay: Option<usize>,
    /// Earliest spinner transition among the painted tiles.
    next_header_tick: Option<Instant>,
    tiles: Vec<TileHit>,
    modal: Option<Rect>,
    highlight: String,
}

impl Frame {
    fn region(&mut self, row: u16, col: u16) -> &mut String {
        let index = self.regions.len();
        self.regions.push(((row, col), String::new()));
        &mut self.regions[index].1
    }

    fn changes(&self, previous: Option<&Self>, recover: bool) -> String {
        let comparable = previous.filter(|prev| {
            self.size == prev.size
                && self
                    .regions
                    .iter()
                    .map(|(at, _)| at)
                    .eq(prev.regions.iter().map(|(at, _)| at))
        });
        let mut out = String::new();
        if recover || (previous.is_some() && comparable.is_none()) {
            out.push_str("\x1b[2J");
        }
        if self.cursor.is_none() && previous.is_none_or(|prev| prev.cursor.is_some()) {
            out.push_str("\x1b[?25l");
        }
        // A shorter or cleared highlight must restore the cells it covered.
        let comparable = comparable.filter(|prev| prev.highlight == self.highlight);
        let mut repainted = false;
        for (index, &((row, col), ref bytes)) in self.regions.iter().enumerate() {
            let over = repainted && self.overlay.is_some_and(|first| index >= first);
            if !over && comparable.is_some_and(|prev| prev.regions[index].1 == *bytes) {
                continue;
            }
            repainted = true;
            at(&mut out, row, col);
            out.push_str(bytes);
        }
        if repainted {
            out.push_str(&self.highlight);
        }
        if let Some((row, col)) = self.cursor
            && (!out.is_empty() || previous.is_none_or(|prev| prev.cursor != self.cursor))
        {
            at(&mut out, row, col);
            if previous.is_none_or(|prev| prev.cursor.is_none()) {
                out.push_str("\x1b[?25h");
            }
        }
        out
    }
}

/// Paint `rows` × `cols` of `screen` from its row `top`, left edge, at
/// (`row`, `col`), each glyph as wide as this terminal draws it
/// ([`Widths`]). Returns where the session's cursor is in the terminal,
/// when it is shown and inside what was painted.
fn paint_screen(
    frame: &mut Frame,
    screen: &vt100::Screen,
    area: Rect,
    top: u16,
    dim: bool,
    widths: Widths,
) -> Option<(u16, u16)> {
    let reset = if dim { "\x1b[0;2m" } else { "\x1b[0m" };
    for line in 0..area.rows {
        let out = frame.region(area.row + line, area.col);
        out.push_str(reset);
        erase(out, area.cols);
        let mut current = None;
        let mut col = 0;
        let mut remaining = usize::from(area.cols);
        while col < area.cols && remaining != 0 {
            let cell = screen.cell(top + line, col);
            let wide = cell.is_some_and(vt100::Cell::is_wide);
            let step = if wide { 2 } else { 1 };
            let width = cell
                .filter(|cell| cell.has_contents())
                .map_or(1, |cell| widths.of(cell.contents()).max(usize::from(step)));
            match cell {
                // A wide character cut by the tile's edge, or the half of
                // one that starts left of it: a blank.
                Some(cell)
                    if cell.has_contents()
                        && !cell.is_wide_continuation()
                        && width <= remaining =>
                {
                    let attrs = (
                        cell.fgcolor(),
                        cell.bgcolor(),
                        cell.bold(),
                        cell.dim() || dim,
                        cell.italic(),
                        cell.underline(),
                        cell.inverse(),
                    );
                    if current != Some(attrs) {
                        out.push_str("\x1b[0");
                        for (on, code) in [
                            (attrs.2, ";1"),
                            (attrs.3, ";2"),
                            (attrs.4, ";3"),
                            (attrs.5, ";4"),
                            (attrs.6, ";7"),
                        ] {
                            if on {
                                out.push_str(code);
                            }
                        }
                        color(out, attrs.0, true);
                        color(out, attrs.1, false);
                        out.push('m');
                        current = Some(attrs);
                    }
                    out.push_str(cell.contents());
                    col += step;
                    remaining -= width;
                }
                Some(cell) if !cell.has_contents() && !cell.is_wide_continuation() => {
                    // An empty cell still has a background.
                    let attrs = (
                        vt100::Color::Default,
                        cell.bgcolor(),
                        false,
                        dim,
                        false,
                        false,
                        cell.inverse(),
                    );
                    if current != Some(attrs) {
                        out.push_str("\x1b[0");
                        if dim {
                            out.push_str(";2");
                        }
                        if attrs.6 {
                            out.push_str(";7");
                        }
                        color(out, attrs.1, false);
                        out.push('m');
                        current = Some(attrs);
                    }
                    out.push(' ');
                    col += 1;
                    remaining -= 1;
                }
                _ => {
                    if current.is_some() {
                        out.push_str(reset);
                        current = None;
                    }
                    out.push(' ');
                    col += 1;
                    remaining -= 1;
                }
            }
        }
        out.push_str("\x1b[0m");
    }
    let (cursor_row, cursor_col) = screen.cursor_position();
    (screen.scrollback() == 0
        && !screen.hide_cursor()
        && cursor_row >= top
        && cursor_row - top < area.rows
        && cursor_col < area.cols)
        .then(|| (area.row + cursor_row - top, area.col + cursor_col))
}

/// Paint lines of plain text into `area`, the rest of it blank.
fn paint_note(frame: &mut Frame, area: Rect, note: &str) {
    let lines = wrapped(note, usize::from(area.cols));
    for line in 0..area.rows {
        let out = frame.region(area.row + line, area.col);
        let text = lines.get(usize::from(line)).map_or("", String::as_str);
        out.push_str("\x1b[0;2m");
        erase(out, area.cols);
        out.push_str(&fit(text, usize::from(area.cols)));
        out.push_str("\x1b[0m");
    }
}

/// Paint one tile: its header, then its Chat or Terminal body.
/// `behind`: under the finder or the help, so dimmed.
/// What every tile of one frame is painted with.
#[derive(Clone, Copy)]
struct TilePaint<'a> {
    mode: Mode,
    person: Option<&'a str>,
    widths: Widths,
    render_mode: RenderMode,
    locale: Locale,
    timeline_source: Option<&'a TimelineSource>,
    changed: &'a Arc<Notify>,
    now: Instant,
}

fn paint_tile(
    frame: &mut Frame,
    tile: &Tile,
    area: Rect,
    focused: bool,
    behind: bool,
    gutter: bool,
    paint: TilePaint<'_>,
) -> Option<(u16, u16)> {
    let TilePaint {
        person,
        widths,
        render_mode,
        locale,
        timeline_source,
        changed,
        now,
        ..
    } = paint;
    if area.rows == 0 || area.cols == 0 {
        return None;
    }
    let state = shown(&tile.shown);
    if render_mode == RenderMode::Chat {
        tile.ensure_timeline(timeline_source, changed);
    }
    let mut timeline = timeline_state(&tile.timeline);
    let chat = render_mode == RenderMode::Chat;
    let dim = tile.session.state.dim() || (!chat && state.note.is_some()) || behind || !focused;
    let mark_viewed = !tile.session.state.dim() && !behind;
    let top_rule = area.row > 0 && area.rows >= 3;
    let header_row = if top_rule {
        let sep = frame.region(area.row, area.col);
        sep.push_str("\x1b[0;2m");
        let rule_w = widths.of("─").max(1);
        let repeat = usize::from(area.cols) / rule_w;
        sep.push_str(&"─".repeat(repeat));
        let remainder = usize::from(area.cols).saturating_sub(repeat * rule_w);
        if remainder > 0 {
            erase(sep, u16::try_from(remainder).unwrap_or(0));
        }
        sep.push_str("\x1b[0m");
        area.row + 1
    } else {
        area.row
    };
    let spinner = header::paint(
        frame,
        tile,
        header::HeaderLine {
            position: (header_row, area.col),
            cols: area.cols,
            focused,
            dim,
            timeline_working: timeline.status == TimelineStatus::Available && timeline.working,
            scrolled: if chat { timeline.scroll_from_bottom } else { 0 },
        },
        locale,
        widths,
        now,
    );
    let mut body = Rect {
        row: header_row + 1,
        rows: area.rows.saturating_sub(1 + u16::from(top_rule)),
        // A blank column keeps this tile's text apart from the next one's.
        cols: area.cols.saturating_sub(u16::from(gutter)).max(1),
        ..area
    };
    if body.cols < area.cols {
        for line in 0..body.rows {
            let gutter = frame.region(body.row + line, area.col + body.cols);
            gutter.push_str("\x1b[0m");
            erase(gutter, 1);
        }
    }
    let mut hit = TileHit {
        key: tile.session.key.clone(),
        area,
        body,
        buttons: Vec::new(),
    };
    if chat
        && !tile.session.state.dim()
        && body.rows >= 3
        && let Some(approval) = &tile.session.approval
    {
        body.rows -= control::paint_card(frame, &mut hit, &tile.session, approval, dim, &paint);
    }
    frame.tiles.push(hit);
    if chat {
        match timeline.status {
            TimelineStatus::Available if !timeline.items.is_empty() => {
                if state.received && mark_viewed && body.rows > 0 {
                    frame.viewed.push(tile.viewed.clone());
                }
                paint_timeline(
                    frame,
                    &mut timeline,
                    body,
                    timeline::TimelineLook {
                        dim,
                        locale,
                        widths,
                        spinner,
                        labels: timeline::Labels::new(&tile.session, person, locale),
                    },
                );
            }
            TimelineStatus::Loading if timeline_source.is_some() => paint_note(
                frame,
                body,
                locale.pick("加载对话中…", "Loading conversation…"),
            ),
            _ => {
                let note = if tile.session.tty.as_os_str().is_empty() {
                    locale.pick("等待消息…", "Waiting for messages…")
                } else {
                    locale.pick(
                        "等待消息…（按 [t] 切换终端）",
                        "Waiting for messages… (press [t] for raw terminal)",
                    )
                };
                paint_note(frame, body, note);
            }
        }
        return None;
    }
    tile.fit_to(body.rows, body.cols);
    paint_terminal(frame, tile, &state, body, dim, widths)
}

fn paint_terminal(
    frame: &mut Frame,
    tile: &Tile,
    state: &Shown,
    body: Rect,
    dim: bool,
    widths: Widths,
) -> Option<(u16, u16)> {
    match (&state.mirror, &state.note) {
        (Some(mirror), None) => {
            let screen = mirror.screen();
            if state.received && !dim && body.rows > 0 {
                frame.viewed.push(tile.viewed.clone());
            }
            paint_screen(frame, screen, body, top_row(screen, body.rows), dim, widths)
        }
        (_, note) => {
            paint_note(frame, body, note.as_deref().unwrap_or("connecting…"));
            None
        }
    }
}

// ----- keys ------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Trigger {
    Enter,
    LetterO,
    KittyEnter,
    Finder,
    Overlay,
}

impl Trigger {
    fn name(self) -> &'static str {
        match self {
            Self::Enter => "enter",
            Self::LetterO => "o",
            Self::KittyEnter => "kitty_enter",
            Self::Finder => "finder",
            Self::Overlay => "overlay",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CsiClass {
    Kitty,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Key {
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Scroll(isize),
    Click {
        row: u16,
        col: u16,
    },
    Typing,
    Pane,
    Sidebar,
    Secretary,
    SecretaryOverlay,
    OverlayTask(usize),
    All,
    Approve,
    Restore,
    Stop,
    Yes,
    Deny,
    Open(Trigger),
    Message,
    UnknownCsi(CsiClass),
    /// `/`, Ctrl-P: open the finder.
    Find,
    /// `?`.
    Help,
    /// `g` (twice: the first tile).
    G,
    /// `G`: the last tile.
    Last,
    /// `n`, `N`: the next, the previous match of the last find.
    Next,
    Prev,
    /// A digit of a count.
    Digit(u8),
    /// `t`: toggle between reflowed timeline and raw PTY terminal view.
    ToggleView,
    /// `e`: expand or collapse grouped tool calls in timeline view.
    ToggleTools,
    /// `q`: leaves the viewer.
    Quit,
    /// Ctrl-]: leaves either.
    Detach,
}

/// Alt+1 through Alt+9 in legacy and Kitty keyboard encodings.
fn alt_task(key: &[u8]) -> Option<usize> {
    let digit = match key {
        [0x1b, digit] => *digit,
        [0x1b, b'[', a, b, b';', b'3', b'u']
        | [0x1b, b'[', a, b, b';', b'3', b':', b'1' | b'2', b'u']
            if a.is_ascii_digit() && b.is_ascii_digit() =>
        {
            (a - b'0') * 10 + b - b'0'
        }
        _ => return None,
    };
    (b'1'..=b'9')
        .contains(&digit)
        .then(|| usize::from(digit - b'1'))
}

/// The keys in `pending`, leaving behind only the start of one that may
/// still be arriving. Anything that is no key of the viewer is dropped.
#[cfg(test)]
fn keys(pending: &mut Vec<u8>) -> Vec<Key> {
    decode_keys(pending, None)
}

/// The keys in `pending`, up to and including [`Key::Find`]: what follows
/// it is the finder's, so it is left in `pending`.
fn decode_keys(pending: &mut Vec<u8>, unknown: Option<Key>) -> Vec<Key> {
    let mut out = Vec::new();
    // The detach key ends everything, wherever it stands.
    let (before, detach) = split_input(pending);
    let mut at = 0;
    while at < before {
        let rest = &pending[at..before];
        match scroll::mouse(rest) {
            Mouse::Button { .. } if unknown.is_some() && !detach => break,
            Mouse::Button { len, .. } => {
                at += len;
                continue;
            }
            Mouse::Report { len, scroll } => {
                if scroll != 0 {
                    out.push(Key::Scroll(scroll));
                }
                at += len;
                continue;
            }
            Mouse::Incomplete if !detach => break,
            _ => {}
        }
        const KITTY_ENTER: &[&[u8]] = &[b"\x1b[13u", b"\x1b[13;1u", b"\x1b[13;1:1u"];
        if let Some(key) = KITTY_ENTER.iter().find(|key| rest.starts_with(key)) {
            out.push(Key::Open(Trigger::KittyEnter));
            at += key.len();
            if unknown.is_some() {
                break;
            }
            continue;
        }
        if !detach && KITTY_ENTER.iter().any(|key| key.starts_with(rest)) {
            break;
        }
        // A shortcut on a non-Latin layout is read by its US-layout key,
        // and stands for the whole sequence that was typed.
        let layout = rest
            .strip_prefix(b"\x1b[")
            .and_then(|tail| tail.iter().position(|b| (0x40..=0x7e).contains(b)))
            .and_then(|end| Some((super::keyboard::base_layout_key(&rest[..end + 3])?, end + 3)));
        let (rest, typed) = match &layout {
            Some((key, typed)) => (key.as_slice(), Some(*typed)),
            None => (rest, None),
        };
        let (key, len) = match rest {
            // Ctrl-C, in raw mode a plain byte.
            [b'q' | 0x03, ..] => (Some(Key::Quit), 1),
            [b'\r' | b'\n', ..] => (Some(Key::Open(Trigger::Enter)), 1),
            [b'o', ..] => (Some(Key::Open(Trigger::LetterO)), 1),
            [b'i', ..] => (Some(Key::Message), 1),
            [b'\t', ..] => (Some(Key::Pane), 1),
            [b'b', ..] => (Some(Key::Sidebar), 1),
            [b't', ..] => (Some(Key::ToggleView), 1),
            [b'e', ..] => (Some(Key::ToggleTools), 1),
            [0x0b, ..] => (Some(Key::SecretaryOverlay), 1),
            [0x1b, b'[', b'1', b'0', b'7', b';', b'5', b'u', ..] => {
                (Some(Key::SecretaryOverlay), 8)
            }
            [
                0x1b,
                b'[',
                b'1',
                b'0',
                b'7',
                b';',
                b'5',
                b':',
                b'1',
                b'u',
                ..,
            ] => (Some(Key::SecretaryOverlay), 10),
            [b's', ..] => (Some(Key::Secretary), 1),
            [b'A', ..] => (Some(Key::All), 1),
            [b'a', ..] => (Some(Key::Approve), 1),
            [b'r', ..] => (Some(Key::Restore), 1),
            [b'x', ..] => (Some(Key::Stop), 1),
            [b'y', ..] => (Some(Key::Yes), 1),
            [b'd', ..] => (Some(Key::Deny), 1),
            [b'h', ..] => (Some(Key::Left), 1),
            [b'l', ..] => (Some(Key::Right), 1),
            [b'k', ..] => (Some(Key::Up), 1),
            [b'j', ..] => (Some(Key::Down), 1),
            [b'H' | b'[', ..] => (Some(Key::PageUp), 1),
            [b'L' | b']', ..] => (Some(Key::PageDown), 1),
            [b'/' | 0x10, ..] => (Some(Key::Find), 1),
            [b'?', ..] => (Some(Key::Help), 1),
            [b'g', ..] => (Some(Key::G), 1),
            [b'G', ..] => (Some(Key::Last), 1),
            [b'n', ..] => (Some(Key::Next), 1),
            [b'N', ..] => (Some(Key::Prev), 1),
            [d @ b'0'..=b'9', ..] => (Some(Key::Digit(d - b'0')), 1),
            [0x1b, b'[', b'1', b'1', b'2', b';', b'5', b'u', ..] => (Some(Key::Find), 8),
            [0x1b, b'[' | b'O', b'A', ..] => (Some(Key::Up), 3),
            [0x1b, b'[' | b'O', b'B', ..] => (Some(Key::Down), 3),
            [0x1b, b'[' | b'O', b'C', ..] => (Some(Key::Right), 3),
            [0x1b, b'[' | b'O', b'D', ..] => (Some(Key::Left), 3),
            [0x1b, b'[', b'5', b'~', ..] => (Some(Key::PageUp), 4),
            [0x1b, b'[', b'6', b'~', ..] => (Some(Key::PageDown), 4),
            // The start of one of those, still arriving.
            [0x1b] | [0x1b, b'[' | b'O'] | [0x1b, b'[', b'5' | b'6'] if !detach => break,
            // A paste is no key, whatever it holds: skipped to its end.
            [0x1b, b'[', b'2', b'0', b'0', b'~', ..] => {
                match rest.windows(6).position(|w| w == b"\x1b[201~") {
                    Some(end) => (unknown, end + 6),
                    None if !detach => break,
                    None => (unknown, rest.len()),
                }
            }
            // Any other sequence is skipped whole, so none of its bytes
            // reads as a key of its own.
            [0x1b, b'[', tail @ ..] => match tail.iter().position(|b| (0x40..=0x7e).contains(b)) {
                Some(end) => {
                    let class = if tail[end] == b'u' {
                        CsiClass::Kitty
                    } else {
                        CsiClass::Other
                    };
                    let len = end + 3;
                    let key = alt_task(&rest[..len]).map(Key::OverlayTask);
                    (key.or(unknown.map(|_| Key::UnknownCsi(class))), len)
                }
                None if !detach => break,
                None => (unknown, rest.len()),
            },
            [0x1b, b'O', _, ..] => (unknown, 3),
            [0x1b, _, ..] => (alt_task(&rest[..2]).map(Key::OverlayTask).or(unknown), 2),
            _ => (unknown, 1),
        };
        let len = typed.unwrap_or(len);
        out.extend(key);
        at += len;
        if matches!(
            key,
            Some(Key::Find | Key::SecretaryOverlay | Key::OverlayTask(_))
        ) || (unknown.is_some() && matches!(key, Some(Key::Message | Key::Open(Trigger::Enter))))
        {
            break;
        }
    }
    if detach {
        out.push(Key::Detach);
        pending.clear();
    } else {
        pending.drain(..at);
    }
    out
}

// ----- the viewer ------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// `senate attach --read-only`: show one session.
    One,
    /// `senate watch`.
    Grid,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum RenderMode {
    /// Reflowed structured conversation timeline filling the full pane width.
    #[default]
    Chat,
    /// Raw PTY terminal mirror.
    Terminal,
}

/// Edge used for the messaging panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OverlayAnchor {
    #[default]
    Left,
    Right,
}

/// Options for a Watch viewer, including the placement of its message overlay.
#[derive(Default)]
pub struct WatchOptions {
    secretary: SecretaryOptions,
    overlay_anchor: OverlayAnchor,
}

impl From<SecretaryOptions> for WatchOptions {
    fn from(secretary: SecretaryOptions) -> Self {
        secretary.with_overlay_anchor(OverlayAnchor::default())
    }
}

impl SecretaryOptions {
    pub fn with_overlay_anchor(self, overlay_anchor: OverlayAnchor) -> WatchOptions {
        WatchOptions {
            secretary: self,
            overlay_anchor,
        }
    }
}

fn person_handle(person: &str) -> String {
    let bare = person
        .trim_matches(['[', ']'])
        .trim_start_matches("senator::");
    format!("senator::{bare}")
}

struct Viewer {
    remote: Option<crate::remote::Client>,
    /// Screens come through this machine's daemon (its socket): a session
    /// another machine of its cluster runs.
    daemon_screens: Option<PathBuf>,
    timeline_source: Option<TimelineSource>,
    mode: Mode,
    render_mode: RenderMode,
    sidebar: Sidebar,
    /// The Brief and Inbox panes ([`brief`]).
    gov: Governance,
    conferences: Conferences,
    secretary: Secretary,
    overlay_anchor: OverlayAnchor,
    secretary_peek: bool,
    locale: Locale,
    person: Option<String>,
    displayed: Option<Frame>,
    selection: Option<selection::Selection>,
    clipboard: selection::Clipboard,
    prompt: Option<Prompt>,
    notice: Option<String>,
    tiles: Vec<Tile>,
    focus: usize,
    changed: Arc<Notify>,
    /// The finder, while it is open.
    finder: Option<Finder>,
    /// The help, while it is shown.
    help: bool,
    /// A count typed before a key (`3j`).
    count: Option<usize>,
    /// Time of the first `g`: it zooms immediately, and a quick second `g` jumps.
    last_g: Option<std::time::Instant>,
    /// What the finder last found by: `n` and `N` find by it again.
    last_find: String,
    /// How wide this terminal draws the glyphs terminals disagree on.
    widths: Widths,
    attach_failure: Option<(super::diagnostics::AttemptId, &'static str)>,
    unknown_csi: [u32; 2],
}

/// The most a count is taken to be.
const MOST_COUNT: usize = 9999;

impl Viewer {
    fn new(mode: Mode, remote: Option<crate::remote::Client>) -> Self {
        let timeline_source = remote.clone().map(TimelineSource::Remote);
        Self {
            remote,
            daemon_screens: None,
            timeline_source,
            mode,
            render_mode: RenderMode::Chat,
            sidebar: Sidebar::default(),
            gov: Governance::default(),
            conferences: Conferences::default(),
            secretary: Secretary::default(),
            overlay_anchor: OverlayAnchor::default(),
            secretary_peek: false,
            locale: Locale::En,
            person: None,
            displayed: None,
            selection: None,
            clipboard: Default::default(),
            prompt: None,
            notice: None,
            tiles: Vec::new(),
            focus: 0,
            changed: Arc::new(Notify::new()),
            finder: None,
            help: false,
            count: None,
            last_g: None,
            last_find: String::new(),
            widths: Widths::WIDEST,
            attach_failure: None,
            unknown_csi: [0; 2],
        }
    }

    fn configure_identity(&mut self, paths: &Paths) {
        self.locale = crate::BridgeConfig::locale_at(&paths.config());
        self.person = crate::BridgeConfig::load(&paths.config())
            .ok()
            .map(|config| person_handle(config.person.as_ref()));
    }

    fn configure_secretary(&mut self, options: impl Into<WatchOptions>) {
        let WatchOptions {
            secretary: options,
            overlay_anchor,
        } = options.into();
        self.overlay_anchor = overlay_anchor;
        self.secretary.bridge = options.bridge;
        self.secretary_peek = options.secretary_peek;
        if let Some(prompt) = options.initial_secretary_prompt {
            self.secretary.seed(
                prompt,
                self.tiles.get(self.focus).map(|tile| &tile.session),
                self.locale,
            );
        }
    }

    fn sidebar_width(&self, cols: u16) -> u16 {
        if self.mode == Mode::Grid {
            self.sidebar.width(cols)
        } else {
            0
        }
    }

    fn overlay_panel(&self, rows: u16, cols: u16) -> Rect {
        secretary::panel((rows, cols), self.sidebar_width(cols), self.overlay_anchor)
    }

    fn open_secretary(&mut self) {
        let session = if self.conferences.room.is_some() {
            None
        } else {
            self.tiles.get(self.focus).map(|tile| &tile.session)
        };
        self.secretary.open(session);
    }

    fn find_groups(&self) -> BTreeMap<&str, usize> {
        let mut groups = BTreeMap::new();
        for (i, t) in self.tiles.iter().enumerate().filter(|(_, t)| {
            !t.session.pinned
                && !t.session.committee.is_empty()
                && !self.conferences.ephemeral(&t.session)
        }) {
            let first = groups.entry(t.session.committee.as_str()).or_insert(i);
            if self.tiles[*first].session.state == State::Stopped {
                *first = i;
            }
        }
        groups
    }

    fn titles(&self) -> Vec<&str> {
        let mut titles: Vec<_> = self
            .tiles
            .iter()
            .map(|t| t.session.title.as_str())
            .collect();
        titles.extend(self.find_groups().keys().copied());
        titles
    }

    fn find_tier(&self, idx: usize) -> u8 {
        match self.tiles.get(idx) {
            Some(t) => match t.session.state {
                State::Working => 0,
                State::Running => 1,
                State::Idle => 2,
                State::Paused | State::Sleep(_) => 3,
                State::Stopped => 4,
            },
            None => 2,
        }
    }

    fn finder_dimmed(&self, total: usize) -> Vec<bool> {
        (0..total)
            .map(|i| self.tiles.get(i).is_some_and(|t| t.session.state.dim()))
            .collect()
    }

    /// Matching senators in the current committee first, followed by the
    /// rest of the results in live-session and fuzzy-match order.
    fn found(&self) -> Vec<(usize, finder::Match)> {
        let query = self.finder.as_ref().map_or("", |f| f.query.as_str());
        let committee = self
            .tiles
            .get(self.focus)
            .map(|t| &t.session)
            .filter(|session| {
                !session.pinned
                    && !session.committee.is_empty()
                    && self.conferences.room.is_none()
                    && !self.conferences.ephemeral(session)
            })
            .map(|session| session.committee.as_str());
        let mut ranked = finder::rank(query, self.titles());
        ranked.sort_by_key(|&(idx, ref m)| {
            let local =
                self.tiles.get(idx).map(|t| &t.session).filter(|session| {
                    !session.pinned && Some(session.committee.as_str()) == committee
                });
            let priority = match local {
                Some(session) if session.chair => 0,
                Some(_) => 1,
                None => 2,
            };
            let attention = local.map(|s| s.attention_tier.sort_key(s.attention_since));
            let tier = self.find_tier(idx);
            (
                priority,
                attention,
                tier >= 3,
                std::cmp::Reverse(m.score),
                tier,
                idx,
            )
        });
        ranked
    }

    /// The next tile after the focus (or before it, `back`), round the end,
    /// that the last find matches.
    fn find_again(&self, back: bool) -> Option<usize> {
        let n = self.tiles.len();
        if self.last_find.trim().is_empty() || n == 0 {
            return None;
        }
        (1..=n)
            .map(|step| {
                if back {
                    (self.focus + n * step - step) % n
                } else {
                    (self.focus + step) % n
                }
            })
            .find(|&at| finder::fuzzy(&self.last_find, &self.tiles[at].session.title).is_some())
    }

    /// The keys in `pending`, on a terminal `rows` × `cols`: whether the
    /// screen changes, and whether the viewer is left. Every key is the
    /// viewer's own; none is sent anywhere.
    fn input(&mut self, pending: &mut Vec<u8>, rows: u16, cols: u16) -> (bool, Option<Left>) {
        let mut dirty = self.clipboard.clear_notice();
        if split_input(pending).1 {
            pending.clear();
            return (false, Some(Left::Quit));
        }
        if pending == b"\x1b" && self.selection.take().is_some() {
            pending.clear();
            return (true, None);
        }
        if !self.secretary.expanded && self.prompt.is_some() && pending == b"\x1b" {
            self.prompt = None;
            pending.clear();
            return (true, None);
        }
        // Esc or Backspace in the Proposal reader: back to the Inbox list.
        if !self.secretary.expanded
            && self.prompt.is_none()
            && self.finder.is_none()
            && !self.help
            && self.gov.reader.is_some()
            && matches!(pending.as_slice(), b"\x1b" | b"\x7f" | b"\x08")
            && self.pane(cols) == Some(brief::Pane::Inbox)
        {
            pending.clear();
            self.gov.clear_flash();
            self.reader_escape();
            return (true, None);
        }
        loop {
            if let Mouse::Button {
                len,
                event,
                row,
                col,
            } = scroll::mouse(pending)
            {
                pending.drain(..len);
                if !self.secretary.pasting && !self.finder.as_ref().is_some_and(|f| f.pasting) {
                    dirty = true;
                    if let Some(click) = self.mouse(event, (row, col), rows, cols)
                        && let Some(left) = self.key(click, rows, cols, &mut dirty)
                    {
                        return (dirty, Some(left));
                    }
                }
                continue;
            }
            if pending.is_empty() {
                return (dirty, None);
            }
            if matches!(scroll::mouse(pending), Mouse::Incomplete) && pending != b"\x1b" {
                return (dirty, None);
            }
            if self.secretary.expanded || self.finder.is_some() {
                dirty |= self.selection.take().is_some();
            }
            if self.secretary.expanded {
                let panel = self.overlay_panel(rows, cols);
                let (changed, leave) =
                    self.secretary
                        .input(pending, panel, self.locale, self.widths);
                dirty |= changed;
                if self.mode == Mode::One && matches!(leave, Some(Left::Attach(..))) {
                    self.secretary.expanded = true;
                    self.secretary.set_error(
                        self.locale
                            .pick(
                                "请用 senate attach 连接终端。",
                                "Use senate attach to open the terminal.",
                            )
                            .into(),
                    );
                    return (true, None);
                }
                if leave.is_none() && matches!(scroll::mouse(pending), Mouse::Button { .. }) {
                    continue;
                }
                if leave.is_some() || self.secretary.expanded {
                    return (dirty, leave);
                }
                continue;
            }
            if self.mode == Mode::Grid
                && let Some(finder) = self.finder.as_mut()
            {
                let ctrl_k = matches!(
                    pending.as_slice(),
                    b"\x0b" | b"\x1b[107;5u" | b"\x1b[107;5:1u"
                );
                let edits = finder.keys(pending);
                if ctrl_k && edits == [Edit::Up] {
                    self.open_secretary();
                    return (true, None);
                }
                for edit in edits {
                    dirty = true;
                    if let Some(left) = self.edit(edit) {
                        return (dirty, Some(left));
                    }
                }
                if self.finder.is_some() && !matches!(scroll::mouse(pending), Mouse::Button { .. })
                {
                    return (dirty, None);
                }
                // Closed: the rest is the grid's.
                continue;
            }
            let keys = decode_keys(pending, Some(Key::Typing));
            if keys.is_empty() && !matches!(scroll::mouse(pending), Mouse::Button { .. }) {
                return (dirty, None);
            }
            for key in keys {
                if key == Key::Yes
                    && self.render_mode == RenderMode::Chat
                    && self.prompt.is_none()
                    && !self.help
                {
                    self.copy_reply(rows, cols);
                    dirty = true;
                    continue;
                }
                dirty |= self.selection.take().is_some();
                if key == Key::SecretaryOverlay {
                    self.open_secretary();
                    dirty = true;
                    break;
                }
                if let Some(changed) = self.pane_key(key, rows, cols) {
                    dirty |= changed;
                    continue;
                }
                if let Key::Scroll(rows) = key {
                    dirty |= self.scroll(Some(rows));
                    continue;
                }
                if let Some(scrolled) = self.timeline_scroll_key(key, rows, cols) {
                    dirty |= scrolled;
                    continue;
                }
                if self.conferences.room.is_none() {
                    dirty |= self.scroll(None);
                }
                if let Some(left) = self.key(key, rows, cols, &mut dirty) {
                    return (dirty, Some(left));
                }
            }
            if pending.is_empty() && self.finder.is_none() && !self.secretary.expanded {
                return (dirty, None);
            }
        }
    }

    /// One key in the grid (or a read-only attach).
    fn key(&mut self, key: Key, rows: u16, cols: u16, dirty: &mut bool) -> Option<Left> {
        if key == Key::Detach {
            return Some(Left::Quit);
        }
        if key == Key::ToggleView
            && self.prompt.is_none()
            && !self.help
            && self.conferences.room.is_none()
        {
            self.render_mode = match self.render_mode {
                RenderMode::Chat => RenderMode::Terminal,
                RenderMode::Terminal => RenderMode::Chat,
            };
            *dirty = true;
            return None;
        }
        if key == Key::ToggleTools
            && self.conferences.room.is_none()
            && self.render_mode == RenderMode::Chat
            && self.prompt.is_none()
            && !self.help
            && let Some(tile) = self.tiles.get(self.focus)
        {
            timeline_state(&tile.timeline).toggle_tools();
            *dirty = true;
            return None;
        }
        if std::mem::take(&mut self.help) {
            *dirty = true;
            return None;
        }
        *dirty = true;
        self.notice = None;
        self.gov.clear_flash();
        // A key the Proposal reader did not take lets its confirmation go:
        // a vote is asked for and given in two presses in a row.
        if let Some(reader) = self.gov.reader.as_mut() {
            reader.confirm = None;
        }
        if let Some(prompt) = self.prompt.take() {
            // A standalone escape may also be the beginning of an arrow. The
            // terminal input path consumes it immediately while prompting.
            return prompt.answer(key);
        }
        if let Key::OverlayTask(index) = key {
            if index == 0 && !self.secretary.has_tasks() {
                self.open_secretary();
            } else {
                self.secretary.select(index);
            }
            return None;
        }
        // In a read-only attach every other key is typing, and typing goes
        // nowhere.
        if self.mode == Mode::One {
            return None;
        }
        let count = self.count.take();
        if key != Key::G
            || self
                .last_g
                .is_some_and(|g| g.elapsed() > Duration::from_millis(450))
        {
            self.last_g = None;
        }
        let selected = self
            .selected_session_index()
            .map(|index| &self.tiles[index].session);
        if let Some(decision) = control::decision(key)
            && count.is_none()
            && self
                .inline_approval(cols)
                .is_some_and(Approval::is_answerable)
        {
            return Some(Left::Control(selected?.clone(), Action::Approve(decision)));
        }
        match key {
            Key::Digit(d) if d != 0 || count.is_some() => {
                self.count = Some((count.unwrap_or(0) * 10 + usize::from(d)).min(MOST_COUNT));
            }
            Key::Quit => return Some(Left::Quit),
            Key::Click { row, col } => return self.click_pane(row, col, rows, cols),
            Key::Message | Key::Open(Trigger::Enter | Trigger::KittyEnter)
                if self.conferences.room.is_some() =>
            {
                if let Some(summary) = self.conferences.selected()
                    && summary.state == ConferenceState::InSession
                {
                    self.secretary
                        .open_conference(summary.id.clone(), &summary.topic);
                }
            }
            Key::Open(Trigger::Enter | Trigger::KittyEnter)
                if self.sidebar.header && self.sidebar.focused && self.sidebar.width(cols) > 0 =>
            {
                self.toggle_group();
            }
            Key::Message | Key::Open(Trigger::Enter | Trigger::KittyEnter)
                if self.render_mode == RenderMode::Chat =>
            {
                let session = selected?;
                if self.remote.is_some() && self.secretary.bridge.is_none() {
                    self.notice = Some(secretary::unavailable(self.locale).into());
                } else if !self.secretary.open_senator(session) {
                    self.notice = Some(
                        self.locale
                            .pick(
                                "此会话没有委员会地址。",
                                "This session has no committee address.",
                            )
                            .into(),
                    );
                }
            }
            Key::Message => {}
            Key::Open(trigger) if self.mode == Mode::Grid => {
                return self.attach(selected?.clone(), trigger);
            }
            Key::Open(_) => {}
            Key::Stop | Key::Restore | Key::Approve => {
                if self.sidebar.header && self.sidebar.focused && self.sidebar.width(cols) > 0 {
                    self.notice = Some(
                        self.locale
                            .pick("请先选择会话", "Select a session first")
                            .into(),
                    );
                    return None;
                }
                let s = selected?;
                match key {
                    Key::Restore if s.state.dim() => {
                        return Some(Left::Control(s.clone(), Action::Restore));
                    }
                    Key::Stop if !s.state.dim() => self.prompt = Some(Prompt::Stop(s.clone())),
                    Key::Approve if s.approval.as_ref().is_some_and(|a| !a.is_answerable()) => {
                        self.notice = Some(
                            self.locale
                                .pick("按 o 打开终端处理", "Press o to answer in the terminal")
                                .into(),
                        );
                    }
                    Key::Approve if !s.state.dim() && s.approval.is_some() => {
                        self.prompt = Some(Prompt::Approve(s.clone()))
                    }
                    _ => {
                        self.notice = Some(
                            self.locale
                                .pick(
                                    "此会话没有可执行的相应操作",
                                    "This action is unavailable for this session",
                                )
                                .into(),
                        )
                    }
                }
            }
            Key::UnknownCsi(class) => {
                let count = &mut self.unknown_csi[class as usize];
                *count = count.saturating_add(1);
            }
            Key::Find => self.finder = Some(Finder::default()),
            Key::Help => self.help = true,
            Key::Next | Key::Prev => {
                for _ in 0..count.unwrap_or(1) {
                    if let Some(at) = self.find_again(key == Key::Prev) {
                        self.reveal(at);
                    }
                }
            }
            _ => {
                let width = cols - self.sidebar.width(cols);
                let (across, down) = grid(self.main_tiles().len(), rows, width);
                if key == Key::G && self.last_g.is_none() {
                    self.count = count;
                }
                self.sidebar_key(
                    key,
                    cols,
                    count,
                    usize::from(across),
                    usize::from(across) * usize::from(down),
                );
            }
        }
        None
    }

    fn inline_approval(&self, cols: u16) -> Option<&Approval> {
        if self.mode != Mode::Grid
            || self.render_mode != RenderMode::Chat
            || self.sidebar_focused(cols)
            || self.conferences.room.is_some()
            || self.pane(cols).is_some()
            || self.count.is_some()
        {
            return None;
        }
        let session = &self.tiles[self.selected_session_index()?].session;
        session.approval.as_ref().filter(|_| !session.state.dim())
    }

    fn selected_session_index(&self) -> Option<usize> {
        self.tiles
            .get(self.focus)
            .filter(|_| self.conferences.room.is_none() && !self.gov.inbox)
            .filter(|t| self.mode == Mode::One || self.sidebar.includes(&t.session))
            .map(|_| self.focus)
    }

    fn committee_focus(&self) -> Option<&Session> {
        self.tiles.get(self.focus).map(|t| &t.session).filter(|s| {
            self.mode == Mode::Grid
                && self.conferences.room.is_none()
                && !s.pinned
                && !s.committee.is_empty()
                && !self.conferences.ephemeral(s)
        })
    }

    fn screen_source(&self) -> ScreenSource {
        match (&self.remote, &self.daemon_screens) {
            (Some(client), _) => ScreenSource::Paired(client.clone()),
            (None, Some(socket)) => ScreenSource::Daemon(socket.clone()),
            (None, None) => ScreenSource::Host,
        }
    }

    fn attach(&mut self, session: Session, trigger: Trigger) -> Option<Left> {
        if self.remote.is_none() && session.tty.as_os_str().is_empty() {
            self.notice = Some(chat_only(self.locale, self.render_mode == RenderMode::Chat).into());
            return None;
        }
        Some(Left::Attach(session, trigger))
    }

    fn reveal(&mut self, at: usize) {
        if self.tiles[at].session.state == State::Stopped && !self.tiles[at].session.pinned {
            self.sidebar.all = true;
        }
        self.select_session(at);
    }

    /// One key in the finder.
    fn edit(&mut self, edit: Edit) -> Option<Left> {
        let found = self.found();
        let finder = self.finder.as_mut()?;
        let last = found.len().saturating_sub(1);
        match edit {
            Edit::Up => finder.selected = finder.selected.saturating_add(1).min(last),
            Edit::Down => finder.selected = finder.selected.min(last).saturating_sub(1),
            Edit::Detach => return Some(Left::Quit),
            Edit::Close => self.finder = None,
            Edit::Accept | Edit::Show => {
                let chosen = found.get(finder.selected.min(last));
                // Nothing matches: the finder stays open.
                let (tile, _) = chosen?;
                let tile = *tile;
                self.last_find = std::mem::take(&mut finder.query);
                self.finder = None;
                if tile >= self.tiles.len() {
                    let representative = self
                        .find_groups()
                        .values()
                        .nth(tile - self.tiles.len())
                        .copied()?;
                    self.reveal(representative);
                    self.select(Item::Header(representative));
                    return None;
                }
                self.reveal(tile);
                if edit == Edit::Accept {
                    return self.attach(self.tiles[self.focus].session.clone(), Trigger::Finder);
                }
            }
            edit => finder.edit(edit),
        }
        None
    }

    /// Keep tiles whose source is still the same, in the order listed.
    /// The focus stays on its session when it can.
    fn sync(&mut self, sessions: Vec<Session>, cols: u16, now: Instant) {
        if self.mode == Mode::Grid && self.secretary_peek && self.secretary.recently_active(now) {
            self.sidebar
                .note_arrivals(&self.tiles, &sessions, cols, now, &self.conferences);
        }
        self.list(sessions);
    }

    fn list(&mut self, sessions: Vec<Session>) {
        // The Inbox stays selected while sessions come and go.
        let inbox = self.gov.inbox;
        let focused = self.tiles.get(self.focus).map(|t| t.session.key.clone());
        let committee_focus = self.committee_focus().cloned();
        let mut known: BTreeMap<String, Tile> = std::mem::take(&mut self.tiles)
            .into_iter()
            .map(|tile| (tile.session.key.clone(), tile))
            .collect();
        for session in sessions {
            let tile = match known.remove(&session.key) {
                Some(mut tile)
                    if tile.session.tty == session.tty
                        && (tile.session.state == session.state
                            || (!tile.session.state.dim() && !session.state.dim()))
                        && (self.remote.is_none()
                            || !tile.watching.is_finished()
                            || session.state.dim()) =>
                {
                    tile.session = session;
                    tile
                }
                _ => Tile::open(
                    session,
                    self.changed.clone(),
                    self.mode == Mode::Grid,
                    self.locale,
                    self.screen_source(),
                ),
            };
            self.tiles.push(tile);
        }
        let retained = focused
            .and_then(|key| self.tiles.iter().position(|t| t.session.key == key))
            .filter(|&i| self.sidebar.includes(&self.tiles[i].session));
        if let Some(i) = retained {
            self.focus = i;
        } else if let Some(committee) = self.sidebar.closed_committee.clone() {
            self.keep_committee_focus(committee, None);
        } else if let Some(session) = committee_focus {
            self.keep_committee_focus(session.committee.clone(), Some(&session));
        } else {
            self.focus = 0;
            if self.conferences.room.is_none() {
                self.initial(None);
            }
        }
        self.reconcile_conference_focus();
        if self.tiles.get(self.focus).is_some_and(|t| t.session.pinned) {
            self.sidebar.header = false;
            self.sidebar.zoom = true;
        }
        self.gov.inbox = inbox;
    }

    fn update_conferences(
        &mut self,
        list: Option<ConferenceList>,
        detail: Option<ConferenceDetail>,
    ) {
        if let Some(list) = list {
            self.conferences.summaries = list.conferences;
            self.reconcile_conference_focus();
        }
        if let Some(detail) = detail
            && let Some(room) = self.conferences.room.as_mut()
        {
            room.update(detail);
        }
    }

    #[cfg(test)]
    fn compose(&self, rows: u16, cols: u16) -> Frame {
        self.compose_at(rows, cols, Instant::now())
    }

    fn compose_at(&self, rows: u16, cols: u16, now: Instant) -> Frame {
        let mut frame = Frame {
            size: (rows, cols),
            ..Frame::default()
        };
        let status_row = rows.saturating_sub(1);
        let mut cursor = None;
        let side = self.sidebar_width(cols);
        let members = self.main_tiles();
        let width = cols - side;
        self.paint_sidebar(&mut frame, status_row, side);
        let status = match self.mode {
            Mode::Grid if self.conferences.room.is_some() => {
                let room = self.conferences.room.as_ref().expect("room selected");
                let summary = self
                    .conferences
                    .selected()
                    .expect("selected room has a summary");
                room.paint(
                    summary,
                    &mut frame,
                    Rect {
                        row: 0,
                        col: side,
                        rows: status_row,
                        cols: width,
                    },
                    self.locale,
                    self.widths,
                );
                String::new()
            }
            Mode::One => {
                let area = Rect {
                    row: 0,
                    col: 0,
                    rows: status_row,
                    cols,
                };
                let Some(tile) = self.tiles.first() else {
                    return frame;
                };
                cursor = paint_tile(
                    &mut frame,
                    tile,
                    area,
                    true,
                    false,
                    false,
                    TilePaint {
                        mode: self.mode,
                        person: self.person.as_deref(),
                        widths: self.widths,
                        render_mode: self.render_mode,
                        locale: self.locale,
                        timeline_source: self.timeline_source.as_ref(),
                        changed: &self.changed,
                        now,
                    },
                );
                format!("{} · {}", self.read_only_label(), tile.session.title)
            }
            Mode::Grid if self.pane(cols).is_some() => {
                let pane = self.pane(cols).expect("checked above");
                self.paint_pane(
                    &mut frame,
                    Rect {
                        row: 0,
                        col: side,
                        rows: status_row,
                        cols: width,
                    },
                    pane,
                    cols,
                );
                String::new()
            }
            Mode::Grid if members.is_empty() => {
                let note = if let Some(committee) = &self.sidebar.closed_committee {
                    self.locale.pick(
                        format!("{committee} 的会话已全部关闭"),
                        format!("All sessions in {committee} closed"),
                    )
                } else {
                    self.locale
                        .pick(
                            "没有可见的会话 · A 显示已停止会话",
                            "No visible sessions · A includes stopped sessions",
                        )
                        .to_owned()
                };
                paint_note(
                    &mut frame,
                    Rect {
                        row: 0,
                        col: side,
                        rows: status_row,
                        cols: width,
                    },
                    &note,
                );
                String::new()
            }
            Mode::Grid => {
                let (across, down) = grid(members.len(), rows, width);
                let per_page = usize::from(across) * usize::from(down);
                let pages = members.len().div_ceil(per_page);
                let page = members.iter().position(|i| *i == self.focus).unwrap_or(0) / per_page;
                let page_start = page * per_page;
                let on_page = members.len().saturating_sub(page_start).min(per_page);
                let on_page_u16 = u16::try_from(on_page).unwrap_or(u16::MAX);
                let sidebar_focused = self.sidebar_focused(cols);
                for slot in 0..on_page {
                    let mut area = rect(
                        u16::try_from(slot).unwrap_or(u16::MAX),
                        on_page_u16,
                        across,
                        down,
                        rows,
                        width,
                    );
                    area.col += side;
                    paint_tile(
                        &mut frame,
                        &self.tiles[members[page_start + slot]],
                        area,
                        !sidebar_focused && members[page_start + slot] == self.focus,
                        self.help || self.finder.is_some(),
                        !self.sidebar.zoom,
                        TilePaint {
                            mode: self.mode,
                            person: self.person.as_deref(),
                            widths: self.widths,
                            render_mode: self.render_mode,
                            locale: self.locale,
                            timeline_source: self.timeline_source.as_ref(),
                            changed: &self.changed,
                            now,
                        },
                    );
                }
                let used_rows = on_page_u16.div_ceil(across);
                for r in used_rows..down {
                    let (row, height) = row_span(r, down, rows);
                    paint_note(
                        &mut frame,
                        Rect {
                            row,
                            col: side,
                            rows: height,
                            cols: width,
                        },
                        "",
                    );
                }
                let paging = if pages > 1 {
                    format!("{} {}/{pages}", self.locale.pick("页", "page"), page + 1)
                } else {
                    String::new()
                };
                let typed = match (self.count, self.last_g.is_some()) {
                    (Some(n), g) => format!(" · {n}{}", if g { "g" } else { "" }),
                    (None, true) => " · g".to_owned(),
                    (None, false) => String::new(),
                };
                if paging.is_empty() {
                    typed.trim_start_matches(" · ").to_owned()
                } else {
                    format!("{paging}{typed}")
                }
            }
        };
        if self.mode == Mode::Grid && side == 0 && self.sidebar.peeking() {
            frame.overlay = Some(frame.regions.len());
            self.paint_sidebar(&mut frame, status_row, Sidebar::panel_width(cols));
        }
        if self.help {
            frame.overlay.get_or_insert(frame.regions.len());
            let area = finder::centred(rows, cols, finder::help_height(), 72);
            frame.modal = Some(area);
            finder::paint_help(&mut frame, area, self.locale, self.widths);
        } else if self.mode == Mode::Grid
            && let Some(open) = &self.finder
        {
            frame.overlay.get_or_insert(frame.regions.len());
            let area = finder::centred(rows, cols, finder::height(self.titles().len()), 84);
            frame.modal = Some(area);
            let titles = self.titles();
            let dimmed = self.finder_dimmed(titles.len());
            cursor = finder::paint(
                &mut frame,
                area,
                open,
                finder::FinderRows {
                    found: &self.found(),
                    titles: &titles,
                    dimmed: &dimmed,
                },
                self.locale,
                self.widths,
            );
        } else if let Some(prompt) = &self.prompt {
            prompt.paint(&mut frame, rows, cols, self.locale);
        }
        if self.secretary.expanded {
            cursor = self.secretary.paint(
                &mut frame,
                self.overlay_panel(rows, cols),
                self.locale,
                self.widths,
            );
        }
        self.paint_footer(&mut frame, side, &status);
        frame.cursor = cursor;
        if let Some(selection) = &self.selection {
            frame.highlight = selection.project(&frame).0;
        }
        frame
    }

    #[cfg(test)]
    fn paint(&self, rows: u16, cols: u16) -> String {
        self.compose(rows, cols).changes(None, false)
    }

    fn focused_shown(&self) -> Option<MutexGuard<'_, Shown>> {
        self.tiles.get(self.focus).map(|tile| shown(&tile.shown))
    }

    fn timeline_scroll_key(&self, key: Key, rows: u16, cols: u16) -> Option<bool> {
        if self.help || self.prompt.is_some() {
            return None;
        }
        if let Some(room) = &self.conferences.room {
            let pane_focused = !self.sidebar_focused(cols);
            let page = isize::try_from(rows.saturating_sub(3).max(1)).unwrap_or(1);
            return match key {
                Key::Up if pane_focused => Some(room.scroll(3)),
                Key::Down if pane_focused => Some(room.scroll(-3)),
                Key::PageUp => Some(room.scroll(page)),
                Key::PageDown => Some(room.scroll(-page)),
                Key::Last if pane_focused => Some(room.scroll(isize::MIN)),
                _ => None,
            };
        }
        if !self.timeline_has_arrow_scroll(cols) {
            return None;
        }
        let half_page = isize::try_from((rows / 2).max(1)).unwrap_or(1);
        match key {
            Key::Up => Some(self.scroll(Some(3))),
            Key::Down => Some(self.scroll(Some(-3))),
            Key::PageUp => Some(self.scroll(Some(half_page))),
            Key::PageDown => Some(self.scroll(Some(-half_page))),
            Key::Last => Some(self.scroll(None)),
            _ => None,
        }
    }

    fn sidebar_focused(&self, cols: u16) -> bool {
        self.sidebar.focused && self.sidebar_width(cols) > 0
    }

    fn timeline_has_arrow_scroll(&self, cols: u16) -> bool {
        self.render_mode == RenderMode::Chat
            && self.tiles.get(self.focus).is_some_and(|tile| {
                timeline_state(&tile.timeline).status == TimelineStatus::Available
            })
            && (self.mode == Mode::One
                || (!self.sidebar_focused(cols) && self.main_tiles().len() == 1))
    }

    fn scroll(&self, rows: Option<isize>) -> bool {
        if let Some(room) = &self.conferences.room {
            return rows.is_some_and(|delta| room.scroll(delta));
        }
        if self.render_mode == RenderMode::Chat {
            return self.tiles.get(self.focus).is_some_and(|tile| {
                let mut tl = timeline_state(&tile.timeline);
                match rows {
                    Some(rows) => tl.scroll(rows),
                    None => tl.live(),
                }
            });
        }
        self.focused_shown().is_some_and(|mut state| {
            state.mirror.as_mut().is_some_and(|mirror| match rows {
                Some(rows) => mirror.scroll(rows),
                None => mirror.live(),
            })
        })
    }
}

fn chat_only(locale: Locale, chat: bool) -> &'static str {
    if chat {
        locale.pick(
            "仅支持对话 · 按 i 或 Enter 发消息",
            "Chat-only session · press i or Enter to message",
        )
    } else {
        locale.pick(
            "仅支持对话 · 按 t，再按 i 或 Enter",
            "Chat-only session · press t, then i or Enter",
        )
    }
}

/// What ended one stay in the viewer.
enum Left {
    Quit,
    OpenSecretary,
    Control(Session, Action),
    /// Attach to this session, then come back.
    Attach(Session, Trigger),
}

async fn stay(
    viewer: &mut Viewer,
    mut relist: Option<&mut GridListing<'_>>,
) -> anyhow::Result<Left> {
    let terminal = RawTerminal::open(true).await?;
    terminal.draw(b"\x1b[?2004h").await?;
    let (widths, typed) = Widths::measure(&terminal).await;
    viewer.widths = widths;
    let mut signals = Signals::new()?;
    let mut listing = tokio::time::interval(REFRESH);
    let mut in_flight: Option<Listing> = None;
    // The daemon says when its sessions change; the listing is asked then,
    // and on a slow clock in case a change was not announced here.
    let events = relist
        .as_ref()
        .filter(|grid| grid.events)
        .map(|grid| relist::Events::follow(grid.paths.socket()));
    let mut schedule = relist::Schedule::new(tokio::time::Instant::now());
    // Back from an attach or the Secretary: ask at once, as before.
    schedule.now(tokio::time::Instant::now());
    let mut conference_refresh: Option<ConferenceRefresh> = None;
    let mut pending = Vec::new();
    let mut initial_keys = Some(typed).filter(|keys| !keys.is_empty());
    let mut input = [0u8; 256];
    let mut dirty = true;
    let mut stuck = false;
    viewer.displayed = None;
    viewer.selection = None;
    let mut recover = false;
    let left = loop {
        if dirty {
            let (rows, cols) = terminal.window()?;
            if viewer.person.is_none() {
                viewer.person = viewer.gov.inbox_person();
            }
            let frame = viewer.compose_at(rows, cols, Instant::now());
            let mut changes = frame.changes(viewer.displayed.as_ref(), recover);
            if recover || viewer.displayed.is_none() {
                changes.push_str(std::str::from_utf8(scroll::MOUSE_ON).unwrap_or_default());
            }
            if !changes.is_empty() {
                // Terminals that support synchronized output present the
                // whole patch at once. Other terminals ignore the brackets.
                // Cancel an old partial CSI and release its synchronized
                // paint before starting the recovery frame.
                let prefix = if recover { "\x18\x1b[?2026l" } else { "" };
                let patch = format!("{prefix}\x1b[?2026h{changes}\x1b[?2026l");
                match tokio::time::timeout(STUCK, terminal.draw(patch.as_bytes())).await {
                    Ok(drawn) => drawn?,
                    Err(_) => {
                        stuck = true;
                        recover = true;
                        viewer.displayed = None;
                    }
                }
            }
            if !stuck {
                for read in &frame.viewed {
                    read.notify_one();
                }
                viewer.displayed = Some(frame);
                recover = false;
                dirty = false;
                if !changes.is_empty() {
                    tokio::time::sleep(FRAME).await;
                }
            }
        }
        let now = Instant::now();
        let tick = [
            viewer.sidebar.next_tick(now),
            (viewer.secretary.working()
                || (viewer.mode == Mode::One
                    && viewer.render_mode == RenderMode::Chat
                    && viewer
                        .tiles
                        .first()
                        .is_some_and(|t| t.session.approval.is_some())))
            .then_some(Duration::from_secs(1)),
            viewer.clipboard.next_tick(now),
            viewer
                .displayed
                .as_ref()
                .and_then(|frame| frame.next_header_tick)
                .map(|deadline| deadline.saturating_duration_since(now)),
        ]
        .into_iter()
        .flatten()
        .min();
        tokio::select! {
            () = async { tokio::time::sleep(tick.unwrap_or_default()).await; }, if tick.is_some() => {
                viewer.sidebar.expire(Instant::now());
                dirty = true;
            }
            () = viewer.secretary.receive(viewer.locale) => dirty = true,
            () = viewer.changed.notified(), if !dirty => dirty = true,
            () = tokio::time::sleep(FRAME), if std::mem::take(&mut stuck) => {}
            () = terminal.resized() => {
                viewer.selection = None;
                dirty = true;
            },
            () = tokio::time::sleep_until(schedule.due(events.as_ref().map(relist::Events::up))),
                if relist.is_some() && in_flight.is_none() =>
            {
                in_flight = relist.as_mut().map(|r| (r.fetch)());
                schedule.asked(tokio::time::Instant::now());
            }
            wake = async {
                match events.as_ref() {
                    Some(events) => events.next().await,
                    None => std::future::pending().await,
                }
            } => schedule.wake(wake, tokio::time::Instant::now()),
            _ = listing.tick(), if relist.is_some() => {
                let cols = terminal.window()?.1;
                viewer.refresh_briefs(Instant::now(), cols);
                viewer.refresh_extras(Instant::now(), cols);
                viewer.refresh_inbox(Instant::now());
                if conference_refresh.is_none() && let Some(bridge) = viewer.secretary.bridge.clone() {
                    let selected = viewer.conferences.room.as_ref().map(|room| room.id.clone());
                    conference_refresh = Some(refresh_conferences(bridge, selected));
                }
            }
            (list, detail) = async {
                match conference_refresh.as_mut() {
                    Some(refresh) => refresh.await,
                    None => std::future::pending().await,
                }
            } => {
                conference_refresh = None;
                viewer.update_conferences(list, detail);
                dirty = true;
            }
            result = async { match in_flight.as_mut() {
                Some(fetch) => fetch.await,
                None => std::future::pending().await,
            }} => {
                in_flight = None;
                match result {
                    Ok(sessions) => viewer.sync(sessions, terminal.window()?.1, Instant::now()),
                    Err(error) => viewer.notice = Some(format!("{error:#}")),
                }
                dirty = true;
            }
            n = async {
                if let Some(typed) = initial_keys.take() {
                    return Ok::<_, std::io::Error>(Some(typed));
                }
                let n = terminal.read(&mut input).await?;
                Ok((n > 0).then(|| input[..n].to_vec()))
            } => {
                let Some(bytes) = n? else {break Left::Quit;};
                pending.extend(bytes);
                let (rows, cols) = terminal.window()?;
                let previous_csi = viewer.unknown_csi;
                let room_before = viewer.conferences.room.as_ref().map(|room| room.id.clone());
                let (changed, leave) = viewer.input(&mut pending, rows, cols);
                if let Some(osc) = viewer.clipboard.take_osc() {
                    terminal.draw(osc.as_bytes()).await?;
                }
                if relist.is_some() {
                    viewer.want_brief(Instant::now(), cols);
                    viewer.refresh_extras(Instant::now(), cols);
                }
                if room_before.as_ref() != viewer.conferences.room.as_ref().map(|room| &room.id) {
                    conference_refresh = None;
                    listing.reset_immediately();
                }
                if let Some(paths) = relist.as_ref().map(|grid| grid.paths) {
                    let [kitty, other] = viewer.unknown_csi;
                    // One notice per class per Watch invocation. Include total
                    // counts with each subsequent attach for input diagnosis.
                    if (previous_csi[0] == 0 && kitty != 0) || (previous_csi[1] == 0 && other != 0) {
                        use super::diagnostics::{AttemptId, Trace};
                        Trace::new(paths, AttemptId::new(), "watch").event("unrecognized_csi", serde_json::json!({
                            "kitty_count": kitty, "other_csi_count": other,
                        }));
                    }
                }
                dirty |= changed;
                match leave {
                    Some(Left::Control(session, action)) => {
                        if let Some(grid) = relist.as_mut() {
                            in_flight = None;
                            schedule.asked(tokio::time::Instant::now());
                            viewer.notice = match perform(grid, viewer, &session, action).await {
                                Err(error) => Some(format!("{error:#}")),
                                Ok(_) if action == Action::Stop => Some(viewer.locale.pick(
                                    format!("正在停止 {}：先给它最多 {} 秒留检查点。", session.alias, crate::ipc::PAUSE_TIMEOUT_SECS),
                                    format!("Stopping {}: it has up to {} s to leave a checkpoint.", session.alias, crate::ipc::PAUSE_TIMEOUT_SECS),
                                )),
                                Ok(_) => None,
                            };
                            dirty = true;
                        }
                    }
                    Some(leave) => break leave,
                    None => {}
                }
            }
            _ = signals.terminated() => break Left::Quit,
        }
    };
    let cleanup = [
        b"\x18\x1b[?2026l".as_slice(),
        scroll::MOUSE_OFF,
        RESET_DISPLAY,
    ]
    .concat();
    let _ = tokio::time::timeout(Duration::from_millis(250), terminal.draw(&cleanup)).await;
    Ok(left)
}

type ConferenceRefresh = std::pin::Pin<
    Box<dyn Future<Output = (Option<ConferenceList>, Option<ConferenceDetail>)> + Send>,
>;

fn refresh_conferences(
    bridge: Arc<dyn SecretaryBridge>,
    selected: Option<ConferenceId>,
) -> ConferenceRefresh {
    Box::pin(async move {
        let (list, detail) = tokio::join!(bridge.conferences(), async {
            let id = selected?;
            bridge.read_conference(id).await.ok()
        });
        (list.ok(), detail)
    })
}

type Listing = std::pin::Pin<Box<dyn Future<Output = anyhow::Result<Vec<Session>>> + Send>>;
type Relist<'a> = Box<dyn FnMut() -> Listing + Send + 'a>;

struct GridListing<'a> {
    paths: &'a Paths,
    fetch: Relist<'a>,
    /// The listing is this machine's daemon's: its event stream says when
    /// it changed ([`relist::Events`]). Another machine's is asked on the
    /// clock.
    events: bool,
}

/// `senate terminal attach --read-only`: show a scratch terminal's screen
/// until Ctrl-], the person closes the terminal, or the terminal ends. It
/// has no conversation to show, so it opens on the screen.
pub async fn watch_one(session: Session) -> anyhow::Result<()> {
    look_at_one(
        session,
        SecretaryOptions::default().into(),
        RenderMode::Terminal,
    )
    .await
}

/// `senate attach --read-only`: show `session`, its conversation first,
/// until Ctrl-], the person closes the terminal, or the session ends.
pub async fn watch_one_with_secretary(
    session: Session,
    secretary: impl Into<WatchOptions>,
) -> anyhow::Result<()> {
    look_at_one(session, secretary.into(), RenderMode::Chat).await
}

async fn look_at_one(
    session: Session,
    secretary: WatchOptions,
    render_mode: RenderMode,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        session.watch_socket().exists() || !session.tty.exists(),
        "{}",
        cannot_watch(&session.alias)
    );
    let mut viewer = Viewer::new(Mode::One, None);
    viewer.render_mode = render_mode;
    if let Ok(paths) = Paths::from_env() {
        viewer.configure_identity(&paths);
        viewer.timeline_source = Some(TimelineSource::Local(paths));
    }
    viewer.list(vec![session]);
    viewer.configure_secretary(secretary);
    while let Left::OpenSecretary = stay(&mut viewer, None).await? {
        open_secretary_session(&mut viewer).await;
    }
    Ok(())
}

/// `senate watch`: visible sessions, relisted until `q` or Ctrl-].
/// Chat opens the message composer, and terminal attach returns on detach.
pub async fn watch_all(
    paths: &Paths,
    all: bool,
    preferred: Option<senate_core::CommitteeId>,
    sessions: impl FnMut() -> Listing + Send,
) -> anyhow::Result<()> {
    watch_all_with_secretary(paths, all, preferred, sessions, SecretaryOptions::default()).await
}

pub async fn watch_all_with_secretary(
    paths: &Paths,
    all: bool,
    preferred: Option<senate_core::CommitteeId>,
    sessions: impl FnMut() -> Listing + Send,
    secretary: impl Into<WatchOptions>,
) -> anyhow::Result<()> {
    watch_grid(paths, all, preferred, sessions, None, secretary).await
}

pub async fn watch_remote(
    paths: &Paths,
    all: bool,
    preferred: Option<senate_core::CommitteeId>,
    mut sessions: impl FnMut() -> Listing + Send,
    client: crate::remote::Client,
) -> anyhow::Result<()> {
    watch_grid(
        paths,
        all,
        preferred,
        &mut sessions,
        Some(client),
        SecretaryOptions::default(),
    )
    .await
}

/// Watch one session another machine of this machine's cluster runs, its
/// screen relayed by this machine's daemon at `paths`' socket.
pub async fn watch_through_daemon(paths: &Paths, session: Session) -> anyhow::Result<()> {
    let mut viewer = Viewer::new(Mode::One, None);
    viewer.daemon_screens = Some(paths.socket());
    viewer.timeline_source = Some(TimelineSource::Local(paths.clone()));
    viewer.configure_identity(paths);
    viewer.list(vec![session]);
    stay(&mut viewer, None).await.map(drop)
}

pub async fn watch_remote_one(
    session: Session,
    client: crate::remote::Client,
) -> anyhow::Result<()> {
    let mut viewer = Viewer::new(Mode::One, Some(client));
    if let Ok(paths) = Paths::from_env() {
        viewer.configure_identity(&paths);
    }
    viewer.list(vec![session]);
    stay(&mut viewer, None).await.map(drop)
}

async fn watch_grid(
    paths: &Paths,
    all: bool,
    preferred: Option<senate_core::CommitteeId>,
    mut sessions: impl FnMut() -> Listing + Send,
    remote: Option<crate::remote::Client>,
    secretary: impl Into<WatchOptions>,
) -> anyhow::Result<()> {
    let first = sessions().await?;
    let mut grid = GridListing {
        paths,
        fetch: Box::new(sessions),
        events: remote.is_none(),
    };
    let mut viewer = Viewer::new(Mode::Grid, remote);
    if viewer.timeline_source.is_none() {
        viewer.timeline_source = Some(TimelineSource::Local(paths.clone()));
    }
    viewer.configure_identity(paths);
    viewer.sidebar.all = all;
    viewer.list(first);
    viewer.initial(preferred.as_ref().map(|p| p.as_str()));
    viewer.configure_secretary(secretary);
    loop {
        match stay(&mut viewer, Some(&mut grid)).await? {
            Left::Quit => return Ok(()),
            Left::OpenSecretary => open_secretary_session(&mut viewer).await,
            Left::Control(..) => unreachable!("controls are handled in the viewer"),
            Left::Attach(mut session, trigger) => {
                if session.state.dim() {
                    match perform(&mut grid, &mut viewer, &session, Action::Restore).await {
                        Ok(Some(restored)) => session = restored,
                        Ok(None) => continue,
                        Err(e) => {
                            viewer.notice = Some(format!("{e:#}"));
                            continue;
                        }
                    }
                }
                use super::diagnostics::{AttemptId, Trace, category};
                let id = AttemptId::new();
                let host = if viewer.remote.is_none() {
                    super::viewer_address(&session.tty)
                        .ok()
                        .map(|(_, host)| host)
                } else {
                    None
                };
                let [kitty, other] = viewer.unknown_csi;
                Trace::new(paths, id, "watch").event("attach_selected", serde_json::json!({
                    "trigger": trigger.name(), "host": host, "kitty_count": kitty, "other_csi_count": other,
                }));
                let trace = Trace::new(paths, id, "client");
                let result = match &viewer.remote {
                    Some(client) => {
                        super::attach_remote(client, session.key.clone(), &session.title, trace)
                            .await
                    }
                    None => super::attach_local(&session.tty, &session.title, trace).await,
                };
                Trace::new(paths, id, "watch").event(
                    "attach_result",
                    serde_json::json!({
                        "outcome": result.as_ref().map_or_else(category, |_| "detached"),
                    }),
                );

                if let Err(error) = result {
                    viewer.attach_failure = Some((id, category(&error)));
                } else {
                    viewer.attach_failure = None;
                }
            }
        }
    }
}

async fn open_secretary_session(viewer: &mut Viewer) {
    if let Some(bridge) = &viewer.secretary.bridge {
        match bridge.open_session().await {
            Ok(()) => viewer.secretary.expanded = false,
            Err(error) => viewer.secretary.set_error(format!("{error:#}")),
        }
    }
}

fn same_approval(current: &Session, selected: &Session) -> bool {
    match (&current.approval, &selected.approval) {
        (Some(Approval::Hosted(a)), Some(Approval::Hosted(b))) => {
            !a.screen
                && !b.screen
                && a.notice_id.is_some()
                && a.notice_id == b.notice_id
                && a.tool == b.tool
        }
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

async fn perform(
    grid: &mut GridListing<'_>,
    viewer: &mut Viewer,
    session: &Session,
    action: Action,
) -> anyhow::Result<Option<Session>> {
    let fresh = (grid.fetch)().await?;
    let unchanged = fresh.iter().any(|s| {
        s.key == session.key
            && s.primary == session.primary
            && match action {
                Action::Approve(_) => same_approval(s, session) && !s.state.dim(),
                Action::Restore => s.state == session.state,
                Action::Stop => !s.state.dim() && s.tty == session.tty,
            }
    });
    anyhow::ensure!(
        unchanged,
        "{}",
        viewer.locale.pick(
            "会话已更改，请重新选择",
            "Session changed. Select it again."
        )
    );
    let restored = control::act(grid.paths, viewer.remote.as_ref(), session, action).await?;
    viewer.list((grid.fetch)().await?);
    let Some(key) = restored else { return Ok(None) };
    let i = viewer
        .tiles
        .iter()
        .position(|t| t.session.key == key && !t.session.state.dim())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{}",
                viewer
                    .locale
                    .pick("恢复的会话尚未运行", "Restored session is not running")
            )
        })?;
    viewer.reveal(i);
    Ok(Some(viewer.tiles[i].session.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    mod timeline_ux;

    fn full_grid() -> Viewer {
        let mut viewer = Viewer::new(Mode::Grid, None);
        viewer.sidebar.visible = Some(false);
        viewer
    }

    fn screen(rows: u16, cols: u16, bytes: &[u8]) -> vt100::Parser {
        let size = |n| std::num::NonZeroU16::new(n).unwrap();
        let mut parser = vt100::Parser::new(size(rows), size(cols), 0);
        parser.process(bytes);
        parser
    }

    /// What a terminal `rows` × `cols` shows after `painted`.
    pub(super) fn shows(rows: u16, cols: u16, painted: &str) -> vt100::Parser {
        screen(rows, cols, painted.as_bytes())
    }

    #[test]
    fn the_grid_is_as_even_as_the_terminal_has_room_for() {
        // (sessions, rows, cols) -> (across, down)
        for (count, rows, cols, expected) in [
            (1, 50, 200, (1, 1)),
            (2, 50, 200, (2, 1)),
            (4, 50, 200, (2, 2)),
            (5, 50, 200, (3, 2)),
            (9, 50, 200, (3, 3)),
            // No room for more than two across or two down: pages.
            (9, 24, 80, (2, 2)),
            (3, 12, 60, (1, 1)),
            (0, 24, 80, (1, 1)),
        ] {
            assert_eq!(
                grid(count, rows, cols),
                expected,
                "{count} on {rows}x{cols}"
            );
        }
        // Tiles cover the terminal above the status line, with no overlap.
        let (rows, cols) = (51, 201);
        let (across, down) = grid(5, rows, cols);
        let rects: Vec<Rect> = (0..5)
            .map(|slot| rect(slot, 5, across, down, rows, cols))
            .collect();
        assert_eq!(
            rects[0],
            Rect {
                row: 0,
                col: 0,
                rows: 25,
                cols: 67
            }
        );
        // Second row has two tiles: they split the full 201 columns (100 + 101).
        assert_eq!(
            rects[3],
            Rect {
                row: 25,
                col: 0,
                rows: 25,
                cols: 100
            }
        );
        assert_eq!(
            rects[4],
            Rect {
                row: 25,
                col: 100,
                rows: 25,
                cols: 101
            }
        );
        let last = rects.last().unwrap();
        assert_eq!(
            (last.row + last.rows, last.col + last.cols),
            (rows - 1, cols)
        );
    }

    #[test]
    fn incomplete_rows_distribute_full_width_while_full_rows_and_minimums_hold() {
        // 3 sessions in a 2-column layout (21 x 80): A and B share row 0;
        // C spans the full second row instead of leaving the bottom-right blank.
        let (rows, cols) = (21, 80);
        let (across, down) = grid(3, rows, cols);
        assert_eq!((across, down), (2, 2));
        let three: Vec<Rect> = (0..3)
            .map(|slot| rect(slot, 3, across, down, rows, cols))
            .collect();
        assert_eq!(
            three,
            [
                Rect {
                    row: 0,
                    col: 0,
                    rows: 10,
                    cols: 40
                },
                Rect {
                    row: 0,
                    col: 40,
                    rows: 10,
                    cols: 40
                },
                Rect {
                    row: 10,
                    col: 0,
                    rows: 10,
                    cols: 80
                },
            ]
        );

        // Full rows keep identical geometry (4 sessions on 21 x 80 -> 2x2 of 40 cols).
        let four: Vec<Rect> = (0..4).map(|slot| rect(slot, 4, 2, 2, rows, cols)).collect();
        assert_eq!(
            four,
            [
                Rect {
                    row: 0,
                    col: 0,
                    rows: 10,
                    cols: 40
                },
                Rect {
                    row: 0,
                    col: 40,
                    rows: 10,
                    cols: 40
                },
                Rect {
                    row: 10,
                    col: 0,
                    rows: 10,
                    cols: 40
                },
                Rect {
                    row: 10,
                    col: 40,
                    rows: 10,
                    cols: 40
                },
            ]
        );

        // General incomplete rows across larger grids: 7 and 8 sessions in 3x3,
        // and partial last pages (1, 2, 3 sessions on a 2x2 or 3x2 grid).
        for (count, rows, cols) in [
            (1, 30, 120),
            (2, 30, 120),
            (3, 30, 120),
            (3, 31, 121),
            (4, 30, 120),
            (5, 51, 201),
            (6, 51, 201),
            (7, 60, 200),
            (8, 60, 200),
            (9, 60, 200),
            // Narrow terminal: minimum tile width forces a single column.
            (3, 30, 60),
            // Short terminal: minimum tile height forces a single row.
            (3, 12, 120),
        ] {
            let (across, down) = grid(count, rows, cols);
            let per_page = usize::from(across) * usize::from(down);
            let pages = count.div_ceil(per_page);
            for page in 0..pages {
                let on_page = count.saturating_sub(page * per_page).min(per_page);
                let on_page_u16 = u16::try_from(on_page).unwrap();
                let rects: Vec<Rect> = (0..on_page_u16)
                    .map(|slot| rect(slot, on_page_u16, across, down, rows, cols))
                    .collect();
                let used_rows = on_page_u16.div_ceil(across);
                for r in 0..used_rows {
                    let row_start = usize::from(r * across);
                    let row_end = (row_start + usize::from(across)).min(on_page);
                    let row_rects = &rects[row_start..row_end];
                    // Contiguous left-to-right covering the full terminal width.
                    let mut col = 0;
                    for area in row_rects {
                        assert_eq!(area.col, col, "{count} on {rows}x{cols} p{page} r{r}");
                        if cols >= MIN_TILE_COLS {
                            assert!(
                                area.cols >= MIN_TILE_COLS,
                                "{count} on {rows}x{cols}: width {} < MIN_TILE_COLS",
                                area.cols
                            );
                        }
                        if rows.saturating_sub(1) >= MIN_TILE_ROWS {
                            assert!(
                                area.rows >= MIN_TILE_ROWS,
                                "{count} on {rows}x{cols}: height {} < MIN_TILE_ROWS",
                                area.rows
                            );
                        }
                        col += area.cols;
                    }
                    assert_eq!(col, cols, "{count} on {rows}x{cols} p{page} r{r}");
                }
            }
        }
    }

    #[tokio::test]
    async fn three_panel_grid_spans_second_row_and_adapts_on_resize_and_relist() {
        let mut viewer = Viewer {
            tiles: vec![
                tile("alpha", "screen alpha", false),
                tile("beta", "screen beta", false),
                tile("gamma", "screen gamma", false),
            ],
            focus: 0,
            widths: Widths::measured([1, 1, 1]),
            render_mode: RenderMode::Terminal,
            ..full_grid()
        };
        // 30 x 120: 2x2 grid with 3 tiles -> alpha & beta share row 0 (60 cols each,
        // body 59), gamma spans the full second row (120 cols, body 119, minus 1-row top rule).
        let painted = viewer.paint(30, 120);
        assert_eq!(asked(&viewer.tiles[0]), Some((13, 59)));
        assert_eq!(asked(&viewer.tiles[1]), Some((13, 59)));
        assert_eq!(asked(&viewer.tiles[2]), Some((13, 119)));

        // Rendered terminal preserves stable order: alpha left, beta right, gamma full row 1.
        let terminal = shows(30, 120, &painted);
        let lines: Vec<String> = terminal.screen().rows(0, 120).collect();
        assert!(lines[0].starts_with("▶ alpha"), "{:?}", lines[0]);
        let right_header: String = lines[0].chars().skip(60).collect();
        assert!(right_header.starts_with("  beta"), "{:?}", right_header);
        assert!(lines[14].starts_with('─'), "{:?}", lines[14]);
        assert!(lines[15].starts_with("  gamma"), "{:?}", lines[15]);
        assert!(!terminal.screen().cell(15, 90).unwrap().underline());
        assert_eq!(terminal.screen().cell(14, 90).unwrap().contents(), "─");

        // Resizing narrower to 31 x 70 forces 1 column (MIN_TILE_COLS = 40)
        // and fits 3 rows (MIN_TILE_ROWS = 10): each tile gets full 70-col width (body 69),
        // with rows 1 and 2 reserving 1 row for their top separator rule.
        viewer.paint(31, 70);
        assert_eq!(asked(&viewer.tiles[0]), Some((9, 69)));
        assert_eq!(asked(&viewer.tiles[1]), Some((8, 69)));
        assert_eq!(asked(&viewer.tiles[2]), Some((8, 69)));

        // Resizing to 30 x 70 keeps MIN_TILE_ROWS (29 / 10 = 2 down, paged 1x2).
        assert_eq!(grid(3, 30, 70), (1, 2));
        viewer.paint(30, 70);
        assert_eq!(asked(&viewer.tiles[0]), Some((13, 69)));
        assert_eq!(asked(&viewer.tiles[1]), Some((13, 69)));

        // Resizing back wider to 25 x 100 restores 2-col layout with gamma spanning 100 cols.
        viewer.paint(25, 100);
        assert_eq!(asked(&viewer.tiles[0]), Some((11, 49)));
        assert_eq!(asked(&viewer.tiles[1]), Some((11, 49)));
        assert_eq!(asked(&viewer.tiles[2]), Some((10, 99)));

        // Adding a fourth session turns row 1 into a full 2-column row cleanly.
        viewer.tiles.push(tile("delta", "screen delta", false));
        viewer.paint(25, 100);
        assert_eq!(asked(&viewer.tiles[0]), Some((11, 49)));
        assert_eq!(asked(&viewer.tiles[1]), Some((11, 49)));
        assert_eq!(asked(&viewer.tiles[2]), Some((10, 49)));
        assert_eq!(asked(&viewer.tiles[3]), Some((10, 49)));
    }

    #[test]
    fn a_tile_shows_the_left_edge_and_the_rows_that_end_at_the_last_line() {
        // A 10 x 30 session: a banner, output, and a prompt on row 6.
        let mut text = Vec::new();
        text.extend_from_slice(b"\x1b[2J\x1b[H\x1b[1;34mbanner\x1b[m");
        for n in 1..=5 {
            text.extend_from_slice(format!("\r\nline {n} is longer than the tile").as_bytes());
        }
        text.extend_from_slice("\r\n> 你好".as_bytes());
        let session = screen(10, 30, &text);
        assert_eq!(top_row(session.screen(), 4), 3, "rows 3..=6");
        assert_eq!(top_row(session.screen(), 20), 0, "all of it fits");

        // Painted into a 4 x 12 area at (2, 5) of a 10 x 40 terminal.
        let mut out = Frame::default();
        let area = Rect {
            row: 2,
            col: 5,
            rows: 4,
            cols: 12,
        };
        let cursor = paint_screen(&mut out, session.screen(), area, 3, false, Widths::WIDEST);
        let terminal = shows(10, 40, &out.changes(None, false));
        let rows: Vec<String> = terminal.screen().rows(0, 40).collect();
        assert_eq!(rows[1], "");
        assert_eq!(rows[2], "     line 3 is lo");
        assert_eq!(rows[4], "     line 5 is lo");
        assert_eq!(rows[5].trim_end(), "     > 你好");
        assert_eq!(
            rows[5].len(),
            "     > 你好      ".len(),
            "blank to the area's edge, no further"
        );
        assert_eq!(rows[6], "");
        assert_eq!(
            cursor,
            Some((5, 5 + 6)),
            "after the prompt's two wide characters"
        );

        // Colours and weight come through; nothing leaks past the area.
        let mut out = Frame::default();
        let area = Rect {
            row: 0,
            col: 0,
            rows: 2,
            cols: 4,
        };
        paint_screen(&mut out, session.screen(), area, 0, false, Widths::WIDEST);
        let terminal = shows(4, 20, &out.changes(None, false));
        let cell = terminal.screen().cell(0, 0).unwrap();
        assert_eq!(cell.contents(), "b");
        assert!(cell.bold());
        assert_eq!(cell.fgcolor(), vt100::Color::Idx(4));
        assert_eq!(terminal.screen().rows(0, 20).next().unwrap(), "bann");
        assert!(
            !terminal.screen().cell(1, 0).unwrap().bold(),
            "line 1 is plain"
        );
        let plain = terminal.screen().cell(1, 0).unwrap();
        assert_eq!(plain.fgcolor(), vt100::Color::Default);
        assert_eq!(plain.bgcolor(), vt100::Color::Default);
    }

    /// A tile showing `text`, with no host behind it.
    pub(super) fn tile(alias: &str, text: &str, dim: bool) -> Tile {
        let mut mirror = Mirror::default();
        mirror.apply(&crate::host::watch::Frame::Output(text.as_bytes().to_vec()));
        Tile {
            session: Session {
                key: alias.to_owned(),
                alias: alias.to_owned(),
                title: format!("{alias} · claude · refund-v2"),
                tty: PathBuf::from(format!("/nowhere/{alias}/tty")),
                state: if dim { State::Paused } else { State::Running },
                ..Default::default()
            },
            shown: Arc::new(Mutex::new(Shown {
                received: true,
                mirror: Some(mirror),
                note: None,
            })),
            timeline: Arc::new(Mutex::new(TimelineState::default())),
            timeline_task: Mutex::new(None),
            working_since: Cell::new(None),
            fit: Some(tokio::sync::watch::channel(None).0),
            watching: tokio::spawn(async {}),
            viewed: Arc::new(Notify::new()),
        }
    }

    /// What a tile last asked its session to be fitted to.
    fn asked(tile: &Tile) -> Option<(u16, u16)> {
        *tile.fit.as_ref().expect("a fitting tile").borrow()
    }

    #[tokio::test]
    async fn the_grid_asks_each_tile_shown_to_be_fitted_and_again_on_a_resize() {
        let viewer = Viewer {
            tiles: vec![tile("north", "n", false), tile("south", "s", false)],
            focus: 0,
            render_mode: RenderMode::Terminal,
            ..full_grid()
        };
        viewer.paint(30, 120);
        // Two tiles side by side under the status line; each body is its
        // tile less the header row and the blank column.
        assert_eq!(asked(&viewer.tiles[0]), Some((28, 59)));
        assert_eq!(asked(&viewer.tiles[1]), Some((28, 59)));
        viewer.paint(40, 100);
        assert_eq!(asked(&viewer.tiles[0]), Some((38, 49)));
        assert_eq!(asked(&viewer.tiles[1]), Some((38, 49)));

        // A read-only attach asks for no fit at all.
        let mut one = tile("north", "n", false);
        one.fit = None;
        let viewer = Viewer {
            tiles: vec![one],
            focus: 0,
            ..Viewer::new(Mode::One, None)
        };
        viewer.paint(30, 120);
        assert!(viewer.tiles[0].fit.is_none());
    }

    #[tokio::test]
    async fn the_grid_pages_names_each_tile_and_marks_the_focused_one() {
        let mut viewer = Viewer {
            tiles: ["a", "b", "c", "d", "e"]
                .into_iter()
                .map(|alias| tile(alias, &format!("screen of {alias}"), alias == "c"))
                .collect(),
            focus: 1,
            render_mode: RenderMode::Terminal,
            ..full_grid()
        };
        // 21 x 80: two tiles across, two down, so two pages of the five.
        let (rows, cols) = (21, 80);
        let terminal = shows(rows, cols, &viewer.paint(rows, cols));
        let lines: Vec<String> = terminal.screen().rows(0, cols).collect();
        assert!(
            lines[0].starts_with("  a · claude · refund-v2"),
            "{:?}",
            lines[0]
        );
        assert_eq!(
            &lines[0][lines[0].find('▶').unwrap()..][..5],
            "▶ b",
            "{:?}",
            lines[0]
        );
        assert!(lines[1].starts_with("screen of a"), "{:?}", lines[1]);
        assert!(lines[1].contains("screen of b"), "{:?}", lines[1]);
        assert!(lines[10].starts_with('─'), "{:?}", lines[10]);
        assert!(
            lines[11].starts_with("  c · claude · refund-v2"),
            "{:?}",
            lines[11]
        );
        assert!(lines[12].starts_with("screen of c"));
        assert!(lines[12].contains("screen of d"));
        assert!(
            !lines.iter().any(|l| l.contains("screen of e")),
            "on the next page"
        );
        assert!(
            lines[20].starts_with("[1] ✦ sec  page 1/2") && lines[20].contains("t chat"),
            "{:?}",
            lines[20]
        );
        // The focused header stands out; a dimmed session is dim all over.
        let focused = terminal.screen().cell(0, 42).unwrap();
        assert!(focused.bold() && !focused.inverse() && !focused.underline());
        assert_eq!(focused.bgcolor(), vt100::Color::Default);
        assert!(terminal.screen().cell(0, 44).unwrap().dim());
        for col in 0..cols {
            let cell = terminal.screen().cell(20, col).unwrap();
            assert!(!cell.inverse());
            assert_eq!(cell.bgcolor(), vt100::Color::Default);
        }
        assert!(!terminal.screen().cell(0, 2).unwrap().inverse());
        assert!(terminal.screen().cell(10, 2).unwrap().dim());
        assert!(terminal.screen().cell(11, 0).unwrap().dim());
        // Unfocused tile 0 dims in grayscale; focused tile 1 stays full contrast.
        assert!(terminal.screen().cell(1, 0).unwrap().dim());
        assert!(!terminal.screen().cell(1, 42).unwrap().dim());

        // The next page: the fifth alone, the rest of the page blank.
        viewer.sidebar_key(Key::PageDown, 80, None, 2, 4);
        assert_eq!(viewer.focus, 4, "no further than the last");
        let terminal = shows(rows, cols, &viewer.paint(rows, cols));
        let lines: Vec<String> = terminal.screen().rows(0, cols).collect();
        assert!(
            lines[0].starts_with("▶ e · claude · refund-v2"),
            "{:?}",
            lines[0]
        );
        assert!(lines[1].starts_with("screen of e"));
        assert!(!lines.iter().any(|l| l.contains("screen of a")));
        assert!(lines[20].contains("page 2/2"));

        // Moving: down a row, left, up; never off either end.
        viewer.focus = 0;
        viewer.sidebar_key(Key::Down, 80, None, 2, 4);
        assert_eq!(viewer.focus, 2);
        viewer.sidebar_key(Key::Right, 80, None, 2, 4);
        viewer.sidebar_key(Key::Up, 80, None, 2, 4);
        assert_eq!(viewer.focus, 1);
        viewer.sidebar_key(Key::Up, 80, None, 2, 4);
        viewer.sidebar_key(Key::Left, 80, None, 2, 4);
        viewer.sidebar_key(Key::Left, 80, None, 2, 4);
        assert_eq!(viewer.focus, 0);

        // The list changes: the focus stays on its session, sessions that
        // went are dropped, and the order is the list's.
        viewer.focus = 3;
        let listed = |alias: &str| viewer_session(alias);
        viewer.list(vec![listed("d"), listed("a")]);
        let order: Vec<&str> = viewer
            .tiles
            .iter()
            .map(|t| t.session.alias.as_str())
            .collect();
        assert_eq!(order, ["d", "a"]);
        assert_eq!(viewer.focus, 0, "still on d");
    }

    fn viewer_session(alias: &str) -> Session {
        Session {
            key: alias.to_owned(),
            alias: alias.to_owned(),
            title: alias.to_owned(),
            tty: PathBuf::from(format!("/nowhere/{alias}/tty")),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_tile_reopens_its_source_when_paused_or_resumed() {
        let mut viewer = Viewer {
            tiles: Vec::new(),
            focus: 0,
            ..full_grid()
        };
        let mut session = viewer_session("north");
        viewer.list(vec![session.clone()]);
        let running = viewer.tiles[0].shown.clone();

        session.state = State::Paused;
        viewer.list(vec![session.clone()]);
        let paused = viewer.tiles[0].shown.clone();
        assert!(!Arc::ptr_eq(&running, &paused));
        viewer.list(vec![session.clone()]);
        assert!(Arc::ptr_eq(&viewer.tiles[0].shown, &paused));

        session.state = State::Running;
        session.tty = PathBuf::from("/nowhere/resumed/tty");
        viewer.list(vec![session]);
        assert!(!Arc::ptr_eq(&viewer.tiles[0].shown, &paused));
    }

    #[test]
    fn a_host_from_before_watching_is_named_with_the_commands_to_restart_it() {
        assert_eq!(
            cannot_watch("north"),
            "this session's terminal host was started before sessions could be watched; \
             restart it with `senate session stop north` then `senate session resume north`"
        );
    }

    #[test]
    fn a_wide_character_cut_by_the_edge_is_a_blank() {
        let session = screen(2, 10, "ab你好".as_bytes());
        let mut out = Frame::default();
        // Three columns: `a`, `b`, and half of 你.
        let area = Rect {
            row: 0,
            col: 0,
            rows: 1,
            cols: 3,
        };
        paint_screen(&mut out, session.screen(), area, 0, false, Widths::WIDEST);
        let terminal = shows(2, 10, &out.changes(None, false));
        assert_eq!(terminal.screen().rows(0, 10).next().unwrap(), "ab ");
    }

    #[tokio::test]
    async fn symbol_heavy_tiles_clip_and_repaint_their_gutters() {
        let left = tile("left", "", false);
        let source = "ab你\r\nabc›\r\nabc•\r\nabc⏺\r\nabc─";
        shown(&left.shown)
            .mirror
            .as_mut()
            .unwrap()
            .apply(&super::super::watch::Frame::Output(
                source.as_bytes().to_vec(),
            ));
        let mut out = Frame::default();
        paint_tile(
            &mut out,
            &left,
            Rect {
                row: 0,
                col: 2,
                rows: 6,
                cols: 5,
            },
            false,
            false,
            true,
            TilePaint {
                mode: Mode::Grid,
                person: None,
                widths: Widths::WIDEST,
                render_mode: RenderMode::Terminal,
                locale: Locale::En,
                timeline_source: None,
                changed: &Arc::new(Notify::new()),
                now: Instant::now(),
            },
        );
        let before = "NNNNNNNNN\r\n".repeat(6);
        let terminal = shows(7, 9, &(before + &out.changes(None, false)));
        let lines: Vec<_> = terminal.screen().rows(0, 9).collect();
        assert_eq!(lines[1], "NNab你 NN");
        for line in &lines[2..6] {
            assert_eq!(line, "NNabc  NN");
        }
        assert!(lines[0].starts_with("NN") && lines[0].ends_with("NN"));
        assert_eq!(paint_width("你"), 2);
        for symbol in ["›", "•", "⏺", "─"] {
            assert_eq!(paint_width(symbol), 2);
        }
    }

    /// A TUI's composer rules span its whole width. A tile fitted to the
    /// session shows them whole on a terminal that draws `─` one column
    /// wide, and never past its edge on one that draws it two.
    #[tokio::test]
    async fn a_full_width_rule_fills_its_tile_as_wide_as_the_terminal_draws_it() {
        let rule = "─".repeat(46);
        let painted = format!("\x1b[2;1H{rule}\x1b[3;1H● high · /effort");
        let area = Rect {
            row: 0,
            col: 0,
            rows: 4,
            cols: 47,
        };
        let shown_with = |widths: Widths| {
            use super::super::watch::Frame as Said;
            let tile = tile("composer", "", false);
            if let Some(mirror) = shown(&tile.shown).mirror.as_mut() {
                mirror.apply(&Said::Size(3, 46));
                mirror.apply(&Said::Output(painted.clone().into_bytes()));
            }
            let mut out = Frame::default();
            paint_tile(
                &mut out,
                &tile,
                area,
                false,
                false,
                true,
                TilePaint {
                    mode: Mode::Grid,
                    person: None,
                    widths,
                    render_mode: RenderMode::Terminal,
                    locale: Locale::En,
                    timeline_source: None,
                    changed: &Arc::new(Notify::new()),
                    now: Instant::now(),
                },
            );
            // The tile asked to be fitted to its body: the session's size.
            assert_eq!(asked(&tile), Some((3, 46)));
            let terminal = shows(4, 60, &out.changes(None, false));
            terminal
                .screen()
                .rows(0, 60)
                .map(|row| row.trim_end().to_owned())
                .collect::<Vec<_>>()
        };
        let narrow = shown_with(Widths::measured([1, 1, 1]));
        assert_eq!(narrow[2], rule, "the whole rule, as the TUI drew it");
        assert_eq!(narrow[3], "● high · /effort");
        // Each `─` takes two columns there: half of them fill the tile.
        let wide = shown_with(Widths::WIDEST);
        assert_eq!(wide[2], "─".repeat(23));
    }

    #[tokio::test]
    async fn changing_one_grid_row_repaints_only_that_region() {
        let left = tile("north", "before", false);
        let right = tile("south", "unchanged", false);
        let viewer = Viewer {
            tiles: vec![left, right],
            focus: 0,
            render_mode: RenderMode::Terminal,
            ..full_grid()
        };
        let (rows, cols) = (24, 100);
        let first = viewer.compose(rows, cols);
        assert!(
            viewer
                .compose(rows, cols)
                .changes(Some(&first), false)
                .is_empty()
        );
        shown(&viewer.tiles[0].shown)
            .mirror
            .as_mut()
            .unwrap()
            .apply(&super::super::watch::Frame::Output(b"\rnew text".to_vec()));
        let next = viewer.compose(rows, cols);
        let patch = next.changes(Some(&first), false);
        assert!(patch.contains("new text"));
        assert!(!patch.contains("south") && !patch.contains("north"));
        assert!(!patch.contains("unchanged"));
        assert_eq!(
            patch.matches('X').count(),
            1,
            "only one region erases its cells"
        );
        let mut incremental = shows(rows, cols, &first.changes(None, false));
        incremental.process(patch.as_bytes());
        let full = shows(rows, cols, &next.changes(None, false));
        for row in 0..rows {
            for col in 0..cols {
                assert_eq!(
                    incremental.screen().cell(row, col),
                    full.screen().cell(row, col)
                );
            }
        }
        assert_eq!(
            incremental.screen().hide_cursor(),
            full.screen().hide_cursor()
        );
    }

    #[test]
    fn kitty_enter_opens_the_grid_tile_even_when_split() {
        let mut pending = b"\x1b[13;1:".to_vec();
        assert!(keys(&mut pending).is_empty());
        pending.extend_from_slice(b"1u");
        assert_eq!(keys(&mut pending), [Key::Open(Trigger::KittyEnter)]);
        assert!(keys(&mut b"\x1b[13;2u".to_vec()).is_empty());
    }

    #[test]
    fn shortcuts_on_a_non_latin_layout_are_read_by_their_us_layout_key() {
        // Ctrl+К, Ctrl+З on a Russian layout, then what follows.
        let mut pending = b"\x1b[1082::107;5u".to_vec();
        assert_eq!(keys(&mut pending), [Key::SecretaryOverlay]);
        assert!(pending.is_empty());
        let mut pending = b"\x1b[1079::112;5uj".to_vec();
        assert_eq!(keys(&mut pending), [Key::Find]);
        assert_eq!(pending, b"j", "the finder's");
        // Ctrl+Ъ (Ctrl-]) leaves; Alt+digits pick an overlay task.
        assert_eq!(keys(&mut b"\x1b[1098::93;5u".to_vec()), [Key::Detach]);
        assert_eq!(
            keys(&mut b"\x1b[233::50;3u".to_vec()),
            [Key::OverlayTask(1)]
        );
        // Typing a non-Latin letter is no key, and is not misread.
        assert!(keys(&mut b"\x1b[1082::107u\x1b[1082::107;1u".to_vec()).is_empty());
    }

    #[test]
    fn keys_move_open_and_leave_and_everything_else_is_dropped() {
        let read = |bytes: &[u8]| {
            let mut pending = bytes.to_vec();
            let found = keys(&mut pending);
            (found, pending)
        };
        assert_eq!(
            read(b"h\x1b[Cj\x1bOA\x1b[5~\x1b[6~\r").0,
            [
                Key::Left,
                Key::Right,
                Key::Down,
                Key::Up,
                Key::PageUp,
                Key::PageDown,
                Key::Open(Trigger::Enter)
            ]
        );
        // Typing is not a key of the viewer, whatever it is.
        assert_eq!(read(b"zuf\x1b[200~xyar\x1b[201~").0, []);
        assert_eq!(read(b"q").0, [Key::Quit]);
        // Ctrl-], in either encoding, leaves at once.
        assert_eq!(read(b"x\x1d\r").0.last(), Some(&Key::Detach));
        assert_eq!(read(b"\x1b[93;5u").0, [Key::Detach]);
        // An arrow split across two reads is kept until it is whole.
        let (found, pending) = read(b"l\x1b[");
        assert_eq!(
            (found, pending.as_slice()),
            (vec![Key::Right], &b"\x1b["[..])
        );
        let mut pending = pending;
        pending.push(b'B');
        assert_eq!(keys(&mut pending), [Key::Down]);
        assert!(pending.is_empty());
    }

    #[test]
    fn a_header_is_cut_to_its_tile_by_what_it_takes_on_screen() {
        assert_eq!(fit("demo · senate", 8), "demo · ");
        assert_eq!(fit("审阅 · x", 5), "审阅 ");
        assert_eq!(fit("审阅", 3), "审 ", "half a wide character is a blank");
        assert_eq!(fit("ab", 4), "ab  ");
    }

    /// A grid of tiles named `aliases` (`committee::alias`, the first of
    /// each committee its chair), as `senate watch` titles them.
    fn named_grid(aliases: &[&str]) -> Viewer {
        let mut seen = std::collections::BTreeSet::new();
        Viewer {
            tiles: aliases
                .iter()
                .map(|alias| {
                    let committee = alias.split("::").next().unwrap_or_default();
                    let chair = if seen.insert(committee) { "♛ " } else { "" };
                    let mut tile = tile(alias, alias, false);
                    tile.session.title = format!("{chair}{alias} · claude · opus");
                    tile.session.chair = !chair.is_empty();
                    tile
                })
                .collect(),
            ..full_grid()
        }
    }

    /// Type `bytes` into `viewer` on a 21 × 80 terminal: two tiles across,
    /// two down.
    fn type_in(viewer: &mut Viewer, bytes: &[u8]) -> Option<Left> {
        let mut pending = bytes.to_vec();
        let (_, left) = viewer.input(&mut pending, 21, 80);
        left
    }

    fn focused(viewer: &Viewer) -> &str {
        &viewer.tiles[viewer.focus].session.alias
    }

    fn attached(left: Option<Left>) -> Option<String> {
        match left {
            Some(Left::Attach(session, _)) => Some(session.alias),
            _ => None,
        }
    }

    #[tokio::test]
    async fn vim_keys_move_with_counts_pages_and_ends() {
        let names = [
            "s::a", "s::b", "s::c", "s::d", "s::e", "s::f", "s::g", "s::h", "s::i",
        ];
        let mut v = named_grid(&names);
        type_in(&mut v, b"l");
        assert_eq!(focused(&v), "s::b");
        type_in(&mut v, b"3l");
        assert_eq!(focused(&v), "s::e", "a count repeats");
        type_in(&mut v, b"gg");
        assert_eq!(focused(&v), "s::a");
        type_in(&mut v, b"G");
        assert_eq!(focused(&v), "s::i");
        type_in(&mut v, b"5G");
        assert_eq!(focused(&v), "s::e", "the fifth");
        type_in(&mut v, b"2gg");
        assert_eq!(focused(&v), "s::b");
        // Pages of four: L, ], PgDn on; H, [, PgUp back.
        type_in(&mut v, b"L");
        assert_eq!(focused(&v), "s::f");
        type_in(&mut v, b"]");
        assert_eq!(focused(&v), "s::i", "no further than the last");
        type_in(&mut v, b"[H");
        assert_eq!(focused(&v), "s::a");
        type_in(&mut v, b"2j");
        assert_eq!(focused(&v), "s::e", "down two rows of two");
        // A count shows while it is typed; another key forgets it.
        type_in(&mut v, b"1");
        assert!(
            shows(21, 80, &v.paint(21, 80))
                .screen()
                .contents()
                .contains("page 2/3 · 1")
        );
        type_in(&mut v, b"z");
        assert_eq!(v.count, None);
        // `o` attaches in Chat too; Enter attaches in Terminal.
        assert_eq!(attached(type_in(&mut v, b"o")).as_deref(), Some("s::e"));
        type_in(&mut v, b"t");
        assert_eq!(attached(type_in(&mut v, b"\r")).as_deref(), Some("s::e"));
        assert!(matches!(type_in(&mut v, b"q"), Some(Left::Quit)));
        // The footer says what to press.
        let footer = shows(21, 100, &v.paint(21, 100))
            .screen()
            .rows(0, 100)
            .nth(20)
            .unwrap();
        assert!(
            footer.contains("o attach · Tab focus · t chat"),
            "{footer:?}"
        );
    }

    #[tokio::test]
    async fn the_finder_narrows_attaches_shows_and_finds_again() {
        let names = [
            "payments::lead",
            "payments::ledger",
            "senate::main",
            "senate::reviewer",
            "refund::builder",
        ];
        let mut v = named_grid(&names);
        // `/` and what follows in the same read: the finder's.
        assert!(type_in(&mut v, b"/rev").is_none());
        assert_eq!(v.found().len(), 1);
        // Tab: focus its tile, on its page, and close.
        type_in(&mut v, b"\t");
        assert!(v.finder.is_none());
        assert_eq!(focused(&v), "senate::reviewer");
        // Ctrl-P opens it too, Up selects the next match, and Enter attaches.
        type_in(&mut v, b"\x10pay led");
        let found: Vec<&str> = v
            .found()
            .iter()
            .map(|(tile, _)| v.tiles[*tile].session.alias.as_str())
            .collect();
        assert_eq!(found, ["payments::ledger", "payments::lead"], "best first");
        type_in(&mut v, b"\x1b[A");
        assert_eq!(
            attached(type_in(&mut v, b"\r")).as_deref(),
            Some("payments::lead")
        );
        assert!(v.finder.is_none());
        // `n`, `N`: the next, the previous tile the last find matches.
        v.focus = 0;
        type_in(&mut v, b"n");
        assert_eq!(focused(&v), "payments::ledger");
        type_in(&mut v, b"n");
        assert_eq!(focused(&v), "payments::lead", "round the end");
        type_in(&mut v, b"N");
        assert_eq!(focused(&v), "payments::ledger");
        // Esc and Ctrl-C close without moving; nothing matched stays open.
        type_in(&mut v, b"/zzz\r");
        assert!(v.finder.is_some(), "Enter on nothing");
        type_in(&mut v, b"\x1b");
        assert!(v.finder.is_none());
        type_in(&mut v, b"/main\x03");
        assert!(v.finder.is_none());
        assert_eq!(focused(&v), "payments::ledger");
        // Ctrl-] leaves from the finder too.
        assert!(matches!(type_in(&mut v, b"/x\x1d"), Some(Left::Quit)));
    }

    #[tokio::test]
    async fn the_finder_is_a_centred_list_and_fits_any_terminal() {
        let mut v = named_grid(&[
            "payments::lead",
            "payments::ledger",
            "评审::审阅者",
            "senate::main",
        ]);
        type_in(&mut v, b"/led");
        let (rows, cols) = (24, 100);
        let terminal = shows(rows, cols, &v.paint(rows, cols));
        let lines: Vec<String> = terminal.screen().rows(0, cols).collect();
        assert!(
            terminal.screen().cell(1, 0).unwrap().dim(),
            "the grid behind is dimmed"
        );
        let header = lines
            .iter()
            .position(|l| l.contains("Find a session"))
            .unwrap();
        assert!(
            lines[header].contains("╭─") && lines[header].contains("2/4"),
            "{:?}",
            lines[header]
        );
        let prompt = lines
            .iter()
            .position(|line| line.contains("> led"))
            .unwrap();
        assert!(lines[prompt + 1].contains("╰─"));
        assert!(
            lines[prompt - 1].contains("▸ payments::ledger · claude"),
            "best match sits closest to the prompt"
        );
        assert!(
            lines[prompt - 2].contains("♛ payments::lead"),
            "the chair marked"
        );
        // Centred: as far from the left edge as from the right.
        let left = lines[header].find('╭').unwrap();
        let left_cols = lines[header][..left].chars().count();
        assert_eq!(left_cols, (100 - 84) / 2);
        // The chosen line is inverted, a matched letter bold.
        let chosen = prompt - 1;
        let at = lines[chosen].find("ledger").unwrap();
        let col = u16::try_from(Widths::measured([1, 1, 1]).of(&lines[chosen][..at])).unwrap();
        let row = u16::try_from(chosen).unwrap();
        assert!(terminal.screen().cell(row, col).unwrap().inverse());
        assert!(terminal.screen().cell(row, col).unwrap().bold(), "l of led");
        assert!(
            !terminal.screen().cell(row, col + 3).unwrap().bold(),
            "g is not"
        );
        // The cursor stands after `│ > led`.
        assert_eq!(
            terminal.screen().cursor_position(),
            (
                u16::try_from(prompt).unwrap(),
                u16::try_from(left_cols + 1 + 3 + 3).unwrap()
            )
        );
        // Wide characters in the query and the list.
        type_in(&mut v, "\x15审阅".as_bytes());
        let terminal = shows(rows, cols, &v.paint(rows, cols));
        assert!(terminal.screen().contents().contains("▸ ♛ 评审::审阅者"));
        // A narrow, short terminal: the whole width, what rows there are.
        for (rows, cols) in [(6, 20), (3, 10), (2, 30)] {
            let terminal = shows(rows, cols, &v.paint(rows, cols));
            let text = terminal.screen().contents();
            assert!(text.contains("Find") || rows < 4, "{rows}x{cols}: {text:?}");
        }
        // Typing changes only the finder's rows and the status line.
        let before = v.compose(24, 100);
        type_in(&mut v, b"\x15m");
        let after = v.compose(24, 100);
        let patch = after.changes(Some(&before), false);
        assert!(!patch.contains("\x1b[2J"), "no full repaint per key");
        let mut incremental = shows(24, 100, &before.changes(None, false));
        incremental.process(patch.as_bytes());
        assert_eq!(
            incremental.screen().contents(),
            shows(24, 100, &after.changes(None, false))
                .screen()
                .contents()
        );
    }

    #[tokio::test]
    async fn finder_sorts_running_above_stopped_and_caps_height() {
        let mut v = Viewer::new(Mode::Grid, None);
        let mk = |name: &str, state: State| Session {
            key: name.into(),
            primary: name.into(),
            alias: name.into(),
            title: format!("{name} · agy · default · {}", state.label(Locale::En)),
            committee: "c".into(),
            state,
            tty: PathBuf::from(format!("/no-host/{name}/tty")),
            ..Session::default()
        };
        v.list(vec![
            mk("aaa-stopped", State::Stopped),
            mk("bbb-paused", State::Paused),
            mk("ccc-idle", State::Idle),
            mk("ddd-running", State::Running),
            mk("eee-working", State::Working),
        ]);
        type_in(&mut v, b"/");
        let order: Vec<&str> = v
            .found()
            .into_iter()
            .filter_map(|(i, _)| v.tiles.get(i).map(|t| t.session.key.as_str()))
            .collect();
        assert_eq!(
            order,
            [
                "eee-working",
                "ddd-running",
                "ccc-idle",
                "bbb-paused",
                "aaa-stopped"
            ]
        );
        // The list is capped at 14 results, plus the prompt and two borders.
        assert_eq!(finder::height(154), 17);
    }

    #[tokio::test]
    async fn finder_prefers_the_current_committee_and_moves_up_from_its_chair() {
        use crate::ipc::AttentionTier;

        let mut v = named_grid(&[
            "other::outside",
            "local::chair",
            "local::quiet",
            "local::working",
            "local::approval",
            "local::secretary",
        ]);
        for tile in &mut v.tiles {
            let (committee, _) = tile.session.alias.split_once("::").unwrap();
            tile.session.committee = committee.into();
        }
        v.tiles[0].session.state = State::Working;
        v.tiles[3].session.attention_tier = AttentionTier::Working;
        v.tiles[4].session.attention_tier = AttentionTier::NeedsYou;
        v.tiles[5].session.pinned = true;
        v.focus = 3;

        type_in(&mut v, b"/");
        let order: Vec<_> = v.found().into_iter().map(|(i, _)| i).collect();
        assert_eq!(&order[..4], &[1, 4, 3, 2]);

        let selected = |v: &Viewer| {
            let frame = v.compose(24, 100);
            let prompt = usize::from(frame.cursor.unwrap().0);
            let terminal = shows(24, 100, &frame.changes(None, false));
            let lines: Vec<_> = terminal.screen().rows(0, 100).collect();
            assert!(lines[prompt].contains("> "));
            assert!(lines[prompt + 1].contains("╰─"));
            assert!(lines[prompt - 1].contains("local::chair"));
            assert!(lines[prompt - 2].contains("local::approval"));
            assert!(lines[prompt - 3].contains("local::working"));
            lines.into_iter().find(|line| line.contains('▸')).unwrap()
        };
        assert!(selected(&v).contains("▸ ♛ local::chair"));
        type_in(&mut v, b"\x1b[B");
        assert!(selected(&v).contains("▸ ♛ local::chair"));
        type_in(&mut v, b"\x1b[A");
        assert!(selected(&v).contains("▸ local::approval"));
        type_in(&mut v, b"\x1b[B");
        assert!(selected(&v).contains("▸ ♛ local::chair"));

        type_in(&mut v, b"approval");
        assert_eq!(v.found()[0].0, 4, "the query still filters the chair");
        type_in(&mut v, b"\x1b");
        v.focus = 5;
        type_in(&mut v, b"/");
        assert_eq!(
            v.found()[0].0,
            0,
            "the pinned focus gives no committee priority"
        );
    }

    #[tokio::test]
    async fn the_help_lists_the_keys_and_any_key_closes_it() {
        let mut v = named_grid(&["s::a", "s::b"]);
        type_in(&mut v, b"?");
        let text = shows(24, 100, &v.paint(24, 100)).screen().contents();
        for line in [
            "Messaging",
            "i / Enter",
            "Ctrl+K",
            "Ctrl+N",
            "Ctrl+O",
            "Alt+1–9",
            "Ctrl+W",
            "View",
            "Toggle Chat / Terminal",
            "Find a session",
            "Navigation & Control",
            "a/1/2/d",
            "Copy selection",
            "Quit",
        ] {
            assert!(text.contains(line), "{line}: {text}");
        }
        v.locale = Locale::Zh;
        let text = v.paint(24, 100);
        for line in ["消息", "视图", "导航与控制"] {
            assert!(text.contains(line), "{line}: {text}");
        }
        type_in(&mut v, b"q");
        assert!(!v.help, "q closed the help, and did not quit");
        assert!(
            !shows(24, 100, &v.paint(24, 100))
                .screen()
                .contents()
                .contains("关闭帮助")
        );
    }

    /// Whatever is typed in the grid and in the finder, all a session's
    /// host ever receives from the viewer is a request to fit its tile.
    #[tokio::test]
    async fn nothing_typed_in_the_grid_or_the_finder_reaches_a_session() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        #[cfg(unix)]
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(not(unix))]
        let dir = tempfile::tempdir().unwrap();
        let listener =
            crate::local::Listener::bind(dir.path().join(super::super::watch::SOCKET)).unwrap();
        let host = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            // Greet, say the size, and show a prompt.
            let mut hello = vec![1, 1, 0, 24, 0, 80, 2];
            hello.extend_from_slice(&5u16.to_be_bytes());
            hello.extend_from_slice(b"ready");
            stream.write_all(&hello).await.unwrap();
            let mut received = Vec::new();
            stream.read_to_end(&mut received).await.unwrap();
            received
        });
        let mut session = viewer_session("north");
        session.tty = dir.path().join("tty");
        let mut v = full_grid();
        v.render_mode = RenderMode::Terminal;
        v.list(vec![session, viewer_session("south")]);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !shown(&v.tiles[0].shown)
                .mirror
                .as_ref()
                .is_some_and(|m| m.screen().contents().contains("ready"))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let settle = || tokio::time::sleep(Duration::from_millis(50));
        v.paint(21, 80);
        settle().await;
        for typed in [
            &b"rm -rf ~\r"[..],
            b"echo hi\x15\x17\x7f",
            b"/rm -rf ~\x1b[200~paste\r\x1b[201~\x15north\t",
            b"\x1b[97u\x1b[13;5u\x1b[Z\x1bOP",
            "审阅 é \x00\x04\x1a".as_bytes(),
            b"3jggG?x/no\x03jkhl[]HLnNo",
        ] {
            let mut pending = typed.to_vec();
            let _ = v.input(&mut pending, 21, 80);
            v.paint(21, 80);
            settle().await;
        }
        v.paint(30, 100);
        settle().await;
        drop(v);
        let received = tokio::time::timeout(Duration::from_secs(5), host)
            .await
            .unwrap()
            .unwrap();
        assert!(!received.is_empty(), "the tile asked to be fitted");
        assert_eq!(received.len() % 5, 0, "{received:?}");
        for frame in received.chunks(5) {
            assert_eq!(frame[0], 1, "only fit requests: {received:?}");
        }
    }

    #[tokio::test]
    async fn secretary_anchors_the_overlay_and_pills_without_refitting_tiles() {
        let mut v = full_grid();
        v.render_mode = RenderMode::Terminal;
        v.list(vec![viewer_session("demo")]);
        v.widths = Widths::measured([1, 1, 1]);
        let (rows, cols) = (24, 100);
        let closed = v.compose(rows, cols);
        let fit = asked(&v.tiles[0]);
        assert!(matches!(type_in(&mut v, b"\n"), Some(Left::Attach(..))));
        assert!(type_in(&mut v, b"\x0b").is_none());
        assert!(v.secretary.expanded);
        let open = v.compose(rows, cols);
        let overlay = open.overlay.unwrap();
        assert_eq!(overlay, closed.regions.len() - 1);
        assert_eq!(open.regions[overlay].0, (20, 0));
        assert_eq!(open.regions[..overlay], closed.regions[..overlay]);
        assert_eq!(asked(&v.tiles[0]), fit);
        assert_eq!(open.regions.len() - overlay - 1, 3);
        assert!(open.regions[overlay].1.contains("✦ sec"));
        assert!(open.regions[overlay + 1].1.contains("❯"));
        assert!(open.regions[overlay + 2].1.contains("╰"));
        let lines: Vec<_> = shows(rows, cols, &open.changes(None, false))
            .screen()
            .rows(0, cols)
            .collect();
        assert!(lines[23].starts_with("[1] ✦ sec"));
        assert!(lines[23].contains("⏎ send · Esc close"));

        type_in(&mut v, b"\x1b");
        let closed_again = v.compose(rows, cols);
        assert_eq!(closed_again.regions, closed.regions);
        assert!(closed_again.changes(Some(&open), false).contains("\x1b[2J"));

        assert!(type_in(&mut v, b"\x1b[49;3uhello").is_none());
        assert!(v.paint(rows, cols).contains("❯ hello"));
        type_in(&mut v, b"\x1b");
        v.secretary
            .open_conference("conf-example".parse().unwrap(), "Planning");
        v.configure_secretary(
            SecretaryOptions::default().with_overlay_anchor(OverlayAnchor::Right),
        );
        let right = v.compose(rows, cols);
        let right_overlay = right.overlay.unwrap();
        assert_eq!(right.regions[right_overlay].0, (20, 28));
        let lines: Vec<_> = shows(rows, cols, &right.changes(None, false))
            .screen()
            .rows(0, cols)
            .collect();
        assert!(lines[23].starts_with("[1] ✦ sec  [2] ↳ Planning"));
        assert!(lines[23].contains("⏎ send · Esc close"));
        type_in(&mut v, b"\x1b");

        v.notice = Some("Full width notice".into());
        let lines: Vec<_> = shows(rows, cols, &v.paint(rows, cols))
            .screen()
            .rows(0, cols)
            .collect();
        assert_eq!(lines[23].trim_end(), "Full width notice");
        v.notice = None;
        v.locale = Locale::Zh;
        let zh = v.compose(rows, cols);
        assert!(zh.regions.last().unwrap().1.contains("t 对话"));
        assert!(zh.regions.last().unwrap().1.contains("[1] ✦ 秘书"));

        let mut one = Viewer::new(Mode::One, None);
        one.list(vec![viewer_session("demo")]);
        assert!(type_in(&mut one, b"\x1b[107;5u").is_none());
        assert!(one.secretary.expanded);
        assert!(one.compose(rows, cols).overlay.is_some());
    }

    #[tokio::test]
    async fn chat_keys_target_the_focused_native_or_hosted_session() {
        let mut view = full_grid();
        let native = Session {
            committee: "east".into(),
            primary: "agy-native".into(),
            alias: "east::lead".into(),
            chair: true,
            tty: PathBuf::new(),
            ..viewer_session("native")
        };
        let hosted = Session {
            committee: "west".into(),
            primary: "claude-hosted".into(),
            alias: "west::builder".into(),
            ..viewer_session("hosted")
        };
        view.list(vec![native, hosted]);
        view.locale = Locale::En;
        assert!(type_in(&mut view, b"o").is_none());
        assert!(
            view.notice
                .as_deref()
                .unwrap()
                .contains("Chat-only session")
        );
        assert!(type_in(&mut view, b"\x1b[13uhello").is_none());
        let paint = view.paint(24, 100);
        assert!(paint.contains("♛ lead"));
        assert!(!paint.contains("♛ east::lead"));
        assert!(paint.contains("❯ hello"));
        assert!(type_in(&mut view, b"\x0f").is_none());
        type_in(&mut view, b"\x1b");
        view.focus = 1;
        assert!(type_in(&mut view, b"i").is_none());
        assert!(view.paint(24, 100).contains("● builder"));
        assert_eq!(
            attached(type_in(&mut view, b"\x0f")).as_deref(),
            Some("west::builder")
        );
        assert_eq!(
            attached(type_in(&mut view, b"o")).as_deref(),
            Some("west::builder")
        );
        assert_eq!(
            attached(type_in(&mut view, b"t\r")).as_deref(),
            Some("west::builder")
        );
        view.focus = 0;
        assert!(type_in(&mut view, b"\x1b2").is_none());
        assert_eq!(
            attached(type_in(&mut view, b"\x0f")).as_deref(),
            Some("west::builder")
        );
    }

    #[tokio::test]
    async fn unavailable_or_empty_chat_stays_in_theme_until_terminal_toggle() {
        for mode in [Mode::One, Mode::Grid] {
            let mut v = Viewer::new(mode, None);
            v.sidebar.visible = Some(false);
            v.tiles.push(tile("hosted", "raw-pty-marker", false));
            let dir = tempfile::tempdir().unwrap();
            v.timeline_source = Some(TimelineSource::Local(Paths::new(dir.path())));
            let loading = v.paint(24, 100);
            assert!(loading.contains("Loading conversation…"));
            assert!(!loading.contains("raw-pty-marker"));
            for status in [TimelineStatus::Unavailable, TimelineStatus::Available] {
                timeline_state(&v.tiles[0].timeline).status = status;
                let frame = v.compose(24, 100);
                let painted = frame.changes(None, false);
                assert!(painted.contains("Waiting for messages… (press [t] for raw terminal)"));
                let visible = shows(24, 100, &painted).screen().contents();
                assert!(visible.contains("▶ hosted"));
                assert!(!painted.contains("raw-pty-marker"));
                assert!(frame.viewed.is_empty());
            }
            v.locale = Locale::Zh;
            assert!(v.paint(24, 100).contains("等待消息…（按 [t] 切换终端）"));
            type_in(&mut v, b"t");
            assert_eq!(v.render_mode, RenderMode::Terminal);
            assert!(v.paint(24, 100).contains("raw-pty-marker"));
            type_in(&mut v, b"t");
            assert!(!v.paint(24, 100).contains("raw-pty-marker"));
        }
    }

    #[tokio::test]
    async fn timeline_mode_reflows_full_width_and_toggles_to_pty() {
        use crate::ipc::{TimelineItem, TimelineKind, TimelineReply, TimelineUpdate};

        let mut v = full_grid();
        v.list(vec![viewer_session("wide")]);
        // Simulate a narrow 40-col attached PTY mirror.
        {
            let mut st = shown(&v.tiles[0].shown);
            let mut m = Mirror::default();
            m.resize(20, 40);
            m.output(b"raw-pty-only-line");
            st.mirror = Some(m);
            st.received = true;
        }
        // Populate structured timeline with a wide assistant message.
        let wide_msg = "alpha beta gamma delta ".repeat(6);
        {
            let mut tl = timeline_state(&v.tiles[0].timeline);
            tl.apply_page(TimelineReply {
                session_id: "wide".into(),
                runtime: crate::session::Runtime::Claude,
                available: true,
                unavailable_reason: None,
                items: vec![
                    TimelineItem {
                        seq: 1,
                        ts: None,
                        truncated: false,
                        kind: TimelineKind::UserMessage {
                            text: "show wide output".into(),
                        },
                    },
                    TimelineItem {
                        seq: 2,
                        ts: None,
                        truncated: false,
                        kind: TimelineKind::AssistantMessage { text: wide_msg },
                    },
                ],
                first_seq: Some(1),
                last_seq: Some(2),
                has_older: false,
                has_newer: false,
                working: false,
                turns: Vec::new(),
            });
        }
        assert_eq!(v.render_mode, RenderMode::Chat);
        let wide_screen = shows(24, 160, &v.paint(24, 160));
        let wide_text = wide_screen.screen().contents();
        assert!(wide_text.contains("User") && wide_text.contains("◆ wide"));
        assert!(!wide_text.contains("raw-pty-only-line"));
        // Verify content actually spans beyond the 40-col PTY width.
        let longest_body_line = wide_text
            .lines()
            .skip(1)
            .take(22)
            .map(|l| l.trim_end().len())
            .max()
            .unwrap_or(0);
        assert!(
            longest_body_line > 100,
            "expected timeline content to reflow past 100 cols, got {longest_body_line}"
        );

        // Toggling working updates only the header and the reserved bottom
        // status row — the body rows above it never shift or flicker.
        let idle = v.compose(24, 160);
        timeline_state(&v.tiles[0].timeline).apply_update(TimelineUpdate {
            items: Vec::new(),
            working: true,
            reset: false,
        });
        let working = v.compose(24, 160);
        assert!(working.next_header_tick.is_some());
        let without_status = |regions: &[((u16, u16), String)]| {
            regions
                .iter()
                .filter(|((row, col), _)| !(*row == 22 && *col == 0))
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            without_status(&idle.regions[1..]),
            without_status(&working.regions[1..])
        );
        let status_line = working
            .regions
            .iter()
            .find(|((row, col), _)| *row == 22 && *col == 0)
            .map(|(_, s)| s.as_str())
            .unwrap_or("");
        assert!(
            status_line.contains(crate::status::working_verb("wide", 0, Locale::En)),
            "expected reserved bottom status row to show working indicator, got {status_line:?}"
        );

        // Press `t` to switch to raw PTY mirror.
        let mut key_t = b"t".to_vec();
        let (dirty, left) = v.input(&mut key_t, 24, 160);
        assert!(dirty && left.is_none());
        assert_eq!(v.render_mode, RenderMode::Terminal);
        let pty_text = shows(24, 160, &v.paint(24, 160)).screen().contents();
        assert!(pty_text.contains("raw-pty-only-line"));

        // Press `t` again to return to reflowed timeline.
        let mut key_t = b"t".to_vec();
        let _ = v.input(&mut key_t, 24, 160);
        assert_eq!(v.render_mode, RenderMode::Chat);
    }
}
