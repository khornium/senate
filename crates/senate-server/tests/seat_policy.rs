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
            default_alias_template: None,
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
                default_alias_template: None,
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
        dir: None,
        branch: None,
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

#[tokio::test]
async fn join_feed_survives_reconnects_and_only_rearms_on_unseat() {
    let store = Arc::new(MemoryStore::new());
    let server = TestServer::start_with(store.clone(), None).await;
    let mut joins = server.running.hub.subscribe_joins().unwrap();
    let c = committee();
    let agent = "codex-abc";
    for _ in 0..2 {
        assert!(server.heartbeat(ALICE, agent).await.status().is_success());
    }
    assert_eq!(joins.try_recv().unwrap(), (c.clone(), path(agent)));
    assert!(joins.try_recv().is_err());
    server.running.shutdown().await.unwrap();

    let server = TestServer::start_with(store, None).await;
    let mut joins = server.running.hub.subscribe_joins().unwrap();
    assert!(server.heartbeat(ALICE, agent).await.status().is_success());
    assert!(joins.try_recv().is_err());
    assert!(
        unseat(&server, ALICE, &c, agent, false)
            .await
            .status()
            .is_success()
    );
    for _ in 0..2 {
        assert!(
            join_seat(&server, ALICE, &c, agent, None)
                .await
                .status()
                .is_success()
        );
    }
    assert!(server.heartbeat(ALICE, agent).await.status().is_success());
    assert_eq!(joins.try_recv().unwrap(), (c, path(agent)));
    assert!(joins.try_recv().is_err());
}

