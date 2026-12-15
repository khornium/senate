//! The senator loop: one A2A agent seated on one or more committees.
//!
//! # What it answers
//!
//! Only what is put to it ([`A2aSenator::is_for_me`]):
//!
//! - a root `question` or `request` with its senator in `to`;
//! - in a thread it owns (its root was such a question or request), a
//!   message with its senator in `to`, or an undirected one from the
//!   thread's asker (a reply typed in the thread).
//!
//! Never its own events, never a message naming an address form this
//! build does not know, never a provisional answer, never anything in a
//! thread a person took over or that was archived. A root the Speaker
//! must triage first waits for the verdict as a bridge's delivery does
//! ([`senate_core::task`]): `needs_human` drops it, no verdict within
//! [`TRIAGE_WAIT_SECS`] lets it through.
//!
//! # Threads and tasks
//!
//! A Senate thread is one A2A conversation: `(committee, root)` maps to a
//! `contextId`, `senate:<committee>:<root>` unless the agent assigns its
//! own, and to the task waiting on input, if any ([`A2aThread`]). Turns in
//! one thread run one at a time, in log order; turns in different threads
//! run concurrently, at most [`SeatConfig::max_concurrent_turns`] at once.
//!
//! | A2A | Senate, in the thread |
//! | --- | --- |
//! | turn starts | `status` processing (titled from the root) |
//! | `working` | `status` processing, its status text as the step, at most every [`SeatConfig::status_debounce`] |
//! | `input-required`, `auth-required` | a `question` to the asker with the agent's prompt, then an escalation (`status` suspended) to a person, or `status` active for an agent; the task stays mapped, so the reply continues it |
//! | `completed`, or a direct message | `answer` with the artifacts' text, then `status` active |
//! | `failed`, `canceled`, `rejected`, an error | `answer` saying so, then `status` active |
//!
//! # Actions
//!
//! A root `request` carrying an approved action's dispatch
//! ([`senate_core::action`], addressed to exactly this senator, its id the
//! derived one) is sent as the canonical text part (its body) plus a
//! structured data part (the [`ActionDispatchPayload`] as JSON). Before the
//! agent sees it the seat writes one durable `started` receipt, keyed on
//! the dispatch id so a retry stores it once; if that cannot be written,
//! nothing runs. `completed` or `failed` is written only from the A2A
//! task's terminal protocol state (`completed`; `failed`, `canceled`,
//! `rejected`), never from the agent's text, a direct message, a timeout
//! or a lost connection: those leave the action `started` for a person to
//! reconcile. An expired action is not started.
//!
//! # Delivery
//!
//! At most once: the senator's `delivered` cursor moves past a message
//! when it is taken, so a restart never sends one to the agent twice. A
//! seat new to a committee starts at the committee's head.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::bail;
use futures::StreamExt as _;
use senate_core::api::{self, Heartbeat};
use senate_core::event::is_provisional;
use senate_core::task::{TRIAGE_WAIT_SECS, TriagePayload, TriageVerdict, needs_triage};
use senate_core::{
    ActionDispatchPayload, ActionReceipt, Address, BatchReceiptPhase, CommitteeId, DutyPayload,
    Event, Kind, NewEvent, People, SenatorName, Seq, StatusPayload, StatusState, Step, meta,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::client::{A2aClient, Attribution, Sent};
use crate::duty::{from_card, truncate};
use crate::protocol::{Artifact, Message, Part, TaskState, Update, parts_text};
use crate::senate::{SenateApi, StreamItem};

/// Longest answer posted; the rest is cut with a note.
pub const MAX_ANSWER_CHARS: usize = 60_000;
/// The server pings every [`api::SSE_PING_SECS`]; a stream silent for this
/// long is reopened.
const KEEPALIVE: Duration = Duration::from_secs(api::SSE_PING_SECS * 3);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A thread's worker with nothing to do for this long ends; the thread's
/// mapping stays.
const WORKER_IDLE: Duration = Duration::from_secs(300);
/// How long shutdown waits for turns to say they stopped.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// How the senator sits.
#[derive(Debug, Clone)]
pub struct SeatConfig {
    /// The senator the agent sits as, and the name it is addressed by.
    /// Must not be a person. (The server gives aliases only to coding
    /// sessions' generated names; an A2A senator's name is chosen, so it
    /// needs none.)
    pub senator: SenatorName,
    pub committees: Vec<CommitteeId>,
    /// Its duty; `None` derives one from the Agent Card.
    pub duty: Option<String>,
    /// Initial and maximum retry delays for the committee stream.
    pub stream_backoff: (Duration, Duration),
    pub heartbeat: Duration,
    /// Least time between two progress statuses in one thread.
    pub status_debounce: Duration,
    /// Longest one turn may take before it is canceled.
    pub turn_timeout: Duration,
    /// How often a task is polled when the agent does not stream.
    pub poll_interval: Duration,
    pub max_concurrent_turns: usize,
}

impl SeatConfig {
    pub fn new(senator: SenatorName, committees: Vec<CommitteeId>) -> Self {
        Self {
            senator,
            committees,
            duty: None,
            stream_backoff: (Duration::from_secs(1), MAX_BACKOFF),
            heartbeat: Duration::from_secs(30),
            status_debounce: Duration::from_secs(3),
            turn_timeout: Duration::from_secs(600),
            poll_interval: Duration::from_secs(2),
            max_concurrent_turns: 4,
        }
    }
}

/// A Senate thread.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ThreadKey {
    pub committee: CommitteeId,
    pub root: Seq,
}

/// Metadata key under which the A2A senator persists its server-issued
/// `contextId` and task state on the Senate events it posts, so a restart
/// recovers the exact A2A conversation and pending task.
const A2A_META_KEY: &str = "a2a";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedA2aState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_task_id: Option<String>,
}

