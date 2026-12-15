//! Person-scoped batch authorization: a human-confirmed [`BatchPlan`] and the
//! one deterministic scope check that may release an agent's batch
//! `request` without a person looking at it again.
//!
//! # The contract
//!
//! - A **plan** is a `note` a person writes in the thread of the work it is
//!   for (its `parent_root`), carrying [`meta::BATCH_PLAN`]. The note's own
//!   id is the plan's id. Only a person writes one, as themselves, and
//!   `authorized_by` must name them: never a model, an agent, a secretary or
//!   the Speaker. Its scope is exact: one committee, one repo at one base
//!   commit, one calling seat, one execution seat (both primary
//!   [`SenatorName`]s, never an alias), an allowlist of batch ids, an
//!   allowlist of typed [`BatchAction`]s, and a hard expiry.
//! - A **revocation** is a person's `note` in the same thread carrying
//!   [`meta::BATCH_PLAN_REVOKE`]. It ends the plan at once, for every
//!   dispatch not yet judged.
//! - A **dispatch** is a root `request` from the calling seat to the
//!   execution seat carrying [`meta::BATCH_DISPATCH`]: which plan, which
//!   batch, which action, against which repo and base commit. Its id is
//!   derived from (plan, batch, action) ([`BatchDispatch::event_id`]), so a
//!   retry or a restart appends the same event, which the log stores once.
//!
//! [`authorize_dispatch`] is the only thing that turns a dispatch into a
//! grant. Free text (the body, a goal), thread membership and aliases never
//! count. Anything out of scope fails closed with a [`BatchRefusal`] whose
//! reason a person can read, and the Speaker parks the request on a person
//! as it does any other request.
//!
//! A bridge runs the same check again, against the plan's thread and the
//! roster as the server has them then ([`BatchContext`],
//! [`delivery_check`]), just before it hands a granted dispatch to the
//! execution seat: a plan that expired, was revoked or lost a seat since
//! the Speaker judged it releases nothing, whatever the bridge cached.
//!
//! # Granted is not done
//!
//! [`BatchStage`] keeps the steps apart: *granted* (the scope check passed),
//! *delivered* (pushed to the execution seat's session), *started*,
//! *completed* or *failed* (only by the execution seat's typed
//! [`BatchReceipt`] for exactly that dispatch, never by a generic status or
//! answer), and *reconcile needed* when the log, the evidence and the
//! delivery disagree ([`ReconcileReason`]).
//!
//! # The runner's contract
//!
//! The dispatch's id ([`BatchDispatch::event_id`], the root's `id`) is the
//! one idempotency key: a runner locks on it before it starts a process,
//! and reports with a [`BatchReceipt`] in the dispatch's thread, as the
//! execution seat itself, naming that id, the plan, the batch and the
//! action. A bridge pushes a dispatch at most once: one it may have pushed
//! before (a crash or a failed hand-over) is not pushed again but left for
//! a person to reconcile.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::address::Address;
use crate::event::{Event, Kind, StatusState, is_provisional, meta};
use crate::ids::{CommitteeId, EventId, Name, Seq};
use crate::locale::Locale;
use crate::roster::People;
use crate::senator::SenatorName;
use crate::task::{StatusPayload, TriagePayload, TriageVerdict};

/// The triage rule on a dispatch the scope check granted.
pub const RULE_BATCH_PLAN: &str = "batch_plan";
/// The triage rule on a dispatch the scope check refused.
pub const RULE_BATCH_REFUSED: &str = "batch_plan_refused";
/// Most batch ids one plan allows.
pub const MAX_BATCHES: usize = 256;
/// Longest batch id, evaluation id or repo, in characters.
pub const MAX_ID_CHARS: usize = 200;

/// What an execution seat may do with a batch under a plan: explicit test
/// and diagnostic actions, never free text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchAction {
    /// Run the batch's tests.
    Test,
    /// Collect diagnostics for the batch.
    Diagnose,
    /// Verify the batch's results against its evidence.
    Verify,
}

impl BatchAction {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Diagnose => "diagnose",
            Self::Verify => "verify",
        }
    }
}

/// `meta["batch_plan"]`: a person's typed, scoped grant ([module docs](self)).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchPlan {
    /// The id of the `note` that carries the plan.
    pub plan_id: EventId,
    pub committee: CommitteeId,
    /// The thread the plan is granted in: the evaluation it serves.
    pub parent_root: Seq,
    /// The evaluation the plan serves, as the people running it name it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluation_id: Option<String>,
    /// The repository, exactly as dispatches name it.
    pub repo: String,
    /// The base commit every dispatch runs against: a full Git object id,
    /// 40 (SHA-1) or 64 (SHA-256) hex digits.
    pub base_sha: String,
    /// The person who grants it: the note's author.
    pub authorized_by: Name,
    /// The one seat that may dispatch, by primary name.
    pub authorized_caller: SenatorName,
    /// The one seat that executes, by primary name.
    pub execution_seat: SenatorName,
    pub allowed_batches: Vec<String>,
    pub allowed_actions: Vec<BatchAction>,
    pub expires_at: DateTime<Utc>,
}

