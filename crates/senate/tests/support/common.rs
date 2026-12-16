//! Test support: a fake Senate server (the subset of `senate_core::api`
//! the bridge uses), a fake Claude inbox socket, and a harness that runs the
//! daemon against both in a temp `SENATE_HOME`. Nothing here touches the
//! real home directory or any real Claude Code session.
//!
//! The fake server authenticates people, not agents: a token names a person,
//! and everything done as an agent names it in the query (`?senator=`,
//! `?agent=`) or in the body (`from`, `Heartbeat::agent`). It seats an agent
//! on first contact, owned by the person who first acts as it, and resolves
//! `senator::*` against the agents it has seated, refusing an ambiguous one
//! with the candidates, as `senate_core::api` says the real server does. It
//! answers `GET /v1/resolve` for itself: a Senate named `senate` (or
//! [`FakeServer::set_senate`]) with no Senate above.

#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]
// Handlers return a ready `Response` as their error, as axum handlers do.
#![allow(clippy::result_large_err)]

#[path = "common/fixed_seat.rs"]
mod fixed_seat;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use senate_bridge::hook::{HookEnv, HookKind, HookTimeouts};
use senate_bridge::local::Listener as UnixListener;
use senate_bridge::state::Store;
use senate_bridge::{BridgeConfig, DaemonHandle, DaemonOptions, Paths, Timing, daemon};
use senate_core::api::{
    ApiError, AppendResponse, CheckpointQuery, Cursor, CursorQuery, DEFAULT_SEARCH, EPOCH_HEADER,
    EventsQuery, Heartbeat, MAX_SEARCH, Me, ResolveQuery, Resolved, SearchQuery, SearchResults,
    StreamQuery, ThreadsQuery,
};
use senate_core::hub::{matches_terms, search_terms};
use senate_core::{
    Address, Brief, CommitteeId, Event, Kind, Locale, Locator, Name, NewEvent, Principal, Roster,
    SenatePath, SenatorName, Seq, Source,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_stream::wrappers::ReceiverStream;

// A fake Codex app-server on a Unix socket (`codex.listen`).
#[cfg(unix)]
#[path = "common/fake_codex.rs"]
pub mod fake_codex;

// ---- addresses and events ---------------------------------------------------

pub fn committee() -> CommitteeId {
    CommitteeId::new("refund-v2").unwrap()
}

pub fn name(h: &str) -> Name {
    Name::new(h).unwrap()
}

pub fn path(p: &str) -> SenatorName {
    p.parse().unwrap()
}

/// `senator::<p>`: a person (`alice`) or an agent (`claude`).
pub fn senator(p: &str) -> Address {
    Address::senator(&path(p))
}

/// The Claude Code agent `person` runs: alice's (whose machine the harness
/// is) is `senator::claude`, the name her sessions speak as by default;
/// another person's is `senator::copilot`, since an agent's name is one
/// flat name and one person runs it.
pub fn claude(person: &str) -> Address {
    senator(if person == "alice" {
        "claude"
    } else {
        "copilot"
    })
}

/// The Codex agent `person` runs: alice's is `senator::codex`; another
/// person's is `senator::aider`.
pub fn codex(person: &str) -> Address {
    senator(if person == "alice" { "codex" } else { "aider" })
}

/// The person `senator::<person>`.
pub fn person(person: &str) -> Address {
    senator(person)
}

/// The Speaker relaying "tell alice's agent …" on behalf of senator::pm.
pub fn relayed_question(body: &str) -> NewEvent {
    NewEvent::new(committee(), Kind::Question, Address::Speaker, body)
        .on_behalf_of(person("pm"))
        .to(claude("alice"))
}

/// The Speaker relaying a question from senator::pm to `to`.
pub fn relayed_to(to: Address, body: &str) -> NewEvent {
    NewEvent::new(committee(), Kind::Question, Address::Speaker, body)
        .on_behalf_of(person("pm"))
        .to(to)
}

pub fn question(from: Address, to: Address, body: &str) -> NewEvent {
    NewEvent::new(committee(), Kind::Question, from, body).to(to)
}

pub fn note(from: Address, body: &str) -> NewEvent {
    NewEvent::new(committee(), Kind::Note, from, body)
}

/// Where a chat gateway says a message came from.
pub fn chat_source() -> Source {
    Source {
        platform: "chat".into(),
        group_id: "backend".into(),
        group_name: Some("退款 v2 · 后端群".into()),
        simulated: false,
        sender_is_bot: false,
        sender_bot_id: None,
        simulated_by: None,
    }
}

/// Poll `f` until it returns `Some`, or panic after `timeout`.
pub async fn eventually<T>(what: &str, timeout: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub const WAIT: Duration = Duration::from_secs(10);

/// Publish a complete argv witness for the current Claude host. A restore
/// can reuse the native ID but always gets a different host directory.
pub const RECORD_HOSTED_ARGV: &str = r#"
if [ -n "$SENATE_HOSTED_CLAUDE" ]; then
    argv=".fixture-argv-$SENATE_HOSTED_CLAUDE"
    printf '%s\n' "$@" > "$argv.tmp" && mv "$argv.tmp" "$argv" || exit 1
fi
"#;

/// Native agy still reads these two files. Leave its settings absent so
/// the hosted grant must come from the per-session file.
#[cfg(unix)]
pub fn native_agy_profile(h: &Harness) {
    let dir = h.paths.home().join("fixture-agy-profile/.gemini");
    let plan = senate_bridge::install::agy::plan(&dir, env!("CARGO_BIN_EXE_senate")).unwrap();
    for file in [plan.mcp, plan.hooks] {
        std::fs::create_dir_all(file.path.parent().unwrap()).unwrap();
        std::fs::write(file.path, file.after.to_string()).unwrap();
    }
}

#[cfg(unix)]
pub fn shared_codex_profile(h: &Harness) {
    let dir = h.paths.home().join("fixture-codex-profile");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.canonicalize().unwrap().join("config.toml");
    let plan = senate_bridge::install::codex::plan(&path, env!("CARGO_BIN_EXE_senate")).unwrap();
    std::fs::write(path, plan.after).unwrap();
}

/// A stand-in for agy: it records its argv, then does what agy does on its
/// first prompt, running Senate's SessionStart hook with the conversation
/// it picked, and records what the hook printed.
#[cfg(unix)]
pub fn agy_fixture(dir: &std::path::Path, conversation: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    const BIN: &str = env!("CARGO_BIN_EXE_senate");
    let fixture = dir.join("fixture-agy");
    std::fs::write(
        &fixture,
        format!(
            r#"#!/bin/sh
case "$1" in
    models) printf 'gemini-3.8-flash-low\tGemini Flash (low)\ngemini-3.8-flash-high\tGemini Flash (high)\n'; exit ;;
    --help) echo '--settings --add-dir --prompt-interactive --conversation'; exit ;;
    --prompt-interactive=?*) conversation={conversation} ;;
    --conversation=?*) conversation="${{1#--conversation=}}" ;;
    *) exit 64 ;;
esac
argv=".fixture-argv-$SENATE_HOSTED_AGY"
printf '%s\n' "$@" > "$argv.tmp" && mv "$argv.tmp" "$argv" || exit 1
printf '{{"conversationId":"%s","cwd":"%s"}}' "$conversation" "$PWD" \
    | {BIN:?} hook session-start --runtime agy > ".fixture-hook.tmp" \
    && mv .fixture-hook.tmp .fixture-hook
case "$1" in
    --prompt-interactive=*)
        printf '{{"conversationId":"%s","cwd":"%s","lastUserInput":" ","invocationNum":0}}' "$conversation" "$PWD" | {BIN:?} hook user-prompt-submit --runtime agy > .fixture-terminate
        printf '{{"conversationId":"%s","cwd":"%s","terminationReason":"TERMINAL_CUSTOM_HOOK"}}' "$conversation" "$PWD" | {BIN:?} hook stop --runtime agy > .fixture-end.tmp && mv .fixture-end.tmp .fixture-ended ;;
esac
while IFS= read -r line; do
    case "$line" in
        paint) printf 'fixture TUI\n' ;;
        q) exit 0 ;;
    esac
done
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o700)).unwrap();
    fixture
}

pub async fn hosted_fixture_argv(terminal: &Path, cwd: &Path, timeout: Duration) -> Vec<String> {
    let host = terminal
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap();
    let witness = cwd.join(format!(".fixture-argv-{host}"));
    let argv = eventually(
        &format!("TUI argv at {}", witness.display()),
        timeout,
        || match std::fs::read_to_string(&witness) {
            Ok(argv) => Some(argv),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => panic!("reading {}: {error}", witness.display()),
        },
    )
    .await;
    argv.lines().map(str::to_owned).collect()
}

// ---- fake server ------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct StreamOpen {
    pub committee: String,
    /// The authenticated person.
    pub person: String,
    /// The agent whose connection it is (`?senator=`).
    pub senator: Option<String>,
    pub last_event_id: Option<String>,
    pub after: u64,
    pub accepted: bool,
    /// Refused with 409 `cursor_ahead`.
    pub ahead: bool,
}

