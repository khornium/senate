//! Seat owner collaborator grants (`SeatGrant`): deterministic verdict in the
//! Speaker's `root_verdict` and `Engine::relay` (strictly after `own_agent`
//! and `batch_dispatch`, before `request`). Never asks the model.

use std::sync::Arc;

use chrono::{Duration, Utc};
use senate_core::{
    Address, CommitteeSeatAction, CommitteeSeatChange, Event, EventId, Hub, Kind, NewEvent,
    RULE_SEAT_GRANT, SeatGrant, SeatGrantRevocation, Seq, Source, StatusPayload, StatusState,
    TriagePayload, TriageVerdict, meta,
};
use serde_json::json;

use super::hub::MemoryHub;
use super::rig::{
    GROUP, Rig, agent, agent_named, agent_path, bind_event, mention, name, path, refund, roster,
    user,
};
use crate::{Intent, RelayKind};

/// alice runs `claude` (and optionally `codex`), bob runs `copilot` (and
/// optionally `bob-2`), pm is another person on the roster.
async fn seated_hub() -> Arc<MemoryHub> {
    let hub = MemoryHub::new();
    hub.append(bind_event(&refund(), GROUP))
        .await
        .expect("bind");
    hub.connect(&refund(), &agent_path("alice")); // claude
    hub.connect(&refund(), &agent_path("bob")); // copilot
    hub
}

fn make_grant(
    target: &str,
    granted_by: &str,
    grantee: &str,
    include_their_agents: bool,
    ttl: Duration,
) -> SeatGrant {
    SeatGrant {
        committee: refund(),
        target_seat: path(target),
        granted_by: name(granted_by),
        grantee: name(grantee),
        include_their_agents,
        expires_at: Some(Utc::now() + ttl),
        note: Some("collaborate".into()),
    }
}

fn grant_note(from: Address, grant: &SeatGrant) -> NewEvent {
    NewEvent::new(refund(), Kind::Note, from, "seat grant")
        .with_meta(meta::SEAT_GRANT, grant.value())
}

fn revoke_note(from: Address, grant_id: EventId, reason: Option<&str>) -> NewEvent {
    NewEvent::new(refund(), Kind::Note, from, "revoke seat grant").with_meta(
        meta::SEAT_GRANT_REVOKE,
        SeatGrantRevocation {
            grant_id,
            reason: reason.map(str::to_owned),
        }
        .value(),
    )
}

fn verdicts(events: &[Event], root: Seq) -> Vec<TriagePayload> {
    events
        .iter()
        .filter(|e| e.thread == Some(root) && e.from == Address::Speaker && e.kind == Kind::Note)
        .filter_map(TriagePayload::of)
        .collect()
}

fn parked(events: &[Event], root: Seq) -> Vec<StatusPayload> {
    events
        .iter()
        .filter(|e| e.thread == Some(root) && e.from == Address::Speaker)
        .filter_map(StatusPayload::of)
        .collect()
}

fn real_source() -> Source {
    Source {
        platform: "chat".into(),
        group_id: GROUP.into(),
        group_name: Some("dev".into()),
        simulated: false,
        sender_is_bot: false,
        sender_bot_id: None,
        simulated_by: None,
    }
}

fn simulated_source() -> Source {
    Source {
        simulated: true,
        simulated_by: Some(name("alice")),
        ..real_source()
    }
}

#[tokio::test]
async fn active_seat_grant_releases_direct_person_request_with_audit_reason() {
    let hub = seated_hub().await;
    let g = make_grant("claude", "alice", "bob", false, Duration::hours(1));
    let grant_ev = hub
        .append(grant_note(user("alice"), &g))
        .await
        .unwrap()
        .event;
    let rig = Rig::start(hub).await;

    let req = rig
        .append(
            NewEvent::new(refund(), Kind::Request, user("bob"), "refactor module")
                .to(agent("alice")),
        )
        .await;
    rig.settle().await;

    assert!(rig.brain.triage_inputs().is_empty(), "never asks the model");
    let events = rig.hub.events(&refund());
    let notes = verdicts(&events, req.seq);
    assert_eq!(notes.len(), 1, "{events:#?}");
    assert_eq!(notes[0].verdict, TriageVerdict::Agent);
    assert_eq!(notes[0].rule.as_deref(), Some(RULE_SEAT_GRANT));
    let reason = notes[0].reason.as_deref().unwrap_or_default();
    assert!(reason.contains(&grant_ev.id.to_string()), "{reason}");
    assert!(
        reason.contains("alice") && reason.contains("bob"),
        "{reason}"
    );
    assert!(parked(&events, req.seq).is_empty(), "not parked on owner");
}

