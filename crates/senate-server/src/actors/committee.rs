//! `CommitteeActor`: the single writer of one committee's log.
//!
//! Every append for the committee goes through this actor's mailbox, so appends
//! commit one at a time, in mailbox order. After a commit the actor fans the
//! event out — to each [`AgentProxy`], to every watcher (a stream opened by
//! a person who is only reading, which has no presence), and to the
//! process-wide broadcast behind `Hub::subscribe` — before it handles the next message. That ordering is
//! what makes the SSE replay gap-free: once an `Attach` has been handled,
//! every later commit reaches the new stream, and every earlier one is already
//! in the store.
//!
//! An append whose commit succeeded but whose result was lost (the store
//! reported an error after the commit) is not fanned out then. Its retry
//! comes back `duplicate`, and the actor fans it out at that point if its seq
//! is beyond everything fanned out so far, so live consumers see it without
//! waiting for the next gap. `fanned` is that high-water mark, so nothing is
//! fanned out twice.
//!
//! The actor keeps no state the store cannot rebuild (the leases included): `fanned` is reloaded
//! from the store's head in `pre_start` (a restarted writer cannot tell what
//! its predecessor fanned out, and its clients replay from the store anyway),
//! and the proxies (with their live connections) die with it, so their clients
//! reconnect and replay.
//!
//! # Presence
//!
//! The writer also owns its committee's leases ([`super::lease`]): every
//! [`LeaseTiming::tick`], after a heartbeat and after a stream attaches, it
//! asks [`Leases`] which presence transitions are due and commits each as a
//! `presence` event through the same path as an append. Its leases are
//! rebuilt from the log's `presence` events in `pre_start`.
//!
//! [`AgentProxy`]: super::proxy::AgentProxy

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Instant;

use ractor::{Actor, ActorProcessingErr, ActorRef, MessagingErr, RpcReplyPort, SupervisionEvent};
use senate_core::api::{
    CommitteeArchiveInfo, CommitteeSeatInfo, CommitteeVisibilityInfo, ExternalBotSeatInfo,
    Heartbeat,
};
use senate_core::hub::SCAN_PAGE;
use senate_core::{
    Address, AgentPresence, Appended, ArchiveFold, ChairPayload, CommitteeArchive, CommitteeId,
    CommitteeSeatAction, CommitteeSeatChange, CommitteeSeatPolicy, CommitteeSeatPolicyChange,
    CommitteeSeats, CommitteeVisibility, Event, EventId, ExternalBotSeatChange,
    ExternalBotSeatFold, HubError, Kind, Locale, Name, NewEvent, People, PresenceBoard,
    PresencePayload, SeatPolicyFold, SenatorName, Seq, VisibilityFold, presence_event,
    reassign_event,
};
use senate_log::{LogError, LogStore};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

use super::lease::{LeaseTiming, Leases};
use super::presence::{ConnId, Presence};
use super::proxy::{AgentProxy, ProxyArgs, ProxyMsg};
use crate::chairs::ChairView;
use crate::seats::Seats;

/// Snapshot of a committee's folded runtime seat policy override and initial binder.
#[derive(Debug, Clone)]
pub(crate) struct SeatPolicySnapshot {
    pub override_policy: Option<CommitteeSeatPolicy>,
    pub updated_by: Option<Name>,
    pub seq: Option<Seq>,
    pub initial_binder: Option<Name>,
}

/// How the writer's refusal of a stale proposal write starts: the HTTP
/// API answers it 409.
pub(crate) const PROPOSAL_CONFLICT: &str = "proposal conflict: ";

pub(crate) enum CommitteeMsg {
    Append(Box<NewEvent>, RpcReplyPort<Result<Appended, LogError>>),
    SetChair {
        senator: SenatorName,
        by: Address,
        locale: Locale,
        reply: RpcReplyPort<Result<(), LogError>>,
    },
    /// Register a live stream for `agent`. Replies with the proxy that owns it
    /// once every later commit is guaranteed to reach `sender`.
    Attach {
        agent: SenatorName,
        conn: ConnId,
        sender: mpsc::Sender<Arc<Event>>,
        reply: RpcReplyPort<Result<ActorRef<ProxyMsg>, HubError>>,
    },
    /// Register a live stream with no agent behind it: nothing in presence
    /// follows from it. Replies once every later commit reaches `sender`.
    Watch {
        conn: ConnId,
        person: Option<Name>,
        sender: mpsc::Sender<Arc<Event>>,
        reply: RpcReplyPort<()>,
    },
    /// `agent` took a seat on this committee (first contact: a stream, a
    /// heartbeat or a cursor; a write as the agent is its own seat). Replies
    /// once the seat is in the log, when it needed to be.
    Contact(SenatorName, RpcReplyPort<()>),
    /// Re-evaluate every lease.
    PresenceTick,
    /// Record activity and re-evaluate the lease in seat-change order.
    Heartbeat(Heartbeat, RpcReplyPort<Result<bool, LogError>>),
    IsUnseated(SenatorName, RpcReplyPort<bool>),
    RetiredSeats(RpcReplyPort<Vec<(SenatorName, Seq)>>),
    /// Whether the committee is archived: the seq it was archived at.
    IsArchived(RpcReplyPort<Option<Seq>>),
    /// Archive or unarchive the committee (the Speaker in person, checked
    /// by the caller). Refused while an agent is connected to it.
    SetArchive {
        change: CommitteeArchive,
        id: EventId,
        locale: Locale,
        reply: RpcReplyPort<Result<CommitteeArchiveInfo, LogError>>,
    },
    /// Current visibility (public vs private, owner, members).
    Visibility(RpcReplyPort<CommitteeVisibilityInfo>),
    /// Change visibility (public vs private, owner, members); evicts
    /// unauthorized streams before writing the event.
    SetVisibility {
        change: CommitteeVisibility,
        id: EventId,
        locale: Locale,
        reply: RpcReplyPort<Result<CommitteeVisibilityInfo, LogError>>,
    },
    /// Current runtime seat-policy override folded from the log, plus the first
    /// human binder (fallback committee owner when no explicit owners are set).
    SeatPolicy(RpcReplyPort<SeatPolicySnapshot>),
    /// Set or clear (`policy: None`) the committee's runtime seat-policy override.
    SetSeatPolicy {
        change: CommitteeSeatPolicyChange,
        id: EventId,
        locale: Locale,
        reply: RpcReplyPort<Result<SeatPolicySnapshot, LogError>>,
    },
    /// The committee's external bot seats, folded from its log.
    ExternalBotSeats(RpcReplyPort<ExternalBotSeatFold>),
    /// Register or unseat an external bot seat (authorization, alias and
    /// quota checked by the caller); the generation is set here.
    SetExternalBotSeat {
        change: ExternalBotSeatChange,
        id: EventId,
        locale: Locale,
        reply: RpcReplyPort<Result<ExternalBotSeatInfo, LogError>>,
    },
    SetSeat {
        change: CommitteeSeatChange,
        id: EventId,
        locale: Locale,
        reply: RpcReplyPort<Result<(CommitteeSeatInfo, bool), LogError>>,
    },
    /// Each agent's presence, lag measured against the head.
    Presence(RpcReplyPort<(Seq, Vec<AgentPresence>)>),
    /// The Speaker picked up for an away agent.
    TakeOver {
        agent: SenatorName,
        reply: RpcReplyPort<Result<Option<Event>, String>>,
    },
    /// A person, through the Speaker, hands `agent`'s work to `new_owner`
    /// (or back to the agent itself).
    Reassign {
        agent: SenatorName,
        new_owner: SenatorName,
        by: Name,
        reply: RpcReplyPort<Result<Option<Event>, String>>,
    },
}

