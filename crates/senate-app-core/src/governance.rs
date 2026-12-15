//! Governance for the app: proposals, agendas and standing orders, read and
//! acted on through the daemon's governance requests
//! ([`senate_machine::ipc::Request::Proposals`] and the rest), on this Mac's
//! socket or a paired Mac's link alike.
//!
//! - Open proposals are part of the snapshot ([`crate::AppState::open_proposals`],
//!   and one Inbox item each): the person sees what waits on their vote
//!   without opening anything.
//! - A proposal is read whole on demand ([`AppCore::proposal_detail`]):
//!   its resolution, its effect (an agenda, a standing order with its
//!   whole prompt, or an action with its exact canonical rendering) and its
//!   Markdown body.
//! - Resolving names the revision the person read: a newer one makes the
//!   server refuse, and the app is told so ([`CoreError::Stale`]) to read
//!   it again.
//! - A committee's agendas and standing orders are read in one call
//!   ([`AppCore::committee_governance`]) for the Governance sheet.
//!
//! Resolving, setting an agenda, pausing, resuming or revoking an order and
//! issuing an intake token are the person's alone: the local daemon asks
//! them to confirm in person, and a paired Mac serves them only to a device
//! that just verified its user (`user_verified`).

use std::time::SystemTime;

use senate_core::action::escape_visible;
use senate_core::api::{
    AgendasPage, OrderStateChange, OrderTokenAdmin, OrderTokenResponse, OrderView, OrdersPage,
    PendingMatterView, PendingMattersPage, ProposalAction, ProposalDetail, ProposalStateFilter,
    ProposalsPage, ResolveProposalResponse, RunOrderResponse,
};
use senate_core::proposal::{OrderRejectionNote, ProposalSummary};
use senate_core::standing_order::{
    IntakeDispatch, OrderRunOutcome, OrderScope, OrderState, StandingOrderSpec,
};
use senate_core::{
    ActionSpec, AgendaRecord, AgendaSpec, AgendaState, CommitteeId, EventId, Locale, Name,
    ProposalEffect, ProposalState, ProposalVote, Seq, StandingOrderRecord,
};
use senate_machine::ipc::{Request, SessionSelector};

use crate::ffi::{AppCore, CoreError};

/// The committee that holds the Senate's own business.
pub const OFFICE: &str = senate_core::api::OFFICE_COMMITTEE;

/// The most of a proposal's Markdown body the app is handed.
pub const MAX_BODY_BYTES: usize = 128 * 1024;

/// Which proposals to list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ProposalFilterView {
    Open,
    Approved,
    Rejected,
    All,
}

impl From<ProposalFilterView> for ProposalStateFilter {
    fn from(f: ProposalFilterView) -> Self {
        match f {
            ProposalFilterView::Open => Self::Open,
            ProposalFilterView::Approved => Self::Approved,
            ProposalFilterView::Rejected => Self::Rejected,
            ProposalFilterView::All => Self::All,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ProposalStateView {
    Open,
    Approved,
    Rejected,
}

impl From<ProposalState> for ProposalStateView {
    fn from(s: ProposalState) -> Self {
        match s {
            ProposalState::Open => Self::Open,
            ProposalState::Approved => Self::Approved,
            ProposalState::Rejected => Self::Rejected,
        }
    }
}

/// What approving a proposal does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ProposalEffectKind {
    /// Records a decision whose body is the resolution.
    Decision,
    /// Sets an agenda.
    Agenda,
    /// Enacts (or amends) a standing order.
    StandingOrder,
    /// Hands one exact, structured action to one seat: approving it writes
    /// the dispatch.
    Action,
}

impl ProposalEffectKind {
    fn of(kind: &str) -> Self {
        match kind {
            "agenda" => Self::Agenda,
            "standing_order" => Self::StandingOrder,
            "action" => Self::Action,
            _ => Self::Decision,
        }
    }
}

/// How a person resolved a proposal.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ProposalVoteView {
    /// The person's handle: `alice`.
    pub by: String,
    pub approved: bool,
    /// A rejection's reason, when one was given.
    pub reason: Option<String>,
    /// The revision voted on.
    pub revision: String,
    /// When it was resolved (the proposal's last change).
    pub at: Option<SystemTime>,
}

fn vote_view(vote: &ProposalVote, at: Option<SystemTime>) -> ProposalVoteView {
    match vote {
        ProposalVote::Approved { by, revision } => ProposalVoteView {
            by: by.to_string(),
            approved: true,
            reason: None,
            revision: revision.to_string(),
            at,
        },
        ProposalVote::Rejected {
            by,
            revision,
            reason,
        } => ProposalVoteView {
            by: by.to_string(),
            approved: false,
            reason: reason.clone(),
            revision: revision.to_string(),
            at,
        },
    }
}

/// A proposal in a list, or one Inbox item: no body.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ProposalSummaryView {
    pub committee: String,
    /// `#seq`: the proposal's root.
    pub root_seq: u64,
    pub title: String,
    pub effect_kind: ProposalEffectKind,
    /// Who opened it, as written: `[senator::claude]`.
    pub author: String,
    /// As people are shown it on the committee: `lead`.
    pub author_display: String,
    pub state: ProposalStateView,
    /// Opened in the older form: the Speaker asks people to confirm it;
    /// the app cannot resolve it.
    pub legacy: bool,
    /// The current revision (an event id).
    pub revision: String,
    /// Its last six characters: `Rev 2 · 9xk3qa`.
    pub revision_short: String,
    pub revision_count: u32,
    /// The standing order whose run opened it.
    pub origin_order: Option<String>,
    pub vote: Option<ProposalVoteView>,
    pub opened_at: SystemTime,
    pub updated_at: SystemTime,
}

