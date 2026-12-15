//! Senate contracts.
//!
//! Everything that crosses a crate or process boundary is defined here, once:
//!
//! - [`ids`]: committee ids, name segments, `seq`, event ids.
//! - [`senator`]: [`SenatorName`], one flat name scoped to a Senate: a
//!   person (`wendell`) or an agent (`claude`, `codex`).
//! - [`senate`]: Senate names and [`SenatePath`] (`acme/north-desk`); only
//!   Senates nest.
//! - [`address`]: `senator::<name>`, `senator::*`, `speaker`, `committee`,
//!   `guest::<platform>/<id>`, as stored in an event's fields.
//! - [`senator_id`]: who a senator is: `senator::wendell`,
//!   `/acme::senator::wendell` (a Senate path in an id starts with `/`).
//! - [`locator`]: qualified names, read from the right
//!   (`acme/north-desk::ledger::senator::codex`, `ledger::speaker`), naming a
//!   seat or a Speaker from anywhere.
//! - [`mention`]: the same ids as written in running text, in brackets:
//!   `[senator::claude]`, `[speaker::claude]`, `[ledger::senator::codex]`.
//! - [`batch_plan`]: person-scoped batch authorization and its scope check.
//! - [`alias`]: senator aliases, each on the committee it was given in,
//!   and how a bare or qualified alias resolves.
//! - [`roster`]: who sits in one Senate, the rules that hold for it, who may
//!   act as whom, and what "whichever agent" resolves to.
//! - [`locale`]: the language a text for people is rendered in.
//! - [`event`]: the single envelope of a committee's log, its payloads and
//!   its shared `meta` keys.
//! - [`api`]: the server's HTTP/SSE wire types, shared by server and bridge.
//! - [`hub`]: the in-process seam server-side components (the Speaker, a
//!   gateway) use to append to and observe the log without going over HTTP.
//! - [`surface`]: the seam between the Speaker and a chat-platform gateway.
//! - [`brief`]: the committee brief, derived from the log.
//! - [`continuity`]: checkpoints, presence and leases, kept per agent.
//! - [`duty`]: what each seat does on a committee, folded from the log.
//! - [`docket`]: what awaits a Speaker held by a senator: picks, messages
//!   addressed to it, questions to away agents.
//! - [`task`]: task threads: status, triage, and the board derived from
//!   them.
//! - [`work`]: the Speaker's work runs, branch naming, and reassignment.
//! - [`flatten`]: converting what was stored when senators were paths
//!   (`senator::wendell/claude`) to flat names, once.
//!
//! # The model
//!
//! Only Senates nest. Senators and committees are flat, and both are scoped
//! to one Senate:
//!
//! | Thing | Scope | Shape | Example |
//! | --- | --- | --- | --- |
//! | Senate | its parent Senate | a path of names, parent first | `acme/north-desk` |
//! | Committee | one Senate | flat id | `ledger` |
//! | Senator | one Senate | flat name | `wendell`, `codex` |
//! | Seat | one committee | committee × senator | `ledger::senator::codex` |
//!
//! A **senator** is a person or an agent. No path is inside a senator's
//! name: nothing about who owns it or where it sits. Whether a name is a
//! person's or an agent's is the roster's to say. A **seat** is a senator
//! on a committee, and messages only ever go to seats: each seat has its
//! own sessions, inbox, cursors, presence and checkpoints, so presence,
//! checkpoints, leases and tasks are keyed by committee and
//! [`SenatorName`].
//!
//! The **Speaker** presides and is always backed by a model. Who holds the
//! Speaker's seat is data ([`SpeakerSeat`]): the built-in Speaker, a
//! senator, or nobody.
//!
//! A qualified name ([`Locator`]) says where a seat is; the parts it leaves
//! out come from where the writer stands, nearest first.
//!
//! # Languages
//!
//! Chinese and English are both first-class. Whatever is stored or sent is
//! the same in every language; a function that writes text for people takes
//! a [`Locale`]. See [`locale`].
//!
//! # Wire compatibility
//!
//! Fields are only ever added, never renamed or repurposed; every optional
//! field is `#[serde(default)]` so an older reader accepts a newer writer,
//! and unknown kinds and address forms round-trip through [`Kind::Other`] and
//! [`Address::Other`].