pub(crate) struct CommitteeArgs {
    pub committee: CommitteeId,
    pub store: Arc<dyn LogStore>,
    pub events: broadcast::Sender<Event>,
    pub presence: Arc<Presence>,
    pub leases: LeaseTiming,
    /// The Senate's seats: agents found in the log at start are seated again.
    pub seats: Arc<Seats>,
}

pub(crate) struct CommitteeState {
    args: CommitteeArgs,
    /// Highest seq fanned out, or the store's head when this writer started.
    fanned: Seq,
    proxies: HashMap<SenatorName, ActorRef<ProxyMsg>>,
    /// Streams of people who are only reading (carrying who opened each).
    watchers: Vec<(ConnId, Option<Name>, mpsc::Sender<Arc<Event>>)>,
    leases: Leases,
    seats: CommitteeSeats,
    /// Restored from durable heartbeats and explicit seats, independent of leases.
    joined: BTreeSet<SenatorName>,
    chair: ChairView,
    /// Whether the committee is archived ([`CommitteeArchive`]).
    archive: ArchiveFold,
    /// Whether the committee is private and who may access it ([`CommitteeVisibility`]).
    visibility: VisibilityFold,
    /// Runtime seat admission & duplicate-duty policy override ([`CommitteeSeatPolicyChange`]).
    seat_policy: SeatPolicyFold,
    /// External bot seats ([`ExternalBotSeatChange`]).
    bot_seats: ExternalBotSeatFold,
    ticker: Option<JoinHandle<()>>,
    /// Whether the log already shows an agent's seat (a `presence`, or an
    /// event written as an agent). The first agent's seat makes it the
    /// chair, so it is written once, for the first agent only.
    seat_logged: bool,
}

pub(crate) struct CommitteeActor;

impl CommitteeState {
    async fn proxy(
        &mut self,
        myself: &ActorRef<CommitteeMsg>,
        agent: &SenatorName,
    ) -> Result<ActorRef<ProxyMsg>, ActorProcessingErr> {
        if let Some(proxy) = self.proxies.get(agent) {
            return Ok(proxy.clone());
        }
        let (proxy, _) = Actor::spawn_linked(
            None,
            AgentProxy,
            ProxyArgs {
                committee: self.args.committee.clone(),
                agent: agent.clone(),
                presence: self.args.presence.clone(),
            },
            myself.get_cell(),
        )
        .await?;
        self.proxies.insert(agent.clone(), proxy.clone());
        Ok(proxy)
    }

    async fn attach(
        &mut self,
        myself: &ActorRef<CommitteeMsg>,
        agent: SenatorName,
        conn: ConnId,
        sender: mpsc::Sender<Arc<Event>>,
    ) -> Result<ActorRef<ProxyMsg>, ActorProcessingErr> {
        let proxy = self.proxy(myself, &agent).await?;
        match proxy.cast(ProxyMsg::Attach { conn, sender }) {
            Ok(()) => Ok(proxy),
            // The proxy stopped and its exit notice is still queued behind
            // this message: replace it now.
            Err(MessagingErr::SendErr(message)) => {
                self.proxies.remove(&agent);
                let proxy = self.proxy(myself, &agent).await?;
                proxy
                    .cast(message)
                    .map_err(|_| "a freshly spawned agent proxy refused its first attach")?;
                Ok(proxy)
            }
            Err(_) => Err("agent proxy mailbox is closed".into()),
        }
    }

    fn fan_out(&mut self, event: &Event) {
        let shared = Arc::new(event.clone());
        self.proxies
            .retain(|_, proxy| proxy.cast(ProxyMsg::Deliver(shared.clone())).is_ok());
        // A watcher that is full or gone is dropped; a full one replays from
        // its `Last-Event-ID` like a slow agent stream.
        self.watchers
            .retain(|(_, _, sender)| sender.try_send(shared.clone()).is_ok());
        // `send` only fails when nobody subscribed, which is not an error.
        if self.args.events.send(event.clone()).is_err() {
            tracing::trace!(committee = %self.args.committee, "no hub subscribers");
        }
    }

