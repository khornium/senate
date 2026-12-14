//! Multi-hop orchestration: a person's question relayed by duty, each seat's
//! answer shown under their message, the next hop decided by the Brain with
//! every seat's duty and presence, and one concise closing synthesis that
//! natively mentions who asked (a person on the roster or a guest); bounded
//! by `max_hops` and the hop timeout, and resumed from the log after a
//! restart.

use std::sync::Arc;
use std::time::Duration;

use senate_core::{
    Address, Event, Hub, Kind, NewEvent, OrchestrationMeta, OrchestrationStage, PostTarget, Seq,
    meta,
};

use super::hub::MemoryHub;
use super::rig::{
    GROUP, Rig, STRANGER, agent, agent_path, answer, bind_event, config, guest, mention, refund,
    user,
};
use super::surface::{Caps, FakeSurface, Post};
use crate::{
    BrainError, FollowupDecision, Intent, RelayKind, ScriptedBrain, SpeakerConfig, StageAnswer,
};

const A_DUTY: &str = "investigates refund failures in the payment service";
const B_DUTY: &str = "deploys and operates the refund service";

/// alice's claude (duty: investigates) and bob's copilot (duty: deploys),
/// both connected, in a bound committee.
async fn hub_with_duties() -> Arc<MemoryHub> {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP))
        .await
        .expect("bind");
    for (seat, duty) in [(agent_path("alice"), A_DUTY), (agent_path("bob"), B_DUTY)] {
        hub.connect(&refund(), &seat);
        hub.append(
            senate_core::DutyPayload {
                senator: seat.clone(),
                duty: duty.into(),
            }
            .note(refund(), Address::senator(&seat)),
        )
        .await
        .expect("duty");
    }
    hub
}

fn mentions() -> Arc<FakeSurface> {
    FakeSurface::with(Caps {
        mentions: true,
        ..Caps::default()
    })
}

fn orchestrating() -> Arc<ScriptedBrain> {
    let brain = ScriptedBrain::new();
    brain.orchestrating();
    brain
}

async fn start(hub: Arc<MemoryHub>, brain: Arc<ScriptedBrain>, config: SpeakerConfig) -> Rig {
    Rig::start_config(hub, mentions(), brain, config).await
}

fn reply_to(message_ref: &str) -> PostTarget {
    PostTarget::Reply {
        message_ref: message_ref.into(),
        in_thread: true,
    }
}

/// The relays the Speaker dispatched for orchestrations, in log order.
fn hops(rig: &Rig) -> Vec<(Event, OrchestrationMeta)> {
    rig.hub
        .events(&refund())
        .into_iter()
        .filter_map(|e| {
            let step = OrchestrationMeta::of(&e)?;
            (step.stage == OrchestrationStage::Dispatch).then_some((e, step))
        })
        .collect()
}

/// The Speaker's closing notes.
fn conclusions(rig: &Rig) -> Vec<(Event, OrchestrationMeta)> {
    rig.hub
        .events(&refund())
        .into_iter()
        .filter_map(|e| {
            let step = OrchestrationMeta::of(&e)?;
            (step.stage == OrchestrationStage::Conclude).then_some((e, step))
        })
        .collect()
}

/// Posts under the person's message `m_1` that mention someone natively.
fn mentioning(rig: &Rig) -> Vec<Post> {
    rig.surface
        .posts()
        .into_iter()
        .filter(|p| p.mention.is_some())
        .collect()
}

fn relay_to_claude(brain: &ScriptedBrain) {
    brain.interprets(Ok(Intent::Relay {
        targets: vec!["claude".into()],
        kind: RelayKind::Question,
        body: "退款为什么失败？".into(),
    }));
}

async fn ask(rig: &Rig) -> Event {
    let chat = rig
        .append(mention("pm", "@Speaker 退款为什么失败，修好了吗？", "m_1"))
        .await;
    rig.settle().await;
    chat
}

