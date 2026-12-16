//! Pushing what waits into sessions, and how soon each kind of message
//! must get there.
//!
//! # Delivery classes
//!
//! Every message for an agent falls in one [`DeliveryClass`], read from
//! what the server and the daemon vouch for (its author, kind, payload and
//! the daemon's own meta), never from words in its body:
//!
//! - **Urgent** goes at once: a person's own words, the Speaker's office (an
//!   approval, a forward, an authorization), an escalation or a blocker, a
//!   refusal, a message reported not getting through.
//! - **Blocking** (a peer's question or request) and **Informational**
//!   (answers, notes, progress) wait while a person is talking with the
//!   session ([`Conversation`]): they typed into its hosted terminal within
//!   [`DIALOGUE_TYPING`], a line they typed stands unsubmitted at the
//!   viewer they sit at, or the turn they sent is still running (within
//!   [`DIALOGUE_QUIET`] of their last keystroke). An open terminal with an
//!   idle session and no draft holds nothing past [`DIALOGUE_TYPING`]. What
//!   waits is released together, as one push, once the conversation ends,
//!   and never later than [`DIALOGUE_HOLD_CAP`] after it came in, so a
//!   worker waiting on an answer never starves. An urgent message takes
//!   what is held before it in its own thread along, so a thread is never
//!   read out of order.
//! - **Bookkeeping** (the desk's receipt that a forward was delivered, a
//!   routine progress tick) changes nobody's next action: it is not queued
//!   at all. The committee log and `catch_up` still have it.
//!
//! The hold is decided where an item is routed ([`Shared::route`]), so the
//! inbox push, a Codex steer and the prompt hooks of Claude Code and agy all
//! keep it alike. A held item stays pending: it is in no session's hands, so
//! it is never marked seen, and the delivery check does not wake or report
//! a session for it. When the hold lets it go is remembered
//! ([`DialogueHolds`]), so the person's nudge that a message waits unread
//! ([`super::nudge`]) counts from then, not from when the hold began.

use super::*;
use crate::format::SECRETARY_DELIVERY;
use crate::host::evidence::Program;
use crate::host_approval::observed_at;

/// Keys typed this recently: the person is mid-sentence, or has just sent
/// a turn. What can wait, waits, whatever else the session shows.
pub(super) const DIALOGUE_TYPING: Duration = Duration::from_secs(15);
/// A turn still running this long after the person last typed is theirs:
/// what can wait, waits for it to end. Also how long a person who typed
/// counts as at the terminal for [`super::nudge`].
pub(super) const DIALOGUE_QUIET: Duration = Duration::from_secs(90);
/// How soon a hold kept by a draft or a running turn is looked at again:
/// either can end with no keystroke (a turn finishing, a line cleared).
pub(super) const DIALOGUE_RECHECK: Duration = Duration::from_secs(5);
/// A TUI that wrote to its terminal this recently is running a turn, when
/// its program does not say ([`crate::host::activity`]).
const TURN_OUTPUT: Duration = Duration::from_secs(3);
/// The longest a message waits on a conversation, from when it came in.
pub(super) const DIALOGUE_HOLD_CAP: Duration = Duration::from_secs(10 * 60);

/// What a session's hosted terminal shows of a person talking with it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Conversation {
    /// Since a person last typed into it.
    pub(super) typed_ago: Duration,
    /// A line typed and not submitted, at a viewer someone sits at.
    pub(super) draft: bool,
    /// Its TUI is running a turn.
    pub(super) turn: bool,
}

impl Conversation {
    /// How much longer it holds what can wait; `None`: it does not.
    pub(super) fn holds_for(self) -> Option<Duration> {
        let left = |window: Duration| window.checked_sub(self.typed_ago).filter(|d| !d.is_zero());
        let typing = left(DIALOGUE_TYPING);
        // A draft or a turn can end with no keystroke: looked at again soon.
        let engaged = if self.draft {
            Some(DIALOGUE_RECHECK)
        } else if self.turn {
            left(DIALOGUE_QUIET).map(|d| d.min(DIALOGUE_RECHECK))
        } else {
            None
        };
        match (typing, engaged) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }
}

/// Whether a TUI whose output marker says `marker` runs a turn at `now`
/// ([`observed_at`]'s clock): what its program says, else whether it wrote
/// within [`TURN_OUTPUT`].
fn turn_running(marker: &crate::host::activity::Output, now: u64) -> bool {
    match marker.program.map(|report| report.state) {
        Some(Program::Working) => true,
        Some(Program::Idle | Program::Done | Program::Error | Program::Blocked) => false,
        None => {
            !marker.startup
                && marker.at > 0
                && Duration::from_nanos(now.saturating_sub(marker.at)) < TURN_OUTPUT
        }
    }
}

/// The items the dialogue hold kept back: when each was last kept, or when
/// it was let go. Only in memory, for this run.
#[derive(Default)]
pub(super) struct DialogueHolds(Mutex<HashMap<ItemKey, HoldMark>>);

#[derive(Debug, Clone, Copy)]
enum HoldMark {
    Held(Instant),
    Released(Instant),
}

impl DialogueHolds {
    pub(super) fn note(&self, key: ItemKey, held: bool, now: Instant) {
        let mut marks = lock(&self.0);
        // A mark outlives its use: a hold ends by the cap, and a release
        // older than that no longer changes any count.
        marks.retain(|_, mark| match *mark {
            HoldMark::Held(at) | HoldMark::Released(at) => {
                now.saturating_duration_since(at) <= DIALOGUE_HOLD_CAP
            }
        });
        if held {
            marks.insert(key, HoldMark::Held(now));
        } else if let Some(mark) = marks.get_mut(&key)
            && matches!(mark, HoldMark::Held(_))
        {
            *mark = HoldMark::Released(now);
        }
    }

    /// How long ago the hold let `key` go: when it was let go, or else when
    /// it was last seen held (so a release noted nowhere never silences
    /// the nudge); `None` when it was never held, or long enough ago not to
    /// matter.
    pub(super) fn released_ago(&self, key: &ItemKey, now: Instant) -> Option<Duration> {
        lock(&self.0).get(key).map(|mark| match *mark {
            HoldMark::Held(at) | HoldMark::Released(at) => now.saturating_duration_since(at),
        })
    }

    #[cfg(test)]
    pub(super) fn released_at(&self, key: ItemKey, at: Instant) {
        lock(&self.0).insert(key, HoldMark::Released(at));
    }
}

/// How soon a message must reach its agent (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DeliveryClass {
    /// Pushed at once.
    Urgent,
    /// A peer waits on it: held during a conversation, up to the cap.
    Blocking,
    /// Held during a conversation and flushed with the rest when it ends.
    Informational,
    /// Never pushed: the log and `catch_up` keep it.
    Bookkeeping,
}

impl DeliveryClass {
    /// Whether a conversation with the session holds it back.
    pub(super) fn waits_on_dialogue(self) -> bool {
        matches!(self, Self::Blocking | Self::Informational)
    }
}

