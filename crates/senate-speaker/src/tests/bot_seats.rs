//! External bot seats: the multi-hop taint ceiling, solicited calls to a
//! bot seat and the correlation of its reply, `/bot-seat`, and status
//! updates where there is no Agent group.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use senate_core::{
    Address, Event, EventId, ExternalBotSeat, ExternalBotSeatChange, Hub, Kind, Mirror, Name,
    NewEvent, OrchestrationMeta, OrchestrationStage, OutputLevel, PostTarget, Seq, Source,
    StatusPayload, StatusState, TriagePayload, TriageVerdict, meta,
};
use serde_json::json;

use super::hub::MemoryHub;
use super::rig::{
    GROUP, Rig, agent, agent_path, answer, bind_event, config, guest, mention, question, refund,
    source,
};
use super::surface::{Caps, FakeSurface, Post};
use crate::{ExternalBotPolicy, FollowupDecision, Intent, RelayKind, ScriptedBrain, SpeakerConfig};

const BOT: &str = "ou_bot";
const ALIAS: &str = "ibot";

fn seat(bot_id: &str, alias: &str) -> ExternalBotSeat {
    ExternalBotSeat {
        platform: "chat".into(),
        bot_id: bot_id.into(),
        alias: Name::new(alias).unwrap(),
        display_name: None,
        duty: "answers stock questions".into(),
        group_id: None,
        registered_by: Name::new("pm").unwrap(),
        generation: 0,
        expires_at: None,
        actions: Vec::new(),
        reply_timeout_secs: None,
    }
}

fn register(seat: ExternalBotSeat) -> NewEvent {
    ExternalBotSeatChange::Register(seat).event(refund(), EventId::new(), String::new())
}

fn unseat(bot_id: &str) -> NewEvent {
    ExternalBotSeatChange::Unseat {
        platform: "chat".into(),
        bot_id: bot_id.into(),
        by: Name::new("pm").unwrap(),
    }
    .event(refund(), EventId::new(), String::new())
}

/// External bots on, `ou_bot` and `ou_two` allowed, the 15 s cooldown kept.
fn enabled() -> SpeakerConfig {
    let mut settings = config();
    settings.external_bots = ExternalBotPolicy {
        enabled: true,
        committees: [(refund(), vec![BOT.into(), "ou_two".into()])].into(),
        cooldown_secs: 15,
        ..Default::default()
    };
    settings
}

/// A bound committee, alice's claude and pm's aider connected, and the bot
/// seated as `ibot`.
async fn hub_with_bot() -> Arc<MemoryHub> {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP)).await.unwrap();
    hub.connect(&refund(), &agent_path("alice"));
    hub.connect(&refund(), &agent_path("pm"));
    hub.append(register(seat(BOT, ALIAS))).await.unwrap();
    hub
}

fn mentions() -> Arc<FakeSurface> {
    FakeSurface::with(Caps {
        mentions: true,
        ..Caps::default()
    })
}

async fn start(hub: Arc<MemoryHub>, brain: Arc<ScriptedBrain>, settings: SpeakerConfig) -> Rig {
    Rig::start_config(hub, mentions(), brain, settings).await
}

fn reply_to(message_ref: &str) -> PostTarget {
    PostTarget::Reply {
        message_ref: message_ref.into(),
        in_thread: true,
    }
}

/// A bot's message as the gateway records it: from the bot guest, not
/// addressed to the Speaker unless it mentioned it.
fn bot_chat(bot: &str, text: &str, message_ref: &str) -> NewEvent {
    NewEvent::new(refund(), Kind::Chat, guest(bot), text)
        .with_source(Source {
            sender_is_bot: true,
            sender_bot_id: Some(bot.into()),
            ..source()
        })
        .with_mirror(Mirror {
            platform: "chat".into(),
            message_ref: message_ref.into(),
            thread_ref: None,
        })
        .with_meta(meta::ADDRESSING, json!("message"))
}

fn calls(rig: &Rig) -> Vec<Event> {
    rig.hub
        .events(&refund())
        .into_iter()
        .filter(|e| {
            e.from == Address::Speaker
                && e.kind == Kind::Question
                && e.meta.contains_key(meta::BOT_CALL_ID)
        })
        .collect()
}

fn bot_answers(rig: &Rig) -> Vec<Event> {
    rig.hub
        .events(&refund())
        .into_iter()
        .filter(|e| e.kind == Kind::Answer && e.meta.contains_key(meta::BOT_CALL_ID))
        .collect()
}

