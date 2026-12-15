//! An in-memory [`Hub`] for the Speaker's tests. Appends never yield, which
//! is what lets the lag test overrun a small broadcast buffer on purpose.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use senate_core::{
    Appended, CommitteeId, Event, EventId, Hub, HubError, MirrorRef, Name, NewEvent, Roster,
    SenatorName, Seq,
};
use tokio::sync::broadcast;

#[derive(Default, Clone)]
struct StoredSeatPolicy {
    policy: Option<senate_core::CommitteeSeatPolicy>,
    updated_by: Option<Name>,
    seq: Option<Seq>,
}

#[derive(Default)]
struct State {
    logs: BTreeMap<CommitteeId, Vec<Event>>,
    cursors: HashMap<(CommitteeId, String), Seq>,
    mirrors: Vec<MirrorRef>,
    connected: HashSet<(CommitteeId, SenatorName)>,
    /// Seats on a committee with no connection now ([`MemoryHub::sit`]).
    seats: HashSet<(CommitteeId, SenatorName)>,
    roster: Roster,
    children: Vec<senate_core::ChildSenate>,
    aliases: senate_core::alias::CommitteeAliases,
    seat_duty_policy: senate_core::SeatDutyPolicy,
    senate_owners: Vec<Name>,
    seat_policies: BTreeMap<CommitteeId, StoredSeatPolicy>,
    last_ts: Option<DateTime<Utc>>,
    gets: usize,
    reads: usize,
    append_faults: HashMap<String, VecDeque<HubError>>,
    append_attempts: HashMap<String, usize>,
    registry: BTreeMap<String, serde_json::Value>,
    /// A registry write whose value's `state` is this lands, then fails: a
    /// crash right after a durable write, as the writer sees it.
    halt_after: Option<String>,
    /// The hub keeps no registry at all.
    no_registry: bool,
    /// Registry writes that still land before every later one fails
    /// (`None`: they all land).
    registry_puts_left: Option<usize>,
    /// Standing orders' pending intake matters, by committee and order.
    order_matters: BTreeMap<(CommitteeId, Name), Vec<String>>,
}

/// Each one is a fresh log with its own epoch, as a restarted `memory:`
/// server would be.
pub(crate) struct MemoryHub {
    state: Mutex<State>,
    tx: broadcast::Sender<Event>,
    epoch: String,
}

impl MemoryHub {
    pub(crate) fn new() -> Arc<Self> {
        Self::with_capacity(1024)
    }

    pub(crate) fn with_capacity(capacity: usize) -> Arc<Self> {
        let (tx, _) = broadcast::channel(capacity);
        Arc::new(Self {
            state: Mutex::new(State {
                roster: super::rig::roster(),
                ..State::default()
            }),
            tx,
            epoch: EventId::new().to_string(),
        })
    }

    pub(crate) fn epoch_now(&self) -> &str {
        &self.epoch
    }

    /// Point reads (`get`) and page reads (`read`) since the last reset.
    pub(crate) fn gets(&self) -> usize {
        self.lock().gets
    }

    pub(crate) fn reads(&self) -> usize {
        self.lock().reads
    }

