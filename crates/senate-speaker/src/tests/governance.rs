//! Governance in chat (`engine::governance`): v1 proposal cards with the
//! whole standing-order prompt, revision-pinned votes by reply, `/proposal`,
//! `/agenda` (with `office`), `/order`, who may do what, the agendas the
//! Brain is told of, and standing-order runs that stay silent while green.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use senate_core::api::{
    OFFICE_COMMITTEE, ProposalAction, PutAgendaRequest, ResolveProposalRequest,
};
use senate_core::standing_order::order_sender;
use senate_core::{
    Address, AgendaState, Event, Hub, Kind, Locale, NewEvent, OrderIntake, OrderRunCompletion,
    OrderRunDispatch, OrderRunOutcome, OrderRunPayload, OrderSchedule, OrderScope, OrderState,
    ProposalEffect, ProposalPayload, ProposalState, ProposalVote, RunTrigger, Seq, Source,
    StandingOrderSpec, StatusPayload, StatusState, meta,
};
use serde_json::json;

use super::hub::MemoryHub;
use super::rig::{
    GROUP, Rig, STRANGER, agent, bind_event, committee, config_in, in_thread, mention, mention_in,
    name, refund, source,
};
use super::surface::{FakeSurface, Post};
use crate::{Intent, ScriptedBrain};

const PROMPT: &str = "Compare the website with docs/.\nFor every drift, open a proposal.\n```\nnever push to main\n```";

fn order_spec(order: &str, silent: bool) -> StandingOrderSpec {
    StandingOrderSpec {
        name: name(order),
        title: "Website sync".into(),
        prompt: PROMPT.into(),
        scope: OrderScope::Advisory,
        schedule: Some(OrderSchedule {
            cron: "0 9 * * 1-5".into(),
            tz: Some("Asia/Shanghai".into()),
            silent_when_green: silent,
        }),
        intake: Some(OrderIntake::default()),
        state: OrderState::Active,
    }
}

fn payload(title: &str, effect: ProposalEffect) -> ProposalPayload {
    ProposalPayload {
        v: 1,
        title: title.into(),
        resolution: format!("Resolve: {title}"),
        effect,
        origin_order: None,
        origin_order_rev: None,
        matters: Vec::new(),
        supersedes: None,
    }
}

fn proposal_note(payload: &ProposalPayload, body: &str) -> NewEvent {
    NewEvent::new(refund(), Kind::Note, agent("alice"), body)
        .with_meta(meta::PROPOSAL, payload.value())
}

fn revision_note(root: Seq, payload: &ProposalPayload, body: &str) -> NewEvent {
    proposal_note(payload, body).in_thread(root)
}

/// A bound committee whose Senate owner is pm.
async fn hub() -> Arc<MemoryHub> {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP)).await.unwrap();
    hub.set_senate_owners(&["pm"]);
    hub
}

async fn start_in(hub: Arc<MemoryHub>, locale: Locale) -> Rig {
    Rig::start_config(
        hub,
        FakeSurface::new(),
        ScriptedBrain::new(),
        config_in(locale),
    )
    .await
}

/// The post of proposal `root`'s card that shows `revision`.
fn card(rig: &Rig, needle: &str) -> Post {
    rig.surface
        .posts()
        .into_iter()
        .rev()
        .find(|p| p.markdown.contains(needle))
        .unwrap_or_else(|| panic!("no post with {needle:?}: {:#?}", rig.surface.texts()))
}

fn last_text(rig: &Rig) -> String {
    rig.surface.posts().last().unwrap().markdown.clone()
}

/// Some post says `needle` (an acknowledgement may come before the copy of
/// the event it wrote).
#[track_caller]
fn assert_said(rig: &Rig, needle: &str) {
    assert!(
        rig.surface
            .posts()
            .iter()
            .any(|p| p.markdown.contains(needle)),
        "nothing says {needle:?}: {:#?}",
        rig.surface.texts()
    );
}

async fn state_of(rig: &Rig, root: Seq) -> ProposalState {
    rig.hub
        .proposal(&refund(), root)
        .await
        .unwrap()
        .unwrap()
        .state
}

/// A person's reply to the platform message `quoting`, in log thread `root`.
fn reply(from: &str, text: &str, message_ref: &str, root: Seq, quoting: &Post) -> NewEvent {
    in_thread(
        from,
        text,
        message_ref,
        root,
        quoting.thread_ref.clone(),
        &quoting.message_ref,
    )
}

// ----- cards and votes by reply ----------------------------------------------------

