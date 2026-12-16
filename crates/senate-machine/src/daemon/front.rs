//! The daemon's front: what the local socket talks to.
//!
//! The daemon serves one Senate ([`Shared`]): the one at `server_url`, or
//! the one `senated --machine` hosts. [`Front`] sends each request to it,
//! and handles what concerns the session holding the Speaker's seat:
//!
//! - a hook registers the session, and tells a presiding session what it
//!   presides over;
//! - a presiding request (`docket`, `route`, `cover`, `refer`, `forward`,
//!   `refuse`, and `set_chair` from a session) is served only for a
//!   session whose agent works the Speaker's desk: the Speaker itself (an
//!   agent Speaker) or one of its secretaries. It writes as `speaker` with
//!   `meta.acted_by` naming that agent.
//!
//! A presiding session sits in the Senate it presides over: its agent is a
//! senator there like any other, and is pushed what is put to the Speaker
//! as well, marked as such.

use super::*;
use crate::ipc::{DocketReply, NativeAuthorityDetails, SenateDocket};
use futures::{StreamExt as _, TryStreamExt as _};

pub(crate) struct Front {
    senates: Vec<Arc<Shared>>,
    pub(super) observe: Option<Arc<senate_observe::Registry>>,
    #[cfg(target_os = "macos")]
    observe_consent: Option<Arc<senate_observe::AppConsentedGrants>>,
    pub(super) remote: Option<Arc<crate::remote::Service>>,
    relay: Arc<Relay>,
    #[cfg(target_os = "macos")]
    pub(super) scope: Option<Arc<crate::mac_scope::Scope>>,
    #[cfg(windows)]
    pub(super) scope: Option<Arc<crate::win_scope::Scope>>,
    pub(super) user_presence_auth: bool,
    pub(super) scope_fixture: bool,
    pub(super) process_checks: tokio::sync::Semaphore,
    #[cfg(target_os = "macos")]
    pub(super) app_confirmations: Arc<crate::app_confirmation::Queue>,
    /// How long an agent-initiated confirmation waits for the person.
    #[cfg(target_os = "macos")]
    pub(super) confirmation_lifetime: std::sync::Mutex<Duration>,
    pub(super) session_drops: tokio::sync::Semaphore,
    watch: broadcast::Sender<WatchEvent>,
    /// Watch clients that show notifications themselves, connected now.
    app_clients: Arc<std::sync::atomic::AtomicUsize>,
    /// The compute nodes connected to this machine ([`machines`]).
    pub(super) machines: Arc<machines::MachineRegistry>,
    /// On a compute node, its control plane ([`node_mode`]).
    pub(super) hub: Option<Arc<node_mode::HubLink>>,
    /// Updating Senate here ([`update`]): what is in flight, the drain and
    /// the restart.
    pub(crate) update: Arc<update::UpdateRuntime>,
    /// On a compute node, the control plane's last session listing, shared
    /// by the callers that ask at once ([`node_mode::HubSessionsCache`]).
    pub(super) hub_sessions_cache: node_mode::HubSessionsCache,
}

/// How many drops are received at once ([`Front::session_drops`]).
pub(super) const SESSION_DROP_PERMITS: usize = 2;

impl Front {
    pub(crate) fn new(
        senate: Arc<Shared>,
        relay: Arc<Relay>,
        watch: broadcast::Sender<WatchEvent>,
        app_clients: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        let user_presence_auth = senate.config.user_presence_auth();
        let machines = Arc::new(machines::MachineRegistry::new(
            crate::remote::local_machine_name(&Paths::new(&senate.home)),
            watch.clone(),
        ));
        let update = Arc::new(update::UpdateRuntime::new(
            senate.home.clone(),
            senate.config.locale,
            senate.update_draining.clone(),
        ));
        let hub_sessions_cache = node_mode::HubSessionsCache::new(watch.subscribe());
        Self {
            machines,
            hub: None,
            update,
            hub_sessions_cache,
            observe: None,
            #[cfg(target_os = "macos")]
            observe_consent: None,
            remote: None,
            senates: vec![senate],
            relay,
            #[cfg(target_os = "macos")]
            scope: None,
            #[cfg(windows)]
            scope: None,
            user_presence_auth,
            scope_fixture: false,
            process_checks: tokio::sync::Semaphore::new(4),
            #[cfg(target_os = "macos")]
            app_confirmations: Arc::default(),
            #[cfg(target_os = "macos")]
            confirmation_lifetime: std::sync::Mutex::new(crate::app_confirmation::LIFETIME),
            session_drops: tokio::sync::Semaphore::new(SESSION_DROP_PERMITS),
            watch,
            app_clients,
        }
    }

    /// Every Senate served: one.
    pub(crate) fn senates(&self) -> &[Arc<Shared>] {
        &self.senates
    }

    pub(crate) fn relay(&self) -> &Arc<Relay> {
        &self.relay
    }

    pub(crate) fn app_clients(&self) -> &Arc<std::sync::atomic::AtomicUsize> {
        &self.app_clients
    }

    pub(crate) fn watch(&self) -> &broadcast::Sender<WatchEvent> {
        &self.watch
    }

    /// The Senate served.
    pub(super) fn primary(&self) -> &Arc<Shared> {
        &self.senates[0]
    }

    /// The Senate whose Speaker's seat `agent` holds.
    fn seat_of(&self, agent: &SenatorName) -> Option<&Arc<Shared>> {
        self.senates.iter().find(|s| s.presided_by(agent))
    }

    /// The Senate a session is registered in, and the session.
    fn locate(&self, selector: &SessionSelector) -> Option<(Arc<Shared>, Session)> {
        self.locate_with_activity(selector, true)
    }

    fn locate_with_activity(
        &self,
        selector: &SessionSelector,
        touch: bool,
    ) -> Option<(Arc<Shared>, Session)> {
        if selector.session_id.is_none() && selector.claude_pid.is_none() {
            return None;
        }
        self.senates
            .iter()
            .filter_map(|s| {
                let session = s.resolve_with_activity(selector, touch).ok()?;
                (session.state != SessionState::Ended).then(|| (s.clone(), session))
            })
            .max_by_key(|(_, session)| session.last_seen)
    }