#[tokio::test]
async fn owner_and_grantee_revocation_fail_closed_to_request_rule() {
    let hub = seated_hub().await;
    let g1 = make_grant("claude", "alice", "bob", false, Duration::hours(1));
    let ev1 = hub
        .append(grant_note(user("alice"), &g1))
        .await
        .unwrap()
        .event;
    hub.append(revoke_note(user("alice"), ev1.id, Some("done")))
        .await
        .unwrap();

    let g2 = make_grant("claude", "alice", "pm", false, Duration::hours(1));
    let ev2 = hub
        .append(grant_note(user("alice"), &g2))
        .await
        .unwrap()
        .event;
    // Self-renounce by grantee pm.
    hub.append(revoke_note(user("pm"), ev2.id, Some("leaving")))
        .await
        .unwrap();

    let rig = Rig::start(hub).await;

    for asker in ["bob", "pm"] {
        let req = rig
            .append(
                NewEvent::new(refund(), Kind::Request, user(asker), "change code")
                    .to(agent("alice")),
            )
            .await;
        rig.settle().await;
        let events = rig.hub.events(&refund());
        let notes = verdicts(&events, req.seq);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].verdict, TriageVerdict::NeedsHuman);
        assert_eq!(notes[0].rule.as_deref(), Some("request"));
        let p = parked(&events, req.seq);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].state, StatusState::Suspended);
        assert_eq!(p[0].escalated_to, Some(name("alice")));
    }
    assert!(rig.brain.triage_inputs().is_empty());
}

#[tokio::test]
async fn expired_grant_fails_closed_to_request_rule() {
    let hub = seated_hub().await;
    let g = make_grant("claude", "alice", "bob", false, Duration::milliseconds(80));
    hub.append(grant_note(user("alice"), &g)).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    let rig = Rig::start(hub).await;

    let req = rig
        .append(
            NewEvent::new(refund(), Kind::Request, user("bob"), "late request").to(agent("alice")),
        )
        .await;
    rig.settle().await;

    let events = rig.hub.events(&refund());
    let notes = verdicts(&events, req.seq);
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].verdict, TriageVerdict::NeedsHuman);
    assert_eq!(notes[0].rule.as_deref(), Some("request"));
    assert_eq!(parked(&events, req.seq).len(), 1);
}

