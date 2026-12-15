//! An A2A senator end to end: a real Senate server over a memory log, a
//! scripted A2A v1.0 agent served by axum, and the loop between them.

#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use senate_a2a::protocol::AgentCard;
use senate_a2a::{
    A2aClient, A2aRequestCustomizer, A2aSenator, Attribution, HttpSenate, OutboundRequest, Purpose,
    SeatConfig, StaticHeaders, Target, ThreadKey,
};
use senate_core::api::{AppendResponse, EventsPage, PresencePage};
use senate_core::{
    Address, CommitteeId, Event, Kind, Name, NewEvent, PresenceState, Principal, RosterConfig,
    SenatorName, Seq, StatusPayload, StatusState,
};
use senate_log::MemoryStore;
use senate_server::{Running, Server, ServerConfig, TokenConfig};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const ALICE: &str = "alice-token";
const BOB: &str = "bob-token";
const WAIT: Duration = Duration::from_secs(10);

fn name(s: &str) -> Name {
    Name::new(s).unwrap()
}

fn senator(s: &str) -> SenatorName {
    s.parse().unwrap()
}

fn committee() -> CommitteeId {
    CommitteeId::new("refund-v2").unwrap()
}

fn bob() -> Address {
    Address::senator(&senator("bob"))
}

fn agent() -> Address {
    Address::senator(&senator("a2a-echo"))
}

// ---------------------------------------------------------------------------
// The scripted A2A agent.

#[derive(Debug, Clone)]
struct Call {
    method: String,
    headers: HeaderMap,
    message: Value,
}

#[derive(Default)]
struct Script {
    calls: Vec<Call>,
    /// task id → (context id, state)
    tasks: BTreeMap<String, (String, &'static str)>,
    /// Server-issued context IDs; any client-invented contextId is rejected
    /// (matching Basis v0.27.5).
    contexts: BTreeSet<String>,
    next: u32,
    next_ctx: u32,
}

#[derive(Clone)]
struct Mock {
    streaming: bool,
    script: Arc<Mutex<Script>>,
}

impl Mock {
    fn calls(&self) -> Vec<Call> {
        self.script.lock().unwrap().calls.clone()
    }

    fn sends(&self) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|c| c.method.starts_with("Send"))
            .collect()
    }
}