    /// The daemon's status.
    pub(crate) fn status(&self) -> Result<StatusReply, IpcError> {
        let mut status = self.primary().on_status()?;
        status.node = self.node_status();
        Ok(status)
    }

    fn hosted_actor(
        &self,
        session_id: &str,
        runtime: Runtime,
    ) -> Result<Option<kernel_process::BoundProcess>, IpcError> {
        let shared = self.primary();
        let paths = Paths::new(&shared.home);
        if let Some(host) = shared.store.codex_backend(session_id).map_err(internal)? {
            return Ok(crate::host::codex_backend::owner(&paths, &host));
        }
        if runtime == Runtime::Codex {
            return Ok(None);
        }
        let Some(host) = shared.store.session_host(session_id).map_err(internal)? else {
            return Ok(None);
        };
        Ok(crate::host::actor_owner(&paths, &host))
    }

    /// Resolve a selector only for a peer verified to belong to its owner.
    pub(super) fn verify_selector_owner(
        &self,
        peer: Option<u32>,
        selector: &SessionSelector,
    ) -> Result<String, IpcError> {
        let (_, session) = self
            .locate_with_activity(selector, false)
            .ok_or_else(|| self.no_session_authority(codes::BAD_REQUEST))?;
        self.verify_session_instance(peer, &session)?;
        Ok(session.session_id)
    }

    pub(super) fn verify_bound_selector(
        &self,
        peer: Option<u32>,
        selector: &SessionSelector,
    ) -> Result<String, IpcError> {
        let (_, session) = self
            .locate_with_activity(selector, false)
            .ok_or_else(|| self.no_session_authority(codes::NO_SESSION))?;
        self.verify_session_instance(peer, &session)?;
        Ok(session.session_id)
    }

    pub(super) fn no_session_authority(&self, code: &'static str) -> IpcError {
        IpcError::new(code, self.primary().locale.pick(
            "当前窗口的 Senate 连接已失效。请重新打开 Codex 或 Claude，恢复原会话后重试。",
            "This window lost its Senate connection. Reopen Codex or Claude, resume the conversation, and try again.",
        ))
    }

    pub(super) fn verify_session_instance(
        &self,
        peer: Option<u32>,
        session: &Session,
    ) -> Result<(), IpcError> {
        if self.owns_session(session, peer)? {
            Ok(())
        } else {
            Err(self.no_session_authority(codes::BAD_REQUEST))
        }
    }

    fn owns_session(&self, session: &Session, peer: Option<u32>) -> Result<bool, IpcError> {
        let Some(peer) = peer else { return Ok(false) };
        if session.state == SessionState::Stale && session.runtime == Runtime::Codex {
            let shared = self.primary();
            // The delivery route can report a thread unloaded while its
            // native owner still runs. Only that same process instance can
            // recover the local registration, including after daemon restart.
            if let Some(owner) = shared
                .store
                .verified_native_owner(&session.session_id)
                .map_err(internal)?
                && owner.contains(peer, 64)
                && shared
                    .store
                    .revive_native_codex(session, &owner)
                    .map_err(internal)?
            {
                shared.publish(WatchEvent::Sessions);
                shared.committees_changed.notify_one();
                return Ok(true);
            }
            return Ok(false);
        }
        if !session.is_live() {
            return Ok(false);
        }
        if Shared::is_companion(session) {
            return Ok(self.senates.iter().any(|s| {
                lock(&s.companion).as_ref().is_some_and(|running| {
                    running.session_id == session.session_id
                        && running
                            .owner
                            .as_ref()
                            .is_some_and(|owner| owner.contains(peer, 64))
                })
            }));
        }
        if Shared::is_managed_acp(session) {
            return Ok(self
                .senates
                .iter()
                .any(|s| s.managed_acp.owns(&session.session_id, peer)));
        }
        let owner = match self.hosted_actor(&session.session_id, session.runtime)? {
            Some(owner) => Some(owner),
            None => self
                .primary()
                .store
                .verified_native_owner(&session.session_id)
                .map_err(internal)?,
        };
        Ok(owner.is_some_and(|owner| owner.contains(peer, 64)))
    }

    pub(super) fn caller_session(
        &self,
        peer: Option<u32>,
    ) -> Result<Option<ipc::CallerSession>, IpcError> {
        let Some(pid) = peer else { return Ok(None) };
        let mut found: Option<ipc::CallerSession> = None;
        for shared in &self.senates {
            let live = shared
                .store
                .live_sessions()
                .map_err(internal)?
                .into_iter()
                .chain(shared.managed_acp.sessions());
            for session in live {
                if !self.owns_session(&session, Some(pid))? {
                    continue;
                }
                if let Some(prior) = &found {
                    if prior.session_id == session.session_id {
                        continue;
                    }
                    return Err(IpcError::bad_request(shared.locale.pick(
                        "多个会话共用此进程，无法确定调用者。",
                        "Multiple live sessions share this process. The calling session is ambiguous.",
                    )));
                }
                found = Some(Self::caller_info(&session));
            }
        }
        Ok(found)
    }

    fn caller_info(session: &Session) -> ipc::CallerSession {
        ipc::CallerSession {
            session_id: session.session_id.clone(),
            senator: session.agent.clone(),
            committee: session.committee().cloned(),
        }
    }

    /// How messages reach the calling session's seat ([`ipc::SeatStatus`]).
    pub(super) fn seat_status(&self, selector: &SessionSelector) -> Option<ipc::SeatStatus> {
        let (shared, session) = self.locate_with_activity(selector, false)?;
        Some(shared.seat_status(&session))
    }

