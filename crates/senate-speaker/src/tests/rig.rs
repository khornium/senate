//! Shared scaffolding: a Speaker over the in-memory Hub and fake surface,
//! plus builders for the events the gateway and the bridges would append.

use std::sync::Arc;

use ractor::ActorRef;
use senate_core::{
    Account, Address, BindingAction, BindingPayload, CommitteeId, DirectReply, Event, Guest, Hub,
    Kind, Locale, Mirror, Name, NewEvent, Principal, Roster, SeatedAgent, SenatorName, Seq, Source,
    UnboundMention,
};
use serde_json::json;
use tokio::sync::mpsc;

use super::hub::MemoryHub;
use super::surface::{FakeSurface, PLATFORM};
use crate::{CURSOR, ScriptedBrain, Speaker, SpeakerArgs, SpeakerConfig, SpeakerMsg};

pub(crate) const GROUP: &str = "backend";
pub(crate) const GROUP_NAME: &str = "退款 v2 · 后端群";
/// Not on the roster: what the gateway makes of an unknown sender.
pub(crate) const STRANGER: &str = "u_0123456789";

pub(crate) fn committee(name: &str) -> CommitteeId {
    CommitteeId::new(name).expect("committee id")
}

pub(crate) fn refund() -> CommitteeId {
    committee("refund-v2")
}

pub(crate) fn name(handle: &str) -> Name {
    Name::new(handle).expect("handle")
}

pub(crate) fn path(text: &str) -> SenatorName {
    text.parse().expect("senator name")
}

/// The agent each person runs, unless a test seats more: alice runs
/// `claude`, bob `copilot`, pm `aider`. carol and mallory are not seated
/// with one; theirs are `cline` and `devin` where a test needs a name.
const AGENTS: [(&str, &str); 5] = [
    ("alice", "claude"),
    ("bob", "copilot"),
    ("pm", "aider"),
    ("carol", "cline"),
    ("mallory", "devin"),
];

/// The one agent `handle` runs (see [`AGENTS`]).
pub(crate) fn agent_path(handle: &str) -> SenatorName {
    let (_, agent) = AGENTS
        .iter()
        .find(|(person, _)| *person == handle)
        .unwrap_or_else(|| panic!("{handle} runs no agent in these tests"));
    path(agent)
}

/// The person who runs `agent`: the [`AGENTS`] table, and alice for the
/// second agent (`codex`) tests seat for her.
pub(crate) fn runner_of(agent: &SenatorName) -> Name {
    if agent.as_str() == "codex" {
        return name("alice");
    }
    let (person, _) = AGENTS
        .iter()
        .find(|(_, a)| *a == agent.as_str())
        .unwrap_or_else(|| panic!("nobody runs {agent} in these tests"));
    name(person)
}

/// `senator::<agent>` for the agent `handle` runs.
pub(crate) fn agent(handle: &str) -> Address {
    Address::Senator(agent_path(handle))
}

/// `senator::<agent>`: one of several agents `handle` runs (the test seats
/// it under them).
pub(crate) fn agent_named(handle: &str, agent: &str) -> Address {
    let _ = handle;
    Address::Senator(path(agent))
}

/// `senator::<handle>`: the person.
pub(crate) fn user(handle: &str) -> Address {
    Address::senior(&name(handle))
}

/// `guest::chat/<id>`: someone in chat who is not on the roster.
pub(crate) fn guest(id: &str) -> Address {
    Address::Guest(Guest::new(PLATFORM, id).expect("guest"))
}

/// What a sender is in the log: a handle on the roster is that person,
/// anything else (like [`STRANGER`]) a guest, as the gateway records them.
pub(crate) fn sender(from: &str) -> Address {
    let known = Name::new(from).is_ok_and(|handle| roster().principal(&handle).is_some());
    if known { user(from) } else { guest(from) }
}

/// pm, alice and bob, each running one agent (see [`AGENTS`]) seated under
/// them, and each with an account on the chat platform (`u_<handle>`).
pub(crate) fn roster() -> Roster {
    let senior = |handle: &str, names: &[&str]| Principal {
        kind: senate_core::PrincipalKind::Person,
        handle: name(handle),
        names: names.iter().map(|n| (*n).to_owned()).collect(),
        accounts: vec![Account {
            platform: PLATFORM.into(),
            id: format!("u_{handle}"),
        }],
        committees: None,
    };
    let seated = |handle: &str| SeatedAgent::new(agent_path(handle), name(handle));
    Roster::new(
        vec![
            senior("pm", &["PM"]),
            senior("alice", &["Alice", "爱丽丝"]),
            senior("bob", &["Bob"]),
        ],
        vec![seated("pm"), seated("alice"), seated("bob")],
    )
    .expect("roster")
}