/// The last six characters of a revision id, lowercased: what a badge
/// shows to tell revisions apart (a ULID's first ones are its time).
pub fn short_revision(revision: &str) -> String {
    let chars: Vec<char> = revision.chars().collect();
    chars[chars.len().saturating_sub(6)..]
        .iter()
        .collect::<String>()
        .to_lowercase()
}

fn author_display(author: &senate_core::Address, committee: &CommitteeId) -> String {
    let text = author.in_text();
    let shown = crate::names::current().plain(&text, Some(committee));
    shown
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string()
}

pub(crate) fn summary_view(committee: &CommitteeId, p: &ProposalSummary) -> ProposalSummaryView {
    let resolved_at = p
        .state
        .is_terminal()
        .then(|| SystemTime::from(p.updated_at));
    ProposalSummaryView {
        committee: committee.to_string(),
        root_seq: p.root_seq.0,
        title: p.title.clone(),
        effect_kind: ProposalEffectKind::of(&p.effect),
        author: p.author.in_text(),
        author_display: author_display(&p.author, committee),
        state: p.state.into(),
        legacy: p.legacy,
        revision: p.revision.to_string(),
        revision_short: short_revision(&p.revision.to_string()),
        revision_count: p.revision_count,
        origin_order: p.origin_order.as_ref().map(ToString::to_string),
        vote: p.vote.as_ref().map(|v| vote_view(v, resolved_at)),
        opened_at: p.opened_at.into(),
        updated_at: p.updated_at.into(),
    }
}

/// An agenda a proposal would set.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AgendaSpecView {
    pub name: String,
    pub title: String,
    pub active: bool,
    /// Markdown.
    pub body: String,
}

impl From<&AgendaSpec> for AgendaSpecView {
    fn from(spec: &AgendaSpec) -> Self {
        Self {
            name: spec.name.to_string(),
            title: spec.title.clone(),
            active: spec.state == AgendaState::Active,
            body: spec.body.clone(),
        }
    }
}

/// One param of an action, as the reader shows it.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ActionParamView {
    /// The key, [escaped](senate_core::action::escape_visible).
    pub key: String,
    /// The value, [escaped](senate_core::action::escape_visible): no
    /// hidden character (bidi control, zero-width, control) reaches the
    /// screen unescaped.
    pub value: String,
}

/// The one exact action a proposal would hand to one seat.
///
/// Every text field is [escaped](senate_core::action::escape_visible) the
/// same way [`ActionSpec::render_canonical`] escapes it, so the structured
/// fields and `canonical` never disagree.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ActionSpecView {
    /// The executing seat as an address, escaped: `senator::<seat>`,
    /// exactly as the canonical rendering's `seat:` line shows it.
    pub seat: String,
    /// The action's slug: `deploy`.
    pub action: String,
    /// Every param, in key order.
    pub params: Vec<ActionParamView>,
    /// The full Git commit id it is about.
    pub commit_sha: Option<String>,
    /// Nothing is approved or dispatched at or after it.
    pub expires_at: Option<SystemTime>,
    /// [`ActionSpec::render_canonical`]: the exact bytes every Senate
    /// surface (CLI, TUI, apps, the dispatch's body) shows the approver.
    pub canonical: String,
}