fn hops(rig: &Rig) -> Vec<(Event, OrchestrationMeta)> {
    rig.hub
        .events(&refund())
        .into_iter()
        .filter_map(|e| {
            let step = OrchestrationMeta::of(&e)?;
            (step.stage == OrchestrationStage::Dispatch && e.thread.is_none()).then_some((e, step))
        })
        .collect()
}

/// The post that called the bot: natively mentioning it.
fn call_posts(rig: &Rig) -> Vec<Post> {
    rig.surface
        .posts()
        .into_iter()
        .filter(|p| p.mention.as_deref() == Some(BOT))
        .collect()
}

fn ask_ibot(brain: &ScriptedBrain, body: &str) {
    brain.interprets(Ok(Intent::Relay {
        targets: vec![ALIAS.into()],
        kind: RelayKind::Request,
        body: body.into(),
    }));
}

// ----- 1. the taint ceiling ----------------------------------------------------

#[tokio::test]
async fn a_bot_answered_chain_only_asks_and_a_solicited_reply_needs_no_mention() {
    let brain = ScriptedBrain::new();
    brain.orchestrating();
    // Even asked for as a request, a relay to a bot seat is a question.
    ask_ibot(&brain, "库存还有多少？");
    brain
        .follows_up(Ok(FollowupDecision::Dispatch {
            targets: vec!["claude".into()],
            kind: RelayKind::Request,
            body: "按 ibot 说的库存去补货".into(),
            note: None,
        }))
        .follows_up(Ok(FollowupDecision::Conclude {
            summary: "库存 12 件，claude 已确认。".into(),
        }));
    let rig = start(hub_with_bot().await, brain, enabled()).await;
    let chat = rig
        .append(mention("pm", "@Speaker 问问 ibot 库存", "m_1"))
        .await;
    rig.settle().await;

    // The call: a question to the bot alone, with its call id, and posted
    // under pm's message natively mentioning the bot.
    let calls = calls(&rig);
    assert_eq!(calls.len(), 1, "{:#?}", rig.hub.events(&refund()));
    let call = &calls[0];
    assert_eq!(call.kind, Kind::Question);
    assert_eq!(call.to, vec![guest(BOT)]);
    assert_eq!(call.on_behalf_of, Some(super::rig::user("pm")));
    assert!(!call.meta.contains_key(meta::TRIAGE));
    let call_id = senate_core::bot_call_id_of(call).unwrap().to_owned();
    assert_eq!(
        call_id,
        senate_core::bot_call_id(&refund(), chat.seq, 1, BOT, 1)
    );
    let posted = call_posts(&rig);
    assert_eq!(posted.len(), 1, "{:#?}", rig.surface.posts());
    assert_eq!(posted[0].target, reply_to("m_1"));
    assert!(
        posted[0].markdown.contains(&call_id),
        "{}",
        posted[0].markdown
    );
    // Not a task: nobody triaged it.
    assert!(rig.brain.triage_inputs().is_empty());

    // The bot replies in the thread, without @Speaker, with a bare 「好的」.
    let reply = bot_chat(BOT, "好的", "b_1")
        .in_thread(chat.seq)
        .with_meta(meta::REPLY_TO, json!(posted[0].message_ref));
    let before = rig.surface.posts().len();
    rig.append(reply).await;
    rig.settle().await;
    let answers = bot_answers(&rig);
    assert_eq!(answers.len(), 1);
    let recorded = &answers[0];
    assert_eq!(recorded.from, Address::Speaker);
    assert_eq!(recorded.on_behalf_of, Some(guest(BOT)));
    assert_eq!(recorded.thread, Some(call.seq));
    assert_eq!(recorded.body, "好的");
    assert!(recorded.source.as_ref().is_some_and(|s| s.sender_is_bot));
    assert_eq!(
        senate_core::bot_call_id_of(recorded),
        Some(call_id.as_str())
    );
    // The Brain followed up with the bot's answer ...
    let inputs = rig.brain.followup_inputs();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].stages[0].seat, ALIAS);
    assert_eq!(inputs[0].stages[0].answer.as_deref(), Some("好的"));
    // ... and its request for claude went out as a question.
    let hops = hops(&rig);
    assert_eq!(hops.len(), 2, "{hops:#?}");
    let (second, step) = &hops[1];
    assert_eq!(step.hop, 2);
    assert_eq!(second.kind, Kind::Question, "the taint ceiling");
    assert_eq!(second.to, vec![agent("alice")]);
    // Nothing the bot said is posted again.
    assert!(
        rig.surface.posts()[before..]
            .iter()
            .all(|p| p.markdown != "好的"),
        "{:#?}",
        rig.surface.posts()
    );

    rig.append(answer(
        agent("alice"),
        second.seq,
        super::rig::user("pm"),
        "已补货。",
    ))
    .await;
    rig.settle().await;
    assert_eq!(rig.brain.followup_inputs().len(), 2);
    assert!(
        rig.surface
            .posts()
            .iter()
            .any(|p| p.mention.as_deref() == Some("u_pm")
                && p.markdown == "库存 12 件，claude 已确认。"),
        "{:#?}",
        rig.surface.posts()
    );
    rig.stop().await;
}