    /// Commit one event and fan it out (see the module docs on `fanned`).
    async fn commit(&mut self, event: NewEvent) -> Result<Appended, LogError> {
        if event.committee != self.args.committee {
            return Err(LogError::Invalid(format!(
                "event for {} sent to the writer of {}",
                event.committee, self.args.committee
            )));
        }
        let result = self.args.store.append(event).await;
        if let Ok(appended) = &result {
            let seq = appended.event.seq;
            self.observe_seat(&appended.event);
            self.chair.observe(&appended.event);
            self.archive.observe(&appended.event);
            self.visibility.observe(&appended.event);
            self.seat_policy.observe(&appended.event);
            self.bot_seats.observe(&appended.event);
            if !appended.duplicate && seq != self.fanned.next() {
                tracing::warn!(
                    committee = %self.args.committee,
                    fanned = %self.fanned,
                    %seq,
                    "seq skipped ahead of the last fanned-out event \
                     (a commit whose result was lost, or another server writing this log)"
                );
            }
            // Every new event, and a duplicate beyond the high-water
            // mark: the retry of a commit whose result was lost.
            if !appended.duplicate || seq > self.fanned {
                if appended.duplicate {
                    tracing::info!(
                        committee = %self.args.committee,
                        %seq,
                        "fanning out a retried append whose commit result was lost"
                    );
                }
                self.fanned = self.fanned.max(seq);
                self.fan_out(&appended.event);
            }
        }
        result
    }

    /// A v1 proposal's revision, or a vote on it, is refused unless the
    /// proposal is still open; a vote also unless it names the current
    /// revision. Refusals start with [`PROPOSAL_CONFLICT`]. A retry of an
    /// event already in the thread passes (the store answers it as a
    /// duplicate).
    async fn check_proposal_thread(&self, event: &NewEvent) -> Result<(), LogError> {
        let Some(root) = event.thread else {
            return Ok(());
        };
        let revises = event.kind == Kind::Note
            && matches!(senate_core::ProposalPayload::of_new(event), Some(Ok(_)));
        let vote = senate_core::ProposalVote::of_new(event);
        if !revises && vote.is_none() {
            return Ok(());
        }
        let thread = self.args.store.thread(&self.args.committee, root).await?;
        if thread.iter().any(|e| e.id == event.id) {
            return Ok(());
        }
        let mut fold = senate_core::ProposalFold::new();
        for e in &thread {
            fold.observe(e);
        }
        let Some(proposal) = fold.get(root).filter(|p| !p.legacy) else {
            return Err(LogError::Invalid(format!(
                "seq {root} is not a v1 proposal"
            )));
        };
        if proposal.state.is_terminal() {
            return Err(LogError::Invalid(format!(
                "{PROPOSAL_CONFLICT}proposal #{root} is already {:?}; it takes no more revisions or votes",
                proposal.state
            )));
        }
        match vote {
            Some(Err(error)) => Err(LogError::Invalid(format!(
                "meta.{} is not a proposal vote: {error}",
                senate_core::meta::PROPOSAL_VOTE
            ))),
            Some(Ok(vote)) if vote.revision() != &proposal.revision => {
                Err(LogError::Invalid(format!(
                    "{PROPOSAL_CONFLICT}proposal #{root} is at revision {}, not {}",
                    proposal.revision,
                    vote.revision()
                )))
            }
            _ => Ok(()),
        }
    }

    /// What an archived committee says to what it refuses.
    fn archived_refusal(&self) -> String {
        let c = &self.args.committee;
        format!("committee {c} is archived; `senate committees unarchive {c}` restores it")
    }

    /// Archive or unarchive: one event from the server, unless the
    /// committee already is so. Archiving is refused while any agent is
    /// connected to it (a stream or a recent heartbeat), naming them.
    async fn set_archive(
        &mut self,
        change: CommitteeArchive,
        id: EventId,
        locale: Locale,
    ) -> Result<CommitteeArchiveInfo, LogError> {
        let committee = self.args.committee.clone();
        if self.archive.archived().is_some() == change.archived {
            return Ok(CommitteeArchiveInfo {
                committee,
                archived: change.archived,
                seq: None,
            });
        }
        if change.archived {
            let mut connected = self.args.presence.agents_on(&committee);
            connected.sort();
            connected.dedup();
            if !connected.is_empty() {
                let list = connected
                    .iter()
                    .map(|a| Address::senator(a).in_text())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(LogError::Invalid(format!(
                    "committee {committee} still has agents connected ({list}); stop their sessions first"
                )));
            }
        }
        let by = &change.by;
        let body = match (change.archived, locale) {
            (true, Locale::Zh) => format!("{by} 归档了委员会 `{committee}`。"),
            (true, Locale::En) => format!("{by} archived the committee `{committee}`."),
            (false, Locale::Zh) => format!("{by} 取消了委员会 `{committee}` 的归档。"),
            (false, Locale::En) => format!("{by} unarchived the committee `{committee}`."),
        };
        let archived = change.archived;
        let appended = self
            .commit(change.event(committee.clone(), id, body))
            .await?;
        Ok(CommitteeArchiveInfo {
            committee,
            archived,
            seq: Some(appended.event.seq),
        })
    }

    async fn set_visibility(
        &mut self,
        mut change: CommitteeVisibility,
        id: EventId,
        locale: Locale,
    ) -> Result<CommitteeVisibilityInfo, LogError> {
        let committee = self.args.committee.clone();
        let mut normalized: BTreeSet<Name> = change.members.iter().cloned().collect();
        if change.private {
            if let Some(owner) = &change.owner {
                normalized.insert(owner.clone());
            }
        } else {
            normalized.clear();
        }
        change.members = normalized.iter().cloned().collect();

        let current = self.visibility.info(committee.clone());
        if current.private == change.private
            && current.owner == change.owner
            && current.members == change.members
            && self.visibility.changed_at().is_some()
        {
            return Ok(CommitteeVisibilityInfo {
                seq: None,
                ..current
            });
        }

        // Before committing the visibility event, sever any live watcher or
        // agent stream that is no longer authorized so evicted clients do not
        // receive the visibility event or anything that follows.
        if change.private {
            let allowed = |person: &Name| {
                normalized.contains(person) || change.owner.as_ref() == Some(person)
            };
            self.watchers
                .retain(|(_, person, _)| person.as_ref().is_some_and(allowed));
            let roster = self.args.seats.snapshot();
            let evicted: Vec<SenatorName> = self
                .proxies
                .keys()
                .filter(|agent| !roster.owner_of(agent).is_some_and(allowed))
                .cloned()
                .collect();
            for agent in evicted {
                if let Some(proxy) = self.proxies.remove(&agent) {
                    let _ = proxy.cast(ProxyMsg::Disconnect);
                }
            }
        }

        let by = &change.by;
        let body = match (change.private, locale) {
            (true, Locale::Zh) => format!("{by} 将委员会 `{committee}` 设为私密。"),
            (true, Locale::En) => format!("{by} made committee `{committee}` private."),
            (false, Locale::Zh) => format!("{by} 将委员会 `{committee}` 恢复为公开。"),
            (false, Locale::En) => format!("{by} made committee `{committee}` public."),
        };
        let appended = self
            .commit(change.event(committee.clone(), id, body))
            .await?;
        let mut info = self.visibility.info(committee);
        info.seq = Some(appended.event.seq);
        Ok(info)
    }

