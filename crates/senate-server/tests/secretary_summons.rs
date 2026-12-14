#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::Arc;

use common::*;
use eventsource_stream::Eventsource;
use reqwest::{Method, StatusCode};
use senate_core::api::{self, AppendResponse, EventsPage, Heartbeat};
use senate_core::{Address, CommitteeId, Event, Hub, Kind, NewEvent, Origin, Principal, Seq, meta};
use senate_log::MemoryStore;
use serde_json::json;

const DESK: &str = "claude-desk-summon";
const LOCAL: &str = "claude-local-secretary";

fn office() -> CommitteeId {
    CommitteeId::new("office").unwrap()
}

async fn take_alias(server: &TestServer, senator: &str, committee: CommitteeId) {
    let heartbeat = server
        .request(Method::POST, &api::heartbeat_path(&committee), ALICE)
        .json(&Heartbeat {
            dir: None,
            branch: None,
            hosted: None,
            paused: false,
            agent: path(senator),
            sessions: 1,
            cursor: Seq::ZERO,
            left: false,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(heartbeat.status(), StatusCode::NO_CONTENT);
    let alias = server
        .request(Method::PUT, &format!("/v1/aliases/{senator}"), ALICE)
        .json(&json!({"alias": "secretary", "committee": committee}))
        .send()
        .await
        .unwrap();
    assert_eq!(alias.status(), StatusCode::OK);
}

async fn setup() -> TestServer {
    let server = TestServer::start_configured(Arc::new(MemoryStore::new()), |config| {
        config.roster.speaker = Some("senator::alice".parse().unwrap());
        config.roster.agents.push(seated(DESK, "alice"));
        config
            .roster
            .secretaries
            .insert(path("alice"), vec![path(DESK)]);
        config.roster.principals[1] = Principal::new(name("bob")).with_committees([office()]);
    })
    .await;
    take_alias(&server, DESK, office()).await;
    server
}

async fn append(server: &TestServer, token: &str, event: &NewEvent) -> AppendResponse {
    server
        .post_event(token, event)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn office_events(server: &TestServer, token: &str) -> Vec<Event> {
    server
        .request(Method::GET, &api::events_path(&office()), token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<EventsPage>()
        .await
        .unwrap()
        .events
}

#[tokio::test]
async fn a_human_summon_delivers_live_and_on_replay_and_the_reply_does_not_take_a_seat() {
    let server = setup().await;
    let hub = &server.running.hub;
    let head = hub.head(&office()).await.unwrap();
    let response = server
        .request(Method::GET, &api::stream_path(&office()), ALICE)
        .query(&[("senator", DESK), ("after", &head.to_string())])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut stream = Sse(Box::pin(response.bytes_stream().eventsource()));
    assert!(matches!(stream.frame().await, Some(Frame::Office(_))));

    let ask = NewEvent::new(
        committee(),
        Kind::Question,
        person_addr("alice"),
        "@secretary please summarize.",
    );
    let source = append(&server, ALICE, &ask).await.event;
    assert_eq!(source.committee, committee());
    assert_eq!(source.to, [agent_addr(DESK)]);
    let notice = stream.event().await.unwrap();
    let origin = Origin::of(&notice).unwrap();
    assert_eq!(origin.locator.committee(), Some(&committee()));
    assert_eq!(origin.thread, source.seq);
    assert_eq!(notice.body, source.body);
    assert_eq!(
        notice.meta["secretary_delivery"],
        json!({"seq": source.seq, "human": true})
    );

    assert!(append(&server, ALICE, &ask).await.duplicate);
    let replay: Vec<_> = office_events(&server, ALICE)
        .await
        .into_iter()
        .filter(|e| e.seq > head)
        .collect();
    assert_eq!(replay.as_slice(), std::slice::from_ref(&notice));
    let replay = office_events(&server, BOB).await;
    let private = replay.iter().find(|e| e.seq == notice.seq).unwrap();
    assert!(private.body.is_empty() && private.to.is_empty());
    assert!(Origin::of(private).is_none());
    let raw = hub.get(&office(), notice.seq).await.unwrap().unwrap();
    assert!(raw.body.is_empty() && Origin::of(&raw).is_none());

    let reply = NewEvent::new(committee(), Kind::Answer, agent_addr(DESK), "Summary")
        .to(person_addr("alice"))
        .in_thread(source.seq);
    assert_eq!(
        server.post_event(BOB, &reply).await.status(),
        StatusCode::FORBIDDEN
    );
    let reply = append(&server, ALICE, &reply).await.event;
    assert_eq!(reply.thread, Some(source.seq));
    assert_eq!(reply.committee, committee());
    assert_eq!(reply.from, Address::Speaker);
    assert_eq!(reply.meta[meta::ACTED_BY], json!(DESK));
    assert!(
        !hub.committee_agents(&committee())
            .await
            .unwrap()
            .contains(&path(DESK))
    );
    assert_ne!(
        hub.chair(&committee()).await.unwrap().chair,
        Some(path(DESK))
    );
    // A regular first write on another committee would take that seat.
    let ordinary = CommitteeId::new("without-summon").unwrap();
    let note = NewEvent::new(
        ordinary.clone(),
        Kind::Note,
        person_addr("alice"),
        "A regular note",
    );
    let note = append(&server, ALICE, &note).await.event;
    let normal_reply = NewEvent::new(
        ordinary.clone(),
        Kind::Answer,
        agent_addr(DESK),
        "Regular answer",
    )
    .in_thread(note.seq);
    assert_eq!(
        append(&server, ALICE, &normal_reply).await.event.from,
        agent_addr(DESK)
    );
    assert_eq!(hub.chair(&ordinary).await.unwrap().chair, Some(path(DESK)));

    hub.set_principals(vec![
        Principal::new(name("alice")).with_committees([office()]),
        Principal::new(name("bob")).with_committees([office()]),
        Principal::new(name("carol")),
    ])
    .await
    .unwrap();
    let replay = office_events(&server, ALICE).await;
    let revoked = replay.iter().find(|e| e.seq == notice.seq).unwrap();
    assert!(revoked.body.is_empty() && Origin::of(revoked).is_none());
    drop(stream);
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_local_alias_wins_and_a_qualified_desk_summon_keeps_the_same_thread() {
    let server = setup().await;
    take_alias(&server, LOCAL, committee()).await;
    let hub = &server.running.hub;
    let old_head = hub.head(&office()).await.unwrap();
    let note = NewEvent::new(
        committee(),
        Kind::Note,
        person_addr("alice"),
        "(@secretary), please summarize.",
    );
    let source = append(&server, ALICE, &note).await.event;
    assert_eq!(source.to, [agent_addr(LOCAL)]);
    assert_eq!(hub.head(&office()).await.unwrap(), old_head);
    let root = NewEvent::new(
        committee(),
        Kind::Answer,
        agent_addr(LOCAL),
        "Ask for read-only context",
    )
    .in_thread(source.seq)
    .with_meta(meta::INTENDED, json!("office::senator::secretary"));
    let peer = append(&server, ALICE, &root).await.event;
    assert_eq!(peer.committee, committee());
    assert_eq!(peer.thread, Some(source.seq));
    let notice = office_events(&server, ALICE).await.pop().unwrap();
    assert_eq!(
        notice.meta["secretary_delivery"],
        json!({"seq": peer.seq, "human": false})
    );
    assert_eq!(Origin::of(&notice).unwrap().thread, source.seq);

    let speaker = NewEvent::new(
        committee(),
        Kind::Note,
        Address::Speaker,
        "@office::secretary",
    )
    .with_meta(meta::ACTED_BY, json!("alice"));
    append(&server, ALICE, &speaker).await;
    let notice = office_events(&server, ALICE).await.pop().unwrap();
    assert_eq!(notice.meta["secretary_delivery"]["human"], true);
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn platform_chat_routes_and_clients_cannot_supply_summon_provenance() {
    let server = setup().await;
    let hub = &server.running.hub;
    let chat = NewEvent::new(
        committee(),
        Kind::Chat,
        person_addr("alice"),
        "[senator::secretary] help",
    );
    let saved = hub.append(chat).await.unwrap().event;
    assert_eq!(saved.to, [agent_addr(DESK)]);
    assert_eq!(
        office_events(&server, ALICE).await.pop().unwrap().body,
        saved.body
    );
    let head = hub.head(&office()).await.unwrap();
    let unaddressed = NewEvent::new(
        committee(),
        Kind::Note,
        person_addr("alice"),
        "name@secretary.example, @secretary-test",
    );
    assert!(
        append(&server, ALICE, &unaddressed)
            .await
            .event
            .to
            .is_empty()
    );
    for key in ["secretary_summon", "secretary_delivery"] {
        let forged = NewEvent::new(
            office(),
            Kind::Note,
            agent_addr("claude-peer"),
            "Fake authority",
        )
        .to(agent_addr(DESK))
        .with_meta(key, json!(true));
        assert_eq!(
            server.post_event(ALICE, &forged).await.status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(hub.head(&office()).await.unwrap(), head);
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_peer_summon_without_a_recorded_seat_does_not_create_the_office() {
    let server = TestServer::start().await;
    let note = NewEvent::new(
        committee(),
        Kind::Note,
        agent_addr("claude-peer"),
        "@secretary Please start a session",
    );
    let event = append(&server, ALICE, &note).await.event;
    assert!(event.to.is_empty());
    assert!(
        !server
            .running
            .hub
            .committees()
            .await
            .unwrap()
            .contains(&office())
    );
    server.running.shutdown().await.unwrap();
}