#[tokio::test]
async fn a_standing_order_card_shows_its_whole_prompt_and_a_reply_approves_it() {
    let rig = start_in(hub().await, Locale::Zh).await;
    let p = payload(
        "Website sync",
        ProposalEffect::StandingOrder {
            spec: order_spec("site-sync", true),
        },
    );
    let root = rig
        .append(proposal_note(&p, "## Why\n\nthe docs drift"))
        .await;
    rig.settle().await;

    let posted = card(&rig, &format!("议案 #{}", root.seq));
    let text = &posted.markdown;
    // Every instruction byte a person is authorizing, apart from the prose.
    assert!(text.contains(PROMPT), "{text}");
    assert!(text.contains("【常设令 `site-sync`】"), "{text}");
    assert!(text.contains("0 9 * * 1-5"), "{text}");
    assert!(text.contains("无异常时静默"), "{text}");
    assert!(text.contains("范围：咨询"), "{text}");
    assert!(text.contains("接入"), "{text}");
    assert!(text.contains("第 1 版"), "{text}");
    assert!(text.contains("Resolve: Website sync"), "{text}");
    assert!(
        text.contains(&format!("/proposal approve {} {}", root.seq, root.id)),
        "{text}"
    );
    // The card is recorded under the revision it shows.
    let copies = rig
        .hub
        .mirrors_of_seq(&refund(), root.seq, "chat")
        .await
        .unwrap();
    assert!(copies.iter().any(|c| c.message_ref == posted.message_ref));

    rig.append(reply("pm", "批准", "m_yes", root.seq, &posted))
        .await;
    rig.settle().await;
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Approved);
    assert_said(&rig, "已批准议案");
    let enacted = rig
        .hub
        .orders(&refund())
        .await
        .unwrap()
        .orders
        .into_iter()
        .find(|o| o.order.spec.name == name("site-sync"))
        .expect("enacted");
    assert_eq!(enacted.order.approved_by, name("pm"));
    rig.stop().await;
}

#[tokio::test]
async fn a_reply_to_an_older_revisions_card_is_refused_and_points_at_the_latest() {
    let rig = start_in(hub().await, Locale::En).await;
    let root = rig
        .append(proposal_note(
            &payload("Adopt X", ProposalEffect::Decision),
            "v1",
        ))
        .await;
    rig.settle().await;
    let first = card(&rig, &format!("Proposal #{} · rev #1", root.seq));
    let revised = rig
        .append(revision_note(
            root.seq,
            &payload("Adopt Y", ProposalEffect::Decision),
            "v2",
        ))
        .await;
    rig.settle().await;
    let second = card(&rig, &format!("Proposal #{} · rev #2", root.seq));
    assert!(second.markdown.contains("Adopt Y"), "{}", second.markdown);
    assert!(
        matches!(&second.target, senate_core::PostTarget::Reply { message_ref, .. } if message_ref == &first.message_ref),
        "a revision's card goes under the proposal's: {:?}",
        second.target
    );
    let copies = rig
        .hub
        .mirrors_of_seq(&refund(), revised.seq, "chat")
        .await
        .unwrap();
    assert!(copies.iter().any(|c| c.message_ref == second.message_ref));

    // Approving what is no longer the latest does nothing.
    rig.append(reply("pm", "approve", "m_old", root.seq, &first))
        .await;
    rig.settle().await;
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Open);
    let said = last_text(&rig);
    assert!(said.contains("was updated to revision 2"), "{said}");
    assert!(
        said.contains(&format!("/proposal show {}", root.seq)),
        "{said}"
    );

    // The latest card's reply is that revision.
    rig.append(reply("bob", "Approve.", "m_new", root.seq, &second))
        .await;
    rig.settle().await;
    let detail = rig
        .hub
        .proposal(&refund(), root.seq)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.state, ProposalState::Approved);
    assert_eq!(
        detail.vote,
        Some(ProposalVote::Approved {
            by: name("bob"),
            revision: revised.id.clone(),
        })
    );
    rig.stop().await;
}

#[tokio::test]
async fn a_rejection_by_reply_keeps_the_reason() {
    let rig = start_in(hub().await, Locale::Zh).await;
    let root = rig
        .append(proposal_note(
            &payload("Adopt X", ProposalEffect::Decision),
            "",
        ))
        .await;
    rig.settle().await;
    let posted = card(&rig, &format!("议案 #{}", root.seq));
    rig.append(reply("alice", "驳回：先补测试", "m_no", root.seq, &posted))
        .await;
    rig.settle().await;
    let detail = rig
        .hub
        .proposal(&refund(), root.seq)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.state, ProposalState::Rejected);
    assert!(matches!(
        detail.vote,
        Some(ProposalVote::Rejected { reason: Some(ref r), .. }) if r == "先补测试"
    ));
    rig.stop().await;
}