/// The desk's receipt, in the asker's thread, that its message was passed
/// on. A refusal is not one: it changes what the asker does next.
fn forward_receipt(event: &Event) -> bool {
    event.from == Address::Speaker
        && event.kind == Kind::Note
        && event.thread.is_some()
        && event.meta.contains_key(meta::FORWARDED_TO)
        && event
            .meta
            .get(meta::DESK_OUTCOME)
            .is_none_or(|outcome| outcome.get("kind").and_then(|k| k.as_str()) == Some("delivered"))
        && senate_core::ExecutionAuthPayload::grant_of(event).is_none()
}

/// The class of `event` for its recipient (see the module docs).
pub(super) fn classify(event: &Event, people: &People) -> DeliveryClass {
    use DeliveryClass::*;
    if senate_core::is_conference_stream(&event.committee) {
        return Urgent;
    }
    if forward_receipt(event) {
        return Bookkeeping;
    }
    let person_relayed = event
        .meta
        .get(SECRETARY_DELIVERY)
        .and_then(|data| data.as_bool().or_else(|| data.get("human")?.as_bool()))
        .unwrap_or(false);
    let refused = event
        .meta
        .get(meta::DESK_OUTCOME)
        .is_some_and(|outcome| outcome.get("kind").and_then(|k| k.as_str()) == Some("refused"));
    if event.from == Address::Speaker
        || people.is_person_address(&event.from)
        || person_relayed
        || refused
        || event.kind == Kind::Decision
        || event.meta.contains_key(meta::DELIVERY_CHECK)
        || senate_core::ExecutionAuthPayload::of(event).is_some()
        || senate_core::ExecutionAuthPayload::grant_of(event).is_some()
    {
        return Urgent;
    }
    match event.kind {
        Kind::Question | Kind::Request => Blocking,
        Kind::Status => match StatusPayload::of(event) {
            Some(status)
                if status.escalated_to.is_some()
                    || status.takeover.is_some()
                    || status.state == StatusState::Suspended =>
            {
                Urgent
            }
            // Delivered work waits on its acceptance.
            Some(status) if status.awaiting_acceptance => Blocking,
            Some(status)
                if matches!(status.state, StatusState::Processing | StatusState::Active)
                    && status.next_owner.is_none()
                    && !status.withdraw =>
            {
                Bookkeeping
            }
            _ => Informational,
        },
        _ => Informational,
    }
}

pub(super) fn wake_item(event: &Event, agent: &SenatorName, people: &People) -> bool {
    if event.from == Address::senator(agent)
        || event.meta.contains_key(meta::DELIVERY_CHECK)
        || matches!(classify(event, people), DeliveryClass::Bookkeeping)
    {
        return false;
    }
    match event.kind {
        Kind::Question | Kind::Request => true,
        Kind::Answer | Kind::Decision => event.thread.is_some(),
        Kind::Note => {
            event.thread.is_some()
                || event.meta.contains_key(SECRETARY_DELIVERY)
                || senate_core::ExecutionAuthPayload::grant_of(event).is_some()
        }
        Kind::Status => StatusPayload::of(event)
            .is_some_and(|s| s.awaiting_acceptance || s.escalated_to.is_some()),
        _ => false,
    }
}

/// How much longer a message of `class` that came in `waited` ago waits,
/// for a session showing `talk` of a person talking with it (`None`: no
/// one typed there); `None`: it goes now.
pub(super) fn dialogue_hold(
    class: DeliveryClass,
    waited: Duration,
    talk: Option<Conversation>,
) -> Option<Duration> {
    if !class.waits_on_dialogue() {
        return None;
    }
    let quiet_in = talk?.holds_for()?;
    let cap_in = DIALOGUE_HOLD_CAP
        .checked_sub(waited)
        .filter(|d| !d.is_zero())?;
    Some(quiet_in.min(cap_in))
}

fn waited(item: &QueueItem) -> Duration {
    (chrono::Utc::now() - item.enqueued_at)
        .to_std()
        .unwrap_or_default()
}

fn companion_question(event: &Event) -> bool {
    event.kind == Kind::Question
        && event.thread.is_none()
        && !event.is_chair_discussion()
        && !event.meta.contains_key(SECRETARY_DELIVERY)
}

impl Shared {
    // ---- delivery classes --------------------------------------------------

    /// How long ago a person typed into `session`'s hosted terminal;
    /// `None` when it has no host or nobody typed there in this boot.
    pub(super) fn typed_ago(&self, session: &Session) -> Option<Duration> {
        let host = self.store.session_host(&session.session_id).ok()??;
        let input_at = crate::host::viewer_activity(&Paths::new(&self.home), &host)?.input_at;
        let now = observed_at();
        (input_at > 0 && input_at <= now).then(|| Duration::from_nanos(now - input_at))
    }

    /// What `session`'s hosted terminal shows of a person talking with it;
    /// `None` when it has no host or nobody typed there in this boot.
    pub(super) fn conversation(&self, session: &Session) -> Option<Conversation> {
        let paths = Paths::new(&self.home);
        let host = self.store.session_host(&session.session_id).ok()??;
        let viewer = crate::host::viewer_activity(&paths, &host)?;
        let now = observed_at();
        let input_at = viewer.input_at;
        if input_at == 0 || input_at > now {
            return None;
        }
        Some(Conversation {
            typed_ago: Duration::from_nanos(now - input_at),
            // A draft at a terminal nobody sits at holds nothing.
            draft: viewer.draft && viewer.attended(now),
            turn: crate::host::activity::marker(&paths, &host)
                .is_some_and(|marker| turn_running(&marker, now)),
        })
    }

    /// How much longer `item` waits on a conversation with `session`, its
    /// recipient; `None`: it goes now. An urgent item behind it in its
    /// thread takes it along, so the thread stays in order. When the hold
    /// keeps it or lets it go is noted ([`DialogueHolds`]).
    pub(super) fn held_for_dialogue(
        &self,
        item: &QueueItem,
        session: &Session,
    ) -> Result<Option<Duration>, StoreError> {
        let held = self.dialogue_wait(item, session)?;
        self.dialogue_holds
            .note(item.key(), held.is_some(), Instant::now());
        Ok(held)
    }

    fn dialogue_wait(
        &self,
        item: &QueueItem,
        session: &Session,
    ) -> Result<Option<Duration>, StoreError> {
        let people = self.people();
        let class = classify(&item.event, &people);
        if !class.waits_on_dialogue() {
            return Ok(None);
        }
        let Some(wait) = dialogue_hold(class, waited(item), self.conversation(session)) else {
            return Ok(None);
        };
        let root = item.event.thread.unwrap_or(item.event.seq);
        let urgent_behind = self
            .store
            .pending_for(&item.agent, &item.event.committee)?
            .iter()
            .any(|later| {
                later.event.seq > item.event.seq
                    && later.event.thread.unwrap_or(later.event.seq) == root
                    && classify(&later.event, &people) == DeliveryClass::Urgent
            });
        Ok((!urgent_behind).then_some(wait))
    }

    // ---- delivery --------------------------------------------------------