    pub(super) async fn whoami(
        &self,
        peer: Option<u32>,
        selector: &SessionSelector,
    ) -> Result<ipc::SessionIdentity, IpcError> {
        let (shared, session) = self
            .locate_with_activity(selector, false)
            .ok_or_else(|| self.no_session_authority(codes::NO_SESSION))?;
        self.verify_session_instance(peer, &session)?;
        let caller = Self::caller_info(&session);
        let me = shared.verified_me().await?;
        let desk = (!Shared::is_managed_acp(&session))
            .then(|| shared.desk_role_for(&session.agent, me.office.as_ref(), me.speaker.as_ref()))
            .flatten();
        let chairs = futures::stream::iter(me.committees)
            .map(|committee| {
                let shared = &shared;
                let senator = &session.agent;
                async move {
                    let chair = shared.verified_chair(&committee).await?;
                    Ok::<_, IpcError>((chair.as_ref() == Some(senator)).then_some(committee))
                }
            })
            .buffered(8)
            .try_filter_map(|c| std::future::ready(Ok(c)))
            .try_collect()
            .await?;
        let (member, alias, duty) = if let Some(c) = &caller.committee {
            let (aliases, presence) =
                tokio::try_join!(shared.api.aliases(), shared.api.presence(c))
                    .map_err(server_error)?;
            (
                !shared.seat_is_unseated(c, &session.agent).await?,
                aliases.alias_of(c, &session.agent).cloned(),
                presence.duties.get(&session.agent).cloned().or_else(|| {
                    presence
                        .agents
                        .iter()
                        .find(|p| p.agent == session.agent)
                        .and_then(|p| p.duty.clone())
                }),
            )
        } else {
            (false, None, None)
        };
        Ok(ipc::SessionIdentity {
            member,
            caller,
            chairs,
            desk,
            alias,
            duty,
            seat_duty_policy: me.seat_duty_policy,
        })
    }

    fn native_runtime_path(&self, runtime: Runtime) -> Option<PathBuf> {
        let paths = Paths::new(&self.primary().home);
        let path = std::env::var("PATH").ok();
        crate::service::agent_programs(&paths.config(), path.as_deref())
            .into_iter()
            .find(|entry| entry.name == runtime.as_str())
            .and_then(|entry| match entry.found {
                crate::service::Found::Configured(path) | crate::service::Found::Resolved(path) => {
                    path.canonicalize().ok()
                }
                crate::service::Found::Missing => None,
            })
    }

