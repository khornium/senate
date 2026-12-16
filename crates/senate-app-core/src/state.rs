//! What the app renders: a full, flat snapshot of the [`Model`], with every
//! sentence already written in the app's language ([`crate::text`]) and every
//! id written as a bracketed mention (`[senator::claude]`), the form
//! [`crate::ffi::split_mentions`] splits for display.
//!
//! Enum-valued fields come twice where the UI needs both: the wire spelling
//! to decide on (`suspended`) and a label to show (`state_label`).

use std::time::SystemTime;

use chrono::{DateTime, Utc};
use senate_core::conference::Stance;
use senate_core::{
    Address, Awaiting, CommissionBucket, ConferenceActionItem, ConferenceReport, ConferenceState,
    ConferenceSummary, DocketItem, Kind, Locale, Mention, SeatStatus, SenatorName, SpeakerSeat,
    ThreadSummary,
};
use senate_machine::approvals::Approval;
use senate_machine::ipc::{SenateDocket, SessionActivity, SessionRow, StatusReply, StreamState};
use senate_machine::session::Runtime;
use serde::Serialize;

use crate::model::{CommissionEntry, Model, Waiting, escalated_to_now, presider_of};
use crate::text;

pub use crate::inbox::*;

/// The app's whole picture of the daemon.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AppState {
    /// A `watch` stream is open.
    pub online: bool,
    /// Why the daemon is unreachable, when it is.
    pub offline_reason: Option<String>,
    /// The person this machine authenticates as: `alice`.
    pub person: Option<String>,
    /// Every Senate the daemon serves, the primary first.
    pub senates: Vec<SenateInfo>,
    /// The person's agents, in every Senate the daemon serves.
    pub agents: Vec<AgentInfo>,
    /// The menu-bar extra's text.
    pub menu: MenuState,
    /// Threads waiting on the person, merged across agents, longest waiting
    /// first.
    pub inbox: Vec<InboxThread>,
    /// Sponsored tasks across committees ("My Commissions" / 「委派追踪」),
    /// sorted by `Blocked → PendingAcceptance → CompletedUnread → InProgress`.
    pub commissions: Vec<CommissionThread>,
    /// Canonical Inbox projection for this platform.
    pub inbox_feed: InboxFeed,
    /// Pending Codex approvals, oldest first.
    pub approvals: Vec<ApprovalRequest>,
    pub codex: Vec<CodexThreadInfo>,
    /// What awaits the Speaker of each Senate one of the person's agents
    /// presides over; empty when none does. Read-only: the presiding agent
    /// routes and covers, not the person.
    pub docket: Vec<DocketSenate>,
    /// This machine's hosted sessions, running first.
    pub sessions: Vec<HostedSession>,
    /// The sidebar's tree: each committee with this machine's sessions on
    /// it (hosted or started by the person), the sessions of no committee
    /// last.
    pub groups: Vec<crate::tree::SessionGroup>,
    pub counts: Counts,
    /// Explicit opt-in receiver bypass for cross-committee execution authorization.
    pub unsafe_ignore_execution_auth: bool,
    /// Cross-committee multi-party conferences visible to the user.
    pub conferences: Vec<ConferenceSummaryView>,
    /// People handles in this Senate (for member pickers).
    #[uniffi(default = [])]
    pub people: Vec<String>,
    /// Private committees accessible to this person (empty when hidden by
    /// `hide_private` is NOT applied here; Swift uses this to render lock
    /// badges, member popovers, and auto-redirect away when `hide_private` turns on).
    #[uniffi(default = [])]
    pub private_committees: Vec<PrivateCommitteeInfo>,
    /// Whether this device currently hides private committees (demo/privacy mode).
    #[uniffi(default = false)]
    pub hide_private: bool,
    /// Open proposals awaiting a person's vote, across the committees the
    /// app watches, longest open first. Each is one Inbox item too.
    #[uniffi(default = [])]
    pub open_proposals: Vec<crate::governance::ProposalSummaryView>,
    /// The last failed action or read.
    pub last_error: Option<String>,
}

/// Visibility metadata for one private committee visible to the signed-in person.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PrivateCommitteeInfo {
    pub committee: String,
    pub private: bool,
    pub owner: Option<String>,
    pub members: Vec<String>,
}