#[tokio::test]
async fn one_hop_shows_the_answer_and_closes_with_a_synthesis_that_mentions_the_asker() {
    let brain = orchestrating();
    relay_to_claude(&brain);
    brain.follows_up(Ok(FollowupDecision::Conclude {
        summary: "原因：上限校验拒绝了 31 天的退款。".into(),
    }));
    let rig = start(hub_with_duties().await, brain, config()).await;
    let chat = ask(&rig).await;

    // Hop 1, recorded in the log for the restart.
    let hops = hops(&rig);
    assert_eq!(hops.len(), 1, "{hops:#?}");
    let (relay, step) = &hops[0];
    assert_eq!(relay.kind, Kind::Question);
    assert_eq!(relay.to, vec![agent("alice")]);
    assert_eq!(step.chat_seq, chat.seq);
    assert_eq!(step.asker, user("pm"));
    assert_eq!((step.hop, step.max_hops), (1, 3));
    assert!(
        conclusions(&rig).is_empty(),
        "nothing closes before an answer"
    );

    rig.append(answer(
        agent("alice"),
        relay.seq,
        user("pm"),
        "上限校验把 31 天的退款拒绝了，详见 refund.rs:88。",
    ))
    .await;
    rig.settle().await;

    // The stage answer is in the person's thread.
    let posts = rig.surface.posts();
    assert!(
        posts.iter().any(|p| p.target == reply_to("m_1")
            && p.mention.is_none()
            && p.markdown.contains("上限校验把 31 天的退款拒绝了")),
        "{posts:#?}"
    );
    // The Brain saw the question, the stage answer and every seat's duty.
    let inputs = rig.brain.followup_inputs();
    assert_eq!(inputs.len(), 1);
    let input = &inputs[0];
    assert_eq!(input.question, "@Speaker 退款为什么失败，修好了吗？");
    assert_eq!(input.asker, user("pm"));
    assert_eq!(
        (input.hop, input.max_hops, input.must_conclude),
        (1, 3, false)
    );
    assert_eq!(
        input.stages,
        vec![StageAnswer {
            hop: 1,
            seat: "claude".into(),
            shown: "[senator::claude]".into(),
            asked: "退款为什么失败？".into(),
            answer: Some("上限校验把 31 天的退款拒绝了，详见 refund.rs:88。".into()),
        }]
    );
    let duties: Vec<(String, Option<String>, bool)> = input
        .seats
        .iter()
        .map(|s| (s.target.clone(), s.duty.clone(), s.online))
        .collect();
    assert!(
        duties.contains(&("claude".into(), Some(A_DUTY.into()), true)),
        "{duties:?}"
    );
    assert!(
        duties.contains(&("copilot".into(), Some(B_DUTY.into()), true)),
        "{duties:?}"
    );

    // One closing synthesis, mentioning pm natively, under their message.
    let closing = conclusions(&rig);
    assert_eq!(closing.len(), 1);
    assert_eq!(closing[0].0.kind, Kind::Note);
    assert!(closing[0].0.to.is_empty(), "nobody's session is pushed it");
    let mentioned = mentioning(&rig);
    assert_eq!(mentioned.len(), 1, "{mentioned:#?}");
    assert_eq!(mentioned[0].target, reply_to("m_1"));
    assert_eq!(mentioned[0].mention.as_deref(), Some("u_pm"));
    assert_eq!(mentioned[0].markdown, "原因：上限校验拒绝了 31 天的退款。");

    // Settled: a later answer in the thread re-opens nothing.
    rig.append(answer(agent("alice"), relay.seq, user("pm"), "补充一句"))
        .await;
    rig.settle().await;
    assert_eq!(rig.brain.followup_inputs().len(), 1);
    assert_eq!(mentioning(&rig).len(), 1);
    rig.stop().await;
}

