//! Proven in-memory session bindings for managed ACP seats.
//!
//! A managed ACP seat is spawned by the bridge daemon itself and receives
//! Senate traffic over its own A2A/ACP seat driver, not through the daemon's
//! inbox push queue. To let its child process call Senate MCP tools without
//! weakening zero-trust:
//! - Each spawned managed ACP process gets a fresh `acp:managed-<uuid>` key.
//! - Registration refuses any seat name that collides with the machine's
//!   person, the Speaker's office/desk, the companion, or any live session.
//! - The daemon captures the child's [`kernel_process::BoundProcess`] before
//!   sending `session/new` (which mounts `senate mcp --acp-session <key>`).
//! - Any IPC request naming that key must come from a peer inside the child's
//!   proven process tree, and passes through an exhaustive central gate
//!   ([`refusal`]) that blocks all desk, presiding, chair, secretary,
//!   process-spawning, and person-acting operations.
//! - Dropping the [`Registration`] guard unregisters the seat immediately.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use senate_core::{Address, CommitteeId, SenatorName};

use super::Shared;
use crate::agent::AgentSource;
use crate::ipc::{IpcError, Request, SessionSelector, codes};
use crate::kernel_process;
use crate::session::{Runtime, Session, SessionState};

pub(crate) const SESSION_PREFIX: &str = "acp:managed-";

pub(crate) fn new_session_id() -> String {
    format!("{SESSION_PREFIX}{}", uuid::Uuid::new_v4())
}

pub(crate) fn is_managed_acp(session: &Session) -> bool {
    session.session_id.starts_with(SESSION_PREFIX)
}

type NameCheck = Arc<dyn Fn(&SenatorName) -> Result<(), String> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct BridgeContext {
    pub(crate) registry: Arc<Registry>,
    pub(crate) host_binary: PathBuf,
    pub(crate) home: PathBuf,
    name_check: Option<NameCheck>,
}

