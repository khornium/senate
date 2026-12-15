//! The obligation watchdog: the server's proactive check on task threads
//! whose obligations have stalled.
//!
//! Every [`WatchdogConfig::check_interval`] it looks at each open
//! committee's task threads ([`TaskBoard`]) with the live presence and the
//! roster, classifies every addressed recipient
//! ([`senate_core::task::classify_recipient`]), and reports three stalls on
//! a thread that is not archived, escalated, parked or taken over:
//!
//! - `orphaned_recipient`: a recipient of a `request` (or a solicited bot
//!   call) is unseated or away, unanswered, for `orphan_grace_secs`;
//! - `silent_request`: a released `request` has had no status or answer
//!   from a recipient for `request_silent_secs`;
//! - `stale_acceptance`: delivered work has awaited acceptance for
//!   `stale_acceptance_secs`;
//! - `action_started_silent`: an action dispatch's seat reported a verified
//!   `started` and, for `action_started_secs`, no verified `completed` or
//!   `failed` ([`senate_core::action`]).
//!
//! A report is one `note` from `committee` in the thread, carrying
//! `meta["watchdog"]` ([`WatchdogPayload`]), to the chair and the person
//! accountable. What was already reported is folded from those notes in the
//! log ([`ThreadObligations::reported`]), never kept in memory: a restarted
//! server reports nothing twice, and a follow-up `request`/`question` opens
//! a new window that may be reported again. Each note's id is derived from
//! its window too, so even a racing second writer stores it once.
//!
//! The watchdog only ever writes notes. It never archives, accepts, cancels
//! or replays anything.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use senate_core::task::{
    ObligationInputs, RecipientObligation, RecipientStatus, ThreadObligations, WATCHDOG_META,
    WatchdogPayload, WatchdogPhase,
};
use senate_core::{
    Address, CommitteeId, EventId, Hub, HubError, Kind, Locale, Name, NewEvent, PresenceState,
    SenatorName, Seq, StatusState, TaskBoard, ThreadSummary,
};
use tokio::task::JoinHandle;

use crate::config::WatchdogConfig;
use crate::hub::ServerHub;

/// One note the watchdog wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Emitted {
    pub committee: CommitteeId,
    pub root: Seq,
    /// The note's seq.
    pub seq: Seq,
    pub phase: WatchdogPhase,
    pub recipient: String,
    pub age_secs: u64,
}

/// What one [`Watchdog::run_once`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchdogReport {
    pub emitted: Vec<Emitted>,
    /// Committees it could not check, with why; the others were checked.
    pub errors: Vec<(CommitteeId, String)>,
}

/// The background watchdog of one server.
pub struct Watchdog {
    hub: Arc<ServerHub>,
    config: WatchdogConfig,
}

impl Watchdog {
    pub fn new(hub: Arc<ServerHub>, config: WatchdogConfig) -> Self {
        Self { hub, config }
    }

    /// Run [`Watchdog::run_once`] every check interval, the first one
    /// interval after start. `None` when it is disabled. Abort the handle to
    /// stop it.
    pub fn start(self) -> Option<JoinHandle<()>> {
        if !self.config.enabled {
            return None;
        }
        Some(tokio::spawn(async move {
            let mut tick = tokio::time::interval(self.config.check_interval());
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await; // the first tick is immediate
            loop {
                tick.tick().await;
                match Self::run_once(&self.hub, &self.config, Utc::now()).await {
                    Ok(report) => {
                        for (committee, error) in &report.errors {
                            tracing::warn!(%committee, %error, "watchdog check failed");
                        }
                    }
                    Err(error) => tracing::warn!(%error, "watchdog check failed"),
                }
            }
        }))
    }

    /// One check of every open committee as of `now`. Deterministic for a
    /// given log, presence and `now`; it keeps no state between runs.
    pub async fn run_once(
        hub: &ServerHub,
        config: &WatchdogConfig,
        now: DateTime<Utc>,
    ) -> Result<WatchdogReport, HubError> {
        let mut report = WatchdogReport::default();
        let (open, _archived) = hub.committees_by_archive().await?;
        for committee in open {
            if let Err(error) = check(hub, config, &committee, now, &mut report).await {
                report.errors.push((committee, error.to_string()));
            }
        }
        Ok(report)
    }
}