#[tokio::test]
async fn a_later_hops_request_waits_for_a_person_and_hop_one_is_unchanged() {
    let brain = ScriptedBrain::new();
    brain.orchestrating();
    brain.interprets(Ok(Intent::Relay {
        targets: vec!["aider".into()],
        kind: RelayKind::Request,
        body: "跑一下迁移".into(),
    }));
    brain.follows_up(Ok(FollowupDecision::Dispatch {
        targets: vec!["aider".into()],
        kind: RelayKind::Request,
        body: "再把旧表删掉".into(),
        note: None,
    }));
    let rig = start(hub_with_bot().await, brain, enabled()).await;
    rig.append(mention("pm", "@Speaker 让 aider 跑迁移", "m_1"))
        .await;
    rig.settle().await;

    let first = hops(&rig)[0].0.clone();
    assert_eq!(first.kind, Kind::Request);
    // Hop 1: pm's own words to pm's own agent, released as always.
    let verdict = TriagePayload::of(&first).unwrap();
    assert_eq!(verdict.verdict, TriageVerdict::Agent);
    assert_eq!(verdict.rule.as_deref(), Some("own_agent"));

    rig.append(answer(
        agent("pm"),
        first.seq,
        super::rig::user("pm"),
        "迁移完成。",
    ))
    .await;
    rig.settle().await;
    let hops = hops(&rig);
    assert_eq!(hops.len(), 2, "{hops:#?}");
    let second = &hops[1].0;
    assert_eq!(second.kind, Kind::Request);
    // Hop 2: the Brain's words, not pm's: neither own_agent nor a grant.
    let verdict = TriagePayload::of(second).unwrap();
    assert_eq!(verdict.verdict, TriageVerdict::NeedsHuman);
    assert_eq!(verdict.rule.as_deref(), Some("request"));
    // Parked on its person.
    let parked = rig.hub.events(&refund()).into_iter().any(|e| {
        e.thread == Some(second.seq)
            && StatusPayload::of(&e).is_some_and(|s| s.state == StatusState::Suspended)
    });
    assert!(parked, "{:#?}", rig.hub.events(&refund()));
    rig.stop().await;
}

// ----- 2. correlation ----------------------------------------------------------

#[tokio::test]
async fn an_ambiguous_reply_is_quarantined_and_an_exact_one_is_attributed() {
    let brain = ScriptedBrain::new();
    ask_ibot(&brain, "A 仓库存？");
    ask_ibot(&brain, "B 仓库存？");
    let rig = start(hub_with_bot().await, brain, enabled()).await;
    rig.append(mention("pm", "@Speaker 问 ibot A 仓", "m_1"))
        .await;
    rig.append(mention("pm", "@Speaker 问 ibot B 仓", "m_2"))
        .await;
    rig.settle().await;
    assert_eq!(calls(&rig).len(), 2);
    let posted = call_posts(&rig);
    assert_eq!(posted.len(), 2);

    // A bare reply in the group: it could answer either call.
    rig.append(bot_chat(BOT, "12 件", "b_1")).await;
    rig.settle().await;
    assert!(bot_answers(&rig).is_empty(), "attributed to none");

    // One replying to the second call's message is that call's answer.
    rig.append(
        bot_chat(BOT, "B 仓 3 件", "b_2").with_meta(meta::REPLY_TO, json!(posted[1].message_ref)),
    )
    .await;
    // The call id echoed is as good.
    let first_id = senate_core::bot_call_id_of(&calls(&rig)[0])
        .unwrap()
        .to_owned();
    rig.append(bot_chat(BOT, &format!("A 仓 12 件 {first_id}"), "b_3"))
        .await;
    rig.settle().await;
    let answers = bot_answers(&rig);
    assert_eq!(answers.len(), 2, "{answers:#?}");
    assert_eq!(answers[0].thread, Some(calls(&rig)[1].seq));
    assert_eq!(answers[1].thread, Some(calls(&rig)[0].seq));
    rig.stop().await;
}