/// `meta["batch_plan_revoke"]`: a person ends a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchPlanRevocation {
    pub plan_id: EventId,
    pub revoked_by: Name,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// `meta["batch_dispatch"]`: what a batch `request` asks for under a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchDispatch {
    pub plan_id: EventId,
    /// The plan's thread, where its grant and revocations are.
    pub parent_root: Seq,
    pub batch_id: String,
    pub action: BatchAction,
    pub repo: String,
    pub base_sha: String,
}

fn single_line_id(what: &str, s: &str) -> Result<(), String> {
    if s.trim().is_empty() {
        return Err(format!("{what} is empty"));
    }
    if s.contains(['\n', '\r']) || s.trim() != s {
        return Err(format!(
            "{what} must be one line without surrounding spaces"
        ));
    }
    if s.chars().count() > MAX_ID_CHARS {
        return Err(format!("{what} is over {MAX_ID_CHARS} characters"));
    }
    Ok(())
}

/// A full Git object id only: 40 (SHA-1) or 64 (SHA-256) hex digits. An
/// abbreviated id can come to name another commit as the repo grows.
pub fn check_sha(sha: &str) -> Result<(), String> {
    if !matches!(sha.len(), 40 | 64) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(
            "base_sha must be a full Git commit id: 40 (SHA-1) or 64 (SHA-256) hex digits".into(),
        );
    }
    Ok(())
}

fn same_sha(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

impl BatchPlan {
    pub fn value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// The payload on `event`, whoever wrote it, when it parses.
    pub fn of(event: &Event) -> Option<Self> {
        serde_json::from_value(event.meta.get(meta::BATCH_PLAN)?.clone()).ok()
    }

    /// What is wrong with the plan's own shape, if anything.
    pub fn check(&self) -> Result<(), String> {
        single_line_id("repo", &self.repo)?;
        check_sha(&self.base_sha)?;
        if let Some(evaluation) = &self.evaluation_id {
            single_line_id("evaluation_id", evaluation)?;
        }
        if self.allowed_batches.is_empty() {
            return Err("allowed_batches is empty: a plan names its batches".into());
        }
        if self.allowed_batches.len() > MAX_BATCHES {
            return Err(format!("more than {MAX_BATCHES} batches"));
        }
        for batch in &self.allowed_batches {
            single_line_id("a batch id", batch)?;
        }
        if self.allowed_actions.is_empty() {
            return Err("allowed_actions is empty: a plan names its actions".into());
        }
        Ok(())
    }

    /// The plan `event` grants, when it is a sound grant: a `note` in the
    /// plan's own thread, written by a person as themselves (no one on
    /// their behalf), naming them as `authorized_by`, whose id is the
    /// plan's. The server checks the same before storing it; this holds a
    /// reader to it too.
    pub fn grant_of(event: &Event, people: &People) -> Option<Self> {
        let plan = Self::of(event)?;
        let author = event.from.as_senator().filter(|s| people.is_person(s))?;
        (event.kind == Kind::Note
            && event.on_behalf_of.is_none()
            && event.thread == Some(plan.parent_root)
            && event.id == plan.plan_id
            && event.committee == plan.committee
            && author.name() == &plan.authorized_by
            && plan.check().is_ok())
        .then_some(plan)
    }
}

impl BatchPlanRevocation {
    pub fn value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    pub fn of(event: &Event) -> Option<Self> {
        serde_json::from_value(event.meta.get(meta::BATCH_PLAN_REVOKE)?.clone()).ok()
    }

    /// The revocation `event` makes, when a person wrote it as themselves.
    pub fn verified(event: &Event, people: &People) -> Option<Self> {
        let revoke = Self::of(event)?;
        let author = event.from.as_senator().filter(|s| people.is_person(s))?;
        (event.kind == Kind::Note
            && event.thread.is_some()
            && event.on_behalf_of.is_none()
            && author.name() == &revoke.revoked_by)
            .then_some(revoke)
    }
}

impl BatchDispatch {
    pub fn value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    pub fn of(event: &Event) -> Option<Self> {
        serde_json::from_value(event.meta.get(meta::BATCH_DISPATCH)?.clone()).ok()
    }

    pub fn of_new(event: &crate::NewEvent) -> Option<Self> {
        serde_json::from_value(event.meta.get(meta::BATCH_DISPATCH)?.clone()).ok()
    }

    /// The one id a dispatch of (plan, batch, action) is written with: a
    /// retry, a restart or a second writer finds the first and adds
    /// nothing, so a batch never runs twice for one grant.
    pub fn event_id(&self) -> EventId {
        EventId::derived(
            self.plan_id.timestamp_ms(),
            &format!(
                "batch-dispatch:{}:{}:{}",
                self.plan_id,
                self.batch_id,
                self.action.wire()
            ),
        )
    }

    /// What is wrong with the dispatch's own shape, if anything.
    pub fn check(&self) -> Result<(), String> {
        single_line_id("batch_id", &self.batch_id)?;
        single_line_id("repo", &self.repo)?;
        check_sha(&self.base_sha)
    }
}

/// Whether `event` is a dispatch: a `request` carrying [`meta::BATCH_DISPATCH`].
pub fn is_dispatch(event: &Event) -> bool {
    event.kind == Kind::Request && event.meta.contains_key(meta::BATCH_DISPATCH)
}

/// What the scope check grants: the confirmation reason names all of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchGrant {
    pub plan_id: EventId,
    pub evaluation_id: Option<String>,
    pub authorized_by: Name,
    pub batch_id: String,
    pub action: BatchAction,
    pub repo: String,
    pub base_sha: String,
    pub execution_seat: SenatorName,
}

