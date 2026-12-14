//! Standing orders (常设令): a prompt the committee enacted, through an
//! approved [`Proposal`](crate::proposal), to run again and again.
//!
//! An order runs on a [`OrderSchedule`] (cron), on [`OrderIntake`] (items
//! delivered by an outside system into its bounded pending pool), or both:
//!
//! | `schedule` | `intake` | runs |
//! | --- | --- | --- |
//! | `Some` | `None` | on every cron tick |
//! | any | `Immediate` | as soon as an item arrives (one run at a time; arrivals during a run coalesce by matter and fire one follow-up), and on every tick too |
//! | `Some` | `OnSchedule` | on a tick, only when matters are pending (none pending: nothing written, nothing spent) |
//!
//! The order as enacted is a `note` carrying [`meta::STANDING_ORDER`]
//! ([`StandingOrderRecord`]); each run is announced with
//! [`meta::ORDER_RUN`] ([`OrderRunPayload`]). Both are written only by the
//! server. A run is sent as `trigger::<order>` ([`order_sender`]).

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::address::Address;
use crate::event::{Event, Kind, NewEvent, meta};
use crate::governance::{check_block, check_line};
use crate::ids::{EventId, Name, Seq};
use crate::proposal::OrderRejectionNote;
use crate::trigger::Cron;

/// Most characters of an order's title.
pub const MAX_ORDER_TITLE_CHARS: usize = 160;
/// Most characters of an order's prompt.
pub const MAX_ORDER_PROMPT_CHARS: usize = 16_384;
/// Most characters of a worktree order's repository.
pub const MAX_ORDER_REPO_CHARS: usize = 512;
/// Most pending matters one run carries.
pub const MAX_BATCH_LIMIT: usize = 25;
/// Pending matters one run carries unless the order says otherwise.
pub const DEFAULT_BATCH_LIMIT: usize = 10;
/// Most matters an order's pending pool may hold.
pub const MAX_MAX_PENDING: usize = 500;
/// Pending pool bound unless the order says otherwise.
pub const DEFAULT_MAX_PENDING: usize = 100;
/// Most characters of an intake id or a matter key.
pub const MAX_INTAKE_KEY_CHARS: usize = 128;
/// Most bytes of one intake item's body.
pub const MAX_INTAKE_BODY_BYTES: usize = 16 * 1024;
/// Most characters of a completion's summary or error.
pub const MAX_RUN_SUMMARY_CHARS: usize = 4_000;
/// The prefix of an order intake capability token:
/// `so1.<grant_id>.<64 lowercase hex>`.
pub const ORDER_TOKEN_PREFIX: &str = "so1.";
/// Intake deliveries accepted per grant per minute.
pub const INTAKE_RATE_PER_MINUTE: usize = 60;

fn default_batch_limit() -> usize {
    DEFAULT_BATCH_LIMIT
}

fn default_max_pending() -> usize {
    DEFAULT_MAX_PENDING
}

/// Where an order's run is carried out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OrderScope {
    /// Put to the committee's `chair` on the committee log.
    Advisory,
    /// Claimed by `senated` on `machine` and run in an isolated, managed
    /// worktree of `repo`.
    Worktree { machine: Name, repo: String },
}

/// When an order runs by the clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderSchedule {
    /// Five-field cron ([`Cron`]).
    pub cron: String,
    /// An IANA time zone; UTC when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tz: Option<String>,
    /// A run that finds nothing (`clear`) and recovers nothing writes no
    /// completion note.
    #[serde(default)]
    pub silent_when_green: bool,
}

impl OrderSchedule {
    pub fn zone(&self) -> Result<Tz, String> {
        match &self.tz {
            None => Ok(Tz::UTC),
            Some(tz) => tz
                .parse::<Tz>()
                .map_err(|_| format!("unknown time zone {tz:?}")),
        }
    }

    pub fn parsed(&self) -> Result<(Cron, Tz), String> {
        let zone = self.zone()?;
        let cron = Cron::parse(&self.cron)
            .filter(|c| c.next(Utc::now(), zone).is_some())
            .ok_or_else(|| format!("invalid cron {:?}", self.cron))?;
        Ok((cron, zone))
    }

