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
//! | Enter | the committee's sessions | jump to the item's session or committee; read a proposal |
//! | `a` | | accept (archive) delivered work; answer a prompt; approve a proposal read |
//!
//! Above a committee's Brief sit the Senate-wide `office` agendas (when it
//! is another committee and they can be read) and how its standing orders
//! are running. The Inbox lists the watched committees' open proposals
//! (`§`); Enter reads one whole in the Proposal reader ([`super::proposal`]),
//! where `a` approves and `x` rejects the exact revision shown.
use super::timeline::clip_ansi;
use super::*;
use crate::ipc::{InboxReply, Posted, Request, SessionSelector};
use chrono::{DateTime, Utc};
use senate_core::api::{
    AgendasPage, OrderView, OrdersPage, ProposalDetail, ProposalStateFilter, ProposalsPage,
};
use senate_core::{
    Address, AgendaRecord, Brief, CommitteeId, EventId, PresenceState, ProposalState,
    ProposalSummary, Seq, StatusPayload, StatusState,
};
use senate_markdown::{Color, Terminal};
use std::cell::Cell;
use std::collections::BTreeSet;

/// How often the Inbox is read again.
const INBOX_EVERY: Duration = Duration::from_secs(10);
/// How often the shown Brief's office agendas and orders are read again.
const EXTRAS_EVERY: Duration = Duration::from_secs(30);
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
    /// An open proposal waits on the person's vote.
    Proposal,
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
            Self::Proposal => "§",
            Self::Acceptance => "◆",
            Self::Unread => "●",
        }
    }

    fn label(self, locale: Locale) -> &'static str {
        match self {
            Self::Prompt => locale.pick("待批准", "approval"),
            Self::Escalation => locale.pick("已上报", "escalated"),
            Self::Proposal => locale.pick("待审议案", "proposal"),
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
    /// A proposal's current revision and effect, as the list gave them.
    pub proposal: Option<ProposalRef>,
}

/// What the Inbox knows of an open proposal before it is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProposalRef {
    pub revision: EventId,
    /// `decision`, `agenda` or `standing_order`.
    pub effect: String,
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
    /// Each watched committee's open proposals as last read.
    pub(super) proposals: Arc<Mutex<BTreeMap<String, Vec<ProposalSummary>>>>,
    /// Proposals resolved here, left out until the next read shows them gone.
    pub(super) resolved: Arc<Mutex<BTreeSet<(String, Seq)>>>,
    /// Proposals read whole in the reader, by committee and root: what `a`
    /// on an Inbox row binds to.
    pub(super) read: Arc<Mutex<BTreeMap<(String, Seq), ProposalDetail>>>,
    /// The Proposal reader, open over the Inbox list.
    pub(super) reader: Option<super::proposal::Reader>,
    /// The Senate-wide `office` agendas, when they can be read.
    pub(super) office: Arc<Mutex<Option<Vec<AgendaRecord>>>>,
    /// Each shown Brief committee's standing orders and how they run.
    pub(super) orders: Arc<Mutex<BTreeMap<String, Vec<OrderView>>>>,
    extras_at: Option<Instant>,
    extras_task: Option<JoinHandle<()>>,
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

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One daemon call, local or through the paired remote.
pub(super) async fn call<T: serde::de::DeserializeOwned>(
    source: &TimelineSource,
    request: &Request,
) -> anyhow::Result<T> {
    call_within(source, request, CALL).await
}

