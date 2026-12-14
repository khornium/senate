//! Multi-hop orchestration of what a person asks the Speaker
//! ([`senate_core::orchestration`]).
//!
//! When the Brain [orchestrates](crate::Brain::orchestrates) on a committee,
//! a `question` or `request` the Speaker relays for a person's `chat` is
//! hop 1 of an orchestration: the relay carries
//! [`meta::ORCHESTRATION`] (who asked, which chat, the hop, the most hops).
//! Each seat's answer is shown under the person's message as any relay's is.
//! Once every seat of the latest hop has answered, or
//! `[speaker.orchestration] hop_timeout_secs` ran out on it, the Brain is
//! asked off the mailbox ([`Brain::orchestrate_followup`](crate::Brain::orchestrate_followup))
//! with the question, every hop's answers and every seat with its duty and
//! presence:
//!
//! - **Dispatch**: the next hop is relayed (same chat, `hop + 1`), its
//!   acknowledgement under the person's message being the hand-off line;
//!   unknown seats are dropped, and none left closes it instead.
//! - **Conclude** (also forced at `max_hops`, on a timeout, and when the
//!   Brain fails): the Speaker's closing `note` with
//!   [`OrchestrationStage::Conclude`]; when it is processed, it is posted
//!   under the person's message with a native mention of them, a person on
//!   the roster or a guest of this platform alike.
//!
//! # Restart safety
//!
//! The state is folded from the log ([`Orchestrations::observe`]); what is
//! in memory (a Brain call in flight, a timer, a timeout seen) is redone
//! from it on load: a complete hop is decided again, an open one gets its
//! timer back from its relay's `ts`. A decision runs from the mailbox after
//! the committee has caught up, so a replayed answer never re-decides a hop
//! already followed. Every append carries an id derived from (committee,
//! chat, hop), so a hop is dispatched, and an orchestration closed, once.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use senate_core::{
    Address, CommitteeId, Event, Kind, NewEvent, OrchestrationMeta, OrchestrationStage, PostTarget,
    SenatorName, Seq, is_provisional, meta,
};
use serde_json::json;
use tracing::warn;

use super::{Engine, STALL_RETRY, Stall, ThoughtKind, Timer, relayed_from};
use crate::actor::SpeakerMsg;
use crate::brain::{
    BrainError, CommitteeSeat, FollowupDecision, OrchestrationFollowup, RelayKind, StageAnswer,
};
use crate::ids::derived_event_id;
use crate::render;

/// One relay of a hop.
#[derive(Debug, Clone)]
pub(super) struct HopRoot {
    seq: Seq,
    ts: DateTime<Utc>,
    asked: String,
    to: Vec<Address>,
    /// The seat in a child Senate it was meant for, as a relay names it
    /// (`<child>::<senator>`).
    child_seat: Option<String>,
    /// Recipients that have not answered yet.
    pending: Vec<Address>,
    /// `(answer seq, who answered, body)`.
    answers: Vec<(Seq, Address, String)>,
    /// In memory: external bot seats whose reply deadline passed with no
    /// reply. The hop stops waiting for them; they stay pending, so the
    /// follow-up and the close name them.
    expired: Vec<Address>,
}

impl HopRoot {
    fn done(&self) -> bool {
        self.pending.iter().all(|a| self.expired.contains(a))
    }
}

/// One orchestration, by the person's chat.
#[derive(Default)]
pub(super) struct Orchestration {
    asker: Option<Address>,
    max_hops: u32,
    hops: BTreeMap<u32, Vec<HopRoot>>,
    concluded: bool,
    /// What a later hop is built from came, in part, from outside the
    /// Senate: an answer written by or for an external bot, a guest, or a
    /// hop put to one. Such a chain never asks anyone to *do* anything: a
    /// request in it goes out as a question.
    tainted_by_external: bool,
    /// In memory: the latest hop's wait.
    timer: Option<Timer>,
    /// In memory: a follow-up is with the Brain.
    thinking: bool,
    /// In memory: the hop whose wait ran out.
    timed_out: Option<u32>,
}

impl Orchestration {
    fn latest(&self) -> Option<(u32, &[HopRoot])> {
        self.hops
            .last_key_value()
            .map(|(hop, roots)| (*hop, roots.as_slice()))
    }

    fn stop_timer(&mut self) {
        if let Some(timer) = self.timer.take() {
            timer.abort();
        }
    }
}