struct AppendBarrier {
    body_fragment: String,
    arrived: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

pub struct Inner {
    pub events: BTreeMap<String, Vec<Event>>,
    pub reject_appends: bool,
    pub reject_append_containing: Option<String>,
    /// Roots a test puts on the Speaker's desk and why they wait, beside
    /// the requests to the Speaker that carry an intended seat.
    pub desk_awaiting: BTreeMap<(String, Seq), senate_core::Awaiting>,
    append_barrier: Option<AppendBarrier>,
    pub transient_append_delay: Option<Duration>,
    pub transient_append_attempts: usize,
    pub secretary_reminders: Vec<senate_core::secretary_work::SecretaryReminder>,
    pub secretary_reminder_polls: usize,
    pub lose_approval_ack: bool,
    pub hosted_approval_appends: usize,
    pub reject_approval_archive: bool,
    pub approval_archive_attempts: usize,
    /// `(committee, seq)` → the JSON served in place of the stored event.
    pub raw: HashMap<(String, u64), String>,
    /// `(committee, whose, name)`: `whose` is the senator in the query, else
    /// the authenticated person.
    pub cursors: HashMap<(String, String, String), Seq>,
    /// `(committee, person, heartbeat)`.
    pub heartbeats: Vec<(String, String, Heartbeat)>,
    pub stream_opens: Vec<StreamOpen>,
    /// `(committee, senator or person)` → open streams.
    pub active: HashMap<(String, String), usize>,
    /// Who sits here; agents are seated on first contact.
    pub roster: Roster,
    pub aliases: senate_core::alias::CommitteeAliases,
    pub alias_delay: Duration,
    pub alias_lookup_delay: Duration,
    /// Answer as a server older than per-committee aliases: no
    /// `/v1/committee-aliases`, only the Senate-wide `/v1/aliases`.
    pub old_aliases: bool,
    /// The Senate's name `/v1/me` gives.
    pub senate: Name,
    /// The Senate above, as `/v1/me` gives it.
    pub parent: Option<SenatePath>,
    /// Who `/v1/me` says holds the Speaker's seat; unset: nobody.
    pub speaker: Option<senate_core::SpeakerSeat>,
    /// The chair and its connection, for tests that exercise role routing.
    pub chair: Option<(SenatorName, bool)>,
    /// The archived committees (`PUT …/archive`), as `/v1/me` lists them.
    pub archived: Vec<CommitteeId>,
    /// `/v1/secretaries`: principal → its secretaries, in order.
    pub secretaries: senate_core::api::Secretaries,
    /// Refuse this many `PUT /v1/secretaries/…` with a 503 first.
    pub refuse_secretaries: usize,
    pub unseated: Option<SenatorName>,
    /// What `/v1/me` says about a Speaker judging roots here.
    pub triaged: bool,
    pub offline: bool,
    pub refuse_read_cursor: bool,
    /// When set, only this senator can open a new event stream.
    pub only_stream: Option<String>,
    /// Sent as `x-senate-epoch` on every `/v1` response; empty sends none.
    pub epoch: String,
    /// Every `GET .../search`: `(committee, q, limit)`.
    pub searches: Vec<(String, String, Option<usize>)>,
    /// `GET .../brief` answers 500 while set.
    pub brief_broken: bool,
    /// `GET .../threads?include_discussions` served: what only the chair
    /// ledger asks for.
    pub discussion_reads: usize,
    /// `GET .../batch-context` answers 503 while set.
    pub batch_context_broken: bool,
    /// How many `GET .../batch-context` were asked.
    pub batch_contexts: usize,
    /// The next brief handler signals arrival and waits for release.
    brief_gate: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    /// Every `GET /v1/resolve`: `(name, committee)`.
    pub resolves: Vec<(String, Option<String>)>,
}

impl Inner {
    /// This Senate's path.
    fn senate_path(&self) -> SenatePath {
        match &self.parent {
            Some(p) => p.clone().absolute().child(self.senate.clone()).unwrap(),
            None => SenatePath::top(self.senate.clone()).unwrap(),
        }
    }

    fn json_of(&self, committee: &str, e: &Event) -> String {
        self.raw
            .get(&(committee.to_string(), e.seq.0))
            .cloned()
            .unwrap_or_else(|| serde_json::to_string(e).unwrap())
    }

    fn head(&self, committee: &str) -> u64 {
        self.events.get(committee).map_or(0, |v| v.len() as u64)
    }
}

pub struct FakeState {
    pub inner: Mutex<Inner>,
    /// Live events with the JSON to send for each.
    live: broadcast::Sender<(Event, String)>,
    kill: watch::Sender<u64>,
    /// token → person.
    tokens: HashMap<String, String>,
    committees: Vec<CommitteeId>,
}

impl FakeState {
    /// Store `ev`; `edit` turns its JSON into what the server will serve.
    fn store_with(
        &self,
        ev: NewEvent,
        broadcast: bool,
        edit: Option<&dyn Fn(&mut Value)>,
    ) -> (Event, bool) {
        let mut inner = self.inner.lock().unwrap();
        let committee = ev.committee.to_string();
        let log = inner.events.entry(committee.clone()).or_default();
        if let Some(existing) = log.iter().find(|e| e.id == ev.id) {
            return (existing.clone(), true);
        }
        let seq = Seq(log.len() as u64 + 1);
        let event = ev.into_event(seq, Utc::now());
        log.push(event.clone());
        if let Some(edit) = edit {
            let mut v = serde_json::to_value(&event).unwrap();
            edit(&mut v);
            inner.raw.insert((committee.clone(), seq.0), v.to_string());
        }
        let data = inner.json_of(&committee, &event);
        drop(inner);
        if broadcast {
            // No receivers just means no stream is open.
            let _ = self.live.send((event.clone(), data));
        }
        (event, false)
    }

    fn store(&self, ev: NewEvent, broadcast: bool) -> (Event, bool) {
        self.store_with(ev, broadcast, None)
    }
}

pub struct FakeServer {
    pub url: String,
    pub state: Arc<FakeState>,
    task: JoinHandle<()>,
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn api_error(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(ApiError::new(code, message))).into_response()
}

/// May `person` act as `senator` here? Seats an agent on first contact,
/// owned by `person`.
fn act_as(st: &FakeState, person: &str, senator: &SenatorName) -> Result<(), Response> {
    let mut inner = st.inner.lock().unwrap();
    inner
        .roster
        .may_act_as(&name(person), senator)
        .map_err(|e| api_error(StatusCode::FORBIDDEN, "forbidden", &e.to_string()))?;
    if !inner.roster.is_person(senator) {
        let _ = inner.roster.seat(senator.clone(), &name(person));
    }
    Ok(())
}

fn cursor_ahead() -> Response {
    api_error(
        StatusCode::CONFLICT,
        "cursor_ahead",
        "after is beyond the committee's head",
    )
}

fn auth(st: &FakeState, headers: &HeaderMap) -> Result<String, Response> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .and_then(|t| st.tokens.get(t).cloned())
        .ok_or_else(|| api_error(StatusCode::UNAUTHORIZED, "unauthorized", "bad token"))
}

type St = State<Arc<FakeState>>;

async fn add_epoch(State(st): St, mut resp: Response) -> Response {
    let epoch = st.inner.lock().unwrap().epoch.clone();
    if !epoch.is_empty() {
        resp.headers_mut()
            .insert(EPOCH_HEADER, HeaderValue::from_str(&epoch).unwrap());
    }
    resp
}

