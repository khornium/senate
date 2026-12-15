//! The server's HTTP/SSE wire: appends and heartbeats over HTTPS, push over
//! SSE. Developer machines only ever make outbound connections.
//!
//! # Who is calling
//!
//! Every `/v1` route takes `Authorization: Bearer <token>`, and the token
//! names a **person** ([`Me::person`]). A machine never authenticates as an
//! agent. Each thing it does as an agent names that agent's flat
//! [`SenatorName`]: the `from` of an append, [`Heartbeat::agent`], the
//! `senator` of a stream or a cursor. The server accepts the name only when
//! [`Roster::may_act_as`](crate::Roster::may_act_as) does (the person
//! answers for the agent, or nobody does yet; else 403 `forbidden`), and
//! seats the agent on first contact under that person
//! ([`Roster::seat`](crate::Roster::seat)). One person may run several
//! agents this way, each with its own stream, cursors, presence and
//! checkpoints: a seat is a senator on a committee.
//!
//! Guests hold no token. They reach the log through a gateway inside the
//! server, which writes for them as `guest::<platform>/<id>`.
//!
//! # Routes
//!
//! | Method | Path | Body → Response |
//! | --- | --- | --- |
//! | GET  | `/healthz` | → `"ok"` (no auth) |
//! | GET  | `/v1/me` | → [`Me`] |
//! | GET  | `/v1/directory?query=&committee=` | → [`DirectoryReply`] |
//! | GET  | `/v1/memory/search?q=&committees=&limit=` | → [`FederationMemoryReply`] |
//! | POST | `/v1/committees/{committee}/events` | [`NewEvent`] → [`AppendResponse`] |
//! | GET  | `/v1/committees/{committee}/events?after=&limit=` | → [`EventsPage`] |
//! | GET  | `/v1/committees/{committee}/stream?after=&senator=` | → SSE, see below |
//! | GET  | `/v1/committees/{committee}/cursors/{name}?senator=` | → [`Cursor`] |
//! | PUT  | `/v1/committees/{committee}/cursors/{name}?senator=` | [`Cursor`] → [`Cursor`] |
//! | POST | `/v1/committees/{committee}/heartbeat` | [`Heartbeat`] → 204 |
//! | GET  | `/v1/committees/{committee}/search?q=&limit=` | → [`SearchResults`] |
//! | GET  | `/v1/committees/{committee}/brief` | → [`Brief`](crate::Brief) |
//! | GET  | `/v1/committees/{committee}/threads?state=&agent=` | → [`ThreadsPage`] |
//! | GET  | `/v1/committees/{committee}/presence` | → [`PresencePage`] |
//! | GET  | `/v1/committees/{committee}/checkpoints/latest?agent=` | → [`CheckpointRecord`](crate::CheckpointRecord) (404 `not_found` when none) |
//! | GET  | `/v1/committees/{committee}/docket` | → [`DocketPage`](crate::DocketPage) |
//! | GET  | `/v1/resolve?name=&committee=` | → [`Resolved`] |
//! | GET  | `/v1/committees/{committee}/chair` | → [`ChairInfo`] |
//! | PUT  | `/v1/committees/{committee}/chair` | [`SetChair`] → [`ChairInfo`] |
//! | GET  | `/v1/committees/{committee}/seat?senator=` | → [`CommitteeSeatStatus`] |
//! | PUT  | `/v1/committees/{committee}/seat` | [`SetCommitteeSeat`] → [`CommitteeSeatInfo`] |
//! | GET  | `/v1/secretaries` | → [`Secretaries`] |
//! | PUT  | `/v1/secretaries/{senator}` | [`SetSecretaries`] → [`Secretaries`] |
//! | PUT  | `/v1/secretary-teams/{person}/session` | [`SetSecretarySession`](crate::secretary_work::SetSecretarySession) → [`Secretaries`] |
//! | POST | `/v1/secretary-teams/work` | [`SecretaryWorkRequest`](crate::secretary_work::SecretaryWorkRequest) → [`SecretaryWorkReply`](crate::secretary_work::SecretaryWorkReply) |
//! | GET  | `/v1/children` | → [`Vec<ChildSenate>`](ChildSenate) |
//! | PUT  | `/v1/children/{name}` | [`RegisterChild`] → [`ChildSenate`] |
//! | PUT  | `/v1/children/{name}/seats` | [`ChildSeats`] → [`ChildSenate`] |
//!
//! A senator is named in a query, never in a path segment: `?agent=claude`.
//!
//! # Resolving a qualified name
//!
//! `GET /v1/resolve` answers for this Senate alone ([`ResolveQuery`],
//! [`Resolved`]): whether a qualified name ([`Locator`]) is here, and where;
//! or that it is not, so the caller asks the Senate above
//! ([`Resolved::Elsewhere`]). There is no central registry: a developer
//! machine walks outward, nearest first, asking each Senate it knows in
//! turn. A Senate's own name is [`Me::senate`].
//!
//! # Appends
//!
//! The `from` of an append is a senator the caller may act as. Every
//! senator in its `to` could sit in this Senate (a listed person, or an
//! agent no other person answers for); else 400 `bad_request`. Its `to`
//! may hold `senator::*`; the server resolves it against the agents on the
//! committee before the event is stored
//! ([`Roster::resolve_recipients_among`](crate::Roster::resolve_recipients_among)),
//! so the event that comes back names concrete senators. When several
//! agents could get it the append is refused with 409
//! [`code::AMBIGUOUS_RECIPIENT`] and the candidates in
//! [`ApiError::candidates`]: the sender names one and tries again.
//!
//! # Writing as the Speaker
//!
//! An append `from: speaker` is accepted only when the Speaker's seat
//! ([`Me::speaker`]) is held by a senator and the authenticated person
//! answers for it ([`Roster::seat_held_by`](crate::Roster::seat_held_by)):
//! the session presiding over the Senate does the Speaker's work over HTTP.
//! It may then write what only the Speaker writes (triage verdicts, the
//! output level, the brief's top, takeover, provisional answers) and speak
//! `on_behalf_of` a senator of this Senate or a guest; not work runs (the
//! built-in Speaker's alone), not a `decision` (people decide), and not
//! what only the server writes. Anyone else is 403 `forbidden`. The event
//! is stored `from: speaker`, exactly as the built-in Speaker's would be.
//!
//! # A message for whichever agent
//!
//! When `to` holds `senator::*`, several agents are on the committee, the
//! sender is not an agent (it cannot be expected to know them), and a
//! senator holds the Speaker's seat, the message is stored addressed to
//! `speaker` instead, with [`meta::PICK`](crate::meta::PICK) naming the
//! candidates: the Speaker routes it (see [`crate::docket`]). An agent
//! sender is refused with the candidates as below.
//!
//! Appends a senator may not make: `binding`, `presence` and `chat` (those
//! are written by server components), any event carrying
//! [`meta::BRIEF_TOP`](crate::meta::BRIEF_TOP),
//! [`meta::TRIAGE`](crate::meta::TRIAGE),
//! [`meta::OUTPUT_LEVEL`](crate::meta::OUTPUT_LEVEL),
//! [`meta::WORK`](crate::meta::WORK) or
//! [`meta::PROVISIONAL`](crate::meta::PROVISIONAL) (the Speaker's),
//! `decision` from an agent (agents propose a decision as a `note` with
//! [`meta::PROPOSAL`](crate::meta::PROPOSAL); people decide), and
//! `checkpoint` from anyone but an agent. Each is 403 `forbidden`.
//!
//! A `checkpoint` must carry a [`CheckpointPayload`](crate::CheckpointPayload)
//! in [`meta::CHECKPOINT`](crate::meta::CHECKPOINT) that passes its `check`
//! (branch and commit named, at most
//! [`MAX_CHECKPOINT_BYTES`](crate::continuity::MAX_CHECKPOINT_BYTES)); else
//! 400 `bad_request`. [`meta::COMPANION`](crate::meta::COMPANION) is accepted
//! only on an `answer` from an agent (400 otherwise).
//!
//! A `status` append must be in the thread of a task (a root `question` or
//! `request` addressed to an agent; else 400 `bad_request`), carry a
//! [`StatusPayload`](crate::task::StatusPayload) that passes its `check`
//! (else 400), and, from an agent, be in a thread addressed to that very
//! agent and carry no `takeover` (only people take over); else 403. An
//! escalation is such a status: `suspended` with `escalated_to`.
//!
//! # Presence
//!
//! Presence is the server's, and it is per agent: `presence` events come
//! from `committee`, one per transition, and `GET .../presence` gives each
//! agent's current state with `lag` = the committee's head minus the
//! delivered cursor of that agent's latest heartbeat.
//!
//! # The stream
//!
//! First every stored event with `seq > after` (or `> Last-Event-ID` when
//! the header is present, which wins), in order, then live events as they
//! commit. Each log event is an SSE message with `event: event`,
//! `id: <seq>`, `data: <Event JSON>`. A keepalive `event: ping` with
//! `data: <RFC 3339 server time>` is sent every [`SSE_PING_SECS`]. The
//! stream carries the whole committee log; the bridge decides what to push
//! (directed) and what waits for catch-up. A stream opened with `senator`
//! naming an agent is that agent's connection, and counts for its presence.
//!
//! The Speaker's office is in no committee's log, so the stream says it
//! beside the events: an `event: office` message with no `id` and
//! `data: <Office JSON, or null>`, first when the stream opens and again
//! whenever the office changes (the Speaker's secretaries set). It is what
//! [`Me::office`] would say at that moment; a client that keeps the rest of
//! `/v1/me` asks for it again when the office it is told differs from the
//! one it has. A client ignores the message types it does not know.
//!
//! # Epochs and cursors
//!
//! Every `/v1` response carries the log's epoch in the [`EPOCH_HEADER`]
//! header (also in [`Me::epoch`]). Seqs are only comparable within one epoch:
//! when it changes, the log was reset and a client must drop every cursor it
//! holds for it. A stream or page request whose `after` / `Last-Event-ID` is
//! beyond the committee's head is answered 409 `cursor_ahead`, which is the
//! same fact discovered from the other side.
//!
//! Cursors are per senator: `cursors/{name}` reads and writes the cursor
//! owned by the `senator` in the query (the authenticated person when it is
//! absent), so the `delivered` cursors of two agents of one person never
//! collide. A cursor never set reads as `{"seq": 0}`.
//!
//! Errors are a non-2xx status with an [`ApiError`] body.

