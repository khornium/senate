//! Reflowed structured conversation view for `senate watch` and read-only
//! attach.
//!
//! Instead of mirroring a raw PTY (whose width is fixed to whichever terminal
//! is attached), this renders the session's live [`TimelineItem`] stream to
//! the full width of the viewer pane, matching the Senate desktop app's
//! structured conversation view.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use senate_core::Locale;
use senate_markdown::{Color, Terminal};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::{Frame, Rect, Widths, erase};
use crate::ipc::{
    IpcClient, Reply, Request, TimelineDirection, TimelineItem, TimelineKind, TimelineReply,
    TimelineToolDetail, TimelineToolStatus, TimelineUpdate,
};
use crate::paths::Paths;

const INITIAL_LIMIT: usize = 120;
const MAX_ITEMS: usize = 400;
const MAX_REASONING_LINES: usize = 4;
const MAX_TOOL_OUTPUT_LINES: usize = 3;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub(super) enum TimelineSource {
    Local(Paths),
    Remote(crate::remote::Client),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum TimelineStatus {
    #[default]
    Loading,
    Available,
    Unavailable,
}

#[derive(PartialEq, Eq)]
pub(super) struct Labels {
    assistant: String,
    user: String,
}

impl Labels {
    pub(super) fn new(session: &super::Session, person: Option<&str>, locale: Locale) -> Self {
        let base = if session.alias.is_empty() {
            &session.primary
        } else {
            &session.alias
        };
        let assistant = if base.is_empty() {
            locale.pick("助手", "Assistant").to_owned()
        } else if session.committee.is_empty() || base.contains("::") {
            base.clone()
        } else {
            format!("{}::{base}", session.committee)
        };
        let user = person.unwrap_or_else(|| locale.pick("用户", "User"));
        Self {
            assistant: format!("◆ {assistant}"),
            user: format!("▸ {user}"),
        }
    }
}

type Style = (u16, bool, bool, Locale, Labels);

/// The rendered timeline, kept by block so a streaming update redraws only
/// the blocks that changed or were added: the tail, nearly always.
#[derive(Default)]
struct CachedLines {
    style: Option<Style>,
    /// The [`TimelineState::generation`] drawn.
    generation: Option<u64>,
    lines: Vec<String>,
    blocks: Vec<Block>,
}

/// Items drawn together, an item or a run of tool calls, and where their
/// lines end. The first `lead` lines separate them from the block before.
struct Block {
    items: Vec<TimelineItem>,
    lead: usize,
    end: usize,
}

fn is_tool(item: &TimelineItem) -> bool {
    matches!(item.kind, TimelineKind::ToolCall { .. })
}

impl CachedLines {
    /// Draw `items`, keeping the blocks drawn before that are unchanged,
    /// from the first block on: blocks trimmed off the front are dropped
    /// and what follows the first change is drawn again.
    fn refresh(&mut self, items: &[TimelineItem], tools_expanded: bool, widths: Widths) {
        let Some((cols, dim, _, locale, ref labels)) = self.style else {
            return;
        };
        let first = items.first().map_or(u64::MAX, |item| item.seq);
        let gone = self
            .blocks
            .iter()
            .take_while(|block| block.items.last().is_some_and(|item| item.seq < first))
            .count();
        let mut kept = 0;
        let mut at = 0;
        for block in &self.blocks[gone..] {
            let n = block.items.len();
            // A run of tool calls that grew is a block to draw again.
            let same = items.get(at..at + n) == Some(&block.items[..])
                && !(block.items.last().is_some_and(is_tool)
                    && items.get(at + n).is_some_and(is_tool));
            if !same {
                break;
            }
            kept += 1;
            at += n;
        }
        let dropped = gone.checked_sub(1).map_or(0, |last| self.blocks[last].end);
        let kept_end = (gone + kept)
            .checked_sub(1)
            .map_or(0, |last| self.blocks[last].end);
        self.lines.truncate(kept_end);
        self.lines.drain(..dropped);
        self.blocks.truncate(gone + kept);
        self.blocks.drain(..gone);
        // The block that now comes first is separated from nothing.
        let lead = if gone > 0 {
            self.blocks
                .first_mut()
                .map_or(0, |block| std::mem::take(&mut block.lead))
        } else {
            0
        };
        self.lines.drain(..lead);
        for block in &mut self.blocks {
            block.end -= dropped + lead;
        }
        render_blocks(
            items,
            at,
            tools_expanded,
            cols,
            ItemLook {
                labels,
                dim,
                locale,
                widths,
            },
            &mut self.lines,
            &mut self.blocks,
        );
    }
}

#[derive(Default)]
pub(super) struct TimelineState {
    pub(super) status: TimelineStatus,
    pub(super) items: Vec<TimelineItem>,
    pub(super) working: bool,
    pub(super) tools_expanded: bool,
    generation: u64,
    pub(super) scroll_from_bottom: usize,
    last_viewport_rows: usize,
    cache: Option<CachedLines>,
}

impl TimelineState {
    pub(super) fn apply_page(&mut self, page: TimelineReply) {
        if !page.available {
            self.status = TimelineStatus::Unavailable;
            self.items.clear();
            self.generation = self.generation.wrapping_add(1);
            return;
        }
        self.status = TimelineStatus::Available;
        self.items = page.items;
        self.working = page.working;
        self.items.sort_by_key(|item| item.seq);
        self.trim();
        self.generation = self.generation.wrapping_add(1);
    }

    pub(super) fn apply_update(&mut self, update: TimelineUpdate) {
        let mut changed =
            self.working != update.working || self.status != TimelineStatus::Available;
        self.status = TimelineStatus::Available;
        self.working = update.working;
        for item in update.items {
            changed = true;
            match self.items.binary_search_by_key(&item.seq, |it| it.seq) {
                Ok(idx) => self.items[idx] = item,
                Err(idx) => self.items.insert(idx, item),
            }
        }
        if changed {
            self.trim();
            self.generation = self.generation.wrapping_add(1);
        }
    }

    fn trim(&mut self) {
        if self.items.len() > MAX_ITEMS {
            let excess = self.items.len() - MAX_ITEMS;
            self.items.drain(..excess);
        }
    }

    pub(super) fn last_seq(&self) -> u64 {
        self.items.last().map_or(0, |item| item.seq)
    }

    pub(super) fn scroll(&mut self, delta: isize) -> bool {
        let total = self.cache.as_ref().map_or(0, |c| c.lines.len());
        let max_scroll = total.saturating_sub(self.last_viewport_rows.max(1));
        let next = if delta >= 0 {
            self.scroll_from_bottom
                .saturating_add(delta as usize)
                .min(max_scroll)
        } else {
            self.scroll_from_bottom.saturating_sub(delta.unsigned_abs())
        };
        let changed = next != self.scroll_from_bottom;
        self.scroll_from_bottom = next;
        changed
    }

    pub(super) fn live(&mut self) -> bool {
        let changed = self.scroll_from_bottom != 0;
        self.scroll_from_bottom = 0;
        changed
    }

    pub(super) fn toggle_tools(&mut self) -> bool {
        self.tools_expanded = !self.tools_expanded;
        self.generation = self.generation.wrapping_add(1);
        true
    }

    #[cfg(test)]
    fn lines(&mut self, cols: u16, dim: bool, locale: Locale, widths: Widths) -> &[String] {
        self.lines_for(
            cols,
            dim,
            locale,
            widths,
            Labels::new(&Default::default(), None, locale),
        )
    }

    /// A new generation in the same style redraws only what changed.
    fn lines_for(
        &mut self,
        cols: u16,
        dim: bool,
        locale: Locale,
        widths: Widths,
        labels: Labels,
    ) -> &[String] {
        let style = (cols, dim, self.tools_expanded, locale, labels);
        let cache = self.cache.get_or_insert_with(CachedLines::default);
        if cache.style.as_ref() != Some(&style) {
            *cache = CachedLines {
                style: Some(style),
                ..CachedLines::default()
            };
        }
        if cache.generation != Some(self.generation) {
            cache.refresh(&self.items, self.tools_expanded, widths);
            cache.generation = Some(self.generation);
        }
        &cache.lines
    }
}

/// Spawn a background task that loads the session's structured timeline and,
/// when `live` is true, streams updates until the handle is aborted.
pub(super) fn spawn_watch(
    source: TimelineSource,
    session_id: String,
    live: bool,
    state: Arc<Mutex<TimelineState>>,
    changed: Arc<Notify>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff = Duration::from_millis(250);
        loop {
            let page = match fetch_page(&source, &session_id).await {
                Ok(page) => page,
                Err(error) => {
                    tracing::debug!(session_id, %error, "timeline fetch failed");
                    {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.status == TimelineStatus::Loading {
                            guard.status = TimelineStatus::Unavailable;
                        }
                    }
                    changed.notify_one();
                    if !live {
                        return;
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                    continue;
                }
            };
            backoff = Duration::from_millis(250);
            let available = page.available;
            let after = {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.apply_page(page);
                guard.last_seq()
            };
            changed.notify_one();
            if !available || !live {
                return;
            }
            match stream_updates(&source, &session_id, after, &state, &changed).await {
                Ok(StreamEnd::Reset) => continue,
                Ok(StreamEnd::Closed) => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Err(_) => {
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                }
            }
        }
    })
}

