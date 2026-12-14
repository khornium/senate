//! Chat-driven seat governance: `/unseat` and `/seat-policy` via `@Speaker`,
//! authorized for Senate owners, committee owners, and (for unseat) the agent's
//! own principal — never unauthorized members or simulated chat.
#![allow(clippy::unwrap_used)]

use senate_core::{
    CommitteeSeatAction, CommitteeSeatChange, DuplicateDutyPolicy, Hub, Locale, Name,
};

use super::hub::MemoryHub;
use super::rig::*;
use super::surface::FakeSurface;
use crate::ScriptedBrain;

#[tokio::test]
async fn owner_and_senate_owner_can_unseat_and_manage_seat_policy_in_chat() {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP)).await.unwrap();
    hub.set_senate_owners(&["pm"]);
    hub.connect(&refund(), &path("claude"));
    hub.connect(&refund(), &path("copilot"));
    hub.set_alias_on(&refund(), "reviewer", "copilot");

    let rig = Rig::start_config(
        hub.clone(),
        FakeSurface::new(),
        ScriptedBrain::new(),
        config_in(Locale::En),
    )
    .await;

    // 1. Alice (not owner of copilot, not committee/Senate owner) cannot unseat copilot.
    rig.append(mention("alice", "/unseat reviewer", "m_unauth_unseat"))
        .await;
    rig.settle().await;
    let reply = rig.surface.posts().last().unwrap().markdown.clone();
    assert!(reply.contains("not authorized"), "{reply}");

    // 2. Alice cannot mutate seat policy either.
    rig.append(mention("alice", "/seat-policy max 1", "m_unauth_policy"))
        .await;
    rig.settle().await;
    let reply = rig.surface.posts().last().unwrap().markdown.clone();
    assert!(reply.contains("not authorized"), "{reply}");

    // 3. PM (Senate owner) updates seat policy and grants alice as committee owner.
    let ask_policy = rig
        .append(mention(
            "pm",
            "/seat-policy owners alice allow alice,bob max 1 duplicate reject",
            "m_set_policy",
        ))
        .await;
    rig.settle().await;
    let confirm_post = rig.surface.posts().last().unwrap().clone();
    assert!(
        confirm_post.markdown.contains("max_seats_per_owner: 1"),
        "{}",
        confirm_post.markdown
    );
    rig.append(in_thread(
        "pm",
        "yes",
        "m_yes_policy",
        ask_policy.seq,
        confirm_post.thread_ref.clone(),
        &confirm_post.message_ref,
    ))
    .await;
    rig.settle().await;
    let applied = rig.surface.posts().last().unwrap().markdown.clone();
    assert!(applied.contains("owners: alice"), "{applied}");
    let policy = hub
        .committee_seat_policy(&refund())
        .await
        .unwrap()
        .effective;
    assert_eq!(policy.owners, Some(vec![Name::new("alice").unwrap()]));
    assert_eq!(policy.max_seats_per_owner, Some(1));
    assert_eq!(policy.duplicate_duty, Some(DuplicateDutyPolicy::Reject));

    // 4. Now Alice (committee owner) CAN unseat bob's copilot by alias `reviewer`!
    let ask_unseat = rig
        .append(mention("alice", "/unseat reviewer", "m_alice_unseat"))
        .await;
    rig.settle().await;
    let confirm_unseat = rig.surface.posts().last().unwrap().clone();
    assert!(
        confirm_unseat.markdown.contains("copilot"),
        "{}",
        confirm_unseat.markdown
    );
    rig.append(in_thread(
        "alice",
        "yes",
        "m_yes_unseat",
        ask_unseat.seq,
        confirm_unseat.thread_ref.clone(),
        &confirm_unseat.message_ref,
    ))
    .await;
    rig.settle().await;
    let done = rig.surface.posts().last().unwrap().markdown.clone();
    assert!(done.contains("Unseated `copilot`"), "{done}");
    assert!(done.contains("reviewer"), "{done}");
    assert_eq!(
        hub.aliases()
            .await
            .unwrap()
            .get(&refund(), &path("reviewer")),
        None
    );
    assert!(hub.events(&refund()).iter().any(|e| {
        CommitteeSeatChange::of(e).is_some_and(|c| {
            c.senator == path("copilot") && c.action == CommitteeSeatAction::Unseat
        })
    }));

    // 5. Simulated chat cannot unseat or change policy even when attributed to pm.
    let mut sim = mention("pm", "/unseat claude", "m_sim_unseat");
    sim.source.as_mut().unwrap().simulated = true;
    rig.append(sim).await;
    rig.settle().await;
    let sim_reply = rig.surface.posts().last().unwrap().markdown.clone();
    assert!(sim_reply.contains("Simulated messages"), "{sim_reply}");
}