impl From<&ActionSpec> for ActionSpecView {
    fn from(spec: &ActionSpec) -> Self {
        Self {
            seat: format!("senator::{}", escape_visible(spec.seat.as_str())),
            action: escape_visible(spec.action.as_str()),
            params: spec
                .params
                .iter()
                .map(|(key, value)| ActionParamView {
                    key: escape_visible(key),
                    value: escape_visible(value),
                })
                .collect(),
            commit_sha: spec.commit_sha.as_deref().map(escape_visible),
            expires_at: spec.expires_at.map(SystemTime::from),
            canonical: spec.render_canonical(),
        }
    }
}

/// When an intake delivery makes an order run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum IntakeDispatchView {
    /// As soon as it arrives.
    Immediate,
    /// Queued; the next schedule tick runs the backlog.
    OnSchedule,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum OrderStateView {
    Active,
    Paused,
    Revoked,
}

impl From<OrderState> for OrderStateView {
    fn from(s: OrderState) -> Self {
        match s {
            OrderState::Active => Self::Active,
            OrderState::Paused => Self::Paused,
            OrderState::Revoked => Self::Revoked,
        }
    }
}

/// A standing order's execution contract: what a person approves when
/// they approve one, every byte of its prompt included.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct OrderSpecView {
    pub name: String,
    pub title: String,
    /// The whole prompt each run carries.
    pub prompt: String,
    /// Put to the committee's chair, not run in a worktree.
    pub advisory: bool,
    /// `Advisory` / `Worktree: alice-mac · senate`, in the app's language.
    pub scope_label: String,
    /// A worktree run's machine and repository.
    pub machine: Option<String>,
    pub repo: Option<String>,
    /// Five-field cron; `None`: it runs on intake or by hand only.
    pub cron: Option<String>,
    /// IANA time zone; UTC when absent.
    pub tz: Option<String>,
    pub silent_when_green: bool,
    /// An intake pool: outside systems deliver matters with an `so1.` token.
    pub has_intake: bool,
    pub intake_dispatch: Option<IntakeDispatchView>,
    pub batch_limit: u32,
    pub max_pending: u32,
    pub state: OrderStateView,
}

fn order_spec_view(spec: &StandingOrderSpec, locale: Locale) -> OrderSpecView {
    let (advisory, machine, repo) = match &spec.scope {
        OrderScope::Advisory => (true, None, None),
        OrderScope::Worktree { machine, repo } => {
            (false, Some(machine.to_string()), Some(repo.clone()))
        }
    };
    let scope_label = match (&machine, &repo) {
        (Some(m), Some(r)) => {
            locale.pick(format!("工作树：{m} · {r}"), format!("Worktree: {m} · {r}"))
        }
        _ => locale
            .pick("建议（交主席处理）", "Advisory (to the chair)")
            .to_string(),
    };
    OrderSpecView {
        name: spec.name.to_string(),
        title: spec.title.clone(),
        prompt: spec.prompt.clone(),
        advisory,
        scope_label,
        machine,
        repo,
        cron: spec.schedule.as_ref().map(|s| s.cron.clone()),
        tz: spec.schedule.as_ref().and_then(|s| s.tz.clone()),
        silent_when_green: spec.silent_when_green(),
        has_intake: spec.intake.is_some(),
        intake_dispatch: spec.intake.map(|i| match i.dispatch {
            IntakeDispatch::Immediate => IntakeDispatchView::Immediate,
            IntakeDispatch::OnSchedule => IntakeDispatchView::OnSchedule,
        }),
        batch_limit: count(spec.intake.map_or(0, |_| spec.batch_limit())),
        max_pending: count(spec.intake.map_or(0, |i| i.max_pending)),
        state: spec.state.into(),
    }
}

