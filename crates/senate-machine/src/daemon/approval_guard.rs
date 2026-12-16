//! Caller checks for person-only IPC and app-confirmed operations.
//!
//! On macOS, operator IPC requires a per-request Mach proof of process
//! generation, an eligible signed origin, and an unblocked coalition.
//! Linux/WSL with provisioned cgroups check membership using a stable socket
//! peer handle. Inherited membership survives reparenting.
//!
//! A kernel ancestry walk additionally rejects recorded runtimes, hosts,
//! the daemon and named coding runtimes. Native detached agents, shared
//! Codex backends outside protected scopes, and eligible terminal deputies
//! can pass routine checks. Linux and WSL advertise an
//! advisory guard when protected scopes are unavailable.
//!
//! Speaker-level operations require a decision from the pinned Mac app or an
//! OS user-authentication result in a trusted component. A decision applies
//! once to the exact request. Speaker-level CLI operations are refused in
//! unsupported environments. Routine person commands (including session
//! lifecycle, aliases, seats, and local writable attach) use the terminal-origin
//! proof alone. Session selectors are checked against the calling runtime
//! instance. See `docs/person-guard.md` for platform and hook policy.

use std::collections::BTreeMap;

use super::*;
use crate::host;

/// The most ancestors walked; a deeper chain is refused.
const DEPTH: usize = 64;
pub(super) const APP_CONFIRMATION: &str = "This operation requires confirmation in the signed Senate app or local user authentication on the hosting Mac. Use the signed app there";
/// A person-only request arrived without a caller proof. A current CLI
/// does not send one so; an older or unsigned client does.
#[cfg(target_os = "macos")]
const NO_PROOF: &str = "the daemon could not tell which process sent this request: it carried no caller proof (an unsigned or older senate CLI?). Run this senate's own CLI from your terminal, or use the Senate app";
#[cfg(not(target_os = "macos"))]
const NO_PROOF: &str = "the daemon could not tell which process sent this request";
/// Executable names of the coding runtimes.
const RUNTIMES: [&str; 3] = ["claude", "codex", "agy"];
/// Process names of desktop agent apps' helpers that run an agent's work
/// and its commands: the ChatGPT app's Codex.
const AGENT_HELPERS: [&str; 1] = ["Codex (Aperitif)"];

/// Whether a kernel-reported process name is a coding runtime's or a
/// desktop agent helper's ([`RUNTIMES`], [`AGENT_HELPERS`]).
fn is_agent_runtime(name: &str) -> bool {
    RUNTIMES
        .iter()
        .any(|runtime| kernel_process::matches_runtime_name(name, runtime))
        || AGENT_HELPERS.contains(&name)
}

tokio::task_local! {
    pub(super) static VERIFIED_ORIGIN: &'static str;
}

pub(super) fn annotate_origin(event: NewEvent) -> NewEvent {
    match VERIFIED_ORIGIN.try_with(|origin| *origin) {
        Ok(origin) if origin != "unverified" => {
            event.with_meta("verified_origin", serde_json::json!(origin))
        }
        _ => event,
    }
}

/// Check the actual author selected by a socket request before appending.
/// Internal daemon work runs outside the socket's caller scope.
pub(super) fn check_person_author(is_person: bool) -> Result<(), IpcError> {
    if is_person
        && VERIFIED_ORIGIN
            .try_with(|origin| {
                !matches!(
                    *origin,
                    "app"
                        | "person-terminal"
                        | super::remote_app::REMOTE_APP
                        | super::node_mode::NODE_PERSON_ORIGIN
                )
            })
            .unwrap_or(false)
    {
        return Err(refusal(
            "Write as the person from your own terminal or the Senate app",
        ));
    }
    Ok(())
}

pub(super) struct PresencePeer {
    pub operator: Option<u32>,
    pub session: Option<u32>,
    pub signed_app: bool,
    pub remote_operator: bool,
}

pub(super) fn advisory_notice(locale: Locale) -> Option<&'static str> {
    #[cfg(target_os = "linux")]
    {
        (!crate::linux_scope::available()).then(|| locale.pick(
            "此机器的人员专用守卫仅为提示。托管代理脱离进程树后可能通过检查。运行 senate setup guard 进行设置。",
            "The person-only guard is advisory on this machine. A hosted agent that detaches can pass. Run senate setup guard to enforce it.",
        ))
    }
    #[cfg(target_os = "macos")]
    {
        (!signed_local_daemon()).then(|| {
            locale.pick(
                "此未签名守护进程的终端来访身份仅为提示。",
                "Hosted terminal authority is advisory on this unsigned macOS daemon.",
            )
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = locale;
        None
    }
}

#[cfg(target_os = "macos")]
fn signed_local_daemon() -> bool {
    static SIGNED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SIGNED.get_or_init(|| crate::app_confirmation::macos::signed_daemon(std::process::id()))
}

pub(crate) fn user_presence_auth_notice(
    locale: Locale,
    user_presence_auth: bool,
) -> Option<&'static str> {
    (!user_presence_auth).then(|| {
        locale.pick(
            "已关闭用户现场认证（[security] user_presence_auth = false）：非 coding-agent 进程树的操作者命令（含 SSH）与 Speaker 级操作无需本机确认，且默认忽略跨委员会执行授权校验（[desk] unsafe_ignore_execution_auth）；coding-agent 进程树仍被拒绝。",
            "User-presence auth is disabled ([security] user_presence_auth = false): non-agent operator CLI commands (including SSH) and Speaker-level operations run without OS presence confirmation, and cross-committee execution_auth checks are bypassed by default; coding-agent process trees remain blocked.",
        )
    })
}

/// The requests that answer a permission prompt.
pub(super) fn answers_a_prompt(request: &Request) -> bool {
    matches!(
        request,
        Request::Approve { .. } | Request::ApproveSession { .. }
    )
}

/// Effects whose authority cannot come from a session selector.
/// Exhaustive over Request so extending the IPC requires an effect decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RequestEffect {
    SessionOrRead,
    PersonWrite,
    Operator,
    Presence,
}

impl RequestEffect {
    pub(crate) fn requires_operator(self) -> bool {
        self != Self::SessionOrRead
    }
}

pub(crate) fn request_effect(request: &Request) -> RequestEffect {
    use RequestEffect::{Operator, PersonWrite, Presence, SessionOrRead};

    match request {
        Request::ThreadMutate {
            session, operation, ..
        } => {
            if session != &SessionSelector::default() {
                SessionOrRead
            } else if operation.requires_execution_authority() {
                Presence
            } else {
                PersonWrite
            }
        }
        // The person's own word, in their own name: never a session's.
        Request::Take { .. }
        | Request::MemoryEdit { .. }
        | Request::Say { .. }
        | Request::RecordDecision { .. } => PersonWrite,

        // A person's batch plan grants agents execution authority: on the
        // person's own confirmation only. Revoking one only takes it away.
        Request::BatchGrant { .. } => Presence,
        Request::BatchRevoke { .. } => Operator,

        // A person's seat grant lets a collaborator (and optionally their
        // agents) send Kind::Request directly to one of the person's seats:
        // requires the person's own local confirmation. Revoking takes
        // authority away (local operator proof only).
        Request::SeatGrant { .. } => Presence,
        Request::SeatGrantRevoke { .. } => Operator,

        // Tightening committee visibility (`MakePrivate`, `RemoveMember`) is
        // immediate person-only (`Operator`); widening (`MakePublic`,
        // `AddMember`) requires local biometric/app confirmation (`Presence`).
        Request::SetCommitteeVisibility {
            action:
                ipc::CommitteeVisibilityOp::MakePrivate
                | ipc::CommitteeVisibilityOp::RemoveMember { .. },
            ..
        } => Operator,
        Request::SetCommitteeVisibility {
            action:
                ipc::CommitteeVisibilityOp::MakePublic | ipc::CommitteeVisibilityOp::AddMember { .. },
            ..
        } => Presence,
        Request::CommitteeVisibility { .. } | Request::CommitteeSeatPolicy { .. } => SessionOrRead,

        Request::VerifyHostOperator
        | Request::OpenCommittee { .. }
        | Request::Seen { .. }
        | Request::Watch { .. }
        | Request::Attach { .. }
        | Request::OpenViewer { .. }
        | Request::SessionTerminal { .. }
        | Request::Replace { .. }
        | Request::Hibernate { .. }
        | Request::Wake { .. }
        | Request::Pause { .. }
        | Request::Resume { .. }
        | Request::RestartHost { .. }
        | Request::PruneHosts
        | Request::SessionForget { .. }
        | Request::RebindHost { .. }
        | Request::SetAlias { .. }
        | Request::RemoveAlias { .. }
        | Request::SetCommitteeSeat { .. }
        | Request::SetCommitteeSeatPolicy { .. } => Operator,

        // An external A2A secretary (`[[a2a_secretaries]]`) has no local
        // process a session proof could bind, so its virtual session id
        // carries no authority of its own: the caller must prove the same
        // operator origin a person's own spawn, restore or stop does. A
        // hosted session naming it is refused like any agent acting as the
        // person. What it may then do is the handler's to scope.
        Request::Spawn { session, .. }
        | Request::Restore { session, .. }
        | Request::Stop { session, .. }
            if crate::a2a_secretary::is_claimed(session) =>
        {
            Operator
        }

        // A role holder's act within its role: a chair spawning, restoring
        // or stopping its committee's members; the Speaker's office (its
        // agent or a secretary) working the desk. The session's verified
        // process carries the authority, and each handler checks the role
        // and its scope. Without a session the same request is the person's.
        Request::Spawn {
            session,
            secretary: false,
            ..
        }
        | Request::Restore { session, .. }
        | Request::Stop { session, .. }
        | Request::DeskOpenCommittee { session, .. }
        | Request::SetChair { session, .. }
        | Request::SpeakerAlias { session, .. }
        | Request::SpeakerUnseat { session, .. }
        | Request::Forward { session, .. }
        | Request::Authorize { session, .. }
        | Request::Refuse { session, .. }
            if session != &SessionSelector::default() =>
        {
            SessionOrRead
        }

        // Person-level session lifecycle (without a session selector):
        // terminal-origin proof only.
        Request::Restore { .. } | Request::Stop { .. } => Operator,

        // Speaker-level operations: acting with the authority of the Speaker's
        // office, changing who holds authority, or answering an agent's
        // permission prompt without attaching.
        Request::AuthorizeNativeAuthority { .. }
        | Request::CleanupApply { .. }
        | Request::ArchiveCommittee { .. }
        | Request::EnsureSecretary
        | Request::DeskDecide { .. }
        | Request::DeskApproveBatch { .. }
        | Request::SpeakerAlias { .. }
        | Request::SpeakerUnseat { .. }
        | Request::Forward { .. }
        | Request::Authorize { .. }
        | Request::Refuse { .. }
        | Request::SetChair { .. }
        | Request::DeskOpenCommittee { .. }
        | Request::SetSecretarySession { .. }
        | Request::Approve { .. }
        | Request::ApproveSession { .. } => Presence,

        Request::Schedule {
            command: senate_core::trigger::Admin::List,
        } => SessionOrRead,
        Request::Schedule { .. } => Operator,
        Request::DeskWorker { command } => match command {
            senate_core::worker::Admin::Issue { .. }
            | senate_core::worker::Admin::Rotate { .. } => Presence,
            senate_core::worker::Admin::Revoke { .. } => Operator,
        },
        Request::Secretaries { action, .. } => match action {
            ipc::SecretaryOp::List => SessionOrRead,
            ipc::SecretaryOp::Add
            | ipc::SecretaryOp::GrantProxy
            | ipc::SecretaryOp::RevokeProxy => Presence,
            // Removal only shrinks the list and never appoints a successor.
            ipc::SecretaryOp::Remove => Operator,
        },
        Request::SetUnsafeMode { enabled } => {
            if *enabled {
                Presence
            } else {
                Operator
            }
        }
        // Installing new code, and confirming a policy that lets this
        // machine install it unattended or on its control plane's word:
        // the person's own confirmation ([`always_requires_touch`]).
        Request::UpdateApply { .. } | Request::UpdatePolicyConfirm { .. } => Presence,
        // The person's own configuration, changed from their own terminal
        // or app: never on a session's authority, whatever the request says.
        Request::SetReviewMode { .. } => Operator,
        Request::Desk { set } => {
            if set.is_some() {
                Presence
            } else {
                SessionOrRead
            }
        }
        Request::Spawn {
            chair, secretary, ..
        } => {
            if *chair || *secretary {
                Presence
            } else {
                Operator
            }
        }
        Request::Answer {
            as_person, session, ..
        }
        | Request::Duty {
            as_person, session, ..
        }
        | Request::Task {
            as_person, session, ..
        } => {
            if *as_person || session == &SessionSelector::default() {
                PersonWrite
            } else {
                SessionOrRead
            }
        }
        Request::Ask { session, .. }
        | Request::Post { session, .. }
        | Request::Send { session, .. }
        | Request::ChatSend { session, .. } => {
            if session == &SessionSelector::default() {
                PersonWrite
            } else {
                SessionOrRead
            }
        }
        Request::Joint(joint) => match joint {
            ipc::JointRequest::Open { .. } | ipc::JointRequest::Dissolve { .. } => Presence,
            ipc::JointRequest::Propose { session, .. } => {
                if session == &SessionSelector::default() {
                    PersonWrite
                } else {
                    SessionOrRead
                }
            }
            ipc::JointRequest::List { .. } => SessionOrRead,
        },
        Request::Conference(conference) => match conference {
            ipc::ConferenceRequest::Convene { session, .. }
            | ipc::ConferenceRequest::Rsvp { session, .. }
            | ipc::ConferenceRequest::Signoff { session, .. }
            | ipc::ConferenceRequest::Escalate { session, .. }
            | ipc::ConferenceRequest::Start { session, .. }
            | ipc::ConferenceRequest::Post { session, .. }
            | ipc::ConferenceRequest::Adjourn { session, .. } => {
                if session == &SessionSelector::default() {
                    PersonWrite
                } else {
                    SessionOrRead
                }
            }
            ipc::ConferenceRequest::List { .. } | ipc::ConferenceRequest::Get { .. } => {
                SessionOrRead
            }
        },
        Request::Thread { mark_seen, .. } => {
            if *mark_seen {
                Operator
            } else {
                SessionOrRead
            }
        }
        Request::RemoteControl { command } => {
            if matches!(
                command,
                crate::remote::Control::Devices | crate::remote::Control::Candidate
            ) {
                SessionOrRead
            } else {
                Presence
            }
        }
        Request::ObserveAdmin { command } => {
            use senate_observe::AdminRequest;
            if matches!(
                command,
                AdminRequest::Create { .. } | AdminRequest::Publish { .. }
            ) {
                Presence
            } else {
                Operator
            }
        }
        Request::SetCard { session, .. } => {
            if session == &SessionSelector::default() {
                Operator
            } else {
                SessionOrRead
            }
        }
        // A session acts on its own scratch terminals (the daemon checks
        // whose each one is); without a session it is the person's.
        Request::Terminal { session, .. } => {
            if session == &SessionSelector::default() {
                Operator
            } else {
                SessionOrRead
            }
        }

        // Governance. Reading proposals, agendas and orders is anyone's on
        // the committee; opening or revising a proposal and reporting a
        // run are a session's own acts, or the person's without one.
        Request::Proposals { .. }
        | Request::ProposalGet { .. }
        | Request::Agendas { .. }
        | Request::Orders { .. }
        | Request::OrderMatters { .. } => SessionOrRead,
        Request::ProposalSubmit { session, .. } | Request::OrderRunComplete { session, .. } => {
            if session == &SessionSelector::default() {
                PersonWrite
            } else {
                SessionOrRead
            }
        }
        // Resolving a proposal enacts a decision, an agenda or a standing
        // order (which may run unattended in a worktree here): the person's
        // own confirmation, never a session's ([`always_requires_touch`]
        // makes an approval biometric). Setting an agenda directly binds
        // the committee the same way.
        Request::ProposalResolve { .. } | Request::AgendaPut { .. } => Presence,
        // Resuming an order lets it run again; issuing or rotating an
        // intake token hands an outside system a capability. Pausing,
        // revoking, dismissing a matter or revoking a token only takes
        // away; Run-Now runs what a person already enacted.
        Request::OrderStatePut { change, .. } => match change {
            senate_core::api::OrderStateChange::Resume => Presence,
            senate_core::api::OrderStateChange::Pause
            | senate_core::api::OrderStateChange::Revoke => Operator,
        },
        Request::OrderTokenManage { admin, .. } => match admin {
            senate_core::api::OrderTokenAdmin::Issue { .. }
            | senate_core::api::OrderTokenAdmin::Rotate { .. } => Presence,
            senate_core::api::OrderTokenAdmin::Revoke { .. }
            | senate_core::api::OrderTokenAdmin::List => Operator,
        },
        Request::OrderRunNow { .. } | Request::OrderMatterDelete { .. } => Operator,

        Request::ServerHealth
        | Request::Ping
        | Request::Status
        | Request::Profiles
        | Request::Machines
        | Request::UpdateStatus
        | Request::HookDropped(..)
        | Request::Hook(..)
        | Request::SessionHook(..)
        | Request::NativeAuthorityCandidate { .. }
        | Request::Sessions
        | Request::SessionDrop { .. }
        | Request::SessionFileRead { .. }
        | Request::Stats { .. }
        | Request::SessionHistory { .. }
        | Request::SessionSearch { .. }
        | Request::Timeline { .. }
        | Request::CommitteeThreads { .. }
        | Request::CleanupPlan { .. }
        | Request::ActivityWatch { .. }
        | Request::TimelineWatch { .. }
        | Request::AttachInfo { .. }
        | Request::AttachChoices
        | Request::ResolveSessionRole { .. }
        | Request::SessionRoleNames
        | Request::Waiting { .. }
        | Request::SessionEnd { .. }
        | Request::HostedSessionEnd { .. }
        | Request::HostedClaudeApproval { .. }
        | Request::AcpPermission { .. }
        | Request::CatchUp { .. }
        | Request::Join { .. }
        | Request::ArchivedCommittees
        | Request::FindSession { .. }
        | Request::DefaultSecretary
        | Request::Roster
        | Request::Aliases
        | Request::Receipt { .. }
        | Request::JoinAs { .. }
        | Request::Directory { .. }
        | Request::FederationMemory { .. }
        | Request::Memory { .. }
        | Request::ParentContext { .. }
        | Request::Search { .. }
        | Request::Brief { .. }
        | Request::Bound { .. }
        | Request::Escalate { .. }
        | Request::ChatThread { .. }
        | Request::Inbox { .. }
        | Request::Whoami { .. }
        | Request::DeskSessionItem { .. }
        | Request::DeskRespond { .. }
        | Request::CallerSession
        | Request::DeskItem { .. }
        | Request::Docket { .. }
        | Request::Route { .. }
        | Request::Cover { .. }
        | Request::Hold { .. }
        | Request::Refer { .. }
        | Request::ChairDocket { .. }
        | Request::ChairLedger { .. }
        | Request::ChairRoute { .. }
        | Request::ChairCover { .. }
        | Request::SecretaryCover { .. }
        | Request::ChairEscalate { .. }
        | Request::SecretaryWork { .. }
        | Request::Approvals
        | Request::SeatGrants { .. }
        | Request::BatchReceipt { .. }
        | Request::ActionReceipt { .. }
        | Request::Checkpoint { .. } => SessionOrRead,
    }
}