async fn aliases(State(st): St, headers: HeaderMap) -> Response {
    if let Err(error) = auth(&st, &headers) {
        return error;
    }
    let delay = st.inner.lock().unwrap().alias_lookup_delay;
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let inner = st.inner.lock().unwrap();
    if inner.old_aliases {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(inner.aliases.clone()).into_response()
}

async fn flat_aliases(State(st): St, headers: HeaderMap) -> Response {
    if let Err(error) = auth(&st, &headers) {
        return error;
    }
    Json(st.inner.lock().unwrap().aliases.flat()).into_response()
}

async fn alias(
    State(st): St,
    UrlPath(primary): UrlPath<SenatorName>,
    headers: HeaderMap,
    Json(request): Json<senate_core::api::SetAlias>,
) -> Response {
    let delay = st.inner.lock().unwrap().alias_delay;
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let person = match auth(&st, &headers) {
        Ok(person) => person,
        Err(error) => return error,
    };
    let on = request.committee.clone().unwrap_or_else(committee);
    {
        let inner = st.inner.lock().unwrap();
        if inner.roster.knows(&request.alias)
            || inner
                .aliases
                .get(&on, &request.alias)
                .is_some_and(|p| p != &primary)
        {
            return api_error(StatusCode::CONFLICT, "conflict", "name is already taken");
        }
    }
    if let Err(error) = act_as(&st, &person, &primary) {
        return error;
    }
    let mut inner = st.inner.lock().unwrap();
    if let Err(error) = inner.aliases.set(&on, request.alias.clone(), primary) {
        return api_error(StatusCode::CONFLICT, "conflict", &error.to_string());
    }
    Json(request.alias).into_response()
}

/// Remove `alias` while it stands for `primary`, like the server.
async fn remove_alias(
    State(st): St,
    UrlPath((primary, alias)): UrlPath<(SenatorName, SenatorName)>,
    headers: HeaderMap,
    Query(query): Query<senate_core::api::RemoveAlias>,
) -> Response {
    if let Err(error) = auth(&st, &headers) {
        return error;
    }
    let on = query.committee.unwrap_or_else(committee);
    let mut inner = st.inner.lock().unwrap();
    // A server from before aliases could be removed has no such route.
    if inner.old_aliases {
        return StatusCode::NOT_FOUND.into_response();
    }
    if inner.aliases.get(&on, &alias) == Some(&primary) {
        inner.aliases.remove(&on, &alias);
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn secretaries(State(st): St, headers: HeaderMap) -> Response {
    if let Err(error) = auth(&st, &headers) {
        return error;
    }
    Json(st.inner.lock().unwrap().secretaries.clone()).into_response()
}

async fn set_secretaries(
    method: axum::http::Method,
    State(st): St,
    UrlPath(principal): UrlPath<SenatorName>,
    headers: HeaderMap,
    Json(request): Json<senate_core::api::SetSecretaries>,
) -> Response {
    if let Err(error) = auth(&st, &headers) {
        return error;
    }
    let mut inner = st.inner.lock().unwrap();
    if inner.refuse_secretaries > 0 {
        inner.refuse_secretaries -= 1;
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "injected secretaries refusal",
        );
    }
    // POST adds to the list (`spawn --secretary`), PUT replaces it, as the
    // server does; the roster's desk follows.
    let mut list = if method == axum::http::Method::POST {
        inner
            .secretaries
            .get(&principal)
            .cloned()
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    for secretary in request.secretaries {
        if !list.contains(&secretary) {
            list.push(secretary);
        }
    }
    let _ = inner
        .roster
        .set_secretaries(principal.clone(), list.clone());
    if list.is_empty() {
        inner.secretaries.remove(&principal);
    } else {
        inner.secretaries.insert(principal, list);
    }
    Json(inner.secretaries.clone()).into_response()
}

/// Unseat (or seat again) like the server: the change in the log, and the
/// seat's status after it.
async fn set_seat(
    State(st): St,
    UrlPath(committee): UrlPath<CommitteeId>,
    headers: HeaderMap,
    Json(request): Json<senate_core::api::SetCommitteeSeat>,
) -> Response {
    let person = match auth(&st, &headers) {
        Ok(person) => person,
        Err(error) => return error,
    };
    let change = senate_core::CommitteeSeatChange {
        senator: request.senator.clone(),
        action: request.action,
        by: name(&person),
    };
    let (event, duplicate) = st.store(change.event(committee.clone(), request.id), true);
    st.inner.lock().unwrap().unseated = match request.action {
        senate_core::CommitteeSeatAction::Unseat => Some(request.senator.clone()),
        senate_core::CommitteeSeatAction::Join => None,
    };
    Json(senate_core::api::CommitteeSeatInfo {
        committee,
        senator: request.senator,
        action: request.action,
        seq: event.seq,
        duplicate,
        removed_aliases: Vec::new(),
    })
    .into_response()
}

async fn set_chair(
    State(st): St,
    UrlPath(committee): UrlPath<CommitteeId>,
    headers: HeaderMap,
    Json(request): Json<senate_core::api::SetChair>,
) -> Response {
    if let Err(error) = auth(&st, &headers) {
        return error;
    }
    st.inner.lock().unwrap().chair = Some((request.senator.clone(), true));
    Json(senate_core::api::ChairInfo {
        committee,
        chair: Some(request.senator),
        source: None,
    })
    .into_response()
}

/// `PUT /v1/committees/{committee}/archive`, like the server: the Speaker
/// in person only.
async fn archive(
    State(st): St,
    UrlPath(committee): UrlPath<String>,
    headers: HeaderMap,
    Json(request): Json<senate_core::api::SetCommitteeArchive>,
) -> Response {
    let person = match auth(&st, &headers) {
        Ok(person) => person,
        Err(error) => return error,
    };
    let mut inner = st.inner.lock().unwrap();
    let speaker = inner.roster.office().is_some_and(|office| {
        office.kind == senate_core::SenatorKind::Person
            && office.speaker.name().name().as_str() == person
    });
    if !speaker {
        return api_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "only the Speaker in person archives or unarchives a committee",
        );
    }
    let committee = CommitteeId::new(committee).unwrap();
    let was = inner.archived.contains(&committee);
    if request.archived && !was {
        inner.archived.push(committee.clone());
    } else if !request.archived && was {
        inner.archived.retain(|c| c != &committee);
    }
    Json(senate_core::api::CommitteeArchiveInfo {
        committee,
        archived: request.archived,
        seq: (request.archived != was).then_some(Seq(1)),
    })
    .into_response()
}

async fn me(State(st): St, headers: HeaderMap) -> Response {
    match auth(&st, &headers) {
        Ok(h) => {
            let inner = st.inner.lock().unwrap();
            Json(Me {
                seat_duty_policy: Default::default(),
                managed_senators: vec![],
                private: vec![],
                person: name(&h),
                senate: inner.senate.clone(),
                parent: inner.parent.clone(),
                speaker: inner.speaker.clone(),
                office: inner.roster.office(),
                children: Vec::new(),
                people: inner.roster.people(),
                person_names: inner.roster.person_names(),
                agents: inner
                    .roster
                    .agents_of(&name(&h))
                    .into_iter()
                    .cloned()
                    .collect(),
                // Like the server: the committees configured, and every
                // committee with an event.
                committees: {
                    let mut committees = st.committees.clone();
                    for committee in inner.events.keys() {
                        if let Ok(id) = CommitteeId::new(committee)
                            && !committees.contains(&id)
                        {
                            committees.push(id);
                        }
                    }
                    committees.retain(|c| !inner.archived.contains(c));
                    committees
                },
                archived: inner.archived.clone(),
                epoch: inner.epoch.clone(),
                triaged: inner.triaged,
                version: None,
            })
            .into_response()
        }
        Err(r) => r,
    }
}

async fn append(
    State(st): St,
    UrlPath(committee): UrlPath<String>,
    headers: HeaderMap,
    Json(ev): Json<NewEvent>,
) -> Response {
    let who = match auth(&st, &headers) {
        Ok(h) => h,
        Err(r) => return r,
    };
    if ev.committee.as_str() != committee {
        return api_error(StatusCode::BAD_REQUEST, "bad_request", "committee mismatch");
    }
    let held = {
        let mut inner = st.inner.lock().unwrap();
        if inner
            .append_barrier
            .as_ref()
            .is_some_and(|barrier| ev.body.contains(&barrier.body_fragment))
        {
            inner.append_barrier.take()
        } else {
            None
        }
    };
    if let Some(barrier) = held {
        let _ = barrier.arrived.send(());
        let _ = barrier.release.await;
    }
    let temporary = {
        let mut inner = st.inner.lock().unwrap();
        if inner.transient_append_delay.is_some() {
            inner.transient_append_attempts += 1;
        }
        inner.transient_append_delay
    };
    if let Some(delay) = temporary {
        tokio::time::sleep(delay).await;
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "injected outage",
        );
    }
    let rejected = {
        let inner = st.inner.lock().unwrap();
        inner.reject_appends
            || inner
                .reject_append_containing
                .as_ref()
                .is_some_and(|text| ev.body.contains(text))
    };
    if rejected {
        return api_error(StatusCode::FORBIDDEN, "forbidden", "injected log refusal");
    }
    // As the real server does: the status that closes a hosted approval
    // notice is a bare archive, and one carrying anything more (a reason,
    // say) is refused. A bridge once sent such a status and never noticed.
    if ev.kind == Kind::Status
        && let Some(root) = ev.thread
    {
        let notice = st
            .inner
            .lock()
            .unwrap()
            .events
            .get(&committee)
            .is_some_and(|log| {
                log.iter().any(|e| {
                    e.seq == root
                        && e.meta.get(senate_core::meta::HOSTED_APPROVAL)
                            == Some(&Value::Bool(true))
                })
            });
        let bare = ev
            .meta
            .get(senate_core::meta::STATUS)
            .and_then(|v| serde_json::from_value::<senate_core::StatusPayload>(v.clone()).ok())
            == Some(senate_core::StatusPayload::new(
                senate_core::StatusState::Archived,
            ));
        if notice && !bare {
            return api_error(
                StatusCode::FORBIDDEN,
                "forbidden",
                "only the originating senator or the Speaker's office may archive this hosted approval notice",
            );
        }
    }
    // As the real server does: an agent proposes a decision, a person
    // decides.
    if ev.kind == Kind::Decision
        && st
            .inner
            .lock()
            .unwrap()
            .roster
            .people()
            .is_agent_address(&ev.from)
    {
        return api_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "agents propose decisions; people decide",
        );
    }
    let from = if ev.from == Address::Speaker {
        let inner = st.inner.lock().unwrap();
        ev.meta
            .get(senate_core::meta::ACTED_BY)
            .and_then(Value::as_str)
            .and_then(|value| value.parse::<SenatorName>().ok())
            .filter(|actor| {
                inner.roster.may_act_for_office(&name(&who), actor)
                    && inner
                        .roster
                        .office()
                        .is_some_and(|office| office.built_in.as_ref() != Some(actor))
            })
    } else {
        ev.from.as_senator().cloned()
    };
    let Some(from) = from else {
        return api_error(StatusCode::FORBIDDEN, "forbidden", "not your address");
    };
    if let Err(r) = act_as(&st, &who, &from) {
        return r;
    }
    let mut ev = ev;
    if ev.kind == Kind::Status && ev.meta.contains_key(senate_core::meta::HOSTED_APPROVAL) {
        let mut inner = st.inner.lock().unwrap();
        inner.approval_archive_attempts += 1;
        if inner.reject_approval_archive {
            return api_error(
                StatusCode::FORBIDDEN,
                "forbidden",
                "injected archive refusal",
            );
        }
    }
    let resolved = st.inner.lock().unwrap().roster.resolve_recipients(&ev.to);
    match resolved {
        Ok(to) => ev.to = to,
        Err(e) => {
            let refused = ApiError::from(&e);
            let status = if refused.code == "ambiguous_recipient" {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            return (status, Json(refused)).into_response();
        }
    }
    let lose_ack = ev
        .meta
        .get(senate_core::meta::HOSTED_APPROVAL)
        .and_then(Value::as_bool)
        == Some(true)
        && {
            let mut inner = st.inner.lock().unwrap();
            inner.hosted_approval_appends += 1;
            std::mem::take(&mut inner.lose_approval_ack)
        };
    let (event, duplicate) = st.store(ev, true);
    if lose_ack {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "injected lost append reply",
        );
    }
    Json(AppendResponse { event, duplicate }).into_response()
}

