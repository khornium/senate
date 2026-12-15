//! Governance in chat: proposals (议案), agendas (议程) and standing orders
//! (常设令), through [`senate_core::Hub`]'s governance seam only, so they
//! work alike on every chat platform.
//!
//! - **Proposal cards.** A `note` carrying a v1
//!   [`ProposalPayload`] (a proposal's root, or a revision in its thread) is
//!   posted to the committee's mirror group as a card: number, revision,
//!   title, effect, resolution and, for a standing order, its scope,
//!   schedule, intake and its **whole prompt**, so a person sees every
//!   instruction they would authorize. Each card is recorded under the seq
//!   of the revision it shows.
//! - **Revision-pinned votes.** A person's 「批准」 / "approve" (or 「驳回：
//!   理由」 / "reject: reason") in reply to a card resolves exactly the
//!   revision that card shows: the card's mirror ref names the revision's
//!   seq, whose event id is the `expected_revision`. A newer revision since
//!   is refused by the server and the person is told to read the latest
//!   card. The older string proposals (`meta.proposal == "decision"`) are
//!   still confirmed the older way (`Engine::confirm_proposal`), which
//!   never matches an object.
//! - **Commands.** `/proposal` (`/议案`) `[list [open|approved|rejected|all]
//!   | show <seq> | approve <seq> [<revision>] | reject <seq> [<reason>]]`;
//!   `/agenda` (`/议程`) `[list | set <name> <title> :: <body> | close
//!   <name>]`; `/order` (`/常设令`) `[list | run <name> | pause <name> |
//!   resume <name> | revoke <name> | matters <name> | dismiss <name>
//!   <matter>]`. Listing is open to anyone in the group; everything else is
//!   a person's alone (never a guest, an agent, a bot or simulated chat),
//!   and the server checks that person's rights again. `approve` without a
//!   revision restates the revision it would approve and waits for a yes,
//!   bound to that revision.
//! - **Silent when green.** A standing order's run whose order is
//!   `silent_when_green` is not mirrored: neither its root nor its
//!   progress. It comes to chat only when it is no longer green: a
//!   proposal it opens (its own card), an escalation to a person (the
//!   thread is posted, then the escalation), or a completion note (the
//!   server writes none for a plain green run), posted as one line on
//!   recovery.
//! - **Agendas in the Brain's prompt.** The committee's active agendas, and
//!   the Senate's own on `office` while `office` is public, are given to
//!   the Brain with every utterance ([`AgendaNote`]).

use chrono::{DateTime, Utc};
use senate_core::api::{
    OFFICE_COMMITTEE, OrderStateChange, OrderView, ProposalAction, ProposalDetail,
    ProposalStateFilter, PutAgendaRequest, ResolveProposalRequest, RunOrderRequest,
};
use senate_core::{
    ActionSpec, AgendaRecord, AgendaState, CommitteeId, Event, EventId, HubError, IntakeDispatch,
    Locale, Name, OrderRunOutcome, OrderRunPayload, OrderScope, OrderState, PostTarget,
    ProposalEffect, ProposalPayload, ProposalState, Seq, StandingOrderSpec, meta,
};
use serde_json::Value;

use super::{ActionError, Engine, Flow, MirrorPlan, PendingAction, Stall};
use crate::brain::AgendaNote;
use crate::render;

/// Characters of a proposal's Markdown body a card carries; `/proposal
/// show` carries more.
const CARD_BODY_CHARS: usize = 1_500;
const SHOW_BODY_CHARS: usize = 3_000;
/// Proposals a list shows.
const LIST_PROPOSALS: usize = 20;
/// Characters of an agenda's body a list line carries.
const AGENDA_LINE_CHARS: usize = 120;
/// Shortest revision fragment accepted: a suffix (the ULID's random part)
/// of at least this many characters…
const MIN_REVISION_SUFFIX: usize = 6;
/// …or a prefix long enough to reach past its 10-character time part.
const MIN_REVISION_PREFIX: usize = 16;

// ----- what a person asks ------------------------------------------------------

/// What `/proposal <args>` asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProposalCmd {
    List(ProposalStateFilter),
    Show(Seq),
    Approve(Seq, Option<String>),
    Reject(Seq, Option<String>),
}

/// What `/agenda <args>` asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AgendaCmd {
    List,
    Set {
        name: Name,
        title: String,
        body: String,
    },
    Close(Name),
}

/// What `/order <args>` asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OrderCmd {
    List,
    Run(Name),
    State(Name, OrderStateChange),
    Matters(Name),
    Dismiss(Name, String),
}

/// A governance action restated or run as the person who asked or
/// confirmed it.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum GovOp {
    /// Approve or reject proposal `root` at exactly `revision`.
    Resolve {
        root: Seq,
        revision: EventId,
        title: String,
        approve: bool,
        reason: Option<String>,
        /// What the restatement says it approves (the revision, the
        /// resolution, a standing order's prompt).
        restated: String,
    },
    SetAgenda {
        name: Name,
        title: String,
        body: String,
        state: AgendaState,
    },
    RunOrder {
        name: Name,
    },
    OrderState {
        name: Name,
        change: OrderStateChange,
    },
    Dismiss {
        name: Name,
        matter: String,
    },
}

impl GovOp {
    pub(super) fn describe(&self, l: Locale, committee: &CommitteeId) -> String {
        match self {
            Self::Resolve {
                approve: true,
                restated,
                ..
            } => restated.clone(),
            Self::Resolve {
                root,
                title,
                reason,
                ..
            } => match (l, reason) {
                (Locale::Zh, Some(r)) => format!("驳回议案 #{root}「{title}」，理由：{r}。"),
                (Locale::Zh, None) => format!("驳回议案 #{root}「{title}」。"),
                (Locale::En, Some(r)) => {
                    format!("Reject proposal #{root} \"{title}\", because: {r}.")
                }
                (Locale::En, None) => format!("Reject proposal #{root} \"{title}\"."),
            },
            Self::SetAgenda {
                name,
                title,
                state: AgendaState::Active,
                ..
            } => match l {
                Locale::Zh => format!("在 {committee} 设置议程 `{name}`：{title}。"),
                Locale::En => format!("Set agenda `{name}` on {committee}: {title}."),
            },
            Self::SetAgenda { name, .. } => match l {
                Locale::Zh => format!("关闭 {committee} 的议程 `{name}`。"),
                Locale::En => format!("Close agenda `{name}` on {committee}."),
            },
            Self::RunOrder { name } => match l {
                Locale::Zh => format!("立即运行常设令 `{name}`。"),
                Locale::En => format!("Run standing order `{name}` now."),
            },
            Self::OrderState { name, change } => {
                let verb = match (l, change) {
                    (Locale::Zh, OrderStateChange::Pause) => "暂停",
                    (Locale::Zh, OrderStateChange::Resume) => "恢复",
                    (Locale::Zh, OrderStateChange::Revoke) => "撤销",
                    (Locale::En, OrderStateChange::Pause) => "Pause",
                    (Locale::En, OrderStateChange::Resume) => "Resume",
                    (Locale::En, OrderStateChange::Revoke) => "Revoke",
                };
                match l {
                    Locale::Zh => format!("{verb}常设令 `{name}`。"),
                    Locale::En => format!("{verb} standing order `{name}`."),
                }
            }
            Self::Dismiss { name, matter } => match l {
                Locale::Zh => format!("移除常设令 `{name}` 的待处理事项 `{matter}`。"),
                Locale::En => {
                    format!("Dismiss pending matter `{matter}` of standing order `{name}`.")
                }
            },
        }
    }
}

fn split_verb(args: &str) -> (String, &str) {
    let args = args.trim();
    match args.find(char::is_whitespace) {
        Some(at) => (args[..at].to_lowercase(), args[at..].trim()),
        None => (args.to_lowercase(), ""),
    }
}

fn parse_seq(word: &str) -> Option<Seq> {
    word.trim()
        .trim_start_matches(['#', '＃'])
        .parse::<u64>()
        .ok()
        .map(Seq)
}

fn parse_name(word: &str) -> Option<Name> {
    Name::new(word.trim().trim_matches('`')).ok()
}