/// Why a caller behind SSH is refused a person write.
pub(super) const BEHIND_SSH: &str = "From an SSH login Senate serves reads only. Run this from a terminal or the Senate app on the hosting Mac";

/// A person write that a caller behind SSH (a `RemoteOperator` proof) is
/// refused: the routine person commands that left the user-presence path,
/// which refused them behind SSH, keep that refusal. Reads, the read-only
/// viewer among them, stay open to SSH as `docs/person-guard.md` says.
pub(crate) fn refused_behind_ssh(request: &Request) -> bool {
    let moved = match request {
        Request::OpenViewer { writable, .. } => *writable,
        Request::SessionTerminal { attach, .. } => *attach,
        Request::Attach { .. }
        | Request::Stop { .. }
        | Request::Restore { .. }
        | Request::Replace { .. }
        | Request::Hibernate { .. }
        | Request::Wake { .. }
        | Request::Pause { .. }
        | Request::Resume { .. }
        | Request::RestartHost { .. }
        | Request::PruneHosts
        | Request::SessionForget { .. }
        | Request::RebindHost { .. }
        | Request::SetAlias { .. }
        | Request::RemoveAlias { .. }
        | Request::SetCommitteeSeat { .. }
        | Request::SetCommitteeSeatPolicy { .. }
        | Request::SetCard { .. }
        | Request::ObserveAdmin { .. }
        | Request::Schedule { .. }
        | Request::DeskWorker { .. }
        | Request::BatchRevoke { .. }
        | Request::SeatGrantRevoke { .. }
        | Request::Secretaries { .. }
        | Request::OrderRunNow { .. }
        | Request::OrderStatePut { .. }
        | Request::OrderMatterDelete { .. }
        | Request::OrderTokenManage { .. } => true,
        _ => false,
    };
    // A session selector (a hosted chair stopping its member) and a list are
    // not person writes; Speaker-level ones are refused on their own path.
    moved && request_effect(request) == RequestEffect::Operator
}

/// The refusal for [`refused_behind_ssh`].
pub(crate) fn behind_ssh_refusal() -> IpcError {
    refusal(BEHIND_SSH)
}

fn routine_operator_action(request: &Request) -> bool {
    // Observe, cards, history deletion, host repair/restart, aliases, seats,
    // batch-plan revocation and desk-worker admin exercise the actual caller
    // check in disposable fixtures too.
    if matches!(
        request,
        Request::VerifyHostOperator
            | Request::ObserveAdmin { .. }
            | Request::Schedule { .. }
            | Request::DeskWorker { .. }
            | Request::SetCard { .. }
            | Request::SessionForget { .. }
            | Request::RestartHost { .. }
            | Request::RebindHost { .. }
            | Request::SetAlias { .. }
            | Request::RemoveAlias { .. }
            | Request::SetCommitteeSeat { .. }
            | Request::SetCommitteeSeatPolicy { .. }
            | Request::BatchRevoke { .. }
            | Request::SeatGrantRevoke { .. }
            | Request::SetReviewMode { .. }
    ) {
        return false;
    }
    if matches!(
        request_effect(request),
        RequestEffect::PersonWrite | RequestEffect::Operator
    ) {
        return true;
    }
    matches!(request, Request::FindSession { .. })
        || matches!(request,
            Request::Escalate { session, .. }
            | Request::Checkpoint { session, .. }
            | Request::Join { session, .. }
            | Request::JoinAs { session, .. }
            | Request::Inbox { session, .. }
            | Request::CatchUp { session, .. }
            if session == &SessionSelector::default()
        )
}

/// What only the person does, and what to tell an agent that asks: `None`
/// for any other request.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(crate) fn person_only(request: &Request) -> Option<&'static str> {
    person_only_in(request, Locale::En)
}

pub(super) fn person_only_in(request: &Request, locale: Locale) -> Option<&'static str> {
    Some(match request {
        Request::VerifyHostOperator => {
            "Manage the host service or configuration from your own terminal"
        }
        Request::SetCard { session, .. } if session == &SessionSelector::default() => {
            "Use the `card` MCP tool for your own seat or ask the person to manage profile cards from their own terminal or the Senate app"
        }
        Request::Schedule {
            command:
                senate_core::trigger::Admin::Run { .. } | senate_core::trigger::Admin::Send { .. },
        } => locale.pick(
            "请在本人的操作终端触发此任务",
            "Run this trigger from your own operator terminal",
        ),
        Request::DeskWorker { .. } => {
            "Use your Senate MCP tools or ask the person to manage desk-worker credentials from their own terminal or the Senate app"
        }
        Request::ObserveAdmin { .. } => {
            "Manage Observe grants from your own terminal or the Senate app (use your Senate MCP tools or ask the person)"
        }
        Request::NativeAuthorityCandidate { .. } | Request::AuthorizeNativeAuthority { .. } => {
            "Use your Senate MCP tools or ask the person to authorize a native seat from their own terminal or the Senate app"
        }
        Request::RestartHost { .. } => {
            "Use your Senate MCP tools or ask the person to restart hosted sessions from their own terminal"
        }
        Request::RebindHost { .. } => {
            "Use your Senate MCP tools or ask the person to run `senate session rebind` from their own terminal"
        }
        Request::Timeline { .. }
        | Request::SessionHistory { .. }
        | Request::Stats { .. }
        | Request::SessionSearch { .. }
        | Request::SessionForget { .. } => {
            "Use your Senate MCP tools or ask the person to manage session transcripts from their own terminal or the Senate app"
        }
        Request::CommitteeThreads { .. } => {
            "Use your Senate MCP tools or ask the person to read committee threads from their own terminal or the Senate app"
        }
        // As the person (no session). With a session it is the Speaker's
        // office's, checked by the front and the server.
        Request::SetChair { session, .. }
            if session.session_id.is_none() && session.claude_pid.is_none() =>
        {
            "Naming a chair as the person is the person's to do: use the Senate MCP tools if you work the Speaker's desk, or ask the person to run `senate senator chair` from their own terminal"
        }
        // An agent names its own session with `join`, and the desk acts for
        // the office with its own tools.
        Request::SetAlias { .. }
        | Request::RemoveAlias { .. }
        | Request::SetCommitteeSeat { .. } => {
            "Aliases and seats set as the person are the person's to change: use the Senate MCP tools (`join`, `speaker(action=\"alias\")`, `speaker(action=\"unseat\")`) or ask the person to run the command from their own terminal"
        }
        Request::Joint(ipc::JointRequest::Open { .. } | ipc::JointRequest::Dissolve { .. }) => {
            locale.pick(
                "请由 Speaker 本人确认联席授权。",
                "Only the human Speaker can open or dissolve a joint mandate.",
            )
        }
        Request::BatchGrant { .. } | Request::BatchRevoke { .. } => locale.pick(
            "批次计划只能由本人在自己的终端或 Senate app 中授予或撤销（`senate batch grant` / `senate batch revoke`）",
            "Only the person grants or revokes a batch plan, from their own terminal or the Senate app (`senate batch grant` / `senate batch revoke`)",
        ),
        Request::SeatGrant { .. } | Request::SeatGrantRevoke { .. } => locale.pick(
            "席位授权只能由本人在自己的终端或 Senate app 中授予或撤销（`senate seat grant` / `senate seat revoke`）",
            "Only the person grants or revokes seat collaborator access, from their own terminal or the Senate app (`senate seat grant` / `senate seat revoke`)",
        ),
        Request::RecordDecision { .. } => locale.pick(
            "决定由本人记录：请用 propose_decision 提议，或请本人在自己的终端或 Senate app 中记录",
            "Only the person records a decision: propose one with `propose_decision`, or ask the person to record it from their own terminal or the Senate app",
        ),
        Request::ProposalResolve { .. } => locale.pick(
            "议案只能由本人批准或否决：请用 `proposal` 工具提出或修订议案，由本人在终端或 Senate app 中处理",
            "Only a person approves or rejects a proposal: open or revise one with the `proposal` tool, and the person resolves it from their own terminal or the Senate app",
        ),
        Request::AgendaPut { .. } => locale.pick(
            "议程由本人直接设定：请用 `agenda(action=\"propose\")` 提出议程议案",
            "Only a person sets an agenda directly: propose one with `agenda(action=\"propose\")`",
        ),
        Request::OrderRunNow { .. }
        | Request::OrderStatePut { .. }
        | Request::OrderMatterDelete { .. }
        | Request::OrderTokenManage { .. } => locale.pick(
            "常设令的运行、暂停/恢复/撤销、事项和接入令牌由本人管理：请用 `order(action=\"propose\")` 提出修订议案",
            "Only a person runs, pauses, resumes or revokes a standing order, dismisses its matters or manages its intake tokens: propose an amendment with `order(action=\"propose\")`",
        ),
        Request::ArchiveCommittee { .. } => {
            "Archiving a committee is the Speaker's own act: use your Senate MCP tools or ask the person to run `senate committees archive` from their own terminal"
        }
        Request::SetCommitteeVisibility { .. } => locale.pick(
            "私密委员会的可见性与白名单只能由本人在终端或 Senate App 中修改，Agent 无权更改",
            "Committee visibility and private members can only be changed in person from your terminal or the Senate app; agents cannot change visibility",
        ),
        Request::SetCommitteeSeatPolicy { .. } => locale.pick(
            "委员会的席位准入与重复职责策略只能由本人在终端或飞书向 Speaker 修改，Agent 无权更改",
            "Committee seat admission and duplicate-duty policies can only be changed in person from your terminal or via the Speaker; agents cannot change them",
        ),
        // The plan is a read, and the person's: it names every committee's
        // senators and open threads.
        Request::CleanupPlan { .. } | Request::CleanupApply { .. } => {
            "Cleaning up the Senate is the person's to do: run `senate cleanup` from your own terminal"
        }
        Request::Secretaries {
            action: ipc::SecretaryOp::GrantProxy | ipc::SecretaryOp::RevokeProxy,
            ..
        } => {
            "Execution proxy grants must be managed in person from your own terminal or the Senate app"
        }
        Request::SetUnsafeMode { .. } => {
            "Receiver unsafe mode must be toggled in person from your own terminal or the Senate app"
        }
        Request::UpdateApply { .. } | Request::UpdatePolicyConfirm { .. } => locale.pick(
            "只有本人可以更新 Senate 或确认 [update] 策略：请本人在自己的终端运行 `senate update`，或在 Senate app 中操作",
            "Only the person updates Senate or confirms the [update] policy: ask them to run `senate update` from their own terminal or use the Senate app",
        ),
        Request::SetReviewMode { .. } => locale.pick(
            "托管会话的审查模式只能由本人设置：请本人在自己的终端运行 `senate session review-mode`，或在 Senate app 的设置中修改",
            "Only the person sets the review mode of hosted sessions: ask them to run `senate session review-mode` from their own terminal or change it in the Senate app's Settings",
        ),
        Request::EnsureSecretary => {
            "Only the person starts the default secretary: use your Senate MCP tools or ask the person to run it from their own terminal or the Senate app"
        }
        request if answers_a_prompt(request) => {
            "A permission prompt is a person's decision: use your Senate MCP tools to escalate or ask the person to answer it from their own terminal or the Senate app"
        }
        request if routine_operator_action(request) => {
            "Use your Senate MCP tools or ask the person to run this operator command from their own terminal or the Senate app"
        }
        _ => return None,
    })
}

/// Guidance shown when refusing a hosted-session caller for a person-only or
/// Speaker-level request.
pub(crate) fn agent_refusal_guidance(request: &Request, locale: Locale) -> &'static str {
    person_only_in(request, locale).unwrap_or_else(|| {
        if request_effect(request) == RequestEffect::Presence {
            "Use your Senate MCP tools or ask the person to run this Speaker-level command from their own terminal or the Senate app"
        } else {
            "Use your Senate MCP tools or ask the person to run this command from their own terminal or the Senate app"
        }
    })
}

/// Host upgrades and viewers still use the operator's available proof
/// when this build has no device-owner authentication path.
pub(super) fn advisory_host_action(request: &Request) -> bool {
    let host_action = matches!(
        request,
        Request::RestartHost { .. } | Request::OpenViewer { .. }
    );
    #[cfg(target_os = "macos")]
    if host_action && signed_local_daemon() {
        return false;
    }
    host_action
}

/// Operations documented as operator-only which previously relied on their CLI
/// entry point. Enforce these at a protected scope boundary as well.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) fn operator_only(request: &Request) -> bool {
    match request {
        Request::Schedule {
            command:
                senate_core::trigger::Admin::Run { .. } | senate_core::trigger::Admin::Send { .. },
        }
        | Request::Replace { .. }
        | Request::Hibernate { .. }
        | Request::Wake { .. }
        | Request::Pause { .. }
        | Request::Resume { .. }
        | Request::PruneHosts
        | Request::CleanupApply { .. }
        | Request::SetSecretarySession { .. }
        | Request::DeskItem { .. }
        | Request::Approvals
        | Request::Desk { set: Some(_) }
        | Request::Attach { .. } => true,
        Request::Restore { session, .. }
        | Request::Spawn { session, .. }
        | Request::Stop { session, .. } => {
            session == &SessionSelector::default() || crate::a2a_secretary::is_claimed(session)
        }
        Request::SecretaryWork { session, .. } | Request::Docket { session, .. } => {
            session == &SessionSelector::default()
        }
        _ => false,
    }
}

/// A role-bearing request must prove the live session instance, even if an
/// old registration remains eligible for ordinary legacy session reads.
pub(super) fn requires_role_proof(request: &Request) -> bool {
    matches!(
        request,
        Request::Spawn { .. }
            | Request::Restore { .. }
            | Request::Stop { .. }
            | Request::DeskOpenCommittee { .. }
            | Request::SpeakerAlias { .. }
            | Request::SpeakerUnseat { .. }
            | Request::Docket { .. }
            | Request::Route { .. }
            | Request::Cover { .. }
            | Request::Hold { .. }
            | Request::Refer { .. }
            | Request::ThreadMutate { .. }
            | Request::Forward { .. }
            | Request::Authorize { .. }
            | Request::Refuse { .. }
            | Request::SetChair { .. }
            | Request::Joint(ipc::JointRequest::Propose { .. })
            | Request::ChairDocket { .. }
            | Request::ChairLedger { .. }
            | Request::ChairRoute { .. }
            | Request::ChairCover { .. }
            | Request::ChairEscalate { .. }
            | Request::DeskSessionItem { .. }
            | Request::DeskRespond { .. }
    )
}

/// Every explicit session selector carries the authority of its runtime,
/// including requests that only read private session state.
pub(crate) fn session_selector(request: &Request) -> Option<&SessionSelector> {
    super::front::selector_of(request).filter(|selector| **selector != SessionSelector::default())
}

pub(crate) fn session_id_claim(request: &Request) -> Option<&str> {
    match request {
        Request::SessionEnd { session_id, .. }
        | Request::Waiting { session_id }
        | Request::HostedClaudeApproval { session_id, .. }
        | Request::AcpPermission { session_id, .. } => Some(session_id),
        _ => None,
    }
}

/// Whether `request` is a desk worker's request for an execution
/// authorization: served under its execution proxy, or else only on the
/// person's one-shot confirmation ([`Front::agent_initiated_dispatch`]).
pub(crate) fn person_confirmed_for_agent(request: &Request) -> bool {
    match request {
        Request::Forward {
            session,
            authorize: true,
            ..
        }
        | Request::Authorize { session, .. } => session != &SessionSelector::default(),
        _ => false,
    }
}

