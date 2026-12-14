//! The committee Brief and the person's Inbox, in the main pane of
//! `senate watch`.
//!
//! Selecting a committee's header row in the sidebar shows its Brief
//! ([`senate_core::Brief`]): the top of mind, decisions (or, while none is
//! recorded, what agents noted as decided), open questions, the latest
//! checkpoints (marked stale under a newer unanswered question) and the
//! members with their duties. The Inbox row at the top of the sidebar shows
//! what waits on the person: permission prompts, escalations, delivered
//! work awaiting their acceptance, and threads with something addressed to
//! them they have not seen. Both are read from the daemon in the background
//! (`brief`, `inbox`), the way `senate brief` and `senate inbox` read them.
//!
//! | key | Brief | Inbox |
//! | --- | --- | --- |
//! | `↑` `↓`, `k` `j` | scroll (pane focused) | select (pane focused) |
//! | PgUp / PgDn | scroll a page | a page of items |
//! | Enter | the committee's sessions | jump to the item's session or committee |
//! | `a` | | accept (archive) delivered work; answer a prompt |
use super::timeline::clip_ansi;
use super::*;
use crate::ipc::{InboxReply, Posted, Request, SessionSelector};
use chrono::{DateTime, Utc};
use senate_core::{
    Address, Brief, CommitteeId, EventId, PresenceState, Seq, StatusPayload, StatusState,
};
use senate_markdown::{Color, Terminal};
use std::cell::Cell;
use std::collections::BTreeSet;

/// How often the Inbox is read again.
const INBOX_EVERY: Duration = Duration::from_secs(10);
const CONNECT: Duration = Duration::from_secs(3);
const CALL: Duration = Duration::from_secs(10);
const AMBER: &str = "\x1b[0;33m";
const DIM: &str = "\x1b[0;2m";

/// What the main pane shows instead of tiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pane<'a> {
    Brief(&'a str),
    Inbox,
}

/// Why an Inbox item waits on the person, most pressing first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Need {
    /// A session asks permission for a tool.
    Prompt,
    /// An agent escalated a thread to the person.
    Escalation,
    /// Delivered work waits on the person's acceptance.
    Acceptance,
    /// Something addressed to the person they have not seen.
    Unread,
}

impl Need {
    fn glyph(self) -> &'static str {
        match self {
            Self::Prompt => "✋",
            Self::Escalation => "⚑",
            Self::Acceptance => "◆",
            Self::Unread => "●",
        }
    }

    fn label(self, locale: Locale) -> &'static str {
        match self {
            Self::Prompt => locale.pick("待批准", "approval"),
            Self::Escalation => locale.pick("已上报", "escalated"),
            Self::Acceptance => locale.pick("待验收", "to accept"),
            Self::Unread => locale.pick("未读", "unread"),
        }
    }
}

/// One thing in the Inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct NeedsYou {
    pub need: Need,
    pub committee: String,
    /// The thread, for all but a prompt.
    pub root: Option<Seq>,
    pub title: String,
    /// The session it is about, when one is listed.
    pub tile: Option<usize>,
    pub since: Option<DateTime<Utc>>,
}

/// The Brief and Inbox panes' state.
#[derive(Default)]
pub(super) struct Governance {
    /// The Inbox is the sidebar's selection.
    pub inbox: bool,
    /// Each committee's inbox as the daemon last gave it.
    replies: Arc<Mutex<BTreeMap<String, InboxReply>>>,
    inbox_at: Option<Instant>,
    inbox_task: Option<JoinHandle<()>>,
    /// Threads accepted here, left out until the next read shows them gone.
    accepted: Arc<Mutex<BTreeSet<(String, Seq)>>>,
    /// The selected Inbox item.
    pub selected: usize,
    /// The Brief's first row shown, and the most it can be.
    offset: Cell<usize>,
    max_offset: Cell<usize>,
    /// What a background call said, shown in the footer until the next key.
    pub flash: Arc<Mutex<Option<String>>>,
}

impl Governance {
    pub(super) fn inbox_person(&self) -> Option<String> {
        lock(&self.replies)
            .values()
            .next()
            .map(|reply| person_handle(reply.person.as_ref()))
    }

    pub(super) fn reset_scroll(&self) {
        self.offset.set(0);
    }

    fn scroll(&self, delta: isize) -> bool {
        let before = self.offset.get();
        let after = before
            .saturating_add_signed(delta)
            .min(self.max_offset.get());
        self.offset.set(after);
        before != after
    }

    pub(super) fn flash(&self) -> Option<String> {
        lock(&self.flash).clone()
    }