mod discovery;
pub use discovery::*;
mod governance;
pub use governance::*;

use serde::{Deserialize, Serialize};

use crate::address::Address;
use crate::chair::ChairSource;
use crate::continuity::{AgentPresence, PresenceState};
use crate::event::{Event, NewEvent, StatusState};
use crate::ids::{CommitteeId, Name, Seq};
use crate::locator::Locator;
use crate::roster::{DEFAULT_SENATE_NAME, Office, People, PersonNames, ResolveError, SpeakerSeat};
use crate::senate::SenatePath;
use crate::senator::SenatorName;
use crate::senator_id::SenatorId;
use crate::task::ThreadSummary;

/// Response header naming the log's epoch (see the module docs).
pub const EPOCH_HEADER: &str = "x-senate-epoch";
/// Optional request header carrying the calling agent session's committee id,
/// used by the server to isolate private committees from outside-committee
/// agents owned by the same person.
pub const CALLER_COMMITTEE_HEADER: &str = "x-senate-caller-committee";

pub const SSE_EVENT: &str = "event";
pub const SSE_PING: &str = "ping";
/// The Speaker's office, on every stream (see the module docs).
pub const SSE_OFFICE: &str = "office";
/// Authorized conference subscriptions, separate from the committee cursor.
pub const SSE_CONFERENCES: &str = "conferences";
pub const WATCH_CONFERENCES_HEADER: &str = "x-senate-watch-conferences";
pub const SSE_PING_SECS: u64 = 15;
/// Upper bound the server applies to `limit`.
pub const MAX_PAGE: usize = 500;
pub const DEFAULT_PAGE: usize = 100;