#[tokio::test]
async fn guests_bots_and_simulated_chat_cannot_resolve_proposals() {
    let rig = start_in(hub().await, Locale::Zh).await;
    let root = rig
        .append(proposal_note(
            &payload("Adopt X", ProposalEffect::Decision),
            "",
        ))
        .await;
    rig.settle().await;
    let posted = card(&rig, &format!("议案 #{}", root.seq));

    rig.append(reply(STRANGER, "批准", "m_guest", root.seq, &posted))
        .await;
    rig.settle().await;
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Open);
    assert!(
        last_text(&rig).contains("只有名册上的人"),
        "{}",
        last_text(&rig)
    );

    rig.append(mention(
        STRANGER,
        &format!("/proposal approve {}", root.seq),
        "m_g2",
    ))
    .await;
    rig.settle().await;
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Open);

    let simulated = Source {
        simulated: true,
        simulated_by: Some(name("pm")),
        ..source()
    };
    rig.append(reply("pm", "批准", "m_sim", root.seq, &posted).with_source(simulated.clone()))
        .await;
    rig.settle().await;
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Open);
    assert!(last_text(&rig).contains("模拟消息"), "{}", last_text(&rig));
    rig.append(
        mention(
            "pm",
            &format!("/proposal reject {} 不要", root.seq),
            "m_sim2",
        )
        .with_source(simulated),
    )
    .await;
    rig.settle().await;
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Open);

    let before = rig.surface.posts().len();
    rig.append(
        reply("ou_bot", "批准", "m_bot", root.seq, &posted).with_source(Source {
            sender_is_bot: true,
            sender_bot_id: Some("ou_bot".into()),
            ..source()
        }),
    )
    .await;
    rig.settle().await;
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Open);
    assert_eq!(rig.surface.posts().len(), before, "a bot is not answered");

    // Anyone may still read them.
    rig.append(mention(STRANGER, "/proposal list", "m_g3"))
        .await;
    rig.settle().await;
    assert!(
        last_text(&rig).contains(&format!("#{}", root.seq)),
        "{}",
        last_text(&rig)
    );
    rig.stop().await;
}

#[tokio::test]
async fn the_older_string_proposals_confirm_as_before_and_objects_never_do() {
    let rig = start_in(hub().await, Locale::Zh).await;
    let legacy = rig
        .append(
            NewEvent::new(refund(), Kind::Note, agent("alice"), "用 Postgres")
                .with_meta(meta::PROPOSAL, json!(senate_core::PROPOSAL_DECISION)),
        )
        .await;
    let v1 = rig
        .append(proposal_note(
            &payload("Adopt X", ProposalEffect::Decision),
            "",
        ))
        .await;
    rig.settle().await;
    let legacy_copy = card(&rig, "用 Postgres");
    let v1_copy = card(&rig, &format!("议案 #{}", v1.seq));
    rig.append(reply("pm", "对", "m_l", legacy.seq, &legacy_copy))
        .await;
    rig.append(reply("pm", "对", "m_v", v1.seq, &v1_copy)).await;
    rig.settle().await;
    let decisions: Vec<Event> = rig
        .hub
        .events(&refund())
        .into_iter()
        .filter(|e| e.kind == Kind::Decision)
        .collect();
    assert_eq!(decisions.len(), 1, "{decisions:#?}");
    assert_eq!(decisions[0].thread, Some(legacy.seq));
    assert_eq!(state_of(&rig, v1.seq).await, ProposalState::Open);
    rig.stop().await;
}

// ----- /proposal ---------------------------------------------------------------------

#[tokio::test]
async fn proposal_commands_list_show_and_approve_the_revision_they_restated() {
    let rig = start_in(hub().await, Locale::En).await;
    let p = payload(
        "Website sync",
        ProposalEffect::StandingOrder {
            spec: order_spec("site-sync", false),
        },
    );
    let root = rig.append(proposal_note(&p, "long form")).await;
    rig.settle().await;

    rig.append(mention("bob", "/proposal", "m_list")).await;
    rig.settle().await;
    let listed = last_text(&rig);
    assert!(
        listed.contains(&format!("#{} [open] Website sync", root.seq)),
        "{listed}"
    );
    assert!(listed.contains("[StandingOrder]"), "{listed}");

    rig.append(mention(
        "bob",
        &format!("/proposal show {}", root.seq),
        "m_show",
    ))
    .await;
    rig.settle().await;
    let shown = last_text(&rig);
    assert!(
        shown.contains(PROMPT) && shown.contains("long form"),
        "{shown}"
    );

    // Without a revision: restated, bound to the revision shown.
    let ask = rig
        .append(mention(
            "pm",
            &format!("/proposal approve {}", root.seq),
            "m_ap",
        ))
        .await;
    rig.settle().await;
    let restated = rig.surface.posts().last().unwrap().clone();
    assert!(
        restated.markdown.contains(&root.id.to_string()),
        "{}",
        restated.markdown
    );
    assert!(restated.markdown.contains(PROMPT), "{}", restated.markdown);
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Open);
    rig.append(in_thread(
        "pm",
        "yes",
        "m_ok",
        ask.seq,
        restated.thread_ref.clone(),
        &restated.message_ref,
    ))
    .await;
    rig.settle().await;
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Approved);
    rig.stop().await;
}

