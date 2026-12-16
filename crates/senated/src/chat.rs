//! The platform-neutral half of a chat gateway.
//!
//! A chat gateway has two halves. The platform half is a private layer's: it
//! talks to one chat platform, implements [`ChatSurface`] for the Speaker to
//! post through, and receives what people write. The other half is the same
//! for every platform, and is [`ChatGateway`]: given each message the
//! platform delivers ([`Inbound`]), it writes what the log needs.
//!
//! - **Who said it.** A platform user is `senator::<handle>` when the roster
//!   knows that account ([`Roster::by_account`]), and
//!   `guest::<platform>/<id>` otherwise. External bots are always guests.
//! - **Bound groups** (the log's `binding` events from the Speaker, for this
//!   platform): a message becomes a `chat` event with `source`, `mirror`,
//!   `meta.addressing`, `to: [speaker]` when the bot was mentioned, and,
//!   when the message sits in a platform thread that mirrors a log thread,
//!   `thread` = that thread's root with `to` widened to the thread's agents.
//!   A person writing after an answer in such a thread corrects it
//!   (`meta.overrides`). Its event id is derived from the message, so a
//!   redelivery is stored once.
//! - **Unbound groups**: a message addressed to the Speaker (a mention, a
//!   reply to the bot, or anything in reply to or in the thread of one of the
//!   Speaker's own posts) is handed to the Speaker as an [`UnboundMention`];
//!   anything else is dropped.
//! - **Bind = join.** When the log binds a group, the bot joins it: the
//!   platform is asked to let the bot see and post in it
//!   ([`ChatSurface::adopt_group`], named by the latest message it
//!   delivered from that group); when the log leaves a group bound to
//!   nothing, the bot leaves it
//!   ([`ChatSurface::release_group`]). The log decides, and the gateway
//!   keeps these guarantees ([`MembershipPolicy`] sets the numbers):
//!   - *Grace.* A release waits [`MembershipPolicy::release_grace`] (3 seconds)
//!     and is cancelled when the group is bound again within it, so a group
//!     moved from one committee to another is neither released nor adopted
//!     a second time.
//!   - *Retry.* A failed or unanswered adopt or release is tried again with
//!     a pause that doubles from 1 second to 30, with no end, until it
//!     succeeds or the log's bindings no longer want it (an unbind stops the
//!     retries of an adopt; a bind cancels a release). A failure is logged,
//!     never fatal. A call the platform refuses outright
//!     ([`SurfaceError::Rejected`]) is *parked* instead: logged once, listed
//!     by [`ChatGateway::parked_groups`], and tried again only after a new
//!     real message from the group, a rebind, or a restart.
//!   - *Never in the way.* Every call runs in a task of its own and is cut
//!     off after [`MembershipPolicy::call_timeout`]. A slow or hanging platform
//!     delays no append, no delivery, and not the Speaker. Calls for one
//!     group are made one at a time, in the order wanted.
//!   - *After a restart* nothing is stored: the log's bindings are replayed,
//!     every group it says is bound is adopted again (idempotent; named by
//!     the latest real (never simulated) chat the log holds from the group,
//!     else by its first new real message), and every group it ever bound that is bound to nothing is
//!     released again (idempotent) once the grace has passed.
//!   - *Self-heal.* A post into a bound group that the platform refuses
//!     ([`SurfaceError::Rejected`]) while the bot's membership is not confirmed
//!     joins the group (waiting for a join already under way) and is
//!     tried once more. Posts do not otherwise wait for a join, and a
//!     platform layer needs no heal of its own. A *root* post names its
//!     group. A *reply* names only the message it replies to, so the gateway
//!     finds that message's group from what it records: the log's mirror
//!     refs for a message the Speaker posted (the copy's target is the
//!     group, with an optional `#role` suffix), and the messages it delivered
//!     from the platform (each becomes a `chat` event whose `source` is the
//!     group and whose `mirror` is the message, and so does a message in an
//!     unbound group, so the bind message itself is known). When the group
//!     cannot be found (a message the Speaker did not post and the gateway
//!     has not been given since it started), or is not bound, nothing is
//!     healed and the refusal stands. One heal and one retry per post, never
//!     a loop.
//!   - A platform that cannot join or leave groups answers `Unsupported`, which is noted once
//!     and never asked again: no retries, no work.
//!
//! The gateway is a [`Component`]: mount it with
//! [`Assembly::chat_gateway`](crate::Assembly::chat_gateway), which also
//! hands the Speaker the surface to post through ([`ChatGateway::mount`]).
//! That surface is the platform's, recording what the Speaker posted so a
//! reply to it in an unbound group is recognised.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use senate_core::chat_sim::SIM_REF_PREFIX;
use senate_core::{
    Address, AdoptedGroup, AnnouncementSection, BindingAction, BindingPayload, Card, ChatSurface,
    CommitteeId, CreatedGroup, DirectReply, Event, EventId, Guest, Hub, HubError, Kind, Mirror,
    Name, NewEvent, NewGroup, PostTarget, Posted, Roster, Seq, Source, SurfaceError,
    UnboundMention, is_provisional, meta, thread_participants,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::component::{Component, ComponentContext};

mod membership;
mod sim;

pub use membership::{MembershipPolicy, ParkedGroup, ParkedReason};
use membership::{Memberships, Want};

/// Capacity of the channel of mentions in unbound groups, gateway to
/// Speaker.
pub const UNBOUND_CAPACITY: usize = 64;
/// Appends retried before a message is given up on: the platform will not
/// deliver it again, so the gateway is patient, but not forever.
const APPEND_ATTEMPTS: u32 = 6;
const APPEND_RETRY: Duration = Duration::from_millis(200);
/// Platform messages whose group, or whose authorship by the Speaker, is
/// remembered.
const REMEMBERED_REFS: usize = 4_096;

/// Why the platform delivered a message, as `meta.addressing` spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Addressing {
    /// The bot was mentioned.
    Mention,
    /// A reply the platform attributes to the bot.
    Reply,
    /// Group chat that mentions nobody in particular.
    Ambient,
}

impl Addressing {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mention => "mention",
            Self::Reply => "reply",
            Self::Ambient => "ambient",
        }
    }
}

/// Someone a message mentions, by the platform's id.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlatformMention {
    pub user: String,
    pub name: String,
    /// The mentioned account is a bot (an external bot to seat, say).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_bot: bool,
}

/// One message a chat platform delivered from a group.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Inbound {
    /// The platform's stable id of the group.
    pub group_id: String,
    pub group_name: Option<String>,
    /// The platform's id of the sender.
    pub sender: String,
    /// Set by the platform adapter from the authenticated sender kind.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sender_is_bot: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_bot_id: Option<String>,
    pub message_ref: String,
    /// The platform thread holding the message, and that thread's root.
    pub thread_ref: Option<String>,
    pub thread_root: Option<String>,
    /// The message this one replies to.
    pub reply_to: Option<String>,
    pub addressing: Addressing,
    pub mentions: Vec<PlatformMention>,
    pub text: String,
    /// Sent in the sender's one-to-one chat with the bot, not in a group:
    /// `group_id` then names that chat and is never looked up among bound
    /// groups. Absent (false) from an adapter that predates direct chats.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_direct: bool,
}