    /// Whether `sid`'s inbox may be pushed to now. `held`: items are held
    /// for the session after an inbox failure.
    pub(super) fn hold(&self, sid: &str, held: bool, now: Instant) -> Hold {
        let pushes = lock(&self.pushes);
        let Some(p) = pushes.get(sid) else {
            return Hold::Ready;
        };
        if held && p.failures > INBOX_RETRIES {
            return Hold::Indefinitely;
        }
        let mut at = now;
        if held && let Some(retry) = p.retry_at {
            at = at.max(retry);
        }
        if let Some(last) = p.last_attempt {
            at = at.max(last + self.timing.push_spacing);
        }
        if at > now {
            Hold::Until(at)
        } else {
            Hold::Ready
        }
    }

    pub(super) fn note_attempt(&self, sid: &str) {
        lock(&self.pushes)
            .entry(sid.to_string())
            .or_default()
            .last_attempt = Some(Instant::now());
    }

    pub(super) fn note_delivered(&self, sid: &str) {
        if let Some(p) = lock(&self.pushes).get_mut(sid) {
            p.failures = 0;
            p.retry_at = None;
        }
    }

    /// The inbox did not take a batch; when to retry, if retries remain.
    fn note_refused(&self, sid: &str) -> Option<Duration> {
        let mut pushes = lock(&self.pushes);
        let p = pushes.entry(sid.to_string()).or_default();
        p.failures = p.failures.saturating_add(1);
        if p.failures > INBOX_RETRIES {
            p.retry_at = None;
            return None;
        }
        let delay = retry_delay(&self.timing, p.failures);
        p.retry_at = Some(Instant::now() + delay);
        Some(delay)
    }

    /// One pass: route pending items, add items held for sessions with an
    /// inbox, and push each session's share. Returns when a held session
    /// becomes ready, if one is waiting.
    pub(super) async fn delivery_pass(self: &Arc<Self>) -> anyhow::Result<Option<Instant>> {
        let cover_due = self.cover_pass().await;
        self.chair_pass().await;
        let pending = self.store.pending()?;
        let sessions = self.checked_live_sessions()?;
        // Dormant sessions participate in business routing, never in the
        // adapter ladder. Only the next pass, after publication, may claim.
        let waiting_agents: BTreeSet<_> = pending.iter().map(|item| item.agent.clone()).collect();
        let mut dormant = BTreeMap::new();
        for pause in self.store.all_paused()? {
            if waiting_agents.contains(&pause.agent)
                && pause.phase.is_some()
                && let Some(sid) = pause.sleep_session
                && let Some(s) = self.store.session(&sid)?
                && s.agent == pause.agent
                && s.committee() == Some(&pause.committee)
            {
                dormant.insert((pause.agent, pause.committee), (s, pause.phase));
            }
        }
        let mut wakes = BTreeMap::new();
        let mut plan: BTreeMap<String, Vec<QueueItem>> = BTreeMap::new();
        let mut due: Option<Instant> = cover_due;
        let mut waiting: BTreeSet<String> = BTreeSet::new();
        let mut for_companion: Option<QueueItem> = None;
        for item in pending {
            let conference = senate_core::is_conference_stream(&item.event.committee);
            let cands = if conference {
                sessions
                    .iter()
                    .filter(|s| s.agent == item.agent && s.committee().is_some())
                    .collect()
            } else {
                routing::candidates(&sessions, &item.agent, &item.event.committee)
            };
            let sleeping = dormant.get(&(item.agent.clone(), item.event.committee.clone()));
            let cands = if let Some((s, _)) = sleeping
                && cands.is_empty()
            {
                vec![s]
            } else {
                cands
            };
            let route = if conference {
                self.recipient(&item.agent, &item.event, &cands)?
                    .map_or(Route::Nowhere, Route::To)
            } else {
                self.route(&item, &cands)?
            };
            if !conference
                && !matches!(route, Route::Wait { .. })
                && sleeping.is_none()
                && for_companion.is_none()
                && self.companion_wanted(&item, &cands)
            {
                for_companion = Some(item);
                continue;
            }
            match route {
                Route::To(s)
                    if sleeping.is_some_and(|(seat, _)| seat.session_id == s.session_id) =>
                {
                    if self.config.hibernation.wake_on_message
                        && sleeping.is_some_and(|(_, phase)| {
                            *phase == Some(crate::ipc::Hibernation::Hibernated)
                        })
                        && wake_item(&item.event, &item.agent, &self.people())
                    {
                        wakes
                            .entry(s.agent.clone())
                            .or_insert_with(|| s.session_id.clone());
                    }
                }
                Route::To(s) => plan.entry(s.session_id.clone()).or_default().push(item),
                Route::Wait { until, to } => {
                    // A triage wait names its session; a conversation's
                    // hold does not, and keeps the session's other pushes.
                    let reason = if to.is_some() {
                        senate_observe_protocol::HoldReason::AwaitingTriage
                    } else {
                        senate_observe_protocol::HoldReason::Busy
                    };
                    self.observe_route(
                        &item.event.committee,
                        item.event.seq,
                        Some(&item.agent),
                        senate_observe_protocol::RoutePhase::Queued,
                        Some(reason),
                    );
                    due = Some(due.map_or(until, |d| d.min(until)));
                    if let Some(s) = to {
                        waiting.insert(s.session_id.clone());
                    }
                }
                Route::Nowhere => {
                    if self
                        .observe
                        .as_ref()
                        .is_some_and(|registry| registry.is_watched())
                    {
                        let paused = self
                            .store
                            .paused(&item.agent)
                            .ok()
                            .flatten()
                            .is_some_and(|pause| pause.committee == item.event.committee);
                        let reason = if paused {
                            senate_observe_protocol::HoldReason::Paused
                        } else {
                            senate_observe_protocol::HoldReason::Offline
                        };
                        self.observe_route(
                            &item.event.committee,
                            item.event.seq,
                            Some(&item.agent),
                            senate_observe_protocol::RoutePhase::Queued,
                            Some(reason),
                        );
                    }
                }
            }
        }
        if let Some(item) = for_companion {
            self.spawn_companion(item)?;
        }
        // A session with an item waiting on triage gets nothing yet: its push
        // waits so it stays one message in seq order.
        plan.retain(|sid, _| !waiting.contains(sid));
        // Items held after an inbox failure go back to that inbox, ahead of
        // anything newer.
        for s in sessions.iter().filter(|s| self.ladder.can_push(s)) {
            let held = self.store.queued_for(&s.session_id)?;
            if !held.is_empty() {
                plan.entry(s.session_id.clone()).or_default().extend(held);
            }
        }
        let now = Instant::now();
        let mut again = false;
        for (sid, mut items) in plan {
            let Some(session) = sessions.iter().find(|s| s.session_id == sid) else {
                continue;
            };
            if self.ladder.can_push(session) {
                let held = items.iter().any(|i| i.status == ItemStatus::Queued);
                match self.hold(&sid, held, now) {
                    Hold::Ready => {}
                    Hold::Until(at) => {
                        if self
                            .observe
                            .as_ref()
                            .is_some_and(|registry| registry.is_watched())
                        {
                            for item in &items {
                                self.observe_route(
                                    &item.event.committee,
                                    item.event.seq,
                                    Some(&item.agent),
                                    senate_observe_protocol::RoutePhase::Queued,
                                    Some(senate_observe_protocol::HoldReason::Busy),
                                );
                            }
                        }
                        due = Some(due.map_or(at, |d| d.min(at)));
                        continue;
                    }
                    Hold::Indefinitely => continue,
                }
            }
            items.sort_by_key(QueueItem::key);
            again |= self.deliver_to(session, items).await?;
        }
        for (agent, sid) in wakes {
            let name = AliasName::bare(agent.clone());
            if let Err(error) =
                on_heap(|| self.wake(&name, hibernation::Trigger::Message(&sid))).await
            {
                tracing::warn!(%error, %agent, "message left pending after wake failed");
            }
        }
        if again {
            self.work.notify_one();
        }
        if let Some(at) = self.check_deliveries(&sessions).await {
            due = Some(due.map_or(at, |d| d.min(at)));
        }
        if let Some(at) = self.take_batch_recheck() {
            due = Some(due.map_or(at, |d| d.min(at)));
        }
        Ok(due)
    }