#[tokio::test]
async fn a_confirmation_never_approves_a_revision_posted_after_the_restatement() {
    let rig = start_in(hub().await, Locale::Zh).await;
    let root = rig
        .append(proposal_note(
            &payload("Adopt X", ProposalEffect::Decision),
            "",
        ))
        .await;
    rig.settle().await;
    let ask = rig
        .append(mention(
            "pm",
            &format!("/proposal approve {}", root.seq),
            "m_ap",
        ))
        .await;
    rig.settle().await;
    let restated = rig.surface.posts().last().unwrap().clone();
    rig.append(revision_note(
        root.seq,
        &payload("Adopt Y", ProposalEffect::Decision),
        "",
    ))
    .await;
    rig.settle().await;
    rig.append(in_thread(
        "pm",
        "对",
        "m_ok",
        ask.seq,
        restated.thread_ref.clone(),
        &restated.message_ref,
    ))
    .await;
    rig.settle().await;
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Open);
    assert!(
        last_text(&rig).contains("已更新到第 2 版"),
        "{}",
        last_text(&rig)
    );

    // A wrong revision fragment is refused outright; the right one runs.
    rig.append(mention(
        "pm",
        &format!("/proposal approve {} {}", root.seq, root.id),
        "m_old",
    ))
    .await;
    rig.settle().await;
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Open);
    let current = rig
        .hub
        .proposal(&refund(), root.seq)
        .await
        .unwrap()
        .unwrap();
    let suffix = &current.revision.to_string()[18..];
    rig.append(mention(
        "pm",
        &format!("/议案 批准 {} {suffix}", root.seq),
        "m_new",
    ))
    .await;
    rig.settle().await;
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Approved);
    rig.stop().await;
}

#[tokio::test]
async fn proposal_reject_by_command_records_the_reason() {
    let rig = start_in(hub().await, Locale::Zh).await;
    let root = rig
        .append(proposal_note(
            &payload("Adopt X", ProposalEffect::Decision),
            "",
        ))
        .await;
    rig.settle().await;
    rig.append(mention(
        "bob",
        &format!("/proposal reject {} 范围太大", root.seq),
        "m_r",
    ))
    .await;
    rig.settle().await;
    let detail = rig
        .hub
        .proposal(&refund(), root.seq)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        detail.vote,
        Some(ProposalVote::Rejected { by, reason: Some(ref r), .. }) if by == name("bob") && r == "范围太大"
    ));
    assert_said(&rig, "已驳回");
    rig.stop().await;
}

// ----- /agenda and the Brain's agendas -------------------------------------------------

#[tokio::test]
async fn agendas_are_set_and_closed_by_governors_and_office_ones_are_shown() {
    let hub = hub().await;
    let office = committee(OFFICE_COMMITTEE);
    hub.append(NewEvent::new(
        office.clone(),
        Kind::Note,
        Address::Speaker,
        "office opens",
    ))
    .await
    .unwrap();
    hub.put_agenda(
        &name("pm"),
        &office,
        &name("ship-m2"),
        PutAgendaRequest {
            title: "Ship M2".into(),
            state: AgendaState::Active,
            body: "Everything else waits.".into(),
        },
    )
    .await
    .unwrap();
    let rig = start_in(hub, Locale::Zh).await;

    rig.append(mention("alice", "/agenda", "m_l")).await;
    rig.settle().await;
    let listed = last_text(&rig);
    assert!(listed.contains("Senate 议程（office）"), "{listed}");
    assert!(
        listed.contains("`ship-m2` Ship M2 — Everything else waits."),
        "{listed}"
    );
    assert!(listed.contains("没有生效的议程"), "{listed}");

    // alice governs nothing here.
    rig.append(mention(
        "alice",
        "/agenda set q1 Q1 上线 :: 只做退款",
        "m_a",
    ))
    .await;
    rig.settle().await;
    assert!(last_text(&rig).contains("未执行"), "{}", last_text(&rig));
    assert!(rig.hub.agendas(&refund()).await.unwrap().agendas.is_empty());

    rig.append(mention("pm", "/议程 设置 q1 Q1 上线 :: 只做退款", "m_pm"))
        .await;
    rig.settle().await;
    let agendas = rig.hub.agendas(&refund()).await.unwrap().agendas;
    assert_eq!(agendas.len(), 1);
    assert_eq!(
        (agendas[0].title.as_str(), agendas[0].body.as_str()),
        ("Q1 上线", "只做退款")
    );

    // The Brain is told of both, the Senate's first.
    rig.brain.interprets(Ok(Intent::None {
        reply: String::new(),
    }));
    rig.append(mention("bob", "现在先做什么？", "m_q")).await;
    rig.settle().await;
    let told = rig.brain.utterances().last().unwrap().agendas.clone();
    assert_eq!(
        told.iter()
            .map(|a| (a.committee.as_str().to_owned(), a.name.as_str().to_owned()))
            .collect::<Vec<_>>(),
        [
            ("office".to_owned(), "ship-m2".to_owned()),
            (refund().as_str().to_owned(), "q1".to_owned())
        ]
    );
    assert_eq!(told[1].summary, "只做退款");

    rig.append(mention("pm", "/agenda close q1", "m_c")).await;
    rig.settle().await;
    let agendas = rig.hub.agendas(&refund()).await.unwrap().agendas;
    assert_eq!(agendas[0].state, AgendaState::Closed);
    assert_said(&rig, "已关闭议程 `q1`");
    rig.stop().await;
}