pub(super) fn proposal_usage(l: Locale) -> &'static str {
    l.pick(
        "用法：/proposal [list [open|approved|rejected|all] | show <seq> | approve <seq> [<版本>] | reject <seq> [<理由>]]",
        "Usage: /proposal [list [open|approved|rejected|all] | show <seq> | approve <seq> [<revision>] | reject <seq> [<reason>]]",
    )
}

pub(super) fn agenda_usage(l: Locale) -> &'static str {
    l.pick(
        "用法：/agenda [list | set <name> <标题> :: <正文> | close <name>]",
        "Usage: /agenda [list | set <name> <title> :: <body> | close <name>]",
    )
}

pub(super) fn order_usage(l: Locale) -> &'static str {
    l.pick(
        "用法：/order [list | run <name> | pause <name> | resume <name> | revoke <name> | matters <name> | dismiss <name> <matter>]",
        "Usage: /order [list | run <name> | pause <name> | resume <name> | revoke <name> | matters <name> | dismiss <name> <matter>]",
    )
}

pub(super) fn parse_proposal_args(args: &str, l: Locale) -> Result<ProposalCmd, String> {
    let (verb, rest) = split_verb(args);
    let usage = || proposal_usage(l).to_owned();
    match verb.as_str() {
        "" | "list" | "ls" | "列表" => {
            let filter = match rest.to_lowercase().as_str() {
                "" | "open" | "待批" | "未决" => ProposalStateFilter::Open,
                "approved" | "已批准" | "批准" => ProposalStateFilter::Approved,
                "rejected" | "已驳回" | "驳回" => ProposalStateFilter::Rejected,
                "all" | "全部" => ProposalStateFilter::All,
                _ => return Err(usage()),
            };
            Ok(ProposalCmd::List(filter))
        }
        "show" | "查看" => parse_seq(rest).map(ProposalCmd::Show).ok_or_else(usage),
        "approve" | "批准" => {
            let (seq, revision) = match rest.split_once(char::is_whitespace) {
                Some((seq, revision)) => (seq, Some(revision.trim().to_owned())),
                None => (rest, None),
            };
            let seq = parse_seq(seq).ok_or_else(usage)?;
            if revision
                .as_deref()
                .is_some_and(|r| r.contains(char::is_whitespace))
            {
                return Err(usage());
            }
            Ok(ProposalCmd::Approve(
                seq,
                revision.filter(|r| !r.is_empty()),
            ))
        }
        "reject" | "驳回" | "否决" => {
            let (seq, reason) = match rest.split_once(char::is_whitespace) {
                Some((seq, reason)) => (seq, Some(reason.trim().to_owned())),
                None => (rest, None),
            };
            let seq = parse_seq(seq).ok_or_else(usage)?;
            Ok(ProposalCmd::Reject(seq, reason.filter(|r| !r.is_empty())))
        }
        // `/proposal 12` reads it.
        _ if parse_seq(&verb).is_some() && rest.is_empty() => {
            Ok(ProposalCmd::Show(parse_seq(&verb).unwrap_or_default()))
        }
        _ => Err(usage()),
    }
}

pub(super) fn parse_agenda_args(args: &str, l: Locale) -> Result<AgendaCmd, String> {
    let (verb, rest) = split_verb(args);
    let usage = || agenda_usage(l).to_owned();
    match verb.as_str() {
        "" | "list" | "ls" | "列表" => Ok(AgendaCmd::List),
        "set" | "设置" | "设定" => {
            let (name, rest) = match rest.find(char::is_whitespace) {
                Some(at) => (&rest[..at], rest[at..].trim_start_matches([' ', '\t'])),
                None => return Err(usage()),
            };
            let name = parse_name(name).ok_or_else(usage)?;
            let (title, body) = match rest.split_once("::") {
                Some((title, body)) => (title, body),
                None => rest.split_once('\n').unwrap_or((rest, "")),
            };
            let title = title.trim();
            if title.is_empty() || title.contains('\n') {
                return Err(usage());
            }
            Ok(AgendaCmd::Set {
                name,
                title: title.to_owned(),
                body: body.trim().to_owned(),
            })
        }
        "close" | "关闭" | "结束" if !rest.contains(char::is_whitespace) => {
            parse_name(rest).map(AgendaCmd::Close).ok_or_else(usage)
        }
        _ => Err(usage()),
    }
}

pub(super) fn parse_order_args(args: &str, l: Locale) -> Result<OrderCmd, String> {
    let (verb, rest) = split_verb(args);
    let usage = || order_usage(l).to_owned();
    let one = |rest: &str| -> Result<Name, String> {
        if rest.contains(char::is_whitespace) {
            return Err(usage());
        }
        parse_name(rest).ok_or_else(usage)
    };
    match verb.as_str() {
        "" | "list" | "ls" | "列表" => Ok(OrderCmd::List),
        "run" | "运行" | "立即运行" => one(rest).map(OrderCmd::Run),
        "pause" | "暂停" => one(rest).map(|n| OrderCmd::State(n, OrderStateChange::Pause)),
        "resume" | "恢复" => one(rest).map(|n| OrderCmd::State(n, OrderStateChange::Resume)),
        "revoke" | "撤销" => one(rest).map(|n| OrderCmd::State(n, OrderStateChange::Revoke)),
        "matters" | "事项" | "待处理" => one(rest).map(OrderCmd::Matters),
        "dismiss" | "忽略" | "移除" => match rest.split_once(char::is_whitespace) {
            Some((name, matter)) if !matter.trim().contains(char::is_whitespace) => {
                Ok(OrderCmd::Dismiss(
                    parse_name(name).ok_or_else(usage)?,
                    matter.trim().to_owned(),
                ))
            }
            _ => Err(usage()),
        },
        _ => Err(usage()),
    }
}

/// Whether `/proposal <args>` would change anything (a wrong use changes
/// nothing: it is answered with the usage).
pub(crate) fn proposal_changes_state(args: &str) -> bool {
    matches!(
        parse_proposal_args(args, Locale::En),
        Ok(ProposalCmd::Approve(..) | ProposalCmd::Reject(..))
    )
}

pub(crate) fn agenda_changes_state(args: &str) -> bool {
    matches!(
        parse_agenda_args(args, Locale::En),
        Ok(AgendaCmd::Set { .. } | AgendaCmd::Close(_))
    )
}

pub(crate) fn order_changes_state(args: &str) -> bool {
    matches!(
        parse_order_args(args, Locale::En),
        Ok(OrderCmd::Run(_) | OrderCmd::State(..) | OrderCmd::Dismiss(..))
    )
}

/// A person's vote in reply to a proposal's card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Vote {
    Approve,
    Reject(Option<String>),
}

/// 「批准」 / "approve", or 「驳回：理由」 / "reject: reason" (a leading
/// mention dropped); `None` for anything else.
pub(super) fn parse_vote(text: &str) -> Option<Vote> {
    let mut text = text.trim();
    while let Some(rest) = text.strip_prefix('@') {
        text = rest
            .find(char::is_whitespace)
            .map_or("", |at| rest[at..].trim_start());
    }
    let bare = text
        .trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, '。' | '.' | '!' | '！' | '~' | '～')
        })
        .to_lowercase();
    if matches!(bare.as_str(), "approve" | "approved" | "批准") {
        return Some(Vote::Approve);
    }
    for prefix in ["rejected", "reject", "驳回", "否决"] {
        let Some(rest) = bare.strip_prefix(prefix) else {
            continue;
        };
        let ascii = prefix.is_ascii();
        if ascii
            && !rest.is_empty()
            && !rest
                .starts_with(|c: char| c.is_whitespace() || matches!(c, ':' | '：' | ',' | '，'))
        {
            return None;
        }
        // The reason as written, not lowercased: the prefix is ASCII or
        // has no case, so it is as long in the original.
        let original = &text[prefix.len()..];
        let reason = original
            .trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, ':' | '：' | ',' | '，' | '-' | '—')
            })
            .trim();
        return Some(Vote::Reject(
            (!reason.is_empty()).then(|| reason.to_owned()),
        ));
    }
    None
}