/// A stall found on one thread, not yet reported.
struct Stall {
    phase: WatchdogPhase,
    recipient: String,
    window: (Seq, DateTime<Utc>),
    age_secs: u64,
    accountable: Option<Name>,
}

async fn check(
    hub: &ServerHub,
    config: &WatchdogConfig,
    committee: &CommitteeId,
    now: DateTime<Utc>,
    report: &mut WatchdogReport,
) -> Result<(), HubError> {
    let board = hub.tasks(committee).await?;
    let presence: BTreeMap<SenatorName, (PresenceState, DateTime<Utc>)> = hub
        .presence(committee)
        .await?
        .agents
        .into_iter()
        .map(|p| (p.agent, (p.state, p.since)))
        .collect();
    let roster = hub.roster_now();
    let inputs = ObligationInputs {
        presence: &presence,
        roster: Some(&roster),
        now,
    };
    let started = started_actions(hub, committee).await?;
    for thread in board.threads(None) {
        let Some(obligations) = board.obligations(thread.root) else {
            continue;
        };
        let mut found = stalls(&board, thread, obligations, config, inputs);
        if let Some(action) = started.get(&thread.root) {
            found.extend(action_stall(thread, obligations, action, config, now));
        }
        for stall in found {
            let appended = hub
                .append(note(hub.locale(), committee, thread, &stall))
                .await?;
            if !appended.duplicate {
                report.emitted.push(Emitted {
                    committee: committee.clone(),
                    root: thread.root,
                    seq: appended.event.seq,
                    phase: stall.phase,
                    recipient: stall.recipient,
                    age_secs: stall.age_secs,
                });
            }
        }
    }
    Ok(())
}

/// An action dispatch whose seat reported `started` and nothing verified
/// after it.
struct StartedAction {
    seat: String,
    approver: Option<Name>,
    receipt: Seq,
    at: DateTime<Utc>,
}

/// The action dispatches on `committee` with a verified `started` receipt
/// and no verified terminal one, by root.
async fn started_actions(
    hub: &ServerHub,
    committee: &CommitteeId,
) -> Result<BTreeMap<Seq, StartedAction>, HubError> {
    hub.with_governance(committee, |g| {
        let actions = g.actions();
        actions
            .dispatches()
            .filter(|root| actions.terminal(root.seq).is_none())
            .filter_map(|root| {
                let (receipt, at) = actions.started(root.seq)?;
                Some((
                    root.seq,
                    StartedAction {
                        seat: root.to.first()?.to_string(),
                        approver: root.from.as_senator().map(|s| s.name().clone()),
                        receipt,
                        at,
                    },
                ))
            })
            .collect()
    })
    .await
}

/// The `action_started_silent` stall of one thread, unless it is not
/// open, too young, or already reported for this `started` receipt.
fn action_stall(
    thread: &ThreadSummary,
    obligations: &ThreadObligations,
    action: &StartedAction,
    config: &WatchdogConfig,
    now: DateTime<Utc>,
) -> Option<Stall> {
    let open = thread.state != StatusState::Archived
        && thread.state != StatusState::Suspended
        && thread.escalation.is_none()
        && thread.takeover.is_none();
    let age_secs = u64::try_from((now - action.at).num_seconds()).unwrap_or(0);
    let phase = WatchdogPhase::ActionStartedSilent;
    (open
        && age_secs >= config.action_started_secs
        && !obligations.reported(phase, &action.seat, action.receipt))
    .then(|| Stall {
        phase,
        recipient: action.seat.clone(),
        window: (action.receipt, action.at),
        age_secs,
        accountable: action.approver.clone(),
    })
}