// ----- /order --------------------------------------------------------------------------

/// Enact `order` through a proposal pm approves; the proposal's seq.
async fn enact(rig: &Rig, order: &str, silent: bool) -> Seq {
    let p = payload(
        "Website sync",
        ProposalEffect::StandingOrder {
            spec: order_spec(order, silent),
        },
    );
    let root = rig.append(proposal_note(&p, "")).await;
    rig.settle().await;
    rig.hub
        .resolve_proposal(
            &name("pm"),
            &refund(),
            root.seq,
            ResolveProposalRequest {
                action: ProposalAction::Approve,
                expected_revision: root.id.clone(),
            },
        )
        .await
        .unwrap();
    rig.settle().await;
    root.seq
}

fn order_state(rig: &Rig, order: &str) -> OrderState {
    let mut fold = senate_core::GovernanceFold::new();
    for event in rig.hub.events(&refund()) {
        fold.observe(&event);
    }
    fold.orders().get(&name(order)).unwrap().spec.state
}

#[tokio::test]
async fn orders_are_listed_run_paused_resumed_and_their_matters_dismissed() {
    let rig = start_in(hub().await, Locale::En).await;
    enact(&rig, "site-sync", false).await;
    rig.hub
        .queue_matters(&refund(), "site-sync", &["PR-1", "PR-2"]);

    rig.append(mention("bob", "/order", "m_l")).await;
    rig.settle().await;
    let listed = last_text(&rig);
    assert!(
        listed.contains("`site-sync` (rev 1) Website sync · active"),
        "{listed}"
    );
    assert!(
        listed.contains("schedule `0 9 * * 1-5` (Asia/Shanghai)"),
        "{listed}"
    );
    assert!(listed.contains("intake immediate"), "{listed}");
    assert!(listed.contains("2 pending"), "{listed}");

    rig.append(mention("bob", "/order matters site-sync", "m_m"))
        .await;
    rig.settle().await;
    assert!(last_text(&rig).contains("`PR-2`"), "{}", last_text(&rig));

    // Anyone on the roster may run it now; only a governor pauses it.
    rig.append(mention("bob", "/order run site-sync", "m_run"))
        .await;
    rig.settle().await;
    assert_said(&rig, "is running");
    let runs: Vec<Event> = rig
        .hub
        .events(&refund())
        .into_iter()
        .filter(|e| matches!(OrderRunPayload::of(e), Some(OrderRunPayload::Dispatched(_))))
        .collect();
    assert_eq!(runs.len(), 1);

    rig.append(mention("bob", "/order pause site-sync", "m_bp"))
        .await;
    rig.settle().await;
    assert_eq!(order_state(&rig, "site-sync"), OrderState::Active);
    rig.append(mention("pm", "/order pause site-sync", "m_p"))
        .await;
    rig.settle().await;
    assert_eq!(order_state(&rig, "site-sync"), OrderState::Paused);
    rig.append(mention("pm", "/常设令 恢复 site-sync", "m_r"))
        .await;
    rig.settle().await;
    assert_eq!(order_state(&rig, "site-sync"), OrderState::Active);

    rig.append(mention("bob", "/order dismiss site-sync PR-1", "m_d"))
        .await;
    rig.settle().await;
    assert_said(&rig, "Dismissed pending matter `PR-1`");
    let left = rig
        .hub
        .order_matters(&refund(), &name("site-sync"))
        .await
        .unwrap()
        .matters;
    assert_eq!(left.len(), 1);

    // A guest is refused before anything runs.
    rig.append(mention(STRANGER, "/order revoke site-sync", "m_g"))
        .await;
    rig.settle().await;
    assert_eq!(order_state(&rig, "site-sync"), OrderState::Active);

    rig.append(mention("pm", "/order revoke site-sync", "m_v"))
        .await;
    rig.settle().await;
    assert_eq!(order_state(&rig, "site-sync"), OrderState::Revoked);
    rig.stop().await;
}