/// Every orchestration of a committee, folded from its log.
#[derive(Default)]
pub(super) struct Orchestrations {
    by_chat: BTreeMap<Seq, Orchestration>,
    /// Relay root → the chat it orchestrates.
    roots: HashMap<Seq, Seq>,
}

/// Who an answer is from: the agent the Speaker (or the built-in session)
/// answered for, else its author.
fn responder(event: &Event, me: Option<&SenatorName>) -> Address {
    match (&event.from, &event.on_behalf_of) {
        (Address::Speaker, Some(behalf)) => behalf.clone(),
        (Address::Senator(from), Some(behalf)) if Some(from) == me => behalf.clone(),
        (from, _) => from.clone(),
    }
}

impl Orchestrations {
    /// Idempotent, like every fold here.
    pub(super) fn observe(&mut self, event: &Event, me: Option<&SenatorName>) {
        if let Some(step) = OrchestrationMeta::of(event) {
            let orchestration = self.by_chat.entry(step.chat_seq).or_default();
            orchestration.asker = Some(step.asker);
            orchestration.max_hops = step.max_hops;
            match step.stage {
                OrchestrationStage::Dispatch
                    if event.thread.is_none()
                        && matches!(event.kind, Kind::Question | Kind::Request) =>
                {
                    if event.to.iter().any(|a| a.as_guest().is_some()) {
                        orchestration.tainted_by_external = true;
                    }
                    let roots = orchestration.hops.entry(step.hop).or_default();
                    if !roots.iter().any(|r| r.seq == event.seq) {
                        roots.push(HopRoot {
                            seq: event.seq,
                            ts: event.ts,
                            asked: event.body.clone(),
                            to: event.to.clone(),
                            child_seat: super::child_seat_of(event),
                            pending: event.to.clone(),
                            answers: Vec::new(),
                            expired: Vec::new(),
                        });
                    }
                    // A new hop: the previous one's wait is over.
                    orchestration.stop_timer();
                    self.roots.insert(event.seq, step.chat_seq);
                }
                OrchestrationStage::Conclude => {
                    orchestration.concluded = true;
                    orchestration.stop_timer();
                }
                OrchestrationStage::Dispatch => {}
            }
            return;
        }
        if event.kind != Kind::Answer || is_provisional(event) {
            return;
        }
        let Some(root_seq) = event.thread else {
            return;
        };
        let Some(chat) = self.roots.get(&root_seq) else {
            return;
        };
        let Some(orchestration) = self.by_chat.get_mut(chat) else {
            return;
        };
        let Some(root) = orchestration
            .hops
            .values_mut()
            .flatten()
            .find(|r| r.seq == root_seq)
        else {
            return;
        };
        if root.answers.iter().any(|(seq, _, _)| *seq == event.seq) {
            return;
        }
        let who = responder(event, me);
        if event.source.as_ref().is_some_and(|s| s.sender_is_bot) || who.as_guest().is_some() {
            orchestration.tainted_by_external = true;
        }
        if let Some(at) = root.pending.iter().position(|a| *a == who) {
            root.pending.remove(at);
        } else if root.to.len() == 1 {
            // Answered for its one seat by someone standing in for it.
            root.pending.clear();
        }
        root.answers.push((event.seq, who, event.body.clone()));
    }

    /// The chat an answer in `root`'s thread is orchestrated for.
    fn chat_of(&self, root: Seq) -> Option<Seq> {
        self.roots.get(&root).copied()
    }

    pub(super) fn shutdown(&mut self) {
        for orchestration in self.by_chat.values_mut() {
            orchestration.stop_timer();
        }
    }
}

/// A seat a next hop may go to, as the relay is written.
struct Reach {
    to: Address,
    /// The seat in a child Senate, for [`meta::INTENDED`].
    intended: Option<senate_core::Locator>,
    /// An external bot seat: called with a query-only question of its own.
    bot: Option<senate_core::ExternalBotSeat>,
}

impl Engine {
    /// The orchestration a relay for `chat` on `committee` starts, when it
    /// is one: a question or a request for a person's chat on its own
    /// committee, where the Brain orchestrates.
    pub(super) fn orchestration_for_relay(
        &self,
        chat: &Event,
        committee: &CommitteeId,
        kind: &Kind,
    ) -> Option<OrchestrationMeta> {
        let settings = &self.config.orchestration;
        (settings.enabled
            && matches!(kind, Kind::Question | Kind::Request)
            && *committee == chat.committee
            && chat.source.as_ref().is_some_and(|s| !s.sender_is_bot)
            && self.brain.orchestrates(committee))
        .then(|| OrchestrationMeta {
            chat_seq: chat.seq,
            asker: chat.from.clone(),
            hop: 1,
            max_hops: settings.max_hops(),
            stage: OrchestrationStage::Dispatch,
            note: None,
            pending: Vec::new(),
        })
    }