#[tokio::test]
async fn two_hops_go_by_duty_and_the_synthesis_closes_both() {
    let brain = orchestrating();
    relay_to_claude(&brain);
    brain
        .follows_up(Ok(FollowupDecision::Dispatch {
            targets: vec!["copilot".into()],
            kind: RelayKind::Question,
            body: "claude 发现上限校验拒绝了 31 天的退款；修复是否已部署？".into(),
            note: Some("claude 找到了原因，接下来请负责部署的 copilot 确认。".into()),
        }))
        .follows_up(Ok(FollowupDecision::Conclude {
            summary: "原因已找到，修复已在 v2.3.1 上线。".into(),
        }));
    let rig = start(hub_with_duties().await, brain, config()).await;
    let chat = ask(&rig).await;
    let first = hops(&rig)[0].0.clone();
    rig.append(answer(
        agent("alice"),
        first.seq,
        user("pm"),
        "上限校验的问题。",
    ))
    .await;
    rig.settle().await;

    // Hop 2: to copilot, for the same chat, on behalf of pm.
    let all = hops(&rig);
    assert_eq!(all.len(), 2, "{all:#?}");
    let (second, step) = &all[1];
    assert_eq!(step.hop, 2);
    assert_eq!(step.chat_seq, chat.seq);
    assert_eq!(second.to, vec![agent("bob")]);
    assert_eq!(second.on_behalf_of, Some(user("pm")));
    assert_eq!(second.thread, None);
    assert_eq!(
        second.meta.get(meta::RELAYED_FROM),
        Some(&serde_json::json!(chat.seq.0))
    );
    // The hand-off line in the person's thread.
    let handoff: Vec<Post> = rig
        .surface
        .posts()
        .into_iter()
        .filter(|p| p.markdown.starts_with("继续跟进"))
        .collect();
    assert_eq!(handoff.len(), 1, "{:#?}", rig.surface.posts());
    assert_eq!(handoff[0].target, reply_to("m_1"));
    assert!(
        handoff[0]
            .markdown
            .contains("claude 找到了原因，接下来请负责部署的 copilot 确认。"),
        "{}",
        handoff[0].markdown
    );
    assert!(conclusions(&rig).is_empty(), "not before copilot answers");

    rig.append(answer(
        agent("bob"),
        second.seq,
        user("pm"),
        "v2.3.1 已上线修复。",
    ))
    .await;
    rig.settle().await;

    // copilot's answer is shown too.
    assert!(
        rig.surface
            .posts()
            .iter()
            .any(|p| p.target == reply_to("m_1") && p.markdown.contains("v2.3.1 已上线修复。")),
        "{:#?}",
        rig.surface.posts()
    );
    let inputs = rig.brain.followup_inputs();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[1].hop, 2);
    let answers: Vec<Option<&str>> = inputs[1]
        .stages
        .iter()
        .map(|s| s.answer.as_deref())
        .collect();
    assert_eq!(
        answers,
        vec![Some("上限校验的问题。"), Some("v2.3.1 已上线修复。")]
    );
    let mentioned = mentioning(&rig);
    assert_eq!(mentioned.len(), 1, "{mentioned:#?}");
    assert_eq!(mentioned[0].mention.as_deref(), Some("u_pm"));
    assert_eq!(mentioned[0].markdown, "原因已找到，修复已在 v2.3.1 上线。");
    rig.stop().await;
}

#[tokio::test]
async fn a_parallel_hop_waits_for_every_seat() {
    let brain = orchestrating();
    brain.interprets(Ok(Intent::Relay {
        targets: vec!["claude".into(), "copilot".into()],
        kind: RelayKind::Question,
        body: "退款为什么失败？".into(),
    }));
    brain.follows_up(Ok(FollowupDecision::Conclude {
        summary: "两边都看过了。".into(),
    }));
    let rig = start(hub_with_duties().await, brain, config()).await;
    ask(&rig).await;
    let relay = hops(&rig)[0].0.clone();
    assert_eq!(relay.to, vec![agent("alice"), agent("bob")]);

    rig.append(answer(
        agent("alice"),
        relay.seq,
        user("pm"),
        "代码没问题。",
    ))
    .await;
    rig.settle().await;
    assert!(
        rig.brain.followup_inputs().is_empty(),
        "copilot still owes one"
    );

    rig.append(answer(agent("bob"), relay.seq, user("pm"), "部署没问题。"))
        .await;
    rig.settle().await;
    assert_eq!(rig.brain.followup_inputs().len(), 1);
    assert_eq!(mentioning(&rig).len(), 1);
    rig.stop().await;
}