/// Whether a revision fragment a person typed names `revision`: the whole
/// id, a suffix of at least [`MIN_REVISION_SUFFIX`] characters (what a card
/// shows), or a prefix of at least [`MIN_REVISION_PREFIX`].
pub(super) fn revision_matches(revision: &EventId, typed: &str) -> bool {
    let full = revision.to_string().to_ascii_uppercase();
    let typed = typed
        .trim()
        .trim_start_matches(['…', '.'])
        .to_ascii_uppercase();
    full == typed
        || (typed.len() >= MIN_REVISION_SUFFIX && full.ends_with(&typed))
        || (typed.len() >= MIN_REVISION_PREFIX && full.starts_with(&typed))
}

/// The last eight characters of a revision id, as a card shows it.
pub(super) fn short_revision(revision: &EventId) -> String {
    let full = revision.to_string();
    let at = full.len().saturating_sub(8);
    format!("…{}", &full[at..])
}

// ----- texts -------------------------------------------------------------------

pub(crate) fn simulated_governance(l: Locale) -> &'static str {
    l.pick(
        "模拟消息不能批准或驳回议案，也不能改动议程或常设令；请在真实群聊中操作。",
        "Simulated messages cannot approve or reject proposals, or change agendas or standing orders; do this in a real chat.",
    )
}

fn only_people(l: Locale) -> &'static str {
    l.pick(
        "只有名册上的人本人可以批准或驳回议案、改动议程或常设令；Agent、访客和机器人都不行。",
        "Only a person on the roster may approve or reject proposals, or change agendas or standing orders; never an agent, a guest or a bot.",
    )
}

fn not_done(l: Locale, why: &str) -> String {
    match l {
        Locale::Zh => format!("未执行：{why}"),
        Locale::En => format!("Not done: {why}"),
    }
}

fn hub_refusal(l: Locale, error: HubError) -> Result<String, Stall> {
    match error {
        HubError::Rejected(why) | HubError::NotFound(why) | HubError::Unavailable(why) => {
            Ok(not_done(l, &why))
        }
        HubError::Unresolved(why) => Ok(not_done(l, &why.to_string())),
        other => Err(Stall::Hub(other)),
    }
}

fn no_proposal(l: Locale, seq: Seq) -> String {
    match l {
        Locale::Zh => format!("没有议案 #{seq}。"),
        Locale::En => format!("There is no proposal #{seq}."),
    }
}

fn state_word(l: Locale, state: ProposalState) -> &'static str {
    match (l, state) {
        (Locale::Zh, ProposalState::Open) => "待批",
        (Locale::Zh, ProposalState::Approved) => "已批准",
        (Locale::Zh, ProposalState::Rejected) => "已驳回",
        (Locale::En, ProposalState::Open) => "open",
        (Locale::En, ProposalState::Approved) => "approved",
        (Locale::En, ProposalState::Rejected) => "rejected",
    }
}

fn already(l: Locale, root: Seq, state: ProposalState) -> String {
    match l {
        Locale::Zh => format!("议案 #{root} 已经{}。", state_word(l, state)),
        Locale::En => format!("Proposal #{root} is already {}.", state_word(l, state)),
    }
}

/// The proposal moved on since the revision a person acted on.
fn stale(l: Locale, root: Seq, current: &ProposalDetail) -> String {
    match l {
        Locale::Zh => format!(
            "议案 #{root} 已更新到第 {} 版（{}），你看到的不是最新版本，未执行。请先查看最新的议案卡片（/proposal show {root}）再决定。",
            current.revision_count,
            short_revision(&current.revision)
        ),
        Locale::En => format!(
            "Proposal #{root} was updated to revision {} ({}): what you saw is not the latest, so nothing was done. Review the latest card (/proposal show {root}) first.",
            current.revision_count,
            short_revision(&current.revision)
        ),
    }
}

fn legacy_hint(l: Locale, root: Seq) -> String {
    match l {
        Locale::Zh => format!("议案 #{root} 是旧式提议：在它的话题里回复「对」即可记为决策。"),
        Locale::En => format!(
            "Proposal #{root} is in the older form: reply \"yes\" in its thread to record it as a decision."
        ),
    }
}

fn effect_badge(l: Locale, effect: &ProposalEffect) -> String {
    match (l, effect) {
        (Locale::Zh, ProposalEffect::Decision) => "【决策】".into(),
        (Locale::Zh, ProposalEffect::Agenda { spec }) => format!("【议程 `{}`】", spec.name),
        (Locale::Zh, ProposalEffect::StandingOrder { spec }) => {
            format!("【常设令 `{}`】", spec.name)
        }
        (Locale::En, ProposalEffect::Decision) => "[Decision]".into(),
        (Locale::En, ProposalEffect::Agenda { spec }) => format!("[Agenda `{}`]", spec.name),
        (Locale::En, ProposalEffect::StandingOrder { spec }) => {
            format!("[StandingOrder `{}`]", spec.name)
        }
        (Locale::Zh, ProposalEffect::Action { spec }) => format!("【动作 `{}`】", spec.action),
        (Locale::En, ProposalEffect::Action { spec }) => format!("[Action `{}`]", spec.action),
    }
}

fn cut(text: &str, max: usize) -> (String, bool) {
    let text = text.trim();
    if text.chars().count() <= max {
        return (text.to_owned(), false);
    }
    (text.chars().take(max).collect(), true)
}

fn fenced(text: &str) -> String {
    let fence = fence_for(text);
    format!("{fence}\n{}\n{fence}", text.trim_end())
}

/// A backtick fence longer than any run of backticks in `text` (at least
/// three), so nothing in it can close the block early.
fn fence_for(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat((longest + 1).max(3))
}

/// An action's spec exactly as approved: its canonical rendering whole, in
/// a fence nothing inside it can close, never cut or put into prose.
fn action_spec_block(spec: &ActionSpec) -> String {
    let canonical = spec.render_canonical();
    let fence = fence_for(&canonical);
    format!("{fence}\n{canonical}\n{fence}")
}

fn scope_line(l: Locale, scope: &OrderScope) -> String {
    match (l, scope) {
        (Locale::Zh, OrderScope::Advisory) => "范围：咨询（交给委员会主席）".into(),
        (Locale::En, OrderScope::Advisory) => "Scope: advisory (put to the chair)".into(),
        (Locale::Zh, OrderScope::Worktree { machine, repo }) => {
            format!("范围：工作树（机器 `{machine}`，仓库 `{repo}`）")
        }
        (Locale::En, OrderScope::Worktree { machine, repo }) => {
            format!("Scope: worktree on `{machine}`, repository `{repo}`")
        }
    }
}

fn trigger_words(l: Locale, spec: &StandingOrderSpec) -> String {
    let mut parts = Vec::new();
    if let Some(schedule) = &spec.schedule {
        let tz = schedule.tz.as_deref().unwrap_or("UTC");
        parts.push(match l {
            Locale::Zh => format!("定时 `{}`（{tz}）", schedule.cron),
            Locale::En => format!("schedule `{}` ({tz})", schedule.cron),
        });
    }
    if let Some(intake) = &spec.intake {
        parts.push(match (l, intake.dispatch) {
            (Locale::Zh, IntakeDispatch::Immediate) => "接入即运行".to_owned(),
            (Locale::Zh, IntakeDispatch::OnSchedule) => "积压（随定时运行）".to_owned(),
            (Locale::En, IntakeDispatch::Immediate) => "intake immediate".to_owned(),
            (Locale::En, IntakeDispatch::OnSchedule) => "backlog (on schedule)".to_owned(),
        });
    }
    parts.join(" + ")
}