impl Inbound {
    fn author(
        &self,
        roster: &Roster,
        platform: &str,
    ) -> Result<(Address, Option<String>), HubError> {
        if self.sender_is_bot {
            let id = self.sender_bot_id.as_ref().unwrap_or(&self.sender);
            let guest = Guest::new(platform, id)
                .map_err(|_| HubError::Rejected("invalid bot identity".into()))?;
            return Ok((Address::Guest(guest), Some(id.clone())));
        }
        Ok((sender_address(roster, platform, &self.sender), None))
    }

    fn refs(&self) -> impl Iterator<Item = &str> {
        [&self.reply_to, &self.thread_root, &self.thread_ref]
            .into_iter()
            .flatten()
            .map(String::as_str)
    }
}

/// What became of one [`Inbound`].
#[derive(Debug, Clone, PartialEq)]
pub enum Delivered {
    /// A `chat` event in the bound committee's log.
    Recorded(Box<Event>),
    /// Handed to the Speaker as an [`UnboundMention`].
    Unbound,
    /// A reply in a one-to-one chat to one of the Speaker's direct posts,
    /// handed to the Speaker as a [`DirectReply`].
    Direct,
    /// Nothing: empty text, or chat in an unbound group not addressed to the
    /// Speaker.
    Dropped,
}

#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error(transparent)]
    Hub(#[from] HubError),
    #[error("the Speaker is not listening for mentions in unbound groups")]
    SpeakerGone,
    #[error("the gateway is not running")]
    NotRunning,
}

/// The surface and the channel the Speaker needs from one chat platform.
pub struct ChatMount {
    pub surface: Arc<dyn ChatSurface>,
    pub unbound: mpsc::Receiver<UnboundMention>,
    /// People's replies to the Speaker's direct posts; `None` where nothing
    /// delivers them.
    pub direct: Option<mpsc::Receiver<DirectReply>>,
}

impl ChatMount {
    /// A surface and a fresh channel; the sending end is for whatever turns
    /// the platform's messages into [`UnboundMention`]s.
    pub fn new(surface: Arc<dyn ChatSurface>) -> (Self, mpsc::Sender<UnboundMention>) {
        let (tx, unbound) = mpsc::channel(UNBOUND_CAPACITY);
        let mount = Self {
            surface,
            unbound,
            direct: None,
        };
        (mount, tx)
    }
}

/// The platform-neutral half of a chat gateway. Cheap to clone: every clone
/// is the same gateway.
#[derive(Clone)]
pub struct ChatGateway {
    inner: Arc<Inner>,
    join_message: Option<JoinMessage>,
}

pub type JoinMessage = fn(&str, Option<&str>) -> String;

struct Inner {
    surface: Arc<dyn ChatSurface>,
    platform: String,
    hub: watch::Sender<Option<Arc<dyn Hub>>>,
    unbound_tx: mpsc::Sender<UnboundMention>,
    unbound_rx: Mutex<Option<mpsc::Receiver<UnboundMention>>>,
    direct_tx: mpsc::Sender<DirectReply>,
    direct_rx: Mutex<Option<mpsc::Receiver<DirectReply>>>,
    state: Mutex<State>,
    /// A subscription of the delivering side, drained before each message so
    /// a binding the log just committed is never missed.
    fresh: Mutex<Option<broadcast::Receiver<Event>>>,
    policy: Mutex<MembershipPolicy>,
    /// Cancelled when the daemon shuts down: join and leave tasks end.
    stop: Mutex<CancellationToken>,
    /// The log's epoch, once read: what the Speaker's operation ids name.
    epoch: Mutex<Option<String>>,
}

#[derive(Default)]
struct State {
    table: BindingTable,
    /// Messages the Speaker posted, and the threads they are in.
    posted: Remembered,
    /// The latest real message the platform delivered from each group (never
    /// a simulated one): what names a group to adopt.
    latest_ref: HashMap<String, String>,
    /// Which groups the bot should be in, and what the platform has confirmed.
    memberships: Memberships,
    /// The group of each message (and thread) the platform delivered, so a
    /// reply to one can be healed. Bounded; lost on restart.
    delivered: MessageGroups,
    /// Simulated conversations ([`sim`]).
    sims: sim::Sims,
}

/// Platform message refs and the group they were delivered in.
#[derive(Default)]
struct MessageGroups {
    groups: HashMap<String, String>,
    order: VecDeque<String>,
}

impl MessageGroups {
    fn insert(&mut self, message_ref: &str, group_id: &str) {
        if self
            .groups
            .insert(message_ref.to_owned(), group_id.to_owned())
            .is_none()
        {
            self.order.push_back(message_ref.to_owned());
            while self.order.len() > REMEMBERED_REFS {
                if let Some(old) = self.order.pop_front() {
                    self.groups.remove(&old);
                }
            }
        }
    }

    fn get(&self, message_ref: &str) -> Option<&String> {
        self.groups.get(message_ref)
    }
}

#[derive(Default)]
struct Remembered {
    refs: HashSet<String>,
    order: VecDeque<String>,
}

impl Remembered {
    fn insert(&mut self, value: &str) {
        if self.refs.insert(value.to_owned()) {
            self.order.push_back(value.to_owned());
            while self.order.len() > REMEMBERED_REFS {
                if let Some(old) = self.order.pop_front() {
                    self.refs.remove(&old);
                }
            }
        }
    }

    fn contains(&self, value: &str) -> bool {
        self.refs.contains(value)
    }
}

impl ChatGateway {
    /// A gateway for the platform `surface` speaks to.
    pub fn new(surface: Arc<dyn ChatSurface>) -> Self {
        let (unbound_tx, unbound_rx) = mpsc::channel(UNBOUND_CAPACITY);
        let (direct_tx, direct_rx) = mpsc::channel(UNBOUND_CAPACITY);
        let platform = surface.platform().to_owned();
        Self {
            join_message: None,
            inner: Arc::new(Inner {
                surface,
                platform,
                hub: watch::channel(None).0,
                unbound_tx,
                unbound_rx: Mutex::new(Some(unbound_rx)),
                direct_tx,
                direct_rx: Mutex::new(Some(direct_rx)),
                state: Mutex::default(),
                fresh: Mutex::new(None),
                policy: Mutex::default(),
                stop: Mutex::new(CancellationToken::new()),
                epoch: Mutex::new(None),
            }),
        }
    }

    /// Pace joining and leaving groups differently from the default
    /// ([`MembershipPolicy::default`]). Set it before the gateway runs.
    #[must_use]
    pub fn with_membership_policy(self, policy: MembershipPolicy) -> Self {
        *lock(&self.inner.policy) = policy;
        self
    }

    /// Opt in to one notice per newly admitted agent in each bound group.
    #[must_use]
    pub fn with_join_messages(mut self, render: JoinMessage) -> Self {
        self.join_message = Some(render);
        self
    }