    /// The next tick strictly after `after`.
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let (cron, zone) = self.parsed().ok()?;
        cron.next(after, zone)
    }
}

/// When an intake item makes an order run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntakeDispatch {
    /// Run as soon as it arrives (one run at a time per order).
    #[default]
    Immediate,
    /// Only queue it; the next schedule tick runs the backlog.
    OnSchedule,
}

/// An order's intake: an outside system delivers items into its bounded
/// pending pool, keyed by matter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderIntake {
    #[serde(default)]
    pub dispatch: IntakeDispatch,
    /// Most pending matters one run carries (1..=25).
    #[serde(default = "default_batch_limit")]
    pub batch_limit: usize,
    /// Most matters the pending pool holds (1..=500).
    #[serde(default = "default_max_pending")]
    pub max_pending: usize,
}

impl Default for OrderIntake {
    fn default() -> Self {
        Self {
            dispatch: IntakeDispatch::default(),
            batch_limit: DEFAULT_BATCH_LIMIT,
            max_pending: DEFAULT_MAX_PENDING,
        }
    }
}

/// Whether an order runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderState {
    #[default]
    Active,
    Paused,
    /// For good: only a new approved proposal enacts it again.
    Revoked,
}

/// A standing order as proposed and enacted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandingOrderSpec {
    pub name: Name,
    pub title: String,
    /// What each run is asked to do. A typed field of its own, so an
    /// approval surface shows it whole, apart from the proposal's prose.
    pub prompt: String,
    pub scope: OrderScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<OrderSchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intake: Option<OrderIntake>,
    #[serde(default)]
    pub state: OrderState,
}

impl StandingOrderSpec {
    pub fn validate(&self) -> Result<(), String> {
        check_line("title", &self.title, MAX_ORDER_TITLE_CHARS)?;
        check_block("prompt", &self.prompt, MAX_ORDER_PROMPT_CHARS)?;
        if let OrderScope::Worktree { repo, .. } = &self.scope {
            check_line("scope.repo", repo, MAX_ORDER_REPO_CHARS)?;
        }
        if self.schedule.is_none() && self.intake.is_none() {
            return Err("a standing order needs a schedule, an intake, or both".into());
        }
        if let Some(schedule) = &self.schedule {
            schedule.parsed()?;
        }
        if let Some(intake) = &self.intake {
            if !(1..=MAX_BATCH_LIMIT).contains(&intake.batch_limit) {
                return Err(format!("intake.batch_limit must be 1..={MAX_BATCH_LIMIT}"));
            }
            if !(1..=MAX_MAX_PENDING).contains(&intake.max_pending) {
                return Err(format!("intake.max_pending must be 1..={MAX_MAX_PENDING}"));
            }
            if intake.dispatch == IntakeDispatch::OnSchedule && self.schedule.is_none() {
                return Err("intake.dispatch on_schedule needs a schedule".into());
            }
        }
        Ok(())
    }

    /// A run that found nothing writes no completion note.
    pub fn silent_when_green(&self) -> bool {
        self.schedule.as_ref().is_some_and(|s| s.silent_when_green)
    }

    /// Intake runs as soon as an item arrives.
    pub fn dispatches_on_intake(&self) -> bool {
        self.intake
            .is_some_and(|i| i.dispatch == IntakeDispatch::Immediate)
    }

    /// Ticks run only the backlog, and none when it is empty.
    pub fn is_backlog(&self) -> bool {
        self.schedule.is_some()
            && self
                .intake
                .is_some_and(|i| i.dispatch == IntakeDispatch::OnSchedule)
    }

    pub fn batch_limit(&self) -> usize {
        self.intake.map_or(DEFAULT_BATCH_LIMIT, |i| i.batch_limit)
    }
}

/// A standing order as enacted (a person approved its proposal) or as a
/// person last paused, resumed or revoked it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StandingOrderRecord {
    pub spec: StandingOrderSpec,
    /// Monotonic per order name: each approved amendment adds one; a state
    /// change keeps it.
    pub revision: u64,
    /// The person who approved the enacting proposal.
    pub approved_by: Name,
    /// The enacting proposal's root seq.
    pub proposal: Seq,
    /// The person who paused, resumed or revoked it, on a state change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_changed_by: Option<Name>,
    /// The event's seq (set when read from the log).
    #[serde(default)]
    pub seq: Seq,
    /// The event's time (set when read from the log).
    #[serde(default)]
    pub updated_at: DateTime<Utc>,
}