/// Everything a standing order would be authorized to do, the prompt whole.
fn order_spec_lines(l: Locale, spec: &StandingOrderSpec) -> String {
    let mut out = vec![
        match l {
            Locale::Zh => format!("常设令 `{}`：{}", spec.name, spec.title),
            Locale::En => format!("Standing order `{}`: {}", spec.name, spec.title),
        },
        scope_line(l, &spec.scope),
    ];
    out.push(match (&spec.schedule, l) {
        (Some(s), Locale::Zh) => format!(
            "时间表：`{}`（{}）{}",
            s.cron,
            s.tz.as_deref().unwrap_or("UTC"),
            if s.silent_when_green {
                "；无异常时静默"
            } else {
                ""
            }
        ),
        (Some(s), Locale::En) => format!(
            "Schedule: `{}` ({}){}",
            s.cron,
            s.tz.as_deref().unwrap_or("UTC"),
            if s.silent_when_green {
                "; silent when green"
            } else {
                ""
            }
        ),
        (None, Locale::Zh) => "时间表：无".into(),
        (None, Locale::En) => "Schedule: none".into(),
    });
    out.push(match (&spec.intake, l) {
        (Some(i), Locale::Zh) => format!(
            "接入：{}；每次最多 {} 项，最多积压 {} 项",
            match i.dispatch {
                IntakeDispatch::Immediate => "到达即运行",
                IntakeDispatch::OnSchedule => "积压，随定时运行",
            },
            i.batch_limit,
            i.max_pending
        ),
        (Some(i), Locale::En) => format!(
            "Intake: {}; up to {} per run, at most {} pending",
            match i.dispatch {
                IntakeDispatch::Immediate => "runs as items arrive",
                IntakeDispatch::OnSchedule => "backlog, run on schedule",
            },
            i.batch_limit,
            i.max_pending
        ),
        (None, Locale::Zh) => "接入：无".into(),
        (None, Locale::En) => "Intake: none".into(),
    });
    out.push(
        l.pick(
            "指令（全文，每次运行都会收到）：",
            "Prompt (in full; every run is given exactly this):",
        )
        .to_owned(),
    );
    out.push(fenced(&spec.prompt));
    out.join("\n")
}

/// A proposal's revision as people read it before resolving it.
struct ProposalView<'a> {
    root: Seq,
    revision: &'a EventId,
    /// `Some(n)`: the n-th revision; `None` when not known.
    number: Option<u32>,
    title: &'a str,
    resolution: &'a str,
    effect: &'a ProposalEffect,
    body: &'a str,
    state: ProposalState,
    origin_order: Option<&'a Name>,
}

fn proposal_text(l: Locale, view: &ProposalView<'_>, body_chars: usize) -> String {
    let root = view.root;
    let short = short_revision(view.revision);
    let mut out = Vec::new();
    out.push(match (l, view.number) {
        (Locale::Zh, Some(n)) => format!(
            "议案 #{root} · 第 {n} 版（{short}）{} · {}",
            effect_badge(l, view.effect),
            state_word(l, view.state)
        ),
        (Locale::Zh, None) => format!(
            "议案 #{root}（版本 {short}）{} · {}",
            effect_badge(l, view.effect),
            state_word(l, view.state)
        ),
        (Locale::En, Some(n)) => format!(
            "Proposal #{root} · rev #{n} ({short}) {} · {}",
            effect_badge(l, view.effect),
            state_word(l, view.state)
        ),
        (Locale::En, None) => format!(
            "Proposal #{root} (revision {short}) {} · {}",
            effect_badge(l, view.effect),
            state_word(l, view.state)
        ),
    });
    out.push(match l {
        Locale::Zh => format!("标题：{}", view.title),
        Locale::En => format!("Title: {}", view.title),
    });
    out.push(match l {
        Locale::Zh => format!("决议：{}", view.resolution.trim()),
        Locale::En => format!("Resolution: {}", view.resolution.trim()),
    });
    if let Some(order) = view.origin_order {
        out.push(match l {
            Locale::Zh => format!("由常设令 `{order}` 的运行提出"),
            Locale::En => format!("Opened by a run of standing order `{order}`"),
        });
    }
    match view.effect {
        ProposalEffect::Decision => {}
        ProposalEffect::Agenda { spec } => {
            out.push(match l {
                Locale::Zh => format!("议程 `{}`：{}", spec.name, spec.title),
                Locale::En => format!("Agenda `{}`: {}", spec.name, spec.title),
            });
            if !spec.body.trim().is_empty() {
                out.push(fenced(&spec.body));
            }
        }
        ProposalEffect::StandingOrder { spec } => out.push(order_spec_lines(l, spec)),
        ProposalEffect::Action { spec } => {
            out.push(match l {
                Locale::Zh => format!(
                    "动作 `{}`，由 [senator::{}] 执行；批准即派发以下内容（全文）：",
                    spec.action, spec.seat
                ),
                Locale::En => format!(
                    "Action `{}` for [senator::{}]; approving dispatches exactly this:",
                    spec.action, spec.seat
                ),
            });
            out.push(action_spec_block(spec));
        }
    }
    let (body, more) = cut(view.body, body_chars);
    if !body.is_empty() {
        out.push(String::new());
        out.push(body);
        if more {
            out.push(match l {
                Locale::Zh => format!("…（全文：/proposal show {root}）"),
                Locale::En => format!("… (in full: /proposal show {root})"),
            });
        }
    }
    if view.state == ProposalState::Open {
        out.push(String::new());
        out.push(match l {
            Locale::Zh => format!(
                "批准：直接回复本条「批准」，或 /proposal approve {root} {}；驳回：回复「驳回：理由」，或 /proposal reject {root} <理由>",
                view.revision
            ),
            Locale::En => format!(
                "To approve, reply \"approve\" to this message, or /proposal approve {root} {}; to reject, reply \"reject: <reason>\", or /proposal reject {root} <reason>",
                view.revision
            ),
        });
    }
    out.join("\n")
}

fn restate_approval(l: Locale, detail: &ProposalDetail, revision: &EventId) -> String {
    let mut out = match l {
        Locale::Zh => format!(
            "批准议案 #{}「{}」的第 {} 版（版本 {revision}），决议：{}。",
            detail.root_seq,
            detail.title,
            detail.revision_count,
            detail.resolution.trim()
        ),
        Locale::En => format!(
            "Approve proposal #{} \"{}\" at revision {} ({revision}), resolving: {}.",
            detail.root_seq,
            detail.title,
            detail.revision_count,
            detail.resolution.trim()
        ),
    };
    match &detail.effect {
        ProposalEffect::Decision => {}
        ProposalEffect::Agenda { spec } => out.push_str(&match l {
            Locale::Zh => format!("\n它会设置议程 `{}`：{}。\n", spec.name, spec.title),
            Locale::En => format!("\nIt sets agenda `{}`: {}.\n", spec.name, spec.title),
        }),
        ProposalEffect::StandingOrder { spec } => {
            out.push_str(l.pick("\n它会颁行：\n", "\nIt enacts:\n"));
            out.push_str(&order_spec_lines(l, spec));
            out.push('\n');
        }
        ProposalEffect::Action { spec } => {
            out.push_str(&match l {
                Locale::Zh => format!("\n它会把以下动作派发给 [senator::{}] 执行：\n", spec.seat),
                Locale::En => format!("\nIt dispatches this action to [senator::{}]:\n", spec.seat),
            });
            out.push_str(&action_spec_block(spec));
            out.push('\n');
        }
    }
    out
}

/// After an action proposal is approved: where its dispatch went, and the
/// spec it carries restated whole. Empty for any other proposal.
fn action_dispatched(l: Locale, detail: &ProposalDetail, dispatch_seq: Option<Seq>) -> String {
    let ProposalEffect::Action { spec } = &detail.effect else {
        return String::new();
    };
    let head = match (l, dispatch_seq) {
        (Locale::Zh, Some(seq)) => format!(
            "已派发给 [senator::{}]（请求 #{seq}），内容如下：",
            spec.seat
        ),
        (Locale::En, Some(seq)) => {
            format!("Dispatched to [senator::{}] as request #{seq}:", spec.seat)
        }
        (Locale::Zh, None) => format!(
            "派发给 [senator::{}] 的请求尚未写入，服务器会自动补写；内容如下：",
            spec.seat
        ),
        (Locale::En, None) => format!(
            "The dispatch to [senator::{}] is not written yet; the server writes it on its next sweep. It carries:",
            spec.seat
        ),
    };
    format!("\n{head}\n{}", action_spec_block(spec))
}

fn when(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M UTC").to_string()
}