/// One proposal whole, as the reader shows it.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ProposalDetailView {
    pub committee: String,
    pub root_seq: u64,
    /// The revision the person reads: what Approve and Reject name.
    pub revision: String,
    pub revision_short: String,
    pub revision_count: u32,
    pub title: String,
    pub author: String,
    pub author_display: String,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
    pub state: ProposalStateView,
    pub legacy: bool,
    /// What a decision records if approved.
    pub resolution: String,
    pub effect_kind: ProposalEffectKind,
    pub agenda_spec: Option<AgendaSpecView>,
    pub order_spec: Option<OrderSpecView>,
    /// The action it would hand over, for [`ProposalEffectKind::Action`].
    pub action_spec: Option<ActionSpecView>,
    /// The current revision's Markdown, at most [`MAX_BODY_BYTES`].
    pub body_markdown: String,
    /// The body was longer and is cut.
    pub body_truncated: bool,
    /// The body rendered as safe HTML (raw HTML as text, unsafe links
    /// dropped), as the message renderer writes it.
    pub body_html: String,
    pub origin_order: Option<String>,
    pub origin_order_rev: Option<u64>,
    /// The intake matters it answers.
    pub matters: Vec<String>,
    /// The decision it would replace.
    pub supersedes: Option<u64>,
    pub vote: Option<ProposalVoteView>,
    /// The event that resolved it.
    pub resolved_seq: Option<u64>,
    /// The dispatch, the root `request` to the seat that approving an
    /// action proposal writes. Only on the detail
    /// [`AppCore::resolve_proposal`] returns for that approval; a read
    /// ([`AppCore::proposal_detail`]) leaves it out.
    pub dispatch_seq: Option<u64>,
}

/// `text` cut to at most `max` bytes on a character boundary.
fn cut(text: &str, max: usize) -> (&str, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

/// Markdown as the message renderer writes it in HTML.
pub fn markdown_html(text: &str) -> String {
    use senate_markdown::{Color, Document, Format, RenderCache, Terminal};
    let doc = Document::parse(text);
    let mut cache = RenderCache::new(Terminal::new(80, Color::None));
    cache.render_document(&doc, Format::Html, &mut String::new());
    let mut html = String::new();
    for entry in doc.blocks() {
        cache.write_block(entry.id, Format::Html, &mut html);
    }
    html
}

pub(crate) fn detail_view(
    committee: &CommitteeId,
    p: &ProposalDetail,
    locale: Locale,
) -> ProposalDetailView {
    let (body, body_truncated) = cut(&p.body, MAX_BODY_BYTES);
    let (agenda_spec, order_spec, action_spec) = match &p.effect {
        ProposalEffect::Decision => (None, None, None),
        ProposalEffect::Agenda { spec } => (Some(spec.into()), None, None),
        ProposalEffect::StandingOrder { spec } => (None, Some(order_spec_view(spec, locale)), None),
        ProposalEffect::Action { spec } => (None, None, Some(spec.into())),
    };
    let resolved_at = p
        .state
        .is_terminal()
        .then(|| SystemTime::from(p.updated_at));
    ProposalDetailView {
        committee: committee.to_string(),
        root_seq: p.root_seq.0,
        revision: p.revision.to_string(),
        revision_short: short_revision(&p.revision.to_string()),
        revision_count: p.revision_count,
        title: p.title.clone(),
        author: p.author.in_text(),
        author_display: author_display(&p.author, committee),
        created_at: p.opened_at.into(),
        updated_at: p.updated_at.into(),
        state: p.state.into(),
        legacy: p.legacy,
        resolution: p.resolution.clone(),
        effect_kind: ProposalEffectKind::of(p.effect.kind()),
        agenda_spec,
        order_spec,
        action_spec,
        body_markdown: body.to_string(),
        body_truncated,
        body_html: markdown_html(body),
        origin_order: p.origin_order.as_ref().map(ToString::to_string),
        origin_order_rev: p.origin_order_rev,
        matters: p.matters.clone(),
        supersedes: p.supersedes.map(|s| s.0),
        vote: p.vote.as_ref().map(|v| vote_view(v, resolved_at)),
        resolved_seq: p.resolved_seq.map(|s| s.0),
        dispatch_seq: None,
    }
}

/// An agenda as set.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AgendaView {
    pub committee: String,
    pub name: String,
    pub title: String,
    pub active: bool,
    /// Markdown.
    pub body: String,
    pub updated_by: String,
    /// The proposal that set it, if one did.
    pub proposal: Option<u64>,
    pub seq: u64,
    pub updated_at: SystemTime,
    /// Shown, not edited here: the Senate-wide (`office`) agendas beside
    /// another committee's.
    pub read_only: bool,
}