#[tokio::test]
async fn dotted_workspace_alias_uses_the_registered_display_name() {
    let server = TestServer::start_configured(Arc::new(MemoryStore::new()), |config| {
        config.roster.principals[0].names = vec!["李小明".into()];
        config.seat_duty_policy = SeatDutyPolicy::Off;
        config.seat_policy =
            toml::from_str(r#"default_alias_template = "{owner}·{dir}·{branch}""#).unwrap();
    })
    .await;
    let c = committee();
    let agent = path("codex-1");
    let response = server
        .request(Method::POST, &api::heartbeat_path(&c), ALICE)
        .json(&api::Heartbeat {
            agent: agent.clone(),
            sessions: 1,
            cursor: Seq::ZERO,
            left: false,
            paused: false,
            hosted: Some(true),
            dir: Some("senate".into()),
            branch: Some("feat/native-commons-cli".into()),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let alias = path("李小明·senate·feat-native-commons-cli");
    let table = server.running.hub.aliases().await.unwrap();
    assert_eq!(table.alias_of(&c, &agent), Some(&alias));
    assert_eq!(table.get(&c, &alias), Some(&agent));
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn default_aliases_follow_admission_and_preserve_explicit_names() {
    let c = committee();
    let config: SeatPolicyConfig = toml::from_str(
        r#"
        default_alias_template = "worker-{owner}-{runtime}"
        [committees.refund-v2]
        default_alias_template = "{dir}-{branch}-{owner}"
    "#,
    )
    .unwrap();
    let server = start_with_policy(SeatDutyPolicy::Off, config, Some("alice")).await;
    let hub = &server.running.hub;
    let a = path("codex-1");
    let b = path("codex-2");
    let d = path("codex-3");
    let beat = |agent| api::Heartbeat {
        agent,
        sessions: 1,
        cursor: Seq::ZERO,
        left: false,
        paused: false,
        hosted: Some(true),
        dir: Some("My_App".into()),
        branch: Some("feat/前端".into()),
    };
    let send = |agent| {
        server
            .request(Method::POST, &api::heartbeat_path(&c), ALICE)
            .json(&beat(agent))
            .send()
    };
    hub.act_as(&name("alice"), &a).await.unwrap();
    hub.take_seat(&c, &a).await;
    assert_eq!(
        hub.aliases().await.unwrap().alias_of(&c, &a),
        None,
        "wait for workspace metadata"
    );
    assert_eq!(
        send(a.clone()).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    let page = hub.presence(&c).await.unwrap();
    assert_eq!(page.agents[0].dir.as_deref(), Some("My_App"));
    assert_eq!(page.agents[0].branch.as_deref(), Some("feat/前端"));
    assert_eq!(
        send(b.clone()).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        send(b.clone()).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    let aliases = hub.aliases().await.unwrap();
    assert_eq!(
        aliases.alias_of(&c, &a),
        Some(&path("my-app-feat-前端-alice"))
    );
    assert_eq!(
        aliases.alias_of(&c, &b),
        Some(&path("my-app-feat-前端-alice-2"))
    );
    set_alias(&server, ALICE, &c, d.as_str(), "reviewer").await;
    assert_eq!(
        send(d.clone()).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        hub.aliases().await.unwrap().alias_of(&c, &d),
        Some(&path("reviewer"))
    );
    let other = CommitteeId::new("other").unwrap();
    assert!(
        join_seat(&server, ALICE, &other, a.as_str(), None)
            .await
            .status()
            .is_success()
    );
    assert_eq!(
        hub.aliases().await.unwrap().alias_of(&other, &a),
        Some(&path("worker-alice-codex"))
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn child_defaults_are_scoped_to_the_declaration_and_respect_local_and_explicit_aliases() {
    let server = start_with_policy(
        SeatDutyPolicy::Off,
        SeatPolicyConfig::default(),
        Some("alice"),
    )
    .await;
    let hub = &server.running.hub;
    let c = committee();
    let child = name("alice-desk");
    hub.register_child(api::ChildSenate::new(child.clone(), path("alice")))
        .await
        .unwrap();
    let seat = |agent, alias| api::ChildSeat {
        committee: c.clone(),
        senator: path(agent),
        alias,
        presence: senate_core::PresenceState::Online,
        dir: Some("Repo".into()),
        branch: None,
        duty: None,
        paused: false,
    };
    let seats = vec![
        seat("codex-child", None),
        seat("claude-child", Some(path("repo-alice-2"))),
    ];
    let before = hub.set_child_seats(&child, seats.clone()).await.unwrap();
    assert!(before.seats[0].alias.is_none());
    let policy = CommitteeSeatPolicy {
        default_alias_template: Some("{dir}-{branch}-{owner}".into()),
        ..Default::default()
    };
    hub.set_committee_seat_policy(
        &c,
        senate_core::CommitteeSeatPolicyChange {
            policy: Some(policy),
            by: name("alice"),
        },
        EventId::new(),
    )
    .await
    .unwrap();
    set_alias(&server, ALICE, &c, "codex-local", "repo-alice").await;
    for _ in 0..2 {
        let declared = hub.set_child_seats(&child, seats.clone()).await.unwrap();
        assert_eq!(declared.seats[0].alias, Some(path("repo-alice-3")));
        assert_eq!(declared.seats[1].alias, Some(path("repo-alice-2")));
        assert!(
            hub.aliases()
                .await
                .unwrap()
                .alias_of(&c, &path("codex-child"))
                .is_none()
        );
    }
    let mut reordered = seats;
    reordered.insert(0, seat("agy-new", None));
    let declared = hub.set_child_seats(&child, reordered).await.unwrap();
    assert_eq!(declared.seats[0].alias, Some(path("repo-alice-4")));
    assert_eq!(declared.seats[1].alias, Some(path("repo-alice-3")));
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_defaults_leave_room_for_utf8_suffixes() {
    let c = committee();
    let base = "中".repeat(21);
    let server = start_with_policy(
        SeatDutyPolicy::Off,
        SeatPolicyConfig {
            default: CommitteeSeatPolicy {
                default_alias_template: Some(base.clone()),
                ..Default::default()
            },
            ..Default::default()
        },
        None,
    )
    .await;
    let (a, b) = tokio::join!(
        server.heartbeat(ALICE, "codex-a"),
        server.heartbeat(BOB, "codex-b")
    );
    assert!(a.status().is_success() && b.status().is_success());
    let aliases = server.running.hub.aliases().await.unwrap();
    assert!(aliases.get(&c, &path(&base)).is_some());
    assert!(
        aliases
            .get(&c, &path(&format!("{}-2", "中".repeat(20))))
            .is_some()
    );
    server.running.shutdown().await.unwrap();
}