#[tokio::test]
async fn batch_unseat_validates_skips_and_executes_after_one_confirmation() {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP)).await.unwrap();
    hub.set_senate_owners(&["pm"]);
    hub.connect(&refund(), &path("claude")); // owned by alice
    hub.connect(&refund(), &path("copilot")); // owned by bob
    hub.set_alias_on(&refund(), "coder", "claude");
    hub.set_alias_on(&refund(), "reviewer", "copilot");

    let rig = Rig::start_config(
        hub.clone(),
        FakeSurface::new(),
        ScriptedBrain::new(),
        config_in(Locale::En),
    )
    .await;

    // 1. Alice asks to batch-unseat her own agent (via alias + duplicate primary),
    //    plus bob's agent (unauthorized), a person (`bob`), and a missing agent (`ghost`).
    let ask_partial = rig
        .append(mention(
            "alice",
            "/unseat @coder, claude\nreviewer bob ghost",
            "m_batch_partial",
        ))
        .await;
    rig.settle().await;
    let confirm = rig.surface.posts().last().unwrap().clone();
    assert!(
        confirm.markdown.contains("coder (claude)"),
        "{}",
        confirm.markdown
    );
    assert!(
        confirm.markdown.contains("Skipped 3 item(s)"),
        "{}",
        confirm.markdown
    );
    assert!(confirm.markdown.contains("copilot"), "{}", confirm.markdown);
    assert!(
        confirm.markdown.contains("not authorized"),
        "{}",
        confirm.markdown
    );
    assert!(confirm.markdown.contains("bob"), "{}", confirm.markdown);
    assert!(confirm.markdown.contains("ghost"), "{}", confirm.markdown);

    // Confirming unseats only `claude` and frees its `coder` alias; `copilot` stays seated.
    rig.append(in_thread(
        "alice",
        "yes",
        "m_yes_partial",
        ask_partial.seq,
        confirm.thread_ref.clone(),
        &confirm.message_ref,
    ))
    .await;
    rig.settle().await;
    let done = rig.surface.posts().last().unwrap().markdown.clone();
    assert!(done.contains("Unseated `claude`"), "{done}");
    assert!(done.contains("coder"), "{done}");
    assert_eq!(
        hub.aliases().await.unwrap().get(&refund(), &path("coder")),
        None
    );
    assert_eq!(
        hub.aliases()
            .await
            .unwrap()
            .get(&refund(), &path("reviewer")),
        Some(&path("copilot"))
    );

    // 2. When every target in a batch is invalid or unauthorized, no confirmation is queued.
    rig.append(mention("alice", "/unseat copilot ghost", "m_batch_none"))
        .await;
    rig.settle().await;
    let denied = rig.surface.posts().last().unwrap().markdown.clone();
    assert!(denied.contains("No agents can be unseated"), "{denied}");
    assert!(denied.contains("copilot"), "{denied}");
    assert!(denied.contains("ghost"), "{denied}");

    // 3. Re-seat claude and let Senate owner `pm` batch-unseat both `claude` and `copilot`
    //    with newline/comma separators in one confirmation + one execution.
    hub.connect(&refund(), &path("claude"));
    hub.set_alias_on(&refund(), "coder", "claude");
    let ask_all = rig
        .append(mention(
            "pm",
            "/unseat @coder\nreviewer, claude",
            "m_batch_all",
        ))
        .await;
    rig.settle().await;
    let confirm_all = rig.surface.posts().last().unwrap().clone();
    assert!(
        confirm_all.markdown.contains("2 agents"),
        "{}",
        confirm_all.markdown
    );
    assert!(
        confirm_all.markdown.contains("coder (claude)"),
        "{}",
        confirm_all.markdown
    );
    assert!(
        confirm_all.markdown.contains("reviewer (copilot)"),
        "{}",
        confirm_all.markdown
    );

    rig.append(in_thread(
        "pm",
        "yes",
        "m_yes_all",
        ask_all.seq,
        confirm_all.thread_ref.clone(),
        &confirm_all.message_ref,
    ))
    .await;
    rig.settle().await;
    let summary = rig.surface.posts().last().unwrap().markdown.clone();
    assert!(summary.contains("Unseated 2 agents"), "{summary}");
    assert!(summary.contains("claude"), "{summary}");
    assert!(summary.contains("copilot"), "{summary}");
    assert!(summary.contains("coder"), "{summary}");
    assert!(summary.contains("reviewer"), "{summary}");
    assert_eq!(
        hub.aliases().await.unwrap().get(&refund(), &path("coder")),
        None
    );
    assert_eq!(
        hub.aliases()
            .await
            .unwrap()
            .get(&refund(), &path("reviewer")),
        None
    );
    let unseated_count = hub
        .events(&refund())
        .iter()
        .filter(|e| {
            CommitteeSeatChange::of(e).is_some_and(|c| c.action == CommitteeSeatAction::Unseat)
        })
        .count();
    assert!(
        unseated_count >= 3,
        "expected 3 unseat events, got {unseated_count}"
    );
}

