use std::time::Duration;

use senate_core::{Address, Hub, Kind, NewEvent, Source, UnboundMention, meta};
use serde_json::json;

use super::hub::MemoryHub;
use super::rig::{
    GROUP, Rig, agent, agent_path, bind_event, committee, config, guest, mention, refund, source,
    unbound, user,
};
use super::surface::FakeSurface;
use crate::{ExternalBotPolicy, Intent, RelayKind, ScriptedBrain, SpeakerConfig, SpeakerMode};

const BOT: &str = "ou_bot";

fn enabled() -> SpeakerConfig {
    let mut settings = config();
    settings.external_bots = ExternalBotPolicy {
        enabled: true,
        committees: [(refund(), vec![BOT.into()])].into(),
        cooldown_secs: 0,
        ..Default::default()
    };
    settings
}

async fn start(settings: SpeakerConfig) -> Rig {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP))
        .await
        .expect("bind");
    hub.connect(&refund(), &agent_path("alice"));
    Rig::start_config(hub, FakeSurface::new(), ScriptedBrain::new(), settings).await
}

fn bot(id: &str, text: &str, message: &str) -> NewEvent {
    mention(id, text, message).with_source(Source {
        sender_is_bot: true,
        sender_bot_id: Some(id.into()),
        ..source()
    })
}

#[tokio::test]
async fn disabled_unlisted_unbound_and_inconsistent_senders_are_silent() {
    let rig = start(config()).await;
    rig.append(bot(BOT, "/status", "default")).await;
    rig.settle().await;
    assert!(rig.surface.posts().is_empty());
    rig.stop().await;

    let mut settings = enabled();
    settings.external_bots.enabled = false;
    let rig = start(settings).await;
    rig.append(bot(BOT, "/brief", "disabled")).await;
    rig.settle().await;
    assert!(rig.surface.posts().is_empty());
    rig.stop().await;

    let rig = start(enabled()).await;
    rig.append(bot("ou_other", "question?", "other")).await;
    let mut different = bot(BOT, "/brief", "elsewhere");
    different.committee = committee("elsewhere");
    rig.append(different).await;
    let mut inconsistent = bot(BOT, "/decide no", "inconsistent");
    inconsistent.from = user("alice");
    rig.append(inconsistent).await;
    rig.mention_unbound(UnboundMention {
        sender_is_bot: true,
        sender_bot_id: Some(BOT.into()),
        ..unbound("alice", "/bind new", "unbound")
    })
    .await;
    assert!(rig.hub.events(&committee("new")).is_empty());
    assert!(rig.surface.posts().is_empty());
    assert!(rig.brain.utterances().is_empty());
    assert!(
        rig.hub
            .events(&refund())
            .iter()
            .all(|e| e.kind != Kind::Decision)
    );
    rig.stop().await;
}

#[tokio::test]
async fn read_only_interpretation_and_question_keep_guest_attribution_even_in_agent_mode() {
    let mut settings = enabled();
    settings.mode = SpeakerMode::Agent;
    let rig = start(settings).await;
    rig.brain
        .interprets(Ok(Intent::None {
            reply: "ready".into(),
        }))
        .interprets(Ok(Intent::Relay {
            targets: vec!["alice".into()],
            kind: RelayKind::Question,
            body: "ETA?".into(),
        }));
    rig.append(bot(BOT, "ready?", "qa")).await;
    rig.settle().await;
    assert_eq!(rig.surface.texts(), ["ready"]);
    rig.append(bot(BOT, "ask alice", "relay")).await;
    rig.settle().await;
    let events = rig.hub.events(&refund());
    let relay = events
        .iter()
        .find(|e| e.kind == Kind::Question)
        .expect("question");
    assert_eq!(relay.to, [agent("alice")]);
    assert_eq!(relay.from, Address::Speaker);
    assert_eq!(relay.on_behalf_of, Some(guest(BOT)));
    assert!(
        relay
            .source
            .as_ref()
            .is_some_and(|s| s.sender_is_bot && s.sender_bot_id.as_deref() == Some(BOT))
    );
    assert!(rig.brain.conversations().is_empty());
    assert!(rig.surface.progress().is_empty());
    for command in ["/brief", "/status", "/memory", "/tell alice ETA?"] {
        let before = rig.surface.posts().len();
        rig.append(bot(BOT, command, command)).await;
        rig.settle().await;
        assert_eq!(rig.surface.posts().len(), before + 1, "{command}");
    }
    rig.stop().await;
}