impl BatchGrant {
    /// One line for the triage note: what was granted, under whose plan,
    /// and that granted is not yet delivered, started or completed.
    pub fn reason(&self, l: Locale) -> String {
        let short = &self.base_sha[..self.base_sha.len().min(12)];
        let evaluation = self
            .evaluation_id
            .as_deref()
            .map(|e| l.pick(format!("，评估 {e}"), format!(", evaluation {e}")))
            .unwrap_or_default();
        match l {
            Locale::Zh => format!(
                "已按批次计划 {}（{} 本人授权{evaluation}）核准：批次 {}，动作 {}，{}@{short}，执行席位 [senator::{}]。仅为已授权，尚未送达、开始或完成",
                self.plan_id,
                self.authorized_by,
                self.batch_id,
                self.action.wire(),
                self.repo,
                self.execution_seat
            ),
            Locale::En => format!(
                "Granted under batch plan {} (authorized by {}{evaluation}): batch {}, action {}, {}@{short}, execution seat [senator::{}]. Granted only: not yet delivered, started or completed",
                self.plan_id,
                self.authorized_by,
                self.batch_id,
                self.action.wire(),
                self.repo,
                self.execution_seat
            ),
        }
    }

    pub fn triage(&self, l: Locale) -> TriagePayload {
        TriagePayload {
            verdict: TriageVerdict::Agent,
            p_needs_human: 0.0,
            p_agent: 0.0,
            p_unsure: 0.0,
            rule: Some(RULE_BATCH_PLAN.to_owned()),
            reason: Some(self.reason(l)),
        }
    }
}

/// Why a dispatch was not granted. Each fails closed: the request goes to a
/// person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchRefusal {
    /// It is no root `request`, or its payload does not parse.
    Malformed(String),
    /// Its id is not the one derived from (plan, batch, action).
    IdMismatch,
    /// No person's grant with this id is in the plan's thread.
    PlanNotFound {
        plan_id: EventId,
    },
    Revoked {
        plan_id: EventId,
        by: Name,
    },
    Expired {
        plan_id: EventId,
        at: DateTime<Utc>,
    },
    WrongCommittee,
    /// Someone other than the plan's calling seat sent it, or sent it on
    /// someone's behalf.
    WrongCaller {
        expected: SenatorName,
        got: Address,
    },
    /// It is addressed to anything but exactly the plan's execution seat.
    WrongSeat {
        expected: SenatorName,
        got: Vec<Address>,
    },
    /// The plan's execution seat is no longer seated: replaced or removed.
    /// The plan does not move to a new seat.
    SeatGone {
        seat: SenatorName,
    },
    /// The calling seat is no longer seated.
    CallerGone {
        caller: SenatorName,
    },
    WrongRepo {
        expected: String,
        got: String,
    },
    StaleBase {
        expected: String,
        got: String,
    },
    BatchNotAllowed {
        batch_id: String,
    },
    ActionNotAllowed {
        action: BatchAction,
    },
}