#[tokio::test]
async fn max_hops_forces_the_close_with_what_is_in() {
    let mut config = config();
    config.orchestration.max_hops = 1;
    let brain = orchestrating();
    relay_to_claude(&brain);
    // The Brain asks for another hop anyway: refused, closed.
    brain.follows_up(Ok(FollowupDecision::Dispatch {
        targets: vec!["copilot".into()],
        kind: RelayKind::Question,
        body: "部署了吗？".into(),
        note: None,
    }));
    let rig = start(hub_with_duties().await, brain, config).await;
    ask(&rig).await;
    let relay = hops(&rig)[0].0.clone();
    assert_eq!(hops(&rig)[0].1.max_hops, 1);
    rig.append(answer(
        agent("alice"),
        relay.seq,
        user("pm"),
        "上限校验的问题。",
    ))
    .await;
    rig.settle().await;

    let inputs = rig.brain.followup_inputs();
    assert_eq!(inputs.len(), 1);
    assert!(inputs[0].must_conclude, "{:?}", inputs[0]);
    assert_eq!(hops(&rig).len(), 1, "no second hop past max_hops");
    let mentioned = mentioning(&rig);
    assert_eq!(mentioned.len(), 1, "{mentioned:#?}");
    assert_eq!(mentioned[0].mention.as_deref(), Some("u_pm"));
    assert!(
        mentioned[0].markdown.contains("上限校验的问题。"),
        "the Speaker's own close quotes what is in: {}",
        mentioned[0].markdown
    );
    rig.stop().await;
}

#[tokio::test]
async fn a_brain_failure_still_closes_and_mentions_the_asker() {
    let brain = orchestrating();
    relay_to_claude(&brain);
    brain.follows_up(Err(BrainError::Unavailable("model down".into())));
    let rig = start(hub_with_duties().await, brain, config()).await;
    ask(&rig).await;
    let relay = hops(&rig)[0].0.clone();
    rig.append(answer(
        agent("alice"),
        relay.seq,
        user("pm"),
        "上限校验的问题。",
    ))
    .await;
    rig.settle().await;
    let mentioned = mentioning(&rig);
    assert_eq!(mentioned.len(), 1, "{mentioned:#?}");
    assert!(mentioned[0].markdown.contains("上限校验的问题。"));
    rig.stop().await;
}

#[tokio::test]
async fn a_restart_mid_orchestration_resumes_from_the_log() {
    let hub = hub_with_duties().await;
    // The first Speaker relays hop 1, then goes away.
    let brain = orchestrating();
    relay_to_claude(&brain);
    let rig = start(hub.clone(), brain, config()).await;
    let chat = ask(&rig).await;
    let first = hops(&rig)[0].0.clone();
    rig.stop().await;

    // A second one, fresh memory, is up when claude answers.
    let brain = orchestrating();
    brain.follows_up(Ok(FollowupDecision::Dispatch {
        targets: vec!["copilot".into()],
        kind: RelayKind::Question,
        body: "修复是否已部署？".into(),
        note: None,
    }));
    let rig = start(hub.clone(), brain, config()).await;
    rig.append(answer(
        agent("alice"),
        first.seq,
        user("pm"),
        "上限校验的问题。",
    ))
    .await;
    rig.settle().await;
    let all = hops(&rig);
    assert_eq!(all.len(), 2, "{all:#?}");
    assert_eq!(all[1].1.chat_seq, chat.seq);
    let second = all[1].0.clone();
    rig.stop().await;

    // copilot answers while no Speaker runs; a third one closes it.
    hub.append(answer(agent("bob"), second.seq, user("pm"), "已部署。"))
        .await
        .expect("answer");
    let brain = orchestrating();
    brain.follows_up(Ok(FollowupDecision::Conclude {
        summary: "已修复并部署。".into(),
    }));
    let rig = start(hub.clone(), brain, config()).await;
    rig.settle().await;
    let inputs = rig.brain.followup_inputs();
    assert_eq!(inputs.len(), 1, "decided once, from the log");
    assert_eq!(inputs[0].hop, 2);
    assert_eq!(inputs[0].stages.len(), 2);
    assert_eq!(conclusions(&rig).len(), 1);
    let mentioned = mentioning(&rig);
    assert_eq!(mentioned.len(), 1, "{mentioned:#?}");
    assert_eq!(mentioned[0].markdown, "已修复并部署。");
    rig.stop().await;

    // A fourth start finds it closed: nothing is decided or posted again.
    let brain = orchestrating();
    let rig = start(hub, brain, config()).await;
    rig.settle().await;
    assert!(rig.brain.followup_inputs().is_empty());
    assert!(mentioning(&rig).is_empty());
    rig.stop().await;
}

