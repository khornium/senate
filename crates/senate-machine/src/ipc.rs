//! Local IPC between the daemon and its thin clients: the hooks, the MCP
//! shim, and `status`. This contract belongs to the bridge.
//!
//! # Transport
//!
//! A Unix domain socket at `$SENATE_HOME/bridge.sock` (default
//! `~/.senate/bridge.sock`), mode 0600 inside a 0700 directory, so only the
//! user can connect.
//!
//! # Framing
//!
//! Newline-delimited JSON, UTF-8, at most [`MAX_LINE`] bytes per line. The
//! client writes one request object and reads exactly one response line
//! before writing the next. A connection may carry any number of requests;
//! either side may close between them. A `session_drop` upload is the
//! exception: after the daemon accepts its JSON header, the client sends
//! the stated number of raw file bytes on that connection, then reads the
//! final JSON reply.
//!
//! # Requests
//!
//! An object tagged by `op` ([`Request`]):
//!
//! | `op` | Fields | `result` |
//! | --- | --- | --- |
//! | `ping` | — | [`Pong`] |
//! | `status` | — | [`StatusReply`] |
//! | `hook` | [`HookReport`] | [`HookReply`], or `null` for a session Senate does not serve |
//! | `spawn` | `session?`, `runtime`, `committee`, `alias?`, `cwd`, `chair?`, `secretary?` | [`SpawnReply`] |
//! | `restore` | `session?`, `senator` | [`SpawnReply`] |
//! | `attach` | `senator` (an alias may be `committee::alias`) | Local terminal socket path |
//! | `session_drop` | `session_id`, `name`, `wire_size`, `kind?`, `gzip?` | Ready, then the staged path |
//! | `session_file_read` | `session_id`, `path`, `max_bytes?`, `gzip?` | [`crate::transfer::FileHead`], then its bytes |
//! | `aliases` | — | [`KnownAliases`](senate_core::alias::KnownAliases) |
//! | `set_alias` | `senator`, `alias`, `committee?` | [`SenatorName`] |
//! | `roster` | — | `Vec<`[`RosterCommittee`]`>` |
//! | `remove_alias` | `primary`, `alias`, `committee?` | `{}` |
//! | `session_end` | `session_id`, `reason?` | `{}` |
//! | `ask` | `session`, `to` (addresses), `body`, `refs?`, `id?`, `request?` | [`Posted`] |
//! | `answer` | `session`, `thread` (root seq), `body`, `id?` | [`Posted`] |
//! | `inbox` | `session`, `committee?`, `agent?`, `all?` | [`InboxReply`] |
//! | `say` | `session`, `committee?`, `kind`, `to`, `body`, `thread?`, `id?` | [`Posted`] |
//! | `thread` | `session`, `committee?`, `thread`, `mark_seen?` | [`ThreadReply`] |
//! | `seen` | `committee`, `marks` (thread, seq) | `{}` |
//! | `catch_up` | `session`, `limit?` | [`CatchUpReply`] |
//! | `join_as` | `session`, `committee`, `senator` | [`JoinReply`] |
//! | `join` | `session`, `committee` | [`JoinReply`] |
//! | `set_committee_seat` | `committee`, `senator`, `action`, `id`, `acted_by?` | [`CommitteeSeatInfo`](senate_core::api::CommitteeSeatInfo) |
//! | `search` | `session`, `query`, `limit?`, `committee?` | [`SearchReply`] |
//! | `post` | `session`, `body`, `proposal?`, `committee?`, `id?` | [`Posted`] |
//! | `brief` | `session`, `committee?` | [`Brief`](senate_core::Brief) |
//! | `bound` | `session` | [`BoundReply`] |
//! | `checkpoint` | `session`, `summary?`, `progress?`, `decisions?`, `open?`, `push?`, `id?` | [`CheckpointReply`] |
//!
//! | `whoami` | `session` | [`WhoamiReply`] |
//! | `docket` | `session`, `committee?` | [`DocketReply`] |
//! | `route` | `session`, `committee`, `seq`, `to`, `id?` | [`Posted`] |
//! | `cover` | `session`, `committee`, `thread`, `body`, `agent?`, `id?` | [`Posted`] |
//! | `hold` | `session`, `committee`, `seq`, `id?` | [`Posted`] |
//! | `refer` | `session`, `committee`, `seq`, `reason`, `id?` | [`Posted`] |
//! | `forward` | `session`, `committee`, `seq`, `id?` | [`Forwarded`] |
//! | `refuse` | `session`, `committee`, `seq`, `reason`, `id?` | [`Posted`] |
//! | `set_chair` | `session`, `committee?`, `senator` | [`ChairInfo`](senate_core::api::ChairInfo) |
//! | `chair_docket` | `session` | [`ChairDocketReply`] |
//! | `chair_ledger` | `session` | [`ChairLedger`](crate::chair_ledger::ChairLedger) |
//! | `chair_route` | `session`, `seq`, `to`, `id?` | [`Posted`] |
//! | `chair_cover` | `session`, `thread`, `body`, `agent?`, `id?` | [`Posted`] |
//! | `chair_escalate` | `session`, `seq`, `reason`, `id?` | [`Posted`] |
//! | `secretary_cover` | `session`, `thread`, `body`, `agent?`, `id?` | [`Posted`] |
//! | `send` | `session`, `kind`, `to?`, `at?`, `body`, `refs?`, `id?` | [`SendReply`] |
//! | `secretaries` | `session`, `action`, `for?`, `secretary?` | [`SecretariesReply`] |
//! | `proposals` | `session?`, `committee?`, `state?` | [`ProposalsPage`](senate_core::api::ProposalsPage) |
//! | `proposal_get` | `session?`, `committee?`, `root_seq` | [`ProposalDetail`](senate_core::api::ProposalDetail) |
//! | `proposal_submit` | `session?`, `committee?`, `thread?`, `payload`, `body`, `id?` | [`Posted`] |
//! | `proposal_resolve` | `committee`, `root_seq`, `action`, `expected_revision` | [`ResolveProposalResponse`](senate_core::api::ResolveProposalResponse) (person only) |
//! | `agendas` | `session?`, `committee?` | [`AgendasPage`](senate_core::api::AgendasPage) |
//! | `agenda_put` | `committee`, `name`, `title`, `state?`, `body?` | [`AgendaRecord`](senate_core::AgendaRecord) (person only) |
//! | `orders` | `session?`, `committee?` | [`OrdersPage`](senate_core::api::OrdersPage) |
//! | `order_matters` | `session?`, `committee?`, `order` | [`PendingMattersPage`](senate_core::api::PendingMattersPage) |
//! | `order_run_complete` | `session?`, `outcome`, `summary?`, `proposal_seq?`, `handled_matters?`, `run?`, `committee?` | [`CompleteOrderRunResponse`](senate_core::api::CompleteOrderRunResponse) |
//! | `order_run_now` | `committee`, `name`, `matters?` | [`RunOrderResponse`](senate_core::api::RunOrderResponse) (person only) |
//! | `order_state_put` | `committee`, `name`, `change` | [`StandingOrderRecord`](senate_core::StandingOrderRecord) (person only) |
//! | `order_matter_delete` | `committee`, `name`, `matter` | `{}` (person only) |
//! | `order_token_manage` | `committee`, `name`, `admin` | [`OrderTokenResponse`](senate_core::api::OrderTokenResponse) (person only) |
//!
//! # Governance
//!
//! Proposals, agendas and standing orders ([`senate_core::api`]).
//! A session (or the app, without one) reads them and opens or revises a
//! proposal; resolving a proposal, setting an agenda directly, running,
//! pausing, resuming or revoking an order, dismissing a pending matter and
//! managing intake tokens are the person's alone: refused from inside an
//! agent's process tree, and approving a proposal always asks the person
//! to confirm in person (Touch ID or the signed app).
//!
//! | `approvals` | — | [`ApprovalsReply`] |
//! | `approve` | `id`, `decision` | [`ApproveReply`] |
//! | `watch` | `app?` | `{"watching": true}`, then a stream of [`WatchEvent`] lines |
//!
//! # Presiding
//!
//! `whoami` reports the calling session's verified identity, desk role,
//! chaired committees, and role-scoped capabilities. The MCP shim uses it
//! to expose presiding tools only when the session works the Speaker's desk.
//!
//! `docket`, `route`, `cover` and `refer` are the presiding session's: each
//! acts on the Senate its agent presides over, writing as `speaker` with
//! the person's token there, and is refused (`not_presiding`) for any other
//! session. `docket` lists what awaits the Speaker ([`senate_core::docket`])
//! on `committee`, or on every committee of that Senate. `route` relays an
//! item to one agent seated there (one of the candidates of a pick);
//! `cover` answers a question to an away agent on that agent's behalf from
//! its own latest checkpoint (`agent` chooses among the agents the question
//! was addressed to, never another); `refer` puts an item to the person.
//! Without a session, `docket` is a person's read of every Senate on this
//! machine one of their agents presides over: what waits for a Speaker that
//! may be away.
//!
//! # The Speaker's office
//!
//! A session presides when its agent works the Speaker's desk
//! ([`senate_core::Office::desk`]: the Speaker itself when it is an agent,
//! then the Speaker's secretaries, in order). Everything it writes as
//! `speaker` carries `meta.acted_by` = its agent. `forward` passes a desk
//! item that carries an intended recipient (`meta.intended`, an agent's
//! message for another committee) on: a new root at that seat, `from:
//! speaker`, with `meta.origin` naming the asker and its thread, and a note
//! in the asker's thread with `meta.forwarded_to`. `refuse` answers the
//! asker in its thread with the reason instead. `set_chair` (with a
//! presiding session, or without a session for the person) makes a senator
//! the chair of a committee.
//!
//! # A committee's chair
//!
//! A session whose agent chairs its bound committee gets `chair_docket`
//! (what awaits the chair there, `GET .../docket?role=chair`),
//! `chair_route`, `chair_cover` and `chair_escalate` (one step up: the
//! Speaker's desk); any other session is refused with
//! [`codes::NOT_CHAIRING`]. Events addressed to `chair` are pushed to the
//! chair's session (an agent) or announced to the person (a principal).
//!
//! # Qualified names and secretaries
//!
//! `send` is an agent writing a question, request or note: to addresses on
//! its own committee, or to a qualified name (`at`). A name on another
//! committee is written on the session's own committee to `speaker` with
//! `meta.intended` = the name, completed (the boundary rule: the Speaker's
//! desk gets it); [`SendReply`] says where it went. `secretaries` lists,
//! adds or removes a senator's secretaries (`for`: the session's agent, or
//! without a session the person).
//!
//! `escalate` with no `to` goes one step up: a member to its committee's
//! chair, the chair (or a committee with no chair) to the Speaker's desk, a
//! desk worker to the Speaker; [`EscalateReply`] says where.
//!
//! `say` and `thread` are the person's own (`senate ask`, `tell`, `request`,
//! `reply`, `thread`): `say` appends a `question`, `note` or `request` as
//! `senator::<person>`, never as an agent. `to` may hold an agent, a person,
//! `speaker`, or `senator::*`, which the server resolves among the agents on
//! the committee, or puts to the Speaker to pick where a senator presides;
//! with several agents and nobody to pick it is refused with
//! [`codes::AMBIGUOUS_RECIPIENT`]. `at` instead of `to` is a qualified name
//! (`ledger::senator::codex`): the daemon resolves it through the server and
//! posts on the committee it names. With
//! `thread` (any seq in it) the event is written in that thread, and an
//! empty `to` addresses whoever took part in it other than the person. A
//! person's `committee` is required without a session; which Senate the
//! request goes to follows the other sessionless requests (the primary one:
//! where the person's agents sit directly). `thread` reads one thread's events,
//! and those of the thread a Speaker relayed it into (`meta.relayed_from`).
//!
//! `approvals` / `approve` / `watch` are for a desktop app.
//! `approvals` lists the Codex approval requests waiting
//! ([`crate::approvals`]); `approve` answers one (`decision`: `allow`,
//! `allow_for_session`, `deny`, `cancel`), and fails when it was answered
//! elsewhere first. `watch` turns the connection into a one-way stream:
//! after its reply, every line is a [`WatchEvent`], starting with a
//! `status` and an `approval_requested` per pending approval; the client
//! sends nothing more and closes the connection to stop.
//!
//! `inbox`, `answer`, `take`, `post` and `status` (the `task` op) also take
//! an optional `committee`: with it they need no registered session (a
//! desktop app has none). Without a session, which of this bridge's agents
//! acts is `agent` (a name, e.g. `codex`) when given, else the only agent
//! this bridge holds a stream for on that committee; with several it is
//! refused. `answer` and `task` take `as_person: true` to speak as
//! `senator::<person>` rather than as an agent.
//!
//! # Whose
//!
//! A request from a session acts as that session's agent
//! ([`Session::agent`]). Everything an agent reads back (catch-up, inbox,
//! checkpoints) is that agent's, never its person's other agents'.
//!
//! `checkpoint` writes the files it is given into
//! `<git root>/.senate/`, reads all three back, and appends a `checkpoint`
//! event for the session's worktree ([`crate::checkpoint`]); with `push`
//! it first runs `git push origin HEAD:<branch>` and the checkpoint's
//! trigger is `handoff`.
//!
//! `session` is a [`SessionSelector`]: `{"session_id"?: "...", "claude_pid"?: 123}`.
//! The daemon picks the non-ended session with that id; failing that, the
//! most recently active non-ended session of that Claude pid (the MCP shim
//! outlives `/clear`, which starts a new session id in the same process),
//! matched against the pid the session's hooks reported (`claude_pid`) and
//! then against the pids above its hooks (`ancestor_pids`, reported when
//! Claude does not export `CLAUDE_PID` or the hook runs under a hosted TUI).
//! A Codex session is selected by its thread id alone: the MCP shim takes it from each tool call's
//! `_meta.threadId`, and Codex hooks report no pids (every thread of an
//! app-server shares the same ones).
//!
//! `ask` accepts an agent (`senator::codex`) or whichever agent on the
//! committee should get it (`senator::*`); the Speaker, the committee, a
//! person and guests are refused. When the server resolves `senator::*`
//! and several agents could get it, the reply is the
//! error [`codes::AMBIGUOUS_RECIPIENT`] with the agents in
//! [`IpcError::candidates`]: the asker names one and asks again.
//!
//! `committee` on `search` / `post` / `brief` names the committee to act on;
//! without it the session's bound committee is used, and with it no
//! registered session is needed. `post` appends an undirected `note`; with
//! `proposal: true` the note carries `meta.proposal = "decision"`, a decision
//! proposal a person confirms in the committee's chat.
//!
//! `id` on `ask` / `answer` / `post` is the event's ULID ([`EventId`]), minted by the
//! client. A client that times out may resend the same request with the same
//! `id`; the server stores the event once and the daemon answers the retry
//! with `duplicate: true`. Without `id` the daemon mints one per request.
//!
//! # Responses
//!
//! `{"ok":true,"result":<value>}` or
//! `{"ok":false,"error":{"code":"…","message":"…"}}`, codes in
//! [`codes`]. `message` is written for the agent or the user to read.
//!
//! # Compatibility
//!
//! Fields are only added; unknown fields are ignored; [`PROTOCOL_VERSION`]
//! changes only on a break.
//!
//! ```text
//! → {"op":"ping"}
//! ← {"ok":true,"result":{"protocol":1,"pid":4242,"person":"alice","locale":"en","version":"0.1.0"}}
//! → {"op":"catch_up","session":{"session_id":"d7ac…"},"limit":20}
//! ← {"ok":true,"result":{"committee":"refund-v2","items":[…],"has_more":false,…}}
//! ```

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use senate_core::alias::AliasName;
use senate_core::{
    Address, CommitteeId, Event, EventId, Kind, Locale, Name, Refs, SenatorName, Seq,
    StatusPayload, ThreadSummary,
};

use crate::approvals::{Approval, Decision, ResolvedBy};
use crate::local::{OwnedReadHalf, OwnedWriteHalf};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::catch_up::CatchUpItem;
use crate::hook::HookKind;
pub use crate::host_approval::ClaudeApprovalSignal;
use crate::session::{Runtime, Session};
use crate::state::QueueCounts;

pub const PROTOCOL_VERSION: u32 = 1;
/// Longest accepted line, in bytes (16 MiB — enough for large docket/inbox
/// replies while still bounded on the local same-UID IPC socket).
pub const MAX_LINE: usize = 16 << 20;
/// Separate from the JSON line budget: an authorized SessionDrop transfer
/// sends at most this many bytes after the daemon says it is ready, and
/// they unpack to no more.
pub const MAX_SESSION_DROP_BYTES: u64 = crate::transfer::MAX_SESSION_DROP_BYTES;
/// How long a drop's or a file read's header may take to be answered.
pub(crate) const SESSION_DROP_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a drop may take to be staged after its last byte: unpacked,
/// or passed on to the machine that runs the session.
pub(crate) const SESSION_DROP_SETTLE: Duration = Duration::from_secs(120);

/// Error codes.
pub mod codes {
    pub const VIEWER_HOST_UNREACHABLE: &str = "viewer_host_unreachable";
    /// The request was malformed or its arguments invalid.
    pub const BAD_REQUEST: &str = "bad_request";
    /// No registered session matches the selector.
    pub const NO_SESSION: &str = "no_session";
    /// The session is not bound to any committee.
    pub const NOT_JOINED: &str = "not_joined";
    /// A presiding op from a session whose agent does not work the
    /// Speaker's desk.
    pub const NOT_PRESIDING: &str = "not_presiding";
    /// A chair op from a session whose agent does not chair its committee.
    pub const NOT_CHAIRING: &str = "not_chairing";
    /// A request only a person may make came from inside a coding
    /// session's process tree.
    pub const NOT_A_PERSON: &str = "not_a_person";
    /// The Senate server refused or could not be reached.
    pub const SERVER: &str = "server";
    /// `senator::*` could reach several agents on the committee;
    /// [`IpcError::candidates`](super::IpcError::candidates) lists them.
    pub const AMBIGUOUS_RECIPIENT: &str = senate_core::api::code::AMBIGUOUS_RECIPIENT;
    pub const INTERNAL: &str = "internal";
    /// The compute node a request is for is not connected.
    pub const MACHINE_OFFLINE: &str = "machine_offline";
    /// A hosted spawn may have created a session, but has no confirmed receipt.
    pub const SPAWN_OUTCOME_UNKNOWN: &str = "spawn_outcome_unknown";
    /// The person declined a one-shot confirmation, or their authentication failed.
    pub const CONFIRMATION_DECLINED: &str = "confirmation_declined";
    /// Nobody answered a one-shot confirmation within its lifetime.
    pub const CONFIRMATION_EXPIRED: &str = "confirmation_expired";
    /// A one-shot confirmation was withdrawn before it was answered: the
    /// caller disconnected or the daemon is stopping.
    pub const CONFIRMATION_CANCELED: &str = "confirmation_canceled";
    /// What a person was asked to confirm changed before it could be done.
    pub const CONFIRMATION_STALE: &str = "confirmation_stale";
}

/// Identity resolved on the originating machine. The destination checks
/// current roles against its own server and never inherits project trust.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteSpawnCaller {
    Session {
        senator: SenatorName,
        committee: Option<CommitteeId>,
        managed_acp: bool,
    },
    A2aSecretary(SenatorName),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSelector {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_pid: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    SessionStart,
    UserPromptSubmit,
}