impl BatchRefusal {
    /// One line for the triage note and the person it is parked on.
    pub fn reason(&self, l: Locale) -> String {
        let why = match (self, l) {
            (Self::Malformed(e), Locale::Zh) => format!("批次请求格式不对：{e}"),
            (Self::Malformed(e), Locale::En) => format!("the batch request is malformed: {e}"),
            (Self::IdMismatch, _) => l
                .pick(
                    "批次请求的 id 不是按（计划、批次、动作）推导出的那个",
                    "the batch request's id is not the one derived from (plan, batch, action)",
                )
                .to_owned(),
            (Self::PlanNotFound { plan_id }, Locale::Zh) => {
                format!("找不到本人授予的批次计划 {plan_id}")
            }
            (Self::PlanNotFound { plan_id }, Locale::En) => {
                format!("no batch plan {plan_id} granted by a person was found")
            }
            (Self::Revoked { plan_id, by }, Locale::Zh) => {
                format!("批次计划 {plan_id} 已被 {by} 撤销")
            }
            (Self::Revoked { plan_id, by }, Locale::En) => {
                format!("batch plan {plan_id} was revoked by {by}")
            }
            (Self::Expired { plan_id, at }, Locale::Zh) => {
                format!("批次计划 {plan_id} 已于 {at} 过期")
            }
            (Self::Expired { plan_id, at }, Locale::En) => {
                format!("batch plan {plan_id} expired at {at}")
            }
            (Self::WrongCommittee, _) => l
                .pick(
                    "批次计划属于另一个委员会",
                    "the batch plan belongs to another committee",
                )
                .to_owned(),
            (Self::WrongCaller { expected, got }, Locale::Zh) => {
                format!("发起方是 [{got}]，计划只允许 [senator::{expected}] 本席位发起")
            }
            (Self::WrongCaller { expected, got }, Locale::En) => format!(
                "sent by [{got}]; the plan allows only the seat [senator::{expected}] to dispatch"
            ),
            (Self::WrongSeat { expected, got }, Locale::Zh) => format!(
                "发给了 {}，计划只允许执行席位 [senator::{expected}]（按主名，不认别名）",
                list(got)
            ),
            (Self::WrongSeat { expected, got }, Locale::En) => format!(
                "addressed to {}; the plan allows only the execution seat [senator::{expected}] (by primary name, never an alias)",
                list(got)
            ),
            (Self::SeatGone { seat }, Locale::Zh) => {
                format!("执行席位 [senator::{seat}] 已不在席（被替换或移除）；授权不会转给新席位")
            }
            (Self::SeatGone { seat }, Locale::En) => format!(
                "the execution seat [senator::{seat}] is no longer seated (replaced or removed); the grant does not move to a new seat"
            ),
            (Self::CallerGone { caller }, Locale::Zh) => {
                format!("发起席位 [senator::{caller}] 已不在席（被替换或移除）")
            }
            (Self::CallerGone { caller }, Locale::En) => format!(
                "the calling seat [senator::{caller}] is no longer seated (replaced or removed)"
            ),
            (Self::WrongRepo { expected, got }, Locale::Zh) => {
                format!("仓库是 {got}，计划只允许 {expected}")
            }
            (Self::WrongRepo { expected, got }, Locale::En) => {
                format!("repo {got}; the plan allows only {expected}")
            }
            (Self::StaleBase { expected, got }, Locale::Zh) => {
                format!("基准提交 {got} 与计划的 {expected} 不符（过期或不一致）")
            }
            (Self::StaleBase { expected, got }, Locale::En) => {
                format!(
                    "base commit {got} does not match the plan's {expected} (stale or mismatched)"
                )
            }
            (Self::BatchNotAllowed { batch_id }, Locale::Zh) => {
                format!("批次 {batch_id} 不在计划的允许列表里")
            }
            (Self::BatchNotAllowed { batch_id }, Locale::En) => {
                format!("batch {batch_id} is not on the plan's allowlist")
            }
            (Self::ActionNotAllowed { action }, Locale::Zh) => {
                format!("动作 {} 不在计划允许的动作里", action.wire())
            }
            (Self::ActionNotAllowed { action }, Locale::En) => {
                format!(
                    "action {} is not among the plan's allowed actions",
                    action.wire()
                )
            }
        };
        match l {
            Locale::Zh => format!("批次请求未获自动授权，需要本人：{why}"),
            Locale::En => format!("Batch dispatch not authorized, needs a person: {why}"),
        }
    }

    pub fn triage(&self, l: Locale) -> TriagePayload {
        TriagePayload {
            verdict: TriageVerdict::NeedsHuman,
            p_needs_human: 0.0,
            p_agent: 0.0,
            p_unsure: 0.0,
            rule: Some(RULE_BATCH_REFUSED.to_owned()),
            reason: Some(self.reason(l)),
        }
    }
}

