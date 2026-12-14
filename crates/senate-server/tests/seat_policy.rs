#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::*;
use reqwest::{Method, StatusCode};
use senate_core::api::{
    self, CommitteeSeatInfo, CommitteeSeatPolicyInfo, SetCommitteeSeat, SetCommitteeSeatPolicy,
};
use senate_core::{
    CommitteeId, CommitteeSeatAction, CommitteeSeatPolicy, DuplicateDutyPolicy, DutyPayload,
    EventId, Hub, Locale, Name, SeatDutyPolicy, Seq,
};
use senate_log::MemoryStore;
use senate_server::SeatPolicyConfig;

async fn start_with_policy(
    seat_duty_policy: SeatDutyPolicy,
    seat_policy: SeatPolicyConfig,
    speaker_person: Option<&str>,
) -> TestServer {
    TestServer::start_configured(Arc::new(MemoryStore::new()), move |config| {
        if let Some(who) = speaker_person {
            config.roster.speaker = Some(format!("senator::{who}").parse().unwrap());
        }
        config.locale = Locale::En;
        config.seat_duty_policy = seat_duty_policy;
        config.seat_policy = seat_policy;
    })
    .await
}

async fn join_seat(
    server: &TestServer,
    token: &str,
    committee: &CommitteeId,
    senator: &str,
    duty: Option<&str>,
) -> reqwest::Response {
    server
        .request(Method::PUT, &api::committee_seat_path(committee), token)
        .json(&SetCommitteeSeat {
            senator: path(senator),
            action: CommitteeSeatAction::Join,
            id: EventId::new(),
            acted_by: None,
            duty: duty.map(str::to_owned),
            keep_alias: false,
        })
        .send()
        .await
        .unwrap()
}

async fn unseat(
    server: &TestServer,
    token: &str,
    committee: &CommitteeId,
    senator: &str,
    keep_alias: bool,
) -> reqwest::Response {
    server
        .request(Method::PUT, &api::committee_seat_path(committee), token)
        .json(&SetCommitteeSeat {
            senator: path(senator),
            action: CommitteeSeatAction::Unseat,
            id: EventId::new(),
            acted_by: None,
            duty: None,
            keep_alias,
        })
        .send()
        .await
        .unwrap()
}