fn order_line(l: Locale, view: &OrderView) -> String {
    let spec = &view.order.spec;
    let state = match (l, spec.state) {
        (Locale::Zh, OrderState::Active) => "生效",
        (Locale::Zh, OrderState::Paused) => "暂停",
        (Locale::Zh, OrderState::Revoked) => "已撤销",
        (Locale::En, OrderState::Active) => "active",
        (Locale::En, OrderState::Paused) => "paused",
        (Locale::En, OrderState::Revoked) => "revoked",
    };
    let outcome = view.last_outcome.map(|o| match (l, o) {
        (Locale::Zh, OrderRunOutcome::Clear) => "无异常",
        (Locale::Zh, OrderRunOutcome::Finding) => "有发现",
        (Locale::Zh, OrderRunOutcome::Failed) => "失败",
        (Locale::En, OrderRunOutcome::Clear) => "clear",
        (Locale::En, OrderRunOutcome::Finding) => "finding",
        (Locale::En, OrderRunOutcome::Failed) => "failed",
    });
    let mut parts = vec![match l {
        Locale::Zh => format!(
            "- `{}`（第 {} 版）{} · {state} · {}",
            spec.name,
            view.order.revision,
            spec.title,
            trigger_words(l, spec)
        ),
        Locale::En => format!(
            "- `{}` (rev {}) {} · {state} · {}",
            spec.name,
            view.order.revision,
            spec.title,
            trigger_words(l, spec)
        ),
    }];
    if let Some(run) = &view.active_run {
        parts.push(match l {
            Locale::Zh => format!("运行中（seq {}）", run.run_seq),
            Locale::En => format!("running (seq {})", run.run_seq),
        });
    }
    if let Some(outcome) = outcome {
        parts.push(match l {
            Locale::Zh => format!("上次：{outcome}"),
            Locale::En => format!("last: {outcome}"),
        });
    }
    if let Some(next) = view.next_tick {
        parts.push(match l {
            Locale::Zh => format!("下次：{}", when(next)),
            Locale::En => format!("next: {}", when(next)),
        });
    }
    parts.push(match l {
        Locale::Zh => format!("待处理 {}", view.pending),
        Locale::En => format!("{} pending", view.pending),
    });
    parts.join(" · ")
}

fn agenda_line(l: Locale, agenda: &AgendaRecord) -> String {
    let (summary, more) = cut(
        agenda
            .body
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or(""),
        AGENDA_LINE_CHARS,
    );
    let mut line = format!("- `{}` {}", agenda.name, agenda.title);
    if !summary.is_empty() {
        line.push_str(" — ");
        line.push_str(&summary);
        if more {
            line.push('…');
        }
    }
    if agenda.state == AgendaState::Closed {
        line.push_str(l.pick("（已关闭）", " (closed)"));
    }
    line
}

/// A silent run's completion note as it comes to chat: one line on a
/// recovery, the note whole otherwise.
fn run_note_text(l: Locale, byline: &str, event: &Event, recovered_clear: bool) -> String {
    let body = event.body.trim();
    let text = if recovered_clear {
        body.lines().next().unwrap_or(body).trim().to_owned()
    } else {
        cut(body, 3_000).0
    };
    let _ = l;
    format!("**{byline}**\n{text}")
}

// ----- the engine ----------------------------------------------------------------