#[tokio::test]
async fn include_their_agents_and_real_vs_simulated_chat_relay() {
    let hub = seated_hub().await;
    let g = make_grant("claude", "alice", "bob", false, Duration::hours(1));
    let grant_ev = hub
        .append(grant_note(user("alice"), &g))
        .await
        .unwrap()
        .event;
    let rig = Rig::start(hub.clone()).await;

    // 1. include_their_agents = false -> bob's agent copilot is rejected (RULE_REQUEST).
    let from_agent_denied = rig
        .append(
            NewEvent::new(refund(), Kind::Request, agent("bob"), "run migration")
                .to(agent("alice")),
        )
        .await;
    rig.settle().await;
    let events = rig.hub.events(&refund());
    assert_eq!(
        verdicts(&events, from_agent_denied.seq)[0].verdict,
        TriageVerdict::NeedsHuman
    );
    assert_eq!(
        verdicts(&events, from_agent_denied.seq)[0].rule.as_deref(),
        Some("request")
    );

    // 2. Real Speaker chat relay (end-to-end via Engine::relay) on behalf of bob -> allowed inline!
    rig.brain.interprets(Ok(Intent::Relay {
        targets: vec!["alice".into()],
        kind: RelayKind::Request,
        body: "please fix the bug".into(),
    }));
    rig.append(mention("bob", "ask alice's agent to fix the bug", "m_sg1"))
        .await;
    rig.settle().await;
    let events = rig.hub.events(&refund());
    let chat_relay = events
        .iter()
        .find(|e| {
            e.from == Address::Speaker && e.kind == Kind::Request && e.body == "please fix the bug"
        })
        .expect("relayed request");
    let inline = TriagePayload::of(chat_relay).expect("inline verdict");
    assert_eq!(inline.verdict, TriageVerdict::Agent);
    assert_eq!(inline.rule.as_deref(), Some(RULE_SEAT_GRANT));
    assert!(
        inline
            .reason
            .as_deref()
            .unwrap_or_default()
            .contains(&grant_ev.id.to_string())
    );
    assert!(parked(&events, chat_relay.seq).is_empty());

    // 3. Direct untriaged Speaker chat relay (real source) reaching on_task_root -> allowed!
    let direct_relay = rig
        .append(
            NewEvent::new(refund(), Kind::Request, Address::Speaker, "direct relay")
                .on_behalf_of(user("bob"))
                .with_source(real_source())
                .to(agent("alice")),
        )
        .await;
    rig.settle().await;
    let events = rig.hub.events(&refund());
    assert_eq!(
        verdicts(&events, direct_relay.seq)[0].verdict,
        TriageVerdict::Agent
    );
    assert_eq!(
        verdicts(&events, direct_relay.seq)[0].rule.as_deref(),
        Some(RULE_SEAT_GRANT)
    );
    assert!(parked(&events, direct_relay.seq).is_empty());

    // 4. Simulated Speaker chat relay rejected (fail closed to RULE_REQUEST)!
    let sim_relay = rig
        .append(
            NewEvent::new(refund(), Kind::Request, Address::Speaker, "sim relay")
                .on_behalf_of(user("bob"))
                .with_source(simulated_source())
                .to(agent("alice")),
        )
        .await;
    rig.settle().await;
    let events = rig.hub.events(&refund());
    assert_eq!(
        verdicts(&events, sim_relay.seq)[0].verdict,
        TriageVerdict::NeedsHuman
    );
    assert_eq!(
        verdicts(&events, sim_relay.seq)[0].rule.as_deref(),
        Some("request")
    );
    assert_eq!(parked(&events, sim_relay.seq).len(), 1);

    // 5. Grant with include_their_agents = true -> bob's agent copilot is allowed!
    let g_agents = make_grant("claude", "alice", "bob", true, Duration::hours(1));
    let grant_agents_ev = hub
        .append(grant_note(user("alice"), &g_agents))
        .await
        .unwrap()
        .event;
    let from_agent_ok = rig
        .append(
            NewEvent::new(refund(), Kind::Request, agent("bob"), "run migration 2")
                .to(agent("alice")),
        )
        .await;
    rig.settle().await;
    let events = rig.hub.events(&refund());
    let v = verdicts(&events, from_agent_ok.seq);
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].verdict, TriageVerdict::Agent);
    assert_eq!(v[0].rule.as_deref(), Some(RULE_SEAT_GRANT));
    assert!(
        v[0].reason
            .as_deref()
            .unwrap_or_default()
            .contains(&grant_agents_ev.id.to_string())
    );
    assert!(parked(&events, from_agent_ok.seq).is_empty());
    assert!(rig.brain.triage_inputs().is_empty());
}