/// The A2A conversation a Senate thread is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct A2aThread {
    /// Server-issued A2A `contextId`, learned from the agent's first response
    /// and omitted on the first send of a fresh thread.
    pub context_id: Option<String>,
    /// The task waiting on input: the next message continues it.
    pub task_id: Option<String>,
    /// The last task that finished, referenced by the next one.
    pub last_task_id: Option<String>,
    /// Who put the thread to the senator (whom it answers).
    pub asker: Address,
    /// A person took it over, or it was archived: nothing more is sent.
    pub closed: bool,
}

impl A2aThread {
    fn new(asker: Address) -> Self {
        Self {
            context_id: None,
            task_id: None,
            last_task_id: None,
            asker,
            closed: false,
        }
    }

    fn persisted(&self) -> PersistedA2aState {
        PersistedA2aState {
            context_id: self.context_id.clone(),
            task_id: self.task_id.clone(),
            last_task_id: self.last_task_id.clone(),
        }
    }
}

/// Every thread the senator has taken, by key.
#[derive(Debug, Clone, Default)]
pub struct Threads(Arc<Mutex<BTreeMap<ThreadKey, A2aThread>>>);

impl Threads {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<ThreadKey, A2aThread>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self, key: &ThreadKey) -> Option<A2aThread> {
        self.lock().get(key).cloned()
    }

    pub fn snapshot(&self) -> BTreeMap<ThreadKey, A2aThread> {
        self.lock().clone()
    }

    fn update(&self, key: &ThreadKey, f: impl FnOnce(&mut A2aThread)) {
        if let Some(thread) = self.lock().get_mut(key) {
            f(thread);
        }
    }
}

/// One message taken for the agent.
#[derive(Debug, Clone)]
struct Job {
    event: Event,
}

struct Worker {
    jobs: mpsc::UnboundedSender<Job>,
    cancel: CancellationToken,
}

/// A local runtime that accepts a Senate turn and returns a single text reply.
/// The seat owns delivery, triage, cursors and thread routing for either runtime.
#[async_trait::async_trait]
pub trait TextAgent: Send + Sync {
    async fn prompt(&self, text: String) -> anyhow::Result<String>;
}

enum Agent {
    Remote(Box<A2aClient>),
    Text(Arc<dyn TextAgent>),
}

/// How many turns a seat is working on now: a host's view of whether the
/// agent is busy, without reading the log.
#[derive(Debug, Clone, Default)]
pub struct Activity(Arc<std::sync::atomic::AtomicUsize>);