    /// A Claude process inbox can stay up while its visible context is unbound.
    /// Call under the binding read lock so a new refusal cannot race a push.
    pub(super) fn can_push(&self, session: &Session) -> Result<bool, StoreError> {
        let unbound = session.runtime == Runtime::Claude
            && self
                .store
                .session_host(&session.session_id)?
                .is_some_and(|id| {
                    crate::host::unbound_context(&Paths::new(&self.home), &id).is_some()
                });
        Ok(!unbound && self.ladder.can_push(session))
    }

    /// Push one session's items as one message. Every item routed to a
    /// session is its agent's. Returns whether another pass is needed
    /// (items held back, or the session turned out gone).
    async fn deliver_to(&self, session: &Session, items: Vec<QueueItem>) -> anyhow::Result<bool> {
        // A batch dispatch is checked against its plan again right before
        // it is handed over, and at most once ([`super::batch`]).
        let items = self.recheck_batches(items).await?;
        if items.is_empty() {
            return Ok(false);
        }
        let _binding = self.session_bindings.read().await;
        let sid = session.session_id.as_str();
        let agent = &session.agent;
        if session.runtime == Runtime::Codex
            && lock(&self.active_stop_notices)
                .values()
                .any(|stopping| stopping == agent)
        {
            // Keep pending work queued until the stop finishes or is refused.
            return Ok(false);
        }
        // The routing pass may have selected this session before a join committed.
        if !self.store.session(sid)?.is_some_and(|s| {
            s.is_live()
                && s.incarnation == session.incarnation
                && s.agent == *agent
                && s.committee() == session.committee()
        }) {
            return Ok(true);
        }
        let keys: Vec<ItemKey> = items
            .iter()
            .filter(|i| &i.agent == agent && self.can_deliver_conference_item(i))
            .map(QueueItem::key)
            .collect();
        if !self.can_push(session)? {
            // Nothing can be pushed to it, so what is routed to it waits for
            // its next hook. Hold it straight from pending: were it in
            // flight first, a hook running just then would find nothing and
            // the backlog would wait for the hook after it.
            let held = self
                .store
                .hold_pending_for_hooks(&keys, sid, session.incarnation)?;
            self.observe_routes(
                &held,
                senate_observe_protocol::RoutePhase::HeldForHook,
                Some(senate_observe_protocol::HoldReason::NoPush),
            );
            if !held.is_empty() {
                tracing::info!(
                    session = sid,
                    count = held.len(),
                    "held for the session's next hook"
                );
                self.nudge_unmanaged(
                    session,
                    items
                        .iter()
                        .filter(|i| held.contains(&i.key()))
                        .map(|i| &i.event),
                );
            }
            return Ok(false);
        }
        let claimed = self
            .store
            .claim_inflight_with_held(&keys, sid, session.incarnation)?;
        if self
            .observe
            .as_ref()
            .is_some_and(|registry| registry.is_watched())
        {
            for item in items
                .iter()
                .filter(|item| item.status == ItemStatus::Queued && claimed.contains(&item.key()))
            {
                self.observe_route(
                    &item.event.committee,
                    item.event.seq,
                    Some(agent),
                    senate_observe_protocol::RoutePhase::Released,
                    None,
                );
            }
        }
        let resent: Vec<ItemKey> = items
            .iter()
            .filter(|i| i.redelivered && claimed.contains(&i.key()))
            .map(QueueItem::key)
            .collect();
        let mut events: Vec<Event> = items
            .into_iter()
            .filter(|i| claimed.contains(&i.key()))
            .map(|i| self.annotate(agent, i.event))
            .collect();
        events.sort_by(|a, b| (&a.committee, a.seq).cmp(&(&b.committee, b.seq)));
        self.with_cover_notes(&mut events).await;
        self.with_ledger_hint(agent, &mut events).await;
        let Some(committee) = events.first().map(|e| e.committee.clone()) else {
            return Ok(false);
        };
        let dropped = self.store.dropped(agent, &committee)?;
        let take = events.len().min(MAX_BATCH_EVENTS);
        // Said of the whole batch offered; an item it holds back to a later
        // push keeps its flag and the note comes again with it.
        let notes = format::PushNotes {
            dropped,
            redelivered: keys_of(agent, &events[..take])
                .iter()
                .any(|k| resent.contains(k)),
        };
        self.refresh_display_aliases().await;
        let rendered = format::render_push_noting(
            &events[..take],
            &self.reader(agent),
            INBOX_MAX_CHARS,
            events.len() - take,
            notes,
            self.locale,
        );
        let later = keys_of(agent, &events[rendered.included..]);
        events.truncate(rendered.included);
        let mut again = false;
        if !later.is_empty() {
            self.store.release(&later, sid, session.incarnation)?;
            again = true;
        }
        let now = keys_of(agent, &events);
        let batch = Batch {
            committee: Some(committee.clone()),
            events,
            text: rendered.text,
        };
        self.watch_claude_handoff(session).await;
        self.note_attempt(sid);
        let report = self.ladder.deliver(session, &batch).await;
        tracing::debug!(session = sid, attempts = ?report.attempts, "delivery ladder");
        match report.outcome {
            DeliveryOutcome::Injected => {
                let via = match report.attempts.last().map(|(name, _)| *name) {
                    Some("claude-inbox") => "inbox",
                    Some("codex-app-server") => "codex",
                    Some(name) => name,
                    None => "push",
                };
                let delivered = self
                    .store
                    .finish_inflight(&now, sid, session.incarnation, via)?;
                if delivered.is_empty() {
                    return Ok(true);
                }
                self.observe_routes(
                    &delivered,
                    senate_observe_protocol::RoutePhase::Delivered,
                    None,
                );
                self.own_roots(agent, &batch.events, sid)?;
                self.store.record_transport(session, true)?;
                self.store.consume_dropped(agent, &committee, dropped)?;
                self.note_delivered(sid);
                tracing::info!(
                    session = sid,
                    %agent,
                    count = now.len(),
                    via,
                    "pushed into the session"
                );
            }
            DeliveryOutcome::Spawned => {
                if self
                    .store
                    .finish_inflight(&now, sid, session.incarnation, "spawned")?
                    .is_empty()
                {
                    return Ok(true);
                }
                self.own_roots(agent, &batch.events, sid)?;
                self.store.consume_dropped(agent, &committee, dropped)?;
            }
            DeliveryOutcome::Queued => {
                let held = self.store.hold_for_hooks(&now, sid, session.incarnation)?;
                if held.is_empty() {
                    return Ok(false);
                }
                self.nudge_unmanaged(session, &batch.events);
                self.observe_routes(
                    &held,
                    senate_observe_protocol::RoutePhase::HeldForHook,
                    Some(senate_observe_protocol::HoldReason::Retry),
                );
                if let Some(delay) = self.note_refused(sid) {
                    // Recompute the delivery loop's timer with the retry
                    // just scheduled, even with no future hook or event.
                    again = true;
                    let why = report
                        .attempts
                        .iter()
                        .find_map(|(_, o)| match o {
                            DeliveryOutcome::Unavailable { reason, .. }
                                if !reason.starts_with("not a ")
                                    && !reason.starts_with("not an ") =>
                            {
                                Some(reason.as_str())
                            }
                            _ => None,
                        })
                        .unwrap_or("");
                    tracing::info!(
                        session = sid,
                        count = now.len(),
                        why,
                        "the push was not taken; held for the session's next hook and retried in \
                         {delay:?}"
                    );
                } else {
                    tracing::warn!(
                        session = sid,
                        count = now.len(),
                        "the inbox did not take the batch after {INBOX_RETRIES} retries; it waits \
                         for the session's next hook"
                    );
                }
            }
            DeliveryOutcome::Unavailable {
                reason,
                unreachable,
            } => {
                if self
                    .store
                    .release(&now, sid, session.incarnation)?
                    .is_empty()
                {
                    return Ok(true);
                }
                self.nudge_unmanaged(session, &batch.events);
                if unreachable {
                    tracing::warn!(session = sid, %reason, "session unreachable; marking stale");
                    if !self.store.record_transport(session, false)? {
                        return Ok(true);
                    }
                    self.no_longer_working(sid);
                    lock(&self.pushes).remove(sid);
                    self.committees_changed.notify_one();
                    again = true;
                } else {
                    tracing::warn!(session = sid, %reason, "no delivery adapter took the batch");
                }
            }
        }
        Ok(again)
    }