fn list(addresses: &[Address]) -> String {
    if addresses.is_empty() {
        return "-".into();
    }
    addresses
        .iter()
        .map(|a| format!("[{a}]"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The deterministic scope check: whether `request` is a dispatch within an
/// active, person-granted, unrevoked, unexpired plan.
///
/// - `plan_thread`: the events of the plan's thread (its root and replies);
///   only a person's grant ([`BatchPlan::grant_of`]) and a person's
///   revocation ([`BatchPlanRevocation::verified`]) in it count.
/// - `is_seated`: whether a primary seat is seated now; a replaced seat is
///   not, and its replacement has another name.
/// - `now`: when it is judged. A dispatch written after expiry is refused
///   whenever it is judged.
pub fn authorize_dispatch<'a>(
    request: &Event,
    plan_thread: impl IntoIterator<Item = &'a Event>,
    people: &People,
    is_seated: impl Fn(&SenatorName) -> bool,
    now: DateTime<Utc>,
) -> Result<BatchGrant, BatchRefusal> {
    if request.kind != Kind::Request || request.thread.is_some() {
        return Err(BatchRefusal::Malformed(
            "a batch dispatch is a root request".into(),
        ));
    }
    let dispatch = serde_json::from_value::<BatchDispatch>(
        request
            .meta
            .get(meta::BATCH_DISPATCH)
            .cloned()
            .ok_or_else(|| BatchRefusal::Malformed("no batch_dispatch payload".into()))?,
    )
    .map_err(|e| BatchRefusal::Malformed(e.to_string()))?;
    dispatch.check().map_err(BatchRefusal::Malformed)?;
    if request.id != dispatch.event_id() {
        return Err(BatchRefusal::IdMismatch);
    }
    let thread: Vec<&Event> = plan_thread.into_iter().collect();
    let plan = thread
        .iter()
        .filter_map(|e| BatchPlan::grant_of(e, people))
        .find(|p| p.plan_id == dispatch.plan_id && p.parent_root == dispatch.parent_root)
        .ok_or_else(|| BatchRefusal::PlanNotFound {
            plan_id: dispatch.plan_id.clone(),
        })?;
    if let Some(revoke) = thread
        .iter()
        .filter(|e| e.thread == Some(plan.parent_root))
        .filter_map(|e| BatchPlanRevocation::verified(e, people))
        .find(|r| r.plan_id == plan.plan_id)
    {
        return Err(BatchRefusal::Revoked {
            plan_id: plan.plan_id,
            by: revoke.revoked_by,
        });
    }
    if now >= plan.expires_at || request.ts >= plan.expires_at {
        return Err(BatchRefusal::Expired {
            plan_id: plan.plan_id,
            at: plan.expires_at,
        });
    }
    if request.committee != plan.committee {
        return Err(BatchRefusal::WrongCommittee);
    }
    let caller = Address::Senator(plan.authorized_caller.clone());
    if request.from != caller || request.on_behalf_of.is_some() {
        return Err(BatchRefusal::WrongCaller {
            expected: plan.authorized_caller,
            got: request
                .on_behalf_of
                .clone()
                .unwrap_or_else(|| request.from.clone()),
        });
    }
    if !is_seated(&plan.authorized_caller) {
        return Err(BatchRefusal::CallerGone {
            caller: plan.authorized_caller,
        });
    }
    if request.to != [Address::Senator(plan.execution_seat.clone())] {
        return Err(BatchRefusal::WrongSeat {
            expected: plan.execution_seat,
            got: request.to.clone(),
        });
    }
    if !is_seated(&plan.execution_seat) {
        return Err(BatchRefusal::SeatGone {
            seat: plan.execution_seat,
        });
    }
    if dispatch.repo != plan.repo {
        return Err(BatchRefusal::WrongRepo {
            expected: plan.repo,
            got: dispatch.repo,
        });
    }
    if !same_sha(&dispatch.base_sha, &plan.base_sha) {
        return Err(BatchRefusal::StaleBase {
            expected: plan.base_sha,
            got: dispatch.base_sha,
        });
    }
    if !plan.allowed_batches.contains(&dispatch.batch_id) {
        return Err(BatchRefusal::BatchNotAllowed {
            batch_id: dispatch.batch_id,
        });
    }
    if !plan.allowed_actions.contains(&dispatch.action) {
        return Err(BatchRefusal::ActionNotAllowed {
            action: dispatch.action,
        });
    }
    Ok(BatchGrant {
        plan_id: plan.plan_id,
        evaluation_id: plan.evaluation_id,
        authorized_by: plan.authorized_by,
        batch_id: dispatch.batch_id,
        action: dispatch.action,
        repo: plan.repo,
        base_sha: plan.base_sha,
        execution_seat: plan.execution_seat,
    })
}

/// Whether `event` is an agent's `request` posted inside an existing
/// thread. Thread membership is no grant: such a request carries no
/// execution authority of its own, whatever its root was authorized for.
pub fn is_agent_request_in_thread(event: &Event, people: &People) -> bool {
    event.kind == Kind::Request
        && event.thread.is_some()
        && people.is_agent_address(&event.from)
        && crate::ExecutionAuthPayload::of(event).is_none()
}

/// What a runner reports in a [`BatchReceipt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchReceiptPhase {
    /// The runner locked the dispatch id and started its process.
    Started,
    /// The run finished and its evidence is where `evidence_ref` says.
    Completed,
    /// The run finished without a result.
    Failed,
}

impl BatchReceiptPhase {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    /// Completed or failed: the run is over.
    pub fn is_terminal(self) -> bool {
        self != Self::Started
    }
}

/// The verification rule a receipt shares (batch and action): `from`
/// wrote it as itself (no one on its behalf) and is the one senator the
/// root `root` is addressed to.
pub(crate) fn is_sole_addressee(from: &Address, on_behalf_of: bool, root: &Event) -> bool {
    root.thread.is_none()
        && !on_behalf_of
        && root.to.len() == 1
        && &root.to[0] == from
        && matches!(from, Address::Senator(_))
}

/// `meta["batch_receipt"]`: the execution seat's typed report on one
/// dispatch ([module docs](self)). It counts only when
/// [`BatchReceipt::verified`] holds against the dispatch's root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchReceipt {
    /// The dispatch's id: its root's `id`, [`BatchDispatch::event_id`].
    pub dispatch_id: EventId,
    pub plan_id: EventId,
    pub batch_id: String,
    pub action: BatchAction,
    pub phase: BatchReceiptPhase,
    /// The runner's own id for the run (a process, a job).
    pub run_id: String,
    /// Where the run's evidence is (a path, a URL, an artifact id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_ref: Option<String>,
}

