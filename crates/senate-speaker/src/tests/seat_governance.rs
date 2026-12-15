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

// ----- #4157: targets copied from `/status` and Speaker messages ---------------

/// zhouminyi's hosted session and a second session of theirs, so chat
/// shows the first as `周敏毅·claude(fa627f4a)`.
const HOSTED: &str = "claude-h-fa627f4a-1c2d-4e5f-8a9b-0123456789ab";
const SIBLING: &str = "claude-0badc0de-1c2d-4e5f-8a9b-0123456789ab";

/// The tests' roster, with zhouminyi (shown as 周敏毅) as well.
fn roster_with_zhouminyi() -> senate_core::Roster {
    let base = roster();
    let mut zhou = senate_core::Principal::new(Name::new("zhouminyi").unwrap());
    zhou.names = vec!["周敏毅".into()];
    let mut principals = base.principals().to_vec();
    principals.push(zhou);
    senate_core::Roster::new(principals, base.seated().to_vec()).unwrap()
}

fn unseated(hub: &MemoryHub, committee: &senate_core::CommitteeId) -> Vec<String> {
    hub.events(committee)
        .iter()
        .filter_map(CommitteeSeatChange::of)
        .filter(|c| c.action == CommitteeSeatAction::Unseat)
        .map(|c| c.senator.to_string())
        .collect()
}

/// `text` from `from` on `committee`, then their `yes` to the prompt it got.
async fn unseat_confirmed(
    rig: &Rig,
    committee: &senate_core::CommitteeId,
    from: &str,
    text: &str,
    id: &str,
) -> (String, String) {
    let ask = rig
        .append(mention_in(committee, GROUP, from, text, id))
        .await;
    rig.settle().await;
    let prompt = rig.surface.posts().last().unwrap().clone();
    let mut yes = in_thread(
        from,
        "yes",
        &format!("{id}-yes"),
        ask.seq,
        prompt.thread_ref.clone(),
        &prompt.message_ref,
    );
    yes.committee = committee.clone();
    rig.append(yes).await;
    rig.settle().await;
    (
        prompt.markdown,
        rig.surface.posts().last().unwrap().markdown.clone(),
    )
}

async fn said(rig: &Rig, committee: &senate_core::CommitteeId, text: &str, id: &str) -> String {
    rig.append(mention_in(committee, GROUP, "pm", text, id))
        .await;
    rig.settle().await;
    rig.surface.posts().last().unwrap().markdown.clone()
}

#[tokio::test]
async fn a_copied_label_and_a_qualified_alias_unseat_together() {
    let autotest = committee("autotest-case-gen");
    let hub = MemoryHub::new();
    hub.set_roster(roster_with_zhouminyi());
    hub.append(bind_event(&autotest, GROUP)).await.unwrap();
    hub.set_senate_owners(&["pm"]);
    for session in [HOSTED, SIBLING] {
        hub.seat(&path(session), "zhouminyi");
        hub.connect(&autotest, &path(session));
    }
    hub.connect(&autotest, &path("copilot"));
    // `qa-minyi` on two committees: `/status` shows it qualified.
    hub.set_alias_on(&autotest, "qa-minyi", "copilot");
    hub.set_alias_on(&committee("other"), "qa-minyi", "claude");
    let rig = Rig::start_config(
        hub.clone(),
        FakeSurface::new(),
        ScriptedBrain::new(),
        config_in(Locale::En),
    )
    .await;

    // The label as chat shows it, by display name, full-width parentheses.
    let prompt = said(
        &rig,
        &autotest,
        "/unseat 周敏毅·claude（fa627f4a）",
        "m_one",
    )
    .await;
    assert!(prompt.contains(HOSTED), "{prompt}");
    assert!(!prompt.contains(SIBLING), "{prompt}");

    let (prompt, done) = unseat_confirmed(
        &rig,
        &autotest,
        "pm",
        "/unseat zhouminyi·claude(fa627f4a), autotest-case-gen::qa-minyi",
        "m_batch",
    )
    .await;
    assert!(prompt.contains("2 agents"), "{prompt}");
    assert!(!prompt.contains("Skipped"), "{prompt}");
    assert!(done.contains("Unseated 2 agents"), "{done}");
    let mut gone = unseated(&hub, &autotest);
    gone.sort();
    assert_eq!(gone, vec![HOSTED.to_owned(), "copilot".to_owned()]);
    let aliases = hub.aliases().await.unwrap();
    assert_eq!(aliases.get(&autotest, &path("qa-minyi")), None);
    assert_eq!(
        aliases.get(&committee("other"), &path("qa-minyi")),
        Some(&path("claude"))
    );
    rig.stop().await;
}