/// Cursor names the bridge uses. `delivered`: highest seq the bridge has
/// durably received. `read`: highest seq an agent's catch-up returned.
pub const CURSOR_DELIVERED: &str = "delivered";
pub const CURSOR_READ: &str = "read";

pub const HEALTH_PATH: &str = "/healthz";
pub const ME_PATH: &str = "/v1/me";

pub fn events_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/events")
}

pub fn stream_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/stream")
}

pub fn cursor_path(committee: &CommitteeId, name: &str) -> String {
    format!("/v1/committees/{committee}/cursors/{name}")
}

pub fn heartbeat_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/heartbeat")
}

pub fn search_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/search")
}

pub fn memory_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/memory")
}

pub fn brief_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/brief")
}

pub fn threads_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/threads")
}

/// `GET .../batch-context`: what a bridge re-checks a batch dispatch
/// against just before it delivers it ([`crate::BatchContext`]).
pub fn batch_context_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/batch-context")
}

/// `GET .../seat-grants`: folded seat grants on a committee
/// ([`crate::seat_grant::SeatGrantsPage`]).
pub fn seat_grants_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/seat-grants")
}

pub fn presence_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/presence")
}

/// Takes the agent as [`CheckpointQuery`].
pub fn latest_checkpoint_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/checkpoints/latest")
}

/// `GET .../checkpoints/latest`: whose. A checkpoint is one agent's, so the
/// agent is named in full; a person's handle is not enough.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointQuery {
    pub agent: SenatorName,
}

pub fn docket_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/docket")
}

pub const RESOLVE_PATH: &str = "/v1/resolve";
pub const SECRETARIES_PATH: &str = "/v1/secretaries";
pub const CHILDREN_PATH: &str = "/v1/children";

pub fn chair_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/chair")
}

pub fn committee_seat_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/seat")
}

pub fn committee_archive_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/archive")
}

pub fn committee_visibility_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/visibility")
}

pub fn committee_seat_policy_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/seat-policy")
}

/// `GET`/`PUT /v1/committees/{committee}/bot-seats`: a committee's external
/// bot seats ([`crate::ExternalBotSeat`]).
pub fn external_bot_seats_path(committee: &CommitteeId) -> String {
    format!("/v1/committees/{committee}/bot-seats")
}

pub fn secretaries_of_path(senator: &SenatorName) -> String {
    format!("{SECRETARIES_PATH}/{senator}")
}

pub fn secretary_session_path(principal: &SenatorName) -> String {
    format!("/v1/secretary-teams/{principal}/session")
}

pub const SECRETARY_WORK_PATH: &str = "/v1/secretary-teams/work";
pub const SECRETARY_REMINDERS_PATH: &str = "/v1/secretary-reminders";

pub fn child_path(name: &Name) -> String {
    format!("{CHILDREN_PATH}/{name}")
}

pub fn child_seats_path(name: &Name) -> String {
    format!("{CHILDREN_PATH}/{name}/seats")
}

/// `GET` / `PUT .../chair`: a committee's chair and how it was found
/// ([`crate::chair`]). `chair` is `None` for a committee with no event yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChairInfo {
    pub committee: CommitteeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chair: Option<SenatorName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ChairSource>,
}

/// `PUT .../chair`: make `senator` the committee's chair. Allowed for a
/// principal of the Senate and for the Speaker's office.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetChair {
    pub senator: SenatorName,
}

/// An explicit seat change by the agent's owner or the Speaker's office.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetCommitteeSeat {
    pub senator: SenatorName,
    pub action: crate::CommitteeSeatAction,
    /// Reuse the id when retrying the operation.
    pub id: crate::EventId,
    /// The senator acting for the Speaker's office on this call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acted_by: Option<SenatorName>,
    /// With a join by the agent's owner: the duty the agent takes its seat
    /// with ([`crate::duty`]). Read only by a Senate whose
    /// [`crate::SeatDutyPolicy`] requires one, and only for a seat that is
    /// new to the committee and has no duty there: the server checks it
    /// ([`crate::check_duty_quality`]) and writes it as the seat's duty
    /// before seating the agent. A seat already known, and every other
    /// Senate, ignores it. `None` from an older client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duty: Option<String>,
    /// With an unseat: keep the senator's aliases on this committee instead of
    /// releasing them. Defaults to `false` (unseating frees the seat's aliases
    /// on this committee so they do not stay occupied).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_alias: bool,
}

/// The current explicit state, including after replay of an older operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitteeSeatInfo {
    pub committee: CommitteeId,
    pub senator: SenatorName,
    pub action: crate::CommitteeSeatAction,
    pub seq: Seq,
    pub duplicate: bool,
    /// Aliases on this committee released by an unseat.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_aliases: Vec<SenatorName>,
}

/// `PUT /v1/committees/{committee}/archive`: archive or unarchive it. Only
/// the Speaker in person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetCommitteeArchive {
    pub archived: bool,
    /// Reuse the id when retrying the operation.
    pub id: crate::EventId,
}

/// A committee's archive state after [`SetCommitteeArchive`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitteeArchiveInfo {
    pub committee: CommitteeId,
    pub archived: bool,
    /// The event that changed it; `None` when it already was so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<Seq>,
}