    async fn announce_join(
        &self,
        hub: &dyn Hub,
        committee: CommitteeId,
        agent: senate_core::SenatorName,
        groups: Vec<String>,
        render: JoinMessage,
    ) -> anyhow::Result<()> {
        let roster = hub.roster().await?;
        if !roster.is_agent(&agent) || roster.built_in() == Some(&agent) {
            return Ok(());
        }
        // The join command may publish the duty immediately after admission.
        for attempt in 0..=5 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let Some(seat) = hub
                .presence(&committee)
                .await?
                .agents
                .into_iter()
                .find(|p| p.agent == agent)
            else {
                return Ok(());
            };
            let aliases = hub.aliases().await?;
            let alias = aliases.alias_of(&committee, &agent);
            if attempt < 5 && (seat.duty.is_none() || (agent.is_session_name() && alias.is_none()))
            {
                continue;
            }
            let body = render(alias.unwrap_or(&agent).as_str(), seat.duty.as_deref());
            let surface = RecordingSurface {
                inner: self.inner.clone(),
            };
            for group_id in groups {
                // Keep the same platform idempotency key across transient failures.
                let id = EventId::new().to_string();
                for retry in 0..3 {
                    if self.committee_of(&group_id).as_ref() != Some(&committee) {
                        break;
                    }
                    let target = PostTarget::NewRoot {
                        group_id: group_id.clone(),
                    };
                    match tokio::time::timeout(
                        Duration::from_secs(10),
                        surface.post(target, &body, &id),
                    )
                    .await
                    {
                        Ok(Ok(_)) => break,
                        Ok(Err(SurfaceError::Unavailable(_))) | Err(_) if retry < 2 => {
                            tokio::time::sleep(Duration::from_secs(1 << retry)).await;
                        }
                        result => {
                            tracing::warn!(%committee, %agent, ?result, "could not post agent join");
                            break;
                        }
                    }
                }
            }
            break;
        }
        Ok(())
    }

    pub fn platform(&self) -> &str {
        &self.inner.platform
    }

    /// What the Speaker is handed: the platform's surface, recording what
    /// is posted through it, and the mentions this gateway finds in unbound
    /// groups. `None` after the first call: one gateway serves one Speaker.
    pub fn mount(&self) -> Option<ChatMount> {
        let unbound = lock(&self.inner.unbound_rx).take()?;
        let direct = lock(&self.inner.direct_rx).take();
        Some(ChatMount {
            surface: Arc::new(RecordingSurface {
                inner: self.inner.clone(),
            }),
            unbound,
            direct,
        })
    }

    /// The groups whose membership the gateway has stopped trying to fix by
    /// itself: refused by the platform, or with no real message to name them
    /// by. A new message in the group or a rebind tries again.
    pub fn parked_groups(&self) -> Vec<ParkedGroup> {
        lock(&self.inner.state).memberships.parked()
    }

    /// [`ChatGateway::parked_groups`], now and whenever it changes.
    pub fn watch_parked(&self) -> watch::Receiver<Vec<ParkedGroup>> {
        lock(&self.inner.state).memberships.watch_parked()
    }

    /// Whether the gateway currently has `group_id` bound to a committee.
    pub fn committee_of(&self, group_id: &str) -> Option<CommitteeId> {
        self.inner.drain_fresh();
        lock(&self.inner.state)
            .table
            .committee_of(group_id)
            .cloned()
    }

    /// Wait for the binding table, then remember the group references used for joins and reply healing.
    pub(crate) async fn observe_inbound(
        &self,
        inbound: &Inbound,
    ) -> Result<Option<CommitteeId>, GatewayError> {
        self.inner.hub().await?;
        Ok(self.remember_inbound(inbound, false))
    }

    /// Remember a message the gateway was handed. Only a real one names its
    /// group to the platform: a simulated message's ref is Senate's own
    /// (`sim:`), or the bot's own post when live, and the platform cannot be
    /// asked to adopt a group by it.
    fn remember_inbound(&self, inbound: &Inbound, simulated: bool) -> Option<CommitteeId> {
        self.inner.drain_fresh();
        let mut state = lock(&self.inner.state);
        for message in std::iter::once(inbound.message_ref.as_str()).chain(inbound.refs()) {
            state.delivered.insert(message, &inbound.group_id);
        }
        let committee = state.table.committee_of(&inbound.group_id).cloned();
        if simulated {
            return committee;
        }
        state
            .latest_ref
            .insert(inbound.group_id.clone(), inbound.message_ref.clone());
        // A new name for the group: a refused join may be tried by it.
        state.memberships.unpark(&inbound.group_id);
        if committee.is_some() {
            // A message from a bound group: if its membership is not
            // confirmed yet and nothing is working on it (a restart
            // that found nothing to name the group by), this names it.
            let State { memberships, .. } = &mut *state;
            self.inner
                .want_membership(memberships, &inbound.group_id, Want::Held);
        }
        committee
    }

    /// Handle one message the platform delivered. Waits until the gateway
    /// runs (it needs the log).
    pub async fn deliver(&self, inbound: Inbound) -> Result<Delivered, GatewayError> {
        self.deliver_marked(inbound, None).await
    }

    /// [`ChatGateway::deliver`], the `chat` event's source marked
    /// `simulated` when it is ([`ChatGateway::simulate`]): `simulated_by`
    /// names the person who injected it.
    async fn deliver_marked(
        &self,
        inbound: Inbound,
        simulated_by: Option<&Name>,
    ) -> Result<Delivered, GatewayError> {
        if (inbound.sender_is_bot && inbound.is_direct)
            || (!inbound.sender_is_bot && inbound.sender_bot_id.is_some())
        {
            return Ok(Delivered::Dropped);
        }
        let hub = self.inner.hub().await?;
        if inbound.is_direct {
            // A one-to-one chat is no group: never remembered as one, never
            // recorded in a committee's log.
            let roster = hub.roster().await?;
            return self.inner.route_direct(&roster, inbound).await;
        }
        let committee = self.remember_inbound(&inbound, simulated_by.is_some());
        if inbound.text.trim().is_empty() {
            return Ok(Delivered::Dropped);
        }
        let roster = hub.roster().await?;
        match committee {
            Some(committee) => {
                let event = self
                    .inner
                    .record(hub.as_ref(), &roster, &committee, &inbound, simulated_by)
                    .await?;
                Ok(Delivered::Recorded(Box::new(event)))
            }
            None => self.inner.route_unbound(&roster, inbound).await,
        }
    }
}

#[async_trait]
impl Component for ChatGateway {
    fn name(&self) -> &str {
        "chat-gateway"
    }