enum StreamEnd {
    Reset,
    Closed,
}

fn initial_page_request(session_id: &str) -> Request {
    Request::Timeline {
        session_id: session_id.to_owned(),
        direction: TimelineDirection::Tail,
        cursor: None,
        limit: Some(INITIAL_LIMIT),
    }
}

async fn fetch_page(source: &TimelineSource, session_id: &str) -> anyhow::Result<TimelineReply> {
    let request = initial_page_request(session_id);
    match source {
        TimelineSource::Local(paths) => {
            let reply: TimelineReply =
                crate::ipc::request(&paths.socket(), &request, CONNECT_TIMEOUT, CALL_TIMEOUT)
                    .await?;
            Ok(reply)
        }
        TimelineSource::Remote(client) => {
            let reply = client.app_call(&request, false, CALL_TIMEOUT).await?;
            match (reply.ok, reply.result, reply.error) {
                (true, Some(value), _) => Ok(serde_json::from_value(value)?),
                (false, _, Some(err)) => anyhow::bail!("{}", err.message),
                _ => anyhow::bail!("empty timeline reply"),
            }
        }
    }
}

async fn stream_updates(
    source: &TimelineSource,
    session_id: &str,
    after: u64,
    state: &Arc<Mutex<TimelineState>>,
    changed: &Arc<Notify>,
) -> anyhow::Result<StreamEnd> {
    match source {
        TimelineSource::Local(paths) => {
            let client = IpcClient::connect(&paths.socket(), CONNECT_TIMEOUT).await?;
            let mut stream = client
                .timeline_watch(session_id.to_owned(), after, CALL_TIMEOUT)
                .await?;
            while let Some(update) = stream.next().await? {
                if update.reset {
                    return Ok(StreamEnd::Reset);
                }
                {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.apply_update(update);
                }
                changed.notify_one();
            }
            Ok(StreamEnd::Closed)
        }
        TimelineSource::Remote(client) => {
            let stream = client
                .app_stream(crate::remote::AppStream::Timeline {
                    session_id: session_id.to_owned(),
                    after,
                })
                .await?;
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line).await?;
                if n == 0 {
                    return Ok(StreamEnd::Closed);
                }
                if let Ok(update) = serde_json::from_str::<TimelineUpdate>(&line) {
                    if update.reset {
                        return Ok(StreamEnd::Reset);
                    }
                    {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.apply_update(update);
                    }
                    changed.notify_one();
                } else if let Ok(reply) = serde_json::from_str::<Reply>(&line)
                    && !reply.ok
                {
                    let msg = reply
                        .error
                        .map_or_else(|| "timeline stream failed".into(), |e| e.message);
                    anyhow::bail!("{msg}");
                }
            }
        }
    }
}

