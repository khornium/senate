//! Normal machine HTTP entry points, persisted mandates, and routing controls.
#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use chrono::{TimeDelta, Utc};
use common::{name, path, roster, seated, tokens};
use reqwest::{Method, Response, StatusCode};
use senate_core::{
    Address, CommitteeId, Event, ExecutionAuthMode, ExecutionAuthPayload, Hub, Kind, Locale,
    NewEvent, Seq,
    api::{AppendResponse, Heartbeat},
    joint::{JointCommittee, JointInfo, JointStatus},
    meta,
};
use senate_log::{LogStore, MemoryStore, SqliteStore};
use senate_server::{Running, Server, ServerConfig};
use serde_json::{Value, json};
use std::sync::Arc;

fn id(s: &str) -> CommitteeId {
    s.parse().unwrap()
}

async fn machine(store: Arc<dyn LogStore>, person: &str) -> Running {
    let mut r = roster();
    r.agents = ["alpha-chair", "beta-chair", "member"]
        .map(|a| seated(a, "alice"))
        .into();
    r.speaker = Some("senator::alice".parse().unwrap());
    Server::builder(ServerConfig::new(r, tokens()), store)
        .local_person(name(person))
        .start()
        .await
        .unwrap()
}

async fn call(server: &Running, method: Method, url: &str, body: Option<Value>) -> Response {
    let client = reqwest::Client::new();
    let mut request = client.request(method, format!("{}{url}", server.base_url()));
    if let Some(body) = body {
        request = request.json(&body);
    }
    server
        .local_bridge
        .as_ref()
        .unwrap()
        .send(request.build().unwrap())
        .await
        .unwrap()
}

async fn open(server: &Running, name: &str, scope: &str, participants: &str) -> JointCommittee {
    let res = call(server,Method::POST,"/v1/joints",Some(json!({"name":name,"scope":scope,"participants":participants,"committees":["alpha","beta"]}))).await;
    let status = res.status();
    let body = res.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    serde_json::from_str::<JointInfo>(&body).unwrap().joint
}

async fn seed(server: &Running) {
    for (c, who) in [
        ("alpha", "alpha-chair"),
        ("beta", "beta-chair"),
        ("alpha", "member"),
    ] {
        server
            .hub
            .record_heartbeat(
                &id(c),
                Heartbeat {
                    dir: None,
                    branch: None,
                    hosted: None,
                    agent: path(who),
                    sessions: 1,
                    paused: false,
                    cursor: Seq::ZERO,
                    left: false,
                },
            )
            .await
            .unwrap();
    }
    for (c, who) in [("alpha", "alpha-chair"), ("beta", "beta-chair")] {
        server.hub.set_chair(&id(c), path(who)).await.unwrap();
    }
}

fn message(who: &str, kind: Kind) -> NewEvent {
    NewEvent::new(
        id("alpha"),
        kind,
        Address::senator(&path(who)),
        "Verify the interface",
    )
    .to(Address::Speaker)
    .with_meta(meta::INTENDED, json!("beta::chair"))
}

async fn post(server: &Running, event: &NewEvent) -> Response {
    call(
        server,
        Method::POST,
        "/v1/committees/alpha/events",
        Some(json!(event)),
    )
    .await
}

async fn send(server: &Running, event: &NewEvent) -> Event {
    let res = post(server, event).await;
    let status = res.status();
    let body = res.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    serde_json::from_str::<AppendResponse>(&body).unwrap().event
}

async fn desk(server: &Running, who: &str) {
    let before = server.hub.head(&id("beta")).await.unwrap();
    let receipt = send(server, &message(who, Kind::Request)).await;
    assert_eq!(receipt.to, [Address::Speaker]);
    assert!(!receipt.meta.contains_key(meta::JOINT));
    assert_eq!(before, server.hub.head(&id("beta")).await.unwrap());
}

async fn dissolve(server: &Running, name: &str) -> JointInfo {
    call(
        server,
        Method::POST,
        &format!("/v1/joints/{name}/dissolve"),
        None,
    )
    .await
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap()
}