    /// What an event processed means for its orchestration: a hop's wait
    /// starts, a hop may be complete, or the closing note is posted.
    pub(super) async fn after_orchestration(&mut self, event: &Event) -> Result<(), Stall> {
        if let Some(step) = OrchestrationMeta::of(event) {
            match step.stage {
                OrchestrationStage::Dispatch if event.thread.is_none() => {
                    self.arm_orchestration(&event.committee, step.chat_seq, step.hop, event.ts);
                    if super::external_bots::call_of(event).is_some() {
                        self.watch_bot_call(&event.committee, step.chat_seq, event.seq);
                    }
                }
                OrchestrationStage::Conclude => self.post_conclusion(event, &step).await?,
                OrchestrationStage::Dispatch => {}
            }
            return Ok(());
        }
        if event.kind == Kind::Answer
            && let Some(root) = event.thread
            && let Some(chat) = self
                .committees
                .get(&event.committee)
                .and_then(|s| s.orchestrations.chat_of(root))
        {
            self.queue_orchestration(&event.committee, chat);
        }
        Ok(())
    }

    /// Re-arm what memory held, after a committee's state is loaded: a
    /// complete hop is decided again, an open one waits out what is left
    /// of its time.
    pub(super) fn rearm_orchestrations(&mut self, committee: &CommitteeId) {
        let Some(state) = self.committees.get(committee) else {
            return;
        };
        let mut due = Vec::new();
        let mut waits = Vec::new();
        let mut calls = Vec::new();
        for (chat, orchestration) in &state.orchestrations.by_chat {
            if orchestration.concluded {
                continue;
            }
            let Some((hop, roots)) = orchestration.latest() else {
                continue;
            };
            for root in roots {
                if root.pending.iter().any(|a| a.as_guest().is_some()) {
                    calls.push((*chat, root.seq));
                }
            }
            if roots.iter().all(HopRoot::done) {
                due.push(*chat);
            } else if let Some(ts) = roots.iter().map(|r| r.ts).min() {
                waits.push((*chat, hop, ts));
            }
        }
        for chat in due {
            self.queue_orchestration(committee, chat);
        }
        for (chat, hop, ts) in waits {
            self.arm_orchestration(committee, chat, hop, ts);
        }
        for (chat, root) in calls {
            self.watch_bot_call(committee, chat, root);
        }
    }

    /// The reply deadline of the call to `bot` at `root` (hop root of
    /// `chat`) passed: the hop stops waiting for it. True when the latest
    /// hop is complete now.
    pub(super) fn expire_bot_call(
        &mut self,
        committee: &CommitteeId,
        chat: Seq,
        root: Seq,
        bot: &Address,
    ) -> bool {
        let Some(orchestration) = self
            .committees
            .get_mut(committee)
            .and_then(|s| s.orchestrations.by_chat.get_mut(&chat))
        else {
            return false;
        };
        if orchestration.concluded {
            return false;
        }
        let Some((hop, hop_root)) = orchestration
            .hops
            .iter_mut()
            .find_map(|(hop, roots)| roots.iter_mut().find(|r| r.seq == root).map(|r| (*hop, r)))
        else {
            return false;
        };
        if !hop_root.pending.contains(bot) || hop_root.expired.contains(bot) {
            return false;
        }
        hop_root.expired.push(bot.clone());
        orchestration
            .latest()
            .is_some_and(|(latest, roots)| latest == hop && roots.iter().all(HopRoot::done))
    }

    /// Decide `chat`'s orchestration from the mailbox.
    pub(super) fn queue_bot_hop(&mut self, committee: &CommitteeId, chat: Seq) {
        self.queue_orchestration(committee, chat);
    }