#[tokio::test]
async fn multi_recipient_all_rule_and_child_exclusion() {
    let hub = seated_hub().await;
    hub.seat(&path("codex"), "alice");
    hub.connect(&refund(), &path("codex"));
    let g = make_grant("claude", "alice", "bob", false, Duration::hours(1));
    hub.append(grant_note(user("alice"), &g)).await.unwrap();
    let rig = Rig::start(hub).await;

    // 1. One covered (claude via seat_grant) + one own_agent (copilot owned by bob) -> Agent / seat_grant!
    let all_covered = rig
        .append(
            NewEvent::new(refund(), Kind::Request, user("bob"), "coordinate both")
                .to(agent("bob"))
                .to(agent("alice")),
        )
        .await;
    rig.settle().await;
    let events = rig.hub.events(&refund());
    assert_eq!(
        verdicts(&events, all_covered.seq)[0].verdict,
        TriageVerdict::Agent
    );
    assert_eq!(
        verdicts(&events, all_covered.seq)[0].rule.as_deref(),
        Some(RULE_SEAT_GRANT)
    );
    assert!(parked(&events, all_covered.seq).is_empty());

    // 2. One covered (claude) + one uncovered (codex) -> NeedsHuman / request!
    let partial = rig
        .append(
            NewEvent::new(
                refund(),
                Kind::Request,
                user("bob"),
                "touch both alice agents",
            )
            .to(agent("alice"))
            .to(agent_named("alice", "codex")),
        )
        .await;
    rig.settle().await;
    let events = rig.hub.events(&refund());
    assert_eq!(
        verdicts(&events, partial.seq)[0].verdict,
        TriageVerdict::NeedsHuman
    );
    assert_eq!(
        verdicts(&events, partial.seq)[0].rule.as_deref(),
        Some("request")
    );
    assert_eq!(parked(&events, partial.seq).len(), 1);

    // 3. One covered (claude) + Address::Child -> NeedsHuman / request (v1 does not cross Child)!
    let with_child = rig
        .append(
            NewEvent::new(refund(), Kind::Request, user("bob"), "cross senate")
                .to(agent("alice"))
                .to(Address::child(name("child"), refund())),
        )
        .await;
    rig.settle().await;
    let events = rig.hub.events(&refund());
    assert_eq!(
        verdicts(&events, with_child.seq)[0].verdict,
        TriageVerdict::NeedsHuman
    );
    assert_eq!(
        verdicts(&events, with_child.seq)[0].rule.as_deref(),
        Some("request")
    );
    assert_eq!(parked(&events, with_child.seq).len(), 1);
}

#[tokio::test]
async fn no_transitive_delegation_and_ownership_or_unseat_invalidates_immediately() {
    let hub = seated_hub().await;
    hub.seat(&path("codex"), "alice");
    hub.connect(&refund(), &path("codex"));
    let g = make_grant("claude", "alice", "bob", true, Duration::hours(1));
    hub.append(grant_note(user("alice"), &g)).await.unwrap();
    // Forged transitive grant from bob for alice's claude -> pm (must have no effect!).
    let forged = make_grant("claude", "bob", "pm", false, Duration::hours(1));
    hub.append(grant_note(user("bob"), &forged)).await.unwrap();
    let rig = Rig::start(hub.clone()).await;

    // 1. pm cannot use bob's forged grant for alice's claude.
    let pm_req = rig
        .append(NewEvent::new(refund(), Kind::Request, user("pm"), "do it").to(agent("alice")))
        .await;
    rig.settle().await;
    assert_eq!(
        verdicts(&rig.hub.events(&refund()), pm_req.seq)[0]
            .rule
            .as_deref(),
        Some("request")
    );

    // 2. claude cannot send unapproved requests to alice's codex or bob's copilot.
    for target in [agent_named("alice", "codex"), agent("bob")] {
        let req = rig
            .append(NewEvent::new(refund(), Kind::Request, agent("alice"), "chained").to(target))
            .await;
        rig.settle().await;
        assert_eq!(
            verdicts(&rig.hub.events(&refund()), req.seq)[0]
                .rule
                .as_deref(),
            Some("request")
        );
    }

    // 3. Unseat claude from refund-v2 -> bob's grant immediately fails closed!
    let unseat = CommitteeSeatChange {
        senator: path("claude"),
        action: CommitteeSeatAction::Unseat,
        by: name("alice"),
    }
    .event(refund(), EventId::new());
    rig.append(unseat).await;
    rig.settle().await;
    let after_unseat = rig
        .append(
            NewEvent::new(refund(), Kind::Request, user("bob"), "after unseat").to(agent("alice")),
        )
        .await;
    rig.settle().await;
    assert_eq!(
        verdicts(&rig.hub.events(&refund()), after_unseat.seq)[0]
            .rule
            .as_deref(),
        Some("request")
    );

    // 4. Re-seat claude on committee, then change ownership in roster -> fails closed!
    let reseat = CommitteeSeatChange {
        senator: path("claude"),
        action: CommitteeSeatAction::Join,
        by: name("pm"),
    }
    .event(refund(), EventId::new());
    rig.append(reseat).await;
    let mut new_roster = roster();
    new_roster.unseat(&path("claude"));
    new_roster.seat(path("claude"), &name("pm")).unwrap();
    hub.set_roster(new_roster);

    let after_owner_change = rig
        .append(
            NewEvent::new(refund(), Kind::Request, user("bob"), "after owner change")
                .to(agent("alice")),
        )
        .await;
    rig.settle().await;
    assert_eq!(
        verdicts(&rig.hub.events(&refund()), after_owner_change.seq)[0]
            .rule
            .as_deref(),
        Some("request")
    );
}