fn agenda_view(committee: &CommitteeId, a: &AgendaRecord, read_only: bool) -> AgendaView {
    AgendaView {
        committee: committee.to_string(),
        name: a.name.to_string(),
        title: a.title.clone(),
        active: a.state == AgendaState::Active,
        body: a.body.clone(),
        updated_by: a.updated_by.to_string(),
        proposal: a.proposal.map(|s| s.0),
        seq: a.seq.0,
        updated_at: a.updated_at.into(),
        read_only,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum OrderOutcomeView {
    Clear,
    Finding,
    Failed,
}

impl From<OrderRunOutcome> for OrderOutcomeView {
    fn from(o: OrderRunOutcome) -> Self {
        match o {
            OrderRunOutcome::Clear => Self::Clear,
            OrderRunOutcome::Finding => Self::Finding,
            OrderRunOutcome::Failed => Self::Failed,
        }
    }
}

/// The run an order has in flight.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ActiveOrderRunView {
    pub run_seq: u64,
    pub started_at: SystemTime,
    pub matters: Vec<String>,
    pub claimed_by: Option<String>,
}

/// A person's rejection of a proposal an order's run opened: what its
/// next runs learn from.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct OrderRejectionView {
    pub proposal_seq: u64,
    pub title: String,
    pub rejected_by: String,
    pub reason: Option<String>,
    pub at: SystemTime,
}

impl From<&OrderRejectionNote> for OrderRejectionView {
    fn from(r: &OrderRejectionNote) -> Self {
        Self {
            proposal_seq: r.proposal_seq.0,
            title: r.title.clone(),
            rejected_by: r.rejected_by.to_string(),
            reason: r.reason.clone(),
            at: r.at.into(),
        }
    }
}

/// A standing order and how it runs.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct StandingOrderView {
    pub committee: String,
    pub spec: OrderSpecView,
    pub revision: u64,
    pub approved_by: String,
    /// The proposal that enacted this revision.
    pub proposal: u64,
    pub state_changed_by: Option<String>,
    pub updated_at: SystemTime,
    pub active_run: Option<ActiveOrderRunView>,
    pub last_run_at: Option<SystemTime>,
    pub last_outcome: Option<OrderOutcomeView>,
    pub next_tick: Option<SystemTime>,
    /// Matters waiting in its intake pool.
    pub pending: u32,
    /// The oldest pending matters' keys, at most ten.
    pub pending_matters: Vec<String>,
    /// People's recent rejections that its next run carries.
    pub rejections: Vec<OrderRejectionView>,
}

fn order_view(committee: &CommitteeId, o: &OrderView, locale: Locale) -> StandingOrderView {
    let record: &StandingOrderRecord = &o.order;
    StandingOrderView {
        committee: committee.to_string(),
        spec: order_spec_view(&record.spec, locale),
        revision: record.revision,
        approved_by: record.approved_by.to_string(),
        proposal: record.proposal.0,
        state_changed_by: record.state_changed_by.as_ref().map(ToString::to_string),
        updated_at: record.updated_at.into(),
        active_run: o.active_run.as_ref().map(|r| ActiveOrderRunView {
            run_seq: r.run_seq.0,
            started_at: r.started_at.into(),
            matters: r.matters.clone(),
            claimed_by: r.claimed_by.as_ref().map(ToString::to_string),
        }),
        last_run_at: o.last_run_at.map(Into::into),
        last_outcome: o.last_outcome.map(Into::into),
        next_tick: o.next_tick.map(Into::into),
        pending: count(o.pending),
        pending_matters: o.pending_matters.clone(),
        rejections: o.rejections.iter().map(Into::into).collect(),
    }
}

/// One pending matter of an order's intake pool.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PendingMatterItemView {
    pub matter: String,
    /// The latest delivery's id.
    pub id: String,
    pub body: String,
    pub generation: u64,
    pub received_at: SystemTime,
    pub updated_at: SystemTime,
    /// In the active run now.
    pub in_run: bool,
}

impl From<&PendingMatterView> for PendingMatterItemView {
    fn from(m: &PendingMatterView) -> Self {
        Self {
            matter: m.matter.clone(),
            id: m.id.clone(),
            body: m.body.clone(),
            generation: m.generation,
            received_at: m.received_at.into(),
            updated_at: m.updated_at.into(),
            in_run: m.in_run,
        }
    }
}

/// What the Governance sheet shows for one committee.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CommitteeGovernanceView {
    pub committee: String,
    /// The Senate-wide (`office`) agendas in force, read-only here; empty
    /// on `office` itself (they are in `agendas`) or when not readable.
    pub office_agendas: Vec<AgendaView>,
    /// This committee's agendas, most recently set first.
    pub agendas: Vec<AgendaView>,
    pub orders: Vec<StandingOrderView>,
    /// Its proposals in every state, newest first.
    pub proposals: Vec<ProposalSummaryView>,
}