#[tokio::test]
async fn commands_confirmations_and_brain_writes_are_denied_before_dispatch() {
    let rig = start(enabled()).await;
    for command in [
        "/decide approve",
        "/forget 1",
        "/correct 1 change",
        "/bind other",
        "/unbind",
        "/unseat claude",
        "/seat-policy show",
        "/agents",
        "/invite bob",
        "/output all",
        "/work alice run",
        "/reassign alice bob",
        "/tell alice do it",
        "yes",
        "@Speaker 对",
    ] {
        rig.append(bot(BOT, command, command)).await;
    }
    rig.settle().await;
    assert!(rig.brain.utterances().is_empty());
    rig.brain
        .interprets(Ok(Intent::Work {
            target: "alice".into(),
            instruction: "run".into(),
        }))
        .interprets(Ok(Intent::Relay {
            targets: vec!["alice".into()],
            kind: RelayKind::Request,
            body: "execute".into(),
        }));
    rig.append(bot(BOT, "run it", "work")).await;
    rig.append(bot(BOT, "execute it", "request")).await;
    rig.settle().await;
    assert_eq!(rig.brain.utterances().len(), 2);
    assert!(rig.brain.triage_inputs().is_empty());
    assert!(rig.surface.posts().is_empty());
    assert!(rig.hub.events(&committee("other")).is_empty());
    assert!(
        rig.hub
            .events(&refund())
            .iter()
            .skip(1)
            .all(|e| e.kind == Kind::Chat)
    );
    rig.stop().await;
}

#[tokio::test]
async fn hops_survive_restart_and_only_a_new_chat_from_a_non_bot_resets_them() {
    let rig = start(enabled()).await;
    let first = rig.append(bot(BOT, "/brief", "first")).await;
    rig.append(bot(BOT, "/status", "second").with_meta(meta::THREAD_ROOT, json!("first")))
        .await;
    rig.settle().await;
    assert_eq!(rig.surface.posts().len(), 2);
    let hub = rig.hub.clone();
    rig.stop().await;

    let rig = Rig::start_config(hub, FakeSurface::new(), ScriptedBrain::new(), enabled()).await;
    rig.append(NewEvent::new(refund(), Kind::Note, Address::Speaker, "ack").in_thread(first.seq))
        .await;
    rig.append(bot(BOT, "/status", "third").in_thread(first.seq))
        .await;
    rig.settle().await;
    assert!(rig.surface.posts().is_empty());
    let mut human = mention("pm", "continue", "person").in_thread(first.seq);
    human.to.clear();
    rig.append(human).await;
    rig.append(bot(BOT, "/status", "fourth").in_thread(first.seq))
        .await;
    rig.settle().await;
    assert_eq!(rig.surface.posts().len(), 1);
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn cooldown_is_per_group_and_bot_and_does_not_cancel_in_flight_interpretation() {
    let mut settings = enabled();
    settings.external_bots.allowed_bot_ids.push("ou_two".into());
    settings.external_bots.cooldown_secs = 15;
    let rig = start(settings).await;
    rig.brain
        .interprets(Ok(Intent::None { reply: "ok".into() }));
    rig.append(bot(BOT, "ready?", "first")).await;
    rig.append(bot(BOT, "ignored?", "second")).await;
    rig.append(bot("ou_two", "/brief", "third")).await;
    let mut other = bot(BOT, "/status", "fourth");
    other.source.as_mut().expect("source").group_id = "another".into();
    rig.append(other).await;
    rig.settle().await;
    assert_eq!(rig.brain.utterances().len(), 1);
    assert_eq!(rig.surface.posts().len(), 3);
    tokio::time::advance(Duration::from_secs(15)).await;
    rig.append(bot(BOT, "/brief", "fifth")).await;
    rig.settle().await;
    assert_eq!(rig.surface.posts().len(), 4);
    rig.stop().await;
}

/// Same two turns, changing one limiter at a time. The second chat points
/// to the relay's log root, not the platform chat that triggered it.
#[tokio::test(start_paused = true)]
async fn relay_roots_do_not_reset_the_hop_budget() {
    for (hops, cooldown, expected) in [(2, 0, 2), (1, 0, 1), (2, 15, 1)] {
        let mut settings = enabled();
        settings.external_bots.max_bot_hops = hops;
        settings.external_bots.cooldown_secs = cooldown;
        let rig = start(settings).await;
        rig.append(bot(BOT, "/tell alice ETA?", "first")).await;
        rig.settle().await;
        let relay = rig
            .hub
            .events(&refund())
            .into_iter()
            .find(|e| e.kind == Kind::Question)
            .expect("relay");
        rig.append(bot(BOT, "/brief", "second").in_thread(relay.seq))
            .await;
        rig.settle().await;
        assert_eq!(
            rig.surface.posts().len(),
            expected,
            "hops={hops}, cooldown={cooldown}"
        );
        rig.stop().await;
    }
}
