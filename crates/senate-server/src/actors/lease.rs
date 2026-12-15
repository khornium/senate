//! Leases: the presence state machine of one committee, kept
//! by its [`CommitteeActor`](super::committee::CommitteeActor).
//!
//! Each agent's *activity* is the later of its bridge's last heartbeat and
//! the opening of its newest open stream ([`Presence::last_activity`]). From
//! how long it has been quiet:
//!
//! - quiet < `disconnected` → `online` (from any state: a heartbeat brings an
//!   agent back);
//! - `online` and quiet ≥ `disconnected` → `disconnected`;
//! - `online` / `disconnected` and quiet ≥ `lease` → `absent`;
//! - `taken_over` comes only from [`Leases::take_over`] (the Speaker), from
//!   `disconnected` or `absent`;
//! - `reassigned` comes only from [`Leases::reassign`] (the Speaker, for a
//!   person who confirmed it), from any state, and stands until the same
//!   call hands the work back (`online`): activity does not end it.
//!
//! [`Leases::decide`] says which transition is due and [`Leases::apply`]
//! records it once the `presence` event is committed, so a failed append is
//! simply decided again on the next tick.
//!
//! An agent's *first* `online` is not written: every bridge that connects
//! would otherwise add an event, and "online" is what an agent is until it
//! is not. The server holds that state ([`AgentPresence::seq`] is `None`);
//! the first event an agent gets is its first `disconnected`, and `online`
//! is written when it comes back from being away.
//!
//! # Restarts
//!
//! A new writer [`restore`](Leases::restore)s each agent from the stored
//! facts and the clock now: the later of its last logged contact
//! ([`AgentPresence::last_seen`]) and its last stored heartbeat is when it was
//! last heard, and the time the server was down counts as quiet like any
//! other. The state machine then runs as usual (the writer decides once at
//! start-up, not a tick later), so an agent last heard longer ago than
//! `disconnected` is written `disconnected`, and longer ago than `lease`
//! `absent`. Such a transition is dated to the moment it fell due (last
//! contact plus the threshold), not to the restart, so its derived event id
//! is the same however often the writer restarts and it is stored once. An
//! agent heard within `disconnected` stays `online` and nothing is written.
//! An agent online but never written is restored the same way
//! ([`Leases::restore_unlogged`]), from the store's record of its last
//! heartbeat.
//!
//! [`Presence::last_activity`]: super::presence::Presence::last_activity

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use senate_core::{AgentPresence, PresenceBoard, PresencePayload, PresenceState, SenatorName, Seq};

/// The two thresholds, from the server config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LeaseTiming {
    pub disconnected: Duration,
    pub lease: Duration,
}

impl LeaseTiming {
    /// How often a committee's writer re-evaluates its leases: a quarter of
    /// the shorter threshold, between 50 ms and 15 s.
    pub(crate) fn tick(&self) -> Duration {
        (self.disconnected / 4).clamp(Duration::from_millis(50), Duration::from_secs(15))
    }
}

#[derive(Debug, Clone)]
struct Agent {
    /// `None` until the first transition is committed.
    state: Option<PresenceState>,
    since: DateTime<Utc>,
    since_seq: Seq,
    seq: Option<Seq>,
    /// Latest activity, observed or restored.
    last_seen: Option<Instant>,
    last_seen_wall: Option<DateTime<Utc>>,
    cursor: Option<Seq>,
    new_owner: Option<SenatorName>,
    /// Restored from stored facts, with no activity seen since: a due
    /// transition is dated to when it fell due, so it has the same event id
    /// on every restart.
    restored: bool,
    /// When its bridge said it left (no session bound any more), with no
    /// activity seen since: quiet from then on, whatever the threshold.
    left: Option<Instant>,
    /// It left paused (`senate session stop`), with no activity since:
    /// it goes `absent` with `paused` at once.
    pausing: bool,
    /// The committed state carries `paused`.
    paused: bool,
    /// What its bridge last said about waking it
    /// ([`PresencePayload::hosted`]); stamped on what is written for it.
    hosted: Option<bool>,
    dir: Option<String>,
    branch: Option<String>,
}

impl Agent {
    fn new(wall: DateTime<Utc>) -> Self {
        Self {
            state: None,
            since: wall,
            since_seq: Seq::ZERO,
            seq: None,
            last_seen: None,
            last_seen_wall: None,
            cursor: None,
            new_owner: None,
            restored: false,
            left: None,
            pausing: false,
            paused: false,
            dir: None,
            branch: None,
            hosted: None,
        }
    }
}