impl Activity {
    pub fn turns(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn enter(&self) -> ActiveTurn {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        ActiveTurn(self.clone())
    }
}

struct ActiveTurn(Activity);

impl Drop for ActiveTurn {
    fn drop(&mut self) {
        (self.0)
            .0
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connection {
    Connecting,
    Online,
    Disconnected,
    AgentFailed,
}

struct Inner {
    api: Arc<dyn SenateApi>,
    agent: Agent,
    connection: Option<tokio::sync::watch::Sender<Connection>>,
    config: SeatConfig,
    me: Address,
    people: People,
    triaged: bool,
    threads: Threads,
    activity: Activity,
    workers: Mutex<BTreeMap<ThreadKey, Worker>>,
    turns: Semaphore,
    tasks: Mutex<JoinSet<()>>,
}

/// An A2A agent seated as a senator.
pub struct A2aSenator {
    api: Arc<dyn SenateApi>,
    agent: Agent,
    connection: Option<tokio::sync::watch::Sender<Connection>>,
    config: SeatConfig,
    threads: Threads,
    activity: Activity,
}

impl A2aSenator {
    pub fn new(api: Arc<dyn SenateApi>, a2a: A2aClient, config: SeatConfig) -> Self {
        Self {
            api,
            agent: Agent::Remote(Box::new(a2a)),
            connection: None,
            config,
            threads: Threads::default(),
            activity: Activity::default(),
        }
    }

    pub fn with_text_agent(
        api: Arc<dyn SenateApi>,
        agent: Arc<dyn TextAgent>,
        config: SeatConfig,
    ) -> Self {
        Self {
            api,
            agent: Agent::Text(agent),
            config,
            threads: Threads::default(),
            activity: Activity::default(),
            connection: None,
        }
    }

    /// Observe a single committee seat without polling the presence log.
    pub fn observe_connection(
        mut self,
        connection: tokio::sync::watch::Sender<Connection>,
    ) -> Self {
        self.connection = Some(connection);
        self
    }

    /// The thread ↔ A2A mapping, live while the senator runs.
    pub fn threads(&self) -> Threads {
        self.threads.clone()
    }

    /// The turns in flight, live while the senator runs.
    pub fn activity(&self) -> Activity {
        self.activity.clone()
    }

    /// The duty the seat posts: the configured one, else the card's.
    pub fn duty(&self) -> Option<String> {
        match &self.config.duty {
            Some(duty) => Some(senate_core::duty::normalize(duty)),
            None => match &self.agent {
                Agent::Remote(client) => client.card().and_then(from_card),
                Agent::Text(_) => None,
            },
        }
        .filter(|d| !d.is_empty())
        .map(|d| truncate(&d, senate_core::duty::MAX_DUTY_CHARS))
    }

    /// Sit until `shutdown`: seat on each committee, follow its stream,
    /// answer what is put to the agent, then leave (presence `left`).
    pub async fn run(self, shutdown: CancellationToken) -> anyhow::Result<()> {
        if self.config.committees.is_empty() {
            bail!("an A2A senator needs at least one committee");
        }
        let me = tokio::select! {
            result = self.api.me() => result?,
            () = shutdown.cancelled() => return Ok(()),
        };
        if me.people.is_person(&self.config.senator) {
            bail!(
                "{} is a person in this Senate; an A2A agent sits as an agent of its own",
                self.config.senator
            );
        }
        let duty = self.duty();
        let inner = Arc::new(Inner {
            me: Address::senator(&self.config.senator),
            people: me.people,
            triaged: me.triaged,
            turns: Semaphore::new(self.config.max_concurrent_turns.max(1)),
            api: self.api,
            agent: self.agent,
            connection: self.connection,
            config: self.config,
            threads: self.threads,
            activity: self.activity,
            workers: Mutex::new(BTreeMap::new()),
            tasks: Mutex::new(JoinSet::new()),
        });
        let mut follows = JoinSet::new();
        for committee in inner.config.committees.clone() {
            let start = tokio::select! {
                result = inner.seat(&committee, duty.as_deref()) => result?,
                () = shutdown.cancelled() => break,
            };
            follows.spawn(follow(inner.clone(), committee, start, shutdown.clone()));
        }
        shutdown.cancelled().await;
        while follows.join_next().await.is_some() {}
        // Turns were canceled with the shutdown token: let them say so.
        let mut tasks = std::mem::take(&mut *lock(&inner.tasks));
        let _ = tokio::time::timeout(SHUTDOWN_GRACE, async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
        Ok(())
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Inner {
    fn senator(&self) -> &SenatorName {
        &self.config.senator
    }

    /// Take the seat on `committee`: presence, then duty. Returns where
    /// to follow the log from.
    async fn seat(&self, committee: &CommitteeId, duty: Option<&str>) -> anyhow::Result<Seq> {
        let cursor = self
            .api
            .cursor(committee, api::CURSOR_DELIVERED, self.senator())
            .await?;
        let presence = self.api.presence(committee).await?;
        let start = if cursor == Seq::ZERO {
            presence.head
        } else {
            cursor.min(presence.head)
        };
        self.api
            .heartbeat(committee, &self.heartbeat(start, false))
            .await?;
        if let Some(duty) = duty
            && presence.duties.get(self.senator()).map(String::as_str) != Some(duty)
        {
            let note = DutyPayload {
                senator: self.senator().clone(),
                duty: duty.to_owned(),
            }
            .note(committee.clone(), self.me.clone());
            if let Err(error) = self.api.append(&note).await {
                tracing::warn!(%committee, "could not post the duty: {error:#}");
            }
        }
        tracing::info!(%committee, senator = %self.senator(), after = %start, "seated");
        Ok(start)
    }

    fn heartbeat(&self, cursor: Seq, left: bool) -> Heartbeat {
        Heartbeat {
            dir: None,
            branch: None,
            hosted: None,
            agent: self.senator().clone(),
            sessions: u32::from(!left),
            cursor,
            left,
            paused: false,
        }
    }

    /// Whether `event` is put to this senator (module docs). Reads (and
    /// for a root, records) the thread it is in.
    async fn is_for_me(&self, event: &Event) -> bool {
        if event.from == self.me
            || names_unknown_address(event)
            || is_provisional(event)
            || !matches!(
                event.kind,
                Kind::Question | Kind::Request | Kind::Answer | Kind::Note | Kind::Chat
            )
        {
            return false;
        }
        let directed = event.is_directed_to(&self.me);
        let Some(root) = event.thread.filter(|root| *root != event.seq) else {
            return directed && matches!(event.kind, Kind::Question | Kind::Request);
        };
        let key = ThreadKey {
            committee: event.committee.clone(),
            root,
        };
        let thread = match self.threads.get(&key) {
            Some(thread) => thread,
            // A thread from before a restart: its root and persisted A2A
            // metadata say whether it is this senator's and what server-issued
            // context/task to continue.
            None if directed || event.to.is_empty() => match self.recover(&key).await {
                Some(thread) => thread,
                None => return false,
            },
            None => return false,
        };
        if thread.closed {
            return false;
        }
        directed || (event.to.is_empty() && author(event) == &thread.asker)
    }

    /// The thread of `key` from its root and any persisted A2A state written
    /// by this senator, when the root was put to this senator.
    async fn recover(&self, key: &ThreadKey) -> Option<A2aThread> {
        let events = match self.api.thread(&key.committee, key.root).await {
            Ok(events) => events,
            Err(error) => {
                tracing::warn!(committee = %key.committee, root = %key.root, "reading a thread for recovery: {error:#}");
                return None;
            }
        };
        let root = events.iter().find(|e| e.seq == key.root)?;
        if !(matches!(root.kind, Kind::Question | Kind::Request) && root.is_directed_to(&self.me)) {
            return None;
        }
        let mut thread = A2aThread::new(author(root).clone());
        for event in &events {
            if event.kind == Kind::Status
                && StatusPayload::of(event)
                    .is_some_and(|st| st.takeover.is_some() || st.state == StatusState::Archived)
            {
                thread.closed = true;
            }
            if event.from == self.me
                && let Some(raw) = event.meta.get(A2A_META_KEY)
                && let Ok(state) = serde_json::from_value::<PersistedA2aState>(raw.clone())
            {
                if state.context_id.is_some() {
                    thread.context_id = state.context_id;
                }
                thread.task_id = state.task_id;
                if state.last_task_id.is_some() {
                    thread.last_task_id = state.last_task_id;
                }
            }
        }
        Some(
            lock(&self.threads.0)
                .entry(key.clone())
                .or_insert(thread)
                .clone(),
        )
    }

    /// Close a thread: a person took it over or it was archived.
    fn close(&self, key: &ThreadKey) {
        self.threads.update(key, |t| t.closed = true);
        if let Some(worker) = lock(&self.workers).remove(key) {
            worker.cancel.cancel();
        }
    }

    /// Queue `event` on its thread's worker, starting one if needed.
    fn dispatch(self: &Arc<Self>, event: Event, shutdown: &CancellationToken) {
        let key = ThreadKey {
            committee: event.committee.clone(),
            root: event.thread.unwrap_or(event.seq),
        };
        if event.thread.is_none() {
            lock(&self.threads.0)
                .entry(key.clone())
                .or_insert_with(|| A2aThread::new(author(&event).clone()));
        }
        let mut workers = lock(&self.workers);
        let job = Job { event };
        let job = match workers.get(&key) {
            Some(worker) => match worker.jobs.send(job) {
                Ok(()) => return,
                Err(mpsc::error::SendError(job)) => job,
            },
            None => job,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let cancel = shutdown.child_token();
        let _ = tx.send(job);
        workers.insert(
            key.clone(),
            Worker {
                jobs: tx,
                cancel: cancel.clone(),
            },
        );
        drop(workers);
        let inner = self.clone();
        let mut tasks = lock(&self.tasks);
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move { inner.work(key, rx, cancel).await });
    }

    /// One thread's turns, in order.
    async fn work(
        self: Arc<Self>,
        key: ThreadKey,
        mut jobs: mpsc::UnboundedReceiver<Job>,
        cancel: CancellationToken,
    ) {
        loop {
            let job = tokio::select! {
                () = cancel.cancelled() => None,
                job = tokio::time::timeout(WORKER_IDLE, jobs.recv()) => match job {
                    Ok(job) => job,
                    Err(_) => {
                        // Idle: end, unless a job slipped in meanwhile.
                        let mut workers = lock(&self.workers);
                        match jobs.try_recv() {
                            Ok(job) => Some(job),
                            Err(_) => {
                                workers.remove(&key);
                                None
                            }
                        }
                    }
                },
            };
            let Some(job) = job else { return };
            self.turn(&key, job.event, &cancel).await;
            if cancel.is_cancelled() {
                return;
            }
        }
    }

    /// Send one message to the agent and say in the thread what came of it.
    async fn turn(&self, key: &ThreadKey, event: Event, cancel: &CancellationToken) {
        let Ok(_permit) = self.turns.acquire().await else {
            return;
        };
        let Some(thread) = self.threads.get(key) else {
            return;
        };
        if thread.closed || cancel.is_cancelled() {
            return;
        }
        let _active = self.activity.enter();
        let attribution = Attribution {
            committee: key.committee.clone(),
            root_seq: key.root,
            event_seq: event.seq,
            from: event.from.clone(),
            on_behalf_of: event.on_behalf_of.clone(),
            kind: event.kind.clone(),
            senator: self.senator().clone(),
        };
        let mut started = StatusPayload::new(StatusState::Processing);
        if event.thread.is_none() {
            started.title = Some(title_of(&event.body));
        }
        started.phase = Some(
            match self.agent {
                Agent::Remote(_) => "sent to the A2A agent",
                Agent::Text(_) => "sent to the local agent",
            }
            .to_owned(),
        );
        let action = self.action_of(&event);
        if let Some(dispatch) = &action {
            if let Some(at) = dispatch
                .spec
                .expires_at
                .filter(|_| dispatch.spec.expired(chrono::Utc::now()))
            {
                self.answer(
                    key,
                    &thread.asker,
                    format!(
                        "The action expired at {}; it was not started.",
                        at.to_rfc3339()
                    ),
                )
                .await;
                let mut done = StatusPayload::new(StatusState::Active);
                done.phase = Some("action expired".to_owned());
                self.status(key, done).await;
                return;
            }
            started.phase = Some("action started".to_owned());
            if !self
                .action_receipt(
                    key,
                    &event,
                    &started,
                    BatchReceiptPhase::Started,
                    None,
                    None,
                )
                .await
            {
                // No durable `started`: nothing runs.
                self.answer(
                    key,
                    &thread.asker,
                    "Could not record that the action started, so it was not run.".to_owned(),
                )
                .await;
                let mut done = StatusPayload::new(StatusState::Active);
                done.phase = Some("action not started".to_owned());
                self.status(key, done).await;
                return;
            }
        } else {
            self.status(key, started).await;
        }

        let mut message = self.message(&thread, &event);
        if let Some(dispatch) = &action {
            message.parts.push(Part {
                data: Some(dispatch.value()),
                media_type: Some("application/json".to_owned()),
                ..Part::default()
            });
        }
        let mut progress = Progress::new(self.config.status_debounce);
        let mut disconnected = false;
        let outcome = tokio::select! {
            () = cancel.cancelled() => Outcome::Stopped,
            result = tokio::time::timeout(
                self.config.turn_timeout,
                self.exchange(key, message, &attribution, &mut progress),
            ) => match result {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(error)) if self.connection.is_some() && matches!(self.agent, Agent::Remote(_)) => {
                    // A valid RPC rejection leaves the transport available to other turns.
                    // The peer's error body can echo request headers; publish only its code.
                    if let Some(reply) = error.downcast_ref::<crate::protocol::RpcError>() {
                        Outcome::Error(format!("A2A request rejected (code {})", reply.code))
                    } else {
                        disconnected = true;
                        Outcome::Error("A2A exchange failed".into())
                    }
                }
                Ok(Err(error)) => Outcome::Error(format!("{error:#}")),
                Err(_) => Outcome::TimedOut,
            },
        };
        if action.is_some()
            && let Some(phase) = terminal_phase(&outcome, progress.terminal.as_ref())
        {
            let evidence = progress
                .task_id
                .as_ref()
                .map(|id| format!("a2a-task:{id}"))
                .filter(|e| e.chars().count() <= senate_core::action::MAX_ACTION_EVIDENCE_CHARS);
            let detail = progress
                .terminal
                .as_ref()
                .map(|state| format!("A2A task {state}"));
            let mut status = StatusPayload::new(StatusState::Processing);
            status.phase = Some(format!("action {}", phase.wire()));
            self.action_receipt(key, &event, &status, phase, evidence, detail)
                .await;
        }
        self.report(key, &thread, &attribution, progress.task_id, outcome)
            .await;
        if disconnected && let Some(connection) = &self.connection {
            connection.send_replace(Connection::AgentFailed);
        }
    }

    /// The approved action `event` hands this senator: a root request
    /// carrying a dispatch with the derived id, addressed to exactly it.
    fn action_of(&self, event: &Event) -> Option<ActionDispatchPayload> {
        ActionDispatchPayload::of(event).filter(|d| {
            d.id() == event.id && &d.spec.seat == self.senator() && event.to == [self.me.clone()]
        })
    }

    /// Write the action receipt of `phase` on the dispatch `root`, on a
    /// status event whose id is derived from (dispatch, phase): a retry is
    /// stored once. A few tries; `false` when it could not be written.
    async fn action_receipt(
        &self,
        key: &ThreadKey,
        root: &Event,
        status: &StatusPayload,
        phase: BatchReceiptPhase,
        evidence_ref: Option<String>,
        detail: Option<String>,
    ) -> bool {
        let Some(receipt) = ActionReceipt::for_dispatch(root, phase, evidence_ref, detail)
            .filter(|r| r.check().is_ok())
        else {
            return false;
        };
        let event = NewEvent::new(
            key.committee.clone(),
            Kind::Status,
            self.me.clone(),
            status_body(status),
        )
        .with_id(ActionReceipt::event_id(&root.id, phase))
        .in_thread(key.root)
        .with_meta(StatusPayload::META_KEY, json!(status))
        .with_meta(meta::ACTION_RECEIPT, receipt.value());
        for attempt in 0..3u32 {
            match self.api.append(&event).await {
                Ok(_) => return true,
                Err(error) => {
                    tracing::warn!(committee = %key.committee, root = %key.root, phase = phase.wire(), attempt, "action receipt not written: {error:#}");
                    tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt + 1))).await;
                }
            }
        }
        false
    }

    fn message(&self, thread: &A2aThread, event: &Event) -> Message {
        let mut message = Message::user(
            format!("senate:{}:{}", event.committee, event.seq),
            event.body.clone(),
        );
        message.context_id = thread.context_id.clone();
        message.task_id = thread.task_id.clone();
        if thread.task_id.is_none()
            && let Some(last) = &thread.last_task_id
        {
            message.reference_task_ids = vec![last.clone()];
        }
        message.metadata = Some(json!({
            "senate": {
                "committee": event.committee,
                "thread": event.thread.unwrap_or(event.seq),
                "seq": event.seq,
                "kind": event.kind,
                "from": event.from,
                "onBehalfOf": event.on_behalf_of,
            }
        }));
        message
    }

    /// The A2A side of a turn: stream when the agent streams, else send and
    /// poll the task until it settles.
    async fn exchange(
        &self,
        key: &ThreadKey,
        message: Message,
        attribution: &Attribution,
        progress: &mut Progress,
    ) -> anyhow::Result<Outcome> {
        let client = match &self.agent {
            Agent::Text(agent) => {
                return agent.prompt(message.text()).await.map(Outcome::Completed);
            }
            Agent::Remote(client) => client,
        };
        if client.supports_streaming() {
            let mut updates = client.stream(message, Some(attribution)).await?;
            while let Some(update) = updates.next().await {
                if let Some(outcome) = self.absorb(key, update?, progress).await {
                    return Ok(outcome);
                }
            }
        } else {
            let sent = client.send(message, Some(attribution)).await?;
            let update = match sent {
                Sent::Task(task) => Update::Task(task),
                Sent::Message(message) => Update::Message(message),
            };
            if let Some(outcome) = self.absorb(key, update, progress).await {
                return Ok(outcome);
            }
        }
        // The stream ended (or the send returned) with the task still
        // running: follow it by polling.
        let Some(task_id) = progress.task_id.clone() else {
            bail!("the A2A agent ended the exchange with neither a task nor a reply");
        };
        loop {
            tokio::time::sleep(self.config.poll_interval).await;
            let task = client.get_task(&task_id, Some(attribution)).await?;
            if let Some(outcome) = self.absorb(key, Update::Task(task), progress).await {
                return Ok(outcome);
            }
        }
    }

    /// Fold one update into the turn; the outcome once the task settles.
    async fn absorb(
        &self,
        key: &ThreadKey,
        update: Update,
        progress: &mut Progress,
    ) -> Option<Outcome> {
        let (state, text, context) = match update {
            Update::Message(message) => {
                if let Some(context) = &message.context_id {
                    self.adopt_context(key, context);
                }
                return Some(Outcome::Completed(message.text()));
            }
            Update::Artifact(update) => {
                progress.task_id = Some(update.task_id);
                if let Some(context) = &update.context_id {
                    self.adopt_context(key, context);
                }
                progress.artifact(update.artifact, update.append);
                return None;
            }
            Update::Task(task) => {
                progress.task_id = Some(task.id);
                for artifact in task.artifacts {
                    progress.artifact(artifact, false);
                }
                (
                    task.status.state.clone(),
                    task.status.text(),
                    task.context_id,
                )
            }
            Update::Status(update) => {
                progress.task_id = Some(update.task_id);
                (
                    update.status.state.clone(),
                    update.status.text(),
                    update.context_id,
                )
            }
        };
        if let Some(context) = &context {
            self.adopt_context(key, context);
        }
        if state.is_terminal() {
            progress.terminal = Some(state.clone());
        }
        if state.is_terminal() || state.is_interrupted() {
            let artifacts = progress.artifacts_text();
            return Some(match state {
                TaskState::Completed => {
                    Outcome::Completed(non_empty(artifacts).or(text).unwrap_or_default())
                }
                TaskState::InputRequired | TaskState::AuthRequired => {
                    Outcome::NeedsInput(state, text.or(non_empty(artifacts)).unwrap_or_default())
                }
                state => Outcome::Ended(state, text.unwrap_or_default()),
            });
        }
        if let Some(label) = progress.due(&state, text.as_deref()) {
            let mut status = StatusPayload::new(StatusState::Processing);
            status.phase = Some(truncate(&format!("A2A {state}"), 40));
            status.steps = Some(vec![Step {
                id: "a2a".to_owned(),
                label,
                done: false,
            }]);
            self.status(key, status).await;
        }
        None
    }

    fn adopt_context(&self, key: &ThreadKey, context: &str) {
        self.threads.update(key, |t| {
            if t.context_id.as_deref() != Some(context) {
                t.context_id = Some(context.to_owned());
            }
        });
    }

    /// Say in the thread what came of a turn, and remember the task.
    async fn report(
        &self,
        key: &ThreadKey,
        thread: &A2aThread,
        attribution: &Attribution,
        task_id: Option<String>,
        outcome: Outcome,
    ) {
        let asker = thread.asker.clone();
        match outcome {
            Outcome::NeedsInput(state, prompt) => {
                self.threads.update(key, |t| t.task_id = task_id.clone());
                let prompt = if prompt.trim().is_empty() {
                    "The agent needs more input to go on.".to_owned()
                } else {
                    prompt
                };
                let body = match state {
                    TaskState::AuthRequired => format!("The agent needs authorization: {prompt}"),
                    _ => prompt,
                };
                let mut question = NewEvent::new(
                    key.committee.clone(),
                    Kind::Question,
                    self.me.clone(),
                    cap(body),
                )
                .to(asker.clone())
                .in_thread(key.root);
                if let Some(current) = self.threads.get(key) {
                    question = question.with_meta(A2A_META_KEY, json!(current.persisted()));
                }
                self.post(question).await;
                if let Some(person) = asker.as_senator().filter(|s| self.people.is_person(s)) {
                    let mut status = StatusPayload::new(StatusState::Suspended);
                    status.escalated_to = Some(person.name().clone());
                    status.reason = Some("the A2A agent is waiting for input".to_owned());
                    self.status(key, status).await;
                } else {
                    // An agent asked: the question is pushed to it, and
                    // nothing here waits on this senator meanwhile.
                    let mut status = StatusPayload::new(StatusState::Active);
                    status.phase = Some("waiting for input".to_owned());
                    self.status(key, status).await;
                }
                return;
            }
            Outcome::Stopped => {
                if let (Some(task), Agent::Remote(client)) = (&task_id, &self.agent) {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(5),
                        client.cancel_task(task, Some(attribution)),
                    )
                    .await;
                }
                if self.threads.get(key).is_some_and(|t| t.closed) {
                    return;
                }
                let body =
                    "The senator stopped before the agent finished. Ask again once it is back.";
                self.answer(key, &asker, body.to_owned()).await;
                return;
            }
            Outcome::Completed(text) => {
                self.threads.update(key, |t| {
                    t.task_id = None;
                    if task_id.is_some() {
                        t.last_task_id = task_id.clone();
                    }
                });
                let body = if text.trim().is_empty() {
                    "The agent completed the task with no text.".to_owned()
                } else {
                    text
                };
                self.answer(key, &asker, body).await;
            }
            Outcome::Ended(state, text) => {
                self.threads.update(key, |t| {
                    t.task_id = None;
                    if task_id.is_some() {
                        t.last_task_id = task_id.clone();
                    }
                });
                let body = if text.trim().is_empty() {
                    format!("The A2A task {state}.")
                } else {
                    format!("The A2A task {state}: {text}")
                };
                self.answer(key, &asker, body).await;
            }
            Outcome::TimedOut => {
                if let (Some(task), Agent::Remote(client)) = (&task_id, &self.agent) {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(5),
                        client.cancel_task(task, Some(attribution)),
                    )
                    .await;
                }
                self.threads.update(key, |t| t.task_id = None);
                let minutes = self.config.turn_timeout.as_secs().div_ceil(60);
                self.answer(
                    key,
                    &asker,
                    format!(
                        "The agent did not finish within {minutes} min; the task was canceled."
                    ),
                )
                .await;
            }
            Outcome::Error(error) => {
                self.answer(
                    key,
                    &asker,
                    format!("Could not get an answer from the agent: {error}"),
                )
                .await;
            }
        }
        let mut done = StatusPayload::new(StatusState::Active);
        done.phase = Some("answered".to_owned());
        self.status(key, done).await;
    }