pub(crate) fn source() -> Source {
    Source {
        platform: PLATFORM.into(),
        group_id: GROUP.into(),
        group_name: Some(GROUP_NAME.into()),
        simulated: false,
        sender_is_bot: false,
        sender_bot_id: None,
        simulated_by: None,
    }
}

pub(crate) fn bind_event(committee_id: &CommitteeId, group: &str) -> NewEvent {
    NewEvent::new(
        committee_id.clone(),
        Kind::Binding,
        Address::Speaker,
        "bind",
    )
    .with_binding(&BindingPayload {
        action: BindingAction::Bind,
        platform: PLATFORM.into(),
        group_id: group.into(),
        group_name: Some(GROUP_NAME.into()),
        role: senate_core::GroupRole::People,
    })
}

/// The Agent group `group` bound to `committee_id`, as the Speaker records an
/// adopted one.
pub(crate) fn agents_bind_event(committee_id: &CommitteeId, group: &str) -> NewEvent {
    NewEvent::new(
        committee_id.clone(),
        Kind::Binding,
        Address::Speaker,
        "bind",
    )
    .with_binding(&BindingPayload {
        action: BindingAction::Bind,
        platform: PLATFORM.into(),
        group_id: group.into(),
        group_name: Some("[Agents] refund-v2".into()),
        role: senate_core::GroupRole::Agents,
    })
}

/// A `chat` exactly as the gateway records a mention of the Speaker.
pub(crate) fn mention(from: &str, text: &str, message_ref: &str) -> NewEvent {
    mention_in(&refund(), GROUP, from, text, message_ref)
}

pub(crate) fn mention_in(
    committee_id: &CommitteeId,
    group: &str,
    from: &str,
    text: &str,
    message_ref: &str,
) -> NewEvent {
    NewEvent::new(committee_id.clone(), Kind::Chat, sender(from), text)
        .to(Address::Speaker)
        .with_source(Source {
            group_id: group.into(),
            ..source()
        })
        .with_mirror(Mirror {
            platform: PLATFORM.into(),
            message_ref: message_ref.into(),
            thread_ref: None,
        })
        .with_meta("addressing", json!("mention"))
}

/// A human message in the platform thread of log thread `root`, quoting
/// `quoting`, as the gateway records it (not addressed to the Speaker).
pub(crate) fn in_thread(
    from: &str,
    text: &str,
    message_ref: &str,
    root: Seq,
    thread_ref: Option<String>,
    quoting: &str,
) -> NewEvent {
    NewEvent::new(refund(), Kind::Chat, sender(from), text)
        .in_thread(root)
        .with_source(source())
        .with_mirror(Mirror {
            platform: PLATFORM.into(),
            message_ref: message_ref.into(),
            thread_ref,
        })
        .with_meta("addressing", json!("reply"))
        .with_meta("reply_to_message_ref", json!(quoting))
}

/// A message in a group bound to no committee, as the gateway hands it over.
pub(crate) fn unbound(from: &str, text: &str, message_ref: &str) -> UnboundMention {
    UnboundMention {
        platform: PLATFORM.into(),
        group_id: "random".into(),
        group_name: Some("杂谈".into()),
        message_ref: message_ref.into(),
        thread_ref: None,
        reply_to_message_ref: None,
        thread_root_message_ref: None,
        addressing: "mention".into(),
        sender_is_bot: false,
        sender_bot_id: None,
        sender: sender(from),
        text: text.into(),
    }
}

pub(crate) fn question(from: Address, to: Address, body: &str) -> NewEvent {
    NewEvent::new(refund(), Kind::Question, from, body).to(to)
}

pub(crate) fn answer(from: Address, thread: Seq, to: Address, body: &str) -> NewEvent {
    NewEvent::new(refund(), Kind::Answer, from, body)
        .in_thread(thread)
        .to(to)
}

/// The carried tests read the Speaker in Chinese; English has its own.
pub(crate) fn config() -> SpeakerConfig {
    config_in(Locale::Zh)
}