fn card(streaming: bool) -> Value {
    json!({
        "name": "Echo",
        "description": "Echoes what it is told\nand asks names",
        "version": "1.0.0",
        "supportedInterfaces": [
            {"url": "/rpc", "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}
        ],
        "capabilities": {"streaming": streaming},
        "skills": [
            {"id": "echo", "name": "Echo", "description": "repeats", "tags": ["test"]},
            {"id": "greet", "name": "Greeting", "description": "greets"}
        ]
    })
}

fn status(state: &str, text: Option<&str>) -> Value {
    match text {
        Some(text) => json!({
            "state": state,
            "message": {"messageId": "s", "role": "ROLE_AGENT", "parts": [{"text": text}]}
        }),
        None => json!({"state": state}),
    }
}

fn task(id: &str, context: &str, state: Value, artifacts: Value) -> Value {
    json!({"id": id, "contextId": context, "status": state, "artifacts": artifacts})
}

fn artifact(id: &str, text: &str) -> Value {
    json!({"artifactId": id, "parts": [{"text": text}]})
}

/// What the agent does with one message: the events it streams, the last
/// of which is the task as `SendMessage` returns it.
enum Plan {
    Done(Vec<Value>),
    /// `SendMessage` answers a direct message, with no task.
    Direct(String),
    /// Server rejected the request with a JSON-RPC error.
    Error(i64, String),
}

fn plan(script: &mut Script, message: &Value) -> Plan {
    let text = message["parts"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let context = match message.get("contextId").and_then(Value::as_str) {
        Some(existing) => {
            if !script.contexts.contains(existing) {
                return Plan::Error(-32602, format!("unknown contextId: {existing}"));
            }
            existing.to_owned()
        }
        None => {
            script.next_ctx += 1;
            let issued = format!("srv-ctx-{}", script.next_ctx);
            script.contexts.insert(issued.clone());
            issued
        }
    };
    if let Some(task_id) = message["taskId"].as_str() {
        let (ctx, state) = script.tasks.get(task_id).cloned().unwrap();
        assert_eq!(
            state, "TASK_STATE_INPUT_REQUIRED",
            "continued a settled task"
        );
        assert_eq!(ctx, context, "the same conversation");
        script
            .tasks
            .insert(task_id.into(), (ctx.clone(), "TASK_STATE_COMPLETED"));
        let greeting = artifact("greeting", &format!("Hello, {text}"));
        return Plan::Done(vec![
            json!({"artifactUpdate": {"taskId": task_id, "contextId": ctx, "artifact": greeting}}),
            json!({"task": task(
                task_id,
                &ctx,
                status("TASK_STATE_COMPLETED", None),
                json!([greeting]),
            )}),
        ]);
    }
    if text.contains("direct") {
        return Plan::Direct(format!("direct: {text}"));
    }
    script.next += 1;
    let id = format!("task-{}", script.next);
    let (state, text_out, artifacts): (&'static str, Option<String>, Value) =
        if text.contains("ask me") {
            (
                "TASK_STATE_INPUT_REQUIRED",
                Some("What is your name?".into()),
                json!([]),
            )
        } else if text.contains("fail") {
            ("TASK_STATE_FAILED", Some("boom".into()), json!([]))
        } else if text.contains("cancel") {
            ("canceled", None, json!([]))
        } else if text.contains("slow") {
            ("TASK_STATE_WORKING", Some("still going".into()), json!([]))
        } else {
            (
                "TASK_STATE_COMPLETED",
                None,
                json!([artifact("echo", &format!("echo: {text}"))]),
            )
        };
    script.tasks.insert(id.clone(), (context.clone(), state));
    let mut events = vec![
        json!({"task": task(&id, &context, status("TASK_STATE_SUBMITTED", None), json!([]))}),
        json!({"statusUpdate": {"taskId": id, "contextId": context, "status": status("TASK_STATE_WORKING", Some("thinking"))}}),
    ];
    if state == "TASK_STATE_COMPLETED" {
        // Streamed in two chunks of one artifact.
        events.push(json!({"artifactUpdate": {"taskId": id, "contextId": context, "artifact": artifact("echo", "echo:")}}));
        events.push(json!({"artifactUpdate": {"taskId": id, "contextId": context, "artifact": artifact("echo", &text), "append": true, "lastChunk": true}}));
    }
    events
        .push(json!({"task": task(&id, &context, status(state, text_out.as_deref()), artifacts)}));
    Plan::Done(events)
}

/// The events of a stream: a snapshot's settled state comes as a status
/// update, so the streamed artifact chunks are what the answer is made of.
fn streamed(mut events: Vec<Value>) -> Vec<Value> {
    if let Some(last) = events.pop() {
        let task = &last["task"];
        events.push(json!({"statusUpdate": {
            "taskId": task["id"], "contextId": task["contextId"], "status": task["status"]
        }}));
    }
    events
}

async fn rpc(State(mock): State<Mock>, headers: HeaderMap, body: String) -> Response {
    let request: Value = serde_json::from_str(&body).unwrap();
    let method = request["method"].as_str().unwrap().to_owned();
    let id = request["id"].clone();
    let params = request["params"].clone();
    let mut script = mock.script.lock().unwrap();
    script.calls.push(Call {
        method: method.clone(),
        headers: headers.clone(),
        message: params["message"].clone(),
    });
    let reply = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
    let rpc_err = |code: i64, message: String| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}});
    match method.as_str() {
        "SendMessage" => match plan(&mut script, &params["message"]) {
            Plan::Direct(text) => axum::Json(reply(json!({"message": {
                "messageId": "r", "role": "ROLE_AGENT", "parts": [{"text": text}]
            }})))
            .into_response(),
            Plan::Done(events) => axum::Json(reply(events.last().unwrap().clone())).into_response(),
            Plan::Error(code, msg) => axum::Json(rpc_err(code, msg)).into_response(),
        },
        "SendStreamingMessage" => match plan(&mut script, &params["message"]) {
            Plan::Done(events) => {
                let body: String = streamed(events)
                    .into_iter()
                    // The streamed task carries its artifacts in updates.
                    .map(|e| format!("data: {}\n\n", reply(e)))
                    .collect();
                ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
            }
            Plan::Error(code, msg) => axum::Json(rpc_err(code, msg)).into_response(),
            Plan::Direct(_) => unreachable!(),
        },
        "GetTask" => {
            let task_id = params["id"].as_str().unwrap();
            let (ctx, _) = script.tasks.get(task_id).cloned().unwrap();
            script
                .tasks
                .insert(task_id.into(), (ctx.clone(), "TASK_STATE_COMPLETED"));
            axum::Json(reply(task(
                task_id,
                &ctx,
                status("TASK_STATE_COMPLETED", None),
                json!([artifact("slow", "slow done")]),
            )))
            .into_response()
        }
        "CancelTask" => {
            let task_id = params["id"].as_str().unwrap();
            axum::Json(reply(task(
                task_id,
                "ctx",
                status("TASK_STATE_CANCELED", None),
                json!([]),
            )))
            .into_response()
        }
        _ => (StatusCode::BAD_REQUEST, "unknown method").into_response(),
    }
}

async fn serve_mock(streaming: bool) -> (Mock, String) {
    let mock = Mock {
        streaming,
        script: Arc::default(),
    };
    let app = Router::new()
        .route(
            "/.well-known/agent-card.json",
            get(|State(mock): State<Mock>| async move { axum::Json(card(mock.streaming)) }),
        )
        .route("/rpc", post(rpc))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (mock, url)
}

// ---------------------------------------------------------------------------
// The Senate.

async fn senate() -> Running {
    senate_with(Vec::new()).await
}