async fn seat_status(
    State(st): St,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if let Err(error) = auth(&st, &headers) {
        return error;
    }
    let unseated = st
        .inner
        .lock()
        .unwrap()
        .unseated
        .as_ref()
        .is_some_and(|seat| {
            query
                .get("senator")
                .is_some_and(|name| name == seat.as_str())
        });
    Json(senate_core::api::CommitteeSeatStatus { unseated }).into_response()
}

async fn secretary_session(
    State(st): St,
    UrlPath(principal): UrlPath<SenatorName>,
    headers: HeaderMap,
    Json(request): Json<senate_core::secretary_work::SetSecretarySession>,
) -> Response {
    if let Err(error) = auth(&st, &headers) {
        return error;
    }
    let team = if request.appointed {
        vec![request.senator]
    } else {
        vec![]
    };
    Json(BTreeMap::from([(principal, team)])).into_response()
}

async fn secretary_reminders(
    State(st): St,
    headers: HeaderMap,
    Json(senators): Json<Vec<SenatorName>>,
) -> Response {
    if let Err(error) = auth(&st, &headers) {
        return error;
    }
    let mut inner = st.inner.lock().unwrap();
    inner.secretary_reminder_polls += 1;
    let reminders: Vec<_> = inner
        .secretary_reminders
        .iter()
        .filter(|reminder| senators.contains(&reminder.to))
        .cloned()
        .collect();
    Json(reminders).into_response()
}

async fn ack_secretary_reminder(
    State(st): St,
    headers: HeaderMap,
    Json(reminder): Json<senate_core::secretary_work::SecretaryReminder>,
) -> Response {
    if let Err(error) = auth(&st, &headers) {
        return error;
    }
    st.inner
        .lock()
        .unwrap()
        .secretary_reminders
        .retain(|pending| pending != &reminder);
    StatusCode::NO_CONTENT.into_response()
}

async fn events(
    State(st): St,
    UrlPath(committee): UrlPath<String>,
    Query(q): Query<EventsQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = auth(&st, &headers) {
        return r;
    }
    let limit = q.limit.unwrap_or(100).min(500);
    let inner = st.inner.lock().unwrap();
    if q.after.0 > inner.head(&committee) {
        return cursor_ahead();
    }
    let all: Vec<Value> = inner
        .events
        .get(&committee)
        .map(|v| {
            v.iter()
                .filter(|e| e.seq > q.after)
                .map(|e| serde_json::from_str(&inner.json_of(&committee, e)).unwrap())
                .collect()
        })
        .unwrap_or_default();
    let has_more = all.len() > limit;
    Json(json!({
        "events": all.into_iter().take(limit).collect::<Vec<_>>(),
        "has_more": has_more,
    }))
    .into_response()
}

/// Whose cursor a query names: the senator, else the person.
fn whose(st: &FakeState, person: &str, q: &CursorQuery) -> Result<String, Response> {
    match &q.senator {
        Some(s) => {
            act_as(st, person, s)?;
            Ok(s.to_string())
        }
        None => Ok(person.to_string()),
    }
}

async fn get_cursor(
    State(st): St,
    UrlPath((committee, name)): UrlPath<(String, String)>,
    Query(q): Query<CursorQuery>,
    headers: HeaderMap,
) -> Response {
    let who = match auth(&st, &headers).and_then(|p| whose(&st, &p, &q)) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let inner = st.inner.lock().unwrap();
    if name == "read" && inner.refuse_read_cursor {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "internal",
            "read cursor unavailable",
        );
    }
    match inner.cursors.get(&(committee, who, name)) {
        Some(seq) => Json(Cursor { seq: *seq }).into_response(),
        None => api_error(StatusCode::NOT_FOUND, "not_found", "no such cursor"),
    }
}

async fn put_cursor(
    State(st): St,
    UrlPath((committee, name)): UrlPath<(String, String)>,
    Query(q): Query<CursorQuery>,
    headers: HeaderMap,
    Json(c): Json<Cursor>,
) -> Response {
    let who = match auth(&st, &headers).and_then(|p| whose(&st, &p, &q)) {
        Ok(h) => h,
        Err(r) => return r,
    };
    st.inner
        .lock()
        .unwrap()
        .cursors
        .insert((committee, who, name), c.seq);
    Json(c).into_response()
}

async fn heartbeat(
    State(st): St,
    UrlPath(committee): UrlPath<String>,
    headers: HeaderMap,
    Json(hb): Json<Heartbeat>,
) -> Response {
    let who = match auth(&st, &headers) {
        Ok(h) => h,
        Err(r) => return r,
    };
    if let Err(r) = act_as(&st, &who, &hb.agent) {
        return r;
    }
    st.inner
        .lock()
        .unwrap()
        .heartbeats
        .push((committee, who, hb));
    StatusCode::NO_CONTENT.into_response()
}