/// `PUT /v1/committees/{committee}/visibility`: set a committee's public vs
/// private visibility and allowlisted members.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetCommitteeVisibility {
    pub private: bool,
    /// Full allowlist while `private` is `true` (the owner is always kept).
    /// When `None` and already private, preserves the existing allowlist; when
    /// newly made private with `None`, defaults to `[caller]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub members: Option<Vec<Name>>,
    /// Reuse the id when retrying the operation.
    pub id: crate::EventId,
}

/// A committee's visibility state (public vs private, owner, and allowlist).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitteeVisibilityInfo {
    pub committee: CommitteeId,
    pub private: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<Name>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<Name>,
    /// The event that set this state; `None` when default public or unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<Seq>,
}

/// Whether an explicit unseat currently bars the senator from this committee.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitteeSeatStatus {
    pub unseated: bool,
}

/// `PUT /v1/committees/{committee}/seat-policy`: set or clear (`policy: None`)
/// a committee's runtime seat admission & duplicate-duty policy override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetCommitteeSeatPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<crate::CommitteeSeatPolicy>,
    /// Reuse the id when retrying the operation.
    pub id: crate::EventId,
}

/// `PUT /v1/committees/{committee}/bot-seats`: register (or re-register) an
/// external bot seat, or unseat one. The server stamps the authenticated
/// person as `registered_by` / `by`, and sets the generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetExternalBotSeat {
    pub change: crate::ExternalBotSeatChange,
    /// Reuse the id when retrying the operation.
    pub id: crate::EventId,
}

/// What a [`SetExternalBotSeat`] recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalBotSeatInfo {
    pub committee: CommitteeId,
    /// The change as recorded (a registration with its generation).
    pub change: crate::ExternalBotSeatChange,
    pub seq: Seq,
    #[serde(default)]
    pub duplicate: bool,
}

/// `GET /v1/committees/{committee}/bot-seats`: the seated external bots,
/// expired ones included (each says when it expires).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalBotSeatsPage {
    pub committee: CommitteeId,
    #[serde(default)]
    pub seats: Vec<crate::ExternalBotSeat>,
}

/// Effective seat policy for one committee, alongside its runtime override and
/// static server default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitteeSeatPolicyInfo {
    pub committee: CommitteeId,
    pub effective: crate::CommitteeSeatPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_policy: Option<crate::CommitteeSeatPolicy>,
    pub default_policy: crate::CommitteeSeatPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<Name>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<Seq>,
}

/// `GET /v1/secretaries`: every secretary relation, principal → its
/// secretaries in order.
pub type Secretaries = std::collections::BTreeMap<SenatorName, Vec<SenatorName>>;

pub use crate::roster::ExecutionProxyGrant;

/// `PUT /v1/secretaries/{senator}`: `senator`'s secretaries, in order
/// (empty removes them). `POST` at the same path appends new secretaries
/// in order. Allowed for the senator itself, the principal
/// that runs it, and the Speaker's office; refused for anyone else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetSecretaries {
    pub secretaries: Vec<SenatorName>,
    /// Optional execution proxy grants (subset of `secretaries`); `None` keeps
    /// existing grants for retained secretaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_proxies: Option<Vec<ExecutionProxyGrant>>,
    /// Writing for the Speaker's office: who acts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acted_by: Option<SenatorName>,
}

/// How often a child uplink polls its parent and declares its seats.
pub const UPLINK_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// Longest reconnect backoff after a child fails to register with its parent.
pub const MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(60);

/// A child Senate registered with this one: its name, and its Speaker (a
/// principal of this Senate, who registered it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildSenate {
    pub name: Name,
    pub speaker: SenatorName,
    /// The seats the child last declared ([`ChildSeats`]): every senator
    /// on each committee it shares with this Senate, with its duty and
    /// presence there. Only seats cross upward, never content.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seats: Vec<ChildSeat>,
    /// When the child last declared its seats; `None` since this server
    /// started until it does, and nothing is known of it then. Older than
    /// [`PRESENCE_DISCONNECTED_SECS`](crate::continuity::PRESENCE_DISCONNECTED_SECS),
    /// the child is offline ([`ChildSenate::is_offline`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<chrono::DateTime<chrono::Utc>>,
}

impl ChildSenate {
    /// A child just registered: no seats declared yet.
    pub fn new(name: Name, speaker: SenatorName) -> Self {
        Self {
            name,
            speaker,
            seats: Vec::new(),
            last_seen: None,
        }
    }

    /// Whether the child has declared its seats recently enough to count
    /// as online at `now`.
    pub fn is_online(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        self.last_seen.is_some_and(|seen| {
            now.signed_duration_since(seen).num_seconds()
                < crate::continuity::PRESENCE_DISCONNECTED_SECS as i64
        })
    }

    /// Whether the child is known to be offline at `now`: it declared its
    /// seats once and has not for too long. One that never has (since this
    /// server started, or because it runs a build from before seats were
    /// declared) is neither online nor known to be offline.
    pub fn is_offline(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        self.last_seen.is_some() && !self.is_online(now)
    }
}

/// One seat a child Senate declares to its parent: a senator on one of
/// its committees, with its duty and presence there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildSeat {
    /// Basename only, never the session's full working path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Short git branch when HEAD is attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub committee: CommitteeId,
    pub senator: SenatorName,
    /// The senator's alias on that committee in the child, when it has
    /// one: how people are shown the seat. Display only; a relay still
    /// names `senator`. A child from before aliases crossed sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<SenatorName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duty: Option<String>,
    pub presence: PresenceState,
    /// The absent senator paused the session and is expected to resume it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
}