impl BridgeContext {
    pub(crate) fn for_shared(shared: Arc<Shared>) -> Self {
        let registry = Arc::clone(&shared.managed_acp);
        let host_binary = shared.host_binary.clone();
        let home = shared.home.clone();
        let name_check: NameCheck = Arc::new(move |agent| shared.check_managed_acp_name(agent));
        Self {
            registry,
            host_binary,
            home,
            name_check: Some(name_check),
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn for_test(registry: Arc<Registry>, host_binary: PathBuf, home: PathBuf) -> Self {
        Self {
            registry,
            host_binary,
            home,
            name_check: None,
        }
    }

    pub(crate) fn mcp_server_entry(&self, session_id: &str) -> serde_json::Value {
        serde_json::json!({
            "name": "senate",
            "command": self.host_binary,
            "args": ["mcp", "--acp-session", session_id],
            "env": [{"name": crate::paths::HOME_ENV, "value": self.home}],
        })
    }

    pub(crate) fn register(
        &self,
        session_id: String,
        agent: SenatorName,
        committee: CommitteeId,
        cwd: PathBuf,
        pid: u32,
    ) -> io::Result<Registration> {
        if let Some(check) = &self.name_check {
            check(&agent)
                .map_err(|reason| io::Error::new(io::ErrorKind::PermissionDenied, reason))?;
        }
        self.registry
            .register(session_id, agent, committee, cwd, pid)
    }
}

impl Shared {
    /// Refuse any managed ACP seat name that collides with the machine's
    /// person, the Speaker's office/desk, the companion, or any live store
    /// session.
    pub(crate) fn check_managed_acp_name(&self, agent: &SenatorName) -> Result<(), String> {
        if !self.seating().owns(agent) || self.people().is_person(agent) {
            return Err(format!(
                "managed ACP seat `{agent}` collides with a person in this Senate"
            ));
        }
        if agent == &self.companion_config.name {
            return Err(format!(
                "managed ACP seat `{agent}` collides with the machine's companion"
            ));
        }
        if let Some(office) = self.office() {
            let on_office = office.speaker_here() == Some(agent)
                || office.desk_owner() == Some(agent)
                || office.desk.contains(agent)
                || office.agent_workers().any(|worker| worker == agent)
                || office.built_in.as_ref() == Some(agent);
            if on_office {
                return Err(format!(
                    "managed ACP seat `{agent}` collides with the Speaker's office"
                ));
            }
        }
        if self.speaker_seat().as_ref().and_then(|seat| seat.senator()) == Some(agent) {
            return Err(format!(
                "managed ACP seat `{agent}` collides with the Speaker seat"
            ));
        }
        let live = self
            .store
            .live_sessions()
            .map_err(|error| format!("could not check live sessions: {error}"))?;
        if live.iter().any(|session| &session.agent == agent) {
            return Err(format!(
                "managed ACP seat `{agent}` collides with an active local session"
            ));
        }
        Ok(())
    }
}

struct Entry {
    session_id: String,
    agent: SenatorName,
    committee: CommitteeId,
    cwd: PathBuf,
    pid: u32,
    owner: kernel_process::BoundProcess,
    started_at: DateTime<Utc>,
}

impl Entry {
    fn to_session(&self) -> Session {
        Session {
            incarnation: 1,
            session_id: self.session_id.clone(),
            runtime: Runtime::Acp,
            agent: self.agent.clone(),
            agent_source: AgentSource::Harness,
            cwd: self.cwd.clone(),
            git_root: None,
            branch: None,
            inferred_committee: None,
            committee_source: None,
            joined_committee: Some(self.committee.clone()),
            socket: None,
            token: None,
            claude_pid: Some(self.pid),
            transcript_path: None,
            state: SessionState::Live,
            started_at: self.started_at,
            last_seen: Utc::now(),
            socket_ok: None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Registry {
    entries: Mutex<BTreeMap<String, Entry>>,
}

pub(crate) struct Registration {
    registry: Arc<Registry>,
    session_id: String,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut entries = self
            .registry
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        entries.remove(&self.session_id);
    }
}

impl Registry {
    pub(crate) fn register(
        self: &Arc<Self>,
        session_id: String,
        agent: SenatorName,
        committee: CommitteeId,
        cwd: PathBuf,
        pid: u32,
    ) -> io::Result<Registration> {
        let process = kernel_process::inspect(pid)?;
        let owner = kernel_process::BoundProcess::capture(process.identity)?;
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if entries.values().any(|existing| existing.agent == agent) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("managed ACP seat `{agent}` is already registered"),
            ));
        }
        let entry = Entry {
            session_id: session_id.clone(),
            agent,
            committee,
            cwd,
            pid,
            owner,
            started_at: Utc::now(),
        };
        entries.insert(session_id.clone(), entry);
        Ok(Registration {
            registry: Arc::clone(self),
            session_id,
        })
    }

    pub(crate) fn session(&self, selector: &SessionSelector) -> Option<Session> {
        let sid = selector.session_id.as_deref()?;
        if !sid.starts_with(SESSION_PREFIX) {
            return None;
        }
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.get(sid).map(Entry::to_session)
    }

    pub(crate) fn sessions(&self) -> Vec<Session> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.values().map(Entry::to_session).collect()
    }

    pub(crate) fn owns(&self, session_id: &str, peer_pid: u32) -> bool {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .get(session_id)
            .is_some_and(|entry| entry.owner.contains(peer_pid, 64))
    }

    pub(crate) fn insert_agent_processes(&self, out: &mut BTreeMap<u32, String>) {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        for entry in entries.values() {
            out.insert(entry.pid, Address::senator(&entry.agent).in_text());
        }
    }
}

