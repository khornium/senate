//! `state.db`: the daemon's durable memory (sqlite, WAL, `synchronous=FULL`).
//!
//! Everything kept per stream is keyed by the **agent** as well as the
//! committee: a machine seats several agents of one person, each with its
//! own stream, cursor, queue and dropped count, and two agents of one
//! person on one committee never share any of them. The agent is stored as
//! its [`SenatorName`] (`claude`).
//!
//! - `cursors` — per (agent, committee), the highest `seq` the bridge has
//!   durably taken in (`delivered`) and the highest it has reported to the
//!   server. A pair with no row has never been joined (or was reset) and is
//!   seeded before its stream opens.
//! - `delivery_reads` — the agent's confirmed catch-up cursor. Stream intake
//!   may run ahead of or behind it.
//! - `epochs` — the log epoch last seen per server. Seqs are only comparable
//!   within one epoch, so a new epoch drops every cursor and queue row
//!   ([`Store::reset_for_epoch`]).
//! - `seating` — per server, the Senate `/v1/me` last said it serves (its
//!   presider), so a restart while the server is down still names agents
//!   the same way.
//! - `sessions` — the session registry ([`Session`]), each with its agent;
//!   `session_ancestors` holds the pids above each session's hooks, for
//!   finding a session by its Claude pid when Claude does not export
//!   `CLAUDE_PID`.
//! - `queue` — directed events awaiting one of that agent's sessions, keyed
//!   by `(agent, committee, seq)`. An event addressed to two agents of the
//!   person is two rows.
//! - `dropped` — per (agent, committee), how many pending items were dropped
//!   by the cap (applied with the intake, [`Store::ingest`]) and not yet
//!   announced in a push.
//! - `person_seen` — per (committee, thread root), the highest `seq` of the
//!   thread the person has seen on this machine (`senate thread`, a reply,
//!   a take, `senate inbox --mark-read`): this machine's view, not a fact of
//!   the log, so nothing is appended for it. It only moves up
//!   ([`Store::mark_seen`]), and is dropped with the cursors when the log's
//!   epoch changes, since seqs of an old log mean nothing in the new one. A
//!   database from before it gets the empty table when it is opened: nothing
//!   is seen yet, so what was answered to the person and never opened shows
//!   once as new.
//! - `replacements` — a `senate session replace` under way, by the senator
//!   being replaced: what it held and the steps done, as the daemon's own
//!   JSON record (`daemon::replace`), so running the command again resumes
//!   it. Removed when the replacement finishes.
//! - `verdicts` and `owners` — facts of the log, the same for every agent:
//!   the Speaker's triage verdict per thread root, and the
//!   [`TaskOwner`] (agent and session) that took each thread.
//!
//! Queue items move `pending → inflight → delivered`, or `inflight → queued`
//! (held for the session's hooks) or back to `pending` (no one could take
//! it, or the daemon stopped with it in flight: then it is flagged
//! `redelivered` until it is recorded delivered, since delivery is at least
//! once; [`crate::delivery`], "Delivery guarantee"). Every transition is a conditional update on the current status, so a
//! hook and the batcher racing for one item cannot both deliver it.
//!
//! The cursor, the queue row for an event and the pending cap are written in
//! one transaction ([`Store::ingest`]), so the cursor never passes an event
//! that was not kept and the queue is never left over its cap.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, Transaction, params};
use senate_core::{CommitteeId, Event, SenatorName, Seq, TaskOwner, TriageVerdict};
use serde::{Deserialize, Serialize};

use senate_core::{EventId, NewEvent};

use crate::agent::AgentSource;
use crate::session::{CommitteeSource, Runtime, Session, SessionState};
use crate::{host, paths::Paths};