pub(crate) struct Leases {
    timing: LeaseTiming,
    agents: BTreeMap<SenatorName, Agent>,
}

/// The monotonic instant of the wall time `at`, as of `now`. A time before
/// the monotonic clock's origin (a host booted since) is as old as it can be
/// said to be.
fn ago(now: Instant, wall: DateTime<Utc>, at: DateTime<Utc>) -> Instant {
    let quiet = (wall - at).to_std().unwrap_or_default();
    now.checked_sub(quiet).unwrap_or(now)
}

fn lag(head: Seq, cursor: Option<Seq>) -> Option<u64> {
    cursor.map(|c| head.0.saturating_sub(c.0))
}

impl Leases {
    pub(crate) fn new(timing: LeaseTiming) -> Self {
        Self {
            timing,
            agents: BTreeMap::new(),
        }
    }

    pub(crate) fn timing(&self) -> LeaseTiming {
        self.timing
    }

    /// Take over the log's latest state per agent, at `now` (see the module
    /// docs on restarts). `beats` are the agents' last stored heartbeats.
    pub(crate) fn restore(
        &mut self,
        board: &PresenceBoard,
        beats: &BTreeMap<SenatorName, DateTime<Utc>>,
        now: Instant,
        wall: DateTime<Utc>,
    ) {
        for p in board.agents() {
            let heard = match p.state {
                PresenceState::Online | PresenceState::Disconnected => {
                    let logged = p.last_seen.unwrap_or(p.since);
                    Some(beats.get(&p.agent).map_or(logged, |b| logged.max(*b)))
                }
                // Only activity moves these.
                PresenceState::Absent | PresenceState::TakenOver | PresenceState::Reassigned => {
                    None
                }
            };
            self.agents.insert(
                p.agent.clone(),
                Agent {
                    state: Some(p.state),
                    since: p.since,
                    since_seq: p.since_seq,
                    seq: p.seq,
                    last_seen: heard.map(|at| ago(now, wall, at)),
                    last_seen_wall: heard.or(p.last_seen),
                    cursor: p.cursor,
                    new_owner: p.new_owner.clone(),
                    restored: heard.is_some(),
                    left: None,
                    pausing: p.paused,
                    paused: p.paused,
                    dir: p.dir.clone(),
                    branch: p.branch.clone(),
                    hosted: p.hosted,
                },
            );
        }
    }

    /// An agent with no logged presence whose bridge last heartbeated at
    /// `last_beat` (before a restart): online, unwritten, quiet since then.
    pub(crate) fn restore_unlogged(
        &mut self,
        agent: &SenatorName,
        cursor: Seq,
        last_beat: DateTime<Utc>,
        now: Instant,
        wall: DateTime<Utc>,
    ) {
        if self.agents.contains_key(agent) {
            return;
        }
        let mut entry = Agent::new(wall);
        entry.state = Some(PresenceState::Online);
        entry.last_seen = Some(ago(now, wall, last_beat));
        entry.last_seen_wall = Some(last_beat);
        entry.cursor = Some(cursor);
        entry.restored = true;
        self.agents.insert(agent.clone(), entry);
    }

    /// Agents the machine knows.
    pub(crate) fn agents(&self) -> impl Iterator<Item = &SenatorName> {
        self.agents.keys()
    }

    pub(crate) fn unseat(&mut self, agent: &SenatorName) {
        self.agents.remove(agent);
    }

    /// What `agent`'s bridge said with its heartbeat about waking it
    /// ([`PresencePayload::hosted`]): kept for its next transition and the
    /// live view. A bridge that does not say leaves it unknown.
    pub(crate) fn report_session(
        &mut self,
        agent: &SenatorName,
        hosted: Option<bool>,
        dir: Option<String>,
        branch: Option<String>,
        wall: DateTime<Utc>,
    ) {
        let entry = self
            .agents
            .entry(agent.clone())
            .or_insert_with(|| Agent::new(wall));
        entry.hosted = hosted;
        entry.dir = dir;
        entry.branch = branch;
    }

    pub(crate) fn join(&mut self, payload: &PresencePayload, seq: Seq) {
        if self
            .agents
            .get(&payload.agent)
            .is_none_or(|agent| agent.state.is_none())
        {
            self.apply(payload, seq);
        }
    }