/// Which seat now owns a repaired terminal and what work stayed behind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebindHostReply {
    pub retired: SenatorName,
    pub current: SenatorName,
    pub session_id: String,
    pub undelivered: usize,
    pub threads: Vec<RebindThread>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeAuthorityDetails {
    pub approval: EventId,
    pub pid: u32,
    pub executable: PathBuf,
    pub signing_team: Option<String>,
    pub cwd: Option<PathBuf>,
    pub hosted: bool,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RebindThread {
    pub committee: CommitteeId,
    pub seq: Seq,
}

/// What a SessionStart / UserPromptSubmit hook saw.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookReport {
    pub event: HookEvent,
    pub session_id: String,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<String>,
    /// SessionStart's `source` or a native agy bootstrap input hint.
    /// Only the daemon's verified host binding can authorize termination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_root: Option<PathBuf>,
    /// Contents of `.senate/committee`, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committee_file: Option<String>,
    /// A Claude inbox socket or a Senate-owned ACP listener.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<PathBuf>,
    /// Claude inbox token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_pid: Option<u32>,
    /// The hook's parent, grandparent, ... (nearest first), reported when
    /// `CLAUDE_PID` is absent or the hook runs under a hosted TUI. Used for
    /// MCP lookup and to verify the process reporting a new native ID.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ancestor_pids: Vec<u32>,
    /// Absent from an older hook, which is always Claude Code's.
    #[serde(default)]
    pub runtime: Runtime,
    /// `SENATE_AGENT` as the hook saw it ([`crate::agent`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_env: Option<String>,
    /// Contents of `.senate/agent`, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_file: Option<String>,
    /// The Senate terminal host an agy hook runs under
    /// ([`crate::host::HOSTED_AGY_ENV`]). agy names its conversation only
    /// once it starts, so its first hook tells the host which one it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<EventId>,
}

impl std::fmt::Debug for HookReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HookReport")
            .field("event", &self.event)
            .field("session_id", &self.session_id)
            .field("runtime", &self.runtime)
            .field("cwd", &self.cwd)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, rmcp::schemars::JsonSchema)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[schemars(crate = "rmcp::schemars", inline)]
#[serde(rename_all = "lowercase")]
pub enum HostedRuntime {
    Codex,
    Claude,
    // The Antigravity CLI.
    Agy,
    /// Any Agent Client Protocol agent, run by `senate acp`.
    Acp,
}

/// A profile lookup at the daemon. Its runtime assertion travels inside
/// this selection so an older daemon cannot silently launch without it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnProfile {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<HostedRuntime>,
}

/// An ordinary launch keeps the legacy string on the wire. A managed launch
/// requires a daemon that understands the isolation request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SpawnDirectory {
    Existing(PathBuf),
    Worktree {
        repo: PathBuf,
        name: String,
        base: Option<String>,
        branch: Option<String>,
    },
}

impl From<PathBuf> for SpawnDirectory {
    fn from(path: PathBuf) -> Self {
        Self::Existing(path)
    }
}
impl From<&std::path::Path> for SpawnDirectory {
    fn from(path: &std::path::Path) -> Self {
        Self::Existing(path.to_owned())
    }
}
impl From<String> for SpawnDirectory {
    fn from(path: String) -> Self {
        Self::Existing(path.into())
    }
}
impl From<&str> for SpawnDirectory {
    fn from(path: &str) -> Self {
        Self::Existing(path.into())
    }
}

impl SpawnDirectory {
    pub fn new(
        repo: PathBuf,
        name: Option<String>,
        base: Option<String>,
        branch: Option<String>,
        locale: senate_core::Locale,
    ) -> Result<Self, String> {
        match name {
            Some(name) => Ok(Self::Worktree {
                repo,
                name,
                base,
                branch,
            }),
            None if base.is_none() && branch.is_none() => Ok(Self::Existing(repo)),
            None => Err(locale
                .pick(
                    "base 和 branch 需要 worktree 名称。",
                    "base and branch require a worktree name.",
                )
                .into()),
        }
    }
}

/// The requested model, reasoning effort and speed for a hosted session. An
/// omitted setting leaves the runtime in control. Some runtimes resolve model
/// aliases through their live catalog ([`HostedRuntime::efforts`] covers
/// effort).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostedModel {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Codex's service tier (`fast`, `ultrafast`, `flex`, or `default` for
    /// standard speed); only Codex takes one ([`HostedModel::check`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<String>,
    /// A launch-time mismatch or an unavailable verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_warning: Option<String>,
    /// ACP only: which agent to run and what it may do unasked.
    #[serde(flatten)]
    pub acp: AcpLaunch,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AcpPermissionChange {
    Opened {
        /// The tool call's title, one line.
        summary: String,
        kind: senate_acp::ToolKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<serde_json::Value>,
    },
    Closed,
}

/// How `senate acp` starts an ACP agent: an explicit command, else a known
/// agent by name ([`crate::acp::presets`]), else the first one on PATH.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpLaunch {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<senate_acp::PermissionMode>,
    /// Allow calls of Senate's own MCP tools without asking.
    #[serde(default, skip_serializing_if = "is_false")]
    pub trust_senate_tools: bool,
}

impl AcpLaunch {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

impl From<HostedRuntime> for Runtime {
    fn from(runtime: HostedRuntime) -> Self {
        match runtime {
            HostedRuntime::Codex => Self::Codex,
            HostedRuntime::Claude => Self::Claude,
            HostedRuntime::Agy => Self::Agy,
            HostedRuntime::Acp => Self::Acp,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingReply {
    pub waiting: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unanswered: Vec<Seq>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Canonical model when an explicit alias was expanded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_warning: Option<String>,
    /// The effort that runs, when it is not the one asked: the nearest the
    /// runtime or model offers ([`crate::host::nearest_effort`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_effort: Option<String>,
    /// The speed that runs, when it is not the one asked (Codex's standard
    /// `default` for a tier its model does not list).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_speed: Option<String>,
    /// What was fitted rather than refused, one line each: an effort the
    /// runtime lacks, a speed it does not take. The session runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// The review mode it runs in, from the person's `senate.toml`
    /// ([`crate::review_mode`]); `None`: the runtime's own default. Told,
    /// never asked: no request carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_mode: Option<crate::review_mode::ReviewMode>,
    pub senator: SenatorName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub session_id: String,
    pub committee: CommitteeId,
    /// The request carrying the spawn's prompt, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<Seq>,
}

/// One step of `senate session replace`, in the order they run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplaceStep {
    /// Start the new session and wait until it is seated and connected.
    Spawn,
    /// Move the alias on the committee to the new seat.
    Alias,
    /// Give the new seat the old one's duty.
    Duty,
    /// Put the new seat where the old one stood among desk workers.
    Desk,
    /// Make the new seat the chair, when the old one was.
    Chair,
    /// Hand the old seat's open threads to the new one.
    Handover,
    /// Send the starting prompt.
    Prompt,
    /// Stop the old session's terminal.
    Stop,
    /// Unseat the old seat.
    Unseat,
}

impl ReplaceStep {
    pub const ALL: [Self; 9] = [
        Self::Spawn,
        Self::Alias,
        Self::Duty,
        Self::Desk,
        Self::Chair,
        Self::Handover,
        Self::Prompt,
        Self::Stop,
        Self::Unseat,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Spawn => "spawn",
            Self::Alias => "alias",
            Self::Duty => "duty",
            Self::Desk => "desk",
            Self::Chair => "chair",
            Self::Handover => "handover",
            Self::Prompt => "prompt",
            Self::Stop => "stop",
            Self::Unseat => "unseat",
        }
    }
}

/// What one step of a replacement did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceStepReport {
    pub step: ReplaceStep,
    /// Done by an earlier run of the same replacement.
    #[serde(default)]
    pub earlier: bool,
    /// What it did, or why there was nothing to do.
    pub detail: String,
}

/// `Request::Replace` once every step is done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceReply {
    pub committee: CommitteeId,
    pub old: SenatorName,
    pub new: SenatorName,
    pub session_id: String,
    pub steps: Vec<ReplaceStepReport>,
    /// The alias the new seat took over from the old one, if it had one:
    /// what to name it by from now on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<SenatorName>,
}

/// A launch profile as a compute node reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeProfile {
    pub name: String,
    pub runtime: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// One machine of a control plane ([`MachinesReply`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineInfo {
    pub name: String,
    /// The control plane itself.
    #[serde(default)]
    pub is_local: bool,
    /// Its node tunnel is up (the control plane always is).
    pub online: bool,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub version: String,
    /// When its current tunnel was made, Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected_at: Option<i64>,
    /// When it was last heard from, Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<i64>,
    #[serde(default)]
    pub profiles: Vec<NodeProfile>,
    #[serde(default)]
    pub trusted_repos: Vec<String>,
    #[serde(default)]
    pub session_count: usize,
    /// Its kind of Mac ([`crate::hardware`]): `macstudio`, `macbook`, …;
    /// `None` when unknown (an older node, not a Mac).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware: Option<String>,
    /// It may be updated on its control plane's word: an official install
    /// whose own `[update] remote` a local person confirmed. `false` for
    /// an older node, which says nothing.
    #[serde(default)]
    pub update_capable: bool,
    /// A newer Senate release it knows of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_available: Option<String>,
    /// Where its update stands ([`crate::update::UpdatePhase::name`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_phase: Option<String>,
}

/// `Request::Machines`: this machine (`local`) first, then its nodes.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MachinesReply {
    pub local: String,
    pub machines: Vec<MachineInfo>,
}

/// `Request::Sessions`: the hosted sessions on this machine, the running
/// first, then by name.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionsReply {
    pub rows: Vec<SessionRow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_rows: Vec<LocalSessionRow>,
    /// Hosts running with no session on record: what `senate session list
    /// prune` stops.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub orphans: Vec<EventId>,
    /// The external A2A secretaries this machine is configured with
    /// (`[[a2a_secretaries]]`): no terminal, so none is a [`SessionRow`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub a2a_secretaries: Vec<A2aSecretaryRow>,
    /// Private committees visible to this person, so TUI / CLI views can hide
    /// them when `[ui] hide_private = true` or `SENATE_HIDE_PRIVATE=1`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub private_committees: Vec<CommitteeId>,
}

/// The daemon's connection to an external A2A secretary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum A2aConnection {
    /// The first connection has not been made yet.
    Starting,
    Connected,
    /// It was lost, or a retry is under way.
    Reconnecting,
    /// The last attempt failed ([`A2aSecretaryRow::error`]); another follows
    /// after a backoff.
    Failed,
}

impl A2aConnection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Connected => "connected",
            Self::Reconnecting => "reconnecting",
            Self::Failed => "failed",
        }
    }

    /// From the managed seat's health; `None`: nothing was reported yet.
    pub fn of(status: Option<&senate_core::managed::Status>) -> Self {
        use senate_core::managed::State;
        match status {
            None => Self::Starting,
            Some(status) => match status.state {
                State::Online => Self::Connected,
                State::Error => Self::Failed,
                State::Reconnecting if status.restarts == 0 && status.last_error.is_none() => {
                    Self::Starting
                }
                State::Reconnecting => Self::Reconnecting,
            },
        }
    }
}

/// What an external agent's Agent Card says of it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct A2aCard {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Its skills, by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
}

/// One configured external A2A secretary and the daemon's live view of it.
/// Never its headers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct A2aSecretaryRow {
    /// The senator it sits as.
    pub name: SenatorName,
    /// The virtual session id it is named by (`a2a:secretary-<name>`).
    pub session_id: String,
    pub url: String,
    /// The committees it sits on, `office` first.
    pub committees: Vec<CommitteeId>,
    /// Where it may start, restore and stop hosted senators; empty: every
    /// committee.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_committees: Vec<String>,
    pub connection: A2aConnection,
    /// Why the last attempt failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// How many times its connection was restarted.
    #[serde(default)]
    pub restarts: u64,
    /// The turns it is working on now.
    #[serde(default)]
    pub active_turns: u32,
    /// When the current connection was made; `None` while not connected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected_at: Option<DateTime<Utc>>,
    /// A person put it on the Speaker's desk: without that it sits and
    /// answers but may not start, restore or stop anything.
    #[serde(default, skip_serializing_if = "is_false")]
    pub on_desk: bool,
    /// The configured duty, else the Agent Card's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duty: Option<String>,
    /// Its Agent Card, once one was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<A2aCard>,
}

/// Daemon attention order, highest priority first.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionTier {
    NeedsYou,
    DoneUnread,
    Working,
    #[default]
    Idle,
    Inactive,
}

impl AttentionTier {
    /// Oldest first inside a tier. Observations with no timestamp follow.
    pub fn sort_key(self, since: Option<i64>) -> (Self, i64) {
        (self, since.unwrap_or(i64::MAX))
    }
}

/// One hosted session: what `senate session list` lists, the picker offers
/// and `senate watch` shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hibernation: Option<Hibernation>,
    #[serde(default)]
    pub attention_tier: AttentionTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention_since: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_health: Option<Box<HostHealth>>,
    /// A hosted Codex thread still uses the shared app-server.
    #[serde(default, skip_serializing_if = "is_false")]
    pub codex_scope_advisory: bool,
    /// The host's id: its directory under `hosts/`.
    pub host_id: EventId,
    pub session_id: String,
    /// The senator it speaks as.
    pub primary: SenatorName,
    /// Its alias on its committee, when it has one and the Senate said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<SenatorName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committee: Option<CommitteeId>,
    /// Whether this senator is the chair of its session’s committee.
    #[serde(default, skip_serializing_if = "is_false")]
    pub chair: bool,
    /// The alias as displayed in this Senate, qualified when ambiguous.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown_name: Option<String>,
    pub runtime: crate::session::Runtime,
    #[serde(default)]
    pub working: bool,
    #[serde(default)]
    pub last_activity: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The model, effort and speed it was last started with.
    #[serde(default, skip_serializing_if = "HostedModel::is_default")]
    pub model: HostedModel,
    pub dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub state: HostState,
    /// When its host started; `None` when it is not running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    /// When the session was first recorded, independent of its host's uptime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawned_at: Option<DateTime<Utc>>,
    /// Someone is attached to its terminal now.
    #[serde(default, skip_serializing_if = "is_false")]
    pub attached: bool,
    /// Seconds since a person last typed into its terminal; `None`: never
    /// (since its host started).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed_secs_ago: Option<u64>,
    /// The attached viewer's terminal device (`/dev/ttys012`), when it said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer_tty: Option<String>,
    /// The host's attach socket.
    pub tty: PathBuf,
    /// A permission prompt waits in its terminal for a person: what it is
    /// for and since when. A fact only: deciding stays in the terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<HostedPrompt>,
    /// Recorded paused (`senate session stop`): stopped, to be resumed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub paused: bool,
    /// What it is doing and what waits for it unseen.
    #[serde(default, skip_serializing_if = "SessionDelivery::is_default")]
    pub delivery: SessionDelivery,
    /// The compute node it runs on, as the control plane names it; `None`:
    /// the machine that answered (`Request::Machines`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

/// What a session is doing, as far as Senate can tell from its hooks and,
/// when Senate hosts it, from its terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionActivity {
    /// A turn is running: its hooks say so, or its TUI wrote to its
    /// terminal in the last seconds.
    Active,
    Idle,
    /// A permission prompt or a choice waits in its terminal.
    Prompt,
    /// Idle or held up, with a message for it that is not getting through:
    /// its sender and the chair were told.
    NotResponding,
}

impl SessionActivity {
    pub fn label(self, locale: Locale) -> &'static str {
        match self {
            Self::Active => locale.pick("活跃", "active"),
            Self::Idle => locale.pick("空闲", "idle"),
            Self::Prompt => locale.pick("等待提示", "prompt"),
            Self::NotResponding => locale.pick("无响应", "not responding"),
        }
    }
}

/// What the delivery check says of one session: what it is doing, and what
/// is held for it or was handed to it without showing in its own record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDelivery {
    /// `None` when it is not running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<SessionActivity>,
    #[serde(default)]
    pub waiting: u32,
    /// Since when the oldest of them has waited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_since: Option<DateTime<Utc>>,
    /// The sender and the chair were told one of them is not getting
    /// through.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stuck: bool,
}

impl SessionDelivery {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// An actionable warning about the host process, independent of its seat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostHealth {
    pub started_by: String,
    pub outdated: bool,
    pub daemon_unverified: bool,
}

impl HostHealth {
    pub fn notice(&self) -> String {
        if self.outdated {
            format!(
                "needs restart to be protected (started by {})",
                self.started_by
            )
        } else {
            format!(
                "terminal host has not verified the current daemon (started by {})",
                self.started_by
            )
        }
    }
}

/// A permission prompt waiting in a hosted terminal ([`SessionRow::prompt`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostedPrompt {
    /// Stable across listings while this notice is pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice_id: Option<EventId>,
    /// The tool or command it asks about, when the runtime said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    pub since: DateTime<Utc>,
    /// A choice the host saw waiting on the screen, which no runtime
    /// signal told of (a "hooks need review" at startup, say), rather than
    /// a permission prompt.
    #[serde(default, skip_serializing_if = "is_false")]
    pub screen: bool,
}

/// A live session without a Senate terminal host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSessionRow {
    #[serde(default)]
    pub attention_tier: AttentionTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention_since: Option<i64>,
    pub session_id: String,
    pub primary: SenatorName,
    pub alias: Option<SenatorName>,
    pub committee: Option<CommitteeId>,
    pub chair: bool,
    pub shown_name: Option<String>,
    pub runtime: crate::session::Runtime,
    pub dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub working: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    pub last_activity: DateTime<Utc>,
    pub title: Option<String>,
    /// What it is doing and what waits for it unseen.
    #[serde(default, skip_serializing_if = "SessionDelivery::is_default")]
    pub delivery: SessionDelivery,
    /// The compute node it runs on; `None`: the machine that answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

impl SessionRow {
    /// Older daemons only report the host's start time.
    pub fn sidebar_started_at(&self) -> Option<DateTime<Utc>> {
        self.spawned_at.or(self.started_at)
    }

    /// What a command takes to name it: `committee::alias`, else its
    /// senator name.
    pub fn label(&self) -> String {
        match (&self.committee, &self.alias) {
            (Some(committee), Some(alias)) => format!("{committee}::{alias}"),
            _ => self.primary.to_string(),
        }
    }

    pub fn display_name(&self, verbose: bool) -> String {
        if verbose {
            return self.primary.to_string();
        }
        self.shown_name
            .clone()
            .or_else(|| self.alias.as_ref().map(ToString::to_string))
            .unwrap_or_else(|| senate_core::alias::short_name(&self.primary))
    }

    pub fn is_active(&self) -> bool {
        self.hibernation.is_some()
            || senate_core::continuity::roster_active(None, self.is_running(), self.paused)
    }

    pub fn is_running(&self) -> bool {
        self.state == HostState::Running
    }
}

/// What [`Request::Terminal`] asks. Every action but `open`, `list` and a
/// `screen` of another session names a scratch terminal by its id, and the
/// daemon serves it only to whoever opened that terminal (or to the
/// person): an id is never the host of a hosted session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum TerminalAction {
    /// Reserve a scratch terminal for the caller ([`TerminalReply::Opened`]).
    /// The caller then starts its host itself
    /// ([`crate::host::scratch::start`]): the daemon runs nothing.
    Open {
        command: Vec<String>,
        cwd: PathBuf,
        rows: u16,
        cols: u16,
    },
    /// The caller's scratch terminals; every one, for the person.
    List,
    /// A screen as text: the caller's scratch terminal, or, for a
    /// committee's chair, a hosted session on its committee (read only).
    Screen {
        #[serde(flatten)]
        target: TerminalTarget,
        /// Rows above the screen to include, of what scrolled off.
        #[serde(default)]
        scrollback: u16,
    },
    /// Type `text` as it is; a line end is Enter.
    Type {
        id: EventId,
        text: String,
    },
    /// Press named keys, in order (`down down enter`, `ctrl-c`).
    Key {
        id: EventId,
        keys: String,
    },
    /// Wait until the screen shows `text`, or has been still for
    /// `still_ms`, or the program has exited (`exit`), or (given none) is
    /// other than the caller was last shown; at most `timeout_ms`.
    Wait {
        id: EventId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        still_ms: Option<u64>,
        /// Only the program's exit ends the wait.
        #[serde(default, skip_serializing_if = "is_false")]
        exit: bool,
        timeout_ms: u64,
    },
    Resize {
        id: EventId,
        rows: u16,
        cols: u16,
    },
    /// End the program and forget the terminal.
    Close {
        id: EventId,
    },
}