/// A person's change to a standing order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum OrderLifecycleAction {
    Pause,
    Resume,
    /// For good: only a new approved proposal enacts it again.
    Revoke,
}

impl From<OrderLifecycleAction> for OrderStateChange {
    fn from(a: OrderLifecycleAction) -> Self {
        match a {
            OrderLifecycleAction::Pause => Self::Pause,
            OrderLifecycleAction::Resume => Self::Resume,
            OrderLifecycleAction::Revoke => Self::Revoke,
        }
    }
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// Whether what the person read changed under them: a newer revision, or
/// resolved meanwhile.
fn changed_since(read: &str, now: &ProposalDetail) -> bool {
    now.state.is_terminal() || now.revision.to_string() != read
}

fn stale_text(locale: Locale, root: u64, now: &ProposalDetail) -> String {
    if now.state.is_terminal() {
        let state = match (now.state, locale) {
            (ProposalState::Approved, Locale::Zh) => "已批准",
            (ProposalState::Rejected, Locale::Zh) => "已驳回",
            (ProposalState::Approved, _) => "approved",
            _ => "rejected",
        };
        return locale.pick(
            format!("议案 #{root} 已经{state}，没有再投票。"),
            format!("Proposal #{root} was already {state}; nothing was voted."),
        );
    }
    locale.pick(
        format!(
            "议案 #{root} 有了新修订（第 {} 版）。请先阅读新版，再批准或驳回。",
            now.revision_count
        ),
        format!(
            "Proposal #{root} has a newer revision (Rev {}). Read it, then approve or reject.",
            now.revision_count
        ),
    )
}

impl AppCore {
    fn name_arg(&self, what: &str, value: &str) -> Result<Name, CoreError> {
        Name::new(value.trim()).map_err(|e| CoreError::Invalid {
            message: match self.locale() {
                Locale::Zh => format!("{what} {value:?} 无效：{e}"),
                Locale::En => format!("{what} {value:?}: {e}"),
            },
        })
    }

    async fn read_detail(
        &self,
        committee: &CommitteeId,
        root_seq: u64,
    ) -> Result<ProposalDetail, CoreError> {
        let request = Request::ProposalGet {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
            root_seq: Seq(root_seq),
        };
        self.on_runtime(move |driver| async move { driver.read(&request).await })
            .await
    }

    /// Re-read a committee's open proposals into the snapshot, in the
    /// background: after the person acted on one.
    fn proposals_changed(&self, committee: CommitteeId) {
        if let Ok(driver) = self.started() {
            let driver = std::sync::Arc::clone(driver);
            self.handle.spawn(async move {
                driver.refresh_proposals(&committee).await;
                driver.changed();
            });
        }
    }
}

#[uniffi::export]
impl AppCore {
    /// A committee's proposals, newest first.
    pub async fn proposals(
        &self,
        committee: String,
        filter: ProposalFilterView,
    ) -> Result<Vec<ProposalSummaryView>, CoreError> {
        let committee = self.committee_id(&committee)?;
        let request = Request::Proposals {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
            state: filter.into(),
        };
        let page: ProposalsPage = self
            .on_runtime(move |driver| async move { driver.read(&request).await })
            .await?;
        Ok(page
            .proposals
            .iter()
            .map(|p| summary_view(&committee, p))
            .collect())
    }

    /// One proposal whole: the revision the reader shows and votes on.
    pub async fn proposal_detail(
        &self,
        committee: String,
        root_seq: u64,
    ) -> Result<ProposalDetailView, CoreError> {
        let committee = self.committee_id(&committee)?;
        let detail = self.read_detail(&committee, root_seq).await?;
        Ok(detail_view(&committee, &detail, self.locale()))
    }