    fn arm_orchestration(
        &mut self,
        committee: &CommitteeId,
        chat: Seq,
        hop: u32,
        ts: DateTime<Utc>,
    ) {
        let wait = self.config.orchestration.hop_timeout();
        let elapsed = (Utc::now() - ts).to_std().unwrap_or_default();
        let delay = wait.saturating_sub(elapsed);
        let Some(orchestration) = self
            .committees
            .get_mut(committee)
            .and_then(|s| s.orchestrations.by_chat.get_mut(&chat))
        else {
            return;
        };
        if orchestration.concluded || orchestration.latest().map(|(h, _)| h) != Some(hop) {
            return;
        }
        let message = committee.clone();
        let timer = self
            .myself
            .send_after(delay, move || SpeakerMsg::OrchestrationTimeout {
                committee: message,
                chat,
                hop,
            });
        if let Some(previous) = orchestration.timer.replace(timer) {
            previous.abort();
        }
    }

    /// A hop's wait ran out: close with what is in, unless it was answered
    /// or followed meanwhile.
    pub(crate) async fn on_orchestration_timeout(
        &mut self,
        committee: CommitteeId,
        chat: Seq,
        hop: u32,
    ) {
        let Some(orchestration) = self
            .committees
            .get_mut(&committee)
            .and_then(|s| s.orchestrations.by_chat.get_mut(&chat))
        else {
            return;
        };
        orchestration.timer = None;
        if orchestration.concluded || orchestration.latest().map(|(h, _)| h) != Some(hop) {
            return;
        }
        orchestration.timed_out = Some(hop);
        self.queue_orchestration(&committee, chat);
    }

    /// Decide `chat`'s orchestration from the mailbox, behind whatever it
    /// holds: the committee is caught up by then.
    fn queue_orchestration(&mut self, committee: &CommitteeId, chat: Seq) {
        let key = (committee.clone(), chat);
        if !self.orchestration_due.insert(key.clone()) {
            return;
        }
        let due = SpeakerMsg::OrchestrationDue {
            committee: committee.clone(),
            chat,
        };
        if self.myself.send_message(due).is_err() {
            self.orchestration_due.remove(&key);
        }
    }