    async fn answer(&self, key: &ThreadKey, asker: &Address, body: String) {
        let mut answer = NewEvent::new(
            key.committee.clone(),
            Kind::Answer,
            self.me.clone(),
            cap(body),
        )
        .to(asker.clone())
        .in_thread(key.root);
        if matches!(self.agent, Agent::Remote(_))
            && let Some(current) = self.threads.get(key)
        {
            answer = answer.with_meta(A2A_META_KEY, json!(current.persisted()));
        }
        self.post(answer).await;
    }

    async fn status(&self, key: &ThreadKey, status: StatusPayload) {
        let event = NewEvent::new(
            key.committee.clone(),
            Kind::Status,
            self.me.clone(),
            status_body(&status),
        )
        .in_thread(key.root)
        .with_meta(StatusPayload::META_KEY, json!(status));
        if let Err(error) = self.api.append(&event).await {
            // A thread not addressed to this senator takes no status from
            // it; that costs only the card.
            tracing::debug!(committee = %key.committee, root = %key.root, "status not posted: {error:#}");
        }
    }

    async fn post(&self, event: NewEvent) {
        let (committee, thread) = (event.committee.clone(), event.thread);
        if let Err(error) = self.api.append(&event).await {
            tracing::warn!(%committee, ?thread, "could not post in the thread: {error:#}");
        }
    }
}