/// Whether `request` is a high-stakes execution authorization / proxy / unsafe
/// toggle that ALWAYS requires Touch ID / `app_confirmation` on macOS, even
/// if `approvals_require_touch` is off or the caller is the signed app.
// Only the macOS app's confirmation path asks this (and its tests).
#[cfg(any(target_os = "macos", test))]
pub(crate) fn always_requires_touch(request: &Request) -> bool {
    if let Request::ThreadMutate { operation, .. } = request {
        return operation.requires_execution_authority();
    }
    matches!(
        request,
        Request::DeskDecide {
            decision: ipc::DeskDecision::ForwardAndAuthorize { .. },
            ..
        } | Request::DeskApproveBatch { .. }
            | Request::BatchGrant { .. }
            | Request::SeatGrant { .. }
            | Request::Authorize { .. }
            | Request::Joint(ipc::JointRequest::Open { .. } | ipc::JointRequest::Dissolve { .. })
            | Request::Secretaries {
                action: ipc::SecretaryOp::GrantProxy | ipc::SecretaryOp::RevokeProxy,
                ..
            }
            | Request::SetUnsafeMode { enabled: true }
            // New code on this machine, or consent to install it unattended.
            | Request::UpdateApply { .. }
            | Request::UpdatePolicyConfirm { .. }
            // An approval enacts what the proposal says: a standing order
            // among them, which may run unattended in a local worktree.
            // The daemon cannot read the proposal before the prompt, so
            // every approval is confirmed in person.
            | Request::ProposalResolve {
                action: senate_core::api::ProposalAction::Approve,
                ..
            }
    )
}

impl Front {
    /// Accept process metadata from the kernel's view of the hook caller.
    pub(super) async fn bind_hook_process_claims(
        &self,
        peer: Option<u32>,
        report: &mut HookReport,
    ) -> Result<(), IpcError> {
        let no_owner = || self.no_session_authority(codes::BAD_REQUEST);
        let all_stored = self
            .primary()
            .store
            .session(&report.session_id)
            .map_err(internal)?;
        if all_stored
            .as_ref()
            .is_some_and(|session| session.runtime != report.runtime)
            || !self
                .primary()
                .hook_allowed_while_sleeping(&report.session_id)?
        {
            return Err(no_owner());
        }
        if report.runtime == Runtime::Agy && report.host.is_some() {
            return self.verify_agy_host_hook(peer, report).await;
        }
        let peer = peer.ok_or_else(no_owner)?;
        // In-process clients already share the daemon's authority.
        if peer == std::process::id() {
            return Ok(());
        }
        let stored = all_stored.filter(|session| session.state != SessionState::Ended);
        if report.runtime == Runtime::Agy
            && self
                .primary()
                .store
                .session_host(&report.session_id)
                .map_err(internal)?
                .is_some()
        {
            return Err(no_owner());
        }
        let recorded_owner = stored
            .and_then(|session| session.claude_pid)
            .and_then(|pid| kernel_process::inspect(pid).ok())
            .map(|process| process.identity);
        if report.runtime != Runtime::Claude {
            if let Some(owner) = recorded_owner
                && kernel_process::inspect(peer)
                    .ok()
                    .is_none_or(|process| process.identity != owner)
            {
                return Err(no_owner());
            }
            report.claude_pid = report
                .claude_pid
                .filter(|pid| report.runtime == Runtime::Acp && *pid == peer);
            report.ancestor_pids.clear();
            return Ok(());
        }
        let _permit = self
            .process_checks
            .acquire()
            .await
            .expect("process check budget is never closed");
        let ancestors = kernel_process::ancestors(peer, DEPTH).map_err(|_| no_owner())?;
        if recorded_owner.is_some_and(|owner| !ancestors.contains(&owner)) {
            return Err(no_owner());
        }
        report.claude_pid = report
            .claude_pid
            .filter(|pid| ancestors.iter().any(|process| process.pid == *pid));
        report.ancestor_pids = ancestors.iter().map(|process| process.pid).collect();
        Ok(())
    }

    /// Replace the hook's claimed ancestry with the Unix peer's actual
    /// process path before letting it name or rebind a hosted agy.
    async fn verify_agy_host_hook(
        &self,
        peer: Option<u32>,
        report: &mut HookReport,
    ) -> Result<(), IpcError> {
        let wrong_host =
            || IpcError::bad_request("the agy hook caller is not inside the claimed terminal host");
        let peer = peer.ok_or_else(wrong_host)?;
        let paths = Paths::new(&self.primary().home);
        let host = report.host.as_ref().ok_or_else(wrong_host)?;
        let child = host::child_pid(&paths, host).ok_or_else(wrong_host)?;
        // Avoid process queries for obviously unrelated claims. The
        // supplied list is only a hint and is replaced before dispatch.
        if !report.ancestor_pids.contains(&child) {
            return Err(wrong_host());
        }
        let _permit = self
            .process_checks
            .acquire()
            .await
            .expect("process check budget is never closed");
        let ancestors = kernel_process::ancestors(peer, 15).map_err(|_| wrong_host())?;
        let process = ancestors
            .iter()
            .copied()
            .find(|process| process.pid == child)
            .ok_or_else(wrong_host)?;
        report.claude_pid = None;
        report.ancestor_pids = ancestors.iter().map(|process| process.pid).collect();
        let mut observed = lock(&self.primary().agy_host_observed);
        observed.retain(|_, proof| proof.at.elapsed() <= AGY_HOST_PROOF_TTL);
        observed.insert(
            host.clone(),
            AgyHostObservation {
                process,
                session_id: report.session_id.clone(),
                at: Instant::now(),
            },
        );
        Ok(())
    }

    pub(super) async fn verify_card_session(
        &self,
        peer: Option<u32>,
        session: &Session,
    ) -> Result<(), IpcError> {
        let no_identity =
            || IpcError::bad_request("Cannot verify the calling process owns the card's session");
        let peer = peer.ok_or_else(no_identity)?;
        let _permit = self
            .process_checks
            .acquire()
            .await
            .map_err(|_| no_identity())?;
        let shared = self.primary();
        if !session.is_live() {
            return Err(no_identity());
        }
        let mut allowed = Vec::new();
        allowed.extend(session.claude_pid);
        if let Some(host_id) = shared
            .store
            .session_host(&session.session_id)
            .map_err(internal)?
        {
            let paths = Paths::new(&shared.home);
            allowed.extend(host::child_pid(&paths, &host_id));
        }
        if allowed.is_empty() {
            return Err(no_identity());
        }
        let caller = kernel_process::inspect(peer).map_err(|_| no_identity())?;
        let ancestors = kernel_process::ancestors(peer, DEPTH).map_err(|_| no_identity())?;
        if !allowed
            .into_iter()
            .filter_map(|pid| kernel_process::inspect(pid).ok())
            .any(|owner| owner.identity == caller.identity || ancestors.contains(&owner.identity))
        {
            return Err(no_identity());
        }
        Ok(())
    }