// ----- rendering -------------------------------------------------------------

pub(super) struct TimelineLook {
    pub dim: bool,
    pub locale: Locale,
    pub widths: Widths,
    pub spinner: Option<super::header::Spinner>,
    pub labels: Labels,
}

/// Paint `timeline` into `area`, pinned to the bottom unless scrolled up.
pub(super) fn paint_timeline(
    frame: &mut Frame,
    timeline: &mut TimelineState,
    area: Rect,
    look: TimelineLook,
) {
    let TimelineLook {
        dim,
        locale,
        widths,
        spinner,
        labels,
    } = look;
    if area.rows == 0 || area.cols == 0 {
        return;
    }
    // Reserve the bottom row for the live working indicator (when at least 2
    // rows are available) so toggling working state never shifts or flickers
    // the conversation lines above it.
    let has_status_slot = area.rows >= 2;
    let content_rows = if has_status_slot {
        area.rows - 1
    } else {
        area.rows
    };
    let viewport = usize::from(content_rows);
    timeline.last_viewport_rows = viewport;
    let scroll = timeline.scroll_from_bottom;
    let lines = timeline.lines_for(area.cols, dim, locale, widths, labels);
    let total = lines.len();
    let max_scroll = total.saturating_sub(viewport);
    let clamped_scroll = scroll.min(max_scroll);
    let end = total.saturating_sub(clamped_scroll);
    let start = end.saturating_sub(viewport);

    let reset = if dim { "\x1b[0;2m" } else { "\x1b[0m" };
    for row in 0..content_rows {
        let out = frame.region(area.row + row, area.col);
        out.push_str(reset);
        erase(out, area.cols);
        if let Some(line) = lines.get(start + usize::from(row)) {
            out.push_str(line);
        }
        out.push_str("\x1b[0m");
    }
    if has_status_slot {
        let out = frame.region(area.row + content_rows, area.col);
        out.push_str(reset);
        erase(out, area.cols);
        if let Some((icon, label)) = spinner {
            let style = if dim { "\x1b[0;2m" } else { "\x1b[0;36m" };
            out.push_str(&clip_ansi(
                &format!("{style}  {icon} {label}\x1b[0m"),
                usize::from(area.cols),
                widths,
            ));
        }
        out.push_str("\x1b[0m");
    }
    timeline.scroll_from_bottom = clamped_scroll;
}