/// A Senate whose `owners` enact rules (and approve actions) everywhere.
async fn senate_with(owners: Vec<Name>) -> Running {
    let roster = RosterConfig {
        speaker: None,
        secretaries: Default::default(),
        execution_proxies: Default::default(),
        principals: ["alice", "bob"]
            .into_iter()
            .map(|h| Principal::new(name(h)))
            .collect(),
        agents: Vec::new(),
    };
    let tokens = vec![
        TokenConfig::with_token(name("alice"), ALICE),
        TokenConfig::with_token(name("bob"), BOB),
    ];
    let mut config = ServerConfig::new(roster, tokens);
    config.owners = owners;
    let running = Server::start(config, Arc::new(MemoryStore::new()))
        .await
        .unwrap();
    // The committee exists once something is said on it.
    post_as(
        &running,
        BOB,
        NewEvent::new(committee(), Kind::Note, bob(), "hello"),
    )
    .await;
    running
}

async fn post_as(running: &Running, token: &str, event: NewEvent) -> Event {
    let response = reqwest::Client::new()
        .post(format!(
            "{}{}",
            running.base_url(),
            senate_core::api::events_path(&event.committee)
        ))
        .bearer_auth(token)
        .json(&event)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert!(status.is_success(), "{status}: {text}");
    serde_json::from_str::<AppendResponse>(&text).unwrap().event
}

async fn events(running: &Running) -> Vec<Event> {
    reqwest::Client::new()
        .get(format!(
            "{}{}?after=0&limit=500",
            running.base_url(),
            senate_core::api::events_path(&committee())
        ))
        .bearer_auth(BOB)
        .send()
        .await
        .unwrap()
        .json::<EventsPage>()
        .await
        .unwrap()
        .events
}