    /// Serve `request` unless its caller is inside a coding session's
    /// process tree ([`person_only`]).
    pub(super) async fn guarded_dispatch(
        self: &Arc<Self>,
        peer: Option<u32>,
        guidance: &str,
        request: Request,
    ) -> Reply {
        if self.scope_fixture && routine_operator_action(&request) {
            return self.dispatch(request).await;
        }
        match self
            .refuse_agent_caller(peer, &request.op(), guidance)
            .await
        {
            Ok(()) => self.dispatch(request).await,
            Err(refused) => Reply::err(refused),
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) async fn app_confirmed_dispatch<R: tokio::io::AsyncBufRead + Unpin>(
        self: &Arc<Self>,
        peer: PresencePeer,
        request: Request,
        reader: &mut R,
        mut shutdown: watch::Receiver<bool>,
    ) -> Reply {
        use crate::app_confirmation::{EnqueueError, LIFETIME};
        use tokio::io::AsyncBufReadExt;

        let home = &self.primary().home;
        let pin_change = crate::app_confirmation::macos::pending_change(home);
        let session_action =
            !request_effect(&request).requires_operator() && session_selector(&request).is_some();
        let requester_pid = if session_action {
            peer.session
        } else {
            let guidance = agent_refusal_guidance(&request, self.primary().config.locale);
            if let Err(error) = self
                .refuse_agent_caller(peer.operator, &request.op(), guidance)
                .await
            {
                return Reply::err(error);
            }
            peer.operator
        };
        if !self.user_presence_auth {
            if session_action
                && let Some(selector) = session_selector(&request)
                && let Err(error) = self.verify_selector_owner(peer.session, selector)
            {
                return Reply::err(error);
            }
            return self
                .dispatch_app_confirmation(
                    self.app_confirmations.accept_signed_app(request),
                    peer.session,
                )
                .await;
        }
        let requester_instance = requester_pid
            .and_then(|pid| kernel_process::inspect(pid).ok())
            .and_then(|process| kernel_process::BoundProcess::capture(process.identity).ok());
        let require_touch = (answers_a_prompt(&request)
            && crate::app_confirmation::macos::approvals_require_touch(home))
            || always_requires_touch(&request);
        if peer.signed_app && !session_action && pin_change.is_none() && !require_touch {
            return self
                .dispatch_app_confirmation(
                    self.app_confirmations.accept_signed_app(request),
                    peer.session,
                )
                .await;
        }
        let Some(requester) = requester_pid else {
            tracing::warn!("refused a confirmation: the request carried no proof of its caller");
            return Reply::err(refusal(NO_PROOF));
        };
        if peer.remote_operator || crate::mac_scope::behind_ssh(requester) != Some(false) {
            tracing::warn!(
                pid = requester,
                "refused a confirmation: the requester is behind SSH or unreadable"
            );
            return Reply::err(refusal(APP_CONFIRMATION));
        }
        let requester = requester_pid.map_or_else(
            || "unidentified process".to_owned(),
            |pid| {
                let program = kernel_process::ancestors(pid, DEPTH)
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|process| kernel_process::executable(process.pid).ok())
                    .find_map(|path| {
                        let name = path.file_name()?.to_str()?;
                        matches!(name, "tmux" | "screen" | "Terminal" | "iTerm2" | "ghostty")
                            .then(|| name.to_owned())
                    })
                    .or_else(|| {
                        kernel_process::executable(pid)
                            .ok()?
                            .file_name()?
                            .to_str()
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "process".to_owned());
                let program: String = program
                    .chars()
                    .take(64)
                    .flat_map(char::escape_default)
                    .collect();
                let terminal = kernel_process::terminal(pid)
                    .map(|name| format!(", {}", name.escape_default()))
                    .unwrap_or_default();
                let job = if kernel_process::terminal_foreground(pid) == Some(false) {
                    self.primary().locale.pick("，后台任务", ", background job")
                } else {
                    ""
                };
                format!("{program} (PID {pid}{terminal}{job})")
            },
        );
        let locale = self.primary().locale;
        let mut reason = crate::app_confirmation::request_reason(&request, &requester, locale);
        let relay_prompt = if let Request::Approve { id, decision } = &request {
            let Some(approval) = self
                .primary()
                .relay
                .list()
                .into_iter()
                .find(|approval| &approval.id == id)
            else {
                return Reply::err(IpcError::bad_request(
                    "The permission prompt is no longer waiting",
                ));
            };
            let subject = self
                .primary()
                .store
                .session(&approval.session_id)
                .ok()
                .flatten()
                .map_or_else(
                    || approval.session_id.clone(),
                    |session| {
                        let alias = self.primary().shown_session_name(&session.session_id);
                        session.committee().map_or_else(
                            || alias.clone(),
                            |committee| format!("{committee}::{alias}"),
                        )
                    },
                );
            let command = approval
                .command
                .as_deref()
                .unwrap_or(&approval.summary)
                .lines()
                .next()
                .unwrap_or_default();
            let detail: String =
                format!("{decision:?} {:?} for {subject}: {command}", approval.kind)
                    .chars()
                    .take(512)
                    .flat_map(char::escape_default)
                    .collect();
            reason = format!("{detail} — requested by {requester}");
            Some(approval.received_at)
        } else {
            None
        };
        let approval_target = if let Request::ApproveSession { senator, decision } = &request {
            match self.primary().pending_hosted_approval(senator).await {
                Ok(target) => {
                    let subject: String = target
                        .description
                        .chars()
                        .take(120)
                        .flat_map(char::escape_default)
                        .collect();
                    reason = format!("{decision:?} {subject} — requested by {requester}");
                    Some(target)
                }
                Err(error) => return Reply::err(error),
            }
        } else {
            None
        };
        if let Request::AuthorizeNativeAuthority {
            session_id,
            approval,
        } = &request
        {
            match self.pending_native_details(session_id) {
                Ok(Some(candidate)) if &candidate.approval == approval => {
                    reason = format!(
                        "{reason}\nPID {} running {:?}, team {}, cwd {:?}, hosted {}, started {:?}",
                        candidate.pid,
                        candidate.executable,
                        candidate.signing_team.as_deref().unwrap_or("none verified"),
                        candidate.cwd,
                        candidate.hosted,
                        candidate.started_at
                    );
                }
                Ok(_) => {
                    return Reply::err(IpcError::bad_request(
                        "The pending process changed before authorization",
                    ));
                }
                Err(error) => return Reply::err(error),
            }
        }
        // The person's own grant is shown, and sealed, as exactly what it
        // authorizes.
        let mut grant_detail: Option<String> = None;
        let grant_plan = match &request {
            Request::Authorize {
                session,
                committee,
                seq,
                note,
            } if *session == SessionSelector::default() => {
                match self
                    .primary()
                    .plan_grant_auth(None, committee.clone(), *seq, note.clone())
                    .await
                {
                    Ok(super::execution_auth::Planned::Confirm(plan)) => {
                        reason = plan.reason(self.primary().locale);
                        grant_detail =
                            Some(format!("Requested by: {requester}\n{}", plan.detail()));
                        Some(plan)
                    }
                    Ok(super::execution_auth::Planned::Done(done)) => return Reply::ok(&done),
                    Err(error) => return Reply::err(error),
                }
            }
            _ => None,
        };
        if let Some(notice) = crate::app_confirmation::macos::change_notice(home, locale) {
            reason = format!("{notice}\n{reason}");
        }
        let authorization = async {
            if pin_change.is_some() {
                return Ok(self
                    .app_confirmations
                    .authenticate_helper(home, request, &reason)
                    .await);
            }
            match self.app_confirmations.enqueue_with_detail(
                request.clone(),
                &reason,
                grant_detail.as_deref(),
            ) {
                Ok(mut ticket) => Ok((&mut ticket.reply).await.ok().flatten()),
                Err(EnqueueError::AppUnavailable) => Ok(self
                    .app_confirmations
                    .authenticate_helper(home, request, &reason)
                    .await),
                Err(EnqueueError::Busy) => {
                    Err(refusal("The Senate app has too many pending confirmations"))
                }
                Err(EnqueueError::RequestTooLarge) => Err(IpcError::bad_request(
                    "The confirmation request is too large",
                )),
            }
        };
        let approved = tokio::select! {
            biased;
            _ = shutdown.changed() => None,
            _ = reader.fill_buf() => None,
            _ = tokio::time::sleep(LIFETIME) => None,
            result = authorization => match result {
                Ok(value) => value,
                Err(error) => return Reply::err(error),
            },
        };
        let Some(approved) = approved else {
            return Reply::err(refusal(APP_CONFIRMATION));
        };
        if !requester_instance.is_some_and(|process| process.live()) {
            return Reply::err(refusal(
                "The requesting process changed while waiting for authentication",
            ));
        }
        if crate::app_confirmation::macos::pending_change(home) != pin_change {
            return Reply::err(refusal(
                "The installed trust records changed while waiting for authentication",
            ));
        }
        if let Some(change) = &pin_change
            && let Err(error) = crate::app_confirmation::macos::accept_change(home, change)
        {
            return Reply::err(IpcError::bad_request(error.to_string()));
        }
        if let Some(expected) = relay_prompt {
            let Request::Approve { id, decision } = approved.into_request() else {
                unreachable!("presence request is sealed to its original payload");
            };
            return wrap(
                self.primary()
                    .answer_desktop_approval(&id, decision, Some(expected))
                    .await,
            );
        }
        if let Some(plan) = grant_plan {
            return wrap(self.primary().grant_confirmed(&plan).await);
        }
        if let Some(target) = approval_target {
            let Request::ApproveSession { decision, .. } = approved.into_request() else {
                unreachable!("presence request is sealed to its original payload");
            };
            return wrap(
                self.primary()
                    .answer_confirmed_hosted_prompt(&target, decision)
                    .await,
            );
        }
        self.dispatch_app_confirmation(approved, peer.session).await
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) async fn app_confirmed_dispatch<R: tokio::io::AsyncBufRead + Unpin>(
        self: &Arc<Self>,
        peer: PresencePeer,
        request: Request,
        _reader: &mut R,
        _shutdown: watch::Receiver<bool>,
    ) -> Reply {
        let _ = (peer.signed_app, peer.remote_operator);
        if self.user_presence_auth {
            return Reply::err(refusal(APP_CONFIRMATION));
        }
        let session_action =
            !request_effect(&request).requires_operator() && session_selector(&request).is_some();
        if session_action {
            if let Some(selector) = session_selector(&request)
                && let Err(error) = self.verify_selector_owner(peer.session, selector)
            {
                return Reply::err(error);
            }
        } else {
            let guidance = agent_refusal_guidance(&request, self.primary().config.locale);
            if let Err(error) = self
                .refuse_agent_caller(peer.operator, &request.op(), guidance)
                .await
            {
                return Reply::err(error);
            }
        }
        Box::pin(self.dispatch_authorized(request)).await
    }

    /// A desk worker's request for an execution authorization it cannot
    /// issue itself ([`person_confirmed_for_agent`]): under its active
    /// execution proxy it is served as before; without one, the person is
    /// asked once, in person, to confirm exactly this act, and only then is
    /// it posted as the person's own direct authorization. The session's
    /// verified process is the requester; nothing about it stands in for
    /// the person's authentication, and nothing is granted beyond the act.
    pub(super) async fn agent_initiated_dispatch<R: tokio::io::AsyncBufRead + Unpin>(
        self: &Arc<Self>,
        peer: PresencePeer,
        fixture: bool,
        request: Request,
        reader: &mut R,
        shutdown: watch::Receiver<bool>,
    ) -> Reply {
        use super::execution_auth::Planned;

        let (session, committee, seq, note, forward) = match &request {
            Request::Forward {
                session,
                committee,
                seq,
                note,
                ..
            } => (session, committee, *seq, note, true),
            Request::Authorize {
                session,
                committee,
                seq,
                note,
            } => (session, committee, *seq, note, false),
            _ => return self.dispatch(request).await,
        };
        let (seat, secretary) = match self.presiding(session).await {
            Ok(found) => found,
            Err(error) => return Reply::err(error),
        };
        if seat.holds_execution_proxy(&secretary).await {
            return VERIFIED_ORIGIN
                .scope("session", self.dispatch(request))
                .await;
        }
        let planned = if forward {
            seat.plan_forward_auth(&secretary, committee.clone(), seq, note.clone())
                .await
                .map(Planned::Confirm)
        } else {
            seat.plan_grant_auth(Some(&secretary), committee.clone(), seq, note.clone())
                .await
        };
        let plan = match planned {
            Ok(Planned::Confirm(plan)) => plan,
            Ok(Planned::Done(done)) => return Reply::ok(&done),
            Err(error) => return Reply::err(error),
        };
        if let Err(error) = self
            .confirm_for_agent(&peer, fixture, &plan, &request, reader, shutdown)
            .await
        {
            return Reply::err(error);
        }
        let id = match &request {
            Request::Forward { id: Some(id), .. } => id.clone(),
            _ => EventId::new(),
        };
        let result = VERIFIED_ORIGIN
            .scope("person-confirmed", async {
                if forward {
                    seat.forward_confirmed(&plan, id)
                        .await
                        .map(|f| Reply::ok(&f))
                } else {
                    seat.grant_confirmed(&plan).await.map(|a| Reply::ok(&a))
                }
            })
            .await;
        match result {
            Ok(reply) => {
                tracing::info!(
                    act = %plan.subject_line(),
                    secretary = %secretary,
                    "execution authorization posted on the person's confirmation"
                );
                reply
            }
            Err(error) => {
                tracing::warn!(
                    act = %plan.subject_line(),
                    secretary = %secretary,
                    code = %error.code,
                    "execution authorization confirmed but not posted"
                );
                Reply::err(error)
            }
        }
    }

    /// Wait for the person's one-shot confirmation of `plan`: the signed
    /// app's Touch ID / device-owner prompt, or the trusted helper's when
    /// the app is not running. Never approved without the person: refused
    /// behind SSH, for a requester that is gone, while trust records are
    /// changing, and withdrawn (`Drop for Ticket`) when the caller hangs up,
    /// the daemon stops or the prompt's lifetime ends.
    #[cfg(target_os = "macos")]
    async fn confirm_for_agent<R: tokio::io::AsyncBufRead + Unpin>(
        &self,
        peer: &PresencePeer,
        fixture: bool,
        plan: &super::execution_auth::PersonAuthPlan,
        request: &Request,
        reader: &mut R,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), IpcError> {
        use crate::app_confirmation::EnqueueError;
        use tokio::io::AsyncBufReadExt;

        enum Outcome {
            Approved,
            Declined,
            Expired,
            Canceled(&'static str),
            Refused(IpcError),
        }

        let act = plan.subject_line();
        let home = &self.primary().home;
        if crate::app_confirmation::macos::pending_change(home).is_some() {
            tracing::warn!(%act, "refused an agent-initiated confirmation: trust records are changing");
            return Err(refusal(
                "The Senate app's trust records are changing; confirm that change in person before authorizing execution",
            ));
        }
        let Some(requester) = peer.session else {
            return Err(refusal(NO_PROOF));
        };
        let Some(instance) = kernel_process::inspect(requester)
            .ok()
            .and_then(|process| kernel_process::BoundProcess::capture(process.identity).ok())
        else {
            return Err(refusal(
                "the daemon could not bind the requesting session's process",
            ));
        };
        if peer.remote_operator || crate::mac_scope::behind_ssh(requester) != Some(false) {
            tracing::warn!(%act, pid = requester, "refused an agent-initiated confirmation: the requester is behind SSH or unreadable");
            return Err(refusal(APP_CONFIRMATION));
        }
        let reason = plan.reason(self.primary().locale);
        let detail = plan.detail();
        let lifetime = *self
            .confirmation_lifetime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tracing::info!(%act, pid = requester, "execution authorization confirmation enqueued");
        let wait = async {
            match self.app_confirmations.enqueue_with_detail(
                request.clone(),
                &reason,
                Some(&detail),
            ) {
                Ok(mut ticket) => match (&mut ticket.reply).await {
                    Ok(Some(_)) => Outcome::Approved,
                    Ok(None) => Outcome::Declined,
                    Err(_) => Outcome::Expired,
                },
                // The disposable fixtures never reach the OS prompt.
                Err(EnqueueError::AppUnavailable) if fixture => {
                    Outcome::Refused(refusal("The Senate app is not running to confirm this"))
                }
                Err(EnqueueError::AppUnavailable) => match self
                    .app_confirmations
                    .authenticate_helper(home, request.clone(), &reason)
                    .await
                {
                    Some(_) => Outcome::Approved,
                    None => Outcome::Declined,
                },
                Err(EnqueueError::Busy) => {
                    Outcome::Refused(refusal("The Senate app has too many pending confirmations"))
                }
                Err(EnqueueError::RequestTooLarge) => Outcome::Refused(IpcError::bad_request(
                    "The confirmation request is too large",
                )),
            }
        };
        let outcome = tokio::select! {
            biased;
            _ = shutdown.changed() => Outcome::Canceled("the daemon is stopping"),
            _ = reader.fill_buf() => Outcome::Canceled("the caller disconnected"),
            () = tokio::time::sleep(lifetime) => Outcome::Expired,
            outcome = wait => outcome,
        };
        match outcome {
            Outcome::Approved if !instance.live() => {
                tracing::warn!(%act, "execution authorization confirmation approved for a requester that is gone");
                Err(refusal(
                    "The requesting process changed while waiting for authentication",
                ))
            }
            Outcome::Approved if crate::app_confirmation::macos::pending_change(home).is_some() => {
                Err(refusal(
                    "The installed trust records changed while waiting for authentication",
                ))
            }
            Outcome::Approved => {
                tracing::info!(%act, "execution authorization confirmation approved");
                Ok(())
            }
            Outcome::Declined => {
                tracing::info!(%act, "execution authorization confirmation declined");
                Err(IpcError::new(
                    codes::CONFIRMATION_DECLINED,
                    "The person declined the confirmation (or authentication failed); nothing was forwarded or authorized",
                ))
            }
            Outcome::Expired => {
                tracing::info!(%act, "execution authorization confirmation expired");
                Err(IpcError::new(
                    codes::CONFIRMATION_EXPIRED,
                    format!(
                        "Nobody confirmed within {} seconds; nothing was forwarded or authorized",
                        lifetime.as_secs()
                    ),
                ))
            }
            Outcome::Canceled(why) => {
                tracing::info!(%act, why, "execution authorization confirmation canceled");
                Err(IpcError::new(
                    codes::CONFIRMATION_CANCELED,
                    format!(
                        "The confirmation was withdrawn: {why}; nothing was forwarded or authorized"
                    ),
                ))
            }
            Outcome::Refused(error) => {
                tracing::warn!(%act, code = %error.code, "execution authorization confirmation refused");
                Err(error)
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    async fn confirm_for_agent<R: tokio::io::AsyncBufRead + Unpin>(
        &self,
        peer: &PresencePeer,
        fixture: bool,
        plan: &super::execution_auth::PersonAuthPlan,
        _request: &Request,
        _reader: &mut R,
        _shutdown: watch::Receiver<bool>,
    ) -> Result<(), IpcError> {
        let _ = (peer.session, fixture);
        tracing::warn!(act = %plan.subject_line(), "refused an agent-initiated confirmation: no in-person confirmation on this platform");
        Err(refusal(APP_CONFIRMATION))
    }

    /// Refuse a caller inside a coding session's process tree.
    /// `op` names the request in what is logged.
    pub(super) async fn refuse_agent_caller(
        &self,
        peer: Option<u32>,
        op: &str,
        guidance: &str,
    ) -> Result<(), IpcError> {
        let Some(peer) = peer else {
            tracing::warn!(op, guidance, "refused person-only IPC: no caller proof");
            return Err(refusal(NO_PROOF));
        };
        let me = std::process::id();
        // The daemon's own in-process clients (tests drive it so).
        if peer == me {
            return Ok(());
        }
        let _permit = self
            .process_checks
            .acquire()
            .await
            .expect("process check budget is never closed");
        let mut agents = BTreeMap::new();
        agents.insert(me, "the Senate daemon".to_owned());
        for shared in self.senates() {
            shared.agent_processes(&mut agents).map_err(|e| match e {
                StoreError::Io(ref source) if crate::fd::exhausted(source) => fd_refusal(peer),
                _ => internal(e),
            })?;
        }
        let chain = match ancestry(peer, process).await {
            Ok(chain) => chain,
            Err(ProcessLookup::Descriptors) => return Err(fd_refusal(peer)),
            Err(error) => {
                #[cfg(windows)]
                let fallback = if error == ProcessLookup::Foreign {
                    windows_snapshot_ancestry(peer).ok()
                } else {
                    None
                };
                #[cfg(not(windows))]
                let fallback: Option<Vec<(u32, String)>> = None;
                let _ = error;
                match fallback {
                    Some(chain) => chain,
                    None => {
                        tracing::warn!(
                            peer,
                            op,
                            guidance,
                            "refused person-only IPC: the caller's ancestry is unreadable"
                        );
                        return Err(refusal(
                            "the daemon could not read the calling process's ancestry",
                        ));
                    }
                }
            }
        };
        let owner = runtime_owner_in_chain(&chain, &agents);
        match owner {
            Some(owner) => {
                tracing::warn!(peer, op, %owner, guidance, "refused person-only IPC from inside a coding session's process tree");
                Err(refusal(&format!(
                    "this request comes from inside the process tree of {owner}. {guidance}"
                )))
            }
            None => {
                tracing::debug!(
                    peer,
                    op,
                    guidance,
                    "person-only IPC passed the process-tree check"
                );
                Ok(())
            }
        }
    }
}

impl Shared {
    /// The processes of this Senate's coding sessions, each with whose it is.
    fn agent_processes(&self, out: &mut BTreeMap<u32, String>) -> Result<(), StoreError> {
        for session in self.store.sessions()? {
            if session.state == SessionState::Ended {
                continue;
            }
            if let Some(pid) = session.claude_pid {
                out.insert(pid, Address::senator(&session.agent).in_text());
            }
        }
        self.managed_acp.insert_agent_processes(out);
        let paths = Paths::new(&self.home);
        for id in host::running_ids(&paths)? {
            let owner = match self.store.session_for_host(&id)? {
                Some(native) => self
                    .store
                    .session(&native)?
                    .map(|s| Address::senator(&s.agent).in_text()),
                None => None,
            }
            .unwrap_or_else(|| format!("terminal host {id}"));
            for pid in [host::host_pid(&paths, &id), host::child_pid(&paths, &id)]
                .into_iter()
                .flatten()
            {
                out.insert(pid, owner.clone());
            }
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ProcessLookup {
    Unreadable,
    Descriptors,
    /// Owned by another user (a root `login` or `sshd` above a shell).
    Foreign,
}

impl From<std::io::Error> for ProcessLookup {
    fn from(error: std::io::Error) -> Self {
        if crate::fd::exhausted(&error) {
            Self::Descriptors
        } else if kernel_process::foreign(&error) {
            Self::Foreign
        } else {
            Self::Unreadable
        }
    }
}

fn fd_refusal(peer: u32) -> IpcError {
    tracing::warn!(
        peer,
        "refused person-only IPC: the daemon is out of file descriptors"
    );
    // Keep failing closed, but report a daemon error rather than implying
    // that the caller is an agent.
    IpcError::internal(
        "the daemon is out of file descriptors and could not verify the caller; try again",
    )
}

/// Read the parent PID and executable name from the kernel's process table.
async fn process(pid: u32) -> Result<(u32, String), ProcessLookup> {
    let process = kernel_process::inspect(pid)?;
    Ok((process.parent_pid, process.name))
}

/// Bootstrap and repair must also work before a daemon is listening.
pub async fn check_host_process_tree(locale: Locale) -> Result<(), IpcError> {
    let refused = || {
        IpcError::new(
            codes::NOT_A_PERSON,
            locale.pick(
                "请从自己的终端管理主机服务或配置。",
                "Manage the host service or configuration from your own terminal.",
            ),
        )
    };
    let chain = ancestry(std::process::id(), process)
        .await
        .map_err(|_| refused())?;
    if runtime_owner_in_chain(&chain, &BTreeMap::new()).is_some()
        || chain.iter().skip(1).any(|(_, name)| {
            ["senate", "senated"]
                .iter()
                .any(|exe| kernel_process::matches_runtime_name(name, exe))
        })
    {
        return Err(refused());
    }
    Ok(())
}

/// Find the first coding-session or runtime process in `chain`.
fn runtime_owner_in_chain(
    chain: &[(u32, String)],
    agents: &BTreeMap<u32, String>,
) -> Option<String> {
    chain.iter().find_map(|(pid, name)| {
        agents
            .get(pid)
            .cloned()
            .or_else(|| is_agent_runtime(name).then(|| format!("a `{name}` process (pid {pid})")))
    })
}

/// Walk a Windows process snapshot upward from `start` (up to `DEPTH` steps,
/// stopping on cycle, missing entry, or `pid <= 1`) when `OpenProcess` on a
/// same-user High-IL peer fails with `ERROR_ACCESS_DENIED`.
#[cfg(any(windows, test))]
fn snapshot_ancestry(
    start: u32,
    entries: &[crate::win_scope::ProcessSnapshotEntry],
) -> Result<Vec<(u32, String)>, ProcessLookup> {
    let mut chain = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut pid = start;
    for _ in 0..DEPTH {
        if pid <= 1 || !seen.insert(pid) {
            break;
        }
        let Some(entry) = entries.iter().find(|entry| entry.pid == pid) else {
            break;
        };
        let name = entry
            .name
            .strip_suffix(".exe")
            .or_else(|| entry.name.strip_suffix(".EXE"))
            .unwrap_or(&entry.name)
            .to_owned();
        chain.push((pid, name));
        pid = entry.parent;
    }
    if chain.is_empty() {
        Err(ProcessLookup::Unreadable)
    } else {
        Ok(chain)
    }
}

#[cfg(windows)]
fn windows_snapshot_ancestry(peer: u32) -> Result<Vec<(u32, String)>, ProcessLookup> {
    let entries: Vec<crate::win_scope::ProcessSnapshotEntry> = crate::win::processes()?
        .into_iter()
        .map(|entry| crate::win_scope::ProcessSnapshotEntry {
            pid: entry.pid,
            parent: entry.parent,
            name: entry.name,
        })
        .collect();
    snapshot_ancestry(peer, &entries)
}

/// `start` and every process above it up to pid 1, each with its name, or
/// an error when a process cannot be read before then.
async fn ancestry<F, Fut>(start: u32, read: F) -> Result<Vec<(u32, String)>, ProcessLookup>
where
    F: Fn(u32) -> Fut,
    Fut: std::future::Future<Output = Result<(u32, String), ProcessLookup>>,
{
    let mut chain = Vec::new();
    let mut pid = start;
    loop {
        if chain.len() >= DEPTH || chain.iter().any(|(seen, _)| *seen == pid) {
            return Err(ProcessLookup::Unreadable);
        }
        if pid <= 1 {
            chain.push((pid, String::new()));
            return Ok(chain);
        }
        let (parent, name) = match read(pid).await {
            // The user's own chain ends below another user's process, as
            // the kernel's own ancestry walk does.
            Err(ProcessLookup::Foreign) if pid != start => return Ok(chain),
            result => result?,
        };
        chain.push((pid, name));
        pid = parent;
    }
}

fn refusal(message: &str) -> IpcError {
    IpcError::new(codes::NOT_A_PERSON, message)
}

#[cfg(test)]
mod tests {
    /// The OS errors for a process of another user, and for running out
    /// of descriptors or handles.
    #[cfg(unix)]
    const FOREIGN: i32 = libc::EPERM;
    #[cfg(windows)]
    const FOREIGN: i32 = 5;
    #[cfg(unix)]
    const EXHAUSTED: [i32; 2] = [libc::EMFILE, libc::ENFILE];
    #[cfg(windows)]
    const EXHAUSTED: [i32; 1] = [4];

    #[tokio::test]
    async fn request_effect_and_final_author_do_not_inherit_session_authority() {
        let session = serde_json::json!({"session_id":"fixture"});
        let examples = [
            (
                serde_json::json!({"op":"answer","session":session,"as_person":true,"thread":1,"body":"answer"}),
                RequestEffect::PersonWrite,
            ),
            (
                serde_json::json!({"op":"memory_edit","session":session,"targets":[1],"text":"correction"}),
                RequestEffect::PersonWrite,
            ),
            (
                serde_json::json!({"op":"take","session":session,"thread":1}),
                RequestEffect::PersonWrite,
            ),
            (
                serde_json::json!({"op":"secretaries","session":session,"action":"add","for":"operator","secretary":"agent"}),
                RequestEffect::Presence,
            ),
            (
                serde_json::json!({"op":"secretaries","session":session,"action":"list"}),
                RequestEffect::SessionOrRead,
            ),
            (
                serde_json::json!({"op":"answer","session":session,"thread":1,"body":"answer"}),
                RequestEffect::SessionOrRead,
            ),
        ];
        for (wire, expected) in examples {
            let request: Request = serde_json::from_value(wire).unwrap();
            assert_eq!(request_effect(&request), expected);
            assert_eq!(
                crate::app_confirmation::required(&request),
                expected == RequestEffect::Presence
            );
            if expected == RequestEffect::PersonWrite {
                assert!(person_only(&request).is_some());
            }
        }
        for origin in [
            "session",
            "unverified",
            "person-terminal",
            "app",
            "remote-app",
            "remote-node",
            "remote-node-person",
        ] {
            VERIFIED_ORIGIN
                .scope(origin, async {
                    assert!(check_person_author(false).is_ok());
                    assert_eq!(
                        check_person_author(true).is_ok(),
                        matches!(
                            origin,
                            "person-terminal" | "app" | "remote-app" | "remote-node-person"
                        )
                    );
                })
                .await;
        }
    }

    /// The human's gavel: recording a decision is the person's own write,
    /// guarded like `say` and `take` (refused from an agent's process tree,
    /// never served on a session's authority), and not a Speaker-level act
    /// that waits on a confirmation.
    #[test]
    fn recording_a_decision_is_person_only() {
        let request: Request = serde_json::from_value(serde_json::json!({
            "op": "record_decision", "committee": "senate", "thread": 7, "summary": "Ship it"
        }))
        .unwrap();
        assert!(matches!(
            &request,
            Request::RecordDecision { thread: Some(senate_core::Seq(7)), summary, .. } if summary == "Ship it"
        ));
        assert_eq!(request_effect(&request), RequestEffect::PersonWrite);
        assert!(request_effect(&request).requires_operator());
        assert!(!crate::app_confirmation::required(&request));
        // No session selector: nothing a session could lend it.
        assert_eq!(session_selector(&request), None);
        assert!(!requires_role_proof(&request));
        // An agent is refused, told to propose instead.
        for locale in [Locale::En, Locale::Zh] {
            let guidance = person_only_in(&request, locale).expect("person-only");
            assert!(guidance.contains("propose_decision"), "{guidance}");
            assert_eq!(agent_refusal_guidance(&request, locale), guidance);
        }
        // Behind SSH it stands with `say`: not one of the moved operator
        // writes.
        assert!(!refused_behind_ssh(&request));
        #[cfg(target_os = "macos")]
        assert_eq!(
            ipc::proof_kind(&request),
            Some((crate::mac_scope::ProofKind::Operator, true))
        );
        // Same tier as the person's other thread writes.
        let say: Request = serde_json::from_value(serde_json::json!({
            "op": "say", "session": {}, "kind": "note", "body": "hi"
        }))
        .unwrap();
        assert_eq!(request_effect(&request), request_effect(&say));
        assert_eq!(person_only(&say).is_some(), person_only(&request).is_some());
    }

    #[test]
    fn an_a2a_secretary_claim_needs_operator_origin_and_covers_only_host_actions() {
        let orca = crate::a2a_secretary::selector(&"orca".parse().unwrap());
        let hosted = SessionSelector {
            session_id: Some("hosted".into()),
            claude_pid: None,
        };
        let host_actions = |session: &SessionSelector| {
            let spawn = |chair: bool| Request::Spawn {
                remote_caller: None,
                attempt_id: None,
                session: session.clone(),
                runtime: Some(ipc::HostedRuntime::Claude),
                profile: None,
                committee: "ios-bugfix".parse().unwrap(),
                chair,
                secretary: false,
                alias: None,
                duty: None,
                cwd: PathBuf::from("/tmp").into(),
                prompt: None,
                model: ipc::HostedModel::default(),
                machine: None,
            };
            [
                spawn(false),
                spawn(true),
                Request::Restore {
                    session: session.clone(),
                    senator: "ios-bugfix::docs".parse().unwrap(),
                    model: ipc::HostedModel::default(),
                },
                Request::Stop {
                    session: session.clone(),
                    senator: "ios-bugfix::docs".parse().unwrap(),
                    cleanup_worktree: true,
                    force: false,
                },
            ]
        };
        // The claim is no session proof: its caller proves an operator's
        // origin, as for the person's own spawn, restore and stop.
        for request in host_actions(&orca) {
            assert_eq!(request_effect(&request), RequestEffect::Operator);
            assert!(operator_only(&request));
            assert!(person_only(&request).is_some());
        }
        // A hosted role holder is still proven by its own process.
        for request in host_actions(&hosted) {
            assert_eq!(request_effect(&request), RequestEffect::SessionOrRead);
            assert!(!operator_only(&request));
            assert!(requires_role_proof(&request));
        }
        // Nothing else is served on the claim: every other request stays a
        // session's, which no process can prove for a virtual session.
        for request in [
            Request::Whoami {
                session: orca.clone(),
            },
            Request::SetChair {
                session: orca.clone(),
                committee: None,
                senator: "x".parse().unwrap(),
            },
        ] {
            assert_eq!(request_effect(&request), RequestEffect::SessionOrRead);
            assert_eq!(session_selector(&request), Some(&orca));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn no_process_can_prove_an_a2a_secretary_session() {
        let dir = tempfile::tempdir().unwrap();
        let front = test_front(dir.path(), Some(false), Locale::En).await;
        let orca = crate::a2a_secretary::selector(&"orca".parse().unwrap());
        let me = Some(std::process::id());
        for refused in [
            front.verify_bound_selector(me, &orca),
            front.verify_selector_owner(me, &orca),
        ] {
            assert!(refused.is_err(), "{refused:?}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_sweep_ends_an_unhosted_session_only_on_proof_it_ended() {
        let dir = tempfile::tempdir().unwrap();
        let mut alive = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = alive.id().unwrap();
        let identity = kernel_process::inspect(pid).unwrap().identity;
        let front = test_front(dir.path(), Some(false), Locale::En).await;
        let shared = front.primary();
        let store = &shared.store;
        let transcript = dir.path().join("rollout.jsonl");
        std::fs::write(&transcript, "{}\n").unwrap();
        let register = |id: &str, runtime: Runtime, transcript: Option<&std::path::Path>| {
            store
                .upsert_session(&crate::state::SessionUpsert {
                    session_id: id.into(),
                    cwd: dir.path().into(),
                    git_root: None,
                    branch: None,
                    inferred_committee: None,
                    socket: None,
                    token: None,
                    claude_pid: None,
                    transcript_path: transcript.map(|path| path.display().to_string()),
                    ancestor_pids: Vec::new(),
                    runtime,
                    agent: agent::session_name(runtime, id),
                    agent_source: AgentSource::Session,
                })
                .unwrap();
        };
        let owned_by = |id: &str, owner: kernel_process::BoundProcess| {
            register(id, Runtime::Codex, None);
            store.claim_native_process(id, &owner, false).unwrap();
        };
        let long_ago = chrono::Utc::now() - chrono::Duration::hours(3);
        // Codex whose owner runs: kept, however quiet.
        owned_by(
            "codex-live",
            kernel_process::BoundProcess::capture(identity).unwrap(),
        );
        store.set_last_seen("codex-live", long_ago).unwrap();
        // Its owner was of an earlier boot, though this boot gave a live
        // process the same PID and birth.
        owned_by(
            "codex-earlier-boot",
            kernel_process::BoundProcess::from_parts("an-earlier-boot", pid, identity.birth),
        );
        // Its owner's PID now belongs to a process born later.
        owned_by(
            "codex-reused-pid",
            kernel_process::BoundProcess::capture(kernel_process::ProcessIdentity {
                pid,
                birth: identity.birth.wrapping_sub(1),
            })
            .unwrap(),
        );
        // No owner on record: a long silence ends it, a recent hook or
        // transcript write keeps it.
        register("codex-unowned-quiet", Runtime::Codex, None);
        store
            .set_last_seen("codex-unowned-quiet", long_ago)
            .unwrap();
        register("codex-unowned-recent", Runtime::Codex, None);
        register("codex-unowned-writing", Runtime::Codex, Some(&transcript));
        store
            .set_last_seen("codex-unowned-writing", long_ago)
            .unwrap();
        // agy with no presence lock file at all: the same.
        let agy_quiet = Runtime::Agy.session_key("5d0c6a52-7f3e-4b1a-9c2d-3e4f5a6b7c8d");
        let agy_recent = Runtime::Agy.session_key("6e1d7b63-8a4f-4c2b-8d3e-4f5a6b7c8d9e");
        register(&agy_quiet, Runtime::Agy, None);
        store.set_last_seen(&agy_quiet, long_ago).unwrap();
        register(&agy_recent, Runtime::Agy, None);
        store
            .set_last_seen(
                &agy_recent,
                chrono::Utc::now() - chrono::Duration::minutes(5),
            )
            .unwrap();

        let live: std::collections::BTreeSet<String> = shared
            .checked_live_sessions()
            .unwrap()
            .into_iter()
            .map(|session| session.session_id)
            .collect();
        let state = |id: &str| store.session(id).unwrap().unwrap().state;
        for kept in [
            "codex-live",
            "codex-unowned-recent",
            "codex-unowned-writing",
            agy_recent.as_str(),
        ] {
            assert!(live.contains(kept), "{kept} was ended: {live:?}");
            assert_eq!(state(kept), SessionState::Live, "{kept}");
        }
        for ended in [
            "codex-earlier-boot",
            "codex-reused-pid",
            "codex-unowned-quiet",
            agy_quiet.as_str(),
        ] {
            assert!(!live.contains(ended), "{ended} is still live");
            assert_eq!(state(ended), SessionState::Stale, "{ended}");
        }

        // Its owner exits: the next sweep ends it too.
        alive.kill().await.unwrap();
        alive.wait().await.unwrap();
        let live = shared.checked_live_sessions().unwrap();
        assert!(
            live.iter()
                .all(|session| session.session_id != "codex-live")
        );
        assert_eq!(state("codex-live"), SessionState::Stale);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn verified_codex_owner_recovers_stale_session_after_reconnect_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let process = || {
            tokio::process::Command::new("/bin/sleep")
                .arg("30")
                .kill_on_drop(true)
                .spawn()
                .unwrap()
        };
        let codex = process();
        let other = process();
        let pid = codex.id().unwrap();
        let other_pid = other.id().unwrap();
        let front = test_front(dir.path(), Some(false), Locale::En).await;
        let store = &front.primary().store;
        for (id, pid) in [("codex-thread", pid), ("other-thread", other_pid)] {
            let session = store
                .upsert_session(&crate::state::SessionUpsert {
                    session_id: id.into(),
                    cwd: dir.path().into(),
                    git_root: None,
                    branch: None,
                    inferred_committee: None,
                    socket: None,
                    token: None,
                    claude_pid: None,
                    transcript_path: None,
                    ancestor_pids: Vec::new(),
                    runtime: Runtime::Codex,
                    agent: agent::session_name(Runtime::Codex, id),
                    agent_source: AgentSource::Session,
                })
                .unwrap();
            let identity = kernel_process::inspect(pid).unwrap().identity;
            let owner = kernel_process::BoundProcess::capture(identity).unwrap();
            store.claim_native_process(id, &owner, false).unwrap();
            if id == "codex-thread" {
                assert!(store.record_transport(&session, false).unwrap());
            }
        }
        store
            .reset_for_epoch("http://127.0.0.1:1", "new-epoch")
            .unwrap();
        drop(front);

        let front = test_front(dir.path(), Some(false), Locale::En).await;
        let store = &front.primary().store;
        let selector = SessionSelector {
            session_id: Some("codex-thread".into()),
            claude_pid: Some(pid),
        };
        let state = || store.session("codex-thread").unwrap().unwrap();
        let stale = state();
        assert_eq!(stale.state, SessionState::Stale);
        for peer in [None, Some(other_pid)] {
            assert!(front.verify_selector_owner(peer, &selector).is_err());
        }
        assert_eq!(state(), stale);
        assert_eq!(
            front.verify_selector_owner(Some(pid), &selector).unwrap(),
            "codex-thread"
        );
        let live = state();
        assert!(live.is_live());
        assert_eq!(live.incarnation, stale.incarnation);
        assert_eq!(live.socket_ok, stale.socket_ok);
        assert!(
            front
                .verify_selector_owner(Some(other_pid), &selector)
                .is_err()
        );
        store
            .set_session_state("codex-thread", SessionState::Ended)
            .unwrap();
        assert!(front.verify_selector_owner(Some(pid), &selector).is_err());
        let owner = store
            .verified_native_owner("codex-thread")
            .unwrap()
            .unwrap();
        assert!(!store.revive_native_codex(&stale, &owner).unwrap());
        assert_eq!(state().state, SessionState::Ended);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn join_registers_an_unserved_session_only_for_a_caller_inside_its_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let front = test_front(dir.path(), Some(false), Locale::En).await;
        // This test process stands in for the Codex program, a child of it
        // for the MCP server Codex starts, and a process launchd adopted
        // for anyone else on the machine.
        let config = Paths::new(dir.path()).config();
        let mut doc: toml_edit::DocumentMut =
            std::fs::read_to_string(&config).unwrap().parse().unwrap();
        let codex = std::env::current_exe().unwrap();
        doc["codex"]["bin"] = toml_edit::value(codex.to_str().unwrap());
        std::fs::write(&config, doc.to_string()).unwrap();
        let inside = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let inside = inside.id();
        let adopted = ReparentedChild::spawn().await;
        let outside = Some(adopted.0);

        let shared = front.primary();
        let store = &shared.store;
        let report: crate::ipc::HookReport = serde_json::from_value(serde_json::json!({
            "event": "user_prompt_submit", "runtime": "codex",
            "session_id": "thread", "cwd": dir.path(),
        }))
        .unwrap();
        assert_eq!(shared.on_hook(report, true).await.unwrap(), None);
        let selector = SessionSelector {
            session_id: Some("thread".into()),
            claude_pid: None,
        };
        for peer in [None, outside] {
            let refused = front.register_for_join(peer, &selector, false).await;
            assert!(refused.is_err(), "{peer:?}: {refused:?}");
            assert_eq!(store.session("thread").unwrap(), None);
            assert!(front.verify_selector_owner(inside, &selector).is_err());
        }

        front
            .register_for_join(inside, &selector, false)
            .await
            .unwrap();
        let session = store.session("thread").unwrap().unwrap();
        assert_eq!(session.agent.as_str(), "codex-thread");
        assert_eq!(
            front.verify_selector_owner(inside, &selector).unwrap(),
            "thread"
        );
        assert!(front.verify_selector_owner(outside, &selector).is_err());
        // Registered once: a second join finds the session on record.
        front
            .register_for_join(outside, &selector, false)
            .await
            .unwrap();
        assert!(front.verify_selector_owner(outside, &selector).is_err());
    }

    #[tokio::test]
    async fn unverified_session_errors_guide_the_caller_in_both_locales() {
        let selector = SessionSelector {
            session_id: Some("missing".into()),
            claude_pid: None,
        };
        for (locale, text) in [
            (
                Locale::En,
                "This window lost its Senate connection. Reopen Codex or Claude, resume the conversation, and try again.",
            ),
            (
                Locale::Zh,
                "当前窗口的 Senate 连接已失效。请重新打开 Codex 或 Claude，恢复原会话后重试。",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let front = test_front(dir.path(), Some(false), locale).await;
            for error in [
                front.verify_selector_owner(None, &selector).unwrap_err(),
                front.verify_bound_selector(None, &selector).unwrap_err(),
                front.whoami(None, &selector).await.unwrap_err(),
            ] {
                assert_eq!(error.message, text);
            }
        }
    }

    #[test]
    fn person_and_session_writes_require_their_own_proofs() {
        let person = SessionSelector::default();
        let runtime = SessionSelector {
            session_id: Some("runtime".into()),
            claude_pid: None,
        };
        let post = |session| Request::Post {
            session,
            body: "fixture".into(),
            proposal: false,
            committee: None,
            agent: None,
            id: None,
        };
        assert!(person_only(&post(person)).is_some());
        assert!(person_only(&post(runtime.clone())).is_none());
        assert_eq!(session_selector(&post(runtime.clone())), Some(&runtime));
        let end = Request::SessionEnd {
            session_id: "runtime".into(),
            reason: None,
        };
        assert_eq!(session_id_claim(&end), Some("runtime"));
        assert_eq!(
            session_id_claim(&Request::Waiting {
                session_id: "runtime".into()
            }),
            Some("runtime")
        );
        assert!(!crate::app_confirmation::required(
            &Request::SessionForget {
                session_id: "runtime".into()
            }
        ));
        assert_eq!(
            request_effect(&Request::SessionForget {
                session_id: "runtime".into()
            }),
            RequestEffect::Operator
        );
        for writable in [false, true] {
            let request = Request::OpenViewer {
                host: EventId::new(),
                writable,
                attempt_id: None,
            };
            assert!(person_only(&request).is_some());
            assert_eq!(request_effect(&request), RequestEffect::Operator);
            assert!(!crate::app_confirmation::required(&request));
        }
        // A session's terminal anywhere in the cluster: the person's own,
        // with no prompt here; writable refused behind SSH, a watch not.
        for attach in [false, true] {
            let request = Request::SessionTerminal {
                session_id: "s-1".into(),
                attach,
                report_views: false,
            };
            assert!(person_only(&request).is_some());
            assert_eq!(request_effect(&request), RequestEffect::Operator);
            assert!(!crate::app_confirmation::required(&request));
            assert_eq!(refused_behind_ssh(&request), attach);
            assert!(super::super::managed_acp::refusal(&request).is_some());
            #[cfg(target_os = "macos")]
            assert_eq!(
                ipc::proof_kind(&request),
                Some((crate::mac_scope::ProofKind::Operator, true))
            );
        }
    }

    #[test]
    fn speaker_level_and_prompt_free_requests_match_policy_and_refuse_hosted_callers() {
        use senate_core::CommitteeSeatAction;
        use senate_core::alias::AliasName;
        use senate_observe::{AdminRequest, CreateGrant, Preview, Scope};

        let committee = senate_core::CommitteeId::new("senate").unwrap();
        let senator: SenatorName = "codex-1".parse().unwrap();
        let alias: SenatorName = "reviewer".parse().unwrap();
        let bare = AliasName::bare(senator.clone());
        let person = SessionSelector::default();
        let hosted_session = SessionSelector {
            session_id: Some("hosted-1".into()),
            claude_pid: None,
        };

        let speaker_level: Vec<Request> = vec![
            Request::DeskDecide {
                committee: committee.clone(),
                seq: senate_core::Seq(1),
                item_id: EventId::new(),
                id: EventId::new(),
                decision: ipc::DeskDecision::Forward,
            },
            Request::Forward {
                session: person.clone(),
                committee: committee.clone(),
                seq: senate_core::Seq(1),
                authorize: false,
                note: None,
                id: None,
            },
            Request::Refuse {
                session: person.clone(),
                committee: committee.clone(),
                seq: senate_core::Seq(1),
                reason: "no".into(),
                id: None,
            },
            Request::Desk {
                set: Some(vec![senator.clone()]),
            },
            Request::Secretaries {
                session: person.clone(),
                action: ipc::SecretaryOp::Add,
                for_: None,
                secretary: Some(senator.clone()),
                expires_at: None,
            },
            Request::SetSecretarySession {
                target_session: Some("s".into()),
                senator: None,
                principal: None,
                appointed: true,
            },
            Request::EnsureSecretary,
            Request::SetChair {
                session: person.clone(),
                committee: Some(committee.clone()),
                senator: senator.clone(),
            },
            Request::Spawn {
                remote_caller: None,
                attempt_id: None,
                session: person.clone(),
                runtime: Some(ipc::HostedRuntime::Claude),
                profile: None,
                committee: committee.clone(),
                chair: true,
                secretary: false,
                alias: None,
                duty: None,
                cwd: PathBuf::from("/tmp").into(),
                prompt: None,
                model: ipc::HostedModel::default(),
                machine: None,
            },
            Request::Spawn {
                remote_caller: None,
                attempt_id: None,
                session: hosted_session.clone(),
                runtime: Some(ipc::HostedRuntime::Claude),
                profile: None,
                committee: committee.clone(),
                chair: false,
                secretary: true,
                alias: None,
                duty: None,
                cwd: PathBuf::from("/tmp").into(),
                prompt: None,
                model: ipc::HostedModel::default(),
                machine: None,
            },
            Request::DeskOpenCommittee {
                session: person.clone(),
                committee: committee.clone(),
                cwd: PathBuf::from("/tmp"),
                runtime: None,
                profile: None,
                alias: None,
                duty: None,
                prompt: None,
                model: Default::default(),
            },
            Request::SpeakerAlias {
                session: person.clone(),
                committee: committee.clone(),
                senator: senator.clone(),
                alias: alias.clone(),
            },
            Request::SpeakerUnseat {
                session: person.clone(),
                committee: committee.clone(),
                senator: senator.clone(),
                id: None,
            },
            Request::ArchiveCommittee {
                committee: committee.clone(),
                archived: true,
                id: None,
            },
            Request::DeskWorker {
                command: senate_core::worker::Admin::Issue {
                    worker: "bot".parse().unwrap(),
                    committees: [committee.clone()].into_iter().collect(),
                    desk_inbox: None,
                },
            },
            Request::DeskWorker {
                command: senate_core::worker::Admin::Rotate { id: EventId::new() },
            },
            Request::AuthorizeNativeAuthority {
                session_id: "native-1".into(),
                approval: EventId::new(),
            },
            Request::Approve {
                id: "approval-1".into(),
                decision: crate::approvals::Decision::Allow,
            },
            Request::ApproveSession {
                senator: bare.clone(),
                decision: crate::approvals::Decision::Allow,
            },
            Request::RemoteControl {
                command: crate::remote::Control::PrepareEnable {
                    listen: "127.0.0.1:9000".parse().unwrap(),
                },
            },
            Request::RemoteControl {
                command: crate::remote::Control::Pair {
                    scopes: crate::remote::Scopes {
                        watch: true,
                        attach: false,
                        ..Default::default()
                    },
                    valid_secs: Some(60),
                },
            },
            Request::RemoteControl {
                command: crate::remote::Control::PrepareEnroll,
            },
            Request::ObserveAdmin {
                command: AdminRequest::Create {
                    grant: CreateGrant {
                        name: "scene".into(),
                        committees: Some(vec![committee.clone()]),
                        all_committees: false,
                        scope: Scope::Metadata,
                        lines: None,
                        origins: Vec::new(),
                        topology: false,
                        expires_in_days: None,
                    },
                },
            },
            Request::ObserveAdmin {
                command: AdminRequest::Publish {
                    committee: committee.clone(),
                    seq: senate_core::Seq(1),
                    reviewed: Preview {
                        committee: committee.clone(),
                        event_id: EventId::new(),
                        line: "line".into(),
                    },
                },
            },
        ];

        let newly_prompt_free: Vec<Request> = vec![
            Request::Attach {
                senator: bare.clone(),
            },
            Request::OpenViewer {
                host: EventId::new(),
                writable: false,
                attempt_id: None,
            },
            Request::OpenViewer {
                host: EventId::new(),
                writable: true,
                attempt_id: None,
            },
            Request::Stop {
                session: person.clone(),
                senator: bare.clone(),
                cleanup_worktree: false,
                force: false,
            },
            Request::Restore {
                session: person.clone(),
                senator: bare.clone(),
                model: ipc::HostedModel::default(),
            },
            Request::Replace {
                senator: bare.clone(),
                prompt: None,
                model: ipc::HostedModel::default(),
            },
            Request::Pause {
                senator: bare.clone(),
                force: false,
                timeout_secs: None,
            },
            Request::Resume {
                senator: bare.clone(),
            },
            Request::RestartHost {
                senator: bare.clone(),
                host: EventId::new(),
                force: false,
            },
            Request::PruneHosts,
            Request::SessionForget {
                session_id: "s-1".into(),
            },
            Request::RebindHost {
                host: EventId::new().to_string(),
                to: bare.clone(),
            },
            Request::SetAlias {
                senator: bare.clone(),
                alias: alias.clone(),
                committee: Some(committee.clone()),
            },
            Request::RemoveAlias {
                primary: senator.clone(),
                alias: alias.clone(),
                committee: Some(committee.clone()),
            },
            Request::SetCommitteeSeat {
                committee: committee.clone(),
                request: senate_core::api::SetCommitteeSeat {
                    senator: senator.clone(),
                    action: CommitteeSeatAction::Unseat,
                    id: Default::default(),
                    acted_by: None,
                    duty: None,
                    keep_alias: false,
                },
            },
            Request::SetCard {
                session: person.clone(),
                target: ipc::CardTarget::Own,
                document: "{}".into(),
            },
            Request::DeskWorker {
                command: senate_core::worker::Admin::Revoke { id: EventId::new() },
            },
            Request::ObserveAdmin {
                command: AdminRequest::Revoke {
                    id: "grant-1".into(),
                },
            },
            Request::ObserveAdmin {
                command: AdminRequest::Withdraw {
                    committee: committee.clone(),
                    seq: senate_core::Seq(1),
                },
            },
            Request::Secretaries {
                session: person.clone(),
                action: ipc::SecretaryOp::Remove,
                for_: None,
                secretary: Some(senator.clone()),
                expires_at: None,
            },
        ];

        let check_refusal_text = |guidance: &str, request: &Request| {
            let lower = guidance.to_ascii_lowercase();
            assert!(
                lower.contains("mcp") || lower.contains("ask the person"),
                "refusal guidance for {request:?} must direct the agent to MCP tools or the person: {guidance:?}"
            );
            assert!(
                lower.contains("ask the person"),
                "refusal guidance for {request:?} must tell the agent to ask the person: {guidance:?}"
            );
        };

        for request in &speaker_level {
            assert_eq!(
                request_effect(request),
                RequestEffect::Presence,
                "expected Presence for {request:?}"
            );
            assert!(
                crate::app_confirmation::required(request),
                "expected app_confirmation::required for {request:?}"
            );
            #[cfg(target_os = "macos")]
            assert_eq!(
                ipc::proof_kind(request),
                Some((crate::mac_scope::ProofKind::Operator, true)),
                "expected required Operator proof for {request:?}"
            );
            let guidance = agent_refusal_guidance(request, Locale::En);
            check_refusal_text(guidance, request);
        }

        for request in &newly_prompt_free {
            assert_eq!(
                request_effect(request),
                RequestEffect::Operator,
                "expected Operator for {request:?}"
            );
            assert!(
                !crate::app_confirmation::required(request),
                "expected prompt-free (not app_confirmation::required) for {request:?}"
            );
            #[cfg(target_os = "macos")]
            assert_eq!(
                ipc::proof_kind(request),
                Some((crate::mac_scope::ProofKind::Operator, true)),
                "expected required Operator proof for {request:?}"
            );
            let guidance = person_only(request)
                .unwrap_or_else(|| panic!("expected person_only guidance for {request:?}"));
            check_refusal_text(guidance, request);
            // Off the presence path, which refused SSH, but still refused
            // from behind SSH, except the read-only viewer.
            let read_only = matches!(
                request,
                Request::OpenViewer {
                    writable: false,
                    ..
                }
            );
            assert_eq!(
                refused_behind_ssh(request),
                !read_only,
                "SSH refusal for {request:?}"
            );
        }
        // Reads, a session's own card and a list stay open to SSH.
        for request in [
            Request::Secretaries {
                session: person.clone(),
                action: ipc::SecretaryOp::List,
                for_: None,
                secretary: None,
                expires_at: None,
            },
            Request::CleanupPlan {
                scope: crate::cleanup::Scope::default(),
            },
            Request::SetCard {
                session: hosted_session.clone(),
                target: ipc::CardTarget::Own,
                document: "{}".into(),
            },
        ] {
            assert!(!refused_behind_ssh(&request), "{request:?}");
        }

        // Session-owned card writes stay SessionOrRead and prompt-free.
        let session_card = Request::SetCard {
            session: hosted_session,
            target: ipc::CardTarget::Own,
            document: "{}".into(),
        };
        assert_eq!(request_effect(&session_card), RequestEffect::SessionOrRead);
        assert!(!crate::app_confirmation::required(&session_card));
        assert_eq!(person_only(&session_card), None);
        #[cfg(target_os = "macos")]
        assert_eq!(
            ipc::proof_kind(&session_card),
            Some((crate::mac_scope::ProofKind::Session, false))
        );

        #[cfg(target_os = "macos")]
        {
            let hosted_sentence =
                crate::mac_scope::ProofFailure::Refused(crate::mac_scope::Refusal::HostedAgent)
                    .sentence("dev.senate.senated.person-approval.test.scope");
            let lower = hosted_sentence.to_ascii_lowercase();
            assert!(
                lower.contains("mcp") && lower.contains("ask the person"),
                "hosted_agent refusal must mention MCP tools and asking the person: {hosted_sentence:?}"
            );
        }
    }

    #[test]
    fn a_cleanup_is_the_persons_to_read_and_takes_one_authentication_to_apply() {
        let scope = crate::cleanup::Scope::default();
        let read = Request::CleanupPlan {
            scope: scope.clone(),
        };
        let apply = Request::CleanupApply {
            plan: Box::new(crate::cleanup::Plan {
                scope,
                senate: "/acme".into(),
                person: "alice".parse().unwrap(),
                epoch: "e".into(),
                derived_at: chrono::Utc::now(),
                committees: Vec::new(),
                sessions: Vec::new(),
            }),
        };
        // Neither is an agent's, whatever session it names: there is no
        // session to name.
        for request in [&read, &apply] {
            assert!(person_only(request).is_some());
            assert_eq!(session_selector(request), None);
        }
        // Reading asks for nothing; applying asks once, for the whole plan.
        assert_eq!(request_effect(&read), RequestEffect::SessionOrRead);
        assert!(!crate::app_confirmation::required(&read));
        assert_eq!(request_effect(&apply), RequestEffect::Presence);
        assert!(crate::app_confirmation::required(&apply));
        assert!(operator_only(&apply));
    }

    #[test]
    fn the_persons_own_acts_are_guarded_and_a_sessions_are_not() {
        use senate_core::CommitteeSeatAction;
        let person = SessionSelector::default();
        let session = SessionSelector {
            session_id: Some("s".into()),
            claude_pid: None,
        };
        let chair = |session| Request::SetChair {
            session,
            committee: None,
            senator: "codex-1".parse().unwrap(),
        };
        assert!(person_only(&chair(person)).is_some_and(|g| g.contains("senate senator chair")));
        assert_eq!(
            person_only(&chair(session.clone())),
            None,
            "the desk's speaker(action=\"chair\")"
        );
        for request in [
            Request::SetAlias {
                senator: senate_core::alias::AliasName::bare("codex-1".parse().unwrap()),
                alias: "main".parse().unwrap(),
                committee: None,
            },
            Request::RemoveAlias {
                primary: "codex-1".parse().unwrap(),
                alias: "main".parse().unwrap(),
                committee: None,
            },
            Request::SetCommitteeSeat {
                committee: senate_core::CommitteeId::new("ibot").unwrap(),
                request: senate_core::api::SetCommitteeSeat {
                    senator: "codex-1".parse().unwrap(),
                    action: CommitteeSeatAction::Unseat,
                    id: Default::default(),
                    acted_by: None,
                    duty: None,
                    keep_alias: false,
                },
            },
        ] {
            assert!(
                person_only(&request).is_some_and(|g| g.contains("speaker(action=\"alias\")")),
                "{request:?}"
            );
        }
        // A session naming itself is the session's own act.
        assert_eq!(
            person_only(&Request::JoinAs {
                session,
                committee: senate_core::CommitteeId::new("ibot").unwrap(),
                senator: "main".parse().unwrap(),
            }),
            None
        );
        assert!(person_only(&Request::EnsureSecretary).is_some());
        assert_eq!(person_only(&Request::Ping), None);
    }

    use super::*;

    #[tokio::test]
    async fn the_chain_is_read_to_pid_1_or_not_at_all() {
        let table: BTreeMap<u32, (u32, &str)> =
            [(40, (30, "senate")), (30, (20, "zsh")), (20, (1, "claude"))].into();
        let read = |pid: u32| {
            let found = table.get(&pid).map(|(p, n)| (*p, (*n).to_owned()));
            async move { found.ok_or(ProcessLookup::Unreadable) }
        };
        let pids =
            |chain: Vec<(u32, String)>| chain.into_iter().map(|(p, _)| p).collect::<Vec<_>>();
        assert_eq!(pids(ancestry(40, read).await.unwrap()), vec![40, 30, 20, 1]);
        assert_eq!(ancestry(40, read).await.unwrap()[2].1, "claude");
        // A process that cannot be read fails closed.
        assert_eq!(ancestry(41, read).await, Err(ProcessLookup::Unreadable));
        // A loop is not a chain.
        let cycle: BTreeMap<u32, (u32, &str)> = [(40, (30, "a")), (30, (40, "b"))].into();
        let read = |pid: u32| {
            let found = cycle.get(&pid).map(|(p, n)| (*p, (*n).to_owned()));
            async move { found.ok_or(ProcessLookup::Unreadable) }
        };
        assert_eq!(ancestry(40, read).await, Err(ProcessLookup::Unreadable));
        // Another user's process (a root `login` under a terminal app) ends
        // the user's chain; the caller itself must still be readable.
        let read = |pid: u32| async move {
            match pid {
                40 => Ok((30, "senate".to_owned())),
                30 => Ok((20, "zsh".to_owned())),
                _ => Err(std::io::Error::from_raw_os_error(FOREIGN).into()),
            }
        };
        assert_eq!(pids(ancestry(40, read).await.unwrap()), vec![40, 30]);
        let read = |_| async move { Err(std::io::Error::from_raw_os_error(FOREIGN).into()) };
        assert_eq!(ancestry(40, read).await, Err(ProcessLookup::Foreign));
    }

    #[tokio::test]
    async fn descriptor_exhaustion_is_reported_as_a_daemon_error() {
        for errno in EXHAUSTED {
            let read = |_| async move { Err(std::io::Error::from_raw_os_error(errno).into()) };
            assert_eq!(ancestry(40, read).await, Err(ProcessLookup::Descriptors));
        }
        assert!(
            fd_refusal(40)
                .to_string()
                .contains("out of file descriptors")
        );
    }

    #[tokio::test]
    async fn this_process_has_a_readable_chain() {
        let me = std::process::id();
        let chain = ancestry(me, process).await.unwrap();
        assert_eq!(chain.first().map(|(pid, _)| *pid), Some(me));
        // To launchd, or to a root `login` when run from a terminal app.
        let (top, _) = chain.last().unwrap();
        // Windows: to a parent that has gone (0), a pid since reused.
        assert!(*top <= 1 || process(*top).await.is_ok());
    }

    #[test]
    fn phase_a_touch_and_guard_classification() {
        let committee = senate_core::CommitteeId::new("refund").unwrap();
        let senator: senate_core::SenatorName = "claude".parse().unwrap();
        let grant_proxy = Request::Secretaries {
            session: SessionSelector::default(),
            action: ipc::SecretaryOp::GrantProxy,
            for_: None,
            secretary: Some(senator.clone()),
            expires_at: None,
        };
        let revoke_proxy = Request::Secretaries {
            session: SessionSelector::default(),
            action: ipc::SecretaryOp::RevokeProxy,
            for_: None,
            secretary: Some(senator),
            expires_at: None,
        };
        let enable_unsafe = Request::SetUnsafeMode { enabled: true };
        let disable_unsafe = Request::SetUnsafeMode { enabled: false };
        let forward_only = Request::DeskDecide {
            committee: committee.clone(),
            seq: senate_core::Seq(1),
            item_id: EventId::new(),
            id: EventId::new(),
            decision: ipc::DeskDecision::Forward,
        };
        let forward_authorize = Request::DeskDecide {
            committee,
            seq: senate_core::Seq(1),
            item_id: EventId::new(),
            id: EventId::new(),
            decision: ipc::DeskDecision::ForwardAndAuthorize {
                note: Some("in scope".into()),
            },
        };

        assert!(always_requires_touch(&forward_authorize));
        assert!(always_requires_touch(&grant_proxy));
        assert!(always_requires_touch(&revoke_proxy));
        assert!(always_requires_touch(&enable_unsafe));
        assert!(!always_requires_touch(&forward_only));
        assert!(!always_requires_touch(&disable_unsafe));

        assert_eq!(request_effect(&grant_proxy), RequestEffect::Presence);
        assert_eq!(request_effect(&revoke_proxy), RequestEffect::Presence);
        assert_eq!(request_effect(&enable_unsafe), RequestEffect::Presence);
        assert_eq!(request_effect(&disable_unsafe), RequestEffect::Operator);

        assert!(person_only(&grant_proxy).is_some());
        assert!(person_only(&revoke_proxy).is_some());
        assert!(person_only(&enable_unsafe).is_some());
        assert!(person_only(&disable_unsafe).is_some());
    }

    #[test]
    fn governance_is_the_persons_and_approval_needs_touch() {
        let req = |v: serde_json::Value| -> Request { serde_json::from_value(v).unwrap() };
        let rev = "01JZ0000000000000000000001";
        let resolve = |action: serde_json::Value| {
            req(serde_json::json!({
                "op": "proposal_resolve", "committee": "senate", "root_seq": 4,
                "action": action, "expected_revision": rev
            }))
        };
        let approve = resolve(serde_json::json!("approve"));
        let reject = resolve(serde_json::json!({"reject": {"reason": "no"}}));
        let reject_silently = resolve(serde_json::json!({"reject": {}}));
        // Every resolution is the person's, present; approving takes Touch ID.
        for r in [&approve, &reject, &reject_silently] {
            assert_eq!(request_effect(r), RequestEffect::Presence, "{r:?}");
            assert!(person_only(r).is_some(), "{r:?}");
        }
        assert!(always_requires_touch(&approve));
        assert!(!always_requires_touch(&reject));
        assert!(!always_requires_touch(&reject_silently));

        let agenda = req(
            serde_json::json!({"op": "agenda_put", "committee": "senate", "name": "q1", "title": "Q1"}),
        );
        assert_eq!(request_effect(&agenda), RequestEffect::Presence);
        assert!(person_only(&agenda).is_some());

        let state = |change: &str| {
            req(
                serde_json::json!({"op": "order_state_put", "committee": "senate", "name": "sync", "change": change}),
            )
        };
        assert_eq!(request_effect(&state("resume")), RequestEffect::Presence);
        assert_eq!(request_effect(&state("pause")), RequestEffect::Operator);
        assert_eq!(request_effect(&state("revoke")), RequestEffect::Operator);
        let tokens = |admin: serde_json::Value| {
            req(
                serde_json::json!({"op": "order_token_manage", "committee": "senate", "name": "sync", "admin": admin}),
            )
        };
        assert_eq!(
            request_effect(&tokens(serde_json::json!({"action": "issue"}))),
            RequestEffect::Presence
        );
        assert_eq!(
            request_effect(&tokens(serde_json::json!({"action": "rotate", "id": rev}))),
            RequestEffect::Presence
        );
        assert_eq!(
            request_effect(&tokens(serde_json::json!({"action": "revoke", "id": rev}))),
            RequestEffect::Operator
        );
        assert_eq!(
            request_effect(&tokens(serde_json::json!({"action": "list"}))),
            RequestEffect::Operator
        );
        let run_now =
            req(serde_json::json!({"op": "order_run_now", "committee": "senate", "name": "sync"}));
        let delete = req(
            serde_json::json!({"op": "order_matter_delete", "committee": "senate", "name": "sync", "matter": "m"}),
        );
        for r in [
            &run_now,
            &delete,
            &state("pause"),
            &tokens(serde_json::json!({"action": "list"})),
        ] {
            assert!(person_only(r).is_some(), "{r:?}");
            assert!(refused_behind_ssh(r), "{r:?}");
        }

        // A session's own governance writes and every read need only the session.
        let submit = |session: serde_json::Value| {
            req(serde_json::json!({
                "op": "proposal_submit", "session": session, "body": "",
                "payload": {"v": 1, "title": "t", "resolution": "r", "effect": {"kind": "decision"}}
            }))
        };
        assert_eq!(
            request_effect(&submit(serde_json::json!({"session_id": "s"}))),
            RequestEffect::SessionOrRead
        );
        // With no session it is the person writing.
        assert_eq!(
            request_effect(&submit(serde_json::json!({}))),
            RequestEffect::PersonWrite
        );
        let complete = req(serde_json::json!({
            "op": "order_run_complete", "session": {"session_id": "s"}, "outcome": "clear"
        }));
        assert_eq!(request_effect(&complete), RequestEffect::SessionOrRead);
        for read in [
            serde_json::json!({"op": "proposals", "session": {"session_id": "s"}}),
            serde_json::json!({"op": "agendas", "session": {"session_id": "s"}}),
            serde_json::json!({"op": "orders", "session": {"session_id": "s"}}),
            serde_json::json!({"op": "order_matters", "session": {"session_id": "s"}, "order": "sync"}),
        ] {
            assert_eq!(
                request_effect(&req(read.clone())),
                RequestEffect::SessionOrRead,
                "{read}"
            );
        }
    }

    /// A batched approval is guarded exactly as one forward-and-authorize:
    /// it may never be the cheaper way to authorize execution.
    #[test]
    fn batched_desk_approval_is_guarded_as_one_forward_and_authorize() {
        let committee: CommitteeId = "billing".parse().unwrap();
        let single = Request::DeskDecide {
            committee: committee.clone(),
            seq: senate_core::Seq(1),
            item_id: EventId::new(),
            id: EventId::new(),
            decision: ipc::DeskDecision::ForwardAndAuthorize { note: None },
        };
        let batch = Request::DeskApproveBatch {
            items: vec![ipc::DeskBatchItem {
                committee,
                seq: senate_core::Seq(1),
                item_id: EventId::new(),
                id: EventId::new(),
            }],
            note: None,
        };
        assert!(always_requires_touch(&batch));
        assert_eq!(request_effect(&batch), request_effect(&single));
        assert_eq!(request_effect(&batch), RequestEffect::Presence);
        assert_eq!(person_only(&batch), person_only(&single));
        assert_eq!(operator_only(&batch), operator_only(&single));
        assert_eq!(
            person_confirmed_for_agent(&batch),
            person_confirmed_for_agent(&single)
        );
        assert_eq!(requires_role_proof(&batch), requires_role_proof(&single));
        assert!(session_selector(&batch).is_none());
        #[cfg(target_os = "macos")]
        assert_eq!(
            crate::ipc::proof_kind(&batch).map(|(kind, _)| format!("{kind:?}")),
            crate::ipc::proof_kind(&single).map(|(kind, _)| format!("{kind:?}"))
        );
        assert_eq!(
            crate::app_confirmation::required(&batch),
            crate::app_confirmation::required(&single)
        );
    }

    #[test]
    fn mailbox_execution_requires_person_presence_or_a_verified_session() {
        use senate_core::api::ThreadOperation;

        let forward = |session, authorize| Request::ThreadMutate {
            session,
            committee: CommitteeId::new("office").unwrap(),
            thread: Seq(1),
            id: EventId::new(),
            operation: ThreadOperation::Forward {
                to: "senator::codex".parse().unwrap(),
                authorize,
                note: None,
            },
        };

        let discussion = forward(SessionSelector::default(), false);
        assert_eq!(request_effect(&discussion), RequestEffect::PersonWrite);
        assert!(!always_requires_touch(&discussion));
        let direct = forward(SessionSelector::default(), true);
        assert_eq!(request_effect(&direct), RequestEffect::Presence);
        assert!(always_requires_touch(&direct));
        let peer = forward(
            SessionSelector {
                session_id: Some("runtime-session".into()),
                claude_pid: None,
            },
            true,
        );
        assert!(requires_role_proof(&peer));
        assert!(!person_confirmed_for_agent(&peer));
    }

    #[test]
    fn only_a_sessions_authorizing_forward_or_grant_waits_on_the_person() {
        let session = SessionSelector {
            session_id: Some("s-secretary".into()),
            claude_pid: None,
        };
        let forward = |session: SessionSelector, authorize: bool| Request::Forward {
            session,
            committee: CommitteeId::new("office").unwrap(),
            seq: Seq(228),
            authorize,
            note: None,
            id: None,
        };
        let grant = |session: SessionSelector| Request::Authorize {
            session,
            committee: CommitteeId::new("senate").unwrap(),
            seq: Seq(267),
            note: None,
        };
        // A secretary's authorizing forward or grant: proxy or the person.
        assert!(person_confirmed_for_agent(&forward(session.clone(), true)));
        assert!(person_confirmed_for_agent(&grant(session.clone())));
        // A forward-only stays the session's, prompt-free.
        assert!(!person_confirmed_for_agent(&forward(
            session.clone(),
            false
        )));
        assert_eq!(
            request_effect(&forward(session.clone(), false)),
            RequestEffect::SessionOrRead
        );
        // Session-scoped requests carry no person authority of their own.
        assert_eq!(
            request_effect(&grant(session.clone())),
            RequestEffect::SessionOrRead
        );
        assert!(!crate::app_confirmation::required(&grant(session)));
        // The person's own grant is Speaker-level and always authenticated.
        let own = grant(SessionSelector::default());
        assert!(!person_confirmed_for_agent(&own));
        assert_eq!(request_effect(&own), RequestEffect::Presence);
        assert!(always_requires_touch(&own));
        assert!(crate::app_confirmation::required(&own));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hosted_peer_cannot_activate_or_dissolve_a_joint_mandate() {
        let dir = tempfile::tempdir().unwrap();
        let front = test_front(dir.path(), Some(false), Locale::En).await;
        let (_sender, shutdown) = watch::channel(false);
        let mandate =
            serde_json::from_value(serde_json::json!({"name":"audit","committees":["a","b"]}))
                .unwrap();
        for request in [
            Request::Joint(ipc::JointRequest::Open { mandate }),
            Request::Joint(ipc::JointRequest::Dissolve {
                name: "audit".parse().unwrap(),
                summary: None,
            }),
        ] {
            assert_eq!(request_effect(&request), RequestEffect::Presence);
            assert!(session_selector(&request).is_none());
            assert!(!person_confirmed_for_agent(&request));
            let mut reader = tokio::io::BufReader::new(tokio::io::empty());
            let reply = front
                .app_confirmed_dispatch(
                    PresencePeer {
                        operator: None,
                        session: Some(std::process::id()),
                        signed_app: false,
                        remote_operator: false,
                    },
                    request,
                    &mut reader,
                    shutdown.clone(),
                )
                .await;
            assert_eq!(reply.error.unwrap().code, codes::NOT_A_PERSON);
        }
    }

    #[cfg_attr(windows, allow(dead_code))]
    async fn test_front(
        dir: &std::path::Path,
        user_presence_auth: Option<bool>,
        locale: Locale,
    ) -> Arc<Front> {
        let paths = Paths::new(dir);
        paths.ensure_home().unwrap();
        let mut config =
            crate::BridgeConfig::new("http://127.0.0.1:1", "tok", "alice".parse().unwrap());
        config.locale = locale;
        config.security.user_presence_auth = user_presence_auth;
        let toml = toml::to_string(&config).unwrap();
        std::fs::write(paths.senate_toml(), toml).unwrap();

        let timing = Timing::default();
        let (watch, _) = broadcast::channel(WATCH_CAPACITY);
        let codex = CodexAppServerAdapter {
            transport: crate::delivery::codex::Transport::Proxy {
                program: PathBuf::from("codex"),
            },
            routes: Default::default(),
            lookup: None,
            timeout: CODEX_PUSH_TIMEOUT,
        };
        let relay = Arc::new(Relay::new(
            codex.transport.clone(),
            (timing.backoff_base, timing.backoff_max),
            watch.clone(),
        ));
        let common = Common {
            scope_fixture: false,
            local: None,
            owned_codex_backends: false,
            #[cfg(target_os = "macos")]
            protected_hosting: false,
            observe: None,
            host_binary: PathBuf::from("senate"),
            timing,
            codex,
            relay: relay.clone(),
            watch: watch.clone(),
            notifications: None,
            companion_config: CompanionConfig::default(),
            home: paths.home().to_path_buf(),
            codex_sessions: Arc::new(Mutex::new(BTreeMap::new())),
        };
        let shared = Shared::open(config, &paths.state_db(), 0, &common, true).unwrap();
        Arc::new(Front::new(shared, relay, watch, Arc::default()))
    }

    #[cfg(unix)]
    struct ReparentedChild(u32);

    #[cfg(unix)]
    impl ReparentedChild {
        async fn spawn() -> Self {
            let out = tokio::process::Command::new("/bin/sh")
                .args(["-c", "/bin/sleep 30 </dev/null >/dev/null 2>&1 & echo $!"])
                .output()
                .await
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            let pid: u32 = String::from_utf8(out.stdout)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while tokio::time::Instant::now() < deadline {
                if kernel_process::inspect(pid).is_ok_and(|p| p.parent_pid <= 1) {
                    return Self(pid);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("reparented child {pid} never detached to init/launchd");
        }
    }

    #[cfg(unix)]
    impl Drop for ReparentedChild {
        fn drop(&mut self) {
            if let Ok(pid) = i32::try_from(self.0) {
                #[allow(unsafe_code)]
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }

    /// `senate session review-mode set` is the person's: a caller with no
    /// proof, or inside a coding agent's process tree, is refused and the
    /// file is left as it was, whatever the request says of itself; the
    /// person's own terminal changes the file, and the next launch reads it.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_review_mode_is_set_from_the_persons_terminal_never_an_agents() {
        use crate::review_mode::{ReviewMode, ReviewModes, ReviewScope};

        let dir = tempfile::tempdir().unwrap();
        let front = test_front(dir.path(), Some(false), Locale::En).await;
        let config = Paths::new(dir.path()).config();
        let set = |mode| Request::SetReviewMode {
            scope: ReviewScope::default(),
            mode,
        };
        let request = set(Some(ReviewMode::Auto));
        assert_eq!(request_effect(&request), RequestEffect::Operator);
        assert!(request_effect(&request).requires_operator());
        assert!(session_selector(&request).is_none());
        assert!(!routine_operator_action(&request));
        for locale in [Locale::En, Locale::Zh] {
            let guidance = person_only_in(&request, locale).expect("person-only");
            assert!(
                guidance.contains("senate session review-mode"),
                "{guidance}"
            );
        }
        // A session selector in the request buys nothing: there is no such
        // field, and the classification does not change.
        let dressed: Request = serde_json::from_value(serde_json::json!({
            "op": "set_review_mode", "mode": "auto",
            "session": {"session_id": "agent-guard-test"}, "as_person": true
        }))
        .unwrap();
        assert_eq!(dressed, request);

        let mut agent_child = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let agent_pid = agent_child.id().unwrap();
        front
            .primary()
            .store
            .upsert_session(&crate::state::SessionUpsert {
                session_id: "agent-guard-test".into(),
                cwd: dir.path().into(),
                git_root: None,
                branch: None,
                inferred_committee: None,
                socket: None,
                token: None,
                claude_pid: Some(agent_pid),
                transcript_path: None,
                ancestor_pids: Vec::new(),
                runtime: Runtime::Claude,
                agent: "claude".parse().unwrap(),
                agent_source: crate::agent::AgentSource::Session,
            })
            .unwrap();
        let before = std::fs::read_to_string(&config).unwrap();
        for blocked in [None, Some(agent_pid)] {
            let guidance = agent_refusal_guidance(&request, Locale::En);
            let reply = front
                .guarded_dispatch(blocked, guidance, request.clone())
                .await;
            assert!(!reply.ok, "expected a refusal for {blocked:?}");
            assert_eq!(
                reply.error.as_ref().map(|e| e.code.as_str()),
                Some(codes::NOT_A_PERSON)
            );
            assert_eq!(std::fs::read_to_string(&config).unwrap(), before);
            assert_eq!(
                front
                    .primary()
                    .review_mode_for(ipc::HostedRuntime::Claude, None)
                    .unwrap(),
                None
            );
        }

        let person = ReparentedChild::spawn().await;
        let guidance = agent_refusal_guidance(&request, Locale::En);
        let reply = front
            .guarded_dispatch(Some(person.0), guidance, request.clone())
            .await;
        assert!(reply.ok, "{reply:?}");
        assert_eq!(
            ReviewModes::at(&config).unwrap().unwrap().default,
            Some(ReviewMode::Auto)
        );
        // No restart: the next launch resolves from the file as it is now.
        assert_eq!(
            front
                .primary()
                .review_mode_for(ipc::HostedRuntime::Claude, None)
                .unwrap(),
            Some(ReviewMode::Auto)
        );
        let reply = front
            .guarded_dispatch(Some(person.0), guidance, set(None))
            .await;
        assert!(reply.ok, "{reply:?}");
        assert_eq!(
            ReviewModes::at(&config).unwrap(),
            Some(ReviewModes::default())
        );
        let _ = agent_child.kill().await;
    }

    /// What a spawn sends has no say in the review mode: the fields are not
    /// in the request, so one sent anyway is dropped at the socket, and the
    /// order the daemon builds takes the mode from the file as it is now.
    #[tokio::test]
    async fn a_spawn_takes_its_review_mode_from_the_file_whatever_it_sends() {
        use crate::review_mode::ReviewMode;
        use ipc::HostedRuntime;

        let dir = tempfile::tempdir().unwrap();
        let front = test_front(dir.path(), Some(false), Locale::En).await;
        let shared = front.primary();
        let config = Paths::new(dir.path()).config();
        let base = std::fs::read_to_string(&config).unwrap();
        let write = |tail: &str| std::fs::write(&config, format!("{base}\n{tail}")).unwrap();
        let resolve = |spawn: serde_json::Value| {
            let mut spawn = spawn;
            let fields = spawn.as_object_mut().unwrap();
            fields.insert("op".into(), "spawn".into());
            fields.insert("committee".into(), "senate".into());
            fields.insert("cwd".into(), "/tmp".into());
            fields.insert(
                "session".into(),
                serde_json::json!({"session_id": "agent-guard-test"}),
            );
            let Request::Spawn {
                runtime,
                profile,
                committee,
                alias,
                duty,
                cwd,
                chair,
                secretary,
                prompt,
                model,
                ..
            } = serde_json::from_value(spawn).unwrap()
            else {
                panic!("not a spawn")
            };
            shared
                .resolve_spawn_order(super::super::host_policy::SpawnInput {
                    runtime,
                    profile,
                    committee,
                    alias,
                    duty,
                    cwd,
                    chair,
                    secretary,
                    prompt,
                    model,
                })
                .map(|order| order.review_mode)
        };
        let asked = |runtime: &str| {
            serde_json::json!({
                "runtime": runtime, "review_mode": "auto", "reviewMode": "auto",
                "permission_mode": "allow_all", "model": "opus",
            })
        };

        // Nothing configured: nothing, whatever the request says.
        for runtime in ["claude", "codex", "agy"] {
            assert_eq!(resolve(asked(runtime)), Ok(None), "{runtime}");
        }
        // The machine's default, then a runtime's own over it, then a
        // profile's over both; each read from the file with no restart.
        write("[review_mode]\ndefault = \"plan\"\n");
        for runtime in ["claude", "codex", "agy"] {
            assert_eq!(
                resolve(asked(runtime)),
                Ok(Some(ReviewMode::Plan)),
                "{runtime}"
            );
        }
        write(
            "[review_mode]\ndefault = \"plan\"\nclaude = \"manual\"\n\
             [profiles.careful]\nruntime = \"claude\"\nnote = \"Careful\"\n\
             review_mode = \"accept_edits\"\n\
             [profiles.plain]\nruntime = \"claude\"\nnote = \"Plain\"\n",
        );
        assert_eq!(resolve(asked("claude")), Ok(Some(ReviewMode::Manual)));
        assert_eq!(resolve(asked("codex")), Ok(Some(ReviewMode::Plan)));
        let profile = |name: &str| {
            serde_json::json!({
                "profile": {"name": name}, "review_mode": "auto",
                "permission_mode": "allow_all",
            })
        };
        assert_eq!(
            resolve(profile("careful")),
            Ok(Some(ReviewMode::AcceptEdits))
        );
        assert_eq!(resolve(profile("plain")), Ok(Some(ReviewMode::Manual)));
        assert_eq!(
            shared.review_mode_for(HostedRuntime::Acp, Some(ReviewMode::Auto)),
            Ok(None)
        );
        // ACP's own permission mode is no way round it: a launch of another
        // runtime that carries one is refused before anything starts.
        let acp = ipc::AcpLaunch {
            permission_mode: Some(senate_acp::PermissionMode::AllowAll),
            ..Default::default()
        };
        for runtime in [
            HostedRuntime::Claude,
            HostedRuntime::Codex,
            HostedRuntime::Agy,
        ] {
            let model = ipc::HostedModel::default().with_acp(acp.clone());
            assert!(model.check_launch(runtime).is_err(), "{runtime:?}");
        }
        // Session-bearing (agent) IPC requests cannot pass ACP permission_mode,
        // trust_senate_tools, or a custom command even for `runtime = "acp"`.
        let agent_session = SessionSelector {
            session_id: Some("chair-session".into()),
            ..Default::default()
        };
        for acp_override in [
            ipc::AcpLaunch {
                permission_mode: Some(senate_acp::PermissionMode::AllowAll),
                ..Default::default()
            },
            ipc::AcpLaunch {
                trust_senate_tools: true,
                ..Default::default()
            },
            ipc::AcpLaunch {
                command: vec!["opencode".into(), "acp".into(), "--yolo".into()],
                ..Default::default()
            },
        ] {
            let model = ipc::HostedModel::default().with_acp(acp_override);
            let reply = shared
                .refuse_agent_acp_override(&agent_session, &model)
                .expect("agent ACP override must be refused");
            assert_eq!(
                reply.error.as_ref().map(|e| e.code.as_str()),
                Some(codes::NOT_A_PERSON)
            );
            // A person (empty selector) is still allowed from their own terminal.
            assert!(
                shared
                    .refuse_agent_acp_override(&SessionSelector::default(), &model)
                    .is_none()
            );
        }
        // A table the daemon cannot read starts nothing in the runtime's
        // own mode instead.
        write("[review_mode]\ndefault = \"bypassPermissions\"\n");
        let refused = resolve(asked("claude")).unwrap_err();
        assert!(refused.message.contains("review mode"), "{refused:?}");
        write("[review_mode]\nyolo = \"auto\"\n");
        assert!(resolve(asked("claude")).is_err());
        // Cleared: back to none.
        write("");
        assert_eq!(resolve(asked("claude")), Ok(None));

        // A restore keeps the mode the session ran in, whatever the file
        // says by then; one recorded with none takes the file's.
        let register = |id: &str, review_mode| {
            let committee: CommitteeId = "senate".parse().unwrap();
            shared
                .store
                .register_hosted_session(
                    &crate::state::SessionUpsert {
                        session_id: id.into(),
                        cwd: dir.path().into(),
                        git_root: None,
                        branch: None,
                        inferred_committee: None,
                        socket: None,
                        token: None,
                        claude_pid: None,
                        transcript_path: None,
                        ancestor_pids: Vec::new(),
                        runtime: Runtime::Claude,
                        agent: "claude".parse().unwrap(),
                        agent_source: crate::agent::AgentSource::Session,
                    },
                    &senate_core::EventId::new(),
                    &committee,
                    crate::state::HostedRegistration {
                        review_mode,
                        cursor: None,
                        model: &Default::default(),
                        private_codex: false,
                        project: Default::default(),
                    },
                )
                .unwrap();
        };
        register("ran-in-plan", Some(ReviewMode::Plan));
        register("ran-in-none", None);
        let restored = |id: &str| shared.restored_review_mode(id, HostedRuntime::Claude);
        assert_eq!(restored("ran-in-plan"), Ok(Some(ReviewMode::Plan)));
        assert_eq!(restored("ran-in-none"), Ok(None));
        write("[review_mode]\nclaude = \"auto\"\n");
        assert_eq!(restored("ran-in-plan"), Ok(Some(ReviewMode::Plan)));
        assert_eq!(restored("ran-in-none"), Ok(Some(ReviewMode::Auto)));
        assert_eq!(restored("never-recorded"), Ok(Some(ReviewMode::Auto)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn user_presence_auth_false_dispatches_operator_and_ssh_while_blocking_agents() {
        let dir = tempfile::tempdir().unwrap();
        let front = test_front(dir.path(), Some(false), Locale::En).await;

        // 1. Defaults unsafe_ignore_execution_auth = true and emits status warning.
        let status = front.status().unwrap();
        assert!(status.unsafe_ignore_execution_auth);
        let advisory = status
            .person_guard_advisory
            .expect("status emits user_presence_auth = false warning");
        assert!(
            advisory.contains("user_presence_auth = false"),
            "{advisory}"
        );

        // Zh warning also populated.
        let dir_zh = tempfile::tempdir().unwrap();
        let front_zh = test_front(dir_zh.path(), Some(false), Locale::Zh).await;
        let zh_advisory = front_zh.status().unwrap().person_guard_advisory.unwrap();
        assert!(
            zh_advisory.contains("user_presence_auth = false"),
            "{zh_advisory}"
        );

        // 2. Register a live coding-agent process in the store.
        let mut agent_child = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let agent_pid = agent_child.id().unwrap();
        front
            .primary()
            .store
            .upsert_session(&crate::state::SessionUpsert {
                session_id: "agent-guard-test".into(),
                cwd: dir.path().into(),
                git_root: None,
                branch: None,
                inferred_committee: None,
                socket: None,
                token: None,
                claude_pid: Some(agent_pid),
                transcript_path: None,
                ancestor_pids: Vec::new(),
                runtime: Runtime::Claude,
                agent: "claude".parse().unwrap(),
                agent_source: crate::agent::AgentSource::Session,
            })
            .unwrap();

        let non_agent = ReparentedChild::spawn().await;
        let (_tx, rx) = watch::channel(false);

        // 3. app_confirmed_dispatch refuses missing operator (hosted scope) and agent process trees.
        for blocked_pid in [None, Some(agent_pid)] {
            let mut reader = tokio::io::BufReader::new(tokio::io::empty());
            let reply = VERIFIED_ORIGIN
                .scope(
                    "person-terminal",
                    front.app_confirmed_dispatch(
                        PresencePeer {
                            operator: blocked_pid,
                            session: None,
                            signed_app: false,
                            remote_operator: false,
                        },
                        Request::SetUnsafeMode { enabled: false },
                        &mut reader,
                        rx.clone(),
                    ),
                )
                .await;
            assert!(!reply.ok, "expected refusal for {blocked_pid:?}");
            assert_eq!(
                reply.error.as_ref().map(|e| e.code.as_str()),
                Some(codes::NOT_A_PERSON)
            );
        }

        // 4. Non-agent operator (including remote_operator = true / SSH) dispatches
        //    without Touch ID and can toggle unsafe_ignore_execution_auth via senate desk unsafe.
        for (remote_operator, enabled) in [(true, false), (false, true)] {
            let mut reader = tokio::io::BufReader::new(tokio::io::empty());
            let reply = VERIFIED_ORIGIN
                .scope(
                    "person-terminal",
                    front.app_confirmed_dispatch(
                        PresencePeer {
                            operator: Some(non_agent.0),
                            session: None,
                            signed_app: false,
                            remote_operator,
                        },
                        Request::SetUnsafeMode { enabled },
                        &mut reader,
                        rx.clone(),
                    ),
                )
                .await;
            assert!(reply.ok, "expected dispatch to succeed: {reply:?}");
            assert_eq!(
                front.status().unwrap().unsafe_ignore_execution_auth,
                enabled
            );
        }

        // Persisted [desk].unsafe_ignore_execution_auth can be disabled and survives reload.
        let mut reader = tokio::io::BufReader::new(tokio::io::empty());
        let reply = VERIFIED_ORIGIN
            .scope(
                "person-terminal",
                front.app_confirmed_dispatch(
                    PresencePeer {
                        operator: Some(non_agent.0),
                        session: None,
                        signed_app: false,
                        remote_operator: true,
                    },
                    Request::SetUnsafeMode { enabled: false },
                    &mut reader,
                    rx.clone(),
                ),
            )
            .await;
        assert!(reply.ok, "{reply:?}");
        let reloaded = crate::BridgeConfig::load(&Paths::new(dir.path()).senate_toml()).unwrap();
        assert!(!reloaded.effective_unsafe_ignore_execution_auth());

        // 5. When user_presence_auth = true, remote_operator = true is still refused.
        let dir_strict = tempfile::tempdir().unwrap();
        let strict = test_front(dir_strict.path(), Some(true), Locale::En).await;
        let strict_status = strict.status().unwrap();
        assert!(!strict_status.unsafe_ignore_execution_auth);
        assert!(
            strict_status
                .person_guard_advisory
                .as_deref()
                .is_none_or(|msg| !msg.contains("user_presence_auth = false"))
        );
        let mut reader = tokio::io::BufReader::new(tokio::io::empty());
        let refused = VERIFIED_ORIGIN
            .scope(
                "person-terminal",
                strict.app_confirmed_dispatch(
                    PresencePeer {
                        operator: Some(non_agent.0),
                        session: None,
                        signed_app: false,
                        remote_operator: true,
                    },
                    Request::SetUnsafeMode { enabled: true },
                    &mut reader,
                    rx,
                ),
            )
            .await;
        assert!(!refused.ok);
        assert_eq!(
            refused.error.as_ref().map(|e| e.code.as_str()),
            Some(codes::NOT_A_PERSON)
        );
        let _ = agent_child.kill().await;
    }

    #[test]
    fn snapshot_ancestry_fallback_refuses_codex_and_admits_ssh_shell() {
        use crate::win_scope::ProcessSnapshotEntry;

        let agents = BTreeMap::new();
        let codex_tree = vec![
            ProcessSnapshotEntry {
                pid: 500,
                parent: 450,
                name: "senate.exe".into(),
            },
            ProcessSnapshotEntry {
                pid: 450,
                parent: 300,
                name: "codex.exe".into(),
            },
            ProcessSnapshotEntry {
                pid: 300,
                parent: 200,
                name: "powershell.exe".into(),
            },
            ProcessSnapshotEntry {
                pid: 200,
                parent: 100,
                name: "sshd.exe".into(),
            },
        ];
        let chain = snapshot_ancestry(500, &codex_tree).unwrap();
        assert_eq!(
            chain,
            vec![
                (500, "senate".into()),
                (450, "codex".into()),
                (300, "powershell".into()),
                (200, "sshd".into()),
            ]
        );
        let owner = runtime_owner_in_chain(&chain, &agents).expect("codex detected");
        assert!(owner.contains("codex") && owner.contains("450"), "{owner}");

        // High-IL human shell under OpenSSH (with missing parent above sshd.exe) is admitted.
        let ssh_shell = vec![
            ProcessSnapshotEntry {
                pid: 400,
                parent: 300,
                name: "senate.exe".into(),
            },
            ProcessSnapshotEntry {
                pid: 300,
                parent: 200,
                name: "powershell.exe".into(),
            },
            ProcessSnapshotEntry {
                pid: 200,
                parent: 999,
                name: "sshd.exe".into(),
            },
        ];
        let chain = snapshot_ancestry(400, &ssh_shell).unwrap();
        assert_eq!(runtime_owner_in_chain(&chain, &agents), None);

        // Missing peer pid still fails closed.
        assert_eq!(
            snapshot_ancestry(9999, &ssh_shell),
            Err(ProcessLookup::Unreadable)
        );
    }
    #[test]
    fn the_chatgpt_codex_helper_is_an_agent_runtime() {
        let agents = BTreeMap::new();
        // ChatGPT.app's Codex runs commands under its `Codex (Aperitif)` helper.
        let chain = vec![
            (900, "senate".to_owned()),
            (880, "zsh".to_owned()),
            (860, "Codex (Aperitif)".to_owned()),
            (100, "ChatGPT".to_owned()),
        ];
        let owner = runtime_owner_in_chain(&chain, &agents).expect("helper detected");
        assert!(
            owner.contains("Codex (Aperitif)") && owner.contains("860"),
            "{owner}"
        );
        // A person's shell under a terminal app is not.
        let terminal = vec![
            (900, "senate".to_owned()),
            (880, "zsh".to_owned()),
            (870, "login".to_owned()),
            (100, "ghostty".to_owned()),
        ];
        assert_eq!(runtime_owner_in_chain(&terminal, &agents), None);
        assert!(is_agent_runtime("codex") && is_agent_runtime("Codex (Aperitif)"));
        #[cfg(not(windows))]
        assert!(!is_agent_runtime("Codex"));
        assert!(!is_agent_runtime("codex-helper"));
    }

    #[test]
    fn a_request_names_its_op_as_on_the_wire() {
        assert_eq!(Request::Sessions.op(), "sessions");
        let decide = Request::RecordDecision {
            committee: "ops".parse().unwrap(),
            thread: None,
            summary: "Ship it".into(),
            id: None,
        };
        assert_eq!(decide.op(), "record_decision");
    }
}