async fn set_alias(
    server: &TestServer,
    token: &str,
    committee: &CommitteeId,
    primary: &str,
    alias: &str,
) {
    let resp = server
        .request(Method::PUT, &format!("/v1/aliases/{primary}"), token)
        .json(&api::SetAlias {
            alias: path(alias),
            initial: false,
            committee: Some(committee.clone()),
            acted_by: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

async fn post_duty(
    server: &TestServer,
    token: &str,
    committee: &CommitteeId,
    senator: &str,
    duty: &str,
) -> reqwest::Response {
    let note = DutyPayload {
        senator: path(senator),
        duty: duty.into(),
    }
    .note(committee.clone(), agent_addr(senator));
    server.post_event(token, &note).await
}

#[tokio::test]
async fn admission_allowlist_and_runtime_policy_override_and_reset() {
    let c = committee();
    let mut per_committee = BTreeMap::new();
    per_committee.insert(
        c.clone(),
        CommitteeSeatPolicy {
            owners: None,
            allowed_principals: Some(vec![Name::new("alice").unwrap()]),
            allowed_senators: Some(vec![path("bob-special")]),
            max_seats_per_owner: None,
            duplicate_duty: None,
        },
    );
    let server = start_with_policy(
        SeatDutyPolicy::Off,
        SeatPolicyConfig {
            default: CommitteeSeatPolicy::default(),
            committees: per_committee,
        },
        Some("alice"),
    )
    .await;

    // Alice's agent is admitted by allowed_principals.
    assert_eq!(
        server.heartbeat(ALICE, "claude-alice-1").await.status(),
        StatusCode::NO_CONTENT
    );
    // Bob's ordinary agent is refused with 403.
    assert_eq!(
        server.heartbeat(BOB, "claude-bob-1").await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        server
            .try_stream(BOB, Some("claude-bob-1"), None, None)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    // Bob's explicitly allowlisted senator is admitted by allowed_senators.
    assert_eq!(
        server.heartbeat(BOB, "bob-special").await.status(),
        StatusCode::NO_CONTENT
    );

    // Non-Speaker (bob) cannot change seat policy.
    let denied = server
        .request(Method::PUT, &api::committee_seat_policy_path(&c), BOB)
        .json(&SetCommitteeSeatPolicy {
            policy: Some(CommitteeSeatPolicy::default()),
            id: EventId::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    // Speaker in person (alice) updates runtime policy to allow bob too.
    let updated: CommitteeSeatPolicyInfo = server
        .request(Method::PUT, &api::committee_seat_policy_path(&c), ALICE)
        .json(&SetCommitteeSeatPolicy {
            policy: Some(CommitteeSeatPolicy {
                owners: None,
                allowed_principals: Some(vec![
                    Name::new("alice").unwrap(),
                    Name::new("bob").unwrap(),
                ]),
                allowed_senators: None,
                max_seats_per_owner: None,
                duplicate_duty: None,
            }),
            id: EventId::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(updated.override_policy.is_some());
    assert_eq!(updated.updated_by, Some(Name::new("alice").unwrap()));

    // Now Bob's ordinary agent is admitted without restarting the server.
    assert_eq!(
        server.heartbeat(BOB, "claude-bob-1").await.status(),
        StatusCode::NO_CONTENT
    );

    // Resetting runtime override restores static config.
    let reset: CommitteeSeatPolicyInfo = server
        .request(Method::PUT, &api::committee_seat_policy_path(&c), ALICE)
        .json(&SetCommitteeSeatPolicy {
            policy: None,
            id: EventId::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(reset.override_policy.is_none());
    assert_eq!(
        server.heartbeat(BOB, "claude-bob-2").await.status(),
        StatusCode::FORBIDDEN
    );

    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn duplicate_duty_replace_own_replaces_offline_seat_and_refuses_online_or_other_owner() {
    let c = committee();
    let server = TestServer::start_configured(Arc::new(MemoryStore::new()), move |config| {
        config.roster.speaker = Some("senator::alice".parse().unwrap());
        config.roster.agents = vec![
            seated("claude-old", "alice"),
            seated("claude-new", "alice"),
            seated("claude-extra", "alice"),
            seated("claude-bob", "bob"),
        ];
        config.locale = Locale::En;
        config.seat_duty_policy = SeatDutyPolicy::Require;
        config.seat_policy = SeatPolicyConfig {
            default: CommitteeSeatPolicy {
                max_seats_per_owner: Some(1),
                duplicate_duty: Some(DuplicateDutyPolicy::ReplaceOwn),
                ..Default::default()
            },
            committees: BTreeMap::new(),
        };
    })
    .await;
    let hub = &server.running.hub;

    // 1. Alice seats claude-old with duty + alias, online via stream.
    assert_eq!(
        join_seat(&server, ALICE, &c, "claude-old", Some("commons / 飞书审批"))
            .await
            .status(),
        StatusCode::OK
    );
    set_alias(&server, ALICE, &c, "claude-old", "approver").await;
    let stream_old = server
        .stream_as(ALICE, Some("claude-old"), Some(0), None)
        .await;
    assert_eq!(
        server.heartbeat(ALICE, "claude-old").await.status(),
        StatusCode::NO_CONTENT
    );

    // 2. While claude-old is online, Alice's claude-new with same normalized duty gets 409.
    let conflict = join_seat(&server, ALICE, &c, "claude-new", Some("COMMONS/飞书审批")).await;
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let body = conflict.text().await.unwrap();
    assert!(body.contains("senate senator unseat"), "{body}");

    // 3. Another owner (Bob) with the same duty also gets 409, even after claude-old goes offline.
    drop(stream_old);
    let leave = senate_core::api::Heartbeat {
        agent: path("claude-old"),
        cursor: Seq::ZERO,
        sessions: 0,
        hosted: None,
        left: true,
        paused: false,
    };
    assert_eq!(
        server
            .request(Method::POST, &api::heartbeat_path(&c), ALICE)
            .json(&leave)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let bob_conflict = join_seat(&server, BOB, &c, "claude-bob", Some("commons / 飞书审批")).await;
    assert_eq!(bob_conflict.status(), StatusCode::CONFLICT);

    // 4. Alice's claude-new with the same duty auto-unseats her offline claude-old,
    //    frees its alias, and succeeds even under max_seats_per_owner = 1!
    let ok = join_seat(&server, ALICE, &c, "claude-new", Some("commons/飞书审批")).await;
    assert_eq!(ok.status(), StatusCode::OK);
    let status: api::CommitteeSeatStatus = server
        .request(Method::GET, &api::committee_seat_path(&c), ALICE)
        .query(&[("senator", "claude-old")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(status.unseated);
    assert_eq!(
        hub.aliases().await.unwrap().get(&c, &path("approver")),
        None
    );

    // 5. Alice tries to add a second seat with a different duty -> blocked by max_seats_per_owner = 1.
    let cap_hit = join_seat(
        &server,
        ALICE,
        &c,
        "claude-extra",
        Some("commons / 日历同步"),
    )
    .await;
    assert_eq!(cap_hit.status(), StatusCode::CONFLICT);
    let cap_body = cap_hit.text().await.unwrap();
    assert!(
        cap_body.contains("at most 1 active agent seat"),
        "{cap_body}"
    );

    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn duplicate_duty_reject_blocks_duty_notes_and_keep_alias_flag_works() {
    let c = committee();
    let server = start_with_policy(
        SeatDutyPolicy::Off,
        SeatPolicyConfig {
            default: CommitteeSeatPolicy {
                duplicate_duty: Some(DuplicateDutyPolicy::Reject),
                ..Default::default()
            },
            committees: BTreeMap::new(),
        },
        Some("alice"),
    )
    .await;

    assert_eq!(
        server.heartbeat(ALICE, "claude-a").await.status(),
        StatusCode::NO_CONTENT
    );
    set_alias(&server, ALICE, &c, "claude-a", "worker").await;
    assert_eq!(
        post_duty(&server, ALICE, &c, "claude-a", "senate / 网关与鉴权")
            .await
            .status(),
        StatusCode::OK
    );

    // Second agent writing the same duty note is refused with 409 even if claude-a is offline.
    assert_eq!(
        server.heartbeat(ALICE, "claude-b").await.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        post_duty(&server, ALICE, &c, "claude-b", "senate/网关与鉴权")
            .await
            .status(),
        StatusCode::CONFLICT
    );

    // Unseat with keep_alias = true keeps the alias; unseat with keep_alias = false frees it.
    let kept: CommitteeSeatInfo = unseat(&server, ALICE, &c, "claude-a", true)
        .await
        .json()
        .await
        .unwrap();
    assert!(kept.removed_aliases.is_empty());
    assert_eq!(
        server
            .running
            .hub
            .aliases()
            .await
            .unwrap()
            .get(&c, &path("worker")),
        Some(&path("claude-a"))
    );

    // Once unseated, claude-b can now claim the duty.
    assert_eq!(
        post_duty(&server, ALICE, &c, "claude-b", "senate/网关与鉴权")
            .await
            .status(),
        StatusCode::OK
    );

    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn senate_owners_and_committee_owners_can_unseat_and_update_policy() {
    let c = committee();
    let server = TestServer::start_configured(Arc::new(MemoryStore::new()), move |config| {
        config.locale = Locale::En;
        config.owners = vec![Name::new("carol").unwrap()];
    })
    .await;

    assert_eq!(
        server.heartbeat(BOB, "codex-bob").await.status(),
        StatusCode::NO_CONTENT
    );
    set_alias(&server, BOB, &c, "codex-bob", "bob-worker").await;

    // Alice (neither Senate owner nor committee owner) cannot unseat Bob's agent or set policy.
    assert_eq!(
        unseat(&server, ALICE, &c, "bob-worker", false)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        server
            .request(Method::PUT, &api::committee_seat_policy_path(&c), ALICE)
            .json(&SetCommitteeSeatPolicy {
                policy: Some(CommitteeSeatPolicy {
                    max_seats_per_owner: Some(1),
                    ..Default::default()
                }),
                id: EventId::new(),
            })
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // Carol (configured in `config.owners`, even without holding Speaker) appoints Alice as committee owner.
    let appointed: CommitteeSeatPolicyInfo = server
        .request(Method::PUT, &api::committee_seat_policy_path(&c), CAROL)
        .json(&SetCommitteeSeatPolicy {
            policy: Some(CommitteeSeatPolicy {
                owners: Some(vec![Name::new("alice").unwrap()]),
                ..Default::default()
            }),
            id: EventId::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        appointed.effective.owners,
        Some(vec![Name::new("alice").unwrap()])
    );

    // Now Alice (committee owner) can unseat Bob's agent and free its alias!
    let unseated_resp = unseat(&server, ALICE, &c, "bob-worker", false).await;
    assert_eq!(unseated_resp.status(), StatusCode::OK);
    let info: CommitteeSeatInfo = unseated_resp.json().await.unwrap();
    assert_eq!(info.senator, path("codex-bob"));
    assert_eq!(info.removed_aliases, vec![path("bob-worker")]);

    server.running.shutdown().await.unwrap();
}