pub mod action;
pub mod address;
pub mod agenda;
pub mod alias;
pub mod api;
pub mod batch_plan;
pub mod brief;
pub mod chair;
pub mod chat_sim;
pub mod committee_seat;
pub mod conference;
pub mod continuity;
pub mod docket;
pub mod duty;
pub mod event;
pub mod external_bot_seat;
pub mod flatten;
pub mod governance;
pub mod hub;
pub mod ids;
pub mod joint;
pub mod locale;
pub mod locator;
pub mod memory;
pub mod mention;
pub mod orchestration;
pub mod proposal;
pub mod roster;
pub mod seat_grant;
pub mod secretary_work;
pub mod senate;
pub mod senator;
pub mod senator_id;
pub mod standing_order;
pub mod surface;
pub mod task;
pub mod work;

pub use action::{
    ActionDispatchPayload, ActionFold, ActionReceipt, ActionSpec, MAX_ACTION_PARAMS,
    action_progress, is_action_dispatch,
};
pub use address::{Address, AddressParseError, Guest, GuestError, MAX_GUEST_ID_LEN};
pub use agenda::{AgendaFold, AgendaRecord, AgendaSpec, AgendaState, MAX_BRIEF_AGENDAS};
pub use api::{ChildSeat, ChildSeats, ChildSenate};
pub use batch_plan::{
    BatchAction, BatchContext, BatchContextQuery, BatchDelivery, BatchDispatch, BatchGrant,
    BatchPlan, BatchPlanRevocation, BatchProgress, BatchReceipt, BatchReceiptPhase, BatchRefusal,
    BatchStage, DeliveryCheck, RULE_BATCH_PLAN, RULE_BATCH_REFUSED, ReconcileReason,
    authorize_dispatch, batch_progress, batch_stage, delivery_check, is_agent_request_in_thread,
    is_dispatch,
};
pub use brief::{Brief, BriefBuilder};
pub use chair::{ChairFold, ChairPayload, ChairSource};
pub use committee_seat::{
    ArchiveFold, CommitteeArchive, CommitteeSeatAction, CommitteeSeatChange, CommitteeSeatPolicy,
    CommitteeSeatPolicyChange, CommitteeSeats, CommitteeVisibility, CommitteeVisibilityState,
    SeatNamingContext, SeatPolicyFold, VisibilityFold,
};
pub use conference::{
    AdjournConferenceRequest, CONFERENCE_PREFIX, ConferenceActionItem, ConferenceDetail,
    ConferenceId, ConferenceInvitePayload, ConferenceList, ConferenceReport,
    ConferenceReportPayload, ConferenceRsvpAction, ConferenceSeatInput, ConferenceState,
    ConferenceSummary, CreateConferenceRequest, FloorState, InvitedSeat, LinkedThread,
    MAX_REPORT_ACTION_ITEMS, MAX_REPORT_DECISIONS, MAX_TOPIC_CHARS, PostConferenceEventRequest,
    PostConferenceEventResponse, SeatStatus, conference_adjourn_path, conference_events_path,
    conference_path, conference_rsvp_path, conference_start_path, conference_stream_path,
    conferences_path, is_conference_stream,
};
pub use continuity::{
    AgentPresence, CheckpointFiles, CheckpointPayload, CheckpointRecord, CheckpointTrigger,
    Checkpoints, PresenceBoard, PresencePayload, PresenceState, manual_pull, presence_event,
    presence_label,
};
pub use docket::{
    Awaiting, CheckpointFacts, DocketItem, DocketPage, PickPayload, SeatFacts, SpeakerDocket,
    awaits_speaker,
};
pub use duty::{
    DuplicateDutyPolicy, DutyFold, DutyPayload, DutyQualityError, DutyQualityReason,
    SeatDutyPolicy, check_duty_quality, dedup_key as duty_dedup_key, duty_template,
    normalize as normalize_duty, seat_duty_exempt,
};
pub use event::{
    BindingAction, BindingPayload, Carried, CarriedHow, Event, ExecutionAuthMode,
    ExecutionAuthPayload, GroupRole, Kind, Mirror, NewEvent, PROPOSAL_DECISION, Refs, Source,
    StatusState, is_companion, is_provisional, is_takeover, meta, thread_participants,
};
pub use external_bot_seat::{
    DEFAULT_BOT_REPLY_TIMEOUT_SECS, ExternalBotSeat, ExternalBotSeatChange, ExternalBotSeatError,
    ExternalBotSeatFold, bot_call_id, bot_call_id_of,
};
pub use governance::GovernanceFold;
pub use hub::{
    Appended, Hub, HubError, MirrorRef, ReassignRefused, reassign_event, reassign_transition,
};
pub use ids::{CommitteeId, EventId, IdError, Name, Seq};
pub use locale::{Locale, LocaleParseError};
pub use locator::{Locator, LocatorParseError, Origin};
pub use memory::{
    Digest, DigestPayload, DigestPoint, DigestTrigger, MemoryFold, MemoryHit, MemoryPayload,
    MemoryPoint, PointKind, Retired,
};
pub use mention::{Found, Mention, MentionParseError};
pub use orchestration::{MAX_HOPS_LIMIT, OrchestrationMeta, OrchestrationStage};
pub use proposal::{
    MAX_PROPOSAL_BODY_BYTES, OrderRejectionNote, ProposalEffect, ProposalFold, ProposalPayload,
    ProposalRecord, ProposalState, ProposalSummary, ProposalVote,
};
pub use roster::{
    Account, AgentOf, DEFAULT_SENATE_NAME, DelegationPresence, ExecutionProxyGrant, Office, People,
    PersonNames, Principal, PrincipalKind, ResolveError, Roster, RosterConfig, RosterError,
    SeatedAgent, SenatorKind, SpeakerName, SpeakerSeat,
};
pub use seat_grant::{
    DEFAULT_GRANT_DAYS, MAX_GRANT_DAYS, MatchedSeatGrant, RULE_SEAT_GRANT, SeatGrant,
    SeatGrantFold, SeatGrantRecord, SeatGrantRevocation, SeatGrantRevokedInfo, SeatGrantStatus,
    SeatGrantsPage, VerifiedSeatGrantRevocation, authorize_event as authorize_seat_grant_event,
    authorize_request as authorize_seat_grant_request, default_grant_ttl, human_request_caller,
    max_grant_ttl, seat_grant_reason, seat_grant_triage,
};
pub use senate::{KEYWORDS, KeywordError, SenatePath, SenatePathError, check_not_keyword};
pub use senator::{SenatorName, SenatorNameError};
pub use senator_id::{SenatorId, SenatorIdParseError};
pub use standing_order::{
    IntakeDispatch, OrderIntake, OrderRunCompletion, OrderRunDispatch, OrderRunOutcome,
    OrderRunPayload, OrderSchedule, OrderScope, OrderState, RunTrigger, StandingOrderFold,
    StandingOrderRecord, StandingOrderSpec, is_automation_sender,
};
pub use surface::{
    AdoptedGroup, AnnouncementSection, Card, ChatSurface, CreatedGroup, DirectReply, NewGroup,
    PostTarget, Posted, SurfaceError, UnboundMention,
};
pub use task::{
    ArtifactRef, Attention, CommissionBucket, CommissionRoot, CommissionSignal,
    CommissionSignalKind, Directed, Escalation, ForwardedRequestState, Link, LinkedTaskSummary,
    MAX_ARTIFACT_LABEL_CHARS, MAX_ARTIFACT_VALUE_CHARS, MAX_ARTIFACTS, MAX_PHASE_CHARS,
    OutputLevel, PersonWait, StatusPayload, Step, TaskBoard, TaskOwner, ThreadSummary,
    TriagePayload, TriageVerdict, WaitsOn, attention, commission_signal, needs_triage,
    seen_by_author,
};
pub use work::{BranchNaming, DEFAULT_BRANCH_PREFIX, WorkRun, WorkState, is_work_root};

/// What every rendered text is held to in this crate's tests.
#[cfg(test)]
pub(crate) mod testing {
    /// Panics when `text` writes an address in a legacy single-colon form
    /// (`user:<name>`, `agent:<name>`) instead of Senate's own
    /// (`senator::<name>`).
    pub(crate) fn assert_senate_vocabulary(text: &str) {
        let lower = text.to_lowercase();
        for prefix in ["user:", "agent:"] {
            assert!(!lower.contains(prefix), "{prefix:?} in {text:?}");
        }
    }

    #[test]
    #[should_panic(expected = "agent:")]
    fn the_vocabulary_check_catches_a_legacy_address() {
        assert_senate_vocabulary("ask agent:alice");
    }

    #[test]
    fn the_vocabulary_check_lets_senate_addresses_through() {
        assert_senate_vocabulary("[senator::claude] on senate/refund-v2/alice");
    }
}

pub mod managed;
pub mod trigger;
pub mod worker;