/// The first event `pick` accepts, waiting for it.
async fn wait_for(running: &Running, what: &str, pick: impl Fn(&Event) -> bool) -> Event {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if let Some(e) = events(running).await.into_iter().find(|e| pick(e)) {
            return e;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}; log: {:#?}",
            events(running)
                .await
                .iter()
                .map(|e| (
                    e.seq,
                    e.kind.to_string(),
                    e.from.to_string(),
                    e.body.clone()
                ))
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn in_thread(root: Seq, kind: Kind) -> impl Fn(&Event) -> bool {
    move |e| e.thread == Some(root) && e.kind == kind && e.from == agent()
}

fn statuses(log: &[Event], root: Seq) -> Vec<StatusPayload> {
    log.iter()
        .filter(|e| e.thread == Some(root) && e.kind == Kind::Status)
        .filter_map(StatusPayload::of)
        .collect()
}

async fn ask(running: &Running, body: &str) -> Event {
    post_as(
        running,
        BOB,
        NewEvent::new(committee(), Kind::Question, bob(), body).to(agent()),
    )
    .await
}

// ---------------------------------------------------------------------------
// The senator.

/// Adds the asker as a header, as a deployment would map Senate's verified
/// attribution to the agent's notion of on-behalf-of.
#[derive(Default)]
struct OnBehalfOf {
    seen: Mutex<Vec<Attribution>>,
}

#[async_trait]
impl A2aRequestCustomizer for OnBehalfOf {
    async fn customize(
        &self,
        request: &mut OutboundRequest,
        attribution: Option<&Attribution>,
    ) -> anyhow::Result<()> {
        request
            .headers
            .insert("authorization", "Bearer agent-secret".parse()?);
        if let Some(a) = attribution {
            assert!(matches!(request.purpose, Purpose::Rpc { .. }));
            request
                .headers
                .insert("x-on-behalf-of", a.asker().to_string().parse()?);
            request.headers.insert(
                "x-senate-thread",
                format!("{}:{}", a.committee, a.root_seq).parse()?,
            );
            self.seen.lock().unwrap().push(a.clone());
        }
        Ok(())
    }
}

struct Seated {
    running: Running,
    mock: Mock,
    mock_url: String,
    customizer: Arc<OnBehalfOf>,
    threads: senate_a2a::Threads,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

async fn seat(streaming: bool) -> Seated {
    seat_with(streaming, Vec::new()).await
}

async fn seat_with(streaming: bool, owners: Vec<Name>) -> Seated {
    let running = senate_with(owners).await;
    let (mock, url) = serve_mock(streaming).await;
    let customizer = Arc::new(OnBehalfOf::default());
    let client = A2aClient::connect(Target::parse(&url).unwrap(), customizer.clone())
        .await
        .unwrap();
    assert_eq!(client.endpoint().as_str(), format!("{url}/rpc"));
    let api = HttpSenate::new(&running.base_url(), ALICE).unwrap();
    let mut config = SeatConfig::new(senator("a2a-echo"), vec![committee()]);
    config.status_debounce = Duration::ZERO;
    config.poll_interval = Duration::from_millis(20);
    let senator = A2aSenator::new(Arc::new(api), client, config);
    let threads = senator.threads();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(senator.run(shutdown.clone()));
    // Seated once its duty is posted.
    wait_for(&running, "the duty", |e| {
        e.kind == Kind::Note && e.from == agent() && e.meta.contains_key("duty")
    })
    .await;
    Seated {
        running,
        mock,
        mock_url: url,
        customizer,
        threads,
        shutdown,
        task,
    }
}

#[tokio::test]
async fn the_card_gives_the_duty() {
    let s = seat(false).await;
    let presence: PresencePage = reqwest::Client::new()
        .get(format!(
            "{}{}",
            s.running.base_url(),
            senate_core::api::presence_path(&committee())
        ))
        .bearer_auth(BOB)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        presence
            .duties
            .get(&senator("a2a-echo"))
            .map(String::as_str),
        Some("Echoes what it is told and asks names. Skills: Echo, Greeting.")
    );
    // The card was fetched with the customizer's headers, and no Senate
    // message's attribution.
    assert!(s.customizer.seen.lock().unwrap().is_empty());
    s.shutdown.cancel();
    s.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_question_becomes_a_task_and_its_artifact_the_answer() {
    let s = seat(false).await;
    let root = ask(&s.running, "hello there").await;
    let answer = wait_for(&s.running, "the answer", in_thread(root.seq, Kind::Answer)).await;
    assert_eq!(answer.body, "echo: hello there");
    assert_eq!(answer.to, vec![bob()]);

    let log = events(&s.running).await;
    let states: Vec<StatusState> = statuses(&log, root.seq).iter().map(|s| s.state).collect();
    assert_eq!(states.first(), Some(&StatusState::Processing));
    assert_eq!(states.last(), Some(&StatusState::Active));
    assert_eq!(
        statuses(&log, root.seq)[0].title.as_deref(),
        Some("hello there")
    );

    // The agent was told who asked, through the hook, from what the
    // server stored.
    let sends = s.mock.sends();
    assert_eq!(sends.len(), 1);
    let call = &sends[0];
    assert_eq!(call.method, "SendMessage");
    assert_eq!(call.headers["a2a-version"], "1.0");
    assert_eq!(call.headers["authorization"], "Bearer agent-secret");
    assert_eq!(call.headers["x-on-behalf-of"], "senator::bob");
    assert_eq!(
        call.headers["x-senate-thread"],
        format!("refund-v2:{}", root.seq).as_str()
    );
    assert_eq!(call.message["role"], "ROLE_USER");
    // Fresh thread: contextId MUST be omitted on the first send so the A2A
    // server issues its own.
    assert!(
        call.message.get("contextId").is_none(),
        "first send must omit contextId, got {:?}",
        call.message.get("contextId")
    );
    assert_eq!(call.message["metadata"]["senate"]["from"], "senator::bob");
    let seen = s.customizer.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].from, bob());
    assert_eq!(seen[0].on_behalf_of, None);
    assert_eq!(seen[0].committee, committee());
    assert_eq!(seen[0].root_seq, root.seq);
    assert_eq!(seen[0].event_seq, root.seq);
    assert_eq!(seen[0].kind, Kind::Question);

    // A direct message reply, and a task followed by polling.
    let direct = ask(&s.running, "a direct one").await;
    let answer = wait_for(
        &s.running,
        "the direct reply",
        in_thread(direct.seq, Kind::Answer),
    )
    .await;
    assert_eq!(answer.body, "direct: a direct one");
    let slow = ask(&s.running, "slow please").await;
    let answer = wait_for(
        &s.running,
        "the polled answer",
        in_thread(slow.seq, Kind::Answer),
    )
    .await;
    assert_eq!(answer.body, "slow done");
    assert!(s.mock.calls().iter().any(|c| c.method == "GetTask"));
    let log = events(&s.running).await;
    assert!(
        statuses(&log, slow.seq).iter().any(|st| st
            .steps
            .as_ref()
            .is_some_and(|steps| steps[0].label == "still going")),
        "the working status became a step"
    );
    s.shutdown.cancel();
    s.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn streaming_reports_working_and_answers_the_streamed_artifact() {
    let s = seat(true).await;
    let root = ask(&s.running, "stream it").await;
    let answer = wait_for(&s.running, "the answer", in_thread(root.seq, Kind::Answer)).await;
    // Two chunks of one artifact, appended.
    assert_eq!(answer.body, "echo:\n\nstream it");
    let log = events(&s.running).await;
    let working: Vec<_> = statuses(&log, root.seq)
        .into_iter()
        .filter(|st| st.phase.as_deref() == Some("A2A working"))
        .collect();
    assert_eq!(working.len(), 1, "one working update, deduplicated");
    assert_eq!(working[0].steps.as_ref().unwrap()[0].label, "thinking");
    assert_eq!(working[0].state, StatusState::Processing);
    assert_eq!(s.mock.sends()[0].method, "SendStreamingMessage");
    assert_eq!(s.mock.sends()[0].headers["accept"], "text/event-stream");
    s.shutdown.cancel();
    s.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn input_required_asks_in_the_thread_and_the_reply_continues_the_task() {
    for streaming in [false, true] {
        let s = seat(streaming).await;
        let root = ask(&s.running, "ask me something").await;
        let prompt = wait_for(
            &s.running,
            "the prompt",
            in_thread(root.seq, Kind::Question),
        )
        .await;
        assert_eq!(prompt.body, "What is your name?");
        assert_eq!(prompt.to, vec![bob()]);
        // bob is a person: the thread now waits on him.
        let log = events(&s.running).await;
        let escalation = statuses(&log, root.seq)
            .into_iter()
            .find(|st| st.state == StatusState::Suspended)
            .expect("an escalation");
        assert_eq!(escalation.escalated_to, Some(name("bob")));
        let key = ThreadKey {
            committee: committee(),
            root: root.seq,
        };
        let mapped = s.threads.get(&key).unwrap();
        assert_eq!(mapped.task_id.as_deref(), Some("task-1"));
        assert_eq!(mapped.context_id.as_deref(), Some("srv-ctx-1"));

        // bob replies in the thread, to nobody in particular.
        post_as(
            &s.running,
            BOB,
            NewEvent::new(committee(), Kind::Answer, bob(), "Ada").in_thread(root.seq),
        )
        .await;
        let answer = wait_for(
            &s.running,
            "the final answer",
            in_thread(root.seq, Kind::Answer),
        )
        .await;
        assert_eq!(answer.body, "Hello, Ada");
        let sends = s.mock.sends();
        assert_eq!(sends.len(), 2);
        assert!(
            sends[0].message.get("contextId").is_none(),
            "first send must omit contextId"
        );
        assert_eq!(sends[1].message["taskId"], "task-1");
        assert_eq!(sends[1].message["contextId"], "srv-ctx-1");
        let mapped = s.threads.get(&key).unwrap();
        assert_eq!(mapped.task_id, None);
        assert_eq!(mapped.last_task_id.as_deref(), Some("task-1"));
        s.shutdown.cancel();
        s.task.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn failed_and_canceled_tasks_are_reported_and_the_loop_goes_on() {
    let s = seat(false).await;
    let failed = ask(&s.running, "fail now").await;
    let answer = wait_for(
        &s.running,
        "the failure",
        in_thread(failed.seq, Kind::Answer),
    )
    .await;
    assert_eq!(answer.body, "The A2A task failed: boom");
    let canceled = ask(&s.running, "cancel now").await;
    let answer = wait_for(
        &s.running,
        "the cancel",
        in_thread(canceled.seq, Kind::Answer),
    )
    .await;
    assert_eq!(answer.body, "The A2A task canceled.");
    let log = events(&s.running).await;
    assert_eq!(
        statuses(&log, failed.seq).last().unwrap().state,
        StatusState::Active
    );
    let after = ask(&s.running, "still here").await;
    let answer = wait_for(
        &s.running,
        "the next answer",
        in_thread(after.seq, Kind::Answer),
    )
    .await;
    assert_eq!(answer.body, "echo: still here");
    s.shutdown.cancel();
    s.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn an_unreachable_agent_is_reported_in_the_thread() {
    let running = senate().await;
    let (_mock, url) = serve_mock(false).await;
    let endpoint = Target::Endpoint {
        // Nothing listens on port 9 of loopback.
        url: "http://127.0.0.1:9/rpc".parse().unwrap(),
        streaming: false,
    };
    let _ = url;
    let client = A2aClient::connect(endpoint, Arc::new(StaticHeaders::new()))
        .await
        .unwrap();
    assert!(client.card().is_none());
    let api = HttpSenate::new(&running.base_url(), ALICE).unwrap();
    let mut config = SeatConfig::new(senator("a2a-echo"), vec![committee()]);
    config.duty = Some("answers as a test".into());
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(A2aSenator::new(Arc::new(api), client, config).run(shutdown.clone()));
    wait_for(&running, "the duty", |e| {
        e.from == agent() && e.body.ends_with("answers as a test")
    })
    .await;
    let root = ask(&running, "anyone?").await;
    let answer = wait_for(&running, "the error", in_thread(root.seq, Kind::Answer)).await;
    assert!(
        answer
            .body
            .starts_with("Could not get an answer from the agent:"),
        "{}",
        answer.body
    );
    shutdown.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn it_answers_only_what_is_put_to_it_and_never_itself() {
    let s = seat(false).await;
    // Not addressed to it: a note, a question to bob's other agent, a
    // directed note outside any thread.
    post_as(
        &s.running,
        BOB,
        NewEvent::new(committee(), Kind::Note, bob(), "ambient chatter"),
    )
    .await;
    post_as(
        &s.running,
        BOB,
        NewEvent::new(committee(), Kind::Question, bob(), "for someone else")
            .to(Address::senator(&senator("codex"))),
    )
    .await;
    post_as(
        &s.running,
        BOB,
        NewEvent::new(committee(), Kind::Note, bob(), "fyi").to(agent()),
    )
    .await;
    // Then one that is: by the time it is answered the others were read.
    let root = ask(&s.running, "only this").await;
    let answer = wait_for(&s.running, "the answer", in_thread(root.seq, Kind::Answer)).await;
    assert_eq!(answer.body, "echo: only this");
    // Someone else's undirected word in its thread is not the asker's.
    post_as(
        &s.running,
        ALICE,
        NewEvent::new(
            committee(),
            Kind::Note,
            Address::senator(&senator("alice")),
            "alice chimes in",
        )
        .in_thread(root.seq),
    )
    .await;
    let marker = ask(&s.running, "marker").await;
    wait_for(
        &s.running,
        "the marker",
        in_thread(marker.seq, Kind::Answer),
    )
    .await;
    let sends: Vec<String> = s
        .mock
        .sends()
        .iter()
        .map(|c| c.message["parts"][0]["text"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(sends, ["only this", "marker"]);
    s.shutdown.cancel();
    s.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_takeover_closes_the_thread() {
    let s = seat(false).await;
    let root = ask(&s.running, "ask me first").await;
    wait_for(
        &s.running,
        "the prompt",
        in_thread(root.seq, Kind::Question),
    )
    .await;
    let mut takeover = StatusPayload::new(StatusState::Active);
    takeover.takeover = Some(name("bob"));
    post_as(
        &s.running,
        BOB,
        NewEvent::new(committee(), Kind::Status, bob(), "taken over")
            .in_thread(root.seq)
            .with_meta(StatusPayload::META_KEY, json!(takeover)),
    )
    .await;
    let key = ThreadKey {
        committee: committee(),
        root: root.seq,
    };
    let deadline = tokio::time::Instant::now() + WAIT;
    while !s.threads.get(&key).unwrap().closed {
        assert!(tokio::time::Instant::now() < deadline, "never closed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    post_as(
        &s.running,
        BOB,
        NewEvent::new(committee(), Kind::Answer, bob(), "Ada")
            .in_thread(root.seq)
            .to(agent()),
    )
    .await;
    let marker = ask(&s.running, "marker").await;
    wait_for(
        &s.running,
        "the marker",
        in_thread(marker.seq, Kind::Answer),
    )
    .await;
    assert_eq!(s.mock.sends().len(), 2, "the taken-over thread got nothing");
    s.shutdown.cancel();
    s.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_person_cannot_be_the_agent_and_shutdown_says_left() {
    let running = senate().await;
    let (_mock, url) = serve_mock(false).await;
    let client = A2aClient::connect(Target::parse(&url).unwrap(), Arc::new(StaticHeaders::new()))
        .await
        .unwrap();
    let api = Arc::new(HttpSenate::new(&running.base_url(), ALICE).unwrap());
    let as_person = A2aSenator::new(
        api.clone(),
        client.clone(),
        SeatConfig::new(senator("alice"), vec![committee()]),
    );
    let error = as_person
        .run(CancellationToken::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("is a person"), "{error}");

    let shutdown = CancellationToken::new();
    let task = tokio::spawn(
        A2aSenator::new(
            api,
            client,
            SeatConfig::new(senator("a2a-echo"), vec![committee()]),
        )
        .run(shutdown.clone()),
    );
    wait_for(&running, "the duty", |e| e.from == agent()).await;
    shutdown.cancel();
    task.await.unwrap().unwrap();
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let page: PresencePage = reqwest::Client::new()
            .get(format!(
                "{}{}",
                running.base_url(),
                senate_core::api::presence_path(&committee())
            ))
            .bearer_auth(BOB)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let state = page
            .agents
            .iter()
            .find(|a| a.agent == senator("a2a-echo"))
            .map(|a| a.state);
        // Said it left: no longer online at once (away for good once the
        // lease runs out).
        if matches!(
            state,
            Some(PresenceState::Disconnected | PresenceState::Absent)
        ) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "still {state:?} after leaving"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[test]
fn the_mock_card_is_a_v1_card() {
    let card: AgentCard = serde_json::from_value(card(true)).unwrap();
    assert_eq!(card.jsonrpc_url(), Some("/rpc"));
}

#[tokio::test]
async fn a_restart_resumes_from_the_cursor_and_recovers_its_threads() {
    let s = seat(false).await;
    let root = ask(&s.running, "ask me later").await;
    wait_for(
        &s.running,
        "the prompt",
        in_thread(root.seq, Kind::Question),
    )
    .await;
    s.shutdown.cancel();
    s.task.await.unwrap().unwrap();

    // Said while it was away: a new question, and bob's reply to the old
    // prompt, addressed to it.
    let missed = ask(&s.running, "while you were out").await;
    post_as(
        &s.running,
        BOB,
        NewEvent::new(committee(), Kind::Answer, bob(), "Ada")
            .in_thread(root.seq)
            .to(agent()),
    )
    .await;

    let client = A2aClient::connect(
        Target::Endpoint {
            url: format!("{}/rpc", s.mock_url).parse().unwrap(),
            streaming: false,
        },
        Arc::new(StaticHeaders::new()),
    )
    .await
    .unwrap();
    let api = HttpSenate::new(&s.running.base_url(), ALICE).unwrap();
    let mut config = SeatConfig::new(senator("a2a-echo"), vec![committee()]);
    config.duty = Some("echoes".into());
    config.poll_interval = Duration::from_millis(20);
    let again = A2aSenator::new(Arc::new(api), client, config);
    let threads = again.threads();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(again.run(shutdown.clone()));

    let answer = wait_for(
        &s.running,
        "the missed answer",
        in_thread(missed.seq, Kind::Answer),
    )
    .await;
    assert_eq!(answer.body, "echo: while you were out");
    // The old thread is recovered from its root AND persisted A2A metadata:
    // both the server-issued contextId and the pending INPUT_REQUIRED taskId
    // survive the restart, so the reply continues the same task.
    let reply = wait_for(
        &s.running,
        "the reply's answer",
        in_thread(root.seq, Kind::Answer),
    )
    .await;
    assert_eq!(reply.body, "Hello, Ada");
    let key = ThreadKey {
        committee: committee(),
        root: root.seq,
    };
    let recovered = threads.get(&key).unwrap();
    assert_eq!(recovered.context_id.as_deref(), Some("srv-ctx-1"));
    assert_eq!(recovered.task_id, None);
    assert_eq!(recovered.last_task_id.as_deref(), Some("task-1"));
    let sends = s.mock.sends();
    let texts: Vec<&str> = sends
        .iter()
        .map(|c| c.message["parts"][0]["text"].as_str().unwrap())
        .collect();
    // Nothing from before the restart was sent twice.
    assert_eq!(texts, ["ask me later", "while you were out", "Ada"]);
    assert!(sends[0].message.get("contextId").is_none());
    assert!(sends[1].message.get("contextId").is_none());
    assert_eq!(sends[2].message["contextId"], "srv-ctx-1");
    assert_eq!(sends[2].message["taskId"], "task-1");
    shutdown.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn restart_between_input_required_and_undirected_reply_continues_task() {
    for streaming in [false, true] {
        let s = seat(streaming).await;
        let root = ask(&s.running, "ask me before restart").await;
        wait_for(
            &s.running,
            "the prompt",
            in_thread(root.seq, Kind::Question),
        )
        .await;
        s.shutdown.cancel();
        s.task.await.unwrap().unwrap();

        // Start a brand-new senator (fresh in-memory Threads) and reply in the
        // thread without re-addressing the agent.
        let client = A2aClient::connect(
            Target::Endpoint {
                url: format!("{}/rpc", s.mock_url).parse().unwrap(),
                streaming,
            },
            Arc::new(StaticHeaders::new()),
        )
        .await
        .unwrap();
        let api = HttpSenate::new(&s.running.base_url(), ALICE).unwrap();
        let mut config = SeatConfig::new(senator("a2a-echo"), vec![committee()]);
        config.duty = Some("echoes".into());
        config.poll_interval = Duration::from_millis(20);
        let again = A2aSenator::new(Arc::new(api), client, config);
        let threads = again.threads();
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(again.run(shutdown.clone()));

        post_as(
            &s.running,
            BOB,
            NewEvent::new(committee(), Kind::Answer, bob(), "Grace").in_thread(root.seq),
        )
        .await;
        let answer = wait_for(
            &s.running,
            "the continued answer",
            in_thread(root.seq, Kind::Answer),
        )
        .await;
        assert_eq!(answer.body, "Hello, Grace");

        let sends = s.mock.sends();
        assert_eq!(sends.len(), 2);
        assert!(sends[0].message.get("contextId").is_none());
        assert_eq!(sends[1].message["contextId"], "srv-ctx-1");
        assert_eq!(sends[1].message["taskId"], "task-1");

        let key = ThreadKey {
            committee: committee(),
            root: root.seq,
        };
        let mapped = threads.get(&key).unwrap();
        assert_eq!(mapped.context_id.as_deref(), Some("srv-ctx-1"));
        assert_eq!(mapped.task_id, None);
        assert_eq!(mapped.last_task_id.as_deref(), Some("task-1"));

        shutdown.cancel();
        task.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn streaming_json_rpc_error_surfaces_instead_of_empty_stream() {
    let (_mock, mock_url) = serve_mock(true).await;
    let client = A2aClient::connect(
        Target::Endpoint {
            url: format!("{mock_url}/rpc").parse().unwrap(),
            streaming: true,
        },
        Arc::new(StaticHeaders::new()),
    )
    .await
    .unwrap();
    let mut bad = senate_a2a::protocol::Message::user("m-1", "hi");
    bad.context_id = Some("synthetic-client-ctx".into());
    let err = match client.stream(bad, None).await {
        Ok(_) => panic!("unknown contextId should be rejected"),
        Err(err) => err,
    };
    let msg = format!("{err:#}");
    assert!(
        msg.contains("unknown contextId: synthetic-client-ctx"),
        "expected JSON-RPC error message, got: {msg}"
    );
}

// ---------------------------------------------------------------------------
// Approved actions.

/// bob (an owner) proposes an action for the A2A senator with `params`
/// and approves it; the dispatch.
async fn approve_action(running: &Running, params: &[(&str, &str)]) -> Event {
    let spec = senate_core::ActionSpec {
        seat: senator("a2a-echo"),
        action: name("deploy-site"),
        params: params
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        commit_sha: Some("0a6e8a10c0ffee0a6e8a10c0ffee0a6e8a10c0ff".into()),
        expires_at: None,
    };
    let payload = senate_core::ProposalPayload {
        v: 1,
        title: "Deploy".into(),
        resolution: "Deploy it".into(),
        effect: senate_core::ProposalEffect::Action { spec },
        origin_order: None,
        origin_order_rev: None,
        matters: Vec::new(),
        supersedes: None,
    };
    let root = post_as(
        running,
        BOB,
        NewEvent::new(committee(), Kind::Note, bob(), "why")
            .with_meta(senate_core::meta::PROPOSAL, payload.value()),
    )
    .await;
    let response = reqwest::Client::new()
        .post(format!(
            "{}/v1/committees/{}/proposals/{}/resolve",
            running.base_url(),
            committee(),
            root.seq
        ))
        .bearer_auth(BOB)
        .json(&json!({"action": "approve", "expected_revision": root.id}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert!(status.is_success(), "{status}: {text}");
    let resolved: senate_core::api::ResolveProposalResponse = serde_json::from_str(&text).unwrap();
    let seq = resolved.dispatch_seq.unwrap();
    events(running)
        .await
        .into_iter()
        .find(|e| e.seq == seq)
        .unwrap()
}

fn receipts(log: &[Event], root: &Event) -> Vec<(Event, senate_core::ActionReceipt)> {
    log.iter()
        .filter_map(|e| senate_core::ActionReceipt::verified(e, root).map(|r| (e.clone(), r)))
        .collect()
}

#[tokio::test]
async fn an_action_goes_out_as_text_and_data_and_completes_from_the_task_state() {
    use senate_core::BatchReceiptPhase as Phase;
    let s = seat_with(false, vec![name("bob")]).await;
    let dispatch = approve_action(&s.running, &[("target", "site")]).await;
    let answer = wait_for(
        &s.running,
        "the answer",
        in_thread(dispatch.seq, Kind::Answer),
    )
    .await;
    assert!(answer.body.contains("echo:"), "{}", answer.body);
    let log = events(&s.running).await;
    let got = receipts(&log, &dispatch);
    let phases: Vec<_> = got.iter().map(|(_, r)| r.phase).collect();
    assert_eq!(phases, [Phase::Started, Phase::Completed]);
    let (started, _) = &got[0];
    assert_eq!(
        started.id,
        senate_core::ActionReceipt::event_id(&dispatch.id, Phase::Started)
    );
    let (_, completed) = &got[1];
    assert_eq!(completed.evidence_ref.as_deref(), Some("a2a-task:task-1"));
    assert_eq!(completed.detail.as_deref(), Some("A2A task completed"));
    // The started receipt precedes the answer; the completion too.
    assert!(got.iter().all(|(e, _)| e.seq < answer.seq));

    // One send: the canonical text, then the structured dispatch.
    let sends = s.mock.sends();
    assert_eq!(sends.len(), 1);
    let parts = &sends[0].message["parts"];
    assert_eq!(parts[0]["text"], json!(dispatch.body));
    let payload = senate_core::ActionDispatchPayload::of(&dispatch).unwrap();
    assert_eq!(parts[1]["data"], payload.value());
    assert_eq!(parts[1]["data"]["spec"]["action"], json!("deploy-site"));

    // The server remembered the outcome.
    let point_id = senate_core::action::outcome_memory_id(&dispatch.id);
    wait_for(&s.running, "the outcome point", |e| e.id == point_id).await;
    s.shutdown.cancel();
    let _ = s.task.await;
}

#[tokio::test]
async fn a_failed_task_fails_the_action_and_a_direct_reply_ends_none() {
    use senate_core::BatchReceiptPhase as Phase;
    let s = seat_with(false, vec![name("bob")]).await;
    let failing = approve_action(&s.running, &[("mode", "fail")]).await;
    wait_for(
        &s.running,
        "the failure",
        in_thread(failing.seq, Kind::Answer),
    )
    .await;
    let got = receipts(&events(&s.running).await, &failing);
    let phases: Vec<_> = got.iter().map(|(_, r)| r.phase).collect();
    assert_eq!(phases, [Phase::Started, Phase::Failed]);
    assert_eq!(got[1].1.detail.as_deref(), Some("A2A task failed"));

    // A direct message is the agent's text, not a task's state: the
    // action stays started, for a person to reconcile.
    let direct = approve_action(&s.running, &[("mode", "direct")]).await;
    let answer = wait_for(&s.running, "the reply", in_thread(direct.seq, Kind::Answer)).await;
    assert!(answer.body.contains("direct:"), "{}", answer.body);
    let got = receipts(&events(&s.running).await, &direct);
    let phases: Vec<_> = got.iter().map(|(_, r)| r.phase).collect();
    assert_eq!(phases, [Phase::Started]);
    s.shutdown.cancel();
    let _ = s.task.await;
}