#[tokio::test]
async fn a_reply_to_a_call_made_before_the_bot_was_re_registered_is_nobodys() {
    let brain = ScriptedBrain::new();
    ask_ibot(&brain, "库存？");
    let rig = start(hub_with_bot().await, brain, enabled()).await;
    rig.append(mention("pm", "@Speaker 问 ibot", "m_1")).await;
    rig.settle().await;
    let posted = call_posts(&rig);
    assert_eq!(posted.len(), 1);
    rig.append(unseat(BOT)).await;
    rig.append(register(seat(BOT, ALIAS))).await;
    rig.settle().await;
    rig.append(
        bot_chat(BOT, "12 件", "b_1").with_meta(meta::REPLY_TO, json!(posted[0].message_ref)),
    )
    .await;
    rig.settle().await;
    assert!(bot_answers(&rig).is_empty());
    // Not admitted as an unsolicited question either: it named no Speaker.
    assert!(rig.brain.utterances().len() == 1);
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_silent_bot_is_named_once_its_own_deadline_passes() {
    let mut settings = enabled();
    settings.answer_fallback_secs = 100_000;
    settings.orchestration.hop_timeout_secs = 900;
    let brain = ScriptedBrain::new();
    brain.orchestrating();
    ask_ibot(&brain, "库存？");
    brain.follows_up(Ok(FollowupDecision::Conclude {
        summary: "ibot 没有回复。".into(),
    }));
    let hub = hub_with_bot().await;
    let mut quick = seat(BOT, ALIAS);
    quick.reply_timeout_secs = Some(30);
    hub.append(register(quick)).await.unwrap();
    let rig = start(hub, brain, settings).await;
    rig.append(mention("pm", "@Speaker 问 ibot", "m_1")).await;
    rig.settle().await;
    assert_eq!(calls(&rig).len(), 1);

    tokio::time::sleep(Duration::from_secs(20)).await;
    rig.settle().await;
    assert!(
        rig.brain.followup_inputs().is_empty(),
        "within its deadline"
    );

    tokio::time::sleep(Duration::from_secs(11)).await;
    rig.settle().await;
    let inputs = rig.brain.followup_inputs();
    assert_eq!(inputs.len(), 1, "well before the 900 s hop timeout");
    assert_eq!(inputs[0].pending, vec![ALIAS.to_owned()]);
    assert_eq!(inputs[0].stages[0].answer, None);
    assert!(
        rig.surface
            .posts()
            .iter()
            .any(|p| p.mention.as_deref() == Some("u_pm") && p.markdown.contains(ALIAS)),
        "{:#?}",
        rig.surface.posts()
    );
    rig.stop().await;
}

// ----- 3. /bot-seat --------------------------------------------------------------

#[tokio::test]
async fn bot_seats_are_registered_in_chat_by_an_owner_who_confirms() {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP)).await.unwrap();
    hub.set_senate_owners(&["pm"]);
    let rig = start(hub.clone(), ScriptedBrain::new(), enabled()).await;

    rig.append(mention(
        "alice",
        "/bot-seat add ibot ou_bot 回答库存问题",
        "m_a",
    ))
    .await;
    rig.settle().await;
    let reply = rig.surface.posts().last().unwrap().markdown.clone();
    assert!(reply.contains("无权"), "{reply}");

    let ask = rig
        .append(mention(
            "pm",
            "/bot-seat add ibot ou_bot 回答库存问题 timeout=30",
            "m_pm",
        ))
        .await;
    rig.settle().await;
    let confirm = rig.surface.posts().last().unwrap().clone();
    assert!(confirm.markdown.contains("ibot"), "{}", confirm.markdown);
    assert_eq!(
        hub.external_bot_seats(&refund())
            .await
            .unwrap()
            .seats()
            .count(),
        0
    );
    rig.append(super::rig::in_thread(
        "pm",
        "对",
        "m_yes",
        ask.seq,
        confirm.thread_ref.clone(),
        &confirm.message_ref,
    ))
    .await;
    rig.settle().await;
    let fold = hub.external_bot_seats(&refund()).await.unwrap();
    let seated = fold.by_alias(ALIAS, chrono::Utc::now()).unwrap();
    assert_eq!(seated.registered_by, Name::new("pm").unwrap());
    assert_eq!(seated.generation, 1);
    assert_eq!(seated.effective_timeout_secs(), 30);
    assert!(seated.is_query_only());

    // A bot may not govern bot seats, not even list them.
    rig.append(
        mention("ou_bot", "/bot-seat remove ibot", "m_bot").with_source(Source {
            sender_is_bot: true,
            sender_bot_id: Some(BOT.into()),
            ..source()
        }),
    )
    .await;
    rig.settle().await;
    assert_eq!(
        hub.external_bot_seats(&refund())
            .await
            .unwrap()
            .seats()
            .count(),
        1
    );
    rig.stop().await;
}