/// `PUT /v1/children/{name}/seats`: the child's whole set of declared
/// seats, sent by its machine on every poll, authenticated as its Speaker.
/// It replaces the last one and marks the child seen.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ChildSeats {
    pub seats: Vec<ChildSeat>,
}

/// `PUT /v1/children/{name}`: register a child Senate, authenticated as
/// its Speaker. `speaker` is the child's Speaker as the child names it:
/// `/<this Senate's path>::senator::<principal>`; the principal must be on
/// this Senate's roster and be who authenticated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterChild {
    pub speaker: SenatorId,
}

/// `GET /v1/resolve`: is `name` here?
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveQuery {
    /// The qualified name, in its strict form.
    pub name: Locator,
    /// The committee the writer stands on: a name with no committee is
    /// on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committee: Option<CommitteeId>,
}

/// What one Senate answers for a qualified name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "found", rename_all = "snake_case")]
pub enum Resolved {
    /// It is in this Senate: `address` on `committee`. `locator` is the
    /// name with this Senate's path and the committee filled in.
    Here {
        locator: Locator,
        committee: CommitteeId,
        address: Address,
    },
    /// It is not in this Senate: ask the Senate above, if there is one.
    Elsewhere,
    /// Several things here answer to it; name one of `candidates`.
    Ambiguous { candidates: Vec<Locator> },
    /// It names something here that does not exist (a senator nobody
    /// knows on a committee that does).
    Unknown { reason: String },
}

/// `GET .../presence`: every agent with a presence on the committee, by path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresencePage {
    pub agents: Vec<AgentPresence>,
    /// The committee's head the lags are measured against.
    pub head: Seq,
    /// Every seat's duty on the committee ([`crate::duty`]), including
    /// seats with no presence yet.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub duties: std::collections::BTreeMap<SenatorName, String>,
}

/// `GET .../threads`. Without `state`, every task thread; with `agent`, only
/// those addressed to that agent.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ThreadsQuery {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_discussions: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Seq>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<StatusState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<SenatorName>,
}

/// Longest in their state first (see [`TaskBoard::threads`](crate::TaskBoard::threads)).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadsPage {
    pub threads: Vec<ThreadSummary>,
    /// The last seq folded in.
    pub head: Seq,
}

/// `POST .../events` body is a [`NewEvent`]; its `committee` must equal the
/// path's. Re-posting an event `id` already stored returns that event with
/// `duplicate: true`.
pub type AppendRequest = NewEvent;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppendResponse {
    /// As stored: `to` holds concrete senators, whatever was sent.
    pub event: Event,
    pub duplicate: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EventsQuery {
    #[serde(default)]
    pub after: Seq,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventsPage {
    pub events: Vec<Event>,
    /// True when more events exist after the last one returned.
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StreamQuery {
    #[serde(default)]
    pub after: Seq,
    /// The agent this stream is the connection of. Absent: the person is
    /// only reading, and no agent's presence follows from the stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub senator: Option<SenatorName>,
}

/// `GET` / `PUT .../cursors/{name}`: whose cursor.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CursorQuery {
    /// Absent: the authenticated person's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub senator: Option<SenatorName>,
    /// Read the cursor without claiming ownership or taking a seat.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub peek: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub seq: Seq,
}

/// One agent's bridge saying it is alive. Leases and presence hang on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heartbeat {
    /// Basename only, never the session's full working path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Short git branch when HEAD is attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The agent whose heartbeat this is. A machine running two agents for
    /// one person sends two.
    pub agent: SenatorName,
    /// That agent's sessions currently bound to the committee.
    pub sessions: u32,
    /// The agent's delivered cursor for the committee.
    pub cursor: Seq,
    /// The bridge stopped following the committee for the agent: no
    /// session of it is bound there any more (it ended, or `senate session stop`
    /// stopped it). The agent is away from now on, not once the presence
    /// threshold passes; its next ordinary heartbeat brings it back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left: bool,
    /// With `left`: the agent was paused (`senate session stop`), not
    /// stopped, and is expected back. Its presence is written `absent` at
    /// once with `paused` set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    /// Whether any of those sessions can be woken by a push (hosted,
    /// a Codex app-server, managed ACP); `Some(false)` when all of them run
    /// outside Senate and only pull. The server stamps it on the agent's
    /// presence ([`crate::PresencePayload::hosted`]). `None` from an older
    /// bridge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosted: Option<bool>,
}

/// Upper bound the server applies to a search `limit`.
pub const MAX_SEARCH: usize = 50;
pub const DEFAULT_SEARCH: usize = 10;

/// `GET .../search`. An empty `q` (after trimming) is 400 `bad_request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchQuery {
    pub q: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// Each query term matches a case-insensitive substring of the body.
/// [`Hub::search`](crate::Hub::search) returns newest first (descending `seq`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchResults {
    pub events: Vec<Event>,
}

/// `GET .../memory`: the committee's memory points matching `q`, best first
/// ([`Hub::memory_search`](crate::Hub::memory_search)); without `q`, the
/// newest. Points no longer in force only with `all`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MemoryQuery {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub q: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryResults {
    pub points: Vec<crate::memory::MemoryHit>,
}

/// `GET /v1/aliases`, the Senate-wide view older bridges read: each alias
/// that stands for one agent, wherever it is
/// ([`crate::alias::CommitteeAliases::flat`]). `GET /v1/committee-aliases`
/// is the whole table.
pub type SenatorAliases = std::collections::BTreeMap<SenatorName, SenatorName>;

/// `PUT /v1/aliases/{primary}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetAlias {
    pub alias: SenatorName,
    /// A configured pin supplies an initial alias. An explicit choice takes precedence.
    #[serde(default)]
    pub initial: bool,
    /// The committee the alias is on. An older bridge sends none: the
    /// agent's only committee is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committee: Option<CommitteeId>,
    /// Who in the Speaker's office sets it, for an agent the authenticated
    /// person does not run. The office names an agent; it does not take it
    /// over: the agent keeps its owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acted_by: Option<SenatorName>,
}