    pub(crate) fn reset_counts(&self) {
        let mut state = self.lock();
        state.gets = 0;
        state.reads = 0;
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn events(&self, committee: &CommitteeId) -> Vec<Event> {
        self.lock().logs.get(committee).cloned().unwrap_or_default()
    }

    /// `agent`'s own connection, as its bridge's stream would make it.
    /// Seats it first, as the server does on first contact.
    pub(crate) fn connect(&self, committee: &CommitteeId, agent: &SenatorName) {
        let mut state = self.lock();
        let _ = state.roster.seat_again(agent.clone());
        state.connected.insert((committee.clone(), agent.clone()));
    }

    /// `agent` has a seat on `committee` and is not connected: it joined
    /// once, as the server keeps a seat (a presence, in any state) until it
    /// is unseated. Seats it in the Senate first, like [`Self::connect`].
    pub(crate) fn sit(&self, committee: &CommitteeId, agent: &SenatorName) {
        let mut state = self.lock();
        let _ = state.roster.seat_again(agent.clone());
        state.seats.insert((committee.clone(), agent.clone()));
    }

    /// Seat another agent in the Senate under `owner`, the person who runs
    /// it (its first contact), unconnected.
    pub(crate) fn seat(&self, agent: &SenatorName, owner: &str) {
        let owner = Name::new(owner).expect("handle");
        self.lock()
            .roster
            .seat(agent.clone(), &owner)
            .expect("seatable");
    }

    pub(crate) fn set_senate_owners(&self, owners: &[&str]) {
        self.lock().senate_owners = owners
            .iter()
            .map(|h| Name::new(*h).expect("handle"))
            .collect();
    }

    pub(crate) fn set_alias_on(&self, committee: &CommitteeId, alias: &str, primary: &str) {
        let alias: SenatorName = alias.parse().expect("alias");
        let primary: SenatorName = primary.parse().expect("primary");
        self.lock()
            .aliases
            .set(committee, alias, primary)
            .expect("alias");
    }

    /// What this Senate asks of its agent seats about a duty (`off` unless
    /// a test says so).
    pub(crate) fn set_seat_duty_policy(&self, policy: senate_core::SeatDutyPolicy) {
        self.lock().seat_duty_policy = policy;
    }

    /// Replace the roster, e.g. with one that has guests' people missing.
    pub(crate) fn set_roster(&self, roster: Roster) {
        self.lock().roster = roster;
    }

    /// Register the child Senate `name`, whose Speaker is `speaker` (a
    /// person here).
    pub(crate) fn add_child(&self, name: &str, speaker: &str) {
        self.lock().children.push(senate_core::ChildSenate::new(
            Name::new(name).expect("name"),
            speaker.parse().expect("senator"),
        ));
    }

    /// The child Senate `child` declares `seats` on `committee` (replacing
    /// what it declared there), which also marks it seen now.
    pub(crate) fn declare_seats(
        &self,
        child: &str,
        committee: &CommitteeId,
        seats: &[(&str, senate_core::PresenceState)],
    ) {
        let mut inner = self.lock();
        let child = inner
            .children
            .iter_mut()
            .find(|c| c.name.as_str() == child)
            .expect("a registered child Senate");
        child.seats.retain(|seat| seat.committee != *committee);
        child.seats.extend(
            seats
                .iter()
                .map(|(senator, presence)| senate_core::ChildSeat {
                    dir: None,
                    branch: None,
                    committee: committee.clone(),
                    senator: senator.parse().expect("senator"),
                    alias: None,
                    duty: None,
                    presence: *presence,
                    paused: false,
                }),
        );
        child.last_seen = Some(chrono::Utc::now());
    }

    pub(crate) fn pause_child_seat(&self, child: &str, committee: &CommitteeId, senator: &str) {
        self.lock()
            .children
            .iter_mut()
            .find(|c| c.name.as_str() == child)
            .unwrap()
            .seats
            .iter_mut()
            .find(|s| s.committee == *committee && s.senator.to_string() == senator)
            .unwrap()
            .paused = true;
    }

    /// The duty the seat `senator` of `child` declares on `committee`.
    pub(crate) fn declare_duty(
        &self,
        child: &str,
        committee: &CommitteeId,
        senator: &str,
        duty: &str,
    ) {
        let senator: SenatorName = senator.parse().expect("senator");
        let mut inner = self.lock();
        inner
            .children
            .iter_mut()
            .find(|c| c.name.as_str() == child)
            .expect("a registered child Senate")
            .seats
            .iter_mut()
            .find(|seat| seat.committee == *committee && seat.senator == senator)
            .expect("a declared seat")
            .duty = Some(duty.to_owned());
    }

    /// The alias the seat `senator` of `child` declares on `committee`.
    pub(crate) fn declare_alias(
        &self,
        child: &str,
        committee: &CommitteeId,
        senator: &str,
        alias: &str,
    ) {
        let senator: SenatorName = senator.parse().expect("senator");
        let mut inner = self.lock();
        inner
            .children
            .iter_mut()
            .find(|c| c.name.as_str() == child)
            .expect("a registered child Senate")
            .seats
            .iter_mut()
            .find(|seat| seat.committee == *committee && seat.senator == senator)
            .expect("a declared seat")
            .alias = Some(alias.parse().expect("alias"));
    }

    /// Give the agent `primary` here the alias `alias` on `committee`.
    pub(crate) fn set_alias(&self, committee: &CommitteeId, alias: &str, primary: &str) {
        self.lock()
            .aliases
            .set(
                committee,
                alias.parse().expect("alias"),
                primary.parse().expect("primary"),
            )
            .expect("a free alias");
    }

    /// When the child Senate `child` last declared its seats.
    pub(crate) fn child_seen(&self, child: &str, seen: Option<chrono::DateTime<chrono::Utc>>) {
        let mut inner = self.lock();
        inner
            .children
            .iter_mut()
            .find(|c| c.name.as_str() == child)
            .expect("a registered child Senate")
            .last_seen = seen;
    }

    pub(crate) fn disconnect(&self, committee: &CommitteeId, agent: &SenatorName) {
        self.lock()
            .connected
            .remove(&(committee.clone(), agent.clone()));
    }

    pub(crate) fn fail_append(&self, body: &str, error: HubError) {
        self.lock()
            .append_faults
            .entry(body.to_owned())
            .or_default()
            .push_back(error);
    }

    pub(crate) fn append_attempts(&self, body: &str) -> usize {
        self.lock()
            .append_attempts
            .get(body)
            .copied()
            .unwrap_or_default()
    }

    /// The registry as it stands: what a restarted Speaker finds.
    pub(crate) fn registry_entries(&self, prefix: &str) -> Vec<(String, serde_json::Value)> {
        self.lock()
            .registry
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Replace one registry entry, as a crash would have left it.
    pub(crate) fn set_registry(&self, key: &str, value: serde_json::Value) {
        self.lock().registry.insert(key.to_owned(), value);
    }

    /// A hub that keeps no registry: reads and writes are unavailable.
    pub(crate) fn drop_registry(&self) {
        self.lock().no_registry = true;
    }

    /// The next `landing` registry writes land; every one after them fails
    /// and stores nothing (`None`: they all land again).
    pub(crate) fn fail_registry_puts_after(&self, landing: Option<usize>) {
        self.lock().registry_puts_left = landing;
    }

    /// The next registry write whose `state` field is `state` is stored and
    /// then reported as failed, once.
    pub(crate) fn halt_after_registry_state(&self, state: &str) {
        self.lock().halt_after = Some(state.to_owned());
    }

    /// Queue intake `matters` on `order`, as deliveries would.
    pub(crate) fn queue_matters(&self, committee: &CommitteeId, order: &str, matters: &[&str]) {
        self.lock()
            .order_matters
            .entry((committee.clone(), Name::new(order).expect("order name")))
            .or_default()
            .extend(matters.iter().map(|m| (*m).to_owned()));
    }

    /// The committee's governance, folded from its log.
    fn governance(&self, committee: &CommitteeId) -> senate_core::GovernanceFold {
        let mut fold = senate_core::GovernanceFold::new();
        for event in self.events(committee) {
            fold.observe(&event);
        }
        fold
    }

    /// The server's check: `actor` is a person on the roster.
    fn require_person(&self, actor: &Name) -> Result<(), HubError> {
        if self
            .lock()
            .roster
            .principal(actor)
            .is_some_and(|p| p.kind.is_person())
        {
            Ok(())
        } else {
            Err(HubError::Rejected(format!("{actor} is not a person")))
        }
    }

    /// On `office`, a Senate owner alone; elsewhere whoever governs.
    async fn may_enact(&self, actor: &Name, committee: &CommitteeId) -> Result<bool, HubError> {
        if committee.as_str() == senate_core::api::OFFICE_COMMITTEE {
            return Ok(self.lock().senate_owners.contains(actor));
        }
        self.may_govern_committee(actor, committee).await
    }

    pub(crate) fn forget_mirror(&self, committee: &CommitteeId, seq: Seq) {
        self.lock()
            .mirrors
            .retain(|m| !(&m.committee == committee && m.seq == seq));
    }
}

#[async_trait]
impl Hub for MemoryHub {
    async fn append(&self, event: NewEvent) -> Result<Appended, HubError> {
        let stored = {
            let mut state = self.lock();
            *state.append_attempts.entry(event.body.clone()).or_default() += 1;
            if let Some(error) = state
                .append_faults
                .get_mut(&event.body)
                .and_then(VecDeque::pop_front)
            {
                return Err(error);
            }
            if let Some(existing) = state
                .logs
                .get(&event.committee)
                .and_then(|log| log.iter().find(|e| e.id == event.id))
            {
                return Ok(Appended {
                    event: existing.clone(),
                    duplicate: true,
                });
            }
            let mut ts = Utc::now();
            if let Some(last) = state.last_ts
                && ts <= last
            {
                ts = last + chrono::Duration::microseconds(1);
            }
            state.last_ts = Some(ts);
            let log = state.logs.entry(event.committee.clone()).or_default();
            let stored = event.into_event(Seq(log.len() as u64 + 1), ts);
            log.push(stored.clone());
            stored
        };
        // No receivers is fine: nothing is listening yet.
        let _ = self.tx.send(stored.clone());
        Ok(Appended {
            event: stored,
            duplicate: false,
        })
    }

    async fn read(
        &self,
        committee: &CommitteeId,
        after: Seq,
        limit: usize,
    ) -> Result<Vec<Event>, HubError> {
        let mut state = self.lock();
        state.reads += 1;
        Ok(state
            .logs
            .get(committee)
            .map(|log| {
                log.iter()
                    .filter(|e| e.seq > after)
                    .take(limit)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn get(&self, committee: &CommitteeId, seq: Seq) -> Result<Option<Event>, HubError> {
        let mut state = self.lock();
        state.gets += 1;
        Ok(state
            .logs
            .get(committee)
            .and_then(|log| log.iter().find(|e| e.seq == seq).cloned()))
    }

    fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }

    async fn committees(&self) -> Result<Vec<CommitteeId>, HubError> {
        Ok(self.lock().logs.keys().cloned().collect())
    }

    async fn roster(&self) -> Result<Roster, HubError> {
        Ok(self.lock().roster.clone())
    }

    async fn children(&self) -> Result<Vec<senate_core::ChildSenate>, HubError> {
        Ok(self.lock().children.clone())
    }

    async fn aliases(&self) -> Result<senate_core::alias::CommitteeAliases, HubError> {
        Ok(self.lock().aliases.clone())
    }

    fn seat_duty_policy(&self) -> senate_core::SeatDutyPolicy {
        self.lock().seat_duty_policy
    }

    /// The agents with a seat on `committee`, in roster order, like the
    /// server: connected there, with a presence there, or seated there
    /// ([`MemoryHub::sit`]), and not unseated since by the log.
    async fn committee_agents(
        &self,
        committee: &CommitteeId,
    ) -> Result<Vec<SenatorName>, HubError> {
        let present: HashSet<SenatorName> = self
            .presence(committee)
            .await?
            .agents
            .into_iter()
            .map(|p| p.agent)
            .collect();
        let state = self.lock();
        let mut changes = senate_core::CommitteeSeats::default();
        for event in state.logs.get(committee).into_iter().flatten() {
            if let Some(change) = senate_core::CommitteeSeatChange::of(event) {
                changes.apply(&change, event.seq);
            }
        }
        Ok(state
            .roster
            .agents()
            .into_iter()
            .filter(|a| {
                let seat = (committee.clone(), a.clone());
                !changes.is_unseated(a)
                    && (present.contains(a)
                        || state.connected.contains(&seat)
                        || state.seats.contains(&seat))
            })
            .collect())
    }

    async fn is_agent_connected(&self, committee: &CommitteeId, agent: &SenatorName) -> bool {
        self.lock()
            .connected
            .contains(&(committee.clone(), agent.clone()))
    }

    async fn cursor(&self, committee: &CommitteeId, name: &str) -> Result<Seq, HubError> {
        Ok(self
            .lock()
            .cursors
            .get(&(committee.clone(), name.to_owned()))
            .copied()
            .unwrap_or_default())
    }

    async fn set_cursor(
        &self,
        committee: &CommitteeId,
        name: &str,
        seq: Seq,
    ) -> Result<(), HubError> {
        self.lock()
            .cursors
            .insert((committee.clone(), name.to_owned()), seq);
        Ok(())
    }

    async fn epoch(&self) -> Result<String, HubError> {
        Ok(self.epoch.clone())
    }

    async fn registry(&self, prefix: &str) -> Result<Vec<(String, serde_json::Value)>, HubError> {
        if self.lock().no_registry {
            return Err(HubError::Unavailable("this hub keeps no registry".into()));
        }
        Ok(self.registry_entries(prefix))
    }

    async fn put_registry(
        &self,
        key: &str,
        value: Option<serde_json::Value>,
    ) -> Result<(), HubError> {
        let mut state = self.lock();
        if state.no_registry {
            return Err(HubError::Unavailable("this hub keeps no registry".into()));
        }
        match &mut state.registry_puts_left {
            Some(0) => {
                return Err(HubError::Unavailable("the registry write failed".into()));
            }
            Some(left) => *left -= 1,
            None => {}
        }
        let halt = match &value {
            Some(value) => {
                let halt = state.halt_after.as_deref().is_some_and(|wanted| {
                    value.get("state").and_then(serde_json::Value::as_str) == Some(wanted)
                });
                state.registry.insert(key.to_owned(), value.clone());
                halt
            }
            None => {
                state.registry.remove(key);
                false
            }
        };
        if halt {
            state.halt_after = None;
            return Err(HubError::Unavailable(
                "halted after a registry write".into(),
            ));
        }
        Ok(())
    }

    async fn put_mirror(&self, mirror: MirrorRef) -> Result<(), HubError> {
        let mut state = self.lock();
        let exists = state.mirrors.iter().any(|m| {
            m.committee == mirror.committee
                && m.seq == mirror.seq
                && m.platform == mirror.platform
                && m.target == mirror.target
        });
        if !exists {
            state.mirrors.push(mirror);
        }
        Ok(())
    }

    async fn mirrors_of_seq(
        &self,
        committee: &CommitteeId,
        seq: Seq,
        platform: &str,
    ) -> Result<Vec<MirrorRef>, HubError> {
        Ok(self
            .lock()
            .mirrors
            .iter()
            .filter(|m| &m.committee == committee && m.seq == seq && m.platform == platform)
            .cloned()
            .collect())
    }

    async fn mirror_of_message(
        &self,
        platform: &str,
        message_ref: &str,
    ) -> Result<Option<MirrorRef>, HubError> {
        Ok(self
            .lock()
            .mirrors
            .iter()
            .filter(|m| m.platform == platform && m.message_ref == message_ref)
            .min_by_key(|m| m.seq)
            .cloned())
    }

    /// The server's rules ([`senate_core::reassign_transition`]) over the
    /// presence folded from the log.
    async fn reassign(
        &self,
        committee: &CommitteeId,
        agent: &SenatorName,
        new_owner: &SenatorName,
        by: &Name,
    ) -> Result<Option<Event>, HubError> {
        let page = self.presence(committee).await?;
        let people = self.lock().roster.people();
        let payload = senate_core::reassign_transition(
            &page.agents,
            &people,
            page.head,
            agent,
            new_owner,
            Utc::now(),
        )
        .map_err(HubError::from)?;
        let Some(payload) = payload else {
            return Ok(None);
        };
        let appended = self
            .append(senate_core::reassign_event(committee.clone(), &payload, by))
            .await?;
        Ok(Some(appended.event))
    }

    async fn set_committee_seat(
        &self,
        committee: &CommitteeId,
        change: senate_core::CommitteeSeatChange,
        id: EventId,
        keep_alias: bool,
    ) -> Result<senate_core::api::CommitteeSeatInfo, HubError> {
        let appended = self.append(change.event(committee.clone(), id)).await?;
        let mut removed_aliases = Vec::new();
        if change.action == senate_core::CommitteeSeatAction::Unseat {
            let mut state = self.lock();
            state
                .connected
                .remove(&(committee.clone(), change.senator.clone()));
            state
                .seats
                .remove(&(committee.clone(), change.senator.clone()));
            if !keep_alias {
                let aliases: Vec<SenatorName> = state
                    .aliases
                    .iter()
                    .filter(|q| &q.committee == committee && q.primary == change.senator)
                    .map(|q| q.alias)
                    .collect();
                for alias in &aliases {
                    state.aliases.remove(committee, alias);
                }
                removed_aliases = aliases;
            }
        }
        Ok(senate_core::api::CommitteeSeatInfo {
            committee: committee.clone(),
            senator: change.senator,
            action: change.action,
            seq: appended.event.seq,
            duplicate: appended.duplicate,
            removed_aliases,
        })
    }

    async fn committee_seat_policy(
        &self,
        committee: &CommitteeId,
    ) -> Result<senate_core::api::CommitteeSeatPolicyInfo, HubError> {
        let state = self.lock();
        let stored = state
            .seat_policies
            .get(committee)
            .cloned()
            .unwrap_or_default();
        let effective = stored.policy.clone().unwrap_or_default();
        Ok(senate_core::api::CommitteeSeatPolicyInfo {
            committee: committee.clone(),
            effective,
            override_policy: stored.policy,
            default_policy: senate_core::CommitteeSeatPolicy::default(),
            updated_by: stored.updated_by,
            seq: stored.seq,
        })
    }

    async fn set_committee_seat_policy(
        &self,
        committee: &CommitteeId,
        change: senate_core::CommitteeSeatPolicyChange,
        id: EventId,
    ) -> Result<senate_core::api::CommitteeSeatPolicyInfo, HubError> {
        let normalized = change.policy.as_ref().map(|p| p.normalized());
        let appended = self
            .append(change.event(committee.clone(), id, String::new()))
            .await?;
        {
            let mut state = self.lock();
            state.seat_policies.insert(
                committee.clone(),
                StoredSeatPolicy {
                    policy: normalized,
                    updated_by: Some(change.by.clone()),
                    seq: Some(appended.event.seq),
                },
            );
        }
        self.committee_seat_policy(committee).await
    }

    async fn set_external_bot_seat(
        &self,
        committee: &CommitteeId,
        change: senate_core::ExternalBotSeatChange,
        id: EventId,
    ) -> Result<senate_core::api::ExternalBotSeatInfo, HubError> {
        if !self.may_govern_committee(change.by(), committee).await? {
            return Err(HubError::Rejected("not a committee owner".into()));
        }
        let change = match change {
            senate_core::ExternalBotSeatChange::Register(seat) => {
                let mut seat = seat
                    .normalized()
                    .map_err(|e| HubError::Rejected(e.to_string()))?;
                let fold = self.external_bot_seats(committee).await?;
                seat.generation = fold.next_generation(&seat.platform, &seat.bot_id);
                senate_core::ExternalBotSeatChange::Register(seat)
            }
            unseat => unseat,
        };
        let appended = self
            .append(change.event(committee.clone(), id, String::new()))
            .await?;
        Ok(senate_core::api::ExternalBotSeatInfo {
            committee: committee.clone(),
            change: senate_core::ExternalBotSeatChange::of(&appended.event).unwrap_or(change),
            seq: appended.event.seq,
            duplicate: appended.duplicate,
        })
    }

    async fn proposals(
        &self,
        committee: &CommitteeId,
        state: senate_core::api::ProposalStateFilter,
    ) -> Result<senate_core::api::ProposalsPage, HubError> {
        use senate_core::api::ProposalStateFilter as F;
        let fold = self.governance(committee);
        let proposals = fold
            .proposals()
            .all()
            .rev()
            .filter(|p| match state {
                F::All => true,
                F::Open => p.state == senate_core::ProposalState::Open,
                F::Approved => p.state == senate_core::ProposalState::Approved,
                F::Rejected => p.state == senate_core::ProposalState::Rejected,
            })
            .map(senate_core::ProposalRecord::summary)
            .collect();
        Ok(senate_core::api::ProposalsPage {
            committee: committee.clone(),
            head: fold.head(),
            proposals,
        })
    }

    async fn proposal(
        &self,
        committee: &CommitteeId,
        root_seq: Seq,
    ) -> Result<Option<senate_core::api::ProposalDetail>, HubError> {
        Ok(self
            .governance(committee)
            .proposals()
            .get(root_seq)
            .cloned())
    }

    async fn resolve_proposal(
        &self,
        actor: &Name,
        committee: &CommitteeId,
        root_seq: Seq,
        req: senate_core::api::ResolveProposalRequest,
    ) -> Result<senate_core::api::ResolveProposalResponse, HubError> {
        use senate_core::{Address, Kind, ProposalEffect, ProposalVote, meta};
        self.require_person(actor)?;
        let fold = self.governance(committee);
        let p = fold
            .proposals()
            .get(root_seq)
            .cloned()
            .ok_or_else(|| HubError::NotFound(format!("no proposal {root_seq}")))?;
        if p.legacy || p.state.is_terminal() {
            return Err(HubError::Rejected(format!("proposal {root_seq} is closed")));
        }
        if p.revision != req.expected_revision {
            return Err(HubError::Rejected(format!(
                "proposal #{root_seq} is at revision {}",
                p.revision
            )));
        }
        let may = match &p.effect {
            ProposalEffect::Decision => true,
            _ => self.may_enact(actor, committee).await?,
        };
        if !may {
            return Err(HubError::Rejected(format!("{actor} may not resolve it")));
        }
        let by = Address::senior(actor);
        let revision = req.expected_revision;
        let mut dispatch = None;
        let event = match req.action {
            senate_core::api::ProposalAction::Reject { reason } => NewEvent::new(
                committee.clone(),
                Kind::Note,
                by,
                format!("Rejected #{root_seq}"),
            )
            .with_meta(
                meta::PROPOSAL_VOTE,
                ProposalVote::Rejected {
                    by: actor.clone(),
                    revision,
                    reason,
                }
                .value(),
            ),
            senate_core::api::ProposalAction::Approve => {
                let vote = ProposalVote::Approved {
                    by: actor.clone(),
                    revision,
                }
                .value();
                match &p.effect {
                    ProposalEffect::Decision => {
                        NewEvent::new(committee.clone(), Kind::Decision, by, p.resolution.clone())
                            .with_meta(meta::PROPOSAL_VOTE, vote)
                    }
                    ProposalEffect::Agenda { spec } => {
                        let record = senate_core::AgendaRecord::new(
                            spec.clone(),
                            actor.clone(),
                            Some(root_seq),
                        );
                        NewEvent::new(committee.clone(), Kind::Note, by, "agenda")
                            .with_meta(meta::AGENDA, record.value())
                            .with_meta(meta::PROPOSAL_VOTE, vote)
                    }
                    ProposalEffect::StandingOrder { spec } => {
                        let record = senate_core::StandingOrderRecord {
                            spec: spec.clone(),
                            revision: fold.orders().next_revision(&spec.name),
                            approved_by: actor.clone(),
                            proposal: root_seq,
                            state_changed_by: None,
                            seq: Seq::ZERO,
                            updated_at: DateTime::default(),
                        };
                        NewEvent::new(committee.clone(), Kind::Note, by, "enacted")
                            .with_meta(meta::STANDING_ORDER, record.value())
                            .with_meta(meta::PROPOSAL_VOTE, vote)
                    }
                    ProposalEffect::Action { spec } => {
                        dispatch =
                            senate_core::ActionDispatchPayload::for_proposal(&p, actor.clone());
                        NewEvent::new(
                            committee.clone(),
                            Kind::Note,
                            by,
                            format!(
                                "Approved action proposal #{root_seq}\n\n{}",
                                spec.render_canonical()
                            ),
                        )
                        .with_meta(meta::PROPOSAL_VOTE, vote)
                    }
                }
            }
        };
        let appended = self.append(event.in_thread(root_seq)).await?;
        let dispatch_seq = match dispatch {
            Some(dispatch) => Some(
                self.append(dispatch.event(committee.clone()))
                    .await?
                    .event
                    .seq,
            ),
            None => None,
        };
        let proposal = self
            .governance(committee)
            .proposals()
            .get(root_seq)
            .cloned()
            .ok_or_else(|| HubError::NotFound("gone".into()))?;
        Ok(senate_core::api::ResolveProposalResponse {
            event_seq: appended.event.seq,
            proposal,
            dispatch_seq,
        })
    }

    async fn agendas(
        &self,
        committee: &CommitteeId,
    ) -> Result<senate_core::api::AgendasPage, HubError> {
        Ok(senate_core::api::AgendasPage {
            committee: committee.clone(),
            agendas: self
                .governance(committee)
                .agendas()
                .all()
                .into_iter()
                .cloned()
                .collect(),
        })
    }

    async fn put_agenda(
        &self,
        actor: &Name,
        committee: &CommitteeId,
        name: &Name,
        req: senate_core::api::PutAgendaRequest,
    ) -> Result<senate_core::AgendaRecord, HubError> {
        self.require_person(actor)?;
        if !self.may_enact(actor, committee).await? {
            return Err(HubError::Rejected(format!(
                "{actor} may not set agendas on {committee}"
            )));
        }
        let spec = senate_core::AgendaSpec {
            name: name.clone(),
            title: req.title,
            state: req.state,
            body: req.body,
        };
        spec.validate().map_err(HubError::Rejected)?;
        let record = senate_core::AgendaRecord::new(spec, actor.clone(), None);
        let appended = self
            .append(
                NewEvent::new(
                    committee.clone(),
                    senate_core::Kind::Note,
                    senate_core::Address::senior(actor),
                    format!("Agenda {name}"),
                )
                .with_meta(senate_core::meta::AGENDA, record.value()),
            )
            .await?;
        senate_core::AgendaRecord::of(&appended.event)
            .ok_or_else(|| HubError::Rejected("unreadable".into()))
    }

    async fn orders(
        &self,
        committee: &CommitteeId,
    ) -> Result<senate_core::api::OrdersPage, HubError> {
        let fold = self.governance(committee);
        let state = self.lock();
        let orders = fold
            .orders()
            .all()
            .map(|order| {
                let pending = state
                    .order_matters
                    .get(&(committee.clone(), order.spec.name.clone()))
                    .cloned()
                    .unwrap_or_default();
                senate_core::api::OrderView {
                    order: order.clone(),
                    active_run: None,
                    last_run_at: None,
                    last_outcome: None,
                    next_tick: None,
                    pending: pending.len(),
                    pending_matters: pending,
                    rejections: Vec::new(),
                }
            })
            .collect();
        Ok(senate_core::api::OrdersPage {
            committee: committee.clone(),
            orders,
        })
    }

    async fn run_order(
        &self,
        actor: &Name,
        committee: &CommitteeId,
        name: &Name,
        _req: senate_core::api::RunOrderRequest,
    ) -> Result<senate_core::api::RunOrderResponse, HubError> {
        use senate_core::{OrderRunDispatch, OrderRunPayload, RunTrigger};
        self.require_person(actor)?;
        let order = self
            .governance(committee)
            .orders()
            .get(name)
            .cloned()
            .ok_or_else(|| HubError::NotFound(format!("no standing order {name}")))?;
        if order.spec.state == senate_core::OrderState::Revoked {
            return Err(HubError::Rejected(format!(
                "standing order {name} is revoked"
            )));
        }
        let matters = self
            .lock()
            .order_matters
            .get(&(committee.clone(), name.clone()))
            .cloned()
            .unwrap_or_default();
        let event = NewEvent::new(
            committee.clone(),
            senate_core::Kind::Request,
            senate_core::standing_order::order_sender(name),
            order.spec.prompt.clone(),
        );
        let payload = OrderRunPayload::Dispatched(OrderRunDispatch {
            run_id: event.id.clone(),
            order: name.clone(),
            order_rev: order.revision,
            proposal: order.proposal,
            trigger: RunTrigger::Manual {
                person: actor.clone(),
            },
            scope: order.spec.scope.clone(),
            matters: matters.clone(),
            rejections: Vec::new(),
        });
        let run_id = event.id.clone();
        let appended = self
            .append(event.with_meta(senate_core::meta::ORDER_RUN, payload.value()))
            .await?;
        Ok(senate_core::api::RunOrderResponse {
            run_id,
            run_seq: appended.event.seq,
            matters,
        })
    }

    async fn put_order_state(
        &self,
        actor: &Name,
        committee: &CommitteeId,
        name: &Name,
        change: senate_core::api::OrderStateChange,
    ) -> Result<senate_core::StandingOrderRecord, HubError> {
        use senate_core::OrderState;
        use senate_core::api::OrderStateChange;
        self.require_person(actor)?;
        if !self.may_enact(actor, committee).await? {
            return Err(HubError::Rejected(format!(
                "{actor} may not change standing orders on {committee}"
            )));
        }
        let current = self
            .governance(committee)
            .orders()
            .get(name)
            .cloned()
            .ok_or_else(|| HubError::NotFound(format!("no standing order {name}")))?;
        if current.spec.state == OrderState::Revoked {
            return Err(HubError::Rejected(format!(
                "standing order {name} is revoked"
            )));
        }
        let mut record = current.clone();
        record.spec.state = match change {
            OrderStateChange::Pause => OrderState::Paused,
            OrderStateChange::Resume => OrderState::Active,
            OrderStateChange::Revoke => OrderState::Revoked,
        };
        record.state_changed_by = Some(actor.clone());
        let appended = self
            .append(
                NewEvent::new(
                    committee.clone(),
                    senate_core::Kind::Note,
                    senate_core::Address::senior(actor),
                    format!("Standing order {name}"),
                )
                .in_thread(current.proposal)
                .with_meta(senate_core::meta::STANDING_ORDER, record.value()),
            )
            .await?;
        senate_core::StandingOrderRecord::of(&appended.event)
            .ok_or_else(|| HubError::Rejected("unreadable".into()))
    }

    async fn order_matters(
        &self,
        committee: &CommitteeId,
        name: &Name,
    ) -> Result<senate_core::api::PendingMattersPage, HubError> {
        let now = Utc::now();
        let matters = self
            .lock()
            .order_matters
            .get(&(committee.clone(), name.clone()))
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|matter| senate_core::api::PendingMatterView {
                id: matter.clone(),
                body: format!("about {matter}"),
                matter,
                generation: 1,
                received_at: now,
                updated_at: now,
                in_run: false,
            })
            .collect();
        Ok(senate_core::api::PendingMattersPage {
            committee: committee.clone(),
            order: name.clone(),
            matters,
        })
    }

    async fn delete_order_matter(
        &self,
        actor: &Name,
        committee: &CommitteeId,
        name: &Name,
        matter: &str,
    ) -> Result<bool, HubError> {
        self.require_person(actor)?;
        let mut state = self.lock();
        let Some(pending) = state
            .order_matters
            .get_mut(&(committee.clone(), name.clone()))
        else {
            return Ok(false);
        };
        let before = pending.len();
        pending.retain(|m| m != matter);
        Ok(pending.len() != before)
    }

    async fn may_govern_committee(
        &self,
        person: &Name,
        committee: &CommitteeId,
    ) -> Result<bool, HubError> {
        let state = self.lock();
        if state.senate_owners.contains(person) {
            return Ok(true);
        }
        Ok(state
            .seat_policies
            .get(committee)
            .and_then(|s| s.policy.as_ref())
            .is_some_and(|p| p.is_owner(person)))
    }
}
