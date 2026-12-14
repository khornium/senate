//! Proposals v1, agendas and standing orders over HTTP: who may resolve
//! what, revision pinning, the reserved keys, the intake protocol and its
//! pending pool, runs, claims and completions.
#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::Arc;

use common::{ALICE, BOB, CAROL, TestServer, agent_addr, committee, name, person_addr};
use reqwest::{Method, StatusCode};
use senate_core::api::{
    AppendResponse, ClaimOrderRunResponse, CompleteOrderRunResponse, OrderIntakeReceipt,
    OrderTokenResponse, OrdersPage, PendingMattersPage, ProposalDetail, ProposalsPage,
    ResolveProposalResponse, RunOrderResponse,
};
use senate_core::{
    AgendaRecord, AgendaSpec, AgendaState, Brief, CommitteeId, Event, EventId, Hub, Kind, Locale,
    NewEvent, OrderIntake, OrderRunPayload, OrderSchedule, OrderScope, OrderState, Principal,
    ProposalEffect, ProposalPayload, ProposalState, Seq, StandingOrderSpec, meta,
    roster::PrincipalKind,
};
use senate_log::MemoryStore;
use senate_server::TokenConfig;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const SVC: &str = "svc-dev-token";

/// carol owns the Senate; alice and bob are people; svc is a service.
async fn server() -> TestServer {
    TestServer::start_configured(Arc::new(MemoryStore::new()), |config| {
        config.locale = Locale::En;
        config.owners = vec![name("carol")];
        let mut svc = Principal::new(name("svc"));
        svc.kind = PrincipalKind::Service;
        config.roster.principals.push(svc);
        config
            .tokens
            .push(TokenConfig::with_token(name("svc"), SVC));
    })
    .await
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

fn payload(title: &str, effect: ProposalEffect) -> ProposalPayload {
    ProposalPayload {
        v: 1,
        title: title.into(),
        resolution: format!("We {title}"),
        effect,
        origin_order: None,
        origin_order_rev: None,
        matters: Vec::new(),
        supersedes: None,
    }
}

/// `claude` (alice's agent) opens a proposal.
async fn propose(server: &TestServer, c: &CommitteeId, p: &ProposalPayload, body: &str) -> Event {
    let event = NewEvent::new(c.clone(), Kind::Note, agent_addr("claude"), body)
        .with_meta(meta::PROPOSAL, p.value());
    json_of::<AppendResponse>(server.post_event(ALICE, &event).await, StatusCode::OK)
        .await
        .event
}

async fn resolve(
    server: &TestServer,
    token: &str,
    c: &CommitteeId,
    root: Seq,
    action: Value,
    revision: &EventId,
) -> reqwest::Response {
    send(
        server,
        token,
        Method::POST,
        &format!("/v1/committees/{c}/proposals/{root}/resolve"),
        Some(json!({"action": action, "expected_revision": revision})),
    )
    .await
}

async fn brief(server: &TestServer, c: &CommitteeId) -> Brief {
    server.running.hub.brief(c).await.unwrap()
}

fn order_spec(
    name_: &str,
    schedule: Option<OrderSchedule>,
    intake: Option<OrderIntake>,
) -> StandingOrderSpec {
    StandingOrderSpec {
        name: name(name_),
        title: format!("Order {name_}"),
        prompt: "Look at what came in and say what needs doing.".into(),
        scope: OrderScope::Advisory,
        schedule,
        intake,
        state: OrderState::Active,
    }
}

/// A schedule that is never due in a test.
fn far_schedule() -> Option<OrderSchedule> {
    Some(OrderSchedule {
        cron: "0 0 1 1 *".into(),
        tz: None,
        silent_when_green: false,
    })
}

/// Enact `spec` on `c` through a proposal carol approves.
async fn enact(server: &TestServer, c: &CommitteeId, spec: StandingOrderSpec) -> Seq {
    let p = payload(
        &format!("Enact {}", spec.name),
        ProposalEffect::StandingOrder { spec },
    );
    let root = propose(server, c, &p, "Why this order").await;
    json_of::<ResolveProposalResponse>(
        resolve(server, CAROL, c, root.seq, json!("approve"), &root.id).await,
        StatusCode::OK,
    )
    .await;
    root.seq
}

async fn issue_token(server: &TestServer, c: &CommitteeId, order: &str) -> String {
    let issued: OrderTokenResponse = json_of(
        send(
            server,
            CAROL,
            Method::POST,
            &format!("/v1/committees/{c}/orders/{order}/tokens"),
            Some(json!({"action": "issue", "label": "ci"})),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    issued.token.unwrap()
}

async fn deliver(
    server: &TestServer,
    token: &str,
    c: &CommitteeId,
    order: &str,
    body: Value,
) -> reqwest::Response {
    server
        .client
        .post(server.url(&format!("/v1/committees/{c}/orders/{order}/intake")))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_decision_proposal_is_revised_then_approved_by_a_person_at_one_revision() {
    let server = server().await;
    let c = committee();
    server.heartbeat(ALICE, "claude").await;

    let long = "x".repeat(senate_core::MAX_PROPOSAL_BODY_BYTES);
    let root = propose(
        &server,
        &c,
        &payload("adopt X", ProposalEffect::Decision),
        &long,
    )
    .await;
    assert!(root.meta[meta::PROPOSAL].is_object());

    // Over 128 KiB: refused. A malformed object: refused.
    let too_long = NewEvent::new(
        c.clone(),
        Kind::Note,
        agent_addr("claude"),
        format!("{long}x"),
    )
    .with_meta(
        meta::PROPOSAL,
        payload("big", ProposalEffect::Decision).value(),
    );
    assert_eq!(
        server.post_event(ALICE, &too_long).await.status(),
        StatusCode::BAD_REQUEST
    );
    let malformed = NewEvent::new(c.clone(), Kind::Note, agent_addr("claude"), "b")
        .with_meta(meta::PROPOSAL, json!({"v": 1, "title": "t"}));
    assert_eq!(
        server.post_event(ALICE, &malformed).await.status(),
        StatusCode::BAD_REQUEST
    );

    // The opener revises it; the brief lists it open.
    let revision = NewEvent::new(c.clone(), Kind::Note, agent_addr("claude"), "v2")
        .in_thread(root.seq)
        .with_meta(
            meta::PROPOSAL,
            payload("adopt Y", ProposalEffect::Decision).value(),
        );
    let revision =
        json_of::<AppendResponse>(server.post_event(ALICE, &revision).await, StatusCode::OK)
            .await
            .event;
    let b = brief(&server, &c).await;
    assert_eq!(b.open_proposals, 1);
    assert_eq!(b.proposals[0].title, "adopt Y");
    assert!(
        b.to_markdown(Locale::En, 8_000)
            .contains("Open proposals (1)")
    );

    // Not a person: a service is refused, as is a stale revision.
    assert_eq!(
        resolve(&server, SVC, &c, root.seq, json!("approve"), &revision.id)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let stale = resolve(&server, BOB, &c, root.seq, json!("approve"), &root.id).await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert!(
        stale
            .text()
            .await
            .unwrap()
            .contains(&revision.id.to_string())
    );

    // A forged vote over the raw events API is refused.
    let forged = NewEvent::new(c.clone(), Kind::Note, person_addr("bob"), "ok")
        .in_thread(root.seq)
        .with_meta(
            meta::PROPOSAL_VOTE,
            json!({"vote": "approved", "by": "bob", "revision": revision.id}),
        );
    assert_eq!(
        server.post_event(BOB, &forged).await.status(),
        StatusCode::FORBIDDEN
    );

    let resolved: ResolveProposalResponse = json_of(
        resolve(&server, BOB, &c, root.seq, json!("approve"), &revision.id).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(resolved.proposal.state, ProposalState::Approved);
    let decision = server
        .running
        .hub
        .get(&c, resolved.event_seq)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(decision.kind, Kind::Decision);
    assert_eq!(decision.thread, Some(root.seq));
    assert_eq!(
        decision.body,
        format!("We adopt Y (proposal #{})", root.seq)
    );
    let b = brief(&server, &c).await;
    assert_eq!(b.decisions.last().unwrap().body, decision.body);
    assert_eq!(b.open_proposals, 0);

    // Terminal: no more revisions, no second resolution.
    let late = NewEvent::new(c.clone(), Kind::Note, agent_addr("claude"), "v3")
        .in_thread(root.seq)
        .with_meta(
            meta::PROPOSAL,
            payload("adopt Z", ProposalEffect::Decision).value(),
        );
    assert_eq!(
        server.post_event(ALICE, &late).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        resolve(&server, BOB, &c, root.seq, json!("approve"), &revision.id)
            .await
            .status(),
        StatusCode::CONFLICT
    );

    let page: ProposalsPage = json_of(
        send(
            &server,
            BOB,
            Method::GET,
            &format!("/v1/committees/{c}/proposals?state=all"),
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(page.proposals.len(), 1);
    let detail: ProposalDetail = json_of(
        send(
            &server,
            BOB,
            Method::GET,
            &format!("/v1/committees/{c}/proposals/{}", root.seq),
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!((detail.revision_count, detail.body.as_str()), (2, "v2"));
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_the_opener_the_chair_or_a_person_revises() {
    let server = server().await;
    let c = committee();
    server.heartbeat(ALICE, "claude").await;
    server.heartbeat(BOB, "codex").await;
    let root = propose(
        &server,
        &c,
        &payload("adopt X", ProposalEffect::Decision),
        "b",
    )
    .await;
    // codex is neither the opener nor (claude seated first) the chair.
    let other = NewEvent::new(c.clone(), Kind::Note, agent_addr("codex"), "mine")
        .in_thread(root.seq)
        .with_meta(
            meta::PROPOSAL,
            payload("take over", ProposalEffect::Decision).value(),
        );
    assert_eq!(
        server.post_event(BOB, &other).await.status(),
        StatusCode::FORBIDDEN
    );
    let by_person = NewEvent::new(c.clone(), Kind::Note, person_addr("bob"), "edit")
        .in_thread(root.seq)
        .with_meta(
            meta::PROPOSAL,
            payload("adopt X'", ProposalEffect::Decision).value(),
        );
    assert_eq!(
        server.post_event(BOB, &by_person).await.status(),
        StatusCode::OK
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn agendas_are_set_by_who_governs_and_show_in_the_brief() {
    let server = server().await;
    let c = committee();
    let put = |token: &'static str, title: &'static str| {
        send(
            &server,
            token,
            Method::PUT,
            "/v1/committees/refund-v2/agendas/q1-launch",
            Some(json!({"title": title, "body": "Ship the refund flow.\n\nDetails."})),
        )
    };
    assert_eq!(put(ALICE, "Q1").await.status(), StatusCode::FORBIDDEN);
    assert_eq!(put(SVC, "Q1").await.status(), StatusCode::FORBIDDEN);
    let record: AgendaRecord = json_of(put(CAROL, "Q1 launch").await, StatusCode::OK).await;
    assert_eq!(record.updated_by, name("carol"));

    // Raw agenda keys are the server's.
    let forged = NewEvent::new(c.clone(), Kind::Note, person_addr("alice"), "x")
        .with_meta(meta::AGENDA, record.value());
    assert_eq!(
        server.post_event(ALICE, &forged).await.status(),
        StatusCode::FORBIDDEN
    );

    // Through a proposal, too; on `office` only the Senate owner enacts it.
    server.heartbeat(ALICE, "claude").await;
    let office = CommitteeId::new("office").unwrap();
    let spec = AgendaSpec {
        name: name("ops"),
        title: "Ops review".into(),
        state: AgendaState::Active,
        body: String::new(),
    };
    let root = propose(
        &server,
        &office,
        &payload("set ops", ProposalEffect::Agenda { spec }),
        "",
    )
    .await;
    assert_eq!(
        resolve(&server, BOB, &office, root.seq, json!("approve"), &root.id)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    json_of::<ResolveProposalResponse>(
        resolve(
            &server,
            CAROL,
            &office,
            root.seq,
            json!("approve"),
            &root.id,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    let b = brief(&server, &office).await;
    assert_eq!(b.agendas[0].title, "Ops review");

    let b = brief(&server, &c).await;
    assert_eq!(b.agendas[0].summary, "Ship the refund flow.");
    let md = b.to_markdown(Locale::Zh, 8_000);
    assert!(md.contains("## 议程"), "{md}");
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn services_may_not_write_requests() {
    let server = server().await;
    let c = committee();
    let request = NewEvent::new(c.clone(), Kind::Request, person_addr("svc"), "do it")
        .to(person_addr("alice"));
    assert_eq!(
        server.post_event(SVC, &request).await.status(),
        StatusCode::FORBIDDEN
    );
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn backlog_intake_queues_and_a_person_runs_it_now() {
    let server = server().await;
    let c = committee();
    server.heartbeat(ALICE, "claude").await;
    let intake = OrderIntake {
        dispatch: senate_core::IntakeDispatch::OnSchedule,
        batch_limit: 2,
        max_pending: 2,
    };
    // Alice may not enact a standing order; carol may.
    let p = payload(
        "enact sync",
        ProposalEffect::StandingOrder {
            spec: order_spec("sync", far_schedule(), Some(intake)),
        },
    );
    let root = propose(&server, &c, &p, "").await;
    assert_eq!(
        resolve(&server, ALICE, &c, root.seq, json!("approve"), &root.id)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    json_of::<ResolveProposalResponse>(
        resolve(&server, CAROL, &c, root.seq, json!("approve"), &root.id).await,
        StatusCode::OK,
    )
    .await;
    let b = brief(&server, &c).await;
    assert_eq!(b.orders[0].revision, 1);

    let token = issue_token(&server, &c, "sync").await;
    assert!(token.starts_with("so1."));
    // The capability is good for intake alone; a person's token is not.
    assert_eq!(
        send(
            &server,
            &token,
            Method::GET,
            &format!("/v1/committees/{c}/orders"),
            None
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        deliver(&server, ALICE, &c, "sync", json!({"id": "a", "body": "x"}))
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let head = server.running.hub.head(&c).await.unwrap();
    let first: OrderIntakeReceipt = json_of(
        deliver(
            &server,
            &token,
            &c,
            "sync",
            json!({"id": "d1", "matter": "page-a", "body": "stale"}),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    assert!(first.queued && first.run_seq.is_none());
    // Backlog mode writes nothing until a tick or a person runs it.
    assert_eq!(server.running.hub.head(&c).await.unwrap(), head);
    let retry: OrderIntakeReceipt = json_of(
        deliver(
            &server,
            &token,
            &c,
            "sync",
            json!({"id": "d1", "matter": "page-a", "body": "stale"}),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert!(retry.duplicate);
    assert_eq!(
        deliver(
            &server,
            &token,
            &c,
            "sync",
            json!({"id": "d1", "matter": "page-a", "body": "other"})
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    json_of::<OrderIntakeReceipt>(
        deliver(
            &server,
            &token,
            &c,
            "sync",
            json!({"id": "d2", "matter": "page-b", "body": "b"}),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    // Full: a new matter waits; the same matter updates in place.
    let full = deliver(
        &server,
        &token,
        &c,
        "sync",
        json!({"id": "d3", "matter": "page-c", "body": "c"}),
    )
    .await;
    assert_eq!(full.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(full.headers().contains_key("retry-after"));
    json_of::<OrderIntakeReceipt>(
        deliver(
            &server,
            &token,
            &c,
            "sync",
            json!({"id": "d4", "matter": "page-a", "body": "fresh"}),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    let pending: PendingMattersPage = json_of(
        send(
            &server,
            BOB,
            Method::GET,
            &format!("/v1/committees/{c}/orders/sync/matters"),
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(pending.matters.len(), 2);

    // A person runs it now: one request to the chair, with the matters
    // and the order's provenance; not held for triage.
    let run: RunOrderResponse = json_of(
        send(
            &server,
            BOB,
            Method::POST,
            &format!("/v1/committees/{c}/orders/sync/run"),
            Some(json!({})),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(run.matters.len(), 2);
    let event = server
        .running
        .hub
        .get(&c, run.run_seq)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.kind, Kind::Request);
    assert_eq!(event.from.to_string(), "trigger::sync");
    assert!(event.body.contains("fresh"));
    let Some(OrderRunPayload::Dispatched(dispatch)) = OrderRunPayload::of(&event) else {
        panic!("no dispatch on {event:?}");
    };
    assert_eq!((dispatch.order_rev, dispatch.proposal), (1, root.seq));
    assert!(!senate_core::needs_triage(
        &event,
        &server.running.hub.roster_now().people()
    ));
    // One run at a time.
    assert_eq!(
        send(
            &server,
            BOB,
            Method::POST,
            &format!("/v1/committees/{c}/orders/sync/run"),
            Some(json!({}))
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    let done: CompleteOrderRunResponse = json_of(
        send(
            &server,
            ALICE,
            Method::POST,
            &format!(
                "/v1/committees/{c}/orders/sync/runs/{}/complete",
                run.run_id
            ),
            Some(json!({"outcome": "finding", "summary": "two pages are stale"})),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(done.pending, 0);
    assert!(done.note_seq.is_some() && done.follow_up_seq.is_none());

    let orders: OrdersPage = json_of(
        send(
            &server,
            BOB,
            Method::GET,
            &format!("/v1/committees/{c}/orders"),
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(orders.orders[0].pending, 0);
    assert!(orders.orders[0].active_run.is_none());
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn immediate_intake_runs_once_and_follows_up_with_what_arrived_meanwhile() {
    let server = server().await;
    let c = committee();
    server.heartbeat(ALICE, "claude").await;
    enact(
        &server,
        &c,
        order_spec("triage", None, Some(OrderIntake::default())),
    )
    .await;
    let token = issue_token(&server, &c, "triage").await;

    let first: OrderIntakeReceipt = json_of(
        deliver(
            &server,
            &token,
            &c,
            "triage",
            json!({"id": "i1", "body": "one"}),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    let run_seq = first.run_seq.unwrap();
    let second: OrderIntakeReceipt = json_of(
        deliver(
            &server,
            &token,
            &c,
            "triage",
            json!({"id": "i2", "body": "two"}),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    assert!(second.run_seq.is_none());
    let run = server.running.hub.get(&c, run_seq).await.unwrap().unwrap();
    let done: CompleteOrderRunResponse = json_of(
        send(
            &server,
            ALICE,
            Method::POST,
            &format!("/v1/committees/{c}/orders/triage/runs/{}/complete", run.id),
            Some(json!({"outcome": "clear"})),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(done.pending, 1);
    let follow_up = server
        .running
        .hub
        .get(&c, done.follow_up_seq.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(follow_up.body.contains("two") && !follow_up.body.contains("> one"));

    // Over the rate: 429 with Retry-After.
    let mut limited = None;
    for _ in 0..senate_core::standing_order::INTAKE_RATE_PER_MINUTE {
        let r = deliver(
            &server,
            &token,
            &c,
            "triage",
            json!({"id": "i2", "body": "two"}),
        )
        .await;
        if r.status() == StatusCode::TOO_MANY_REQUESTS {
            limited = Some(r);
            break;
        }
    }
    let limited = limited.expect("the grant is rate limited");
    assert!(limited.headers().contains_key("retry-after"));
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejections_of_an_orders_proposals_feed_its_next_run() {
    let server = server().await;
    let c = committee();
    server.heartbeat(ALICE, "claude").await;
    enact(&server, &c, order_spec("audit", far_schedule(), None)).await;
    let mut p = payload("rewrite everything", ProposalEffect::Decision);
    p.origin_order = Some(name("audit"));
    p.origin_order_rev = Some(1);
    let root = propose(&server, &c, &p, "").await;
    json_of::<ResolveProposalResponse>(
        resolve(
            &server,
            BOB,
            &c,
            root.seq,
            json!({"reject": {"reason": "too broad; one module at a time"}}),
            &root.id,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    let orders: OrdersPage = json_of(
        send(
            &server,
            BOB,
            Method::GET,
            &format!("/v1/committees/{c}/orders"),
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(orders.orders[0].rejections[0].proposal_seq, root.seq);
    let run: RunOrderResponse = json_of(
        send(
            &server,
            BOB,
            Method::POST,
            &format!("/v1/committees/{c}/orders/audit/run"),
            Some(json!({})),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    let event = server
        .running
        .hub
        .get(&c, run.run_seq)
        .await
        .unwrap()
        .unwrap();
    assert!(
        event.body.contains("one module at a time"),
        "{}",
        event.body
    );

    // Paused and revoked by whoever governs; revoked is final.
    let state = |token: &'static str, change: &'static str| {
        send(
            &server,
            token,
            Method::PUT,
            "/v1/committees/refund-v2/orders/audit/state",
            Some(json!({"change": change})),
        )
    };
    assert_eq!(state(BOB, "pause").await.status(), StatusCode::FORBIDDEN);
    assert_eq!(state(CAROL, "revoke").await.status(), StatusCode::OK);
    assert_eq!(state(CAROL, "resume").await.status(), StatusCode::CONFLICT);
    assert!(brief(&server, &c).await.orders.is_empty());
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_worktree_run_is_claimed_once_by_its_machine() {
    let server = server().await;
    let c = committee();
    server.heartbeat(ALICE, "claude").await;
    let mut spec = order_spec("fix", far_schedule(), None);
    spec.scope = OrderScope::Worktree {
        machine: name("mbp"),
        repo: "senate".into(),
    };
    enact(&server, &c, spec).await;
    let run: RunOrderResponse = json_of(
        send(
            &server,
            BOB,
            Method::POST,
            &format!("/v1/committees/{c}/orders/fix/run"),
            Some(json!({})),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    let event = server
        .running
        .hub
        .get(&c, run.run_seq)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.kind, Kind::Note);

    let claim = |machine: &'static str| {
        send(
            &server,
            BOB,
            Method::POST,
            "/v1/orders/runs/claim",
            Some(json!({"machine": machine})),
        )
    };
    let none: ClaimOrderRunResponse = json_of(claim("other").await, StatusCode::OK).await;
    assert!(none.run.is_none());
    let claimed: ClaimOrderRunResponse = json_of(claim("mbp").await, StatusCode::OK).await;
    let claimed = claimed.run.unwrap();
    assert_eq!((claimed.run_seq, claimed.order_rev), (run.run_seq, 1));
    let again: ClaimOrderRunResponse = json_of(claim("mbp").await, StatusCode::OK).await;
    assert!(again.run.is_none());

    let path = format!("/v1/committees/{c}/orders/fix/runs/{}/complete", run.run_id);
    let complete = |token: &'static str| {
        send(
            &server,
            token,
            Method::POST,
            &path,
            Some(json!({"outcome": "clear", "commit_sha": "abc1234"})),
        )
    };
    assert_eq!(complete(ALICE).await.status(), StatusCode::FORBIDDEN);
    json_of::<CompleteOrderRunResponse>(complete(BOB).await, StatusCode::OK).await;
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_backlog_tick_with_nothing_pending_writes_nothing() {
    let server = server().await;
    let c = committee();
    server.heartbeat(ALICE, "claude").await;
    let intake = OrderIntake {
        dispatch: senate_core::IntakeDispatch::OnSchedule,
        ..OrderIntake::default()
    };
    enact(
        &server,
        &c,
        order_spec("nightly", far_schedule(), Some(intake)),
    )
    .await;
    let schedule = far_schedule().unwrap();
    let now = chrono::Utc::now();
    server.running.tick_standing_orders(now).await;

    // Due, but the pool is empty: no event, no tokens.
    let due = schedule.next_after(now).unwrap();
    let head = server.running.hub.head(&c).await.unwrap();
    server
        .running
        .tick_standing_orders(due + chrono::TimeDelta::minutes(1))
        .await;
    assert_eq!(server.running.hub.head(&c).await.unwrap(), head);

    // With a matter pending, the next tick runs the backlog.
    let token = issue_token(&server, &c, "nightly").await;
    json_of::<OrderIntakeReceipt>(
        deliver(
            &server,
            &token,
            &c,
            "nightly",
            json!({"id": "n1", "body": "check"}),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(server.running.hub.head(&c).await.unwrap(), head);
    let next = schedule
        .next_after(due + chrono::TimeDelta::minutes(1))
        .unwrap();
    server
        .running
        .tick_standing_orders(next + chrono::TimeDelta::minutes(1))
        .await;
    let run = server
        .running
        .hub
        .get(&c, Seq(head.0 + 1))
        .await
        .unwrap()
        .unwrap();
    let Some(OrderRunPayload::Dispatched(dispatch)) = OrderRunPayload::of(&run) else {
        panic!("no run: {run:?}");
    };
    assert!(matches!(
        dispatch.trigger,
        senate_core::RunTrigger::Schedule { .. }
    ));
    assert_eq!(dispatch.matters, ["n1"]);
    server.running.shutdown().await.unwrap();
}