impl BatchReceipt {
    pub fn value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    pub fn of(event: &Event) -> Option<Self> {
        serde_json::from_value(event.meta.get(meta::BATCH_RECEIPT)?.clone()).ok()
    }

    pub fn of_new(event: &crate::NewEvent) -> Option<Self> {
        serde_json::from_value(event.meta.get(meta::BATCH_RECEIPT)?.clone()).ok()
    }

    /// The receipt for the dispatch `root` (by its id, plan, batch and
    /// action), with no runner's fields filled in yet.
    pub fn for_dispatch(
        root: &Event,
        phase: BatchReceiptPhase,
        run_id: String,
        evidence_ref: Option<String>,
    ) -> Option<Self> {
        let dispatch = BatchDispatch::of(root).filter(|_| is_dispatch(root))?;
        Some(Self {
            dispatch_id: root.id.clone(),
            plan_id: dispatch.plan_id,
            batch_id: dispatch.batch_id,
            action: dispatch.action,
            phase,
            run_id,
            evidence_ref,
        })
    }

    /// What is wrong with the receipt's own shape, if anything.
    pub fn check(&self) -> Result<(), String> {
        single_line_id("run_id", &self.run_id)?;
        single_line_id("batch_id", &self.batch_id)?;
        if let Some(evidence) = &self.evidence_ref {
            single_line_id("evidence_ref", evidence)?;
        }
        Ok(())
    }

    /// Whether the receipt is about exactly the dispatch `root` and its
    /// execution seat wrote it there: written as itself (no one on its
    /// behalf) by the root's one addressee, in the root's thread, naming the
    /// root's id, plan, batch and action.
    pub fn matches(&self, from: &Address, on_behalf_of: bool, root: &Event) -> bool {
        let Some(dispatch) = BatchDispatch::of(root) else {
            return false;
        };
        is_dispatch(root)
            && is_sole_addressee(from, on_behalf_of, root)
            && self.dispatch_id == root.id
            && self.plan_id == dispatch.plan_id
            && self.batch_id == dispatch.batch_id
            && self.action == dispatch.action
            && self.check().is_ok()
    }

    /// The receipt `event` carries, when it is a sound one for `root`.
    pub fn verified(event: &Event, root: &Event) -> Option<Self> {
        let receipt = Self::of(event)?;
        (event.thread == Some(root.seq)
            && event.committee == root.committee
            && receipt.matches(&event.from, event.on_behalf_of.is_some(), root))
        .then_some(receipt)
    }
}

/// Where a batch dispatch stands ([module docs](self)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchStage {
    /// No verdict yet: not dispatched.
    AwaitingVerification,
    /// The scope check refused it; it waits on a person.
    Refused,
    /// The scope check granted it.
    Granted,
    /// Pushed to the execution seat's session.
    Delivered,
    /// The execution seat's receipt says the run started.
    Started,
    /// The execution seat's receipt says the run completed.
    Completed,
    /// The execution seat's receipt says the run failed.
    Failed,
    /// The log, the evidence and the delivery disagree
    /// ([`ReconcileReason`]).
    ReconcileNeeded,
}

impl BatchStage {
    pub fn wire(self) -> &'static str {
        match self {
            Self::AwaitingVerification => "awaiting_verification",
            Self::Refused => "refused",
            Self::Granted => "granted",
            Self::Delivered => "delivered",
            Self::Started => "started",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::ReconcileNeeded => "reconcile_needed",
        }
    }

    /// The stage in words for people.
    pub fn label(self, l: Locale) -> &'static str {
        match self {
            Self::AwaitingVerification => l.pick("等待范围核验", "awaiting scope check"),
            Self::Refused => l.pick("已拒绝，等本人", "refused, waiting on a person"),
            Self::Granted => l.pick("已授权（尚未送达）", "granted (not yet delivered)"),
            Self::Delivered => l.pick("已送达（尚未开始）", "delivered (not yet started)"),
            Self::Started => l.pick("已开始（尚未完成）", "started (not yet completed)"),
            Self::Completed => l.pick("已完成", "completed"),
            Self::Failed => l.pick("运行失败", "failed"),
            Self::ReconcileNeeded => l.pick(
                "需要对账：记录与证据不一致",
                "reconcile needed: the log and the evidence disagree",
            ),
        }
    }
}

/// What the reader knows of a dispatch's delivery to its execution seat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchDelivery {
    /// Nothing: the reader keeps no delivery state (the server).
    Unknown,
    /// Not handed over.
    NotDelivered,
    /// Handed over once, and recorded so.
    Delivered,
    /// A hand-over began and its outcome is not known (a crash or a timeout
    /// mid-push): it may or may not have reached the seat.
    Uncertain,
}

