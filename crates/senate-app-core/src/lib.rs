//! The shared core of the native Senate apps: a client of the developer
//! machine's daemon (`senated --machine`) over `bridge.sock`, exposed to
//! Swift (and later other languages) with UniFFI.
//!
//! - [`model`]: what the app knows, folded from the daemon's `watch` stream;
//!   the window's actions mapped to IPC requests.
//! - [`app_link`]: `senate://open/v1/…` links, parsed by the protocol
//!   crate's one grammar, for the app's router.
//! - [`link`]: the socket, and the [`link::Driver`] that keeps the model
//!   current and runs actions.
//! - [`state`]: the flat snapshot the app renders, with its sentences
//!   written in the app's language ([`text`]).
//! - [`reads`]: what the app reads on demand and shows as it comes back
//!   (a thread), outside the snapshot.
//! - [`ffi`]: the UI-agnostic facade the apps call: [`AppCore`] owns a
//!   tokio runtime and a driver, and pushes [`AppState`] snapshots to a
//!   foreign [`CoreListener`].
//!
//! # What the app is, and is not
//!
//! The person's side of a machine: who they are in each Senate the daemon
//! serves, their agents, what waits on them (an inbox per agent and a merged
//! one, Codex approvals, the Codex panel). When one of their sessions
//! presides over a Senate as its Speaker, the app also lists that Senate's
//! docket. The Speaker or the owner of the presiding Speaker agent can
//! forward or refuse a pending local cross-committee request in person.
//! Routing, covering, and referring use the presiding agent's own tools.
//!
//! # Languages
//!
//! Text produced here is written for the [`senate_core::Locale`] the app
//! passes in; fixed labels live in the app. See [`text`].
//!
//! None of it needs a window; the macOS app (`apps/macos`) renders what
//! [`CoreListener`] receives.

// UniFFI's scaffolding is `extern "C"` glue, which the workspace's
// `unsafe_code = "deny"` refuses; the hand-written code has none.
#![allow(unsafe_code)]

pub mod activity;
pub mod app_link;
#[cfg(feature = "desktop")]
pub mod config_edit;
pub mod ffi;
pub mod governance;
pub mod history;
mod inbox;
pub mod link;
pub mod markdown;
pub mod model;
pub mod names;
#[cfg(target_os = "macos")]
pub mod oslog;
pub mod perf;
pub mod reads;
pub mod remote;
#[cfg(feature = "desktop")]
pub mod scene;
pub mod state;
pub mod stats;
pub mod text;
pub mod timeline;
pub mod tree;
pub mod update;
pub mod working_set;

pub use app_link::{AppLinkRoute, AppRoute, parse_app_link};
#[cfg(feature = "desktop")]
pub use ffi::TerminalCommand;
pub use ffi::{
    AppCore, ApprovalDecision, CoreError, CoreListener, FetchedSessionFile, MentionKind, TextPart,
    TimelineListener, TransferListener, filter_inbox_items, is_secretary_committee,
    non_secretary_committees, project_inbox_feed, short_session_name, split_mentions,
    visible_committee_groups,
};
pub use governance::{
    ActionParamView, ActionSpecView, ActiveOrderRunView, AgendaSpecView, AgendaView,
    CommitteeGovernanceView, IntakeDispatchView, OrderLifecycleAction, OrderOutcomeView,
    OrderRejectionView, OrderSpecView, OrderStateView, PendingMatterItemView, ProposalDetailView,
    ProposalEffectKind, ProposalFilterView, ProposalStateView, ProposalSummaryView,
    ProposalVoteView, StandingOrderView,
};
pub use reads::{
    ConferenceDetailView, DeskAction, DeskChoice, DeskItemView, DeskOutcomeKind, DeskOutcomeView,
    StatusLine, StatusLink, StatusStep, ThreadEvent, ThreadView,
};
pub use remote::{
    EnrollListener, EnrolledDevice, LaunchProfileView, MachineSummary, PairingOfferView,
    RemoteConfig, RemoteScopes, SpawnedSession, TerminalListener, TerminalStream, enroll_remote,
    parse_offer_code,
};
pub use state::{
    AgentInfo, AppState, ApprovalRequest, ArtifactItem, ChairLine, ChildLine, ChildSeatLine,
    CodexThreadInfo, CommissionThread, CommitteeLine, ConferenceActionItemView,
    ConferenceReportView, ConferenceSeatView, ConferenceSummaryView, Counts, DocketCommittee,
    DocketEntry, DocketSenate, HostedSession, InboxCounts, InboxFeed, InboxFilter, InboxItem,
    InboxItemPayload, InboxThread, LinkedDownstreamView, MenuState, PrivateCommitteeInfo,
    RosterCommittee, RosterMember, SeatLine, SenateInfo,
};
pub use state::{
    SessionGate, SessionGateAction, SessionGateKind, UnifiedThread, UnifiedThreadState,
};
pub use timeline::{
    EntryBody, SenateLine, TimelineDelta, TimelineEntry, TimelinePage, TodoLine, ToolCall,
};
pub use tree::{DEFAULT_SECRETARY_COMMITTEE, SessionGroup, SessionLine, SessionStatus};
pub use update::{UpdateApplyView, UpdateConfigView, UpdatePolicyView, UpdateStatusView};
pub use working_set::{
    BriefLine, CheckpointLine, CommitteeBrief, WorkingSet, committee_brief, sidebar_working_set,
};

uniffi::setup_scaffolding!();

/// What is logged unless `SENATE_LOG` or `RUST_LOG` says otherwise: the
/// link's connects, sweeps and slow requests (`senate::link`), and the
/// core's own lines.
pub const DEFAULT_LOG_FILTER: &str = "senate::link=info,senate_app_core=info,senate_machine=warn";

/// The log filter: `SENATE_LOG`, else `RUST_LOG`, else
/// [`DEFAULT_LOG_FILTER`].
fn log_filter() -> tracing_subscriber::EnvFilter {
    ["SENATE_LOG", "RUST_LOG"]
        .iter()
        .filter_map(|var| std::env::var(var).ok())
        .find_map(|spec| tracing_subscriber::EnvFilter::try_new(spec).ok())
        .unwrap_or_else(|| tracing_subscriber::EnvFilter::new(DEFAULT_LOG_FILTER))
}

/// Log to stderr and (on macOS) the unified log, where Console and `log
/// stream` find it; once per process. A host or test that installed a
/// subscriber of its own keeps it: nothing panics.
pub fn init_logging() {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // stderr for a run from a shell; the unified log for every run.
        let stderr = tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()));
        let registry = tracing_subscriber::registry()
            .with(log_filter())
            .with(stderr);
        #[cfg(target_os = "macos")]
        let registry = registry.with(crate::oslog::OsLogLayer);
        let _ = registry.try_init();
    });
}

pub use senate_machine::ipc::AttentionTier;

#[uniffi::remote(Enum)]
pub enum AttentionTier {
    NeedsYou,
    DoneUnread,
    Working,
    Idle,
    Inactive,
}
