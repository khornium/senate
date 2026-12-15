//! Structured action proposals (M3) over HTTP and the in-process seam:
//! who may approve, the seat, expiry and attested-commit checks, the
//! two-event approval and its recovery sweep, forged dispatch and receipt
//! keys, the watchdog's started-without-completion phase, and outcome
//! memory.
#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{Duration, Utc};
use common::{ALICE, BOB, CAROL, TestServer, agent_addr, committee, name, path, person_addr};
use reqwest::{Method, StatusCode};
use senate_core::action::{ActionDispatchPayload, ActionReceipt, ActionSpec, outcome_memory_id};
use senate_core::api::{
    AppendResponse, CompleteOrderRunResponse, ResolveProposalRequest, ResolveProposalResponse,
    RunOrderResponse,
};
use senate_core::task::{WatchdogPayload, WatchdogPhase};
use senate_core::{
    Address, BatchReceiptPhase, Event, EventId, Hub, HubError, Kind, Locale, MemoryPayload,
    NewEvent, OrderSchedule, OrderScope, OrderState, ProposalEffect, ProposalPayload,
    ProposalState, ProposalVote, Seq, StandingOrderSpec, StatusPayload, StatusState, meta,
};
use senate_log::MemoryStore;
use senate_server::{Watchdog, WatchdogConfig};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const SHA: &str = "0a6e8a10c0ffee0a6e8a10c0ffee0a6e8a10c0ff";

/// carol owns the Senate; alice and bob are people. alice's agents
/// `deployer` and `claude` sit on the committee.
async fn server() -> TestServer {
    let server = TestServer::start_configured(Arc::new(MemoryStore::new()), |config| {
        config.locale = Locale::En;
        config.owners = vec![name("carol")];
        // Driven by hand.
        config.watchdog.enabled = false;
    })
    .await;
    for agent in ["deployer", "claude"] {
        assert!(server.heartbeat(ALICE, agent).await.status().is_success());
    }
    server
}

async fn json_of<T: DeserializeOwned>(response: reqwest::Response, status: StatusCode) -> T {
    let got = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(got, status, "{body}");
    serde_json::from_str(&body).unwrap()
}