// ----- silent when green -----------------------------------------------------------------

fn run_root(order: &str, proposal: Seq) -> NewEvent {
    let event = NewEvent::new(
        refund(),
        Kind::Request,
        order_sender(&name(order)),
        format!("{PROMPT}\n\n---\nStanding order `{order}`"),
    )
    .to(Address::Chair);
    let payload = OrderRunPayload::Dispatched(OrderRunDispatch {
        run_id: event.id.clone(),
        order: name(order),
        order_rev: 1,
        proposal,
        trigger: RunTrigger::Schedule {
            at: chrono::Utc::now(),
        },
        scope: OrderScope::Advisory,
        matters: Vec::new(),
        rejections: Vec::new(),
    });
    event.with_meta(meta::ORDER_RUN, payload.value())
}

/// The completion note the server writes (none on a plain green run).
fn run_done(order: &str, root: &Event, outcome: OrderRunOutcome, recovered: bool) -> NewEvent {
    let word = match outcome {
        OrderRunOutcome::Clear => "clear",
        OrderRunOutcome::Finding => "finding",
        OrderRunOutcome::Failed => "failed",
    };
    let mut body = format!("Standing order `{order}` run: {word}");
    if recovered {
        body.push_str(" (recovered)");
    }
    body.push_str("\n\nwhat it found");
    NewEvent::new(refund(), Kind::Note, order_sender(&name(order)), body)
        .in_thread(root.seq)
        .with_meta(
            meta::ORDER_RUN,
            OrderRunPayload::Completed(OrderRunCompletion {
                run_id: root.id.clone(),
                order: name(order),
                outcome,
                summary: Some("what it found".into()),
                proposal_seq: None,
                commit_sha: None,
                handled_matters: Vec::new(),
                error: None,
                recovered,
                by: name("pm"),
            })
            .value(),
        )
}

fn status(root: Seq, state: StatusState, escalated_to: Option<&str>) -> NewEvent {
    let mut payload = StatusPayload::new(state);
    payload.title = Some("checking the site".into());
    payload.escalated_to = escalated_to.map(name);
    payload.reason = escalated_to.map(|_| "needs a decision".to_owned());
    NewEvent::new(refund(), Kind::Status, agent("alice"), "")
        .in_thread(root)
        .with_meta(meta::STATUS, payload.value())
}

#[tokio::test]
async fn a_silent_order_is_quiet_while_green_and_speaks_on_findings_failures_and_recovery() {
    let rig = start_in(hub().await, Locale::En).await;
    let proposal = enact(&rig, "site-sync", true).await;
    let posts = || rig.surface.posts().len();

    // Green: the run, its progress and its answer, and no completion note.
    let before = posts();
    let green = rig.append(run_root("site-sync", proposal)).await;
    rig.append(status(green.seq, StatusState::Active, None))
        .await;
    rig.append(
        NewEvent::new(refund(), Kind::Answer, agent("alice"), "all in sync")
            .in_thread(green.seq)
            .to(order_sender(&name("site-sync"))),
    )
    .await;
    rig.settle().await;
    assert_eq!(posts(), before, "{:#?}", rig.surface.texts());
    assert!(rig.surface.cards().is_empty());

    // A finding: its note comes to chat, as a root of its own.
    let finding = rig.append(run_root("site-sync", proposal)).await;
    rig.settle().await;
    assert_eq!(posts(), before);
    rig.append(run_done(
        "site-sync",
        &finding,
        OrderRunOutcome::Finding,
        false,
    ))
    .await;
    rig.settle().await;
    assert_eq!(posts(), before + 1);
    let said = last_text(&rig);
    assert!(
        said.contains("run: finding") && said.contains("what it found"),
        "{said}"
    );
    assert!(matches!(
        rig.surface.posts().last().unwrap().target,
        senate_core::PostTarget::NewRoot { .. }
    ));

    // A failure too.
    let failed = rig.append(run_root("site-sync", proposal)).await;
    rig.append(run_done(
        "site-sync",
        &failed,
        OrderRunOutcome::Failed,
        false,
    ))
    .await;
    rig.settle().await;
    assert_eq!(posts(), before + 2);
    assert!(
        last_text(&rig).contains("run: failed"),
        "{}",
        last_text(&rig)
    );

    // Back to green: one line.
    let recovered = rig.append(run_root("site-sync", proposal)).await;
    rig.append(run_done(
        "site-sync",
        &recovered,
        OrderRunOutcome::Clear,
        true,
    ))
    .await;
    rig.settle().await;
    assert_eq!(posts(), before + 3);
    let said = last_text(&rig);
    assert!(
        said.ends_with("Standing order `site-sync` run: clear (recovered)"),
        "{said}"
    );
    assert!(!said.contains("what it found"), "{said}");

    // A proposal the run opens gets its card.
    let mut opened = payload("Fix the pricing page", ProposalEffect::Decision);
    opened.origin_order = Some(name("site-sync"));
    opened.origin_order_rev = Some(1);
    rig.append(proposal_note(&opened, "drift found")).await;
    rig.settle().await;
    assert_eq!(posts(), before + 4);
    assert!(
        last_text(&rig).contains("Opened by a run of standing order `site-sync`"),
        "{}",
        last_text(&rig)
    );
    rig.stop().await;
}