impl StandingOrderRecord {
    pub fn value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// The record an event carries, with its seq and time.
    pub fn of(event: &Event) -> Option<Self> {
        if event.kind != Kind::Note {
            return None;
        }
        let mut record: Self =
            serde_json::from_value(event.meta.get(meta::STANDING_ORDER)?.clone()).ok()?;
        record.spec.validate().ok()?;
        record.seq = event.seq;
        record.updated_at = event.ts;
        Some(record)
    }
}

/// Standing orders folded from a committee's log, by name.
#[derive(Debug, Clone, Default)]
pub struct StandingOrderFold {
    orders: BTreeMap<Name, StandingOrderRecord>,
}

impl StandingOrderFold {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold a record. One older than the order's current revision is
    /// ignored.
    pub fn apply(&mut self, record: StandingOrderRecord) {
        if self
            .orders
            .get(&record.spec.name)
            .is_some_and(|current| current.revision > record.revision)
        {
            return;
        }
        self.orders.insert(record.spec.name.clone(), record);
    }

    pub fn get(&self, name: &Name) -> Option<&StandingOrderRecord> {
        self.orders.get(name)
    }

    pub fn all(&self) -> impl Iterator<Item = &StandingOrderRecord> {
        self.orders.values()
    }

    pub fn active(&self) -> impl Iterator<Item = &StandingOrderRecord> {
        self.orders
            .values()
            .filter(|o| o.spec.state == OrderState::Active)
    }

    /// The revision an approved amendment of `name` gets.
    pub fn next_revision(&self, name: &Name) -> u64 {
        self.orders.get(name).map_or(1, |o| o.revision + 1)
    }
}

/// Whether `address` is an automation's (`trigger::<name>`, a configured
/// trigger or a standing order): never a person, never an agent.
pub fn is_automation_sender(address: &Address) -> bool {
    crate::task::is_trigger_address(address)
}

/// The sender a standing order's runs are written as.
pub fn order_sender(order: &Name) -> Address {
    Address::Other(format!("{}{order}", crate::task::TRIGGER_ADDRESS_PREFIX))
}

/// What set a run off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum RunTrigger {
    /// A schedule tick that was due at `at`.
    Schedule { at: DateTime<Utc> },
    /// An intake item, dispatched immediately.
    Intake,
    /// Matters that arrived during the previous run.
    FollowUp,
    /// A person's Run-Now.
    Manual { person: Name },
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderRunOutcome {
    /// Nothing to report.
    Clear,
    /// Something found (often a proposal opened).
    Finding,
    /// The run failed.
    Failed,
}

/// A run as dispatched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderRunDispatch {
    /// The dispatch event's id.
    pub run_id: EventId,
    pub order: Name,
    pub order_rev: u64,
    /// The enacting proposal: the person's approval the run carries.
    pub proposal: Seq,
    pub trigger: RunTrigger,
    pub scope: OrderScope,
    /// The pending matters it carries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matters: Vec<String>,
    /// People's recent rejections of this order's proposals (this
    /// revision), for the run to learn from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejections: Vec<OrderRejectionNote>,
}

/// A run as completed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderRunCompletion {
    pub run_id: EventId,
    pub order: Name,
    pub outcome: OrderRunOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_seq: Option<Seq>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handled_matters: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The previous run found something or failed; this one is clear.
    #[serde(default)]
    pub recovered: bool,
    /// Who reported it.
    pub by: Name,
}

/// [`meta::ORDER_RUN`]: a run's dispatch or completion. Its presence on a
/// root `request` is the run's execution provenance: the order was enacted
/// by a person's approval, so the run is not triaged again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum OrderRunPayload {
    Dispatched(OrderRunDispatch),
    Completed(OrderRunCompletion),
}

impl OrderRunPayload {
    pub fn value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// The payload a stored event carries, from an automation sender only.
    pub fn of(event: &Event) -> Option<Self> {
        if !is_automation_sender(&event.from) {
            return None;
        }
        serde_json::from_value(event.meta.get(meta::ORDER_RUN)?.clone()).ok()
    }