/// Why a dispatch needs reconciling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconcileReason {
    /// Receipts or the seat's activity on a dispatch never granted.
    ActivityWithoutGrant,
    /// The seat's generic status or answer, with no verified receipt: it
    /// may have run, but nothing says what.
    UnverifiedActivity,
    /// A receipt that does not verify against the dispatch.
    UnverifiedReceipt,
    /// A hand-over began and did not finish recorded.
    DeliveryUncertain,
    /// A receipt for a dispatch the reader never handed over.
    ReceiptWithoutDelivery,
    /// The thread was closed with no verified completion.
    ArchivedWithoutCompletion,
}

impl ReconcileReason {
    pub fn wire(self) -> &'static str {
        match self {
            Self::ActivityWithoutGrant => "activity_without_grant",
            Self::UnverifiedActivity => "unverified_activity",
            Self::UnverifiedReceipt => "unverified_receipt",
            Self::DeliveryUncertain => "delivery_uncertain",
            Self::ReceiptWithoutDelivery => "receipt_without_delivery",
            Self::ArchivedWithoutCompletion => "archived_without_completion",
        }
    }

    pub fn label(self, l: Locale) -> &'static str {
        match self {
            Self::ActivityWithoutGrant => l.pick(
                "批次请求未获授权，却已有执行回执或执行席位的活动",
                "receipts or the execution seat's activity on a dispatch that was never granted",
            ),
            Self::UnverifiedActivity => l.pick(
                "执行席位有一般的进度或回答，但没有对应此请求的回执",
                "the execution seat reported progress or answered with no receipt for this dispatch",
            ),
            Self::UnverifiedReceipt => l.pick(
                "回执与此批次请求不符（id、计划、批次、动作或作者）",
                "a receipt that does not match this dispatch (id, plan, batch, action or author)",
            ),
            Self::DeliveryUncertain => l.pick(
                "送达中断，不确定执行席位是否收到",
                "a hand-over was interrupted: the execution seat may or may not have it",
            ),
            Self::ReceiptWithoutDelivery => l.pick(
                "有回执，但本机没有送达记录",
                "a receipt for a dispatch this bridge never handed over",
            ),
            Self::ArchivedWithoutCompletion => l.pick(
                "thread 已关闭，却没有核实的完成回执",
                "the thread was closed with no verified completion",
            ),
        }
    }
}

/// A dispatch's stage, and why it needs reconciling when it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BatchProgress {
    pub stage: BatchStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconcile: Option<ReconcileReason>,
}

impl BatchProgress {
    fn at(stage: BatchStage) -> Self {
        Self {
            stage,
            reconcile: None,
        }
    }

    fn reconcile(why: ReconcileReason) -> Self {
        Self {
            stage: BatchStage::ReconcileNeeded,
            reconcile: Some(why),
        }
    }
}

/// The stage of the dispatch `root`, from its thread (`replies`: events
/// whose `thread` is the root's seq) and what the reader knows of its
/// delivery. `None` when `root` is no dispatch.
///
/// Only a verified [`BatchReceipt`] from the execution seat moves a
/// dispatch to started, completed or failed. The seat's generic status
/// (`processing`, artifacts) or answer never does: with no verified receipt
/// it means reconcile needed.
pub fn batch_progress<'a>(
    root: &Event,
    replies: impl IntoIterator<Item = &'a Event>,
    delivery: BatchDelivery,
) -> Option<BatchProgress> {
    if !is_dispatch(root) || root.thread.is_some() {
        return None;
    }
    receipt_progress(root, replies, delivery, meta::BATCH_RECEIPT, false, |e| {
        BatchReceipt::verified(e, root).map(|r| r.phase)
    })
}