    /// Keep the binding table current from the log and the bot's group memberships
    /// in line with it, until shutdown.
    async fn run(&self, ctx: ComponentContext) -> anyhow::Result<()> {
        // Subscribe before reading, so no binding falls between the two.
        let mut log = ctx.hub.subscribe();
        let mut joins = self.join_message.and_then(|_| ctx.hub.subscribe_joins());
        let mut notices = tokio::task::JoinSet::new();
        *lock(&self.inner.fresh) = Some(ctx.hub.subscribe());
        *lock(&self.inner.stop) = ctx.shutdown.clone();
        let table = BindingTable::rebuild(ctx.hub.as_ref(), &self.inner.platform).await?;
        self.inner.replace_table(table);
        self.inner.hub.send_replace(Some(ctx.hub.clone()));
        loop {
            let received = tokio::select! {
                () = ctx.shutdown.cancelled() => return Ok(()),
                result = notices.join_next(), if !notices.is_empty() => {
                    if let Some(Err(error)) = result {
                        tracing::warn!(%error, "agent join task failed");
                    }
                    continue;
                }
                join = async { match &mut joins {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                } }, if notices.len() < 32 => {
                    match join {
                        Ok((committee, agent)) => {
                            self.inner.drain_fresh();
                            let groups: Vec<_> = lock(&self.inner.state).table.groups.iter()
                                .filter(|(_, c)| **c == committee).map(|(id, _)| id.clone()).collect();
                            if !groups.is_empty() && let Some(render) = self.join_message {
                                let gateway = self.clone();
                                let hub = ctx.hub.clone();
                                notices.spawn(async move {
                                    if let Err(error) = gateway.announce_join(hub.as_ref(), committee, agent, groups, render).await {
                                        tracing::warn!(%error, "could not prepare agent join");
                                    }
                                });
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => tracing::warn!(skipped, "agent join feed lagged"),
                        Err(broadcast::error::RecvError::Closed) => joins = None,
                    }
                    continue;
                }
                received = log.recv() => received,
            };
            match received {
                Ok(event) => {
                    if event.kind == Kind::Binding {
                        self.inner.observe(&event);
                    }
                    lock(&self.inner.state).sims.observe(&event);
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "log subscription lagged; rebuilding bindings");
                    let table =
                        BindingTable::rebuild(ctx.hub.as_ref(), &self.inner.platform).await?;
                    self.inner.replace_table(table);
                }
                Err(broadcast::error::RecvError::Closed) => {
                    anyhow::bail!("the log subscription closed")
                }
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a platform user is in the log.
pub fn sender_address(roster: &Roster, platform: &str, user: &str) -> Address {
    if let Some(senior) = roster.by_account(platform, user) {
        return Address::senior(&senior.handle);
    }
    match Guest::new(platform, user) {
        Ok(guest) => Address::Guest(guest),
        // An id that cannot stand in an address is named by its hash: the
        // same person is still the same guest.
        Err(_) => {
            let id = EventId::derived(0, &format!("{platform}\0{user}")).to_string();
            Guest::new(platform, &id.to_lowercase())
                .map(Address::Guest)
                .unwrap_or(Address::Committee)
        }
    }
}

impl Inner {
    /// The group a platform message belongs to, from what is recorded: a
    /// message the platform delivered, else the log's mirror ref of a
    /// message the Speaker posted. `None` when neither knows it, or the
    /// log cannot be read now.
    async fn group_of_message(&self, message_ref: &str) -> Option<String> {
        if let Some(group) = lock(&self.state).delivered.get(message_ref) {
            return Some(group.clone());
        }
        let hub = self.hub.borrow().clone()?;
        let mirror = hub
            .mirror_of_message(&self.platform, message_ref)
            .await
            .ok()??;
        lock(&self.state)
            .table
            .group_named_by(&mirror.target)
            .map(str::to_owned)
    }

    /// A reply to `message_ref` was refused: heal the group the message is
    /// in, when it can be found ([`Inner::heal`] says when to retry).
    async fn heal_reply(self: &Arc<Self>, message_ref: &str) -> bool {
        match self.group_of_message(message_ref).await {
            Some(group) => self.heal(&group).await,
            None => false,
        }
    }

    async fn hub(&self) -> Result<Arc<dyn Hub>, GatewayError> {
        let mut hub = self.hub.subscribe();
        let ready = hub
            .wait_for(Option::is_some)
            .await
            .map_err(|_| GatewayError::NotRunning)?;
        ready.clone().ok_or(GatewayError::NotRunning)
    }

    /// Apply every binding the delivering side's subscription holds.
    fn drain_fresh(self: &Arc<Self>) {
        let mut fresh = lock(&self.fresh);
        let Some(rx) = fresh.as_mut() else { return };
        loop {
            match rx.try_recv() {
                Ok(event) => {
                    if event.kind == Kind::Binding {
                        self.observe(&event);
                    }
                    lock(&self.state).sims.observe(&event);
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                    // The pump rebuilds on its own lag; this side only needs
                    // what is newest, which keeps coming.
                }
                Err(_) => return,
            }
        }
    }

    /// A live binding event: apply it, then join the group a bind leaves
    /// bound, or (after the grace) release the one an unbind leaves bound to
    /// nothing.
    fn observe(self: &Arc<Self>, event: &Event) {
        let mut state = lock(&self.state);
        let Some(binding) = state.table.observe(event, &self.platform) else {
            return;
        };
        let group = binding.group_id;
        let bound = state.table.committee_of(&group).is_some();
        if binding.action == BindingAction::Bind {
            // A rebind: a refused join may be tried again.
            state.memberships.unpark(&group);
        }
        let want = match binding.action {
            BindingAction::Bind if bound => Want::Held,
            BindingAction::Unbind if !bound => Want::Released,
            _ => return,
        };
        let State { memberships, .. } = &mut *state;
        self.want_membership(memberships, &group, want);
    }

    /// Replace the table with one rebuilt from the log, then bring the
    /// memberships in line with it: every group the log ever bound is adopted
    /// while bound and released once bound to nothing. What the platform
    /// already confirmed this run is not asked again; after a restart
    /// nothing is confirmed, so every group is (idempotently).
    fn replace_table(self: &Arc<Self>, table: BindingTable) {
        let mut state = lock(&self.state);
        state.table = table;
        let groups: BTreeSet<String> = state.table.ever.iter().cloned().collect();
        for group in groups {
            let want = if state.table.committee_of(&group).is_some() {
                Want::Held
            } else {
                Want::Released
            };
            let State { memberships, .. } = &mut *state;
            self.want_membership(memberships, &group, want);
        }
    }

    async fn route_unbound(
        &self,
        roster: &Roster,
        inbound: Inbound,
    ) -> Result<Delivered, GatewayError> {
        // A mention, or a reply the platform attributes to the bot, is for
        // the Speaker. So is anything answering one of its posts, however
        // the platform classed it: the Speaker replies in the thread of the
        // person's message, so the thread is the Speaker's while its root is
        // the person's.
        let answers_us = {
            let state = lock(&self.state);
            inbound.refs().any(|r| state.posted.contains(r))
        };
        if !(answers_us || matches!(inbound.addressing, Addressing::Mention | Addressing::Reply)) {
            return Ok(Delivered::Dropped);
        }
        let (sender, sender_bot_id) = inbound.author(roster, &self.platform)?;
        let mention = UnboundMention {
            platform: self.platform.clone(),
            group_id: inbound.group_id,
            group_name: inbound.group_name,
            message_ref: inbound.message_ref,
            thread_ref: inbound.thread_ref,
            reply_to_message_ref: inbound.reply_to,
            thread_root_message_ref: inbound.thread_root,
            addressing: inbound.addressing.as_str().to_owned(),
            sender,
            sender_is_bot: inbound.sender_is_bot,
            sender_bot_id,
            text: inbound.text,
        };
        self.unbound_tx
            .send(mention)
            .await
            .map_err(|_| GatewayError::SpeakerGone)?;
        Ok(Delivered::Unbound)
    }

    /// A message in a one-to-one chat goes to the Speaker only when it
    /// replies to something (its approval handler finds out whether that
    /// is one of its direct posts). Free-form direct text is nobody's
    /// approval and is dropped.
    async fn route_direct(
        &self,
        roster: &Roster,
        inbound: Inbound,
    ) -> Result<Delivered, GatewayError> {
        let Some(reply_to) = inbound.reply_to.filter(|r| !r.trim().is_empty()) else {
            return Ok(Delivered::Dropped);
        };
        if inbound.text.trim().is_empty() {
            return Ok(Delivered::Dropped);
        }
        let reply = DirectReply {
            platform: self.platform.clone(),
            message_ref: inbound.message_ref,
            reply_to,
            sender: sender_address(roster, &self.platform, &inbound.sender),
            sender_id: inbound.sender,
            text: inbound.text,
        };
        self.direct_tx
            .send(reply)
            .await
            .map_err(|_| GatewayError::SpeakerGone)?;
        Ok(Delivered::Direct)
    }

    async fn record(
        &self,
        hub: &dyn Hub,
        roster: &Roster,
        committee: &CommitteeId,
        inbound: &Inbound,
        simulated_by: Option<&Name>,
    ) -> Result<Event, GatewayError> {
        let id = EventId::derived(
            0,
            &format!(
                "chat\0{}\0{committee}\0{}",
                self.platform, inbound.message_ref
            ),
        );
        let mut pause = APPEND_RETRY;
        let mut attempt = 1;
        loop {
            let result = match self
                .chat_event(hub, roster, committee, inbound, simulated_by)
                .await
            {
                Ok(chat) => hub.append(chat.with_id(id.clone())).await,
                Err(error) => Err(error),
            };
            match result {
                Ok(appended) => return Ok(appended.event),
                Err(error @ (HubError::Unavailable(_) | HubError::Other(_)))
                    if attempt < APPEND_ATTEMPTS =>
                {
                    tracing::warn!(%committee, %error, attempt, "cannot record chat yet; retrying");
                    tokio::time::sleep(pause).await;
                    pause = pause.saturating_mul(2);
                    attempt += 1;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    async fn chat_event(
        &self,
        hub: &dyn Hub,
        roster: &Roster,
        committee: &CommitteeId,
        inbound: &Inbound,
        simulated_by: Option<&Name>,
    ) -> Result<NewEvent, HubError> {
        let (from, sender_bot_id) = inbound.author(roster, &self.platform)?;
        let mut chat = NewEvent::new(committee.clone(), Kind::Chat, from, inbound.text.clone())
            .with_source(Source {
                platform: self.platform.clone(),
                group_id: inbound.group_id.clone(),
                group_name: inbound.group_name.clone(),
                simulated: simulated_by.is_some(),
                sender_is_bot: inbound.sender_is_bot,
                sender_bot_id,
                simulated_by: simulated_by.cloned(),
            })
            .with_mirror(Mirror {
                platform: self.platform.clone(),
                message_ref: inbound.message_ref.clone(),
                thread_ref: inbound.thread_ref.clone(),
            })
            .with_meta(meta::ADDRESSING, json!(inbound.addressing.as_str()));
        if let Some(reply_to) = &inbound.reply_to {
            chat = chat.with_meta(meta::REPLY_TO, json!(reply_to));
        }
        if let Some(root) = &inbound.thread_root {
            chat = chat.with_meta(meta::THREAD_ROOT, json!(root));
        }
        if !inbound.sender_is_bot && !inbound.mentions.is_empty() {
            let mentioned: Vec<Value> = inbound
                .mentions
                .iter()
                .map(|m| {
                    let mut mention = json!({
                        "address": sender_address(roster, &self.platform, &m.user).to_string(),
                        "name": m.name,
                    });
                    if m.is_bot {
                        mention["is_bot"] = json!(true);
                    }
                    mention
                })
                .collect();
            chat = chat.with_meta(meta::MENTIONS, Value::Array(mentioned));
        }
        let mut to = Vec::new();
        if let Some(thread) = self.mirrored_thread(hub, committee, inbound).await? {
            chat = chat.in_thread(thread.root);
            // A person speaking after an answer corrects it: the agents are
            // told whose answer this overrides.
            if let Some(answer) = thread.latest_answer
                && chat.from.as_senator().is_some()
            {
                chat = chat.with_meta(meta::OVERRIDES, json!(answer.0));
            }
            // Only the Speaker may route an admitted bot question to agents.
            if !inbound.sender_is_bot {
                to.extend(thread.agents);
            }
        }
        if inbound.addressing == Addressing::Mention {
            to.push(Address::Speaker);
        }
        Ok(chat.with_to(to))
    }

    /// The log thread a platform message belongs to: the one whose copy is
    /// the message's thread root or, failing that, the message it replies
    /// to.
    async fn mirrored_thread(
        &self,
        hub: &dyn Hub,
        committee: &CommitteeId,
        inbound: &Inbound,
    ) -> Result<Option<MirroredThread>, HubError> {
        for candidate in [&inbound.thread_root, &inbound.reply_to]
            .into_iter()
            .flatten()
        {
            let Some(mirror) = hub.mirror_of_message(&self.platform, candidate).await? else {
                continue;
            };
            if &mirror.committee != committee {
                continue;
            }
            // The Speaker's pinned cards are copies of no thread: a reply to
            // one is plain chat in the group.
            if mirror.target.contains("#pinned-") {
                continue;
            }
            let Some(hit) = hub.get(committee, mirror.seq).await? else {
                continue;
            };
            let root = hit.thread.unwrap_or(hit.seq);
            let thread = hub.thread(committee, root).await?;
            let people = hub.roster().await?.people();
            let latest_answer = thread
                .iter()
                .filter(|e| e.kind == Kind::Answer && !is_provisional(e))
                .map(|e| e.seq)
                .max();
            return Ok(Some(MirroredThread {
                root,
                agents: thread_agents(&thread, root, &people),
                latest_answer,
            }));
        }
        Ok(None)
    }
}

/// A log thread a platform reply landed in.
struct MirroredThread {
    root: Seq,
    /// The agents taking part in it.
    agents: Vec<Address>,
    /// Its latest answer, if any (a provisional one is none).
    latest_answer: Option<Seq>,
}

fn thread_agents(thread: &[Event], root: Seq, people: &senate_core::People) -> Vec<Address> {
    let participants = match thread.split_first() {
        Some((first, replies)) if first.seq == root => thread_participants(first, replies),
        // The root is not stored (it always should be): its replies'
        // authors still take part.
        _ => {
            let mut from: Vec<Address> = Vec::new();
            for event in thread {
                if !from.contains(&event.from) {
                    from.push(event.from.clone());
                }
            }
            from
        }
    };
    participants
        .into_iter()
        .filter(|a| people.is_agent_address(a))
        .collect()
}

/// Group to committee, as the log's `binding` events say.
#[derive(Debug, Default)]
struct BindingTable {
    groups: HashMap<String, CommitteeId>,
    /// The Agent groups among them.
    agents: HashSet<String>,
    /// Every group any binding named, bound now or not.
    ever: HashSet<String>,
    /// Highest binding seq applied per committee, so an event seen twice
    /// (the replay and the subscription) is applied once.
    applied: HashMap<CommitteeId, Seq>,
}

impl BindingTable {
    async fn rebuild(hub: &dyn Hub, platform: &str) -> Result<Self, HubError> {
        let mut bindings = Vec::new();
        let mut applied: HashMap<CommitteeId, Seq> = HashMap::new();
        for event in hub.bindings().await? {
            let seen = applied.entry(event.committee.clone()).or_default();
            *seen = (*seen).max(event.seq);
            if let Some(binding) = binding_of(&event, platform) {
                bindings.push((event.ts, event.seq, event.committee, binding));
            }
        }
        // Bindings of different committees interleave: replay in time order.
        bindings.sort_by_key(|(ts, seq, _, _)| (*ts, *seq));
        let mut table = Self {
            applied,
            ..Self::default()
        };
        for (_, _, committee, binding) in bindings {
            table.apply(&committee, &binding);
        }
        Ok(table)
    }

    /// Apply a live binding event; the binding applied, if it was new.
    fn observe(&mut self, event: &Event, platform: &str) -> Option<BindingPayload> {
        let applied = self.applied.entry(event.committee.clone()).or_default();
        if event.seq <= *applied {
            return None;
        }
        *applied = event.seq;
        let binding = binding_of(event, platform)?;
        self.apply(&event.committee, &binding);
        Some(binding)
    }

    fn apply(&mut self, committee: &CommitteeId, binding: &BindingPayload) {
        self.ever.insert(binding.group_id.clone());
        match binding.action {
            BindingAction::Bind => {
                self.groups
                    .insert(binding.group_id.clone(), committee.clone());
                if binding.role == senate_core::GroupRole::Agents {
                    self.agents.insert(binding.group_id.clone());
                } else {
                    self.agents.remove(&binding.group_id);
                }
            }
            BindingAction::Unbind => {
                if self.groups.get(&binding.group_id) == Some(committee) {
                    self.groups.remove(&binding.group_id);
                }
            }
        }
    }

    fn committee_of(&self, group_id: &str) -> Option<&CommitteeId> {
        self.groups.get(group_id)
    }

    /// The bound group a mirror's target names: the group itself, or the
    /// group with a `#role` suffix (the longest match wins).
    fn group_named_by(&self, target: &str) -> Option<&str> {
        self.groups
            .keys()
            .filter(|g| {
                target == g.as_str()
                    || target
                        .strip_prefix(g.as_str())
                        .is_some_and(|rest| rest.starts_with('#'))
            })
            .max_by_key(|g| g.len())
            .map(String::as_str)
    }
}

/// A binding on this platform the table may act on. Only the Speaker binds
/// groups: a `binding` from anyone else is ignored, whatever it says (the
/// server refuses the kind from senators too; a wrong row here would route
/// a group's chat into another committee's log).
fn binding_of(event: &Event, platform: &str) -> Option<BindingPayload> {
    if event.kind != Kind::Binding || event.from != Address::Speaker {
        return None;
    }
    event.binding().filter(|b| b.platform == platform)
}

/// The platform's surface as the Speaker gets it: every call goes through,
/// and what was posted is remembered.
struct RecordingSurface {
    inner: Arc<Inner>,
}

impl RecordingSurface {
    /// A post into a bound group was refused and the platform has not
    /// confirmed the bot's membership of the group (a bind and the Speaker's first posts
    /// there happen together, while the adopt is still under way): adopt it
    /// now. A reply names a message, not a group: the group is found from
    /// the message. True when the post should be tried once more.
    async fn refused_for_want_of_membership(
        &self,
        target: &PostTarget,
        result: &Result<Posted, SurfaceError>,
    ) -> bool {
        match (target, result) {
            (PostTarget::NewRoot { group_id }, Err(SurfaceError::Rejected(_))) => {
                self.inner.heal(group_id).await
            }
            (PostTarget::Reply { message_ref, .. }, Err(SurfaceError::Rejected(_))) => {
                self.inner.heal_reply(message_ref).await
            }
            _ => false,
        }
    }

    /// The simulated conversation a post belongs to, if any: the log is
    /// read up to now first, so an event the Speaker just appended (a
    /// relay it is about to post a card for) is known.
    async fn sim_route(&self, target: &PostTarget, operation_id: &str) -> Option<sim::SimRoute> {
        self.inner.drain_fresh();
        self.inner.sim_route(target, operation_id).await
    }

    /// A `sim:` ref is Senate's own, and the platform never saw it. A
    /// conversation that is not live keeps posts for it off the platform,
    /// but one this run no longer holds (forgotten after a restart, or
    /// evicted) does not, and nothing else should name one. The platform is
    /// never asked about such a ref: the call is refused here, and the
    /// Speaker passes it over.
    fn orphaned_sim_ref(message_ref: &str) -> Result<(), SurfaceError> {
        if message_ref.starts_with(SIM_REF_PREFIX) {
            tracing::debug!(
                message_ref,
                "a simulated message this run no longer holds; not sent to the platform"
            );
            return Err(SurfaceError::Rejected(format!(
                "{message_ref} is a simulated message the platform never saw"
            )));
        }
        Ok(())
    }

    /// Reply progress on a message of a conversation that is not live is
    /// dropped here (true); one this run no longer holds is refused.
    fn progress_off_platform(&self, message_ref: &str) -> Result<bool, SurfaceError> {
        if lock(&self.inner.state).sims.is_offline(message_ref) == Some(true) {
            return Ok(true);
        }
        Self::orphaned_sim_ref(message_ref)?;
        Ok(false)
    }

    fn orphaned_sim_target(target: &PostTarget) -> Result<(), SurfaceError> {
        match target {
            PostTarget::Reply { message_ref, .. } => Self::orphaned_sim_ref(message_ref),
            PostTarget::NewRoot { .. } => Ok(()),
        }
    }

    /// A conversation's post, kept off the platform: recorded only.
    fn post_offline(
        &self,
        route: &sim::SimRoute,
        text: &str,
        card: bool,
        operation_id: &str,
    ) -> Posted {
        lock(&self.inner.state)
            .sims
            .post_offline(route, text, card, operation_id)
    }

    /// A live conversation's post, made on the platform: recorded too.
    fn record_live(
        &self,
        route: Option<&sim::SimRoute>,
        text: &str,
        card: bool,
        operation_id: &str,
        result: &Result<Posted, SurfaceError>,
    ) {
        if let (Some(route), Ok(posted)) = (route, result) {
            lock(&self.inner.state)
                .sims
                .record_post(route, text, card, operation_id, posted);
        }
    }

    fn posted(&self, result: Result<Posted, SurfaceError>) -> Result<Posted, SurfaceError> {
        if let Ok(posted) = &result {
            let mut state = lock(&self.inner.state);
            state.posted.insert(&posted.message_ref);
            if let Some(thread) = &posted.thread_ref {
                state.posted.insert(thread);
            }
        }
        result
    }
}

#[async_trait]
impl ChatSurface for RecordingSurface {
    fn platform(&self) -> &str {
        &self.inner.platform
    }

    async fn post(
        &self,
        target: PostTarget,
        markdown: &str,
        operation_id: &str,
    ) -> Result<Posted, SurfaceError> {
        let route = self.sim_route(&target, operation_id).await;
        if let Some(route) = route.as_ref().filter(|r| !r.live) {
            return Ok(self.post_offline(route, markdown, false, operation_id));
        }
        Self::orphaned_sim_target(&target)?;
        let mut posted = self
            .inner
            .surface
            .post(target.clone(), markdown, operation_id)
            .await;
        if self.refused_for_want_of_membership(&target, &posted).await {
            posted = self
                .inner
                .surface
                .post(target, markdown, operation_id)
                .await;
        }
        self.record_live(route.as_ref(), markdown, false, operation_id, &posted);
        self.posted(posted)
    }

    /// Straight to the platform: a one-to-one chat is no group to heal,
    /// remember, or simulate.
    async fn post_direct(
        &self,
        user: &str,
        markdown: &str,
        operation_id: &str,
    ) -> Result<Posted, SurfaceError> {
        self.inner
            .surface
            .post_direct(user, markdown, operation_id)
            .await
    }

    async fn post_mentioning(
        &self,
        target: PostTarget,
        markdown: &str,
        user: &str,
        operation_id: &str,
    ) -> Result<Posted, SurfaceError> {
        let route = self.sim_route(&target, operation_id).await;
        let text = format!("@{user} {markdown}");
        if let Some(route) = route.as_ref().filter(|r| !r.live) {
            return Ok(self.post_offline(route, &text, false, operation_id));
        }
        Self::orphaned_sim_target(&target)?;
        let mut posted = self
            .inner
            .surface
            .post_mentioning(target.clone(), markdown, user, operation_id)
            .await;
        if self.refused_for_want_of_membership(&target, &posted).await {
            posted = self
                .inner
                .surface
                .post_mentioning(target, markdown, user, operation_id)
                .await;
        }
        self.record_live(route.as_ref(), &text, false, operation_id, &posted);
        self.posted(posted)
    }

    /// [`post_mentioning`](Self::post_mentioning)'s twin for a sub-question
    /// to an external bot: simulated, healed and remembered alike, so the
    /// bot's reply to it is recognised as a reply to the Speaker.
    async fn post_bot_mention(
        &self,
        target: PostTarget,
        markdown: &str,
        bot_user: &str,
        operation_id: &str,
    ) -> Result<Posted, SurfaceError> {
        let route = self.sim_route(&target, operation_id).await;
        let text = format!("@{bot_user} {markdown}");
        if let Some(route) = route.as_ref().filter(|r| !r.live) {
            return Ok(self.post_offline(route, &text, false, operation_id));
        }
        Self::orphaned_sim_target(&target)?;
        let mut posted = self
            .inner
            .surface
            .post_bot_mention(target.clone(), markdown, bot_user, operation_id)
            .await;
        if self.refused_for_want_of_membership(&target, &posted).await {
            posted = self
                .inner
                .surface
                .post_bot_mention(target, markdown, bot_user, operation_id)
                .await;
        }
        self.record_live(route.as_ref(), &text, false, operation_id, &posted);
        self.posted(posted)
    }

    async fn post_card(
        &self,
        target: PostTarget,
        card: &Card,
        operation_id: &str,
    ) -> Result<Posted, SurfaceError> {
        let route = self.sim_route(&target, operation_id).await;
        let text = sim::card_text(card);
        if let Some(route) = route.as_ref().filter(|r| !r.live) {
            return Ok(self.post_offline(route, &text, true, operation_id));
        }
        Self::orphaned_sim_target(&target)?;
        let mut posted = self
            .inner
            .surface
            .post_card(target.clone(), card, operation_id)
            .await;
        if self.refused_for_want_of_membership(&target, &posted).await {
            posted = self
                .inner
                .surface
                .post_card(target, card, operation_id)
                .await;
        }
        self.record_live(route.as_ref(), &text, true, operation_id, &posted);
        self.posted(posted)
    }

    async fn update_card(
        &self,
        message_ref: &str,
        card: &Card,
        operation_id: &str,
    ) -> Result<(), SurfaceError> {
        let offline = lock(&self.inner.state).sims.is_offline(message_ref);
        if offline == Some(true) {
            lock(&self.inner.state)
                .sims
                .record_update(message_ref, &sim::card_text(card));
            return Ok(());
        }
        Self::orphaned_sim_ref(message_ref)?;
        let updated = self
            .inner
            .surface
            .update_card(message_ref, card, operation_id)
            .await;
        if offline.is_some() && updated.is_ok() {
            lock(&self.inner.state)
                .sims
                .record_update(message_ref, &sim::card_text(card));
        }
        updated
    }

    async fn pin(&self, message_ref: &str, operation_id: &str) -> Result<(), SurfaceError> {
        if lock(&self.inner.state).sims.is_offline(message_ref) == Some(true) {
            return Ok(());
        }
        Self::orphaned_sim_ref(message_ref)?;
        self.inner.surface.pin(message_ref, operation_id).await
    }

    async fn create_group(
        &self,
        group: &NewGroup,
        operation_id: &str,
    ) -> Result<CreatedGroup, SurfaceError> {
        self.inner.surface.create_group(group, operation_id).await
    }

    async fn invite(
        &self,
        group_id: &str,
        users: &[String],
        operation_id: &str,
    ) -> Result<(), SurfaceError> {
        self.inner
            .surface
            .invite(group_id, users, operation_id)
            .await
    }

    async fn rename_group(
        &self,
        group_id: &str,
        name: &str,
        operation_id: &str,
    ) -> Result<(), SurfaceError> {
        self.inner
            .surface
            .rename_group(group_id, name, operation_id)
            .await
    }

    async fn set_announcement(
        &self,
        group_id: &str,
        section: &AnnouncementSection,
        operation_id: &str,
    ) -> Result<(), SurfaceError> {
        self.inner
            .surface
            .set_announcement(group_id, section, operation_id)
            .await
    }

    async fn adopt_group(&self, message_ref: &str) -> Result<AdoptedGroup, SurfaceError> {
        Self::orphaned_sim_ref(message_ref)?;
        self.inner.surface.adopt_group(message_ref).await
    }

    async fn release_group(&self, group_id: &str) -> Result<bool, SurfaceError> {
        self.inner.surface.release_group(group_id).await
    }

    async fn group_members(&self, group_id: &str) -> Result<Vec<String>, SurfaceError> {
        self.inner.surface.group_members(group_id).await
    }

    // Progress on a simulated message the platform never saw stays off it.

    async fn start_reply_progress(
        &self,
        message_ref: &str,
        label: &str,
        operation_id: &str,
    ) -> Result<(), SurfaceError> {
        if self.progress_off_platform(message_ref)? {
            return Ok(());
        }
        self.inner
            .surface
            .start_reply_progress(message_ref, label, operation_id)
            .await
    }

    async fn update_reply_progress(
        &self,
        message_ref: &str,
        label: &str,
        step_id: Option<&str>,
        operation_id: &str,
    ) -> Result<(), SurfaceError> {
        if self.progress_off_platform(message_ref)? {
            return Ok(());
        }
        self.inner
            .surface
            .update_reply_progress(message_ref, label, step_id, operation_id)
            .await
    }

    async fn finish_reply_progress(
        &self,
        message_ref: &str,
        text: &str,
        completed: bool,
        operation_id: &str,
    ) -> Result<(), SurfaceError> {
        if self.progress_off_platform(message_ref)? {
            return Ok(());
        }
        self.inner
            .surface
            .finish_reply_progress(message_ref, text, completed, operation_id)
            .await
    }
}

#[cfg(test)]
mod tests {
    use senate_core::{Account, Name, Principal};

    use super::*;

    fn roster() -> Roster {
        let mut alice = Principal::new(Name::new("alice").unwrap());
        alice.accounts.push(Account {
            platform: "chat".into(),
            id: "u_alice".into(),
        });
        Roster::new(vec![alice], Vec::new()).unwrap()
    }

    #[test]
    fn people_are_found_by_account_and_everyone_else_is_a_guest() {
        let roster = roster();
        assert_eq!(
            sender_address(&roster, "chat", "u_alice").to_string(),
            "senator::alice"
        );
        assert_eq!(
            sender_address(&roster, "chat", "u_9f").to_string(),
            "guest::chat/u_9f"
        );
        // The same account on another platform is someone else.
        assert_eq!(
            sender_address(&roster, "other", "u_alice").to_string(),
            "guest::other/u_alice"
        );
        // An id no address can hold is named by a stable hash.
        let odd = sender_address(&roster, "chat", "has spaces / and slashes");
        assert!(odd.as_guest().is_some(), "{odd}");
        assert_eq!(
            odd,
            sender_address(&roster, "chat", "has spaces / and slashes")
        );
    }

    #[test]
    fn a_mention_says_it_is_a_bot_only_when_it_is() -> anyhow::Result<()> {
        let person: PlatformMention = serde_json::from_value(json!({"user":"u_1","name":"Al"}))?;
        assert!(!person.is_bot);
        assert_eq!(
            serde_json::to_value(&person)?,
            json!({"user":"u_1","name":"Al"})
        );
        let bot: PlatformMention =
            serde_json::from_value(json!({"user":"ou_bot","name":"iBot","is_bot":true}))?;
        assert!(bot.is_bot);
        assert_eq!(
            serde_json::to_value(&bot)?,
            json!({"user":"ou_bot","name":"iBot","is_bot":true})
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_chat_records_which_mentions_are_bots() -> anyhow::Result<()> {
        let config = crate::SenatedConfig::from_toml_str(
            "listen = \"127.0.0.1:0\"\ndatabase_url = \"memory:\"\n",
        )?;
        let gateway = ChatGateway::new(Arc::new(crate::NoChat));
        let _mount = gateway.mount().unwrap();
        let daemon = crate::Assembly::new(config)
            .component(gateway.clone())
            .start()
            .await?;
        let hub = daemon.hub();
        let committee = CommitteeId::new("refund")?;
        hub.append(
            NewEvent::new(committee.clone(), Kind::Binding, Address::Speaker, "bound")
                .with_binding(&BindingPayload {
                    action: BindingAction::Bind,
                    platform: "none".into(),
                    group_id: "g".into(),
                    group_name: None,
                    role: senate_core::GroupRole::People,
                }),
        )
        .await?;
        let inbound: Inbound = serde_json::from_value(json!({
            "group_id":"g", "sender":"u_pm", "message_ref":"m_add",
            "addressing":"mention", "text":"/bot add @iBot 负责库存",
            "mentions":[
                {"user":"ou_bot","name":"iBot","is_bot":true},
                {"user":"u_al","name":"Al"}
            ],
        }))?;
        let Delivered::Recorded(chat) = gateway.deliver(inbound).await? else {
            panic!("expected a bound chat");
        };
        assert_eq!(
            chat.meta.get(meta::MENTIONS),
            Some(&json!([
                {"address":"guest::none/ou_bot","name":"iBot","is_bot":true},
                {"address":"guest::none/u_al","name":"Al"}
            ]))
        );
        daemon.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn external_bot_never_inherits_a_roster_account() -> anyhow::Result<()> {
        let config = crate::SenatedConfig::from_toml_str(
            r#"
listen = "127.0.0.1:0"
database_url = "memory:"
[[roster.principals]]
handle = "alice"
accounts = [{platform = "none", id = "ou_bot"}]
"#,
        )?;
        let gateway = ChatGateway::new(Arc::new(crate::NoChat));
        let mut mount = gateway.mount().unwrap();
        let daemon = crate::Assembly::new(config)
            .component(gateway.clone())
            .start()
            .await?;
        let hub = daemon.hub();
        let roster = hub.roster().await?;
        assert!(roster.by_account("none", "ou_bot").is_some());
        let legacy = json!({
            "group_id":"g", "sender":"ou_bot", "message_ref":"m",
            "addressing":"mention", "mentions":[], "text":"/bind refund",
            "thread_root":null, "thread_ref":null, "reply_to":null, "group_name":null
        });
        let mut inbound: Inbound = serde_json::from_value(legacy.clone())?;
        assert_eq!(serde_json::to_value(&inbound)?, legacy);
        inbound.sender_is_bot = true;
        inbound.is_direct = true;
        inbound.reply_to = Some("approval".into());
        assert_eq!(gateway.deliver(inbound.clone()).await?, Delivered::Dropped);
        inbound.is_direct = false;
        inbound.reply_to = None;
        assert_eq!(gateway.deliver(inbound.clone()).await?, Delivered::Unbound);
        let mention = mount.unbound.try_recv()?;
        assert!(mention.sender_is_bot);
        assert_eq!(mention.sender_bot_id.as_deref(), Some("ou_bot"));
        assert_eq!(mention.sender.to_string(), "guest::none/ou_bot");
        let committee = CommitteeId::new("refund")?;
        hub.append(
            NewEvent::new(committee.clone(), Kind::Binding, Address::Speaker, "bound")
                .with_binding(&BindingPayload {
                    action: BindingAction::Bind,
                    platform: "none".into(),
                    group_id: "g".into(),
                    group_name: None,
                    role: senate_core::GroupRole::People,
                }),
        )
        .await?;
        let worker: Address = "senator::worker".parse()?;
        let relay = hub
            .append(
                NewEvent::new(committee.clone(), Kind::Question, Address::Speaker, "ETA?")
                    .on_behalf_of(mention.sender.clone())
                    .to(worker.clone())
                    .with_source(Source {
                        platform: "none".into(),
                        group_id: "g".into(),
                        group_name: None,
                        sender_is_bot: true,
                        sender_bot_id: Some("ou_bot".into()),
                        simulated: false,
                        simulated_by: None,
                    }),
            )
            .await?
            .event;
        hub.put_mirror(senate_core::MirrorRef {
            committee: committee.clone(),
            seq: relay.seq,
            platform: "none".into(),
            target: "g".into(),
            message_ref: "ack".into(),
            thread_ref: None,
        })
        .await?;
        inbound.reply_to = Some("ack".into());
        for id in [None, Some("ou_bot".to_owned())] {
            inbound.message_ref.push('x');
            inbound.sender_bot_id = id;
            let Delivered::Recorded(chat) = gateway.deliver(inbound.clone()).await? else {
                panic!("expected bound chat");
            };
            assert_eq!(chat.from, mention.sender);
            assert!(!roster.is_person_address(&chat.from));
            assert_eq!(chat.thread, Some(relay.seq));
            assert_eq!(chat.to, vec![Address::Speaker]);
            let source = chat.source.unwrap();
            assert!(source.sender_is_bot);
            assert_eq!(source.sender_bot_id.as_deref(), Some("ou_bot"));
            let request = NewEvent::new(committee.clone(), Kind::Request, Address::Speaker, "run")
                .on_behalf_of(chat.from)
                .with_source(source);
            assert!(matches!(
                hub.append(request).await,
                Err(HubError::Rejected(_))
            ));
        }
        // The same account as a person can still reach thread participants.
        inbound.message_ref.push('x');
        inbound.sender_is_bot = false;
        inbound.sender_bot_id = None;
        let Delivered::Recorded(chat) = gateway.deliver(inbound).await? else {
            panic!("expected a person in the bound thread");
        };
        assert!(roster.is_person_address(&chat.from));
        assert!(chat.to.contains(&worker));
        daemon.shutdown().await?;
        Ok(())
    }
}
