//! `seat_duty_policy` on the server ([`senate_core::SeatDutyPolicy`]):
//! what `/v1/me` tells, and what `require` refuses: a new agent seat
//! without a sound duty, and the clearing of an active seat's duty. `off`
//! and `warn` refuse nothing; seats already on a committee, people, the
//! Speaker and secretaries are never asked.

#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::Arc;

use common::*;
use reqwest::{Method, StatusCode};
use senate_core::api::{self, CommitteeSeatInfo, Me, SetCommitteeSeat};
use senate_core::{
    Address, CommitteeSeatAction, DutyPayload, EventId, Hub as _, Kind, NewEvent, SeatDutyPolicy,
};
use senate_log::{LogStore, MemoryStore};
use senate_server::ServerConfig;

const DUTY: &str = "senate-server / reviews the HTTP API";

async fn start(policy: SeatDutyPolicy) -> TestServer {
    start_with(policy, |_| {}).await
}

async fn start_with(
    policy: SeatDutyPolicy,
    configure: impl FnOnce(&mut ServerConfig),
) -> TestServer {
    TestServer::start_configured(Arc::new(MemoryStore::new()), |config| {
        config.seat_duty_policy = policy;
        configure(config);
    })
    .await
}

/// claude is an agent of this Senate, bob's, seated on no committee yet:
/// an explicit join names an agent the Senate knows.
fn bob_runs_claude(config: &mut ServerConfig) {
    config.roster.agents = vec![seated("claude", "bob")];
}