/// The progress fold batch and action dispatches share. `receipt_key` is
/// the meta key their receipts ride on, `verify` the phase of a receipt
/// that verifies against `root` (`None` for one that does not);
/// `granted_by_root`: the root carries its own grant (an action dispatch
/// the server wrote on a person's approval) rather than waiting for the
/// Speaker's scope check.
pub(crate) fn receipt_progress<'a>(
    root: &Event,
    replies: impl IntoIterator<Item = &'a Event>,
    delivery: BatchDelivery,
    receipt_key: &str,
    granted_by_root: bool,
    verify: impl Fn(&Event) -> Option<BatchReceiptPhase>,
) -> Option<BatchProgress> {
    if root.thread.is_some() {
        return None;
    }
    let seat = root.to.first()?;
    let mut granted = granted_by_root;
    let mut refused = false;
    let (mut started, mut completed, mut failed) = (false, false, false);
    let mut bad_receipt = false;
    let mut generic = false;
    let mut archived = false;
    for e in replies.into_iter().filter(|e| e.thread == Some(root.seq)) {
        if e.from == Address::Speaker
            && let Some(triage) = TriagePayload::of(e)
        {
            match triage.rule.as_deref() {
                Some(RULE_BATCH_PLAN) if triage.verdict == TriageVerdict::Agent => granted = true,
                Some(RULE_BATCH_REFUSED) => refused = true,
                _ => {}
            }
        }
        if e.meta.contains_key(receipt_key) {
            match verify(e) {
                Some(BatchReceiptPhase::Started) => started = true,
                Some(BatchReceiptPhase::Completed) => completed = true,
                Some(BatchReceiptPhase::Failed) => failed = true,
                None => bad_receipt = true,
            }
            continue;
        }
        if let Some(status) = StatusPayload::of(e) {
            if status.state == StatusState::Archived {
                archived = true;
            } else if &e.from == seat {
                generic = true;
            }
        } else if &e.from == seat && e.kind == Kind::Answer && !is_provisional(e) {
            generic = true;
        }
    }
    let receipt = started || completed || failed;
    Some(if !granted {
        if receipt || bad_receipt || generic {
            BatchProgress::reconcile(ReconcileReason::ActivityWithoutGrant)
        } else if refused {
            BatchProgress::at(BatchStage::Refused)
        } else {
            BatchProgress::at(BatchStage::AwaitingVerification)
        }
    } else if bad_receipt {
        BatchProgress::reconcile(ReconcileReason::UnverifiedReceipt)
    } else if delivery == BatchDelivery::Uncertain {
        BatchProgress::reconcile(ReconcileReason::DeliveryUncertain)
    } else if receipt && delivery == BatchDelivery::NotDelivered {
        BatchProgress::reconcile(ReconcileReason::ReceiptWithoutDelivery)
    } else if completed {
        BatchProgress::at(BatchStage::Completed)
    } else if failed {
        BatchProgress::at(BatchStage::Failed)
    } else if archived {
        BatchProgress::reconcile(ReconcileReason::ArchivedWithoutCompletion)
    } else if started {
        BatchProgress::at(BatchStage::Started)
    } else if generic {
        BatchProgress::reconcile(ReconcileReason::UnverifiedActivity)
    } else if delivery == BatchDelivery::Delivered {
        BatchProgress::at(BatchStage::Delivered)
    } else {
        BatchProgress::at(BatchStage::Granted)
    })
}

/// [`batch_progress`]'s stage alone.
pub fn batch_stage<'a>(
    root: &Event,
    replies: impl IntoIterator<Item = &'a Event>,
    delivery: BatchDelivery,
) -> Option<BatchStage> {
    batch_progress(root, replies, delivery).map(|p| p.stage)
}

/// `GET .../batch-context?plan_root=&dispatch=`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchContextQuery {
    /// The plan's thread: the dispatch's `parent_root`.
    pub plan_root: Seq,
    /// The dispatch's own root.
    pub dispatch: Seq,
}

/// What the server holds now for a dispatch's delivery-time check
/// ([`delivery_check`]): the plan's thread, the dispatch's own thread, the
/// Senate's people and the agents seated now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchContext {
    pub plan_thread: Vec<Event>,
    pub dispatch_thread: Vec<Event>,
    pub people: People,
    pub agents: Vec<SenatorName>,
}

/// What a bridge does with a granted dispatch it is about to hand over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryCheck {
    /// Still in scope, and nothing has run: hand it over.
    Deliver(BatchGrant),
    /// No longer in scope (expired, revoked, a seat gone, ...): never.
    Refused(BatchRefusal),
    /// Something already ran or reported on it: never again, a person
    /// reconciles.
    Reconcile(ReconcileReason),
}

/// The delivery-time re-check of the dispatch `request`: the same scope
/// check the Speaker ran ([`authorize_dispatch`]) against `context` as the
/// server has it now, at `now`, and no receipt on it yet.
pub fn delivery_check(
    request: &Event,
    context: &BatchContext,
    now: DateTime<Utc>,
) -> DeliveryCheck {
    let agents = &context.agents;
    match authorize_dispatch(
        request,
        &context.plan_thread,
        &context.people,
        |seat| agents.contains(seat),
        now,
    ) {
        Err(refusal) => DeliveryCheck::Refused(refusal),
        Ok(grant) => {
            let mut replies = context
                .dispatch_thread
                .iter()
                .filter(|e| e.thread == Some(request.seq));
            if let Some(e) = replies
                .clone()
                .find(|e| e.meta.contains_key(meta::BATCH_RECEIPT))
            {
                DeliveryCheck::Reconcile(if BatchReceipt::verified(e, request).is_some() {
                    ReconcileReason::ReceiptWithoutDelivery
                } else {
                    ReconcileReason::UnverifiedReceipt
                })
            } else if replies.any(|e| {
                request.to.contains(&e.from)
                    && (StatusPayload::of(e).is_some_and(|s| s.state != StatusState::Archived)
                        || (e.kind == Kind::Answer && !is_provisional(e)))
            }) {
                DeliveryCheck::Reconcile(ReconcileReason::UnverifiedActivity)
            } else {
                DeliveryCheck::Deliver(grant)
            }
        }
    }
}

#[cfg(test)]
mod tests;