/// The terminal receipt a turn's outcome earns, from the A2A task's
/// protocol state alone: `completed` for a task that completed; `failed`
/// for one that failed, was canceled or rejected. A direct message, the
/// agent's text, a timeout, an error or a stop earn none.
fn terminal_phase(outcome: &Outcome, terminal: Option<&TaskState>) -> Option<BatchReceiptPhase> {
    match (outcome, terminal?) {
        (Outcome::Completed(_), TaskState::Completed) => Some(BatchReceiptPhase::Completed),
        (Outcome::Ended(..), TaskState::Failed | TaskState::Canceled | TaskState::Rejected) => {
            Some(BatchReceiptPhase::Failed)
        }
        _ => None,
    }
}

/// What came of a turn.
#[derive(Debug)]
enum Outcome {
    Completed(String),
    NeedsInput(TaskState, String),
    Ended(TaskState, String),
    TimedOut,
    Error(String),
    /// Shut down, or the thread was closed.
    Stopped,
}

/// One turn's accumulated task, artifacts and progress reporting.
struct Progress {
    task_id: Option<String>,
    /// The task's terminal protocol state, once it reached one.
    terminal: Option<TaskState>,
    artifacts: Vec<(String, Artifact)>,
    debounce: Duration,
    last: Option<(String, Instant)>,
}