    /// A hop of `chat`'s orchestration may be in: ask the Brain what next.
    pub(crate) async fn on_orchestration_due(&mut self, committee: CommitteeId, chat: Seq) {
        self.orchestration_due.remove(&(committee.clone(), chat));
        if !self.ensure_loaded(&committee).await {
            return;
        }
        if self.committees.get(&committee).is_some_and(|s| s.paused()) {
            // Not caught up: decide once it is.
            let retry = committee.clone();
            self.myself
                .send_after(STALL_RETRY, move || SpeakerMsg::OrchestrationDue {
                    committee: retry,
                    chat,
                });
            return;
        }
        let Some(orchestration) = self
            .committees
            .get(&committee)
            .and_then(|s| s.orchestrations.by_chat.get(&chat))
        else {
            return;
        };
        if orchestration.concluded || orchestration.thinking {
            return;
        }
        let Some((hop, roots)) = orchestration.latest() else {
            return;
        };
        let timed_out = orchestration.timed_out == Some(hop);
        if !timed_out && !roots.iter().all(HopRoot::done) {
            return;
        }
        let Some(asker) = orchestration.asker.clone() else {
            return;
        };
        let max_hops = orchestration.max_hops;
        let hops: Vec<(u32, HopRoot)> = orchestration
            .hops
            .iter()
            .flat_map(|(hop, roots)| roots.iter().map(|r| (*hop, r.clone())))
            .collect();
        let pending: Vec<Address> = roots.iter().flat_map(|r| r.pending.clone()).collect();
        let input = match self
            .followup_input(
                &committee, chat, asker, hop, max_hops, hops, &pending, timed_out,
            )
            .await
        {
            Ok(input) => input,
            Err(error) => {
                warn!(%committee, %chat, %error, "cannot read an orchestration's context; retrying");
                let retry = committee.clone();
                self.myself
                    .send_after(STALL_RETRY, move || SpeakerMsg::OrchestrationDue {
                        committee: retry,
                        chat,
                    });
                return;
            }
        };
        if let Some(orchestration) = self
            .committees
            .get_mut(&committee)
            .and_then(|s| s.orchestrations.by_chat.get_mut(&chat))
        {
            orchestration.thinking = true;
        }
        let must_conclude = input.must_conclude;
        let brain = std::sync::Arc::clone(&self.brain);
        self.think(
            async move { brain.orchestrate_followup(input).await },
            move |decision| ThoughtKind::FollowedUp {
                committee,
                chat,
                hop,
                must_conclude,
                decision,
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    async fn followup_input(
        &self,
        committee: &CommitteeId,
        chat: Seq,
        asker: Address,
        hop: u32,
        max_hops: u32,
        hops: Vec<(u32, HopRoot)>,
        pending: &[Address],
        timed_out: bool,
    ) -> Result<OrchestrationFollowup, Stall> {
        let question = self
            .hub
            .get(committee, chat)
            .await?
            .map(|e| e.body)
            .unwrap_or_default();
        let stages = hops
            .iter()
            .flat_map(|(hop, root)| {
                root.to.iter().map(move |to| {
                    let said: Vec<&str> = root
                        .answers
                        .iter()
                        .filter(|(_, who, _)| who == to || root.to.len() == 1)
                        .map(|(_, _, body)| body.as_str())
                        .collect();
                    let seat = match (to, &root.child_seat) {
                        (Address::Child { .. }, Some(seat)) => seat.clone(),
                        (Address::Senator(agent), _) => agent.to_string(),
                        (Address::Guest(_), _) => self.shown_seat(committee, to),
                        (other, _) => other.to_string(),
                    };
                    StageAnswer {
                        hop: *hop,
                        shown: self.shown_seat(committee, to),
                        seat,
                        asked: root.asked.clone(),
                        answer: (!said.is_empty()).then(|| said.join("\n\n")),
                    }
                })
            })
            .collect();
        let head = hops
            .iter()
            .flat_map(|(_, r)| r.answers.iter().map(|(seq, _, _)| *seq))
            .max()
            .unwrap_or(chat);
        Ok(OrchestrationFollowup {
            committee: committee.clone(),
            locale: self.locale(committee),
            asker,
            question,
            stages,
            seats: self.committee_seats(committee).await,
            hop,
            max_hops,
            pending: pending
                .iter()
                .map(|a| self.shown_seat(committee, a))
                .collect(),
            must_conclude: timed_out || hop >= max_hops,
            context: self.context(committee, head.next()).await?,
        })
    }

    /// What the Brain decided for a hop: the next one, or the close.
    pub(crate) async fn on_followed_up(
        &mut self,
        committee: CommitteeId,
        chat: Seq,
        hop: u32,
        must_conclude: bool,
        decision: Result<FollowupDecision, BrainError>,
    ) {
        let Some(orchestration) = self
            .committees
            .get_mut(&committee)
            .and_then(|s| s.orchestrations.by_chat.get_mut(&chat))
        else {
            return;
        };
        orchestration.thinking = false;
        if orchestration.concluded || orchestration.latest().map(|(h, _)| h) != Some(hop) {
            return; // closed, or followed, meanwhile
        }
        let pending: Vec<Address> = orchestration
            .latest()
            .map(|(_, roots)| roots.iter().flat_map(|r| r.pending.clone()).collect())
            .unwrap_or_default();
        let result = match decision {
            Ok(FollowupDecision::Dispatch {
                targets,
                kind,
                body,
                note,
            }) if !must_conclude => {
                match self
                    .dispatch_hop(&committee, chat, hop + 1, &targets, kind, &body, note)
                    .await
                {
                    Ok(true) => Ok(()),
                    Ok(false) => self.conclude(&committee, chat, hop, None, &pending).await,
                    Err(stall) => Err(stall),
                }
            }
            Ok(FollowupDecision::Conclude { summary }) if !summary.trim().is_empty() => {
                self.conclude(&committee, chat, hop, Some(summary), &pending)
                    .await
            }
            Ok(_) => self.conclude(&committee, chat, hop, None, &pending).await,
            Err(error) => {
                warn!(%committee, %chat, %error, "no follow-up from the brain; closing with what is in");
                self.conclude(&committee, chat, hop, None, &pending).await
            }
        };
        match result {
            // Appended: it is acted on when the committee reaches it.
            Ok(()) => self.catch_up(&committee).await,
            Err(stall) => {
                warn!(%committee, %chat, error = %stall, "orchestration step not written; retrying");
                let retry = committee.clone();
                self.myself
                    .send_after(STALL_RETRY, move || SpeakerMsg::OrchestrationDue {
                        committee: retry,
                        chat,
                    });
            }
        }
    }

    /// The seats on `committee` that `targets` name, as a relay reaches
    /// them; unknown ones left out.
    async fn reach_seats(&self, committee: &CommitteeId, targets: &[String]) -> Vec<Reach> {
        let seats: Vec<CommitteeSeat> = self.committee_seats(committee).await;
        let mut reach: Vec<Reach> = Vec::new();
        for target in targets {
            let target = target.trim();
            if let Some(bot) = self.bot_seat_named(committee, target) {
                let Some(to) = bot.address() else {
                    continue;
                };
                if !reach.iter().any(|r| r.to == to) {
                    reach.push(Reach {
                        to,
                        intended: None,
                        bot: Some(bot),
                    });
                }
                continue;
            }
            let Some(seat) = seats
                .iter()
                .find(|s| s.target == target || s.shown.as_deref() == Some(target))
            else {
                warn!(%committee, target, "an orchestration hop names no seat here; left out");
                continue;
            };
            let found = match seat.target.split_once("::") {
                Some((child, senator)) => {
                    let (Ok(senate), Ok(seat)) = (
                        senate_core::Name::new(child),
                        senator.parse::<SenatorName>(),
                    ) else {
                        continue;
                    };
                    let target = super::route::ChildTarget {
                        senate: senate.clone(),
                        committee: committee.clone(),
                        seat: Some(seat.clone()),
                    };
                    Reach {
                        intended: self.seat_locator(&target, &seat),
                        to: Address::child(senate, committee.clone()),
                        bot: None,
                    }
                }
                None => {
                    let Ok(agent) = seat.target.parse::<SenatorName>() else {
                        continue;
                    };
                    Reach {
                        to: Address::Senator(agent),
                        intended: None,
                        bot: None,
                    }
                }
            };
            if !reach
                .iter()
                .any(|r| r.to == found.to && r.intended == found.intended)
            {
                reach.push(found);
            }
        }
        reach
    }

    /// Relay hop `hop` of `chat`'s orchestration. False when no seat named
    /// is here (nothing was written).
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_hop(
        &mut self,
        committee: &CommitteeId,
        chat_seq: Seq,
        hop: u32,
        targets: &[String],
        kind: RelayKind,
        body: &str,
        note: Option<String>,
    ) -> Result<bool, Stall> {
        let body = body.trim();
        let Some(chat) = self.hub.get(committee, chat_seq).await? else {
            return Ok(false);
        };
        if chat.source.as_ref().is_some_and(|s| s.sender_is_bot) {
            return Ok(false);
        }
        let reach = self.reach_seats(committee, targets).await;
        if reach.is_empty() || body.is_empty() {
            return Ok(false);
        }
        let Some(orchestration) = self
            .committees
            .get(committee)
            .and_then(|s| s.orchestrations.by_chat.get(&chat_seq))
        else {
            return Ok(false);
        };
        let step = OrchestrationMeta {
            chat_seq,
            asker: orchestration
                .asker
                .clone()
                .unwrap_or_else(|| chat.from.clone()),
            hop,
            max_hops: orchestration.max_hops,
            stage: OrchestrationStage::Dispatch,
            note,
            pending: Vec::new(),
        };
        // The taint ceiling: a chain that read anything from outside the
        // Senate, or that puts this hop to an external bot, only asks.
        let tainted =
            orchestration.tainted_by_external || reach.iter().any(|seat| seat.bot.is_some());
        let kind = match kind {
            RelayKind::Request if !tainted => Kind::Request,
            RelayKind::Request | RelayKind::Question | RelayKind::Note => Kind::Question,
        };
        let key = [
            "orchestration-hop",
            committee.as_str(),
            &chat_seq.to_string(),
            &hop.to_string(),
        ];
        let mut relay = NewEvent::new(committee.clone(), kind.clone(), Address::Speaker, body)
            .with_id(derived_event_id(&key))
            .on_behalf_of(chat.from.clone())
            .with_meta(meta::RELAYED_FROM, json!(chat_seq.0))
            .with_meta(meta::ORCHESTRATION, step.value());
        if let Some(source) = &chat.source {
            relay = relay.with_source(source.clone());
        }
        let split = reach.len() > 1;
        let mut ordinary = Vec::new();
        let mut relays = Vec::new();
        for seat in reach {
            if let Some(bot) = &seat.bot {
                relays.extend(self.bot_call(&relay, bot, chat_seq, hop));
                continue;
            }
            match seat.intended {
                Some(intended) => {
                    let mut directed = relay
                        .clone()
                        .to(seat.to)
                        .with_meta(meta::INTENDED, json!(intended.to_string()));
                    if split {
                        let seat_key = intended.to_string();
                        let mut keyed = key.to_vec();
                        keyed.push(&seat_key);
                        directed = directed.with_id(derived_event_id(&keyed));
                    }
                    relays.push(directed);
                }
                None => ordinary.push(seat.to),
            }
        }
        if !ordinary.is_empty() {
            let mut ordinary_relay = relay.with_to(ordinary);
            if kind == Kind::Request
                && ordinary_relay
                    .to
                    .iter()
                    .any(|a| self.roster.is_agent_address(a))
            {
                // A later hop's request is the Brain's own words, never
                // the person's: neither their own agent nor a seat grant
                // releases it. A person approves it first.
                let triage = super::tasks::ruled(
                    senate_core::TriageVerdict::NeedsHuman,
                    super::tasks::RULE_REQUEST,
                    render::request_rule_reason(self.locale(committee)),
                );
                ordinary_relay = ordinary_relay.with_meta(meta::TRIAGE, triage.value());
            }
            relays.push(ordinary_relay);
        }
        for event in relays {
            self.append(event).await?;
        }
        Ok(true)
    }

    /// Close `chat`'s orchestration: the closing note, posted with a mention
    /// of who asked when the committee reaches it. `summary` is the Brain's;
    /// `None` says what is in, in the Speaker's own words.
    async fn conclude(
        &mut self,
        committee: &CommitteeId,
        chat_seq: Seq,
        hop: u32,
        summary: Option<String>,
        pending: &[Address],
    ) -> Result<(), Stall> {
        let Some(orchestration) = self
            .committees
            .get(committee)
            .and_then(|s| s.orchestrations.by_chat.get(&chat_seq))
        else {
            return Ok(());
        };
        let Some(asker) = orchestration.asker.clone() else {
            return Ok(());
        };
        let l = self.locale(committee);
        let pending: Vec<String> = pending
            .iter()
            .map(|a| self.shown_seat(committee, a))
            .collect();
        let body = match summary {
            Some(summary) => summary,
            None => {
                let answered: Vec<(String, String)> = orchestration
                    .hops
                    .values()
                    .flatten()
                    .flat_map(|root| root.answers.iter())
                    .map(|(_, who, body)| (self.shown_seat(committee, who), render::excerpt(body)))
                    .collect();
                render::orchestration_fallback(l, &answered)
            }
        };
        let step = OrchestrationMeta {
            chat_seq,
            asker,
            hop,
            max_hops: orchestration.max_hops,
            stage: OrchestrationStage::Conclude,
            note: None,
            pending,
        };
        let source = self
            .hub
            .get(committee, chat_seq)
            .await?
            .and_then(|chat| chat.source);
        let mut note = NewEvent::new(committee.clone(), Kind::Note, Address::Speaker, body)
            .with_id(derived_event_id(&[
                "orchestration-conclude",
                committee.as_str(),
                &chat_seq.to_string(),
            ]))
            .with_meta(meta::ORCHESTRATION, step.value());
        if let Some(source) = source {
            note = note.with_source(source);
        }
        self.append(note).await?;
        Ok(())
    }

    /// The closing note, under the person's message, mentioning them.
    async fn post_conclusion(
        &mut self,
        event: &Event,
        step: &OrchestrationMeta,
    ) -> Result<(), Stall> {
        let platform = self.surface.platform().to_owned();
        let Some(chat) = self.hub.get(&event.committee, step.chat_seq).await? else {
            return Ok(());
        };
        let (Some(mirror), Some(source)) = (
            chat.mirror.filter(|m| m.platform == platform),
            chat.source.filter(|s| s.platform == platform),
        ) else {
            return Ok(());
        };
        let l = self.locale(&event.committee);
        let text = render::orchestration_conclusion(l, &event.body, &step.pending);
        let to = PostTarget::Reply {
            message_ref: mirror.message_ref,
            in_thread: true,
        };
        self.post_mention_address(event, to, source.group_id, &step.asker, &text)
            .await
    }
}

/// Whether `event` is a relay of a later hop: its acknowledgement is the
/// hand-off line.
pub(super) fn handoff_of(event: &Event) -> Option<OrchestrationMeta> {
    relayed_from(event)?;
    OrchestrationMeta::of(event).filter(|step| {
        step.stage == OrchestrationStage::Dispatch && step.hop > 1 && event.thread.is_none()
    })
}