    // ---- the desktop app: approvals and watch -------------------------------

    pub(super) fn dedicated_codex_route(
        &self,
        session: &str,
    ) -> Result<Option<crate::delivery::codex::Transport>, StoreError> {
        let paths = Paths::new(&self.home);
        Ok(self.store.codex_backend(session)?.map(|host| {
            crate::delivery::codex::Transport::Unix(crate::host::codex_backend::socket(
                &paths, &host,
            ))
        }))
    }

    /// One approvals subscriber per live Codex session.
    pub(crate) fn reconcile_approvals(&self) {
        match self.checked_live_sessions() {
            Ok(sessions) => {
                let codex: Vec<String> = sessions
                    .into_iter()
                    .filter(|s| s.runtime == Runtime::Codex)
                    .map(|s| s.session_id)
                    .collect();
                // One relay watches the Codex sessions of every Senate.
                let all: Vec<String> = {
                    let mut by_senate = lock(&self.codex_sessions);
                    by_senate.insert(self.index, codex);
                    by_senate.values().flatten().cloned().collect()
                };
                let all: Vec<_> = all
                    .into_iter()
                    .filter_map(|session| match self.dedicated_codex_route(&session) {
                        Ok(route) => {
                            self.codex_routes.set(&session, route);
                            Some(session)
                        }
                        Err(error) => {
                            tracing::warn!(%error, session, "could not resolve Codex backend");
                            None
                        }
                    })
                    .collect();
                self.codex_routes.retain(&all);
                self.relay.reconcile(&all);
            }
            Err(e) => tracing::warn!("reading sessions for the approvals relay: {e}"),
        }
    }