#[tokio::test]
async fn agent_escalation_and_hosted_approval_wait_are_unaffected_by_seat_grant() {
    let hub = seated_hub().await;
    let g = make_grant("claude", "alice", "bob", true, Duration::hours(1));
    hub.append(grant_note(user("alice"), &g)).await.unwrap();
    let rig = Rig::start(hub).await;

    // bob's request is released under SeatGrant.
    let req = rig
        .append(NewEvent::new(refund(), Kind::Request, user("bob"), "deploy").to(agent("alice")))
        .await;
    rig.settle().await;
    assert_eq!(
        verdicts(&rig.hub.events(&refund()), req.seq)[0]
            .rule
            .as_deref(),
        Some(RULE_SEAT_GRANT)
    );

    // Agent claude escalates back to owner alice -> still suspends and mentions alice!
    let mut esc = StatusPayload::new(StatusState::Suspended);
    esc.escalated_to = Some(name("alice"));
    esc.reason = Some("needs production sign-off".into());
    rig.append(
        NewEvent::new(refund(), Kind::Status, agent("alice"), "escalate")
            .in_thread(req.seq)
            .with_meta(meta::STATUS, esc.value()),
    )
    .await;
    rig.settle().await;
    let posts = rig.surface.texts();
    assert!(
        posts
            .iter()
            .any(|t| t.contains("@alice") && t.contains("needs production sign-off")),
        "agent escalation still notifies owner: {posts:?}"
    );

    // Hosted approval notice (meta::APPROVAL_WAIT + HOSTED_APPROVAL) is Kind::Question,
    // never bypassed by SeatGrant!
    let approval_wait = NewEvent::new(
        refund(),
        Kind::Question,
        agent("alice"),
        "Confirm bash command `rm -rf build`",
    )
    .to(user("alice"))
    .with_meta(meta::HOSTED_APPROVAL, json!(true))
    .with_meta(
        meta::APPROVAL_WAIT,
        json!({ "thread": req.seq.0, "label": "bash" }),
    )
    .into_event(Seq(999), Utc::now());
    assert!(approval_wait.is_hosted_approval(&roster().people()));
    assert!(
        senate_core::authorize_seat_grant_event(
            &approval_wait,
            &rig.hub.seat_grants(&refund()).await.unwrap(),
            &roster(),
            &[path("claude")],
            Utc::now(),
        )
        .is_none(),
        "APPROVAL_WAIT prompt is never authorized by SeatGrant"
    );
}