    pub(super) fn clear_flash(&self) {
        lock(&self.flash).take();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One daemon call, local or through the paired remote.
pub(super) async fn call<T: serde::de::DeserializeOwned>(
    source: &TimelineSource,
    request: &Request,
) -> anyhow::Result<T> {
    match source {
        TimelineSource::Local(paths) => {
            Ok(crate::ipc::request(&paths.socket(), request, CONNECT, CALL).await?)
        }
        TimelineSource::Remote(client) => {
            let reply = client.app_call(request, false, CALL).await?;
            match (reply.ok, reply.result, reply.error) {
                (true, Some(value), _) => Ok(serde_json::from_value(value)?),
                (false, _, Some(err)) => anyhow::bail!("{}", err.message),
                _ => anyhow::bail!("empty reply"),
            }
        }
    }
}

/// `3m`, `2h`, `5d`.
pub(super) fn age(ts: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - ts).num_seconds().max(0);
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

/// Markdown, rendered to `width` and cut to it.
fn markdown(lines: &mut Vec<String>, text: &str, indent: &str, width: usize, widths: Widths) {
    let text: String = text
        .chars()
        .filter(|&ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect();
    let inner = width.saturating_sub(indent.len()).max(2);
    let rendered = crate::format::markdown_for(Terminal::new(inner, Color::None), &text);
    lines.extend(
        rendered
            .lines()
            .map(|line| clip_ansi(&format!("{indent}{line}"), width, widths)),
    );
}

fn heading(lines: &mut Vec<String>, title: &str, count: Option<usize>, width: usize, w: Widths) {
    if !lines.is_empty() {
        lines.push(String::new());
    }
    let count = count.map(|n| format!(" {DIM}{n}")).unwrap_or_default();
    lines.push(clip_ansi(
        &format!("\x1b[0;1m{title}{count}\x1b[0m"),
        width,
        w,
    ));
}

fn quiet(lines: &mut Vec<String>, text: &str, width: usize, widths: Widths) {
    lines.push(clip_ansi(&format!("{DIM}  {text}\x1b[0m"), width, widths));
}

/// The Brief's lines at `width`: top of mind, decisions, open questions,
/// checkpoints, members. Nothing amber unless something calls for it.
pub(super) fn brief_lines(
    brief: &Brief,
    name_of: &dyn Fn(&senate_core::SenatorName) -> String,
    locale: Locale,
    width: usize,
    widths: Widths,
    now: DateTime<Utc>,
) -> Vec<String> {
    // People and agents by name, as the app shows them: no brackets.
    let shown = |a: &Address| {
        senate_core::alias::display_mentions(
            &crate::format::mention(a),
            None,
            Some(&brief.committee),
        )
    };
    let mut lines = Vec::new();
    if let Some(top) = &brief.top {
        heading(
            &mut lines,
            locale.pick("当前最关键", "Top of mind"),
            None,
            width,
            widths,
        );
        markdown(&mut lines, top.body.trim(), "  ", width, widths);
    }

    heading(
        &mut lines,
        locale.pick("决定", "Decisions"),
        (!brief.decisions.is_empty()).then_some(brief.decisions.len()),
        width,
        widths,
    );
    for decision in &brief.decisions {
        markdown(&mut lines, decision.body.trim(), "  • ", width, widths);
        quiet(
            &mut lines,
            &format!(
                "  seq {} · {} · {}",
                decision.seq,
                shown(&decision.by),
                age(decision.ts, now)
            ),
            width,
            widths,
        );
    }
    if brief.decisions.is_empty() {
        if brief.decision_notes.is_empty() {
            quiet(
                &mut lines,
                locale.pick("尚未记录", "None recorded yet"),
                width,
                widths,
            );
        } else {
            quiet(
                &mut lines,
                locale.pick(
                    "代理在检查点里记下的决定（未经确认）：",
                    "Noted as decided in checkpoints (unconfirmed):",
                ),
                width,
                widths,
            );
            for note in &brief.decision_notes {
                lines.push(clip_ansi(
                    &format!(
                        "  {DIM}{} · seq {} · {}\x1b[0m",
                        name_of(&note.agent),
                        note.seq,
                        age(note.ts, now)
                    ),
                    width,
                    widths,
                ));
                markdown(&mut lines, note.notes.trim(), "    ", width, widths);
            }
        }
    }

    heading(
        &mut lines,
        locale.pick("待答问题", "Open questions"),
        (!brief.open_questions.is_empty()).then_some(brief.open_questions.len()),
        width,
        widths,
    );
    if brief.open_questions.is_empty() {
        quiet(&mut lines, locale.pick("无", "None"), width, widths);
    }
    for question in &brief.open_questions {
        let to = question
            .to
            .iter()
            .map(&shown)
            .collect::<Vec<_>>()
            .join(", ");
        let route = if to.is_empty() {
            shown(&question.from)
        } else {
            format!("{} → {to}", shown(&question.from))
        };
        lines.push(clip_ansi(
            &format!(
                "  ? {DIM}seq {} · {route} · {}\x1b[0m",
                question.seq,
                age(question.ts, now)
            ),
            width,
            widths,
        ));
        markdown(&mut lines, question.body.trim(), "    ", width, widths);
    }

    let checkpoints = sidebar::checkpoint_lines(brief);
    heading(
        &mut lines,
        locale.pick("检查点", "Checkpoints"),
        (!checkpoints.is_empty()).then_some(checkpoints.len()),
        width,
        widths,
    );
    if checkpoints.is_empty() {
        quiet(&mut lines, locale.pick("无", "None"), width, widths);
    }
    for line in &checkpoints {
        let (mark, stale) = if line.stale {
            (
                format!("{AMBER}↻"),
                format!(" {AMBER}{}\x1b[0m", locale.pick("· 可能已过时", "· stale")),
            )
        } else {
            ("↳".to_owned(), String::new())
        };
        let branch = line
            .branch
            .as_deref()
            .map(|b| format!(" · {b}"))
            .unwrap_or_default();
        lines.push(clip_ansi(
            &format!(
                "  {mark}\x1b[0m {} {DIM}· seq {}{branch} · {}\x1b[0m{stale}",
                name_of(&line.agent),
                line.seq,
                age(line.ts, now)
            ),
            width,
            widths,
        ));
        lines.push(clip_ansi(
            &format!(
                "    {}",
                truncate_ellipsis(&line.summary, width.saturating_sub(4), widths)
            ),
            width,
            widths,
        ));
    }

    heading(
        &mut lines,
        locale.pick("成员", "Members"),
        (!brief.presence.is_empty()).then_some(brief.presence.len()),
        width,
        widths,
    );
    if brief.presence.is_empty() {
        quiet(&mut lines, locale.pick("无", "None"), width, widths);
    }
    for seat in &brief.presence {
        let (glyph, style) = match seat.state {
            PresenceState::Online => ("●", "\x1b[0;32m"),
            _ if seat.paused => ("⏸", DIM),
            _ => ("○", DIM),
        };
        let state = senate_core::presence_label(seat.state, seat.paused, seat.hosted, locale);
        let duty = seat
            .duty
            .as_deref()
            .filter(|d| !d.trim().is_empty())
            .map(|d| format!(" — {}", crate::format::one_line(d)))
            .unwrap_or_default();
        lines.push(clip_ansi(
            &format!(
                "  {style}{glyph}\x1b[0m {}{duty} {DIM}· {state}\x1b[0m",
                name_of(&seat.agent)
            ),
            width,
            widths,
        ));
    }
    lines
}

impl Viewer {
    /// What the main pane shows instead of tiles: the Inbox when it is
    /// selected, a committee's Brief while its header row is.
    pub(super) fn pane(&self, cols: u16) -> Option<Pane<'_>> {
        if self.mode != Mode::Grid || self.conferences.room.is_some() {
            return None;
        }
        if self.gov.inbox {
            return Some(Pane::Inbox);
        }
        if !self.sidebar.header
            || self.sidebar.width(cols) == 0
            || self.sidebar.closed_committee.is_some()
        {
            return None;
        }
        self.committee_focus()
            .map(|s| s.committee.as_str())
            .filter(|c| !c.is_empty())
            .map(Pane::Brief)
    }

    /// The committee whose Brief is shown, for reading it in the background.
    pub(super) fn brief_committee(&self, cols: u16) -> Option<String> {
        match self.pane(cols) {
            Some(Pane::Brief(name)) => Some(name.to_owned()),
            _ => None,
        }
    }

    /// What waits on the person, most pressing first.
    pub(super) fn needs_you(&self) -> Vec<NeedsYou> {
        let mut items: Vec<NeedsYou> = self
            .tiles
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                t.session
                    .approval
                    .as_ref()
                    .is_some_and(Approval::is_answerable)
                    && self.sidebar.includes(&t.session)
                    && !self.conferences.ephemeral(&t.session)
            })
            .map(|(i, t)| {
                let what = match &t.session.approval {
                    Some(Approval::Request { summary, .. }) => summary.replace('\n', " · "),
                    Some(Approval::Hosted(p)) => p.tool.clone().unwrap_or_default(),
                    None => String::new(),
                };
                let name = t.session.alias.rsplit("::").next().unwrap_or_default();
                NeedsYou {
                    need: Need::Prompt,
                    committee: t.session.committee.clone(),
                    root: None,
                    title: if what.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{name}: {what}")
                    },
                    tile: Some(i),
                    since: t
                        .session
                        .attention_since
                        .and_then(DateTime::<Utc>::from_timestamp_millis),
                }
            })
            .collect();
        let accepted = lock(&self.gov.accepted);
        for (committee, reply) in lock(&self.gov.replies).iter() {
            let person = Address::senior(&reply.person);
            for thread in &reply.threads {
                if thread.state == StatusState::Archived
                    || accepted.contains(&(committee.clone(), thread.root))
                {
                    continue;
                }
                let need = if let Some(wait) = reply.waits_on_person(thread) {
                    if wait.escalation.is_some() {
                        Need::Escalation
                    } else if thread.awaiting_acceptance {
                        Need::Acceptance
                    } else {
                        Need::Unread
                    }
                } else if thread.awaiting_acceptance && thread.acceptance_owner() == person {
                    Need::Acceptance
                } else {
                    continue;
                };
                let tile = self.tiles.iter().position(|t| {
                    &t.session.committee == committee
                        && self.sidebar.includes(&t.session)
                        && thread
                            .agents
                            .iter()
                            .any(|a| a.as_str() == t.session.primary)
                });
                items.push(NeedsYou {
                    need,
                    committee: committee.clone(),
                    root: Some(thread.root),
                    title: crate::format::one_line(&thread.title),
                    tile,
                    since: Some(thread.since_ts),
                });
            }
        }
        items.sort_by(|a, b| (a.need, &a.committee, a.root).cmp(&(b.need, &b.committee, b.root)));
        items
    }

    /// Read every listed committee's inbox again, at most every
    /// [`INBOX_EVERY`], one read at a time.
    pub(super) fn refresh_inbox(&mut self, now: Instant) {
        let Some(source) = self.timeline_source.clone() else {
            return;
        };
        if self
            .gov
            .inbox_task
            .as_ref()
            .is_some_and(|task| !task.is_finished())
            || self
                .gov
                .inbox_at
                .is_some_and(|at| now.saturating_duration_since(at) < INBOX_EVERY)
        {
            return;
        }
        self.gov.inbox_at = Some(now);
        let committees: Vec<String> = self
            .tiles
            .iter()
            .filter(|t| !t.session.pinned && !t.session.committee.is_empty())
            .map(|t| t.session.committee.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let replies = self.gov.replies.clone();
        let accepted = self.gov.accepted.clone();
        let changed = self.changed.clone();
        self.gov.inbox_task = Some(tokio::spawn(async move {
            let mut read = BTreeMap::new();
            for committee in committees {
                let Ok(id) = CommitteeId::new(&committee) else {
                    continue;
                };
                let request = Request::Inbox {
                    session: SessionSelector::default(),
                    committee: Some(id),
                    agent: None,
                    all: false,
                };
                // A committee that cannot be read keeps what it had.
                match call::<InboxReply>(&source, &request).await {
                    Ok(reply) => {
                        read.insert(committee, Some(reply));
                    }
                    Err(_) => {
                        read.insert(committee, None);
                    }
                }
            }
            let mut replies = lock(&replies);
            replies.retain(|name, _| read.contains_key(name));
            for (name, reply) in read {
                if let Some(reply) = reply {
                    replies.insert(name, reply);
                }
            }
            // Accepted threads the daemon no longer lists need no hiding.
            lock(&accepted).retain(|(name, root)| {
                replies
                    .get(name)
                    .is_some_and(|r| r.threads.iter().any(|t| t.root == *root))
            });
            drop(replies);
            changed.notify_one();
        }));
    }

    /// Accept (archive, as the person) the selected item's delivered work,
    /// as `senate inbox close` does; a prompt asks for its answer.
    fn accept(&mut self, item: &NeedsYou) {
        let l = self.locale;
        match (item.need, item.root, item.tile) {
            (Need::Prompt, _, Some(tile)) => {
                self.prompt = Some(Prompt::Approve(self.tiles[tile].session.clone()));
            }
            (Need::Acceptance, Some(root), _) => {
                let Some(source) = self.timeline_source.clone() else {
                    self.notice = Some(l.pick("无法连接守护进程", "No daemon to ask").into());
                    return;
                };
                let Ok(committee) = CommitteeId::new(&item.committee) else {
                    return;
                };
                let key = (item.committee.clone(), root);
                lock(&self.gov.accepted).insert(key.clone());
                let accepted = self.gov.accepted.clone();
                let flash = self.gov.flash.clone();
                let changed = self.changed.clone();
                let name = item.committee.clone();
                tokio::spawn(async move {
                    let request = Request::Task {
                        session: SessionSelector::default(),
                        thread: root,
                        status: StatusPayload::new(StatusState::Archived),
                        id: Some(EventId::new()),
                        committee: Some(committee),
                        agent: None,
                        as_person: true,
                    };
                    let said = match call::<Posted>(&source, &request).await {
                        Ok(_) => l.pick(
                            format!("已验收并归档 {name} 上的 thread {root}"),
                            format!("Accepted and archived thread {root} on {name}"),
                        ),
                        Err(error) => {
                            lock(&accepted).remove(&key);
                            format!("{error:#}")
                        }
                    };
                    *lock(&flash) = Some(said);
                    changed.notify_one();
                });
            }
            _ => {
                self.notice = Some(
                    l.pick(
                        "只有待验收的工作可以验收",
                        "Only work awaiting acceptance can be accepted",
                    )
                    .into(),
                );
            }
        }
    }

    /// Go where the item is: its session, else its committee's Brief.
    fn jump(&mut self, item: &NeedsYou) {
        if let Some(tile) = item.tile {
            self.select_session(tile);
            self.sidebar.focused = false;
            return;
        }
        let header = self.tiles.iter().position(|t| {
            !t.session.pinned
                && t.session.committee == item.committee
                && self.sidebar.includes(&t.session)
        });
        match header {
            Some(i) => {
                self.select(sidebar::Item::Header(i));
                self.sidebar.focused = false;
            }
            None => {
                self.notice = Some(self.locale.pick(
                    format!("{} 没有可见的会话", item.committee),
                    format!("No visible session in {}", item.committee),
                ));
            }
        }
    }

    /// A key while the Brief or the Inbox is shown: `Some(dirty)` when it
    /// was the pane's.
    pub(super) fn pane_key(&mut self, key: Key, rows: u16, cols: u16) -> Option<bool> {
        if self.help || self.prompt.is_some() || self.finder.is_some() {
            return None;
        }
        let pane = self.pane(cols)?;
        let focused = !self.sidebar_focused(cols);
        let page = isize::try_from(rows.saturating_sub(3).max(1)).unwrap_or(1);
        match pane {
            Pane::Brief(_) => match key {
                Key::Up if focused => Some(self.gov.scroll(-1)),
                Key::Down if focused => Some(self.gov.scroll(1)),
                Key::Scroll(rows) => Some(self.gov.scroll(-rows)),
                Key::PageUp => Some(self.gov.scroll(-page)),
                Key::PageDown => Some(self.gov.scroll(page)),
                Key::Open(Trigger::Enter | Trigger::KittyEnter) if focused => {
                    // Into the committee: its first session.
                    self.select(sidebar::Item::Session(self.focus));
                    Some(true)
                }
                _ => None,
            },
            Pane::Inbox => {
                self.notice = None;
                self.gov.clear_flash();
                let items = self.needs_you();
                let last = items.len().saturating_sub(1);
                let at = self.gov.selected.min(last);
                let step = usize::try_from(page).unwrap_or(1);
                let moved = |to: usize| to.min(last);
                match key {
                    Key::Open(Trigger::Enter | Trigger::KittyEnter) if !focused => {
                        self.sidebar.focused = false;
                    }
                    Key::Up if focused => self.gov.selected = at.saturating_sub(1),
                    Key::Down if focused => self.gov.selected = moved(at + 1),
                    Key::Scroll(rows) if rows > 0 => self.gov.selected = at.saturating_sub(1),
                    Key::Scroll(_) => self.gov.selected = moved(at + 1),
                    Key::PageUp => self.gov.selected = at.saturating_sub(step),
                    Key::PageDown => self.gov.selected = moved(at + step),
                    Key::Last if focused => self.gov.selected = last,
                    Key::Open(Trigger::Enter | Trigger::KittyEnter) => {
                        if let Some(item) = items.get(at) {
                            self.jump(item);
                        }
                    }
                    Key::Approve => {
                        if let Some(item) = items.get(at) {
                            self.accept(item);
                        }
                    }
                    _ => return None,
                }
                Some(true)
            }
        }
    }

    /// Paint the pane into `area`: its title row, then its body.
    pub(super) fn paint_pane(&self, frame: &mut Frame, area: Rect, pane: Pane<'_>, cols: u16) {
        if area.cols == 0 || area.rows == 0 {
            return;
        }
        let focused = !self.sidebar_focused(cols);
        let width = usize::from(area.cols);
        let body = Rect {
            row: area.row + 1,
            rows: area.rows - 1,
            ..area
        };
        match pane {
            Pane::Brief(committee) => {
                let briefs = lock(&self.sidebar.briefs);
                let brief = briefs.get(committee);
                let right = brief.map(|b| format!("seq {}", b.head)).unwrap_or_default();
                header::paint_pane(
                    frame,
                    (area.row, area.col),
                    area.cols,
                    &format!("{committee} · {}", self.locale.pick("简报", "Brief")),
                    &right,
                    focused,
                    self.widths,
                );
                let Some(brief) = brief else {
                    self.gov.max_offset.set(0);
                    paint_note(
                        frame,
                        body,
                        self.locale.pick("  正在读取简报…", "  Reading the brief…"),
                    );
                    return;
                };
                let name_of = |agent: &senate_core::SenatorName| {
                    self.tiles
                        .iter()
                        .find(|t| t.session.primary == agent.as_str())
                        .map(|t| {
                            t.session
                                .alias
                                .rsplit("::")
                                .next()
                                .unwrap_or_default()
                                .to_owned()
                        })
                        .unwrap_or_else(|| senate_core::alias::short_name(agent))
                };
                let lines = brief_lines(
                    brief,
                    &name_of,
                    self.locale,
                    width.saturating_sub(1).max(1),
                    self.widths,
                    Utc::now(),
                );
                let rows = usize::from(body.rows);
                self.gov.max_offset.set(lines.len().saturating_sub(rows));
                let offset = self.gov.offset.get().min(self.gov.max_offset.get());
                self.gov.offset.set(offset);
                for row in 0..body.rows {
                    let out = frame.region(body.row + row, body.col);
                    out.push_str("\x1b[0m");
                    erase(out, body.cols);
                    if let Some(line) = lines.get(offset + usize::from(row)) {
                        out.push(' ');
                        out.push_str(line);
                    }
                    out.push_str("\x1b[0m");
                }
            }
            Pane::Inbox => {
                let items = self.needs_you();
                let right = if items.is_empty() {
                    String::new()
                } else {
                    items.len().to_string()
                };
                header::paint_pane(
                    frame,
                    (area.row, area.col),
                    area.cols,
                    self.locale.pick("收件箱", "Inbox"),
                    &right,
                    focused,
                    self.widths,
                );
                if items.is_empty() {
                    // Dark cockpit: nothing lit when nothing waits.
                    paint_note(
                        frame,
                        body,
                        self.locale
                            .pick("  没有等你处理的事", "  Nothing needs you"),
                    );
                    return;
                }
                let at = self.gov.selected.min(items.len() - 1);
                let rows = usize::from(body.rows);
                let first = (at + 1).saturating_sub(rows);
                let now = Utc::now();
                for row in 0..body.rows {
                    let out = frame.region(body.row + row, body.col);
                    out.push_str("\x1b[0m");
                    erase(out, body.cols);
                    let index = first + usize::from(row);
                    if let Some(item) = items.get(index) {
                        self.paint_item(out, item, index == at, focused, width, now);
                    }
                    out.push_str("\x1b[0m");
                }
            }
        }
    }

    fn paint_item(
        &self,
        out: &mut String,
        item: &NeedsYou,
        selected: bool,
        focused: bool,
        width: usize,
        now: DateTime<Utc>,
    ) {
        let widths = self.widths;
        let root = item.root.map(|r| format!(" #{r}")).unwrap_or_default();
        let committee = if item.committee.is_empty() {
            self.locale.pick("未绑定", "Unbound")
        } else {
            &item.committee
        };
        let label = item.need.label(self.locale);
        let right = item
            .since
            .map(|ts| format!("{label} · {}", age(ts, now)))
            .unwrap_or_else(|| label.to_owned());
        let left = format!(" {} {committee}{root}  {}", item.need.glyph(), item.title);
        let right_w = widths.of(&right);
        let (left, right) = if right_w + 2 < width {
            (fit_with(&left, width - right_w - 2, widths), right)
        } else {
            (fit_with(&left, width, widths), String::new())
        };
        let urgent = matches!(item.need, Need::Prompt | Need::Escalation);
        let style = match (selected, focused) {
            (true, true) if urgent => "\x1b[0;1;7;33m",
            (true, true) => "\x1b[0;1;7m",
            (true, false) => "\x1b[0;1m",
            (false, _) if urgent => AMBER,
            (false, _) => "\x1b[0m",
        };
        out.push_str(style);
        if selected && !focused {
            out.push('▎');
            out.push_str(left.strip_prefix(' ').unwrap_or(&left));
        } else {
            out.push_str(&left);
        }
        if !right.is_empty() {
            if !(selected && focused) {
                out.push_str(DIM);
            }
            out.push_str("  ");
            out.push_str(&right);
        }
        let used = widths.of(&left) + if right.is_empty() { 0 } else { right_w + 2 };
        out.extend(std::iter::repeat_n(' ', width.saturating_sub(used)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::view::tests::{shows, tile};
    use senate_core::brief::{BriefCheckpoint, BriefDecisionNotes, BriefQuestion};
    use senate_core::{AgentPresence, ThreadSummary};

    fn session(alias: &str, committee: &str) -> Tile {
        let mut t = tile(alias, "body", false);
        t.session.key = alias.into();
        t.session.alias = format!("{committee}::{alias}");
        t.session.committee = committee.into();
        t.session.primary = format!("claude-{alias}");
        t
    }

    fn grid(tiles: Vec<Tile>) -> Viewer {
        let mut v = Viewer::new(Mode::Grid, None);
        v.widths = Widths::measured([1, 1, 1]);
        v.sidebar.visible = Some(true);
        v.tiles = tiles;
        v.initial(None);
        v
    }

    fn brief(committee: &str) -> Brief {
        let now = Utc::now();
        let agent: senate_core::SenatorName = "claude-a".parse().unwrap();
        let mut brief = Brief::from_events(
            CommitteeId::new(committee).unwrap(),
            std::iter::empty::<&senate_core::Event>(),
        );
        brief.head = Seq(42);
        brief.decision_notes = vec![BriefDecisionNotes {
            seq: Seq(30),
            ts: now,
            agent: agent.clone(),
            notes: "- Ship the brief pane first".into(),
        }];
        brief.open_questions = vec![BriefQuestion {
            seq: Seq(40),
            ts: now,
            from: "senator::wendell".parse().unwrap(),
            to: vec![],
            intended: None,
            body: "Which footer wording?".into(),
        }];
        brief.checkpoints = vec![BriefCheckpoint {
            seq: Seq(35),
            ts: now,
            agent: agent.clone(),
            body: "# Progress\n- wired the inbox row".into(),
            refs: None,
            branch: Some("feat/gov-tui".into()),
            commit: None,
            pushed: None,
            trigger: None,
        }];
        brief.presence = vec![AgentPresence {
            dir: None,
            branch: None,
            hosted: None,
            agent,
            state: PresenceState::Online,
            since: now,
            since_seq: Seq(1),
            seq: None,
            last_seen: None,
            cursor: None,
            lag: None,
            new_owner: None,
            duty: Some("TUI governance panes".into()),
            paused: false,
        }];
        for n in 0..30 {
            brief.open_questions.push(BriefQuestion {
                seq: Seq(100 + n),
                ts: now,
                from: "senator::wendell".parse().unwrap(),
                to: vec![],
                intended: None,
                body: format!("filler question {n}"),
            });
        }
        brief
    }

    fn text(v: &Viewer, rows: u16, cols: u16) -> String {
        let screen = shows(rows, cols, &v.paint(rows, cols));
        screen.screen().contents()
    }

    #[tokio::test]
    async fn a_committee_header_shows_its_brief_and_scrolls() {
        let mut v = grid(vec![session("a", "senate"), session("b", "senate")]);
        assert!(v.sidebar.header, "the first header is selected");
        assert_eq!(v.pane(120), Some(Pane::Brief("senate")));

        // Before the brief is read, the pane says so instead of tiles.
        let screen = text(&v, 24, 120);
        assert!(screen.contains("senate · Brief"), "{screen}");
        assert!(screen.contains("Reading the brief"), "{screen}");

        lock(&v.sidebar.briefs).insert("senate".into(), brief("senate"));
        let screen = text(&v, 24, 120);
        assert!(screen.contains("seq 42"));
        assert!(screen.contains("Decisions"));
        assert!(screen.contains("unconfirmed"));
        assert!(screen.contains("Ship the brief pane first"));
        assert!(screen.contains("Open questions 31"));
        assert!(screen.contains("Which footer wording?"));
        assert!(!screen.contains("Checkpoints"), "below the fold: {screen}");

        // Focus the pane and scroll to the end: checkpoints (stale under
        // the newer question) and members with their duty.
        type_keys(&mut v, b"\t");
        assert!(!v.sidebar_focused(120));
        let header = shows(24, 120, &v.paint(24, 120));
        assert!(
            header
                .screen()
                .rows(32, 88)
                .next()
                .unwrap()
                .starts_with("▶ senate · Brief")
        );
        type_keys(&mut v, b"\x1b[6~\x1b[6~\x1b[6~");
        let screen = text(&v, 24, 120);
        assert!(screen.contains("Checkpoints 1"), "{screen}");
        assert!(screen.contains("wired the inbox row"));
        assert!(screen.contains("stale"));
        assert!(screen.contains("TUI governance panes"));
        assert!(!screen.contains("Decisions"), "scrolled past: {screen}");
        let bottom = v.gov.offset.get();
        assert!(bottom > 0);
        type_keys(&mut v, b"k");
        assert_eq!(v.gov.offset.get(), bottom - 1);
        type_keys(&mut v, b"jj");
        assert_eq!(v.gov.offset.get(), bottom, "clamped at the end");
        type_keys(&mut v, b"\x1b[5~");
        assert!(v.gov.offset.get() < bottom);
        assert!(text(&v, 24, 120).contains("↑↓ scroll"));

        // Enter goes into the committee's sessions: tiles again.
        type_keys(&mut v, b"\r");
        assert!(!v.sidebar.header);
        assert_eq!(v.pane(120), None);
        assert!(!text(&v, 24, 120).contains("senate · Brief"));

        // A hidden sidebar has no header row selected to show.
        v.select(sidebar::Item::Header(0));
        v.sidebar.visible = Some(false);
        assert_eq!(v.pane(120), None);
    }

    fn type_keys(v: &mut Viewer, bytes: &[u8]) {
        v.input(&mut bytes.to_vec(), 24, 120);
    }

    fn thread(root: u64, title: &str, from: &str, acceptance: bool) -> ThreadSummary {
        serde_json::from_value(serde_json::json!({
            "root": root,
            "kind": "request",
            "from": from,
            "to": ["senator::claude-a"],
            "agents": ["claude-a"],
            "title": title,
            "state": "active",
            "since": root,
            "since_ts": Utc::now(),
            "updated": root,
            "answered": false,
            "awaiting_acceptance": acceptance,
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn the_inbox_row_lists_what_needs_you_and_stays_dark_when_empty() {
        let mut v = grid(vec![session("a", "senate"), session("b", "ops")]);
        assert!(
            !v.sidebar_rows().contains(&sidebar::Item::Inbox),
            "a fixed row"
        );

        // Empty: no badge, no amber, a quiet note.
        let frame = v.compose(24, 120);
        let painted = frame.changes(None, false);
        let screen = shows(24, 120, &painted);
        let inbox_row = screen.screen().rows(0, 31).nth(3).unwrap();
        assert_eq!(inbox_row.trim_end(), " Inbox");
        v.select(sidebar::Item::Inbox);
        assert_eq!(v.pane(120), Some(Pane::Inbox));
        let screen = text(&v, 24, 120);
        assert!(screen.contains("Nothing needs you"), "{screen}");
        assert!(!painted.contains("\x1b[0;33m"), "nothing amber");

        // A permission prompt, delivered work, and an unrelated thread.
        v.tiles[1].session.approval = Some(Approval::Request {
            id: "r".into(),
            summary: "Bash(cargo test)".into(),
        });
        let mut reply: InboxReply = serde_json::from_value(serde_json::json!({
            "committee": "senate",
            "agents": ["claude-a"],
            "person": "wendell",
            "threads": [],
        }))
        .unwrap();
        reply.threads = vec![
            thread(7, "Brief pane landed", "senator::wendell", true),
            thread(9, "Chatter", "senator::claude-b", false),
        ];
        lock(&v.gov.replies).insert("senate".into(), reply);
        let items = v.needs_you();
        assert_eq!(
            items.iter().map(|i| i.need).collect::<Vec<_>>(),
            [Need::Prompt, Need::Acceptance]
        );
        assert_eq!(items[1].tile, Some(0), "its agent's session");
        let screen = text(&v, 24, 120);
        assert!(screen.contains("Inbox"));
        assert!(screen.contains("Bash(cargo test)"));
        assert!(screen.contains("senate #7  Brief pane landed"));
        assert!(screen.contains("to accept"));
        assert!(!screen.contains("Chatter"));
        let shown = shows(24, 120, &v.paint(24, 120));
        let badge = shown.screen().rows(0, 31).nth(3).unwrap();
        assert!(badge.trim_end().ends_with('2'), "{badge}");

        // Keys: into the pane, move, `a` on a non-acceptance item explains.
        type_keys(&mut v, b"\r");
        assert!(!v.sidebar_focused(120));
        assert!(text(&v, 24, 120).contains("a accept"));
        type_keys(&mut v, b"j");
        assert_eq!(v.gov.selected, 1);
        type_keys(&mut v, b"j");
        assert_eq!(v.gov.selected, 1, "clamped at the last item");
        type_keys(&mut v, b"k");
        type_keys(&mut v, b"a");
        assert!(v.prompt.is_some(), "a prompt asks for its answer");
        v.prompt = None;

        // Accepting hides the thread at once (no daemon here: says so).
        v.gov.selected = 1;
        type_keys(&mut v, b"a");
        assert!(v.notice.is_some());

        // Enter jumps to the item's session.
        type_keys(&mut v, b"k\r");
        assert!(!v.gov.inbox);
        assert_eq!(v.focus, 1);
        assert!(!v.sidebar.header);
    }
}