    pub(super) async fn answer_desktop_approval(
        &self,
        id: &str,
        decision: crate::approvals::Decision,
        expected: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<crate::approvals::Approval, IpcError> {
        let approval = self.relay
            .answer_with(id, decision, None, |approval| {
                if expected.is_some_and(|expected| approval.received_at != expected) {
                    return Err("The permission prompt changed while awaiting confirmation".into());
                }
                if self
                    .store
                    .session_host(&approval.session_id)
                    .map_err(|e| e.to_string())?
                    .is_some()
                    || self.hosts.unpublished(&approval.session_id)
                {
                    let message = self.locale.pick(
                        "请使用 senate session approve（应用中会话的允许/拒绝按钮），或 senate attach 在托管会话的终端内处理此权限请求。",
                        "Use senate session approve (the session's Allow and Deny buttons in the app), or senate attach to handle this approval in the hosted session's terminal.",
                    );
                    return Err(message.into());
                }
                Ok(())
            })
            .await
            .map_err(IpcError::bad_request)?;
        if self
            .observe
            .as_ref()
            .is_some_and(|registry| registry.is_watched())
            && let Ok(Some(session)) = self.store.session(&approval.session_id)
        {
            self.observe_approval_decided(
                &approval.id,
                &session,
                observe::approval_tool(approval.kind),
                decision,
            );
        }
        Ok(approval)
    }

    pub(super) fn publish(&self, event: WatchEvent) {
        // Nobody watching is not an error.
        let _ = self.watch.send(event);
    }

    /// After a request that may start or end a host: tell watchers when
    /// it went through.
    pub(super) fn sessions_changed(&self, reply: Reply) -> Reply {
        if reply.ok {
            self.publish(WatchEvent::Sessions);
        }
        reply
    }

    pub(super) fn publish_status(&self) {
        if self.watch.receiver_count() == 0 {
            return;
        }
        match self.on_status() {
            Ok(status) => self.publish(WatchEvent::Status(Box::new(status))),
            Err(e) => tracing::debug!("status for watchers: {e}"),
        }
    }

    // ---- the companion session ---------------------------------------------

    /// Whether `item` should go to a companion now (see the module docs):
    /// companions are on and none is running, it is a root question to its
    /// agent not tried yet, and no session of that agent has been active
    /// within `idle_secs`.
    fn companion_wanted(&self, item: &QueueItem, cands: &[&Session]) -> bool {
        let event = &item.event;
        let config = &self.companion_config;
        if !config.enabled
            || !companion_question(event)
            || !event.is_directed_to(&Address::senator(&item.agent))
            || lock(&self.companion).is_some()
            || lock(&self.companion_tried).contains(&item.key())
        {
            return false;
        }
        let idle = chrono::Duration::from_std(config.idle()).unwrap_or(chrono::Duration::MAX);
        let now = chrono::Utc::now();
        cands.iter().all(|s| now - s.last_seen > idle)
    }

    /// Start a companion for `item`: a fork of its agent's latest Claude
    /// Code session on its committee. The item is in flight for it until it
    /// exits. A question for an agent with no Claude Code session on record
    /// (a Codex agent) waits: only Claude Code sessions can be forked.
    fn spawn_companion(self: &Arc<Self>, item: QueueItem) -> Result<(), StoreError> {
        let key = item.key();
        lock(&self.companion_tried).insert(key.clone());
        let committee = item.event.committee.clone();
        let agent = item.agent.clone();
        let base = self.store.current_sessions()?.into_iter().find(|s| {
            s.committee() == Some(&committee)
                && s.agent == agent
                && s.runtime == Runtime::Claude
                && s.transcript_path.is_some()
                && !s.session_id.starts_with(companion::SESSION_PREFIX)
        });
        let Some(base) = base else {
            tracing::info!(
                %agent,
                %committee,
                seq = %item.event.seq,
                "no earlier Claude Code session of this agent on the committee to fork; the \
                 question waits"
            );
            return Ok(());
        };
        let sid = format!("{}{}", companion::SESSION_PREFIX, EventId::new());
        let keys = vec![key];
        if self.store.claim_inflight(&keys, &sid, 1)?.is_empty() {
            return Ok(());
        }
        let notes = format::PushNotes {
            redelivered: item.redelivered,
            ..format::PushNotes::default()
        };
        let event = self.annotate(&agent, item.event);
        let pushed = format::render_push_noting(
            std::slice::from_ref(&event),
            &self.reader(&agent),
            INBOX_MAX_CHARS,
            0,
            notes,
            self.locale,
        );
        let prompt = companion::prompt(&agent, &event, &pushed.text, self.locale);
        *lock(&self.companion) = Some(companion::Running {
            session_id: sid.clone(),
            owner: None,
            agent: agent.clone(),
            committee: committee.clone(),
            root: event.seq,
            cwd: base.cwd.clone(),
            branch: base.branch.clone(),
            git_root: base.git_root.clone(),
            answered: false,
        });
        tracing::info!(
            %committee,
            seq = %event.seq,
            resume = %base.session_id,
            companion = %sid,
            outcome = ?DeliveryOutcome::Spawned,
            "a companion session takes the question"
        );
        let shared = self.clone();
        tokio::spawn(async move {
            let mut command = companion::fork_command(
                &shared.companion_config.claude_bin,
                &base.session_id,
                &shared.host_binary,
                &shared.home,
            );
            shared.config.remove_webhook_secrets(&mut command);
            let outcome = companion::run(
                &shared.companion_config,
                &base.cwd,
                &sid,
                command,
                &prompt,
                |pid| {
                    if let Some(running) = lock(&shared.companion)
                        .as_mut()
                        .filter(|running| running.session_id == sid)
                    {
                        running.owner = kernel_process::inspect(pid)
                            .and_then(|process| {
                                kernel_process::BoundProcess::capture(process.identity)
                            })
                            .ok();
                    }
                },
            )
            .await;
            let answered = lock(&shared.companion)
                .take()
                .is_some_and(|running| running.answered);
            let settled = if answered {
                shared.store.finish_inflight(&keys, &sid, 1, "companion")
            } else {
                shared.store.release(&keys, &sid, 1)
            };
            if let Err(e) = settled {
                tracing::warn!(companion = %sid, "recording the companion's outcome: {e}");
            }
            if answered {
                tracing::info!(companion = %sid, ?outcome, "the companion answered");
            } else {
                tracing::warn!(
                    companion = %sid,
                    ?outcome,
                    "the companion did not answer; the question waits for a session"
                );
            }
            shared.work.notify_one();
        });
        Ok(())
    }

    /// The running companion as a session, if `selector` names it.
    pub(super) fn companion_session(&self, selector: &SessionSelector) -> Option<Session> {
        let sid = selector.session_id.as_deref()?;
        let running = lock(&self.companion);
        let c = running.as_ref().filter(|c| c.session_id == sid)?;
        let now = chrono::Utc::now();
        Some(Session {
            incarnation: 1,
            session_id: c.session_id.clone(),
            runtime: Runtime::Claude,
            agent: c.agent.clone(),
            agent_source: agent::AgentSource::Harness,
            cwd: c.cwd.clone(),
            git_root: c.git_root.clone(),
            branch: c.branch.clone(),
            inferred_committee: None,
            committee_source: None,
            joined_committee: Some(c.committee.clone()),
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            state: SessionState::Live,
            started_at: now,
            last_seen: now,
            socket_ok: None,
        })
    }

    pub(super) fn is_companion(session: &Session) -> bool {
        session.session_id.starts_with(companion::SESSION_PREFIX)
    }

    pub(super) fn is_managed_acp(session: &Session) -> bool {
        managed_acp::is_managed_acp(session)
    }

    pub(super) fn managed_acp_session(&self, selector: &SessionSelector) -> Option<Session> {
        self.managed_acp.session(selector)
    }

    /// A companion may answer and read, nothing else.
    pub(super) fn companion_refusal(&self, request: &Request) -> Option<IpcError> {
        let (op, session) = match request {
            Request::Ask { session, .. } => ("ask", session),
            Request::Join { session, .. } | Request::JoinAs { session, .. } => ("join", session),
            Request::Post { session, .. } => ("post", session),
            Request::Duty { session, .. } => ("duty", session),
            Request::Task { session, .. }
            | Request::BatchReceipt { session, .. }
            | Request::ActionReceipt { session, .. } => ("status", session),
            Request::ThreadMutate { session, .. } => ("thread operation", session),
            Request::Escalate { session, .. } => ("escalate", session),
            Request::Take { session, .. } => ("take", session),
            Request::Inbox { session, .. } => ("inbox", session),
            Request::Checkpoint { session, .. } => ("checkpoint", session),
            Request::Send { session, .. } => ("send", session),
            Request::Secretaries { session, .. } => ("secretaries", session),
            Request::SecretaryWork { session, .. } => ("secretary_work", session),
            Request::SetChair { session, .. } => ("set_chair", session),
            Request::ChairDocket { session } => ("chair(docket)", session),
            Request::ChairLedger { session } => ("chair(ledger)", session),
            Request::Joint(ipc::JointRequest::Propose { session, .. }) => {
                ("joint(propose)", session)
            }
            Request::ChairRoute { session, .. } => ("chair(route)", session),
            Request::ChairCover { session, .. } => ("chair(cover)", session),
            Request::SecretaryCover { session, .. } => ("secretary_cover", session),
            Request::ChairEscalate { session, .. } => ("chair(escalate)", session),
            Request::Spawn { session, .. } => ("spawn", session),
            Request::DeskOpenCommittee { session, .. } => ("open_committee", session),
            Request::Restore { session, .. } => ("restore", session),
            Request::Stop { session, .. } => ("stop", session),
            Request::Terminal { session, .. } => ("terminal", session),
            _ => return None,
        };
        self.companion_session(session).map(|_| {
            IpcError::bad_request(format!(
                "a companion session only answers its question and reads; `{op}` is not for it"
            ))
        })
    }
}

#[cfg(test)]
mod class_tests {
    use super::DeliveryClass::*;
    use super::*;

    fn people() -> People {
        People::new(["wendell".parse().unwrap()])
    }

    fn committee() -> CommitteeId {
        "project".parse().unwrap()
    }

    fn from(who: Address, kind: Kind) -> NewEvent {
        NewEvent::new(committee(), kind, who, "body")
            .to(Address::senator(&"lead".parse::<SenatorName>().unwrap()))
    }

    fn peer() -> Address {
        Address::senator(&"worker".parse::<SenatorName>().unwrap())
    }