/// `DELETE /v1/aliases/{primary}/{alias}` query.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemoveAlias {
    /// Only on this committee; without one, on every committee.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committee: Option<CommitteeId>,
    /// Who in the Speaker's office removes it, for an alias of an agent
    /// someone else runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acted_by: Option<SenatorName>,
}

/// `GET /v1/me`: who the token is, and which Senate answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Me {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub managed_senators: Vec<crate::managed::Status>,
    /// The authenticated person.
    pub person: Name,
    /// This Senate's name (`senate` when its configuration gives none; a
    /// server that does not say is taken to be that one).
    #[serde(default = "default_senate_name")]
    pub senate: Name,
    /// The path of the Senate above, when this Senate knows it. Absent: no
    /// Senate above, or none it knows of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SenatePath>,
    /// Who works the Speaker's desk first, as the older single seat (the
    /// built-in session, or an agent); absent when nobody does. Kept for
    /// older readers: [`Me::office`] says it all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<SpeakerSeat>,
    /// The Speaker's office: who the Speaker is (a senator id, and what
    /// kind of senator), and who works its desk, in order. A bridge gives
    /// the session of an agent working the desk the presiding tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub office: Option<Office>,
    /// The child Senates registered with this one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<ChildSenate>,
    /// The handles of this Senate's people: every senator not among them is
    /// an agent. A reader that folds the log (a bridge's task board) tells
    /// people from agents by it.
    #[serde(default)]
    pub people: People,
    /// What those people are called where it is not their handle
    /// (`weidehong` → `魏德宏`): a bridge shows an agent the name beside
    /// the handle, which stays the address. An older server says none.
    #[serde(default, skip_serializing_if = "PersonNames::is_empty")]
    pub person_names: PersonNames,
    /// The agents this person answers for, seated in this Senate now. May
    /// be none, one or several; an agent not listed is seated when it first
    /// connects.
    #[serde(default)]
    pub agents: Vec<SenatorName>,
    /// Committees this person can join: every committee that has at least
    /// one event and is not archived; empty means none exist yet.
    #[serde(default)]
    pub committees: Vec<CommitteeId>,
    /// The archived committees: hidden, readable, taking no new threads.
    /// An older server says none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub archived: Vec<CommitteeId>,
    /// Private committees visible to this caller, with their owner and
    /// allowlisted members. An older server says none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub private: Vec<CommitteeVisibilityInfo>,
    /// The log's epoch; see the module docs.
    #[serde(default)]
    pub epoch: String,
    /// Whether a Speaker on this server judges task roots (writes the
    /// `meta.triage` verdict a bridge holds a root for, see
    /// [`crate::task`]): only the built-in Speaker does
    /// ([`SpeakerSeat::triages`]). False where nothing does: no Speaker, or
    /// a Speaker held by a senator, whose session may be closed and has no
    /// triage duty. A bridge then delivers a root at once instead of waiting
    /// for a verdict that may never come. A server that does not say is
    /// taken to judge, as every server once did.
    #[serde(default = "judged_by_default")]
    pub triaged: bool,
    /// The version of Senate the server runs (`0.4.0`). Absent from a
    /// server older than the field: its version is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Whether this Senate asks its agents' seats to declare a duty
    /// ([`crate::SeatDutyPolicy`]). A server that does not say asks for
    /// none.
    #[serde(default, skip_serializing_if = "crate::SeatDutyPolicy::is_off")]
    pub seat_duty_policy: crate::SeatDutyPolicy,
}

impl Me {
    /// This Senate's path from the root: its parent's, then its own name.
    /// A Senate that names no parent is a root.
    pub fn senate_path(&self) -> SenatePath {
        let top = || SenatePath::top(self.senate.clone()).unwrap_or_else(|_| default_senate_path());
        match &self.parent {
            Some(parent) => parent
                .clone()
                .absolute()
                .child(self.senate.clone())
                .unwrap_or_else(|_| top()),
            None => top(),
        }
    }
}

fn default_senate_name() -> Name {
    Name::new(DEFAULT_SENATE_NAME).unwrap_or_else(|_| unreachable!("a valid name"))
}

fn default_senate_path() -> SenatePath {
    SenatePath::top(default_senate_name()).unwrap_or_else(|_| unreachable!("a valid path"))
}

fn judged_by_default() -> bool {
    true
}

/// The stable machine codes of [`ApiError::code`].
pub mod code {
    pub const UNAUTHORIZED: &str = "unauthorized";
    pub const FORBIDDEN: &str = "forbidden";
    pub const NOT_FOUND: &str = "not_found";
    pub const BAD_REQUEST: &str = "bad_request";
    pub const CONFLICT: &str = "conflict";
    pub const CURSOR_AHEAD: &str = "cursor_ahead";
    /// `senator::*` and several agents could get it;
    /// [`ApiError::candidates`](super::ApiError::candidates) lists them.
    pub const AMBIGUOUS_RECIPIENT: &str = "ambiguous_recipient";
    /// A qualified name that several things answer to;
    /// [`ApiError::locators`](super::ApiError::locators) lists them.
    pub const AMBIGUOUS_NAME: &str = "ambiguous_name";
    /// A person's message for a seat that is not in this Senate nor in a
    /// child registered with it: the person's own machine posts it to the
    /// Senate above.
    pub const ELSEWHERE: &str = "elsewhere";
    pub const INTERNAL: &str = "internal";
    /// Too many requests (an order intake grant over its rate, or a full
    /// pending pool); `Retry-After` says when to try again.
    pub const RATE_LIMITED: &str = "rate_limited";
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    /// One of [`code`]. A client treats a code it does not know by its HTTP
    /// status.
    pub code: String,
    /// For whoever is debugging the client. English; not shown to people as
    /// it is.
    pub message: String,
    /// With [`code::AMBIGUOUS_RECIPIENT`]: the agents to choose from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<SenatorName>,
    /// With [`code::AMBIGUOUS_NAME`]: the qualified names to choose from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locators: Vec<Locator>,
}