impl From<senate_core::api::CommitteeVisibilityInfo> for PrivateCommitteeInfo {
    fn from(info: senate_core::api::CommitteeVisibilityInfo) -> Self {
        Self {
            committee: info.committee.to_string(),
            private: info.private,
            owner: info.owner.map(|n| n.to_string()),
            members: info.members.into_iter().map(|n| n.to_string()).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ConferenceSeatView {
    pub target: String,
    pub committee: Option<String>,
    pub status: String,
    pub status_label: String,
    pub participant: Option<String>,
    pub delegated_by: Option<String>,
    pub ephemeral: bool,
    /// The latest recorded stance, or "overdue" for a missed sign-off.
    #[uniffi(default = None)]
    pub signoff_status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ConferenceActionItemView {
    pub description: String,
    pub owner: Option<String>,
    pub committee: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ConferenceReportView {
    pub summary: String,
    pub decisions: Vec<String>,
    pub action_items: Vec<ConferenceActionItemView>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ConferenceSummaryView {
    pub id: String,
    pub topic: String,
    pub convener: String,
    pub state: String,
    pub state_label: String,
    pub seats: Vec<ConferenceSeatView>,
    pub linked_threads_count: u32,
    pub round: u64,
    pub agent_hops_remaining: u8,
    pub created_at: SystemTime,
    pub adjourned_at: Option<SystemTime>,
    pub report: Option<ConferenceReportView>,
}

pub(crate) fn conference_summary_view(
    conf: &ConferenceSummary,
    locale: Locale,
) -> ConferenceSummaryView {
    let (state, state_label) = match conf.state {
        ConferenceState::Convening => (
            "convening".to_owned(),
            match locale {
                Locale::Zh => "召集中",
                Locale::En => "Convening",
            }
            .to_owned(),
        ),
        ConferenceState::InSession => (
            "in_session".to_owned(),
            match locale {
                Locale::Zh => "开会中",
                Locale::En => "In Session",
            }
            .to_owned(),
        ),
        ConferenceState::Adjourned => (
            "adjourned".to_owned(),
            match locale {
                Locale::Zh => "已散会",
                Locale::En => "Adjourned",
            }
            .to_owned(),
        ),
    };
    let seats = conf
        .seats
        .iter()
        .map(|s| {
            let (status, label, participant, delegated_by, ephemeral) = match &s.status {
                SeatStatus::Pending => (
                    "pending",
                    locale.pick("待入席", "Pending"),
                    None,
                    None,
                    false,
                ),
                SeatStatus::Absent => ("absent", locale.pick("缺席", "Absent"), None, None, false),
                SeatStatus::Seated {
                    participant,
                    delegated_by,
                    ephemeral,
                } => {
                    let (status, label) = match (delegated_by.is_some(), *ephemeral) {
                        (false, _) => ("seated", locale.pick("已入席", "Seated")),
                        (true, false) => ("delegate", locale.pick("代表", "Delegate")),
                        (true, true) => ("delegate", locale.pick("临时代表", "Ephemeral Delegate")),
                    };
                    (
                        status,
                        label,
                        Some(participant.in_text()),
                        delegated_by.as_ref().map(Address::in_text),
                        *ephemeral,
                    )
                }
            };
            let row = conf.signoffs.iter().find(|row| row.target == s.target);
            let current = row
                .and_then(|row| row.current.as_ref())
                .or_else(|| s.signoffs.last());
            let signoff_status = match current.map(|signoff| signoff.stance) {
                Some(Stance::Approve) => Some("approve"),
                Some(Stance::Concern) => Some("concern"),
                Some(Stance::Abstain) => Some("abstain"),
                None if row.is_some_and(|row| row.overdue) => Some("overdue"),
                None => None,
            }
            .map(str::to_owned);
            ConferenceSeatView {
                target: s.target.to_string(),
                committee: s.committee.as_ref().map(ToString::to_string),
                status: status.to_owned(),
                status_label: label.to_owned(),
                participant,
                delegated_by,
                ephemeral,
                signoff_status,
            }
        })
        .collect();
    let report = conf.report.as_ref().map(conference_report_view);
    ConferenceSummaryView {
        id: conf.id.to_string(),
        topic: conf.topic.clone(),
        convener: conf.convener.in_text(),
        state,
        state_label,
        seats,
        linked_threads_count: count(conf.linked_threads.len()),
        round: conf.floor.round,
        agent_hops_remaining: conf.floor.agent_hops_remaining,
        created_at: conf.created_at.into(),
        adjourned_at: conf.adjourned_at.map(Into::into),
        report,
    }
}

fn conference_report_view(report: &ConferenceReport) -> ConferenceReportView {
    ConferenceReportView {
        summary: report.summary.clone(),
        decisions: report.decisions.clone(),
        action_items: report
            .action_items
            .iter()
            .map(conference_action_item_view)
            .collect(),
    }
}

fn conference_action_item_view(item: &ConferenceActionItem) -> ConferenceActionItemView {
    ConferenceActionItemView {
        description: item.description.clone(),
        owner: item.owner.as_ref().map(Address::in_text),
        committee: item.committee.as_ref().map(ToString::to_string),
    }
}

/// One hosted session: a terminal this machine runs for a senator.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct HostedSession {
    #[uniffi(default = None)]
    pub attention_tier: Option<crate::AttentionTier>,
    #[uniffi(default = None)]
    pub attention_since: Option<i64>,
    pub display_name: String,
    pub active: bool,
    /// What commands take to name it: `committee::alias`, else its id.
    pub label: String,
    pub session_id: String,
    /// The senator it speaks as, as a mention.
    pub mention: String,
    pub committee: Option<String>,
    /// `claude`, `codex`.
    pub runtime: String,
    /// `opus · high`, when not the runtime's default.
    pub model: Option<String>,
    pub dir: String,
    pub running: bool,
    pub started_at: Option<SystemTime>,
    /// Someone is attached to its terminal now.
    pub attached: bool,
    /// Seconds since a person last typed into it.
    pub typed_secs_ago: Option<u64>,
    /// A permission prompt waits in it: what it asks about.
    pub prompt_tool: Option<String>,
    /// Since when a prompt waits.
    pub prompt_since: Option<SystemTime>,
    /// The prompt is one Senate can answer from here (`approve_session`):
    /// a Codex or Claude Code permission prompt, not a choice only seen on
    /// the screen.
    pub prompt_answerable: bool,
    /// Recorded paused (`senate session stop`): resume brings it back
    /// where it was.
    pub paused: bool,
    /// Sleeping on demand (`senate session hibernate`): `resume_session`
    /// or a deliverable message wakes the native conversation.
    #[uniffi(default = false)]
    pub hibernated: bool,
    pub host_warning: Option<String>,
    /// Why the last daemon start did not bring this paused session back
    /// (`resume_on_start`): `dir_missing`, `disabled`, `already_attempted`,
    /// `interrupted` or `failed:<summary>`. `None` when it was resumed, is
    /// not paused, or was not tried.
    #[uniffi(default = None)]
    pub auto_resume_note: Option<String>,
    /// What holds it up, more precisely than its attention tier:
    /// `permission` (a runtime's permission prompt Senate can answer),
    /// `choice` (a choice seen waiting on its screen) or `not_responding`
    /// (messages for it are not getting through).
    #[uniffi(default = None)]
    pub status_detail: Option<String>,
}

impl HostedSession {
    /// The session `r`, with what the daemon's `status` says of it.
    pub(crate) fn of(r: &SessionRow, status: Option<&StatusReply>) -> Self {
        Self {
            auto_resume_note: auto_resume_note(r, status),
            ..Self::from(r)
        }
    }
}

/// Why the last start's auto-resume left `r` paused, when it did.
fn auto_resume_note(r: &SessionRow, status: Option<&StatusReply>) -> Option<String> {
    use senate_machine::ipc::AutoResumeOutcome as O;
    if !r.paused {
        return None;
    }
    status?
        .auto_resume
        .iter()
        .rfind(|a| a.agent == r.primary)
        .filter(|a| !matches!(a.outcome, O::Resumed | O::AlreadyRunning))
        .map(senate_machine::ipc::AutoResume::reason)
}

/// [`HostedSession::status_detail`] from the facts on the row.
fn status_detail(r: &SessionRow) -> Option<String> {
    if let Some(p) = r.hibernation {
        return Some(p.as_str().into());
    }
    let detail = match &r.prompt {
        Some(p) if p.screen => "choice",
        Some(_) => "permission",
        None if r.delivery.stuck || r.delivery.activity == Some(SessionActivity::NotResponding) => {
            "not_responding"
        }
        None => return None,
    };
    Some(detail.to_owned())
}

impl From<&SessionRow> for HostedSession {
    fn from(r: &SessionRow) -> Self {
        Self {
            auto_resume_note: None,
            status_detail: status_detail(r),
            attention_tier: Some(r.attention_tier),
            attention_since: r.attention_since,
            label: r.label(),
            display_name: r.display_name(false),
            active: r.is_active(),
            session_id: r.session_id.clone(),
            mention: Address::senator(&r.primary).in_text(),
            committee: r.committee.as_ref().map(ToString::to_string),
            runtime: r.runtime.as_str().to_string(),
            model: text::model_label(&r.model),
            dir: r.dir.display().to_string(),
            running: r.is_running(),
            started_at: r.started_at.map(Into::into),
            attached: r.attached,
            typed_secs_ago: r.typed_secs_ago,
            prompt_tool: r.prompt.as_ref().and_then(|p| p.tool.clone()),
            prompt_since: r.prompt.as_ref().map(|p| p.since.into()),
            prompt_answerable: r.prompt.as_ref().is_some_and(|p| !p.screen)
                && matches!(r.runtime, Runtime::Claude | Runtime::Codex),
            paused: r.paused,
            hibernated: r.hibernation.is_some(),
            host_warning: r
                .host_health
                .as_deref()
                .map(senate_machine::ipc::HostHealth::notice),
        }
    }
}

/// The menu-bar extra: the lines of its menu and the badge.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MenuState {
    /// `Senate: online as alice` / `Senate: offline`.
    pub title: String,
    /// The longer form, with the offline reason.
    pub tooltip: String,
    /// `2 pending threads, 1 approval`.
    pub pending: String,
    /// One line per stream: `claude · refund-v2 · live · seq 120`.
    pub lines: Vec<String>,
    /// `Docket: 3 awaiting the Speaker`, only while an agent presides.
    pub docket: Option<String>,
    /// `1 terminal waiting for your permission`, only while one waits.
    pub prompts: Option<String>,
    /// Shown next to the icon when something waits on the person.
    pub badge: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct Counts {
    pub threads: u32,
    pub approvals: u32,
    pub codex: u32,
    /// Items awaiting a Speaker the person's agent holds.
    pub docket: u32,
    /// Hosted terminals with a permission prompt waiting for a person.
    pub prompts: u32,
    /// The threads of `threads` that wait on the person rather than on
    /// their agents.
    pub for_person: u32,
    /// What waits on the person: the threads for them, approvals, terminal
    /// prompts, open proposals and what awaits a Speaker their agent
    /// holds. The number beside the menu bar icon.
    pub pending: u32,
    /// Open proposals awaiting a person's vote.
    #[uniffi(default = 0)]
    pub proposals: u32,
}

/// One Senate the daemon serves, and who the person is in it.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SenateInfo {
    /// The Senate's path (`acme/north-desk`), empty until the daemon knows
    /// it. Unique.
    pub key: String,
    /// `Senate` / `Senate acme/north-desk`.
    pub title: String,
    /// The Senate's path, when known.
    pub senate: Option<String>,
    /// The Senate where the person's agents sit directly: the one whose
    /// inboxes the app can read and answer in.
    pub primary: bool,
    pub server_url: String,
    /// The person, as a senior senator there: `[senator::alice]`.
    pub me: String,
    /// Who holds the Speaker's seat: `[speaker]` for the built-in Speaker,
    /// else the senator's mention (a person by their handle, the same in
    /// every Senate of the tree).
    pub speaker: Option<String>,
    /// The Speaker is the signed-in person.
    pub speaker_is_you: bool,
    /// The person's agent holding the seat, when it is one of theirs.
    pub presiding_agent: Option<String>,
    pub committees: Vec<CommitteeLine>,
    /// All committees and their chairs in this Senate.
    pub roster: Vec<RosterCommittee>,
    /// Each committee's chair, as this Senate's roles say.
    pub chairs: Vec<ChairLine>,
    /// The Senates registered below this one.
    pub children: Vec<ChildLine>,
    /// This Senate's registration with the Senate above, when it has one:
    /// `registered as carol-desk with https://…`.
    pub uplink: Option<String>,
}

/// One committee's chair.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RosterCommittee {
    pub committee: String,
    pub chair_id: Option<String>,
    pub chair_display_name: Option<String>,
    pub chair_live: bool,
    pub active_members: u32,
    pub pending: u32,
    /// Every recorded member, with the same active flag as the CLI.
    pub members: Vec<RosterMember>,
    /// Whether this committee is private.
    #[uniffi(default = false)]
    pub is_private: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RosterMember {
    pub senator_id: String,
    pub display_name: String,
    pub active: bool,
    pub runtime: Option<String>,
    pub session_state: Option<String>,
    pub status_title: Option<String>,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ChairLine {
    pub committee: String,
    /// The chair as a mention; `None`: the committee has none.
    pub chair: Option<String>,
}

/// A Senate registered below this one, and the seats it declares.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ChildLine {
    pub name: String,
    /// Its Speaker, as a mention.
    pub speaker: String,
    /// It declared its seats recently.
    pub online: bool,
    pub last_seen: Option<SystemTime>,
    pub seats: Vec<ChildSeatLine>,
}

/// A seat a child Senate declares: who, where, with what duty.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ChildSeatLine {
    pub committee: String,
    /// As people are shown it: `refund-dev（carol-desk）`.
    pub name: String,
    /// Its id in the child.
    pub senator: String,
    pub duty: Option<String>,
    /// `online`, `disconnected`, `absent`, ….
    pub presence: String,
    /// The presence in words, in the app's language.
    pub presence_label: String,
}

/// One agent's stream on one committee.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CommitteeLine {
    /// The agent's path: `claude`.
    pub agent: String,
    pub committee: String,
    /// `live`, `connecting`, `behind, retry in 12s (attempt 3)`, `stopped`.
    pub stream: String,
    pub live: bool,
    /// The agent's duty on the committee, when it has one.
    pub duty: Option<String>,
    /// The seq delivered so far.
    pub delivered: u64,
    pub sessions: u32,
}

/// One of the person's agents in one Senate.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AgentInfo {
    pub display_name: String,
    pub active: bool,
    /// `claude`: what an inbox filter compares.
    pub path: String,
    /// `[senator::claude]`.
    pub mention: String,
    /// The [`SenateInfo::key`] of the Senate it sits in.
    pub senate: String,
    /// `claude` or `codex`, from its sessions, when it has any.
    pub runtime: Option<String>,
    /// Sessions of it that are not ended.
    pub sessions: u32,
    /// Threads waiting on the person that are for this agent or escalated.
    /// Counted only where the app can read the inbox.
    pub pending: u32,
    /// It holds the Speaker's seat of a Senate here.
    pub presiding: bool,
    /// The app can read its inbox (it sits in the primary Senate).
    pub inbox: bool,
}

/// Structured delivery artifact exposed over UniFFI.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ArtifactItem {
    pub label: String,
    pub value: String,
}