async fn me(server: &TestServer) -> serde_json::Value {
    server
        .request(Method::GET, "/v1/me", ALICE)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

fn duty(from: Address, senator: &str, text: &str) -> NewEvent {
    DutyPayload {
        senator: path(senator),
        duty: text.into(),
    }
    .note(committee(), from)
}

async fn duty_of(server: &TestServer, senator: &str) -> Option<String> {
    server
        .running
        .hub
        .duties(&committee())
        .await
        .unwrap()
        .get(&path(senator))
        .cloned()
}

async fn join(
    server: &TestServer,
    token: &str,
    senator: &str,
    duty: Option<&str>,
) -> reqwest::Response {
    server
        .request(Method::PUT, &api::committee_seat_path(&committee()), token)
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

async fn unseat(server: &TestServer, token: &str, senator: &str) {
    let response = server
        .request(Method::PUT, &api::committee_seat_path(&committee()), token)
        .json(&SetCommitteeSeat {
            senator: path(senator),
            action: CommitteeSeatAction::Unseat,
            id: EventId::new(),
            acted_by: None,
            duty: None,
            keep_alias: false,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

/// The 400 a seat without a duty gets, with the template in it.
async fn refused(response: reqwest::Response) -> String {
    let error = api_error(response, StatusCode::BAD_REQUEST, "bad_request").await;
    assert!(
        error.message.contains("seat_duty_policy = \"require\""),
        "{}",
        error.message
    );
    error.message
}

#[tokio::test]
async fn the_configuration_reads_the_policy_and_me_tells_it() {
    let read = |extra: &str| {
        ServerConfig::from_toml_str(&format!(
            "listen = \"127.0.0.1:0\"\ndatabase_url = \"memory:\"\n{extra}\n\
             [[roster.principals]]\nhandle = \"alice\"\n\
             [[tokens]]\nperson = \"alice\"\ntoken = \"alice-dev-token\"\n"
        ))
    };
    assert_eq!(read("").unwrap().seat_duty_policy, SeatDutyPolicy::Off);
    for (text, policy) in [
        ("off", SeatDutyPolicy::Off),
        ("warn", SeatDutyPolicy::Warn),
        ("require", SeatDutyPolicy::Require),
    ] {
        let config = read(&format!("seat_duty_policy = \"{text}\"")).unwrap();
        assert_eq!(config.seat_duty_policy, policy);
    }
    assert!(read("seat_duty_policy = \"strict\"").is_err());

    // Off is not said at all: an older client reads what it always read.
    let off = me(&start(SeatDutyPolicy::Off).await).await;
    assert!(off.get("seat_duty_policy").is_none(), "{off}");
    assert_eq!(
        serde_json::from_value::<Me>(off).unwrap().seat_duty_policy,
        SeatDutyPolicy::Off
    );
    for policy in [SeatDutyPolicy::Warn, SeatDutyPolicy::Require] {
        let told = me(&start(policy).await).await;
        assert_eq!(told["seat_duty_policy"], policy.as_str());
        assert_eq!(
            serde_json::from_value::<Me>(told).unwrap().seat_duty_policy,
            policy
        );
    }
}

#[tokio::test]
async fn off_and_warn_seat_anyone_and_take_any_duty() {
    for policy in [SeatDutyPolicy::Off, SeatDutyPolicy::Warn] {
        let server = start(policy).await;
        server.append("hello").await;
        // A new agent with no duty: its heartbeat, cursor and stream.
        assert_eq!(
            server.heartbeat(BOB, "claude").await.status(),
            StatusCode::NO_CONTENT,
            "{policy}"
        );
        assert_eq!(server.act_as(ALICE, "codex").await, StatusCode::OK);
        let _stream = server.stream_as(ALICE, Some("codex"), Some(0), None).await;
        // A duty that says little, and clearing it.
        for text in ["abc", "todo", ""] {
            let response = server
                .post_event(BOB, &duty(agent_addr("claude"), "claude", text))
                .await;
            assert_eq!(response.status(), StatusCode::OK, "{policy} {text:?}");
        }
        assert_eq!(duty_of(&server, "claude").await, None);
        // A duty offered on a join is not read.
        unseat(&server, BOB, "claude").await;
        assert_eq!(
            join(&server, BOB, "claude", Some(DUTY)).await.status(),
            StatusCode::OK
        );
        assert_eq!(duty_of(&server, "claude").await, None, "{policy}");
    }
}

#[tokio::test]
async fn require_refuses_a_new_agent_seat_without_a_duty() {
    let server = start(SeatDutyPolicy::Require).await;
    server.append("hello").await;

    // Every way an agent takes a seat: heartbeat, cursor, stream, join.
    let message = refused(server.heartbeat(BOB, "claude").await).await;
    assert!(
        message.contains("<repo/module> + <specific work>"),
        "{message}"
    );
    assert!(message.contains("senator::claude"), "{message}");
    let cursor = api::cursor_path(&committee(), "read");
    refused(
        server
            .request(Method::GET, &cursor, BOB)
            .query(&[("senator", "claude")])
            .send()
            .await
            .unwrap(),
    )
    .await;
    refused(
        server
            .request(Method::PUT, &cursor, BOB)
            .query(&[("senator", "claude")])
            .json(&api::Cursor {
                seq: senate_core::Seq::ZERO,
            })
            .send()
            .await
            .unwrap(),
    )
    .await;
    refused(server.try_stream(BOB, Some("claude"), Some(0), None).await).await;
    refused(join(&server, BOB, "claude", None).await).await;
    // Nothing of it reached the committee.
    let page = server.running.hub.presence(&committee()).await.unwrap();
    assert!(page.agents.is_empty(), "{:?}", page.agents);

    // A peek takes no seat, and neither does leaving.
    let peek = server
        .request(Method::GET, &cursor, BOB)
        .query(&[("senator", "claude"), ("peek", "true")])
        .send()
        .await
        .unwrap();
    assert_eq!(peek.status(), StatusCode::OK);
    // A person reads, and writes, as before.
    let _reading = server.stream(BOB, Some(0), None).await;
    assert_eq!(
        server
            .request(Method::GET, &cursor, BOB)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    // So does the agent: a write is no seat.
    let said = NewEvent::new(committee(), Kind::Note, agent_addr("claude"), "passing by");
    assert_eq!(server.post_event(BOB, &said).await.status(), StatusCode::OK);
    refused(server.heartbeat(BOB, "claude").await).await;
}

#[tokio::test]
async fn require_seats_a_new_agent_once_its_duty_is_set() {
    let server = start(SeatDutyPolicy::Require).await;
    server.append("hello").await;

    // A duty that says too little is no duty.
    for text in ["abc", "todo", "12345", "待定"] {
        let message = refused(
            server
                .post_event(BOB, &duty(agent_addr("claude"), "claude", text))
                .await,
        )
        .await;
        assert!(message.contains("<repo/module>"), "{text:?}: {message}");
    }
    refused(server.heartbeat(BOB, "claude").await).await;

    // The agent says its own first: a write takes no seat, so it is let in.
    let said = server
        .post_event(BOB, &duty(agent_addr("claude"), "claude", DUTY))
        .await;
    assert_eq!(said.status(), StatusCode::OK);
    assert_eq!(
        server.heartbeat(BOB, "claude").await.status(),
        StatusCode::NO_CONTENT
    );
    let _stream = server.stream_as(BOB, Some("claude"), Some(0), None).await;

    // Its owner says it for another, as themselves.
    let said = server
        .post_event(ALICE, &duty(person_addr("alice"), "codex", "iOS 调试"))
        .await;
    // Alice does not answer for codex until she acts as it.
    assert_eq!(said.status(), StatusCode::FORBIDDEN);
    let said = server
        .post_event(ALICE, &duty(agent_addr("codex"), "codex", "iOS 调试"))
        .await;
    assert_eq!(said.status(), StatusCode::OK);
    assert_eq!(server.act_as(ALICE, "codex").await, StatusCode::OK);
    assert_eq!(duty_of(&server, "codex").await.as_deref(), Some("iOS 调试"));
}

#[tokio::test]
async fn require_takes_the_duty_a_join_gives_and_writes_it() {
    let server = start_with(SeatDutyPolicy::Require, bob_runs_claude).await;
    server.append("hello").await;

    // A poor one is refused, and nothing is seated or written.
    let message = refused(join(&server, BOB, "claude", Some("tbd")).await).await;
    assert!(message.contains("placeholder"), "{message}");
    assert_eq!(duty_of(&server, "claude").await, None);
    refused(join(&server, BOB, "claude", Some("   ")).await).await;

    let joined = join(
        &server,
        BOB,
        "claude",
        Some("  senate-server /\n reviews  "),
    )
    .await;
    assert_eq!(joined.status(), StatusCode::OK);
    let info: CommitteeSeatInfo = joined.json().await.unwrap();
    assert_eq!(info.action, CommitteeSeatAction::Join);
    assert_eq!(
        duty_of(&server, "claude").await.as_deref(),
        Some("senate-server / reviews"),
        "the duty is in the log, normalized, before the seat"
    );
    // Seated: everything else follows.
    assert_eq!(
        server.heartbeat(BOB, "claude").await.status(),
        StatusCode::NO_CONTENT
    );
    // A seat already there is not asked again, and what it offers is not read.
    assert_eq!(
        join(&server, BOB, "claude", Some("todo")).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        duty_of(&server, "claude").await.as_deref(),
        Some("senate-server / reviews")
    );
}

#[tokio::test]
async fn require_lets_a_seat_already_there_reconnect_without_a_duty() {
    // The Senate ran with the policy off: claude and codex are seated with
    // no duty, and copilot was unseated.
    let store: Arc<dyn LogStore> = Arc::new(MemoryStore::new());
    {
        let server = TestServer::start_configured(store.clone(), |_| {}).await;
        server.append("hello").await;
        for (token, agent) in [(BOB, "claude"), (ALICE, "codex"), (ALICE, "copilot")] {
            assert_eq!(
                server.heartbeat(token, agent).await.status(),
                StatusCode::NO_CONTENT
            );
        }
        let hub = &server.running.hub;
        eventually("the seats are in the log", || async {
            hub.presence(&committee()).await.unwrap().agents.len() == 3
        })
        .await;
        unseat(&server, ALICE, "copilot").await;
        server.running.shutdown().await.expect("shutdown");
    }

    // It restarts requiring one.
    let server = TestServer::start_configured(store, |config| {
        config.seat_duty_policy = SeatDutyPolicy::Require;
    })
    .await;
    for (token, agent) in [(BOB, "claude"), (ALICE, "codex")] {
        assert_eq!(
            server.heartbeat(token, agent).await.status(),
            StatusCode::NO_CONTENT,
            "{agent} beats as before"
        );
        assert_eq!(server.act_as(token, agent).await, StatusCode::OK);
    }
    let _stream = server.stream_as(BOB, Some("claude"), Some(0), None).await;
    assert_eq!(duty_of(&server, "claude").await, None);
    // The unseated one comes back by a join, as before, with no duty asked.
    assert_eq!(
        join(&server, ALICE, "copilot", None).await.status(),
        StatusCode::OK
    );
    // A newcomer is still asked.
    refused(server.heartbeat(BOB, "gemini").await).await;
}

#[tokio::test]
async fn require_keeps_the_duty_of_a_seated_agent_from_being_cleared() {
    let server = start_with(SeatDutyPolicy::Require, bob_runs_claude).await;
    server.append("hello").await;
    assert_eq!(
        join(&server, BOB, "claude", Some(DUTY)).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        server.heartbeat(BOB, "claude").await.status(),
        StatusCode::NO_CONTENT
    );

    // By the agent, and by its owner.
    for from in [agent_addr("claude"), person_addr("bob")] {
        for text in ["", "   "] {
            let message = refused(
                server
                    .post_event(BOB, &duty(from.clone(), "claude", text))
                    .await,
            )
            .await;
            assert!(message.contains("not cleared"), "{message}");
            assert!(message.contains("<repo/module>"), "{message}");
        }
    }
    assert_eq!(duty_of(&server, "claude").await.as_deref(), Some(DUTY));
    // Replacing it with a sound one is fine; with a poor one it is not.
    refused(
        server
            .post_event(BOB, &duty(agent_addr("claude"), "claude", "general"))
            .await,
    )
    .await;
    let better = duty(agent_addr("claude"), "claude", "senate-core / duty policy");
    assert_eq!(
        server.post_event(BOB, &better).await.status(),
        StatusCode::OK
    );

    // Unseated, it is no active seat: its duty clears.
    unseat(&server, BOB, "claude").await;
    let cleared = server
        .post_event(BOB, &duty(person_addr("bob"), "claude", ""))
        .await;
    assert_eq!(cleared.status(), StatusCode::OK);
    assert_eq!(duty_of(&server, "claude").await, None);
}

#[tokio::test]
async fn require_refuses_in_the_servers_language() {
    let server = start_with(SeatDutyPolicy::Require, |config| {
        config.locale = senate_core::Locale::Zh;
        bob_runs_claude(config);
    })
    .await;
    server.append("hello").await;
    let message = refused(server.heartbeat(BOB, "claude").await).await;
    assert!(message.contains("还没有职责"), "{message}");
    assert!(message.contains("<仓库/模块> + <具体工作>"), "{message}");
    assert!(
        message.contains("commons / 飞书审批私信与重启对账"),
        "{message}"
    );
    let message = refused(join(&server, BOB, "claude", Some("测试")).await).await;
    assert!(message.contains("占位词"), "{message}");
    assert_eq!(
        join(&server, BOB, "claude", Some("iOS 调试"))
            .await
            .status(),
        StatusCode::OK
    );
    let message = refused(
        server
            .post_event(BOB, &duty(agent_addr("claude"), "claude", ""))
            .await,
    )
    .await;
    assert!(message.contains("职责不能清空"), "{message}");
}

#[tokio::test]
async fn require_never_asks_people_the_speaker_or_secretaries() {
    // claude is the Speaker (an agent of alice's); desk-bot works its desk;
    // aide is bob's own secretary.
    let server = start_with(SeatDutyPolicy::Require, |config| {
        config.roster.speaker = Some(path("claude").into());
        config.roster.agents = vec![
            seated("claude", "alice"),
            seated("desk-bot", "alice"),
            seated("aide", "bob"),
        ];
        config.roster.secretaries = [
            (path("claude"), vec![path("desk-bot")]),
            (path("bob"), vec![path("aide")]),
        ]
        .into_iter()
        .collect();
    })
    .await;
    server.append("hello").await;

    for (token, agent) in [(ALICE, "claude"), (ALICE, "desk-bot"), (BOB, "aide")] {
        assert_eq!(
            server.heartbeat(token, agent).await.status(),
            StatusCode::NO_CONTENT,
            "{agent} takes a seat with no duty"
        );
        assert_eq!(server.act_as(token, agent).await, StatusCode::OK);
        // Any duty, and none: the policy is not theirs.
        for text in ["abc", ""] {
            let response = server
                .post_event(token, &duty(agent_addr(agent), agent, text))
                .await;
            assert_eq!(response.status(), StatusCode::OK, "{agent} {text:?}");
        }
    }
    let _stream = server
        .stream_as(ALICE, Some("desk-bot"), Some(0), None)
        .await;
    // A person: their own cursor, stream and writes.
    assert_eq!(server.act_as(CAROL, "carol").await, StatusCode::OK);
    let _reading = server.stream_as(CAROL, Some("carol"), Some(0), None).await;
    // An ordinary agent beside them is asked.
    refused(server.heartbeat(BOB, "codex").await).await;
}