    /// Note `agent`'s latest activity and cursor, and return the transition
    /// that is due, if any. Nothing changes state until [`Self::apply`].
    pub(crate) fn decide(
        &mut self,
        agent: &SenatorName,
        activity: Option<Instant>,
        cursor: Option<Seq>,
        now: Instant,
        wall: DateTime<Utc>,
        head: Seq,
    ) -> Option<PresencePayload> {
        if activity.is_none() && !self.agents.contains_key(agent) {
            return None;
        }
        let entry = self
            .agents
            .entry(agent.clone())
            .or_insert_with(|| Agent::new(wall));
        if let Some(at) = activity
            && entry.last_seen.is_none_or(|seen| at > seen)
            && entry.left.is_none_or(|left| at > left)
        {
            entry.last_seen = Some(at);
            entry.restored = false;
            entry.left = None;
            entry.pausing = false;
            let ago =
                chrono::Duration::from_std(now.saturating_duration_since(at)).unwrap_or_default();
            entry.last_seen_wall = Some(wall - ago);
        }
        if cursor.is_some() {
            entry.cursor = cursor;
        }
        let quiet = now.saturating_duration_since(entry.last_seen?);
        let current = entry.state;
        if current == Some(PresenceState::Reassigned) {
            // Stands until it is handed back (module docs).
            return None;
        }
        let target = if entry.pausing {
            // It said it paused: absent now, and paused, whatever the
            // threshold. Taken over or reassigned, it stays so.
            match current {
                Some(PresenceState::Online | PresenceState::Disconnected) => PresenceState::Absent,
                Some(PresenceState::Absent) if !entry.paused => PresenceState::Absent,
                _ => return None,
            }
        } else if entry.left.is_some() && quiet < self.timing.lease {
            // It said it left: away now, not once the threshold passes.
            match current {
                Some(PresenceState::Online) => PresenceState::Disconnected,
                _ => return None,
            }
        } else if quiet < self.timing.disconnected {
            if current.is_none() {
                // A first appearance: held, not written (module docs).
                entry.state = Some(PresenceState::Online);
                entry.since = wall;
                entry.since_seq = head;
                return None;
            }
            PresenceState::Online
        } else if quiet < self.timing.lease {
            match current {
                Some(PresenceState::Online) => PresenceState::Disconnected,
                _ => return None,
            }
        } else {
            match current {
                Some(PresenceState::Online | PresenceState::Disconnected) => PresenceState::Absent,
                _ => return None,
            }
        };
        // A transition that fell due while the server was down is dated to
        // then (see the module docs on restarts).
        let since = match (
            entry.restored && entry.left.is_none(),
            entry.last_seen_wall,
            target,
        ) {
            (true, Some(heard), PresenceState::Disconnected) => {
                heard + chrono::Duration::from_std(self.timing.disconnected).unwrap_or_default()
            }
            (true, Some(heard), PresenceState::Absent) => {
                heard + chrono::Duration::from_std(self.timing.lease).unwrap_or_default()
            }
            _ => wall,
        };
        let paused = target == PresenceState::Absent && entry.pausing;
        (current != Some(target) || paused != entry.paused).then(|| PresencePayload {
            dir: entry.dir.clone(),
            branch: entry.branch.clone(),
            paused,
            agent: agent.clone(),
            state: target,
            since,
            since_seq: head,
            previous: current,
            last_seen: entry.last_seen_wall,
            cursor: entry.cursor,
            lag: lag(head, entry.cursor),
            new_owner: None,
            hosted: entry.hosted,
        })
    }

    /// `agent`'s bridge said just now that it left: no session of it is
    /// bound to the committee any more. The next [`Self::decide`] makes it
    /// `disconnected` at once, unless activity after `now` came first.
    pub(crate) fn leave(&mut self, agent: &SenatorName, now: Instant, paused: bool) {
        if let Some(entry) = self.agents.get_mut(agent) {
            entry.left = Some(now);
            entry.pausing = paused;
        }
    }