/// [`call`], waiting up to `timeout` for the reply (a call the person
/// confirms in person waits for them).
pub(super) async fn call_within<T: serde::de::DeserializeOwned>(
    source: &TimelineSource,
    request: &Request,
    timeout: Duration,
) -> anyhow::Result<T> {
    match source {
        TimelineSource::Local(paths) => {
            Ok(crate::ipc::request(&paths.socket(), request, CONNECT, timeout).await?)
        }
        TimelineSource::Remote(client) => {
            let reply = client.app_call(request, false, timeout).await?;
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
pub(super) fn markdown(
    lines: &mut Vec<String>,
    text: &str,
    indent: &str,
    width: usize,
    widths: Widths,
) {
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

/// What sits above a committee's Brief: the Senate-wide `office` agendas
/// (not on `office` itself), then how its standing orders are running.
/// Nothing when there is neither.
pub(super) fn extras_lines(
    committee: &str,
    office: Option<&[AgendaRecord]>,
    orders: Option<&[OrderView]>,
    locale: Locale,
    width: usize,
    widths: Widths,
    now: DateTime<Utc>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if committee != senate_core::api::OFFICE_COMMITTEE
        && let Some(section) =
            office.and_then(|agendas| super::governance::office_agendas_markdown(agendas, locale))
    {
        // The section's own `##` heading, rendered like the Brief's.
        markdown(&mut lines, section.trim_end(), "", width, widths);
    }
    let orders: Vec<&OrderView> = orders
        .unwrap_or_default()
        .iter()
        .filter(|o| o.order.spec.state != senate_core::OrderState::Revoked)
        .collect();
    if !orders.is_empty() {
        heading(
            &mut lines,
            locale.pick("常设令", "Standing orders"),
            Some(orders.len()),
            width,
            widths,
        );
        for view in orders {
            let spec = &view.order.spec;
            let alert = view.active_run.is_none()
                && view.last_outcome == Some(senate_core::OrderRunOutcome::Failed);
            let mark = if alert {
                format!("{AMBER}!\x1b[0m")
            } else if view.active_run.is_some() {
                "\x1b[0;32m▶\x1b[0m".to_owned()
            } else {
                "▸".to_owned()
            };
            lines.push(clip_ansi(
                &format!(
                    "  {mark} {} {DIM}· {}\x1b[0m",
                    spec.name,
                    crate::format::one_line(&spec.title)
                ),
                width,
                widths,
            ));
            quiet(
                &mut lines,
                &format!("  {}", super::governance::order_runtime(view, locale, now)),
                width,
                widths,
            );
        }
    }
    lines
}

impl Viewer {
    /// Read the shown Brief's extras again (the office agendas, its
    /// standing orders), at most every [`EXTRAS_EVERY`]; at once when the
    /// committee shown has never been read. Best effort: what cannot be
    /// read keeps what it had.
    pub(super) fn refresh_extras(&mut self, now: Instant, cols: u16) {
        let Some(source) = self.timeline_source.clone() else {
            return;
        };
        let Some(committee) = self.brief_committee(cols) else {
            return;
        };
        let unread = !lock(&self.gov.orders).contains_key(&committee);
        if self
            .gov
            .extras_task
            .as_ref()
            .is_some_and(|task| !task.is_finished())
            || (!unread
                && self
                    .gov
                    .extras_at
                    .is_some_and(|at| now.saturating_duration_since(at) < EXTRAS_EVERY))
        {
            return;
        }
        self.gov.extras_at = Some(now);
        let office = self.gov.office.clone();
        let orders = self.gov.orders.clone();
        let changed = self.changed.clone();
        self.gov.extras_task = Some(tokio::spawn(async move {
            let Ok(id) = CommitteeId::new(&committee) else {
                return;
            };
            if committee != senate_core::api::OFFICE_COMMITTEE
                && let Ok(office_id) = CommitteeId::new(senate_core::api::OFFICE_COMMITTEE)
            {
                let request = Request::Agendas {
                    session: SessionSelector::default(),
                    committee: Some(office_id),
                };
                // `office` private or absent (403, 404) is no agenda.
                match call::<AgendasPage>(&source, &request).await {
                    Ok(page) => *lock(&office) = Some(page.agendas),
                    Err(error) if format!("{error:#}").contains(" 404 ") => *lock(&office) = None,
                    Err(_) => {}
                }
            }
            let request = Request::Orders {
                session: SessionSelector::default(),
                committee: Some(id),
            };
            // Unreadable keeps what it had (or nothing, so it is not asked
            // again at once).
            match call::<OrdersPage>(&source, &request).await {
                Ok(page) => {
                    lock(&orders).insert(committee, page.orders);
                }
                Err(_) => {
                    lock(&orders).entry(committee).or_default();
                }
            }
            changed.notify_one();
        }));
    }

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
                    proposal: None,
                }
            })
            .collect();
        // Open proposals: each waits on the person's vote. Its thread is
        // listed once, as the proposal.
        let mut listed = BTreeSet::new();
        let resolved = lock(&self.gov.resolved);
        for (committee, proposals) in lock(&self.gov.proposals).iter() {
            for p in proposals {
                if p.legacy
                    || p.state != ProposalState::Open
                    || resolved.contains(&(committee.clone(), p.root_seq))
                {
                    continue;
                }
                listed.insert((committee.clone(), p.root_seq));
                items.push(NeedsYou {
                    need: Need::Proposal,
                    committee: committee.clone(),
                    root: Some(p.root_seq),
                    title: format!(
                        "{} · {}",
                        super::governance::effect_label(&p.effect, self.locale),
                        crate::format::one_line(&p.title)
                    ),
                    tile: None,
                    since: Some(p.updated_at),
                    proposal: Some(ProposalRef {
                        revision: p.revision.clone(),
                        effect: p.effect.clone(),
                    }),
                });
            }
        }
        drop(resolved);
        let accepted = lock(&self.gov.accepted);
        for (committee, reply) in lock(&self.gov.replies).iter() {
            let person = Address::senior(&reply.person);
            for thread in &reply.threads {
                if thread.state == StatusState::Archived
                    || accepted.contains(&(committee.clone(), thread.root))
                    || listed.contains(&(committee.clone(), thread.root))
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
                    proposal: None,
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
        let proposals = self.gov.proposals.clone();
        let resolved = self.gov.resolved.clone();
        let changed = self.changed.clone();
        self.gov.inbox_task = Some(tokio::spawn(async move {
            let mut read = BTreeMap::new();
            let mut open = BTreeMap::new();
            for committee in committees {
                let Ok(id) = CommitteeId::new(&committee) else {
                    continue;
                };
                // Open proposals, read beside the inbox; a committee that
                // cannot be read keeps the ones it had.
                let listing = Request::Proposals {
                    session: SessionSelector::default(),
                    committee: Some(id.clone()),
                    state: ProposalStateFilter::Open,
                };
                open.insert(
                    committee.clone(),
                    call::<ProposalsPage>(&source, &listing)
                        .await
                        .ok()
                        .map(|page| page.proposals),
                );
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
            let mut proposals = lock(&proposals);
            proposals.retain(|name, _| open.contains_key(name));
            for (name, list) in open {
                if let Some(list) = list {
                    proposals.insert(name, list);
                }
            }
            // Resolved here and no longer open: nothing left to hide.
            lock(&resolved).retain(|(name, root)| {
                proposals
                    .get(name)
                    .is_some_and(|list| list.iter().any(|p| p.root_seq == *root))
            });
            drop(proposals);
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
            (Need::Proposal, Some(_), _) => self.approve_from_row(item),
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
            Pane::Inbox if self.gov.reader.is_some() => {
                let page = usize::try_from(page).unwrap_or(1);
                self.reader_key(key, page)
            }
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
                    Key::Open(Trigger::Enter | Trigger::KittyEnter) => match items.get(at) {
                        Some(item) if item.need == Need::Proposal => self.open_reader(item),
                        Some(item) => self.jump(item),
                        None => {}
                    },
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
                let inner = width.saturating_sub(1).max(1);
                let now = Utc::now();
                let office = lock(&self.gov.office).clone();
                let orders = lock(&self.gov.orders).get(committee).cloned();
                let mut lines = extras_lines(
                    committee,
                    office.as_deref(),
                    orders.as_deref(),
                    self.locale,
                    inner,
                    self.widths,
                    now,
                );
                lines.extend(brief_lines(
                    brief,
                    &name_of,
                    self.locale,
                    inner,
                    self.widths,
                    now,
                ));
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
                let inbox = self.locale.pick("收件箱", "Inbox");
                let title = match &self.gov.reader {
                    Some(reader) => self.locale.pick(
                        format!("{inbox} › 议案 {} #{}", reader.committee, reader.root),
                        format!("{inbox} › Proposal {} #{}", reader.committee, reader.root),
                    ),
                    None => inbox.to_owned(),
                };
                let right = if items.is_empty() {
                    String::new()
                } else {
                    items.len().to_string()
                };
                header::paint_pane(
                    frame,
                    (area.row, area.col),
                    area.cols,
                    &title,
                    &right,
                    focused,
                    self.widths,
                );
                if let Some(reader) = &self.gov.reader {
                    reader.paint(frame, body, self.locale, self.widths);
                    return;
                }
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
        let urgent = matches!(item.need, Need::Prompt | Need::Escalation | Need::Proposal);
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

    fn order_view(now: DateTime<Utc>) -> OrderView {
        use crate::host::view::governance::tests::order_spec;
        OrderView {
            order: senate_core::StandingOrderRecord {
                spec: order_spec("Audit every crate."),
                revision: 3,
                approved_by: senate_core::Name::new("wendell").unwrap(),
                proposal: Seq(60),
                state_changed_by: None,
                seq: Seq(61),
                updated_at: now,
            },
            active_run: None,
            last_run_at: Some(now - chrono::Duration::hours(2)),
            last_outcome: Some(senate_core::OrderRunOutcome::Failed),
            next_tick: Some(now + chrono::Duration::hours(1)),
            pending: 3,
            pending_matters: vec![],
            rejections: vec![],
        }
    }

    #[tokio::test]
    async fn the_brief_shows_senate_wide_agendas_and_how_orders_run() {
        let v = grid(vec![session("a", "senate")]);
        lock(&v.sidebar.briefs).insert("senate".into(), brief("senate"));
        *lock(&v.gov.office) = Some(vec![AgendaRecord::new(
            senate_core::AgendaSpec {
                name: senate_core::Name::new("q1").unwrap(),
                title: "Ship M2".into(),
                state: senate_core::AgendaState::Active,
                body: "Governance before polish".into(),
            },
            senate_core::Name::new("wendell").unwrap(),
            None,
        )]);
        lock(&v.gov.orders).insert("senate".into(), vec![order_view(Utc::now())]);
        let screen = text(&v, 30, 120);
        let office = screen.find("Senate Agenda (office)").expect(&screen);
        let decisions = screen.find("Decisions").expect(&screen);
        assert!(office < decisions, "{screen}");
        assert!(screen.contains("Ship M2"), "{screen}");
        assert!(screen.contains("Governance before polish"), "{screen}");
        assert!(screen.contains("Standing orders 1"), "{screen}");
        assert!(screen.contains("nightly-audit · Nightly audit"), "{screen}");
        assert!(screen.contains("last failed 2h ago"), "{screen}");
        assert!(screen.contains("3 pending"), "{screen}");

        // On `office` itself the Senate-wide agendas are its own, not above.
        let office = lock(&v.gov.office).clone();
        let lines = extras_lines(
            "office",
            office.as_deref(),
            None,
            Locale::Zh,
            100,
            v.widths,
            Utc::now(),
        );
        assert!(lines.is_empty(), "{lines:?}");
        let zh = extras_lines(
            "senate",
            office.as_deref(),
            None,
            Locale::Zh,
            100,
            v.widths,
            Utc::now(),
        )
        .join("\n");
        assert!(zh.contains("全院议程 (office)"), "{zh}");
    }

    #[tokio::test]
    async fn open_proposals_wait_in_the_inbox_and_are_read_whole_before_a_vote() {
        use crate::host::view::governance::tests::{detail, order_spec};
        let mut v = grid(vec![session("a", "senate")]);
        let prompt = "Audit every crate.\nReport drift as a proposal, never a commit.";
        let d = detail(
            senate_core::ProposalEffect::StandingOrder {
                spec: order_spec(prompt),
            },
            "## Why\nDrift keeps coming back.",
        );
        let mut reply: InboxReply = serde_json::from_value(serde_json::json!({
            "committee": "senate",
            "agents": ["claude-a"],
            "person": "wendell",
            "threads": [],
        }))
        .unwrap();
        // The proposal's own thread is listed once, as the proposal.
        reply.threads = vec![
            thread(7, "Brief pane landed", "senator::wendell", true),
            thread(77, "Run the audit nightly", "senator::wendell", true),
        ];
        lock(&v.gov.replies).insert("senate".into(), reply);
        lock(&v.gov.proposals).insert("senate".into(), vec![d.summary()]);
        let items = v.needs_you();
        assert_eq!(
            items.iter().map(|i| i.need).collect::<Vec<_>>(),
            [Need::Proposal, Need::Acceptance]
        );
        assert!(Need::Escalation < Need::Proposal && Need::Proposal < Need::Acceptance);
        assert_eq!(items[0].root, Some(Seq(77)));
        assert_eq!(
            items[0].proposal.as_ref().map(|p| &p.revision),
            Some(&d.revision)
        );
        v.select(sidebar::Item::Inbox);
        let screen = text(&v, 24, 120);
        assert!(
            screen.contains("§ senate #77  standing order · Run the audit nightly"),
            "{screen}"
        );
        assert!(screen.contains("proposal"), "{screen}");
        assert_eq!(Need::Proposal.label(Locale::Zh), "待审议案");

        // Into the pane: the footer says how to read it.
        type_keys(&mut v, b"\r");
        assert!(!v.sidebar_focused(120));
        assert!(text(&v, 24, 120).contains("⏎ read proposal"));

        // `a` before it was read opens the reader and approves nothing.
        type_keys(&mut v, b"a");
        let reader = v.gov.reader.as_ref().expect("the reader opens");
        assert!(reader.detail().is_none(), "no daemon here");
        assert!(reader.confirm.is_none());
        assert!(
            v.notice
                .as_deref()
                .unwrap()
                .contains("Read the proposal first"),
            "{:?}",
            v.notice
        );
        // Esc goes back to the list.
        type_keys(&mut v, b"\x1b");
        assert!(v.gov.reader.is_none());

        // Read whole at this revision: Enter shows it in the reader.
        lock(&v.gov.read).insert(("senate".into(), Seq(77)), d.clone());
        type_keys(&mut v, b"\r");
        assert!(v.gov.reader.is_some());
        let screen = text(&v, 40, 120);
        assert!(screen.contains("Inbox › Proposal senate #77"), "{screen}");
        assert!(screen.contains("Run the audit nightly"), "{screen}");
        assert!(
            screen.contains(&crate::host::view::governance::short_revision(&d.revision)),
            "{screen}"
        );
        assert!(
            screen.contains("Enact the nightly audit order."),
            "{screen}"
        );
        assert!(
            screen.contains("worktree oops-rs/senate @ mini"),
            "{screen}"
        );
        // The standing order's prompt, every line of it.
        assert!(screen.contains("Audit every crate."), "{screen}");
        assert!(
            screen.contains("Report drift as a proposal, never a commit."),
            "{screen}"
        );
        assert!(
            screen.contains("a approve · x reject · Esc back"),
            "{screen}"
        );

        // It scrolls to the body.
        let short = text(&v, 14, 120);
        assert!(!short.contains("Drift keeps coming back"), "{short}");
        type_keys(&mut v, b"\x1b[6~\x1b[6~\x1b[6~");
        assert!(text(&v, 14, 120).contains("Drift keeps coming back"));
        type_keys(&mut v, b"g");
        assert!(text(&v, 14, 120).contains("Run the audit nightly"));

        // The first `a` asks; Esc lets it go and keeps the reader.
        type_keys(&mut v, b"a");
        let asked = v.notice.clone().unwrap();
        assert!(asked.contains("Approve proposal #77 (rev"), "{asked}");
        assert!(text(&v, 24, 120).contains("a again to approve"));
        type_keys(&mut v, b"\x1b");
        assert!(v.gov.reader.as_ref().unwrap().confirm.is_none());
        assert!(v.gov.reader.is_some());

        // A revision that arrives after the first press is not approved.
        type_keys(&mut v, b"a");
        let mut revised = d.clone();
        revised.revision = EventId::new();
        revised.revision_count = 3;
        v.gov.reader.as_ref().unwrap().set(revised);
        type_keys(&mut v, b"a");
        assert!(
            v.notice.as_deref().unwrap().contains("changed"),
            "{:?}",
            v.notice
        );
        assert!(v.gov.reader.as_ref().unwrap().confirm.is_none());

        // Asked twice for the revision shown: it is sent (no daemon here).
        type_keys(&mut v, b"aa");
        assert_eq!(v.notice.as_deref(), Some("No daemon to ask"));

        // `x` rejects the same way: it asks first.
        type_keys(&mut v, b"x");
        assert!(v.notice.as_deref().unwrap().contains("Reject proposal #77"));

        // Backspace goes back to the list too (after letting the ask go).
        type_keys(&mut v, b"\x7f");
        type_keys(&mut v, b"\x7f");
        assert!(v.gov.reader.is_none());
        // `a` on the row of a proposal read at its revision asks at once.
        lock(&v.gov.read).insert(("senate".into(), Seq(77)), d.clone());
        v.gov.selected = 0;
        type_keys(&mut v, b"a");
        assert!(v.gov.reader.is_some());
        assert!(
            v.notice
                .as_deref()
                .unwrap()
                .contains("Approve proposal #77"),
            "{:?}",
            v.notice
        );
        // A key the reader does not take (Tab to the sidebar) lets the
        // confirmation go: coming back, one `a` only asks again.
        type_keys(&mut v, b"\t");
        assert!(v.gov.reader.as_ref().unwrap().confirm.is_none());
        type_keys(&mut v, b"\t");
        // Resolved here, it leaves the list at once.
        type_keys(&mut v, b"q");
        assert!(v.gov.reader.is_none());
        lock(&v.gov.resolved).insert(("senate".into(), Seq(77)));
        assert!(v.needs_you().iter().all(|i| i.need != Need::Proposal));
    }
}