mod attention;
mod delivery_progress;
mod hibernation;
mod hosted_approvals;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS cursors (
    agent     TEXT NOT NULL,
    committee TEXT NOT NULL,
    delivered INTEGER NOT NULL,
    reported  INTEGER NOT NULL DEFAULT 0,
    touched   INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (agent, committee)
);
CREATE TABLE IF NOT EXISTS delivery_reads (
    agent TEXT NOT NULL,
    committee TEXT NOT NULL,
    seq INTEGER NOT NULL,
    PRIMARY KEY (agent, committee)
);
CREATE TABLE IF NOT EXISTS epochs (
    server  TEXT PRIMARY KEY,
    epoch   TEXT NOT NULL,
    seen_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS sessions (
    session_id       TEXT PRIMARY KEY,
    cwd              TEXT NOT NULL,
    git_root         TEXT,
    branch           TEXT,
    inferred_committee TEXT,
    committee_source   TEXT,
    joined_committee   TEXT,
    socket           TEXT,
    token            TEXT,
    claude_pid       INTEGER,
    transcript_path  TEXT,
    state            TEXT NOT NULL,
    started_at       INTEGER NOT NULL,
    last_seen        INTEGER NOT NULL,
    socket_ok        INTEGER,
    runtime          TEXT NOT NULL,
    agent            TEXT NOT NULL,
    agent_source     TEXT NOT NULL,
    host_id          TEXT
);
CREATE TABLE IF NOT EXISTS legacy_sessions (
    session_id TEXT PRIMARY KEY,
    anchor     TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS native_process_claims (
    session_id TEXT PRIMARY KEY,
    owner TEXT,
    pending TEXT,
    pending_id TEXT
);
CREATE TABLE IF NOT EXISTS hosted_projects (
    session_id TEXT PRIMARY KEY,
    launch_dir TEXT NOT NULL,
    trusted_common TEXT,
    worktree TEXT,
    worktree_removed INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS hosted_native_seats (
    session_id TEXT PRIMARY KEY,
    retired INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS hosted_codex_backends (
    session_id TEXT PRIMARY KEY,
    host_id TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS hosted_models (
    session_id TEXT PRIMARY KEY,
    model      TEXT,
    effort     TEXT,
    verification_warning TEXT,
    speed      TEXT,
    review_mode TEXT
);
CREATE TABLE IF NOT EXISTS history_names (
    session_id TEXT PRIMARY KEY,
    alias TEXT,
    shown TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS hosted_switch_notices (
    id TEXT PRIMARY KEY,
    event TEXT NOT NULL,
    failures INTEGER NOT NULL DEFAULT 0,
    stop_host_id TEXT
);
CREATE TABLE IF NOT EXISTS session_ancestors (
    session_id TEXT NOT NULL,
    pid        INTEGER NOT NULL,
    PRIMARY KEY (session_id, pid)
);
CREATE TABLE IF NOT EXISTS hosted_approvals (
    host_id TEXT PRIMARY KEY,
    state   TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS queue (
    agent        TEXT NOT NULL,
    committee    TEXT NOT NULL,
    seq          INTEGER NOT NULL,
    event        TEXT NOT NULL,
    status       TEXT NOT NULL,
    session_id   TEXT,
    via          TEXT,
    enqueued_at  INTEGER NOT NULL,
    delivered_at INTEGER,
    redelivered  INTEGER NOT NULL DEFAULT 0,
    seen_at      INTEGER,
    acted_at     INTEGER,
    stuck_at     INTEGER,
    PRIMARY KEY (agent, committee, seq)
);
CREATE INDEX IF NOT EXISTS queue_by_status ON queue (status, agent, committee, seq);
CREATE TABLE IF NOT EXISTS dropped (
    agent     TEXT NOT NULL,
    committee TEXT NOT NULL,
    count     INTEGER NOT NULL,
    PRIMARY KEY (agent, committee)
);
CREATE TABLE IF NOT EXISTS verdicts (
    committee TEXT NOT NULL,
    root    INTEGER NOT NULL,
    verdict TEXT NOT NULL,
    PRIMARY KEY (committee, root)
);
CREATE TABLE IF NOT EXISTS person_seen (
    committee TEXT NOT NULL,
    root      INTEGER NOT NULL,
    seen      INTEGER NOT NULL,
    PRIMARY KEY (committee, root)
);
CREATE TABLE IF NOT EXISTS owners (
    committee  TEXT NOT NULL,
    root       INTEGER NOT NULL,
    agent      TEXT NOT NULL,
    session_id TEXT NOT NULL,
    PRIMARY KEY (committee, root)
);
CREATE TABLE IF NOT EXISTS hosted_paused (
    agent      TEXT PRIMARY KEY,
    committee  TEXT NOT NULL,
    paused_at  INTEGER NOT NULL,
    checkpoint INTEGER
);
CREATE TABLE IF NOT EXISTS hosted_stopped (
    agent      TEXT PRIMARY KEY,
    stopped_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS hosted_auto_resume (
    agent      TEXT PRIMARY KEY,
    paused_at  INTEGER NOT NULL,
    at         INTEGER NOT NULL,
    outcome    TEXT NOT NULL,
    detail     TEXT,
    dropped    TEXT NOT NULL DEFAULT '[]'
);
CREATE TABLE IF NOT EXISTS spawn_attempts (
    id      TEXT PRIMARY KEY,
    record  TEXT NOT NULL,
    expires INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS spawn_attempts_expiry ON spawn_attempts (expires);
CREATE TABLE IF NOT EXISTS replacements (
    old     TEXT PRIMARY KEY,
    record  TEXT NOT NULL,
    updated INTEGER NOT NULL
);
";

const SESSION_COLS: &str = "session_id, cwd, git_root, branch, inferred_committee, committee_source, \
     joined_committee, socket, token, claude_pid, transcript_path, state, started_at, last_seen, \
     socket_ok, runtime, agent, agent_source";

/// Columns of a queue row, in the order [`item_from_row`] reads them.
const ITEM_COLS: &str = "agent, event, status, session_id, enqueued_at, redelivered";

const AUTO_RESUME_COLS: &str = "agent, paused_at, at, outcome, detail, dropped";

type AutoResumeRow = (String, i64, i64, String, Option<String>, String);

fn auto_resume_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AutoResumeRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}

fn auto_resume_from(
    (agent, paused_at, at, outcome, detail, dropped): AutoResumeRow,
) -> Result<crate::ipc::AutoResume, StoreError> {
    Ok(crate::ipc::AutoResume {
        agent: agent
            .parse()
            .map_err(|e| StoreError::Corrupt(format!("auto-resume agent {agent}: {e}")))?,
        paused_at: DateTime::from_timestamp_millis(paused_at).unwrap_or_default(),
        at: DateTime::from_timestamp_millis(at).unwrap_or_default(),
        outcome: crate::ipc::AutoResumeOutcome::parse(&outcome)
            .ok_or_else(|| StoreError::Corrupt(format!("auto-resume outcome {outcome}")))?,
        detail,
        dropped: serde_json::from_str(&dropped)
            .map_err(|e| StoreError::Corrupt(format!("auto-resume dropped flags: {e}")))?,
    })
}

fn auto_resume_of(
    conn: &Connection,
    agent: &SenatorName,
) -> Result<Option<crate::ipc::AutoResume>, StoreError> {
    conn.query_row(
        &format!("SELECT {AUTO_RESUME_COLS} FROM hosted_auto_resume WHERE agent = ?1"),
        [agent_text(agent)],
        auto_resume_row,
    )
    .optional()?
    .map(auto_resume_from)
    .transpose()
}

fn write_auto_resume(conn: &Connection, record: &crate::ipc::AutoResume) -> Result<(), StoreError> {
    let dropped = serde_json::to_string(&record.dropped)
        .map_err(|e| StoreError::Corrupt(format!("auto-resume dropped flags: {e}")))?;
    conn.execute(
        "INSERT OR REPLACE INTO hosted_auto_resume (agent, paused_at, at, outcome, detail, dropped)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            agent_text(&record.agent),
            record.paused_at.timestamp_millis(),
            record.at.timestamp_millis(),
            record.outcome.stored(),
            record.detail,
            dropped
        ],
    )?;
    Ok(())
}

/// A hosted session recorded paused ([`Store::mark_paused`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Paused {
    pub(crate) agent: SenatorName,
    pub(crate) committee: CommitteeId,
    pub(crate) paused_at: DateTime<Utc>,
    pub(crate) phase: Option<crate::ipc::Hibernation>,
    pub(crate) sleep_session: Option<String>,
    pub(crate) sleep_host: Option<EventId>,
    pub(crate) checkpoint: Option<Seq>,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("state db: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("state db: {0}")]
    Io(#[from] std::io::Error),
    #[error("state db holds an unreadable value: {0}")]
    Corrupt(String),
    #[error("the target native ID belongs to another senator or live session")]
    HostedNativeConflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemStatus {
    Pending,
    Inflight,
    Queued,
    Delivered,
    /// Never to be pushed: triage parked it on a person, a person took the
    /// thread over, the Speaker answered it for this agent while it had
    /// taken over, or the chair moved to another agent ([`CHAIR_MOVED`]).
    /// `via` says which (`parked`, `takeover`, `answered`, `chair-moved`).
    Cancelled,
}

impl ItemStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Inflight => "inflight",
            Self::Queued => "queued",
            Self::Delivered => "delivered",
            Self::Cancelled => "cancelled",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(Self::Pending),
            "inflight" => Some(Self::Inflight),
            "queued" => Some(Self::Queued),
            "delivered" => Some(Self::Delivered),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// `via` of an item addressed to `chair` that was withdrawn from an agent
/// because the chair moved to another.
pub const CHAIR_MOVED: &str = "chair-moved";

/// `(agent, committee, seq)`: a queue item's identity.
pub type ItemKey = (SenatorName, CommitteeId, Seq);

#[derive(Debug, Clone, PartialEq)]
pub struct QueueItem {
    /// The agent of this bridge the event is for.
    pub agent: SenatorName,
    pub event: Event,
    pub status: ItemStatus,
    pub session_id: Option<String>,
    /// When this bridge received it (local clock): the triage wait runs from here.
    pub enqueued_at: DateTime<Utc>,
    /// The next delivery is a retry of an uncertain handoff. Cleared
    /// when that delivery is recorded.
    pub redelivered: bool,
}

impl QueueItem {
    pub fn key(&self) -> ItemKey {
        (
            self.agent.clone(),
            self.event.committee.clone(),
            self.event.seq,
        )
    }
}

/// How far a message has got towards one agent. `Delivered` in the queue
/// only says a runtime took it; these say what Senate can show beyond that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reach {
    /// Waiting in Senate: for a session, a triage verdict, or the next hook.
    Queued,
    /// Handed to the runtime: its inbox or app-server took it, or it went
    /// out in a hook's reply. Nothing yet shows the agent has it.
    Injected,
    /// It is in the session's own conversation record, or the agent read
    /// it with `catch_up`.
    Seen,
    /// The agent wrote in the thread afterwards.
    Acted,
}

impl Reach {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Injected => "injected",
            Self::Seen => "seen",
            Self::Acted => "acted",
        }
    }
}

/// A queue item with what the delivery check recorded of it.
#[derive(Debug, Clone, PartialEq)]
pub struct Tracked {
    pub item: QueueItem,
    pub via: Option<String>,
    /// When a runtime took it.
    pub injected_at: Option<DateTime<Utc>>,
    pub seen_at: Option<DateTime<Utc>>,
    pub acted_at: Option<DateTime<Utc>>,
    /// When the sender and the chair were told it is not getting through.
    pub stuck_at: Option<DateTime<Utc>>,
}

impl Tracked {
    /// `None` for an item that was withdrawn ([`ItemStatus::Cancelled`]).
    pub fn reach(&self) -> Option<Reach> {
        Some(match self.item.status {
            ItemStatus::Cancelled => return None,
            ItemStatus::Pending | ItemStatus::Inflight | ItemStatus::Queued => Reach::Queued,
            ItemStatus::Delivered if self.acted_at.is_some() => Reach::Acted,
            ItemStatus::Delivered if self.seen_at.is_some() => Reach::Seen,
            ItemStatus::Delivered => Reach::Injected,
        })
    }

    /// Reported as not getting through, and not yet reported as through.
    pub fn stuck(&self) -> bool {
        self.stuck_at.is_some()
    }

    /// Since when it has been where it is: handed over, or else received.
    pub fn waiting_since(&self) -> DateTime<Utc> {
        self.injected_at.unwrap_or(self.item.enqueued_at)
    }
}

/// What a hook tells the registry about a session.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionUpsert {
    pub session_id: String,
    pub cwd: PathBuf,
    pub git_root: Option<PathBuf>,
    pub branch: Option<String>,
    pub inferred_committee: Option<(CommitteeId, CommitteeSource)>,
    pub socket: Option<PathBuf>,
    pub token: Option<String>,
    pub claude_pid: Option<u32>,
    pub transcript_path: Option<String>,
    /// The hook's parent, grandparent, ...; empty keeps what was recorded.
    pub ancestor_pids: Vec<u32>,
    pub runtime: Runtime,
    /// The agent the session speaks as, chosen at every hook.
    pub agent: SenatorName,
    pub agent_source: AgentSource,
}

impl std::fmt::Debug for SessionUpsert {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionUpsert")
            .field("session_id", &self.session_id)
            .field("runtime", &self.runtime)
            .field("agent", &self.agent)
            .field("cwd", &self.cwd)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorRow {
    pub delivered: Seq,
    pub reported: Seq,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueCounts {
    pub pending: u64,
    pub inflight: u64,
    pub queued: u64,
}

/// What [`Store::reset_for_epoch`] threw away.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResetSummary {
    /// (agent, committee) cursors dropped.
    pub committees: usize,
    /// Queue items not yet delivered.
    pub undelivered: usize,
}

/// An agent that no session has spoken for a long time, with what the
/// state still holds for it ([`Store::idle_agents`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleAgent {
    pub agent: SenatorName,
    pub committees: Vec<CommitteeId>,
    /// Queued items, of any status.
    pub items: usize,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct HostedProject<'a> {
    pub trusted_common: Option<&'a Path>,
    pub worktree: Option<&'a crate::worktree::ManagedWorktree>,
}

/// What a hosted session is registered with besides its identity: the
/// cursor it starts from, its model, whether it owns a private Codex
/// backend, and its project.
pub(crate) struct HostedRegistration<'a> {
    pub cursor: Option<(Seq, Seq)>,
    pub model: &'a crate::ipc::HostedModel,
    /// The review mode it was started in ([`crate::review_mode`]), kept so
    /// a restore runs it in the same one.
    pub review_mode: Option<crate::review_mode::ReviewMode>,
    pub private_codex: bool,
    pub project: HostedProject<'a>,
}

struct HostedBinding<'a> {
    project: HostedProject<'a>,
    id: &'a EventId,
    committee: &'a CommitteeId,
    cursor: Option<(Seq, Seq)>,
    transition: Option<(&'a Session, &'a NewEvent)>,
    /// The model and effort this launch starts with; a switch carries the
    /// first session's over.
    model: Option<&'a crate::ipc::HostedModel>,
    /// The launch's review mode, recorded with its model.
    review_mode: Option<crate::review_mode::ReviewMode>,
    private_codex: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ClaimDecision {
    Accepted,
    Occupied,
    NeedsAuthorization,
}

pub struct Store {
    conn: Mutex<Connection>,
    has_host_id: bool,
    has_incarnation: bool,
}

fn prune_delivery(tx: &rusqlite::Transaction<'_>, cutoff: i64) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM hosted_projects WHERE session_id NOT IN (SELECT session_id FROM sessions)",
        [],
    )?;
    tx.execute("DELETE FROM native_process_claims WHERE pending IS NULL AND session_id NOT IN (SELECT session_id FROM sessions)", [])?;
    tx.execute("DELETE FROM hosted_codex_backends WHERE session_id NOT IN (SELECT session_id FROM sessions)", [])?;
    tx.execute(
        "DELETE FROM session_ancestors
             WHERE session_id NOT IN (SELECT session_id FROM sessions)",
        [],
    )?;
    tx.execute(
        "DELETE FROM hosted_native_seats
             WHERE session_id NOT IN (SELECT session_id FROM sessions)",
        [],
    )?;
    tx.execute(
        "DELETE FROM hosted_models
             WHERE session_id NOT IN (SELECT session_id FROM sessions)",
        [],
    )?;
    tx.execute(
        "UPDATE queue SET status = 'pending', session_id = NULL
             WHERE status = 'queued'
               AND session_id NOT IN (SELECT session_id FROM sessions WHERE state = 'live')",
        [],
    )?;
    tx.execute(
        "DELETE FROM queue WHERE status IN ('delivered', 'cancelled')
               AND COALESCE(delivered_at, enqueued_at) < ?1",
        [cutoff],
    )?;
    tx.execute("DELETE FROM spawn_attempts WHERE expires <= ?1", [now_ms()])?;
    tx.execute(
        "DELETE FROM history_names WHERE session_id NOT IN (SELECT session_id FROM sessions)",
        [],
    )?;
    Ok(())
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn ms_to_time(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or_default()
}

fn verdict_str(v: TriageVerdict) -> &'static str {
    match v {
        TriageVerdict::NeedsHuman => "needs_human",
        TriageVerdict::Agent => "agent",
        TriageVerdict::Unsure => "unsure",
    }
}

fn parse_verdict(s: &str) -> Option<TriageVerdict> {
    match s {
        "needs_human" => Some(TriageVerdict::NeedsHuman),
        "agent" => Some(TriageVerdict::Agent),
        "unsure" => Some(TriageVerdict::Unsure),
        _ => None,
    }
}

fn seq_sql(seq: Seq) -> i64 {
    i64::try_from(seq.0).unwrap_or(i64::MAX)
}

fn seq_from(v: i64) -> Seq {
    Seq(u64::try_from(v).unwrap_or(0))
}

fn count(n: i64) -> usize {
    usize::try_from(n).unwrap_or(0)
}

fn path_text(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn conversion(idx: usize, msg: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, msg.into())
}

fn opt_committee(row: &Row<'_>, idx: usize) -> rusqlite::Result<Option<CommitteeId>> {
    row.get::<_, Option<String>>(idx)?
        .map(|s| CommitteeId::new(s).map_err(|e| conversion(idx, e.to_string())))
        .transpose()
}

fn committee_col(row: &Row<'_>, idx: usize) -> rusqlite::Result<CommitteeId> {
    opt_committee(row, idx)?.ok_or_else(|| conversion(idx, "missing committee".into()))
}

fn agent_col(row: &Row<'_>, idx: usize) -> rusqlite::Result<SenatorName> {
    let raw: String = row.get(idx)?;
    raw.parse()
        .map_err(|e: senate_core::SenatorNameError| conversion(idx, e.to_string()))
}

fn agent_text(agent: &SenatorName) -> String {
    agent.to_string()
}

fn parse_host_id(id: &str) -> Result<EventId, StoreError> {
    id.parse()
        .map_err(|_| StoreError::Corrupt("invalid host ID".into()))
}

fn queue_host_notice(
    conn: &Connection,
    notice: &NewEvent,
    stop_host: Option<&EventId>,
) -> Result<(), StoreError> {
    let body =
        serde_json::to_string(notice).map_err(|error| StoreError::Corrupt(error.to_string()))?;
    conn.execute(
        "INSERT INTO hosted_switch_notices (id, event, stop_host_id) VALUES (?1, ?2, ?3)",
        params![
            notice.id.to_string(),
            body,
            stop_host.map(ToString::to_string)
        ],
    )?;
    Ok(())
}

fn session_host(conn: &Connection, session_id: &str) -> Result<Option<EventId>, StoreError> {
    // Asked for every live session on every sweep: parsed once.
    let id: Option<Option<String>> = conn
        .prepare_cached("SELECT host_id FROM sessions WHERE session_id = ?1")?
        .query_row([session_id], |row| row.get(0))
        .optional()?;
    id.flatten().as_deref().map(parse_host_id).transpose()
}

fn session_from_row(row: &Row<'_>) -> rusqlite::Result<Session> {
    let state: String = row.get(11)?;
    Ok(Session {
        incarnation: row.get::<_, i64>("incarnation")?.cast_unsigned(),
        session_id: row.get(0)?,
        cwd: PathBuf::from(row.get::<_, String>(1)?),
        git_root: row.get::<_, Option<String>>(2)?.map(PathBuf::from),
        branch: row.get(3)?,
        inferred_committee: opt_committee(row, 4)?,
        committee_source: row
            .get::<_, Option<String>>(5)?
            .and_then(|s| CommitteeSource::parse(&s)),
        joined_committee: opt_committee(row, 6)?,
        socket: row.get::<_, Option<String>>(7)?.map(PathBuf::from),
        token: row.get(8)?,
        claude_pid: row
            .get::<_, Option<i64>>(9)?
            .and_then(|p| u32::try_from(p).ok()),
        transcript_path: row.get(10)?,
        state: SessionState::parse(&state)
            .ok_or_else(|| conversion(11, format!("unknown session state {state:?}")))?,
        started_at: ms_to_time(row.get(12)?),
        last_seen: ms_to_time(row.get(13)?),
        socket_ok: row.get::<_, Option<i64>>(14)?.map(|v| v != 0),
        runtime: {
            let runtime: String = row.get(15)?;
            Runtime::parse(&runtime)
                .ok_or_else(|| conversion(15, format!("unknown session runtime {runtime:?}")))?
        },
        agent: agent_col(row, 16)?,
        agent_source: {
            let source: String = row.get(17)?;
            AgentSource::parse(&source)
                .ok_or_else(|| conversion(17, format!("unknown agent source {source:?}")))?
        },
    })
}

fn item_from_row(row: &Row<'_>) -> rusqlite::Result<QueueItem> {
    let agent = agent_col(row, 0)?;
    let json: String = row.get(1)?;
    let event: Event = serde_json::from_str(&json).map_err(|e| conversion(1, e.to_string()))?;
    let status: String = row.get(2)?;
    Ok(QueueItem {
        agent,
        event,
        status: ItemStatus::parse(&status)
            .ok_or_else(|| conversion(2, format!("unknown item status {status:?}")))?,
        session_id: row.get(3)?,
        enqueued_at: ms_to_time(row.get(4)?),
        redelivered: row.get::<_, i64>(5)? != 0,
    })
}

/// A row of `ITEM_COLS, via, delivered_at, seen_at, acted_at, stuck_at`.
fn tracked_from_row(row: &Row<'_>) -> rusqlite::Result<Tracked> {
    let time = |idx| -> rusqlite::Result<Option<DateTime<Utc>>> {
        Ok(row.get::<_, Option<i64>>(idx)?.map(ms_to_time))
    };
    Ok(Tracked {
        item: item_from_row(row)?,
        via: row.get(6)?,
        injected_at: time(7)?,
        seen_at: time(8)?,
        acted_at: time(9)?,
        stuck_at: time(10)?,
    })
}

/// Keep only the newest `keep` pending items of `agent` on `committee`,
/// inside the caller's transaction; the dropped ones are counted for
/// [`Store::dropped`]. Returns how many were dropped. Only the intake that
/// adds an item applies it ([`Store::ingest`], [`Store::enqueue_for_chair`]),
/// so the queue is never over the cap once that transaction commits.
fn cap_pending(
    tx: &Transaction<'_>,
    agent: &SenatorName,
    committee: &CommitteeId,
    keep: usize,
) -> Result<usize, StoreError> {
    let keep = i64::try_from(keep).unwrap_or(i64::MAX);
    let agent = agent_text(agent);
    let n = tx.execute(
        "DELETE FROM queue WHERE agent = ?1 AND committee = ?2 AND status = 'pending'
           AND seq NOT IN (
             SELECT seq FROM queue WHERE agent = ?1 AND committee = ?2 AND status = 'pending'
             ORDER BY seq DESC LIMIT ?3)",
        params![agent, committee.as_str(), keep],
    )?;
    if n > 0 {
        tx.execute(
            "INSERT INTO dropped (agent, committee, count) VALUES (?1, ?2, ?3)
             ON CONFLICT(agent, committee) DO UPDATE SET count = count + excluded.count",
            params![
                agent,
                committee.as_str(),
                i64::try_from(n).unwrap_or(i64::MAX)
            ],
        )?;
    }
    Ok(n)
}

/// Move `agent`'s cursor on `committee` to `seq`, enqueueing `event` for it
/// first when given. `false` (and nothing written) when `seq` is at or
/// behind the cursor.
fn take(
    tx: &Transaction<'_>,
    agent: &SenatorName,
    committee: &CommitteeId,
    seq: Seq,
    enqueue: Option<&Event>,
) -> Result<bool, StoreError> {
    let agent = agent_text(agent);
    let current: Option<i64> = tx
        .query_row(
            "SELECT delivered FROM cursors WHERE agent = ?1 AND committee = ?2",
            params![agent, committee.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    if current.map(seq_from).unwrap_or(Seq::ZERO) >= seq {
        return Ok(false);
    }
    if let Some(event) = enqueue {
        let json = serde_json::to_string(event).map_err(|e| StoreError::Corrupt(e.to_string()))?;
        tx.execute(
            "INSERT OR IGNORE INTO queue (agent, committee, seq, event, status, enqueued_at)
             VALUES (?1, ?2, ?3, ?4, 'pending', ?5)",
            params![agent, committee.as_str(), seq_sql(seq), json, now_ms()],
        )?;
    }
    tx.execute(
        "INSERT INTO cursors (agent, committee, delivered, touched) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(agent, committee) DO UPDATE SET
             delivered = excluded.delivered, touched = excluded.touched",
        params![agent, committee.as_str(), seq_sql(seq), now_ms()],
    )?;
    Ok(true)
}

/// The `user_version` of a state database whose agents are flat names.
pub const FLAT_NAMES_VERSION: i64 = 1;

/// The tables whose `agent` column names an agent.
const AGENT_TABLES: [&str; 5] = ["cursors", "sessions", "queue", "dropped", "owners"];

/// Convert a state database written when senators were paths
/// (`wendell/claude`) to flat names, once, recorded as `user_version` 1.
///
/// - Every `agent` column (cursors, sessions, queued items, drop counts,
///   task owners) loses its person: `wendell/claude` → `claude`. Queued
///   items keep their place and status; the event each holds is converted
///   like the log's ([`senate_core::flatten`]). Read marks (`person_seen`)
///   are keyed by committee and thread and are kept as they are.
/// - Rows of an agent nested deeper (`wendell/claude/reviewer`) belonged to
///   a Senate nested under an agent, which is no longer hosted: they are
///   dropped, and how many is logged.
/// - `seating` (where the bridge last sat, a cache) is dropped.
///
/// Before anything changes, the file is copied beside itself
/// (`state.db.pre-flat-names`, never removed). Everything happens in one
/// transaction: a crash leaves the old database. A new database is created
/// at version 1.
fn flatten_names(conn: &mut Connection, path: Option<&Path>) -> Result<(), StoreError> {
    use senate_core::flatten::Flattener;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version >= FLAT_NAMES_VERSION {
        return Ok(());
    }
    let exists = |conn: &Connection, table: &str| -> rusqlite::Result<bool> {
        conn.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1")?
            .exists([table])
    };
    let mut old = false;
    for table in AGENT_TABLES {
        if exists(conn, table)? {
            old |= conn
                .prepare(&format!(
                    "SELECT 1 FROM {table} WHERE agent LIKE '%/%' LIMIT 1"
                ))?
                .exists([])?;
        }
    }
    if old && let Some(path) = path {
        let base = format!("{}.pre-flat-names", path.display());
        let mut target = std::path::PathBuf::from(&base);
        let mut n = 1;
        while target.exists() {
            target = std::path::PathBuf::from(format!("{base}.{n}"));
            n += 1;
        }
        conn.execute("VACUUM INTO ?1", [target.to_string_lossy().as_ref()])?;
        tracing::info!(copy = %target.display(), "saved state.db before converting its names");
    }
    let tx = conn.transaction()?;
    if old {
        let mut dropped = 0usize;
        for table in AGENT_TABLES {
            if !exists(&tx, table)? {
                continue;
            }
            let agents: Vec<String> = {
                let mut stmt = tx.prepare(&format!(
                    "SELECT DISTINCT agent FROM {table} WHERE agent LIKE '%/%'"
                ))?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            for agent in agents {
                if agent.matches('/').count() > 1 {
                    dropped +=
                        tx.execute(&format!("DELETE FROM {table} WHERE agent = ?1"), [&agent])?;
                    continue;
                }
                let flat = Flattener::agent(&agent);
                tx.execute(
                    &format!("UPDATE OR REPLACE {table} SET agent = ?1 WHERE agent = ?2"),
                    params![flat, agent],
                )?;
            }
        }
        if exists(&tx, "queue")? {
            let items: Vec<(String, String, i64, String)> = {
                let mut stmt = tx.prepare("SELECT agent, committee, seq, event FROM queue")?;
                let rows =
                    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            for (agent, committee, seq, text) in items {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                let flat = Flattener::envelope(&value);
                if flat != value {
                    tx.execute(
                        "UPDATE queue SET event = ?1 WHERE agent = ?2 AND committee = ?3 AND seq = ?4",
                        params![flat.to_string(), agent, committee, seq],
                    )?;
                }
            }
        }
        if exists(&tx, "seating")? {
            tx.execute("DROP TABLE seating", [])?;
        }
        tracing::info!(
            dropped,
            "converted state.db to flat senator names (rows of agents nested under an agent \
             were dropped; the cache of where the bridge sat was reset)"
        );
    }
    tx.pragma_update(None, "user_version", FLAT_NAMES_VERSION)?;
    tx.commit()?;
    Ok(())
}

fn current_incarnation(conn: &Connection, id: &str, generation: u64) -> Result<bool, StoreError> {
    let current = conn.query_row(
        "SELECT COALESCE(
        (SELECT incarnation FROM sessions WHERE session_id=?1 AND state='live'),
        CASE WHEN NOT EXISTS (SELECT 1 FROM session_generations WHERE session_id=?1) THEN 1 END)",
        [id],
        |row| row.get::<_, Option<i64>>(0),
    )?;
    let matches = current == Some(generation.cast_signed());
    if !matches {
        tracing::warn!(
            session = id,
            claimed = generation,
            ?current,
            "ignored stale delivery acknowledgement"
        );
    }
    Ok(matches)
}

fn release_interrupted(tx: &Transaction<'_>, session: &str) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE queue SET status='pending', session_id=NULL, claim_incarnation=NULL,
        redelivered=CASE WHEN status='inflight' THEN 1 ELSE redelivered END
        WHERE session_id=?1 AND status IN ('inflight','queued')",
        [session],
    )?;
    Ok(())
}

/// Allocate and release the interrupted batch atomically. A deleted registry
/// row can be recreated, so the counter outlives the row.
fn next_incarnation(tx: &Transaction<'_>, id: &str) -> Result<i64, StoreError> {
    let next = tx.query_row(
        "INSERT INTO session_generations VALUES (?1, 1)
        ON CONFLICT(session_id) DO UPDATE SET incarnation=incarnation+1 RETURNING incarnation",
        [id],
        |row| row.get::<_, i64>(0),
    )?;
    let released = tx.execute(
        "UPDATE queue SET status='pending', session_id=NULL, claim_incarnation=NULL,
        redelivered=1 WHERE session_id=?1 AND status='inflight' AND claim_incarnation IS NOT ?2",
        params![id, next],
    )?;
    if released > 0 {
        tracing::info!(
            session = id,
            incarnation = next,
            released,
            "requeued interrupted delivery claims"
        );
    }
    Ok(next)
}

/// The kernel can distinguish two processes even if the OS reused the PID.
fn replace_native_owner(tx: &Transaction<'_>, id: &str) -> Result<(), StoreError> {
    if tx
        .prepare(
            "SELECT 1 FROM sessions JOIN native_process_claims USING(session_id)
        WHERE session_id=?1 AND state!='ended' AND owner IS NOT NULL",
        )?
        .exists([id])?
    {
        let next = next_incarnation(tx, id)?;
        tx.execute(
            "UPDATE sessions SET incarnation=?2, hook_state=NULL, hook_at=NULL, viewed_at=NULL, completed_at=NULL,
            claude_pid=NULL WHERE session_id=?1",
            params![id, next],
        )?;
    }
    Ok(())
}

fn retire_hosted(
    tx: &rusqlite::Transaction<'_>,
    first: &Session,
    next: &str,
    id: &EventId,
    notice: &NewEvent,
    same_seat: bool,
) -> Result<(), StoreError> {
    let changed = tx.execute(
        "UPDATE sessions SET state = 'ended', host_id = NULL,
                        socket = NULL, token = NULL, claude_pid = NULL, last_seen = ?4
                     WHERE session_id = ?1 AND host_id = ?2 AND agent = ?3",
        params![
            first.session_id,
            id.to_string(),
            agent_text(&first.agent),
            now_ms()
        ],
    )?;
    if changed != 1 {
        return Err(StoreError::Corrupt(
            "hosted binding changed during the switch".into(),
        ));
    }
    tx.execute(
        "INSERT OR REPLACE INTO hosted_native_seats (session_id, retired) VALUES (?1, 1)",
        [&first.session_id],
    )?;
    tx.execute(
        "UPDATE hosted_projects SET session_id = ?2 WHERE session_id = ?1",
        params![first.session_id, next],
    )?;
    // The same TUI runs on: so does its model.
    tx.execute(
                    "INSERT OR REPLACE INTO hosted_models (session_id, model, effort, speed, verification_warning, review_mode)
                     SELECT ?2, model, effort, speed, verification_warning, review_mode FROM hosted_models WHERE session_id = ?1",
                    params![first.session_id, next],
                )?;
    tx.execute(
        "DELETE FROM session_ancestors WHERE session_id = ?1",
        [&first.session_id],
    )?;
    if same_seat {
        // The queue still belongs to this senator. Only the
        // pointers to a particular native session change.
        tx.execute(
            "UPDATE queue SET session_id = ?2
                     WHERE session_id = ?1 AND agent = ?3 AND status = 'queued'",
            params![first.session_id, next, agent_text(&first.agent)],
        )?;
        tx.execute(
            "UPDATE owners SET session_id = ?2
                     WHERE session_id = ?1 AND agent = ?3",
            params![first.session_id, next, agent_text(&first.agent)],
        )?;
    } else {
        tx.execute(
            "UPDATE queue SET status='pending',session_id=NULL
                         WHERE session_id=?1 AND agent=?2 AND status='queued'",
            params![first.session_id, agent_text(&first.agent)],
        )?;
    }
    queue_host_notice(tx, notice, None)?;
    Ok(())
}

impl Store {
    /// Open (creating if needed) the daemon's database, mode 0600.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let conn = Connection::open(path)?;
        crate::fsmode::set_mode(path, 0o600)?;
        Self::init_at(conn, Some(path))
    }

    /// For `status` while the daemon is down.
    pub fn open_read_only(path: &Path) -> Result<Self, StoreError> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_secs(2))?;
        let has_host_id = conn
            .prepare("SELECT 1 FROM pragma_table_info('sessions') WHERE name = 'host_id'")?
            .exists([])?;
        let has_incarnation = conn
            .prepare("SELECT 1 FROM pragma_table_info('sessions') WHERE name = 'incarnation'")?
            .exists([])?;
        Ok(Self {
            conn: Mutex::new(conn),
            has_incarnation,
            has_host_id,
        })
    }

    pub fn in_memory() -> Result<Self, StoreError> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self, StoreError> {
        Self::init_at(conn, None)
    }

    /// Open the database at `path`, converting one written when senators
    /// were paths first ([`flatten_names`]).
    fn init_at(mut conn: Connection, path: Option<&Path>) -> Result<Self, StoreError> {
        conn.busy_timeout(Duration::from_secs(5))?;
        flatten_names(&mut conn, path)?;
        // journal_mode answers with a row, so it is a query, not an update.
        let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.execute_batch(SCHEMA)?;
        let hosted_model_warning = conn
            .prepare("SELECT 1 FROM pragma_table_info('hosted_models') WHERE name = 'verification_warning'")?
            .exists([])?;
        if !hosted_model_warning {
            conn.execute(
                "ALTER TABLE hosted_models ADD COLUMN verification_warning TEXT",
                [],
            )?;
        }
        let hosted_model_speed = conn
            .prepare("SELECT 1 FROM pragma_table_info('hosted_models') WHERE name = 'speed'")?
            .exists([])?;
        if !hosted_model_speed {
            conn.execute("ALTER TABLE hosted_models ADD COLUMN speed TEXT", [])?;
        }
        let hosted_review_mode = conn
            .prepare("SELECT 1 FROM pragma_table_info('hosted_models') WHERE name = 'review_mode'")?
            .exists([])?;
        if !hosted_review_mode {
            conn.execute("ALTER TABLE hosted_models ADD COLUMN review_mode TEXT", [])?;
        }
        // A database from before cursors were dated: they were seen now.
        let dated = conn
            .prepare("SELECT 1 FROM pragma_table_info('cursors') WHERE name = 'touched'")?
            .exists([])?;
        if !dated {
            conn.execute_batch(
                "ALTER TABLE cursors ADD COLUMN touched INTEGER NOT NULL DEFAULT 0",
            )?;
            conn.execute("UPDATE cursors SET touched = ?1", [now_ms()])?;
        }
        let hosted = conn
            .prepare("SELECT 1 FROM pragma_table_info('sessions') WHERE name = 'host_id'")?
            .exists([])?;
        if !hosted {
            conn.execute("ALTER TABLE sessions ADD COLUMN host_id TEXT", [])?;
        }
        let counts_failures = conn
            .prepare(
                "SELECT 1 FROM pragma_table_info('hosted_switch_notices') WHERE name = 'failures'",
            )?
            .exists([])?;
        if !counts_failures {
            conn.execute(
                "ALTER TABLE hosted_switch_notices ADD COLUMN failures INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        let stop_notices = conn
            .prepare("SELECT 1 FROM pragma_table_info('hosted_switch_notices') WHERE name = 'stop_host_id'")?
            .exists([])?;
        if !stop_notices {
            conn.execute(
                "ALTER TABLE hosted_switch_notices ADD COLUMN stop_host_id TEXT",
                [],
            )?;
        }
        let flags_redelivery = conn
            .prepare("SELECT 1 FROM pragma_table_info('queue') WHERE name = 'redelivered'")?
            .exists([])?;
        if !flags_redelivery {
            conn.execute(
                "ALTER TABLE queue ADD COLUMN redelivered INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !conn
            .prepare("SELECT 1 FROM pragma_table_info('queue') WHERE name = 'relay_reminded'")?
            .exists([])?
        {
            conn.execute(
                "ALTER TABLE queue ADD COLUMN relay_reminded INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        // A database from before the delivery check: nothing in it is known
        // seen, so what was delivered long ago stays `injected` and is left
        // alone ([`Store::unseen`] looks at recent rows only).
        for column in ["seen_at", "acted_at", "stuck_at"] {
            if !conn
                .prepare("SELECT 1 FROM pragma_table_info('queue') WHERE name = ?1")?
                .exists([column])?
            {
                conn.execute(
                    &format!("ALTER TABLE queue ADD COLUMN {column} INTEGER"),
                    [],
                )?;
            }
        }
        for column in ["reoffered", "recovering"] {
            if !conn
                .prepare("SELECT 1 FROM pragma_table_info('queue') WHERE name = ?1")?
                .exists([column])?
            {
                conn.execute(
                    &format!("ALTER TABLE queue ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0"),
                    [],
                )?;
            }
        }
        for (table, column, definition) in [
            ("hosted_paused", "phase", "TEXT"),
            ("hosted_paused", "sleep_session", "TEXT"),
            ("hosted_paused", "sleep_host", "TEXT"),
            ("sessions", "hook_state", "INTEGER"),
            ("sessions", "hook_at", "INTEGER"),
            ("sessions", "viewed_at", "INTEGER"),
            ("sessions", "completed_at", "INTEGER"),
            ("sessions", "incarnation", "INTEGER NOT NULL DEFAULT 1"),
            ("queue", "claim_incarnation", "INTEGER"),
        ] {
            if !conn
                .prepare("SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2")?
                .exists([table, column])?
            {
                conn.execute(
                    &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
                    [],
                )?;
            }
        }
        // Retain the last generation when a registry row is pruned and recreated.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS session_generations (
                session_id TEXT PRIMARY KEY, incarnation INTEGER NOT NULL);
            INSERT OR IGNORE INTO session_generations SELECT session_id, incarnation FROM sessions;
",
        )?;
        delivery_progress::install(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            has_host_id: true,
            has_incarnation: true,
        })
    }

    fn session_cols(&self) -> String {
        let generation = if self.has_incarnation {
            "incarnation"
        } else {
            "0 AS incarnation"
        };
        format!("{SESSION_COLS}, {generation}")
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        // A panic while holding the lock leaves sqlite itself consistent
        // (statements are atomic), so a poisoned guard is still usable.
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---- cursors ---------------------------------------------------------

    pub fn cursor(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
    ) -> Result<CursorRow, StoreError> {
        let row = self
            .conn()
            .query_row(
                "SELECT delivered, reported FROM cursors WHERE agent = ?1 AND committee = ?2",
                params![agent_text(agent), committee.as_str()],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?;
        Ok(row.map_or(
            CursorRow {
                delivered: Seq::ZERO,
                reported: Seq::ZERO,
            },
            |(d, r)| CursorRow {
                delivered: seq_from(d),
                reported: seq_from(r),
            },
        ))
    }

    pub fn delivered_cursor(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
    ) -> Result<Seq, StoreError> {
        Ok(self.cursor(agent, committee)?.delivered)
    }

    /// Whether `agent` has a local cursor on this committee (it was joined
    /// before and not reset since).
    pub fn has_cursor(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
    ) -> Result<bool, StoreError> {
        Ok(self
            .conn()
            .query_row(
                "SELECT 1 FROM cursors WHERE agent = ?1 AND committee = ?2",
                params![agent_text(agent), committee.as_str()],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// First join: start `agent`'s cursor on the committee at `delivered`.
    /// Does nothing (and returns `false`) when it already has one.
    pub fn seed_cursor(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        delivered: Seq,
        reported: Seq,
    ) -> Result<bool, StoreError> {
        Ok(self.conn().execute(
            "INSERT INTO cursors (agent, committee, delivered, reported, touched)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(agent, committee) DO NOTHING",
            params![
                agent_text(agent),
                committee.as_str(),
                seq_sql(delivered),
                seq_sql(reported),
                now_ms()
            ],
        )? > 0)
    }

    /// Every cursor, by agent then committee.
    pub fn cursors(&self) -> Result<Vec<(SenatorName, CommitteeId, CursorRow)>, StoreError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT agent, committee, delivered, reported FROM cursors ORDER BY agent, committee",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                agent_col(r, 0)?,
                committee_col(r, 1)?,
                CursorRow {
                    delivered: seq_from(r.get(2)?),
                    reported: seq_from(r.get(3)?),
                },
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn mark_reported(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        seq: Seq,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE cursors SET reported = MAX(reported, ?3), touched = ?4
             WHERE agent = ?1 AND committee = ?2",
            params![
                agent_text(agent),
                committee.as_str(),
                seq_sql(seq),
                now_ms()
            ],
        )?;
        Ok(())
    }

    /// Take in one event from `agent`'s stream: enqueue it for that agent if
    /// `directed`, then move the agent's cursor to it, and, given a `cap`,
    /// keep only the agent's newest `cap` pending items on the committee
    /// (`cap_pending`), all in one transaction, so a crash can never leave
    /// the queue over its cap. Returns how many items the cap dropped, or
    /// `None` (and changes nothing) when the event is at or behind the
    /// cursor.
    pub fn ingest(
        &self,
        agent: &SenatorName,
        event: &Event,
        directed: bool,
        cap: Option<usize>,
    ) -> Result<Option<usize>, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if !take(
            &tx,
            agent,
            &event.committee,
            event.seq,
            directed.then_some(event),
        )? {
            return Ok(None);
        }
        delivery_progress::record(&tx, agent, event)?;
        let dropped = match cap {
            Some(keep) if directed => cap_pending(&tx, agent, &event.committee, keep)?,
            _ => 0,
        };
        tx.commit()?;
        Ok(Some(dropped))
    }

    /// Queue `event` for `agent` without touching its cursor: an item the
    /// agent is to see though it was not addressed to it (a question it
    /// covers as its principal's secretary). `false` when the agent has the
    /// item already, in whatever state: an item pushed, or withdrawn, is
    /// never queued again.
    pub fn enqueue(&self, agent: &SenatorName, event: &Event) -> Result<bool, StoreError> {
        let json = serde_json::to_string(event).map_err(|e| StoreError::Corrupt(e.to_string()))?;
        let added = self.conn().execute(
            "INSERT OR IGNORE INTO queue (agent, committee, seq, event, status, enqueued_at)
             VALUES (?1, ?2, ?3, ?4, 'pending', ?5)",
            params![
                agent_text(agent),
                event.committee.as_str(),
                seq_sql(event.seq),
                json,
                now_ms()
            ],
        )?;
        Ok(added > 0)
    }

    /// Queue `event`, addressed to `chair`, for `agent` now that it chairs:
    /// as [`Store::enqueue`], and an item the agent lost when the chair
    /// last moved away from it ([`CHAIR_MOVED`]) is pending again. Given a
    /// `cap`, the agent's pending items on the committee are trimmed to it
    /// in the same transaction (`cap_pending`). Returns how many the cap
    /// dropped, or `None` (and changes nothing) when the agent has the item
    /// in any other state.
    pub fn enqueue_for_chair(
        &self,
        agent: &SenatorName,
        event: &Event,
        cap: Option<usize>,
    ) -> Result<Option<usize>, StoreError> {
        let json = serde_json::to_string(event).map_err(|e| StoreError::Corrupt(e.to_string()))?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let added = tx.execute(
            "INSERT INTO queue (agent, committee, seq, event, status, enqueued_at)
             VALUES (?1, ?2, ?3, ?4, 'pending', ?5)
             ON CONFLICT (agent, committee, seq) DO UPDATE SET
                 status = 'pending', session_id = NULL, via = NULL,
                 recovering = 0, reoffered = 0, redelivered = 0, seen_at = NULL, acted_at = NULL, delivered_at = NULL, stuck_at = NULL,
                 event = excluded.event, enqueued_at = excluded.enqueued_at
             WHERE queue.status = 'cancelled' AND queue.via = ?6",
            params![
                agent_text(agent),
                event.committee.as_str(),
                seq_sql(event.seq),
                json,
                now_ms(),
                CHAIR_MOVED,
            ],
        )?;
        if added == 0 {
            return Ok(None);
        }
        let dropped = match cap {
            Some(keep) => cap_pending(&tx, agent, &event.committee, keep)?,
            None => 0,
        };
        tx.commit()?;
        Ok(Some(dropped))
    }

    /// Everything on `committee` not yet pushed (pending, or held for
    /// hooks), any agent's.
    pub fn waiting_on(&self, committee: &CommitteeId) -> Result<Vec<QueueItem>, StoreError> {
        self.items(
            "committee = ?1 AND status IN ('pending', 'queued')",
            &[&committee.as_str()],
        )
    }

    /// Move `agent`'s cursor past `seq` without keeping anything (an event
    /// this build cannot decode). `false` when `seq` is at or behind it.
    pub fn advance(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        seq: Seq,
    ) -> Result<bool, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let moved = take(&tx, agent, committee, seq, None)?;
        tx.commit()?;
        Ok(moved)
    }

    // ---- log epochs ------------------------------------------------------

    /// The epoch last seen from `server`.
    pub fn epoch(&self, server: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .conn()
            .query_row(
                "SELECT epoch FROM epochs WHERE server = ?1",
                [server],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Whether an epoch is recorded for any server other than `server` (the
    /// cursors then belong to that other server).
    pub fn has_other_epochs(&self, server: &str) -> Result<bool, StoreError> {
        Ok(self
            .conn()
            .query_row(
                "SELECT 1 FROM epochs WHERE server != ?1 LIMIT 1",
                [server],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Record `server`'s epoch without touching anything else.
    pub fn set_epoch(&self, server: &str, epoch: &str) -> Result<(), StoreError> {
        self.conn().execute(
            "INSERT INTO epochs (server, epoch, seen_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(server) DO UPDATE SET epoch = excluded.epoch, seen_at = excluded.seen_at",
            params![server, epoch, now_ms()],
        )?;
        Ok(())
    }

    /// The log was reset: forget every cursor, every queue row (their seqs
    /// name events of the old log), every dropped count and every other
    /// server's epoch, and record `epoch` for `server`. One transaction.
    pub fn reset_for_epoch(&self, server: &str, epoch: &str) -> Result<ResetSummary, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let committees: i64 = tx.query_row("SELECT COUNT(*) FROM cursors", [], |r| r.get(0))?;
        let undelivered: i64 = tx.query_row(
            "SELECT COUNT(*) FROM queue WHERE status NOT IN ('delivered', 'cancelled')",
            [],
            |r| r.get(0),
        )?;
        tx.execute_batch(
            "DELETE FROM cursors; DELETE FROM queue; DELETE FROM dropped; DELETE FROM epochs;
             DELETE FROM verdicts; DELETE FROM owners; DELETE FROM person_seen; DELETE FROM delivery_reads;",
        )?;
        hosted_approvals::reset_epoch(&tx)?;
        tx.execute(
            "INSERT INTO epochs (server, epoch, seen_at) VALUES (?1, ?2, ?3)",
            params![server, epoch, now_ms()],
        )?;
        tx.commit()?;
        Ok(ResetSummary {
            committees: count(committees),
            undelivered: count(undelivered),
        })
    }

    /// `agent`'s stream found the committee's log reset: forget that
    /// agent's cursor, queue rows and dropped count there, and the facts read
    /// from the old log (verdicts, owners), which are the same for every
    /// agent and are learned again. Another agent's cursor is its own stream's
    /// to reset. Returns how many undelivered items were dropped.
    pub fn reset_committee(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
    ) -> Result<usize, StoreError> {
        let agent = agent_text(agent);
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let undelivered: i64 = tx.query_row(
            "SELECT COUNT(*) FROM queue WHERE agent = ?1 AND committee = ?2
               AND status NOT IN ('delivered', 'cancelled')",
            params![agent, committee.as_str()],
            |r| r.get(0),
        )?;
        for table in ["queue", "cursors", "dropped", "delivery_reads"] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE agent = ?1 AND committee = ?2"),
                params![agent, committee.as_str()],
            )?;
        }
        for table in ["verdicts", "owners", "person_seen"] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE committee = ?1"),
                [committee.as_str()],
            )?;
        }
        tx.commit()?;
        Ok(count(undelivered))
    }

    // ---- sessions --------------------------------------------------------

    pub(crate) fn verified_native_owner(
        &self,
        session: &str,
    ) -> Result<Option<crate::kernel_process::BoundProcess>, StoreError> {
        self.conn()
            .query_row(
                "SELECT owner FROM native_process_claims WHERE session_id = ?1",
                [session],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
            .map(|json| {
                serde_json::from_str(&json).map_err(|error| StoreError::Corrupt(error.to_string()))
            })
            .transpose()
    }

    pub(crate) fn claim_native_process(
        &self,
        session: &str,
        process: &crate::kernel_process::BoundProcess,
        privileged: bool,
    ) -> Result<ClaimDecision, StoreError> {
        let encoded = serde_json::to_string(process)
            .map_err(|error| StoreError::Corrupt(error.to_string()))?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let existing = tx
            .query_row(
                "SELECT owner, pending FROM native_process_claims WHERE session_id = ?1",
                [session],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .optional()?
            .unwrap_or_default();
        if let Some(owner) = existing.0 {
            let owner: crate::kernel_process::BoundProcess = serde_json::from_str(&owner)
                .map_err(|error| StoreError::Corrupt(error.to_string()))?;
            if owner == *process {
                return Ok(ClaimDecision::Accepted);
            }
            if owner.live() {
                return Ok(ClaimDecision::Occupied);
            }
        }
        if privileged {
            if existing.1.as_deref() != Some(&encoded) {
                tx.execute(
                    "INSERT INTO native_process_claims (session_id, pending, pending_id) VALUES (?1, ?2, ?3)
                     ON CONFLICT (session_id) DO UPDATE SET pending=excluded.pending, pending_id=excluded.pending_id",
                    params![session, encoded, EventId::new().to_string()],
                )?;
                tx.commit()?;
            }
            return Ok(ClaimDecision::NeedsAuthorization);
        }
        replace_native_owner(&tx, session)?;
        tx.execute(
            "INSERT OR REPLACE INTO native_process_claims (session_id, owner) VALUES (?1, ?2)",
            params![session, encoded],
        )?;
        tx.commit()?;
        Ok(ClaimDecision::Accepted)
    }

    pub(crate) fn pending_native_process(
        &self,
        session: &str,
    ) -> Result<Option<(EventId, u32)>, StoreError> {
        let row = self.conn().query_row(
            "SELECT pending_id, pending FROM native_process_claims WHERE session_id = ?1 AND pending IS NOT NULL",
            [session],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        ).optional()?;
        let Some((id, encoded)) = row else {
            return Ok(None);
        };
        let candidate: crate::kernel_process::BoundProcess = serde_json::from_str(&encoded)
            .map_err(|error| StoreError::Corrupt(error.to_string()))?;
        Ok(if candidate.live() {
            Some((parse_host_id(&id)?, candidate.pid))
        } else {
            None
        })
    }

    pub(crate) fn authorize_native_process(
        &self,
        session: &str,
        approval: &EventId,
    ) -> Result<bool, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let pending = tx.query_row(
            "SELECT pending FROM native_process_claims WHERE session_id = ?1 AND pending_id = ?2",
            params![session, approval.to_string()],
            |row| row.get::<_, String>(0),
        ).optional()?;
        let Some(pending) = pending else {
            return Ok(false);
        };
        let candidate: crate::kernel_process::BoundProcess = serde_json::from_str(&pending)
            .map_err(|error| StoreError::Corrupt(error.to_string()))?;
        if !candidate.live() {
            return Ok(false);
        }
        replace_native_owner(&tx, session)?;
        let changed = tx.execute(
            "UPDATE native_process_claims SET owner=pending, pending=NULL, pending_id=NULL
             WHERE session_id = ?1 AND pending_id = ?2",
            params![session, approval.to_string()],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    pub(crate) fn managed_worktrees(
        &self,
    ) -> Result<std::collections::BTreeMap<String, crate::ipc::WorktreeInfo>, StoreError> {
        let conn = self.conn();
        // Offline status may read an older database without migrating it.
        if !conn.table_exists(None, "hosted_projects")? {
            return Ok(Default::default());
        }

        let mut statement = conn.prepare(
            "SELECT session_id,worktree FROM hosted_projects WHERE worktree IS NOT NULL",
        )?;
        let rows =
            statement.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.map(|row| {
            let (id, json) = row?;
            let tree: crate::worktree::ManagedWorktree =
                serde_json::from_str(&json).map_err(|e| StoreError::Corrupt(e.to_string()))?;
            Ok((
                id,
                crate::ipc::WorktreeInfo {
                    path: tree.path,
                    source: tree.source,
                    branch: tree.branch,
                    base: tree.base,
                },
            ))
        })
        .collect()
    }

    pub(crate) fn hosted_launch_dirs(
        &self,
    ) -> Result<std::collections::BTreeMap<String, PathBuf>, StoreError> {
        let conn = self.conn();
        let mut query = conn.prepare("SELECT session_id, launch_dir FROM hosted_projects")?;
        Ok(query
            .query_map([], |row| {
                Ok((row.get(0)?, PathBuf::from(row.get::<_, String>(1)?)))
            })?
            .collect::<Result<_, _>>()?)
    }

    pub(crate) fn trusted_project(&self, id: &str) -> Result<Option<PathBuf>, StoreError> {
        let value: Option<String> = self.conn().query_row(
            "SELECT trusted_common FROM hosted_projects WHERE session_id=?1 AND trusted_common IS NOT NULL",
            [id], |row| row.get(0)).optional()?;
        Ok(value.map(PathBuf::from))
    }

    pub(crate) fn managed_worktree(
        &self,
        id: &str,
    ) -> Result<Option<crate::worktree::ManagedWorktree>, StoreError> {
        let json: Option<String> = self
            .conn()
            .query_row(
                "SELECT worktree FROM hosted_projects WHERE session_id=?1 AND worktree IS NOT NULL",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        json.map(|json| {
            serde_json::from_str(&json).map_err(|error| StoreError::Corrupt(error.to_string()))
        })
        .transpose()
    }

    pub(crate) fn worktree_removed(&self, id: &str) -> Result<bool, StoreError> {
        Ok(self
            .conn()
            .query_row(
                "SELECT worktree_removed FROM hosted_projects WHERE session_id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    pub(crate) fn clear_managed_worktree(&self, id: &str) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE hosted_projects SET worktree=NULL, worktree_removed=1 WHERE session_id=?1",
            [id],
        )?;
        Ok(())
    }

    /// Register a session or refresh it. Marks it live and active now. Keeps
    /// an earlier explicit join, and keeps socket/token/pid/ancestors when
    /// the hook did not see them this time.
    pub fn upsert_session(&self, s: &SessionUpsert) -> Result<Session, StoreError> {
        self.upsert(s, None)
    }

    pub(crate) fn register_hosted_session(
        &self,
        s: &SessionUpsert,
        id: &EventId,
        committee: &CommitteeId,
        registration: HostedRegistration<'_>,
    ) -> Result<Session, StoreError> {
        let HostedRegistration {
            cursor,
            model,
            review_mode,
            private_codex,
            project,
        } = registration;
        self.upsert(
            s,
            Some(HostedBinding {
                project,
                id,
                committee,
                cursor,
                transition: None,
                model: Some(model),
                review_mode,
                private_codex,
            }),
        )
    }

    /// Record `agent`'s hosted session on `committee` as paused (`senate
    /// session pause`): away on purpose, to be resumed. `checkpoint`: the
    /// seq of the checkpoint it left, if it left one.
    pub(crate) fn mark_paused(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        at: DateTime<Utc>,
        checkpoint: Option<Seq>,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "INSERT OR REPLACE INTO hosted_paused (agent, committee, paused_at, checkpoint)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                agent_text(agent),
                committee.as_str(),
                at.timestamp_millis(),
                checkpoint.map(|s| s.0.cast_signed())
            ],
        )?;
        Ok(())
    }

    /// Forget that `agent` was paused: it was resumed, stopped on purpose,
    /// or replaced. Whether it was.
    pub(crate) fn clear_paused(&self, agent: &SenatorName) -> Result<bool, StoreError> {
        Ok(self.conn().execute(
            "DELETE FROM hosted_paused WHERE agent = ?1",
            [agent_text(agent)],
        )? != 0)
    }

    /// Forget that `agent` was paused on `committee` (e.g. when that seat is
    /// unseated). Whether a matching pause record was removed.
    pub(crate) fn clear_paused_on(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
    ) -> Result<bool, StoreError> {
        Ok(self.conn().execute(
            "DELETE FROM hosted_paused WHERE agent = ?1 AND committee = ?2",
            params![agent_text(agent), committee.as_str()],
        )? != 0)
    }

    /// Record that `agent`'s hosted terminal was stopped on purpose (`senate
    /// session stop`, the `spawn` tool's stop): nothing brings it back on
    /// its own. A restore clears it ([`Store::clear_stopped`]).
    pub(crate) fn mark_stopped(
        &self,
        agent: &SenatorName,
        at: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "INSERT OR REPLACE INTO hosted_stopped (agent, stopped_at) VALUES (?1, ?2)",
            params![agent_text(agent), at.timestamp_millis()],
        )?;
        Ok(())
    }

    /// Forget that `agent` was stopped on purpose: it was restored.
    pub(crate) fn clear_stopped(&self, agent: &SenatorName) -> Result<bool, StoreError> {
        Ok(self.conn().execute(
            "DELETE FROM hosted_stopped WHERE agent = ?1",
            [agent_text(agent)],
        )? != 0)
    }

    /// Whether `agent`'s hosted terminal was stopped on purpose.
    pub(crate) fn stopped_on_purpose(&self, agent: &SenatorName) -> Result<bool, StoreError> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT 1 FROM hosted_stopped WHERE agent = ?1")?;
        Ok(stmt.exists([agent_text(agent)])?)
    }

    /// Claim this start's one auto-resume of `paused`'s pause. `Ok(None)`:
    /// claimed, recorded `attempting` before anything starts, so a daemon
    /// that dies mid-try never tries this pause again. `Ok(Some(earlier))`:
    /// an earlier start already tried this same pause (anything but
    /// `disabled` counts), and it is not tried again. A later pause of the
    /// same agent is a new pause, and may be tried.
    pub(crate) fn claim_auto_resume(
        &self,
        paused: &Paused,
        at: DateTime<Utc>,
    ) -> Result<Option<crate::ipc::AutoResume>, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if let Some(earlier) = auto_resume_of(&tx, &paused.agent)?
            && earlier.paused_at.timestamp_millis() == paused.paused_at.timestamp_millis()
            && earlier.outcome != crate::ipc::AutoResumeOutcome::Disabled
        {
            return Ok(Some(earlier));
        }
        write_auto_resume(
            &tx,
            &crate::ipc::AutoResume {
                agent: paused.agent.clone(),
                paused_at: paused.paused_at,
                at,
                outcome: crate::ipc::AutoResumeOutcome::Attempting,
                detail: None,
                dropped: Vec::new(),
            },
        )?;
        tx.commit()?;
        Ok(None)
    }

    /// Record what an auto-resume did (replacing `agent`'s earlier record).
    pub(crate) fn record_auto_resume(
        &self,
        record: &crate::ipc::AutoResume,
    ) -> Result<(), StoreError> {
        write_auto_resume(&self.conn(), record)
    }

    /// `agent`'s last auto-resume record.
    pub(crate) fn auto_resume(
        &self,
        agent: &SenatorName,
    ) -> Result<Option<crate::ipc::AutoResume>, StoreError> {
        auto_resume_of(&self.conn(), agent)
    }

    /// Forget the auto-resume records of agents no longer paused: what an
    /// earlier start reported is settled. A still-paused agent's record
    /// stays, as its pause's try-once mark.
    pub(crate) fn forget_settled_auto_resumes(&self) -> Result<usize, StoreError> {
        Ok(self.conn().execute(
            "DELETE FROM hosted_auto_resume WHERE agent NOT IN (SELECT agent FROM hosted_paused)",
            [],
        )?)
    }

    /// Every auto-resume record, oldest first; none from a database older
    /// than the records (read-only `status` with the daemon down).
    pub(crate) fn auto_resumes(&self) -> Result<Vec<crate::ipc::AutoResume>, StoreError> {
        let conn = self.conn();
        if !conn
            .prepare(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'hosted_auto_resume'",
            )?
            .exists([])?
        {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT {AUTO_RESUME_COLS} FROM hosted_auto_resume ORDER BY at, agent"
        ))?;
        let rows = stmt.query_map([], auto_resume_row)?;
        rows.map(|row| auto_resume_from(row?)).collect()
    }

    /// `agent`'s pause, if it is recorded paused.
    pub(crate) fn paused(&self, agent: &SenatorName) -> Result<Option<Paused>, StoreError> {
        Ok(self.all_paused()?.into_iter().find(|p| &p.agent == agent))
    }

    /// Every hosted session recorded paused, oldest pause first.
    pub(crate) fn all_paused(&self) -> Result<Vec<Paused>, StoreError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT agent, committee, paused_at, checkpoint, phase, sleep_session, sleep_host FROM hosted_paused
             ORDER BY paused_at, agent",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (agent, committee, at, checkpoint, phase, sleep_session, host) = row?;
            out.push(Paused {
                phase: phase
                    .map(|v| {
                        crate::ipc::Hibernation::parse(&v)
                            .ok_or_else(|| StoreError::Corrupt(format!("invalid sleep phase {v}")))
                    })
                    .transpose()?,
                sleep_session,
                sleep_host: host.as_deref().map(parse_host_id).transpose()?,
                agent: agent
                    .parse()
                    .map_err(|e| StoreError::Corrupt(format!("paused agent {agent}: {e}")))?,
                committee: CommitteeId::new(&committee).map_err(|e| {
                    StoreError::Corrupt(format!("paused committee {committee}: {e}"))
                })?,
                paused_at: DateTime::from_timestamp_millis(at).unwrap_or_default(),
                checkpoint: checkpoint.map(|s| Seq(s.cast_unsigned())),
            });
        }
        Ok(out)
    }

    /// The model, effort and speed a hosted session was last started with.
    pub(crate) fn hosted_model(
        &self,
        session_id: &str,
    ) -> Result<crate::ipc::HostedModel, StoreError> {
        Ok(self
            .conn()
            .query_row(
                "SELECT model, effort, speed, verification_warning FROM hosted_models WHERE session_id = ?1",
                [session_id],
                |row| {
                    Ok(crate::ipc::HostedModel {
                        model: row.get(0)?,
                        effort: row.get(1)?,
                        speed: row.get(2)?,
                        verification_warning: row.get(3)?,
                        acp: Default::default(),
                    })
                },
            )
            .optional()?
            .unwrap_or_default())
    }

    /// The review mode a hosted session was last started in; `None` when it
    /// had none, or was recorded before review modes were.
    pub(crate) fn hosted_review_mode(
        &self,
        session_id: &str,
    ) -> Result<Option<crate::review_mode::ReviewMode>, StoreError> {
        let recorded: Option<String> = self
            .conn()
            .query_row(
                "SELECT review_mode FROM hosted_models WHERE session_id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        recorded
            .map(|mode| {
                mode.parse()
                    .map_err(|e| StoreError::Corrupt(format!("hosted review mode: {e}")))
            })
            .transpose()
    }

    /// Discard a fresh launch and the local cursor that transaction created.
    pub(crate) fn discard_hosted_launch(
        &self,
        launch: &crate::ipc::SpawnReply,
        host: &EventId,
        seeded: bool,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "DELETE FROM sessions WHERE session_id = ?1 AND host_id = ?2",
            params![launch.session_id, host.to_string()],
        )?;
        if changed != 0 {
            tx.execute(
                "DELETE FROM hosted_projects WHERE session_id=?1",
                [&launch.session_id],
            )?;
            tx.execute(
                "DELETE FROM hosted_native_seats WHERE session_id = ?1",
                [&launch.session_id],
            )?;
            tx.execute(
                "DELETE FROM hosted_models WHERE session_id = ?1",
                [&launch.session_id],
            )?;
            tx.execute(
                "DELETE FROM session_ancestors WHERE session_id = ?1",
                [&launch.session_id],
            )?;
            if seeded {
                tx.execute(
                    "DELETE FROM cursors WHERE agent = ?1 AND committee = ?2",
                    params![agent_text(&launch.senator), launch.committee.as_str()],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// None is an ordinary session, false is the seat's current native ID,
    /// true is a superseded native ID that must not start another host.
    pub(crate) fn retired_hosted_sessions(
        &self,
    ) -> Result<std::collections::HashSet<String>, StoreError> {
        let conn = self.conn();
        let mut query =
            conn.prepare("SELECT session_id FROM hosted_native_seats WHERE retired=1")?;
        Ok(query
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn hosted_native_retired(
        &self,
        session_id: &str,
    ) -> Result<Option<bool>, StoreError> {
        Ok(self
            .conn()
            .query_row(
                "SELECT retired FROM hosted_native_seats WHERE session_id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(crate) fn switch_hosted_session(
        &self,
        first: &Session,
        next: &SessionUpsert,
        id: &EventId,
        notice: &NewEvent,
    ) -> Result<Session, StoreError> {
        let committee = first
            .committee()
            .ok_or_else(|| StoreError::Corrupt("the hosted session has no committee".into()))?;
        if first.agent != next.agent || first.session_id == next.session_id {
            return Err(StoreError::Corrupt(
                "a hosted switch must keep the seat and change the native ID".into(),
            ));
        }
        self.upsert(
            next,
            Some(HostedBinding {
                id,
                committee,
                cursor: None,
                project: Default::default(),
                transition: Some((first, notice)),
                model: None,
                review_mode: None,
                private_codex: false,
            }),
        )
    }

    pub(crate) fn repair_agy_host(
        &self,
        first: &Session,
        next: &Session,
        id: &EventId,
        child: u32,
        notice: &NewEvent,
    ) -> Result<(usize, Vec<crate::ipc::RebindThread>), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if first.runtime != Runtime::Agy
            || next.runtime != Runtime::Agy
            || first.session_id == next.session_id
            || first.agent == next.agent
        {
            return Err(StoreError::HostedNativeConflict);
        }
        // Retire first to preserve the unique host constraint. All work
        // rolls back if the selected live target has changed.
        retire_hosted(&tx, first, &next.session_id, id, notice, false)?;
        let changed = tx.execute(
            "UPDATE sessions SET host_id=?1 WHERE session_id=?2 AND agent=?3
             AND host_id IS NULL AND runtime='agy' AND state='live' AND EXISTS(
               SELECT 1 FROM session_ancestors WHERE session_id=?2 AND pid=?4
             )",
            params![
                id.to_string(),
                next.session_id,
                agent_text(&next.agent),
                i64::from(child)
            ],
        )?;
        if changed != 1 {
            return Err(StoreError::HostedNativeConflict);
        }
        tx.execute(
            "INSERT OR REPLACE INTO hosted_native_seats VALUES (?1,0)",
            [&next.session_id],
        )?;
        let (count, threads) = {
            let mut query = tx.prepare(
                "SELECT committee,coalesce(json_extract(event,'$.thread'),seq)
                 FROM queue WHERE agent=?1 AND status NOT IN ('delivered','cancelled')",
            )?;
            let mut count = 0;
            let mut threads = std::collections::BTreeSet::new();
            for thread in query.query_map([agent_text(&first.agent)], |row| {
                Ok(crate::ipc::RebindThread {
                    committee: committee_col(row, 0)?,
                    seq: seq_from(row.get(1)?),
                })
            })? {
                count += 1;
                threads.insert(thread?);
            }
            (count, threads.into_iter().collect())
        };
        tx.commit()?;
        Ok((count, threads))
    }

    pub(crate) fn codex_backend(&self, session: &str) -> Result<Option<EventId>, StoreError> {
        self.conn()
            .query_row(
                "SELECT host_id FROM hosted_codex_backends WHERE session_id = ?1",
                [session],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|id| parse_host_id(&id))
            .transpose()
    }

    pub(crate) fn codex_backends(&self) -> Result<Vec<(String, EventId)>, StoreError> {
        let conn = self.conn();
        let mut query = conn.prepare("SELECT session_id, host_id FROM hosted_codex_backends")?;
        query
            .query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?
            .map(|row| {
                let (session, host) = row?;
                Ok((session, parse_host_id(&host)?))
            })
            .collect()
    }

    pub(crate) fn clear_codex_backend(
        &self,
        session: &str,
        host: &EventId,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "DELETE FROM hosted_codex_backends WHERE session_id = ?1 AND host_id = ?2",
            params![session, host.to_string()],
        )?;
        Ok(())
    }

    pub(crate) fn session_for_host(&self, id: &EventId) -> Result<Option<String>, StoreError> {
        Ok(self
            .conn()
            .prepare_cached("SELECT session_id FROM sessions WHERE host_id = ?1")?
            .query_row([id.to_string()], |row| row.get(0))
            .optional()?)
    }

    /// The terminal hosts of the sessions that have not ended: the only
    /// hosts that can have anything on their screen to report.
    pub(crate) fn open_session_hosts(&self) -> Result<Vec<EventId>, StoreError> {
        if !self.has_host_id {
            return Ok(Vec::new());
        }
        let conn = self.conn();
        let mut query = conn.prepare_cached(
            "SELECT DISTINCT host_id FROM sessions
             WHERE host_id IS NOT NULL AND state != 'ended'",
        )?;
        let rows = query.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(parse_host_id(&row?)?);
        }
        Ok(out)
    }

    /// Process ownership can survive a failed inbox push that marked the row stale.
    pub(crate) fn hosted_claude_bindings(&self) -> Result<Vec<(String, EventId)>, StoreError> {
        let conn = self.conn();
        let mut query = conn.prepare(
            "SELECT session_id, host_id FROM sessions
             WHERE runtime = 'claude' AND host_id IS NOT NULL",
        )?;
        let rows = query.query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?;
        rows.map(|row| {
            let (session_id, host_id) = row?;
            Ok((session_id, parse_host_id(&host_id)?))
        })
        .collect()
    }

    pub(crate) fn hosted_switch_notices(&self) -> Result<Vec<NewEvent>, StoreError> {
        let conn = self.conn();
        let mut query = conn.prepare(
            "SELECT event FROM hosted_switch_notices WHERE stop_host_id IS NULL ORDER BY failures, id LIMIT 16",
        )?;
        let rows = query.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|event| {
            serde_json::from_str(&event?).map_err(|error| StoreError::Corrupt(error.to_string()))
        })
        .collect()
    }

    /// The host records acceptance before shutting down, even if its daemon
    /// connection is lost. The daemon has already initialized this database.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn accept_host_stop(
        path: &Path,
        host: &EventId,
        notice: &NewEvent,
    ) -> Result<(), StoreError> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(Duration::from_millis(250))?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        queue_host_notice(&conn, notice, Some(host))
    }

    /// Queue a log note the daemon posts, with retries, once the server
    /// takes it (a hosted-session audit whose first append was uncertain).
    pub(crate) fn queue_host_notice(&self, notice: &NewEvent) -> Result<(), StoreError> {
        queue_host_notice(&self.conn(), notice, None)
    }

    pub(crate) fn awaiting_stop_notices(&self) -> Result<Vec<(EventId, EventId)>, StoreError> {
        let conn = self.conn();
        let mut query = conn.prepare(
            "SELECT id, stop_host_id FROM hosted_switch_notices WHERE stop_host_id IS NOT NULL",
        )?;
        let rows = query.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.map(|row| {
            let (notice, host) = row?;
            Ok((parse_host_id(&notice)?, parse_host_id(&host)?))
        })
        .collect()
    }

    pub(crate) fn publish_stop_notice(
        &self,
        id: &EventId,
        confirmed: Option<&NewEvent>,
    ) -> Result<(), StoreError> {
        let body = confirmed
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| StoreError::Corrupt(error.to_string()))?;
        self.conn().execute(
            "UPDATE hosted_switch_notices SET stop_host_id = NULL, event = COALESCE(?2, event)
             WHERE id = ?1 AND stop_host_id IS NOT NULL",
            params![id.to_string(), body],
        )?;
        Ok(())
    }

    pub(crate) fn remove_hosted_switch_notice(&self, id: &EventId) -> Result<(), StoreError> {
        self.conn().execute(
            "DELETE FROM hosted_switch_notices WHERE id = ?1",
            [id.to_string()],
        )?;
        Ok(())
    }

    /// Record a failed post. Returns whether the notice exhausted its retries.
    pub(crate) fn fail_hosted_switch_notice(
        &self,
        id: &EventId,
        limit: u32,
    ) -> Result<bool, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let id = id.to_string();
        let failures: u32 = tx.query_row(
            "UPDATE hosted_switch_notices SET failures = failures + 1
             WHERE id = ?1 RETURNING failures",
            [&id],
            |row| row.get(0),
        )?;
        if failures >= limit {
            tx.execute("DELETE FROM hosted_switch_notices WHERE id = ?1", [&id])?;
        }
        tx.commit()?;
        Ok(failures >= limit)
    }

    pub(crate) fn session_host(&self, session_id: &str) -> Result<Option<EventId>, StoreError> {
        if !self.has_host_id {
            return Ok(None);
        }
        session_host(&self.conn(), session_id)
    }

    pub(crate) fn clear_session_host(
        &self,
        session_id: &str,
        id: &EventId,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE sessions SET host_id = NULL WHERE session_id = ?1 AND host_id = ?2",
            params![session_id, id.to_string()],
        )?;
        Ok(())
    }

    fn upsert(
        &self,
        s: &SessionUpsert,
        hosted: Option<HostedBinding<'_>>,
    ) -> Result<Session, StoreError> {
        let now = now_ms();
        let (inferred, source) = match &s.inferred_committee {
            Some((f, src)) => (Some(f.as_str().to_string()), Some(src.as_str())),
            None => (None, None),
        };
        {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            if let Some(hosted) = &hosted
                && let Some((first, notice)) = hosted.transition
            {
                let collision = tx
                    .query_row(
                        "SELECT 1 FROM sessions AS s WHERE s.session_id = ?1 AND
                         (s.agent != ?2 OR s.runtime != ?3 OR
                          s.state = 'live' OR s.host_id IS NOT NULL)",
                        params![s.session_id, agent_text(&first.agent), s.runtime.as_str()],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some();
                if collision {
                    return Err(StoreError::HostedNativeConflict);
                }
                retire_hosted(&tx, first, &s.session_id, hosted.id, notice, true)?;
            }
            let host = hosted.as_ref().map(|binding| binding.id.to_string());
            let existing = tx
                .query_row(
                    "SELECT incarnation, state='ended' OR
                    (?2 IS NOT NULL AND host_id IS NOT ?2) OR
                    (?3 IS NOT NULL AND claude_pid IS NOT NULL AND claude_pid != ?3)
                 FROM sessions WHERE session_id=?1",
                    params![s.session_id, host, s.claude_pid],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?)),
                )
                .optional()?;
            let generation = match existing {
                Some((generation, false)) => generation,
                _ => next_incarnation(&tx, &s.session_id)?,
            };
            tx.execute(
                "INSERT INTO sessions (session_id, cwd, git_root, branch, inferred_committee,
                     committee_source, socket, token, claude_pid, transcript_path, state,
                     started_at, last_seen, runtime, agent, agent_source, host_id, joined_committee, incarnation)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'live', ?11, ?11, ?12, ?13, ?14,
                     ?15, ?16, ?17)
                 ON CONFLICT(session_id) DO UPDATE SET
                     hook_state = CASE WHEN incarnation=excluded.incarnation THEN hook_state END,
                     hook_at = CASE WHEN incarnation=excluded.incarnation THEN hook_at END,
                     completed_at = CASE WHEN incarnation=excluded.incarnation THEN completed_at END,
                     viewed_at = CASE WHEN incarnation=excluded.incarnation THEN viewed_at END,
                     incarnation = excluded.incarnation,
                     runtime = excluded.runtime,
                     agent = excluded.agent,
                     agent_source = excluded.agent_source,
                     cwd = excluded.cwd,
                     git_root = excluded.git_root,
                     branch = excluded.branch,
                     inferred_committee = excluded.inferred_committee,
                     committee_source = excluded.committee_source,
                     socket = CASE WHEN ?15 IS NOT NULL AND excluded.runtime = 'claude' THEN excluded.socket
                                   ELSE COALESCE(excluded.socket, sessions.socket) END,
                     token = CASE WHEN (?15 IS NOT NULL AND excluded.runtime = 'claude') THEN excluded.token
                                  ELSE COALESCE(excluded.token, sessions.token) END,
                     claude_pid = CASE WHEN ?15 IS NOT NULL AND excluded.runtime = 'claude' THEN excluded.claude_pid
                                       ELSE COALESCE(excluded.claude_pid, sessions.claude_pid) END,
                     transcript_path = COALESCE(excluded.transcript_path, sessions.transcript_path),
                     socket_ok = CASE WHEN ?15 IS NULL AND sessions.state = 'live'
                                      THEN sessions.socket_ok END,
                     host_id = COALESCE(excluded.host_id, sessions.host_id),
                     joined_committee = COALESCE(excluded.joined_committee, sessions.joined_committee),
                     state = 'live',
                     last_seen = excluded.last_seen",
                params![
                    s.session_id,
                    path_text(&s.cwd),
                    s.git_root.as_deref().map(path_text),
                    s.branch,
                    inferred,
                    source,
                    s.socket.as_deref().map(path_text),
                    s.token,
                    s.claude_pid.map(i64::from),
                    s.transcript_path,
                    now,
                    s.runtime.as_str(),
                    agent_text(&s.agent),
                    s.agent_source.as_str(),
                    hosted.as_ref().map(|binding| binding.id.to_string()),
                    hosted.as_ref().map(|binding| binding.committee.as_str()),
                    generation,
                ],
            )?;
            if (hosted.is_some() && s.runtime == Runtime::Claude) || !s.ancestor_pids.is_empty() {
                tx.execute(
                    "DELETE FROM session_ancestors WHERE session_id = ?1",
                    [&s.session_id],
                )?;
                for pid in &s.ancestor_pids {
                    tx.execute(
                        "INSERT OR IGNORE INTO session_ancestors (session_id, pid) VALUES (?1, ?2)",
                        params![s.session_id, i64::from(*pid)],
                    )?;
                }
            }
            if let Some(binding) = &hosted {
                if binding.transition.is_none() {
                    let json = binding
                        .project
                        .worktree
                        .map(serde_json::to_string)
                        .transpose()
                        .map_err(|e| StoreError::Corrupt(e.to_string()))?;
                    tx.execute("INSERT INTO hosted_projects(session_id,launch_dir,trusted_common,worktree) VALUES (?1,?2,?3,?4)
                                ON CONFLICT(session_id) DO UPDATE SET launch_dir=excluded.launch_dir,
                                    trusted_common=COALESCE(excluded.trusted_common, hosted_projects.trusted_common)",
                        params![s.session_id,path_text(&s.cwd),binding.project.trusted_common.map(path_text),json])?;
                }
                if s.runtime == Runtime::Codex {
                    if binding.private_codex {
                        tx.execute(
                            "INSERT OR REPLACE INTO hosted_codex_backends (session_id, host_id) VALUES (?1, ?2)",
                            params![s.session_id, binding.id.to_string()],
                        )?;
                    } else {
                        tx.execute(
                            "DELETE FROM hosted_codex_backends WHERE session_id = ?1",
                            [&s.session_id],
                        )?;
                    }
                }
                if let Some(model) = binding.model {
                    tx.execute(
                        "INSERT OR REPLACE INTO hosted_models (session_id, model, effort, speed, verification_warning, review_mode)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![s.session_id, model.model, model.effort, model.speed, model.verification_warning, binding.review_mode.map(crate::review_mode::ReviewMode::as_str)],
                    )?;
                }
                if matches!(s.runtime, Runtime::Claude | Runtime::Agy) {
                    tx.execute(
                        "INSERT OR REPLACE INTO hosted_native_seats (session_id, retired) VALUES (?1, 0)",
                        [&s.session_id],
                    )?;
                }
                let committee = binding.committee;
                if let Some((delivered, reported)) = binding.cursor {
                    tx.execute(
                        "INSERT OR IGNORE INTO cursors (agent, committee, delivered, reported, touched)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![agent_text(&s.agent), committee.as_str(), seq_sql(delivered), seq_sql(reported), now],
                    )?;
                }
                tx.execute(
                    "UPDATE queue SET status = 'pending', session_id = NULL
                     WHERE session_id = ?1 AND status = 'queued' AND (agent != ?2 OR committee != ?3)",
                    params![s.session_id, s.agent.as_str(), committee.as_str()],
                )?;
            }
            let columns = self.session_cols();
            let sql = format!("SELECT {columns} FROM sessions WHERE session_id = ?1");
            let session = tx.query_row(&sql, [&s.session_id], session_from_row)?;
            tx.commit()?;
            Ok(session)
        }
    }

    pub fn session(&self, id: &str) -> Result<Option<Session>, StoreError> {
        // The daemon's most frequent read: its statement is parsed once.
        let columns = self.session_cols();
        let sql = format!("SELECT {columns} FROM sessions WHERE session_id = ?1");
        Ok(self
            .conn()
            .prepare_cached(&sql)?
            .query_row([id], session_from_row)
            .optional()?)
    }

    /// Every session that has not ended, most recently active first.
    pub fn sessions(&self) -> Result<Vec<Session>, StoreError> {
        let columns = self.session_cols();
        let sql = format!(
            "SELECT {columns} FROM sessions WHERE state != 'ended' ORDER BY last_seen DESC"
        );
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map([], session_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Candidates for doctor; changing a binding requires fresh ownership
    /// evidence in addition to these recorded ancestors.
    pub fn agy_host_splits(
        &self,
        paths: &crate::Paths,
    ) -> Result<Vec<(SenatorName, SenatorName)>, StoreError> {
        let mut splits = Vec::new();
        let live = self.live_sessions()?;
        for (old, id) in self.hosted_sessions()? {
            if old.runtime != Runtime::Agy || !crate::host::running(paths, &id)? {
                continue;
            }
            let Some(pid) =
                crate::host::child_pid(paths, &id).filter(|pid| crate::session::pid_alive(*pid))
            else {
                continue;
            };
            let ancestors = self.sessions_below(pid)?;
            for next in live.iter().filter(|next| {
                next.runtime == Runtime::Agy
                    && next.agent != old.agent
                    && ancestors.contains(&next.session_id)
            }) {
                if self.session_host(&next.session_id)?.is_none() {
                    splits.push((old.agent.clone(), next.agent.clone()));
                }
            }
        }
        splits.sort_unstable();
        splits.dedup();
        Ok(splits)
    }

    /// Every session on record, ended ones too (kept until explicitly removed), most
    /// recently active first: what a companion session forks from.
    pub fn all_sessions(&self) -> Result<Vec<Session>, StoreError> {
        let columns = self.session_cols();
        let sql = format!("SELECT {columns} FROM sessions ORDER BY last_seen DESC");
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map([], session_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The sessions a Senate-owned terminal has run, with its host's id,
    /// leaving out native IDs retired by a hosted seat; most recently
    /// active first.
    pub(crate) fn hosted_sessions(&self) -> Result<Vec<(Session, EventId)>, StoreError> {
        let columns = self.session_cols();
        let sql = format!(
            "SELECT {columns}, host_id FROM sessions
             WHERE host_id IS NOT NULL
               AND session_id NOT IN (SELECT session_id FROM hosted_native_seats WHERE retired = 1)
             ORDER BY last_seen DESC"
        );
        let conn = self.conn();
        let mut query = conn.prepare(&sql)?;
        let rows = query.query_map([], |row| {
            Ok((session_from_row(row)?, row.get::<_, String>(19)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (session, host) = row?;
            out.push((session, parse_host_id(&host)?));
        }
        Ok(out)
    }

    /// Session registry rows other than native IDs retired by a hosted seat.
    pub(crate) fn current_sessions(&self) -> Result<Vec<Session>, StoreError> {
        let columns = self.session_cols();
        let sql = format!(
            "SELECT {columns} FROM sessions
             WHERE session_id NOT IN (SELECT session_id FROM hosted_native_seats WHERE retired = 1)
             ORDER BY last_seen DESC"
        );
        let conn = self.conn();
        let mut query = conn.prepare(&sql)?;
        let rows = query.query_map([], session_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn live_sessions(&self) -> Result<Vec<Session>, StoreError> {
        let columns = self.session_cols();
        let sql =
            format!("SELECT {columns} FROM sessions WHERE state = 'live' ORDER BY last_seen DESC");
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map([], session_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Ids of sessions whose hooks ran below process `pid`.
    pub fn sessions_below(&self, pid: u32) -> Result<Vec<String>, StoreError> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT session_id FROM session_ancestors WHERE pid = ?1")?;
        let rows = stmt.query_map([i64::from(pid)], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Set a session's last activity to `at` (tests only).
    #[cfg(all(test, unix))]
    pub(crate) fn set_last_seen(&self, id: &str, at: DateTime<Utc>) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE sessions SET last_seen = ?2 WHERE session_id = ?1",
            params![id, at.timestamp_millis()],
        )?;
        Ok(())
    }

    pub fn touch_session(&self, id: &str) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE sessions SET last_seen = ?2 WHERE session_id = ?1",
            params![id, now_ms()],
        )?;
        Ok(())
    }

    pub fn set_joined_committee(
        &self,
        id: &str,
        committee: Option<&CommitteeId>,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE sessions SET joined_committee = ?2, last_seen = ?3 WHERE session_id = ?1",
            params![id, committee.map(CommitteeId::as_str), now_ms()],
        )?;
        Ok(())
    }

    /// Commit the session's explicit choices and return anything held for its old seat
    /// to routing before another hook or delivery can see the new binding.
    pub fn join_session(&self, id: &str, committee: &CommitteeId) -> Result<Session, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let columns = self.session_cols();
        let sql = format!(
            "UPDATE sessions SET joined_committee = ?2, last_seen = ?3
             WHERE session_id = ?1 AND state != 'ended' RETURNING {columns}"
        );
        let session = tx.query_row(
            &sql,
            params![id, committee.as_str(), now_ms()],
            session_from_row,
        )?;
        tx.execute(
            "UPDATE queue SET status = 'pending', session_id = NULL
             WHERE session_id = ?1 AND status = 'queued' AND (agent != ?2 OR committee != ?3)",
            params![id, session.agent.as_str(), committee.as_str()],
        )?;
        tx.commit()?;
        Ok(session)
    }

    /// The branch a session is on and the committee its worktree says,
    /// when the worktree changed under it (the branch was switched).
    pub fn set_inferred(
        &self,
        id: &str,
        branch: Option<&str>,
        inferred: Option<&(CommitteeId, CommitteeSource)>,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE sessions SET branch = ?2, inferred_committee = ?3, committee_source = ?4
             WHERE session_id = ?1",
            params![
                id,
                branch,
                inferred.map(|(c, _)| c.as_str()),
                inferred.map(|(_, s)| s.as_str())
            ],
        )?;
        Ok(())
    }

    /// Record this adapter's result only for the instance it contacted.
    pub(crate) fn record_transport(
        &self,
        session: &Session,
        reachable: bool,
    ) -> Result<bool, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE sessions SET socket_ok=?3,
            state=CASE WHEN ?3 THEN state ELSE 'stale' END
            WHERE session_id=?1 AND incarnation=?2 AND state='live'",
            params![
                session.session_id,
                session.incarnation.cast_signed(),
                reachable
            ],
        )? > 0;
        if changed && !reachable {
            release_interrupted(&tx, &session.session_id)?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Restore a local Codex registration after a failed delivery. The caller
    /// has checked the process against the kernel. Fence the write against a
    /// concurrent end, rebind, or handover to a hosted backend.
    pub(crate) fn revive_native_codex(
        &self,
        session: &Session,
        owner: &crate::kernel_process::BoundProcess,
    ) -> Result<bool, StoreError> {
        let owner =
            serde_json::to_string(owner).map_err(|error| StoreError::Corrupt(error.to_string()))?;
        Ok(self.conn().execute(
            "UPDATE sessions SET state='live', last_seen=?4
             WHERE session_id=?1 AND incarnation=?2 AND state IN ('live', 'stale')
               AND runtime='codex' AND host_id IS NULL
               AND NOT EXISTS (SELECT 1 FROM hosted_codex_backends WHERE session_id=?1)
               AND EXISTS (SELECT 1 FROM native_process_claims WHERE session_id=?1 AND owner=?3)",
            params![
                session.session_id,
                session.incarnation.cast_signed(),
                owner,
                now_ms()
            ],
        )? == 1)
    }

    /// Mark a session stale or ended and hand its hook-held items back to
    /// routing. Returns whether the state changed.
    pub fn set_session_state(&self, id: &str, state: SessionState) -> Result<bool, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE sessions SET state = ?2 WHERE session_id = ?1 AND state != ?2",
            params![id, state.as_str()],
        )? > 0;
        if state != SessionState::Live {
            release_interrupted(&tx, id)?;
        }
        tx.commit()?;
        Ok(changed)
    }

    pub(crate) fn mark_host_gone(
        &self,
        session_id: &str,
        id: &EventId,
    ) -> Result<bool, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE sessions SET state = 'stale'
             WHERE session_id = ?1 AND host_id = ?2 AND state = 'live'",
            params![session_id, id.to_string()],
        )? > 0;
        if changed {
            release_interrupted(&tx, session_id)?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Hand items held for `id`'s hooks that are not `agent`'s back to
    /// routing: the session speaks as `agent` now (a pin changed it), and
    /// what was held for its old agent goes to that agent's other sessions.
    pub fn release_held_for_others(
        &self,
        id: &str,
        agent: &SenatorName,
    ) -> Result<usize, StoreError> {
        Ok(self.conn().execute(
            "UPDATE queue SET status = 'pending', session_id = NULL
             WHERE session_id = ?1 AND status = 'queued' AND agent != ?2",
            params![id, agent_text(agent)],
        )?)
    }

    pub(crate) fn history_name(
        &self,
        id: &str,
    ) -> Result<Option<(Option<SenatorName>, String)>, StoreError> {
        let raw: Option<(Option<String>, String)> = self
            .conn()
            .query_row(
                "SELECT alias,shown FROM history_names WHERE session_id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(raw.map(|(alias, shown)| (alias.and_then(|alias| alias.parse().ok()), shown)))
    }

    pub(crate) fn remember_history_name(
        &self,
        id: &str,
        alias: Option<&SenatorName>,
        shown: &str,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "INSERT OR IGNORE INTO history_names VALUES (?1,?2,?3)",
            params![id, alias.map(ToString::to_string), shown],
        )?;
        Ok(())
    }

    /// The periodic sweep expires delivery bookkeeping and leaves session
    /// records in History until the person removes them.
    pub(crate) fn prune_delivery(&self, older_than: Duration) -> Result<(), StoreError> {
        let cutoff = now_ms() - i64::try_from(older_than.as_millis()).unwrap_or(i64::MAX);
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        prune_delivery(&tx, cutoff)?;
        tx.commit()?;
        Ok(())
    }

    /// Forget expired sessions and delivered items. A host can still own
    /// a stale session after an inbox failure, so keep it while the lock is held.
    pub fn prune(&self, older_than: Duration, paths: &Paths) -> Result<(), StoreError> {
        let cutoff = now_ms() - i64::try_from(older_than.as_millis()).unwrap_or(i64::MAX);
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM sessions
             WHERE host_id IS NULL AND state IN ('ended', 'stale') AND last_seen < ?1
                   AND session_id NOT IN (SELECT session_id FROM hosted_projects WHERE worktree IS NOT NULL)",
            [cutoff],
        )?;
        let hosted = {
            let mut query = tx.prepare(
                "SELECT session_id, host_id FROM sessions
                 WHERE host_id IS NOT NULL AND state IN ('ended', 'stale') AND last_seen < ?1
                   AND session_id NOT IN (SELECT session_id FROM hosted_projects WHERE worktree IS NOT NULL)
                   AND agent NOT IN (SELECT agent FROM hosted_paused)",
            )?;
            let rows = query.query_map([cutoff], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        for (session_id, host_id) in hosted {
            let running = host_id
                .map_err(StoreError::from)
                .and_then(|id| parse_host_id(&id))
                .and_then(|id| host::running(paths, &id).map_err(StoreError::from));
            match running {
                Ok(false) => {
                    tx.execute("DELETE FROM sessions WHERE session_id = ?1", [&session_id])?;
                }
                Ok(true) => {}
                Err(error) => {
                    tracing::warn!(%session_id, %error, "keeping an expired hosted session with unverifiable ownership")
                }
            }
        }
        prune_delivery(&tx, cutoff)?;
        tx.commit()?;
        Ok(())
    }

    // ---- freeing what has expired -----------------------------------------

    /// Forget the given sessions whose hosts have stopped. Returns the count.
    pub fn delete_sessions(&self, ids: &[String], paths: &Paths) -> Result<usize, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let mut gone = 0;
        for id in ids {
            if let Some(host_id) = session_host(&tx, id)?
                && host::running(paths, &host_id)?
            {
                continue;
            }
            let removed = tx.execute(
                "DELETE FROM sessions WHERE session_id = ?1
                   AND session_id NOT IN (SELECT session_id FROM hosted_projects WHERE worktree IS NOT NULL)
                   AND (host_id IS NULL OR agent NOT IN (SELECT agent FROM hosted_paused))",
                [id],
            )?;
            if removed == 0 {
                continue;
            }
            tx.execute("DELETE FROM hosted_projects WHERE session_id=?1", [id])?;
            tx.execute("DELETE FROM history_names WHERE session_id=?1", [id])?;
            tx.execute("UPDATE queue SET status='pending', session_id=NULL WHERE session_id=?1 AND status='queued'", [id])?;
            gone += removed;
            tx.execute("DELETE FROM session_ancestors WHERE session_id = ?1", [id])?;
            tx.execute(
                "DELETE FROM hosted_native_seats WHERE session_id = ?1",
                [id],
            )?;
            tx.execute("DELETE FROM hosted_models WHERE session_id = ?1", [id])?;
        }
        tx.commit()?;
        Ok(gone)
    }

    /// What `senate cleanup` leaves of a session whose senator lost its
    /// seat: the row History reads (who, where, when, where its transcript
    /// is, its recorded name and model), and nothing that lists it, reaches
    /// it or restores it as it stands. It is recorded ended, loses its
    /// host, its inbox socket, token and process, and its senator's
    /// stopped-on-purpose mark. A live session, a paused senator's, and one
    /// whose host still runs are left as they are (`None`); otherwise the
    /// host it had, whose directory can go.
    pub(crate) fn retire_session(
        &self,
        id: &str,
        paths: &Paths,
    ) -> Result<Option<Option<EventId>>, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let host = session_host(&tx, id)?;
        if let Some(host) = &host
            && host::running(paths, host)?
        {
            return Ok(None);
        }
        let retired = tx.execute(
            "UPDATE sessions
             SET state = 'ended', host_id = NULL, socket = NULL, token = NULL,
                 claude_pid = NULL, socket_ok = NULL
             WHERE session_id = ?1 AND state != 'live'
               AND agent NOT IN (SELECT agent FROM hosted_paused)",
            [id],
        )?;
        if retired == 0 {
            return Ok(None);
        }
        tx.execute(
            "UPDATE queue SET status = 'pending', session_id = NULL
             WHERE session_id = ?1 AND status = 'queued'",
            [id],
        )?;
        for table in [
            "session_ancestors",
            "native_process_claims",
            "legacy_sessions",
            "hosted_codex_backends",
        ] {
            tx.execute(&format!("DELETE FROM {table} WHERE session_id = ?1"), [id])?;
        }
        tx.execute(
            "DELETE FROM hosted_stopped
             WHERE agent = (SELECT agent FROM sessions WHERE session_id = ?1)",
            [id],
        )?;
        tx.commit()?;
        Ok(Some(host))
    }

    /// How many messages wait (pending, or held for hooks) for each agent
    /// on each committee, and each seat this bridge keeps a cursor for.
    pub(crate) fn waiting_by_seat(
        &self,
    ) -> Result<std::collections::BTreeMap<(SenatorName, CommitteeId), usize>, StoreError> {
        let conn = self.conn();
        let mut out = std::collections::BTreeMap::new();
        let mut stmt = conn.prepare(
            "SELECT agent, committee, SUM(status IN ('pending', 'queued')) FROM queue
             GROUP BY agent, committee
             UNION ALL SELECT agent, committee, 0 FROM cursors",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (agent, committee, waiting) = row?;
            if let (Ok(agent), Ok(committee)) =
                (agent.parse::<SenatorName>(), CommitteeId::new(committee))
            {
                *out.entry((agent, committee)).or_default() +=
                    usize::try_from(waiting).unwrap_or(0);
            }
        }
        Ok(out)
    }

    /// Agents with queued items or cursors and no contact since `cutoff_ms`:
    /// none of their sessions is registered (other than `ignoring`, which
    /// is being forgotten), and no cursor, queue row or session of theirs
    /// is newer. Committees in `keep` are left out.
    pub fn idle_agents(
        &self,
        cutoff_ms: i64,
        ignoring: &std::collections::BTreeSet<String>,
        keep: &std::collections::BTreeSet<CommitteeId>,
    ) -> Result<Vec<IdleAgent>, StoreError> {
        let conn = self.conn();
        let mut agents: std::collections::BTreeMap<String, IdleAgent> =
            std::collections::BTreeMap::new();
        let mut newest: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
        let mut bump = |agent: &str, at: i64| {
            let e = newest.entry(agent.to_string()).or_insert(0);
            *e = (*e).max(at);
        };
        {
            let mut stmt = conn.prepare("SELECT agent, committee, touched FROM cursors")?;
            for row in stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })? {
                let (agent, committee, touched) = row?;
                bump(&agent, touched);
                let Ok(committee) = CommitteeId::new(committee) else {
                    continue;
                };
                if let Ok(path) = agent.parse::<SenatorName>() {
                    agents
                        .entry(agent.clone())
                        .or_insert_with(|| IdleAgent {
                            agent: path,
                            committees: Vec::new(),
                            items: 0,
                        })
                        .committees
                        .push(committee);
                }
            }
        }
        {
            let mut stmt = conn.prepare(
                "SELECT agent, committee, enqueued_at, COALESCE(delivered_at, 0) FROM queue",
            )?;
            for row in stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })? {
                let (agent, committee, enqueued, delivered) = row?;
                bump(&agent, enqueued.max(delivered));
                if let (Ok(path), Ok(committee)) =
                    (agent.parse::<SenatorName>(), CommitteeId::new(committee))
                {
                    let entry = agents.entry(agent.clone()).or_insert_with(|| IdleAgent {
                        agent: path,
                        committees: Vec::new(),
                        items: 0,
                    });
                    entry.items += 1;
                    if !entry.committees.contains(&committee) {
                        entry.committees.push(committee);
                    }
                }
            }
        }
        let mut registered: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        {
            let mut stmt = conn.prepare("SELECT session_id, agent, last_seen FROM sessions")?;
            for row in stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })? {
                let (id, agent, seen) = row?;
                bump(&agent, seen);
                if !ignoring.contains(&id) {
                    registered.insert(agent);
                }
            }
        }
        Ok(agents
            .into_iter()
            .filter(|(agent, _)| {
                !registered.contains(agent) && newest.get(agent).copied().unwrap_or(0) < cutoff_ms
            })
            .map(|(_, mut idle)| {
                idle.committees.retain(|c| !keep.contains(c));
                idle
            })
            .filter(|idle| !idle.committees.is_empty())
            .collect())
    }

    /// Forget an agent's cursors, queued items and dropped counts on
    /// `committees`. Returns (cursors, items) removed.
    pub fn forget_agent(
        &self,
        agent: &SenatorName,
        committees: &[CommitteeId],
    ) -> Result<(usize, usize), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let (mut cursors, mut items) = (0, 0);
        for committee in committees {
            let args = params![agent_text(agent), committee.as_str()];
            cursors += tx.execute(
                "DELETE FROM cursors WHERE agent = ?1 AND committee = ?2",
                args,
            )?;
            tx.execute(
                "DELETE FROM delivery_reads WHERE agent = ?1 AND committee = ?2",
                args,
            )?;
            items += tx.execute(
                "DELETE FROM queue WHERE agent = ?1 AND committee = ?2",
                args,
            )?;
            tx.execute(
                "DELETE FROM dropped WHERE agent = ?1 AND committee = ?2",
                args,
            )?;
        }
        tx.commit()?;
        Ok((cursors, items))
    }

    // ---- queue -----------------------------------------------------------

    /// Retire undelivered room history, including items held for a hook.
    /// Keep the closing report at `end` eligible for delivery.
    pub(crate) fn cancel_conference_history(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        end: Seq,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE queue SET status = 'cancelled', recovering = 0, redelivered = 0,
                via = 'conference_adjourned'
             WHERE agent = ?1 AND committee = ?2 AND seq < ?3
                AND (status IN ('pending', 'queued') OR (status = 'inflight' AND recovering = 1))",
            params![agent_text(agent), committee.as_str(), seq_sql(end)],
        )?;
        Ok(())
    }

    fn items(
        &self,
        filter: &str,
        args: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<QueueItem>, StoreError> {
        let sql =
            format!("SELECT {ITEM_COLS} FROM queue WHERE {filter} ORDER BY agent, committee, seq");
        let conn = self.conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(args, item_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// What `agent` has waiting to be pushed (pending, or held for hooks).
    pub fn waiting_for(&self, agent: &SenatorName) -> Result<Vec<QueueItem>, StoreError> {
        self.items(
            "agent = ?1 AND status IN ('pending', 'queued')",
            &[&agent_text(agent)],
        )
    }

    /// Items waiting for routing, by agent, committee, then seq.
    pub fn pending(&self) -> Result<Vec<QueueItem>, StoreError> {
        self.items("status = 'pending' AND recovering = 0", &[])
    }

    /// `agent`'s items on `committee` waiting for routing.
    pub fn pending_for(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
    ) -> Result<Vec<QueueItem>, StoreError> {
        self.items(
            "status = 'pending' AND recovering = 0 AND agent = ?1 AND committee = ?2",
            &[&agent_text(agent), &committee.as_str()],
        )
    }

    /// Items held for this session's hooks.
    pub fn queued_for(&self, session_id: &str) -> Result<Vec<QueueItem>, StoreError> {
        self.items(
            "status = 'queued' AND recovering = 0 AND session_id = ?1",
            &[&session_id],
        )
    }

    /// Delivered roots from the uplink or an internal desk forward.
    pub(crate) fn delivered_relays(
        &self,
        session: &str,
        committee: &CommitteeId,
        for_reminder: bool,
    ) -> Result<Vec<QueueItem>, StoreError> {
        self.items(
            "session_id = ?1 AND committee = ?2 AND status = 'delivered'
            AND json_extract(event, '$.kind') IN ('question', 'request')
            AND (NOT ?3 OR (relay_reminded = 0 AND json_extract(event, '$.kind') = 'question'))
            AND json_extract(event, '$.thread') IS NULL
            AND json_extract(event, '$.from') IN ('committee', 'speaker')
            AND json_type(event, '$.meta.origin') = 'object'",
            &[&session, &committee.as_str(), &for_reminder],
        )
    }

    pub(crate) fn mark_relay_reminded(
        &self,
        session: &str,
        event: &Event,
    ) -> Result<bool, StoreError> {
        Ok(self.conn().execute(
            "UPDATE queue SET relay_reminded = 1 WHERE session_id = ?1 AND committee = ?2
            AND seq = ?3 AND json_extract(event, '$.id') = ?4 AND relay_reminded = 0",
            params![
                session,
                event.committee.as_str(),
                seq_sql(event.seq),
                event.id.to_string()
            ],
        )? != 0)
    }

    /// Every item in a state other than delivered (for tests and status).
    pub fn undelivered(&self) -> Result<Vec<QueueItem>, StoreError> {
        self.items("status NOT IN ('delivered', 'cancelled')", &[])
    }

    pub fn item(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        seq: Seq,
    ) -> Result<Option<QueueItem>, StoreError> {
        Ok(self
            .items(
                "agent = ?1 AND committee = ?2 AND seq = ?3",
                &[&agent_text(agent), &committee.as_str(), &seq_sql(seq)],
            )?
            .into_iter()
            .next())
    }

    pub fn local_deliveries(
        &self,
        event: &Event,
    ) -> Result<Vec<crate::ipc::LocalDelivery>, StoreError> {
        Ok(self
            .tracked_deliveries(event)?
            .into_iter()
            .map(|row| crate::ipc::LocalDelivery {
                reach: row.reach(),
                since: Some(
                    row.acted_at
                        .or(row.seen_at)
                        .unwrap_or_else(|| row.waiting_since()),
                ),
                stuck: row.stuck(),
                agent: row.item.agent,
                state: row.item.status,
                via: row.via,
            })
            .collect())
    }

    pub fn counts(&self) -> Result<QueueCounts, StoreError> {
        self.counts_for(None)
    }

    pub fn counts_for(&self, committee: Option<&CommitteeId>) -> Result<QueueCounts, StoreError> {
        let conn = self.conn();
        let sql = match committee {
            Some(_) => {
                "SELECT status, COUNT(*) FROM queue WHERE status IN ('pending','inflight','queued') AND committee=?1 GROUP BY status"
            }
            None => {
                "SELECT status, COUNT(*) FROM queue WHERE status IN ('pending','inflight','queued') GROUP BY status"
            }
        };
        let mut stmt = conn.prepare(sql)?;
        let params = rusqlite::params_from_iter(committee.map(CommitteeId::as_str));
        let rows = stmt.query_map(params, |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        let mut counts = QueueCounts::default();
        for row in rows {
            let (status, n) = row?;
            let n = u64::try_from(n).unwrap_or(0);
            match ItemStatus::parse(&status) {
                Some(ItemStatus::Pending) => counts.pending = n,
                Some(ItemStatus::Inflight) => counts.inflight = n,
                Some(ItemStatus::Queued) => counts.queued = n,
                _ => {}
            }
        }
        Ok(counts)
    }

    /// Conditional move of `keys` to `to`; returns the keys that moved.
    /// `where_extra` narrows which current rows may move.
    fn transition(
        &self,
        keys: &[ItemKey],
        to: ItemStatus,
        session_id: Option<&str>,
        via: Option<&str>,
        where_extra: &str,
        incarnation: Option<u64>,
    ) -> Result<Vec<ItemKey>, StoreError> {
        // Recorded delivered: a re-sent item has now been sent again, and
        // the note it carried is not repeated in a later delivery.
        let delivered_at = (to == ItemStatus::Delivered).then(now_ms);
        let sql = format!(
            "UPDATE queue SET status = ?1, session_id = CASE WHEN ?1='pending' THEN NULL ELSE ?2 END,
                 claim_incarnation = CASE WHEN ?1 IN ('inflight','delivered','queued') THEN ?8 END,
                 via = COALESCE(?3, via),
                 delivered_at = COALESCE(?4, delivered_at),
                 redelivered = CASE WHEN ?4 IS NULL THEN redelivered ELSE 0 END
             WHERE agent = ?5 AND committee = ?6 AND seq = ?7 AND ({where_extra})
             AND (status != 'inflight' OR ?8 IS NULL OR (session_id=?2 AND claim_incarnation=?8))"
        );
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if let Some((id, generation)) = session_id.zip(incarnation)
            && !current_incarnation(&tx, id, generation)?
        {
            return Ok(Vec::new());
        }
        let mut moved = Vec::new();
        {
            let mut stmt = tx.prepare(&sql)?;
            for key in keys {
                let n = stmt.execute(params![
                    to.as_str(),
                    session_id,
                    via,
                    delivered_at,
                    agent_text(&key.0),
                    key.1.as_str(),
                    seq_sql(key.2),
                    incarnation.map(u64::cast_signed),
                ])?;
                if n > 0 {
                    moved.push(key.clone());
                } else if incarnation.is_some()
                    && matches!(
                        to,
                        ItemStatus::Delivered | ItemStatus::Queued | ItemStatus::Pending
                    )
                {
                    tracing::debug!(session_id, incarnation, seq=%key.2, "ignored stale or superseded delivery claim");
                }
            }
        }
        tx.commit()?;
        Ok(moved)
    }

    /// Batcher: `pending → inflight` for `session`.
    pub fn claim_inflight(
        &self,
        keys: &[ItemKey],
        session: &str,
        incarnation: u64,
    ) -> Result<Vec<ItemKey>, StoreError> {
        self.transition(
            keys,
            ItemStatus::Inflight,
            Some(session),
            None,
            "status = 'pending' AND recovering = 0 AND NOT EXISTS (SELECT 1 FROM hosted_paused WHERE sleep_session=?2 AND phase IS NOT NULL)",
            Some(incarnation),
        )
    }

    /// Batcher retrying an inbox: pending items, and items held for
    /// `session`'s hooks, go `inflight` for it.
    pub fn claim_inflight_with_held(
        &self,
        keys: &[ItemKey],
        session: &str,
        incarnation: u64,
    ) -> Result<Vec<ItemKey>, StoreError> {
        // In the WHERE clause `session_id` is the row's current value and
        // `?2` the session being claimed for.
        self.transition(
            keys,
            ItemStatus::Inflight,
            Some(session),
            None,
            "recovering = 0 AND NOT EXISTS (SELECT 1 FROM hosted_paused WHERE sleep_session=?2 AND phase IS NOT NULL) AND (status = 'pending' OR (status = 'queued' AND session_id = ?2))",
            Some(incarnation),
        )
    }

    /// `inflight → delivered` after a push.
    pub fn finish_inflight(
        &self,
        keys: &[ItemKey],
        session: &str,
        incarnation: u64,
        via: &str,
    ) -> Result<Vec<ItemKey>, StoreError> {
        self.transition(
            keys,
            ItemStatus::Delivered,
            Some(session),
            Some(via),
            "status = 'inflight'",
            Some(incarnation),
        )
    }

    /// `pending → queued`, in one step: held for `session`'s hooks, for a
    /// session nothing can be pushed to. There is no moment when the items
    /// are in flight, so a hook running meanwhile finds them.
    pub fn hold_pending_for_hooks(
        &self,
        keys: &[ItemKey],
        session: &str,
        incarnation: u64,
    ) -> Result<Vec<ItemKey>, StoreError> {
        self.transition(
            keys,
            ItemStatus::Queued,
            Some(session),
            None,
            "status = 'pending' AND recovering = 0 AND NOT EXISTS (SELECT 1 FROM hosted_paused WHERE sleep_session=?2 AND phase IS NOT NULL)",
            Some(incarnation),
        )
    }

    /// `inflight → queued`: held for `session`'s hooks.
    pub fn hold_for_hooks(
        &self,
        keys: &[ItemKey],
        session: &str,
        incarnation: u64,
    ) -> Result<Vec<ItemKey>, StoreError> {
        self.transition(
            keys,
            ItemStatus::Queued,
            Some(session),
            None,
            "status = 'inflight'",
            Some(incarnation),
        )
    }

    /// `inflight → pending`: back to routing.
    pub fn release(
        &self,
        keys: &[ItemKey],
        session: &str,
        incarnation: u64,
    ) -> Result<Vec<ItemKey>, StoreError> {
        self.transition(
            keys,
            ItemStatus::Pending,
            Some(session),
            None,
            "status = 'inflight'",
            Some(incarnation),
        )
    }

    /// A hook takes items: pending ones, or ones held for this session.
    pub fn claim_for_hook(
        &self,
        keys: &[ItemKey],
        session: &str,
        incarnation: u64,
    ) -> Result<Vec<ItemKey>, StoreError> {
        // In the WHERE clause `session_id` is the row's current value and
        // `?2` the session being claimed for.
        self.transition(
            keys,
            ItemStatus::Delivered,
            Some(session),
            Some("hook"),
            "recovering = 0 AND NOT EXISTS (SELECT 1 FROM hosted_paused WHERE sleep_session=?2 AND phase IS NOT NULL) AND (status = 'pending' OR (status = 'queued' AND session_id = ?2))",
            Some(incarnation),
        )
    }

    // ---- the delivery check ([`crate::daemon`], `delivery_check`) ---------

    /// What is handed or held for a live session and not known seen by its
    /// agent: items held for its hooks, and items a runtime took within
    /// `window` whose session shows no evidence of them yet. A companion's
    /// item (`spawned`) is not followed: the session was started with it.
    pub fn unseen(&self, window: Duration) -> Result<Vec<Tracked>, StoreError> {
        let cutoff = now_ms() - i64::try_from(window.as_millis()).unwrap_or(i64::MAX);
        let sql = format!(
            "SELECT {ITEM_COLS}, via, delivered_at, seen_at, acted_at, stuck_at FROM queue
             WHERE session_id IS NOT NULL AND recovering = 0 AND (status = 'queued'
                OR (status = 'delivered' AND seen_at IS NULL
                    AND COALESCE(via, '') NOT IN ('spawned', 'catch_up')
                    AND delivered_at >= ?1 AND enqueued_at >= ?1))
             ORDER BY agent, committee, seq"
        );
        let conn = self.conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([cutoff], tracked_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// One item with what the delivery check knows of it.
    pub fn tracked(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        seq: Seq,
    ) -> Result<Option<Tracked>, StoreError> {
        let sql = format!(
            "SELECT {ITEM_COLS}, via, delivered_at, seen_at, acted_at, stuck_at FROM queue
             WHERE agent = ?1 AND committee = ?2 AND seq = ?3"
        );
        Ok(self
            .conn()
            .query_row(
                &sql,
                params![agent_text(agent), committee.as_str(), seq_sql(seq)],
                tracked_from_row,
            )
            .optional()?)
    }

    /// The session's own record shows these: its agent has them. Returns
    /// how many were not known seen before.
    ///
    /// Only the session's current incarnation may say so, and only of what
    /// was handed to this session. What an earlier incarnation of the same
    /// session took counts too: its record is the same conversation, so the
    /// evidence holds across a reconnect. Were it left unmarked it would be
    /// found unseen, and shown in the record, on every pass for a day.
    pub fn agent_saw(
        &self,
        keys: &[ItemKey],
        session: &str,
        incarnation: u64,
    ) -> Result<usize, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let mut seen = tx.prepare(
            "UPDATE queue SET seen_at = ?4 WHERE agent = ?1 AND committee = ?2 AND seq = ?3
               AND status = 'delivered' AND seen_at IS NULL AND session_id=?5
               AND COALESCE(claim_incarnation,1)<=?6",
        )?;
        if !current_incarnation(&tx, session, incarnation)? {
            return Ok(0);
        }
        let mut marked = 0;
        for key in keys {
            marked += seen.execute(params![
                agent_text(&key.0),
                key.1.as_str(),
                seq_sql(key.2),
                now_ms(),
                session,
                incarnation.cast_signed()
            ])?;
        }
        drop(seen);
        tx.commit()?;
        Ok(marked)
    }

    /// Items reported as not getting through that have got through since:
    /// seen, or taken by the session at one of its own hooks.
    pub fn recovered(&self) -> Result<Vec<Tracked>, StoreError> {
        let sql = format!(
            "SELECT {ITEM_COLS}, via, delivered_at, seen_at, acted_at, stuck_at FROM queue
             WHERE stuck_at IS NOT NULL AND status = 'delivered'
               AND (seen_at IS NOT NULL OR (via = 'hook' AND delivered_at > stuck_at))
             ORDER BY agent, committee, seq"
        );
        let conn = self.conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], tracked_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The sender and the chair have been told these got through.
    pub fn clear_stuck(&self, keys: &[ItemKey]) -> Result<(), StoreError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "UPDATE queue SET stuck_at = NULL WHERE agent = ?1 AND committee = ?2 AND seq = ?3",
        )?;
        for key in keys {
            stmt.execute(params![agent_text(&key.0), key.1.as_str(), seq_sql(key.2)])?;
        }
        Ok(())
    }

    /// The sender and the chair are being told these are not getting
    /// through. Returns the ones not reported before.
    pub fn mark_stuck(&self, keys: &[ItemKey]) -> Result<Vec<ItemKey>, StoreError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "UPDATE queue SET stuck_at = ?4 WHERE agent = ?1 AND committee = ?2 AND seq = ?3
               AND stuck_at IS NULL AND seen_at IS NULL",
        )?;
        let mut marked = Vec::new();
        for key in keys {
            if stmt.execute(params![
                agent_text(&key.0),
                key.1.as_str(),
                seq_sql(key.2),
                now_ms()
            ])? > 0
            {
                marked.push(key.clone());
            }
        }
        Ok(marked)
    }

    /// Offer again what `session` was handed and shows no sign of: back to
    /// held for it, flagged re-sent, so the delivery that follows says it
    /// may already have been seen. What an earlier incarnation of the same
    /// session took is offered to the current one, which then holds it.
    pub fn offer_again(
        &self,
        keys: &[ItemKey],
        session: &str,
        incarnation: u64,
    ) -> Result<Vec<ItemKey>, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if !current_incarnation(&tx, session, incarnation)? {
            return Ok(Vec::new());
        }
        let mut stmt = tx.prepare(
            "UPDATE queue SET status = 'queued', redelivered = 1, reoffered = 1, claim_incarnation = ?5
             WHERE agent = ?1 AND committee = ?2 AND seq = ?3 AND session_id = ?4
               AND status = 'delivered' AND seen_at IS NULL AND reoffered = 0 AND COALESCE(claim_incarnation,1)<=?5",
        )?;
        let mut moved = Vec::new();
        for key in keys {
            if stmt.execute(params![
                agent_text(&key.0),
                key.1.as_str(),
                seq_sql(key.2),
                session,
                incarnation.cast_signed()
            ])? > 0
            {
                moved.push(key.clone());
            }
        }
        drop(stmt);
        tx.commit()?;
        Ok(moved)
    }

    /// Every delivery of one event on this machine, for `receipt`.
    fn tracked_deliveries(&self, event: &Event) -> Result<Vec<Tracked>, StoreError> {
        let sql = format!(
            "SELECT {ITEM_COLS}, via, delivered_at, seen_at, acted_at, stuck_at FROM queue
             WHERE committee = ?1 AND seq = ?2 AND json_extract(event, '$.id') = ?3
             ORDER BY agent"
        );
        let conn = self.conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![
                event.committee.as_str(),
                seq_sql(event.seq),
                event.id.to_string()
            ],
            tracked_from_row,
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Which of `keys` are flagged re-sent after a restart and not yet
    /// recorded delivered.
    pub fn redelivered(&self, keys: &[ItemKey]) -> Result<Vec<ItemKey>, StoreError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT 1 FROM queue WHERE agent = ?1 AND committee = ?2 AND seq = ?3
               AND redelivered = 1",
        )?;
        let mut out = Vec::new();
        for key in keys {
            if stmt.exists(params![agent_text(&key.0), key.1.as_str(), seq_sql(key.2)])? {
                out.push(key.clone());
            }
        }
        Ok(out)
    }

    // ---- items dropped by the pending cap (`cap_pending`) ----------------

    /// Items of `agent` on `committee` dropped by the cap and not yet
    /// announced.
    pub fn dropped(&self, agent: &SenatorName, committee: &CommitteeId) -> Result<u64, StoreError> {
        let n: Option<i64> = self
            .conn()
            .query_row(
                "SELECT count FROM dropped WHERE agent = ?1 AND committee = ?2",
                params![agent_text(agent), committee.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(n.and_then(|n| u64::try_from(n).ok()).unwrap_or(0))
    }

    /// `n` dropped items were announced in a push that went out.
    pub fn consume_dropped(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        n: u64,
    ) -> Result<(), StoreError> {
        if n == 0 {
            return Ok(());
        }
        let conn = self.conn();
        conn.execute(
            "UPDATE dropped SET count = MAX(count - ?3, 0) WHERE agent = ?1 AND committee = ?2",
            params![
                agent_text(agent),
                committee.as_str(),
                i64::try_from(n).unwrap_or(i64::MAX)
            ],
        )?;
        conn.execute("DELETE FROM dropped WHERE count <= 0", [])?;
        Ok(())
    }

    // ---- task threads ------------------------------------------------------

    /// Remember the Speaker's triage verdict for the thread rooted at `root`.
    pub fn record_verdict(
        &self,
        committee: &CommitteeId,
        root: Seq,
        verdict: TriageVerdict,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "INSERT INTO verdicts (committee, root, verdict) VALUES (?1, ?2, ?3)
             ON CONFLICT (committee, root) DO UPDATE SET verdict = excluded.verdict",
            params![committee.as_str(), seq_sql(root), verdict_str(verdict)],
        )?;
        Ok(())
    }

    pub fn verdict(
        &self,
        committee: &CommitteeId,
        root: Seq,
    ) -> Result<Option<TriageVerdict>, StoreError> {
        let raw: Option<String> = self
            .conn()
            .query_row(
                "SELECT verdict FROM verdicts WHERE committee = ?1 AND root = ?2",
                params![committee.as_str(), seq_sql(root)],
                |r| r.get(0),
            )
            .optional()?;
        Ok(raw.and_then(|v| parse_verdict(&v)))
    }

    /// The session of one agent that owns the thread rooted at `root`: the
    /// first one it was delivered to, or that reported on it. First write
    /// wins. A session id means nothing without its agent, so both are kept
    /// ([`TaskOwner`]).
    pub fn set_owner(
        &self,
        committee: &CommitteeId,
        root: Seq,
        owner: &TaskOwner,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "INSERT OR IGNORE INTO owners (committee, root, agent, session_id)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                committee.as_str(),
                seq_sql(root),
                agent_text(&owner.agent),
                owner.session
            ],
        )?;
        Ok(())
    }

    /// The person has seen `root`'s thread up to `seq`. Never lowers a mark.
    pub fn mark_seen(
        &self,
        committee: &CommitteeId,
        root: Seq,
        seq: Seq,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "INSERT INTO person_seen (committee, root, seen) VALUES (?1, ?2, ?3)
             ON CONFLICT(committee, root) DO UPDATE SET seen = MAX(seen, excluded.seen)",
            params![committee.as_str(), seq_sql(root), seq_sql(seq)],
        )?;
        Ok(())
    }

    /// Every thread of the committee the person has seen some of, with how
    /// far.
    pub fn seen(&self, committee: &CommitteeId) -> Result<Vec<(Seq, Seq)>, StoreError> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT root, seen FROM person_seen WHERE committee = ?1 ORDER BY root")?;
        let rows = stmt.query_map([committee.as_str()], |r| {
            Ok((seq_from(r.get(0)?), seq_from(r.get(1)?)))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn owner(
        &self,
        committee: &CommitteeId,
        root: Seq,
    ) -> Result<Option<TaskOwner>, StoreError> {
        Ok(self
            .conn()
            .query_row(
                "SELECT agent, session_id FROM owners WHERE committee = ?1 AND root = ?2",
                params![committee.as_str(), seq_sql(root)],
                |r| {
                    Ok(TaskOwner {
                        agent: agent_col(r, 0)?,
                        session: r.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    /// Cancel items not yet pushed (pending, or held for hooks): the root
    /// itself, and with `whole_thread` every item in its thread too. With
    /// `agent`, only that agent's items; else every agent's. Returns the keys
    /// cancelled.
    pub fn cancel(
        &self,
        agent: Option<&SenatorName>,
        committee: &CommitteeId,
        root: Seq,
        whole_thread: bool,
        reason: &str,
    ) -> Result<Vec<ItemKey>, StoreError> {
        let waiting = self.items(
            "committee = ?1 AND status IN ('pending', 'queued')",
            &[&committee.as_str()],
        )?;
        let keys: Vec<ItemKey> = waiting
            .iter()
            .filter(|i| agent.is_none_or(|a| &i.agent == a))
            .filter(|i| i.event.seq == root || (whole_thread && i.event.thread == Some(root)))
            .map(QueueItem::key)
            .collect();
        self.transition(
            &keys,
            ItemStatus::Cancelled,
            None,
            Some(reason),
            "status IN ('pending', 'queued')",
            None,
        )
    }

    // ---- hosted spawn attempts -------------------------------------------

    pub(crate) fn spawn_attempt(&self, id: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .conn()
            .query_row(
                "SELECT record FROM spawn_attempts WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(crate) fn insert_spawn_attempt(
        &self,
        id: &str,
        record: &str,
        expires: i64,
    ) -> Result<bool, StoreError> {
        Ok(self.conn().execute(
            "INSERT INTO spawn_attempts (id, record, expires) VALUES (?1, ?2, ?3)
             ON CONFLICT(id) DO NOTHING",
            params![id, record, expires],
        )? == 1)
    }

    pub(crate) fn advance_spawn_attempt(
        &self,
        id: &str,
        expected: &str,
        record: &str,
    ) -> Result<bool, StoreError> {
        Ok(self.conn().execute(
            "UPDATE spawn_attempts SET record = ?3 WHERE id = ?1 AND record = ?2",
            params![id, expected, record],
        )? == 1)
    }

    // ---- replacements under way --------------------------------------------

    /// Record (or update) the replacement of `old`: its JSON record.
    pub fn save_replacement(&self, old: &SenatorName, record: &str) -> Result<(), StoreError> {
        self.conn().execute(
            "INSERT INTO replacements (old, record, updated) VALUES (?1, ?2, ?3)
             ON CONFLICT(old) DO UPDATE SET record = excluded.record, updated = excluded.updated",
            params![agent_text(old), record, now_ms()],
        )?;
        Ok(())
    }

    /// Every replacement under way: the senator replaced and its record.
    pub fn replacements(&self) -> Result<Vec<(SenatorName, String)>, StoreError> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT old, record FROM replacements ORDER BY old")?;
        let rows = stmt.query_map([], |r| Ok((agent_col(r, 0)?, r.get::<_, String>(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The replacement of `old` is finished (or was never started).
    pub fn remove_replacement(&self, old: &SenatorName) -> Result<(), StoreError> {
        self.conn().execute(
            "DELETE FROM replacements WHERE old = ?1",
            params![agent_text(old)],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use senate_core::{Address, Kind, NewEvent};

    use super::*;

    #[test]
    fn spawn_attempt_has_one_durable_launch_claim() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        let first = Store::open(&db).unwrap();
        let second = Store::open(&db).unwrap();
        assert!(
            first
                .insert_spawn_attempt("id", "prepared", i64::MAX)
                .unwrap()
        );
        assert_eq!(
            second.spawn_attempt("id").unwrap().as_deref(),
            Some("prepared")
        );
        assert!(
            !second
                .insert_spawn_attempt("id", "other order", i64::MAX)
                .unwrap()
        );
        assert!(
            first
                .advance_spawn_attempt("id", "prepared", "launching")
                .unwrap()
        );
        assert!(
            !second
                .advance_spawn_attempt("id", "prepared", "launching")
                .unwrap()
        );
        assert_eq!(
            second.spawn_attempt("id").unwrap().as_deref(),
            Some("launching")
        );
    }

    fn committee() -> CommitteeId {
        CommitteeId::new("refund-v2").unwrap()
    }

    /// A pause is tried once: a second start, even after a daemon that
    /// died mid-try, finds the claim and does not try it again. A later
    /// pause is new; `disabled` is no try.
    #[test]
    fn an_auto_resume_is_claimed_once_per_pause() {
        use crate::ipc::{AutoResume, AutoResumeOutcome as O};
        let store = Store::in_memory().unwrap();
        let first = DateTime::from_timestamp_millis(1_000).unwrap();
        store
            .mark_paused(&claude(), &committee(), first, None)
            .unwrap();
        let paused = store.paused(&claude()).unwrap().unwrap();
        assert_eq!(store.claim_auto_resume(&paused, Utc::now()).unwrap(), None);
        // The daemon died mid-try: the claim stands, reported interrupted.
        let earlier = store
            .claim_auto_resume(&paused, Utc::now())
            .unwrap()
            .expect("claimed already");
        assert_eq!(earlier.outcome, O::Attempting);
        assert_eq!(earlier.reason(), "interrupted");

        let failed = AutoResume {
            outcome: O::Failed,
            detail: Some("no such agent".into()),
            dropped: vec!["--yolo".into()],
            ..earlier
        };
        store.record_auto_resume(&failed).unwrap();
        let again = store.claim_auto_resume(&paused, Utc::now()).unwrap();
        assert_eq!(
            again.as_ref().map(AutoResume::reason).as_deref(),
            Some("failed:no such agent")
        );
        assert_eq!(store.auto_resume(&claude()).unwrap(), Some(failed.clone()));
        assert_eq!(store.auto_resumes().unwrap(), vec![failed]);

        // Recorded `disabled`: not a try, so it may be claimed.
        store
            .record_auto_resume(&AutoResume {
                agent: claude(),
                paused_at: first,
                at: Utc::now(),
                outcome: O::Disabled,
                detail: None,
                dropped: vec![],
            })
            .unwrap();
        assert_eq!(store.claim_auto_resume(&paused, Utc::now()).unwrap(), None);

        // A new pause is tried anew.
        let second = DateTime::from_timestamp_millis(2_000).unwrap();
        store
            .mark_paused(&claude(), &committee(), second, None)
            .unwrap();
        let paused = store.paused(&claude()).unwrap().unwrap();
        assert_eq!(store.claim_auto_resume(&paused, Utc::now()).unwrap(), None);

        // Once it is no longer paused, its record is settled and forgotten.
        assert_eq!(store.forget_settled_auto_resumes().unwrap(), 0);
        assert!(
            !store
                .clear_paused_on(&claude(), &CommitteeId::new("other").unwrap())
                .unwrap()
        );
        assert!(store.paused(&claude()).unwrap().is_some());
        assert!(store.clear_paused_on(&claude(), &committee()).unwrap());
        assert!(!store.clear_paused_on(&claude(), &committee()).unwrap());
        assert_eq!(store.forget_settled_auto_resumes().unwrap(), 1);
        assert!(store.auto_resumes().unwrap().is_empty());
    }

    fn agent(s: &str) -> SenatorName {
        s.parse().unwrap()
    }

    fn claude() -> SenatorName {
        agent("claude")
    }

    fn codex() -> SenatorName {
        agent("codex")
    }

    fn event(seq: u64) -> Event {
        NewEvent::new(
            committee(),
            Kind::Question,
            Address::Speaker,
            format!("q{seq}"),
        )
        .to(Address::senator(&claude()))
        .into_event(Seq(seq), Utc::now())
    }

    fn key(agent: &SenatorName, seq: u64) -> ItemKey {
        (agent.clone(), committee(), Seq(seq))
    }

    #[test]
    fn hibernation_claims_serialize_across_connections_and_fence_delivery() -> anyhow::Result<()> {
        use crate::ipc::Hibernation::*;
        let temp = tempfile::tempdir()?;
        let db = temp.path().join("state.db");
        let store = Store::open(&db)?;
        let host = EventId::new();
        let session = store.register_hosted_session(
            &upsert("native"),
            &host,
            &committee(),
            HostedRegistration {
                review_mode: None,
                cursor: None,
                model: &Default::default(),
                private_codex: false,
                project: Default::default(),
            },
        )?;
        assert!(!store.begin_hibernation(&session, &EventId::new())?);
        store.enqueue(&claude(), &event(1))?;
        assert!(!store.begin_hibernation(&session, &host)?);
        store.mark_read(&[key(&claude(), 1)], "native", session.incarnation)?;
        assert!(store.begin_hibernation(&session, &host)?);
        let intent = store.paused(&claude())?.unwrap();
        assert_eq!(intent.phase, Some(Hibernating));
        for seq in 2..102 {
            store.enqueue(&claude(), &event(seq))?;
        }
        let first = [key(&claude(), 2)];
        assert!(
            store
                .claim_inflight(&first, "native", session.incarnation)?
                .is_empty()
        );
        assert!(
            store
                .claim_for_hook(&first, "native", session.incarnation)?
                .is_empty()
        );
        assert!(!store.transition_sleep(&intent, Some(Waking))?);
        store.mark_host_gone("native", &host)?;
        assert!(store.transition_sleep(&intent, Some(Hibernated))?);
        let asleep = store.paused(&claude())?.unwrap();
        assert!(!store.transition_sleep(&intent, None)?);
        // Independent sqlite connections, one start barrier. 100 queued
        // messages and four interactive requests contest the same pause.
        let clients: Vec<_> = (0..4).map(|_| Store::open(&db)).collect::<Result<_, _>>()?;
        let barrier = std::sync::Barrier::new(clients.len());
        let wins = std::thread::scope(|scope| {
            let threads: Vec<_> = clients
                .iter()
                .map(|c| {
                    scope.spawn(|| {
                        barrier.wait();
                        (0..26)
                            .filter(|_| c.transition_sleep(&asleep, Some(Waking)).unwrap())
                            .count()
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|t| t.join().unwrap())
                .sum::<usize>()
        });
        assert_eq!(wins, 1);
        let waking = store.paused(&claude())?.unwrap();
        assert!(store.transition_sleep(&waking, Some(Failed))?);
        drop(store);
        let reopened = Store::open(&db)?;
        assert_eq!(reopened.pending()?.len(), 100);
        let failed = reopened.paused(&claude())?.unwrap();
        assert_eq!(failed.phase, Some(Failed));
        reopened.mark_stopped(&claude(), Utc::now())?;
        assert!(!reopened.transition_sleep(&failed, Some(Waking))?);
        Ok(())
    }

    fn upsert(id: &str) -> SessionUpsert {
        SessionUpsert {
            session_id: id.into(),
            cwd: "/w".into(),
            git_root: None,
            branch: Some("senate/refund-v2/alice".into()),
            inferred_committee: Some((committee(), CommitteeSource::Branch)),
            socket: Some("/tmp/x.sock".into()),
            token: Some("tok".into()),
            claude_pid: Some(42),
            transcript_path: None,
            ancestor_pids: Vec::new(),
            runtime: Runtime::Claude,
            agent: claude(),
            agent_source: AgentSource::Harness,
        }
    }

    /// Replaces the predecessor's migration test (the column it added exists
    /// from the start here): a session's runtime and agent are stored, read
    /// back read-only, and follow the latest hook.
    #[test]
    fn native_seat_confirmation_binds_the_exact_live_process_once() {
        use crate::kernel_process::{self, BoundProcess};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.db");
        let process = kernel_process::inspect(std::process::id()).unwrap();
        let owner = BoundProcess::capture(process.identity).unwrap();
        let store = Store::open(&path).unwrap();
        assert_eq!(
            store.claim_native_process("seat", &owner, true).unwrap(),
            ClaimDecision::NeedsAuthorization
        );
        assert_eq!(store.verified_native_owner("seat").unwrap(), None);
        let proposal = store.pending_native_process("seat").unwrap().unwrap();
        assert!(
            !store
                .authorize_native_process("seat", &EventId::new())
                .unwrap()
        );
        drop(store);

        let store = Store::open(&path).unwrap();
        assert!(store.authorize_native_process("seat", &proposal.0).unwrap());
        assert!(!store.authorize_native_process("seat", &proposal.0).unwrap());
        assert_eq!(store.verified_native_owner("seat").unwrap(), Some(owner));
    }

    #[test]
    fn hosted_codex_backend_survives_restart_and_hook_refresh() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.db");
        let id = EventId::new();
        let committee: CommitteeId = "project".parse().unwrap();
        let mut session = upsert("codex-thread");
        session.runtime = Runtime::Codex;
        let store = Store::open(&path).unwrap();
        store
            .register_hosted_session(
                &session,
                &id,
                &committee,
                HostedRegistration {
                    review_mode: None,
                    cursor: None,
                    model: &Default::default(),
                    private_codex: true,
                    project: Default::default(),
                },
            )
            .unwrap();
        drop(store);

        let store = Store::open(&path).unwrap();
        store.upsert_session(&session).unwrap();
        assert_eq!(
            store.codex_backend(&session.session_id).unwrap(),
            Some(id.clone())
        );

        let replacement = EventId::new();
        store
            .register_hosted_session(
                &session,
                &replacement,
                &committee,
                HostedRegistration {
                    review_mode: None,
                    cursor: None,
                    model: &Default::default(),
                    private_codex: true,
                    project: Default::default(),
                },
            )
            .unwrap();
        store.clear_codex_backend(&session.session_id, &id).unwrap();
        assert_eq!(
            store.codex_backends().unwrap(),
            vec![(session.session_id.clone(), replacement.clone())]
        );
        store
            .mark_host_gone(&session.session_id, &replacement)
            .unwrap();
        store
            .clear_codex_backend(&session.session_id, &replacement)
            .unwrap();
        assert_eq!(store.codex_backend(&session.session_id).unwrap(), None);
        assert_eq!(
            store.session_host(&session.session_id).unwrap(),
            Some(replacement)
        );

        let replacement = EventId::new();
        store
            .register_hosted_session(
                &session,
                &replacement,
                &committee,
                HostedRegistration {
                    review_mode: None,
                    cursor: None,
                    model: &Default::default(),
                    private_codex: false,
                    project: Default::default(),
                },
            )
            .unwrap();
        assert_eq!(store.codex_backend(&session.session_id).unwrap(), None);
    }

    #[test]
    fn a_restore_keeps_or_fills_the_trusted_project_and_never_erases_it() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("state.db")).unwrap();
        let committee: CommitteeId = "project".parse().unwrap();
        let session = upsert("trusted");
        let register = |trusted: Option<&Path>| {
            store
                .register_hosted_session(
                    &session,
                    &EventId::new(),
                    &committee,
                    HostedRegistration {
                        review_mode: None,
                        cursor: None,
                        model: &Default::default(),
                        private_codex: false,
                        project: HostedProject {
                            trusted_common: trusted,
                            worktree: None,
                        },
                    },
                )
                .unwrap();
        };
        // Started untrusted, restored by the person: filled in.
        register(None);
        assert_eq!(store.trusted_project("trusted").unwrap(), None);
        let common = directory.path().join("repo/.git");
        register(Some(&common));
        assert_eq!(
            store.trusted_project("trusted").unwrap(),
            Some(common.clone())
        );
        // Restored again with none to give (an agent's restore): kept.
        register(None);
        assert_eq!(store.trusted_project("trusted").unwrap(), Some(common));
    }

    #[test]
    fn a_hosted_sessions_review_mode_is_kept_for_its_restore() {
        use crate::review_mode::ReviewMode;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.db");
        let committee: CommitteeId = "project".parse().unwrap();
        let session = upsert("reviewed");
        let register = |store: &Store, review_mode| {
            store
                .register_hosted_session(
                    &session,
                    &EventId::new(),
                    &committee,
                    HostedRegistration {
                        review_mode,
                        cursor: None,
                        model: &Default::default(),
                        private_codex: false,
                        project: Default::default(),
                    },
                )
                .unwrap();
        };
        let store = Store::open(&path).unwrap();
        assert_eq!(store.hosted_review_mode("reviewed").unwrap(), None);
        for mode in ReviewMode::ALL {
            register(&store, Some(mode));
            assert_eq!(store.hosted_review_mode("reviewed").unwrap(), Some(mode));
        }
        drop(store);
        // A restart keeps it.
        let store = Store::open(&path).unwrap();
        assert_eq!(
            store.hosted_review_mode("reviewed").unwrap(),
            Some(ReviewMode::Auto)
        );
        // A record from before review modes has none, and opens.
        drop(store);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute("ALTER TABLE hosted_models DROP COLUMN review_mode", [])
            .unwrap();
        let store = Store::open(&path).unwrap();
        assert_eq!(store.hosted_review_mode("reviewed").unwrap(), None);
        register(&store, Some(ReviewMode::Plan));
        assert_eq!(
            store.hosted_review_mode("reviewed").unwrap(),
            Some(ReviewMode::Plan)
        );
        // Started again with none: none is what it has.
        register(&store, None);
        assert_eq!(store.hosted_review_mode("reviewed").unwrap(), None);
    }

    #[test]
    fn sessions_keep_their_runtime_and_agent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let s = Store::open(&path).unwrap();
        s.upsert_session(&upsert("cc")).unwrap();
        let mut codex_session = upsert("thread-1");
        codex_session.runtime = Runtime::Codex;
        codex_session.agent = codex();
        codex_session.socket = None;
        codex_session.token = None;
        codex_session.claude_pid = None;
        let got = s.upsert_session(&codex_session).unwrap();
        assert_eq!((got.runtime, &got.agent), (Runtime::Codex, &codex()));
        // A pin changes the agent at the next hook.
        let mut pinned = upsert("cc");
        pinned.agent = agent("reviewer");
        pinned.agent_source = AgentSource::Env;
        let got = s.upsert_session(&pinned).unwrap();
        assert_eq!(got.agent, agent("reviewer"));
        assert_eq!(got.agent_source, AgentSource::Env);
        drop(s);
        let ro = Store::open_read_only(&path).unwrap();
        assert_eq!(ro.session("thread-1").unwrap().unwrap().agent, codex());
        assert_eq!(ro.sessions().unwrap().len(), 2);
    }

    #[test]
    fn a_delivered_desk_question_is_reminded_only_once_in_its_session() {
        let s = Store::in_memory().unwrap();
        let mut relay = event(1);
        relay.meta.insert(
            senate_core::meta::ORIGIN.into(),
            serde_json::json!({
                "locator": "/parent::refund-v2::speaker", "thread": 9
            }),
        );
        for e in [&relay, &event(2)] {
            s.enqueue(&claude(), e).unwrap();
        }
        assert!(
            s.delivered_relays("mine", &committee(), true)
                .unwrap()
                .is_empty()
        );
        s.mark_read(&[key(&claude(), 1), key(&claude(), 2)], "mine", 1)
            .unwrap();
        assert!(
            s.delivered_relays("other", &committee(), true)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            s.delivered_relays("mine", &committee(), true)
                .unwrap()
                .len(),
            1
        );
        assert!(s.mark_relay_reminded("mine", &relay).unwrap());
        assert!(!s.mark_relay_reminded("mine", &relay).unwrap());
        assert!(
            s.delivered_relays("mine", &committee(), true)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn ingest_moves_cursor_and_dedupes() {
        let s = Store::in_memory().unwrap();
        assert!(
            s.ingest(&claude(), &event(1), true, None)
                .unwrap()
                .is_some()
        );
        assert!(
            s.ingest(&claude(), &event(2), false, None)
                .unwrap()
                .is_some()
        );
        assert!(
            s.ingest(&claude(), &event(2), true, None)
                .unwrap()
                .is_none()
        );
        assert!(
            s.ingest(&claude(), &event(1), true, None)
                .unwrap()
                .is_none()
        );
        assert_eq!(s.delivered_cursor(&claude(), &committee()).unwrap(), Seq(2));
        let pending = s.pending().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            (pending[0].event.seq, &pending[0].agent),
            (Seq(1), &claude())
        );
        assert!(s.advance(&claude(), &committee(), Seq(3)).unwrap());
        assert!(!s.advance(&claude(), &committee(), Seq(3)).unwrap());
        assert_eq!(s.delivered_cursor(&claude(), &committee()).unwrap(), Seq(3));
        assert_eq!(s.pending().unwrap().len(), 1);
    }

    #[test]
    fn two_agents_of_one_person_have_their_own_cursors_and_queues() {
        let s = Store::in_memory().unwrap();
        // One event addressed to both: one row each.
        let both = NewEvent::new(committee(), Kind::Question, Address::Speaker, "q")
            .with_to(vec![
                Address::senator(&claude()),
                Address::senator(&codex()),
            ])
            .into_event(Seq(1), Utc::now());
        assert!(s.ingest(&claude(), &both, true, None).unwrap().is_some());
        assert!(s.ingest(&codex(), &both, true, None).unwrap().is_some());
        assert!(
            s.ingest(&claude(), &event(2), true, None)
                .unwrap()
                .is_some()
        );
        assert_eq!(s.delivered_cursor(&claude(), &committee()).unwrap(), Seq(2));
        assert_eq!(s.delivered_cursor(&codex(), &committee()).unwrap(), Seq(1));
        let seqs = |a: &SenatorName| -> Vec<u64> {
            s.pending_for(a, &committee())
                .unwrap()
                .iter()
                .map(|i| i.event.seq.0)
                .collect()
        };
        assert_eq!(seqs(&claude()), [1, 2]);
        assert_eq!(seqs(&codex()), [1]);
        // Delivering claude's copy leaves codex's waiting.
        s.claim_for_hook(&[key(&claude(), 1)], "cc", 1).unwrap();
        assert_eq!(
            s.item(&claude(), &committee(), Seq(1))
                .unwrap()
                .unwrap()
                .status,
            ItemStatus::Delivered
        );
        assert_eq!(
            s.item(&codex(), &committee(), Seq(1))
                .unwrap()
                .unwrap()
                .status,
            ItemStatus::Pending
        );
        // Reporting and the cap are per agent too.
        s.mark_reported(&claude(), &committee(), Seq(2)).unwrap();
        assert_eq!(
            s.cursor(&codex(), &committee()).unwrap().reported,
            Seq::ZERO
        );
        // An intake of a later event for claude with a cap of 1 drops its
        // older item, not codex's.
        assert_eq!(
            s.ingest(&claude(), &event(3), true, Some(1)).unwrap(),
            Some(1)
        );
        assert_eq!(s.dropped(&claude(), &committee()).unwrap(), 1);
        assert_eq!(s.dropped(&codex(), &committee()).unwrap(), 0);
        assert_eq!(seqs(&claude()), [3]);
        assert_eq!(seqs(&codex()), [1]);
        let all: Vec<(String, u64)> = s
            .cursors()
            .unwrap()
            .into_iter()
            .map(|(a, _, c)| (a.to_string(), c.delivered.0))
            .collect();
        assert_eq!(all, [("claude".to_string(), 3), ("codex".to_string(), 1)]);
    }

    #[test]
    fn seeding_only_fills_a_missing_cursor() {
        let s = Store::in_memory().unwrap();
        assert!(!s.has_cursor(&claude(), &committee()).unwrap());
        assert!(
            s.seed_cursor(&claude(), &committee(), Seq(7), Seq::ZERO)
                .unwrap()
        );
        assert!(s.has_cursor(&claude(), &committee()).unwrap());
        assert!(!s.has_cursor(&codex(), &committee()).unwrap());
        assert!(
            !s.seed_cursor(&claude(), &committee(), Seq(9), Seq(9))
                .unwrap()
        );
        let row = s.cursor(&claude(), &committee()).unwrap();
        assert_eq!((row.delivered, row.reported), (Seq(7), Seq::ZERO));
    }

    #[test]
    fn a_new_epoch_forgets_cursors_and_every_queue_row() {
        let s = Store::in_memory().unwrap();
        assert_eq!(s.epoch("http://a").unwrap(), None);
        s.set_epoch("http://a", "e1").unwrap();
        s.ingest(&claude(), &event(1), true, None).unwrap();
        s.ingest(&claude(), &event(2), true, None).unwrap();
        s.ingest(&codex(), &event(1), false, None).unwrap();
        s.claim_for_hook(&[key(&claude(), 2)], "x", 1).unwrap();
        let summary = s.reset_for_epoch("http://a", "e2").unwrap();
        assert_eq!(
            summary,
            ResetSummary {
                committees: 2,
                undelivered: 1
            }
        );
        assert_eq!(s.epoch("http://a").unwrap().as_deref(), Some("e2"));
        assert!(!s.has_cursor(&claude(), &committee()).unwrap());
        assert!(!s.has_cursor(&codex(), &committee()).unwrap());
        // Delivered rows go too, or seq 2 of the new log would be ignored.
        assert!(s.item(&claude(), &committee(), Seq(2)).unwrap().is_none());
        s.seed_cursor(&claude(), &committee(), Seq::ZERO, Seq::ZERO)
            .unwrap();
        assert!(
            s.ingest(&claude(), &event(2), true, None)
                .unwrap()
                .is_some()
        );
        assert!(!s.has_other_epochs("http://a").unwrap());
        assert!(s.has_other_epochs("http://b").unwrap());
    }

    #[test]
    fn a_committee_reset_leaves_other_committees_and_agents_alone() {
        let s = Store::in_memory().unwrap();
        let other = CommitteeId::new("other").unwrap();
        s.ingest(&claude(), &event(1), true, None).unwrap();
        s.ingest(&codex(), &event(1), true, None).unwrap();
        s.advance(&claude(), &other, Seq(5)).unwrap();
        s.record_verdict(&committee(), Seq(1), TriageVerdict::Agent)
            .unwrap();
        assert_eq!(s.reset_committee(&claude(), &committee()).unwrap(), 1);
        assert!(!s.has_cursor(&claude(), &committee()).unwrap());
        // The other agent's stream resets its own cursor when it finds out.
        assert!(s.has_cursor(&codex(), &committee()).unwrap());
        assert!(s.item(&codex(), &committee(), Seq(1)).unwrap().is_some());
        assert_eq!(s.delivered_cursor(&claude(), &other).unwrap(), Seq(5));
        // Facts of the old log go for everyone.
        assert_eq!(s.verdict(&committee(), Seq(1)).unwrap(), None);
    }

    #[test]
    fn a_database_from_before_model_verification_keeps_its_choices() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE hosted_models (session_id TEXT PRIMARY KEY, model TEXT, effort TEXT);
                 INSERT INTO hosted_models VALUES ('existing', 'gpt-6.2-sol', 'xhigh');",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(
            store.hosted_model("existing").unwrap(),
            crate::ipc::HostedModel::new(Some("gpt-6.2-sol".into()), Some("xhigh".into()), None)
        );
    }

    #[test]
    fn a_state_database_written_with_paths_is_converted_once_keeping_queue_and_read_marks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA).unwrap();
            conn.execute_batch(
                "CREATE TABLE seating (server TEXT PRIMARY KEY, presider TEXT);
                 INSERT INTO seating VALUES ('http://127.0.0.1:7979', NULL);",
            )
            .unwrap();
            let event = serde_json::json!({
                "id": "01KQ8Z3M7N0000000000000E03", "committee": "refund", "seq": 3,
                "ts": "2026-11-01T09:02:00Z", "kind": "question",
                "from": "senator::wendell", "to": ["senator::wendell/claude"],
                "body": "still there?", "meta": {}
            });
            conn.execute(
                "INSERT INTO queue (agent, committee, seq, event, status, enqueued_at)
                 VALUES ('wendell/claude', 'refund', 3, ?1, 'pending', 1)",
                [event.to_string()],
            )
            .unwrap();
            conn.execute_batch(
                "INSERT INTO cursors (agent, committee, delivered, reported, touched)
                   VALUES ('wendell/claude', 'refund', 3, 2, 1),
                          ('wendell/claude/reviewer', 'refund', 1, 1, 1);
                 INSERT INTO person_seen (committee, root, seen) VALUES ('refund', 1, 2);
                 INSERT INTO owners (committee, root, agent, session_id)
                   VALUES ('refund', 1, 'wendell/claude', 's1');",
            )
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        let claude: SenatorName = "claude".parse().unwrap();
        let refund = CommitteeId::new("refund").unwrap();
        assert_eq!(s.delivered_cursor(&claude, &refund).unwrap(), Seq(3));
        let item = s.item(&claude, &refund, Seq(3)).unwrap().unwrap();
        assert_eq!(item.event.to, ["senator::claude".parse().unwrap()]);
        assert_eq!(s.seen(&refund).unwrap(), vec![(Seq(1), Seq(2))]);
        drop(s);
        assert!(dir.path().join("state.db.pre-flat-names").exists());
        let conn = Connection::open(&path).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, FLAT_NAMES_VERSION);
        let nested: i64 = conn
            .query_row(
                "SELECT count(*) FROM cursors WHERE agent LIKE '%/%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(nested, 0, "a nested agent's rows are dropped");
        drop(conn);
        // Once: no second copy.
        drop(Store::open(&path).unwrap());
        assert!(!dir.path().join("state.db.pre-flat-names.1").exists());
    }

    #[test]
    fn replacement_reclaims_work_and_rejects_old_outcomes() {
        let store = Store::in_memory().unwrap();
        let first = upsert("seat");
        let old = store.upsert_session(&first).unwrap().incarnation;
        let keys = [key(&claude(), 1)];
        store.ingest(&claude(), &event(1), true, None).unwrap();
        assert_eq!(store.claim_inflight(&keys, "seat", old).unwrap(), keys);
        assert_eq!(store.upsert_session(&first).unwrap().incarnation, old);
        let mut replacement = first.clone();
        replacement.claude_pid = Some(first.claude_pid.unwrap() + 1);
        let new = store.upsert_session(&replacement).unwrap().incarnation;
        assert!(new > old);
        assert_eq!(store.claim_inflight(&keys, "seat", new).unwrap(), keys);
        assert!(store.release(&keys, "seat", old).unwrap().is_empty());
        assert!(store.hold_for_hooks(&keys, "seat", old).unwrap().is_empty());
        assert!(
            store
                .finish_inflight(&keys, "seat", old, "push")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.finish_inflight(&keys, "seat", new, "push").unwrap(),
            keys
        );
        assert_eq!(store.agent_saw(&keys, "seat", old).unwrap(), 0);
        assert_eq!(store.agent_saw(&keys, "seat", new).unwrap(), 1);
        store
            .conn()
            .execute("DELETE FROM sessions WHERE session_id='seat'", [])
            .unwrap();
        assert!(store.upsert_session(&first).unwrap().incarnation > new);
    }

    #[test]
    fn a_reconnected_session_settles_what_its_earlier_incarnation_took() {
        let store = Store::in_memory().unwrap();
        let first = upsert("seat");
        let old = store.upsert_session(&first).unwrap().incarnation;
        let keys = [key(&claude(), 1), key(&claude(), 2)];
        store.ingest(&claude(), &event(1), true, None).unwrap();
        store.ingest(&claude(), &event(2), true, None).unwrap();
        assert_eq!(store.claim_inflight(&keys, "seat", old).unwrap(), keys);
        assert_eq!(
            store.finish_inflight(&keys, "seat", old, "push").unwrap(),
            keys
        );
        let mut replacement = first.clone();
        replacement.claude_pid = Some(first.claude_pid.unwrap() + 1);
        let new = store.upsert_session(&replacement).unwrap().incarnation;
        assert!(new > old);
        let unseen = || {
            store
                .unseen(Duration::from_secs(3600))
                .unwrap()
                .into_iter()
                .map(|row| row.item.event.seq.0)
                .collect::<Vec<_>>()
        };
        assert_eq!(unseen(), [1, 2], "both still followed after the reconnect");

        // The stale incarnation and another session still cannot say so.
        assert_eq!(store.agent_saw(&keys[..1], "seat", old).unwrap(), 0);
        assert_eq!(store.agent_saw(&keys[..1], "other", new).unwrap(), 0);
        // The current incarnation, reading the same record, can: once.
        assert_eq!(store.agent_saw(&keys[..1], "seat", new).unwrap(), 1);
        assert_eq!(store.agent_saw(&keys[..1], "seat", new).unwrap(), 0);
        assert_eq!(unseen(), [2], "what was seen is no longer picked up");

        // What the record still lacks goes to the current incarnation's hooks.
        assert!(
            store
                .offer_again(&keys[1..], "seat", old)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.offer_again(&keys[1..], "seat", new).unwrap(),
            &keys[1..]
        );
        assert_eq!(
            store.claim_for_hook(&keys[1..], "seat", new).unwrap(),
            &keys[1..]
        );
        assert_eq!(store.agent_saw(&keys[1..], "seat", new).unwrap(), 1);
        assert!(unseen().is_empty());
    }

    #[test]
    fn claims_are_exclusive() {
        let s = Store::in_memory().unwrap();
        s.ingest(&claude(), &event(1), true, None).unwrap();
        let key = key(&claude(), 1);
        assert_eq!(
            s.claim_inflight(std::slice::from_ref(&key), "a", 1)
                .unwrap()
                .len(),
            1
        );
        // A hook cannot take an item that is in flight.
        assert!(
            s.claim_for_hook(std::slice::from_ref(&key), "b", 1)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            s.hold_for_hooks(std::slice::from_ref(&key), "a", 1)
                .unwrap()
                .len(),
            1
        );
        // Held for a: neither a plain claim nor b's retry may take it.
        assert!(
            s.claim_inflight(std::slice::from_ref(&key), "a", 1)
                .unwrap()
                .is_empty()
        );
        assert!(
            s.claim_inflight_with_held(std::slice::from_ref(&key), "b", 1)
                .unwrap()
                .is_empty()
        );
        // Only the session it is held for may take it.
        assert!(
            s.claim_for_hook(std::slice::from_ref(&key), "b", 1)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            s.claim_inflight_with_held(std::slice::from_ref(&key), "a", 1)
                .unwrap()
                .len(),
            1
        );
        s.hold_for_hooks(std::slice::from_ref(&key), "a", 1)
            .unwrap();
        assert_eq!(
            s.claim_for_hook(std::slice::from_ref(&key), "a", 1)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            s.item(&claude(), &committee(), Seq(1))
                .unwrap()
                .unwrap()
                .status,
            ItemStatus::Delivered
        );
    }

    #[test]
    fn items_for_a_session_nothing_can_be_pushed_to_are_never_in_flight() {
        let s = Store::in_memory().unwrap();
        s.upsert_session(&upsert("a")).unwrap();
        s.ingest(&claude(), &event(1), true, None).unwrap();
        s.ingest(&claude(), &event(2), true, None).unwrap();
        let (one, two) = (key(&claude(), 1), key(&claude(), 2));
        // One is already in flight (somebody's push): not this call's.
        s.claim_inflight(std::slice::from_ref(&two), "a", 1)
            .unwrap();
        let held = s
            .hold_pending_for_hooks(&[one.clone(), two.clone()], "a", 1)
            .unwrap();
        assert_eq!(held, vec![one.clone()]);
        // Pending to queued in one step: a hook reading just after finds it.
        let item = s.item(&claude(), &committee(), Seq(1)).unwrap().unwrap();
        assert_eq!(
            (item.status, item.session_id.as_deref()),
            (ItemStatus::Queued, Some("a"))
        );
        assert_eq!(s.queued_for("a").unwrap().len(), 1);
        assert_eq!(
            s.claim_for_hook(&[one], "a", 1).unwrap().len(),
            1,
            "and the hook takes it"
        );
        // Something in flight is not held by this call.
        let again = s.hold_pending_for_hooks(&[two], "b", 1).unwrap();
        assert!(again.is_empty());
    }

    #[test]
    fn stale_session_releases_held_items() {
        let s = Store::in_memory().unwrap();
        s.upsert_session(&upsert("a")).unwrap();
        s.ingest(&claude(), &event(1), true, None).unwrap();
        let key = key(&claude(), 1);
        s.claim_inflight(std::slice::from_ref(&key), "a", 1)
            .unwrap();
        s.hold_for_hooks(std::slice::from_ref(&key), "a", 1)
            .unwrap();
        assert!(s.set_session_state("a", SessionState::Stale).unwrap());
        let item = s.item(&claude(), &committee(), Seq(1)).unwrap().unwrap();
        assert_eq!((item.status, item.session_id), (ItemStatus::Pending, None));
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_host_row_does_not_stop_pruning_other_sessions() {
        let store = Store::in_memory().unwrap();
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::new(home.path());
        let inaccessible = EventId::new();
        let directory = host::directory(&paths, &inaccessible);
        std::fs::create_dir_all(&directory).unwrap();
        // Opening a symlink to itself returns an I/O error even as root.
        std::os::unix::fs::symlink("owner", directory.join("owner")).unwrap();
        for (session, host_id) in [
            ("ordinary", None),
            ("bad-id", Some("invalid-id".into())),
            ("bad-owner", Some(inaccessible.to_string())),
            ("stopped-host", Some(EventId::new().to_string())),
        ] {
            store.upsert_session(&upsert(session)).unwrap();
            store.conn().execute(
                "UPDATE sessions SET host_id = ?2, state = 'stale', last_seen = 0 WHERE session_id = ?1",
                params![session, host_id],
            ).unwrap();
        }

        store.prune(Duration::from_secs(60), &paths).unwrap();
        assert!(store.session("ordinary").unwrap().is_none());
        assert!(store.session("stopped-host").unwrap().is_none());
        assert!(store.session("bad-id").unwrap().is_some());
        assert!(store.session("bad-owner").unwrap().is_some());
    }

    #[test]
    fn a_session_that_changes_agent_lets_go_of_the_old_agents_items() {
        let s = Store::in_memory().unwrap();
        s.upsert_session(&upsert("a")).unwrap();
        s.ingest(&claude(), &event(1), true, None).unwrap();
        let k = key(&claude(), 1);
        s.claim_inflight(std::slice::from_ref(&k), "a", 1).unwrap();
        s.hold_for_hooks(std::slice::from_ref(&k), "a", 1).unwrap();
        assert_eq!(s.release_held_for_others("a", &claude()).unwrap(), 0);
        assert_eq!(s.release_held_for_others("a", &codex()).unwrap(), 1);
        let item = s.item(&claude(), &committee(), Seq(1)).unwrap().unwrap();
        assert_eq!((item.status, item.session_id), (ItemStatus::Pending, None));
    }

    #[test]
    fn upsert_keeps_join_and_credentials() {
        let s = Store::in_memory().unwrap();
        let mut first = upsert("a");
        first.ancestor_pids = vec![100, 99];
        s.upsert_session(&first).unwrap();
        let other = CommitteeId::new("other").unwrap();
        s.set_joined_committee("a", Some(&other)).unwrap();
        let mut again = upsert("a");
        again.socket = None;
        again.token = None;
        again.inferred_committee = None;
        let got = s.upsert_session(&again).unwrap();
        assert_eq!(got.committee(), Some(&other));
        assert_eq!(got.socket.as_deref(), Some(Path::new("/tmp/x.sock")));
        assert_eq!(got.token.as_deref(), Some("tok"));
        assert_eq!(got.claude_pid, Some(42));
        assert_eq!(s.sessions_below(99).unwrap(), ["a"]);
        assert!(s.sessions_below(7).unwrap().is_empty());
    }

    #[test]
    fn a_hosted_binding_survives_reopen_and_replaces_old_inbox_credentials() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("state.db");
        let store = Store::open(&path).unwrap();
        let mut manual = upsert("a");
        manual.ancestor_pids = vec![100, 99];
        store.upsert_session(&manual).unwrap();
        store.set_session_state("a", SessionState::Ended).unwrap();

        let host = EventId::new();
        let committee = CommitteeId::new("review").unwrap();
        let mut resumed = upsert("a");
        resumed.socket = None;
        resumed.token = None;
        resumed.claude_pid = None;
        let session = store
            .register_hosted_session(
                &resumed,
                &host,
                &committee,
                HostedRegistration {
                    review_mode: None,
                    cursor: None,
                    model: &Default::default(),
                    private_codex: false,
                    project: Default::default(),
                },
            )
            .unwrap();
        assert!(session.is_live());
        assert!(
            session.socket.is_none() && session.token.is_none() && session.claude_pid.is_none()
        );
        assert!(store.sessions_below(99).unwrap().is_empty());
        drop(store);

        let store = Store::open(&path).unwrap();
        let updated = store.upsert_session(&resumed).unwrap();
        assert_eq!(updated.committee(), Some(&committee));
        assert_eq!(store.session_host("a").unwrap(), Some(host));
    }

    #[test]
    fn an_offline_store_without_host_id_still_lists_sessions() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("state.db");
        let store = Store::open(&path).unwrap();
        store.upsert_session(&upsert("old")).unwrap();
        drop(store);
        Connection::open(&path)
            .unwrap()
            .execute("ALTER TABLE sessions DROP COLUMN host_id", [])
            .unwrap();

        let offline = Store::open_read_only(&path).unwrap();
        assert_eq!(offline.sessions().unwrap().len(), 1);
        assert_eq!(offline.session_host("old").unwrap(), None);
    }

    #[test]
    fn moving_a_host_ends_the_previous_id_and_records_one_notice() {
        let store = Store::in_memory().unwrap();
        let host = EventId::new();
        let committee = committee();
        let first = store
            .register_hosted_session(
                &upsert("old"),
                &host,
                &committee,
                HostedRegistration {
                    review_mode: None,
                    cursor: Some((Seq(17), Seq::ZERO)),
                    model: &crate::ipc::HostedModel::new(
                        Some("opus".into()),
                        Some("high".into()),
                        Some("fast".into()),
                    ),
                    private_codex: false,
                    project: Default::default(),
                },
            )
            .unwrap();
        let next = upsert("new");
        let notice = NewEvent::new(
            committee.clone(),
            Kind::Note,
            Address::Committee,
            "identity switched",
        )
        .to(Address::Speaker);
        let replacement = store
            .switch_hosted_session(&first, &next, &host, &notice)
            .unwrap();

        assert_eq!(replacement.committee(), Some(&committee));
        assert_eq!(
            store.session("old").unwrap().unwrap().state,
            SessionState::Ended
        );
        assert_eq!(store.session_host("old").unwrap(), None);
        assert_eq!(store.hosted_native_retired("old").unwrap(), Some(true));
        // The same TUI runs on after /clear: so does its model.
        assert_eq!(
            store.hosted_model("new").unwrap().label(),
            "opus/high (fast)"
        );
        assert_eq!(replacement.agent, first.agent);
        assert_eq!(store.current_sessions().unwrap().len(), 1);
        assert_eq!(
            store.session_for_host(&host).unwrap().as_deref(),
            Some("new")
        );
        assert_eq!(
            store.delivered_cursor(&next.agent, &committee).unwrap(),
            Seq(17)
        );
        assert_eq!(
            store.hosted_switch_notices().unwrap(),
            std::slice::from_ref(&notice)
        );
        assert!(
            store
                .switch_hosted_session(&first, &upsert("third"), &host, &notice)
                .is_err()
        );
        assert!(store.session("third").unwrap().is_none());
        store.remove_hosted_switch_notice(&notice.id).unwrap();
        assert!(store.hosted_switch_notices().unwrap().is_empty());
    }

    #[test]
    fn forgetting_session_rows_also_forgets_their_hosted_identity_metadata() {
        let store = Store::in_memory().unwrap();
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::new(home.path());
        let host = EventId::new();
        let committee = committee();
        let old = store
            .register_hosted_session(
                &upsert("old"),
                &host,
                &committee,
                HostedRegistration {
                    review_mode: None,
                    cursor: None,
                    model: &crate::ipc::HostedModel::new(Some("opus".into()), None, None),
                    private_codex: false,
                    project: Default::default(),
                },
            )
            .unwrap();
        let notice = NewEvent::new(committee, Kind::Note, Address::Committee, "changed context");
        store
            .switch_hosted_session(&old, &upsert("current"), &host, &notice)
            .unwrap();
        store
            .conn()
            .execute(
                "UPDATE sessions SET last_seen = 0 WHERE session_id = 'old'",
                [],
            )
            .unwrap();

        store.prune(Duration::from_secs(60), &paths).unwrap();
        assert!(store.session("old").unwrap().is_none());
        assert_eq!(store.hosted_native_retired("old").unwrap(), None);
        assert!(store.hosted_model("old").unwrap().is_default());
        assert_eq!(store.hosted_native_retired("current").unwrap(), Some(false));
        assert_eq!(store.hosted_model("current").unwrap().label(), "opus");
        assert_eq!(
            store.delete_sessions(&["current".into()], &paths).unwrap(),
            1
        );
        assert_eq!(store.hosted_native_retired("current").unwrap(), None);
        assert!(store.hosted_model("current").unwrap().is_default());
    }

    #[test]
    fn a_retired_session_keeps_its_record_and_nothing_that_reaches_it() {
        let store = Store::in_memory().unwrap();
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::new(home.path());
        let model = crate::ipc::HostedModel::new(Some("opus".into()), None, None);
        let host = EventId::new();
        let mut gone = upsert("gone");
        gone.agent = agent("claude-gone");
        gone.ancestor_pids = vec![5];
        gone.transcript_path = Some("/t/gone.jsonl".into());
        let session = store
            .register_hosted_session(
                &gone,
                &host,
                &committee(),
                HostedRegistration {
                    review_mode: None,
                    cursor: None,
                    model: &model,
                    private_codex: false,
                    project: Default::default(),
                },
            )
            .unwrap();
        store.mark_stopped(&session.agent, Utc::now()).unwrap();
        store
            .remember_history_name("gone", Some(&agent("reviewer")), "reviewer")
            .unwrap();
        // Something held for its next hook.
        store.ingest(&session.agent, &event(1), true, None).unwrap();
        store
            .transition(
                std::slice::from_ref(&key(&session.agent, 1)),
                ItemStatus::Queued,
                Some("gone"),
                None,
                "1 = 1",
                None,
            )
            .unwrap();

        // Live: left as it is.
        assert_eq!(store.retire_session("gone", &paths).unwrap(), None);
        store
            .set_session_state("gone", SessionState::Ended)
            .unwrap();
        // Paused: to be resumed, so left as it is.
        store
            .mark_paused(&session.agent, &committee(), Utc::now(), None)
            .unwrap();
        assert_eq!(store.retire_session("gone", &paths).unwrap(), None);
        store.clear_paused(&session.agent).unwrap();
        // Its host still runs (it holds its lock): left as it is.
        let dir = host::directory(&paths, &host);
        std::fs::create_dir_all(&dir).unwrap();
        let owner = std::fs::File::create(dir.join("owner")).unwrap();
        owner.try_lock().unwrap();
        assert_eq!(store.retire_session("gone", &paths).unwrap(), None);
        assert_eq!(store.session_host("gone").unwrap(), Some(host.clone()));
        drop(owner);

        assert_eq!(
            store.retire_session("gone", &paths).unwrap(),
            Some(Some(host.clone()))
        );
        // What History reads is all there.
        let record = store.session("gone").unwrap().unwrap();
        assert_eq!(record.state, SessionState::Ended);
        assert_eq!(record.agent, agent("claude-gone"));
        assert_eq!(record.transcript_path.as_deref(), Some("/t/gone.jsonl"));
        assert_eq!(
            store.history_name("gone").unwrap(),
            Some((Some(agent("reviewer")), "reviewer".into()))
        );
        assert_eq!(store.hosted_model("gone").unwrap().label(), "opus");
        // Nothing lists it as hosted, reaches it or marks it stopped.
        assert!(store.hosted_sessions().unwrap().is_empty());
        assert_eq!(store.session_host("gone").unwrap(), None);
        assert_eq!(store.session_for_host(&host).unwrap(), None);
        assert!(record.socket.is_none() && record.token.is_none() && record.claude_pid.is_none());
        assert!(!store.stopped_on_purpose(&session.agent).unwrap());
        assert!(store.sessions_below(5).unwrap().is_empty());
        let item = store
            .item(&session.agent, &committee(), Seq(1))
            .unwrap()
            .unwrap();
        assert_eq!((item.status, item.session_id), (ItemStatus::Pending, None));
        // Its seat here: one message waits and a cursor may follow; both
        // are counted until the seat is forgotten.
        let seat = (session.agent.clone(), committee());
        assert_eq!(store.waiting_by_seat().unwrap().get(&seat), Some(&1));
        store.forget_agent(&session.agent, &[committee()]).unwrap();
        assert!(store.waiting_by_seat().unwrap().is_empty());
        // A second retirement finds nothing left to take.
        assert_eq!(store.retire_session("gone", &paths).unwrap(), Some(None));
    }

    #[test]
    fn prune_forgets_old_stale_sessions_and_frees_their_items() {
        let s = Store::in_memory().unwrap();
        let mut a = upsert("a");
        a.ancestor_pids = vec![5];
        s.upsert_session(&a).unwrap();
        s.upsert_session(&upsert("live")).unwrap();
        s.ingest(&claude(), &event(1), true, None).unwrap();
        let key = key(&claude(), 1);
        s.claim_inflight(std::slice::from_ref(&key), "a", 1)
            .unwrap();
        s.set_session_state("a", SessionState::Stale).unwrap();
        // A hold that raced the session going stale.
        s.transition(
            std::slice::from_ref(&key),
            ItemStatus::Queued,
            Some("a"),
            None,
            "1 = 1",
            None,
        )
        .unwrap();
        // `last_seen` must be strictly older than the cutoff.
        std::thread::sleep(Duration::from_millis(5));
        let home = tempfile::tempdir().unwrap();
        s.prune(Duration::ZERO, &Paths::new(home.path())).unwrap();
        assert!(s.session("a").unwrap().is_none());
        assert!(s.session("live").unwrap().is_some());
        assert!(s.sessions_below(5).unwrap().is_empty());
        let item = s.item(&claude(), &committee(), Seq(1)).unwrap().unwrap();
        assert_eq!((item.status, item.session_id), (ItemStatus::Pending, None));
    }

    #[test]
    fn the_cap_keeps_the_newest_and_counts_the_rest() {
        let s = Store::in_memory().unwrap();
        for i in 1..=4 {
            s.ingest(&claude(), &event(i), true, None).unwrap();
        }
        // The intake itself applies the cap: nothing else is called.
        assert_eq!(
            s.ingest(&claude(), &event(5), true, Some(2)).unwrap(),
            Some(3)
        );
        let left: Vec<u64> = s.pending().unwrap().iter().map(|i| i.event.seq.0).collect();
        assert_eq!(left, [4, 5]);
        assert_eq!(s.dropped(&claude(), &committee()).unwrap(), 3);
        assert_eq!(
            s.ingest(&claude(), &event(6), true, Some(2)).unwrap(),
            Some(1)
        );
        let left: Vec<u64> = s.pending().unwrap().iter().map(|i| i.event.seq.0).collect();
        assert_eq!(left, [5, 6]);
        assert_eq!(s.dropped(&claude(), &committee()).unwrap(), 4);
        // An undirected event moves the cursor and leaves the queue alone.
        assert_eq!(
            s.ingest(&claude(), &event(7), false, Some(0)).unwrap(),
            Some(0)
        );
        assert_eq!(s.pending().unwrap().len(), 2);
        s.consume_dropped(&claude(), &committee(), 3).unwrap();
        assert_eq!(s.dropped(&claude(), &committee()).unwrap(), 1);
        s.consume_dropped(&claude(), &committee(), 5).unwrap();
        assert_eq!(s.dropped(&claude(), &committee()).unwrap(), 0);
    }

    #[test]
    fn read_position_wins_before_intake_or_while_either_transport_holds_a_claim() {
        let s = Store::in_memory().unwrap();
        for i in 1..=3 {
            s.ingest(&claude(), &event(i), true, None).unwrap();
        }
        s.claim_for_hook(&[key(&claude(), 1)], "a", 1).unwrap();
        s.claim_inflight(&[key(&claude(), 2)], "a", 1).unwrap();
        s.hold_pending_for_hooks(&[key(&claude(), 3)], "a", 1)
            .unwrap();
        s.read_through(&claude(), &committee(), Seq(4), Some(("a", 1)))
            .unwrap();
        s.ingest(&claude(), &event(4), true, None).unwrap();
        s.ingest(&claude(), &event(5), true, None).unwrap();
        s.ingest(&codex(), &event(1), true, None).unwrap();
        let keys: Vec<_> = (1..=4).map(|i| key(&claude(), i)).collect();
        assert!(
            s.finish_inflight(&keys, "a", 1, "inbox")
                .unwrap()
                .is_empty()
        );
        assert!(s.claim_for_hook(&keys, "b", 1).unwrap().is_empty());
        assert!(s.offer_again(&keys, "a", 1).unwrap().is_empty());

        for (agent, committee, seq) in &keys {
            assert_eq!(
                s.tracked(agent, committee, *seq).unwrap().unwrap().reach(),
                Some(Reach::Seen)
            );
        }
        assert_eq!(
            s.pending().unwrap().len(),
            2,
            "another agent and a later event"
        );
        s.reset_for_epoch("server", "next").unwrap();
        s.ingest(&claude(), &event(1), true, None).unwrap();
        assert_eq!(s.pending().unwrap()[0].key(), key(&claude(), 1));
    }

    #[test]
    fn items_in_flight_at_a_crash_come_back_flagged_until_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        {
            let s = Store::open(&path).unwrap();
            for i in 1..=3 {
                s.ingest(&claude(), &event(i), true, None).unwrap();
            }
            s.claim_inflight(&[key(&claude(), 1), key(&claude(), 2)], "a", 1)
                .unwrap();
            s.finish_inflight(&[key(&claude(), 1)], "a", 1, "inbox")
                .unwrap();
            // The daemon dies with seq 2 in flight.
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(
            s.begin_delivery_recovery().unwrap(),
            [(claude(), committee())]
        );
        let interrupted = s.recovering_for(&claude(), &committee()).unwrap();
        assert_eq!(interrupted.len(), 2);
        assert!(
            s.claim_for_hook(&[interrupted[0].key()], "a", 1)
                .unwrap()
                .is_empty()
        );
        s.resume_deliveries(&claude(), &committee()).unwrap();
        let flagged = |seq| s.item(&claude(), &committee(), Seq(seq)).unwrap().unwrap();
        assert!(!flagged(1).redelivered, "delivered before the crash");
        assert!(flagged(2).redelivered, "in flight at the crash");
        assert_eq!(flagged(2).status, ItemStatus::Pending);
        assert!(!flagged(3).redelivered, "never sent");
        assert_eq!(
            s.redelivered(&[key(&claude(), 2), key(&claude(), 3)])
                .unwrap(),
            [key(&claude(), 2)]
        );
        // Sent again and released (it did not fit): still flagged.
        s.claim_inflight(&[key(&claude(), 2)], "a", 1).unwrap();
        s.release(&[key(&claude(), 2)], "a", 1).unwrap();
        assert!(flagged(2).redelivered);
        // Recorded delivered: the flag is cleared.
        s.claim_inflight(&[key(&claude(), 2)], "a", 1).unwrap();
        s.finish_inflight(&[key(&claude(), 2)], "a", 1, "inbox")
            .unwrap();
        assert!(!flagged(2).redelivered);
        assert!(s.redelivered(&[key(&claude(), 2)]).unwrap().is_empty());
    }

    /// queued → injected → seen → acted, each on its own evidence, and what
    /// is offered again says so.
    #[test]
    fn an_item_is_followed_from_the_runtime_taking_it_to_the_agent_acting_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("state.db")).unwrap();
        for i in 1..=4 {
            s.ingest(&claude(), &event(i), true, None).unwrap();
        }
        let reach = |seq| {
            s.tracked(&claude(), &committee(), Seq(seq))
                .unwrap()
                .unwrap()
                .reach()
        };
        let window = Duration::from_secs(3600);
        let unseen = || -> Vec<u64> {
            s.unseen(window)
                .unwrap()
                .iter()
                .map(|row| row.item.event.seq.0)
                .collect()
        };
        assert_eq!(reach(1), Some(Reach::Queued));
        assert!(
            unseen().is_empty(),
            "nothing is held for or handed to a session yet"
        );

        // 1 and 2 pushed, 3 held for the session's hooks, 4 read by catch_up.
        s.claim_inflight(&[key(&claude(), 1), key(&claude(), 2)], "a", 1)
            .unwrap();
        s.finish_inflight(&[key(&claude(), 1), key(&claude(), 2)], "a", 1, "inbox")
            .unwrap();
        s.hold_pending_for_hooks(&[key(&claude(), 3)], "a", 1)
            .unwrap();
        s.mark_read(&[key(&claude(), 4)], "a", 1).unwrap();
        assert_eq!(reach(1), Some(Reach::Injected), "taken, not known seen");
        assert_eq!(reach(3), Some(Reach::Queued));
        assert_eq!(reach(4), Some(Reach::Seen), "the agent read it itself");
        assert_eq!(unseen(), [1, 2, 3]);

        // The session's record shows 1.
        assert_eq!(s.agent_saw(&[key(&claude(), 1)], "a", 1).unwrap(), 1);
        assert_eq!(
            s.agent_saw(&[key(&claude(), 1)], "a", 1).unwrap(),
            0,
            "once"
        );
        assert_eq!(
            s.agent_saw(&[key(&claude(), 3)], "a", 1).unwrap(),
            0,
            "an item still held was not handed over, whatever a record says"
        );
        assert_eq!(reach(1), Some(Reach::Seen));
        assert_eq!(unseen(), [2, 3]);

        // 2 is offered again: held for the session, flagged re-sent.
        assert_eq!(
            s.offer_again(&[key(&claude(), 1), key(&claude(), 2)], "a", 1)
                .unwrap(),
            [key(&claude(), 2)],
            "what was seen is not sent twice"
        );
        let again = s.item(&claude(), &committee(), Seq(2)).unwrap().unwrap();
        assert_eq!(again.status, ItemStatus::Queued);
        assert!(again.redelivered);
        assert_eq!(reach(2), Some(Reach::Queued));
        s.claim_for_hook(&[key(&claude(), 2)], "a", 1).unwrap();
        assert_eq!(reach(2), Some(Reach::Injected));
        assert!(
            s.offer_again(&[key(&claude(), 2)], "a", 1)
                .unwrap()
                .is_empty(),
            "one transcript-driven retry even across transports"
        );

        // The agent writes in thread 2: acted on, and so seen.
        let mut reply = event(5);
        reply.from = Address::senator(&claude());
        reply.thread = Some(Seq(2));
        assert_eq!(s.record_progress(&claude(), &reply).unwrap(), 1);
        assert_eq!(reach(2), Some(Reach::Acted));
        assert_eq!(reach(1), Some(Reach::Seen), "another thread");
        assert_eq!(unseen(), [3]);

        // What a runtime took long ago is no longer looked for.
        s.claim_for_hook(&[key(&claude(), 3)], "a", 1).unwrap();
        assert_eq!(unseen(), [3]);
        std::thread::sleep(Duration::from_millis(5));
        assert!(s.unseen(Duration::ZERO).unwrap().is_empty());
    }

    /// A reported item stays reported until it gets through: seen, or taken
    /// by the session at one of its own hooks.
    #[test]
    fn a_stuck_item_is_reported_once_and_recovers_when_seen_or_taken_at_a_hook() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("state.db")).unwrap();
        for i in 1..=3 {
            s.ingest(&claude(), &event(i), true, None).unwrap();
        }
        let keys = [key(&claude(), 1), key(&claude(), 2), key(&claude(), 3)];
        s.claim_inflight(&keys[..1], "a", 1).unwrap();
        s.finish_inflight(&keys[..1], "a", 1, "inbox").unwrap();
        s.hold_pending_for_hooks(&keys[1..], "a", 1).unwrap();
        assert_eq!(s.mark_stuck(&keys).unwrap(), keys);
        assert!(s.mark_stuck(&keys).unwrap().is_empty(), "told once");
        let recovered = || -> Vec<u64> {
            s.recovered()
                .unwrap()
                .iter()
                .map(|row| row.item.event.seq.0)
                .collect()
        };
        assert!(recovered().is_empty());
        assert!(
            s.unseen(Duration::from_secs(60))
                .unwrap()
                .iter()
                .all(Tracked::stuck)
        );

        // 1 pushed again without its record showing it: still stuck.
        s.offer_again(&keys[..1], "a", 1).unwrap();
        s.claim_inflight_with_held(&keys[..1], "a", 1).unwrap();
        s.finish_inflight(&keys[..1], "a", 1, "inbox").unwrap();
        assert!(recovered().is_empty());
        // 2 taken at the session's hook; 1 shown by its record.
        std::thread::sleep(Duration::from_millis(5));
        s.claim_for_hook(&keys[1..2], "a", 1).unwrap();
        s.agent_saw(&keys[..1], "a", 1).unwrap();
        assert_eq!(recovered(), [1, 2]);
        s.clear_stuck(&keys[..2]).unwrap();
        assert!(recovered().is_empty());
        let three = s.tracked(&claude(), &committee(), Seq(3)).unwrap().unwrap();
        assert!(three.stuck(), "still held, still reported");
        // Seen first is never reported.
        assert!(s.mark_stuck(&keys[..1]).unwrap().is_empty());
    }

    #[test]
    fn a_database_from_before_the_delivery_check_gets_its_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        {
            let s = Store::open(&path).unwrap();
            s.ingest(&claude(), &event(1), true, None).unwrap();
            s.claim_inflight(&[key(&claude(), 1)], "a", 1).unwrap();
            s.finish_inflight(&[key(&claude(), 1)], "a", 1, "inbox")
                .unwrap();
            let conn = s.conn();
            for column in ["seen_at", "acted_at", "stuck_at"] {
                conn.execute(&format!("ALTER TABLE queue DROP COLUMN {column}"), [])
                    .unwrap();
            }
        }
        let s = Store::open(&path).unwrap();
        let row = s.tracked(&claude(), &committee(), Seq(1)).unwrap().unwrap();
        assert_eq!(row.reach(), Some(Reach::Injected));
        assert_eq!(row.via.as_deref(), Some("inbox"));
        assert!(!row.stuck());
    }

    #[test]
    fn a_database_from_before_the_flag_gets_it_unset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        {
            let s = Store::open(&path).unwrap();
            s.ingest(&claude(), &event(1), true, None).unwrap();
            s.conn()
                .execute("ALTER TABLE queue DROP COLUMN redelivered", [])
                .unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert!(
            !s.item(&claude(), &committee(), Seq(1))
                .unwrap()
                .unwrap()
                .redelivered
        );
    }

    #[test]
    fn a_replacement_under_way_survives_a_reopen_until_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        {
            let s = Store::open(&path).unwrap();
            s.save_replacement(&claude(), r#"{"step":1}"#).unwrap();
            s.save_replacement(&claude(), r#"{"step":2}"#).unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(
            s.replacements().unwrap(),
            [(claude(), r#"{"step":2}"#.to_string())]
        );
        s.remove_replacement(&claude()).unwrap();
        assert!(s.replacements().unwrap().is_empty());
    }

    #[test]
    fn a_rejected_intake_does_not_cap() {
        let s = Store::in_memory().unwrap();
        for i in 1..=3 {
            s.ingest(&claude(), &event(i), true, None).unwrap();
        }
        // At the cursor: nothing is taken in, so nothing is trimmed either.
        assert_eq!(s.ingest(&claude(), &event(3), true, Some(0)).unwrap(), None);
        assert_eq!(s.pending().unwrap().len(), 3);
        assert_eq!(s.dropped(&claude(), &committee()).unwrap(), 0);
    }

    #[test]
    fn a_thread_is_owned_by_one_session_of_one_agent() {
        let s = Store::in_memory().unwrap();
        let mine = TaskOwner {
            agent: codex(),
            session: "thread-1".into(),
        };
        s.set_owner(&committee(), Seq(7), &mine).unwrap();
        // First write wins.
        s.set_owner(
            &committee(),
            Seq(7),
            &TaskOwner {
                agent: claude(),
                session: "cc".into(),
            },
        )
        .unwrap();
        assert_eq!(s.owner(&committee(), Seq(7)).unwrap(), Some(mine));
        assert_eq!(s.owner(&committee(), Seq(8)).unwrap(), None);
    }

    #[test]
    fn a_cancel_can_be_narrowed_to_one_agent() {
        let s = Store::in_memory().unwrap();
        s.ingest(&claude(), &event(1), true, None).unwrap();
        s.ingest(&codex(), &event(1), true, None).unwrap();
        let mine = s
            .cancel(Some(&codex()), &committee(), Seq(1), true, "answered")
            .unwrap();
        assert_eq!(mine, [key(&codex(), 1)]);
        let rest = s
            .cancel(None, &committee(), Seq(1), true, "takeover")
            .unwrap();
        assert_eq!(rest, [key(&claude(), 1)]);
    }

    #[test]
    fn what_the_person_has_seen_only_moves_up_and_goes_with_the_log() {
        let store = Store::in_memory().unwrap();
        let c = committee();
        assert!(store.seen(&c).unwrap().is_empty());
        store.mark_seen(&c, Seq(3), Seq(9)).unwrap();
        store.mark_seen(&c, Seq(3), Seq(5)).unwrap();
        store.mark_seen(&c, Seq(7), Seq(8)).unwrap();
        assert_eq!(
            store.seen(&c).unwrap(),
            [(Seq(3), Seq(9)), (Seq(7), Seq(8))]
        );
        let other = CommitteeId::new("other").unwrap();
        assert!(store.seen(&other).unwrap().is_empty());
        // A reset of one committee's log forgets its marks only.
        store.mark_seen(&other, Seq(1), Seq(2)).unwrap();
        store.reset_committee(&claude(), &c).unwrap();
        assert!(store.seen(&c).unwrap().is_empty());
        assert_eq!(store.seen(&other).unwrap().len(), 1);
        // A new epoch forgets all of them: seqs of the old log mean nothing.
        store.reset_for_epoch("http://s", "e2").unwrap();
        assert!(store.seen(&other).unwrap().is_empty());
    }

    #[test]
    fn a_database_from_before_read_state_gets_the_table_and_keeps_its_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        {
            // The schema as it was: no person_seen table.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE cursors (agent TEXT NOT NULL, committee TEXT NOT NULL,
                     delivered INTEGER NOT NULL, reported INTEGER NOT NULL DEFAULT 0,
                     touched INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (agent, committee));
                 INSERT INTO cursors (agent, committee, delivered) VALUES ('claude', 'refund-v2', 7);",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(
            store.delivered_cursor(&claude(), &committee()).unwrap(),
            Seq(7)
        );
        assert!(store.seen(&committee()).unwrap().is_empty());
        store.mark_seen(&committee(), Seq(1), Seq(4)).unwrap();
        assert_eq!(store.seen(&committee()).unwrap(), [(Seq(1), Seq(4))]);
    }

    #[test]
    fn an_item_queued_for_a_secretary_leaves_the_cursor_alone_and_is_queued_once() {
        let store = Store::in_memory().unwrap();
        let (secretary, question) = (agent("claude"), event(7));
        assert!(store.enqueue(&secretary, &question).unwrap());
        assert!(
            !store.enqueue(&secretary, &question).unwrap(),
            "the same item is not queued twice"
        );
        assert_eq!(
            store.cursor(&secretary, &committee()).unwrap().delivered,
            Seq::ZERO,
            "its cursor is its own stream's"
        );
        let waiting = store.waiting_for(&secretary).unwrap();
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].event.seq, Seq(7));
        assert!(store.waiting_for(&codex()).unwrap().is_empty());
        // Withdrawn, it stays withdrawn: it is never queued again.
        let gone = store
            .cancel(Some(&secretary), &committee(), Seq(7), false, "withdrawn")
            .unwrap();
        assert_eq!(gone, vec![key(&secretary, 7)]);
        assert!(store.waiting_for(&secretary).unwrap().is_empty());
        assert!(!store.enqueue(&secretary, &question).unwrap());
        assert!(store.waiting_for(&secretary).unwrap().is_empty());
    }
}