    async fn set_chair(
        &mut self,
        senator: SenatorName,
        by: Address,
        locale: Locale,
    ) -> Result<(), LogError> {
        let committee = &self.args.committee;
        if self.seats.is_unseated(&senator) {
            return Err(LogError::Invalid(format!(
                "{senator} must explicitly join {committee} before chairing"
            )));
        }
        let incoming = Address::senator(&senator);
        let mut event = NewEvent::new(committee.clone(), Kind::Note, Address::Committee, "")
            .with_meta(ChairPayload::META_KEY, ChairPayload { senator }.value());
        let current = self.chair.chair().map(|(chair, _)| Address::senator(chair));
        let by = by.in_text();
        // Both chairs receive the same log event that changes the role.
        match current {
            Some(outgoing) if outgoing != incoming => {
                let new = incoming.in_text();
                let old = outgoing.in_text();
                event.body = match locale {
                    Locale::Zh => format!(
                        "{new} 现任委员会 `{committee}` 的主席（chair）。{by} 免去了 {old} 的主席职务，{old} 仍是委员会成员。"
                    ),
                    Locale::En => format!(
                        "{new} now chairs the committee `{committee}`. {old} has been replaced as chair by {by} and remains a committee member."
                    ),
                };
                event.to = vec![incoming, outgoing];
            }
            None => {
                let new = incoming.in_text();
                event.body = match locale {
                    Locale::Zh => {
                        format!("{by} 任命 {new} 为委员会 `{committee}` 的主席（chair）。")
                    }
                    Locale::En => {
                        format!("{by} appointed {new} to chair the committee `{committee}`.")
                    }
                };
                event.to = vec![incoming];
            }
            Some(_) => {}
        }
        self.commit(event).await.map(|_| ())
    }

    fn observe_seat(&mut self, event: &Event) {
        let Some(change) = CommitteeSeatChange::of(event) else {
            return;
        };
        if !self.seats.apply(&change, event.seq) {
            return;
        }
        let unseated = change.action == CommitteeSeatAction::Unseat;
        self.args
            .presence
            .set_unseated(&self.args.committee, &change.senator, unseated);
        if unseated {
            self.joined.remove(&change.senator);
            if let Some(proxy) = self.proxies.remove(&change.senator)
                && proxy
                    .cast(ProxyMsg::Retire(Arc::new(event.clone())))
                    .is_err()
            {
                proxy.stop(None);
            }
            self.leases.unseat(&change.senator);
            self.seat_logged = self.leases.agents().next().is_some();
        } else {
            self.joined.insert(change.senator.clone());
            self.leases.join(&change.joined_presence(event), event.seq);
            self.seat_logged = true;
        }
    }

    async fn heartbeat(&mut self, heartbeat: Heartbeat) -> Result<bool, LogError> {
        let agent = &heartbeat.agent;
        if self.seats.is_unseated(agent) {
            return Ok(false);
        }
        if self.archive.archived().is_some() && !heartbeat.left {
            return Err(LogError::Invalid(self.archived_refusal()));
        }
        if heartbeat.left {
            // Its bridge says no session of it is bound here any more (its
            // last session ended, `senate session stop` say): away now, not once
            // the threshold passes.
            self.args.presence.leave(&self.args.committee, agent);
            self.leases.leave(agent, Instant::now(), heartbeat.paused);
            self.check_lease(agent).await;
            return Ok(false);
        }
        self.args
            .presence
            .heartbeat(&self.args.committee, agent, heartbeat.cursor);
        self.leases.report_session(
            agent,
            heartbeat.hosted,
            heartbeat.dir.clone(),
            heartbeat.branch.clone(),
            chrono::Utc::now(),
        );
        self.contact(agent).await;
        self.check_lease(agent).await;
        let agent = agent.clone();
        self.args
            .store
            .record_heartbeat(&self.args.committee, heartbeat, senate_log::now())
            .await?;
        Ok(self.joined.insert(agent))
    }

    fn seat_policy_snapshot(&self) -> SeatPolicySnapshot {
        SeatPolicySnapshot {
            override_policy: self.seat_policy.override_policy().cloned(),
            updated_by: self.seat_policy.updated_by().cloned(),
            seq: self.seat_policy.changed_at(),
            initial_binder: self.seat_policy.initial_binder().cloned(),
        }
    }

    async fn set_seat_policy(
        &mut self,
        mut change: CommitteeSeatPolicyChange,
        id: EventId,
        locale: Locale,
    ) -> Result<SeatPolicySnapshot, LogError> {
        let committee = self.args.committee.clone();
        change.policy = change.policy.map(|p| p.normalized());
        let by = &change.by;
        let body = match (&change.policy, locale) {
            (Some(_), Locale::Zh) => {
                format!("{by} 更新了委员会 `{committee}` 的席位准入与重复职责策略。")
            }
            (Some(_), Locale::En) => format!(
                "{by} updated the seat admission and duplicate-duty policy of `{committee}`."
            ),
            (None, Locale::Zh) => {
                format!("{by} 重置了委员会 `{committee}` 的席位策略覆盖（恢复服务端默认）。")
            }
            (None, Locale::En) => format!(
                "{by} reset the runtime seat policy override of `{committee}` to server defaults."
            ),
        };
        let _ = self.commit(change.event(committee, id, body)).await?;
        Ok(self.seat_policy_snapshot())
    }