    /// Approve or reject the revision the person read
    /// (`expected_revision`); `reason` goes with a rejection, and teaches
    /// the standing order that opened it. A newer revision, or a proposal
    /// resolved meanwhile, fails with [`CoreError::Stale`]: read it again.
    /// `user_verified` as for [`AppCore::approve`].
    #[uniffi::method(default(reason = None, user_verified = false))]
    pub async fn resolve_proposal(
        &self,
        committee: String,
        root_seq: u64,
        expected_revision: String,
        approve: bool,
        reason: Option<String>,
        user_verified: bool,
    ) -> Result<ProposalDetailView, CoreError> {
        let committee = self.committee_id(&committee)?;
        let expected: EventId = expected_revision.parse().map_err(|e| CoreError::Invalid {
            message: format!("revision {expected_revision:?}: {e}"),
        })?;
        let action = if approve {
            ProposalAction::Approve
        } else {
            ProposalAction::Reject {
                reason: reason
                    .map(|r| r.trim().to_string())
                    .filter(|r| !r.is_empty()),
            }
        };
        let request = Request::ProposalResolve {
            committee: committee.clone(),
            root_seq: Seq(root_seq),
            action,
            expected_revision: expected,
        };
        let locale = self.locale();
        let resolved: Result<ResolveProposalResponse, CoreError> = self
            .on_runtime_as(user_verified, move |driver| async move {
                driver.read(&request).await
            })
            .await;
        match resolved {
            Ok(response) => {
                self.proposals_changed(committee.clone());
                Ok(ProposalDetailView {
                    dispatch_seq: response.dispatch_seq.map(|s| s.0),
                    ..detail_view(&committee, &response.proposal, locale)
                })
            }
            Err(error) => {
                // Refused: say so plainly when what was read changed.
                if let Ok(now) = self.read_detail(&committee, root_seq).await
                    && changed_since(&expected_revision, &now)
                {
                    self.proposals_changed(committee.clone());
                    return Err(CoreError::Stale {
                        message: stale_text(locale, root_seq, &now),
                    });
                }
                Err(error)
            }
        }
    }

    /// A committee's agendas, standing orders and proposals in one call,
    /// with the Senate-wide (`office`) agendas in force beside them.
    pub async fn committee_governance(
        &self,
        committee: String,
    ) -> Result<CommitteeGovernanceView, CoreError> {
        let committee = self.committee_id(&committee)?;
        let locale = self.locale();
        let office = (committee.as_str() != OFFICE)
            .then(|| CommitteeId::new(OFFICE).ok())
            .flatten();
        let c = committee.clone();
        let (agendas, orders, proposals, office_agendas) = self
            .on_runtime(move |driver| async move {
                let selector = SessionSelector::default;
                let agendas = Request::Agendas {
                    session: selector(),
                    committee: Some(c.clone()),
                };
                let orders = Request::Orders {
                    session: selector(),
                    committee: Some(c.clone()),
                };
                let proposals = Request::Proposals {
                    session: selector(),
                    committee: Some(c.clone()),
                    state: ProposalStateFilter::All,
                };
                let office = office.map(|o| Request::Agendas {
                    session: selector(),
                    committee: Some(o),
                });
                let (agendas, orders, proposals, office) = tokio::join!(
                    driver.read::<AgendasPage>(&agendas),
                    driver.read::<OrdersPage>(&orders),
                    driver.read::<ProposalsPage>(&proposals),
                    async {
                        match &office {
                            Some(r) => driver.read::<AgendasPage>(r).await.ok(),
                            None => None,
                        }
                    },
                );
                Ok((agendas?, orders?, proposals?, office))
            })
            .await?;
        Ok(CommitteeGovernanceView {
            committee: committee.to_string(),
            office_agendas: office_agendas
                .map(|page| {
                    page.agendas
                        .iter()
                        .filter(|a| a.state == AgendaState::Active)
                        .map(|a| agenda_view(&page.committee, a, true))
                        .collect()
                })
                .unwrap_or_default(),
            agendas: agendas
                .agendas
                .iter()
                .map(|a| agenda_view(&committee, a, false))
                .collect(),
            orders: orders
                .orders
                .iter()
                .map(|o| order_view(&committee, o, locale))
                .collect(),
            proposals: proposals
                .proposals
                .iter()
                .map(|p| summary_view(&committee, p))
                .collect(),
        })
    }

    /// Set an agenda directly (new, edited, or closed with
    /// `active = false`): for a person who governs the committee.
    #[uniffi::method(default(user_verified = false))]
    pub async fn save_agenda(
        &self,
        committee: String,
        name: String,
        title: String,
        active: bool,
        body: String,
        user_verified: bool,
    ) -> Result<(), CoreError> {
        let committee = self.committee_id(&committee)?;
        let name = self.name_arg("agenda", &name)?;
        let request = Request::AgendaPut {
            committee,
            name,
            title: title.trim().to_string(),
            state: if active {
                AgendaState::Active
            } else {
                AgendaState::Closed
            },
            body,
        };
        self.on_runtime_as(user_verified, move |driver| async move {
            driver.read::<AgendaRecord>(&request).await
        })
        .await
        .map(drop)
    }