    pub fn of_new(event: &NewEvent) -> Option<Self> {
        serde_json::from_value(event.meta.get(meta::ORDER_RUN)?.clone()).ok()
    }

    pub fn dispatch(&self) -> Option<&OrderRunDispatch> {
        match self {
            Self::Dispatched(d) => Some(d),
            Self::Completed(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn name(s: &str) -> Name {
        Name::new(s).unwrap()
    }

    fn spec() -> StandingOrderSpec {
        StandingOrderSpec {
            name: name("site-sync"),
            title: "Website sync".into(),
            prompt: "Check the site against the docs.".into(),
            scope: OrderScope::Advisory,
            schedule: Some(OrderSchedule {
                cron: "0 9 * * 1-5".into(),
                tz: Some("Asia/Shanghai".into()),
                silent_when_green: true,
            }),
            intake: None,
            state: OrderState::Active,
        }
    }

    #[test]
    fn a_valid_order_passes_and_needs_a_trigger() {
        spec().validate().unwrap();
        let mut none = spec();
        none.schedule = None;
        assert!(none.validate().is_err());
        none.intake = Some(OrderIntake::default());
        none.validate().unwrap();
        assert!(none.dispatches_on_intake());
        assert!(!none.is_backlog());
    }

    #[test]
    fn bad_cron_tz_and_bounds_are_refused() {
        let mut s = spec();
        s.schedule.as_mut().unwrap().cron = "61 * * * *".into();
        assert!(s.validate().is_err());
        let mut s = spec();
        s.schedule.as_mut().unwrap().tz = Some("Mars/Olympus".into());
        assert!(s.validate().is_err());
        let mut s = spec();
        s.intake = Some(OrderIntake {
            batch_limit: 26,
            ..OrderIntake::default()
        });
        assert!(s.validate().is_err());
        let mut s = spec();
        s.intake = Some(OrderIntake {
            max_pending: 0,
            ..OrderIntake::default()
        });
        assert!(s.validate().is_err());
        let mut s = spec();
        s.title = "two\nlines".into();
        assert!(s.validate().is_err());
        let mut s = spec();
        s.prompt = String::new();
        assert!(s.validate().is_err());
    }

    #[test]
    fn on_schedule_intake_without_a_schedule_is_refused() {
        let mut s = spec();
        s.schedule = None;
        s.intake = Some(OrderIntake {
            dispatch: IntakeDispatch::OnSchedule,
            ..OrderIntake::default()
        });
        assert!(s.validate().is_err());
        s.schedule = spec().schedule;
        s.validate().unwrap();
        assert!(s.is_backlog());
    }

    #[test]
    fn intake_defaults_apply_on_the_wire() {
        let intake: OrderIntake = serde_json::from_value(json!({})).unwrap();
        assert_eq!(intake, OrderIntake::default());
        let scope: OrderScope =
            serde_json::from_value(json!({"kind":"worktree","machine":"mbp","repo":"senate"}))
                .unwrap();
        assert!(matches!(scope, OrderScope::Worktree { .. }));
    }

    #[test]
    fn the_fold_keeps_the_latest_revision() {
        let mut fold = StandingOrderFold::new();
        let record = |revision, state| StandingOrderRecord {
            spec: StandingOrderSpec { state, ..spec() },
            revision,
            approved_by: name("wendell"),
            proposal: Seq(3),
            state_changed_by: None,
            seq: Seq(revision),
            updated_at: Utc::now(),
        };
        assert_eq!(fold.next_revision(&name("site-sync")), 1);
        fold.apply(record(2, OrderState::Active));
        fold.apply(record(1, OrderState::Paused));
        assert_eq!(fold.get(&name("site-sync")).unwrap().revision, 2);
        fold.apply(record(2, OrderState::Paused));
        assert_eq!(fold.active().count(), 0);
        assert_eq!(fold.next_revision(&name("site-sync")), 3);
    }

    #[test]
    fn automation_senders_are_triggers() {
        let sender = order_sender(&name("site-sync"));
        assert!(is_automation_sender(&sender));
        assert_eq!(sender.to_string(), "trigger::site-sync");
        assert!(!is_automation_sender(&Address::Speaker));
    }
}