#[tokio::test]
async fn a_guest_who_asked_is_mentioned_by_their_own_platform_id() {
    let brain = orchestrating();
    relay_to_claude(&brain);
    brain.follows_up(Ok(FollowupDecision::Conclude {
        summary: "原因已找到。".into(),
    }));
    let rig = start(hub_with_duties().await, brain, config()).await;
    let mut said = mention("pm", "@Speaker 退款为什么失败？", "m_1");
    said.from = guest(STRANGER);
    rig.append(said).await;
    rig.settle().await;
    let (relay, step) = hops(&rig)[0].clone();
    assert_eq!(step.asker, guest(STRANGER));
    rig.append(answer(
        agent("alice"),
        relay.seq,
        guest(STRANGER),
        "上限校验。",
    ))
    .await;
    rig.settle().await;
    let mentioned = mentioning(&rig);
    assert_eq!(mentioned.len(), 1, "{mentioned:#?}");
    assert_eq!(mentioned[0].mention.as_deref(), Some(STRANGER));
    assert_eq!(mentioned[0].target, reply_to("m_1"));
    rig.stop().await;
}

#[tokio::test]
async fn without_native_mentions_the_name_is_written_out() {
    let brain = orchestrating();
    relay_to_claude(&brain);
    brain.follows_up(Ok(FollowupDecision::Conclude {
        summary: "原因已找到。".into(),
    }));
    let rig = Rig::start_config(hub_with_duties().await, FakeSurface::new(), brain, config()).await;
    ask(&rig).await;
    let relay = hops(&rig)[0].0.clone();
    rig.append(answer(agent("alice"), relay.seq, user("pm"), "上限校验。"))
        .await;
    rig.settle().await;
    let closing: Vec<String> = rig
        .surface
        .texts()
        .into_iter()
        .filter(|t| t.contains("原因已找到。"))
        .collect();
    assert_eq!(closing, vec!["@pm 原因已找到。".to_owned()]);
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_silent_hop_times_out_into_a_close_that_names_the_seat() {
    let mut config = config();
    // No answer for the agent in the way: only the hop's own wait.
    config.answer_fallback_secs = 100_000;
    config.orchestration.hop_timeout_secs = 120;
    let brain = orchestrating();
    relay_to_claude(&brain);
    brain.follows_up(Ok(FollowupDecision::Conclude {
        summary: "claude 还没有回复，暂无结论。".into(),
    }));
    let rig = start(hub_with_duties().await, brain, config).await;
    ask(&rig).await;
    let relay = hops(&rig)[0].0.clone();

    tokio::time::sleep(Duration::from_secs(60)).await;
    rig.settle().await;
    assert!(
        rig.brain.followup_inputs().is_empty(),
        "still within the wait"
    );

    tokio::time::sleep(Duration::from_secs(61)).await;
    rig.settle().await;
    let inputs = rig.brain.followup_inputs();
    assert_eq!(inputs.len(), 1);
    assert!(inputs[0].must_conclude);
    assert_eq!(inputs[0].pending, vec!["[senator::claude]".to_owned()]);
    assert_eq!(inputs[0].stages[0].answer, None);
    let mentioned = mentioning(&rig);
    assert_eq!(mentioned.len(), 1, "{mentioned:#?}");
    assert_eq!(mentioned[0].mention.as_deref(), Some("u_pm"));
    assert_eq!(
        mentioned[0].markdown,
        "claude 还没有回复，暂无结论。\n仍在等待 [senator::claude] 的回复。"
    );
    let closing = conclusions(&rig);
    assert_eq!(closing[0].1.pending, vec!["[senator::claude]".to_owned()]);

    // A late answer is shown, and closes nothing twice.
    rig.append(answer(
        agent("alice"),
        relay.seq,
        user("pm"),
        "迟到的回复。",
    ))
    .await;
    rig.settle().await;
    assert_eq!(rig.brain.followup_inputs().len(), 1);
    assert_eq!(mentioning(&rig).len(), 1);
    rig.stop().await;
}

#[tokio::test]
async fn a_relay_stays_one_hop_where_the_brain_does_not_orchestrate() {
    let brain = ScriptedBrain::new();
    relay_to_claude(&brain);
    let rig = start(hub_with_duties().await, brain, config()).await;
    ask(&rig).await;
    let relay = rig
        .hub
        .events(&refund())
        .into_iter()
        .rfind(|e| e.kind == Kind::Question)
        .expect("relay");
    assert!(!relay.meta.contains_key(meta::ORCHESTRATION));
    rig.append(answer(agent("alice"), relay.seq, user("pm"), "上限校验。"))
        .await;
    rig.settle().await;
    assert!(rig.brain.followup_inputs().is_empty());
    assert!(mentioning(&rig).is_empty());
    assert!(conclusions(&rig).is_empty());
    rig.stop().await;
}

#[tokio::test]
async fn orchestration_can_be_turned_off_in_the_config() {
    let mut config = config();
    config.orchestration.enabled = false;
    let brain = orchestrating();
    relay_to_claude(&brain);
    let rig = start(hub_with_duties().await, brain, config).await;
    ask(&rig).await;
    assert!(hops(&rig).is_empty());
    rig.stop().await;
}

/// A forged orchestration step from anyone but the Speaker is not one.
#[tokio::test]
async fn only_the_speakers_steps_count() {
    let brain = orchestrating();
    let rig = start(hub_with_duties().await, brain, config()).await;
    let forged = OrchestrationMeta {
        chat_seq: Seq(1),
        asker: user("pm"),
        hop: 1,
        max_hops: 3,
        stage: OrchestrationStage::Dispatch,
        note: None,
        pending: Vec::new(),
    };
    let root = rig
        .append(
            NewEvent::new(refund(), Kind::Question, user("bob"), "x")
                .to(agent("alice"))
                .with_meta(meta::ORCHESTRATION, forged.value()),
        )
        .await;
    rig.settle().await;
    rig.append(answer(agent("alice"), root.seq, user("bob"), "y"))
        .await;
    rig.settle().await;
    assert!(rig.brain.followup_inputs().is_empty());
    assert!(mentioning(&rig).is_empty());
    rig.stop().await;
}

/// Every hop's relay is recorded as a copy of the person's message, so a
/// seat's answer (and a reply there) maps back to that thread.
#[tokio::test]
async fn the_mirror_copy_of_each_hop_maps_replies_to_the_persons_message() {
    let brain = orchestrating();
    relay_to_claude(&brain);
    brain.follows_up(Ok(FollowupDecision::Dispatch {
        targets: vec!["copilot".into()],
        kind: RelayKind::Question,
        body: "修复是否已部署？".into(),
        note: None,
    }));
    let rig = start(hub_with_duties().await, brain, config()).await;
    ask(&rig).await;
    let first = hops(&rig)[0].0.clone();
    rig.append(answer(agent("alice"), first.seq, user("pm"), "上限校验。"))
        .await;
    rig.settle().await;
    let second = hops(&rig)[1].0.clone();
    for seq in [first.seq, second.seq] {
        let copies = rig
            .hub
            .mirrors_of_seq(&refund(), seq, super::surface::PLATFORM)
            .await
            .expect("read");
        assert!(
            copies.iter().any(|c| c.message_ref == "m_1"),
            "seq {seq}: {copies:?}"
        );
    }
    rig.stop().await;
}