impl Progress {
    fn new(debounce: Duration) -> Self {
        Self {
            task_id: None,
            terminal: None,
            artifacts: Vec::new(),
            debounce,
            last: None,
        }
    }

    fn artifact(&mut self, artifact: Artifact, append: bool) {
        match self
            .artifacts
            .iter_mut()
            .find(|(id, _)| !id.is_empty() && *id == artifact.artifact_id)
        {
            Some((_, have)) if append => have.parts.extend(artifact.parts),
            Some((_, have)) => *have = artifact,
            None => self
                .artifacts
                .push((artifact.artifact_id.clone(), artifact)),
        }
    }

    fn artifacts_text(&self) -> String {
        self.artifacts
            .iter()
            .map(|(_, a)| parts_text(&a.parts))
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// The step label to report now, if one is due: a new label, and not
    /// sooner than the debounce after the last.
    fn due(&mut self, state: &TaskState, text: Option<&str>) -> Option<String> {
        let label = truncate(
            &senate_core::duty::normalize(text.unwrap_or(&format!("The agent is {state}"))),
            senate_core::task::MAX_LABEL_CHARS,
        );
        let now = Instant::now();
        if let Some((last, at)) = &self.last
            && (*last == label || now.duration_since(*at) < self.debounce)
        {
            return None;
        }
        self.last = Some((label.clone(), now));
        Some(label)
    }
}

/// Follow one committee's log until shutdown.
async fn follow(
    inner: Arc<Inner>,
    committee: CommitteeId,
    mut after: Seq,
    shutdown: CancellationToken,
) {
    let mut held: BTreeMap<Seq, (Event, Instant)> = BTreeMap::new();
    let (initial_backoff, max_backoff) = inner.config.stream_backoff;
    let mut backoff = initial_backoff;
    let mut beat = tokio::time::interval(inner.config.heartbeat);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut saved = after;
    'connect: loop {
        let stream = tokio::select! {
            () = shutdown.cancelled() => break 'connect,
            stream = inner.api.stream(&committee, after, inner.senator()) => stream,
        };
        match stream {
            Ok(mut stream) => {
                if let Some(connection) = &inner.connection {
                    connection.send_replace(Connection::Online);
                }

                let mut deadline = Instant::now() + KEEPALIVE;
                loop {
                    tokio::select! {
                        () = shutdown.cancelled() => break 'connect,
                        _ = beat.tick() => {
                            inner.beat(&committee, after, &mut saved).await;
                        }
                        _ = tick.tick() => {
                            release_expired(&inner, &mut held, &shutdown);
                            if Instant::now() >= deadline {
                                tracing::debug!(%committee, "the stream went quiet; reopening");
                                break;
                            }
                        }
                        item = stream.next() => match item {
                            Some(Ok(StreamItem::Ping)) => { backoff = initial_backoff; deadline = Instant::now() + KEEPALIVE; },
                            Some(Ok(StreamItem::Event(event))) => {
                                backoff = initial_backoff;
                                deadline = Instant::now() + KEEPALIVE;
                                if event.seq <= after {
                                    continue;
                                }
                                after = event.seq;
                                inner.observe(*event, &mut held, &shutdown).await;
                            }
                            Some(Err(error)) => {
                                tracing::warn!(%committee, "the stream failed: {error:#}");
                                break;
                            }
                            None => break,
                        },
                    }
                }
            }
            Err(error) => tracing::warn!(%committee, "could not open the stream: {error:#}"),
        }
        if let Some(connection) = &inner.connection {
            connection.send_replace(Connection::Disconnected);
        }
        tokio::select! {
            () = shutdown.cancelled() => break 'connect,
            () = tokio::time::sleep(backoff) => {}
        }
        backoff = backoff.saturating_mul(2).min(max_backoff);
    }
    if saved != after
        && let Err(error) = inner
            .api
            .put_cursor(&committee, api::CURSOR_DELIVERED, inner.senator(), after)
            .await
    {
        tracing::warn!(%committee, "could not save the cursor: {error:#}");
    }
    if let Err(error) = inner
        .api
        .heartbeat(&committee, &inner.heartbeat(after, true))
        .await
    {
        tracing::warn!(%committee, "could not say the senator left: {error:#}");
    }
}