/// Central exhaustive policy gate for requests dispatched on behalf of a
/// managed ACP seat.
///
/// No wildcard arm is used so that any new [`Request`] variant must be
/// explicitly classified before compiling.
pub(super) fn refusal(request: &Request) -> Option<IpcError> {
    let desk_denied = || {
        IpcError::new(
            codes::NOT_PRESIDING,
            "Managed ACP seats cannot use Speaker desk, presiding, or chair tools.",
        )
    };
    let forbidden = |reason: &str| IpcError::bad_request(reason);

    match request {
        // Allowed ordinary senator read/deliberation tools.
        Request::Whoami { .. }
        | Request::Ask { .. }
        | Request::CatchUp { .. }
        | Request::Search { .. }
        | Request::Directory { .. }
        | Request::FederationMemory { .. }
        | Request::Memory { .. }
        | Request::ParentContext { .. }
        | Request::MemoryEdit { .. }
        | Request::Brief { .. }
        | Request::Bound { .. }
        | Request::Escalate { .. }
        | Request::Inbox { .. }
        | Request::Checkpoint { .. }
        | Request::Send { .. }
        | Request::ChatThread { .. }
        | Request::BatchReceipt { .. }
        | Request::ActionReceipt { .. }
        | Request::Thread { .. }
        // Governance reads, and opening or revising a proposal as itself.
        | Request::Proposals { .. }
        | Request::ProposalGet { .. }
        | Request::ProposalSubmit { .. }
        | Request::Agendas { .. }
        | Request::Orders { .. }
        | Request::OrderMatters { .. }
        | Request::OrderRunComplete { .. } => None,

        // A person resolves, enacts, runs and administers: never an agent.
        Request::ProposalResolve { .. }
        | Request::AgendaPut { .. }
        | Request::OrderRunNow { .. }
        | Request::OrderStatePut { .. }
        | Request::OrderMatterDelete { .. }
        | Request::OrderTokenManage { .. } => Some(forbidden(
            "Managed ACP seats cannot perform person-only governance operations.",
        )),

        Request::Conference(conference) => match conference {
            crate::ipc::ConferenceRequest::Convene { .. }
            | crate::ipc::ConferenceRequest::List { .. }
            | crate::ipc::ConferenceRequest::Get { .. }
            | crate::ipc::ConferenceRequest::Rsvp { .. }
            | crate::ipc::ConferenceRequest::Signoff { .. }
            | crate::ipc::ConferenceRequest::Escalate { .. }
            | crate::ipc::ConferenceRequest::Start { .. }
            | crate::ipc::ConferenceRequest::Post { .. }
            | crate::ipc::ConferenceRequest::Adjourn { .. } => None,
        },

        Request::Joint(joint) => {
            match joint {
                crate::ipc::JointRequest::Propose { .. }
                | crate::ipc::JointRequest::List { .. } => None,
                crate::ipc::JointRequest::Open { .. }
                | crate::ipc::JointRequest::Dissolve { .. } => Some(forbidden(
                    "Managed ACP seats cannot perform person-only or daemon administrative operations.",
                )),
            }
        }

        // Senator write tools that must never act as the person or another agent.
        Request::Answer {
            agent, as_person, ..
        } => (*as_person || agent.is_some())
            .then(|| forbidden("A managed ACP seat may only answer as its configured senator.")),
        Request::Post { agent, .. } => agent
            .is_some()
            .then(|| forbidden("A managed ACP seat may only post as its configured senator.")),
        Request::Duty {
            senator, as_person, ..
        } => (*as_person || senator.is_some()).then(|| {
            forbidden("A managed ACP seat may only update its own duty as its configured senator.")
        }),
        Request::Task {
            agent, as_person, ..
        } => (*as_person || agent.is_some()).then(|| {
            forbidden("A managed ACP seat may only update task status as its configured senator.")
        }),

        // Desk, presiding, secretary, and chair authority: always refused.
        Request::Docket { .. }
        | Request::Route { .. }
        | Request::Cover { .. }
        | Request::Hold { .. }
        | Request::Refer { .. }
        | Request::ThreadMutate { .. }
        | Request::Forward { .. }
        | Request::Authorize { .. }
        | Request::Refuse { .. }
        | Request::SpeakerAlias { .. }
        | Request::SpeakerUnseat { .. }
        | Request::SetChair { .. }
        | Request::Secretaries { .. }
        | Request::SecretaryWork { .. }
        | Request::SecretaryCover { .. }
        | Request::DeskOpenCommittee { .. }
        | Request::DeskSessionItem { .. }
        | Request::DeskRespond { .. }
        | Request::OpenCommittee { .. }
        | Request::ChairDocket { .. }
        | Request::ChairLedger { .. }
        | Request::ChairRoute { .. }
        | Request::ChairCover { .. }
        | Request::ChairEscalate { .. } => Some(desk_denied()),

        // Process-spawning and host/session lifecycle control: always refused.
        Request::Spawn { .. }
        | Request::Restore { .. }
        | Request::Stop { .. }
        | Request::Replace { .. }
        | Request::Hibernate { .. } | Request::Wake { .. } | Request::Pause { .. }
        | Request::Resume { .. }
        | Request::RestartHost { .. }
        | Request::Attach { .. }
        | Request::OpenViewer { .. }
        | Request::SessionTerminal { .. }
        | Request::Terminal { .. }
        | Request::PruneHosts
        | Request::CleanupPlan { .. }
        | Request::CleanupApply { .. } => Some(forbidden(
            "Managed ACP seats cannot spawn, restore, stop, or control local processes.",
        )),

        // Fixed committee & seat identity.
        Request::Join { .. } | Request::JoinAs { .. } => Some(forbidden(
            "A managed ACP seat's committee is fixed by configuration.",
        )),

        // Person-acting or operator/admin/harness-only requests: always refused.
        Request::Say { .. }
        | Request::Take { .. }
        | Request::RecordDecision { .. }
        | Request::BatchGrant { .. }
        | Request::BatchRevoke { .. }
        | Request::SeatGrant { .. }
        | Request::SeatGrantRevoke { .. }
        | Request::SeatGrants { .. }
        | Request::ChatSend { .. }
        | Request::SetCard { .. }
        | Request::RemoteControl { .. }
        | Request::ObserveAdmin { .. }
        | Request::Schedule { .. }
        | Request::DeskWorker { .. }
        | Request::VerifyHostOperator
        | Request::UpdateStatus
        | Request::UpdateApply { .. }
        | Request::UpdatePolicyConfirm { .. }
        | Request::CallerSession
        | Request::ServerHealth
        | Request::Ping
        | Request::Status
        | Request::Profiles
        | Request::Machines
        | Request::HookDropped(..)
        | Request::Hook(..)
        | Request::SessionHook(..)
        | Request::NativeAuthorityCandidate { .. }
        | Request::AuthorizeNativeAuthority { .. }
        | Request::RebindHost { .. }
        | Request::Sessions
        | Request::SessionDrop { .. }
        | Request::SessionFileRead { .. }
        | Request::Stats { .. }
        | Request::SessionHistory { .. }
        | Request::SessionSearch { .. }
        | Request::SessionForget { .. }
        | Request::Timeline { .. }
        | Request::CommitteeThreads { .. }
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
        | Request::ArchiveCommittee { .. }
        | Request::CommitteeVisibility { .. }
        | Request::SetCommitteeVisibility { .. }
        | Request::CommitteeSeatPolicy { .. }
        | Request::SetCommitteeSeatPolicy { .. }
        | Request::ArchivedCommittees
        | Request::FindSession { .. }
        | Request::DefaultSecretary
        | Request::EnsureSecretary
        | Request::Roster
        | Request::SetAlias { .. }
        | Request::Aliases
        | Request::RemoveAlias { .. }
        | Request::Receipt { .. }
        | Request::SetCommitteeSeat { .. }
        | Request::Seen { .. }
        | Request::DeskItem { .. }
        | Request::DeskDecide { .. }
        | Request::DeskApproveBatch { .. }
        | Request::SetSecretarySession { .. }
        | Request::Desk { .. }
        | Request::SetUnsafeMode { .. }
        | Request::SetReviewMode { .. }
        | Request::Approvals
        | Request::Approve { .. }
        | Request::ApproveSession { .. }
        | Request::Watch { .. } => Some(forbidden(
            "Managed ACP seats are not permitted to call this operation.",
        )),
    }
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::companion::CompanionConfig;
    use crate::daemon::{
        Acting, CODEX_PUSH_TIMEOUT, CodexAppServerAdapter, Common, Front, Relay, Shared, Timing,
        WATCH_CAPACITY, approval_guard,
    };
    use crate::ipc::{DeskResponse, HostedModel, SayKind, SecretaryOp, SpawnDirectory};
    use crate::paths::Paths;
    use crate::state::SessionUpsert;
    use senate_core::roster::{Office, SenatorKind};
    use senate_core::secretary_work::SecretaryWorkOp;
    use senate_core::{EventId, Locale, SenatorId, Seq, StatusPayload};
    use tokio::sync::broadcast;

    async fn test_front(dir: &std::path::Path) -> Arc<Front> {
        let paths = Paths::new(dir);
        paths.ensure_home().unwrap();
        let mut config =
            crate::BridgeConfig::new("http://127.0.0.1:1", "tok", "alice".parse().unwrap());
        config.locale = Locale::En;
        std::fs::write(paths.senate_toml(), toml::to_string(&config).unwrap()).unwrap();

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

    fn desk_office(worker: &str) -> Office {
        Office {
            speaker: SenatorId::here("desk-speaker".parse().unwrap()),
            kind: SenatorKind::Agent,
            desk: vec![worker.parse().unwrap()],
            execution_proxies: Vec::new(),
            built_in: None,
        }
    }

    #[tokio::test]
    async fn registration_refuses_name_collisions_with_person_office_or_live_sessions() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let front = test_front(dir.path()).await;
        let shared = front.primary().clone();
        let bridge = BridgeContext::for_shared(Arc::clone(&shared));

        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let child_pid = child.id().unwrap();

        // 1. Collides with the machine's person.
        let err = bridge
            .register(
                new_session_id(),
                "alice".parse().unwrap(),
                "ops".parse().unwrap(),
                dir.path().to_path_buf(),
                child_pid,
            )
            .err()
            .expect("person name must be refused");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        // 2. Collides with a desk worker or speaker in the Speaker's office.
        *shared.office.lock().unwrap() = Some(desk_office("local-helper"));
        for colliding in ["local-helper", "desk-speaker"] {
            let err = bridge
                .register(
                    new_session_id(),
                    colliding.parse().unwrap(),
                    "ops".parse().unwrap(),
                    dir.path().to_path_buf(),
                    child_pid,
                )
                .err()
                .expect("office worker/speaker must be refused");
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
        *shared.office.lock().unwrap() = None;

        // 3. Collides with a live store session's agent.
        shared
            .store
            .upsert_session(&SessionUpsert {
                session_id: "live-native".into(),
                cwd: dir.path().to_path_buf(),
                git_root: None,
                branch: None,
                inferred_committee: None,
                socket: None,
                token: None,
                claude_pid: Some(std::process::id()),
                transcript_path: None,
                ancestor_pids: Vec::new(),
                runtime: Runtime::Claude,
                agent: "busy-agent".parse().unwrap(),
                agent_source: AgentSource::Harness,
            })
            .unwrap();
        let err = bridge
            .register(
                new_session_id(),
                "busy-agent".parse().unwrap(),
                "ops".parse().unwrap(),
                dir.path().to_path_buf(),
                child_pid,
            )
            .err()
            .expect("live store session agent must be refused");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        // 4. Distinct name succeeds; duplicate managed registration fails.
        let reg = bridge
            .register(
                new_session_id(),
                "local-helper".parse().unwrap(),
                "ops".parse().unwrap(),
                dir.path().to_path_buf(),
                child_pid,
            )
            .unwrap();
        let dup = bridge
            .register(
                new_session_id(),
                "local-helper".parse().unwrap(),
                "ops".parse().unwrap(),
                dir.path().to_path_buf(),
                child_pid,
            )
            .err()
            .expect("duplicate managed seat name must be refused");
        assert_eq!(dup.kind(), io::ErrorKind::AlreadyExists);

        drop(reg);
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    /// An agent's process tree cannot record a decision; the person (the
    /// daemon's own in-process caller here) can.
    #[tokio::test]
    async fn an_agent_process_is_refused_the_gavel_and_the_person_is_not() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let front = test_front(dir.path()).await;
        let shared = front.primary().clone();
        let bridge = BridgeContext::for_shared(Arc::clone(&shared));
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let child_pid = child.id().unwrap();
        let registration = bridge
            .register(
                new_session_id(),
                "local-helper".parse().unwrap(),
                "ops".parse().unwrap(),
                dir.path().to_path_buf(),
                child_pid,
            )
            .unwrap();

        let decide = Request::RecordDecision {
            committee: "ops".parse().unwrap(),
            thread: Some(Seq(3)),
            summary: "Ship it".into(),
            id: None,
        };
        assert!(refusal(&decide).is_some());
        let guidance = approval_guard::person_only(&decide).expect("person-only");
        let refused = front
            .refuse_agent_caller(Some(child_pid), &decide.op(), guidance)
            .await
            .unwrap_err();
        assert!(
            refused.message.contains("senator::local-helper"),
            "unexpected refusal: {}",
            refused.message
        );
        assert!(
            front
                .refuse_agent_caller(Some(std::process::id()), &decide.op(), guidance)
                .await
                .is_ok()
        );

        drop(registration);
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    #[tokio::test]
    async fn managed_acp_dispatch_blocks_desk_spawn_and_person_acting_even_with_office_fixture() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let front = test_front(dir.path()).await;
        let shared = front.primary().clone();
        let bridge = BridgeContext::for_shared(Arc::clone(&shared));

        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let child_pid = child.id().unwrap();

        let session_id = new_session_id();
        let registration = bridge
            .register(
                session_id.clone(),
                "local-helper".parse().unwrap(),
                "ops".parse().unwrap(),
                dir.path().to_path_buf(),
                child_pid,
            )
            .unwrap();

        // Simulate the server later updating the Speaker's office to list the
        // managed seat's name as a desk worker: the central Front::dispatch
        // gate must STILL refuse every desk, presiding, chair, and spawn op.
        *shared.office.lock().unwrap() = Some(desk_office("local-helper"));

        let selector = SessionSelector {
            session_id: Some(session_id.clone()),
            claude_pid: None,
        };

        // 1. Proven caller identity resolves only for the managed child process.
        let caller = front
            .caller_session(Some(child_pid))
            .unwrap()
            .expect("managed child resolves its caller session");
        assert_eq!(caller.session_id, session_id);
        assert_eq!(caller.senator.as_str(), "local-helper");
        assert_eq!(
            caller.committee.as_ref().map(CommitteeId::as_str),
            Some("ops")
        );
        assert!(
            front
                .caller_session(Some(std::process::id()))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            front
                .verify_selector_owner(Some(child_pid), &selector)
                .unwrap(),
            session_id
        );
        assert_eq!(
            front
                .verify_bound_selector(Some(child_pid), &selector)
                .unwrap(),
            session_id
        );
        assert!(
            front
                .verify_selector_owner(Some(std::process::id()), &selector)
                .is_err()
        );
        assert!(front.verify_selector_owner(None, &selector).is_err());

        // 2. Person-only IPC (including OpenCommittee) is refused for the child's process tree.
        assert!(approval_guard::person_only(&Request::EnsureSecretary).is_some());
        assert!(
            approval_guard::person_only(&Request::OpenCommittee {
                committee: "new-comm".parse().unwrap(),
                private: false,
            })
            .is_some()
        );
        assert!(approval_guard::operator_only(&Request::Docket {
            session: SessionSelector::default(),
            committee: None,
        }));
        let refused = front
            .refuse_agent_caller(Some(child_pid), "docket", "person only")
            .await
            .unwrap_err();
        assert!(
            refused.message.contains("senator::local-helper"),
            "unexpected refusal: {}",
            refused.message
        );

        // 3. Real Front::dispatch refuses every desk/presiding/chair/secretary request
        //    and every process-spawning operation, even with local-helper in office.desk.
        let ops: CommitteeId = "ops".parse().unwrap();
        let peer_senator: SenatorName = "bob-agent".parse().unwrap();
        let desk_requests: Vec<(&str, Request)> = vec![
            (
                "Docket",
                Request::Docket {
                    session: selector.clone(),
                    committee: None,
                },
            ),
            (
                "Route",
                Request::Route {
                    session: selector.clone(),
                    committee: ops.clone(),
                    seq: Seq(1),
                    to: peer_senator.clone(),
                    target_committee: None,
                    id: None,
                },
            ),
            (
                "Cover",
                Request::Cover {
                    session: selector.clone(),
                    committee: ops.clone(),
                    thread: Seq(1),
                    body: "answer".into(),
                    agent: None,
                    id: None,
                },
            ),
            (
                "Hold",
                Request::Hold {
                    session: selector.clone(),
                    committee: ops.clone(),
                    seq: Seq(1),
                    id: None,
                },
            ),
            (
                "Refer",
                Request::Refer {
                    session: selector.clone(),
                    committee: ops.clone(),
                    seq: Seq(1),
                    reason: "escalate".into(),
                    id: None,
                },
            ),
            (
                "Forward",
                Request::Forward {
                    session: selector.clone(),
                    committee: ops.clone(),
                    seq: Seq(1),
                    authorize: false,
                    note: None,
                    id: None,
                },
            ),
            (
                "Authorize",
                Request::Authorize {
                    session: selector.clone(),
                    committee: ops.clone(),
                    seq: Seq(1),
                    note: None,
                },
            ),
            (
                "Refuse",
                Request::Refuse {
                    session: selector.clone(),
                    committee: ops.clone(),
                    seq: Seq(1),
                    reason: "no".into(),
                    id: None,
                },
            ),
            (
                "SpeakerAlias",
                Request::SpeakerAlias {
                    session: selector.clone(),
                    committee: ops.clone(),
                    senator: peer_senator.clone(),
                    alias: "new-alias".parse().unwrap(),
                },
            ),
            (
                "SpeakerUnseat",
                Request::SpeakerUnseat {
                    session: selector.clone(),
                    committee: ops.clone(),
                    senator: peer_senator.clone(),
                    id: None,
                },
            ),
            (
                "SetChair",
                Request::SetChair {
                    session: selector.clone(),
                    committee: Some(ops.clone()),
                    senator: peer_senator.clone(),
                },
            ),
            (
                "Secretaries",
                Request::Secretaries {
                    session: selector.clone(),
                    action: SecretaryOp::List,
                    for_: None,
                    secretary: None,
                    expires_at: None,
                },
            ),
            (
                "SecretaryWork",
                Request::SecretaryWork {
                    session: selector.clone(),
                    principal: None,
                    operation: SecretaryWorkOp::List { after: None },
                },
            ),
            (
                "SecretaryCover",
                Request::SecretaryCover {
                    session: selector.clone(),
                    thread: Seq(1),
                    body: "cover".into(),
                    agent: None,
                    id: None,
                },
            ),
            (
                "DeskOpenCommittee",
                Request::DeskOpenCommittee {
                    session: selector.clone(),
                    committee: "new-comm".parse().unwrap(),
                    cwd: dir.path().to_path_buf(),
                    runtime: None,
                    profile: None,
                    alias: None,
                    duty: None,
                    prompt: None,
                    model: Default::default(),
                },
            ),
            (
                "DeskSessionItem",
                Request::DeskSessionItem {
                    session: selector.clone(),
                    committee: ops.clone(),
                    seq: Seq(1),
                },
            ),
            (
                "DeskRespond",
                Request::DeskRespond {
                    session: selector.clone(),
                    committee: ops.clone(),
                    seq: Seq(1),
                    item_id: EventId::new(),
                    id: EventId::new(),
                    response: DeskResponse::Answer { body: "ok".into() },
                },
            ),
            (
                "ChairDocket",
                Request::ChairDocket {
                    session: selector.clone(),
                },
            ),
            (
                "ChairLedger",
                Request::ChairLedger {
                    session: selector.clone(),
                },
            ),
            (
                "ChairRoute",
                Request::ChairRoute {
                    session: selector.clone(),
                    seq: Seq(1),
                    to: peer_senator.clone(),
                    id: None,
                },
            ),
            (
                "ChairCover",
                Request::ChairCover {
                    session: selector.clone(),
                    thread: Seq(1),
                    body: "cover".into(),
                    agent: None,
                    id: None,
                },
            ),
            (
                "ChairEscalate",
                Request::ChairEscalate {
                    session: selector.clone(),
                    seq: Seq(1),
                    reason: "escalate".into(),
                    id: None,
                },
            ),
        ];
        for (name, request) in desk_requests {
            let reply = front.dispatch(request).await;
            assert!(!reply.ok, "{name} must be refused for managed ACP seat");
            assert_eq!(
                reply.error.as_ref().map(|e| e.code.as_str()),
                Some(codes::NOT_PRESIDING),
                "{name} expected NOT_PRESIDING, got {:?}",
                reply.error
            );
        }

        // Process-spawning & host-lifecycle ops must be refused through Front::dispatch.
        let process_requests: Vec<(&str, Request)> = vec![
            (
                "Spawn",
                Request::Spawn {
                    remote_caller: None,
                    attempt_id: None,
                    session: selector.clone(),
                    runtime: None,
                    profile: None,
                    committee: ops.clone(),
                    chair: false,
                    secretary: false,
                    alias: None,
                    duty: None,
                    cwd: SpawnDirectory::new(
                        dir.path().to_path_buf(),
                        None,
                        None,
                        None,
                        Locale::En,
                    )
                    .unwrap(),
                    prompt: None,
                    model: HostedModel::default(),
                    machine: None,
                },
            ),
            (
                "Restore",
                Request::Restore {
                    session: selector.clone(),
                    senator: "bob-agent".parse().unwrap(),
                    model: HostedModel::default(),
                },
            ),
            (
                "Stop",
                Request::Stop {
                    session: selector.clone(),
                    senator: "bob-agent".parse().unwrap(),
                    cleanup_worktree: false,
                    force: false,
                },
            ),
            (
                "Join",
                Request::Join {
                    session: selector.clone(),
                    committee: ops.clone(),
                },
            ),
            (
                "Answer(as_person)",
                Request::Answer {
                    session: selector.clone(),
                    thread: Seq(1),
                    body: "hijack".into(),
                    id: None,
                    committee: None,
                    agent: None,
                    as_person: true,
                },
            ),
            (
                "Post(other agent)",
                Request::Post {
                    session: selector.clone(),
                    body: "hijack".into(),
                    proposal: false,
                    committee: None,
                    agent: Some("bob".parse().unwrap()),
                    id: None,
                },
            ),
            (
                "Duty(as_person)",
                Request::Duty {
                    session: selector.clone(),
                    duty: "hijack".into(),
                    senator: None,
                    committee: None,
                    as_person: true,
                    id: None,
                },
            ),
            (
                "Duty(other senator)",
                Request::Duty {
                    session: selector.clone(),
                    duty: "hijack".into(),
                    senator: Some(peer_senator.clone()),
                    committee: None,
                    as_person: false,
                    id: None,
                },
            ),
            (
                "Task(as_person)",
                Request::Task {
                    session: selector.clone(),
                    thread: Seq(1),
                    status: serde_json::from_value::<StatusPayload>(serde_json::json!({
                        "state": "active"
                    }))
                    .unwrap(),
                    id: None,
                    committee: None,
                    agent: None,
                    as_person: true,
                },
            ),
            (
                "Say",
                Request::Say {
                    session: selector.clone(),
                    committee: None,
                    kind: SayKind::Note,
                    to: Vec::new(),
                    at: None,
                    body: "as person".into(),
                    thread: None,
                    id: None,
                },
            ),
            (
                "Take",
                Request::Take {
                    session: selector.clone(),
                    thread: Seq(1),
                    id: None,
                    committee: None,
                },
            ),
        ];
        for (name, request) in process_requests {
            let reply = front.dispatch(request).await;
            assert!(!reply.ok, "{name} must be refused for managed ACP seat");
        }

        // 4. Attribution: speaker_for always attributes to senator::local-helper,
        //    never to the person.
        let session = shared.resolve(&selector).unwrap();
        let from = shared
            .speaker_for(
                Some(&session),
                &ops,
                &Acting {
                    committee: None,
                    agent: None,
                    as_person: false,
                },
            )
            .unwrap();
        assert_eq!(from, Address::senator(&"local-helper".parse().unwrap()));
        assert!(
            shared
                .speaker_for(
                    Some(&session),
                    &ops,
                    &Acting {
                        committee: None,
                        agent: None,
                        as_person: true,
                    },
                )
                .is_err()
        );

        drop(registration);
        let _ = child.kill().await;
        let _ = child.wait().await;
        assert!(front.caller_session(Some(child_pid)).unwrap().is_none());
    }
}