/// Read-only downstream status mirror projected from an origin thread.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LinkedDownstreamView {
    pub committee: String,
    pub root: u64,
    pub state: String,
    pub state_label: String,
    pub phase: Option<String>,
    pub steps_done: u32,
    pub steps_total: u32,
    pub escalated_to: Option<String>,
    pub artifacts: Vec<ArtifactItem>,
    pub next_owner: Option<String>,
    pub awaiting_acceptance: bool,
}

/// A task sponsored by the person (`My Commissions` / 「委派追踪」).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CommissionThread {
    pub committee: String,
    pub root: u64,
    pub updated: u64,
    pub title: String,
    /// `"blocked"`, `"pending_acceptance"`, `"completed_unread"`, or `"in_progress"`.
    pub bucket: String,
    pub bucket_label: String,
    pub state: String,
    pub state_label: String,
    pub owner: Option<String>,
    pub summary_line: Option<String>,
    pub unread: bool,
    pub since: SystemTime,
    pub origin_label: Option<String>,
    pub phase: Option<String>,
    pub artifacts: Vec<ArtifactItem>,
    pub next_owner: Option<String>,
    pub awaiting_acceptance: bool,
    pub linked_downstream: Option<LinkedDownstreamView>,
    /// The task card's checklist: steps done of all, `0` of `0` without one.
    #[uniffi(default = 0)]
    pub steps_done: u32,
    #[uniffi(default = 0)]
    pub steps_total: u32,
}

/// An open thread waiting on the person. Addresses are bracketed mentions;
/// enum-valued fields carry the wire spelling and a label.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct InboxThread {
    pub committee: String,
    /// The thread's root seq: what reply, take and close name.
    pub root: u64,
    /// The thread's last seq: what `mark_read` takes to clear its news.
    pub updated: u64,
    pub title: String,
    pub kind: String,
    pub kind_label: String,
    /// `suspended` or `processing`: an answered (`active`) thread is not
    /// listed.
    pub state: String,
    pub state_label: String,
    /// Who wrote it: `[senator::copilot]`, or `[speaker::claude]`
    /// for the Speaker speaking for a senator.
    pub from: String,
    /// Whom a sender other than the Speaker spoke for.
    pub on_behalf_of: Option<String>,
    pub to: Vec<String>,
    /// When it entered its state.
    pub since: SystemTime,
    /// The agent session in charge: `[senator::claude]`.
    pub owner: Option<String>,
    pub triage: Option<String>,
    pub triage_label: Option<String>,
    pub reason: Option<String>,
    pub escalated_to: Option<String>,
    pub takeover: Option<String>,
    pub answered: bool,
    /// It waits on the person, not on their agents: escalated or addressed
    /// to them, something said to them they have not read, or parked on
    /// them. Threads without it are their agents' work in progress.
    pub for_person: bool,
    /// Who asks the person, as a mention: who escalated it to them, else
    /// who said what they have not read, else who opened the thread.
    pub asker: String,
    /// The person's agents (paths) it was addressed to.
    pub for_agents: Vec<String>,
    /// It was put to the person: it waits on them whichever agent it was for.
    pub escalated: bool,
    /// It asks the person for a yes or a no rather than a reply: escalated
    /// to them, or a request or a decision waiting on them. Listed on the
    /// Speaker's desk, among the approvals, not in the inbox.
    pub to_decide: bool,
    /// Something was said to the person in it that they have not seen:
    /// `news_*` describe the latest such event. It may be listed for this
    /// alone, with `state` `active` (answered).
    pub unread: bool,
    /// Who wrote it: `[senator::claude]`.
    pub news_from: Option<String>,
    /// Its kind (`answer`, `note`, `status` for an escalation) and a label.
    pub news_kind: Option<String>,
    pub news_kind_label: Option<String>,
    /// Its first line (an escalation's reason).
    pub news_line: Option<String>,
    pub phase: Option<String>,
    pub artifacts: Vec<ArtifactItem>,
    pub next_owner: Option<String>,
    pub awaiting_acceptance: bool,
    pub linked_downstream: Option<LinkedDownstreamView>,
    /// The task card's checklist: steps done of all, `0` of `0` without one.
    #[uniffi(default = 0)]
    pub steps_done: u32,
    #[uniffi(default = 0)]
    pub steps_total: u32,
}

/// A Codex app-server approval request the daemon relays.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ApprovalRequest {
    pub id: String,
    /// The Codex thread asking.
    pub thread: String,
    /// `command`, `file_change`, …
    pub kind: String,
    pub summary: String,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub reason: Option<String>,
    pub files: Vec<String>,
    pub received_at: SystemTime,
}

/// A Codex thread registered with the daemon.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CodexThreadInfo {
    pub thread: String,
    /// The agent it speaks as: `codex`.
    pub agent: String,
    pub committee: Option<String>,
    /// `live`, `stale`.
    pub state: String,
    pub state_label: String,
    pub cwd: String,
    pub branch: Option<String>,
    pub last_seen: SystemTime,
    /// Its pending approvals.
    pub approvals: u32,
}

/// What awaits the Speaker of one Senate.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DocketSenate {
    /// The [`SenateInfo::key`] of the Senate.
    pub senate: String,
    pub title: String,
    /// Who holds the seat, as a mention.
    pub speaker: Option<String>,
    /// Committees with something awaiting, each with the agents seated.
    pub committees: Vec<DocketCommittee>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DocketCommittee {
    pub committee: String,
    pub items: Vec<DocketEntry>,
    pub seats: Vec<SeatLine>,
}

