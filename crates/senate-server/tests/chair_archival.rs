//! The committee's chair archives what its ledger says it owes: threads a
//! former chair left open, and discussions that cross committees. A bare
//! archive only, written by the chair itself; nobody else gains anything.

#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::Arc;

use common::*;
use reqwest::{Method, StatusCode};
use senate_core::Hub as _;
use senate_core::api::{AppendResponse, SetChair, ThreadOperation};
use senate_core::{
    Address, ArtifactRef, CommitteeId, Event, EventId, Kind, NewEvent, Seq, StatusPayload,
    StatusState, Step, TaskBoard, meta,
};
use senate_log::MemoryStore;
use senate_server::ServerConfig;
use serde_json::json;

fn ledger() -> CommitteeId {
    CommitteeId::new("ledger").unwrap()
}

/// claude and copilot are alice's agents, codex is bob's, gemini carol's.
fn seats(c: &mut ServerConfig) {
    c.roster.agents = vec![
        seated("claude", "alice"),
        seated("copilot", "alice"),
        seated("codex", "bob"),
        seated("gemini", "carol"),
    ];
}

async fn start(configure: impl FnOnce(&mut ServerConfig)) -> TestServer {
    TestServer::start_configured(Arc::new(MemoryStore::new()), |c| {
        seats(c);
        configure(c);
    })
    .await
}

async fn stored(server: &TestServer, token: &str, event: &NewEvent) -> Event {
    let response = server.post_event(token, event).await;
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{event:?}: {text}");
    serde_json::from_str::<AppendResponse>(&text).unwrap().event
}