    /// Whether a bot-sourced `answer` replies to a call the Speaker made:
    /// its thread's root is the Speaker's `question` to this very bot, and
    /// the root (or a Speaker dispatch in that thread to the bot) carries
    /// the same [`senate_core::meta::BOT_CALL_ID`].
    async fn is_solicited_bot_answer(&self, event: &NewEvent) -> Result<bool, LogError> {
        let (Some(root_seq), Some(bot), Some(call)) = (
            event.thread,
            event
                .on_behalf_of
                .as_ref()
                .filter(|a| a.as_guest().is_some()),
            event
                .meta
                .get(senate_core::meta::BOT_CALL_ID)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) else {
            return Ok(false);
        };
        let committee = &self.args.committee;
        let Some(root) = self.args.store.get(committee, root_seq).await? else {
            return Ok(false);
        };
        let targets = |e: &Event| {
            e.to.contains(bot)
                || e.meta
                    .get(senate_core::meta::INTENDED)
                    .and_then(|v| v.as_str())
                    .is_some_and(|intended| intended == bot.to_string())
        };
        if root.from != Address::Speaker || !matches!(root.kind, Kind::Question) || !targets(&root)
        {
            return Ok(false);
        }
        if senate_core::bot_call_id_of(&root) == Some(call) {
            return Ok(true);
        }
        Ok(self
            .args
            .store
            .thread(committee, root_seq)
            .await?
            .iter()
            .any(|e| {
                e.thread == Some(root_seq)
                    && e.from == Address::Speaker
                    && targets(e)
                    && senate_core::bot_call_id_of(e) == Some(call)
            }))
    }

    /// Register or unseat an external bot seat. A registration gets the
    /// next generation of its `(platform, bot_id)`; a retry (same `id`)
    /// answers with what was recorded.
    async fn set_external_bot_seat(
        &mut self,
        change: ExternalBotSeatChange,
        id: EventId,
        locale: Locale,
    ) -> Result<ExternalBotSeatInfo, LogError> {
        let committee = self.args.committee.clone();
        let receipt = |appended: Appended| -> Result<ExternalBotSeatInfo, LogError> {
            let recorded = ExternalBotSeatChange::of(&appended.event).ok_or_else(|| {
                LogError::Invalid("event id belongs to a different operation".into())
            })?;
            Ok(ExternalBotSeatInfo {
                committee: committee.clone(),
                change: recorded,
                seq: appended.event.seq,
                duplicate: appended.duplicate,
            })
        };
        let change = match change {
            ExternalBotSeatChange::Register(seat) => {
                let mut seat = seat
                    .normalized()
                    .map_err(|e| LogError::Invalid(e.to_string()))?;
                seat.generation = self.bot_seats.next_generation(&seat.platform, &seat.bot_id);
                ExternalBotSeatChange::Register(seat)
            }
            ExternalBotSeatChange::Unseat {
                platform,
                bot_id,
                by,
            } => {
                let platform = platform.trim().to_ascii_lowercase();
                let bot_id = bot_id.trim().to_owned();
                if self.bot_seats.get(&platform, &bot_id).is_none() {
                    // A retry of an unseat already recorded.
                    if let Some(existing) = self.args.store.get_by_id(&committee, &id).await?
                        && ExternalBotSeatChange::of(&existing).is_some()
                    {
                        return receipt(Appended {
                            event: existing,
                            duplicate: true,
                        });
                    }
                    return Err(LogError::Invalid(format!(
                        "no external bot seat guest::{platform}/{bot_id} on {committee}"
                    )));
                }
                ExternalBotSeatChange::Unseat {
                    platform,
                    bot_id,
                    by,
                }
            }
        };
        let by = change.by().clone();
        let body = match (&change, locale) {
            (ExternalBotSeatChange::Register(seat), Locale::Zh) => format!(
                "{by} 为外部机器人 guest::{}/{} 登记了委员会 `{committee}` 的只读席位 `{}`（职责：{}）。",
                seat.platform, seat.bot_id, seat.alias, seat.duty
            ),
            (ExternalBotSeatChange::Register(seat), Locale::En) => format!(
                "{by} registered external bot guest::{}/{} on `{committee}` as `{}` (duty: {}).",
                seat.platform, seat.bot_id, seat.alias, seat.duty
            ),
            (
                ExternalBotSeatChange::Unseat {
                    platform, bot_id, ..
                },
                Locale::Zh,
            ) => {
                format!(
                    "{by} 移除了外部机器人 guest::{platform}/{bot_id} 在委员会 `{committee}` 的席位。"
                )
            }
            (
                ExternalBotSeatChange::Unseat {
                    platform, bot_id, ..
                },
                Locale::En,
            ) => {
                format!("{by} removed external bot guest::{platform}/{bot_id} from `{committee}`.")
            }
        };
        let appended = self
            .commit(change.event(committee.clone(), id, body))
            .await?;
        receipt(appended)
    }

    fn seat_receipt(
        &self,
        change: CommitteeSeatChange,
        appended: Appended,
    ) -> Result<CommitteeSeatInfo, LogError> {
        if CommitteeSeatChange::of(&appended.event).as_ref() != Some(&change) {
            return Err(LogError::Invalid(
                "event id belongs to a different operation".into(),
            ));
        }
        let Some((seq, action)) = self.seats.status(&change.senator) else {
            return Err(LogError::Invalid("missing committee seat state".into()));
        };
        Ok(CommitteeSeatInfo {
            committee: self.args.committee.clone(),
            senator: change.senator,
            action,
            seq,
            duplicate: appended.duplicate,
            removed_aliases: Vec::new(),
        })
    }