impl Engine {
    /// Who may act on governance from `chat`: `Err(refusal)` for simulated
    /// chat and for anyone who is not a person on the roster.
    fn governance_person(&self, chat: &Event) -> Result<Name, &'static str> {
        let l = self.locale(&chat.committee);
        if chat.is_simulated() {
            return Err(simulated_governance(l));
        }
        if chat.is_bot_chat() {
            return Err(only_people(l));
        }
        self.human_person(&chat.from).ok_or_else(|| only_people(l))
    }

    pub(super) async fn request_proposal(
        &mut self,
        chat: &Event,
        args: &str,
        confirm: bool,
    ) -> Result<Flow, Stall> {
        let committee = chat.committee.clone();
        let l = self.locale(&committee);
        let cmd = match parse_proposal_args(args, l) {
            Ok(cmd) => cmd,
            Err(usage) => return self.say(chat, &usage).await,
        };
        match cmd {
            ProposalCmd::List(filter) => {
                let page = match self.hub.proposals(&committee, filter).await {
                    Ok(page) => page,
                    Err(e) => return self.say(chat, &hub_refusal(l, e)?).await,
                };
                let lines: Vec<String> = page
                    .proposals
                    .iter()
                    .take(LIST_PROPOSALS)
                    .map(|p| match l {
                        Locale::Zh => format!(
                            "- #{} [{}] {} · {} · 第 {} 版 · {}",
                            p.root_seq,
                            state_word(l, p.state),
                            p.title,
                            kind_badge(l, &p.effect),
                            p.revision_count,
                            p.author.in_text()
                        ),
                        Locale::En => format!(
                            "- #{} [{}] {} · {} · rev {} · {}",
                            p.root_seq,
                            state_word(l, p.state),
                            p.title,
                            kind_badge(l, &p.effect),
                            p.revision_count,
                            p.author.in_text()
                        ),
                    })
                    .collect();
                let text = if lines.is_empty() {
                    match l {
                        Locale::Zh => format!("委员会 {committee} 没有这类议案。"),
                        Locale::En => format!("{committee} has no such proposals."),
                    }
                } else {
                    match l {
                        Locale::Zh => format!("委员会 {committee} 的议案：\n{}", lines.join("\n")),
                        Locale::En => format!("Proposals on {committee}:\n{}", lines.join("\n")),
                    }
                };
                self.say(chat, &text).await
            }
            ProposalCmd::Show(root) => {
                let detail = match self.hub.proposal(&committee, root).await {
                    Ok(Some(detail)) => detail,
                    Ok(None) => return self.say(chat, &no_proposal(l, root)).await,
                    Err(e) => return self.say(chat, &hub_refusal(l, e)?).await,
                };
                let text = proposal_text(
                    l,
                    &ProposalView {
                        root,
                        revision: &detail.revision,
                        number: Some(detail.revision_count),
                        title: &detail.title,
                        resolution: &detail.resolution,
                        effect: &detail.effect,
                        body: &detail.body,
                        state: detail.state,
                        origin_order: detail.origin_order.as_ref(),
                    },
                    SHOW_BODY_CHARS,
                );
                self.say(chat, &text).await
            }
            ProposalCmd::Approve(root, ref typed) | ProposalCmd::Reject(root, ref typed) => {
                let approve = matches!(cmd, ProposalCmd::Approve(..));
                if let Err(refusal) = self.governance_person(chat) {
                    return self.say(chat, refusal).await;
                }
                let detail = match self.hub.proposal(&committee, root).await {
                    Ok(Some(detail)) => detail,
                    Ok(None) => return self.say(chat, &no_proposal(l, root)).await,
                    Err(e) => return self.say(chat, &hub_refusal(l, e)?).await,
                };
                if detail.legacy {
                    return self.say(chat, &legacy_hint(l, root)).await;
                }
                if detail.state.is_terminal() {
                    return self.say(chat, &already(l, root, detail.state)).await;
                }
                let revision = detail.revision.clone();
                let (reason, confirm) = if approve {
                    if let Some(typed) = typed
                        && !revision_matches(&revision, typed)
                    {
                        return self.say(chat, &stale(l, root, &detail)).await;
                    }
                    // Without a revision, the person confirms the one shown.
                    (None, confirm || typed.is_none())
                } else {
                    (typed.clone(), confirm)
                };
                let op = GovOp::Resolve {
                    root,
                    restated: restate_approval(l, &detail, &revision),
                    revision,
                    title: detail.title.clone(),
                    approve,
                    reason,
                };
                self.restate_or_run(chat, PendingAction::Governance { committee, op }, confirm)
                    .await?;
                Ok(Flow::Done)
            }
        }
    }

    pub(super) async fn request_agenda(
        &mut self,
        chat: &Event,
        args: &str,
        confirm: bool,
    ) -> Result<Flow, Stall> {
        let committee = chat.committee.clone();
        let l = self.locale(&committee);
        let cmd = match parse_agenda_args(args, l) {
            Ok(cmd) => cmd,
            Err(usage) => return self.say(chat, &usage).await,
        };
        let op = match cmd {
            AgendaCmd::List => {
                let text = self.agenda_list(&committee).await?;
                return self.say(chat, &text).await;
            }
            AgendaCmd::Set { name, title, body } => GovOp::SetAgenda {
                name,
                title,
                body,
                state: AgendaState::Active,
            },
            AgendaCmd::Close(name) => {
                let page = match self.hub.agendas(&committee).await {
                    Ok(page) => page,
                    Err(e) => return self.say(chat, &hub_refusal(l, e)?).await,
                };
                let Some(agenda) = page.agendas.into_iter().find(|a| a.name == name) else {
                    let text = match l {
                        Locale::Zh => format!("委员会 {committee} 没有议程 `{name}`。"),
                        Locale::En => format!("{committee} has no agenda `{name}`."),
                    };
                    return self.say(chat, &text).await;
                };
                GovOp::SetAgenda {
                    name,
                    title: agenda.title,
                    body: agenda.body,
                    state: AgendaState::Closed,
                }
            }
        };
        if let Err(refusal) = self.governance_person(chat) {
            return self.say(chat, refusal).await;
        }
        self.restate_or_run(chat, PendingAction::Governance { committee, op }, confirm)
            .await?;
        Ok(Flow::Done)
    }

    /// `/agenda list`: the Senate's own agendas on `office` (while `office`
    /// is public), then this committee's.
    async fn agenda_list(&self, committee: &CommitteeId) -> Result<String, Stall> {
        let l = self.locale(committee);
        let mut out = Vec::new();
        if let Some(office) = self.readable_office(committee)
            && let Ok(page) = self.hub.agendas(&office).await
        {
            let lines: Vec<String> = page
                .agendas
                .iter()
                .filter(|a| a.state == AgendaState::Active)
                .map(|a| agenda_line(l, a))
                .collect();
            if !lines.is_empty() {
                out.push(match l {
                    Locale::Zh => format!("Senate 议程（{office}）：\n{}", lines.join("\n")),
                    Locale::En => format!("Senate agendas ({office}):\n{}", lines.join("\n")),
                });
            }
        }
        let page = match self.hub.agendas(committee).await {
            Ok(page) => page,
            Err(e) => return hub_refusal(l, e),
        };
        let lines: Vec<String> = page
            .agendas
            .iter()
            .filter(|a| a.state == AgendaState::Active)
            .map(|a| agenda_line(l, a))
            .collect();
        out.push(if lines.is_empty() {
            match l {
                Locale::Zh => format!("委员会 {committee} 没有生效的议程。"),
                Locale::En => format!("{committee} has no active agendas."),
            }
        } else {
            match l {
                Locale::Zh => format!("委员会 {committee} 的议程：\n{}", lines.join("\n")),
                Locale::En => format!("Agendas on {committee}:\n{}", lines.join("\n")),
            }
        });
        Ok(out.join("\n\n"))
    }

    /// `office`, when it is another committee the Speaker reads and it is
    /// not private.
    fn readable_office(&self, committee: &CommitteeId) -> Option<CommitteeId> {
        let office = CommitteeId::new(OFFICE_COMMITTEE).ok()?;
        if &office == committee {
            return None;
        }
        let state = self.committees.get(&office)?;
        (!state.visibility.is_private()).then_some(office)
    }

    pub(super) async fn request_order(
        &mut self,
        chat: &Event,
        args: &str,
        confirm: bool,
    ) -> Result<Flow, Stall> {
        let committee = chat.committee.clone();
        let l = self.locale(&committee);
        let cmd = match parse_order_args(args, l) {
            Ok(cmd) => cmd,
            Err(usage) => return self.say(chat, &usage).await,
        };
        let op = match cmd {
            OrderCmd::List => {
                let page = match self.hub.orders(&committee).await {
                    Ok(page) => page,
                    Err(e) => return self.say(chat, &hub_refusal(l, e)?).await,
                };
                let lines: Vec<String> = page.orders.iter().map(|o| order_line(l, o)).collect();
                let text = if lines.is_empty() {
                    match l {
                        Locale::Zh => format!("委员会 {committee} 没有常设令。"),
                        Locale::En => format!("{committee} has no standing orders."),
                    }
                } else {
                    match l {
                        Locale::Zh => {
                            format!("委员会 {committee} 的常设令：\n{}", lines.join("\n"))
                        }
                        Locale::En => {
                            format!("Standing orders on {committee}:\n{}", lines.join("\n"))
                        }
                    }
                };
                return self.say(chat, &text).await;
            }
            OrderCmd::Matters(name) => {
                let page = match self.hub.order_matters(&committee, &name).await {
                    Ok(page) => page,
                    Err(e) => return self.say(chat, &hub_refusal(l, e)?).await,
                };
                let lines: Vec<String> = page
                    .matters
                    .iter()
                    .map(|m| {
                        let (first, more) = cut(m.body.lines().next().unwrap_or(""), 120);
                        let mark = if m.in_run {
                            l.pick("（运行中）", " (in the run)")
                        } else {
                            ""
                        };
                        format!(
                            "- `{}`{mark} {}{}",
                            m.matter,
                            first,
                            if more { "…" } else { "" }
                        )
                    })
                    .collect();
                let text = if lines.is_empty() {
                    match l {
                        Locale::Zh => format!("常设令 `{name}` 没有待处理事项。"),
                        Locale::En => format!("Standing order `{name}` has no pending matters."),
                    }
                } else {
                    match l {
                        Locale::Zh => {
                            format!("常设令 `{name}` 的待处理事项：\n{}", lines.join("\n"))
                        }
                        Locale::En => format!(
                            "Pending matters of standing order `{name}`:\n{}",
                            lines.join("\n")
                        ),
                    }
                };
                return self.say(chat, &text).await;
            }
            OrderCmd::Run(name) => GovOp::RunOrder { name },
            OrderCmd::State(name, change) => GovOp::OrderState { name, change },
            OrderCmd::Dismiss(name, matter) => GovOp::Dismiss { name, matter },
        };
        if let Err(refusal) = self.governance_person(chat) {
            return self.say(chat, refusal).await;
        }
        self.restate_or_run(chat, PendingAction::Governance { committee, op }, confirm)
            .await?;
        Ok(Flow::Done)
    }

    /// Run `op` as `requester`, who must be a person on the roster; the
    /// server checks that person's rights.
    pub(super) async fn execute_governance(
        &self,
        committee: &CommitteeId,
        op: &GovOp,
        requester: &senate_core::Address,
    ) -> Result<String, ActionError> {
        let l = self.locale(committee);
        let Some(actor) = self.human_person(requester) else {
            return Err(ActionError::Refused);
        };
        let refused = |e: HubError| match hub_refusal(l, e) {
            Ok(text) => ActionError::NotRun(text),
            Err(stall) => ActionError::Retry(stall),
        };
        match op {
            GovOp::Resolve {
                root,
                revision,
                title,
                approve,
                reason,
                ..
            } => {
                let action = if *approve {
                    ProposalAction::Approve
                } else {
                    ProposalAction::Reject {
                        reason: reason.clone(),
                    }
                };
                let request = ResolveProposalRequest {
                    action,
                    expected_revision: revision.clone(),
                };
                match self
                    .hub
                    .resolve_proposal(&actor, committee, *root, request)
                    .await
                {
                    Ok(resolved) => {
                        let p = &resolved.proposal;
                        Ok(match (l, approve) {
                            (Locale::Zh, true) => {
                                let mut text = format!(
                                    "已批准议案 #{root}「{title}」第 {} 版（{}）。",
                                    p.revision_count,
                                    short_revision(revision)
                                );
                                text.push_str(&action_dispatched(l, p, resolved.dispatch_seq));
                                text
                            }
                            (Locale::En, true) => {
                                let mut text = format!(
                                    "Approved proposal #{root} \"{title}\" at revision {} ({}).",
                                    p.revision_count,
                                    short_revision(revision)
                                );
                                text.push_str(&action_dispatched(l, p, resolved.dispatch_seq));
                                text
                            }
                            (Locale::Zh, false) => {
                                let mut text = format!("已驳回议案 #{root}「{title}」。");
                                if p.origin_order.is_some() {
                                    text.push_str("理由已记下，这条常设令下次运行时会看到。");
                                }
                                text
                            }
                            (Locale::En, false) => {
                                let mut text = format!("Rejected proposal #{root} \"{title}\".");
                                if p.origin_order.is_some() {
                                    text.push_str(
                                        " The reason is kept for the standing order's next runs.",
                                    );
                                }
                                text
                            }
                        })
                    }
                    Err(HubError::Rejected(why)) => {
                        // Read it again: a newer revision means the person
                        // acted on what they no longer see.
                        match self.hub.proposal(committee, *root).await {
                            Ok(Some(now)) if now.state.is_terminal() => {
                                Err(ActionError::NotRun(already(l, *root, now.state)))
                            }
                            Ok(Some(now)) if &now.revision != revision => {
                                Err(ActionError::NotRun(stale(l, *root, &now)))
                            }
                            _ => Err(ActionError::NotRun(not_done(l, &why))),
                        }
                    }
                    Err(e) => Err(refused(e)),
                }
            }
            GovOp::SetAgenda {
                name,
                title,
                body,
                state,
            } => {
                let request = PutAgendaRequest {
                    title: title.clone(),
                    state: *state,
                    body: body.clone(),
                };
                let record = self
                    .hub
                    .put_agenda(&actor, committee, name, request)
                    .await
                    .map_err(refused)?;
                Ok(match (l, record.state) {
                    (Locale::Zh, AgendaState::Active) => {
                        format!(
                            "已设置议程 `{name}`：{}（seq {}）。",
                            record.title, record.seq
                        )
                    }
                    (Locale::En, AgendaState::Active) => {
                        format!(
                            "Set agenda `{name}`: {} (seq {}).",
                            record.title, record.seq
                        )
                    }
                    (Locale::Zh, AgendaState::Closed) => {
                        format!("已关闭议程 `{name}`（seq {}）。", record.seq)
                    }
                    (Locale::En, AgendaState::Closed) => {
                        format!("Closed agenda `{name}` (seq {}).", record.seq)
                    }
                })
            }
            GovOp::RunOrder { name } => {
                let run = self
                    .hub
                    .run_order(&actor, committee, name, RunOrderRequest::default())
                    .await
                    .map_err(refused)?;
                Ok(match l {
                    Locale::Zh => format!(
                        "常设令 `{name}` 已开始运行（seq {}，{} 项事项）。",
                        run.run_seq,
                        run.matters.len()
                    ),
                    Locale::En => format!(
                        "Standing order `{name}` is running (seq {}, {} matters).",
                        run.run_seq,
                        run.matters.len()
                    ),
                })
            }
            GovOp::OrderState { name, change } => {
                let record = self
                    .hub
                    .put_order_state(&actor, committee, name, *change)
                    .await
                    .map_err(refused)?;
                let state = match (l, record.spec.state) {
                    (Locale::Zh, OrderState::Active) => "生效",
                    (Locale::Zh, OrderState::Paused) => "暂停",
                    (Locale::Zh, OrderState::Revoked) => "已撤销",
                    (Locale::En, OrderState::Active) => "active",
                    (Locale::En, OrderState::Paused) => "paused",
                    (Locale::En, OrderState::Revoked) => "revoked",
                };
                Ok(match l {
                    Locale::Zh => format!("常设令 `{name}` 现在：{state}。"),
                    Locale::En => format!("Standing order `{name}` is now {state}."),
                })
            }
            GovOp::Dismiss { name, matter } => {
                let removed = self
                    .hub
                    .delete_order_matter(&actor, committee, name, matter)
                    .await
                    .map_err(refused)?;
                Ok(match (l, removed) {
                    (Locale::Zh, true) => {
                        format!("已移除常设令 `{name}` 的待处理事项 `{matter}`。")
                    }
                    (Locale::En, true) => {
                        format!("Dismissed pending matter `{matter}` of standing order `{name}`.")
                    }
                    (Locale::Zh, false) => format!("常设令 `{name}` 没有待处理事项 `{matter}`。"),
                    (Locale::En, false) => {
                        format!("Standing order `{name}` has no pending matter `{matter}`.")
                    }
                })
            }
        }
    }

    /// A person's 「批准」 / "approve" / 「驳回：…」 / "reject: …" in reply
    /// to a proposal's card resolves the revision that card shows. True
    /// when `chat` was such a vote (answered, whether it was done or not).
    pub(super) async fn vote_by_reply(&mut self, chat: &Event) -> Result<bool, Stall> {
        let Some(vote) = parse_vote(&chat.body) else {
            return Ok(false);
        };
        let Some(quoted) = chat
            .meta
            .get(meta::REPLY_TO)
            .or_else(|| chat.meta.get(meta::THREAD_ROOT))
            .and_then(Value::as_str)
        else {
            return Ok(false);
        };
        let platform = self.surface.platform().to_owned();
        let Some(card) = self.hub.mirror_of_message(&platform, quoted).await? else {
            return Ok(false);
        };
        if card.committee != chat.committee {
            return Ok(false);
        }
        let Some(revision) = self.hub.get(&chat.committee, card.seq).await? else {
            return Ok(false);
        };
        if ProposalPayload::of(&revision).is_none() {
            return Ok(false);
        }
        let l = self.locale(&chat.committee);
        if let Err(refusal) = self.governance_person(chat) {
            self.say(chat, refusal).await?;
            return Ok(true);
        }
        let root = revision.thread.unwrap_or(revision.seq);
        let title = self
            .committees
            .get(&chat.committee)
            .and_then(|s| s.governance.proposals().get(root))
            .map(|p| p.title.clone())
            .unwrap_or_default();
        let (approve, reason) = match vote {
            Vote::Approve => (true, None),
            Vote::Reject(reason) => (false, reason),
        };
        let op = GovOp::Resolve {
            root,
            revision: revision.id.clone(),
            title,
            approve,
            reason,
            restated: String::new(),
        };
        let text = match self
            .execute_governance(&chat.committee, &op, &chat.from)
            .await
        {
            Ok(text) | Err(ActionError::NotRun(text)) => text,
            Err(ActionError::Refused) => render::action_not_allowed(l),
            Err(ActionError::Retry(stall)) => return Err(stall),
        };
        self.reply_to_chat(chat, &text).await?;
        Ok(true)
    }

    /// The card of a v1 proposal's revision, recorded under that
    /// revision's seq. `None` for anything else, and for a snapshot the
    /// proposal did not take (it is an ordinary note).
    pub(super) async fn proposal_plans(
        &self,
        event: &Event,
        platform: &str,
    ) -> Result<Option<Vec<MirrorPlan>>, Stall> {
        let Some(payload) = ProposalPayload::of(event) else {
            return Ok(None);
        };
        let root = event.thread.unwrap_or(event.seq);
        let Some(state) = self.committees.get(&event.committee) else {
            return Ok(None);
        };
        let Some(record) = state.governance.proposals().get(root).filter(|p| !p.legacy) else {
            return Ok(None);
        };
        if record.revision != event.id {
            // Not a snapshot this proposal took (a revision after it was
            // resolved, or a note in a thread that is no proposal): an
            // ordinary note.
            return Ok(None);
        }
        let Some(group) = state.mirror_group().map(|g| g.group_id.clone()) else {
            return Ok(Some(Vec::new()));
        };
        let l = self.locale(&event.committee);
        let names = self.seat_names();
        let card = proposal_text(
            l,
            &ProposalView {
                root,
                revision: &event.id,
                number: Some(record.revision_count),
                title: &payload.title,
                resolution: &payload.resolution,
                effect: &payload.effect,
                body: &event.body,
                state: record.state,
                origin_order: payload.origin_order.as_ref(),
            },
            CARD_BODY_CHARS,
        );
        let text = format!("**{}**\n{card}", render::byline(l, names, event));
        let to = match event.thread {
            Some(root) => match self
                .plain_copies(&event.committee, root)
                .await?
                .into_iter()
                .find(|copy| copy.target == group && copy.platform == platform)
            {
                Some(copy) => PostTarget::Reply {
                    message_ref: copy.message_ref,
                    in_thread: true,
                },
                None => PostTarget::NewRoot {
                    group_id: group.clone(),
                },
            },
            None => PostTarget::NewRoot {
                group_id: group.clone(),
            },
        };
        Ok(Some(vec![MirrorPlan {
            to,
            text,
            target: group,
            record_as: None,
            card: None,
        }]))
    }

    /// Whether `event` is the root of a run of a standing order that stays
    /// silent while green.
    pub(super) fn is_silent_run(&self, event: &Event) -> bool {
        if event.thread.is_some() {
            return false;
        }
        let Some(OrderRunPayload::Dispatched(run)) = OrderRunPayload::of(event) else {
            return false;
        };
        self.committees
            .get(&event.committee)
            .and_then(|s| s.governance.orders().get(&run.order))
            .is_some_and(|order| order.spec.silent_when_green())
    }

    /// `Some` when `event` belongs to a silent run and is handled here: its
    /// root (nothing), or a completion note of a thread never brought to
    /// chat (a new root in the mirror group; one line on a recovery). The
    /// rest of the thread follows the ordinary rule, which posts nothing
    /// under a root that has no copy.
    pub(super) async fn silent_run_plans(
        &self,
        event: &Event,
    ) -> Result<Option<Vec<MirrorPlan>>, Stall> {
        let Some(root_seq) = event.thread else {
            return Ok(self.is_silent_run(event).then(Vec::new));
        };
        let Some(OrderRunPayload::Completed(done)) = OrderRunPayload::of(event) else {
            return Ok(None);
        };
        let Some(root) = self.hub.get(&event.committee, root_seq).await? else {
            return Ok(None);
        };
        if !self.is_silent_run(&root) {
            return Ok(None);
        }
        let Some(group) = self
            .committees
            .get(&event.committee)
            .and_then(|s| s.mirror_group())
            .map(|g| g.group_id.clone())
        else {
            return Ok(Some(Vec::new()));
        };
        if self.has_copy(&event.committee, root_seq, &group).await? {
            // Brought to chat already (an escalation): under its thread.
            return Ok(None);
        }
        let l = self.locale(&event.committee);
        let byline = render::byline(l, self.seat_names(), event);
        let recovered_clear = done.recovered && done.outcome == OrderRunOutcome::Clear;
        Ok(Some(vec![MirrorPlan {
            to: PostTarget::NewRoot {
                group_id: group.clone(),
            },
            text: run_note_text(l, &byline, event, recovered_clear),
            target: group,
            record_as: None,
            card: None,
        }]))
    }

    /// Bring a silent run's thread to chat (it needs a person now): its
    /// root, as any root would have been posted, unless it is there. True
    /// when `root_seq` is a silent run's root.
    pub(super) async fn surface_silent_run(
        &self,
        committee: &CommitteeId,
        root_seq: Seq,
    ) -> Result<bool, Stall> {
        let Some(root) = self.hub.get(committee, root_seq).await? else {
            return Ok(false);
        };
        if !self.is_silent_run(&root) {
            return Ok(false);
        }
        let Some(group) = self
            .committees
            .get(committee)
            .and_then(|s| s.mirror_group())
            .map(|g| g.group_id.clone())
        else {
            return Ok(true);
        };
        if self.has_copy(committee, root_seq, &group).await? {
            return Ok(true);
        }
        let l = self.locale(committee);
        let names = self.seat_names();
        let plan = if self.is_task_root(&root) {
            self.card_plan(names, &root, &group)
        } else {
            None
        }
        .unwrap_or_else(|| MirrorPlan {
            to: PostTarget::NewRoot {
                group_id: group.clone(),
            },
            text: render::root_mirror(l, names, &root),
            target: group.clone(),
            record_as: None,
            card: None,
        });
        self.run_plan(committee, root_seq, plan).await?;
        Ok(true)
    }

    /// The agendas the Brain is told of for `committee`: the Senate's own
    /// on `office` (while it is public), then the committee's, active ones
    /// only, most recently set first.
    pub(super) fn agenda_notes(&self, committee: &CommitteeId) -> Vec<AgendaNote> {
        let mut notes = Vec::new();
        let mut take = |from: &CommitteeId| {
            let Some(state) = self.committees.get(from) else {
                return;
            };
            for agenda in state
                .governance
                .agendas()
                .active()
                .into_iter()
                .take(senate_core::MAX_BRIEF_AGENDAS)
            {
                notes.push(AgendaNote {
                    committee: from.clone(),
                    name: agenda.name.clone(),
                    title: agenda.title.clone(),
                    summary: cut(
                        agenda
                            .body
                            .lines()
                            .map(str::trim)
                            .find(|line| !line.is_empty())
                            .unwrap_or(""),
                        senate_core::brief::AGENDA_SUMMARY_CHARS,
                    )
                    .0,
                });
            }
        };
        if let Some(office) = self.readable_office(committee) {
            take(&office);
        }
        take(committee);
        notes
    }
}