    fn person() -> Address {
        Address::senator(&"wendell".parse::<SenatorName>().unwrap())
    }

    fn class_of(event: NewEvent, seq: u64) -> DeliveryClass {
        classify(&event.into_event(Seq(seq), chrono::Utc::now()), &people())
    }

    fn status(state: StatusState) -> StatusPayload {
        StatusPayload::new(state)
    }

    fn status_event(payload: &StatusPayload) -> NewEvent {
        from(peer(), Kind::Status).in_thread(Seq(1)).with_meta(
            StatusPayload::META_KEY,
            serde_json::to_value(payload).unwrap(),
        )
    }

    fn receipt(outcome: Option<serde_json::Value>) -> NewEvent {
        let note = from(Address::Speaker, Kind::Note)
            .in_thread(Seq(1))
            .with_meta(meta::FORWARDED_TO, serde_json::json!("ledger::chair"));
        match outcome {
            Some(outcome) => note.with_meta(meta::DESK_OUTCOME, outcome),
            None => note,
        }
    }

    #[test]
    fn urgent_is_what_a_person_or_the_desk_said_or_a_blocker() {
        for kind in [Kind::Question, Kind::Request, Kind::Note, Kind::Answer] {
            assert_eq!(
                class_of(from(person(), kind.clone()), 2),
                Urgent,
                "{kind:?}"
            );
        }
        // The Speaker's office: a forward, an approval, a cover answer.
        assert_eq!(class_of(from(Address::Speaker, Kind::Request), 2), Urgent);
        assert_eq!(class_of(from(peer(), Kind::Decision), 2), Urgent);
        // A refusal changes what the asker does next.
        let refused = serde_json::json!({"kind": "refused", "destination": "ledger::chair", "committee": "ledger"});
        assert_eq!(class_of(receipt(Some(refused)), 2), Urgent);
        // A message reported not getting through.
        let stuck = from(peer(), Kind::Note).with_meta(meta::DELIVERY_CHECK, serde_json::json!({}));
        assert_eq!(class_of(stuck, 2), Urgent);
        // Escalations, takeovers and blockers.
        let mut escalated = status(StatusState::Processing);
        escalated.escalated_to = Some("wendell".parse().unwrap());
        assert_eq!(class_of(status_event(&escalated), 2), Urgent);
        assert_eq!(
            class_of(status_event(&status(StatusState::Suspended)), 2),
            Urgent
        );
        // A person's words relayed by the office keep their weight.
        let relayed = from(Address::Committee, Kind::Note).with_meta(
            SECRETARY_DELIVERY,
            serde_json::json!({"seq": 4, "human": true}),
        );
        assert_eq!(class_of(relayed, 2), Urgent);
        // Conference rooms keep their own ordering rules.
        let room: senate_core::ConferenceId = "conf-room".parse().unwrap();
        let note = NewEvent::new(room.as_committee_id(), Kind::Note, peer(), "fyi");
        assert_eq!(class_of(note, 2), Urgent);
    }

    #[test]
    fn a_body_saying_urgent_changes_nothing() {
        let shouting = NewEvent::new(
            committee(),
            Kind::Note,
            peer(),
            "URGENT!!! blocker, act now",
        )
        .to(Address::senator(&"lead".parse::<SenatorName>().unwrap()));
        assert_eq!(class_of(shouting, 2), Informational);
        let fake = from(peer(), Kind::Note).with_meta("urgent", serde_json::json!(true));
        assert_eq!(class_of(fake, 2), Informational);
    }

    #[test]
    fn a_peer_question_or_request_blocks_and_the_rest_informs() {
        assert_eq!(class_of(from(peer(), Kind::Question), 2), Blocking);
        assert_eq!(class_of(from(peer(), Kind::Request), 2), Blocking);
        let mut accept = status(StatusState::Active);
        accept.awaiting_acceptance = true;
        assert_eq!(class_of(status_event(&accept), 2), Blocking);
        assert_eq!(
            class_of(from(peer(), Kind::Answer).in_thread(Seq(1)), 2),
            Informational
        );
        assert_eq!(class_of(from(peer(), Kind::Note), 2), Informational);
        assert_eq!(
            class_of(status_event(&status(StatusState::Archived)), 2),
            Informational
        );
        let mut handoff = status(StatusState::Active);
        handoff.next_owner = Some(Address::Chair);
        assert_eq!(class_of(status_event(&handoff), 2), Informational);
    }

    #[test]
    fn bookkeeping_is_only_a_delivered_forward_or_a_routine_tick() {
        assert_eq!(class_of(receipt(None), 2), Bookkeeping);
        let delivered = serde_json::json!({"kind": "delivered", "destination": "ledger::chair", "committee": "ledger", "seq": 9});
        assert_eq!(class_of(receipt(Some(delivered)), 2), Bookkeeping);
        for state in [StatusState::Processing, StatusState::Active] {
            assert_eq!(class_of(status_event(&status(state)), 2), Bookkeeping);
        }
        // Not a receipt: the same words from an agent, or at a thread's root.
        let lookalike = from(peer(), Kind::Note)
            .in_thread(Seq(1))
            .with_meta(meta::FORWARDED_TO, serde_json::json!("ledger::chair"));
        assert_eq!(class_of(lookalike, 2), Informational);
        let root = from(Address::Speaker, Kind::Note)
            .with_meta(meta::FORWARDED_TO, serde_json::json!("ledger::chair"));
        assert_eq!(class_of(root, 2), Urgent);
    }

    #[test]
    fn a_conversation_holds_until_quiet_or_the_cap() {
        let secs = Duration::from_secs;
        let typed = |ago: u64| Conversation {
            typed_ago: secs(ago),
            ..Conversation::default()
        };
        // Typed 5s ago: held 10s more, till the typing debounce ends.
        assert_eq!(
            dialogue_hold(Blocking, secs(5), Some(typed(5))),
            Some(secs(10))
        );
        assert_eq!(
            dialogue_hold(Informational, secs(5), Some(typed(5))),
            Some(secs(10))
        );
        // Near the cap, the cap wins.
        assert_eq!(
            dialogue_hold(Blocking, DIALOGUE_HOLD_CAP - secs(3), Some(typed(1))),
            Some(secs(3))
        );
        // Past the cap, or quiet, or nobody typing: it goes now.
        assert_eq!(
            dialogue_hold(Blocking, DIALOGUE_HOLD_CAP, Some(typed(1))),
            None
        );
        assert_eq!(
            dialogue_hold(
                Informational,
                secs(5),
                Some(typed(DIALOGUE_QUIET.as_secs()))
            ),
            None
        );
        assert_eq!(dialogue_hold(Informational, secs(5), None), None);
        // Urgent and bookkeeping never wait on a conversation.
        assert_eq!(dialogue_hold(Urgent, secs(0), Some(typed(0))), None);
        assert_eq!(dialogue_hold(Bookkeeping, secs(0), Some(typed(0))), None);
    }