#[tokio::test]
async fn an_alias_qualified_by_this_committee_resolves_and_another_is_refused() {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP)).await.unwrap();
    hub.set_senate_owners(&["pm"]);
    hub.connect(&refund(), &path("copilot"));
    hub.connect(&refund(), &path("aider"));
    hub.set_alias_on(&refund(), "qa-minyi", "copilot");
    hub.set_alias_on(&committee("other"), "qa-minyi", "claude");
    let rig = Rig::start_config(
        hub.clone(),
        FakeSurface::new(),
        ScriptedBrain::new(),
        config_in(Locale::En),
    )
    .await;

    // Another committee's alias: refused, never matched here.
    let refused = said(&rig, &refund(), "/unseat other::qa-minyi", "m_other").await;
    assert!(
        refused.contains("names another committee `other`"),
        "{refused}"
    );
    let refused = said(&rig, &refund(), "/unseat ::qa-minyi", "m_empty").await;
    assert!(refused.contains("is not an agent name"), "{refused}");

    // In a batch, it is skipped; this committee's primary goes ahead.
    let (prompt, done) = unseat_confirmed(
        &rig,
        &refund(),
        "pm",
        "/unseat other::qa-minyi, refund-v2::aider",
        "m_batch",
    )
    .await;
    assert!(prompt.contains("aider"), "{prompt}");
    assert!(prompt.contains("Skipped 1 item(s)"), "{prompt}");
    assert!(prompt.contains("names another committee"), "{prompt}");
    assert!(done.contains("Unseated `aider`"), "{done}");

    // This committee's qualified alias, as `/status` prints it.
    let (prompt, done) = unseat_confirmed(
        &rig,
        &refund(),
        "pm",
        "/unseat @refund-v2::qa-minyi",
        "m_single",
    )
    .await;
    assert!(prompt.contains("copilot"), "{prompt}");
    assert!(done.contains("Unseated `copilot`"), "{done}");
    assert_eq!(unseated(&hub, &refund()), vec!["aider", "copilot"]);
    assert!(unseated(&hub, &committee("other")).is_empty());
    assert_eq!(
        hub.aliases()
            .await
            .unwrap()
            .get(&committee("other"), &path("qa-minyi")),
        Some(&path("claude"))
    );
    rig.stop().await;
}

#[tokio::test]
async fn a_label_matches_only_its_owner_and_a_shared_short_id_matches_nobody() {
    const ONE: &str = "claude-fa627f4a-1111-4111-8111-111111111111";
    const TWO: &str = "claude-fa627f4a-2222-4222-8222-222222222222";
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP)).await.unwrap();
    hub.set_senate_owners(&["pm"]);
    for session in [ONE, TWO] {
        hub.seat(&path(session), "alice");
        hub.connect(&refund(), &path(session));
    }
    let rig = Rig::start_config(
        hub.clone(),
        FakeSurface::new(),
        ScriptedBrain::new(),
        config_in(Locale::En),
    )
    .await;

    // Bob runs neither.
    let reply = said(&rig, &refund(), "/unseat bob·claude(fa627f4a)", "m_bob").await;
    assert!(reply.contains("Could not find an agent"), "{reply}");

    // Alice runs both: whichever way it is written, neither is guessed.
    for (text, id) in [
        ("/unseat alice·claude(fa627f4a)", "m_alice"),
        ("/unseat Alice.claude(FA627F4A)", "m_dot"),
        ("/unseat claude-fa627f4a", "m_runtime"),
        ("/unseat (fa627f4a)", "m_short"),
    ] {
        let reply = said(&rig, &refund(), text, id).await;
        assert!(reply.contains("matches multiple agents"), "{text}: {reply}");
        assert!(
            reply.contains(ONE) && reply.contains(TWO),
            "{text}: {reply}"
        );
    }
    let batch = said(&rig, &refund(), "/unseat fa627f4a, bob·claude", "m_batch").await;
    assert!(batch.contains("No agents can be unseated"), "{batch}");
    assert!(batch.contains("matches multiple agents"), "{batch}");
    assert!(unseated(&hub, &refund()).is_empty());

    // A longer prefix tells them apart.
    let reply = said(
        &rig,
        &refund(),
        "/unseat alice·claude(fa627f4a-2222)",
        "m_long",
    )
    .await;
    assert!(reply.contains(TWO) && !reply.contains(ONE), "{reply}");
    rig.stop().await;
}

// ----- #4160: the seat policy asked for in words, through the structured wire ----

#[tokio::test]
async fn a_seat_policy_in_words_is_restated_checked_and_applied_on_yes() {
    let wire: crate::basis_brain::prompt::IntentWire = serde_json::from_value(serde_json::json!({
        "action": "seat_policy",
        "policy": {
            "mode": "update", "owners": null, "allowed_principals": ["@alice", "senator::bob"],
            "allowed_senators": null, "max_seats_per_owner": 1,
            "default_alias_template": "{dir}-{owner}", "duplicate_duty": "reject"
        }
    }))
    .unwrap();
    wire.validate(true).unwrap();
    let intent = wire.into_intent();
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP)).await.unwrap();
    hub.set_senate_owners(&["pm"]);
    let brain = ScriptedBrain::new();
    brain.interprets(Ok(intent.clone())).interprets(Ok(intent));
    let rig = Rig::start_config(
        hub.clone(),
        FakeSurface::new(),
        brain,
        config_in(Locale::En),
    )
    .await;

    let said = "@Speaker only alice and bob may seat agents, one each";
    rig.append(mention("alice", said, "m_alice")).await;
    rig.settle().await;
    let reply = rig.surface.posts().last().unwrap().markdown.clone();
    assert!(reply.contains("not authorized"), "{reply}");

    let ask = rig.append(mention("pm", said, "m_pm")).await;
    rig.settle().await;
    let prompt = rig.surface.posts().last().unwrap().clone();
    assert!(
        prompt.markdown.contains("max_seats_per_owner: 1"),
        "{}",
        prompt.markdown
    );
    let effective = || async {
        hub.committee_seat_policy(&refund())
            .await
            .unwrap()
            .effective
    };
    assert_eq!(effective().await.max_seats_per_owner, None);
    rig.append(in_thread(
        "pm",
        "yes",
        "m_pm_yes",
        ask.seq,
        prompt.thread_ref.clone(),
        &prompt.message_ref,
    ))
    .await;
    rig.settle().await;
    let policy = effective().await;
    assert_eq!(
        policy.allowed_principals,
        Some(vec![Name::new("alice").unwrap(), Name::new("bob").unwrap()])
    );
    assert_eq!(policy.max_seats_per_owner, Some(1));
    assert_eq!(
        policy.default_alias_template.as_deref(),
        Some("{dir}-{owner}")
    );
    assert_eq!(policy.duplicate_duty, Some(DuplicateDutyPolicy::Reject));
    rig.stop().await;
}