/// Roots held for triage whose wait is over go through, as `unsure`.
fn release_expired(
    inner: &Arc<Inner>,
    held: &mut BTreeMap<Seq, (Event, Instant)>,
    shutdown: &CancellationToken,
) {
    let now = Instant::now();
    let expired: Vec<Seq> = held
        .iter()
        .filter(|(_, (_, until))| *until <= now)
        .map(|(seq, _)| *seq)
        .collect();
    for seq in expired {
        if let Some((event, _)) = held.remove(&seq) {
            inner.dispatch(event, shutdown);
        }
    }
}

impl Inner {
    async fn beat(&self, committee: &CommitteeId, after: Seq, saved: &mut Seq) {
        if let Err(error) = self
            .api
            .heartbeat(committee, &self.heartbeat(after, false))
            .await
        {
            tracing::debug!(%committee, "heartbeat failed: {error:#}");
        }
        if *saved != after {
            match self
                .api
                .put_cursor(committee, api::CURSOR_DELIVERED, self.senator(), after)
                .await
            {
                Ok(()) => *saved = after,
                Err(error) => tracing::debug!(%committee, "saving the cursor: {error:#}"),
            }
        }
    }

    /// One event off the stream, in log order.
    async fn observe(
        self: &Arc<Self>,
        event: Event,
        held: &mut BTreeMap<Seq, (Event, Instant)>,
        shutdown: &CancellationToken,
    ) {
        let key = ThreadKey {
            committee: event.committee.clone(),
            root: event.thread.unwrap_or(event.seq),
        };
        if event.kind == Kind::Status {
            if let Some(status) = StatusPayload::of(&event)
                && (status.takeover.is_some() || status.state == StatusState::Archived)
            {
                held.remove(&key.root);
                self.close(&key);
            }
            return;
        }
        if event.from == Address::Speaker
            && event.kind == Kind::Note
            && event.thread.is_some()
            && let Some(triage) = TriagePayload::of(&event)
        {
            if let Some((root, _)) = held.remove(&key.root) {
                match triage.verdict {
                    TriageVerdict::NeedsHuman => {
                        tracing::info!(committee = %key.committee, root = %key.root, "left for a person by triage");
                    }
                    TriageVerdict::Agent | TriageVerdict::Unsure => self.dispatch(root, shutdown),
                }
            }
            return;
        }
        if !self.is_for_me(&event).await {
            return;
        }
        if self.triaged && needs_triage(&event, &self.people) {
            let until = Instant::now() + Duration::from_secs(TRIAGE_WAIT_SECS);
            held.insert(event.seq, (event, until));
            return;
        }
        self.dispatch(event, shutdown);
    }
}