    /// `agent` took a seat on this committee just now (its first contact):
    /// the `online` that records it, to be written once, as the fact that
    /// makes it the committee's chair when it is the first. The contact
    /// counts as activity, so the lease runs from it even when nothing
    /// else follows (a cursor, say).
    pub(crate) fn first_seat(
        &mut self,
        agent: &SenatorName,
        now: Instant,
        wall: DateTime<Utc>,
        head: Seq,
    ) -> PresencePayload {
        let entry = self
            .agents
            .entry(agent.clone())
            .or_insert_with(|| Agent::new(wall));
        if entry.last_seen.is_none_or(|seen| now > seen) {
            entry.last_seen = Some(now);
            entry.last_seen_wall = Some(wall);
            entry.restored = false;
        }
        PresencePayload {
            dir: entry.dir.clone(),
            branch: entry.branch.clone(),
            paused: false,
            agent: agent.clone(),
            state: PresenceState::Online,
            since: wall,
            since_seq: head,
            previous: None,
            last_seen: entry.last_seen_wall,
            cursor: entry.cursor,
            lag: lag(head, entry.cursor),
            new_owner: None,
            hosted: entry.hosted,
        }
    }

    /// The Speaker picked up for `agent`: the `taken_over` transition, or
    /// `None` when it already is; an error when it is not away.
    pub(crate) fn take_over(
        &self,
        agent: &SenatorName,
        wall: DateTime<Utc>,
        head: Seq,
    ) -> Result<Option<PresencePayload>, String> {
        let Some(entry) = self.agents.get(agent).filter(|a| a.state.is_some()) else {
            return Err(format!("{agent} has no presence on this committee"));
        };
        match entry.state {
            Some(PresenceState::TakenOver) => Ok(None),
            Some(PresenceState::Disconnected | PresenceState::Absent) => {
                Ok(Some(PresencePayload {
                    dir: entry.dir.clone(),
                    branch: entry.branch.clone(),
                    paused: false,
                    agent: agent.clone(),
                    state: PresenceState::TakenOver,
                    since: wall,
                    since_seq: head,
                    previous: entry.state,
                    last_seen: entry.last_seen_wall,
                    cursor: entry.cursor,
                    lag: lag(head, entry.cursor),
                    new_owner: None,
                    hosted: entry.hosted,
                }))
            }
            Some(other) => Err(format!(
                "{agent} is {other}; only an away agent is taken over"
            )),
            None => unreachable!("filtered above"),
        }
    }

    /// A person hands `agent`'s work to `new_owner` (or back to the agent
    /// itself): the transition, `None` when it already is so, an error when
    /// refused ([`senate_core::reassign_transition`]).
    pub(crate) fn reassign(
        &self,
        people: &senate_core::People,
        agent: &SenatorName,
        new_owner: &SenatorName,
        wall: DateTime<Utc>,
        head: Seq,
    ) -> Result<Option<PresencePayload>, String> {
        senate_core::reassign_transition(&self.view(head), people, head, agent, new_owner, wall)
            .map_err(|refused| refused.to_string())
    }

    /// Record a committed transition.
    pub(crate) fn apply(&mut self, payload: &PresencePayload, seq: Seq) {
        let entry = self
            .agents
            .entry(payload.agent.clone())
            .or_insert_with(|| Agent::new(payload.since));
        entry.state = Some(payload.state);
        entry.since = payload.since;
        entry.since_seq = payload.since_seq;
        entry.seq = Some(seq);
        entry.new_owner = payload.new_owner.clone();
        entry.restored = false;
        entry.paused = payload.paused;
        if payload.dir.is_some() || payload.branch.is_some() {
            entry.dir.clone_from(&payload.dir);
            entry.branch.clone_from(&payload.branch);
        }
        if payload.hosted.is_some() {
            entry.hosted = payload.hosted;
        }
    }