    fn seat_event(&self, change: &CommitteeSeatChange, id: EventId, locale: Locale) -> NewEvent {
        let committee = &self.args.committee;
        let mut event = change.event(committee.clone(), id);
        if change.action == CommitteeSeatAction::Unseat
            && self
                .chair
                .chair()
                .is_some_and(|(chair, _)| chair == &change.senator)
        {
            // Use the same fold as commit. Keep the notice with the seat
            // change so it also survives retries and writer restarts.
            let mut next = self.chair.clone();
            next.observe(
                &event
                    .clone()
                    .into_event(next.head().next(), chrono::Utc::now()),
            );
            if let Some((successor, _)) = next.chair() {
                let address = Address::senator(successor);
                let new = address.in_text();
                let old = Address::senator(&change.senator).in_text();
                event.body = match locale {
                    Locale::Zh => {
                        format!("{old} 被除席后，{new} 接任委员会 `{committee}` 的主席（chair）。")
                    }
                    Locale::En => format!(
                        "{new} now chairs the committee `{committee}` after {old} was unseated."
                    ),
                };
                event.to.push(address);
            }
        }
        event
    }

    /// Commit a presence transition and record it in the leases.
    async fn commit_presence(&mut self, payload: PresencePayload) -> Result<Event, String> {
        let event = presence_event(self.args.committee.clone(), &payload);
        self.commit_presence_event(payload, event).await
    }

    async fn commit_presence_event(
        &mut self,
        payload: PresencePayload,
        event: NewEvent,
    ) -> Result<Event, String> {
        match self.commit(event).await {
            Ok(appended) => {
                tracing::info!(
                    committee = %self.args.committee,
                    agent = %payload.agent,
                    state = %payload.state,
                    seq = %appended.event.seq,
                    "presence"
                );
                self.leases.apply(&payload, appended.event.seq);
                // Any presence in the log shows an agent's seat.
                self.seat_logged = true;
                Ok(appended.event)
            }
            Err(e) => {
                tracing::warn!(
                    committee = %self.args.committee,
                    agent = %payload.agent,
                    state = %payload.state,
                    "recording a presence transition failed (retried next tick): {e}"
                );
                Err(e.to_string())
            }
        }
    }

    /// `agent` took a seat: when the log shows none yet, record this one
    /// (an `online` presence), which is the first agent's claim to the
    /// chair (see `senate_core::chair`). A failed write is tried again by
    /// the agent's next contact.
    async fn contact(&mut self, agent: &SenatorName) {
        if self.seat_logged || self.seats.is_unseated(agent) {
            return;
        }
        let payload =
            self.leases
                .first_seat(agent, Instant::now(), chrono::Utc::now(), self.fanned);
        // Logged inside; `commit_presence` marks the seat as logged.
        let _ = self.commit_presence(payload).await;
    }

    /// Commit whatever transition of `agent`'s lease is due.
    async fn check_lease(&mut self, agent: &SenatorName) {
        if self.seats.is_unseated(agent) {
            return;
        }
        let (activity, cursor) = self
            .args
            .presence
            .last_activity(&self.args.committee, agent);
        let due = self.leases.decide(
            agent,
            activity,
            cursor,
            Instant::now(),
            chrono::Utc::now(),
            self.fanned,
        );
        if let Some(payload) = due {
            // Logged inside; the next tick retries a failure.
            let _ = self.commit_presence(payload).await;
        }
    }

    async fn check_leases(&mut self) {
        let mut agents: Vec<SenatorName> = self.leases.agents().cloned().collect();
        agents.extend(self.args.presence.agents_on(&self.args.committee));
        agents.sort();
        agents.dedup();
        for agent in agents {
            self.check_lease(&agent).await;
        }
    }
}

/// The presence, agent authors, chair and archive state recorded in the
/// committee's log.
async fn restore_views(
    store: &dyn LogStore,
    committee: &CommitteeId,
    people: &People,
) -> Result<
    (
        PresenceBoard,
        BTreeSet<SenatorName>,
        ChairView,
        ArchiveFold,
        VisibilityFold,
        SeatPolicyFold,
        ExternalBotSeatFold,
    ),
    LogError,
> {
    let mut board = PresenceBoard::new();
    let mut authors = BTreeSet::new();
    let mut chair = ChairView::new(people.clone());
    let mut archive = ArchiveFold::default();
    let mut visibility = VisibilityFold::default();
    let mut seat_policy = SeatPolicyFold::default();
    let mut bot_seats = ExternalBotSeatFold::default();
    let mut after = Seq::ZERO;
    loop {
        let page = store.read(committee, after, SCAN_PAGE).await?;
        let Some(last) = page.last() else { break };
        after = last.seq;
        for event in &page {
            if event.kind == Kind::Presence {
                board.observe(event);
            }
            if let Some(agent) = people.as_agent(&event.from) {
                authors.insert(agent.clone());
            }
            chair.observe(event);
            archive.observe(event);
            visibility.observe(event);
            seat_policy.observe(event);
            bot_seats.observe(event);
        }
    }
    Ok((
        board,
        authors,
        chair,
        archive,
        visibility,
        seat_policy,
        bot_seats,
    ))
}