#[tokio::test]
async fn execution_requires_a_live_matching_mandate_and_role() {
    let store = Arc::new(MemoryStore::new());
    let server = machine(store.clone(), "alice").await;
    seed(&server).await;
    desk(&server, "alpha-chair").await;
    let j = open(&server, "release", "execute", "chairs").await;
    assert_eq!(j.expires_at.unwrap() - j.created_at, TimeDelta::days(7));
    assert_eq!(j.authorized_by, Address::senior(&name("alice")));
    desk(&server, "member").await;
    let start = server.hub.head(&id("beta")).await.unwrap();
    let msg = message("alpha-chair", Kind::Request);
    let origin = send(&server, &msg).await;
    assert!(origin.to.is_empty());
    assert_eq!(origin.meta[meta::JOINT], "release");
    let copy = server
        .hub
        .get(&id("beta"), start.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(copy.to, [Address::senator(&path("beta-chair"))]);
    assert_eq!(copy.meta[meta::JOINT], "release");
    let auth = ExecutionAuthPayload::of(&copy).unwrap();
    assert_eq!(
        auth.mode,
        ExecutionAuthMode::Joint {
            name: id("release")
        }
    );
    assert_eq!(
        auth.badge(Locale::En),
        "authorized by [senator::alice] via joint:release"
    );
    assert_eq!(send(&server, &msg).await.seq, origin.seq);
    assert_eq!(server.hub.head(&id("beta")).await.unwrap(), copy.seq);

    // An active mandate covers no client-supplied control metadata.
    for (key, value) in [
        (meta::JOINT, json!("release")),
        (meta::EXECUTION_AUTH, auth.value()),
    ] {
        assert_eq!(
            post(
                &server,
                &message("alpha-chair", Kind::Request).with_meta(key, value)
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        post(&server, &message("alpha-chair", Kind::Decision))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        dissolve(&server, "release").await.status,
        JointStatus::Dissolved
    );
    // Retrying a committed send after revocation returns the original receipt only.
    let before_retry = server.hub.head(&id("beta")).await.unwrap();
    assert_eq!(send(&server, &msg).await.seq, origin.seq);
    assert_eq!(server.hub.head(&id("beta")).await.unwrap(), before_retry);
    desk(&server, "alpha-chair").await;

    let mut members = open(&server, "members", "execute", "all").await;
    assert_eq!(
        send(&server, &message("member", Kind::Request)).await.meta[meta::JOINT],
        "members"
    );
    // Age the persisted timestamp to exercise expiry without sleeps or scheduling races.
    members.expires_at = Some(Utc::now() - TimeDelta::seconds(1));
    store
        .put_registry("joint:members", Some(json!(members)))
        .await
        .unwrap();
    desk(&server, "member").await;

    open(&server, "review", "discuss", "chairs").await;
    for kind in [Kind::Question, Kind::Note] {
        let before = server.hub.head(&id("beta")).await.unwrap();
        assert_eq!(
            send(&server, &message("alpha-chair", kind)).await.meta[meta::JOINT],
            "review"
        );
        let copy = server
            .hub
            .get(&id("beta"), before.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(copy.meta[meta::JOINT], "review");
        assert!(ExecutionAuthPayload::of(&copy).is_none());
    }
    desk(&server, "alpha-chair").await;
    let list: Vec<JointInfo> = call(&server, Method::GET, "/v1/joints", None)
        .await
        .json()
        .await
        .unwrap();
    let statuses: Vec<_> = list.iter().map(|j| j.status).collect();
    assert_eq!(
        statuses,
        [
            JointStatus::Expired,
            JointStatus::Dissolved,
            JointStatus::Active
        ]
    );
    assert_eq!(
        server.hub.committees().await.unwrap(),
        [id("alpha"), id("beta")]
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn lifecycle_validates_person_committees_and_unique_names_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("senate.db");
    let db = Arc::new(SqliteStore::open(&file).await.unwrap());
    let server = machine(db, "alice").await;
    seed(&server).await;
    for committees in [
        json!(["alpha"]),
        json!(["alpha", "alpha"]),
        json!(["alpha", "unknown"]),
    ] {
        let res = call(
            &server,
            Method::POST,
            "/v1/joints",
            Some(json!({"name":"review","committees":committees})),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }
    let proposal = json!({"name":"review","committees":["alpha","beta"],"ttl_secs":null});
    for expected in [StatusCode::OK, StatusCode::CONFLICT] {
        assert_eq!(
            call(&server, Method::POST, "/v1/joints", Some(proposal.clone()))
                .await
                .status(),
            expected
        );
    }
    server.shutdown().await.unwrap();
    let server = machine(Arc::new(SqliteStore::open(&file).await.unwrap()), "bob").await;
    let list: Vec<JointInfo> = call(&server, Method::GET, "/v1/joints", None)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert!(list[0].joint.expires_at.is_none());
    for (route, body) in [
        ("/v1/joints", Some(proposal)),
        ("/v1/joints/review/dissolve", None),
    ] {
        assert_eq!(
            call(&server, Method::POST, route, body).await.status(),
            StatusCode::FORBIDDEN
        );
    }
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn dissolving_leaves_one_roll_up_note_in_each_member_log() {
    let server = machine(Arc::new(MemoryStore::new()), "alice").await;
    seed(&server).await;
    let res = call(
        &server,
        Method::POST,
        "/v1/joints",
        Some(json!({"name":"migrate","committees":["alpha","beta"],"goal":"Move both to the v2 wire format"})),
    )
    .await;
    let opened: JointInfo = res.json().await.unwrap();
    assert_eq!(
        opened.joint.mandate.goal.as_deref(),
        Some("Move both to the v2 wire format")
    );
    let listed: Vec<JointInfo> = call(&server, Method::GET, "/v1/joints", None)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(listed[0].joint.mandate.goal, opened.joint.mandate.goal);
    let heads = [
        server.hub.head(&id("alpha")).await.unwrap(),
        server.hub.head(&id("beta")).await.unwrap(),
    ];
    let too_long = "x".repeat(senate_core::joint::SUMMARY_CHARS + 1);
    assert_eq!(
        call(
            &server,
            Method::POST,
            "/v1/joints/migrate/dissolve",
            Some(json!({ "summary": too_long })),
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    for _ in 0..2 {
        let res = call(
            &server,
            Method::POST,
            "/v1/joints/migrate/dissolve",
            Some(json!({"summary":"Both on v2; old path removed."})),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
    }
    for (committee, before) in ["alpha", "beta"].into_iter().zip(heads) {
        let head = server.hub.head(&id(committee)).await.unwrap();
        assert_eq!(head, before.next(), "exactly one note in {committee}");
        let note = server.hub.get(&id(committee), head).await.unwrap().unwrap();
        assert_eq!(note.kind, Kind::Note);
        assert_eq!(note.from, Address::Speaker);
        assert!(note.to.is_empty());
        assert!(!note.meta.contains_key(meta::JOINT));
        for part in [
            "joint:migrate dissolved",
            "Committees: alpha, beta",
            "Goal: Move both to the v2 wire format",
            "Duration: 0m",
            "Outcome: Both on v2; old path removed.",
        ] {
            assert!(note.body.contains(part), "{part} in {}", note.body);
        }
    }
    server.shutdown().await.unwrap();
}