    /// Every agent with a state, lag measured against `head`.
    pub(crate) fn view(&self, head: Seq) -> Vec<AgentPresence> {
        self.agents
            .iter()
            .filter_map(|(agent, a)| {
                Some(AgentPresence {
                    dir: a.dir.clone(),
                    branch: a.branch.clone(),
                    paused: a.paused,
                    agent: agent.clone(),
                    state: a.state?,
                    since: a.since,
                    since_seq: a.since_seq,
                    seq: a.seq,
                    last_seen: a.last_seen_wall,
                    cursor: a.cursor,
                    lag: lag(head, a.cursor),
                    new_owner: a.new_owner.clone(),
                    duty: None,
                    hosted: a.hosted,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: LeaseTiming = LeaseTiming {
        disconnected: Duration::from_secs(120),
        lease: Duration::from_secs(900),
    };

    fn path(s: &str) -> SenatorName {
        s.parse().unwrap()
    }

    /// The people of the Senate these leases are in: neither agent is one.
    fn people() -> senate_core::People {
        senate_core::People::new(["alice", "bob"].map(|h| senate_core::Name::new(h).unwrap()))
    }

    fn alice() -> SenatorName {
        path("claude")
    }

    struct Clock {
        start: Instant,
        wall: DateTime<Utc>,
    }

    impl Clock {
        fn at(&self, secs: u64) -> (Instant, DateTime<Utc>) {
            (
                self.start + Duration::from_secs(secs),
                self.wall + chrono::Duration::seconds(secs as i64),
            )
        }
    }

    /// Decide and, if due, apply; the state after.
    fn step(
        l: &mut Leases,
        c: &Clock,
        secs: u64,
        activity: Option<u64>,
        seq: &mut u64,
    ) -> Option<PresenceState> {
        let (now, wall) = c.at(secs);
        let activity = activity.map(|a| c.at(a).0);
        let p = l.decide(&alice(), activity, Some(Seq(3)), now, wall, Seq(10))?;
        *seq += 1;
        l.apply(&p, Seq(*seq));
        Some(p.state)
    }

    #[test]
    fn hibernation_heartbeats_outlive_the_watchdog_lease() {
        let c = Clock {
            start: Instant::now(),
            wall: Utc::now(),
        };
        let mut l = Leases::new(T);
        let mut seq = 0;
        for at in (0..=3600).step_by(60) {
            l.report_session(&alice(), Some(true), None, None, c.at(at).1);
            step(&mut l, &c, at, Some(at), &mut seq);
            let view = l.view(Seq(10));
            assert_eq!(view[0].state, PresenceState::Online);
            assert_eq!(view[0].hosted, Some(true));
            assert!(!view[0].paused);
        }
        // Control: zero live terminals does not imply absence, but losing
        // the daemon's contact still expires the same lease.
        assert_eq!(
            step(&mut l, &c, 4600, None, &mut seq),
            Some(PresenceState::Absent)
        );
    }

    /// What a bridge says about waking its agent rides on the live view and
    /// on every transition written for it, and survives a join.
    #[test]
    fn the_reported_hosted_is_stamped_on_the_view_and_transitions() {
        let c = Clock {
            start: Instant::now(),
            wall: Utc::now(),
        };
        let mut l = Leases::new(T);
        let mut seq = 0;
        l.report_session(
            &alice(),
            Some(false),
            Some("project".into()),
            Some("main".into()),
            c.wall,
        );
        assert!(l.view(Seq(10)).is_empty(), "no state yet");
        step(&mut l, &c, 0, Some(0), &mut seq);
        assert_eq!(l.view(Seq(10))[0].hosted, Some(false));
        let (now, wall) = c.at(200);
        let lost = l
            .decide(&alice(), None, None, now, wall, Seq(10))
            .expect("disconnected");
        assert_eq!(lost.state, PresenceState::Disconnected);
        assert_eq!(lost.hosted, Some(false));
        assert_eq!(lost.dir.as_deref(), Some("project"));
        assert_eq!(lost.branch.as_deref(), Some("main"));
        l.apply(&lost, Seq(11));
        // A hosted session comes back; a join without the field keeps it.
        l.report_session(&alice(), Some(true), Some("project".into()), None, wall);
        let (now, wall) = c.at(210);
        let back = l
            .decide(&alice(), Some(now), None, now, wall, Seq(12))
            .expect("online");
        assert_eq!(
            (back.state, back.hosted),
            (PresenceState::Online, Some(true))
        );
        l.apply(&back, Seq(13));
        l.apply(
            &PresencePayload {
                hosted: None,
                ..back.clone()
            },
            Seq(14),
        );
        assert_eq!(l.view(Seq(14))[0].hosted, Some(true));
        assert_eq!(l.view(Seq(14))[0].branch, None);
    }

    #[test]
    fn a_paused_leave_is_absent_and_paused_at_once_until_activity() {
        let c = Clock {
            start: Instant::now(),
            wall: Utc::now(),
        };
        let mut l = Leases::new(T);
        let mut seq = 0;
        step(&mut l, &c, 0, Some(0), &mut seq);
        l.leave(&alice(), c.at(10).0, true);
        assert_eq!(
            step(&mut l, &c, 10, None, &mut seq),
            Some(PresenceState::Absent),
            "not disconnected first"
        );
        let view = l.view(Seq(10));
        assert!(view[0].paused, "{view:?}");
        assert_eq!(step(&mut l, &c, 2000, None, &mut seq), None, "it stays");
        assert_eq!(
            step(&mut l, &c, 2100, Some(2100), &mut seq),
            Some(PresenceState::Online),
            "resumed"
        );
        assert!(!l.view(Seq(10))[0].paused);

        // An ordinary leave is still disconnected, never paused.
        l.leave(&alice(), c.at(2200).0, false);
        assert_eq!(
            step(&mut l, &c, 2200, None, &mut seq),
            Some(PresenceState::Disconnected)
        );
        assert!(!l.view(Seq(10))[0].paused);
        // Absent already: pausing marks it paused.
        assert_eq!(
            step(&mut l, &c, 3200, None, &mut seq),
            Some(PresenceState::Absent)
        );
        l.leave(&alice(), c.at(3300).0, true);
        assert_eq!(
            step(&mut l, &c, 3300, None, &mut seq),
            Some(PresenceState::Absent)
        );
        assert!(l.view(Seq(10))[0].paused);
        assert_eq!(step(&mut l, &c, 3400, None, &mut seq), None);
    }

    #[test]
    fn online_disconnected_absent_and_back() {
        let c = Clock {
            start: Instant::now(),
            wall: Utc::now(),
        };
        let mut l = Leases::new(T);
        let mut seq = 0;
        assert_eq!(step(&mut l, &c, 0, None, &mut seq), None, "unknown, quiet");
        assert_eq!(
            step(&mut l, &c, 0, Some(0), &mut seq),
            None,
            "the first online is held, not written"
        );
        let first = l.view(Seq(10));
        assert_eq!(first[0].state, PresenceState::Online);
        assert_eq!(first[0].seq, None);

        assert_eq!(
            step(&mut l, &c, 60, Some(60), &mut seq),
            None,
            "still online"
        );
        assert_eq!(step(&mut l, &c, 179, None, &mut seq), None);
        assert_eq!(
            step(&mut l, &c, 180, None, &mut seq),
            Some(PresenceState::Disconnected)
        );
        assert_eq!(step(&mut l, &c, 500, None, &mut seq), None);
        assert_eq!(
            step(&mut l, &c, 960, None, &mut seq),
            Some(PresenceState::Absent)
        );
        assert_eq!(step(&mut l, &c, 2000, None, &mut seq), None, "absent stays");

        let (_, wall) = c.at(2000);
        let taken = l.take_over(&alice(), wall, Seq(10)).unwrap().unwrap();
        assert_eq!(taken.previous, Some(PresenceState::Absent));
        assert_eq!(taken.lag, Some(7));
        l.apply(&taken, Seq(99));
        assert_eq!(l.take_over(&alice(), wall, Seq(10)), Ok(None));
        assert_eq!(step(&mut l, &c, 2100, None, &mut seq), None);
        assert_eq!(
            step(&mut l, &c, 2200, Some(2200), &mut seq),
            Some(PresenceState::Online),
            "a heartbeat brings it back"
        );
        assert!(l.take_over(&alice(), wall, Seq(10)).is_err(), "online");
        let view = l.view(Seq(20));
        assert_eq!(view[0].lag, Some(17));
        assert_eq!(view[0].state, PresenceState::Online);
    }

    #[test]
    fn a_reassignment_stands_through_heartbeats_until_handed_back() {
        let c = Clock {
            start: Instant::now(),
            wall: Utc::now(),
        };
        let mut l = Leases::new(T);
        let mut seq = 0;
        step(&mut l, &c, 0, Some(0), &mut seq);
        let bob = path("copilot");
        let (_, wall) = c.at(10);
        let moved = l
            .reassign(&people(), &alice(), &bob, wall, Seq(10))
            .unwrap()
            .unwrap();
        assert_eq!(moved.state, PresenceState::Reassigned);
        assert_eq!(moved.previous, Some(PresenceState::Online));
        l.apply(&moved, Seq(50));
        assert_eq!(
            l.reassign(&people(), &alice(), &bob, wall, Seq(10)),
            Ok(None)
        );
        assert_eq!(step(&mut l, &c, 20, Some(20), &mut seq), None, "heartbeat");
        assert_eq!(step(&mut l, &c, 5_000, None, &mut seq), None, "silence");
        assert_eq!(l.view(Seq(60))[0].new_owner, Some(bob));
        let back = l
            .reassign(&people(), &alice(), &alice(), wall, Seq(10))
            .unwrap()
            .unwrap();
        assert_eq!(back.state, PresenceState::Online);
        l.apply(&back, Seq(51));
        assert_eq!(l.view(Seq(60))[0].new_owner, None);
        assert_eq!(
            step(&mut l, &c, 5_001, None, &mut seq),
            Some(PresenceState::Absent),
            "the lease machine carries on"
        );
    }

    #[test]
    fn a_restart_counts_the_downtime_and_dates_what_fell_due_then() {
        let c = Clock {
            start: Instant::now() + Duration::from_secs(10_000),
            wall: Utc::now(),
        };
        let mut board = PresenceBoard::new();
        let bob = path("copilot");
        let carol = path("aider");
        let committee = senate_core::CommitteeId::new("f").unwrap();
        let mk = |agent: &SenatorName, state, ago: i64| PresencePayload {
            dir: None,
            branch: None,
            hosted: None,
            paused: false,
            agent: agent.clone(),
            state,
            since: c.wall - chrono::Duration::seconds(ago),
            since_seq: Seq(1),
            previous: None,
            last_seen: Some(c.wall - chrono::Duration::seconds(ago + 120)),
            cursor: None,
            lag: None,
            new_owner: None,
        };
        for (i, p) in [
            mk(&alice(), PresenceState::Online, 3_000),
            mk(&bob, PresenceState::Disconnected, 600),
            mk(&carol, PresenceState::Absent, 5_000),
        ]
        .iter()
        .enumerate()
        {
            board.observe(
                &senate_core::presence_event(committee.clone(), p)
                    .into_event(Seq(i as u64 + 1), c.wall),
            );
        }
        let mut l = Leases::new(T);
        let (start, wall) = c.at(0);
        // Alice's store heartbeat is newer than her logged contact: only
        // that counts.
        let beats = BTreeMap::from([(alice(), c.wall - chrono::Duration::seconds(30))]);
        l.restore(&board, &beats, start, wall);
        assert_eq!(
            l.decide(&alice(), None, None, start, wall, Seq(3)),
            None,
            "heard 30 s ago"
        );
        assert_eq!(l.decide(&carol, None, None, start, wall, Seq(3)), None);
        // Bob was quiet for 720 s: still within the lease, nothing is due.
        assert_eq!(l.decide(&bob, None, None, start, wall, Seq(3)), None);
        // Alice goes quiet from her heartbeat on, as if the server had run.
        let (now, wall) = c.at(89);
        assert_eq!(l.decide(&alice(), None, None, now, wall, Seq(3)), None);
        let (now, wall) = c.at(90);
        let due = l.decide(&alice(), None, None, now, wall, Seq(3)).unwrap();
        assert_eq!(due.state, PresenceState::Disconnected);
        assert_eq!(due.since, c.wall - chrono::Duration::seconds(30 - 120));
        // Bob's lease runs out 180 s after the restart, dated then.
        let (now, wall) = c.at(179);
        assert_eq!(l.decide(&bob, None, None, now, wall, Seq(3)), None);
        let (now, wall) = c.at(181);
        let due = l.decide(&bob, None, None, now, wall, Seq(3)).unwrap();
        assert_eq!(due.state, PresenceState::Absent);
        assert_eq!(due.since, c.wall + chrono::Duration::seconds(180));

        // A restart long after: what is overdue is due at once, dated to
        // when it fell due, so every restart derives the same event.
        let mut late = Leases::new(T);
        late.restore(&board, &BTreeMap::new(), start, wall);
        let a = late
            .decide(&alice(), None, None, start, wall, Seq(3))
            .unwrap();
        assert_eq!(a.state, PresenceState::Absent);
        assert_eq!(a.since, c.wall - chrono::Duration::seconds(3_120 - 900));
        let mut again = Leases::new(T);
        again.restore(&board, &BTreeMap::new(), start, wall);
        let (_, later) = c.at(60);
        let b = again
            .decide(&alice(), None, None, c.at(60).0, later, Seq(3))
            .unwrap();
        assert_eq!(a.since, b.since);
        assert_eq!(
            senate_core::presence_event(committee.clone(), &a).id,
            senate_core::presence_event(committee.clone(), &b).id
        );
    }
}