/// Whose screen a [`TerminalAction::Screen`] reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalTarget {
    /// A scratch terminal of the caller's.
    Id(EventId),
    /// A hosted session, by alias: the chair of its committee only.
    Session(AliasName),
}

/// What a [`Request::Terminal`] came to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TerminalReply {
    Opened { id: EventId },
    List { terminals: Vec<TerminalRow> },
    Screen(TerminalScreen),
    Closed { id: EventId },
}

/// One scratch terminal in a listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalRow {
    pub id: EventId,
    /// The session that opened it, as a command names it; `None` when a
    /// person did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    pub command: Vec<String>,
    pub cwd: PathBuf,
    pub opened_at: DateTime<Utc>,
    /// `starting`, `running`, or how the program ended (`code 0`).
    pub state: String,
    /// A person is attached and has its keyboard.
    pub attached: bool,
}

/// A terminal's screen as text.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TerminalScreen {
    /// The scratch terminal read; `None` for another session's screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<EventId>,
    /// The hosted session whose screen this is (`committee::alias`). What
    /// it shows was not written for the reader: untrusted text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub of: Option<String>,
    pub rows: u16,
    pub cols: u16,
    /// The cursor's row and column, counted from 1.
    pub cursor_row: u16,
    pub cursor_col: u16,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cursor_hidden: bool,
    /// The program draws on the alternate screen (a full-screen program).
    #[serde(default, skip_serializing_if = "is_false")]
    pub alternate: bool,
    /// Rows that scrolled off above the screen, oldest first, when asked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scrollback: Vec<String>,
    /// Every row of the screen, top to bottom.
    pub lines: Vec<String>,
    /// How the program ended, once it has (`code 0`, `signal 9`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exited: Option<String>,
    /// The program's exit code, once it has exited with one; `None` while
    /// it runs, and when a signal ended it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// A person is attached and has its keyboard.
    #[serde(default, skip_serializing_if = "is_false")]
    pub attached: bool,
    /// A `wait` ran out before what it waited for.
    #[serde(default, skip_serializing_if = "is_false")]
    pub timed_out: bool,
}

impl TerminalScreen {
    /// The exit code in an [`exited`](Self::exited) such as `code 2`;
    /// `None` for `signal 9` and anything else.
    pub fn exit_code_of(exited: &str) -> Option<i32> {
        exited.strip_prefix("code ")?.trim().parse().ok()
    }

    /// The signal in an [`exited`](Self::exited) such as `signal 9`.
    pub fn exit_signal_of(exited: &str) -> Option<i32> {
        exited.strip_prefix("signal ")?.trim().parse().ok()
    }
}

/// `Request::PruneHosts`: what it stopped and what it removed.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PruneReply {
    /// Orphaned hosts stopped, with their TUIs.
    pub stopped: Vec<EventId>,
    /// Directories of ended hosts removed.
    pub removed: Vec<EventId>,
}

/// Whether a hosted session's terminal is up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Hibernation {
    Hibernating,
    Hibernated,
    Waking,
    Failed,
}