// ----- 4. status where there is no Agent group -----------------------------------

fn output_all() -> NewEvent {
    NewEvent::new(refund(), Kind::Note, Address::Speaker, "level")
        .with_meta(meta::OUTPUT_LEVEL, json!(OutputLevel::All))
}

fn status(from: Address, root: Seq, payload: &StatusPayload) -> NewEvent {
    NewEvent::new(refund(), Kind::Status, from, "")
        .in_thread(root)
        .with_meta(meta::STATUS, payload.value())
}

#[tokio::test]
async fn a_single_groups_thread_gets_status_steps_but_never_an_approval() {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP)).await.unwrap();
    hub.connect(&refund(), &agent_path("bob"));
    hub.append(output_all()).await.unwrap();
    let rig = Rig::start(hub).await;
    rig.brain.triages(Ok(TriagePayload {
        verdict: TriageVerdict::Agent,
        p_needs_human: 0.0,
        p_agent: 1.0,
        p_unsure: 0.0,
        rule: None,
        reason: None,
    }));
    let root = rig
        .append(question(agent("alice"), agent("bob"), "幂等 header？"))
        .await;
    rig.settle().await;
    let copy = rig
        .hub
        .mirrors_of_seq(&refund(), root.seq, "chat")
        .await
        .unwrap()
        .into_iter()
        .find(|c| !c.target.contains('#'))
        .expect("the root's copy in the group");

    let mut working = StatusPayload::new(StatusState::Active);
    working.title = Some("查 header".into());
    rig.append(status(agent("bob"), root.seq, &working)).await;
    rig.settle().await;
    let posts = rig.surface.posts();
    assert!(
        posts
            .iter()
            .any(|p| p.target == reply_to(&copy.message_ref) && p.markdown.contains("查 header")),
        "{posts:#?}"
    );

    // Suspended without anyone named: nothing about it in the group.
    let before = rig.surface.posts().len();
    let mut parked = StatusPayload::new(StatusState::Suspended);
    parked.reason = Some("等审批：生产库凭据".into());
    rig.append(status(agent("bob"), root.seq, &parked)).await;
    rig.settle().await;
    assert!(
        rig.surface.posts()[before..]
            .iter()
            .all(|p| !p.markdown.contains("生产库凭据")),
        "{:#?}",
        rig.surface.posts()
    );
    rig.stop().await;
}

#[tokio::test]
async fn a_private_committees_status_is_never_posted() {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP)).await.unwrap();
    hub.connect(&refund(), &agent_path("bob"));
    hub.append(output_all()).await.unwrap();
    let rig = Rig::start(hub).await;
    rig.brain.triages(Ok(TriagePayload {
        verdict: TriageVerdict::Agent,
        p_needs_human: 0.0,
        p_agent: 1.0,
        p_unsure: 0.0,
        rule: None,
        reason: None,
    }));
    let root = rig
        .append(question(agent("alice"), agent("bob"), "幂等 header？"))
        .await;
    rig.settle().await;
    rig.append(
        senate_core::CommitteeVisibility {
            private: true,
            owner: Some(Name::new("pm").unwrap()),
            members: Vec::new(),
            by: Name::new("pm").unwrap(),
        }
        .event(refund(), EventId::new(), String::new()),
    )
    .await;
    let before = rig.surface.posts().len();
    let mut working = StatusPayload::new(StatusState::Active);
    working.title = Some("机密步骤".into());
    rig.append(status(agent("bob"), root.seq, &working)).await;
    rig.settle().await;
    assert!(
        rig.surface.posts()[before..]
            .iter()
            .all(|p| !p.markdown.contains("机密步骤")),
        "{:#?}",
        rig.surface.posts()
    );
    rig.stop().await;
}