pub(crate) fn config_in(locale: Locale) -> SpeakerConfig {
    let mut config = SpeakerConfig::new("/nonexistent/senate-speaker-tests");
    config.locale = locale;
    // The daily digest is armed from the wall clock (in the machine's zone,
    // 18:00 by default), which paused tokio time does not move. A test that
    // advances time would meet it whenever it runs just before 18:00: put it
    // half a day away. Tests of the daily digest send it themselves.
    config.memory.digest_at = (chrono::Local::now() + chrono::Duration::hours(12))
        .format("%H:%M")
        .to_string();
    config
}

pub(crate) use crate::tests_support::assert_senate_vocabulary;

pub(crate) struct Rig {
    pub(crate) hub: Arc<MemoryHub>,
    pub(crate) surface: Arc<FakeSurface>,
    pub(crate) brain: Arc<ScriptedBrain>,
    pub(crate) speaker: ActorRef<SpeakerMsg>,
    pub(crate) unbound: mpsc::Sender<UnboundMention>,
    /// Where people's direct replies are handed to the Speaker, when it was
    /// given a channel for them ([`SpeakerArgs::with_direct`]).
    pub(crate) direct: Option<mpsc::Sender<DirectReply>>,
    pub(crate) join: ractor::concurrency::JoinHandle<()>,
}

impl Rig {
    pub(crate) async fn start(hub: Arc<MemoryHub>) -> Self {
        Self::start_with(hub, FakeSurface::new(), ScriptedBrain::new()).await
    }

    pub(crate) async fn start_with(
        hub: Arc<MemoryHub>,
        surface: Arc<FakeSurface>,
        brain: Arc<ScriptedBrain>,
    ) -> Self {
        Self::start_config(hub, surface, brain, config()).await
    }

    pub(crate) async fn start_config(
        hub: Arc<MemoryHub>,
        surface: Arc<FakeSurface>,
        brain: Arc<ScriptedBrain>,
        config: SpeakerConfig,
    ) -> Self {
        let (unbound, rx) = mpsc::channel(16);
        let (direct, direct_rx) = mpsc::channel(16);
        let args = SpeakerArgs::new(hub.clone(), surface.clone(), brain.clone(), config, rx)
            .with_direct(direct_rx);
        let mut rig = Self::spawn(hub, surface, brain, args, unbound).await;
        rig.direct = Some(direct);
        rig
    }

    /// A Speaker on prepared `args` (e.g. the ones a predecessor ran on).
    pub(crate) async fn spawn(
        hub: Arc<MemoryHub>,
        surface: Arc<FakeSurface>,
        brain: Arc<ScriptedBrain>,
        args: SpeakerArgs,
        unbound: mpsc::Sender<UnboundMention>,
    ) -> Self {
        let (speaker, join) = Speaker::spawn(args).await.expect("speaker spawns");
        let rig = Self {
            hub,
            surface,
            brain,
            speaker,
            unbound,
            direct: None,
            join,
        };
        rig.settle().await;
        rig
    }

    /// Let the pumps forward what is pending, then wait until the Speaker
    /// has caught every committee up and no Brain call is in flight.
    pub(crate) async fn settle(&self) {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        ractor::call!(self.speaker, SpeakerMsg::Settle).expect("speaker settles");
    }

    pub(crate) async fn append(&self, event: NewEvent) -> Event {
        self.hub.append(event).await.expect("append").event
    }

    pub(crate) async fn mention_unbound(&self, mention: UnboundMention) {
        self.unbound.send(mention).await.expect("speaker listens");
        self.settle().await;
    }

    /// `handle` (a platform user id, `u_<handle>` for people on the
    /// roster) replies in their one-to-one chat to the direct post
    /// `reply_to`, as the gateway hands it over.
    pub(crate) async fn reply_direct(
        &self,
        from: &str,
        reply_to: &str,
        text: &str,
        message_ref: &str,
    ) {
        let sender_id = if Name::new(from).is_ok_and(|h| roster().principal(&h).is_some()) {
            format!("u_{from}")
        } else {
            from.to_owned()
        };
        let reply = DirectReply {
            platform: super::surface::PLATFORM.into(),
            message_ref: message_ref.into(),
            reply_to: reply_to.into(),
            sender: sender(from),
            sender_id,
            text: text.into(),
        };
        self.direct
            .as_ref()
            .expect("a speaker with direct replies")
            .send(reply)
            .await
            .expect("speaker listens");
        self.settle().await;
    }

    pub(crate) async fn cursor(&self, committee_id: &CommitteeId) -> Seq {
        self.hub.cursor(committee_id, CURSOR).await.expect("cursor")
    }

    pub(crate) async fn stop(self) {
        self.speaker.stop(None);
        self.join.await.expect("speaker stops");
    }
}