/// Every term in the body, newest first: the contract's exact matches,
/// without near matches.
async fn search(
    State(st): St,
    UrlPath(committee): UrlPath<String>,
    Query(q): Query<SearchQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = auth(&st, &headers) {
        return r;
    }
    let mut inner = st.inner.lock().unwrap();
    inner
        .searches
        .push((committee.clone(), q.q.clone(), q.limit));
    let terms = search_terms(&q.q);
    if terms.is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "bad_request", "empty q");
    }
    let limit = q.limit.unwrap_or(DEFAULT_SEARCH).min(MAX_SEARCH);
    let events: Vec<Event> = inner
        .events
        .get(&committee)
        .map(|v| {
            v.iter()
                .rev()
                .filter(|e| matches_terms(&e.body, &terms))
                .take(limit)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    Json(SearchResults { events }).into_response()
}

/// What the committee knows, folded from its events like the server's.
async fn memory(
    State(st): St,
    UrlPath(committee): UrlPath<String>,
    Query(q): Query<senate_core::api::MemoryQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = auth(&st, &headers) {
        return r;
    }
    let inner = st.inner.lock().unwrap();
    let mut fold = senate_core::MemoryFold::new();
    for event in inner.events.get(&committee).into_iter().flatten() {
        fold.observe(event);
    }
    let limit = q.limit.unwrap_or(DEFAULT_SEARCH).min(MAX_SEARCH);
    Json(senate_core::api::MemoryResults {
        points: fold.search(&q.q, limit, q.all),
    })
    .into_response()
}

async fn brief(State(st): St, UrlPath(committee): UrlPath<String>, headers: HeaderMap) -> Response {
    if let Err(r) = auth(&st, &headers) {
        return r;
    }
    let gate = st.inner.lock().unwrap().brief_gate.take();
    if let Some((arrived, release)) = gate {
        let _ = arrived.send(());
        let _ = release.await;
    }
    let inner = st.inner.lock().unwrap();
    if inner.brief_broken {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal", "brief broke");
    }
    let Ok(id) = CommitteeId::new(committee.as_str()) else {
        return api_error(StatusCode::BAD_REQUEST, "bad_request", "bad committee");
    };
    let events = inner.events.get(&committee).cloned().unwrap_or_default();
    Json(Brief::from_events(id, &events)).into_response()
}

/// `GET .../presence`: no live presence here, only each seat's duty
/// folded from the committee's events.
async fn batch_context(
    State(st): St,
    UrlPath(committee): UrlPath<String>,
    Query(q): Query<senate_core::BatchContextQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = auth(&st, &headers) {
        return r;
    }
    let mut inner = st.inner.lock().unwrap();
    inner.batch_contexts += 1;
    if inner.batch_context_broken {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let events = inner.events.get(&committee).cloned().unwrap_or_default();
    let thread = |root: Seq| -> Vec<Event> {
        events
            .iter()
            .filter(|e| e.seq == root || e.thread == Some(root))
            .cloned()
            .collect()
    };
    Json(senate_core::BatchContext {
        plan_thread: thread(q.plan_root),
        dispatch_thread: thread(q.dispatch),
        people: inner.roster.people(),
        agents: inner.roster.agents(),
    })
    .into_response()
}

async fn seat_grants(
    State(st): St,
    UrlPath(committee): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = auth(&st, &headers) {
        return r;
    }
    let inner = st.inner.lock().unwrap();
    let events = inner.events.get(&committee).cloned().unwrap_or_default();
    let fold = senate_core::SeatGrantFold::fold(&events, inner.roster.people());
    let id = CommitteeId::new(committee).unwrap();
    Json(senate_core::SeatGrantsPage {
        committee: id,
        head: fold.head(),
        grants: fold.records_with_roster(&inner.roster),
    })
    .into_response()
}

async fn presence(
    State(st): St,
    UrlPath(committee): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = auth(&st, &headers) {
        return r;
    }
    let inner = st.inner.lock().unwrap();
    let events = inner.events.get(&committee).cloned().unwrap_or_default();
    let mut duties = senate_core::DutyFold::new();
    for event in &events {
        duties.observe(event);
    }
    Json(senate_core::api::PresencePage {
        agents: Vec::new(),
        head: events.last().map_or(Seq::ZERO, |e| e.seq),
        duties: duties.duties(),
    })
    .into_response()
}

async fn threads(
    State(st): St,
    UrlPath(committee): UrlPath<String>,
    Query(q): Query<ThreadsQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = auth(&st, &headers) {
        return r;
    }
    let mut inner = st.inner.lock().unwrap();
    inner.discussion_reads += usize::from(q.include_discussions);
    let mut board = if q.include_discussions {
        senate_core::TaskBoard::with_discussions(inner.roster.people())
    } else {
        senate_core::TaskBoard::new(inner.roster.people())
    };
    for e in inner.events.get(&committee).cloned().unwrap_or_default() {
        board.observe(&e);
    }
    let threads = match &q.agent {
        Some(agent) => board.threads_for(agent, q.state),
        None if q.include_discussions => {
            board.committee_threads(q.state, q.include_archived, q.before, q.limit.unwrap_or(41))
        }
        None => board.threads(q.state),
    };
    Json(senate_core::api::ThreadsPage {
        threads: threads.into_iter().cloned().collect(),
        head: board.head(),
    })
    .into_response()
}

async fn chair(State(st): St, UrlPath(committee): UrlPath<String>, headers: HeaderMap) -> Response {
    if let Err(error) = auth(&st, &headers) {
        return error;
    }
    let inner = st.inner.lock().unwrap();
    // As the server: no chair is `chair: null`, not an error.
    Json(senate_core::api::ChairInfo {
        committee: CommitteeId::new(committee).unwrap(),
        chair: inner.chair.as_ref().map(|(chair, _)| chair.clone()),
        source: None,
    })
    .into_response()
}

#[derive(serde::Deserialize)]
struct DocketQuery {
    role: Option<String>,
}

/// What awaits the chair, roughly as the server keeps it: each root to
/// `chair` until someone other than its author writes in its thread.
fn chair_items(events: &[Event]) -> Vec<senate_core::DocketItem> {
    events
        .iter()
        .filter(|e| {
            e.thread.is_none()
                && matches!(e.kind, Kind::Question | Kind::Request | Kind::Note)
                && e.to.contains(&Address::Chair)
                && !events
                    .iter()
                    .any(|r| r.thread == Some(e.seq) && r.from != e.from)
        })
        .map(|e| senate_core::DocketItem {
            event: e.clone(),
            awaiting: senate_core::Awaiting::Addressed,
            intended: None,
        })
        .collect()
}

async fn docket(
    State(st): St,
    UrlPath(committee): UrlPath<String>,
    Query(q): Query<DocketQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(error) = auth(&st, &headers) {
        return error;
    }
    let inner = st.inner.lock().unwrap();
    let speaker_items = || {
        let events = inner
            .events
            .get(&committee)
            .map(Vec::as_slice)
            .unwrap_or_default();
        events
            .iter()
            .filter_map(|event| {
                let intended = event
                    .meta
                    .get(senate_core::meta::INTENDED)
                    .and_then(|v| v.as_str()?.parse().ok());
                let set = inner.desk_awaiting.get(&(committee.clone(), event.seq));
                let forwardable = intended.is_some()
                    && event.kind == Kind::Request
                    && event.to.contains(&Address::Speaker);
                // Like the server: the Speaker writing in its thread, or
                // its archive, settles it.
                let settled = events.iter().any(|reply| {
                    reply.thread == Some(event.seq)
                        && (reply.from == Address::Speaker
                            || senate_core::StatusPayload::of(reply)
                                .is_some_and(|s| s.state == senate_core::StatusState::Archived))
                });
                ((forwardable || set.is_some()) && !settled).then(|| senate_core::DocketItem {
                    event: event.clone(),
                    awaiting: set.cloned().unwrap_or(senate_core::Awaiting::Addressed),
                    intended,
                })
            })
            .collect::<Vec<_>>()
    };
    let items = match q.role.as_deref() {
        Some("chair") => chair_items(&inner.events.get(&committee).cloned().unwrap_or_default()),
        _ => speaker_items(),
    };
    if inner.chair.is_none() && inner.roster.office().is_none() && items.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(senate_core::DocketPage {
        head: Seq(inner.head(&committee)),
        committee: CommitteeId::new(committee).unwrap(),
        speaker: inner.speaker.clone(),
        office: inner.roster.office(),
        items,
        covered: BTreeMap::new(),
        seats: inner
            .chair
            .iter()
            .map(|(chair, connected)| senate_core::docket::SeatFacts {
                hosted: None,
                paused: false,
                agent: chair.clone(),
                connected: *connected,
                presence: None,
                last_seen: None,
                checkpoint: None,
                open_threads: 0,
                duty: None,
            })
            .collect(),
    })
    .into_response()
}

async fn latest_checkpoint(
    State(st): St,
    UrlPath(committee): UrlPath<String>,
    Query(q): Query<CheckpointQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = auth(&st, &headers) {
        return r;
    }
    let inner = st.inner.lock().unwrap();
    let mut all = senate_core::Checkpoints::new();
    for e in inner.events.get(&committee).cloned().unwrap_or_default() {
        all.observe(&e);
    }
    match all.latest(&q.agent) {
        Some(record) => Json(record.clone()).into_response(),
        None => api_error(StatusCode::NOT_FOUND, "not_found", "no checkpoint"),
    }
}

/// `GET /v1/resolve`, as the real server answers it, for this one
/// Senate: a Senate path that is not this one's is elsewhere; a committee
/// it does not list is elsewhere unless the name says this Senate; a
/// senator nobody here knows is unknown.
async fn resolve(State(st): St, Query(q): Query<ResolveQuery>, headers: HeaderMap) -> Response {
    if let Err(r) = auth(&st, &headers) {
        return r;
    }
    let mut inner = st.inner.lock().unwrap();
    inner.resolves.push((
        q.name.to_string(),
        q.committee.as_ref().map(ToString::to_string),
    ));
    let path = inner.senate_path();
    let named_here = match q.name.senate() {
        None => false,
        Some(senate) if path.ends_with(senate) => true,
        Some(_) => return Json(Resolved::Elsewhere).into_response(),
    };
    let Some(target) = q.name.committee().or(q.committee.as_ref()).cloned() else {
        return Json(Resolved::Unknown {
            reason: format!("{} names no committee", q.name),
        })
        .into_response();
    };
    let exists = Some(&target) == q.committee.as_ref()
        || st.committees.contains(&target)
        || inner.events.contains_key(target.as_str());
    if !exists {
        return Json(if named_here {
            Resolved::Unknown {
                reason: format!("{path} has no committee {target}"),
            }
        } else {
            Resolved::Elsewhere
        })
        .into_response();
    }
    let address = q.name.address().clone();
    if let Some(senator) = address.as_senator()
        && !inner.roster.knows(senator)
    {
        return Json(Resolved::Unknown {
            reason: format!("{path}::{target} has no senator {senator}"),
        })
        .into_response();
    }
    Json(Resolved::Here {
        locator: Locator::at(path, target.clone(), address.clone()),
        committee: target,
        address,
    })
    .into_response()
}

fn frame(seq: Seq, data: &str) -> Bytes {
    Bytes::from(format!("event: event\nid: {seq}\ndata: {data}\n\n"))
}

async fn stream(
    State(st): St,
    UrlPath(committee): UrlPath<String>,
    Query(q): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response {
    let who = match auth(&st, &headers) {
        Ok(h) => h,
        Err(r) => return r,
    };
    if let Some(s) = &q.senator
        && let Err(r) = act_as(&st, &who, s)
    {
        return r;
    }
    let reader = q
        .senator
        .as_ref()
        .map_or_else(|| who.clone(), ToString::to_string);
    let last_event_id = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let after = last_event_id
        .as_deref()
        .and_then(|s| s.parse::<u64>().ok())
        .map(Seq)
        .unwrap_or(q.after);
    // Subscribe to live first, then read the backlog, then skip live events
    // already replayed: the server's no-gap rule.
    let mut live = st.live.subscribe();
    let mut kill = st.kill.subscribe();
    let backlog: Vec<(Seq, String)> = {
        let mut inner = st.inner.lock().unwrap();
        let ahead = after.0 > inner.head(&committee);
        let unavailable = inner.offline || inner.only_stream.as_ref().is_some_and(|s| s != &reader);
        let accepted = !unavailable && !ahead;
        inner.stream_opens.push(StreamOpen {
            committee: committee.clone(),
            person: who,
            senator: q.senator.as_ref().map(ToString::to_string),
            last_event_id,
            after: after.0,
            accepted,
            ahead,
        });
        if unavailable {
            return api_error(StatusCode::SERVICE_UNAVAILABLE, "internal", "offline");
        }
        if ahead {
            return cursor_ahead();
        }
        *inner
            .active
            .entry((committee.clone(), reader.clone()))
            .or_default() += 1;
        inner
            .events
            .get(&committee)
            .map(|v| {
                v.iter()
                    .filter(|e| e.seq > after)
                    .map(|e| (e.seq, inner.json_of(&committee, e)))
                    .collect()
            })
            .unwrap_or_default()
    };
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(1024);
    let st2 = st.clone();
    tokio::spawn(async move {
        let mut last = after;
        let mut open = true;
        for (seq, data) in backlog {
            last = seq;
            if tx.send(Ok(frame(seq, &data))).await.is_err() {
                open = false;
                break;
            }
        }
        let mut ping = tokio::time::interval(Duration::from_millis(500));
        while open {
            open = tokio::select! {
                _ = kill.changed() => false,
                _ = tx.closed() => false,
                _ = ping.tick() => {
                    let p = Bytes::from(format!("event: ping\ndata: {}\n\n", Utc::now().to_rfc3339()));
                    tx.send(Ok(p)).await.is_ok()
                }
                r = live.recv() => match r {
                    Ok((e, data)) if e.committee.as_str() == committee && e.seq > last => {
                        last = e.seq;
                        tx.send(Ok(frame(e.seq, &data))).await.is_ok()
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => true,
                    Err(_) => false,
                },
            };
        }
        let mut inner = st2.inner.lock().unwrap();
        if let Some(n) = inner.active.get_mut(&(committee.clone(), reader)) {
            *n -= 1;
        }
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap()
}

impl FakeServer {
    pub fn hold_next_append(
        &self,
        body_fragment: &str,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (arrived, wait) = oneshot::channel();
        let (resume, release) = oneshot::channel();
        let mut inner = self.state.inner.lock().unwrap();
        assert!(inner.append_barrier.is_none());
        inner.append_barrier = Some(AppendBarrier {
            body_fragment: body_fragment.into(),
            arrived,
            release,
        });
        (wait, resume)
    }

    /// `people`: `(token, person)`. `committees`: what `/v1/me` lists. The
    /// people listed, plus `pm`, are the Senate's people; no agent is
    /// seated until it first connects.
    pub async fn start(people: &[(&str, &str)], committees: &[&str]) -> Self {
        let mut principals: Vec<Principal> = people
            .iter()
            .map(|(_, p)| Principal::new(name(p)))
            .collect();
        if !people.iter().any(|(_, p)| *p == "pm") {
            principals.push(Principal::new(name("pm")));
        }
        let roster = Roster::new(principals, Vec::new()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (live, _) = broadcast::channel(4096);
        let (kill, _) = watch::channel(0);
        let state = Arc::new(FakeState {
            inner: Mutex::new(Inner {
                events: BTreeMap::new(),
                reject_appends: false,
                reject_append_containing: None,
                desk_awaiting: BTreeMap::new(),
                append_barrier: None,
                transient_append_delay: None,
                transient_append_attempts: 0,
                secretary_reminders: Vec::new(),
                secretary_reminder_polls: 0,
                lose_approval_ack: false,
                hosted_approval_appends: 0,
                reject_approval_archive: false,
                approval_archive_attempts: 0,
                raw: HashMap::new(),
                aliases: Default::default(),
                alias_delay: Duration::ZERO,
                alias_lookup_delay: Duration::ZERO,
                old_aliases: false,
                cursors: HashMap::new(),
                heartbeats: Vec::new(),
                stream_opens: Vec::new(),
                active: HashMap::new(),
                roster,
                senate: name("senate"),
                parent: None,
                speaker: None,
                chair: None,
                unseated: None,
                triaged: true,
                offline: false,
                refuse_read_cursor: false,
                only_stream: None,
                epoch: "epoch-1".into(),
                searches: Vec::new(),
                brief_broken: false,
                discussion_reads: 0,
                batch_context_broken: false,
                batch_contexts: 0,
                secretaries: Default::default(),
                refuse_secretaries: 0,
                archived: Vec::new(),
                brief_gate: None,
                resolves: Vec::new(),
            }),
            live,
            kill,
            tokens: people
                .iter()
                .map(|(t, h)| (t.to_string(), h.to_string()))
                .collect(),
            committees: committees
                .iter()
                .map(|f| CommitteeId::new(*f).unwrap())
                .collect(),
        });
        let app = Router::new()
            .route("/healthz", get(|| async { "ok" }))
            .route("/v1/me", get(me))
            .route("/v1/committee-aliases", get(aliases))
            .route("/v1/aliases", get(flat_aliases))
            .route("/v1/aliases/{primary}", axum::routing::put(alias))
            .route(
                "/v1/aliases/{primary}/{alias}",
                axum::routing::delete(remove_alias),
            )
            .route(senate_core::api::SECRETARIES_PATH, get(secretaries))
            .route(
                "/v1/secretaries/{principal}",
                axum::routing::put(set_secretaries).post(set_secretaries),
            )
            .route(senate_core::api::RESOLVE_PATH, get(resolve))
            .route(
                "/v1/committees/{committee}/events",
                post(append).get(events),
            )
            .route("/v1/committees/{committee}/stream", get(stream))
            .route(
                "/v1/committees/{committee}/cursors/{name}",
                get(get_cursor).put(put_cursor),
            )
            .route("/v1/committees/{committee}/heartbeat", post(heartbeat))
            .route(
                "/v1/committees/{committee}/seat",
                get(seat_status).put(set_seat),
            )
            .route(
                senate_core::api::SECRETARY_REMINDERS_PATH,
                post(secretary_reminders).put(ack_secretary_reminder),
            )
            .route(
                "/v1/secretary-teams/{principal}/session",
                axum::routing::put(secretary_session),
            )
            .route(
                "/v1/committees/{committee}/archive",
                axum::routing::put(archive),
            )
            .route(
                "/v1/committees/{committee}/chair",
                get(chair).put(set_chair),
            )
            .route("/v1/committees/{committee}/docket", get(docket))
            .route("/v1/committees/{committee}/search", get(search))
            .route("/v1/committees/{committee}/brief", get(brief))
            .route("/v1/committees/{committee}/memory", get(memory))
            .route("/v1/committees/{committee}/presence", get(presence))
            .route(
                "/v1/committees/{committee}/batch-context",
                get(batch_context),
            )
            .route("/v1/committees/{committee}/seat-grants", get(seat_grants))
            .route("/v1/committees/{committee}/threads", get(threads))
            .route(
                "/v1/committees/{committee}/checkpoints/latest",
                get(latest_checkpoint),
            )
            .layer(axum::middleware::map_response_with_state(
                state.clone(),
                add_epoch,
            ))
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            url: format!("http://{addr}"),
            state,
            task,
        }
    }

    /// Append as the server would (any author), and fan out live.
    pub fn append(&self, ev: NewEvent) -> Event {
        self.state.store(ev, true).0
    }

    /// Store without fanning out: the live stream will skip it (a gap).
    pub fn append_silently(&self, ev: NewEvent) -> Event {
        self.state.store(ev, false).0
    }

    /// Append, but serve the event's JSON as `edit` leaves it (e.g. a form
    /// this bridge cannot decode). `live`: fan it out on open streams.
    pub fn append_raw(&self, ev: NewEvent, live: bool, edit: impl Fn(&mut Value)) -> Event {
        self.state.store_with(ev, live, Some(&edit)).0
    }

    /// Drop every open stream and refuse new ones (503) until back online.
    pub fn set_offline(&self, offline: bool) {
        self.state.inner.lock().unwrap().offline = offline;
        if offline {
            self.state.kill.send_modify(|v| *v += 1);
        }
    }

    /// The log starts over (a `memory:` restart, a restore): events and
    /// cursors are gone, open streams drop, and the epoch becomes `epoch`
    /// (`None` keeps it, as a server from before epochs would).
    pub fn reset_log(&self, epoch: Option<&str>) {
        {
            let mut inner = self.state.inner.lock().unwrap();
            inner.events.clear();
            inner.raw.clear();
            inner.cursors.clear();
            if let Some(e) = epoch {
                inner.epoch = e.to_string();
            }
        }
        self.state.kill.send_modify(|v| *v += 1);
    }

    pub fn events(&self, committee: &str) -> Vec<Event> {
        self.state
            .inner
            .lock()
            .unwrap()
            .events
            .get(committee)
            .cloned()
            .unwrap_or_default()
    }

    pub fn last_event(&self, committee: &str) -> Event {
        self.events(committee).pop().expect("no events")
    }

    pub fn cursor(&self, committee: &str, who: &str, name: &str) -> Option<Seq> {
        self.state
            .inner
            .lock()
            .unwrap()
            .cursors
            .get(&(committee.into(), who.into(), name.into()))
            .copied()
    }

    pub fn set_cursor(&self, committee: &str, who: &str, name: &str, seq: Seq) {
        self.state
            .inner
            .lock()
            .unwrap()
            .cursors
            .insert((committee.into(), who.into(), name.into()), seq);
    }

    pub fn searches(&self) -> Vec<(String, String, Option<usize>)> {
        self.state.inner.lock().unwrap().searches.clone()
    }

    /// Make `GET .../brief` fail (500) or work again.
    pub fn set_batch_context_broken(&self, broken: bool) {
        self.state.inner.lock().unwrap().batch_context_broken = broken;
    }

    pub fn batch_contexts(&self) -> usize {
        self.state.inner.lock().unwrap().batch_contexts
    }

    pub fn set_brief_broken(&self, broken: bool) {
        self.state.inner.lock().unwrap().brief_broken = broken;
    }

    /// Hold the next brief response until the caller drops the release sender.
    pub fn hold_next_brief(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (arrived, seen) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        self.state.inner.lock().unwrap().brief_gate = Some((arrived, wait));
        (seen, release)
    }

    pub fn heartbeats(&self) -> Vec<(String, String, Heartbeat)> {
        self.state.inner.lock().unwrap().heartbeats.clone()
    }

    /// The heartbeats `agent` sent on `committee`.
    pub fn heartbeats_of(&self, committee: &str, agent: &str) -> Vec<Heartbeat> {
        self.heartbeats()
            .into_iter()
            .filter(|(c, _, hb)| c == committee && hb.agent.to_string() == agent)
            .map(|(_, _, hb)| hb)
            .collect()
    }

    pub fn stream_opens(&self) -> Vec<StreamOpen> {
        self.state.inner.lock().unwrap().stream_opens.clone()
    }

    /// Open streams on `committee`, of any reader.
    pub fn active_streams(&self, committee: &str) -> usize {
        self.state
            .inner
            .lock()
            .unwrap()
            .active
            .iter()
            .filter(|((c, _), _)| c == committee)
            .map(|(_, n)| *n)
            .sum()
    }

    /// Open streams on `committee` that are `senator`'s connection.
    pub fn active_streams_of(&self, committee: &str, senator: &str) -> usize {
        self.state
            .inner
            .lock()
            .unwrap()
            .active
            .get(&(committee.to_string(), senator.to_string()))
            .copied()
            .unwrap_or(0)
    }

    /// Seat `agent`, run by `owner`, as if it had connected before.
    pub fn seat(&self, agent: &str, owner: &str) {
        self.state
            .inner
            .lock()
            .unwrap()
            .roster
            .seat(path(agent), &name(owner))
            .unwrap();
    }

    /// Unseat `agent`, as a replaced or removed seat is.
    pub fn unseat(&self, agent: &str) {
        self.state.inner.lock().unwrap().roster.unseat(&path(agent));
    }

    /// Make `/v1/me` name `speaker` as holding the Speaker's seat.
    pub fn set_speaker(&self, speaker: &str) {
        self.state.inner.lock().unwrap().speaker =
            Some(senate_core::SpeakerSeat::Senator(path(speaker)));
    }

    /// Make `/v1/me` name this Senate `senate`, under `parent`.
    pub fn set_senate(&self, senate: &str, parent: Option<&str>) {
        let mut inner = self.state.inner.lock().unwrap();
        inner.senate = name(senate);
        inner.parent = parent.map(|p| p.parse().unwrap());
    }

    /// Every `GET /v1/resolve` so far: `(name, committee)`.
    pub fn resolves(&self) -> Vec<(String, Option<String>)> {
        self.state.inner.lock().unwrap().resolves.clone()
    }
}

// ---- fake inbox -------------------------------------------------------------

/// One connection to a [`FakeInbox`].
#[derive(Debug, Clone)]
pub struct InboxConn {
    pub at: Instant,
    pub lines: Vec<String>,
}

/// A Unix socket that records every connection's lines, standing in for a
/// Claude Code session inbox. It answers nothing, unless given replies: the
/// first connections then each get one, written once the client has sent
/// everything.
pub struct FakeInbox {
    pub path: PathBuf,
    conns: Arc<Mutex<Vec<InboxConn>>>,
    task: JoinHandle<()>,
}

impl Drop for FakeInbox {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeInbox {
    pub fn bind(path: PathBuf) -> Self {
        Self::replying(path, &[])
    }

    pub fn replying(path: PathBuf, replies: &[&str]) -> Self {
        let listener = UnixListener::bind(&path).unwrap();
        let conns: Arc<Mutex<Vec<InboxConn>>> = Arc::default();
        let replies: Arc<Mutex<VecDeque<String>>> =
            Arc::new(Mutex::new(replies.iter().map(|r| r.to_string()).collect()));
        let c = conns.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let at = Instant::now();
                let reply = replies.lock().unwrap().pop_front();
                let c = c.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut lines = tokio::io::BufReader::new(r).lines();
                    let mut got = Vec::new();
                    while let Ok(Some(line)) = lines.next_line().await {
                        got.push(line);
                    }
                    if let Some(reply) = reply {
                        let _ = w.write_all(format!("{reply}\n").as_bytes()).await;
                    }
                    c.lock().unwrap().push(InboxConn { at, lines: got });
                });
            }
        });
        Self { path, conns, task }
    }

    pub fn connections(&self) -> Vec<Vec<String>> {
        self.conns
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.lines.clone())
            .collect()
    }

    /// When each connection was accepted, in order.
    pub fn times(&self) -> Vec<Instant> {
        let mut t: Vec<Instant> = self.conns.lock().unwrap().iter().map(|c| c.at).collect();
        t.sort();
        t
    }

    /// The `content` of each connection's user frame, in arrival order.
    pub fn messages(&self) -> Vec<String> {
        let mut conns = self.conns.lock().unwrap().clone();
        conns.sort_by_key(|c| c.at);
        conns
            .iter()
            .filter_map(|c| {
                c.lines.iter().find_map(|l| {
                    let v: Value = serde_json::from_str(l).ok()?;
                    (v["type"] == "user")
                        .then(|| v["message"]["content"].as_str().unwrap().to_string())
                })
            })
            .collect()
    }

    pub async fn wait_messages(&self, n: usize) -> Vec<String> {
        eventually(&format!("{n} inbox message(s)"), WAIT, || {
            let m = self.messages();
            (m.len() >= n).then_some(m)
        })
        .await
    }
}

// ---- harness ----------------------------------------------------------------

pub fn fast_timing() -> Timing {
    Timing {
        heartbeat: Duration::from_millis(300),
        batch_window: Duration::from_millis(150),
        batch_max_wait: Duration::from_secs(2),
        backoff_base: Duration::from_millis(50),
        backoff_max: Duration::from_millis(300),
        stall_timeout: Duration::from_secs(5),
        cursor_debounce: Duration::from_millis(50),
        sweep: Duration::from_millis(500),
        inbox_timeout: Duration::from_secs(1),
        push_spacing: Duration::from_millis(300),
        retry_base: Duration::from_millis(400),
        retry_max: Duration::from_secs(1),
        // No Speaker here: these tests model a bridge whose roots are never
        // judged, so nothing waits. `tests/suite/tasks.rs` turns the wait on.
        triage_wait: Duration::ZERO,
        // Off unless a test turns it on (`tests/suite/checkpoint.rs`).
        checkpoint_poll: Duration::from_secs(3600),
        checkpoint_interval: Duration::from_secs(7200),
        // The delivery check at test speed: a wake once a TUI has been
        // quiet 2 s, three of them 2 s apart, and the sender told after 6 s
        // behind a prompt or a draft.
        check: senate_bridge::daemon::CheckTiming {
            wake_quiet: Duration::from_secs(2),
            seen_within: Duration::from_secs(2),
            wake_spacing: Duration::from_secs(2),
            stuck_after: Duration::from_secs(6),
            busy_after: Duration::from_secs(8),
        },
        screen_prompt_quiet: Duration::from_millis(600),
        pause_quiet: Duration::from_millis(300),
        shutdown_pause: Duration::from_secs(90),
    }
}

pub struct Harness {
    pub dir: tempfile::TempDir,
    pub paths: Paths,
    pub server: FakeServer,
    pub config: BridgeConfig,
    pub daemon: Option<DaemonHandle>,
    /// A recording notifier for the daemon to post through; none by default,
    /// so a test never posts a real notification.
    pub desktop: Option<senate_bridge::notify::Desktop>,
}

/// A test that spawned hosted sessions leaves none behind: every host
/// under the harness's home, and its TUI, is killed as the harness drops,
/// whether the test passed or panicked.
impl Drop for Harness {
    fn drop(&mut self) {
        senate_bridge::host::kill_all(&self.paths);
    }
}

impl Harness {
    /// alice's machine; the server knows alice and bob and two committees.
    pub async fn new() -> Self {
        Self::with_committees(&[]).await
    }

    /// `configured`: `committees = [...]` in bridge.toml.
    pub async fn with_committees(configured: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("senate"));
        // A push to a Codex session must never reach the user's real
        // app-server: point the daemon at a socket nobody listens on unless
        // a test binds a fake one there ([`Harness::codex`]).
        std::fs::create_dir_all(paths.home()).unwrap();
        std::fs::write(
            paths.config(),
            format!(
                "[codex]\nlisten = \"unix://{}\"\n",
                dir.path().join("codex.sock").display()
            ),
        )
        .unwrap();
        let server = FakeServer::start(
            &[("tok-alice", "alice"), ("tok-bob", "bob")],
            &["refund-v2", "other"],
        )
        .await;
        let mut config = BridgeConfig::new(&server.url, "tok-alice", name("alice"));
        config.committees = configured
            .iter()
            .map(|f| CommitteeId::new(*f).unwrap())
            .collect();
        // English unless a test sets `zh`, where it asserts Chinese.
        config.locale = Locale::En;
        // Tests restart daemons with sessions paused on purpose; the one
        // that tests `resume_on_start` turns it on.
        config.resume_on_start = false;
        // The suite stands a session up with a bare hook, as an unmanaged
        // terminal session's would; the tests of the default turn this off.
        config.hooks.auto_register_unmanaged = true;
        Self {
            dir,
            paths,
            server,
            config,
            daemon: None,
            desktop: None,
        }
    }

    pub async fn start(&mut self) {
        self.start_with(fast_timing()).await;
    }

    pub async fn start_with(&mut self, timing: Timing) {
        let handle = daemon::start_with_host_binary(
            DaemonOptions {
                paths: self.paths.clone(),
                config: self.config.clone(),
                timing,
                desktop: self.desktop.clone(),
            },
            std::env::current_exe()
                .unwrap()
                .with_file_name(format!("senate{}", std::env::consts::EXE_SUFFIX)),
        )
        .await
        .unwrap();
        self.daemon = Some(handle);
    }

    pub async fn stop(&mut self) {
        if let Some(d) = self.daemon.take() {
            d.shutdown().await;
        }
    }

    pub fn socket(&self) -> PathBuf {
        self.paths.socket()
    }

    pub fn store(&self) -> &Store {
        self.daemon.as_ref().expect("daemon not running").store()
    }

    /// claude's queue item for `seq` on refund-v2.
    pub fn item(&self, seq: u64) -> Option<senate_bridge::state::QueueItem> {
        self.item_of("claude", seq)
    }

    /// How far `agent`'s item for `seq` on refund-v2 has got towards it
    /// (`queued`, `injected`, `seen`, `acted`), and whether its sender was
    /// told it is not getting through.
    pub fn reach_of(&self, agent: &str, seq: u64) -> Option<(&'static str, bool)> {
        let row = self
            .store()
            .tracked(&path(agent), &committee(), Seq(seq))
            .unwrap()?;
        Some((row.reach()?.as_str(), row.stuck()))
    }

    /// The notes the delivery check wrote on refund-v2 saying messages are
    /// `stuck` or got `through`, in log order.
    pub fn delivery_notes(&self, state: &str) -> Vec<Event> {
        self.server
            .events("refund-v2")
            .into_iter()
            .filter(|e| {
                e.meta
                    .get(senate_core::meta::DELIVERY_CHECK)
                    .is_some_and(|m| m["state"] == state)
            })
            .collect()
    }

    /// `agent`'s queue item for `seq` on refund-v2.
    pub fn item_of(&self, agent: &str, seq: u64) -> Option<senate_bridge::state::QueueItem> {
        self.store()
            .item(&path(agent), &committee(), Seq(seq))
            .unwrap()
    }

    /// A working directory, bound to `committee` through `.senate/committee`.
    pub fn workdir(&self, name: &str, committee: Option<&str>) -> PathBuf {
        let wd = self.dir.path().join("work").join(name);
        std::fs::create_dir_all(wd.join(".senate")).unwrap();
        if let Some(f) = committee {
            std::fs::write(wd.join(".senate/committee"), format!("{f}\n")).unwrap();
        }
        wd
    }

    pub fn inbox(&self, name: &str) -> FakeInbox {
        FakeInbox::bind(self.dir.path().join(format!("{name}.sock")))
    }

    /// The fake Codex app-server the daemon's `[codex] listen` names.
    #[cfg(unix)]
    pub fn codex(&self) -> fake_codex::FakeCodex {
        fake_codex::FakeCodex::bind(self.dir.path().join("codex.sock"))
    }

    /// Run a hook the way Codex would (`hook <event> --runtime codex`).
    pub async fn hook_codex(&self, kind: HookKind, thread: &str, cwd: &Path) -> Option<Value> {
        self.hook_as(
            kind,
            thread,
            cwd,
            &HookEnv::default(),
            Some(senate_bridge::session::Runtime::Codex),
        )
        .await
    }

    pub fn env_for(&self, session_id: &str, inbox: Option<&Path>) -> HookEnv {
        HookEnv {
            socket: inbox.map(Path::to_path_buf),
            token: inbox.map(|_| format!("tok-{session_id}")),
            claude_pid: Some(std::process::id()),
            session_id: None,
            agent: None,
        }
    }

    /// Run a hook the way Claude Code would; the parsed output, if any.
    pub async fn hook(
        &self,
        kind: HookKind,
        session_id: &str,
        cwd: &Path,
        inbox: Option<&FakeInbox>,
    ) -> Option<Value> {
        let env = self.env_for(session_id, inbox.map(|i| i.path.as_path()));
        self.hook_with(kind, session_id, cwd, &env).await
    }

    /// [`Harness::hook`] with an explicit environment.
    pub async fn hook_with(
        &self,
        kind: HookKind,
        session_id: &str,
        cwd: &Path,
        env: &HookEnv,
    ) -> Option<Value> {
        self.hook_as(kind, session_id, cwd, env, None).await
    }

    /// [`Harness::hook_with`] for a given runtime (`None`: inferred).
    pub async fn hook_as(
        &self,
        kind: HookKind,
        session_id: &str,
        cwd: &Path,
        env: &HookEnv,
        runtime: Option<senate_bridge::session::Runtime>,
    ) -> Option<Value> {
        // A path nothing writes: the session keeps no record Senate reads.
        let nowhere = PathBuf::from(format!("/tmp/{session_id}.jsonl"));
        self.hook_recording(kind, session_id, cwd, env, runtime, &nowhere)
            .await
    }

    /// [`Harness::hook_as`] for a session that keeps its conversation in
    /// `transcript`, which the test writes as the runtime would.
    pub async fn hook_recording(
        &self,
        kind: HookKind,
        session_id: &str,
        cwd: &Path,
        env: &HookEnv,
        runtime: Option<senate_bridge::session::Runtime>,
        transcript: &Path,
    ) -> Option<Value> {
        let stdin = serde_json::json!({
            "session_id": session_id,
            "cwd": cwd,
            "transcript_path": transcript,
            "hook_event_name": kind.event_name(),
            "source": "startup",
        })
        .to_string();
        fixed_seat::hook(
            kind,
            &self.socket(),
            &stdin,
            env,
            runtime,
            HookTimeouts::default(),
        )
        .await
        .map(|line| serde_json::from_str(&line).unwrap())
    }

    pub async fn wait_stream(&self, committee: &str) {
        eventually(&format!("a stream on {committee}"), WAIT, || {
            (self.server.active_streams(committee) > 0).then_some(())
        })
        .await;
    }

    /// Wait for `agent`'s own stream on `committee`.
    pub async fn wait_stream_of(&self, committee: &str, agent: &str) {
        eventually(&format!("{agent}'s stream on {committee}"), WAIT, || {
            (self.server.active_streams_of(committee, agent) > 0).then_some(())
        })
        .await;
    }

    /// claude's delivered cursor on the server reaching `seq`.
    pub async fn wait_delivered_cursor(&self, committee: &str, seq: u64) {
        self.wait_delivered_cursor_of(committee, "claude", seq)
            .await;
    }

    pub async fn wait_delivered_cursor_of(&self, committee: &str, agent: &str, seq: u64) {
        eventually(
            &format!("{agent}'s delivered cursor {seq} on the server"),
            WAIT,
            || (self.server.cursor(committee, agent, "delivered") == Some(Seq(seq))).then_some(()),
        )
        .await;
    }
}

/// `additionalContext` of a hook's output.
pub fn context(output: &Value) -> &str {
    output["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
}

/// Position of `seq <n>`'s header in a push.
pub fn pos(text: &str, seq: u64) -> Option<usize> {
    text.find(&format!("· seq {seq} ·"))
}