#[tokio::test]
async fn a_silent_run_that_needs_a_person_comes_to_chat_with_its_thread() {
    let rig = start_in(hub().await, Locale::En).await;
    let proposal = enact(&rig, "site-sync", true).await;
    let before = rig.surface.posts().len();
    let run = rig.append(run_root("site-sync", proposal)).await;
    rig.settle().await;
    assert_eq!(rig.surface.posts().len(), before);
    rig.append(status(run.seq, StatusState::Suspended, Some("pm")))
        .await;
    rig.settle().await;
    let posts = rig.surface.posts();
    let root_copy = posts[before..]
        .iter()
        .find(|p| p.markdown.contains("Compare the website"))
        .unwrap_or_else(|| panic!("the run's root: {:#?}", rig.surface.texts()));
    assert!(
        posts[before..].iter().any(|p| matches!(
            &p.target,
            senate_core::PostTarget::Reply { message_ref, .. } if message_ref == &root_copy.message_ref
        ) && p.markdown.contains("needs a decision")),
        "{:#?}",
        rig.surface.texts()
    );
    rig.stop().await;
}

#[tokio::test]
async fn a_loud_orders_run_is_mirrored_as_before() {
    let rig = start_in(hub().await, Locale::En).await;
    let proposal = enact(&rig, "site-sync", false).await;
    let before = rig.surface.posts().len();
    rig.append(run_root("site-sync", proposal)).await;
    rig.settle().await;
    assert!(
        rig.surface.posts()[before..]
            .iter()
            .any(|p| p.markdown.contains("Compare the website")),
        "{:#?}",
        rig.surface.texts()
    );
    rig.stop().await;
}

#[tokio::test]
async fn commands_are_read_in_another_group_of_the_same_committee() {
    // A second people group bound to the same committee reads the same
    // proposals: nothing here is tied to one group or platform.
    let hub = hub().await;
    hub.append(bind_event(&refund(), "frontend")).await.unwrap();
    let rig = start_in(hub, Locale::En).await;
    let root = rig
        .append(proposal_note(
            &payload("Adopt X", ProposalEffect::Decision),
            "",
        ))
        .await;
    rig.settle().await;
    rig.append(mention_in(
        &refund(),
        "frontend",
        "bob",
        "/proposal list all",
        "m_f",
    ))
    .await;
    rig.settle().await;
    assert!(last_text(&rig).contains(&format!("#{} [open] Adopt X", root.seq)));
    rig.stop().await;
}

// ----- action proposals ----------------------------------------------------------------

/// An action for alice's agent whose params hide a bidi override and carry a
/// backtick run longer than a plain fence, plus a value longer than any
/// card body cut.
fn action_spec() -> senate_core::ActionSpec {
    let mut params = std::collections::BTreeMap::new();
    params.insert("target".to_owned(), "prod\u{202e}gnp.exe".to_owned());
    params.insert("note".to_owned(), "run ```` then ``` done".to_owned());
    params.insert("long".to_owned(), "x".repeat(2_000));
    senate_core::ActionSpec {
        seat: super::rig::agent_path("alice"),
        action: name("deploy"),
        params,
        commit_sha: Some("0123456789abcdef0123456789abcdef01234567".into()),
        expires_at: None,
    }
}

fn dispatches(rig: &Rig) -> Vec<(Event, senate_core::ActionDispatchPayload)> {
    rig.hub
        .events(&refund())
        .into_iter()
        .filter_map(|e| senate_core::ActionDispatchPayload::of(&e).map(|d| (e, d)))
        .collect()
}