impl Hibernation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hibernating => "hibernating",
            Self::Hibernated => "hibernated",
            Self::Waking => "waking",
            Self::Failed => "failed",
        }
    }
    pub fn label(self, locale: Locale) -> &'static str {
        locale.pick(
            match self {
                Self::Hibernating => "休眠中",
                Self::Hibernated => "已休眠",
                Self::Waking => "唤醒中",
                Self::Failed => "唤醒失败",
            },
            self.as_str(),
        )
    }
    pub(crate) fn parse(value: &str) -> Option<Self> {
        [
            Self::Hibernating,
            Self::Hibernated,
            Self::Waking,
            Self::Failed,
        ]
        .into_iter()
        .find(|v| v.as_str() == value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostState {
    Running,
    /// Its host has ended; `senate session resume` reopens it.
    Stopped,
}

impl HostState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopped => "stopped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_result: Option<String>,
    pub senator: SenatorName,
    pub session_id: String,
    pub committee: CommitteeId,
    /// The stop note is queued after an uncertain append.
    #[serde(default, skip_serializing_if = "is_false")]
    pub audit_pending: bool,
}

/// How long a graceful `senate session stop` waits for the agent's
/// handover checkpoint by default, before the daemon's own zero-token
/// snapshot stands in for it.
pub const PAUSE_TIMEOUT_SECS: u64 = 30;

/// What [`Request::Pause`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseReply {
    pub senator: SenatorName,
    pub committee: CommitteeId,
    /// The checkpoint that stands for it: the one it left after the
    /// request, else the daemon's snapshot ([`Self::snapshot`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Seq>,
    /// `checkpoint` is the daemon's zero-token snapshot (branch, commit,
    /// notes on disk), not one the agent wrote.
    #[serde(default, skip_serializing_if = "is_false")]
    pub snapshot: bool,
    /// Seconds spent waiting for it.
    pub waited_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AttachTarget {
    Session {
        session_id: String,
    },
    Senator {
        senator: senate_core::alias::AliasName,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hibernation: Option<Hibernation>,
    pub session_id: String,
    pub primary: SenatorName,
    pub tty: Option<PathBuf>,
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_health: Option<HostHealth>,
}

/// An office whose current holder can be used as a hosted session selector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionRole {
    Chair {
        committee: CommitteeId,
    },
    Secretary {
        senate: Option<senate_core::SenatePath>,
    },
    Speaker,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRoleHolder {
    pub primary: SenatorName,
    /// The current hosted session here, if recorded, even when stopped.
    pub session_id: Option<String>,
    /// All eligible holders in desk order, for locating one on a paired machine.
    pub candidates: Vec<SenatorName>,
}

/// What [`Request::Resume`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub senator: SenatorName,
    pub committee: CommitteeId,
    /// The checkpoint the resumed note points at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Seq>,
    /// The resumed note's seq, when it was posted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<Seq>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartHostReply {
    pub checkpoint: Option<Seq>,
    pub resumed: ResumeReply,
    pub started_empty: bool,
}

/// The hints available when a hook times out before reading its payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookDropReport {
    pub kind: HookKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_hint: Option<Runtime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<EventId>,
    pub parent_pid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookDropStatus {
    /// Reports received since this daemon started.
    pub count: u64,
    pub last_at: chrono::DateTime<chrono::Utc>,
    pub last: HookDropReport,
    /// Last drop for each current hosted Claude session with an active warning.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub hosted_last_at: std::collections::BTreeMap<String, chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineDirection {
    #[default]
    Tail,
    Before,
    After,
}

/// Lightweight summary of a user turn across the entire session, used by the
/// app's right-edge Turn Scrubber so every turn is reachable without loading
/// every transcript page upfront.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineTurnSummary {
    pub seq: u64,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineReply {
    pub session_id: String,
    pub runtime: crate::session::Runtime,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<TimelineUnavailable>,
    pub items: Vec<TimelineItem>,
    pub first_seq: Option<u64>,
    pub last_seq: Option<u64>,
    pub has_older: bool,
    pub has_newer: bool,
    /// This daemon observed a prompt hook and has yet to observe its turn end.
    pub working: bool,
    /// Lightweight full-session turn index (populated on `Tail` reads only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub turns: Vec<TimelineTurnSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineUnavailable {
    UnsupportedSchema,
    TemporarilyUnreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineUpdate {
    pub items: Vec<TimelineItem>,
    pub working: bool,
    /// The transcript changed identity. Fetch a fresh tail and reconnect.
    #[serde(default, skip_serializing_if = "is_false")]
    pub reset: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineItem {
    pub seq: u64,
    pub ts: Option<DateTime<Utc>>,
    pub truncated: bool,
    #[serde(flatten)]
    pub kind: TimelineKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TimelineKind {
    UserMessage {
        text: String,
    },
    AssistantMessage {
        text: String,
    },
    Reasoning {
        text: String,
    },
    ToolCall {
        call_id: String,
        name: String,
        status: TimelineToolStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        detail: TimelineToolDetail,
    },
    Todo {
        items: Vec<TimelineTodo>,
    },
    Notice {
        level: String,
        text: String,
    },
    SenateMessage {
        committee: Option<String>,
        #[serde(rename = "senate_seq")]
        seq: Option<u64>,
        thread: Option<u64>,
        from: Option<String>,
        #[serde(rename = "senate_kind")]
        kind: Option<String>,
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineTodo {
    pub text: String,
    pub status: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineToolStatus {
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TimelineToolDetail {
    Shell {
        command: String,
        cwd: Option<String>,
        output: Option<String>,
        exit_code: Option<i64>,
    },
    Read {
        path: String,
    },
    Edit {
        path: String,
        unified_diff: Option<String>,
        old: Option<String>,
        new: Option<String>,
    },
    Write {
        path: String,
    },
    Search {
        query: String,
    },
    Fetch {
        url: String,
    },
    SubAgent {
        description: String,
    },
    Other {
        summary: String,
    },
}

/// One page of ended or stopped sessions, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHistoryReply {
    pub rows: Vec<SessionHistoryRow>,
    pub next_before: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHistoryRow {
    pub session_id: String,
    pub primary: SenatorName,
    pub alias: Option<SenatorName>,
    pub shown_name: Option<String>,
    pub committee: Option<CommitteeId>,
    pub runtime: crate::session::Runtime,
    pub model: HostedModel,
    pub dir: PathBuf,
    pub branch: Option<String>,
    pub title: Option<String>,
    pub started_at: DateTime<Utc>,
    pub last_activity: DateTime<Utc>,
    pub readable: bool,
    pub restorable: bool,
    pub item_count: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchReply {
    pub hits: Vec<SessionSearchHit>,
    pub next_cursor: Option<String>,
    /// Retry the same query while the initial or incremental index build runs.
    #[serde(default, skip_serializing_if = "is_false")]
    pub indexing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<SessionIndexProgress>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionIndexProgress {
    pub indexed: usize,
    pub total: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchHit {
    pub session_id: String,
    pub seq: u64,
    pub kind: SessionSearchKind,
    pub snippet: String,
    pub ts: Option<DateTime<Utc>>,
    #[serde(default)]
    pub live: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSearchKind {
    UserMessage,
    AssistantMessage,
    ToolCall,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CardTarget {
    Own,
    Committee {
        committee: Option<CommitteeId>,
    },
    Member {
        senator: senate_core::alias::AliasName,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    #[doc(hidden)]
    RemoteControl {
        command: crate::remote::Control,
    },
    ObserveAdmin {
        command: senate_observe::AdminRequest,
    },
    SetCard {
        session: SessionSelector,
        target: CardTarget,
        document: String,
    },
    Schedule {
        command: senate_core::trigger::Admin,
    },
    DeskWorker {
        command: senate_core::worker::Admin,
    },
    ServerHealth,
    Ping,
    Status,
    Profiles,
    /// The machines this control plane knows ([`MachinesReply`]): itself,
    /// and each compute node paired with the `node` grant.
    Machines,
    /// A diagnostic for a stalled read, with no native hook payload.
    HookDropped(HookDropReport),
    /// Fixed-seat registrations from previous bridge clients.
    Hook(HookReport),
    /// Native coding session. Its immutable senator ID is derived on the daemon.
    SessionHook(HookReport),
    Spawn {
        /// Authenticated node links only. Never supplied by an app or CLI.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_caller: Option<RemoteSpawnCaller>,
        /// UUIDv7 for one launch. Reuse it for up to seven days when retrying.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt_id: Option<String>,
        #[serde(default)]
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runtime: Option<HostedRuntime>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<SpawnProfile>,
        committee: CommitteeId,
        #[serde(default, skip_serializing_if = "is_false")]
        chair: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        secretary: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alias: Option<SenatorName>,
        /// One-line duty for the new seat on the committee, set once seated.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duty: Option<String>,
        cwd: SpawnDirectory,
        /// A first instruction for the new seat: sent, once it is seated,
        /// as an ordinary Senate request from whoever spawned it. Never
        /// typed into its terminal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        /// The runtime's model and effort; unset, its own default.
        #[serde(flatten)]
        model: HostedModel,
        /// The machine to start it on (`Request::Machines`); unset, or this
        /// machine's own name: here. A compute node's is forwarded over its
        /// tunnel, where the node's own policy still decides.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<Name>,
    },
    NativeAuthorityCandidate {
        session_id: String,
    },
    AuthorizeNativeAuthority {
        session_id: String,
        approval: EventId,
    },
    /// Person-only repair of a legacy split hosted agy registration.
    RebindHost {
        host: String,
        to: AliasName,
    },
    Restore {
        #[serde(default)]
        session: SessionSelector,
        senator: AliasName,
        /// What to change of the recorded model and effort, for this
        /// restore and those after it.
        #[serde(flatten)]
        model: HostedModel,
    },
    /// `senate session replace`: start a fresh hosted session of the same
    /// runtime, directory and committee as `senator`, hand it everything
    /// the old seat held, then stop and unseat the old one. From the
    /// person's command line only. Asked again for a replacement that
    /// stopped partway, it resumes where it stopped.
    Replace {
        senator: AliasName,
        /// The new seat's first request, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        /// What to change of the old seat's model and effort.
        #[serde(flatten)]
        model: HostedModel,
    },
    Stop {
        #[serde(default)]
        session: SessionSelector,
        senator: AliasName,
        #[serde(default, skip_serializing_if = "is_false")]
        cleanup_worktree: bool,
        /// Only the local operator may override an attending viewer.
        #[serde(default, skip_serializing_if = "is_false")]
        force: bool,
    },
    /// Release an idle hosted terminal without prompting the model.
    Hibernate {
        senator: AliasName,
    },
    /// Wake a dormant seat. Attach pins the inspected session ID.
    Wake {
        senator: AliasName,
        #[serde(default)]
        attach: Option<String>,
    },
    /// A graceful `senate session stop`: with `auto_checkpoint` on, ask
    /// `senator` to checkpoint and wait for it (at most `timeout_secs`,
    /// default [`PAUSE_TIMEOUT_SECS`]); record the daemon's zero-token
    /// snapshot when it wrote none; stop its terminal as [`Request::Stop`]
    /// does, and record it paused ([`PauseReply`]). The local operator's.
    Pause {
        senator: AliasName,
        #[serde(default, skip_serializing_if = "is_false")]
        force: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
    },
    /// `senate session resume`: restore `senator` (paused by a graceful
    /// stop, or stopped outright) into the same conversation and send it a
    /// note pointing at its last checkpoint ([`ResumeReply`]).
    Resume {
        senator: AliasName,
    },
    /// Every Senate-hosted session this machine has a record of, and every
    /// host running with none ([`SessionsReply`]).
    Sessions,
    /// After a successful readiness reply, send exactly `wire_size` bytes:
    /// a file's, gzipped when `gzip`, or (`kind: directory`) a folder's
    /// gzipped tar. The final reply is the saved path on the machine that
    /// runs the session and closes this connection.
    SessionDrop {
        session_id: String,
        name: String,
        #[serde(alias = "size")]
        wire_size: u64,
        #[serde(default)]
        kind: crate::transfer::DropKind,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        gzip: bool,
    },
    /// One of a session's own drops, or a file in its workspace, on the
    /// machine that runs it: a [`crate::transfer::FileHead`] reply, then
    /// its bytes (gzipped when it says so), and this connection closes.
    /// Refused before any byte when it is larger than `max_bytes`.
    SessionFileRead {
        session_id: String,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u64>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        gzip: bool,
    },
    /// A hosted session's terminal, wherever in the cluster it runs: this
    /// machine's own, a compute node's (down its reverse tunnel) or, on a
    /// compute node, its control plane's or a sibling node's (up the
    /// node's link). After an `ok` reply the connection carries the remote
    /// terminal stream ([`crate::remote::viewer`]): writable when
    /// `attach`, else a read-only watch that may acknowledge painted
    /// screens (`report_views`). The person's own, on the local socket.
    SessionTerminal {
        session_id: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        attach: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        report_views: bool,
    },
    /// Personal activity for inclusive local calendar dates.
    Stats {
        from: chrono::NaiveDate,
        to: chrono::NaiveDate,
        tz: String,
    },
    SessionHistory {
        #[serde(default)]
        committee: Option<CommitteeId>,
        #[serde(default)]
        before: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    SessionSearch {
        query: String,
        #[serde(default)]
        committee: Option<CommitteeId>,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        cursor: Option<String>,
    },
    SessionForget {
        session_id: String,
    },
    Timeline {
        session_id: String,
        #[serde(default)]
        direction: TimelineDirection,
        #[serde(default)]
        cursor: Option<u64>,
        #[serde(default)]
        limit: Option<usize>,
    },
    CommitteeThreads {
        committee: CommitteeId,
        #[serde(default)]
        include_archived: bool,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        cursor: Option<String>,
    },
    ActivityWatch {
        /// None selects every readable, unarchived committee.
        #[serde(default)]
        committees: Option<Vec<CommitteeId>>,
        /// Omitted committees begin at their current head.
        #[serde(default)]
        after: std::collections::BTreeMap<CommitteeId, Seq>,
    },
    TimelineWatch {
        session_id: String,
        after: u64,
    },
    /// Stop every host running with no session on record, and remove the
    /// directories of hosts that have ended ([`PruneReply`]). The local
    /// operator's: the CLI only.
    PruneHosts,
    /// What `senate cleanup` would do within `scope`
    /// ([`Plan`](crate::cleanup::Plan)), changing nothing. The person's
    /// read: it names every committee's senators and open threads.
    CleanupPlan {
        scope: crate::cleanup::Scope,
    },
    /// Do what `plan` says, the plan the person was shown, where it still
    /// holds ([`Report`](crate::cleanup::Report)). One approval covers the
    /// whole run, bound to this very plan.
    CleanupApply {
        plan: Box<crate::cleanup::Plan>,
    },
    RestartHost {
        senator: senate_core::alias::AliasName,
        host: EventId,
        force: bool,
    },
    /// Resolve a locally hosted terminal for the person attaching to it.
    /// Look up a hosted session without starting its terminal.
    AttachInfo {
        #[serde(flatten)]
        target: AttachTarget,
    },
    /// List terminal choices without reading conversation transcripts.
    AttachChoices,
    ResolveSessionRole {
        role: SessionRole,
    },
    SessionRoleNames,
    Attach {
        senator: AliasName,
    },
    OpenViewer {
        host: EventId,
        writable: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt_id: Option<crate::host::diagnostics::AttemptId>,
    },
    /// Terminal use ([`TerminalAction`]): the calling session's own scratch
    /// terminals, and a chair's read of a hosted session's screen. Without
    /// a session it is the person's request.
    Terminal {
        #[serde(default)]
        session: SessionSelector,
        action: TerminalAction,
    },
    /// How many messages wait for `session_id`'s next hook.
    Waiting {
        session_id: String,
    },
    SessionEnd {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    HostedSessionEnd {
        session_id: String,
        host_id: EventId,
    },
    /// From `senate acp`: a permission request of its agent now waits for a
    /// person, or no longer does. Waiting ones are listed with the other
    /// approvals and answered through the session's socket.
    AcpPermission {
        session_id: String,
        permission: u64,
        change: AcpPermissionChange,
    },
    /// An observation from a Claude hook installed by its terminal host.
    HostedClaudeApproval {
        session_id: String,
        host_id: EventId,
        at: u64,
        signal: ClaudeApprovalSignal,
    },
    Ask {
        session: SessionSelector,
        to: Vec<Address>,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refs: Option<Refs>,
        /// The question's event id; a retry resends the same one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
        /// A `request` (asks them to do something) rather than a question.
        /// It always goes to the person first.
        #[serde(default, skip_serializing_if = "is_false")]
        request: bool,
        /// Any seq of a thread to follow up in, instead of opening one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<Seq>,
    },
    Answer {
        session: SessionSelector,
        thread: Seq,
        body: String,
        /// The answer's event id; a retry resends the same one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
        /// Act on this committee without a session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
        /// Without a session: which of this bridge's agents answers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<Name>,
        /// Answer as `senator::<person>` rather than as an agent.
        #[serde(default, skip_serializing_if = "is_false")]
        as_person: bool,
    },
    CatchUp {
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    Join {
        session: SessionSelector,
        committee: CommitteeId,
    },
    /// `senate join` on a committee the server has no event of yet: open
    /// it there with one note from the person, so `spawn` (which never
    /// creates a committee) can start sessions on it. When `private` is true,
    /// creates the committee atomically as private owned by the person.
    OpenCommittee {
        committee: CommitteeId,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        private: bool,
    },
    /// The Speaker's office opens a new committee for a project and starts
    /// its chair there (the `open_committee` tool). Only a session working
    /// the Speaker's desk. A committee that exists is refused, unless this
    /// office opened it and its chair has not been started yet: the retry
    /// of a launch that failed. A chair once appointed is never replaced.
    DeskOpenCommittee {
        session: SessionSelector,
        committee: CommitteeId,
        cwd: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runtime: Option<HostedRuntime>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<SpawnProfile>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alias: Option<SenatorName>,
        /// The chair's one-line duty on the new committee, set once seated.
        /// A Senate that requires one ([`senate_core::SeatDutyPolicy`])
        /// opens nothing without it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duty: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        /// The chair's model, effort and speed; over the profile's.
        #[serde(flatten)]
        model: HostedModel,
    },
    /// Archive or unarchive a committee (`senate committees archive`): the
    /// Speaker in person; refused from inside a coding session's process
    /// tree, and while a hosted session on it runs here.
    ArchiveCommittee {
        committee: CommitteeId,
        archived: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// Read a committee's visibility (public vs private, owner, members).
    CommitteeVisibility {
        committee: CommitteeId,
    },
    /// Change a committee's visibility or private member allowlist.
    /// Tightening (`MakePrivate`, `RemoveMember`) is `Operator`-level;
    /// widening (`MakePublic`, `AddMember`) is `Presence`-level (Touch ID / Face ID).
    SetCommitteeVisibility {
        committee: CommitteeId,
        action: CommitteeVisibilityOp,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// Read a committee's effective seat admission & duplicate-duty policy.
    CommitteeSeatPolicy {
        committee: CommitteeId,
    },
    /// Set or clear (`policy: None`) a committee's runtime seat policy override.
    SetCommitteeSeatPolicy {
        committee: CommitteeId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy: Option<senate_core::CommitteeSeatPolicy>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// The archived committees (`senate committees --archived`, the app's
    /// Show archived).
    ArchivedCommittees,
    /// Make the terminal attached to a hosted session ring and flash its
    /// title (`senate session find`).
    FindSession {
        senator: AliasName,
    },
    /// The machine's default secretary, changing nothing (`senate setup
    /// doctor`, the app).
    DefaultSecretary,
    /// Make the machine's default secretary run: start, resume or restore
    /// it ([`DefaultSecretary`]). The person's own request only: refused
    /// from inside a coding session's process tree.
    EnsureSecretary,
    /// Separate operation so an older daemon cannot silently ignore the name.
    /// The committees and their current rosters.
    Roster,
    /// Set a committee alias for a senator the person runs.
    SetAlias {
        senator: AliasName,
        alias: SenatorName,
        committee: Option<CommitteeId>,
    },
    /// The Senate's aliases ([`KnownAliases`](senate_core::alias::KnownAliases)).
    Aliases,
    /// Remove `alias` while it stands for `primary`: from `committee`, or
    /// (an older server's Senate-wide alias) wherever it is.
    RemoveAlias {
        primary: SenatorName,
        alias: SenatorName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
    },
    /// Read one recorded event and the local bridge's delivery observations.
    Receipt {
        committee: CommitteeId,
        seq: Seq,
    },
    SetCommitteeSeat {
        committee: CommitteeId,
        #[serde(flatten)]
        request: senate_core::api::SetCommitteeSeat,
    },
    JoinAs {
        session: SessionSelector,
        committee: CommitteeId,
        senator: SenatorName,
    },
    /// Capability map in the Senate selected by the caller.
    Directory {
        #[serde(default)]
        session: SessionSelector,
        query: Option<String>,
        committee: Option<CommitteeId>,
    },
    /// Read across open committees without changing the caller's binding.
    FederationMemory {
        #[serde(default)]
        session: SessionSelector,
        query: String,
        limit: Option<usize>,
        #[serde(default)]
        all: bool,
        committees: Option<Vec<CommitteeId>>,
    },
    /// What the committee knows: its memory points matching `query`
    /// (empty: the newest), only those in force unless `all`.
    Memory {
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        query: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
        #[serde(default, skip_serializing_if = "is_false")]
        all: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
    },
    /// The parent committee's context, read-only: the effective brief of
    /// this session's committee in the Senate above, or a search of its
    /// memory ([`crate::parent`]). It names no committee: the session's own
    /// is the only one read.
    ParentContext {
        session: SessionSelector,
        #[serde(flatten)]
        ask: crate::parent::Ask,
    },
    /// The person corrects (`text` set) or deletes memory points, in their
    /// own name.
    MemoryEdit {
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
        targets: Vec<Seq>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    Search {
        session: SessionSelector,
        query: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
    },
    Post {
        session: SessionSelector,
        body: String,
        /// A decision proposal rather than a plain note.
        #[serde(default, skip_serializing_if = "is_false")]
        proposal: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
        /// Without a session: which of this bridge's agents posts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<Name>,
        /// The note's event id; a retry resends the same one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// Set a seat's duty on a committee ([`senate_core::duty`]): by
    /// default the session's own; `senator` names another seat (the
    /// committee's chair, or its owner with `as_person`). An empty `duty`
    /// clears it.
    Duty {
        session: SessionSelector,
        duty: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        senator: Option<SenatorName>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
        /// As the person rather than the session's agent.
        #[serde(default, skip_serializing_if = "is_false")]
        as_person: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    Brief {
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
    },
    Bound {
        session: SessionSelector,
    },
    /// The agent reports on a task thread (MCP `status`). The daemon sets
    /// `session` to the calling session, and the thread's owner to it and
    /// its agent.
    Task {
        session: SessionSelector,
        thread: Seq,
        status: StatusPayload,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
        /// Without a session: which of this bridge's agents reports.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<Name>,
        /// Report as `senator::<person>` (e.g. a person closing the thread).
        #[serde(default, skip_serializing_if = "is_false")]
        as_person: bool,
    },
    /// The execution seat reports on a batch dispatch it was handed (MCP
    /// `status` with `batch_receipt`): a status in the dispatch's thread
    /// carrying its typed [`senate_core::BatchReceipt`], whose dispatch id,
    /// plan, batch and action the daemon fills in from the root. Only the
    /// dispatch's own execution seat makes one.
    BatchReceipt {
        session: SessionSelector,
        thread: Seq,
        status: StatusPayload,
        receipt: BatchReceiptInput,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// The execution seat reports on an action dispatch it was handed (MCP
    /// `status` with `action_receipt`): a status in the dispatch's thread
    /// carrying its typed [`senate_core::ActionReceipt`], whose dispatch id
    /// and action the daemon fills in from the root, written with the
    /// receipt's derived id so a retry is stored once. Only the dispatch's
    /// one addressee makes one.
    ActionReceipt {
        session: SessionSelector,
        thread: Seq,
        status: StatusPayload,
        receipt: ActionReceiptInput,
    },
    /// The agent hands a received request to a person (MCP `escalate`);
    /// `to` (a person's handle) defaults to this bridge's own person.
    Escalate {
        session: SessionSelector,
        thread: Seq,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<Name>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// The developer takes a thread over (`/senate take`), as
    /// `senator::<person>`.
    /// Change a thread in the committee log with server-verified authority.
    ThreadMutate {
        #[serde(default)]
        session: SessionSelector,
        committee: CommitteeId,
        thread: Seq,
        id: EventId,
        operation: senate_core::api::ThreadOperation,
    },
    Take {
        session: SessionSelector,
        thread: Seq,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
    },
    /// The person speaks (`senate ask`, `tell`, `request`, `reply`): a
    /// `question`, `note` or `request` written as `senator::<person>`.
    Say {
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
        kind: SayKind,
        /// Empty with `thread`: whoever took part in the thread.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        to: Vec<Address>,
        /// A qualified name instead of `to`: a seat on another committee
        /// (or Senate). The daemon resolves it, nearest first, and the
        /// person's message is delivered there directly.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<senate_core::Locator>,
        body: String,
        /// Any seq of the thread to speak in; the event goes in its root's
        /// thread.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<Seq>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// `senate chat send`: a simulated chat message
    /// ([`senate_core::chat_sim`]), from the person, or refused when the
    /// command runs in a coding session (the daemon names that session's
    /// agent as the caller, and the server refuses agents).
    ChatSend {
        #[serde(default)]
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
        /// Its `by` is the daemon's to fill in.
        request: senate_core::chat_sim::SimulateChat,
    },
    /// `senate chat thread`: a simulated conversation by any of its refs.
    ChatThread {
        #[serde(default)]
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
        message_ref: String,
    },
    /// The events of one thread, root first.
    Thread {
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
        /// Any seq in the thread.
        thread: Seq,
        /// The person is reading it (`senate thread`): they have seen it
        /// up to its last event.
        #[serde(default, skip_serializing_if = "is_false")]
        mark_seen: bool,
    },
    /// The person has seen these threads up to these seqs (`senate inbox
    /// --mark-read`, the app). Marks only move up; read state is this
    /// machine's, and nothing is appended to the log.
    Seen {
        committee: CommitteeId,
        marks: Vec<ThreadSeen>,
    },
    /// Open task threads that wait on this agent or this person (`/senate
    /// inbox`). Without a session, those of `agent` when given, else of
    /// every agent this bridge holds a stream for on the committee.
    Inbox {
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<Name>,
        /// Also list settled threads (see [`senate_core::ThreadSummary::waits`]).
        #[serde(default, skip_serializing_if = "is_false")]
        all: bool,
    },
    /// Find the live session whose verified process contains the local socket peer.
    CallerSession,
    /// Check the operator before a CLI-side host configuration change.
    VerifyHostOperator,
    /// What Senate version runs, what is known of newer releases, and the
    /// `[update]` policy in force ([`UpdateStatusReply`]). A read.
    UpdateStatus,
    /// Install a Senate release on this machine now, or on `machines` of
    /// its control plane: the person's own act (Touch ID, or their own
    /// terminal), never an agent's, never over SSH. Only a semver string
    /// crosses the wire: no URL, hash, path or binary.
    UpdateApply {
        /// A version to install; the latest release when `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
        /// Restart the daemon onto it once idle.
        #[serde(default)]
        restart: bool,
        /// Compute nodes to update after this machine (control plane).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        machines: Vec<String>,
    },
    /// A local person confirms the `[update]` policy in `senate.toml`, so
    /// it is in force above what they confirmed before
    /// ([`crate::update::policy`]). The person's own act, like
    /// `update_apply`.
    UpdatePolicyConfirm {
        /// The policy the person was shown: refused if the file says
        /// something else now.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<crate::update::UpdateConfig>,
    },
    /// Inspect an identified session after verifying the calling process.
    Whoami {
        session: SessionSelector,
    },
    /// What awaits the Speaker of the Senate the session presides over.
    DeskSessionItem {
        session: SessionSelector,
        committee: CommitteeId,
        seq: Seq,
    },
    /// Answer or close as the verified desk worker.
    DeskRespond {
        session: SessionSelector,
        committee: CommitteeId,
        seq: Seq,
        item_id: EventId,
        id: EventId,
        response: DeskResponse,
    },
    DeskItem {
        committee: CommitteeId,
        seq: Seq,
    },
    DeskDecide {
        committee: CommitteeId,
        seq: Seq,
        item_id: EventId,
        id: EventId,
        decision: DeskDecision,
    },
    /// The person grants a batch plan ([`senate_core::BatchPlan`],
    /// `senate batch grant`) as a note in `thread`, in their own name: the
    /// note's id `id` is the plan's id. Speaker-level: only on the person's
    /// own confirmation (Touch ID or the Senate app), never from an agent's
    /// process tree; the server checks the plan again.
    BatchGrant {
        committee: CommitteeId,
        thread: Seq,
        repo: String,
        base_sha: String,
        caller: SenatorName,
        seat: SenatorName,
        batches: Vec<String>,
        actions: Vec<senate_core::BatchAction>,
        expires_at: DateTime<Utc>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evaluation: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        /// The plan's id and its note's; a retry resends the same one.
        id: EventId,
    },
    /// The person revokes a batch plan (`senate batch revoke`) in its
    /// thread, in their own name. It only takes authority away, so the
    /// operator's terminal proof is enough; never from an agent's process
    /// tree.
    BatchRevoke {
        committee: CommitteeId,
        thread: Seq,
        plan: EventId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// The revocation's event id; a retry resends the same one.
        id: EventId,
    },
    /// The person grants a collaborator permission to send `Kind::Request`
    /// directly to one of the person's primary agent seats
    /// (`senate seat grant`). Speaker-level: requires the person's own local
    /// confirmation (Touch ID or the Senate app), never from an agent's
    /// process tree, never behind SSH, never from a paired remote device.
    SeatGrant {
        committee: CommitteeId,
        /// Primary `SenatorName` of the target agent seat (never an alias).
        target_seat: SenatorName,
        grantee: Name,
        #[serde(default, skip_serializing_if = "is_false")]
        include_their_agents: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<DateTime<Utc>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        /// The grant note's event id (the `grant_id`); a retry resends the same one.
        id: EventId,
    },
    /// The person revokes a seat grant (`senate seat revoke`) in their own
    /// name. Local operator only: never from an agent's process tree, never
    /// behind SSH, never from a paired remote device.
    SeatGrantRevoke {
        committee: CommitteeId,
        grant_id: EventId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// The revocation note's event id; a retry resends the same one.
        id: EventId,
    },
    /// List active, expired and revoked seat grants on a committee
    /// (`senate seat grants`).
    SeatGrants {
        committee: CommitteeId,
    },
    /// The person records a decision on a committee, in their own name
    /// (`senator::<person>`): a `decision` event, in `thread` when given.
    /// Agents only propose decisions; the daemon refuses this from an
    /// agent's process tree and the server refuses a decision from an agent.
    RecordDecision {
        committee: CommitteeId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<Seq>,
        summary: String,
        /// The decision's event id; a retry resends the same one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// Forward and authorize several exact desk requests on one
    /// confirmation by the person. Each item keeps its own id, seal and
    /// destination check, and comes back with its own result.
    DeskApproveBatch {
        items: Vec<DeskBatchItem>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    Docket {
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
    },
    /// Relay an item awaiting the Speaker to one agent.
    Route {
        session: SessionSelector,
        committee: CommitteeId,
        seq: Seq,
        to: SenatorName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_committee: Option<CommitteeId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// Answer a question to an away agent on its behalf, or one for a
    /// child Senate that is offline on the child's.
    Cover {
        session: SessionSelector,
        committee: CommitteeId,
        thread: Seq,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<SenatorName>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// Tell the one who asked a child Senate that is offline that the
    /// question is held for it.
    Hold {
        session: SessionSelector,
        committee: CommitteeId,
        seq: Seq,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// Put an item awaiting the Speaker to the person.
    Refer {
        session: SessionSelector,
        committee: CommitteeId,
        seq: Seq,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// The Speaker's office gives a senator an alias on a committee (the
    /// `speaker_alias` tool). The agent keeps its owner.
    SpeakerAlias {
        session: SessionSelector,
        committee: CommitteeId,
        /// The senator: its primary id, or an alias it has there.
        senator: SenatorName,
        alias: SenatorName,
    },
    /// The Speaker's office removes a senator's seat on a committee (the
    /// `speaker_unseat` tool), at the person's explicit request.
    SpeakerUnseat {
        session: SessionSelector,
        committee: CommitteeId,
        /// The senator: its primary id, or an alias it has there.
        senator: SenatorName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// Pass a desk item meant for another committee on to that seat.
    Forward {
        session: SessionSelector,
        committee: CommitteeId,
        seq: Seq,
        /// Authorize direct execution by the receiving committee (`meta::EXECUTION_AUTH`).
        #[serde(default, skip_serializing_if = "is_false")]
        authorize: bool,
        /// Optional short note summarizing the authorized execution scope.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// Authorize execution of a request already forwarded to another
    /// committee, in its existing thread there, without delivering it
    /// again. `committee` and `seq` name the forwarded root, or the asker's
    /// item it was forwarded from. From a session (the `speaker_authorize`
    /// tool), a desk secretary's: under its active execution proxy, or else
    /// on the person's one-shot confirmation. Without one, the person's own
    /// (`senate desk authorize`), always confirmed in person. The grant's
    /// id is derived from the root, so a retry adds nothing.
    Authorize {
        #[serde(default)]
        session: SessionSelector,
        committee: CommitteeId,
        seq: Seq,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Send a desk item back to its sender with the reason.
    Refuse {
        session: SessionSelector,
        committee: CommitteeId,
        seq: Seq,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// Make `senator` the chair of `committee` (default: the session's).
    /// With a session, for the Speaker's office; without one, as the person.
    SetChair {
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
        senator: SenatorName,
    },
    /// What awaits the chair of the session's committee.
    ChairDocket {
        session: SessionSelector,
    },
    /// The chair ledger of the session's committee, for its chair only
    /// ([`crate::chair_ledger`]).
    ChairLedger {
        session: SessionSelector,
    },
    /// The chair routes an item to one member.
    ChairRoute {
        session: SessionSelector,
        seq: Seq,
        to: SenatorName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// The chair answers for an absent member from its own checkpoint.
    ChairCover {
        session: SessionSelector,
        thread: Seq,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<SenatorName>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// A secretary answers for the agent it is the secretary of, which is
    /// away, from that agent's own checkpoint and notes: a question only,
    /// in the agent's name (`on_behalf_of`), signed by the secretary.
    SecretaryCover {
        session: SessionSelector,
        thread: Seq,
        body: String,
        /// Which agent it answers for, when the question went to several.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<SenatorName>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// The chair puts an item one step up: to the Speaker's desk.
    ChairEscalate {
        session: SessionSelector,
        seq: Seq,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// An agent writes: to addresses on its committee, or to a qualified
    /// name (`at`).
    Send {
        session: SessionSelector,
        kind: SayKind,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        to: Vec<Address>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<senate_core::Locator>,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refs: Option<Refs>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// List, add, remove, or grant/revoke execution proxy for a senator's secretaries.
    Secretaries {
        session: SessionSelector,
        action: SecretaryOp,
        /// Whose: default the session's agent, or without a session the
        /// person.
        #[serde(default, rename = "for", skip_serializing_if = "Option::is_none")]
        for_: Option<SenatorName>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        secretary: Option<SenatorName>,
        /// Optional expiry timestamp when `action == SecretaryOp::GrantProxy`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<DateTime<Utc>>,
    },
    /// Enable or disable the local `[desk].unsafe_ignore_execution_auth` opt-in
    /// bypass (`Request::SetUnsafeMode`). Enabling requires `app_confirmation`
    /// (Touch ID / confirmed app call).
    SetUnsafeMode {
        enabled: bool,
    },
    /// `senate session review-mode set|clear`: set or remove a review mode in the
    /// person's `senate.toml` ([`crate::review_mode`]): the machine's
    /// default, one runtime's, or one profile's. Served to the person's own
    /// terminal or app only, never to a session: an agent does not choose
    /// how freely hosted sessions run.
    SetReviewMode {
        #[serde(flatten)]
        scope: crate::review_mode::ReviewScope,
        /// `None` removes the key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<crate::review_mode::ReviewMode>,
    },
    /// The person's appointment of a specific registered native session.
    SetSecretarySession {
        #[serde(default)]
        target_session: Option<String>,
        #[serde(default)]
        senator: Option<SenatorName>,
        #[serde(default)]
        principal: Option<SenatorName>,
        appointed: bool,
    },
    /// The Speaker's desk workers (its secretaries, in order), from the
    /// person's command line: read, or with `set` replaced in order. Not
    /// the secretary team ([`Request::SetSecretarySession`]).
    Desk {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        set: Option<Vec<SenatorName>>,
    },
    /// Explicit team work as this session, or as the person without a selector.
    SecretaryWork {
        session: SessionSelector,
        #[serde(default)]
        principal: Option<SenatorName>,
        operation: senate_core::secretary_work::SecretaryWorkOp,
    },
    /// Codex approval requests waiting for an answer.
    Approvals,
    /// Answer a Codex approval request; the first answer wins.
    Approve {
        id: String,
        decision: Decision,
    },
    /// Answer the permission prompt waiting in a Senate-hosted session's
    /// terminal, as the person would there ([`ApproveSessionReply`]):
    /// Codex through its app-server, Claude Code by the host typing the
    /// chosen option of its permission dialog. The daemon refuses it from
    /// inside a coding session's process tree (see
    /// `daemon::approval_guard`).
    ApproveSession {
        senator: AliasName,
        /// `allow` (once), `allow_for_session` (always) or `deny`.
        decision: Decision,
    },
    /// Stream [`WatchEvent`]s on this connection until it closes. `app`:
    /// the client shows notifications itself (the desktop app), so the
    /// daemon posts no desktop notification while it is connected.
    Watch {
        #[serde(default, skip_serializing_if = "is_false")]
        app: bool,
    },
    /// Leave a checkpoint of the session's worktree (MCP `checkpoint`,
    /// `/senate handoff`).
    Checkpoint {
        session: SessionSelector,
        /// One line for the event's body.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        /// New contents of `.senate/PROGRESS.md`; `None` keeps the file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progress: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decisions: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        open: Option<String>,
        /// Push the branch first (`git push origin HEAD:<branch>`).
        #[serde(default, skip_serializing_if = "is_false")]
        push: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    // ---- governance (proposals, agendas, standing orders) ----------------
    /// A committee's proposals (`state`: open by default), newest first:
    /// [`ProposalsPage`](senate_core::api::ProposalsPage).
    Proposals {
        #[serde(default)]
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
        #[serde(default)]
        state: senate_core::api::ProposalStateFilter,
    },
    /// One proposal whole, its current revision included:
    /// [`ProposalDetail`](senate_core::api::ProposalDetail).
    ProposalGet {
        #[serde(default)]
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
        root_seq: Seq,
    },
    /// Open a v1 proposal (`thread` absent) or revise an open one
    /// (`thread`: its root seq): a `note` carrying `meta.proposal` =
    /// `payload`, its `body` the long-form Markdown. A session running a
    /// standing order's run has `origin_order` and `origin_order_rev`
    /// filled in from its run. [`Posted`].
    ProposalSubmit {
        #[serde(default)]
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<Seq>,
        payload: senate_core::ProposalPayload,
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<EventId>,
    },
    /// The person approves or rejects the revision they read
    /// (`expected_revision`). Person-only, never a session's:
    /// [`ResolveProposalResponse`](senate_core::api::ResolveProposalResponse).
    ProposalResolve {
        committee: CommitteeId,
        root_seq: Seq,
        action: senate_core::api::ProposalAction,
        expected_revision: EventId,
    },
    /// A committee's agendas: [`AgendasPage`](senate_core::api::AgendasPage).
    Agendas {
        #[serde(default)]
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
    },
    /// The person sets an agenda directly (who governs the committee):
    /// [`AgendaRecord`](senate_core::AgendaRecord).
    AgendaPut {
        committee: CommitteeId,
        name: Name,
        title: String,
        #[serde(default)]
        state: senate_core::AgendaState,
        #[serde(default)]
        body: String,
    },
    /// A committee's standing orders and how each runs:
    /// [`OrdersPage`](senate_core::api::OrdersPage).
    Orders {
        #[serde(default)]
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
    },
    /// One order's pending intake matters:
    /// [`PendingMattersPage`](senate_core::api::PendingMattersPage).
    OrderMatters {
        #[serde(default)]
        session: SessionSelector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
        order: Name,
    },
    /// Report how a standing order's run ended: the calling session's own
    /// run (a confined worktree run), or with `run` (the run's dispatch
    /// seq) an advisory run its committee's chair handled.
    /// [`CompleteOrderRunResponse`](senate_core::api::CompleteOrderRunResponse).
    OrderRunComplete {
        #[serde(default)]
        session: SessionSelector,
        outcome: senate_core::OrderRunOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proposal_seq: Option<Seq>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        handled_matters: Vec<String>,
        /// An advisory run's dispatch seq; absent for the session's own run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run: Option<Seq>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committee: Option<CommitteeId>,
    },
    /// The person's Run-Now (`matters`: these pending matters; empty, as
    /// many as the batch takes): [`RunOrderResponse`](senate_core::api::RunOrderResponse).
    OrderRunNow {
        committee: CommitteeId,
        name: Name,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        matters: Vec<String>,
    },
    /// The person pauses, resumes or revokes a standing order:
    /// [`StandingOrderRecord`](senate_core::StandingOrderRecord).
    OrderStatePut {
        committee: CommitteeId,
        name: Name,
        change: senate_core::api::OrderStateChange,
    },
    /// The person dismisses one pending matter: `{}`.
    OrderMatterDelete {
        committee: CommitteeId,
        name: Name,
        matter: String,
    },
    /// The person issues, rotates, revokes or lists an order's intake
    /// tokens: [`OrderTokenResponse`](senate_core::api::OrderTokenResponse).
    OrderTokenManage {
        committee: CommitteeId,
        name: Name,
        admin: senate_core::api::OrderTokenAdmin,
    },
    Conference(ConferenceRequest),
    Joint(JointRequest),
}

impl Request {
    /// The request's `op`, as it is written on the wire.
    pub fn op(&self) -> String {
        serde_json::to_value(self)
            .ok()
            .and_then(|value| value.get("op")?.as_str().map(str::to_owned))
            .unwrap_or_default()
    }
}

/// Conference operations routed through [`Request::Conference`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum ConferenceRequest {
    Convene {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
        #[serde(flatten)]
        review: senate_core::conference::ConferenceReview,
        #[serde(default)]
        session: SessionSelector,
        topic: String,
        seats: Vec<senate_core::ConferenceSeatInput>,
        #[serde(default)]
        linked_threads: Vec<senate_core::LinkedThread>,
    },
    List {
        #[serde(default)]
        session: SessionSelector,
    },
    Get {
        #[serde(default)]
        session: SessionSelector,
        id: senate_core::ConferenceId,
    },
    Rsvp {
        #[serde(default)]
        session: SessionSelector,
        id: senate_core::ConferenceId,
        action: senate_core::ConferenceRsvpAction,
    },
    Start {
        #[serde(default)]
        session: SessionSelector,
        id: senate_core::ConferenceId,
    },
    Post {
        #[serde(default)]
        session: SessionSelector,
        id: senate_core::ConferenceId,
        body: String,
        #[serde(default)]
        to: Vec<Address>,
    },
    Signoff {
        #[serde(default)]
        session: SessionSelector,
        id: senate_core::ConferenceId,
        stance: senate_core::conference::Stance,
        target: Option<senate_core::Locator>,
        note: Option<String>,
    },
    Escalate {
        #[serde(default)]
        session: SessionSelector,
        id: senate_core::ConferenceId,
    },
    Adjourn {
        #[serde(flatten)]
        decision: senate_core::conference::DecisionOptions,
        #[serde(default)]
        session: SessionSelector,
        id: senate_core::ConferenceId,
        summary: String,
        #[serde(default)]
        decisions: Vec<String>,
        #[serde(default)]
        action_items: Vec<senate_core::ConferenceActionItem>,
    },
}

/// Joint-committee operations routed through [`Request::Joint`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum JointRequest {
    Open {
        mandate: senate_core::joint::JointMandate,
    },
    Dissolve {
        name: CommitteeId,
        /// How the mandate came out, for the roll-up each member keeps.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    List {
        #[serde(default)]
        session: SessionSelector,
    },
    Propose {
        session: SessionSelector,
        mandate: senate_core::joint::JointMandate,
        reason: String,
    },
}

/// How far the person has seen one thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSeen {
    /// The thread's root seq.
    pub thread: Seq,
    /// The highest seq of it they have seen.
    pub seen: Seq,
}

/// What a person says with `say`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SayKind {
    /// Asks for an answer.
    Question,
    /// Says something; no answer expected.
    Note,
    /// Asks the other side to do something.
    Request,
}

impl SayKind {
    pub fn event_kind(self) -> Kind {
        match self {
            Self::Question => Kind::Question,
            Self::Note => Kind::Note,
            Self::Request => Kind::Request,
        }
    }
}

/// What `secretaries` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretaryOp {
    List,
    Add,
    Remove,
    GrantProxy,
    RevokeProxy,
}

/// Reply to [`Request::SetReviewMode`]: the key written and what it now holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewModeReply {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<crate::review_mode::ReviewMode>,
}

/// Replies to [`Request::UpdateStatus`], [`Request::UpdateApply`] and
/// [`Request::UpdatePolicyConfirm`] (the latter an
/// [`crate::update::UpdatePolicyStatus`]).
pub use crate::update::{UpdateApplyReply, UpdatePolicyStatus, UpdateStatusReply};

/// Reply to [`Request::SetUnsafeMode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsafeModeReply {
    pub enabled: bool,
}

/// A senator's secretaries after `secretaries`, and every relation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretariesReply {
    /// Whose list was read or changed.
    pub senator: SenatorName,
    /// Its secretaries, in order.
    pub secretaries: Vec<SenatorName>,
    /// Active / configured execution proxy grants held by the Speaker's secretaries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub execution_proxies: Vec<senate_core::ExecutionProxyGrant>,
    /// Every secretary relation of the Senate.
    #[serde(default)]
    pub all: senate_core::api::Secretaries,
}

/// The Speaker's desk after `desk`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeskReply {
    /// The Speaker, a senator of this Senate.
    pub speaker: SenatorName,
    /// Its secretaries, in order: the desk workers set with `desk set`.
    pub secretaries: Vec<SenatorName>,
    /// Execution proxy grants issued by the Speaker to desk secretaries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub execution_proxies: Vec<senate_core::ExecutionProxyGrant>,
    /// Who works the desk as the server has it, in order: the Speaker
    /// itself first when it is an agent, then its secretaries (and the
    /// built-in session when it runs). The first present acts.
    pub desk: Vec<SenatorName>,
}

/// Where an agent's message went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joint: Option<senate_core::joint::JointProvenance>,
    #[serde(flatten)]
    pub posted: Posted,
    /// The qualified destination of a crossing, including direct chair discussions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intended: Option<senate_core::Locator>,
    /// The Speaker whose desk it was put to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<senate_core::SenatorId>,
    /// The Senate whose desk it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub senate: Option<senate_core::SenatePath>,
}

impl SendReply {
    /// Put to the Speaker's desk rather than delivered.
    pub fn on_the_desk(&self) -> bool {
        self.posted.to.contains(&Address::Speaker) && self.intended.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeskDecision {
    Forward,
    /// Forward across committees AND attach direct person execution authorization.
    ForwardAndAuthorize {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    Refuse {
        reason: String,
    },
    /// Answer it as the Speaker, in its thread, to whoever asked
    /// (Markdown). Takes it off the desk.
    Answer {
        body: String,
    },
    /// Close it as the Speaker with no answer: an archived status in its
    /// thread, with why when given. Takes it off the desk.
    Close {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

/// What a person may do with a desk item ([`DeskItemDetail::actions`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeskAction {
    Forward,
    ForwardAndAuthorize,
    Refuse,
    Answer,
    Close,
}

/// The session-scoped decisions available directly on a desk thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeskResponse {
    Answer { body: String },
    Close { reason: Option<String> },
}

impl From<DeskResponse> for DeskDecision {
    fn from(response: DeskResponse) -> Self {
        match response {
            DeskResponse::Answer { body } => Self::Answer { body },
            DeskResponse::Close { reason } => Self::Close { reason },
        }
    }
}

/// The most desk requests one batched confirmation covers.
pub const DESK_BATCH_MAX: usize = 20;

/// One exact desk request in a batched approval, sealed as `DeskDecide` is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeskBatchItem {
    pub committee: CommitteeId,
    pub seq: Seq,
    /// The request's event id as the person saw it.
    pub item_id: EventId,
    /// This decision's own id, so a retry is the same decision.
    pub id: EventId,
}

/// How each item of a batched approval came out, in the order given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeskBatchReply {
    pub results: Vec<DeskBatchResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeskBatchResult {
    pub committee: CommitteeId,
    pub seq: Seq,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<DeskOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// An outcome stored on the original request's audit event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeskOutcome {
    Delivered {
        destination: String,
        committee: CommitteeId,
        seq: Seq,
    },
    Refused {
        destination: String,
        committee: CommitteeId,
        #[serde(default)]
        seq: Seq,
    },
    /// Answered as the Speaker: the answer's seq.
    Answered { committee: CommitteeId, seq: Seq },
    /// Closed as the Speaker: the archived status's seq.
    Closed {
        committee: CommitteeId,
        seq: Seq,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeskItemDetail {
    pub item: Event,
    pub events: Vec<Event>,
    pub origin: Option<String>,
    pub destination: Option<String>,
    /// Why forwarding (the oldest decision) is not possible, as before;
    /// [`DeskItemDetail::actions`] says what is.
    pub blocked: Option<String>,
    /// Exactly what this person may do with the item now.
    #[serde(default)]
    pub actions: Vec<DeskAction>,
    /// When nobody here can act: on whom or what it waits, ready to show.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits_on: Option<String>,
}

/// A desk item passed on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Forwarded {
    /// The new root at the intended seat.
    #[serde(flatten)]
    pub posted: Posted,
    /// The note in the asker's thread.
    pub note: Posted,
    /// Where it went. Named apart from the flattened root's `to` (its
    /// recipients), which it would otherwise collide with.
    #[serde(rename = "forwarded_to")]
    pub to: senate_core::Locator,
    /// Execution authorization at forward time, for local requests only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_authorized: Option<bool>,
}

/// A forwarded request authorized in its existing thread ([`Request::Authorize`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authorized {
    /// The grant in the forwarded request's thread (`duplicate` when an
    /// earlier call already wrote it).
    #[serde(flatten)]
    pub posted: Posted,
    /// The forwarded root it authorizes, on `posted.committee`.
    pub root: Seq,
    /// `direct` or `secretary_proxy`.
    pub mode: String,
}

/// Where `escalate` handed a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "to", rename_all = "snake_case")]
pub enum EscalatedTo {
    /// A person (named, the chair, or the Speaker).
    Person { person: Name },
    /// The committee's chair, an agent.
    Chair { chair: SenatorName },
    /// The Speaker's desk.
    Desk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EscalateReply {
    #[serde(flatten)]
    pub posted: Posted,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub went: Option<EscalatedTo>,
}

/// What awaits the chair of one committee.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChairDocketReply {
    pub chair: SenatorName,
    pub page: senate_core::DocketPage,
    /// The latest checkpoint of every absent member an item names.
    #[serde(default)]
    pub checkpoints: Vec<senate_core::CheckpointRecord>,
}

/// The Speaker's office, the chairs and the child Senates, as `senate
/// status` shows them.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RolesReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub senate: Option<senate_core::SenatePath>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub office: Option<senate_core::Office>,
    /// The desk's workers with a live session on this machine.
    #[serde(default)]
    pub present: Vec<SenatorName>,
    /// Each committee's chair.
    #[serde(default)]
    pub chairs: Vec<senate_core::api::ChairInfo>,
    #[serde(default)]
    pub children: Vec<senate_core::api::ChildSenate>,
    /// The Senate above, when this machine's Senate is a child of it: its
    /// address, its path and whether the registration was taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uplink: Option<UplinkStatus>,
}

/// The machine's Senate registered as a child of the Senate above, as its
/// uplink last found it. `senated --machine` writes it to
/// [`UplinkStatus::FILE`] in the hosted Senate's directory on every
/// (re)connect; `senate status` reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UplinkStatus {
    /// The Senate above's address.
    pub url: String,
    /// The Senate above's path, when it answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<senate_core::SenatePath>,
    /// The name the machine's Senate registers under.
    pub name: Name,
    /// The Speaker it registers with.
    pub speaker: senate_core::SenatorId,
    pub registration: Registration,
    pub at: DateTime<Utc>,
}

/// Where a child Senate's registration with the Senate above stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Registration {
    /// Not tried yet.
    Pending,
    /// Taken: the Senate above lists it among its children.
    Registered,
    /// The Senate above refused it, and why.
    Refused { reason: String },
    /// The Senate above did not answer.
    Unreachable { error: String },
}

impl UplinkStatus {
    /// Its file in the hosted Senate's directory.
    pub const FILE: &'static str = "uplink.json";

    /// Write it to `dir` (best effort: status is informational).
    pub fn write(&self, dir: &Path) {
        let path = dir.join(Self::FILE);
        let text = serde_json::to_string_pretty(self).unwrap_or_default();
        if let Err(e) = std::fs::write(&path, text) {
            tracing::debug!("{}: {e}", path.display());
        }
    }

    /// Where the registration stands now.
    pub fn now(
        url: &str,
        parent: Option<senate_core::SenatePath>,
        name: Name,
        speaker: senate_core::SenatorId,
        registration: Registration,
    ) -> Self {
        Self {
            url: url.to_owned(),
            parent,
            name,
            speaker,
            registration,
            at: Utc::now(),
        }
    }

    /// What was last written to `dir`, if anything readable.
    pub fn read(dir: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(dir.join(Self::FILE)).ok()?;
        serde_json::from_str(&text).ok()
    }
}

/// One error in the built-in session's `secretary.toml` or
/// `<committee>.secretary.toml`, as `senate status` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretaryProblem {
    pub file: PathBuf,
    /// 1-based, when it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// In the machine's language.
    pub message: String,
}

/// The errors the built-in session's configuration files have now.
/// `senated --machine` rewrites [`SecretaryProblems::FILE`] in the hosted
/// Senate's directory when they change; `senate status` reads it, with the
/// daemon up or down.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretaryProblems {
    pub problems: Vec<SecretaryProblem>,
}

impl SecretaryProblems {
    /// Its file in the hosted Senate's directory.
    pub const FILE: &'static str = "secretary-problems.json";

    /// Write it to `dir` (best effort: status is informational); an empty
    /// one removes the file.
    pub fn write(&self, dir: &Path) {
        let path = dir.join(Self::FILE);
        let result = if self.problems.is_empty() {
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        } else {
            std::fs::write(
                &path,
                serde_json::to_string_pretty(self).unwrap_or_default(),
            )
        };
        if let Err(e) = result {
            tracing::debug!("{}: {e}", path.display());
        }
    }

    /// What was last written to `dir`: none when there is no file.
    pub fn read(dir: &Path) -> Self {
        std::fs::read_to_string(dir.join(Self::FILE))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }
}

/// One thread's events, root first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadReply {
    pub committee: CommitteeId,
    pub root: Seq,
    pub events: Vec<Event>,
}

/// A socket caller's verified live session, if it has one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerSession {
    pub session_id: String,
    pub senator: SenatorName,
    pub committee: Option<CommitteeId>,
}

impl CallerSession {
    pub fn selector(&self) -> SessionSelector {
        SessionSelector {
            session_id: Some(self.session_id.clone()),
            claude_pid: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionIdentity {
    #[serde(flatten)]
    pub caller: CallerSession,
    pub alias: Option<SenatorName>,
    pub duty: Option<String>,
    pub member: bool,
    pub chairs: Vec<CommitteeId>,
    pub desk: Option<DeskRole>,
    /// Whether the Senate asks its agents' seats for a duty
    /// ([`senate_core::SeatDutyPolicy`]); an older daemon says nothing,
    /// which reads as `off`.
    #[serde(default, skip_serializing_if = "senate_core::SeatDutyPolicy::is_off")]
    pub seat_duty_policy: senate_core::SeatDutyPolicy,
}

/// Reply to `whoami`: the session's verified identity plus its role-scoped
/// capabilities derived from [`crate::capabilities::CAPABILITIES`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhoamiReply {
    #[serde(flatten)]
    pub identity: SessionIdentity,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<crate::capabilities::CapabilitySummary>,
    /// How what is addressed to the seat reaches it, and what waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<SeatStatus>,
}

/// How messages reach a session's seat, for the person to see at a glance
/// (`senate join`, `whoami`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatStatus {
    /// It runs in a terminal Senate hosts.
    pub hosted: bool,
    /// What is routed to it is pushed in with no one at its terminal
    /// (hosted, or a runtime Senate pushes into directly). Else it takes
    /// messages only at its hooks or `catch_up`.
    pub auto_push: bool,
    /// Messages waiting for it: not yet pushed, or held for its next hook.
    pub unread: u32,
}

impl SeatStatus {
    /// `Status: <committee> · <seat> · auto-push (hosted) · <N> unread`.
    pub fn line(&self, committee: &CommitteeId, seat: &str, locale: Locale) -> String {
        let mode = match (self.hosted, self.auto_push, locale) {
            (true, _, Locale::Zh) => "自动推送（托管）",
            (true, _, Locale::En) => "auto-push (hosted)",
            (false, true, Locale::Zh) => "自动推送（非托管）",
            (false, true, Locale::En) => "auto-push (unmanaged)",
            (false, false, Locale::Zh) => "手动拉取（非托管）",
            (false, false, Locale::En) => "manual-pull (unmanaged)",
        };
        let n = self.unread;
        match locale {
            Locale::Zh => format!("状态：{committee} · {seat} · {mode} · {n} 条未读"),
            Locale::En => format!("Status: {committee} · {seat} · {mode} · {n} unread"),
        }
    }
}

pub async fn caller_session(socket: &Path) -> Result<Option<CallerSession>, ClientError> {
    request(
        socket,
        &Request::CallerSession,
        Duration::from_secs(1),
        Duration::from_secs(5),
    )
    .await
}

pub async fn caller_selector(socket: &Path) -> Result<SessionSelector, ClientError> {
    Ok(caller_session(socket)
        .await?
        .map(|caller| caller.selector())
        .unwrap_or_default())
}

/// How a session's agent works the Speaker's desk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeskRole {
    /// It is the Speaker (an agent Speaker).
    #[default]
    Speaker,
    /// It is one of the Speaker's secretaries.
    Secretary,
}

/// One Senate's docket on each of its committees.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SenateDocket {
    /// The Senate's name, as `/v1/me` gave it.
    #[serde(default)]
    pub senate: Option<Name>,
    pub pages: Vec<senate_core::DocketPage>,
    /// The latest checkpoint of every away agent an item names: what the
    /// Speaker covers from.
    #[serde(default)]
    pub checkpoints: Vec<senate_core::CheckpointRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocketReply {
    /// The presiding agent reading it; `None` for a person's read.
    #[serde(default)]
    pub speaker: Option<SenatorName>,
    pub senates: Vec<SenateDocket>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalsReply {
    /// Oldest first.
    pub approvals: Vec<Approval>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApproveReply {
    pub approval: Approval,
    pub decision: Decision,
}

/// A hosted session's permission prompt answered ([`Request::ApproveSession`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApproveSessionReply {
    pub senator: SenatorName,
    pub committee: CommitteeId,
    pub runtime: Runtime,
    /// What the prompt asked about, as the runtime said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    pub decision: Decision,
    /// The log note is queued after an uncertain append.
    #[serde(default, skip_serializing_if = "is_false")]
    pub audit_pending: bool,
}

/// One line of a `watch` stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum WatchEvent {
    /// The daemon's state: first, then after every sweep (30 s).
    Status(Box<StatusReply>),
    /// A Codex approval is waiting.
    ApprovalRequested(Box<Approval>),
    /// It is answered (`by`: `bridge`, `elsewhere` — the TUI —, or `gone`).
    ApprovalResolved {
        id: String,
        session_id: String,
        by: ResolvedBy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<Decision>,
    },
    /// An event arrived that may change an inbox (a question, request,
    /// answer or status): read the inbox again.
    Inbox {
        /// The agent whose stream carried it.
        agent: SenatorName,
        committee: CommitteeId,
        seq: Seq,
        kind: Kind,
    },
    /// An event arrived that is news for the person: addressed to them
    /// (an answer, a note, a question) or an escalation to them. What
    /// `senate inbox --follow` prints. Each event is announced once, whichever
    /// agent's stream carried it.
    ForPerson {
        /// The event itself.
        news: Box<Event>,
        /// An escalation (a `status`): `text` is its reason.
        escalated: bool,
        /// The body, or an escalation's reason.
        text: String,
        /// Sponsored commission lifecycle signal (`Blocked` or `Completed`), if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<senate_core::CommissionSignalKind>,
    },
    /// The Speaker's office or a committee's chair is another one now, as
    /// this side knows them: what a session may do (`presides`, and so the
    /// tools it is given) may have changed with it. Ask again.
    Roles,
    /// This machine's hosted sessions changed: a host started or ended, or a
    /// permission prompt opened or closed in one. Read `sessions` again.
    Sessions,
    /// A cross-committee conference was convened, updated, or adjourned.
    ConferencesChanged,
    /// The watcher fell behind and missed `missed` events: read everything
    /// again.
    Lagged { missed: u64 },
}

/// What a `checkpoint` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointReply {
    pub posted: Posted,
    pub branch: String,
    pub commit: String,
    /// The branch's remote upstream contains the commit.
    pub pushed: bool,
    /// Files this call wrote.
    #[serde(default)]
    pub written: Vec<String>,
    /// Files present in the checkpoint.
    #[serde(default)]
    pub files: Vec<String>,
    /// Some file was cut to fit the cap.
    #[serde(default)]
    pub truncated: bool,
    /// `git push`'s summary, when asked to push and it worked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_output: Option<String>,
    /// Why the push was refused or failed; the checkpoint was written anyway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InboxReply {
    pub committee: CommitteeId,
    /// The agents whose inbox this is: the calling session's one.
    pub agents: Vec<SenatorName>,
    pub person: Name,
    /// Not archived, addressed to one of `agents` or escalated to `person`,
    /// longest in their state first. Without `all` only those that wait on
    /// someone ([`ThreadSummary::waits`]); with it settled ones too.
    pub threads: Vec<ThreadSummary>,
    /// Settled threads left out of `threads` (always 0 with `all`).
    #[serde(default)]
    pub settled: usize,
    /// How far the person has seen each thread of the committee they have
    /// seen any of (a thread not listed: nothing yet). The input of
    /// [`ThreadSummary::waits_on_person`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seen: Vec<ThreadSeen>,
    /// What `agents` sent to a seat on another committee that still lies
    /// on the Speaker's desk, oldest first. An agent's inbox only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub at_desk: Vec<DeskParked>,
}

/// A message an agent sent to a seat on another committee, put to the
/// Speaker's desk by the boundary rule and still there: not forwarded,
/// answered or sent back. The sender's inbox shows it with how long it has
/// lain, so it is not taken for lost and sent again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeskParked {
    /// Its seq on the sender's committee: the thread the answer comes in.
    pub seq: Seq,
    pub kind: Kind,
    /// The seat it is meant for.
    pub intended: senate_core::Locator,
    /// When it was put to the desk.
    pub since: DateTime<Utc>,
    /// Its first line.
    pub title: String,
}

impl InboxReply {
    /// The highest seq of `root` the person has seen.
    pub fn seen_of(&self, root: Seq) -> Seq {
        self.seen
            .iter()
            .find(|m| m.thread == root)
            .map_or(Seq::ZERO, |m| m.seen)
    }

    /// Whether `thread` waits on the person, and why: the person's rule
    /// ([`ThreadSummary::waits_on_person`]) with what they have seen.
    pub fn waits_on_person<'a>(
        &self,
        thread: &'a ThreadSummary,
    ) -> Option<senate_core::PersonWait<'a>> {
        thread.waits_on_person(&self.person, self.seen_of(thread.root))
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pong {
    pub protocol: u32,
    pub pid: u32,
    pub person: Name,
    pub locale: Locale,
    pub version: String,
    /// Whether the daemon was built with the `self-built` feature.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub self_built: bool,
}

/// Only the verified native launch can arm this gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgyBootstrap {
    Hold,
    /// Finish a restored host's automatic wake before generation.
    TerminateWake,
    /// Human input proceeds. Senate work awaits an independent turn.
    Warming,
    Terminate,
    FirstTurn,
}

/// What a hook is answered with for a session Senate serves. The hook of
/// any other session (not hosted, never joined, and no `[hooks]
/// auto_register_unmanaged`) gets `null`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_bootstrap: Option<AgyBootstrap>,
    pub session: Session,
    /// Text for `hookSpecificOutput.additionalContext`, if any.
    #[serde(default)]
    pub context: Option<String>,
    /// Queue items this reply hands over.
    pub delivered: usize,
}

/// Something the sender of a message should know about one of its
/// recipients, said in the receipt: the message was recorded all the same.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecipientNote {
    /// The recipient: a seat here, or a qualified one on another committee.
    pub who: senate_core::Locator,
    /// It has no session open: the message waits until one opens.
    #[serde(default, skip_serializing_if = "is_false")]
    pub away: bool,
    /// When the server last heard from it, if it is away and ever was here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<DateTime<Utc>>,
    /// Away because it was paused: it is expected back.
    #[serde(default, skip_serializing_if = "is_false")]
    pub paused: bool,
    /// The thread was opened with a committee's chair, and `who` (the chair
    /// then, whom the thread stays with) no longer is: who chairs it now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chair_now: Option<SenatorName>,
}

/// What a runner says of its run on a batch dispatch; the rest of the
/// [`senate_core::BatchReceipt`] comes from the dispatch itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchReceiptInput {
    pub phase: senate_core::BatchReceiptPhase,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_ref: Option<String>,
}

/// What a seat says of its work on an action dispatch; the rest of the
/// [`senate_core::ActionReceipt`] comes from the dispatch itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionReceiptInput {
    pub phase: senate_core::BatchReceiptPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The typed receipt a status carries, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskReceipt {
    Batch(BatchReceiptInput),
    Action(ActionReceiptInput),
}

/// An event the daemon appended on the agent's behalf.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Posted {
    pub committee: CommitteeId,
    pub seq: Seq,
    pub to: Vec<Address>,
    #[serde(default)]
    pub thread: Option<Seq>,
    pub duplicate: bool,
    /// The seat on another committee it went to (a reply in a
    /// cross-committee discussion): the receipt stored here names no local
    /// recipient, so `to` is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intended: Option<senate_core::Locator>,
    /// Recipients who will not read it soon, or are no longer who the
    /// sender takes them for; empty when there is nothing to say.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<RecipientNote>,
    /// The person spoke in a thread and an escalation to them is still in
    /// force that they had not been shown when they spoke (the two crossed):
    /// its seq. Only on `say` and a person's `answer`; the reply left it
    /// new in their inbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unseen_escalation: Option<Seq>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatchUpReply {
    pub committee: CommitteeId,
    /// The agent that caught up: `senator::<agent>`.
    pub me: Address,
    /// The Senate's people: every other senator is an agent.
    #[serde(default)]
    pub people: senate_core::People,
    /// What those people are called where it is not their handle
    /// ([`crate::format::Reader::person_names`]).
    #[serde(default, skip_serializing_if = "senate_core::PersonNames::is_empty")]
    pub person_names: senate_core::PersonNames,
    /// The agents run by the same person as `me`.
    #[serde(default)]
    pub own: Vec<SenatorName>,
    /// The committee's chair, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chair: Option<SenatorName>,
    /// The person `me` runs under: what they write is the user's own word
    /// ([`crate::format::Reader::user`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<SenatorName>,
    /// Directed first, then the rest, each group in seq order.
    pub items: Vec<CatchUpItem>,
    /// More events remain after this page.
    pub has_more: bool,
    /// The `read` cursor before and after this call.
    pub read_before: Seq,
    pub read: Seq,
    /// Some directed item here was in flight when the daemon last stopped
    /// and had not been recorded delivered: the agent may have seen it
    /// ([`crate::format::redelivered_note`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redelivered: bool,
    /// Local explicit opt-in receiver bypass for cross-committee execution auth.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unsafe_ignore_execution_auth: bool,
}

impl CatchUpReply {
    /// How `me` reads these events ([`crate::format::Reader`]).
    pub fn reader(&self) -> crate::format::Reader {
        let reader = crate::format::Reader::new(
            self.me.clone(),
            self.people.clone(),
            self.own.iter().cloned().collect(),
        )
        .with_person_names(self.person_names.clone());
        let reader = match &self.user {
            Some(user) => reader.with_user(user.clone()),
            None => reader,
        };
        let reader = reader.with_unsafe_ignore_execution_auth(self.unsafe_ignore_execution_auth);
        match &self.chair {
            Some(chair) => reader.with_chair(self.committee.clone(), chair.clone()),
            None => reader,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalDelivery {
    pub agent: SenatorName,
    pub state: crate::state::ItemStatus,
    pub via: Option<String>,
    /// How far it has got towards the agent; `None` from a daemon before
    /// the delivery check, and for an item that was withdrawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach: Option<crate::state::Reach>,
    /// Since when it has been there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<DateTime<Utc>>,
    /// The sender and the chair were told it is not getting through.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stuck: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventReceipt {
    pub committee: CommitteeId,
    pub seq: Seq,
    pub id: EventId,
    pub thread: Seq,
    pub kind: Kind,
    pub from: Address,
    pub to: Vec<Address>,
    pub local_deliveries: Vec<LocalDelivery>,
}

impl EventReceipt {
    pub fn render(&self, locale: Locale) -> String {
        let mut lines = vec![match locale {
            Locale::Zh => format!(
                "{} 已记录 {}，seq {}，thread {}。",
                self.committee, self.kind, self.seq, self.thread
            ),
            Locale::En => format!(
                "{} recorded {} at seq {} in thread {}.",
                self.committee, self.kind, self.seq, self.thread
            ),
        }];
        if self.local_deliveries.is_empty() {
            lines.push(
                locale
                    .pick(
                        "此桥接器没有对应的投递记录。",
                        "This bridge has no delivery record for this event.",
                    )
                    .to_owned(),
            );
        }
        for delivery in &self.local_deliveries {
            use crate::state::Reach;
            // How far it got ([`Reach`]): `injected` is the runtime taking
            // it, `seen` its own record showing it.
            let state = delivery
                .reach
                .map_or(delivery.state.as_str(), Reach::as_str);
            let agent = Address::senator(&delivery.agent).in_text();
            let via = delivery
                .via
                .as_deref()
                .map(|v| format!(" ({v})"))
                .unwrap_or_default();
            let mut line = format!("{agent}  {state}{via}");
            if let (Some(Reach::Queued | Reach::Injected), Some(since)) =
                (delivery.reach, delivery.since)
            {
                let age = crate::sessions::uptime(since, Utc::now());
                line.push_str(&match locale {
                    Locale::Zh => format!("，已 {age}"),
                    Locale::En => format!(" for {age}"),
                });
            }
            if delivery.stuck {
                line.push_str(locale.pick(
                    "；未送达，已告知发送者和主席",
                    "; not getting through, its sender and the chair were told",
                ));
            }
            lines.push(line);
        }
        lines.join("\n")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinReply {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<SenatorName>,
    /// The agent the session speaks as.
    pub agent: SenatorName,
    pub committee: CommitteeId,
    #[serde(default)]
    pub previous: Option<CommitteeId>,
    /// Set when the server could not confirm the committee.
    #[serde(default)]
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryReply {
    pub committee: CommitteeId,
    pub query: String,
    /// Best match first; the newest first without a query.
    pub points: Vec<senate_core::MemoryHit>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchReply {
    pub committee: CommitteeId,
    pub query: String,
    /// Events containing every query term as a case-insensitive substring
    /// of the body, newest first (descending `seq`).
    pub events: Vec<Event>,
}

/// What [`Request::DeskOpenCommittee`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeskOpenReply {
    pub committee: CommitteeId,
    /// The opening note's seq; `None` when an earlier call had opened it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened: Option<Seq>,
    /// The chair started now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chair: Option<SpawnReply>,
    /// The chair an earlier call had already started: nothing new.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub existing_chair: Option<SenatorName>,
}

/// What [`Request::FindSession`] found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindReply {
    /// The session, as a command names it (`committee::alias`).
    pub name: String,
    /// Whether a terminal is attached to it: it now rings and flashes.
    pub attached: bool,
    /// That terminal's device, when it said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tty: Option<String>,
}

/// The machine's default secretary ([`Request::DefaultSecretary`],
/// [`Request::EnsureSecretary`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultSecretary {
    /// Where it sits: `office`.
    pub committee: CommitteeId,
    /// Its alias there: `secretary`.
    pub alias: SenatorName,
    /// Its senator, once there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub senator: Option<SenatorName>,
    pub state: DefaultSecretaryState,
    /// What an ensure did; absent for [`Request::DefaultSecretary`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<EnsureAction>,
}

/// Where the default secretary stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultSecretaryState {
    /// None yet: the first ask starts one.
    NotRecorded,
    Running,
    /// Paused: the next ask resumes it.
    Paused,
    /// Its terminal ended without anyone stopping it (a restart): the next
    /// ask restores it.
    Ended,
    /// Stopped on purpose: only `senate session resume` brings it back.
    Stopped,
    /// Its seat has no session on this machine.
    Elsewhere,
}

impl DefaultSecretaryState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotRecorded => "not recorded",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Ended => "ended",
            Self::Stopped => "stopped on purpose",
            Self::Elsewhere => "elsewhere",
        }
    }
}

/// What [`Request::EnsureSecretary`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnsureAction {
    Started,
    Resumed,
    Restored,
    AlreadyRunning,
}

/// What [`Request::OpenCommittee`] did: the note's seq when it opened the
/// committee, `None` when the server already had it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCommitteeReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened: Option<Seq>,
}

/// The committee a session is bound to, if any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundReply {
    pub session_id: String,
    #[serde(default)]
    pub committee: Option<CommitteeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

/// One committee stream's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum StreamState {
    Connecting {
        attempt: u32,
    },
    Connected {
        since: DateTime<Utc>,
    },
    Backoff {
        attempt: u32,
        retry_at: DateTime<Utc>,
        error: String,
    },
    Stopped,
}

/// One page ordered by decreasing last activity sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitteeThreadPage {
    pub rows: Vec<CommitteeThread>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitteeThread {
    pub committee: CommitteeId,
    pub root: Seq,
    pub title: String,
    pub kind: String,
    pub opener: String,
    pub addressees: Vec<String>,
    pub owner: Option<String>,
    pub state: String,
    pub waits_on: Option<String>,
    pub escalated_to: Option<String>,
    pub takeover: Option<String>,
    pub last_seq: Seq,
    pub last_at: Option<DateTime<Utc>>,
    pub last_author: Option<String>,
    pub message_count: Option<u64>,
    pub other_committee: Option<CommitteeId>,
}

/// A bounded batch. A reset ends the stream and asks the caller to refresh.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityBatch {
    pub events: Vec<ActivityEntry>,
    /// Initial resume positions. Later batches advance these via event seqs.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub cursors: std::collections::BTreeMap<CommitteeId, Seq>,
    pub reset: bool,
}

/// Log previews. Kinds include chat, binding, question, answer, request,
/// note, decision, checkpoint, status, escalation, presence, joined, left, state,
/// chair_changed, session_started, session_stopped, and unknown. State
/// describes the thread on status/escalation and the seat on lifecycle events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityEntry {
    pub committee: CommitteeId,
    pub seq: Seq,
    pub at: DateTime<Utc>,
    pub kind: String,
    pub from: String,
    pub to: Vec<String>,
    pub on_behalf_of: Option<String>,
    pub thread: Option<Seq>,
    pub line: String,
    pub state: Option<String>,
}

/// Explicit visibility mutation intent so daemon guards can classify
/// tightening (`Operator`) vs widening (`Presence`) purely from the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitteeVisibilityOp {
    /// Make a committee private (owned by the caller alone). Tightening.
    MakePrivate,
    /// Remove a person from a private committee's allowlist. Tightening.
    RemoveMember { member: Name },
    /// Add a person to a private committee's allowlist. Widening (Presence).
    AddMember { member: Name },
    /// Restore a private committee to public. Widening (Presence).
    MakePublic,
}

/// A committee as shown in the Senate roster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterCommittee {
    pub committee: CommitteeId,
    pub chair: Option<SenatorName>,
    pub chair_display_name: Option<String>,
    pub chair_live: bool,
    pub members: Vec<RosterMember>,
    pub pending: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub private: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterMember {
    pub senator: SenatorName,
    pub display_name: String,
    pub active: bool,
    #[serde(default)]
    pub runtime: Option<Runtime>,
    #[serde(default)]
    pub session_state: Option<String>,
    #[serde(default)]
    pub status_title: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
}

impl RosterCommittee {
    /// How many members are active in this snapshot.
    pub fn active_members(&self) -> usize {
        self.members.iter().filter(|member| member.active).count()
    }
}

/// One agent's stream on one committee.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommitteeStatus {
    pub agent: SenatorName,
    pub committee: CommitteeId,
    pub delivered: Seq,
    pub reported: Seq,
    /// `None` when no stream is open for it (the daemon is down, or the
    /// committee is no longer joined).
    #[serde(default)]
    pub stream: Option<StreamState>,
    /// Listed in `senate.toml`.
    pub configured: bool,
    /// Live sessions of the agent bound to it.
    pub sessions: usize,
    /// The agent's duty on the committee, as the committee's presence and
    /// log last said; `None`: it has none, or it is not known yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duty: Option<String>,
}

impl CommitteeStatus {
    pub fn is_active(&self) -> bool {
        let presence = matches!(self.stream, Some(StreamState::Connected { .. }))
            .then_some(senate_core::PresenceState::Online);
        senate_core::continuity::roster_active(presence, self.sessions > 0, false)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ServerHealthReply {
    pub me: senate_core::api::Me,
    pub ahead: Vec<(CommitteeId, Seq)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub source: PathBuf,
    pub branch: String,
    pub base: String,
}

/// What one daemon start's auto-resume (`resume_on_start`) did with a
/// session it found paused: at most one try per pause, never a retry loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoResume {
    pub agent: SenatorName,
    /// The pause this record is for: a later pause may be tried again.
    pub paused_at: DateTime<Utc>,
    /// When the outcome was recorded.
    pub at: DateTime<Utc>,
    pub outcome: AutoResumeOutcome,
    /// Why, in a line: the error of a failed try, the earlier outcome of an
    /// `already_attempted` one, the directory of a `dir_missing` one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Permission-skipping flags the try left out of the launch record
    /// (`resume_keep_permission_skips` is off).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped: Vec<String>,
}

impl AutoResume {
    /// The structured reason: `resumed`, `already_attempted`, `disabled`,
    /// `dir_missing`, `already_running`, `interrupted` or
    /// `failed:<summary>`.
    pub fn reason(&self) -> String {
        match (self.outcome, &self.detail) {
            (AutoResumeOutcome::Failed, Some(detail)) => format!("failed:{detail}"),
            (outcome, _) => outcome.as_str().to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoResumeOutcome {
    /// Claimed and being tried; left as it is only when the daemon died
    /// before the try finished, which is reported as `interrupted`.
    Attempting,
    Resumed,
    /// Its terminal still ran (it outlived the daemon): nothing to start.
    AlreadyRunning,
    /// This pause was tried by an earlier start: never tried again.
    AlreadyAttempted,
    /// `resume_on_start = false`.
    Disabled,
    /// Its project directory is gone.
    DirMissing,
    Failed,
}

impl AutoResumeOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Attempting => "interrupted",
            Self::Resumed => "resumed",
            Self::AlreadyRunning => "already_running",
            Self::AlreadyAttempted => "already_attempted",
            Self::Disabled => "disabled",
            Self::DirMissing => "dir_missing",
            Self::Failed => "failed",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "attempting" => Self::Attempting,
            "resumed" => Self::Resumed,
            "already_running" => Self::AlreadyRunning,
            "already_attempted" => Self::AlreadyAttempted,
            "disabled" => Self::Disabled,
            "dir_missing" => Self::DirMissing,
            "failed" => Self::Failed,
            _ => return None,
        })
    }

    /// As stored: `attempting` is the claim, not a reason.
    pub(crate) fn stored(self) -> &'static str {
        match self {
            Self::Attempting => "attempting",
            other => other.as_str(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusReply {
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub hibernation: std::collections::BTreeMap<String, Hibernation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub managed_senators: Vec<senate_core::managed::Status>,
    /// Whether the daemon was built with the `self-built` feature.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub self_built: bool,
    /// Whether the daemon started with `[security] unsafe_allow_mixed_app`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsafe_allow_mixed_app: bool,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub managed_worktrees: std::collections::BTreeMap<String, WorktreeInfo>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub host_health: std::collections::BTreeMap<String, HostHealth>,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub descriptors: Option<crate::fd::Snapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_guard_advisory: Option<String>,
    pub version: String,
    pub person: Name,
    /// The Senate this bridge serves, by its path (`acme/north-desk`), as
    /// `/v1/me` gave it; `None` until the server answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub senate: Option<senate_core::SenatePath>,
    /// That Senate's people, as `/v1/me` named them: every other senator
    /// is an agent.
    #[serde(default)]
    pub people: senate_core::People,
    pub locale: Locale,
    pub server_url: String,
    pub committees: Vec<CommitteeStatus>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub private_committees: Vec<senate_core::api::CommitteeVisibilityInfo>,
    pub sessions: Vec<Session>,
    /// Agents whose hosted session is recorded paused (`senate session
    /// pause`).
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub paused: std::collections::BTreeSet<SenatorName>,
    /// What the last daemon start's `resume_on_start` did with each session
    /// it found paused, and why ([`AutoResume`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_resume: Vec<AutoResume>,
    /// Live terminal hosts by session ID, with the latest refused native ID if any.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub hosted: std::collections::BTreeMap<String, Option<String>>,
    /// The unbound native context that is holding a hosted session's delivery.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub hosted_unbound: std::collections::BTreeMap<String, String>,
    /// Running hosts without a readable viewer activity record.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub hosted_viewer_unavailable: std::collections::BTreeSet<String>,
    /// Running terminals whose dedicated Codex backend has disappeared.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub hosted_codex_unavailable: std::collections::BTreeSet<String>,
    /// By session id, for the live sessions with a message held for them
    /// or handed to them and not yet in their own record.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub delivery: std::collections::BTreeMap<String, SessionDelivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_hooks: Option<HookDropStatus>,

    pub queue: QueueCounts,
    /// Who holds the Speaker's seat of that Senate, as `/v1/me` said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<senate_core::SpeakerSeat>,
    /// The Speaker's office (the Speaker as a senator id and its kind, the
    /// desk's workers and which are present here), each committee's chair,
    /// the child Senates, and the Senate above when this one is a child.
    /// Absent from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles: Option<RolesReply>,
    /// Local explicit opt-in receiver bypass for cross-committee execution auth.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unsafe_ignore_execution_auth: bool,
    /// When this machine is a compute node (`[node]`): its control plane
    /// and whether it is connected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeStatus>,
}

/// A compute node's place in `status` ([`StatusReply::node`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeStatus {
    /// Its control plane, as paired here.
    pub hub: String,
    /// This machine's name among the control plane's machines.
    pub machine: String,
    /// Whether its tunnel to the control plane is up now.
    pub connected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct IpcError {
    pub code: String,
    pub message: String,
    /// With [`codes::AMBIGUOUS_RECIPIENT`]: the agents to choose from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<SenatorName>,
}

impl IpcError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            candidates: Vec::new(),
        }
    }

    /// The server refused a wildcard that names a person with several
    /// agents; the asker must name one of `candidates`.
    pub fn ambiguous(message: impl Into<String>, candidates: Vec<SenatorName>) -> Self {
        Self {
            code: codes::AMBIGUOUS_RECIPIENT.to_string(),
            message: message.into(),
            candidates,
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(codes::BAD_REQUEST, message)
    }

    pub fn internal(message: impl std::fmt::Display) -> Self {
        Self::new(codes::INTERNAL, message.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<IpcError>,
}

impl Reply {
    pub fn ok<T: Serialize>(value: &T) -> Self {
        match serde_json::to_value(value) {
            Ok(v) => Self {
                ok: true,
                result: Some(v),
                error: None,
            },
            Err(e) => Self::err(IpcError::internal(e)),
        }
    }

    pub fn err(error: IpcError) -> Self {
        Self {
            ok: false,
            result: None,
            error: Some(error),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("the Senate bridge daemon is not running (cannot connect to {path}): {source}")]
    Connect {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("the Senate bridge daemon did not answer in time")]
    Timeout,
    #[error("talking to the Senate bridge daemon: {0}")]
    Io(#[from] std::io::Error),
    #[error("unexpected reply from the Senate bridge daemon: {0}")]
    Protocol(String),
    #[error(transparent)]
    Remote(IpcError),
}

/// Which caller proof a request carries on macOS, and whether the daemon
/// serves it at all without one (only `sessions`, which then leaves out the
/// person's view).
#[cfg(target_os = "macos")]
pub(crate) fn proof_kind(request: &Request) -> Option<(crate::mac_scope::ProofKind, bool)> {
    use crate::mac_scope::ProofKind;
    if crate::daemon::approval_guard::request_effect(request).requires_operator()
        || crate::daemon::approval_guard::person_only(request).is_some()
        || crate::daemon::approval_guard::operator_only(request)
        || matches!(
            request,
            Request::RemoteControl { .. }
                | Request::SessionDrop { .. }
                | Request::SessionFileRead { .. }
                | Request::ActivityWatch { .. }
                | Request::TimelineWatch { .. }
                | Request::DeskDecide { .. }
                | Request::DeskApproveBatch { .. }
                | Request::Sessions
                | Request::Watch { .. }
        )
    {
        Some((ProofKind::Operator, !matches!(request, Request::Sessions)))
    } else if matches!(
        request,
        Request::CallerSession
            | Request::Whoami { .. }
            | Request::Hook(_)
            | Request::SessionHook(_)
            | Request::HostedSessionEnd { .. }
    ) || matches!(request, Request::SetCard { session, .. } if session != &SessionSelector::default())
        || crate::daemon::approval_guard::session_selector(request).is_some()
        || crate::daemon::approval_guard::session_id_claim(request).is_some()
    {
        // Sent without a proof when none is had: a session that predates
        // the per-request proofs is still served, advisorily.
        Some((ProofKind::Session, false))
    } else if crate::app_confirmation::required(request) {
        Some((ProofKind::Operator, true))
    } else {
        None
    }
}

/// Environment variables Senate sets for the agents it runs: a hosted
/// Claude or agy session, a companion session.
#[cfg(any(target_os = "macos", test))]
const SENATE_AGENT_ENV: [&str; 3] = [
    crate::host::HOSTED_CLAUDE_ENV,
    crate::host::HOSTED_AGY_ENV,
    crate::companion::ENV_SESSION,
];

/// Whether `var` names one of [`SENATE_AGENT_ENV`] as set.
#[cfg(any(target_os = "macos", test))]
fn senate_agent_env(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    SENATE_AGENT_ENV
        .iter()
        .any(|name| var(name).is_some_and(|value| !value.is_empty()))
}

/// Whether this process is known to run as an agent Senate hosts: by the
/// environment Senate gave it, or by the hosted resource coalition it runs
/// in. The daemon refuses an operator proof to such a caller, so an
/// optional one (`sessions`) is not asked for: the request goes without, as
/// it would after the refusal. Nothing is granted on this: a required proof
/// is still asked for, and the daemon still decides.
#[cfg(target_os = "macos")]
fn known_agent_caller(socket: &Path) -> bool {
    senate_agent_env(|name| std::env::var_os(name))
        || socket.parent().is_some_and(crate::mac_scope::hosted_here)
}

/// Whether to ask the daemon's XPC scope helper for a caller proof before
/// sending a request. A known hosted agent skips only optional `Operator`
/// proofs (`Request::Sessions`), which the daemon would refuse anyway; every
/// `Session` proof (hooks, `whoami`, session-scoped MCP tools) and every
/// required proof is still requested.
#[cfg(target_os = "macos")]
fn should_request_proof(
    kind: crate::mac_scope::ProofKind,
    required: bool,
    known_agent: bool,
) -> bool {
    required || kind != crate::mac_scope::ProofKind::Operator || !known_agent
}

/// Encode a request, with a one-time macOS scope proof for person operations.
/// A request the daemon only serves with a proof of its caller is not sent
/// without one: the error says at which stage the proof failed.
pub async fn request_line(socket: &Path, request: &Request) -> Result<Vec<u8>, ClientError> {
    let body = serde_json::to_vec(request).map_err(|e| ClientError::Protocol(e.to_string()))?;
    let mut frame = Vec::new();
    #[cfg(feature = "fake-proofs")]
    if fake_proofs::on() {
        if let Some(ticket) = fake_proofs::ticket(request, &body) {
            frame.extend_from_slice(format!("SCOPE1 {ticket} ").as_bytes());
        }
        frame.extend(body);
        frame.push(b'\n');
        return Ok(frame);
    }
    #[cfg(target_os = "macos")]
    if let Some((kind, required)) = proof_kind(request)
        && should_request_proof(kind, required, known_agent_caller(socket))
    {
        use crate::app_confirmation::macos::CallFailure;
        use crate::mac_scope::ProofFailure;
        match crate::mac_scope::prove(socket, &body, kind).await {
            Ok(ticket) => {
                frame.extend_from_slice(b"SCOPE1 ");
                frame.extend_from_slice(ticket.as_bytes());
                frame.push(b' ');
            }
            // An unsigned build has no proofs to give; its daemon decides.
            Err((ProofFailure::Call(CallFailure::NoTeam), _)) => {}
            Err((failure, service)) => {
                tracing::debug!(?failure, ?kind, "sending without a caller proof");
                if required {
                    return Err(ClientError::Remote(IpcError::new(
                        codes::NOT_A_PERSON,
                        failure.sentence(&service),
                    )));
                }
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = socket;
    frame.extend(body);
    frame.push(b'\n');
    Ok(frame)
}

/// For tests of a client of the daemon (the app's core) against a fake one,
/// which has no Mach service to issue proofs: once [`enable`]d,
/// [`request_line`] attaches a stand-in proof, `SCOPE1 fake-<digest of the
/// body> `, to every request a signed build would prove. A fake daemon
/// refuses a line whose proof is not [`ticket`]'s, as a signed daemon
/// refuses one without its proof: a request written to the socket by hand
/// instead of through [`request_line`] fails there as it would on a
/// person's Mac.
#[cfg(feature = "fake-proofs")]
pub mod fake_proofs {
    use std::sync::atomic::{AtomicBool, Ordering};

    use sha2::{Digest, Sha256};

    use super::Request;

    static ON: AtomicBool = AtomicBool::new(false);

    /// Stand-in proofs for the rest of this process.
    pub fn enable() {
        ON.store(true, Ordering::SeqCst);
    }

    pub(super) fn on() -> bool {
        ON.load(Ordering::SeqCst)
    }

    /// The proof [`request_line`](super::request_line) attaches to `request`
    /// encoded as `body`; `None` where a signed build attaches none (any
    /// request off macOS).
    pub fn ticket(request: &Request, body: &[u8]) -> Option<String> {
        #[cfg(target_os = "macos")]
        let proved = super::proof_kind(request).is_some();
        #[cfg(not(target_os = "macos"))]
        let proved = {
            let _ = request;
            false
        };
        proved.then(|| format!("fake-{}", hex::encode(Sha256::digest(body))))
    }
}

/// One connection to the daemon.
pub struct IpcClient {
    socket: PathBuf,
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl IpcClient {
    pub async fn connect(path: &Path, timeout: Duration) -> Result<Self, ClientError> {
        let stream = match tokio::time::timeout(timeout, crate::local::Stream::connect(path)).await
        {
            Ok(Ok(s)) => s,
            Ok(Err(source)) => {
                return Err(ClientError::Connect {
                    path: path.to_path_buf(),
                    source,
                });
            }
            Err(_) => return Err(ClientError::Timeout),
        };
        let (r, w) = stream.into_split();
        Ok(Self {
            socket: path.to_path_buf(),
            reader: BufReader::new(r),
            writer: w,
        })
    }

    /// Send one request; decode its result as `T`.
    pub async fn call<T: DeserializeOwned>(
        &mut self,
        request: &Request,
        timeout: Duration,
    ) -> Result<T, ClientError> {
        let exchange = async {
            let line = request_line(&self.socket, request).await?;
            self.writer.write_all(&line).await?;
            self.read_reply().await
        };
        tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| ClientError::Timeout)?
    }

    async fn read_reply<T: DeserializeOwned>(&mut self) -> Result<T, ClientError> {
        let reply = read_line(&mut self.reader)
            .await?
            .ok_or_else(|| ClientError::Protocol("connection closed".into()))?;
        let reply: Reply =
            serde_json::from_str(&reply).map_err(|e| ClientError::Protocol(e.to_string()))?;
        match (reply.ok, reply.result, reply.error) {
            (true, result, _) => serde_json::from_value(result.unwrap_or(Value::Null))
                .map_err(|e| ClientError::Protocol(e.to_string())),
            (false, _, Some(e)) => Err(ClientError::Remote(e)),
            (false, _, None) => Err(ClientError::Protocol("error without detail".into())),
        }
    }

    /// Upload one file over a dedicated local connection, gzipped when
    /// that is shorter. The daemon checks the peer and metadata before
    /// accepting any file bytes.
    pub async fn session_drop(
        self,
        session_id: String,
        name: String,
        bytes: &[u8],
    ) -> Result<String, ClientError> {
        let (body, gzip) = crate::transfer::pack_bytes(bytes);
        let head = crate::transfer::DropHead {
            session_id,
            name,
            kind: crate::transfer::DropKind::File,
            wire_size: body.len() as u64,
            gzip,
        };
        self.session_upload(head, &mut &body[..], |_| {}).await
    }

    /// Upload a drop whose head is `head`: its `wire_size` bytes are read
    /// from `body` in chunks after the daemon accepts the head, `progress`
    /// told the bytes sent so far. The reply is the staged path on the
    /// machine that runs the session.
    pub async fn session_upload(
        mut self,
        head: crate::transfer::DropHead,
        body: &mut (impl tokio::io::AsyncRead + Unpin + ?Sized),
        progress: impl FnMut(u64),
    ) -> Result<String, ClientError> {
        if let Some(refusal) = head.refusal() {
            return Err(ClientError::Protocol(refusal.into()));
        }
        let wire_size = head.wire_size;
        let request = Request::SessionDrop {
            session_id: head.session_id,
            name: head.name,
            wire_size,
            kind: head.kind,
            gzip: head.gzip,
        };
        self.call::<()>(&request, SESSION_DROP_TIMEOUT).await?;
        crate::transfer::copy_exact(body, &mut self.writer, wire_size, progress).await?;
        tokio::time::timeout(SESSION_DROP_SETTLE, self.read_reply())
            .await
            .map_err(|_| ClientError::Timeout)?
    }

    /// Open one of a session's files for reading ([`Request::SessionFileRead`]):
    /// its head, and the connection its bytes follow on.
    pub async fn session_file_read(
        mut self,
        session_id: String,
        path: String,
        max_bytes: Option<u64>,
    ) -> Result<FileStream, ClientError> {
        let request = Request::SessionFileRead {
            session_id,
            path,
            max_bytes,
            gzip: false,
        };
        let head: crate::transfer::FileHead = self.call(&request, SESSION_DROP_TIMEOUT).await?;
        Ok(FileStream {
            head,
            reader: self.reader,
            _writer: self.writer,
        })
    }

    /// Turn this connection into session `session_id`'s terminal stream
    /// ([`Request::SessionTerminal`]), wherever in the cluster it runs:
    /// writable when `attach` (the machine that runs it may first ask its
    /// own person, so this may take a minute), else read-only.
    pub async fn session_terminal(
        mut self,
        session_id: String,
        attach: bool,
        report_views: bool,
    ) -> Result<SessionTerminalStream, ClientError> {
        let request = Request::SessionTerminal {
            session_id,
            attach,
            report_views,
        };
        let timeout = if attach {
            SESSION_TERMINAL_ATTACH_TIMEOUT
        } else {
            SESSION_TERMINAL_WATCH_TIMEOUT
        };
        self.call::<Value>(&request, timeout).await?;
        Ok(SessionTerminalStream {
            reader: self.reader,
            writer: self.writer,
        })
    }
}

/// How long a writable [`Request::SessionTerminal`] may take to open: the
/// machine that runs the session may ask its person first.
pub const SESSION_TERMINAL_ATTACH_TIMEOUT: Duration = Duration::from_secs(80);
/// How long a read-only [`Request::SessionTerminal`] may take to open.
pub const SESSION_TERMINAL_WATCH_TIMEOUT: Duration = Duration::from_secs(20);

/// A session's terminal stream on the local socket
/// ([`IpcClient::session_terminal`]): the remote terminal protocol
/// ([`crate::remote::viewer`]) both ways. Bytes already read past the reply
/// stay in its buffer.
pub struct SessionTerminalStream {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl tokio::io::AsyncRead for SessionTerminalStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.reader).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for SessionTerminalStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.writer).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.writer).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}

/// A file being read from a session ([`IpcClient::session_file_read`]).
pub struct FileStream {
    pub head: crate::transfer::FileHead,
    reader: BufReader<OwnedReadHalf>,
    _writer: OwnedWriteHalf,
}

impl FileStream {
    /// The file's bytes, as its head says they come.
    pub fn body(&mut self) -> &mut BufReader<OwnedReadHalf> {
        &mut self.reader
    }
}

/// An open `watch` connection: after its reply, [`WatchEvent`] lines.
pub struct WatchStream {
    reader: BufReader<OwnedReadHalf>,
    // Kept open: closing it is how the client stops watching.
    _writer: OwnedWriteHalf,
}

impl IpcClient {
    /// Turn this connection into a `watch` stream (`app`: it shows
    /// notifications itself).
    pub async fn watch(mut self, app: bool, timeout: Duration) -> Result<WatchStream, ClientError> {
        let _: Value = self.call(&Request::Watch { app }, timeout).await?;
        Ok(WatchStream {
            reader: self.reader,
            _writer: self.writer,
        })
    }

    /// Turn this connection into a `timeline_watch` stream for `session_id`
    /// starting after sequence number `after`.
    pub async fn timeline_watch(
        mut self,
        session_id: String,
        after: u64,
        timeout: Duration,
    ) -> Result<TimelineStream, ClientError> {
        let send = async {
            let line =
                request_line(&self.socket, &Request::TimelineWatch { session_id, after }).await?;
            self.writer.write_all(&line).await?;
            Ok::<_, ClientError>(())
        };
        tokio::time::timeout(timeout, send)
            .await
            .map_err(|_| ClientError::Timeout)??;
        Ok(TimelineStream {
            reader: self.reader,
            _writer: self.writer,
        })
    }
}

/// An open `timeline_watch` connection: [`TimelineUpdate`] lines as the
/// session's transcript grows.
pub struct TimelineStream {
    reader: BufReader<OwnedReadHalf>,
    // Kept open: closing it is how the client stops watching.
    _writer: OwnedWriteHalf,
}

impl TimelineStream {
    /// The next timeline update; `None` when the daemon closed the stream.
    pub async fn next(&mut self) -> Result<Option<TimelineUpdate>, ClientError> {
        loop {
            let Some(line) = read_line(&mut self.reader).await? else {
                return Ok(None);
            };
            if let Ok(update) = serde_json::from_str::<TimelineUpdate>(&line) {
                return Ok(Some(update));
            }
            if let Ok(reply) = serde_json::from_str::<Reply>(&line)
                && !reply.ok
            {
                return Err(match reply.error {
                    Some(e) => ClientError::Remote(e),
                    None => ClientError::Protocol("error without detail".into()),
                });
            }
        }
    }
}

impl WatchStream {
    /// The next event; `None` when the daemon closed the stream. Lines this
    /// build does not know are skipped.
    pub async fn next(&mut self) -> Result<Option<WatchEvent>, ClientError> {
        loop {
            let Some(line) = read_line(&mut self.reader).await? else {
                return Ok(None);
            };
            if let Ok(event) = serde_json::from_str::<WatchEvent>(&line) {
                return Ok(Some(event));
            }
        }
    }
}

/// One request on a fresh connection.
pub async fn request<T: DeserializeOwned>(
    path: &Path,
    request: &Request,
    connect_timeout: Duration,
    timeout: Duration,
) -> Result<T, ClientError> {
    IpcClient::connect(path, connect_timeout)
        .await?
        .call(request, timeout)
        .await
}

/// A fresh ID for one spawn action, with its creation time for expiration.
pub fn new_spawn_attempt_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

pub(crate) fn spawn_outcome_unknown(attempt_id: &str, detail: impl std::fmt::Display) -> IpcError {
    IpcError::new(
        codes::SPAWN_OUTCOME_UNKNOWN,
        format!(
            "Spawn outcome unknown (attempt {attempt_id}): {detail}. \
             Check `senate session list`. To retrieve a recorded result without duplicating a launch, reuse the ID with `--attempt-id` \
             in the CLI or `attempt_id` in MCP."
        ),
    )
}

/// Treat a lost or unreadable reply to a tracked spawn as ambiguous.
pub async fn request_spawn(
    path: &Path,
    request: &Request,
    timeout: Duration,
) -> Result<SpawnReply, ClientError> {
    let mut client = IpcClient::connect(path, Duration::from_secs(1)).await?;
    match client.call(request, timeout).await {
        Err(error @ (ClientError::Timeout | ClientError::Io(_) | ClientError::Protocol(_)))
            if let Request::Spawn {
                attempt_id: Some(id),
                ..
            } = request =>
        {
            Err(ClientError::Remote(spawn_outcome_unknown(id, error)))
        }
        result => result,
    }
}

/// Read one `\n`-terminated line of at most [`MAX_LINE`] bytes; `None` at a
/// clean end of stream.
pub(crate) async fn read_line<R>(reader: &mut R) -> Result<Option<String>, ClientError>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    let mut buf = Vec::new();
    let limit = u64::try_from(MAX_LINE).unwrap_or(u64::MAX) + 1;
    let n = (&mut *reader)
        .take(limit)
        .read_until(b'\n', &mut buf)
        .await?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() != Some(&b'\n') {
        return Err(ClientError::Protocol(if buf.len() > MAX_LINE {
            format!("line longer than {MAX_LINE} bytes")
        } else {
            "connection closed mid-line".into()
        }));
    }
    buf.pop();
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| ClientError::Protocol(e.to_string()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn senate_hosted_agents_are_known_by_their_environment() {
        use std::ffi::OsString;
        let none = |_: &str| None::<OsString>;
        assert!(!super::senate_agent_env(none));
        for marker in super::SENATE_AGENT_ENV {
            let set = |name: &str| (name == marker).then(|| OsString::from("x"));
            assert!(super::senate_agent_env(set), "{marker}");
            let empty = |name: &str| (name == marker).then(OsString::new);
            assert!(!super::senate_agent_env(empty), "{marker} set empty");
        }
        // An agent runtime's own variables alone say nothing of Senate hosting.
        let claude = |name: &str| (name == "CLAUDECODE").then(|| OsString::from("1"));
        assert!(!super::senate_agent_env(claude));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_sessions_proof_is_optional_and_skippable() {
        use crate::mac_scope::ProofKind;
        // `sessions` is the optional operator proof a known agent skips.
        let (kind, required) = super::proof_kind(&super::Request::Sessions).unwrap();
        assert_eq!((kind, required), (ProofKind::Operator, false));
        assert!(!super::should_request_proof(kind, required, true));
        assert!(super::should_request_proof(kind, required, false));

        // Session proofs (hooks, whoami, caller_session) must NEVER be skipped
        // for hosted agents even though `required` is false.
        let hook = Request::SessionHook(HookReport {
            event: HookEvent::UserPromptSubmit,
            session_id: "agy:test".into(),
            cwd: "/tmp".into(),
            transcript_path: None,
            source: None,
            branch: None,
            git_root: None,
            committee_file: None,
            socket: None,
            token: None,
            claude_pid: None,
            ancestor_pids: Vec::new(),
            runtime: Runtime::Agy,
            agent_env: None,
            agent_file: None,
            host: None,
        });
        for req in [
            hook,
            Request::CallerSession,
            Request::Whoami {
                session: SessionSelector::default(),
            },
        ] {
            let (kind, required) = super::proof_kind(&req).unwrap();
            assert_eq!(kind, ProofKind::Session);
            assert!(
                super::should_request_proof(kind, required, true),
                "hosted agent must still request Session proof for {}",
                req.op()
            );
        }

        // Required operator proofs are never skipped either.
        assert!(super::should_request_proof(ProofKind::Operator, true, true));
    }
    use super::*;

    #[test]
    fn requests_are_tagged_by_op() {
        let r: Request = serde_json::from_str(r#"{"op":"ping"}"#).unwrap();
        assert_eq!(r, Request::Ping);
        let r: Request = serde_json::from_str(
            r#"{"op":"answer","session":{"session_id":"s"},"thread":118,"body":"b","extra":1}"#,
        )
        .unwrap();
        assert_eq!(
            r,
            Request::Answer {
                session: SessionSelector {
                    session_id: Some("s".into()),
                    claude_pid: None
                },
                thread: Seq(118),
                body: "b".into(),
                id: None,
                committee: None,
                agent: None,
                as_person: false,
            }
        );
        let id = EventId::new();
        let ask = Request::Ask {
            session: SessionSelector::default(),
            to: vec![],
            body: "q".into(),
            refs: None,
            id: Some(id.clone()),
            request: false,
            thread: None,
        };
        let json = serde_json::to_value(&ask).unwrap();
        assert_eq!(json["id"], id.to_string());
        assert_eq!(serde_json::from_value::<Request>(json).unwrap(), ask);
        let note = Request::Post {
            session: SessionSelector::default(),
            body: "n".into(),
            proposal: false,
            committee: None,
            agent: None,
            id: None,
        };
        let json = serde_json::to_value(&note).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"op": "post", "session": {}, "body": "n"})
        );
        let r: Request = serde_json::from_str(
            r#"{"op":"post","session":{},"body":"p","proposal":true,"committee":"refund-v2"}"#,
        )
        .unwrap();
        assert!(
            matches!(&r, Request::Post { proposal: true, committee: Some(f), .. } if f.as_str() == "refund-v2"),
            "{r:?}"
        );
        let hook = Request::Hook(HookReport {
            event: HookEvent::SessionStart,
            session_id: "s".into(),
            cwd: "/w".into(),
            transcript_path: None,
            source: Some("startup".into()),
            branch: None,
            git_root: None,
            committee_file: None,
            socket: None,
            token: None,
            claude_pid: Some(1),
            ancestor_pids: Vec::new(),
            runtime: Runtime::Claude,
            agent_env: Some("reviewer".into()),
            agent_file: None,
            host: None,
        });
        let json = serde_json::to_value(&hook).unwrap();
        assert_eq!(json["op"], "hook");
        assert_eq!(json["event"], "session_start");
        assert_eq!(json["agent_env"], "reviewer");
        assert!(json.get("ancestor_pids").is_none(), "omitted when empty");
        assert!(json.get("agent_file").is_none(), "omitted when absent");
        assert_eq!(serde_json::from_value::<Request>(json).unwrap(), hook);
        let escalate: Request =
            serde_json::from_str(r#"{"op":"escalate","session":{},"thread":3,"to":"pm"}"#).unwrap();
        assert!(matches!(escalate, Request::Escalate { to: Some(p), .. } if p.as_str() == "pm"));
    }

    #[test]
    fn nested_conference_and_joint_requests_roundtrip() {
        let session = SessionSelector {
            session_id: Some("sess-1".into()),
            claude_pid: None,
        };
        let conf_id = senate_core::ConferenceId::new("conf-design").unwrap();
        let committee = CommitteeId::new("refund").unwrap();
        let target: senate_core::Locator = "refund::senator::alice".parse().unwrap();

        let conference_cases: [(&str, Request); 9] = [
            (
                "convene",
                Request::Conference(ConferenceRequest::Convene {
                    profile: Some("sol".into()),
                    review: senate_core::conference::ConferenceReview {
                        origin: Some(committee.clone()),
                        sla_secs: Some(300),
                        deadline: None,
                    },
                    session: session.clone(),
                    topic: "API review".into(),
                    seats: vec![senate_core::ConferenceSeatInput {
                        target: target.clone(),
                    }],
                    linked_threads: vec![senate_core::LinkedThread {
                        committee: committee.clone(),
                        root: Seq(7),
                    }],
                }),
            ),
            (
                "list",
                Request::Conference(ConferenceRequest::List {
                    session: session.clone(),
                }),
            ),
            (
                "get",
                Request::Conference(ConferenceRequest::Get {
                    session: session.clone(),
                    id: conf_id.clone(),
                }),
            ),
            (
                "rsvp",
                Request::Conference(ConferenceRequest::Rsvp {
                    session: session.clone(),
                    id: conf_id.clone(),
                    action: senate_core::ConferenceRsvpAction::Attend {
                        target: Some(target.clone()),
                        participant: None,
                    },
                }),
            ),
            (
                "start",
                Request::Conference(ConferenceRequest::Start {
                    session: session.clone(),
                    id: conf_id.clone(),
                }),
            ),
            (
                "post",
                Request::Conference(ConferenceRequest::Post {
                    session: session.clone(),
                    id: conf_id.clone(),
                    body: "looks good".into(),
                    to: vec![Address::senator(&"alice".parse().unwrap())],
                }),
            ),
            (
                "signoff",
                Request::Conference(ConferenceRequest::Signoff {
                    session: session.clone(),
                    id: conf_id.clone(),
                    stance: senate_core::conference::Stance::Approve,
                    target: Some(target.clone()),
                    note: Some("ship it".into()),
                }),
            ),
            (
                "escalate",
                Request::Conference(ConferenceRequest::Escalate {
                    session: session.clone(),
                    id: conf_id.clone(),
                }),
            ),
            (
                "adjourn",
                Request::Conference(ConferenceRequest::Adjourn {
                    decision: senate_core::conference::DecisionOptions {
                        record_decision: true,
                        decision_summary: Some("approved".into()),
                    },
                    session: session.clone(),
                    id: conf_id,
                    summary: "done".into(),
                    decisions: vec!["proceed".into()],
                    action_items: vec![],
                }),
            ),
        ];

        for (expected_do, req) in conference_cases {
            let json = serde_json::to_value(&req).unwrap();
            assert_eq!(json["op"], "conference");
            assert_eq!(json["do"], expected_do);
            let roundtrip: Request = serde_json::from_value(json).unwrap();
            assert_eq!(roundtrip, req);
        }

        let mandate = senate_core::joint::JointMandate {
            name: CommitteeId::new("joint-release").unwrap(),
            committees: vec![committee.clone(), CommitteeId::new("billing").unwrap()],
            scope: senate_core::joint::JointScope::Discuss,
            participants: senate_core::joint::JointParticipants::Chairs,
            ttl_secs: Some(3600),
            goal: Some("Release together".into()),
        };

        let joint_cases: [(&str, Request); 4] = [
            (
                "open",
                Request::Joint(JointRequest::Open {
                    mandate: mandate.clone(),
                }),
            ),
            (
                "dissolve",
                Request::Joint(JointRequest::Dissolve {
                    name: CommitteeId::new("joint-release").unwrap(),
                    summary: Some("Shipped.".into()),
                }),
            ),
            (
                "list",
                Request::Joint(JointRequest::List {
                    session: session.clone(),
                }),
            ),
            (
                "propose",
                Request::Joint(JointRequest::Propose {
                    session,
                    mandate,
                    reason: "cross-team effort".into(),
                }),
            ),
        ];

        for (expected_do, req) in joint_cases {
            let json = serde_json::to_value(&req).unwrap();
            assert_eq!(json["op"], "joint");
            assert_eq!(json["do"], expected_do);
            let roundtrip: Request = serde_json::from_value(json).unwrap();
            assert_eq!(roundtrip, req);
        }
    }

    /// A receipt says how far the message got to each recipient here, not
    /// only that a runtime took it; one from an older daemon reads as before.
    #[test]
    fn a_receipt_says_how_far_the_message_got_to_each_recipient() {
        use crate::state::{ItemStatus, Reach};
        let now = Utc::now();
        let delivery = |agent: &str, state, via: Option<&str>, reach, ago, stuck| LocalDelivery {
            agent: agent.parse().unwrap(),
            state,
            via: via.map(str::to_owned),
            reach,
            since: Some(now - chrono::Duration::seconds(ago)),
            stuck,
        };
        let delivered = ItemStatus::Delivered;
        let receipt = EventReceipt {
            committee: CommitteeId::new("refund").unwrap(),
            seq: Seq(12),
            id: EventId::new(),
            thread: Seq(12),
            kind: Kind::Question,
            from: Address::senator(&"claude".parse().unwrap()),
            to: Vec::new(),
            local_deliveries: vec![
                delivery("a", delivered, Some("inbox"), Some(Reach::Acted), 5, false),
                delivery("b", delivered, Some("codex"), Some(Reach::Seen), 5, false),
                delivery(
                    "c",
                    delivered,
                    Some("inbox"),
                    Some(Reach::Injected),
                    130,
                    false,
                ),
                delivery(
                    "d",
                    ItemStatus::Queued,
                    None,
                    Some(Reach::Queued),
                    420,
                    true,
                ),
                LocalDelivery {
                    reach: None,
                    since: None,
                    ..delivery("e", delivered, Some("hook"), None, 0, false)
                },
            ],
        };
        let text = receipt.render(Locale::En);
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(
            lines,
            [
                "[senator::a]  acted (inbox)",
                "[senator::b]  seen (codex)",
                "[senator::c]  injected (inbox) for 2m",
                "[senator::d]  queued for 7m; not getting through, its sender and the chair were told",
                "[senator::e]  delivered (hook)",
            ]
        );
        let old: LocalDelivery =
            serde_json::from_str(r#"{"agent":"e","state":"delivered","via":"hook"}"#).unwrap();
        assert_eq!((old.reach, old.since, old.stuck), (None, None, false));
    }

    #[test]
    fn replies_carry_result_or_error() {
        let ok = serde_json::to_string(&Reply::ok(&serde_json::json!({"a": 1}))).unwrap();
        assert_eq!(ok, r#"{"ok":true,"result":{"a":1}}"#);
        let err = serde_json::to_string(&Reply::err(IpcError::bad_request("nope"))).unwrap();
        assert_eq!(
            err,
            r#"{"ok":false,"error":{"code":"bad_request","message":"nope"}}"#
        );
        let ambiguous = IpcError::ambiguous(
            "bob has several agents",
            vec!["claude".parse().unwrap(), "codex".parse().unwrap()],
        );
        let json = serde_json::to_value(Reply::err(ambiguous.clone())).unwrap();
        assert_eq!(json["error"]["code"], "ambiguous_recipient");
        assert_eq!(
            json["error"]["candidates"],
            serde_json::json!(["claude", "codex"])
        );
        let back: Reply = serde_json::from_value(json).unwrap();
        assert_eq!(back.error, Some(ambiguous));
    }

    #[tokio::test]
    async fn read_line_bounds_length() {
        let data = b"hello\nworld";
        let mut r = BufReader::new(&data[..]);
        assert_eq!(read_line(&mut r).await.unwrap().as_deref(), Some("hello"));
        assert!(read_line(&mut r).await.is_err());
        let mut empty = BufReader::new(&b""[..]);
        assert_eq!(read_line(&mut empty).await.unwrap(), None);
    }
}