/// The unreported stalls of one thread, at most one per recipient and
/// phase.
fn stalls(
    board: &TaskBoard,
    thread: &ThreadSummary,
    obligations: &ThreadObligations,
    config: &WatchdogConfig,
    inputs: ObligationInputs<'_>,
) -> Vec<Stall> {
    let open = thread.state != StatusState::Archived
        && thread.state != StatusState::Suspended
        && thread.escalation.is_none()
        && thread.takeover.is_none();
    if !open {
        return Vec::new();
    }
    let request = thread.kind == Kind::Request;
    let mut out = Vec::new();
    for status in board.recipient_obligations(thread.root, inputs) {
        let phase = match status.obligation {
            RecipientObligation::Unseated | RecipientObligation::AbsentOrOffline
                if (request || obligations.bot_call)
                    && status.age_secs >= config.orphan_grace_secs =>
            {
                WatchdogPhase::OrphanedRecipient
            }
            RecipientObligation::DeliveredSilent
                if request && status.age_secs >= config.request_silent_secs =>
            {
                WatchdogPhase::SilentRequest
            }
            _ => continue,
        };
        let recipient = status.recipient.to_string();
        if obligations.reported(phase, &recipient, status.window) {
            continue;
        }
        let window_at = window_at(obligations, &status);
        out.push(Stall {
            phase,
            recipient,
            window: (status.window, window_at),
            age_secs: status.age_secs,
            accountable: status.accountable_person,
        });
    }
    if thread.awaiting_acceptance
        && let Some((seq, since)) = obligations.acceptance_since
    {
        let age_secs = u64::try_from((inputs.now - since).num_seconds()).unwrap_or(0);
        let owner = thread.acceptance_owner();
        let recipient = owner.to_string();
        if age_secs >= config.stale_acceptance_secs
            && !obligations.reported(WatchdogPhase::StaleAcceptance, &recipient, seq)
        {
            out.push(Stall {
                phase: WatchdogPhase::StaleAcceptance,
                recipient,
                window: (seq, since),
                age_secs,
                accountable: owner.as_senator().map(|s| s.name().clone()),
            });
        }
    }
    out
}

fn window_at(obligations: &ThreadObligations, status: &RecipientStatus) -> DateTime<Utc> {
    obligations
        .recipient(&status.recipient)
        .map_or(status.since, |facts| facts.addressed_at)
}

/// The note reporting `stall`: to the chair, and to the person accountable
/// when there is one.
fn note(l: Locale, committee: &CommitteeId, thread: &ThreadSummary, stall: &Stall) -> NewEvent {
    let payload = WatchdogPayload {
        root: thread.root,
        recipient: stall.recipient.clone(),
        phase: stall.phase,
        age_secs: stall.age_secs,
    };
    let key = format!(
        "watchdog:{committee}:{}:{}:{}:{}",
        thread.root,
        stall.phase.as_str(),
        stall.recipient,
        stall.window.0
    );
    let id = EventId::derived(
        u64::try_from(stall.window.1.timestamp_millis()).unwrap_or(0),
        &key,
    );
    let mut event = NewEvent::new(
        committee.clone(),
        Kind::Note,
        Address::Committee,
        body(l, thread, stall),
    )
    .with_id(id)
    .in_thread(thread.root)
    .to(Address::Chair)
    .with_meta(WATCHDOG_META, payload.value());
    if let Some(person) = &stall.accountable {
        let person = Address::senior(person);
        if !event.to.contains(&person) {
            event = event.to(person);
        }
    }
    event
}