#[track_caller]
fn assert_whole_spec(text: &str, spec: &senate_core::ActionSpec) {
    let canonical = spec.render_canonical();
    assert!(text.contains(&canonical), "{text}");
    // Hidden characters reach people escaped, never raw.
    assert!(text.contains("prod\\u{202e}gnp.exe"), "{text}");
    assert!(!text.contains('\u{202e}'), "{text}");
    // A fence longer than any backtick run inside wraps it.
    assert!(
        text.contains(&format!("`````\n{canonical}\n`````")),
        "{text}"
    );
}

#[tokio::test]
async fn an_action_card_shows_the_whole_canonical_spec_and_only_a_governor_approves_it() {
    let rig = start_in(hub().await, Locale::Zh).await;
    let spec = action_spec();
    let p = payload(
        "Deploy the fix",
        ProposalEffect::Action { spec: spec.clone() },
    );
    let root = rig
        .append(proposal_note(&p, "## Why\n\nthe fix is green"))
        .await;
    rig.settle().await;

    let posted = card(&rig, &format!("议案 #{}", root.seq));
    let text = &posted.markdown;
    assert!(text.contains("【动作 `deploy`】"), "{text}");
    assert!(text.contains("[senator::claude]"), "{text}");
    assert_whole_spec(text, &spec);

    // A person on the roster who may not enact rules is refused.
    rig.append(reply("alice", "批准", "m_alice", root.seq, &posted))
        .await;
    rig.settle().await;
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Open);
    assert!(last_text(&rig).contains("未执行"), "{}", last_text(&rig));
    assert!(dispatches(&rig).is_empty());

    // A guest is refused before the hub is asked.
    rig.append(reply(STRANGER, "批准", "m_guest", root.seq, &posted))
        .await;
    rig.settle().await;
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Open);
    assert!(dispatches(&rig).is_empty());

    // The governor's reply approves it; the dispatch goes to the seat and
    // the answer restates what it carries.
    rig.append(reply("pm", "批准", "m_pm", root.seq, &posted))
        .await;
    rig.settle().await;
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Approved);
    let sent = dispatches(&rig);
    assert_eq!(sent.len(), 1, "{sent:#?}");
    let (event, dispatch) = &sent[0];
    assert_eq!(dispatch.spec, spec);
    assert_eq!(dispatch.authorized_by, name("pm"));
    assert_eq!(event.to, vec![Address::senator(&spec.seat)]);
    let said = rig
        .surface
        .posts()
        .into_iter()
        .map(|p| p.markdown)
        .find(|m| m.contains("已批准议案"))
        .expect("approved");
    assert!(
        said.contains(&format!(
            "已派发给 [senator::claude]（请求 #{}）",
            event.seq
        )),
        "{said}"
    );
    assert_whole_spec(&said, &spec);
    rig.stop().await;
}

#[tokio::test]
async fn approving_an_action_by_command_restates_the_canonical_spec_first() {
    let rig = start_in(hub().await, Locale::En).await;
    let spec = action_spec();
    let p = payload(
        "Deploy the fix",
        ProposalEffect::Action { spec: spec.clone() },
    );
    let root = rig.append(proposal_note(&p, "body")).await;
    rig.settle().await;
    let posted = card(&rig, &format!("Proposal #{}", root.seq));
    assert!(
        posted.markdown.contains("[Action `deploy`]"),
        "{}",
        posted.markdown
    );
    assert_whole_spec(&posted.markdown, &spec);

    rig.append(mention(
        "bob",
        &format!("/proposal show {}", root.seq),
        "m_show",
    ))
    .await;
    rig.settle().await;
    assert_whole_spec(&last_text(&rig), &spec);

    let ask = rig
        .append(mention(
            "pm",
            &format!("/proposal approve {}", root.seq),
            "m_ap",
        ))
        .await;
    rig.settle().await;
    let restated = rig.surface.posts().last().unwrap().clone();
    assert!(
        restated
            .markdown
            .contains("It dispatches this action to [senator::claude]"),
        "{}",
        restated.markdown
    );
    assert_whole_spec(&restated.markdown, &spec);
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Open);
    assert!(dispatches(&rig).is_empty());

    rig.append(in_thread(
        "pm",
        "yes",
        "m_ok",
        ask.seq,
        restated.thread_ref.clone(),
        &restated.message_ref,
    ))
    .await;
    rig.settle().await;
    assert_eq!(state_of(&rig, root.seq).await, ProposalState::Approved);
    let sent = dispatches(&rig);
    assert_eq!(sent.len(), 1);
    assert_said(
        &rig,
        &format!(
            "Dispatched to [senator::claude] as request #{}:",
            sent[0].0.seq
        ),
    );
    rig.stop().await;
}