impl ApiError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            candidates: Vec::new(),
            locators: Vec::new(),
        }
    }
}

/// How a wildcard that could not be resolved is refused: several agents is
/// [`code::AMBIGUOUS_RECIPIENT`] with the candidates, none and nobody to
/// receive it instead is [`code::BAD_REQUEST`].
impl From<&ResolveError> for ApiError {
    fn from(err: &ResolveError) -> Self {
        match err {
            ResolveError::Ambiguous { candidates } => Self {
                code: code::AMBIGUOUS_RECIPIENT.to_string(),
                message: err.to_string(),
                candidates: candidates.clone(),
                locators: Vec::new(),
            },
            ResolveError::NoAgent => Self::new(code::BAD_REQUEST, err.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roster::{Principal, Roster, SeatedAgent};
    use serde_json::json;

    fn c() -> CommitteeId {
        CommitteeId::new("refund-v2").unwrap()
    }

    fn path(s: &str) -> SenatorName {
        s.parse().unwrap()
    }

    #[test]
    fn a_child_seat_alias_is_additive_on_the_wire() {
        let old = json!({"committee": "refund-v2", "senator": "claude-1", "presence": "online"});
        let seat: ChildSeat = serde_json::from_value(old.clone()).unwrap();
        assert!(!seat.paused);
        assert_eq!(seat.alias, None, "a child from before aliases sends none");
        assert_eq!(
            serde_json::to_value(&seat).unwrap(),
            old,
            "none is not sent"
        );
        let aliased = ChildSeat {
            dir: Some("Repo".into()),
            branch: Some("feat/ui".into()),
            alias: Some(path("refund-dev")),
            presence: PresenceState::Absent,
            paused: true,
            ..seat
        };
        let wire = serde_json::to_value(&aliased).unwrap();
        assert_eq!(wire["paused"], true);
        assert_eq!(wire["alias"], "refund-dev");
        assert_eq!(serde_json::from_value::<ChildSeat>(wire).unwrap(), aliased);
    }

    #[test]
    fn routes_are_under_committees() {
        assert_eq!(events_path(&c()), "/v1/committees/refund-v2/events");
        assert_eq!(
            cursor_path(&c(), CURSOR_DELIVERED),
            "/v1/committees/refund-v2/cursors/delivered"
        );
        assert_eq!(
            latest_checkpoint_path(&c()),
            "/v1/committees/refund-v2/checkpoints/latest"
        );
        for p in [
            events_path(&c()),
            stream_path(&c()),
            heartbeat_path(&c()),
            search_path(&c()),
            brief_path(&c()),
            threads_path(&c()),
            presence_path(&c()),
        ] {
            assert!(p.starts_with("/v1/committees/refund-v2/"), "{p}");
            crate::testing::assert_senate_vocabulary(&p);
        }
    }

    #[test]
    fn everything_done_as_an_agent_names_the_agent() {
        let hb: Heartbeat = serde_json::from_value(json!({
            "agent": "claude", "sessions": 2, "cursor": 40
        }))
        .unwrap();
        assert_eq!(hb.agent, path("claude"));
        // A heartbeat with no agent is nobody's; an owner-prefixed one is
        // not a name.
        assert!(
            serde_json::from_value::<Heartbeat>(json!({ "sessions": 2, "cursor": 40 })).is_err()
        );
        assert!(
            serde_json::from_value::<Heartbeat>(json!({
                "agent": "wendell/claude", "sessions": 2, "cursor": 40
            }))
            .is_err()
        );

        let stream: StreamQuery =
            serde_json::from_value(json!({ "after": 7, "senator": "codex" })).unwrap();
        assert_eq!(stream.senator, Some(path("codex")));
        // A person reading, with no agent behind the stream.
        let reading: StreamQuery = serde_json::from_value(json!({})).unwrap();
        assert_eq!((reading.after, reading.senator), (Seq::ZERO, None));

        let cursor: CursorQuery = serde_json::from_value(json!({ "senator": "claude" })).unwrap();
        assert_eq!(cursor.senator, Some(path("claude")));
        let whose: CheckpointQuery = serde_json::from_value(json!({ "agent": "claude" })).unwrap();
        assert_eq!(whose.agent, path("claude"));
        assert!(serde_json::from_value::<CheckpointQuery>(json!({})).is_err());
    }

    #[test]
    fn me_names_the_senate_and_the_persons_agents() {
        let old: Me = serde_json::from_value(json!({ "person": "wendell" })).unwrap();
        assert_eq!(old.senate.as_str(), "senate", "an older server is `senate`");
        assert_eq!(old.parent, None);
        assert!(old.agents.is_empty() && old.committees.is_empty());
        assert_eq!(old.epoch, "");
        assert_eq!(old.speaker, None, "an older server names no Speaker");
        assert!(old.person_names.is_empty(), "an older server names no one");
        assert!(
            old.triaged,
            "a server that does not say judges, as all once did"
        );
        assert_eq!(
            old.seat_duty_policy,
            crate::SeatDutyPolicy::Off,
            "a server that does not say asks no seat for a duty"
        );
        // An older server's `presider` is ignored.
        assert!(
            serde_json::from_value::<Me>(json!({ "person": "wendell", "presider": "x/y" })).is_ok()
        );

        let me = Me {
            managed_senators: vec![],
            person: Name::new("wendell").unwrap(),
            senate: Name::new("north-desk").unwrap(),
            parent: Some("acme".parse().unwrap()),
            people: People::new([Name::new("wendell").unwrap()]),
            person_names: PersonNames::new([(Name::new("wendell").unwrap(), "魏德宏".into())]),
            speaker: Some(SpeakerSeat::Senator(path("claude"))),
            office: None,
            children: Vec::new(),
            agents: vec![path("claude"), path("codex")],
            committees: vec![c()],
            archived: Vec::new(),
            private: Vec::new(),
            epoch: "e1".into(),
            triaged: false,
            version: Some("0.4.0".into()),
            seat_duty_policy: crate::SeatDutyPolicy::Off,
        };
        let value = serde_json::to_value(&me).unwrap();
        assert!(
            value.get("seat_duty_policy").is_none(),
            "off is not written: an older reader sees what it always saw"
        );
        let asking = Me {
            seat_duty_policy: crate::SeatDutyPolicy::Require,
            ..me.clone()
        };
        let told = serde_json::to_value(&asking).unwrap();
        assert_eq!(told["seat_duty_policy"], "require");
        assert_eq!(serde_json::from_value::<Me>(told).unwrap(), asking);
        assert_eq!(value["senate"], "north-desk");
        assert_eq!(value["parent"], "acme", "as configured");
        assert_eq!(value["people"], json!(["wendell"]));
        assert_eq!(value["person_names"], json!({ "wendell": "魏德宏" }));
        assert_eq!(value["speaker"], json!({ "senator": "claude" }));
        assert_eq!(value["triaged"], false);
        assert_eq!(value["version"], "0.4.0");
        assert_eq!(me.senate_path().to_string(), "/acme/north-desk");
        assert_eq!(old.senate_path().to_string(), "/senate");
        assert_eq!(serde_json::from_value::<Me>(value).unwrap(), me);
    }

    #[test]
    fn an_ambiguous_recipient_is_refused_with_the_candidates() {
        let name = |s: &str| Name::new(s).unwrap();
        let roster = Roster::new(
            vec![Principal::new(name("wendell"))],
            vec![
                SeatedAgent::new(path("claude"), name("wendell")),
                SeatedAgent::new(path("codex"), name("wendell")),
            ],
        )
        .unwrap();
        let to = ["senator::*".parse().unwrap()];
        let refused = ApiError::from(&roster.resolve_recipients(&to).unwrap_err());
        assert_eq!(refused.code, code::AMBIGUOUS_RECIPIENT);
        assert_eq!(refused.candidates, [path("claude"), path("codex")]);
        let value = serde_json::to_value(&refused).unwrap();
        assert_eq!(value["candidates"], json!(["claude", "codex"]));
        assert_eq!(serde_json::from_value::<ApiError>(value).unwrap(), refused);

        let refused = ApiError::from(&ResolveError::NoAgent);
        assert_eq!(refused.code, code::BAD_REQUEST);
        // Other errors carry no candidates, on the wire or off it.
        let plain = ApiError::new(code::FORBIDDEN, "no");
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            json!({ "code": "forbidden", "message": "no" })
        );
    }

    #[test]
    fn a_resolution_says_here_elsewhere_or_which() {
        let q: ResolveQuery = serde_json::from_value(
            json!({ "name": "ledger::senator::codex", "committee": "refund-v2" }),
        )
        .unwrap();
        assert_eq!(q.name.to_string(), "ledger::senator::codex");
        assert_eq!(q.committee, Some(c()));
        let here = Resolved::Here {
            locator: "acme::ledger::senator::codex".parse().unwrap(),
            committee: CommitteeId::new("ledger").unwrap(),
            address: "senator::codex".parse().unwrap(),
        };
        let value = serde_json::to_value(&here).unwrap();
        assert_eq!(value["found"], "here");
        assert_eq!(value["locator"], "acme::ledger::senator::codex");
        assert_eq!(serde_json::from_value::<Resolved>(value).unwrap(), here);
        assert_eq!(
            serde_json::to_value(Resolved::Elsewhere).unwrap(),
            json!({ "found": "elsewhere" })
        );
    }

    #[test]
    fn threads_can_be_asked_for_one_agent() {
        let q: ThreadsQuery =
            serde_json::from_value(json!({ "state": "suspended", "agent": "codex" })).unwrap();
        assert_eq!(q.state, Some(StatusState::Suspended));
        assert_eq!(q.agent, Some(path("codex")));
        assert_eq!(
            serde_json::to_value(ThreadsQuery::default()).unwrap(),
            json!({})
        );
    }
}

/// A server-verified thread operation, sent on the existing event append
/// transport as a status command without a status payload. Older servers
/// reject that shape. The command is consumed and never stored on an event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ThreadOperation {
    Forward {
        to: Locator,
        #[serde(default)]
        authorize: bool,
        #[serde(default)]
        note: Option<String>,
    },
    Authorize {
        #[serde(default)]
        refuse: bool,
    },
    Assign {
        to: Locator,
    },
    ReplyTo {
        to: Locator,
        body: String,
    },
    Close {
        #[serde(default)]
        hold: bool,
        #[serde(default)]
        decision: Option<String>,
        #[serde(default)]
        reason: Option<String>,
    },
}

impl ThreadOperation {
    pub const META_KEY: &'static str = "thread_operation";

    pub fn requires_execution_authority(&self) -> bool {
        matches!(
            self,
            Self::Forward {
                authorize: true,
                ..
            } | Self::Authorize { .. }
        )
    }

    pub fn append_command(
        &self,
        committee: CommitteeId,
        from: Address,
        root: Seq,
        id: crate::EventId,
    ) -> NewEvent {
        NewEvent::new(committee, crate::Kind::Status, from, "")
            .in_thread(root)
            .with_id(id)
            .with_meta(Self::META_KEY, serde_json::json!(self))
    }
}