    /// An open terminal is not a conversation: an idle session with no
    /// draft lets what waits go once the typing debounce is over, not 90s
    /// after the last keystroke.
    #[test]
    fn an_idle_session_with_no_draft_releases_after_the_typing_debounce() {
        let secs = Duration::from_secs;
        let idle = |ago: Duration| Conversation {
            typed_ago: ago,
            ..Conversation::default()
        };
        // The incident: typed 17s ago, idle, no draft. It goes now.
        assert_eq!(dialogue_hold(Blocking, secs(0), Some(idle(secs(17)))), None);
        assert_eq!(
            dialogue_hold(Informational, secs(0), Some(idle(DIALOGUE_TYPING))),
            None
        );
        // Within the debounce it still waits, only for what is left of it.
        assert_eq!(
            dialogue_hold(Blocking, secs(0), Some(idle(DIALOGUE_TYPING - secs(1)))),
            Some(secs(1))
        );
        // Never as long as the old 90s quiet window.
        assert!(dialogue_hold(Blocking, secs(0), Some(idle(secs(0)))).unwrap() <= DIALOGUE_TYPING);
    }

    #[test]
    fn a_draft_or_the_persons_running_turn_keeps_the_hold() {
        let secs = Duration::from_secs;
        let talk = |ago: u64, draft: bool, turn: bool| Conversation {
            typed_ago: secs(ago),
            draft,
            turn,
        };
        // A line left unsubmitted: held, looked at again soon, past the
        // debounce and past the old quiet window alike.
        for ago in [20, 60, 120] {
            assert_eq!(
                dialogue_hold(Blocking, secs(0), Some(talk(ago, true, false))),
                Some(DIALOGUE_RECHECK),
                "draft, typed {ago}s ago"
            );
        }
        // Typing and a draft: the longer of the two.
        assert_eq!(
            dialogue_hold(Blocking, secs(0), Some(talk(2, true, false))),
            Some(secs(13))
        );
        // The turn the person sent is running: held, looked at again soon.
        assert_eq!(
            dialogue_hold(Informational, secs(0), Some(talk(30, false, true))),
            Some(DIALOGUE_RECHECK)
        );
        // Its last moments: only what is left of the quiet window.
        assert_eq!(
            dialogue_hold(Informational, secs(0), Some(talk(88, false, true))),
            Some(secs(2))
        );
        // A turn long after the last keystroke is not the person's.
        assert_eq!(
            dialogue_hold(Blocking, secs(0), Some(talk(91, false, true))),
            None
        );
        // The draft cleared, the turn over: it goes.
        assert_eq!(
            dialogue_hold(Blocking, secs(0), Some(talk(20, false, false))),
            None
        );
        // The cap still bounds a draft, and urgent never waits on one.
        assert_eq!(
            dialogue_hold(
                Blocking,
                DIALOGUE_HOLD_CAP - secs(1),
                Some(talk(60, true, true))
            ),
            Some(secs(1))
        );
        assert_eq!(
            dialogue_hold(Blocking, DIALOGUE_HOLD_CAP, Some(talk(60, true, true))),
            None
        );
        assert_eq!(
            dialogue_hold(Urgent, secs(0), Some(talk(0, true, true))),
            None
        );
    }

    #[test]
    fn a_turn_is_what_the_program_says_or_else_recent_output() {
        use crate::host::activity::Output;
        use crate::host::evidence::ProgramReport;
        let now = 1_000 * 1_000_000_000;
        let ago = |secs: u64| now - secs * 1_000_000_000;
        let output = |at: u64, program: Option<Program>| Output {
            at,
            startup: false,
            viewed: 0,
            program: program.map(|state| ProgramReport { state, at }),
        };
        assert!(turn_running(&output(ago(60), Some(Program::Working)), now));
        for state in [
            Program::Idle,
            Program::Done,
            Program::Error,
            Program::Blocked,
        ] {
            assert!(
                !turn_running(&output(ago(0), Some(state)), now),
                "{state:?}"
            );
        }
        assert!(turn_running(&output(ago(1), None), now));
        assert!(!turn_running(&output(ago(10), None), now));
        let started = Output {
            startup: true,
            ..output(ago(0), None)
        };
        assert!(!turn_running(&started, now), "no output since it started");
    }

    #[test]
    fn the_hold_remembers_when_it_let_an_item_go() {
        let key: ItemKey = ("worker".parse().unwrap(), committee(), Seq(7));
        let other: ItemKey = ("worker".parse().unwrap(), committee(), Seq(8));
        let holds = DialogueHolds::default();
        let t0 = Instant::now();
        let secs = Duration::from_secs;
        // Never held: nothing to say.
        holds.note(other.clone(), false, t0);
        assert_eq!(holds.released_ago(&other, t0 + secs(5)), None);
        // Held: counts from when it was last seen held.
        holds.note(key.clone(), true, t0);
        holds.note(key.clone(), true, t0 + secs(70));
        assert_eq!(holds.released_ago(&key, t0 + secs(72)), Some(secs(2)));
        // Let go at 73s: counts from then, and later routes do not move it.
        holds.note(key.clone(), false, t0 + secs(73));
        holds.note(key.clone(), false, t0 + secs(80));
        assert_eq!(holds.released_ago(&key, t0 + secs(83)), Some(secs(10)));
        // Past the cap the mark is gone: it no longer changes any count.
        holds.note(other, false, t0 + secs(73) + DIALOGUE_HOLD_CAP + secs(1));
        assert_eq!(
            holds.released_ago(&key, t0 + secs(73) + DIALOGUE_HOLD_CAP + secs(1)),
            None
        );
    }
}

#[cfg(test)]
mod secretary_tests {
    use super::*;

    #[test]
    fn an_office_summon_cannot_fork_a_companion() {
        let question = NewEvent::new(
            default_secretary::committee(),
            Kind::Question,
            Address::Speaker,
            "Review this",
        )
        .to(Address::senator(&default_secretary::alias()));
        let as_event = |event: NewEvent| event.into_event(Seq(1), chrono::Utc::now());
        assert!(companion_question(&as_event(question.clone())));
        assert!(!companion_question(&as_event(
            question.with_meta(SECRETARY_DELIVERY, false.into())
        )));
        assert!(approval_guard::person_only(&Request::EnsureSecretary).is_some());
        assert!(!default_secretary::starts_on(
            default_secretary::Trigger::AgentDeskItem
        ));
    }
}

#[cfg(test)]
#[test]
fn hibernation_wakes_only_for_work_already_routed_to_the_seat() {
    let people = People::new(["alice".parse().unwrap()]);
    let me = "claude-fixture".parse().unwrap();
    let event = |kind| {
        NewEvent::new(
            "project".parse().unwrap(),
            kind,
            Address::Speaker,
            "payload",
        )
        .to(Address::senator(&me))
        .into_event(Seq(5), chrono::Utc::now())
    };
    for kind in [Kind::Question, Kind::Request] {
        assert!(wake_item(&event(kind), &me, &people));
    }
    for kind in [
        Kind::Note,
        Kind::Presence,
        Kind::Status,
        Kind::Checkpoint,
        Kind::Binding,
    ] {
        assert!(!wake_item(&event(kind), &me, &people));
    }
    let mut reply = event(Kind::Answer);
    reply.thread = Some(Seq(1));
    assert!(wake_item(&reply, &me, &people));
    reply.from = Address::senator(&me);
    assert!(!wake_item(&reply, &me, &people));
}