    pub(super) fn pending_native_details(
        &self,
        session_id: &str,
    ) -> Result<Option<NativeAuthorityDetails>, IpcError> {
        let store = &self.primary().store;
        let Some((approval, pid)) = store.pending_native_process(session_id).map_err(internal)?
        else {
            return Ok(None);
        };
        let Some(runtime) = store
            .session(session_id)
            .map_err(internal)?
            .map(|session| session.runtime)
        else {
            return Ok(None);
        };
        let Some(expected) = self.native_runtime_path(runtime) else {
            return Ok(None);
        };
        let Ok(executable) = kernel_process::executable(pid) else {
            return Ok(None);
        };
        if !kernel_process::same_executable(&executable, &expected) {
            return Ok(None);
        }
        #[cfg(target_os = "macos")]
        let signing_team = crate::app_confirmation::macos::signing_team(pid);
        #[cfg(not(target_os = "macos"))]
        let signing_team = None;
        let hosted = self.hosted_actor(session_id, runtime)?.is_some();
        #[cfg(target_os = "macos")]
        let hosted = hosted
            || self
                .scope
                .as_ref()
                .is_some_and(|scope| scope.contains_process(pid));
        #[cfg(windows)]
        let hosted = hosted
            || self
                .scope
                .as_ref()
                .is_some_and(|scope| scope.contains_process(pid).unwrap_or(false));
        let details = NativeAuthorityDetails {
            approval,
            pid,
            executable,
            signing_team,
            cwd: kernel_process::cwd(pid).ok(),
            hosted,
            started_at: kernel_process::started_at(pid)
                .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0)),
        };
        Ok(store
            .pending_native_process(session_id)
            .map_err(internal)?
            .filter(|(id, current)| id == &details.approval && *current == pid)
            .map(|_| details))
    }

    pub(super) fn record_hook_owner(
        &self,
        peer: Option<u32>,
        report: &HookReport,
        native: bool,
    ) -> Result<(), IpcError> {
        use crate::state::ClaimDecision;
        let no_owner = || self.no_session_authority(codes::BAD_REQUEST);
        let peer = peer.ok_or_else(no_owner)?;
        let shared = self.primary();
        if !shared.hook_allowed_while_sleeping(&report.session_id)? {
            return Err(no_owner());
        }
        let sleeping = shared
            .store
            .sleeping_phase(&report.session_id)
            .map_err(internal)?
            .is_some();
        let stored = shared.store.session(&report.session_id).map_err(internal)?;
        let (chosen, source) = if native {
            (
                agent::session_name(report.runtime, &report.session_id),
                AgentSource::Session,
            )
        } else {
            agent::choose(
                &shared.config.agents,
                report.runtime,
                agent::Pins {
                    env: report.agent_env.as_deref(),
                    file: report.agent_file.as_deref(),
                },
            )
        };
        let senator = stored.as_ref().map_or(&chosen, |session| &session.agent);
        let privileged = self.seat_of(senator).is_some()
            || shared
                .known_chairs()
                .iter()
                .any(|(_, chair)| chair == senator);
        let pending_host = shared.hosts.pending_host(&report.session_id).or_else(|| {
            report
                .host
                .as_ref()
                .filter(|host| report.runtime == Runtime::Agy && shared.hosts.launching(host))
                .cloned()
        });
        let paths = Paths::new(&shared.home);
        let pending_owner = pending_host.as_ref().and_then(|host| {
            if report.runtime == Runtime::Codex {
                crate::host::codex_backend::owner(&paths, host)
            } else {
                crate::host::actor_owner(&paths, host)
            }
        });
        let hosted_owner = pending_owner.or(self.hosted_actor(&report.session_id, report.runtime)?);
        let daemon_owned = hosted_owner.is_some();
        let expects_daemon_owner = report.runtime != Runtime::Codex
            || shared
                .store
                .codex_backend(&report.session_id)
                .map_err(internal)?
                .is_some()
            || pending_host
                .as_ref()
                .is_some_and(|host| crate::host::codex_backend::socket(&paths, host).exists());
        if sleeping && expects_daemon_owner && !daemon_owned {
            return Err(no_owner());
        }
        let root = if let Some(process) = hosted_owner {
            if !process.contains(peer, 64) {
                return Err(no_owner());
            }
            Some(process)
        } else {
            let ancestry = kernel_process::ancestors(peer, 64).map_err(|_| no_owner())?;
            let candidate = if privileged {
                let expected = self
                    .native_runtime_path(report.runtime)
                    .ok_or_else(no_owner)?;
                ancestry.into_iter().find(|candidate| {
                    kernel_process::executable(candidate.pid)
                        .is_ok_and(|path| kernel_process::same_executable(&path, &expected))
                        && kernel_process::inspect(candidate.pid)
                            .is_ok_and(|process| process.identity == *candidate)
                })
            } else if report.runtime == Runtime::Acp {
                kernel_process::inspect(peer)
                    .ok()
                    .map(|process| process.identity)
            } else {
                let expected = self.native_runtime_path(report.runtime);
                ancestry.into_iter().find(|candidate| {
                    kernel_process::inspect(candidate.pid).is_ok_and(|process| {
                        process.identity == *candidate
                            && (expected.as_ref().is_some_and(|expected| {
                                kernel_process::executable(candidate.pid).is_ok_and(|path| {
                                    kernel_process::same_executable(&path, expected)
                                })
                            }) || kernel_process::matches_runtime_name(
                                &process.name,
                                report.runtime.as_str(),
                            ))
                    })
                })
            };
            candidate.and_then(|process| kernel_process::BoundProcess::capture(process).ok())
        };
        let mut same_seat_owner = false;
        if !native && matches!(source, AgentSource::Env | AgentSource::File) {
            for prior in shared
                .store
                .sessions()
                .map_err(internal)?
                .into_iter()
                .filter(|session| {
                    session.session_id != report.session_id
                        && &session.agent == senator
                        && session.is_live()
                })
            {
                let prior_owner = self
                    .hosted_actor(&prior.session_id, prior.runtime)?
                    .or(shared
                        .store
                        .verified_native_owner(&prior.session_id)
                        .map_err(internal)?);
                if root.is_none() || prior_owner != root {
                    return Err(no_owner());
                }
                same_seat_owner = true;
            }
        }
        let Some(root) = root else {
            if sleeping
                || privileged
                || shared
                    .store
                    .verified_native_owner(&report.session_id)
                    .map_err(internal)?
                    .is_some_and(|owner| owner.live())
            {
                return Err(no_owner());
            }
            return Ok(());
        };
        match shared
            .store
            .claim_native_process(
                &report.session_id,
                &root,
                privileged && !daemon_owned && !same_seat_owner,
            )
            .map_err(internal)?
        {
            ClaimDecision::Accepted => Ok(()),
            ClaimDecision::Occupied => Err(no_owner()),
            ClaimDecision::NeedsAuthorization => Err(IpcError::bad_request(format!(
                "Run senate session authorize {} to resume the privileged native seat",
                report.session_id
            ))),
        }
    }

    pub(crate) async fn dispatch(self: &Arc<Self>, request: Request) -> Reply {
        if self.user_presence_auth
            && crate::app_confirmation::required(&request)
            && !approval_guard::advisory_host_action(&request)
            && (!self.scope_fixture
                || crate::app_confirmation::fixture_requires_confirmation(&request))
        {
            return Reply::err(IpcError::new(
                codes::NOT_A_PERSON,
                approval_guard::APP_CONFIRMATION,
            ));
        }
        Box::pin(self.dispatch_authorized(request)).await
    }

    /// [`Self::dispatch_here`], or on the compute node the request is for
    /// ([`machines`]): a `spawn` naming another machine, a session this
    /// machine does not have; and every node's sessions in `sessions`.
    pub(super) async fn dispatch_authorized(self: &Arc<Self>, mut request: Request) -> Reply {
        if matches!(
            request,
            Request::Spawn {
                remote_caller: Some(_),
                ..
            }
        ) {
            return Reply::err(IpcError::bad_request(
                "remote_caller is reserved for node links",
            ));
        }
        if let Some(reply) = Box::pin(self.route_to_hub(&mut request)).await {
            return reply;
        }
        if let Some(reply) = Box::pin(self.route_to_node(&mut request)).await {
            return reply;
        }
        if matches!(request, Request::Sessions) {
            let reply = Box::pin(self.dispatch_here(request)).await;
            return self.with_node_sessions(reply, false);
        }
        if let Some(node) = self.senator_fallback(&request) {
            let again = request.clone();
            let reply = Box::pin(self.dispatch_here(request)).await;
            if reply.ok {
                return reply;
            }
            return self.node_fallback(&node, again).await;
        }
        if let Some(hub) = self.hub_fallback(&request) {
            let again = request.clone();
            let reply = Box::pin(self.dispatch_here(request)).await;
            if reply.ok {
                return reply;
            }
            return self.hub_call(&hub, &again).await;
        }
        Box::pin(self.dispatch_here(request)).await
    }

    /// Serve an authorized request on this machine.
    async fn dispatch_here(self: &Arc<Self>, request: Request) -> Reply {
        if let Some(selector) = selector_of(&request)
            && *selector != SessionSelector::default()
            && self
                .locate_with_activity(selector, false)
                .is_some_and(|(_, session)| Shared::is_managed_acp(&session))
            && let Some(refused) = managed_acp::refusal(&request)
        {
            return Reply::err(refused);
        }
        match request {
            Request::NativeAuthorityCandidate { session_id } => {
                wrap(self.pending_native_details(&session_id))
            }
            Request::AuthorizeNativeAuthority {
                session_id,
                approval,
            } => wrap(
                self.pending_native_details(&session_id)
                    .and_then(|candidate| {
                        if candidate.is_none_or(|candidate| candidate.approval != approval) {
                            return Ok(false);
                        }
                        self.primary()
                            .store
                            .authorize_native_process(&session_id, &approval)
                            .map_err(internal)
                    }),
            ),
            Request::ObserveAdmin { command } => on_heap(|| self.on_observe_admin(command)).await,
            Request::SetCard {
                session,
                target,
                document,
            } if session == SessionSelector::default() => {
                wrap(on_heap(|| self.set_observer_card(None, target, &document)).await)
            }
            Request::SetCard { .. } => Reply::err(IpcError::bad_request(
                "Card writes require a verified session",
            )),
            Request::RemoteControl { command } => self.dispatch_remote_control(command),
            // Updating Senate is the machine's, not a Senate's.
            Request::UpdateApply {
                version,
                restart,
                machines,
            } => wrap(Box::pin(self.on_update_apply(version, restart, machines)).await),
            Request::DeskDecide {
                committee,
                seq,
                item_id,
                id,
                decision,
            } => wrap(
                self.primary()
                    .on_desk_decide(committee, seq, item_id, id, decision, None)
                    .await,
            ),
            Request::DeskApproveBatch { items, note } => {
                wrap(self.primary().on_desk_approve_batch(items, note).await)
            }
            Request::Status => {
                // The office, the chairs and the children as the server says
                // now, bounded: a server that does not answer leaves what
                // was last known.
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    self.primary().refresh_me(),
                )
                .await;
                wrap(self.status())
            }
            Request::Hook(report) => wrap(on_heap(|| self.on_hook(report, false)).await),
            Request::SessionHook(report) => wrap(on_heap(|| self.on_hook(report, true)).await),
            Request::SessionEnd { session_id, reason } => {
                let mut reply = Reply::ok(&serde_json::json!({}));
                for shared in &self.senates {
                    let r = shared
                        .dispatch(Request::SessionEnd {
                            session_id: session_id.clone(),
                            reason: reason.clone(),
                        })
                        .await;
                    if !r.ok {
                        reply = r;
                    }
                }
                reply
            }
            Request::DeskSessionItem {
                session,
                committee,
                seq,
            } => match self.presiding(&session).await {
                Ok((seat, actor)) => {
                    wrap(on_heap(|| seat.on_desk_item(committee, seq, Some(&actor))).await)
                }
                Err(e) => Reply::err(e),
            },
            Request::DeskRespond {
                session,
                committee,
                seq,
                item_id,
                id,
                response,
            } => match self.presiding(&session).await {
                Ok((seat, actor)) => wrap(
                    on_heap(|| {
                        seat.on_desk_decide(
                            committee,
                            seq,
                            item_id,
                            id,
                            response.into(),
                            Some(&actor),
                        )
                    })
                    .await,
                ),
                Err(e) => Reply::err(e),
            },
            Request::DeskItem { committee, seq } => {
                wrap(on_heap(|| self.primary().on_desk_item(committee, seq, None)).await)
            }
            Request::Docket { session, committee } => {
                wrap(on_heap(|| self.on_docket(&session, committee)).await)
            }
            Request::Route {
                session,
                committee,
                seq,
                to,
                target_committee,
                id,
            } => match self.presiding(&session).await {
                Ok((seat, speaker)) => wrap(
                    on_heap(|| seat.on_route(&speaker, committee, seq, to, target_committee, id))
                        .await,
                ),
                Err(e) => Reply::err(e),
            },
            Request::Cover {
                session,
                committee,
                thread,
                body,
                agent,
                id,
            } => match self.presiding(&session).await {
                Ok((seat, speaker)) => wrap(
                    on_heap(|| seat.on_cover(&speaker, committee, thread, body, agent, id)).await,
                ),
                Err(e) => Reply::err(e),
            },
            Request::Hold {
                session,
                committee,
                seq,
                id,
            } => match self.presiding(&session).await {
                Ok((seat, speaker)) => {
                    wrap(on_heap(|| seat.on_hold(&speaker, committee, seq, id)).await)
                }
                Err(e) => Reply::err(e),
            },
            Request::Refer {
                session,
                committee,
                seq,
                reason,
                id,
            } => match self.presiding(&session).await {
                Ok((seat, speaker)) => {
                    wrap(on_heap(|| seat.on_refer(&speaker, committee, seq, reason, id)).await)
                }
                Err(e) => Reply::err(e),
            },
            Request::SpeakerAlias {
                session,
                committee,
                senator,
                alias,
            } => match self.presiding(&session).await {
                Ok((seat, speaker)) => wrap(
                    on_heap(|| seat.on_speaker_alias(&speaker, committee, senator, alias)).await,
                ),
                Err(e) => Reply::err(e),
            },
            Request::SpeakerUnseat {
                session,
                committee,
                senator,
                id,
            } => match self.presiding(&session).await {
                Ok((seat, speaker)) => {
                    wrap(on_heap(|| seat.on_speaker_unseat(&speaker, committee, senator, id)).await)
                }
                Err(e) => Reply::err(e),
            },
            Request::Forward {
                session,
                committee,
                seq,
                authorize,
                note,
                id,
            } => match self.presiding(&session).await {
                Ok((seat, speaker)) => wrap(
                    on_heap(|| seat.on_forward(&speaker, committee, seq, authorize, note, id))
                        .await,
                ),
                Err(e) => Reply::err(e),
            },
            // The person's own, confirmed in person before it got here.
            Request::Authorize {
                session,
                committee,
                seq,
                note,
            } if session == SessionSelector::default() => {
                wrap(on_heap(|| self.primary().on_desk_authorize(committee, seq, note)).await)
            }
            // A desk secretary's under its execution proxy; without one, the
            // socket asks the person first (`agent_initiated_dispatch`).
            Request::Authorize {
                session,
                committee,
                seq,
                note,
            } => match self.presiding(&session).await {
                Ok((seat, speaker)) => {
                    wrap(on_heap(|| seat.on_authorize(&speaker, committee, seq, note)).await)
                }
                Err(e) => Reply::err(e),
            },
            Request::Refuse {
                session,
                committee,
                seq,
                reason,
                id,
            } => match self.presiding(&session).await {
                Ok((seat, speaker)) => {
                    wrap(on_heap(|| seat.on_refuse(&speaker, committee, seq, reason, id)).await)
                }
                Err(e) => Reply::err(e),
            },
            // From a session: the Speaker's office's. Without one: the
            // person's own.
            Request::SetChair {
                session,
                committee,
                senator,
            } if session.session_id.is_some() || session.claude_pid.is_some() => {
                match self.presiding(&session).await {
                    Ok((seat, actor)) => wrap(
                        on_heap(|| seat.on_set_chair(&session, committee, senator, Some(&actor)))
                            .await,
                    ),
                    Err(e) => Reply::err(e),
                }
            }
            other => {
                let target = selector_of(&other)
                    .and_then(|selector| self.locate(selector))
                    .map(|(shared, _)| shared)
                    .unwrap_or_else(|| self.primary().clone());
                on_heap(|| target.dispatch(other)).await
            }
        }
    }

    pub(super) fn dispatch_remote_control(&self, command: crate::remote::Control) -> Reply {
        match command {
            crate::remote::Control::PrepareEnable { listen } => wrap(
                crate::remote::prepare_enable(&Paths::new(&self.primary().home), listen)
                    .map_err(|error| IpcError::bad_request(error.to_string())),
            ),
            command => match &self.remote {
                Some(remote) => wrap(
                    remote
                        .control(command)
                        .map_err(|error| IpcError::bad_request(error.to_string())),
                ),
                None => Reply::err(IpcError::bad_request(
                    "remote access is disabled on this machine",
                )),
            },
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn set_observe_consent(
        &mut self,
        issuer: Option<Arc<senate_observe::AppConsentedGrants>>,
    ) {
        self.observe_consent = issuer;
    }

    #[cfg(target_os = "macos")]
    pub(super) async fn dispatch_app_confirmation(
        self: &Arc<Self>,
        request: crate::app_confirmation::ConfirmedRequest,
        session_peer: Option<u32>,
    ) -> Reply {
        match request.into_request() {
            Request::ObserveAdmin {
                command: senate_observe::AdminRequest::Create { grant },
            } if grant.scope == senate_observe::Scope::Lines => {
                let Some(issuer) = self.observe_consent.clone() else {
                    return Reply::err(IpcError::bad_request(
                        "The app-consented Observe registry is unavailable",
                    ));
                };
                let me = match self.primary().api.me().await {
                    Ok(me) => me,
                    Err(error) => return Reply::err(server_error(error)),
                };
                let readable = me.committees.into_iter().chain(me.archived).collect();
                match tokio::task::spawn_blocking(move || {
                    issuer.create_after_app_consent(grant, readable)
                })
                .await
                {
                    Ok(result) => {
                        wrap(result.map_err(|error| IpcError::bad_request(error.to_string())))
                    }
                    Err(error) => Reply::err(IpcError::internal(error)),
                }
            }
            request => {
                if !approval_guard::request_effect(&request).requires_operator()
                    && let Some(selector) = approval_guard::session_selector(&request)
                    && let Err(error) = self.verify_selector_owner(session_peer, selector)
                {
                    return Reply::err(error);
                }
                Box::pin(self.dispatch_authorized(request)).await
            }
        }
    }

    async fn on_observe_admin(&self, command: senate_observe::AdminRequest) -> Reply {
        use senate_observe::AdminRequest;

        let Some(registry) = self.observe.clone() else {
            return Reply::err(IpcError::bad_request(
                "Observe requires a machine-hosted Senate",
            ));
        };
        let bad = |error: senate_observe::GrantError| IpcError::bad_request(error.to_string());
        let command = match command {
            AdminRequest::Preview { committee, seq } => {
                return wrap(registry.preview(&committee, seq).await.map_err(bad));
            }
            AdminRequest::Publish {
                committee,
                seq,
                reviewed,
            } => {
                return wrap(
                    registry
                        .publish_line(&committee, seq, reviewed)
                        .await
                        .map_err(bad),
                );
            }
            AdminRequest::Withdraw { committee, seq } => {
                return wrap(registry.withdraw_line(&committee, seq).await.map_err(bad));
            }
            AdminRequest::HistorySession { id } => {
                return wrap((|| -> Result<Option<String>, IpcError> {
                    let grants = registry.selector_grants(&id);
                    let sessions = self.primary().store.all_sessions().map_err(internal)?;
                    Ok(sessions
                        .into_iter()
                        .filter(|session| !session.is_live())
                        .find_map(|session| {
                            let committee = session.committee()?;
                            grants
                                .iter()
                                .any(|grant| {
                                    grant
                                        .committees
                                        .as_ref()
                                        .is_none_or(|allow| allow.contains(committee))
                                        && registry
                                            .history_id(grant, &session.session_id)
                                            .is_ok_and(|candidate| candidate == id)
                                })
                                .then_some(session.session_id)
                        }))
                })());
            }
            AdminRequest::SeatIdentity { id, committee } => {
                let grants = registry.selector_grants(&id);
                let me = match self.primary().api.me().await {
                    Ok(me) => me,
                    Err(error) => return Reply::err(server_error(error)),
                };
                let seat = me.agents.into_iter().find(|agent| {
                    agent.is_session_name()
                        && grants.iter().any(|grant| {
                            grant
                                .committees
                                .as_ref()
                                .is_none_or(|allow| allow.contains(&committee))
                                && registry
                                    .seat_id(grant, agent.as_str())
                                    .is_ok_and(|candidate| candidate == id)
                        })
                });
                return Reply::ok(&seat);
            }
            other => other,
        };
        let readable = if matches!(&command, AdminRequest::Create { .. }) {
            match self.primary().api.me().await {
                Ok(me) => me.committees.into_iter().chain(me.archived).collect(),
                Err(error) => return Reply::err(server_error(error)),
            }
        } else {
            BTreeSet::new()
        };
        match tokio::task::spawn_blocking(move || match command {
            AdminRequest::Create { grant } => wrap(
                registry
                    .create(grant, readable)
                    .map_err(|error| IpcError::bad_request(error.to_string())),
            ),
            AdminRequest::List => Reply::ok(&registry.list()),
            AdminRequest::SeatIdentity { .. }
            | AdminRequest::HistorySession { .. }
            | AdminRequest::Preview { .. }
            | AdminRequest::Publish { .. }
            | AdminRequest::Withdraw { .. } => {
                Reply::err(IpcError::internal("unexpected Observe preview request"))
            }
            AdminRequest::Identity => wrap(
                registry
                    .installation()
                    .map_err(|error| IpcError::bad_request(error.to_string())),
            ),
            AdminRequest::Revoke { id } => wrap(
                registry
                    .revoke(&id)
                    .map_err(|error| IpcError::bad_request(error.to_string())),
            ),
        })
        .await
        {
            Ok(reply) => reply,
            Err(error) => Reply::err(IpcError::internal(error)),
        }
    }

    /// Register the session, and tell a presiding session what it presides
    /// over. `None` for a session Senate does not serve.
    async fn on_hook(
        &self,
        report: HookReport,
        native: bool,
    ) -> Result<Option<HookReply>, IpcError> {
        let codex = report.runtime == Runtime::Codex;
        let target = self.primary().clone();
        let event = report.event;
        let Some(mut reply) = target.on_hook(report, native).await? else {
            return Ok(None);
        };
        let event = match reply.agy_bootstrap {
            Some(ipc::AgyBootstrap::FirstTurn) => HookEvent::SessionStart,
            Some(_) => return Ok(Some(reply)),
            None => event,
        };
        if codex {
            target.reconcile_approvals();
        }
        let agent = reply.session.agent.clone();
        let mut parts: Vec<String> = reply.context.take().into_iter().collect();
        if let Some(seat) = self.seat_of(&agent)
            && let Some(text) = seat.presiding_context(&reply.session, event).await
        {
            parts.push(text);
        }
        reply.context = (!parts.is_empty()).then(|| parts.join("\n\n"));
        Ok(Some(reply))
    }

    /// A `join` from a session Senate has not been serving registers it
    /// first, from the hook it last sent ([`Shared::serves_hook`]). The
    /// session's owner is claimed from the caller's own process tree, by the
    /// rules a hook's is, and the caller must be inside it: the selector is
    /// verified against that owner like any other afterwards.
    ///
    /// Nothing to do for a session already on record, or one whose hooks
    /// never reached this daemon: `join` then answers as it always has.
    pub(super) async fn register_for_join(
        &self,
        peer: Option<u32>,
        selector: &SessionSelector,
        fixture: bool,
    ) -> Result<(), IpcError> {
        if *selector == SessionSelector::default()
            || self.locate_with_activity(selector, false).is_some()
        {
            return Ok(());
        }
        let shared = self.primary();
        let Some((heard, native)) = shared.take_unmanaged_hook(selector) else {
            return Ok(());
        };
        let registered = async {
            let mut report = heard.clone();
            self.bind_hook_process_claims(peer, &mut report).await?;
            if !fixture {
                self.record_hook_owner(peer, &report, native)?;
                let owned = shared
                    .store
                    .verified_native_owner(&report.session_id)
                    .map_err(internal)?
                    .zip(peer)
                    .is_some_and(|(owner, peer)| owner.contains(peer, 64));
                if !owned {
                    return Err(self.no_session_authority(codes::BAD_REQUEST));
                }
            }
            shared.register_hook(report, native, false).await
        }
        .await;
        if registered.is_err() {
            // Still what the session last said: a later `join` (after
            // `senate session authorize`, say) starts from it again.
            shared.keep_unmanaged_hook(heard, native);
        }
        registered.map(|_| ())
    }

    /// The presiding session behind `selector`: the Senate whose seat its
    /// agent holds, and that agent. Refused for any other session.
    pub(super) async fn presiding(
        &self,
        selector: &SessionSelector,
    ) -> Result<(Arc<Shared>, SenatorName), IpcError> {
        let locale = self.primary().locale;
        let Some((_, session)) = self.locate(selector) else {
            // The same refusal a session-scoped request gets.
            return Err(self.primary().resolve(selector).err().unwrap_or_else(|| {
                IpcError::new(codes::NO_SESSION, "no registered session matches")
            }));
        };
        if Shared::is_managed_acp(&session) {
            return Err(IpcError::new(
                codes::NOT_PRESIDING,
                crate::preside::not_presiding(&session.agent, &[], locale),
            ));
        }
        let mut desk = Vec::new();
        for seat in &self.senates {
            let me = seat.verified_me().await?;
            if seat
                .desk_role_for(&session.agent, me.office.as_ref(), me.speaker.as_ref())
                .is_some()
            {
                return Ok((seat.clone(), session.agent));
            }
            if let Some(office) = me.office {
                desk.extend(office.agent_workers().cloned());
            } else if let Some(worker) = me.speaker.and_then(|s| s.senator().cloned()) {
                desk.push(worker);
            }
        }
        Err(IpcError::new(
            codes::NOT_PRESIDING,
            crate::preside::not_presiding(&session.agent, &desk, locale),
        ))
    }

    /// A presiding session's docket of the Senate it presides over; without
    /// a session, the person's read of it when one of their agents
    /// presides.
    async fn on_docket(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
    ) -> Result<DocketReply, IpcError> {
        let named = selector.session_id.is_some() || selector.claude_pid.is_some();
        if named {
            let (seat, speaker) = self.presiding(selector).await?;
            return Ok(DocketReply {
                speaker: Some(speaker),
                senates: vec![seat.docket(committee).await?],
            });
        }
        let mut senates: Vec<SenateDocket> = Vec::new();
        for shared in &self.senates {
            // One of the person's agents works the desk, or the person is
            // the Speaker: the person sees the whole desk.
            let mine = shared
                .office()
                .map(|o| {
                    shared.person_is_speaker()
                        || o.agent_workers().any(|w| shared.seating().owns(w))
                })
                .unwrap_or_else(|| {
                    shared
                        .speaker_seat()
                        .and_then(|seat| seat.senator().cloned())
                        .is_some_and(|s| shared.seating().owns(&s))
                });
            if mine {
                senates.push(shared.docket(committee.clone()).await?);
            }
        }
        Ok(DocketReply {
            speaker: None,
            senates,
        })
    }
}

// Use the same exhaustive projection for reading a selector and replacing
// it with the concrete, authorized session before dispatch.
macro_rules! request_selector {
    ($request:expr) => {
        match $request {
            Request::Ask { session, .. }
            | Request::Answer { session, .. }
            | Request::Spawn { session, .. }
            | Request::Restore { session, .. }
            | Request::Stop { session, .. }
            | Request::CatchUp { session, .. }
            | Request::Join { session, .. }
            | Request::JoinAs { session, .. }
            | Request::Search { session, .. }
            | Request::Directory { session, .. }
            | Request::FederationMemory { session, .. }
            | Request::Memory { session, .. }
            | Request::ParentContext { session, .. }
            | Request::MemoryEdit { session, .. }
            | Request::Post { session, .. }
            | Request::Brief { session, .. }
            | Request::Bound { session, .. }
            | Request::Task { session, .. }
            | Request::BatchReceipt { session, .. }
            | Request::ActionReceipt { session, .. }
            | Request::Escalate { session, .. }
            | Request::Take { session, .. }
            | Request::ThreadMutate { session, .. }
            | Request::Inbox { session, .. }
            | Request::Checkpoint { session, .. }
            | Request::Send { session, .. }
            | Request::Secretaries { session, .. }
            | Request::SecretaryWork { session, .. }
            | Request::ChairDocket { session, .. }
            | Request::ChairLedger { session, .. }
            | Request::ChairRoute { session, .. }
            | Request::ChairCover { session, .. }
            | Request::SecretaryCover { session, .. }
            | Request::ChairEscalate { session, .. }
            | Request::SetCard { session, .. }
            | Request::DeskOpenCommittee { session, .. }
            | Request::Duty { session, .. }
            | Request::Say { session, .. }
            | Request::ChatSend { session, .. }
            | Request::ChatThread { session, .. }
            | Request::Thread { session, .. }
            | Request::DeskSessionItem { session, .. }
            | Request::DeskRespond { session, .. }
            | Request::Whoami { session }
            | Request::Docket { session, .. }
            | Request::Route { session, .. }
            | Request::Cover { session, .. }
            | Request::Hold { session, .. }
            | Request::Refer { session, .. }
            | Request::SpeakerAlias { session, .. }
            | Request::SpeakerUnseat { session, .. }
            | Request::Forward { session, .. }
            | Request::Authorize { session, .. }
            | Request::Refuse { session, .. }
            | Request::Terminal { session, .. }
            | Request::SetChair { session, .. }
            | Request::Conference(
                ipc::ConferenceRequest::Convene { session, .. }
                | ipc::ConferenceRequest::List { session }
                | ipc::ConferenceRequest::Get { session, .. }
                | ipc::ConferenceRequest::Rsvp { session, .. }
                | ipc::ConferenceRequest::Signoff { session, .. }
                | ipc::ConferenceRequest::Escalate { session, .. }
                | ipc::ConferenceRequest::Start { session, .. }
                | ipc::ConferenceRequest::Post { session, .. }
                | ipc::ConferenceRequest::Adjourn { session, .. },
            )
            | Request::Joint(
                ipc::JointRequest::Propose { session, .. } | ipc::JointRequest::List { session },
            )
            | Request::Proposals { session, .. }
            | Request::ProposalGet { session, .. }
            | Request::ProposalSubmit { session, .. }
            | Request::Agendas { session, .. }
            | Request::Orders { session, .. }
            | Request::OrderMatters { session, .. }
            | Request::OrderRunComplete { session, .. } => Some(session),
            Request::RemoteControl { .. }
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
            | Request::Replace { .. }
            | Request::Hibernate { .. }
            | Request::Wake { .. }
            | Request::Pause { .. }
            | Request::Resume { .. }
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
            | Request::PruneHosts
            | Request::CleanupPlan { .. }
            | Request::CleanupApply { .. }
            | Request::RestartHost { .. }
            | Request::AttachInfo { .. }
            | Request::AttachChoices
            | Request::ResolveSessionRole { .. }
            | Request::SessionRoleNames
            | Request::Attach { .. }
            | Request::OpenViewer { .. }
            | Request::SessionTerminal { .. }
            | Request::Waiting { .. }
            | Request::SessionEnd { .. }
            | Request::HostedSessionEnd { .. }
            | Request::HostedClaudeApproval { .. }
            | Request::AcpPermission { .. }
            | Request::OpenCommittee { .. }
            | Request::Joint(ipc::JointRequest::Open { .. } | ipc::JointRequest::Dissolve { .. })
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
            | Request::RecordDecision { .. }
            | Request::BatchGrant { .. }
            | Request::BatchRevoke { .. }
            | Request::SeatGrant { .. }
            | Request::SeatGrantRevoke { .. }
            | Request::SeatGrants { .. }
            | Request::SetSecretarySession { .. }
            | Request::Desk { .. }
            | Request::SetUnsafeMode { .. }
            | Request::SetReviewMode { .. }
            | Request::Approvals
            | Request::Approve { .. }
            | Request::ApproveSession { .. }
            | Request::Watch { .. }
            | Request::ProposalResolve { .. }
            | Request::AgendaPut { .. }
            | Request::OrderRunNow { .. }
            | Request::OrderStatePut { .. }
            | Request::OrderMatterDelete { .. }
            | Request::OrderTokenManage { .. } => None,
        }
    };
}

pub(crate) fn selector_of(request: &Request) -> Option<&SessionSelector> {
    request_selector!(request)
}

pub(super) fn selector_mut(request: &mut Request) -> Option<&mut SessionSelector> {
    request_selector!(request)
}