#[tokio::test]
async fn seat_policy_alias_can_be_confirmed_shown_and_cleared() {
    for locale in [Locale::En, Locale::Zh] {
        let hub = MemoryHub::new();
        hub.append(bind_event(&refund(), GROUP)).await.unwrap();
        hub.set_senate_owners(&["pm"]);
        let rig = Rig::start_config(
            hub.clone(),
            FakeSurface::new(),
            ScriptedBrain::new(),
            config_in(locale),
        )
        .await;
        let template = "{dir}-{branch}-{owner}";
        for (id, value, expected) in [("set", template, Some(template)), ("clear", "clear", None)] {
            let ask = rig
                .append(mention("pm", &format!("/seat-policy alias {value}"), id))
                .await;
            rig.settle().await;
            let prompt = rig.surface.posts().last().unwrap().clone();
            assert!(
                prompt.markdown.contains("default_alias_template"),
                "{}",
                prompt.markdown
            );
            assert_ne!(
                hub.committee_seat_policy(&refund())
                    .await
                    .unwrap()
                    .effective
                    .default_alias_template
                    .as_deref(),
                expected
            );
            rig.append(in_thread(
                "pm",
                locale.pick("确认", "yes"),
                &format!("yes-{id}"),
                ask.seq,
                prompt.thread_ref.clone(),
                &prompt.message_ref,
            ))
            .await;
            rig.settle().await;
            assert_eq!(
                hub.committee_seat_policy(&refund())
                    .await
                    .unwrap()
                    .effective
                    .default_alias_template
                    .as_deref(),
                expected
            );
            rig.append(mention("pm", "/seat-policy", &format!("show-{id}")))
                .await;
            rig.settle().await;
            let shown = rig.surface.posts().last().unwrap().markdown.clone();
            assert!(
                shown.contains("default_alias_template")
                    && shown.contains(expected.unwrap_or(locale.pick("未设置", "unset"))),
                "{shown}"
            );
        }
        rig.stop().await;
    }
}