/// One item awaiting the Speaker.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DocketEntry {
    pub committee: String,
    pub seq: u64,
    /// Canonical root, when known. `seq` still identifies the desk action.
    #[uniffi(default = None)]
    pub root_seq: Option<u64>,
    #[uniffi(default = false)]
    pub can_decide: bool,
    #[uniffi(default = false)]
    pub can_forward: bool,
    pub kind_label: String,
    /// The author as shown to people, with the takeover or companion word.
    pub by: String,
    /// The event's text; may hold bracketed mentions.
    pub body: String,
    /// `pick`, `addressed` or `away`.
    pub awaiting: String,
    /// Why it waits, in words; holds bracketed mentions.
    pub why: String,
    /// The agents to choose from or that are away, as mentions.
    pub agents: Vec<String>,
    /// Destination committee when this is a cross-committee crossing (`meta::INTENDED`).
    #[uniffi(default = None)]
    pub target_committee: Option<String>,
    /// Destination seat (as a mention) when this is a cross-committee crossing.
    #[uniffi(default = None)]
    pub target_senator: Option<String>,
    pub since: SystemTime,
}

/// One agent seated in a Senate, as the Speaker sees it.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SeatLine {
    pub agent: String,
    pub connected: bool,
    /// The summary line of its latest checkpoint.
    pub checkpoint: Option<String>,
    pub open_threads: u32,
}

impl AppState {
    pub fn from_model(model: &Model, now: DateTime<Utc>) -> Self {
        Self::from_model_with_privacy(model, now, false)
    }