fn age(secs: u64) -> String {
    match secs {
        s if s >= 86_400 => format!("{}d{}h", s / 86_400, s % 86_400 / 3_600),
        s if s >= 3_600 => format!("{}h{}m", s / 3_600, s % 3_600 / 60),
        s if s >= 60 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

fn body(l: Locale, thread: &ThreadSummary, stall: &Stall) -> String {
    let who = format!("[{}]", stall.recipient);
    let age = age(stall.age_secs);
    let owner = stall
        .accountable
        .as_ref()
        .map(|p| format!("[senator::{p}]"))
        .unwrap_or_else(|| l.pick("（未知）", "(unknown)").to_owned());
    let title = &thread.title;
    match (stall.phase, l) {
        (WatchdogPhase::OrphanedRecipient, Locale::Zh) => format!(
            "看门狗：「{title}」的接收方 {who} 已离席或不在线 {age}，仍未回答。负责人：{owner}。下一步：改派或代答（reassign/cover），或检查其席位。"
        ),
        (WatchdogPhase::OrphanedRecipient, Locale::En) => format!(
            "Watchdog: recipient {who} of \"{title}\" has been unseated or away for {age} without answering. Accountable: {owner}. Next: reassign/cover, or check its seat."
        ),
        (WatchdogPhase::SilentRequest, Locale::Zh) => format!(
            "看门狗：请求「{title}」已交给 {who} {age}，未见任何状态或回答。负责人：{owner}。下一步：检查席位，或改派/代答。"
        ),
        (WatchdogPhase::SilentRequest, Locale::En) => format!(
            "Watchdog: request \"{title}\" was delivered to {who} {age} ago with no status or answer since. Accountable: {owner}. Next: check its seat, or reassign/cover."
        ),
        (WatchdogPhase::StaleAcceptance, Locale::Zh) => format!(
            "看门狗：「{title}」的交付已等待 {who} 验收 {age}。下一步：审阅后归档（验收），或跟进。看门狗不会自动验收。"
        ),
        (WatchdogPhase::StaleAcceptance, Locale::En) => format!(
            "Watchdog: the delivery on \"{title}\" has awaited acceptance by {who} for {age}. Next: review & archive, or follow up. The watchdog never accepts on anyone's behalf."
        ),
        (WatchdogPhase::ActionStartedSilent, Locale::Zh) => format!(
            "看门狗：动作「{title}」由 {who} 报告已开始 {age}，至今没有核实的完成或失败回执。批准人：{owner}。下一步：向席位核实后对账；看门狗不会重放或取消动作。"
        ),
        (WatchdogPhase::ActionStartedSilent, Locale::En) => format!(
            "Watchdog: action \"{title}\" was reported started by {who} {age} ago, with no verified completed or failed receipt since. Approved by: {owner}. Next: check with the seat and reconcile; the watchdog never replays or cancels an action."
        ),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::{Running, Server, ServerConfig};
    use senate_core::task::{TriagePayload, TriageVerdict};
    use senate_core::{
        CommitteeSeatAction, CommitteeSeatChange, Event, Principal, RosterConfig, SeatedAgent,
        StatusPayload, meta,
    };
    use senate_log::{LogStore, MemoryStore};

    fn name(s: &str) -> Name {
        Name::new(s).unwrap()
    }

    fn agent(s: &str) -> Address {
        Address::Senator(s.parse().unwrap())
    }

    fn committee() -> CommitteeId {
        CommitteeId::new("refund-v2").unwrap()
    }

    async fn start(store: Arc<dyn LogStore>) -> Running {
        let roster = RosterConfig {
            speaker: None,
            secretaries: Default::default(),
            execution_proxies: Default::default(),
            principals: ["alice", "bob"]
                .into_iter()
                .map(|h| Principal::new(name(h)))
                .collect(),
            agents: [("claude", "alice"), ("codex", "alice"), ("gemini", "bob")]
                .into_iter()
                .map(|(a, o)| SeatedAgent::new(a.parse().unwrap(), name(o)))
                .collect(),
        };
        let mut config = ServerConfig::new(roster, Vec::new());
        // Driven by hand: no background ticks.
        config.watchdog.enabled = false;
        Server::start(config, store).await.unwrap()
    }

    async fn post(hub: &ServerHub, event: NewEvent) -> Seq {
        hub.append(event).await.unwrap().event.seq
    }

    fn request(to: &[&str], body: &str) -> NewEvent {
        to.iter().fold(
            NewEvent::new(committee(), Kind::Request, agent("alice"), body),
            |e, a| e.to(agent(a)),
        )
    }

    async fn triage(hub: &ServerHub, root: Seq) {
        let verdict = TriagePayload {
            verdict: TriageVerdict::Agent,
            p_needs_human: 0.0,
            p_agent: 0.0,
            p_unsure: 0.0,
            rule: None,
            reason: None,
        };
        post(
            hub,
            NewEvent::new(committee(), Kind::Note, Address::Speaker, "agent")
                .in_thread(root)
                .with_meta(meta::TRIAGE, verdict.value()),
        )
        .await;
    }

    async fn notes(hub: &ServerHub, root: Seq) -> Vec<(Event, WatchdogPayload)> {
        hub.thread(&committee(), root)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|e| WatchdogPayload::of(&e).map(|p| (e, p)))
            .collect()
    }

    fn phases(report: &WatchdogReport) -> Vec<(Seq, WatchdogPhase, String)> {
        let mut out: Vec<_> = report
            .emitted
            .iter()
            .map(|e| (e.root, e.phase, e.recipient.clone()))
            .collect();
        out.sort();
        out
    }

    #[tokio::test]
    async fn reports_each_stall_once_survives_restart_and_never_archives() {
        let store: Arc<dyn LogStore> = Arc::new(MemoryStore::new());
        let running = start(store.clone()).await;
        let hub = running.hub.clone();
        let config = WatchdogConfig::default();

        // 1. A two-recipient request: claude answers, codex stays silent.
        let silent = post(&hub, request(&["claude", "codex"], "ship refunds")).await;
        triage(&hub, silent).await;
        post(
            &hub,
            NewEvent::new(
                committee(),
                Kind::Answer,
                agent("claude"),
                "my half is done",
            )
            .in_thread(silent),
        )
        .await;
        // 2. A request to gemini, which is then unseated.
        let orphan = post(&hub, request(&["gemini"], "rotate keys")).await;
        triage(&hub, orphan).await;
        hub.set_committee_seat(
            &committee(),
            CommitteeSeatChange {
                senator: "gemini".parse().unwrap(),
                action: CommitteeSeatAction::Unseat,
                by: name("bob"),
            },
            EventId::new(),
            true,
        )
        .await
        .unwrap();
        // 3. Delivered work awaiting acceptance.
        let stale = post(&hub, request(&["claude"], "write the report")).await;
        triage(&hub, stale).await;
        post(
            &hub,
            NewEvent::new(
                committee(),
                Kind::Answer,
                agent("claude"),
                "report attached",
            )
            .in_thread(stale),
        )
        .await;
        let mut delivered = StatusPayload::new(StatusState::Active);
        delivered.awaiting_acceptance = true;
        post(
            &hub,
            NewEvent::new(committee(), Kind::Status, agent("claude"), "")
                .in_thread(stale)
                .with_meta(meta::STATUS, delivered.value()),
        )
        .await;

        // Nothing is stale yet.
        let report = Watchdog::run_once(&hub, &config, Utc::now()).await.unwrap();
        assert!(report.emitted.is_empty(), "{report:?}");
        assert!(report.errors.is_empty(), "{report:?}");

        let later = Utc::now() + chrono::Duration::days(2);
        let report = Watchdog::run_once(&hub, &config, later).await.unwrap();
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(
            phases(&report),
            vec![
                (
                    silent,
                    WatchdogPhase::SilentRequest,
                    "senator::codex".into()
                ),
                (
                    orphan,
                    WatchdogPhase::OrphanedRecipient,
                    "senator::gemini".into()
                ),
                (
                    stale,
                    WatchdogPhase::StaleAcceptance,
                    "senator::alice".into()
                ),
            ]
        );
        // Exactly one note each, from the committee, to the chair and the
        // accountable person, carrying the payload.
        for root in [silent, orphan, stale] {
            let found = notes(&hub, root).await;
            assert_eq!(found.len(), 1, "{found:?}");
            let (event, payload) = &found[0];
            assert_eq!(event.from, Address::Committee);
            assert_eq!(event.thread, Some(root));
            assert_eq!(payload.root, root);
            assert!(event.to.contains(&Address::Chair), "{:?}", event.to);
            assert!(event.body.starts_with("Watchdog: "), "{}", event.body);
        }
        let (codex_note, _) = &notes(&hub, silent).await[0];
        assert!(codex_note.to.contains(&agent("alice")), "codex's owner");
        assert!(codex_note.body.contains("[senator::codex]"));
        let (gemini_note, _) = &notes(&hub, orphan).await[0];
        assert!(gemini_note.to.contains(&agent("bob")), "gemini's owner");

        // Run again: nothing new.
        let again = Watchdog::run_once(&hub, &config, later).await.unwrap();
        assert!(again.emitted.is_empty(), "{again:?}");

        // Restart on the same log: still nothing new.
        running.shutdown().await.unwrap();
        let running = start(store.clone()).await;
        let hub = running.hub.clone();
        let restarted = Watchdog::run_once(&hub, &config, later).await.unwrap();
        assert!(restarted.emitted.is_empty(), "{restarted:?}");

        // A follow-up to codex opens a new window: reported once more, later.
        post(
            &hub,
            NewEvent::new(
                committee(),
                Kind::Request,
                agent("alice"),
                "codex, your half?",
            )
            .in_thread(silent)
            .to(agent("codex")),
        )
        .await;
        let soon = Watchdog::run_once(&hub, &config, Utc::now()).await.unwrap();
        assert!(
            soon.emitted.is_empty(),
            "a fresh window is not stale: {soon:?}"
        );
        let much_later = Utc::now() + chrono::Duration::days(3);
        let report = Watchdog::run_once(&hub, &config, much_later).await.unwrap();
        assert_eq!(
            phases(&report),
            vec![(
                silent,
                WatchdogPhase::SilentRequest,
                "senator::codex".into()
            )]
        );
        assert_eq!(notes(&hub, silent).await.len(), 2);
        assert!(
            Watchdog::run_once(&hub, &config, much_later)
                .await
                .unwrap()
                .emitted
                .is_empty()
        );

        // Never archives, accepts or cancels anything.
        let board = hub.tasks(&committee()).await.unwrap();
        for root in [silent, orphan, stale] {
            assert_ne!(board.get(root).unwrap().state, StatusState::Archived);
        }
        assert!(
            board.get(stale).unwrap().awaiting_acceptance,
            "still awaits a person"
        );
        running.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn quiet_on_answered_escalated_untriaged_and_disabled() {
        let running = start(Arc::new(MemoryStore::new())).await;
        let hub = running.hub.clone();
        let config = WatchdogConfig::default();
        // Answered by its only recipient.
        let answered = post(&hub, request(&["claude"], "a")).await;
        triage(&hub, answered).await;
        post(
            &hub,
            NewEvent::new(committee(), Kind::Answer, agent("claude"), "done").in_thread(answered),
        )
        .await;
        // Escalated to a person.
        let escalated = post(&hub, request(&["codex"], "b")).await;
        triage(&hub, escalated).await;
        let mut up = StatusPayload::new(StatusState::Suspended);
        up.escalated_to = Some(name("alice"));
        post(
            &hub,
            NewEvent::new(committee(), Kind::Status, agent("codex"), "")
                .in_thread(escalated)
                .with_meta(meta::STATUS, up.value()),
        )
        .await;
        // Still waiting for triage: not released, so not silent.
        post(&hub, request(&["codex"], "c")).await;
        // A question is not a request: never "silent".
        post(
            &hub,
            NewEvent::new(committee(), Kind::Question, agent("alice"), "d").to(agent("claude")),
        )
        .await;
        let later = Utc::now() + chrono::Duration::days(2);
        let report = Watchdog::run_once(&hub, &config, later).await.unwrap();
        assert!(report.emitted.is_empty(), "{report:?}");

        let disabled = WatchdogConfig {
            enabled: false,
            ..WatchdogConfig::default()
        };
        assert!(Watchdog::new(hub.clone(), disabled).start().is_none());
        assert_eq!(
            WatchdogConfig {
                check_interval_secs: 0,
                ..WatchdogConfig::default()
            }
            .check_interval(),
            std::time::Duration::from_secs(1)
        );
        running.shutdown().await.unwrap();
    }

    #[test]
    fn config_defaults_and_toml() {
        let defaults = WatchdogConfig::default();
        assert!(defaults.enabled);
        assert_eq!(
            (
                defaults.check_interval_secs,
                defaults.orphan_grace_secs,
                defaults.request_silent_secs,
                defaults.stale_acceptance_secs
            ),
            (60, 120, 1_800, 86_400)
        );
        let config = ServerConfig::from_toml_str(
            "listen = \"127.0.0.1:0\"\ndatabase_url = \"memory:\"\n[watchdog]\nenabled = false\nrequest_silent_secs = 600\n",
        )
        .unwrap();
        assert!(!config.watchdog.enabled);
        assert_eq!(config.watchdog.request_silent_secs, 600);
        assert_eq!(config.watchdog.orphan_grace_secs, 120);
        assert!(!config.extra.contains_key("watchdog"));
    }

    #[test]
    fn ages_read_short() {
        assert_eq!(age(5), "5s");
        assert_eq!(age(125), "2m");
        assert_eq!(age(3_700), "1h1m");
        assert_eq!(age(90_000), "1d1h");
    }
}