impl Actor for CommitteeActor {
    type Msg = CommitteeMsg;
    type State = CommitteeState;
    type Arguments = CommitteeArgs;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        args: CommitteeArgs,
    ) -> Result<CommitteeState, ActorProcessingErr> {
        let head = args.store.head(&args.committee).await?;
        let mut leases = Leases::new(args.leases);
        let people = args.seats.snapshot().people();
        let (board, authors, chair, archive, visibility, seat_policy, bot_seats) =
            restore_views(args.store.as_ref(), &args.committee, &people).await?;
        let seats = board.seats().clone();
        let active = board.agents();
        for agent in seats.unseated() {
            args.presence.set_unseated(&args.committee, agent, true);
        }
        for agent in &active {
            if seats.status(&agent.agent).is_some() {
                args.presence
                    .set_unseated(&args.committee, &agent.agent, false);
            }
        }
        let seat_logged =
            !active.is_empty() || authors.iter().any(|agent| !seats.is_unseated(agent));
        let (now, wall) = (Instant::now(), chrono::Utc::now());
        let stored = args.store.heartbeats(&args.committee).await?;
        let beats: BTreeMap<SenatorName, chrono::DateTime<chrono::Utc>> =
            stored.iter().map(|b| (b.agent.clone(), b.at)).collect();
        leases.restore(&board, &beats, now, wall);
        // An agent online but never written is restored from its last stored
        // heartbeat, and is as quiet as the clock says.
        for beat in &stored {
            if board.get(&beat.agent).is_none() && !seats.is_unseated(&beat.agent) {
                leases.restore_unlogged(&beat.agent, beat.heartbeat.cursor, beat.at, now, wall);
            }
        }
        // Seats are not stored, so the agents the log has seen sit again:
        // every agent with a presence, a recent heartbeat, or an event of
        // its own. Each was seated once (nothing is written as an agent that
        // is not), and `senator::*` must resolve after a restart as it did
        // before.
        let seen = board
            .agents()
            .into_iter()
            .map(|p| p.agent)
            .chain(leases.agents().cloned().collect::<Vec<_>>())
            .chain(authors);
        for agent in seen {
            if let Err(e) = args.seats.seat_again(agent.clone()) {
                tracing::debug!(%agent, "not seated again: {e}");
            }
        }
        tracing::debug!(committee = %args.committee, %head, "committee writer started");
        Ok(CommitteeState {
            joined: beats
                .into_keys()
                .chain(active.into_iter().map(|p| p.agent))
                .filter(|a| !seats.is_unseated(a))
                .collect(),
            args,
            fanned: head,
            proxies: HashMap::new(),
            watchers: Vec::new(),
            leases,
            seats,
            chair,
            archive,
            visibility,
            seat_policy,
            bot_seats,
            ticker: None,
            seat_logged,
        })
    }

    async fn post_start(
        &self,
        myself: ActorRef<Self::Msg>,
        state: &mut CommitteeState,
    ) -> Result<(), ActorProcessingErr> {
        let tick = state.leases.timing().tick();
        state.ticker = Some(myself.send_interval(tick, || CommitteeMsg::PresenceTick));
        // What the downtime made due is written now, not a tick later.
        state.check_leases().await;
        Ok(())
    }

    async fn post_stop(
        &self,
        _myself: ActorRef<Self::Msg>,
        state: &mut CommitteeState,
    ) -> Result<(), ActorProcessingErr> {
        if let Some(ticker) = state.ticker.take() {
            ticker.abort();
        }
        Ok(())
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        message: CommitteeMsg,
        state: &mut CommitteeState,
    ) -> Result<(), ActorProcessingErr> {
        match message {
            CommitteeMsg::Append(event, reply) => {
                if let Some(senator) = event.from.as_senator()
                    && state.seats.is_unseated(senator)
                {
                    reply_or_log(
                        reply,
                        Err(LogError::Invalid(format!(
                            "{senator} must explicitly join {} before writing",
                            state.args.committee
                        ))),
                    );
                    return Ok(());
                }
                // An archived committee takes no new threads; its open ones
                // may still be answered and closed. The server's own events
                // (presence, the unarchive) pass.
                if state.archive.archived().is_some()
                    && event.thread.is_none()
                    && (event.from != senate_core::Address::Committee
                        // Relayed in from another Senate: not the server's own.
                        || event.meta.contains_key(senate_core::meta::ORIGIN))
                    && event.kind != Kind::Presence
                {
                    reply_or_log(reply, Err(LogError::Invalid(state.archived_refusal())));
                    return Ok(());
                }
                if event.from == senate_core::Address::Committee
                    && let Some(chair) =
                        event.meta.get(senate_core::meta::CHAIR).and_then(|value| {
                            serde_json::from_value::<ChairPayload>(value.clone()).ok()
                        })
                    && state.seats.is_unseated(&chair.senator)
                {
                    reply_or_log(
                        reply,
                        Err(LogError::Invalid(format!(
                            "{} must explicitly join {} before chairing",
                            chair.senator, state.args.committee
                        ))),
                    );
                    return Ok(());
                }
                // A bot-sourced answer is only ever the Speaker's record of
                // a reply to a call it made to that bot.
                if event.kind == Kind::Answer
                    && event.source.as_ref().is_some_and(|s| s.sender_is_bot)
                {
                    match state.is_solicited_bot_answer(&event).await {
                        Ok(true) => {}
                        Ok(false) => {
                            reply_or_log(
                                reply,
                                Err(LogError::Invalid(
                                    "unsolicited external bot answers are refused".into(),
                                )),
                            );
                            return Ok(());
                        }
                        Err(error) => {
                            reply_or_log(reply, Err(error));
                            return Ok(());
                        }
                    }
                }
                // A proposal's revision or vote is checked against the
                // thread as stored, here where no other write can come
                // between the check and the commit.
                if let Err(error) = state.check_proposal_thread(&event).await {
                    reply_or_log(reply, Err(error));
                    return Ok(());
                }
                // An event written as an agent is its seat too: the first
                // one needs no `presence` beside it.
                let by_agent = !state.seat_logged
                    && state
                        .args
                        .seats
                        .snapshot()
                        .people()
                        .as_agent(&event.from)
                        .is_some();
                let result = state.commit(*event).await;
                if by_agent && result.is_ok() {
                    state.seat_logged = true;
                }
                reply_or_log(reply, result);
            }
            CommitteeMsg::SetChair {
                senator,
                by,
                locale,
                reply,
            } => reply_or_log(reply, state.set_chair(senator, by, locale).await),
            CommitteeMsg::Attach {
                agent,
                conn,
                sender,
                reply,
            } => {
                if state.seats.is_unseated(&agent) {
                    reply_or_log(
                        reply,
                        Err(HubError::Rejected(format!(
                            "{agent} must explicitly join {} before connecting",
                            state.args.committee
                        ))),
                    );
                    return Ok(());
                }
                if state.archive.archived().is_some() {
                    reply_or_log(reply, Err(HubError::Rejected(state.archived_refusal())));
                    return Ok(());
                }
                let result = state
                    .attach(&myself, agent.clone(), conn, sender)
                    .await
                    .map_err(|e| HubError::Unavailable(e.to_string()));
                let attached = result.is_ok();
                reply_or_log(reply, result);
                if attached {
                    state.contact(&agent).await;
                    state.check_lease(&agent).await;
                }
            }
            CommitteeMsg::Watch {
                conn,
                person,
                sender,
                reply,
            } => {
                state.watchers.push((conn, person, sender));
                reply_or_log(reply, ());
            }
            CommitteeMsg::PresenceTick => state.check_leases().await,
            CommitteeMsg::Heartbeat(heartbeat, reply) => {
                reply_or_log(reply, state.heartbeat(heartbeat).await);
            }
            CommitteeMsg::IsUnseated(senator, reply) => {
                reply_or_log(reply, state.seats.is_unseated(&senator));
            }
            CommitteeMsg::RetiredSeats(reply) => {
                let mut seats: Vec<_> = state
                    .seats
                    .unseated()
                    .filter_map(|senator| {
                        state
                            .seats
                            .status(senator)
                            .map(|(seq, _)| (senator.clone(), seq))
                    })
                    .collect();
                seats.sort_by_key(|(_, seq)| std::cmp::Reverse(*seq));
                seats.truncate(12);
                reply_or_log(reply, seats);
            }
            CommitteeMsg::IsArchived(reply) => {
                reply_or_log(reply, state.archive.archived());
            }
            CommitteeMsg::SetArchive {
                change,
                id,
                locale,
                reply,
            } => {
                let result = state.set_archive(change, id, locale).await;
                reply_or_log(reply, result);
            }
            CommitteeMsg::Visibility(reply) => {
                let info = state.visibility.info(state.args.committee.clone());
                reply_or_log(reply, info);
            }
            CommitteeMsg::SetVisibility {
                change,
                id,
                locale,
                reply,
            } => {
                let result = state.set_visibility(change, id, locale).await;
                reply_or_log(reply, result);
            }
            CommitteeMsg::SeatPolicy(reply) => {
                reply_or_log(reply, state.seat_policy_snapshot());
            }
            CommitteeMsg::SetSeatPolicy {
                change,
                id,
                locale,
                reply,
            } => {
                let result = state.set_seat_policy(change, id, locale).await;
                reply_or_log(reply, result);
            }
            CommitteeMsg::ExternalBotSeats(reply) => {
                reply_or_log(reply, state.bot_seats.clone());
            }
            CommitteeMsg::SetExternalBotSeat {
                change,
                id,
                locale,
                reply,
            } => {
                let result = state.set_external_bot_seat(change, id, locale).await;
                reply_or_log(reply, result);
            }
            CommitteeMsg::SetSeat {
                change,
                id,
                locale,
                reply,
            } => {
                if change.action == CommitteeSeatAction::Join && state.archive.archived().is_some()
                {
                    reply_or_log(reply, Err(LogError::Invalid(state.archived_refusal())));
                    return Ok(());
                }
                let event = state.seat_event(&change, id, locale);
                let fresh = change.action == CommitteeSeatAction::Join
                    && !state.joined.contains(&change.senator);
                match state.commit(event).await {
                    Ok(appended) => reply_or_log(
                        reply,
                        state
                            .seat_receipt(change, appended)
                            .map(|info| (info, fresh)),
                    ),
                    Err(error) => {
                        reply_or_log(reply, Err(error));
                        // The store might have committed before losing its acknowledgement.
                        // Rebuild the seat fence before processing more activity.
                        return Err("committee seat commit did not return a result".into());
                    }
                }
            }
            CommitteeMsg::Contact(agent, reply) => {
                // An archived committee seats nobody.
                if state.archive.archived().is_none() {
                    state.contact(&agent).await;
                }
                reply_or_log(reply, ());
            }
            CommitteeMsg::Presence(reply) => {
                reply_or_log(reply, (state.fanned, state.leases.view(state.fanned)));
            }
            CommitteeMsg::TakeOver { agent, reply } => {
                let result = match state
                    .leases
                    .take_over(&agent, chrono::Utc::now(), state.fanned)
                {
                    Ok(Some(payload)) => state.commit_presence(payload).await.map(Some),
                    Ok(None) => Ok(None),
                    Err(e) => Err(e),
                };
                reply_or_log(reply, result);
            }
            CommitteeMsg::Reassign {
                agent,
                new_owner,
                by,
                reply,
            } => {
                if state.seats.is_unseated(&agent) || state.seats.is_unseated(&new_owner) {
                    reply_or_log(reply, Err("reassignment needs two seated agents".into()));
                    return Ok(());
                }
                let people = state.args.seats.snapshot().people();
                let result = match state.leases.reassign(
                    &people,
                    &agent,
                    &new_owner,
                    chrono::Utc::now(),
                    state.fanned,
                ) {
                    Ok(Some(payload)) => {
                        let event = reassign_event(state.args.committee.clone(), &payload, &by);
                        state.commit_presence_event(payload, event).await.map(Some)
                    }
                    Ok(None) => Ok(None),
                    Err(e) => Err(e),
                };
                reply_or_log(reply, result);
            }
        }
        Ok(())
    }

    async fn handle_supervisor_evt(
        &self,
        _myself: ActorRef<Self::Msg>,
        event: SupervisionEvent,
        state: &mut CommitteeState,
    ) -> Result<(), ActorProcessingErr> {
        // A proxy that stops takes its connections with it; its clients
        // reconnect and a fresh proxy is spawned on their next attach. The
        // writer itself carries on.
        match event {
            SupervisionEvent::ActorFailed(cell, error) => {
                tracing::error!(committee = %state.args.committee, %error, "agent proxy failed");
                let id = cell.get_id();
                state.proxies.retain(|_, p| p.get_id() != id);
            }
            SupervisionEvent::ActorTerminated(cell, _, _) => {
                let id = cell.get_id();
                state.proxies.retain(|_, p| p.get_id() != id);
            }
            _ => {}
        }
        Ok(())
    }
}

fn reply_or_log<T: Send + 'static>(reply: RpcReplyPort<T>, value: T) {
    if reply.send(value).is_err() {
        tracing::debug!("caller went away before the reply");
    }
}