    /// Build the app snapshot, centrally stripping every trace of private
    /// committees (sidebar, inbox, gates, approvals, docket, sessions, roster,
    /// conferences, counts, and menu) when `hide_private` is enabled.
    pub fn from_model_with_privacy(model: &Model, now: DateTime<Utc>, hide_private: bool) -> Self {
        let locale = model.locale;
        let status = model.status.as_ref().filter(|_| model.online);

        let private_committees: Vec<PrivateCommitteeInfo> = if model.online {
            status
                .map(|s| {
                    s.private_committees
                        .iter()
                        .cloned()
                        .map(PrivateCommitteeInfo::from)
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let private_set: std::collections::BTreeSet<String> = private_committees
            .iter()
            .filter(|p| p.private)
            .map(|p| p.committee.clone())
            .chain(
                model
                    .roster
                    .iter()
                    .filter(|r| r.private)
                    .map(|r| r.committee.to_string()),
            )
            .collect();
        let is_hidden = |committee: &str| hide_private && private_set.contains(committee);

        // Track session ids & codex thread ids belonging to private committees
        // so tool approvals and hosted prompts from private committees vanish too.
        let hidden_sessions: std::collections::BTreeSet<String> =
            if hide_private && !private_set.is_empty() {
                let mut ids = std::collections::BTreeSet::new();
                for row in model.sessions.iter().flat_map(|s| &s.rows) {
                    if row
                        .committee
                        .as_ref()
                        .is_some_and(|c| private_set.contains(c.as_str()))
                    {
                        ids.insert(row.session_id.clone());
                    }
                }
                if let Some(st) = status {
                    for s in &st.sessions {
                        if s.committee()
                            .is_some_and(|c| private_set.contains(c.as_str()))
                        {
                            ids.insert(s.session_id.clone());
                        }
                    }
                }
                ids
            } else {
                std::collections::BTreeSet::new()
            };

        // Offline, nothing is claimed to wait: what the model still holds
        // is the last picture, not the present.
        let waiting: Vec<Waiting> = if model.online {
            model
                .waiting()
                .into_iter()
                .filter(|w| !is_hidden(w.committee.as_str()))
                .collect()
        } else {
            Vec::new()
        };
        let approvals: Vec<&Approval> = {
            let mut a: Vec<&Approval> = model
                .approvals
                .values()
                .filter(|a| !hidden_sessions.contains(&a.session_id))
                .collect();
            a.sort_by_key(|a| a.received_at);
            a
        };
        let codex: Vec<CodexThreadInfo> = if model.online {
            codex_threads(model, &approvals)
                .into_iter()
                .filter(|c| {
                    !hidden_sessions.contains(&c.thread)
                        && !c.committee.as_deref().is_some_and(&is_hidden)
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut docket = docket(model);
        if hide_private && !private_set.is_empty() {
            for senate in &mut docket {
                senate
                    .committees
                    .retain(|c| !private_set.contains(&c.committee));
            }
            docket.retain(|s| !s.committees.is_empty());
        }
        let docket_items: usize = if model.online {
            docket
                .iter()
                .flat_map(|s| &s.committees)
                .map(|c| c.items.len())
                .sum()
        } else {
            0
        };
        let mut senates: Vec<SenateInfo> = if model.online {
            model
                .senates()
                .enumerate()
                .map(|(i, s)| {
                    let mut info = senate_info(s, i == 0, locale, now);
                    if i == 0 {
                        info.roster = model.roster.iter().map(roster_committee).collect();
                    }
                    info
                })
                .collect()
        } else {
            Vec::new()
        };
        if hide_private && !private_set.is_empty() {
            for senate in &mut senates {
                senate
                    .roster
                    .retain(|r| !private_set.contains(&r.committee));
                senate
                    .committees
                    .retain(|c| !private_set.contains(&c.committee));
                senate
                    .chairs
                    .retain(|c| !private_set.contains(&c.committee));
            }
        }
        let mut agents = if model.online {
            agents(model, &waiting)
        } else {
            Vec::new()
        };
        if hide_private && !private_set.is_empty() {
            let visible_agents: std::collections::BTreeSet<&str> = senates
                .iter()
                .flat_map(|s| s.committees.iter().map(|c| c.agent.as_str()))
                .collect();
            agents.retain(|a| {
                a.presiding || visible_agents.is_empty() || visible_agents.contains(a.path.as_str())
            });
        }
        let sessions: Vec<HostedSession> = if model.online {
            model
                .sessions
                .iter()
                .flat_map(|s| &s.rows)
                .filter(|r| !r.committee.as_ref().is_some_and(|c| is_hidden(c.as_str())))
                .map(|r| HostedSession::of(r, model.status.as_ref()))
                .collect()
        } else {
            Vec::new()
        };
        let prompts = if model.online {
            sessions
                .iter()
                .filter(|s| s.running && s.prompt_since.is_some())
                .count()
        } else {
            0
        };
        let mut open_proposals: Vec<crate::governance::ProposalSummaryView> = if model.online {
            model
                .proposals
                .iter()
                .filter(|(c, _)| !is_hidden(c.as_str()))
                .flat_map(|(c, open)| {
                    open.iter()
                        .filter(|p| p.state == senate_core::ProposalState::Open)
                        .map(|p| crate::governance::summary_view(c, p))
                })
                .collect()
        } else {
            Vec::new()
        };
        open_proposals.sort_by(|a, b| {
            (a.opened_at, &a.committee, a.root_seq).cmp(&(b.opened_at, &b.committee, b.root_seq))
        });
        let for_person = waiting.iter().filter(|w| w.for_person).count();
        let counts = Counts {
            proposals: count(open_proposals.len()),
            threads: count(waiting.len()),
            for_person: count(for_person),
            approvals: count(approvals.len()),
            codex: count(codex.len()),
            docket: count(docket_items),
            prompts: count(prompts),
            pending: count(
                for_person + approvals.len() + prompts + docket_items + open_proposals.len(),
            ),
        };
        let offline_reason = model.offline.as_ref().map(|o| o.text(locale));
        let menu = menu(
            model,
            &senates,
            for_person,
            approvals.len(),
            docket_items,
            prompts,
            offline_reason.as_deref(),
        );
        let inbox: Vec<InboxThread> = waiting.iter().map(|w| inbox_thread(w, locale)).collect();
        let commissions: Vec<CommissionThread> = if model.online {
            model
                .commissions()
                .into_iter()
                .filter(|c| !is_hidden(c.committee.as_str()))
                .map(|c| commission_thread(&c, locale))
                .collect()
        } else {
            Vec::new()
        };
        let approval_requests: Vec<ApprovalRequest> =
            approvals.into_iter().map(Into::into).collect();
        let mut groups = if model.online {
            crate::tree::groups(model, &waiting)
        } else {
            Vec::new()
        };
        if hide_private && !private_set.is_empty() {
            groups.retain(|g| {
                !g.committee
                    .as_deref()
                    .is_some_and(|c| private_set.contains(c))
            });
        }
        let mut conferences: Vec<ConferenceSummaryView> = if model.online {
            model
                .conferences
                .iter()
                .map(|c| conference_summary_view(c, locale))
                .collect()
        } else {
            Vec::new()
        };
        if hide_private && !private_set.is_empty() {
            conferences.retain(|conf| {
                !conf.seats.iter().any(|seat| {
                    seat.committee
                        .as_deref()
                        .is_some_and(|c| private_set.contains(c))
                })
            });
        }
        let people: Vec<String> = status
            .map(|s| s.people.handles().map(|n| n.to_string()).collect())
            .unwrap_or_default();
        let mut state = Self {
            online: model.online,
            offline_reason,
            person: status.map(|s| s.person.to_string()),
            senates,
            agents,
            menu,
            inbox,
            commissions,
            inbox_feed: InboxFeed::default(),
            approvals: approval_requests,
            codex,
            docket,
            sessions,
            groups,
            counts,
            unsafe_ignore_execution_auth: status.is_some_and(|s| s.unsafe_ignore_execution_auth),
            conferences,
            people,
            private_committees,
            hide_private,
            open_proposals,
            last_error: model.last_error.as_ref().map(|f| f.text(locale)),
        };
        state.inbox_feed = state.project_inbox(None, None);
        state
    }
}

fn menu(
    model: &Model,
    senates: &[SenateInfo],
    threads: usize,
    approvals: usize,
    docket_items: usize,
    prompts: usize,
    offline: Option<&str>,
) -> MenuState {
    let locale = model.locale;
    if !model.online {
        return MenuState {
            title: text::offline_title(locale),
            tooltip: text::offline_tooltip(locale, offline),
            pending: text::offline_pending(locale),
            lines: Vec::new(),
            docket: None,
            prompts: None,
            badge: None,
        };
    }
    let person = model
        .status
        .as_ref()
        .map(|s| s.person.to_string())
        .unwrap_or_default();
    let pending = text::pending(locale, threads, approvals);
    let lines = senates
        .iter()
        .flat_map(|s| &s.committees)
        .map(|c| {
            format!(
                "{} · {} · {} · seq {}",
                c.agent, c.committee, c.stream, c.delivered
            )
        })
        .collect();
    let total = threads + approvals + prompts + docket_items;
    MenuState {
        title: text::online_title(locale, &person),
        tooltip: format!("Senate · {pending}"),
        pending,
        lines,
        docket: model
            .presiding()
            .then(|| text::docket_line(locale, docket_items)),
        prompts: (prompts > 0).then(|| text::prompts_line(locale, prompts)),
        badge: (total > 0).then(|| total.to_string()),
    }
}

fn senate_info(s: &StatusReply, primary: bool, locale: Locale, now: DateTime<Utc>) -> SenateInfo {
    let senate = s.senate.as_ref().map(ToString::to_string);
    SenateInfo {
        key: senate.clone().unwrap_or_default(),
        title: text::senate_title(locale, senate.as_deref()),
        senate,
        primary,
        server_url: s.server_url.clone(),
        me: Address::senior(&s.person).in_text(),
        speaker: speaker_mention(s),
        speaker_is_you: speaker_is_person(s),
        presiding_agent: presider_of(s).map(ToString::to_string),
        roster: Vec::new(),
        committees: s
            .committees
            .iter()
            .filter(|c| !senate_core::is_conference_stream(&c.committee))
            .map(|c| CommitteeLine {
                agent: c.agent.to_string(),
                committee: c.committee.to_string(),
                stream: text::stream(locale, c.stream.as_ref(), now),
                live: matches!(c.stream, Some(StreamState::Connected { .. })),
                duty: c.duty.clone(),
                delivered: c.delivered.0,
                sessions: count(c.sessions),
            })
            .collect(),
        chairs: s
            .roles
            .iter()
            .flat_map(|r| &r.chairs)
            .map(|c| ChairLine {
                committee: c.committee.to_string(),
                chair: c.chair.as_ref().map(|p| Address::senator(p).in_text()),
            })
            .collect(),
        children: s
            .roles
            .iter()
            .flat_map(|r| &r.children)
            .map(|c| child_line(c, locale, now))
            .collect(),
        uplink: s
            .roles
            .as_ref()
            .and_then(|r| r.uplink.as_ref())
            .map(|u| text::uplink(locale, u)),
    }
}

fn roster_committee(c: &senate_machine::ipc::RosterCommittee) -> RosterCommittee {
    RosterCommittee {
        committee: c.committee.to_string(),
        chair_id: c.chair.as_ref().map(ToString::to_string),
        chair_display_name: c.chair_display_name.clone(),
        chair_live: c.chair_live,
        active_members: count(c.active_members()),
        pending: count(c.pending),
        members: c
            .members
            .iter()
            .map(|member| RosterMember {
                senator_id: member.senator.to_string(),
                display_name: member.display_name.clone(),
                active: member.active,
                runtime: member.runtime.map(|r| r.as_str().to_owned()),
                session_state: member.session_state.clone(),
                status_title: member.status_title.clone(),
                session_id: member.session_id.clone(),
            })
            .collect(),
        is_private: c.private,
    }
}

fn child_line(c: &senate_core::ChildSenate, locale: Locale, now: DateTime<Utc>) -> ChildLine {
    ChildLine {
        name: c.name.to_string(),
        speaker: Address::senator(&c.speaker).in_text(),
        online: c.is_online(now),
        last_seen: c.last_seen.map(Into::into),
        seats: c
            .seats
            .iter()
            .map(|seat| ChildSeatLine {
                committee: seat.committee.to_string(),
                name: crate::names::seat_name(
                    locale,
                    &seat.alias.as_ref().map_or_else(
                        || senate_core::alias::short_name(&seat.senator),
                        ToString::to_string,
                    ),
                    c.name.as_str(),
                ),
                senator: seat.senator.to_string(),
                duty: seat.duty.clone(),
                presence: seat.presence.as_str().to_string(),
                presence_label: text::presence(locale, seat.presence).to_string(),
            })
            .collect(),
    }
}

/// The Speaker as the Senate's office says: it names a Speaker who sits in
/// the Senate above (a child Senate's person Speaker), where `/v1/me`'s
/// seat names whoever works this Senate's desk. The seat only for an
/// older daemon, which gives no office.
pub(crate) fn speaker_mention(s: &StatusReply) -> Option<String> {
    match s.roles.as_ref().and_then(|r| r.office.as_ref()) {
        Some(office) if office.kind == senate_core::SenatorKind::Person => {
            Some(Address::senator(office.speaker.name()).in_text())
        }
        Some(office) => Some(office.speaker.in_text()),
        None => s.speaker.as_ref().map(seat_mention),
    }
}

/// Whether the Speaker is the person this daemon serves.
pub(crate) fn speaker_is_person(s: &StatusReply) -> bool {
    match s.roles.as_ref().and_then(|r| r.office.as_ref()) {
        Some(office) => {
            office.kind == senate_core::SenatorKind::Person
                && office.speaker.name().as_str() == s.person.as_str()
        }
        None => {
            matches!(&s.speaker, Some(SpeakerSeat::Senator(p)) if p.as_str() == s.person.as_str())
        }
    }
}

fn seat_mention(seat: &SpeakerSeat) -> String {
    match seat {
        SpeakerSeat::BuiltIn => Mention::Speaker.to_string(),
        SpeakerSeat::Senator(p) => Address::senator(p).in_text(),
    }
}

/// The person's agents: every agent a stream or a live session names, in
/// each Senate, the primary Senate's first.
fn agents(model: &Model, waiting: &[Waiting]) -> Vec<AgentInfo> {
    let presiding: Vec<&SenatorName> = model.senates().filter_map(presider_of).collect();
    let mut out = Vec::new();
    for (i, s) in model.senates().enumerate() {
        let senate = s
            .senate
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        let names = crate::names::current();
        let mut paths: Vec<&SenatorName> = s.committees.iter().map(|c| &c.agent).collect();
        for x in s.sessions.iter() {
            paths.push(&x.agent);
        }
        paths.sort();
        paths.dedup();
        for path in paths {
            let sessions: Vec<_> = s
                .sessions
                .iter()
                .filter(|x| {
                    &x.agent == path && x.state != senate_machine::session::SessionState::Ended
                })
                .collect();
            let active = i == 0
                && model
                    .roster
                    .iter()
                    .flat_map(|c| &c.members)
                    .any(|m| &m.senator == path && m.active)
                || s.committees
                    .iter()
                    .any(|c| &c.agent == path && c.is_active())
                || sessions
                    .iter()
                    .any(|x| s.hosted.contains_key(&x.session_id));
            out.push(AgentInfo {
                display_name: names.display(
                    &Mention::Senator(path.clone()),
                    sessions
                        .iter()
                        .max_by_key(|s| s.last_seen)
                        .and_then(|s| s.committee()),
                ),
                active,
                path: path.to_string(),
                mention: Address::senator(path).in_text(),
                senate: senate.clone(),
                runtime: sessions.first().map(|x| x.runtime.as_str().to_string()),
                sessions: count(sessions.len()),
                pending: if i == 0 {
                    count(
                        waiting
                            .iter()
                            .filter(|w| w.escalated || w.for_agents.contains(path))
                            .count(),
                    )
                } else {
                    0
                },
                presiding: presiding.contains(&path),
                inbox: i == 0,
            });
        }
    }
    out
}

/// Who asks the person about the thread ([`InboxThread::asker`]).
fn asker(w: &Waiting) -> String {
    let t = &w.thread;
    let author = |from: &Address, on_behalf_of: Option<&Address>| {
        Mention::author(from, on_behalf_of).map_or_else(|| from.in_text(), |m| m.to_string())
    };
    if w.escalated
        && let Some(e) = &t.escalation
    {
        return author(&e.by, None);
    }
    if let Some(d) = &w.unread {
        return author(&d.from, d.on_behalf_of.as_ref());
    }
    author(&t.from, t.on_behalf_of.as_ref())
}

pub(crate) fn artifact_items(items: &[senate_core::ArtifactRef]) -> Vec<ArtifactItem> {
    items
        .iter()
        .map(|a| ArtifactItem {
            label: a.label.clone(),
            value: a.value.clone(),
        })
        .collect()
}

fn linked_downstream_view(
    linked: Option<&senate_core::LinkedTaskSummary>,
    locale: Locale,
) -> Option<LinkedDownstreamView> {
    linked.map(|d| LinkedDownstreamView {
        committee: d.committee.to_string(),
        root: d.root.0,
        state: wire(&d.state),
        state_label: match d.forwarded_request_state {
            Some(state) => format!("{} · {}", text::state(locale, d.state), state.label(locale)),
            None => text::state(locale, d.state).to_string(),
        },
        phase: d.phase.clone(),
        steps_done: d.steps_done,
        steps_total: d.steps_total,
        escalated_to: d
            .escalation
            .as_ref()
            .map(|e| Address::senior(&e.to).in_text()),
        artifacts: artifact_items(&d.artifacts),
        next_owner: d.next_owner.as_ref().map(Address::in_text),
        awaiting_acceptance: d.awaiting_acceptance,
    })
}

pub(crate) fn commission_thread(c: &CommissionEntry, locale: Locale) -> CommissionThread {
    let t = &c.thread;
    let bucket = match c.bucket {
        CommissionBucket::Blocked => "blocked",
        CommissionBucket::PendingAcceptance => "pending_acceptance",
        CommissionBucket::CompletedUnread => "completed_unread",
        CommissionBucket::InProgress => "in_progress",
        CommissionBucket::CompletedRead => "completed_read",
    };
    let bucket_label = match (c.bucket, locale) {
        (CommissionBucket::Blocked, Locale::Zh) => "阻塞中",
        (CommissionBucket::Blocked, Locale::En) => "Blocked",
        (CommissionBucket::PendingAcceptance, Locale::Zh) => "待验收",
        (CommissionBucket::PendingAcceptance, Locale::En) => "Pending acceptance",
        (CommissionBucket::CompletedUnread, Locale::Zh) => "已完成",
        (CommissionBucket::CompletedUnread, Locale::En) => "Completed",
        (CommissionBucket::InProgress, Locale::Zh) => "推进中",
        (CommissionBucket::InProgress, Locale::En) => "In progress",
        (CommissionBucket::CompletedRead, Locale::Zh) => "已完成",
        (CommissionBucket::CompletedRead, Locale::En) => "Completed",
    }
    .to_string();
    let origin_label = t.origin.as_ref().and_then(|o| {
        o.locator.committee().map(|oc| match locale {
            Locale::Zh => format!("来自 {oc} #{}", o.thread.0),
            Locale::En => format!("from {oc} #{}", o.thread.0),
        })
    });
    let summary_line = match c.bucket {
        CommissionBucket::Blocked => t
            .escalation
            .as_ref()
            .and_then(|e| e.reason.clone())
            .or_else(|| t.reason.clone()),
        CommissionBucket::CompletedUnread | CommissionBucket::CompletedRead => {
            t.answer_line.clone()
        }
        CommissionBucket::PendingAcceptance => t
            .answer_line
            .clone()
            .or_else(|| t.steps.last().map(|s| s.label.clone())),
        CommissionBucket::InProgress => t.steps.last().map(|s| s.label.clone()),
    };
    CommissionThread {
        committee: c.committee.to_string(),
        root: t.root.0,
        updated: t.updated.0,
        title: t.title.clone(),
        bucket: bucket.to_string(),
        bucket_label,
        state: wire(&t.state),
        state_label: text::state(locale, t.state).to_string(),
        owner: t
            .owner
            .as_ref()
            .map(|o| Address::senator(&o.agent).in_text()),
        summary_line,
        unread: c.bucket == CommissionBucket::CompletedUnread,
        since: t.since_ts.into(),
        origin_label,
        phase: t.phase.clone(),
        artifacts: artifact_items(&t.artifacts),
        next_owner: t.next_owner.as_ref().map(Address::in_text),
        awaiting_acceptance: t.awaiting_acceptance,
        linked_downstream: linked_downstream_view(t.linked_downstream.as_ref(), locale),
        steps_done: step_counts(t).0,
        steps_total: step_counts(t).1,
    }
}

/// A thread's checklist as steps done and steps in all.
pub(crate) fn step_counts(t: &ThreadSummary) -> (u32, u32) {
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    (
        count(t.steps.iter().filter(|s| s.done).count()),
        count(t.steps.len()),
    )
}

pub(crate) fn inbox_thread(w: &Waiting, locale: Locale) -> InboxThread {
    let t: &ThreadSummary = &w.thread;
    let author = Mention::author(&t.from, t.on_behalf_of.as_ref());
    InboxThread {
        committee: w.committee.to_string(),
        root: t.root.0,
        updated: t.updated.0,
        title: t.title.clone(),
        kind: t.kind.as_str().to_string(),
        kind_label: text::kind(locale, &t.kind),
        state: wire(&t.state),
        state_label: text::state(locale, t.state).to_string(),
        from: author
            .as_ref()
            .map_or_else(|| t.from.in_text(), ToString::to_string),
        on_behalf_of: match author {
            Some(_) => None,
            None => t.on_behalf_of.as_ref().map(Address::in_text),
        },
        to: t.to.iter().map(Address::in_text).collect(),
        since: t.since_ts.into(),
        owner: t
            .owner
            .as_ref()
            .map(|o| Address::senator(&o.agent).in_text()),
        triage: t.triage.as_ref().map(wire),
        triage_label: t.triage.map(|v| text::triage(locale, v).to_string()),
        reason: t.reason.clone(),
        escalated_to: escalated_to_now(t).map(|n| Address::senior(n).in_text()),
        takeover: t.takeover.as_ref().map(|n| Address::senior(n).in_text()),
        answered: t.answered,
        for_person: w.for_person,
        asker: asker(w),
        for_agents: w.for_agents.iter().map(ToString::to_string).collect(),
        escalated: w.escalated,
        to_decide: w.for_person
            && (w.escalated || matches!(t.kind, Kind::Request | Kind::Decision)),
        unread: w.unread.is_some(),
        news_from: w.unread.as_ref().map(|d| {
            Mention::author(&d.from, d.on_behalf_of.as_ref())
                .map_or_else(|| d.from.in_text(), |m| m.to_string())
        }),
        news_kind: w.unread.as_ref().map(|d| {
            if d.escalated {
                "escalated".to_string()
            } else {
                d.kind.as_str().to_string()
            }
        }),
        news_kind_label: w.unread.as_ref().map(|d| {
            if d.escalated {
                text::escalated_word(locale).to_string()
            } else {
                text::kind(locale, &d.kind)
            }
        }),
        news_line: w.unread.as_ref().map(|d| d.line.clone()),
        phase: t.phase.clone(),
        artifacts: artifact_items(&t.artifacts),
        next_owner: t.next_owner.as_ref().map(Address::in_text),
        awaiting_acceptance: t.awaiting_acceptance,
        linked_downstream: linked_downstream_view(t.linked_downstream.as_ref(), locale),
        steps_done: step_counts(t).0,
        steps_total: step_counts(t).1,
    }
}

fn codex_threads(model: &Model, approvals: &[&Approval]) -> Vec<CodexThreadInfo> {
    model
        .codex_sessions()
        .into_iter()
        .map(|x| CodexThreadInfo {
            thread: x.session_id.clone(),
            agent: x.agent.to_string(),
            committee: x.committee().map(ToString::to_string),
            state: wire(&x.state),
            state_label: text::session_state(model.locale, x.is_live()).to_string(),
            cwd: x.cwd.display().to_string(),
            branch: x.branch.clone(),
            last_seen: x.last_seen.into(),
            approvals: count(
                approvals
                    .iter()
                    .filter(|a| a.session_id == x.session_id)
                    .count(),
            ),
        })
        .collect()
}

fn docket(model: &Model) -> Vec<DocketSenate> {
    let Some(reply) = model.docket.as_ref().filter(|_| model.online) else {
        return Vec::new();
    };
    reply
        .senates
        .iter()
        .map(|s| docket_senate(s, model))
        .collect()
}

fn docket_senate(s: &SenateDocket, model: &Model) -> DocketSenate {
    let locale = model.locale;
    // The app's desk mutations address the primary Senate.
    let status = model
        .status
        .as_ref()
        .filter(|status| status.senate.as_ref().map(|path| path.name()) == s.senate.as_ref());
    let can_decide = status.is_some_and(|status| {
        let presiding_agent = match status.roles.as_ref().and_then(|r| r.office.as_ref()) {
            Some(office) if office.kind == senate_core::SenatorKind::Agent => office.speaker_here(),
            Some(_) => None,
            None => presider_of(status),
        };
        speaker_is_person(status)
            || presiding_agent.is_some_and(|agent| {
                status.committees.iter().any(|c| &c.agent == agent)
                    || status.sessions.iter().any(|s| &s.agent == agent)
            })
    });
    let senate = s.senate.as_ref().map(ToString::to_string);
    DocketSenate {
        senate: senate.clone().unwrap_or_default(),
        title: text::senate_title(locale, senate.as_deref()),
        speaker: s
            .pages
            .iter()
            .find_map(|p| p.speaker.as_ref())
            .map(seat_mention),
        committees: s
            .pages
            .iter()
            .filter(|p| !p.items.is_empty())
            .map(|p| DocketCommittee {
                committee: p.committee.to_string(),
                items: p
                    .items
                    .iter()
                    .map(|item| docket_entry(item, locale, can_decide, status))
                    .collect(),
                seats: p
                    .seats
                    .iter()
                    .map(|seat| SeatLine {
                        agent: Address::senator(&seat.agent).in_text(),
                        connected: seat.connected,
                        checkpoint: seat.checkpoint.as_ref().map(|c| c.summary.clone()),
                        open_threads: count(seat.open_threads),
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn docket_entry(
    item: &DocketItem,
    locale: Locale,
    can_decide: bool,
    primary: Option<&StatusReply>,
) -> DocketEntry {
    let e = &item.event;
    let mentions = |paths: &[SenatorName]| -> Vec<String> {
        paths
            .iter()
            .map(|p| Address::senator(p).in_text())
            .collect()
    };
    let (awaiting, agents, why) = match &item.awaiting {
        Awaiting::Pick { candidates, .. } => {
            let agents = mentions(candidates);
            let why = text::awaiting_pick(locale, &agents);
            ("pick", agents, why)
        }
        Awaiting::Addressed => ("addressed", Vec::new(), text::awaiting_addressed(locale)),
        Awaiting::Away { agents } => {
            let agents = mentions(agents);
            let why = text::awaiting_away(locale, &agents);
            ("away", agents, why)
        }
        Awaiting::ChildOffline { child } => (
            "child_offline",
            Vec::new(),
            text::awaiting_child_offline(locale, child.as_str()),
        ),
    };
    let can_decide = can_decide
        && !matches!(item.awaiting, Awaiting::ChildOffline { .. })
        && !primary.is_some_and(|status| e.is_hosted_approval(&status.people));
    DocketEntry {
        committee: e.committee.to_string(),
        seq: e.seq.0,
        root_seq: primary.map(|_| e.thread.unwrap_or(e.seq).0),
        can_decide,
        // Forwardable as the daemon's desk decides it (`desk_destination`):
        // a cross-committee request or question. Only a request can also
        // be authorized; the desk item's actions say which.
        can_forward: can_decide
            && matches!(e.kind, Kind::Request | Kind::Question)
            && e.thread.is_none()
            && e.to.contains(&Address::Speaker)
            && item.intended.is_some(),
        kind_label: text::kind(locale, &e.kind),
        by: e.byline(locale).unwrap_or_else(|| e.from.in_text()),
        body: e.body.clone(),
        awaiting: awaiting.to_string(),
        why,
        agents,
        target_committee: item
            .intended
            .as_ref()
            .and_then(|i| i.committee())
            .map(ToString::to_string),
        target_senator: item.intended.as_ref().map(|i| i.address().in_text()),
        since: e.ts.into(),
    }
}

impl From<&Approval> for ApprovalRequest {
    fn from(a: &Approval) -> Self {
        Self {
            id: a.id.clone(),
            thread: a.session_id.clone(),
            kind: wire(&a.kind),
            summary: a.summary.clone(),
            command: a.command.clone(),
            cwd: a.cwd.clone(),
            reason: a.reason.clone(),
            files: a.files.clone(),
            received_at: a.received_at.into(),
        }
    }
}

/// An enum's wire spelling (`needs_human`), as the daemon writes it.
pub fn wire<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(s)) => s,
        Ok(other) => other.to_string(),
        Err(_) => String::new(),
    }
}

pub(crate) fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod inbox_fixtures {
    use super::*;
    use senate_core::InvitedSeat;
    use senate_core::conference::{Signoff, SignoffRow};
    use std::time::Duration;

    #[test]
    fn a_cross_committee_question_or_request_on_the_desk_can_be_forwarded() {
        let bob = Address::senator(&"bob".parse().unwrap());
        let item = |kind: Kind, intended: bool| {
            let mut event =
                senate_core::NewEvent::new("billing".parse().unwrap(), kind, bob.clone(), "body")
                    .to(Address::Speaker);
            if intended {
                event = event.with_meta(
                    senate_core::meta::INTENDED,
                    serde_json::json!("other::senator::alice"),
                );
            }
            DocketItem {
                event: event.into_event(senate_core::Seq(7), Utc::now()),
                awaiting: Awaiting::Addressed,
                intended: intended.then(|| "other::senator::alice".parse().unwrap()),
            }
        };
        for kind in [Kind::Request, Kind::Question] {
            let entry = docket_entry(&item(kind.clone(), true), Locale::En, true, None);
            assert!(entry.can_decide && entry.can_forward, "{kind:?}");
            assert_eq!(entry.target_committee.as_deref(), Some("other"));
            // Not for another committee, or not the Speaker's to decide.
            assert!(!docket_entry(&item(kind.clone(), false), Locale::En, true, None).can_forward);
            assert!(!docket_entry(&item(kind, true), Locale::En, false, None).can_forward);
        }
        assert!(!docket_entry(&item(Kind::Note, true), Locale::En, true, None).can_forward);
    }

    #[test]
    fn conference_seats_expose_their_latest_signoff() {
        let now = Utc::now();
        let participant = Address::senator(&"delegate".parse().unwrap());
        let mut summary: ConferenceSummary = serde_json::from_value(serde_json::json!({
            "id": "conf-review",
            "topic": "Review",
            "convener": Address::senator(&"convener".parse().unwrap()),
            "state": "in_session",
            "seats": [],
            "floor": senate_core::FloorState::default(),
            "created_at": now,
        }))
        .unwrap();
        summary.seats = vec![
            InvitedSeat {
                target: "senate::chair".parse().unwrap(),
                committee: Some("senate".parse().unwrap()),
                status: SeatStatus::Seated {
                    participant: participant.clone(),
                    delegated_by: Some(Address::senator(&"chair-agent".parse().unwrap())),
                    ephemeral: true,
                },
                signoffs: vec![
                    Signoff {
                        stance: Stance::Concern,
                        by: participant.clone(),
                        updated_at: now - chrono::TimeDelta::seconds(1),
                        note: Some("Needs review".into()),
                    },
                    Signoff {
                        stance: Stance::Approve,
                        by: participant,
                        updated_at: now,
                        note: None,
                    },
                ],
            },
            InvitedSeat {
                target: "commons::chair".parse().unwrap(),
                committee: Some("commons".parse().unwrap()),
                status: SeatStatus::Pending,
                signoffs: vec![],
            },
        ];
        let view = conference_summary_view(&summary, Locale::En);
        assert_eq!(view.seats[0].signoff_status.as_deref(), Some("approve"));
        assert_eq!(view.seats[1].signoff_status, None);
        assert_eq!(
            view.seats[0].participant.as_deref(),
            Some("[senator::delegate]")
        );
        summary.signoffs = vec![
            SignoffRow {
                target: summary.seats[0].target.clone(),
                current: Some(summary.seats[0].signoffs[0].clone()),
                overdue: false,
            },
            SignoffRow {
                target: summary.seats[1].target.clone(),
                current: None,
                overdue: true,
            },
        ];
        let view = conference_summary_view(&summary, Locale::En);
        assert_eq!(view.seats[0].signoff_status.as_deref(), Some("concern"));
        assert_eq!(view.seats[1].signoff_status.as_deref(), Some("overdue"));
    }

    fn ts(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    pub(crate) fn prompt_session(id: &str, secs: u64) -> HostedSession {
        HostedSession {
            attention_tier: None,
            attention_since: None,
            display_name: id.to_string(),
            active: true,
            label: format!("payments::{id}"),
            session_id: id.to_string(),
            mention: format!("[senator::{id}]"),
            committee: Some("payments".to_string()),
            runtime: "claude".to_string(),
            model: None,
            dir: "/work".to_string(),
            running: true,
            started_at: None,
            attached: false,
            typed_secs_ago: None,
            prompt_tool: Some("Bash".to_string()),
            prompt_since: Some(ts(secs)),
            prompt_answerable: true,
            paused: false,
            hibernated: false,
            host_warning: None,
            auto_resume_note: None,
            status_detail: Some("permission".to_string()),
        }
    }

    pub(crate) fn approval(id: &str, secs: u64) -> ApprovalRequest {
        ApprovalRequest {
            id: id.to_string(),
            thread: "codex-1".to_string(),
            kind: "command".to_string(),
            summary: format!("run {id}"),
            command: Some("cargo test".to_string()),
            cwd: Some("/work".to_string()),
            reason: None,
            files: Vec::new(),
            received_at: ts(secs),
        }
    }

    pub(crate) fn thread_item(
        committee: &str,
        root: u64,
        secs: u64,
        for_person: bool,
        to_decide: bool,
        agents: &[&str],
    ) -> InboxThread {
        InboxThread {
            committee: committee.to_string(),
            root,
            updated: root,
            title: format!("thread {committee}#{root}"),
            kind: if to_decide { "request" } else { "question" }.to_string(),
            kind_label: if to_decide { "request" } else { "question" }.to_string(),
            state: "suspended".to_string(),
            state_label: "suspended".to_string(),
            from: "[senator::claude]".to_string(),
            on_behalf_of: None,
            to: agents.iter().map(|a| format!("[senator::{a}]")).collect(),
            since: ts(secs),
            owner: None,
            triage: None,
            triage_label: None,
            reason: None,
            escalated_to: None,
            takeover: None,
            answered: false,
            for_person,
            asker: "[senator::claude]".to_string(),
            for_agents: agents.iter().map(|a| (*a).to_string()).collect(),
            escalated: to_decide,
            to_decide,
            unread: true,
            news_from: None,
            news_kind: None,
            news_kind_label: None,
            news_line: None,
            phase: None,
            artifacts: Vec::new(),
            next_owner: None,
            awaiting_acceptance: false,
            linked_downstream: None,
            steps_done: 0,
            steps_total: 0,
        }
    }

    pub(crate) fn docket(committee: &str, seq: u64, secs: u64) -> DocketSenate {
        DocketSenate {
            senate: "alice-desk".to_string(),
            title: "Senate alice-desk".to_string(),
            speaker: None,
            committees: vec![DocketCommittee {
                committee: committee.to_string(),
                items: vec![DocketEntry {
                    committee: committee.to_string(),
                    seq,
                    root_seq: Some(seq),
                    can_decide: true,
                    can_forward: true,
                    kind_label: "request".to_string(),
                    by: "[senator::auditor]".to_string(),
                    body: format!("docket {committee}#{seq}"),
                    awaiting: "addressed".to_string(),
                    why: "needs Speaker".to_string(),
                    agents: Vec::new(),
                    target_committee: None,
                    target_senator: None,
                    since: ts(secs),
                }],
                seats: Vec::new(),
            }],
        }
    }

    pub(crate) fn commission(
        committee: &str,
        root: u64,
        updated: u64,
        bucket: &str,
    ) -> CommissionThread {
        CommissionThread {
            committee: committee.to_string(),
            root,
            updated,
            title: format!("commission {committee}#{root}"),
            bucket: bucket.to_string(),
            bucket_label: bucket.to_string(),
            state: "active".to_string(),
            state_label: "active".to_string(),
            owner: None,
            summary_line: Some("status".to_string()),
            unread: bucket == "completed_unread",
            since: ts(100),
            origin_label: None,
            phase: None,
            artifacts: Vec::new(),
            next_owner: None,
            awaiting_acceptance: bucket == "pending_acceptance",
            linked_downstream: None,
            steps_done: 0,
            steps_total: 0,
        }
    }

    #[test]
    fn hide_private_strips_private_committees_from_every_surface_and_recomputes_counts() {
        use senate_core::api::CommitteeVisibilityInfo;
        use senate_core::{CommitteeId, Name, Seq};
        use senate_machine::ipc::RosterCommittee as MachineRoster;

        let mut model = crate::model::Model::default();
        model.online = true;
        let mut st: senate_machine::ipc::StatusReply = serde_json::from_value(serde_json::json!({
            "pid": 1,
            "version": "0.31.1",
            "person": "alice",
            "locale": "en",
            "server_url": "http://127.0.0.1:7001",
            "committees": [],
            "sessions": [],
            "queue": serde_json::to_value(senate_machine::state::QueueCounts::default()).unwrap(),
        }))
        .unwrap();
        st.private_committees = vec![CommitteeVisibilityInfo {
            committee: CommitteeId::new("stealth").unwrap(),
            private: true,
            owner: Some(Name::new("alice").unwrap()),
            members: vec![Name::new("alice").unwrap()],
            seq: Some(Seq(1)),
        }];
        model.status = Some(st);
        model.roster = vec![
            MachineRoster {
                committee: CommitteeId::new("stealth").unwrap(),
                chair: None,
                chair_display_name: None,
                chair_live: false,
                members: Vec::new(),
                pending: 1,
                private: true,
            },
            MachineRoster {
                committee: CommitteeId::new("commons").unwrap(),
                chair: None,
                chair_display_name: None,
                chair_live: false,
                members: Vec::new(),
                pending: 0,
                private: false,
            },
        ];

        let shown = AppState::from_model_with_privacy(&model, Utc::now(), false);
        assert!(!shown.hide_private);
        assert_eq!(shown.private_committees.len(), 1);
        assert!(
            shown
                .groups
                .iter()
                .any(|g| g.committee.as_deref() == Some("stealth") && g.is_private)
        );
        assert!(
            shown
                .groups
                .iter()
                .any(|g| g.committee.as_deref() == Some("commons") && !g.is_private)
        );

        let hidden = AppState::from_model_with_privacy(&model, Utc::now(), true);
        assert!(hidden.hide_private);
        assert!(
            !hidden
                .groups
                .iter()
                .any(|g| g.committee.as_deref() == Some("stealth"))
        );
        assert!(
            hidden
                .groups
                .iter()
                .any(|g| g.committee.as_deref() == Some("commons"))
        );
        assert!(
            hidden
                .senates
                .iter()
                .all(|s| !s.roster.iter().any(|r| r.committee == "stealth"))
        );
    }
}
