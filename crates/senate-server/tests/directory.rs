//! Directory reads use the same seat, card and visibility records as normal callers.
#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::Arc;

use common::*;
use reqwest::{Method, StatusCode};
use senate_core::api::{
    self, ChildSeat, ChildSenate, DirectoryPresence, DirectoryReply, DirectoryRole,
};
use senate_core::{CommitteeArchive, DutyPayload, EventId, Hub, PresenceState};
use senate_log::MemoryStore;
use senate_observe::{CardKey, Registry};
use senate_server::{Server, ServerConfig};

#[tokio::test]
async fn directory_filters_local_and_declared_seats_by_capability_and_visibility() {
    let tmp = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cards = Registry::open(tmp.path(), listener.local_addr().unwrap()).unwrap();
    let mut roster = roster();
    roster.principals[1].committees = Some(Default::default());
    roster.agents.push(seated("codex-scribe", "alice"));
    roster
        .secretaries
        .insert(path("alice"), vec![path("codex-scribe")]);
    let running = Server::builder(
        ServerConfig::new(roster, tokens()),
        Arc::new(MemoryStore::new()),
    )
    .observe(cards.clone())
    .start_with_listener(listener)
    .await
    .unwrap();
    let server = TestServer {
        running,
        client: reqwest::Client::new(),
    };
    let hub = &server.running.hub;
    let c = committee();
    let stream = server.stream_as(ALICE, Some("lead"), Some(0), None).await;
    hub.set_chair(&c, path("lead")).await.unwrap();
    for agent in ["codex-scribe", "worker"] {
        assert_eq!(
            server.heartbeat(ALICE, agent).await.status(),
            StatusCode::NO_CONTENT
        );
    }
    hub.append(
        DutyPayload {
            senator: path("codex-scribe"),
            duty: "Storage ownership".into(),
        }
        .note(c.clone(), person_addr("alice")),
    )
    .await
    .unwrap();
    let response = server
        .request(Method::PUT, "/v1/aliases/codex-scribe", ALICE)
        .json(&api::SetAlias {
            alias: path("archivist"),
            initial: false,
            committee: Some(c.clone()),
            acted_by: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    cards
        .set_card(
            CardKey::Committee {
                committee_id: c.clone(),
            },
            &path("lead"),
            r#"{"product":"ledger"}"#,
        )
        .unwrap();
    cards
        .set_card(
            CardKey::Seat {
                committee_id: c.clone(),
                senator_id: path("codex-scribe"),
            },
            &path("codex-scribe"),
            r#"{"skills":["journaling"]}"#,
        )
        .unwrap();
    let closed = "closed".parse().unwrap();
    hub.append(
        CommitteeArchive {
            archived: true,
            by: name("alice"),
        }
        .event(closed, EventId::new(), "archived".into()),
    )
    .await
    .unwrap();
    let mut child = ChildSenate::new(name("satellite"), path("alice"));
    child.seats = [c.as_str(), "closed"]
        .into_iter()
        .map(|id| ChildSeat {
            dir: None,
            branch: None,
            committee: id.parse().unwrap(),
            senator: path("delegate"),
            alias: None,
            duty: Some("nested lookup".into()),
            presence: PresenceState::Online,
            paused: false,
        })
        .collect();
    let seats = child.seats.clone();
    hub.register_child(child).await.unwrap();
    hub.set_child_seats(&name("satellite"), seats)
        .await
        .unwrap();

    let fetch = |token, params| {
        let request = server.request(
            Method::GET,
            &format!("{}{params}", api::DIRECTORY_PATH),
            token,
        );
        async move {
            request
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<DirectoryReply>()
                .await
                .unwrap()
        }
    };
    let full = fetch(ALICE, "").await;
    assert_eq!(full.committees.len(), 1);
    assert_eq!(full.children[0].seats.len(), 1);
    let row = &full.committees[0];
    assert_eq!(row.id, c);
    assert_eq!(row.chair, Some(path("lead")));
    assert_eq!(row.card.as_ref().unwrap()["product"], "ledger");
    assert!(row.last_activity.is_some());
    assert_eq!(row.members.len(), 3);
    let lead = row
        .members
        .iter()
        .find(|m| m.role == DirectoryRole::Chair)
        .unwrap();
    assert_eq!(lead.presence, DirectoryPresence::Online);
    assert!(row.active_members >= 1);
    assert!(row.members.iter().any(|m| m.role == DirectoryRole::Member));
    for filter in ["?query=STORAGE", "?query=archivist", "?query=JoUrNaLiNg"] {
        let reply = fetch(ALICE, filter).await;
        let members = &reply.committees[0].members;
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].role, DirectoryRole::Secretary);
        assert_eq!(members[0].alias, Some(path("archivist")));
        assert_eq!(members[0].address, agent_addr("codex-scribe"));
        assert_eq!(members[0].card.as_ref().unwrap()["skills"][0], "journaling");
    }
    for filter in ["?query=ledger", "?query=refund", "?committee=refund-v2"] {
        assert_eq!(fetch(ALICE, filter).await.committees[0].members.len(), 3);
    }
    assert_eq!(fetch(ALICE, "?query=nested").await.children.len(), 1);
    assert!(fetch(ALICE, "?committee=closed").await.children.is_empty());
    let limited = fetch(BOB, "").await;
    assert!(limited.committees.is_empty());
    assert!(limited.children.iter().all(|ch| ch.seats.is_empty()));
    assert_eq!(
        server
            .request(Method::GET, api::DIRECTORY_PATH, "invalid")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    // Remove the sole source of this capability, preserving the seat and duty.
    cards
        .set_card(
            CardKey::Seat {
                committee_id: c,
                senator_id: path("codex-scribe"),
            },
            &path("codex-scribe"),
            "null",
        )
        .unwrap();
    assert!(
        fetch(ALICE, "?query=journaling")
            .await
            .committees
            .is_empty()
    );
    assert_eq!(fetch(ALICE, "?query=storage").await.committees.len(), 1);
    drop(stream);
    server.running.shutdown().await.unwrap();
}