async fn set_chair(server: &TestServer, committee: &CommitteeId, senator: &str) {
    let response = server
        .request(Method::PUT, &senate_core::api::chair_path(committee), ALICE)
        .json(&SetChair {
            senator: path(senator),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        server.running.hub.chair(committee).await.unwrap().chair,
        Some(path(senator))
    );
}

fn status_event(
    committee: CommitteeId,
    from: &str,
    thread: Seq,
    status: &StatusPayload,
) -> NewEvent {
    NewEvent::new(committee, Kind::Status, agent_addr(from), "")
        .in_thread(thread)
        .with_meta(meta::STATUS, status.value())
}

/// What `mcp__senate__status(state="archived")` sends for a thread its
/// agent is not addressed in: the bare state, with the bridge's session.
fn archive(committee: CommitteeId, from: &str, thread: Seq) -> NewEvent {
    let mut status = StatusPayload::new(StatusState::Archived);
    status.session = Some(format!("{from}-session"));
    status_event(committee, from, thread, &status)
}

fn close(committee: CommitteeId, from: &str, thread: Seq, hold: bool) -> NewEvent {
    ThreadOperation::Close {
        hold,
        decision: None,
        reason: Some("stale".into()),
    }
    .append_command(committee, agent_addr(from), thread, EventId::new())
}

/// The thread's state on `committee`'s board, discussions included.
async fn board_state(server: &TestServer, committee: &CommitteeId, root: Seq) -> StatusState {
    let hub = &server.running.hub;
    let mut board = TaskBoard::with_discussions(hub.roster().await.unwrap().people());
    for event in hub.read(committee, Seq::ZERO, 10_000).await.unwrap() {
        board.observe(&event);
    }
    board
        .committee_threads(None, true, None, usize::MAX)
        .into_iter()
        .find(|t| t.root == root)
        .unwrap_or_else(|| panic!("no thread #{root} on {committee}"))
        .state
}

async fn refused(server: &TestServer, token: &str, event: &NewEvent, status: StatusCode) {
    let response = server.post_event(token, event).await;
    let got = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(got, status, "{event:?}: {text}");
}

/// A direct chair discussion: claude, on refund-v2, writes to ledger's
/// chair; ledger gets an inbound copy, refund-v2 keeps the outbound root.
/// Returns `(outbound, inbound)`.
async fn chair_discussion(server: &TestServer, kind: Kind) -> (Event, Event) {
    stored(
        server,
        ALICE,
        &NewEvent::new(
            committee(),
            Kind::Note,
            agent_addr("claude"),
            "refund opens",
        ),
    )
    .await;
    let opened = stored(
        server,
        BOB,
        &NewEvent::new(ledger(), Kind::Note, agent_addr("codex"), "ledger opens"),
    )
    .await;
    let question = NewEvent::new(
        committee(),
        kind,
        agent_addr("claude"),
        "is the API frozen?",
    )
    .with_meta(meta::INTENDED, json!("ledger::chair"))
    .to(Address::Speaker);
    let outbound = stored(server, ALICE, &question).await;
    assert!(outbound.is_chair_discussion(), "{outbound:?}");
    let copies = server
        .running
        .hub
        .read(&ledger(), opened.seq, 10)
        .await
        .unwrap();
    let [inbound] = &copies[..] else {
        panic!("{copies:?}")
    };
    assert_eq!(inbound.on_behalf_of, Some(agent_addr("claude")));
    // The peer speaks last on each side, as the chair ledger lists it.
    stored(
        server,
        BOB,
        &NewEvent::new(ledger(), Kind::Answer, agent_addr("codex"), "frozen Monday")
            .in_thread(inbound.seq)
            .to(agent_addr("claude")),
    )
    .await;
    (outbound, inbound.clone())
}

#[tokio::test]
async fn the_current_chair_archives_both_sides_of_a_cross_committee_discussion() {
    let server = start(|_| {}).await;
    let (outbound, inbound) = chair_discussion(&server, Kind::Note).await;
    assert_eq!(inbound.kind, Kind::Note);
    assert_ne!(
        board_state(&server, &ledger(), inbound.seq).await,
        StatusState::Archived
    );
    assert_ne!(
        board_state(&server, &committee(), outbound.seq).await,
        StatusState::Archived
    );

    // Each committee rotates to a new chair, which inherits the discussion.
    set_chair(&server, &ledger(), "gemini").await;
    set_chair(&server, &committee(), "copilot").await;

    // A non-chair agent that neither opened it nor is addressed: refused.
    refused(
        &server,
        BOB,
        &archive(committee(), "codex", outbound.seq),
        StatusCode::FORBIDDEN,
    )
    .await;
    // The chair: a bare archive only, and nothing else on a discussion.
    let mut processing = StatusPayload::new(StatusState::Processing);
    processing.title = Some("mine now".into());
    refused(
        &server,
        CAROL,
        &status_event(ledger(), "gemini", inbound.seq, &processing),
        StatusCode::BAD_REQUEST,
    )
    .await;

    stored(&server, CAROL, &archive(ledger(), "gemini", inbound.seq)).await;
    assert_eq!(
        board_state(&server, &ledger(), inbound.seq).await,
        StatusState::Archived
    );
    stored(
        &server,
        ALICE,
        &archive(committee(), "copilot", outbound.seq),
    )
    .await;
    assert_eq!(
        board_state(&server, &committee(), outbound.seq).await,
        StatusState::Archived
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_current_chair_archives_a_message_held_for_the_desk() {
    let server = start(|c| c.roster.speaker = Some("senator::alice".parse().unwrap())).await;
    stored(
        &server,
        BOB,
        &NewEvent::new(ledger(), Kind::Note, person_addr("bob"), "ledger opens"),
    )
    .await;
    let held = stored(
        &server,
        ALICE,
        &NewEvent::new(committee(), Kind::Question, agent_addr("claude"), "frozen?")
            .with_meta(meta::INTENDED, json!("ledger::senator::codex")),
    )
    .await;
    assert_eq!(held.to, [Address::Speaker]);
    assert!(held.meta.contains_key(meta::INTENDED));
    set_chair(&server, &committee(), "copilot").await;

    // Not a task: no progress on it, by the chair or anyone.
    let mut steps = StatusPayload::new(StatusState::Archived);
    steps.steps = Some(vec![Step {
        id: "s".into(),
        label: "step".into(),
        done: true,
    }]);
    refused(
        &server,
        ALICE,
        &status_event(committee(), "copilot", held.seq, &steps),
        StatusCode::BAD_REQUEST,
    )
    .await;
    refused(
        &server,
        CAROL,
        &archive(committee(), "gemini", held.seq),
        StatusCode::FORBIDDEN,
    )
    .await;
    stored(&server, ALICE, &archive(committee(), "copilot", held.seq)).await;
    assert_eq!(
        board_state(&server, &committee(), held.seq).await,
        StatusState::Archived
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_successor_chair_archives_a_stale_task_its_predecessor_opened() {
    let server = start(|_| {}).await;
    stored(
        &server,
        ALICE,
        &NewEvent::new(committee(), Kind::Note, person_addr("alice"), "opens"),
    )
    .await;
    set_chair(&server, &committee(), "claude").await;
    let by_status = stored(
        &server,
        ALICE,
        &NewEvent::new(committee(), Kind::Request, agent_addr("claude"), "ship it")
            .to(agent_addr("codex")),
    )
    .await;
    let by_close = stored(
        &server,
        ALICE,
        &NewEvent::new(committee(), Kind::Question, agent_addr("claude"), "status?")
            .to(agent_addr("codex")),
    )
    .await;
    set_chair(&server, &committee(), "copilot").await;

    // The former chair still archives what it asked; the successor too.
    stored(
        &server,
        ALICE,
        &archive(committee(), "copilot", by_status.seq),
    )
    .await;
    assert_eq!(
        board_state(&server, &committee(), by_status.seq).await,
        StatusState::Archived
    );
    stored(
        &server,
        ALICE,
        &close(committee(), "copilot", by_close.seq, false),
    )
    .await;
    assert_eq!(
        board_state(&server, &committee(), by_close.seq).await,
        StatusState::Archived
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_chair_gains_nothing_but_a_bare_archive() {
    let server = start(|_| {}).await;
    stored(
        &server,
        ALICE,
        &NewEvent::new(committee(), Kind::Note, person_addr("alice"), "opens"),
    )
    .await;
    set_chair(&server, &committee(), "copilot").await;
    let task = stored(
        &server,
        BOB,
        &NewEvent::new(committee(), Kind::Request, person_addr("bob"), "ship it")
            .to(agent_addr("codex")),
    )
    .await;
    let reply = stored(
        &server,
        BOB,
        &NewEvent::new(committee(), Kind::Answer, agent_addr("codex"), "on it").in_thread(task.seq),
    )
    .await;

    // Neither opener, nor addressed, nor chair: refused both ways.
    refused(
        &server,
        CAROL,
        &archive(committee(), "gemini", task.seq),
        StatusCode::FORBIDDEN,
    )
    .await;
    refused(
        &server,
        CAROL,
        &close(committee(), "gemini", task.seq, false),
        StatusCode::FORBIDDEN,
    )
    .await;
    // A former chair is nobody special any more.
    refused(
        &server,
        ALICE,
        &archive(committee(), "claude", task.seq),
        StatusCode::FORBIDDEN,
    )
    .await;

    // The chair on a thread not addressed to it: no other state, no
    // checklist, no badge, no artifacts, no hand-off, no acceptance.
    let mut non_bare = vec![StatusPayload::new(StatusState::Processing)];
    let mut steps = StatusPayload::new(StatusState::Archived);
    steps.steps = Some(vec![Step {
        id: "s".into(),
        label: "step".into(),
        done: true,
    }]);
    non_bare.push(steps);
    let mut phase = StatusPayload::new(StatusState::Archived);
    phase.phase = Some("done".into());
    non_bare.push(phase);
    let mut artifacts = StatusPayload::new(StatusState::Archived);
    artifacts.artifacts = vec![ArtifactRef {
        label: "commit".into(),
        value: "abc123".into(),
    }];
    non_bare.push(artifacts);
    let mut next_owner = StatusPayload::new(StatusState::Archived);
    next_owner.next_owner = Some(agent_addr("copilot"));
    non_bare.push(next_owner);
    let mut acceptance = StatusPayload::new(StatusState::Archived);
    acceptance.awaiting_acceptance = true;
    non_bare.push(acceptance);
    for status in &non_bare {
        refused(
            &server,
            ALICE,
            &status_event(committee(), "copilot", task.seq, status),
            StatusCode::FORBIDDEN,
        )
        .await;
    }
    // Nor anything riding on the envelope.
    let bare = archive(committee(), "copilot", task.seq);
    for event in [
        bare.clone().to(agent_addr("codex")),
        bare.clone().with_meta("label", json!("x")),
    ] {
        refused(&server, ALICE, &event, StatusCode::FORBIDDEN).await;
    }
    // Thread operations: no assignment, no hold, no decision.
    let assign = ThreadOperation::Assign {
        to: "senator::copilot".parse().unwrap(),
    }
    .append_command(committee(), agent_addr("copilot"), task.seq, EventId::new());
    refused(&server, ALICE, &assign, StatusCode::FORBIDDEN).await;
    refused(
        &server,
        ALICE,
        &close(committee(), "copilot", task.seq, true),
        StatusCode::FORBIDDEN,
    )
    .await;
    let decide = ThreadOperation::Close {
        hold: false,
        decision: Some("ship".into()),
        reason: None,
    }
    .append_command(committee(), agent_addr("copilot"), task.seq, EventId::new());
    refused(&server, ALICE, &decide, StatusCode::FORBIDDEN).await;
    // Not a root: refused as before.
    refused(
        &server,
        ALICE,
        &archive(committee(), "copilot", reply.seq),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_ne!(
        board_state(&server, &committee(), task.seq).await,
        StatusState::Archived
    );

    // A bare archive goes through.
    stored(&server, ALICE, &archive(committee(), "copilot", task.seq)).await;
    assert_eq!(
        board_state(&server, &committee(), task.seq).await,
        StatusState::Archived
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_local_note_is_archived_by_its_opener_or_a_person_not_by_the_chair() {
    let server = start(|_| {}).await;
    stored(
        &server,
        ALICE,
        &NewEvent::new(committee(), Kind::Note, person_addr("alice"), "opens"),
    )
    .await;
    set_chair(&server, &committee(), "copilot").await;
    let note = stored(
        &server,
        BOB,
        &NewEvent::new(committee(), Kind::Note, agent_addr("codex"), "a thought"),
    )
    .await;
    stored(
        &server,
        CAROL,
        &NewEvent::new(committee(), Kind::Note, agent_addr("gemini"), "agreed").in_thread(note.seq),
    )
    .await;
    // Local, and not addressed to the chair: not the chair's to archive.
    refused(
        &server,
        ALICE,
        &archive(committee(), "copilot", note.seq),
        StatusCode::FORBIDDEN,
    )
    .await;
    refused(
        &server,
        CAROL,
        &archive(committee(), "gemini", note.seq),
        StatusCode::FORBIDDEN,
    )
    .await;
    // Its opener: a bare archive, and still nothing else.
    refused(
        &server,
        BOB,
        &status_event(
            committee(),
            "codex",
            note.seq,
            &StatusPayload::new(StatusState::Active),
        ),
        StatusCode::BAD_REQUEST,
    )
    .await;
    stored(&server, BOB, &archive(committee(), "codex", note.seq)).await;
    assert_eq!(
        board_state(&server, &committee(), note.seq).await,
        StatusState::Archived
    );

    // A person writing as themselves archives a discussion too.
    let other = stored(
        &server,
        CAROL,
        &NewEvent::new(committee(), Kind::Note, agent_addr("gemini"), "another"),
    )
    .await;
    stored(
        &server,
        ALICE,
        &NewEvent::new(committee(), Kind::Status, person_addr("alice"), "")
            .in_thread(other.seq)
            .with_meta(
                meta::STATUS,
                StatusPayload::new(StatusState::Archived).value(),
            ),
    )
    .await;
    server.running.shutdown().await.unwrap();
}