/// Draw `items` from `index` on, the items before it drawn already, onto
/// `out`, recording each block drawn in `blocks`.
fn render_blocks(
    items: &[TimelineItem],
    mut index: usize,
    tools_expanded: bool,
    cols: u16,
    look: ItemLook<'_>,
    out: &mut Vec<String>,
    blocks: &mut Vec<Block>,
) {
    let ItemLook {
        dim,
        locale,
        widths,
        ..
    } = look;
    let width = usize::from(cols).max(4);
    let content_width = width.saturating_sub(3).max(2);
    let color = if dim { Color::None } else { Color::Ansi256 };
    let terminal = Terminal::new(content_width, color);

    let rule_w = widths.of("─").max(1);
    let rule_cols = width.saturating_sub(4);
    let turn_rule = format!("\x1b[0;2m  {}\x1b[0m", "─".repeat(rule_cols / rule_w));

    while index < items.len() {
        let item = &items[index];
        let start = out.len();
        if index > 0 {
            if is_turn_start(&item.kind) {
                out.push(String::new());
                out.push(clip_ansi(&turn_rule, width, widths));
                out.push(String::new());
            } else if needs_gap(&items[index - 1].kind, &item.kind) {
                out.push(String::new());
            }
        }
        let lead = out.len() - start;
        let end = if is_tool(item) {
            index
                + 1
                + items[index + 1..]
                    .iter()
                    .take_while(|item| is_tool(item))
                    .count()
        } else {
            index + 1
        };
        let group = &items[index..end];
        if group.len() >= 2 && !tools_expanded {
            render_collapsed_tool_group(group, width, dim, locale, widths, out);
        } else {
            if group.len() >= 2 {
                let header = locale.pick(
                    format!("  ▾ {} 次工具调用 · [e]收起", group.len()),
                    format!("  ▾ {} tool calls · [e] collapse", group.len()),
                );
                out.push(clip_ansi(
                    &format!("\x1b[0;2m{header}\x1b[0m"),
                    width,
                    widths,
                ));
            }
            for item in group {
                render_item(item, terminal, width, content_width, look, out);
            }
        }
        blocks.push(Block {
            items: group.to_vec(),
            lead,
            end: out.len(),
        });
        index = end;
    }
}