/// Who wrote `event` in the sense that matters for a reply: the party
/// spoken for, else the writer.
fn author(event: &Event) -> &Address {
    event.on_behalf_of.as_ref().unwrap_or(&event.from)
}

fn names_unknown_address(event: &Event) -> bool {
    std::iter::once(&event.from)
        .chain(&event.to)
        .chain(&event.on_behalf_of)
        .any(|a| matches!(a, Address::Other(_)))
}

fn non_empty(text: String) -> Option<String> {
    (!text.trim().is_empty()).then_some(text)
}

/// A task title from the root's first line.
fn title_of(body: &str) -> String {
    let line = body.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    truncate(
        &senate_core::duty::normalize(line),
        senate_core::task::MAX_TITLE_CHARS,
    )
}

fn cap(body: String) -> String {
    if body.chars().count() <= MAX_ANSWER_CHARS {
        return body;
    }
    let mut cut: String = body.chars().take(MAX_ANSWER_CHARS).collect();
    cut.push_str("\n\n[cut: the agent's reply was longer than Senate takes in one message]");
    cut
}

fn status_body(status: &StatusPayload) -> String {
    let mut body = format!("Task {}", status.state.as_str());
    if let Some(phase) = &status.phase {
        body.push_str(&format!(": {phase}"));
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_tasks_terminal_state_ends_an_action() {
        use senate_core::BatchReceiptPhase as Phase;
        let done = || Outcome::Completed("all good".into());
        assert_eq!(
            terminal_phase(&done(), Some(&TaskState::Completed)),
            Some(Phase::Completed)
        );
        // A direct message or a local runtime's text: no task state.
        assert_eq!(terminal_phase(&done(), None), None);
        for state in [TaskState::Failed, TaskState::Canceled, TaskState::Rejected] {
            assert_eq!(
                terminal_phase(&Outcome::Ended(state.clone(), String::new()), Some(&state)),
                Some(Phase::Failed),
                "{state}"
            );
        }
        // Never on a timeout, an error, a stop or a wait for input, whatever
        // the last state seen.
        for outcome in [
            Outcome::TimedOut,
            Outcome::Error("connection reset".into()),
            Outcome::Stopped,
            Outcome::NeedsInput(TaskState::InputRequired, "name?".into()),
        ] {
            assert_eq!(
                terminal_phase(&outcome, Some(&TaskState::Completed)),
                None,
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn progress_debounces_and_dedupes() {
        let mut p = Progress::new(Duration::from_secs(3600));
        assert_eq!(
            p.due(&TaskState::Working, Some("reading")),
            Some("reading".to_owned())
        );
        assert_eq!(p.due(&TaskState::Working, Some("reading")), None);
        assert_eq!(p.due(&TaskState::Working, Some("writing")), None);
        let mut p = Progress::new(Duration::ZERO);
        assert!(p.due(&TaskState::Working, None).is_some());
        assert_eq!(p.due(&TaskState::Working, None), None);
        assert!(p.due(&TaskState::Working, Some("next")).is_some());
    }

    #[test]
    fn artifacts_append_by_id() {
        let mut p = Progress::new(Duration::ZERO);
        let chunk = |id: &str, text: &str| Artifact {
            artifact_id: id.into(),
            parts: vec![crate::protocol::Part::text(text)],
            ..Artifact::default()
        };
        p.artifact(chunk("a", "one"), false);
        p.artifact(chunk("a", "two"), true);
        p.artifact(chunk("b", "three"), false);
        p.artifact(chunk("b", "four"), false);
        assert_eq!(p.artifacts_text(), "one\n\ntwo\n\nfour");
    }

    #[test]
    fn titles_and_caps() {
        assert_eq!(title_of("\n  Plan a  route\nmore"), "Plan a route");
        let long = "x".repeat(MAX_ANSWER_CHARS + 5);
        assert!(cap(long).ends_with("one message]"));
    }
}
