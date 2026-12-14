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