/// A summary's effect kind (`decision`, `agenda`, `standing_order`) as
/// its badge.
fn kind_badge(l: Locale, kind: &str) -> &'static str {
    match (l, kind) {
        (Locale::Zh, "agenda") => "【议程】",
        (Locale::Zh, "standing_order") => "【常设令】",
        (Locale::Zh, _) => "【决策】",
        (Locale::En, "agenda") => "[Agenda]",
        (Locale::En, "standing_order") => "[StandingOrder]",
        (Locale::En, _) => "[Decision]",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn votes_are_read_in_both_languages() {
        assert_eq!(parse_vote("批准"), Some(Vote::Approve));
        assert_eq!(parse_vote("Approve."), Some(Vote::Approve));
        assert_eq!(parse_vote("@speaker approve"), Some(Vote::Approve));
        assert_eq!(
            parse_vote("驳回：先补测试"),
            Some(Vote::Reject(Some("先补测试".into())))
        );
        assert_eq!(
            parse_vote("Reject: Not Now"),
            Some(Vote::Reject(Some("Not Now".into())))
        );
        assert_eq!(parse_vote("reject"), Some(Vote::Reject(None)));
        assert_eq!(parse_vote("rejection is fine"), None);
        assert_eq!(parse_vote("approve it later maybe"), None);
        assert_eq!(parse_vote("对"), None);
    }

    #[test]
    fn revisions_match_by_whole_id_suffix_or_long_prefix() {
        let id = EventId::new();
        let full = id.to_string();
        assert!(revision_matches(&id, &full));
        assert!(revision_matches(&id, &full.to_lowercase()));
        assert!(revision_matches(&id, &full[full.len() - 8..]));
        assert!(revision_matches(&id, &short_revision(&id)));
        assert!(revision_matches(&id, &full[..16]));
        // The time part alone could name an older revision too.
        assert!(!revision_matches(&id, &full[..10]));
        assert!(!revision_matches(&id, &full[full.len() - 4..]));
    }

    #[test]
    fn commands_parse_and_only_mutations_change_state() {
        let l = Locale::En;
        assert_eq!(
            parse_proposal_args("", l),
            Ok(ProposalCmd::List(ProposalStateFilter::Open))
        );
        assert_eq!(
            parse_proposal_args("list all", l),
            Ok(ProposalCmd::List(ProposalStateFilter::All))
        );
        assert_eq!(
            parse_proposal_args("#12", l),
            Ok(ProposalCmd::Show(Seq(12)))
        );
        assert_eq!(
            parse_proposal_args("approve 12 ABCDEF12", l),
            Ok(ProposalCmd::Approve(Seq(12), Some("ABCDEF12".into())))
        );
        assert_eq!(
            parse_proposal_args("驳回 12 先 补 测试", l),
            Ok(ProposalCmd::Reject(Seq(12), Some("先 补 测试".into())))
        );
        assert!(parse_proposal_args("approve x", l).is_err());
        assert!(!proposal_changes_state("list"));
        assert!(proposal_changes_state("approve 3"));
        assert_eq!(
            parse_agenda_args("set q1 Ship Q1 :: scope\nmore", l),
            Ok(AgendaCmd::Set {
                name: Name::new("q1").unwrap(),
                title: "Ship Q1".into(),
                body: "scope\nmore".into(),
            })
        );
        assert_eq!(
            parse_agenda_args("set q1 Ship Q1\nscope", l),
            Ok(AgendaCmd::Set {
                name: Name::new("q1").unwrap(),
                title: "Ship Q1".into(),
                body: "scope".into(),
            })
        );
        assert!(parse_agenda_args("set q1", l).is_err());
        assert!(!agenda_changes_state("list"));
        assert!(agenda_changes_state("close q1"));
        assert_eq!(
            parse_order_args("暂停 site-sync", l),
            Ok(OrderCmd::State(
                Name::new("site-sync").unwrap(),
                OrderStateChange::Pause
            ))
        );
        assert_eq!(
            parse_order_args("dismiss site-sync PR-1", l),
            Ok(OrderCmd::Dismiss(
                Name::new("site-sync").unwrap(),
                "PR-1".into()
            ))
        );
        assert!(!order_changes_state("matters site-sync"));
        assert!(order_changes_state("run site-sync"));
    }
}