    /// Run a standing order now, carrying these pending matters (empty: as
    /// many as its batch takes). The run's dispatch seq.
    #[uniffi::method(default(matters = []))]
    pub async fn run_order_now(
        &self,
        committee: String,
        name: String,
        matters: Vec<String>,
    ) -> Result<u64, CoreError> {
        let committee = self.committee_id(&committee)?;
        let name = self.name_arg("order", &name)?;
        let request = Request::OrderRunNow {
            committee,
            name,
            matters,
        };
        let run: RunOrderResponse = self
            .on_runtime(move |driver| async move { driver.read(&request).await })
            .await?;
        Ok(run.run_seq.0)
    }

    /// Pause, resume or revoke a standing order.
    #[uniffi::method(default(user_verified = false))]
    pub async fn set_order_state(
        &self,
        committee: String,
        name: String,
        action: OrderLifecycleAction,
        user_verified: bool,
    ) -> Result<(), CoreError> {
        let committee = self.committee_id(&committee)?;
        let name = self.name_arg("order", &name)?;
        let request = Request::OrderStatePut {
            committee,
            name,
            change: action.into(),
        };
        self.on_runtime_as(user_verified, move |driver| async move {
            driver.read::<StandingOrderRecord>(&request).await
        })
        .await
        .map(drop)
    }

    /// A standing order's pending intake matters, oldest first.
    pub async fn order_pending_matters(
        &self,
        committee: String,
        name: String,
    ) -> Result<Vec<PendingMatterItemView>, CoreError> {
        let committee = self.committee_id(&committee)?;
        let name = self.name_arg("order", &name)?;
        let request = Request::OrderMatters {
            session: SessionSelector::default(),
            committee: Some(committee),
            order: name,
        };
        let page: PendingMattersPage = self
            .on_runtime(move |driver| async move { driver.read(&request).await })
            .await?;
        Ok(page.matters.iter().map(Into::into).collect())
    }

    /// Dismiss one pending matter from an order's intake pool.
    pub async fn dismiss_order_matter(
        &self,
        committee: String,
        name: String,
        matter: String,
    ) -> Result<(), CoreError> {
        let committee = self.committee_id(&committee)?;
        let name = self.name_arg("order", &name)?;
        let request = Request::OrderMatterDelete {
            committee,
            name,
            matter,
        };
        self.on_runtime(
            move |driver| async move { driver.read::<serde_json::Value>(&request).await },
        )
        .await
        .map(drop)
    }

    /// Issue a new intake token for a standing order: the raw `so1.…`
    /// token, shown this once (the Senate keeps only its hash).
    #[uniffi::method(default(label = None, user_verified = false))]
    pub async fn issue_order_intake_token(
        &self,
        committee: String,
        name: String,
        label: Option<String>,
        user_verified: bool,
    ) -> Result<String, CoreError> {
        let committee = self.committee_id(&committee)?;
        let name = self.name_arg("order", &name)?;
        let request = Request::OrderTokenManage {
            committee,
            name,
            admin: OrderTokenAdmin::Issue {
                label: label
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty()),
            },
        };
        let locale = self.locale();
        let response: OrderTokenResponse = self
            .on_runtime_as(user_verified, move |driver| async move {
                driver.read(&request).await
            })
            .await?;
        response.token.ok_or_else(|| CoreError::Failed {
            message: locale
                .pick("Senate 没有返回令牌。", "The Senate returned no token.")
                .to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revisions_are_told_apart_by_their_tail() {
        assert_eq!(short_revision("01JF3ZKQ7Y8N2B5C9XK3QA"), "9xk3qa");
        assert_eq!(short_revision("ab"), "ab");
    }

    #[test]
    fn a_long_body_is_cut_on_a_character_boundary() {
        let text = "é".repeat(10);
        let (cut_text, truncated) = cut(&text, 5);
        assert!(truncated);
        assert_eq!(cut_text, "éé");
        assert_eq!(cut("short", 10), ("short", false));
    }

    #[test]
    fn markdown_renders_safely() {
        let html = markdown_html("# Title\n\n- **bold** item\n\n<script>alert(1)</script>\n");
        assert!(html.contains("<strong>bold</strong>"), "{html}");
        assert!(!html.contains("<script>"), "{html}");
    }
}