async fn send(
    server: &TestServer,
    token: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> reqwest::Response {
    let mut request = server.request(method, path, token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    request.send().await.unwrap()
}

fn spec(seat: &str) -> ActionSpec {
    ActionSpec {
        seat: path(seat),
        action: name("deploy-site"),
        params: BTreeMap::from([("target".to_owned(), "senate-website".to_owned())]),
        commit_sha: Some(SHA.to_owned()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
    }
}

fn payload(spec: ActionSpec) -> ProposalPayload {
    ProposalPayload {
        v: 1,
        title: "Deploy the website".into(),
        resolution: "Deploy exactly this commit".into(),
        effect: ProposalEffect::Action { spec },
        origin_order: None,
        origin_order_rev: None,
        matters: Vec::new(),
        supersedes: None,
    }
}

fn proposal_event(p: &ProposalPayload) -> NewEvent {
    NewEvent::new(
        committee(),
        Kind::Note,
        agent_addr("claude"),
        "Why: the docs moved.",
    )
    .with_meta(meta::PROPOSAL, p.value())
}

/// `claude` (alice's agent) opens a proposal.
async fn propose(server: &TestServer, p: &ProposalPayload) -> Event {
    json_of::<AppendResponse>(
        server.post_event(ALICE, &proposal_event(p)).await,
        StatusCode::OK,
    )
    .await
    .event
}

async fn resolve(
    server: &TestServer,
    token: &str,
    root: Seq,
    action: Value,
    revision: &EventId,
) -> reqwest::Response {
    send(
        server,
        token,
        Method::POST,
        &format!("/v1/committees/{}/proposals/{root}/resolve", committee()),
        Some(json!({"action": action, "expected_revision": revision})),
    )
    .await
}

async fn approve(server: &TestServer, token: &str, root: &Event) -> reqwest::Response {
    resolve(server, token, root.seq, json!("approve"), &root.id).await
}

async fn error_text(response: reqwest::Response, status: StatusCode) -> String {
    let got = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(got, status, "{body}");
    body
}

async fn get(server: &TestServer, seq: Seq) -> Event {
    server
        .running
        .hub
        .get(&committee(), seq)
        .await
        .unwrap()
        .unwrap()
}

/// The receipt `phase` from `from`, on the dispatch `root`, over HTTP as
/// alice (who acts for her agents).
fn receipt_event(
    root: &Event,
    from: &str,
    phase: BatchReceiptPhase,
    evidence: Option<&str>,
) -> NewEvent {
    let receipt =
        ActionReceipt::for_dispatch(root, phase, evidence.map(str::to_owned), None).unwrap();
    let mut status = StatusPayload::new(StatusState::Processing);
    status.phase = Some(format!("action {}", phase.wire()));
    NewEvent::new(committee(), Kind::Status, agent_addr(from), "")
        .with_id(ActionReceipt::event_id(&root.id, phase))
        .in_thread(root.seq)
        .with_meta(StatusPayload::META_KEY, json!(status))
        .with_meta(meta::ACTION_RECEIPT, receipt.value())
}

/// A proposal opened and approved by carol; its dispatch.
async fn dispatched(server: &TestServer) -> (Event, Event) {
    let root = propose(server, &payload(spec("deployer"))).await;
    let resolved: ResolveProposalResponse =
        json_of(approve(server, CAROL, &root).await, StatusCode::OK).await;
    let dispatch = get(server, resolved.dispatch_seq.unwrap()).await;
    (root, dispatch)
}

#[tokio::test]
async fn approving_an_action_writes_the_vote_and_one_derived_dispatch() {
    let server = server().await;
    let c = committee();
    let root = propose(&server, &payload(spec("deployer"))).await;

    // alice is a person with access, but enacts no rules here.
    let refused = error_text(approve(&server, ALICE, &root).await, StatusCode::FORBIDDEN).await;
    assert!(
        refused.contains("may not resolve a action proposal"),
        "{refused}"
    );

    let resolved: ResolveProposalResponse =
        json_of(approve(&server, CAROL, &root).await, StatusCode::OK).await;
    assert_eq!(resolved.proposal.state, ProposalState::Approved);
    let vote = get(&server, resolved.event_seq).await;
    assert_eq!(vote.thread, Some(root.seq));
    assert!(matches!(
        ProposalVote::of(&vote),
        Some(ProposalVote::Approved { .. })
    ));
    let dispatch = get(&server, resolved.dispatch_seq.unwrap()).await;
    // The person's approval restates exactly what was dispatched.
    assert!(vote.body.ends_with(&dispatch.body), "{}", vote.body);
    assert_eq!(dispatch.kind, Kind::Request);
    assert_eq!(dispatch.thread, None);
    assert_eq!(dispatch.from, person_addr("carol"));
    assert_eq!(dispatch.to, vec![agent_addr("deployer")]);
    assert_eq!(
        dispatch.id,
        ActionDispatchPayload::dispatch_id(&root.id, &root.id)
    );
    let payload = ActionDispatchPayload::of(&dispatch).unwrap();
    assert_eq!(dispatch.body, payload.spec.render_canonical());
    assert_eq!(
        (payload.proposal, &payload.authorized_by),
        (root.seq, &name("carol"))
    );
    let record = server
        .running
        .hub
        .proposal(&c, root.seq)
        .await
        .unwrap()
        .unwrap();
    assert!(ActionDispatchPayload::counts_for(&dispatch, &record).is_some());
    // Not held for triage: a person approved it.
    assert!(!senate_core::needs_triage(
        &dispatch,
        &server.running.hub.roster_now().people()
    ));

    // A second approval is a conflict; the sweep finds nothing to add.
    error_text(approve(&server, CAROL, &root).await, StatusCode::CONFLICT).await;
    let sweep = server
        .running
        .hub
        .sweep_actions(&c, Utc::now())
        .await
        .unwrap();
    assert_eq!(sweep.dispatched, 0);
    let requests = server
        .running
        .hub
        .read(&c, Seq::ZERO, 500)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| ActionDispatchPayload::of(e).is_some())
        .count();
    assert_eq!(requests, 1);
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn http_and_the_in_process_seam_resolve_through_one_path() {
    let server = server().await;
    let c = committee();
    let hub = &server.running.hub;
    let root = propose(&server, &payload(spec("deployer"))).await;
    let request = ResolveProposalRequest {
        action: senate_core::api::ProposalAction::Approve,
        expected_revision: root.id.clone(),
    };
    // The same rule refuses alice on the seam.
    let refused = hub
        .resolve_proposal(&name("alice"), &c, root.seq, request.clone())
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, HubError::Rejected(m) if m.contains("may not resolve")),
        "{refused:?}"
    );
    let resolved = hub
        .resolve_proposal(&name("carol"), &c, root.seq, request.clone())
        .await
        .unwrap();
    let dispatch = get(&server, resolved.dispatch_seq.unwrap()).await;
    assert_eq!(
        dispatch.id,
        ActionDispatchPayload::dispatch_id(&root.id, &root.id)
    );
    // And HTTP sees it resolved: 409, as for any other effect.
    error_text(approve(&server, CAROL, &root).await, StatusCode::CONFLICT).await;
    // The HTTP statuses are unchanged: 404 for no proposal, 400 for a bad
    // reason.
    error_text(
        resolve(&server, CAROL, Seq(9_999), json!("approve"), &root.id).await,
        StatusCode::NOT_FOUND,
    )
    .await;
    let other = propose(&server, &payload(spec("deployer"))).await;
    error_text(
        resolve(
            &server,
            CAROL,
            other.seq,
            json!({"reject": {"reason": "bad\u{1b}"}}),
            &other.id,
        )
        .await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    // A rejection writes no dispatch.
    let rejected: ResolveProposalResponse = json_of(
        resolve(
            &server,
            CAROL,
            other.seq,
            json!({"reject": {"reason": "not now"}}),
            &other.id,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(rejected.dispatch_seq, None);
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_seat_must_be_a_seated_primary_agent_at_open_revise_and_approval() {
    let server = server().await;
    let c = committee();
    // A person, an agent never seated, an alias.
    assert!(
        server
            .heartbeat(ALICE, "claude-deploy-0001")
            .await
            .status()
            .is_success()
    );
    let alias = server
        .request(Method::PUT, "/v1/aliases/claude-deploy-0001", ALICE)
        .json(&json!({"alias": "deploy", "committee": c}))
        .send()
        .await
        .unwrap();
    assert_eq!(alias.status(), StatusCode::OK);
    for (seat, why) in [
        ("alice", "is a person"),
        ("ghost", "not a seated agent's primary name"),
        ("deploy", "not a seated agent's primary name"),
    ] {
        let body = error_text(
            server
                .post_event(ALICE, &proposal_event(&payload(spec(seat))))
                .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert!(body.contains(why), "{seat}: {body}");
    }
    // A guest or a keyword never parses as a seat.
    let mut raw = payload(spec("deployer")).value();
    raw["effect"]["spec"]["seat"] = json!("guest::feishu/ou_1");
    let guest = NewEvent::new(c.clone(), Kind::Note, agent_addr("claude"), "x")
        .with_meta(meta::PROPOSAL, raw);
    error_text(
        server.post_event(ALICE, &guest).await,
        StatusCode::BAD_REQUEST,
    )
    .await;

    // Seated at open; gone before approval: refused, never re-bound.
    let root = propose(&server, &payload(spec("deployer"))).await;
    let gone = server
        .request(
            Method::PUT,
            &senate_core::api::committee_seat_path(&c),
            ALICE,
        )
        .json(&senate_core::api::SetCommitteeSeat {
            senator: path("deployer"),
            action: senate_core::CommitteeSeatAction::Unseat,
            id: EventId::new(),
            acted_by: None,
            duty: None,
            keep_alias: false,
        })
        .send()
        .await
        .unwrap();
    assert!(gone.status().is_success(), "{}", gone.text().await.unwrap());
    let body = error_text(approve(&server, CAROL, &root).await, StatusCode::CONFLICT).await;
    assert!(body.contains("not seated on refund-v2"), "{body}");
    // Nor can it be revised onto the gone seat.
    let revise = proposal_event(&payload(spec("deployer"))).in_thread(root.seq);
    error_text(
        server.post_event(ALICE, &revise).await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    // Revised onto a seated agent, it is approved.
    let revise = proposal_event(&payload(spec("claude"))).in_thread(root.seq);
    let revision =
        json_of::<AppendResponse>(server.post_event(ALICE, &revise).await, StatusCode::OK)
            .await
            .event;
    let resolved: ResolveProposalResponse = json_of(
        resolve(&server, CAROL, root.seq, json!("approve"), &revision.id).await,
        StatusCode::OK,
    )
    .await;
    let dispatch = get(&server, resolved.dispatch_seq.unwrap()).await;
    assert_eq!(dispatch.to, vec![agent_addr("claude")]);
    assert_eq!(
        dispatch.id,
        ActionDispatchPayload::dispatch_id(&root.id, &revision.id)
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_expired_action_is_refused_at_open_revise_and_approval() {
    let server = server().await;
    let mut past = spec("deployer");
    past.expires_at = Some(Utc::now() - Duration::seconds(1));
    let body = error_text(
        server
            .post_event(ALICE, &proposal_event(&payload(past.clone())))
            .await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(body.contains("expired"), "{body}");

    let mut soon = spec("deployer");
    soon.expires_at = Some(Utc::now() + Duration::milliseconds(1_500));
    let root = propose(&server, &payload(soon)).await;
    let revise = proposal_event(&payload(past)).in_thread(root.seq);
    error_text(
        server.post_event(ALICE, &revise).await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(1_600)).await;
    let body = error_text(approve(&server, CAROL, &root).await, StatusCode::CONFLICT).await;
    assert!(body.contains("expired"), "{body}");
    server.running.shutdown().await.unwrap();
}

fn order_spec() -> StandingOrderSpec {
    StandingOrderSpec {
        name: name("website-sync"),
        title: "Website sync".into(),
        prompt: "Sync the website and propose a deploy.".into(),
        scope: OrderScope::Advisory,
        schedule: Some(OrderSchedule {
            cron: "0 0 1 1 *".into(),
            tz: None,
            silent_when_green: false,
        }),
        intake: None,
        state: OrderState::Active,
    }
}

/// Run the order now and complete the run with `proposal` and `sha`.
async fn run_and_complete(server: &TestServer, proposal: Seq, sha: &str) {
    let c = committee();
    let run: RunOrderResponse = json_of(
        send(
            server,
            BOB,
            Method::POST,
            &format!("/v1/committees/{c}/orders/website-sync/run"),
            Some(json!({})),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    let _: CompleteOrderRunResponse = json_of(
        send(
            server,
            ALICE,
            Method::POST,
            &format!(
                "/v1/committees/{c}/orders/website-sync/runs/{}/complete",
                run.run_id
            ),
            Some(json!({
                "outcome": "finding",
                "summary": "proposed a deploy",
                "proposal_seq": proposal.0,
                "commit_sha": sha,
            })),
        )
        .await,
        StatusCode::OK,
    )
    .await;
}

#[tokio::test]
async fn an_order_proposed_action_needs_its_run_to_attest_the_commit() {
    let server = server().await;
    let order = ProposalPayload {
        v: 1,
        title: "Enact website-sync".into(),
        resolution: "Run website-sync".into(),
        effect: ProposalEffect::StandingOrder { spec: order_spec() },
        origin_order: None,
        origin_order_rev: None,
        matters: Vec::new(),
        supersedes: None,
    };
    let enact = propose(&server, &order).await;
    json_of::<ResolveProposalResponse>(approve(&server, CAROL, &enact).await, StatusCode::OK).await;

    let sha256 = "ab".repeat(32);
    let mut action = spec("deployer");
    action.commit_sha = Some(sha256.clone());
    let mut p = payload(action);
    p.origin_order = Some(name("website-sync"));
    p.origin_order_rev = Some(1);
    let root = propose(&server, &p).await;

    // No run has attested anything for it.
    let body = error_text(approve(&server, CAROL, &root).await, StatusCode::CONFLICT).await;
    assert!(body.contains("no completed run"), "{body}");
    // A run attests another commit (a full SHA-1 id).
    run_and_complete(&server, root.seq, SHA).await;
    let body = error_text(approve(&server, CAROL, &root).await, StatusCode::CONFLICT).await;
    assert!(body.contains(&format!("not {sha256}")), "{body}");
    // A run attests this commit, a full SHA-256 id, in upper case.
    run_and_complete(&server, root.seq, &sha256.to_uppercase()).await;
    let resolved: ResolveProposalResponse =
        json_of(approve(&server, CAROL, &root).await, StatusCode::OK).await;
    assert!(resolved.dispatch_seq.is_some());
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn clients_cannot_forge_a_dispatch_or_a_receipt() {
    let server = server().await;
    let c = committee();
    let (_, dispatch) = dispatched(&server).await;

    // A client's own dispatch: refused, whoever writes it.
    let payload = ActionDispatchPayload::of(&dispatch).unwrap();
    let mut forged = payload.event(c.clone()).with_id(EventId::new());
    forged.from = person_addr("carol");
    error_text(
        server.post_event(CAROL, &forged).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    let mut as_agent = payload.event(c.clone()).with_id(EventId::new());
    as_agent.from = agent_addr("claude");
    error_text(
        server.post_event(ALICE, &as_agent).await,
        StatusCode::FORBIDDEN,
    )
    .await;

    // Malformed.
    let malformed = NewEvent::new(c.clone(), Kind::Note, agent_addr("deployer"), "x")
        .in_thread(dispatch.seq)
        .with_meta(meta::ACTION_RECEIPT, json!({"phase": "done"}));
    error_text(
        server.post_event(ALICE, &malformed).await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    // A seat never reports "uncertain".
    let mut uncertain = receipt_event(&dispatch, "deployer", BatchReceiptPhase::Started, None);
    uncertain.meta[meta::ACTION_RECEIPT]["phase"] = json!("uncertain");
    error_text(
        server.post_event(ALICE, &uncertain).await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    // Not in a dispatch's thread.
    let plain = server
        .post_event(
            ALICE,
            &NewEvent::new(c.clone(), Kind::Request, agent_addr("claude"), "hi")
                .to(agent_addr("deployer")),
        )
        .await;
    let plain = json_of::<AppendResponse>(plain, StatusCode::OK).await.event;
    let mut elsewhere = receipt_event(&dispatch, "deployer", BatchReceiptPhase::Started, None);
    elsewhere.thread = Some(plain.seq);
    error_text(
        server.post_event(ALICE, &elsewhere).await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    // Another seat.
    let other = receipt_event(&dispatch, "claude", BatchReceiptPhase::Completed, None);
    error_text(
        server.post_event(ALICE, &other).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    // A person, writing as themselves.
    let person = receipt_event(&dispatch, "alice", BatchReceiptPhase::Completed, None);
    error_text(
        server.post_event(ALICE, &person).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    // The seat, on someone's behalf.
    let proxied = receipt_event(&dispatch, "deployer", BatchReceiptPhase::Completed, None)
        .on_behalf_of(person_addr("alice"));
    assert!(
        server
            .post_event(ALICE, &proxied)
            .await
            .status()
            .is_client_error()
    );
    // Naming another action.
    let mut wrong = receipt_event(&dispatch, "deployer", BatchReceiptPhase::Started, None);
    wrong.meta[meta::ACTION_RECEIPT]["action"] = json!("rollback");
    error_text(
        server.post_event(ALICE, &wrong).await,
        StatusCode::FORBIDDEN,
    )
    .await;

    // The seat itself: accepted, and a retry is stored once.
    let started = receipt_event(&dispatch, "deployer", BatchReceiptPhase::Started, None);
    let first: AppendResponse =
        json_of(server.post_event(ALICE, &started).await, StatusCode::OK).await;
    let again: AppendResponse =
        json_of(server.post_event(ALICE, &started).await, StatusCode::OK).await;
    assert!(!first.duplicate && again.duplicate);
    assert_eq!(first.event.seq, again.event.seq);
    server.running.shutdown().await.unwrap();
}

async fn by_id(server: &TestServer, id: &EventId) -> Option<Event> {
    server
        .running
        .hub
        .read(&committee(), Seq::ZERO, 1_000)
        .await
        .unwrap()
        .into_iter()
        .find(|e| &e.id == id)
}

fn outcome_points(log: &[Event], dispatch: &Event) -> Vec<Event> {
    let id = outcome_memory_id(&dispatch.id);
    log.iter().filter(|e| e.id == id).cloned().collect()
}

#[tokio::test]
async fn a_terminal_receipt_is_remembered_once_by_the_speakers_office() {
    let server = server().await;
    let c = committee();
    let (root, dispatch) = dispatched(&server).await;
    json_of::<AppendResponse>(
        server
            .post_event(
                ALICE,
                &receipt_event(&dispatch, "deployer", BatchReceiptPhase::Started, None),
            )
            .await,
        StatusCode::OK,
    )
    .await;
    let read = || async { server.running.hub.read(&c, Seq::ZERO, 500).await.unwrap() };
    // `started` is not an outcome.
    assert!(outcome_points(&read().await, &dispatch).is_empty());

    let done = receipt_event(
        &dispatch,
        "deployer",
        BatchReceiptPhase::Completed,
        Some("https://ci.example/run/7"),
    );
    let receipt = json_of::<AppendResponse>(server.post_event(ALICE, &done).await, StatusCode::OK)
        .await
        .event;
    let points = outcome_points(&read().await, &dispatch);
    assert_eq!(points.len(), 1);
    let point = &points[0];
    assert_eq!(
        (point.kind.clone(), &point.from),
        (Kind::Note, &Address::Speaker)
    );
    assert_eq!(point.thread, None);
    let Some(MemoryPayload::Point { refs, .. }) = MemoryPayload::of(point) else {
        panic!("no point: {point:?}");
    };
    assert_eq!(refs, vec![root.seq, dispatch.seq, receipt.seq]);
    assert!(point.body.chars().count() <= 200, "{}", point.body);
    for part in [
        "deploy-site",
        "[senator::deployer]",
        "completed",
        "0a6e8a10c0ff",
        "senate-website",
        "https://ci.example/run/7",
        "approved by carol",
    ] {
        assert!(point.body.contains(part), "{part}: {}", point.body);
    }

    // A retried receipt, a sweep: still one point.
    let again: AppendResponse =
        json_of(server.post_event(ALICE, &done).await, StatusCode::OK).await;
    assert!(again.duplicate);
    let sweep = server
        .running
        .hub
        .sweep_actions(&c, Utc::now())
        .await
        .unwrap();
    assert_eq!(sweep.remembered, 0);
    assert_eq!(outcome_points(&read().await, &dispatch).len(), 1);
    // An ordinary archive writes no point.
    let log = read().await;
    let points: Vec<_> = log
        .iter()
        .filter(|e| MemoryPayload::of(e).is_some() && e.from == Address::Speaker)
        .collect();
    assert_eq!(points.len(), 1);
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_sweep_writes_a_dispatch_a_crash_left_out_once() {
    let server = server().await;
    let c = committee();
    let hub = &server.running.hub;
    let vote_only = |root: &Event| {
        NewEvent::new(c.clone(), Kind::Note, person_addr("carol"), "approved")
            .in_thread(root.seq)
            .with_meta(
                meta::PROPOSAL_VOTE,
                ProposalVote::Approved {
                    by: name("carol"),
                    revision: root.id.clone(),
                }
                .value(),
            )
    };
    // The vote committed, then the server died before the dispatch.
    let root = propose(&server, &payload(spec("deployer"))).await;
    hub.append(vote_only(&root)).await.unwrap();
    let id = ActionDispatchPayload::dispatch_id(&root.id, &root.id);
    assert!(by_id(&server, &id).await.is_none());

    // One expired by the time the sweep runs; one whose seat left.
    let mut short = spec("deployer");
    short.expires_at = Some(Utc::now() + Duration::minutes(5));
    let expiring = propose(&server, &payload(short)).await;
    hub.append(vote_only(&expiring)).await.unwrap();
    let mut left = spec("claude");
    left.expires_at = None;
    let seatless = propose(&server, &payload(left)).await;
    hub.append(vote_only(&seatless)).await.unwrap();
    Hub::set_committee_seat(
        &**hub,
        &c,
        senate_core::CommitteeSeatChange {
            senator: path("claude"),
            action: senate_core::CommitteeSeatAction::Unseat,
            by: name("alice"),
        },
        EventId::new(),
        false,
    )
    .await
    .unwrap();

    let later = Utc::now() + Duration::minutes(10);
    let sweep = hub.sweep_actions(&c, later).await.unwrap();
    assert_eq!(sweep.dispatched, 1);
    let dispatch = by_id(&server, &id).await.unwrap();
    assert_eq!(dispatch.from, person_addr("carol"));
    assert_eq!(dispatch.to, vec![agent_addr("deployer")]);
    for other in [&expiring, &seatless] {
        let id = ActionDispatchPayload::dispatch_id(&other.id, &other.id);
        assert!(by_id(&server, &id).await.is_none());
    }
    // Again: nothing new.
    let sweep = hub.sweep_actions(&c, later).await.unwrap();
    assert_eq!(sweep.dispatched, 0);
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_watchdog_reports_a_started_action_with_no_outcome_once() {
    let server = server().await;
    let c = committee();
    let hub = &server.running.hub;
    let (_, dispatch) = dispatched(&server).await;
    let config = WatchdogConfig::default();
    // Nothing started yet: not this phase.
    let report = Watchdog::run_once(hub, &config, Utc::now() + Duration::hours(2))
        .await
        .unwrap();
    assert!(
        report
            .emitted
            .iter()
            .all(|e| e.phase != WatchdogPhase::ActionStartedSilent)
    );
    json_of::<AppendResponse>(
        server
            .post_event(
                ALICE,
                &receipt_event(&dispatch, "deployer", BatchReceiptPhase::Started, None),
            )
            .await,
        StatusCode::OK,
    )
    .await;
    // Too young.
    let report = Watchdog::run_once(hub, &config, Utc::now() + Duration::minutes(5))
        .await
        .unwrap();
    assert!(report.emitted.is_empty(), "{report:?}");
    let later = Utc::now() + Duration::hours(2);
    let report = Watchdog::run_once(hub, &config, later).await.unwrap();
    let stalls: Vec<_> = report
        .emitted
        .iter()
        .filter(|e| e.phase == WatchdogPhase::ActionStartedSilent)
        .collect();
    assert_eq!(stalls.len(), 1, "{report:?}");
    assert_eq!(stalls[0].root, dispatch.seq);
    assert_eq!(stalls[0].recipient, "senator::deployer");
    let note = get(&server, stalls[0].seq).await;
    assert_eq!(note.thread, Some(dispatch.seq));
    assert_eq!(
        WatchdogPayload::of(&note).unwrap().phase,
        WatchdogPhase::ActionStartedSilent
    );
    assert!(note.to.contains(&person_addr("carol")));
    // Once.
    let report = Watchdog::run_once(hub, &config, later + Duration::hours(1))
        .await
        .unwrap();
    assert!(
        report
            .emitted
            .iter()
            .all(|e| e.phase != WatchdogPhase::ActionStartedSilent),
        "{report:?}"
    );
    // A completed action is never reported.
    let (_, finished) = dispatched(&server).await;
    for phase in [BatchReceiptPhase::Started, BatchReceiptPhase::Completed] {
        json_of::<AppendResponse>(
            server
                .post_event(ALICE, &receipt_event(&finished, "deployer", phase, None))
                .await,
            StatusCode::OK,
        )
        .await;
    }
    let report = Watchdog::run_once(hub, &config, later + Duration::hours(3))
        .await
        .unwrap();
    assert!(
        report.emitted.iter().all(|e| e.root != finished.seq),
        "{report:?}"
    );
    let _ = c;
    server.running.shutdown().await.unwrap();
}