#[tokio::test]
async fn permanent_grant_authorizes_and_fails_closed_on_revoke_and_unseat() {
    let hub = seated_hub().await;
    let perm = SeatGrant {
        expires_at: None,
        ..make_grant("claude", "alice", "bob", false, Duration::hours(1))
    };
    let perm_ev = hub.append(grant_note(user("alice"), &perm)).await.unwrap();
    let rig = Rig::start(hub.clone()).await;

    // 1. Permanent grant authorizes Bob's request directly.
    let perm_req = rig
        .append(
            NewEvent::new(refund(), Kind::Request, user("bob"), "permanent check")
                .to(agent("alice")),
        )
        .await;
    rig.settle().await;
    let events = rig.hub.events(&refund());
    assert_eq!(
        verdicts(&events, perm_req.seq)[0].verdict,
        TriageVerdict::Agent
    );
    assert_eq!(
        verdicts(&events, perm_req.seq)[0].rule.as_deref(),
        Some(RULE_SEAT_GRANT)
    );

    // 2. Unseat claude -> permanent grant fails closed immediately.
    let unseat = CommitteeSeatChange {
        senator: path("claude"),
        action: CommitteeSeatAction::Unseat,
        by: name("alice"),
    }
    .event(refund(), EventId::new());
    rig.append(unseat).await;
    rig.settle().await;
    let after_unseat = rig
        .append(
            NewEvent::new(refund(), Kind::Request, user("bob"), "after unseat").to(agent("alice")),
        )
        .await;
    rig.settle().await;
    assert_eq!(
        verdicts(&rig.hub.events(&refund()), after_unseat.seq)[0]
            .rule
            .as_deref(),
        Some("request")
    );

    // 3. Re-seat claude, then revoke the permanent grant -> fails closed.
    let reseat = CommitteeSeatChange {
        senator: path("claude"),
        action: CommitteeSeatAction::Join,
        by: name("alice"),
    }
    .event(refund(), EventId::new());
    rig.append(reseat).await;
    hub.append(revoke_note(user("alice"), perm_ev.event.id, Some("done")))
        .await
        .unwrap();
    rig.settle().await;
    let after_rev = rig
        .append(
            NewEvent::new(refund(), Kind::Request, user("bob"), "after revoke").to(agent("alice")),
        )
        .await;
    rig.settle().await;
    let events = rig.hub.events(&refund());
    assert_eq!(
        verdicts(&events, after_rev.seq)[0].verdict,
        TriageVerdict::NeedsHuman
    );
    assert_eq!(
        verdicts(&events, after_rev.seq)[0].rule.as_deref(),
        Some("request")
    );
}

#[tokio::test]
async fn aliased_uuid_agent_renders_alias_in_seat_grant_note_escalate_and_dm() {
    const CODEX_UUID: &str = "codex-01a24fff-cfbf-77c0-9b18-745fd0518cf6";
    let hub = seated_hub().await;
    hub.seat(&path(CODEX_UUID), "alice");
    hub.connect(&refund(), &path(CODEX_UUID));
    hub.set_alias(&refund(), "cloud-codex-agent", CODEX_UUID);
    let rig = Rig::start(hub.clone()).await;

    // 1. SeatGrant root note mirrored to the group renders alias, not raw UUID.
    let grant = SeatGrant {
        target_seat: path(CODEX_UUID),
        expires_at: None,
        ..make_grant(CODEX_UUID, "alice", "bob", true, Duration::hours(1))
    };
    let note = NewEvent::new(
        refund(),
        Kind::Note,
        user("alice"),
        format!(
            "席位授权：允许 [senator::bob] 直接向 [senator::{CODEX_UUID}] 发起请求（`[senator::{CODEX_UUID}]`）"
        ),
    )
    .with_meta(meta::SEAT_GRANT, grant.value());
    rig.append(note).await;
    rig.settle().await;

    let posts = rig.surface.texts();
    assert!(
        posts.iter().any(|t| {
            t.contains("直接向 [senator::cloud-codex-agent] 发起请求")
                && t.contains(&format!("`[senator::{CODEX_UUID}]`"))
        }),
        "expected aliased SeatGrant note in group posts: {posts:?}"
    );

    // 2. Escalation from the aliased agent mentioning itself renders alias in group mention.
    let req = rig
        .append(
            NewEvent::new(refund(), Kind::Request, user("bob"), "deploy")
                .to(Address::senator(&path(CODEX_UUID))),
        )
        .await;
    rig.settle().await;
    let mut esc = StatusPayload::new(StatusState::Suspended);
    esc.escalated_to = Some(name("alice"));
    esc.reason = Some(format!("请确认 [senator::{CODEX_UUID}] 的发布计划"));
    rig.append(
        NewEvent::new(
            refund(),
            Kind::Status,
            Address::senator(&path(CODEX_UUID)),
            "waiting",
        )
        .in_thread(req.seq)
        .with_meta(meta::STATUS, esc.value()),
    )
    .await;
    rig.settle().await;

    let posts = rig.surface.texts();
    assert!(
        posts.iter().any(
            |t| t.contains("请确认 [senator::cloud-codex-agent] 的发布计划")
                && !t.contains(CODEX_UUID)
        ),
        "expected aliased escalate notice in group posts: {posts:?}"
    );
}