fn render_collapsed_tool_group(
    group: &[TimelineItem],
    width: usize,
    dim: bool,
    locale: Locale,
    widths: Widths,
    out: &mut Vec<String>,
) {
    let mut running_name: Option<&str> = None;
    let mut failed = 0usize;
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for item in group {
        if let TimelineKind::ToolCall { name, status, .. } = &item.kind {
            match status {
                TimelineToolStatus::Running => running_name = Some(name.as_str()),
                TimelineToolStatus::Failed => failed += 1,
                TimelineToolStatus::Completed => {}
            }
            if let Some((_, count)) = counts.iter_mut().find(|(n, _)| *n == name.as_str()) {
                *count += 1;
            } else {
                counts.push((name.as_str(), 1));
            }
        }
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let breakdown = counts
        .iter()
        .take(3)
        .map(|(name, count)| {
            if *count > 1 {
                format!("{name} ×{count}")
            } else {
                (*name).to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let extra = if counts.len() > 3 { ", …" } else { "" };

    let (icon, color_code) = if running_name.is_some() {
        ("⋯", if dim { "2" } else { "33" })
    } else if failed > 0 {
        ("✗", if dim { "2" } else { "31" })
    } else {
        ("✓", if dim { "2" } else { "32" })
    };
    let count_label = locale.pick(
        format!("{} 次工具调用", group.len()),
        format!("{} tool calls", group.len()),
    );
    let active_note = match running_name {
        Some(name) => locale.pick(format!("运行中 {name} · "), format!("running {name} · ")),
        None => String::new(),
    };
    let fail_note = if failed > 0 {
        locale.pick(format!("{failed} 失败 · "), format!("{failed} failed · "))
    } else {
        String::new()
    };
    let hint = locale.pick("[e]展开", "[e]xpand");
    // Keep collapsed tool groups strictly 1 line so fast commands starting and
    // finishing never shift the surrounding Chat viewport up and down.
    let line = format!(
        "\x1b[0;2m  ▸ \x1b[0;{color_code}m{icon} \x1b[0;1m{count_label}\x1b[0;2m ({active_note}{fail_note}{breakdown}{extra}) · {hint}\x1b[0m"
    );
    out.push(clip_ansi(&line, width, widths));
}

fn is_turn_start(kind: &TimelineKind) -> bool {
    matches!(
        kind,
        TimelineKind::UserMessage { .. } | TimelineKind::SenateMessage { .. }
    )
}

fn needs_gap(prev: &TimelineKind, next: &TimelineKind) -> bool {
    !matches!(
        (prev, next),
        (TimelineKind::ToolCall { .. }, TimelineKind::ToolCall { .. })
    )
}

fn format_ts(ts: Option<chrono::DateTime<chrono::Utc>>) -> Option<String> {
    ts.map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
}

fn header_line(
    style: &str,
    label: &str,
    ts: Option<chrono::DateTime<chrono::Utc>>,
    width: usize,
    widths: Widths,
) -> String {
    let left = format!("  {label}");
    let Some(stamp) = format_ts(ts) else {
        return clip_ansi(&format!("{style}{left}\x1b[0m"), width, widths);
    };
    let left_w = widths.of(&left);
    let stamp_w = widths.of(&stamp);
    if width > left_w + stamp_w + 3 {
        let gap = width.saturating_sub(left_w + stamp_w + 2);
        clip_ansi(
            &format!("{style}{left}\x1b[0;2m{}{stamp}\x1b[0m", " ".repeat(gap)),
            width,
            widths,
        )
    } else {
        clip_ansi(&format!("{style}{left}\x1b[0m"), width, widths)
    }
}

/// How timeline items are drawn: dimmed or not, in which language, and
/// with which glyph widths.
#[derive(Clone, Copy)]
struct ItemLook<'a> {
    labels: &'a Labels,
    dim: bool,
    locale: Locale,
    widths: Widths,
}

fn render_item(
    item: &TimelineItem,
    terminal: Terminal,
    width: usize,
    content_width: usize,
    look: ItemLook<'_>,
    out: &mut Vec<String>,
) {
    let ItemLook {
        dim,
        locale,
        widths,
        ..
    } = look;
    let dim_prefix = if dim { "\x1b[0;2m" } else { "\x1b[0m" };
    match &item.kind {
        TimelineKind::UserMessage { text } => {
            let header = &look.labels.user;
            let style = if dim { "\x1b[0;2;1m" } else { "\x1b[0;1;36m" };
            out.push(header_line(style, header, item.ts, width, widths));
            let bar = if dim {
                "\x1b[0;2m  ▎ \x1b[0;2m"
            } else {
                "\x1b[0;36m  ▎ \x1b[0m"
            };
            let wrap_width = width.saturating_sub(5).max(2);
            for raw in text.lines() {
                if raw.trim().is_empty() {
                    out.push(clip_ansi(bar, width, widths));
                    continue;
                }
                for wrapped in textwrap::wrap(raw, wrap_width) {
                    out.push(clip_ansi(&format!("{bar}{wrapped}\x1b[0m"), width, widths));
                }
            }
        }
        TimelineKind::AssistantMessage { text } => {
            let header = &look.labels.assistant;
            let style = if dim { "\x1b[0;2;1m" } else { "\x1b[0;1;32m" };
            out.push(header_line(style, header, item.ts, width, widths));
            let rendered = crate::format::markdown_for(terminal, text);
            for line in rendered.lines() {
                out.push(clip_ansi(
                    &format!("{dim_prefix}  {line}\x1b[0m"),
                    width,
                    widths,
                ));
            }
        }
        TimelineKind::Reasoning { text } => {
            let header = locale.pick("◇ 思考", "◇ Thinking");
            out.push(clip_ansi(
                &format!("\x1b[0;2;3m  {header}\x1b[0m"),
                width,
                widths,
            ));
            let wrap_width = content_width.saturating_sub(3).max(2);
            let mut lines = Vec::new();
            for raw in text.lines() {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                for wrapped in textwrap::wrap(trimmed, wrap_width) {
                    lines.push(wrapped.into_owned());
                }
            }
            let total = lines.len();
            for line in lines.into_iter().take(MAX_REASONING_LINES) {
                out.push(clip_ansi(
                    &format!("\x1b[0;2m    {line}\x1b[0m"),
                    width,
                    widths,
                ));
            }
            if total > MAX_REASONING_LINES {
                let more = total - MAX_REASONING_LINES;
                let note = locale.pick(
                    format!("    … +{more} 行思考"),
                    format!("    … +{more} reasoning lines"),
                );
                out.push(clip_ansi(&format!("\x1b[0;2m{note}\x1b[0m"), width, widths));
            }
        }
        TimelineKind::ToolCall {
            name,
            status,
            output,
            detail,
            ..
        } => {
            let (icon, color_code) = match status {
                TimelineToolStatus::Running => ("⋯", if dim { "2" } else { "33" }),
                TimelineToolStatus::Completed => ("✓", if dim { "2" } else { "32" }),
                TimelineToolStatus::Failed => ("✗", if dim { "2" } else { "31" }),
            };
            let (summary, shell_output) = match detail {
                TimelineToolDetail::Shell {
                    command, output, ..
                } => (one_line(command), output.as_deref()),
                TimelineToolDetail::Read { path }
                | TimelineToolDetail::Write { path }
                | TimelineToolDetail::Edit { path, .. } => (one_line(path), None),
                TimelineToolDetail::Search { query } => (one_line(query), None),
                TimelineToolDetail::Fetch { url } => (one_line(url), None),
                TimelineToolDetail::SubAgent { description } => (one_line(description), None),
                TimelineToolDetail::Other { summary } => (one_line(summary), None),
            };
            let line = if summary.is_empty() {
                format!("\x1b[0;{color_code}m  {icon} \x1b[0;1m{name}\x1b[0m")
            } else {
                format!("\x1b[0;{color_code}m  {icon} \x1b[0;1m{name}\x1b[0;2m {summary}\x1b[0m")
            };
            out.push(clip_ansi(&line, width, widths));
            // Keep completed tool calls compact (1-line, matching the native app);
            // expand trailing output only while running or on failure.
            let expand_output = matches!(
                status,
                TimelineToolStatus::Running | TimelineToolStatus::Failed
            );
            if expand_output && let Some(body) = shell_output.or(output.as_deref()) {
                let wrap_width = content_width.saturating_sub(4).max(2);
                let mut body_lines = Vec::new();
                for raw in body.lines() {
                    if raw.trim().is_empty() {
                        continue;
                    }
                    for wrapped in textwrap::wrap(raw, wrap_width) {
                        body_lines.push(wrapped.into_owned());
                    }
                }
                let total = body_lines.len();
                let skip = total.saturating_sub(MAX_TOOL_OUTPUT_LINES);
                if skip > 0 {
                    let note = locale.pick(
                        format!("    │ … 省略前 {skip} 行"),
                        format!("    │ … {skip} earlier lines"),
                    );
                    out.push(clip_ansi(&format!("\x1b[0;2m{note}\x1b[0m"), width, widths));
                }
                for b in body_lines.into_iter().skip(skip) {
                    out.push(clip_ansi(
                        &format!("\x1b[0;2m    │ {b}\x1b[0m"),
                        width,
                        widths,
                    ));
                }
            }
        }
        TimelineKind::SenateMessage {
            committee,
            seq,
            from,
            text,
            ..
        } => {
            let mut label = String::from("◈ Senate");
            if let Some(c) = committee {
                label.push_str(" · ");
                label.push_str(c);
            }
            if let Some(s) = seq {
                label.push_str(&format!(" #{s}"));
            }
            if let Some(f) = from {
                label.push_str(" · ");
                label.push_str(f);
            }
            let style = if dim { "\x1b[0;2;1m" } else { "\x1b[0;1;35m" };
            out.push(header_line(style, &label, item.ts, width, widths));
            let bar = if dim {
                "\x1b[0;2m  ▎ "
            } else {
                "\x1b[0;35m  ▎ \x1b[0m"
            };
            let wrap_width = width.saturating_sub(5).max(2);
            let md_term = Terminal::new(wrap_width, if dim { Color::None } else { Color::Ansi256 });
            let rendered = crate::format::markdown_for(md_term, text);
            for line in rendered.lines() {
                out.push(clip_ansi(&format!("{bar}{line}\x1b[0m"), width, widths));
            }
        }
        TimelineKind::Todo { items } => {
            let header = locale.pick("☑ 待办", "☑ To do");
            let style = if dim { "\x1b[0;2;1m" } else { "\x1b[0;1;34m" };
            out.push(clip_ansi(
                &format!("{style}  {header}\x1b[0m"),
                width,
                widths,
            ));
            let wrap_width = width.saturating_sub(7).max(2);
            for todo in items {
                let mark = match todo.status.as_str() {
                    "completed" | "done" => "[x]",
                    "in_progress" => "[~]",
                    _ => "[ ]",
                };
                for (i, wrapped) in textwrap::wrap(&todo.text, wrap_width)
                    .into_iter()
                    .enumerate()
                {
                    let prefix = if i == 0 {
                        format!("   {mark} ")
                    } else {
                        "       ".into()
                    };
                    out.push(clip_ansi(
                        &format!("{dim_prefix}{prefix}{wrapped}\x1b[0m"),
                        width,
                        widths,
                    ));
                }
            }
        }
        TimelineKind::Notice { text, .. } => {
            let header = locale.pick("ℹ 提示", "ℹ Notice");
            let style = if dim { "\x1b[0;2m" } else { "\x1b[0;33m" };
            out.push(clip_ansi(
                &format!("{style}  {header}\x1b[0m"),
                width,
                widths,
            ));
            for raw in text.lines() {
                for wrapped in textwrap::wrap(raw, content_width) {
                    out.push(clip_ansi(
                        &format!("\x1b[0;2m  {wrapped}\x1b[0m"),
                        width,
                        widths,
                    ));
                }
            }
        }
    }
}

fn one_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Clip an ANSI-styled line to at most `max_cols` display columns without
/// breaking CSI SGR sequences or splitting wide glyphs.
pub(super) fn clip_ansi(line: &str, max_cols: usize, widths: Widths) -> String {
    let mut out = String::with_capacity(line.len().min(max_cols * 4));
    let mut used = 0;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            let start = i;
            i += 2;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
                out.push_str(&line[start..i]);
            }
            continue;
        }
        let Some(ch) = line[i..].chars().next() else {
            break;
        };
        let len = ch.len_utf8();
        i += len;
        if ch.is_control() {
            continue;
        }
        let w = widths.of(ch.encode_utf8(&mut [0; 4]));
        if used + w > max_cols {
            break;
        }
        out.push(ch);
        used += w;
    }
    if !out.ends_with("\x1b[0m") {
        out.push_str("\x1b[0m");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_ansi_preserves_escapes_and_limits_width() {
        let styled = "\x1b[1;32mhello world\x1b[0m";
        let clipped = clip_ansi(styled, 5, Widths::WIDEST);
        assert_eq!(clipped, "\x1b[1;32mhello\x1b[0m");
    }

    #[test]
    fn timeline_reflows_to_wide_viewport() {
        let mut state = TimelineState::default();
        let long_text = "word ".repeat(40);
        state.apply_page(TimelineReply {
            session_id: "s1".into(),
            runtime: crate::session::Runtime::Claude,
            available: true,
            unavailable_reason: None,
            items: vec![TimelineItem {
                seq: 1,
                ts: None,
                truncated: false,
                kind: TimelineKind::AssistantMessage { text: long_text },
            }],
            first_seq: Some(1),
            last_seq: Some(1),
            has_older: false,
            has_newer: false,
            working: false,
            turns: Vec::new(),
        });
        let narrow = state.lines(60, false, Locale::En, Widths::WIDEST).len();
        let wide = state.lines(180, false, Locale::En, Widths::WIDEST).len();
        assert!(
            wide < narrow,
            "expected wide viewport ({wide} lines) to reflow into fewer lines than narrow ({narrow} lines)"
        );
    }

    #[test]
    fn timeline_merges_updates_by_seq_and_scrolls() {
        let mut state = TimelineState::default();
        state.apply_page(TimelineReply {
            session_id: "s1".into(),
            runtime: crate::session::Runtime::Claude,
            available: true,
            unavailable_reason: None,
            items: vec![TimelineItem {
                seq: 1,
                ts: None,
                truncated: false,
                kind: TimelineKind::ToolCall {
                    call_id: "c1".into(),
                    name: "Bash".into(),
                    status: TimelineToolStatus::Running,
                    output: None,
                    detail: TimelineToolDetail::Shell {
                        command: "cargo test".into(),
                        cwd: None,
                        output: None,
                        exit_code: None,
                    },
                },
            }],
            first_seq: Some(1),
            last_seq: Some(1),
            has_older: false,
            has_newer: false,
            working: false,
            turns: Vec::new(),
        });
        state.apply_update(TimelineUpdate {
            items: vec![TimelineItem {
                seq: 1,
                ts: None,
                truncated: false,
                kind: TimelineKind::ToolCall {
                    call_id: "c1".into(),
                    name: "Bash".into(),
                    status: TimelineToolStatus::Completed,
                    output: Some("ok".into()),
                    detail: TimelineToolDetail::Shell {
                        command: "cargo test".into(),
                        cwd: None,
                        output: None,
                        exit_code: Some(0),
                    },
                },
            }],
            working: true,
            reset: false,
        });
        assert_eq!(state.items.len(), 1);
        let lines = state.lines(100, false, Locale::En, Widths::WIDEST);
        assert!(lines.iter().any(|l| l.contains("✓") && l.contains("Bash")));
        assert!(!lines.iter().any(|l| l.contains("working")));
    }

    #[test]
    fn consecutive_tool_calls_collapse_by_default_and_expand_on_toggle() {
        let make_tool = |seq: u64, name: &str, status: TimelineToolStatus| TimelineItem {
            seq,
            ts: None,
            truncated: false,
            kind: TimelineKind::ToolCall {
                call_id: format!("c{seq}"),
                name: name.into(),
                status,
                output: None,
                detail: TimelineToolDetail::Other {
                    summary: format!("step-{seq}"),
                },
            },
        };
        let mut state = TimelineState::default();
        state.apply_page(TimelineReply {
            session_id: "s-tools".into(),
            runtime: crate::session::Runtime::Codex,
            available: true,
            unavailable_reason: None,
            items: vec![
                make_tool(1, "exec_command", TimelineToolStatus::Completed),
                make_tool(2, "exec_command", TimelineToolStatus::Completed),
                make_tool(3, "apply_patch", TimelineToolStatus::Running),
            ],
            first_seq: Some(1),
            last_seq: Some(3),
            has_older: false,
            has_newer: false,
            working: true,
            turns: Vec::new(),
        });

        let collapsed = state.lines(100, false, Locale::En, Widths::WIDEST).to_vec();
        assert_eq!(
            collapsed.len(),
            1,
            "collapsed group must stay strictly 1 line to avoid vertical bounce: {collapsed:?}"
        );
        assert!(collapsed[0].contains("3 tool calls"));
        assert!(collapsed[0].contains("running apply_patch"));
        assert!(collapsed[0].contains("exec_command ×2"));
        assert!(collapsed[0].contains("[e]xpand"));

        state.toggle_tools();
        let expanded = state.lines(100, false, Locale::En, Widths::WIDEST).to_vec();
        assert_eq!(expanded.len(), 4, "header + 3 tool calls: {expanded:?}");
        assert!(expanded[0].contains("▾ 3 tool calls"));
        assert!(expanded.iter().any(|l| l.contains("step-1")));
        assert!(expanded.iter().any(|l| l.contains("step-2")));
    }

    fn item(seq: u64, kind: TimelineKind) -> TimelineItem {
        TimelineItem {
            seq,
            ts: None,
            truncated: false,
            kind,
        }
    }

    fn text(seq: u64, user: bool, text: &str) -> TimelineItem {
        let text = text.to_owned();
        item(
            seq,
            if user {
                TimelineKind::UserMessage { text }
            } else {
                TimelineKind::AssistantMessage { text }
            },
        )
    }

    fn tool(seq: u64, status: TimelineToolStatus) -> TimelineItem {
        item(
            seq,
            TimelineKind::ToolCall {
                call_id: format!("c{seq}"),
                name: "exec_command".into(),
                status,
                output: None,
                detail: TimelineToolDetail::Other {
                    summary: format!("step-{seq}"),
                },
            },
        )
    }

    fn update(state: &mut TimelineState, items: Vec<TimelineItem>) {
        state.apply_update(TimelineUpdate {
            items,
            working: true,
            reset: false,
        });
    }

    /// The lines as drawn from nothing.
    fn drawn_whole(state: &TimelineState, cols: u16) -> Vec<String> {
        let mut whole = CachedLines {
            style: Some((
                cols,
                false,
                state.tools_expanded,
                Locale::En,
                Labels::new(&Default::default(), None, Locale::En),
            )),
            ..CachedLines::default()
        };
        whole.refresh(&state.items, state.tools_expanded, Widths::WIDEST);
        whole.lines
    }

    #[test]
    fn streaming_updates_redraw_only_the_tail_and_match_a_whole_redraw() {
        let mut state = TimelineState::default();
        update(
            &mut state,
            vec![
                text(1, true, "first question"),
                text(2, false, "a **long** answer"),
                tool(3, TimelineToolStatus::Completed),
            ],
        );
        state.lines(80, false, Locale::En, Widths::WIDEST);
        // Mark the first block's lines: a block kept is not drawn again.
        let mark = |state: &mut TimelineState| {
            let cache = state.cache.as_mut().unwrap();
            let end = cache.blocks[0].end;
            for line in &mut cache.lines[..end] {
                line.push_str("<kept>");
            }
        };
        let kept = |state: &mut TimelineState| {
            state.lines(80, false, Locale::En, Widths::WIDEST)[0].ends_with("<kept>")
        };
        let strip = |lines: &[String]| -> Vec<String> {
            lines.iter().map(|l| l.replace("<kept>", "")).collect()
        };
        mark(&mut state);

        let steps: Vec<Vec<TimelineItem>> = vec![
            // A lone tool call becomes a group, then finishes running.
            vec![tool(4, TimelineToolStatus::Running)],
            vec![tool(4, TimelineToolStatus::Completed)],
            // A streaming answer grows, and a new turn starts.
            vec![text(5, false, "partial")],
            vec![text(5, false, "partial and more")],
            vec![text(6, true, "next question")],
            // An item in the middle changes.
            vec![text(2, false, "an edited answer")],
        ];
        for (at, items) in steps.into_iter().enumerate() {
            update(&mut state, items);
            assert!(kept(&mut state), "step {at}: the first block is unchanged");
            let lines = strip(state.lines(80, false, Locale::En, Widths::WIDEST));
            assert_eq!(lines, drawn_whole(&state, 80), "step {at}");
        }

        // Toggling tools or a new width draws everything again.
        state.toggle_tools();
        assert!(!kept(&mut state));
        for cols in [80, 60] {
            let lines = state
                .lines(cols, false, Locale::En, Widths::WIDEST)
                .to_vec();
            assert_eq!(lines, drawn_whole(&state, cols));
        }
    }

    #[test]
    fn items_trimmed_off_the_front_drop_their_blocks_and_keep_the_rest() {
        let mut state = TimelineState::default();
        let turns: Vec<_> = (1..=MAX_ITEMS as u64)
            .map(|seq| text(seq, seq % 3 == 1, &format!("item {seq}")))
            .collect();
        update(&mut state, turns);
        state.lines(80, false, Locale::En, Widths::WIDEST);
        let last = state.cache.as_ref().unwrap().lines.len() - 1;
        state.cache.as_mut().unwrap().lines[last].push_str("<kept>");
        // Two appended: two trimmed, the first now a reply after a gap.
        update(
            &mut state,
            vec![
                text(MAX_ITEMS as u64 + 1, false, "more"),
                text(MAX_ITEMS as u64 + 2, true, "again"),
            ],
        );
        assert_eq!(state.items.first().unwrap().seq, 3);
        let lines = state.lines(80, false, Locale::En, Widths::WIDEST).to_vec();
        assert!(lines.iter().any(|l| l.ends_with("<kept>")), "the rest kept");
        let lines: Vec<_> = lines.iter().map(|l| l.replace("<kept>", "")).collect();
        assert_eq!(lines, drawn_whole(&state, 80));
        assert!(!lines[0].is_empty(), "nothing separates the first block");
    }

    #[test]
    fn initial_page_uses_tail_direction_without_cursor() {
        assert!(matches!(
            initial_page_request("s-1"),
            Request::Timeline {
                direction: TimelineDirection::Tail,
                cursor: None,
                ..
            }
        ));
    }
}
