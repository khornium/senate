//! Launch hosted TUIs with a native identity and a committed Senate binding.
//! The terminal owner outlives the daemon that launched it.

use std::io::Read as _;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, ChildStdin};
use tokio::sync::oneshot;

use super::spawn_attempt::SpawnAttempt;
use super::*;
use crate::host;
use crate::ipc::{HostedModel, HostedRuntime, SpawnReply};
use crate::review_mode::ReviewMode;

const HOST_NOTICE_FAILURE_LIMIT: u32 = 3;

#[derive(Default)]
pub(super) struct Launches(Mutex<BTreeMap<EventId, Pending>>);

struct Pending {
    session_id: Option<String>,
    published: watch::Sender<bool>,
    codex_restore: bool,
    /// A new hosted agy waiting for a verified conversation ID.
    unnamed: bool,
    named: watch::Sender<Option<String>>,
}

/// Total deadline for naming a new hosted agy.
const AGY_NAMING_TIMEOUT: Duration = Duration::from_secs(15);

impl Launches {
    pub(super) fn hook_gate(&self, session_id: &str) -> Option<watch::Receiver<bool>> {
        lock(&self.0)
            .values()
            .find(|pending| {
                !pending.codex_restore && pending.session_id.as_deref() == Some(session_id)
            })
            .map(|pending| pending.published.subscribe())
    }

    pub(super) fn pending_host(&self, session_id: &str) -> Option<EventId> {
        lock(&self.0).iter().find_map(|(host, pending)| {
            (pending.session_id.as_deref() == Some(session_id)).then(|| host.clone())
        })
    }

    /// Whether host `id` is still starting: not an orphan, whatever the
    /// session registry says yet.
    pub(super) fn launching(&self, id: &EventId) -> bool {
        lock(&self.0).contains_key(id)
    }

    /// A hosted agy's first hook or verified presence lock names `session_id` as the conversation of
    /// launch `id`. True when that is what the launch now waits on (named
    /// now, or by this same ID before).
    pub(super) fn name_agy(&self, id: &EventId, session_id: &str) -> bool {
        let mut launches = lock(&self.0);
        let Some(pending) = launches.get_mut(id) else {
            return false;
        };
        if !pending.unnamed {
            return pending.session_id.as_deref() == Some(session_id);
        }
        pending.unnamed = false;
        pending.session_id = Some(session_id.to_owned());
        pending.named.send_replace(Some(session_id.to_owned()));
        true
    }

    #[cfg(target_os = "macos")]
    async fn identify_agy(&self, paths: &Paths, id: &EventId, home: &Path) {
        if let Some(actor) = host::actor_owner(paths, id)
            && let Some(key) = session::agy_launch_session(&actor, home).await
            && host::child_pid(paths, id) == Some(actor.pid)
            && self.name_agy(id, &key)
        {
            tracing::warn!(host = %id, "identified agy by its owned presence lock before receiving a hook");
        }
    }

    pub(super) fn unpublished(&self, session_id: &str) -> bool {
        self.hook_gate(session_id)
            .is_some_and(|publication| !*publication.borrow())
    }
}

pub(super) enum LaunchAudit {
    Ready,
    RolledBack { reason: String },
}

struct PendingGuard<'a> {
    launches: &'a Launches,
    id: EventId,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        lock(&self.launches.0).remove(&self.id);
    }
}

pub(super) struct RestoreTarget {
    pub(super) committee: CommitteeId,
    pub(super) session: Session,
    pub(super) runtime: HostedRuntime,
    /// The model and effort it was last started with.
    pub(super) model: HostedModel,
    /// The review mode it was last started in.
    pub(super) review_mode: Option<ReviewMode>,
}

pub(super) struct StopTarget {
    pub(super) ended_session: Option<String>,
    pub(super) session_id: String,
    pub(super) committee: CommitteeId,
    pub(super) senator: SenatorName,
    pub(super) runtime: Runtime,
    pub(super) host_id: EventId,
}

pub(super) struct StopAuditGuard<'a> {
    shared: &'a Shared,
    notice: EventId,
}

impl Drop for StopAuditGuard<'_> {
    fn drop(&mut self) {
        lock(&self.shared.active_stop_notices).remove(&self.notice);
        self.shared.host_notices_ready.notify_one();
        self.shared.work.notify_one();
    }
}

struct HostResume {
    recorded_model: HostedModel,
    recorded_review_mode: Option<ReviewMode>,
    session_id: String,
    senator: SenatorName,
    start_empty: bool,
}

/// A registered launch that the caller can still roll back if a subsequent
/// Senate operation fails. The receipt sent to IPC clients has no process
/// handle, and the wait task survives the caller dropping its handle.
pub(super) struct HostedLaunch {
    pub(super) reply: SpawnReply,
    pub(super) process: HostProcess,
}

impl HostedLaunch {
    pub(super) fn finish(self) -> SpawnReply {
        drop(self.process);
        self.reply
    }
}

pub(super) struct HostProcess {
    stop: oneshot::Sender<oneshot::Sender<Result<(), IpcError>>>,
}

impl HostProcess {
    fn monitor(mut child: Child) -> Self {
        let (stop, requested) = oneshot::channel::<oneshot::Sender<_>>();
        tokio::spawn(async move {
            tokio::select! {
                _ = child.wait() => {}
                result = requested => match result {
                    Ok(ack) => { let _ = ack.send(stop_child(&mut child).await); }
                    Err(_) => { let _ = child.wait().await; }
                }
            }
        });
        Self { stop }
    }

    pub(super) async fn stop(self) -> Result<(), IpcError> {
        let (ack, result) = oneshot::channel();
        if self.stop.send(ack).is_err() {
            return Ok(()); // Already reaped by the monitor.
        }
        result.await.map_err(IpcError::internal)?
    }
}

async fn stop_child(child: &mut Child) -> Result<(), IpcError> {
    // Windows has no SIGTERM: end the process, then wait as below.
    #[cfg(windows)]
    let _ = child.start_kill();
    #[cfg(unix)]
    if let Some(pid) = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(rustix::process::Pid::from_raw)
    {
        match rustix::process::kill_process(pid, rustix::process::Signal::TERM) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => {}
            Err(error) => return Err(IpcError::internal(error)),
        }
    }
    match tokio::time::timeout(Duration::from_secs(4), child.wait()).await {
        Ok(status) => status.map(|_| ()).map_err(IpcError::internal),
        Err(_) => child.kill().await.map_err(IpcError::internal),
    }
}

/// What a hosted session is launched as: its runtime, committee and
/// alias, where it runs, with which model, and the host limit it counts
/// against.
pub(super) struct HostLaunch<'a> {
    pub(super) runtime: HostedRuntime,
    pub(super) committee: CommitteeId,
    pub(super) alias: Option<SenatorName>,
    pub(super) cwd: PathBuf,
    pub(super) project: crate::state::HostedProject<'a>,
    pub(super) model: HostedModel,
    /// The review mode a new session starts in, as the person's
    /// configuration resolved it ([`crate::review_mode`]); a restore runs
    /// in its recorded one instead. Never from a request.
    pub(super) review_mode: Option<ReviewMode>,
    pub(super) limit: Option<usize>,
}

impl Shared {
    pub(super) async fn on_spawn_with<Fut>(
        &self,
        launch: HostLaunch<'_>,
        attempt: Option<&mut SpawnAttempt>,
        audit: impl Fn(LaunchAudit, SpawnReply, HostedRuntime) -> Fut + Send + Sync,
    ) -> Result<HostedLaunch, IpcError>
    where
        Fut: std::future::Future<Output = Result<(), IpcError>> + Send,
    {
        // Validate before starting a child, and never let spawn create a
        // committee merely by turning on a stream for an unknown name.
        let me = tokio::time::timeout(Duration::from_secs(5), self.api.me())
            .await
            .map_err(|_| IpcError::new(codes::SERVER, "could not confirm the committee in time"))?
            .map_err(server_error)?;
        if !me.committees.contains(&launch.committee) {
            return Err(IpcError::bad_request(
                super::host_policy::unknown_committee(&launch.committee, self.locale),
            ));
        }
        on_heap(|| self.launch_host(launch, None, attempt, audit)).await
    }

    /// The local session `name` stands for: its primary ID, or an alias
    /// resolved from `writer` (the caller's own committee, when it has one;
    /// an alias several agents have is refused with its candidates there).
    /// The runtime, path and committee must come from the local registry,
    /// including for a session started by hand.
    pub(super) async fn find_local_senator(
        &self,
        name: &AliasName,
        writer: Option<&CommitteeId>,
    ) -> Result<Session, IpcError> {
        let senator = &name.alias;
        let by_primary = senator.is_session_name();
        let primary = if by_primary {
            senator.clone()
        } else {
            let resolved = tokio::time::timeout(Duration::from_secs(5), self.api.aliases())
                .await
                .map_err(|_| {
                    IpcError::new(
                        codes::SERVER,
                        format!("could not resolve alias {name} in time"),
                    )
                })?
                .map_err(server_error)?
                .resolve(name, writer);
            if resolved == AliasMatch::NotAlias {
                return Err(IpcError::new(
                    codes::NO_SESSION,
                    format!("unknown alias {name}"),
                ));
            }
            resolved
                .non_interactive(senator)
                .map_err(|e| IpcError::bad_request(e.to_string()))?
        };
        for session in self.store.current_sessions().map_err(internal)? {
            if session.agent == primary
                && session.agent_source == AgentSource::Session
                && (!by_primary
                    || name
                        .committee
                        .as_ref()
                        .is_none_or(|c| session.committee() == Some(c)))
            {
                if self.hosts.unpublished(&session.session_id) {
                    return Err(IpcError::bad_request(
                        "this senator is still being restored; try again after it publishes",
                    ));
                }
                return Ok(session);
            }
        }
        Err(IpcError::new(
            codes::NO_SESSION,
            format!("no local session record for {name}; its directory is unknown"),
        ))
    }

    /// An ordinary hook can share the binding read lock with delivery.
    /// Recheck ownership under the write lock before changing the native ID.
    pub(super) async fn bind_hosted_hook(
        &self,
        report: &HookReport,
        next: &mut SessionUpsert,
    ) -> Result<(tokio::sync::RwLockReadGuard<'_, ()>, Option<Session>), IpcError> {
        let paths = Paths::new(&self.home);
        let binding = self.session_bindings.read().await;
        let candidates = self.hosted_hook_reports(&paths, report)?;
        if candidates
            .iter()
            .any(|(native, _, _)| *native != report.session_id)
        {
            drop(binding);
            let write = self.session_bindings.write().await;
            let candidates = self.hosted_hook_reports(&paths, report)?;
            let switched = self.reconcile_hosted_hook(&paths, report, next, &candidates)?;
            return Ok((tokio::sync::RwLockWriteGuard::downgrade(write), switched));
        }
        self.reconcile_hosted_hook(&paths, report, next, &candidates)?;
        Ok((binding, None))
    }

    pub(super) fn hosted_hook_reports(
        &self,
        paths: &Paths,
        report: &HookReport,
    ) -> Result<Vec<(String, EventId, bool)>, IpcError> {
        if report.runtime == Runtime::Agy {
            let Some(host) = report.host.as_ref() else {
                return Ok(Vec::new());
            };
            let Some(native) = self.store.session_for_host(host).map_err(internal)? else {
                // A new launch is named before its first published binding.
                return Ok(Vec::new());
            };
            let owner = self.store.session(&native).map_err(internal)?;
            let verified = owner.is_some_and(|session| session.runtime == Runtime::Agy)
                && host::child_pid(paths, host).is_some_and(|pid| {
                    report.ancestor_pids.contains(&pid) && session::pid_alive(pid)
                })
                && host::running(paths, host).map_err(IpcError::internal)?;
            return Ok(vec![(native, host.clone(), verified)]);
        }
        if report.claude_pid.is_none() && report.ancestor_pids.is_empty() {
            return Ok(Vec::new());
        }
        let mut candidates = Vec::new();
        for (native, id) in self.store.hosted_claude_bindings().map_err(internal)? {
            let Some(pid) = host::child_pid(paths, &id) else {
                continue;
            };
            let ancestors = &report.ancestor_pids;
            // A nearer, independently reported Claude process can have its own
            // session. An inherited or absent PID cannot establish that.
            let below_host = ancestors
                .iter()
                .take_while(|&&ancestor| ancestor != pid)
                .any(|&ancestor| report.claude_pid == Some(ancestor));
            if (report.claude_pid == Some(pid) || (ancestors.contains(&pid) && !below_host))
                && session::pid_alive(pid)
                && host::running(paths, &id).map_err(IpcError::internal)?
            {
                candidates.push((
                    native,
                    id,
                    owns_claude_hook(pid, report.claude_pid, ancestors),
                ));
            }
        }
        Ok(candidates)
    }

    fn reconcile_hosted_hook(
        &self,
        paths: &Paths,
        report: &HookReport,
        next: &mut SessionUpsert,
        candidates: &[(String, EventId, bool)],
    ) -> Result<Option<Session>, IpcError> {
        let (native, id) = match candidates {
            [] => return Ok(None),
            [(native, id, verified)] if *native == report.session_id => {
                if *verified {
                    host::clear_context_reports(paths, id);
                }
                return Ok(None);
            }
            [(native, id, true)] => (native, id),
            _ => {
                let reason = "could not attribute the context change to one hosted TUI";
                for (native, id, _) in candidates {
                    if *native != report.session_id {
                        report_unverified_switch(paths, id, &report.session_id, reason);
                    }
                }
                return Err(IpcError::bad_request(reason));
            }
        };
        if report.runtime == Runtime::Agy && report.event != HookEvent::SessionStart {
            if self
                .store
                .hosted_native_retired(&report.session_id)
                .map_err(internal)?
                != Some(true)
                && let Err(error) = host::note_unbound_context(paths, id, &report.session_id)
            {
                tracing::warn!(%error, "recording an unbound agy context");
            }

            // PreInvocation and delayed hooks can still carry the ID of
            // the previous conversation. They never move the terminal.
            return Err(IpcError::bad_request(
                "a hosted agy conversation change requires SessionStart",
            ));
        }
        if report.runtime == Runtime::Agy
            && (super::is_ephemeral_agy_worktree(&report.cwd)
                || session::agy_conversation_open(native) == Some(true))
        {
            // A /swarm worker or subagent launched inside a hosted agy inherits
            // SENATE_HOSTED_AGY and the host's process ancestry while the
            // parent conversation is still open (holding its presence lock)
            // and/or running in an ephemeral antigravity-cli/worktrees/ path.
            // Never let it rebind or retire the parent hosted seat.
            return Err(IpcError::bad_request(
                "the hosted agy conversation is still open; ignoring child/subagent session",
            ));
        }
        if self.hosts.unpublished(native) {
            return Err(IpcError::bad_request(
                "the hosted launch is still being published",
            ));
        }
        let first = self
            .store
            .session(native)
            .map_err(internal)?
            .ok_or_else(|| IpcError::internal("the hosted seat has no session record"))?;
        let target = self.store.session(&report.session_id).map_err(internal)?;
        if let Some(target) = &target
            && target.agent == first.agent
        {
            // An out-of-order prompt from a superseded context is not an
            // explicit request to resume that context.
            if report.event != HookEvent::SessionStart
                || (report.runtime == Runtime::Claude && report.source.as_deref() != Some("resume"))
            {
                let reason = "a previously registered native ID requires a verified resume hook";
                report_unverified_switch(paths, id, &report.session_id, reason);
                return Err(IpcError::bad_request(reason));
            }
            if target
                .claude_pid
                .is_some_and(|pid| Some(pid) != report.claude_pid && session::pid_alive(pid))
                || (target.state == SessionState::Stale
                    && target.socket.as_ref().is_some_and(|socket| socket.exists()))
            {
                return Err(refuse_verified_conflict(paths, id, report));
            }
        }
        let committee = first
            .committee()
            .ok_or_else(|| IpcError::internal("the hosted seat has no committee"))?;
        let chair = self.chair_of(committee);
        let headed_by_seat = chair.as_ref() == Some(&first.agent);
        let seat = Address::senator(&first.agent).in_text();
        let old_native = &first.session_id;
        let new_native = &report.session_id;
        let runtime = if first.runtime == Runtime::Claude {
            "Claude"
        } else {
            first.runtime.as_str()
        };
        let mut detail = match self.locale {
            Locale::En => format!(
                "Hosted {runtime} seat {seat} in `{committee}` changed session context from native ID `{old_native}` to `{new_native}`."
            ),
            Locale::Zh => format!(
                "委员会 `{committee}` 的托管 {runtime} 席位 {seat} 已更换会话上下文，原生 ID 从 `{old_native}` 切换到 `{new_native}`。"
            ),
        };
        if headed_by_seat {
            detail.push_str(self.locale.pick(
                " 该委员会主席的会话上下文已变更。",
                " The committee chair's session context changed.",
            ));
        }
        let mut notice = NewEvent::new(
            committee.clone(),
            Kind::Note,
            Address::senior(&self.config.person),
            detail,
        );
        // The stream normally knows the chair. If it has not caught up,
        // tell the desk about the context change without claiming a role.
        if headed_by_seat || chair.is_none() {
            notice.to.push(Address::Speaker);
        }
        next.agent = first.agent.clone();
        match self.store.switch_hosted_session(&first, next, id, &notice) {
            Ok(session) => {
                host::clear_context_reports(paths, id);
                self.no_longer_working(&first.session_id);
                self.note_delivered(&first.session_id);
                if let Err(error) = self.remember_history_name(&first) {
                    tracing::warn!(%error, "recording the retired conversation's display name");
                }
                self.host_notices_ready.notify_one();
                Ok(Some(session))
            }
            Err(StoreError::HostedNativeConflict) => {
                Err(refuse_verified_conflict(paths, id, report))
            }
            Err(error) => Err(internal(error)),
        }
    }

    pub(super) async fn repair_agy_binding(
        &self,
        host_or_name: &str,
        to: &AliasName,
    ) -> Result<crate::ipc::RebindHostReply, IpcError> {
        let first = match host_or_name.parse::<EventId>() {
            Ok(host) => self
                .store
                .session_for_host(&host)
                .map_err(internal)?
                .map(|native| self.store.session(&native))
                .transpose()
                .map_err(internal)?
                .flatten()
                .ok_or_else(|| IpcError::bad_request("no session owns that terminal host"))?,
            Err(_) => {
                let senator: AliasName = host_or_name
                    .parse()
                    .map_err(|_| IpcError::bad_request("use a host ID or senator name"))?;
                self.find_local_senator(&senator, None).await?
            }
        };
        let next = self.find_local_senator(to, None).await?;
        let _binding = self.session_bindings.write().await;
        let paths = Paths::new(&self.home);
        let id = self
            .store
            .session_host(&first.session_id)
            .map_err(internal)?
            .ok_or_else(|| IpcError::bad_request("the old seat has no terminal host"))?;
        if first.runtime != Runtime::Agy
            || next.runtime != Runtime::Agy
            || !next.is_live()
            || !host::running(&paths, &id).map_err(IpcError::internal)?
            || self.hosts.unpublished(&first.session_id)
            || self.hosts.unpublished(&next.session_id)
        {
            return Err(IpcError::bad_request(
                "repair needs a running hosted agy and a live agy conversation",
            ));
        }
        let process = host::child_pid(&paths, &id)
            .and_then(|pid| kernel_process::inspect(pid).ok())
            .map(|process| process.identity)
            .ok_or_else(|| IpcError::bad_request("the hosted agy process is gone"))?;
        let child = process.pid;
        let observed = lock(&self.agy_host_observed).get(&id).is_some_and(|proof| {
            proof.process == process
                && proof.session_id == next.session_id
                && proof.at.elapsed() <= AGY_HOST_PROOF_TTL
        });
        if !observed && !session::agy_owned_presence(child, &next.session_id).await {
            return Err(IpcError::bad_request(
                "could not verify that conversation in this terminal. Send a prompt in the new conversation, then retry rebind",
            ));
        }
        if kernel_process::inspect(child)
            .map(|current| current.identity)
            .ok()
            != Some(process)
        {
            return Err(IpcError::bad_request(
                "the hosted agy process changed during rebind",
            ));
        }
        let committee = next
            .committee()
            .ok_or_else(|| IpcError::bad_request("the new seat has no recorded committee"))?;
        let notice = NewEvent::new(
            committee.clone(),
            Kind::Note,
            Address::senior(&self.config.person),
            format!(
                "Repaired hosted agy terminal {id}. {} now owns it. The previous native conversation was retired; undelivered work stays with {}.",
                Address::senator(&next.agent).in_text(),
                Address::senator(&first.agent).in_text()
            ),
        );
        let (undelivered, threads) = self
            .store
            .repair_agy_host(&first, &next, &id, child, &notice)
            .map_err(|error| match error {
                StoreError::HostedNativeConflict => IpcError::bad_request(error.to_string()),
                _ => internal(error),
            })?;
        host::clear_context_reports(&paths, &id);
        self.no_longer_working(&first.session_id);
        self.note_delivered(&first.session_id);
        if let Err(error) = self.remember_history_name(&first) {
            tracing::warn!(%error, "recording the retired conversation's display name");
        }
        self.committees_changed.notify_one();
        self.host_notices_ready.notify_one();
        self.publish(WatchEvent::Sessions);
        Ok(crate::ipc::RebindHostReply {
            retired: first.agent,
            current: next.agent,
            session_id: next.session_id,
            undelivered,
            threads,
        })
    }

    pub(super) async fn flush_host_notices(&self) {
        if let Err(error) = self.recover_stop_notices() {
            tracing::warn!(%error, "recovering unconfirmed terminal stops");
        }
        let notices = match self.store.hosted_switch_notices() {
            Ok(notices) => notices,
            Err(error) => {
                tracing::warn!(%error, "reading hosted session notices");
                return;
            }
        };
        for notice in notices {
            let id = notice.id.clone();
            let rejection = match tokio::time::timeout(
                Duration::from_secs(1),
                self.api.append(&notice),
            )
            .await
            {
                Ok(Ok(_)) => {
                    if let Err(error) = self.store.remove_hosted_switch_notice(&id) {
                        tracing::warn!(%error, "marking hosted session notice as reported");
                    }
                    continue;
                }
                Ok(Err(error)) if error.definitive_notice_rejection() => error,
                Ok(Err(error)) => {
                    tracing::warn!(%id, %error, "posting hosted session notice, will retry");
                    continue;
                }
                Err(_) => {
                    tracing::warn!(%id, "posting hosted session notice timed out, will retry");
                    continue;
                }
            };
            match self
                .store
                .fail_hosted_switch_notice(&id, HOST_NOTICE_FAILURE_LIMIT)
            {
                Ok(true) => {
                    tracing::warn!(%id, %rejection, "dropping hosted session notice notice after repeated rejections")
                }
                Ok(false) => {
                    tracing::warn!(%id, %rejection, "posting hosted session notice, will retry")
                }
                Err(error) => {
                    tracing::warn!(%id, %error, %rejection, "recording hosted session notice notice rejection")
                }
            }
        }
    }

    fn recover_stop_notices(&self) -> Result<(), StoreError> {
        let paths = Paths::new(&self.home);
        for (notice, host) in self.store.awaiting_stop_notices()? {
            if lock(&self.active_stop_notices).contains_key(&notice) {
                continue;
            }
            match host::running(&paths, &host) {
                Ok(false) => self.store.publish_stop_notice(&notice, None)?,
                Ok(true) => {}
                Err(error) => {
                    tracing::warn!(%error, %host, "checking a host with an unconfirmed stop")
                }
            }
        }
        Ok(())
    }

    pub(super) fn track_stop_notice(
        &self,
        notice: EventId,
        senator: &SenatorName,
    ) -> StopAuditGuard<'_> {
        lock(&self.active_stop_notices).insert(notice.clone(), senator.clone());
        StopAuditGuard {
            shared: self,
            notice,
        }
    }

    /// The review mode a recorded session comes back in: the one it ran
    /// in. A session recorded with none (it had none, or predates review
    /// modes) comes back under the person's configuration as it is now.
    /// Whoever asks for the restore has no say in either.
    pub(super) fn restored_review_mode(
        &self,
        session_id: &str,
        runtime: HostedRuntime,
    ) -> Result<Option<ReviewMode>, IpcError> {
        match self
            .store
            .hosted_review_mode(session_id)
            .map_err(internal)?
        {
            Some(mode) if runtime != HostedRuntime::Acp => Ok(Some(mode)),
            _ => self.review_mode_for(runtime, None),
        }
    }

    pub(super) async fn resolve_restore(
        &self,
        senator: &AliasName,
        writer: Option<&CommitteeId>,
    ) -> Result<RestoreTarget, IpcError> {
        let session = self.find_local_senator(senator, writer).await?;
        let runtime = match session.runtime {
            Runtime::Codex => HostedRuntime::Codex,
            Runtime::Claude => HostedRuntime::Claude,
            Runtime::Agy => HostedRuntime::Agy,
            Runtime::Acp => HostedRuntime::Acp,
        };
        let committee = session.committee().cloned().ok_or_else(|| {
            IpcError::bad_request(format!("no committee is recorded for {senator}"))
        })?;
        let mut model = self
            .store
            .hosted_model(&session.session_id)
            .map_err(internal)?;
        if runtime == HostedRuntime::Acp {
            // How the agent was started is in the session's own record.
            let paths = Paths::new(&self.home);
            let record = crate::acp::state::load(&paths, &session.session_id).ok_or_else(|| {
                IpcError::bad_request(format!(
                    "{senator} was not started by a Senate that records ACP sessions; spawn it again"
                ))
            })?;
            model.acp = record.launch;
        }
        let review_mode = self.restored_review_mode(&session.session_id, runtime)?;
        Ok(RestoreTarget {
            runtime,
            committee,
            session,
            model,
            review_mode,
        })
    }

    pub(super) async fn resolve_stop(
        &self,
        senator: &AliasName,
        writer: Option<&CommitteeId>,
        allow_ended_managed: bool,
    ) -> Result<StopTarget, IpcError> {
        let session = self.find_local_senator(senator, writer).await?;
        let host_id = self
            .store
            .session_host(&session.session_id)
            .map_err(internal)?
            .ok_or_else(|| {
                IpcError::bad_request(format!(
                    "{senator} has no Senate-owned terminal. Exit it from its own terminal",
                ))
            })?;
        let paths = Paths::new(&self.home);
        let ended = !host::running(&paths, &host_id).map_err(IpcError::internal)?;
        if ended
            && !self.store.sleeping_host(&host_id).map_err(internal)?
            && !(allow_ended_managed
                && session.state == SessionState::Ended
                && self
                    .store
                    .managed_worktree(&session.session_id)
                    .map_err(internal)?
                    .is_some()
                && self
                    .store
                    .paused(&session.agent)
                    .map_err(internal)?
                    .is_none())
        {
            return Err(IpcError::new(
                codes::NO_SESSION,
                format!(
                    "no running terminal host for {senator}. Use senate session resume to resume it"
                ),
            ));
        }
        let committee = session.committee().cloned().ok_or_else(|| {
            IpcError::bad_request(format!("no committee is recorded for {senator}"))
        })?;
        Ok(StopTarget {
            ended_session: ended.then(|| session.session_id.clone()),
            session_id: session.session_id,
            committee,
            senator: session.agent,
            runtime: session.runtime,
            host_id,
        })
    }

    /// The caller has verified a server-owned room adjournment naming this
    /// seat as ephemeral. Fence the stop to the exact locally hosted session.
    pub(super) async fn stop_conference_delegate(
        &self,
        agent: &SenatorName,
        event: &Event,
    ) -> Result<bool, IpcError> {
        let Some(session) = self
            .store
            .current_sessions()
            .map_err(internal)?
            .into_iter()
            .find(|session| {
                &session.agent == agent && session.agent_source == AgentSource::Session
            })
        else {
            return Ok(false);
        };
        let Some(committee) = session.committee().cloned() else {
            return Ok(false);
        };
        let Some(host_id) = self
            .store
            .session_host(&session.session_id)
            .map_err(internal)?
        else {
            return Ok(false);
        };
        if session.started_at > event.ts
            || !host::running(&Paths::new(&self.home), &host_id).map_err(IpcError::internal)?
            || self.known_chairs().iter().any(|(_, chair)| chair == agent)
            || self.verified_chair(&committee).await?.as_ref() == Some(agent)
        {
            return Ok(false);
        }

        let note = NewEvent::new(
            committee.clone(),
            Kind::Note,
            self.person(),
            self.locale.pick(
                format!("{agent} 的会议代表会话已请求停止（{}），停止结果未获确认。", event.committee),
                format!("Stop requested for conference delegate {agent} ({}). The stop result is unconfirmed.", event.committee),
            ),
        );
        let target = StopTarget {
            ended_session: None,
            session_id: session.session_id,
            committee,
            senator: agent.clone(),
            runtime: session.runtime,
            host_id,
        };
        let _audit = self.track_stop_notice(note.id.clone(), agent);
        let (_, recorded) = self.stop_host(&target, true, note.clone(), false).await?;
        if !recorded {
            return Err(IpcError::internal("delegate stop was not acknowledged"));
        }
        let mut confirmed = note;
        confirmed.body = self.locale.pick(
            format!(
                "会议 {} 休会后，Senate 已停止临时代表 {agent} 的托管会话。",
                event.committee
            ),
            format!(
                "Senate stopped the hosted delegate {agent} after conference {} adjourned.",
                event.committee
            ),
        );
        self.store
            .publish_stop_notice(&confirmed.id, Some(&confirmed))
            .map_err(internal)?;
        self.store
            .mark_stopped(agent, chrono::Utc::now())
            .map_err(internal)?;
        Ok(true)
    }

    pub(super) async fn stop_host(
        &self,
        target: &StopTarget,
        force: bool,
        unconfirmed_audit: NewEvent,
        idle_only: bool,
    ) -> Result<(String, bool), IpcError> {
        let binding = if target.runtime == Runtime::Codex {
            // Drain a push that started before this stop was marked.
            tokio::sync::RwLockWriteGuard::downgrade(self.session_bindings.write().await)
        } else {
            self.session_bindings.read().await
        };
        let current = self
            .store
            .session_for_host(&target.host_id)
            .map_err(internal)?;
        let session = match current {
            Some(id) => self.store.session(&id).map_err(internal)?,
            None => None,
        };
        let Some(session) = session.filter(|session| {
            session.session_id == target.session_id
                && session.agent == target.senator
                && session.committee() == Some(&target.committee)
                && !self.hosts.unpublished(&session.session_id)
        }) else {
            return Err(IpcError::bad_request(
                "the hosted session's binding changed. Retry stop",
            ));
        };
        let paths = Paths::new(self.home.canonicalize().map_err(IpcError::internal)?);
        if host::awaiting_publication(&paths, &target.host_id) {
            return Err(IpcError::bad_request(
                "this terminal host is still waiting for publication",
            ));
        }
        let codex = self
            .dedicated_codex_route(&session.session_id)
            .map_err(internal)?
            .unwrap_or_else(|| self.codex_transport.clone());
        let stop = host::control::begin_stop(
            &paths,
            &target.host_id,
            force,
            unconfirmed_audit,
            (session.runtime == Runtime::Codex).then_some((&codex, session.session_id.as_str())),
            idle_only,
        )
        .await?;
        // Stopped on purpose: presence goes at once, not after the grace.
        self.depart_explicitly((target.senator.clone(), target.committee.clone()));
        drop(binding);
        let recorded = host::control::wait_stopped(stop).await?;
        Ok((session.session_id, recorded))
    }

    /// `person`: whether the person asks for this restore themselves (not
    /// an agent): only then may a project with no trust on record be
    /// trusted now ([`restore_trust`]).
    pub(super) async fn on_restore_with<Fut>(
        &self,
        target: RestoreTarget,
        person: bool,
        model: HostedModel,
        limit: Option<usize>,
        audit: impl Fn(LaunchAudit, SpawnReply, HostedRuntime) -> Fut + Send + Sync,
    ) -> Result<HostedLaunch, IpcError>
    where
        Fut: std::future::Future<Output = Result<(), IpcError>> + Send,
    {
        let _lifecycle = self.worktree_lifecycle.read().await;
        let mut session = target.session;
        if self
            .store
            .worktree_removed(&session.session_id)
            .map_err(internal)?
        {
            return Err(IpcError::bad_request(self.locale.pick(
                "此会话的托管工作树已清理。请启动新会话。",
                "This session's managed worktree was removed. Start a new session.",
            )));
        }
        let managed = self
            .store
            .managed_worktree(&session.session_id)
            .map_err(internal)?;
        if let Some(tree) = &managed {
            tree.verify(self.locale)
                .map_err(|e| IpcError::bad_request(e.to_string()))?;
            session.cwd = tree.path.clone();
        }
        let paths = Paths::new(&self.home);
        self.recover_dead_codex_host(&session).await?;
        self.refuse_running_host(&paths, &session.session_id)?;
        if !session.cwd.is_dir() {
            if session.runtime == Runtime::Agy
                && let Some(root) = session.git_root.as_ref().filter(|p| p.is_dir())
            {
                session.cwd = root.clone();
            } else {
                return Err(IpcError::bad_request(restore_directory_gone(
                    &self.shown_session_name(&session.session_id),
                    &session.cwd,
                    session.branch.as_deref(),
                    self.locale,
                )));
            }
        }
        if (session.runtime == Runtime::Claude && claude_reachable(&session).await)
            || (session.runtime == Runtime::Agy
                && session::agy_conversation_open(&session.session_id) == Some(true))
        {
            return Err(IpcError::bad_request(self.locale.pick(
                "原来的会话仍在运行；先退出它，再恢复。",
                "the original session is still running; exit it before restoring",
            )));
        }
        let start_empty = session.runtime == Runtime::Claude
            && self
                .store
                .session_host(&session.session_id)
                .map_err(internal)?
                .is_some()
            && !claude_has_transcript(&session)?;
        if start_empty
            && self
                .store
                .paused(&session.agent)
                .map_err(internal)?
                .is_some_and(|p| p.phase.is_some())
        {
            return Err(IpcError::bad_request(self.locale.pick(
                "找不到 Claude 对话记录，已取消唤醒以免打开空白对话。",
                "Claude transcript missing. Refusing an empty wake",
            )));
        }
        let recorded = self
            .store
            .trusted_project(&session.session_id)
            .map_err(internal)?;
        let cwd = session.cwd.clone();
        let trusted_common =
            tokio::task::spawn_blocking(move || restore_trust(recorded, person, &cwd))
                .await
                .map_err(IpcError::internal)?;
        on_heap(|| {
            self.launch_host(
                HostLaunch {
                    runtime: target.runtime,
                    committee: target.committee,
                    alias: None,
                    cwd: session.cwd,
                    project: crate::state::HostedProject {
                        trusted_common: trusted_common.as_deref(),
                        worktree: managed.as_ref(),
                    },
                    model,
                    review_mode: None,
                    limit,
                },
                Some(HostResume {
                    recorded_model: target.model,
                    recorded_review_mode: target.review_mode,
                    session_id: session.session_id,
                    senator: session.agent,
                    start_empty,
                }),
                None,
                audit,
            )
        })
        .await
    }

    /// Reap a terminal from an earlier release that did not watch its lease.
    /// A full or unresponsive listener is inconclusive. Recover only when
    /// the dedicated socket has no listener, and use the host's verified stop IPC.
    pub(super) async fn recover_dead_codex_host(&self, session: &Session) -> Result<(), IpcError> {
        let sid = &session.session_id;
        let Some(id) = self.store.codex_backend(sid).map_err(internal)? else {
            return Ok(());
        };
        let paths = Paths::new(&self.home);
        if host::running(&paths, &id).map_err(IpcError::internal)? {
            if host::awaiting_publication(&paths, &id)
                || self.store.session_host(sid).map_err(internal)?.as_ref() != Some(&id)
                || !host::codex_backend::listener_gone(&paths, &id).await
            {
                return Ok(());
            }
            let committee = session.committee().cloned().ok_or_else(|| {
                IpcError::bad_request("The hosted Codex session has no recorded committee")
            })?;
            let note = NewEvent::new(
                committee,
                Kind::Note,
                self.person(),
                self.locale.pick(
                    format!("{} 的专用 Codex 后端已退出，Senate 正在关闭失去连接的终端。", session.agent),
                    format!("The dedicated Codex backend for {} exited. Senate is closing its disconnected terminal.", session.agent),
                ),
            );
            let _audit = self.track_stop_notice(note.id.clone(), &session.agent);
            let notice_id = note.id.clone();
            let stopped = async {
                let stop = host::control::begin_stop(&paths, &id, true, note, None, false).await?;
                host::control::wait_stopped(stop).await
            }
            .await;
            if let Err(error) = stopped
                && host::running(&paths, &id).map_err(IpcError::internal)?
            {
                return Err(error);
            }
            self.store
                .publish_stop_notice(&notice_id, None)
                .map_err(internal)?;
            self.host_notices_ready.notify_one();
        }
        // A push holding the old session must finish before its route is removed.
        let _binding = self.session_bindings.write().await;
        self.store.mark_host_gone(sid, &id).map_err(internal)?;
        self.store.clear_codex_backend(sid, &id).map_err(internal)
    }

    /// Old terminal binaries did not monitor lease EOF. A held owner lock
    /// alone therefore cannot prove that the thread still has a backend.
    pub(super) async fn reconcile_orphaned_codex_hosts(&self) -> Result<(), StoreError> {
        let paths = Paths::new(&self.home);
        for (sid, id) in self.store.codex_backends()? {
            if self.hosts.launching(&id)
                || !host::running(&paths, &id)?
                || !host::codex_backend::unavailable(&paths, &id)
                || host::codex_backend::owner(&paths, &id)
                    .is_some_and(|owner| owner.liveness() != Some(false))
            {
                continue;
            }
            if let Some(session) = self.store.session(&sid)?
                && session.runtime == Runtime::Codex
                && let Err(error) = self.recover_dead_codex_host(&session).await
            {
                tracing::warn!(%error, %id, "could not retire disconnected Codex terminal");
            }
        }
        Ok(())
    }

    pub(super) fn prune_stopped_codex_backends(&self) -> Result<(), StoreError> {
        let Ok(_binding) = self.session_bindings.try_write() else {
            return Ok(());
        };
        let paths = Paths::new(&self.home);
        for (session, host) in self.store.codex_backends()? {
            if !host::running(&paths, &host)? {
                self.store.mark_host_gone(&session, &host)?;
                self.store.clear_codex_backend(&session, &host)?;
            }
        }
        Ok(())
    }

    fn refuse_running_host(&self, paths: &Paths, session_id: &str) -> Result<(), IpcError> {
        if let Some(id) = self.store.session_host(session_id).map_err(internal)?
            && host::running(paths, &id).map_err(IpcError::internal)?
        {
            if host::awaiting_publication(paths, &id) {
                return Err(IpcError::bad_request(self.locale.pick(
                    "这个终端主机还在等待发布；稍后再试。",
                    "this terminal host is still waiting for publication; try again shortly",
                )));
            }
            let name = self.shown_session_name(session_id);
            return Err(IpcError::bad_request(self.locale.pick(
                format!("{name} 的终端已在运行；用 `senate attach {name}` 打开它。"),
                format!(
                    "{name} already has a running terminal; open it with `senate attach {name}`."
                ),
            )));
        }
        Ok(())
    }

    /// What a person names the senator of `session_id` by: its alias on its
    /// committee, as last read, else its short senator name.
    pub(super) fn shown_session_name(&self, session_id: &str) -> String {
        let Ok(Some(session)) = self.store.session(session_id) else {
            return "<name>".to_owned();
        };
        let aliases = lock(&self.display_aliases)
            .as_ref()
            .map(|(_, aliases)| aliases.clone());
        match (aliases, session.committee()) {
            (Some(aliases), Some(committee)) => {
                aliases.alias_of(committee, &session.agent).map_or_else(
                    || senate_core::alias::short_name(&session.agent),
                    ToString::to_string,
                )
            }
            _ => senate_core::alias::short_name(&session.agent),
        }
    }

    pub(super) async fn on_attach(&self, senator: AliasName) -> Result<PathBuf, IpcError> {
        let hint = || {
            IpcError::new(
                codes::NO_SESSION,
                format!(
                    "no running terminal host for {senator}; use senate session resume to resume it"
                ),
            )
        };
        let session = self.find_local_senator(&senator, None).await?;
        if self
            .store
            .paused(&session.agent)
            .map_err(internal)?
            .is_some_and(|p| p.phase.is_some())
        {
            self.wake(
                &AliasName::bare(session.agent.clone()),
                hibernation::Trigger::Attach(&session.session_id),
            )
            .await?;
        }
        let Some(info) = self.attach_info_for(session.clone()).await? else {
            return Err(self.not_hosted(&session).await);
        };
        info.tty.ok_or_else(hint)
    }

    pub(super) async fn on_attach_info(
        &self,
        target: crate::ipc::AttachTarget,
    ) -> Result<crate::ipc::AttachInfo, IpcError> {
        let session = match target {
            crate::ipc::AttachTarget::Senator { senator } => {
                self.find_local_senator(&senator, None).await?
            }
            crate::ipc::AttachTarget::Session { session_id } => self
                .store
                .session(&session_id)
                .map_err(internal)?
                .ok_or_else(|| {
                    IpcError::new(codes::NO_SESSION, "no local session record for that ID")
                })?,
        };
        if self.hosts.unpublished(&session.session_id)
            || self
                .store
                .hosted_native_retired(&session.session_id)
                .map_err(internal)?
                == Some(true)
        {
            return Err(IpcError::new(
                codes::NO_SESSION,
                "this session is no longer the published hosted session",
            ));
        }
        let Some(info) = self.attach_info_for(session.clone()).await? else {
            return Err(self.not_hosted(&session).await);
        };
        Ok(info)
    }

    /// `senate session find`: ring and flash the terminal attached to the
    /// hosted session `senator`.
    pub(super) async fn on_find_session(
        &self,
        senator: AliasName,
    ) -> Result<crate::ipc::FindReply, IpcError> {
        let session = self.find_local_senator(&senator, None).await?;
        let Some(id) = self
            .store
            .session_host(&session.session_id)
            .map_err(internal)?
        else {
            return Err(self.not_hosted(&session).await);
        };
        let paths = Paths::new(self.home.canonicalize().map_err(IpcError::internal)?);
        if !host::running(&paths, &id).map_err(IpcError::internal)? {
            return Err(self.not_hosted(&session).await);
        }
        let attached = host::control::find(&paths, &id).await?;
        let tty = host::viewer_activity(&paths, &id)
            .filter(|v| v.attached)
            .and_then(|v| v.tty);
        let name = self.shown_session_name(&session.session_id);
        let name = match session.committee() {
            Some(c) if !name.contains("::") => format!("{c}::{name}"),
            _ => name,
        };
        Ok(crate::ipc::FindReply {
            name,
            attached,
            tty,
        })
    }

    /// Why `session` cannot be attached: it is not one of Senate's hosted
    /// terminals. Says which session the name resolved to and on which
    /// committee; that it runs in its own terminal (or ended: how to
    /// reopen it here); and the hosted sessions with the same alias on other
    /// committees, by `committee::alias`.
    async fn not_hosted(&self, session: &Session) -> IpcError {
        let aliases = self.api.aliases().await.ok();
        let committee = session.committee();
        let alias = match (&aliases, committee) {
            (Some(aliases), Some(c)) => aliases.alias_of(c, &session.agent).cloned(),
            _ => None,
        };
        let name = match (committee, &alias) {
            (Some(c), Some(a)) => format!("{c}::{a}"),
            _ => senate_core::alias::short_name(&session.agent),
        };
        let who = Address::senator(&session.agent).in_text();
        let place = committee.map_or_else(String::new, |c| {
            self.locale
                .pick(format!("（委员会 {c}）"), format!(" on {c}"))
        });
        let state = if session.is_live() {
            self.locale.pick(
                "它在自己的终端里运行，不是 Senate 托管的终端：请切换到那个终端。".to_owned(),
                "It runs in its own terminal, not one Senate hosts: switch to that terminal."
                    .to_owned(),
            )
        } else {
            self.locale.pick(
                format!("它已结束；`senate session resume {name}` 会在 Senate 托管的终端里重新打开它。"),
                format!(
                    "It has ended; `senate session resume {name}` reopens it in a terminal Senate hosts."
                ),
            )
        };
        let mut others: Vec<String> = Vec::new();
        if let (Some(aliases), Some(alias)) = (&aliases, &alias)
            && let Ok(sessions) = self.store.current_sessions()
        {
            for other in sessions {
                let Some(c) = other.committee() else { continue };
                if Some(c) == committee
                    || aliases.alias_of(c, &other.agent) != Some(alias)
                    || !matches!(self.store.session_host(&other.session_id), Ok(Some(_)))
                {
                    continue;
                }
                let label = format!("{c}::{alias}");
                if !others.contains(&label) {
                    others.push(label);
                }
            }
        }
        others.sort();
        let also = if others.is_empty() {
            String::new()
        } else {
            let list = others
                .iter()
                .map(|o| format!("`{o}`"))
                .collect::<Vec<_>>()
                .join(", ");
            self.locale.pick(
                format!(" 同名的 Senate 托管会话：{list}。"),
                format!(" Hosted sessions with the same alias: {list}."),
            )
        };
        IpcError::new(
            codes::NO_SESSION,
            self.locale.pick(
                format!("{name} 是 {who}{place}。{state}{also}"),
                format!("{name} is {who}{place}. {state}{also}"),
            ),
        )
    }

    async fn attach_info_for(
        &self,
        session: Session,
    ) -> Result<Option<crate::ipc::AttachInfo>, IpcError> {
        let Some(id) = self
            .store
            .session_host(&session.session_id)
            .map_err(internal)?
        else {
            return Ok(None);
        };
        let paths = Paths::new(self.home.canonicalize().map_err(IpcError::internal)?);
        let tty = if host::running(&paths, &id).map_err(IpcError::internal)? {
            // A successful launch has sent the acknowledgement, but the
            // terminal process may still be consuming its pipe.
            for _ in 0..20 {
                if !host::awaiting_publication(&paths, &id) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if host::awaiting_publication(&paths, &id) {
                return Err(IpcError::bad_request(self.locale.pick(
                    "这个终端主机还在等待发布；稍后再试。",
                    "this terminal host is still waiting for publication; try again shortly",
                )));
            }
            Some(host::socket(&paths, &id))
        } else {
            None
        };
        let pause = self.store.paused(&session.agent).map_err(internal)?;
        let paused = tty.is_none() && pause.as_ref().is_some_and(|p| p.phase.is_none());
        Ok(Some(crate::ipc::AttachInfo {
            hibernation: pause
                .filter(|p| p.sleep_session.as_ref() == Some(&session.session_id))
                .and_then(|p| p.phase),
            host_health: tty.as_ref().and_then(|_| host::health(&paths, &id)),
            session_id: session.session_id,
            primary: session.agent,
            tty,
            paused,
        }))
    }

    async fn launch_host<Fut>(
        &self,
        launch: HostLaunch<'_>,
        resume: Option<HostResume>,
        mut attempt: Option<&mut SpawnAttempt>,
        audit: impl Fn(LaunchAudit, SpawnReply, HostedRuntime) -> Fut + Send + Sync,
    ) -> Result<HostedLaunch, IpcError>
    where
        Fut: std::future::Future<Output = Result<(), IpcError>> + Send,
    {
        let HostLaunch {
            runtime,
            committee,
            alias,
            cwd,
            project,
            model,
            review_mode,
            limit,
        } = launch;
        if !cwd.is_absolute() {
            return Err(IpcError::bad_request(
                "the project directory must be absolute",
            ));
        }
        let cwd = cwd.canonicalize().map_err(|error| {
            IpcError::bad_request(format!(
                "cannot open project directory {}: {error}",
                cwd.display()
            ))
        })?;
        if !cwd.is_dir() {
            return Err(IpcError::bad_request(format!(
                "{} is not a directory",
                cwd.display()
            )));
        }
        let paths = Paths::new(self.home.canonicalize().map_err(IpcError::internal)?);
        let requested_model = model.model.clone();
        // A record was fitted when it last ran: only a new setting is
        // fitted to Codex's catalog again.
        let requested_settings = model.effort.is_some() || model.speed.is_some();
        let mut model = resume
            .as_ref()
            .map(|r| r.recorded_model.overridden_by(&model))
            .unwrap_or(model);
        model.verification_warning = None;
        // A restore runs in the mode on its record; a new session in the
        // one the person's configuration resolved.
        let review_mode = match &resume {
            Some(resume) => resume.recorded_review_mode,
            None => review_mode,
        }
        .filter(|_| runtime != HostedRuntime::Acp);
        let codex_review = review_mode
            .filter(|_| runtime == HostedRuntime::Codex)
            .map(ReviewMode::codex);
        // What was asked, before it is fitted to what the runtime takes.
        let (asked_effort, asked_speed) = (model.effort.clone(), model.speed.clone());
        let mut fallbacks = model.fit(runtime);
        fallbacks.extend(review_mode.and_then(|mode| mode.fit_warning(runtime)));
        let (resume, seat, start_empty) = match resume {
            Some(resume) => (
                Some(resume.session_id),
                Some(resume.senator),
                resume.start_empty,
            ),
            None => (None, None, false),
        };
        let id = EventId::new();
        let (published, _) = watch::channel(false);
        let unnamed = runtime == HostedRuntime::Agy && resume.is_none();
        let (named, mut naming) = watch::channel(None);
        {
            let mut launches = lock(&self.hosts.0);
            if let Some(limit) = limit {
                Self::check_host_capacity(&paths, &launches, limit)?;
            }
            #[cfg(target_os = "macos")]
            if !self.protected_hosting {
                return Err(IpcError::new(
                    codes::NOT_A_PERSON,
                    "Hosted sessions require a protected launchd Senate service on macOS",
                ));
            }
            if let Some(id) = &resume {
                if launches
                    .values()
                    .any(|pending| pending.session_id.as_ref() == Some(id))
                {
                    return Err(IpcError::bad_request(
                        "this senator is already being restored",
                    ));
                }
                self.refuse_running_host(&paths, id)?;
            }
            if launches.contains_key(&id)
                || host::directory(&paths, &id)
                    .try_exists()
                    .map_err(IpcError::internal)?
            {
                return Err(IpcError::bad_request(
                    "terminal host directory already occupied",
                ));
            }
            launches.insert(
                id.clone(),
                Pending {
                    session_id: resume.clone(),
                    published: published.clone(),
                    codex_restore: resume.is_some() && runtime == HostedRuntime::Codex,
                    unnamed,
                    named,
                },
            );
        }
        let _pending = PendingGuard {
            launches: &self.hosts,
            id: id.clone(),
        };

        let codex_config = (runtime == HostedRuntime::Codex)
            .then(|| crate::delivery::codex::CodexConfig::load(&paths.config()))
            .transpose()
            .map_err(IpcError::internal)?
            .unwrap_or_default();
        let executable = match runtime {
            HostedRuntime::Claude => self.companion_config.claude_bin.clone(),
            HostedRuntime::Codex => codex_config
                .bin
                .clone()
                .unwrap_or_else(|| PathBuf::from("codex")),
            HostedRuntime::Agy => crate::config::AgyConfig::load(&paths.config())
                .map_err(IpcError::internal)?
                .bin(),
            // `senate acp` runs the agent it is given.
            HostedRuntime::Acp => self.host_binary.clone(),
        };
        if !host::executable(&self.host_binary) {
            return Err(IpcError::internal(format!(
                "Senate CLI executable not found: {}",
                self.host_binary.display()
            )));
        }
        let program = host::preflight(&paths, &id, &executable).map_err(IpcError::internal)?;
        let warning = host::scoped::preflight(
            runtime,
            codex_config.hosted_app_server,
            &self.host_binary,
            &program,
            self.scope_fixture.then_some(paths.home()),
            self.locale,
        )
        .map_err(|error| IpcError::bad_request(error.to_string()))?;
        fallbacks.extend(warning);

        // The TUI shows the senator's alias as its own name. A restored
        // seat is named by its alias on this committee; not finding one
        // only leaves the session unnamed.
        let name = match (&alias, &seat) {
            (Some(alias), _) => Some(alias.to_string()),
            (None, Some(seat)) => tokio::time::timeout(Duration::from_secs(2), self.api.aliases())
                .await
                .ok()
                .and_then(Result::ok)
                .and_then(|aliases| aliases.alias_of(&committee, seat).map(ToString::to_string)),
            (None, None) => None,
        };
        let mut ignored_codex_listen = false;
        // Exercise the broker and lease on unsigned debug fixtures only.
        // The normal fixture uses a shared fake, never the installed Codex.
        let fixture_backend = cfg!(all(debug_assertions, target_os = "macos"))
            && self.scope_fixture
            && program == paths.home().join("fixture-dedicated-codex");
        let codex_backend = if runtime == HostedRuntime::Codex
            && (self.owned_codex_backends || fixture_backend)
        {
            use crate::delivery::codex::HostedAppServer;
            if codex_config.hosted_app_server == HostedAppServer::Dedicated {
                if codex_config.listen.is_some() {
                    ignored_codex_listen = true;
                    tracing::info!(
                        "hosted Codex uses its own app-server; codex.listen applies to native sessions"
                    );
                }
                Some(
                    host::codex_backend::Unpublished::start(
                        &self.config,
                        self.scope_fixture,
                        &paths,
                        &id,
                        &self.host_binary,
                        &program,
                        &cwd,
                    )
                    .await
                    .map_err(IpcError::internal)?,
                )
            } else {
                tracing::warn!(
                    "hosted Codex uses the shared app-server; its tool processes are advisory"
                );
                None
            }
        } else {
            None
        };
        let codex_transport = codex_backend.as_ref().map_or_else(
            || self.codex_transport.clone(),
            |backend| backend.transport.clone(),
        );
        // Keep the creating connection until the terminal has acquired its backend.
        let mut app_server = None;
        let restoring = resume.is_some();
        // agy runs its effort as part of its model's name.
        let mut folded_effort = None;
        let mut session_id = match runtime {
            HostedRuntime::Claude => resume.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            // Until its first hook names it, a new agy's session is only
            // the runtime's prefix.
            HostedRuntime::Agy => {
                // A restored session's recorded model needs no lookup
                // unless an effort is to be folded into it.
                if let Some(name) = model.model.clone()
                    && (requested_model.is_some() || model.effort.is_some())
                {
                    let catalog = super::model_catalog::agy_models(&program, &cwd).await?;
                    let effort = model.effort.take();
                    let choice =
                        super::model_catalog::resolve_agy(&name, effort.as_deref(), catalog)?;
                    model.model = Some(choice.model);
                    folded_effort = choice.effort;
                    fallbacks.extend(choice.warning);
                }
                resume.unwrap_or_else(|| Runtime::Agy.session_key(""))
            }
            HostedRuntime::Acp => resume
                .unwrap_or_else(|| Runtime::Acp.session_key(&uuid::Uuid::new_v4().to_string())),
            HostedRuntime::Codex => {
                let connect = || crate::delivery::codex::AppServer::connect(&codex_transport);
                // Delivery uses the transport captured at senated startup. Never
                // manage that old endpoint after the user configures a new one.
                let start_shared = codex_config.hosted_app_server
                    == crate::delivery::codex::HostedAppServer::Shared
                    && codex_config.transport().map_err(IpcError::internal)? == codex_transport;
                let mut server = crate::install::runtime::connect_hosted(
                    &codex_transport,
                    !model.is_default(),
                    start_shared,
                    CODEX_PUSH_TIMEOUT,
                    self.locale,
                )
                .await
                .map_err(IpcError::internal)?;
                if requested_model.is_some() || requested_settings {
                    let catalog = tokio::time::timeout(CODEX_PUSH_TIMEOUT, server.models())
                        .await
                        .map_err(|_| IpcError::internal("Codex model/list timed out"))?
                        .map_err(IpcError::internal)?;
                    if let Some(request) = &requested_model {
                        let ids = catalog.iter().map(|row| row.id.clone()).collect();
                        model.model = Some(super::model_catalog::resolve(request, ids)?);
                    }
                    // The effort and speed fit the model that runs: the
                    // one named, else Codex's default.
                    let row = match &model.model {
                        Some(id) => catalog.iter().find(|row| &row.id == id),
                        None => catalog.iter().find(|row| row.is_default),
                    };
                    if let Some(row) = row {
                        let (efforts, tiers) = (row.efforts.clone(), row.tiers.clone());
                        fallbacks.extend(model.fit_codex(
                            &row.id,
                            efforts.as_deref(),
                            tiers.as_deref(),
                        ));
                    }
                }
                let id = if let Some(id) = resume {
                    if codex_backend.is_some() {
                        // A previous Codex backend may still be releasing its OS
                        // writer lock on `$CODEX_HOME/thread-writer-locks/<id>.lock`;
                        // retry briefly before surfacing an external-writer conflict.
                        let mut last_error = None;
                        for delay_ms in [0_u64, 150, 300, 500, 750] {
                            if delay_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                            }
                            // The first load of the thread: it takes the
                            // review mode's settings with it.
                            match tokio::time::timeout(
                                CODEX_PUSH_TIMEOUT,
                                server.load_hosted_thread(&id, codex_review),
                            )
                            .await
                            {
                                Ok(Ok(_)) => {
                                    last_error = None;
                                    break;
                                }
                                Ok(Err(error)) => {
                                    let retryable =
                                        error.to_string().contains("already has an active writer");
                                    last_error = Some(error);
                                    if !retryable {
                                        break;
                                    }
                                }
                                Err(_) => {
                                    return Err(IpcError::internal(
                                        "Timed out loading the existing Codex thread in its dedicated app-server",
                                    ));
                                }
                            }
                        }
                        if let Some(error) = last_error {
                            let detail = error.to_string();
                            if detail.contains("already has an active writer") {
                                return Err(IpcError::bad_request(format!(
                                    "Codex thread {id} is still locked by another live Codex process \
                                     (check `lsof ~/.codex/thread-writer-locks/{id}.lock` and close or stop that process first): {detail}"
                                )));
                            }
                            return Err(IpcError::bad_request(format!(
                                "The dedicated app-server could not load the existing Codex thread: {detail}"
                            )));
                        }
                    }
                    // A thread's sandbox is not restored with it: set the
                    // mode again before the terminal resumes the thread, so
                    // no turn runs outside it.
                    if let Some(review) = codex_review {
                        let warning = tokio::time::timeout(
                            CODEX_PUSH_TIMEOUT,
                            server.apply_review(&id, review),
                        )
                        .await
                        .map_err(|_| {
                            IpcError::internal(
                                "timed out applying the review mode to the Codex thread",
                            )
                        })?
                        .map_err(IpcError::internal)?;
                        fallbacks.extend(warning);
                    }
                    id
                } else {
                    if let Some(attempt) = attempt.as_deref_mut() {
                        attempt.begin_launch(&self.store)?;
                    }
                    let (id, warning) = tokio::time::timeout(
                        CODEX_PUSH_TIMEOUT,
                        server.create_thread(&cwd, codex_review),
                    )
                    .await
                    .map_err(|_| {
                        IpcError::new(codes::SERVER, "timed out creating the Codex thread")
                    })?
                    .map_err(IpcError::internal)?;
                    fallbacks.extend(warning);
                    let seeded =
                        tokio::time::timeout(CODEX_PUSH_TIMEOUT, server.seed_hosted_thread(&id))
                            .await;
                    if !matches!(seeded, Ok(Ok(()))) {
                        // The thread ID is known even if the injection response
                        // was lost. Do not reuse a cancelled WebSocket read.
                        let mut rollback_errors = Vec::new();
                        record_rollback(&mut rollback_errors, "archive Codex thread", async {
                            connect().await?.archive_thread(&id).await
                        })
                        .await;
                        let error = match seeded {
                            Ok(Err(error)) => IpcError::internal(error),
                            _ => IpcError::new(codes::SERVER, "timed out seeding the Codex thread"),
                        };
                        return if rollback_errors.is_empty() {
                            Err(error)
                        } else {
                            Err(IpcError::new(
                                &error.code,
                                format!("{error}. Rollback: {}", rollback_errors.join(", ")),
                            ))
                        };
                    }
                    if let Some(name) = &name {
                        // The name is for people; a thread without one works.
                        let named =
                            tokio::time::timeout(CODEX_PUSH_TIMEOUT, server.name_thread(&id, name))
                                .await;
                        if !matches!(named, Ok(Ok(()))) {
                            tracing::debug!(%id, name, "the Codex thread could not be named");
                        }
                    }
                    id
                };
                app_server = Some(server);
                id
            }
        };
        if !unnamed && let Some(pending) = lock(&self.hosts.0).get_mut(&id) {
            pending.session_id = Some(session_id.clone());
        }
        let remote = (runtime == HostedRuntime::Codex).then(|| codex_transport.remote());
        let launch_session = session_id.clone();
        let launch = host::SessionCommand {
            session_id: &launch_session,
            program: &program,
            resume: restoring && !start_empty,
            codex_remote: remote.as_deref(),
            codex_lease: codex_backend
                .as_ref()
                .map(|backend| backend.lease.as_path()),
            name: name.as_deref(),
            model: &model,
            review_mode,
            prompt_quiet: self.timing.screen_prompt_quiet,
            // A test's daemon: its hosts end with the test's process.
            test_owner: self.scope_fixture.then(crate::testenv::fixture_owner),
        };
        let session_runtime = Runtime::from(runtime);
        let mut reply = SpawnReply {
            worktree_path: project.worktree.map(|w| w.path.clone()),
            branch: project.worktree.map(|w| w.branch.clone()),
            display_name: name.clone(),
            model_warning: None,
            resolved_model: model.model.clone().filter(|id| {
                requested_model
                    .as_ref()
                    .is_some_and(|request| request != id)
            }),
            resolved_effort: folded_effort
                .or_else(|| model.effort.clone())
                .filter(|applied| asked_effort.as_ref().is_some_and(|asked| asked != applied)),
            resolved_speed: model
                .speed
                .clone()
                .filter(|applied| asked_speed.as_ref().is_some_and(|asked| asked != applied)),
            warnings: fallbacks,
            review_mode,
            senator: seat.unwrap_or_else(|| agent::session_name(session_runtime, &session_id)),
            session_id: session_id.clone(),
            committee: committee.clone(),
            request: None,
        };
        let facts = session::gather_git_facts(&cwd, Duration::from_secs(2)).await;
        let inferred = session::infer_committee(
            facts.branch.as_deref(),
            facts.committee_file.as_deref(),
            self.convention.as_ref(),
        );
        let mut start_terminal = |cwd: &Path| {
            // A standing order's confined run gets no outbound credentials.
            let confined = self.confines_launch(cwd).then(|| self.empty_gh_config());
            host::start(
                &self.host_binary,
                &paths,
                &id,
                runtime,
                cwd,
                &launch,
                |command| {
                    self.config.remove_webhook_secrets(command);
                    if let Some(gh_config) = &confined {
                        super::order_runner::scrub_outbound_credentials(command, gh_config);
                    }
                    // Codex crosses the creation boundary at thread/start.
                    if runtime != HostedRuntime::Codex
                        && let Some(attempt) = attempt.as_deref_mut()
                    {
                        attempt.begin_launch(&self.store)?;
                    }
                    Ok(())
                },
            )
            .map_err(|error| {
                error
                    .downcast::<IpcError>()
                    .unwrap_or_else(IpcError::internal)
            })
        };
        let mut process = None;
        let mut publication = None;
        let mut audit_written = false;
        let mut alias_may_have_landed = false;
        let mut staged = None;
        let mut recorded_model = model.clone();
        let check_cwd = cwd.clone();
        let result: Result<(), IpcError> = async {
            if unnamed {
                // A new agy names its conversation only once it runs: start
                // it, then wait for verified conversation evidence.
                let (child, errors) = start_terminal(&cwd)?;
                let (ready, ack) = await_ready(child, errors).await?;
                process = Some(ready);
                publication = Some(ack);
                // Keep the hook live throughout the original deadline. A
                // concurrent hook and lock probe use the same first-writer gate.
                let wait = async { naming.wait_for(Option::is_some).await.map(|id| id.clone()) };
                #[cfg(target_os = "macos")]
                let wait = async {
                    tokio::pin!(wait);
                    tokio::select! {
                        biased;
                        result = &mut wait => result,
                        () = async {
                            tokio::time::sleep(AGY_NAMING_TIMEOUT / 3).await;
                            if let Some(home) = dirs::home_dir() {
                                self.hosts.identify_agy(&paths, &id, &home).await;
                            }
                        } => wait.await,
                    }
                };
                let named = tokio::time::timeout(AGY_NAMING_TIMEOUT, wait)
                    .await
                    .map_err(|_| IpcError::new(codes::SERVER, self.locale.pick("15 秒内未收到已验证的 agy 会话 ID，请检查工作区钩子和 agy 版本（已验证 1.5.30）。","no verified agy conversation ID arrived within 15 seconds. Check workspace hooks and agy version (tested with 1.5.30).")))?
                    .map_err(IpcError::internal)?
                    .ok_or_else(|| IpcError::internal("agy named no conversation"))?;
                // The host must have armed its local fallback before publication.
                // A hook may already have completed while IPC was unavailable.
                let conversation = Runtime::Agy.native_id(&named)
                    .ok_or_else(|| IpcError::internal("invalid agy conversation"))?;
                host::update_local_seed(&paths, &id, conversation, host::SeedState::Unseen)
                    .map_err(IpcError::internal)?;
                super::agy_bootstrap::register(&paths, &id, &named, false).map_err(IpcError::internal)?;
                session_id = named;
                reply.session_id = session_id.clone();
                reply.senator = agent::session_name(session_runtime, &session_id);
            }
            let cursor = if self.store.has_cursor(&reply.senator, &reply.committee).map_err(internal)? {
                None
            } else {
                let generation = *self.generation.read().await;
                let (delivered, reported) = tokio::time::timeout(Duration::from_secs(5), async {
                    if restoring {
                        let (delivered, reported, _) = self.seed_point(&reply.senator, &reply.committee, true).await?;
                        Ok((delivered, reported))
                    } else {
                        Ok((self.head(&reply.committee).await?, Seq::ZERO))
                    }
                }).await.map_err(|_| IpcError::new(codes::SERVER, "timed out preparing the senator's inbox"))?
                    .map_err(intake_error)?;
                Some((generation, (delivered, reported)))
            };
            if !unnamed {
                let (child, errors) = start_terminal(&cwd)?;
                let (ready, ack) = await_ready(child, errors).await?;
                process = Some(ready);
                publication = Some(ack);
                if restoring && runtime == HostedRuntime::Agy
                    && host::agy_mcp_pending(&paths, &id).map_err(IpcError::internal)? {
                    super::agy_bootstrap::register(&paths, &id, &session_id, true).map_err(IpcError::internal)?;
                }
            }
            if let Some(server) = &mut app_server
                && !model.is_default()
            {
                tokio::time::timeout(CODEX_PUSH_TIMEOUT, async {
                    if restoring {
                        server.hosted_settings(&session_id).await?;
                    }
                    server.update_hosted_settings(&session_id, &model).await
                }).await
                    .map_err(|_| IpcError::internal("timed out applying hosted Codex model settings"))?
                    .map_err(IpcError::internal)?;
                reply.model_warning = match tokio::time::timeout(
                    CODEX_PUSH_TIMEOUT, server.hosted_settings(&session_id)
                ).await {
                    Ok(Ok(effective)) => crate::delivery::codex::AppServer::hosted_settings_warning(&effective, &model),
                    _ => Some("Codex: could not verify the requested model settings after launch".into()),
                };
                recorded_model.verification_warning = reply.model_warning.clone();
            }
            // The hosted Claude hook can wait for this bounded phase within
            // its own IPC deadline. Existing Codex hooks do not wait here.
            tokio::time::timeout(Duration::from_secs(7), async {
            audit(LaunchAudit::Ready, reply.clone(), runtime).await?;
            audit_written = true;
            if !host::running(&paths, &id).map_err(IpcError::internal)?
                || !host::child_pid(&paths, &id).is_some_and(session::pid_alive)
            {
                return Err(IpcError::internal(
                    "terminal host exited before publication",
                ));
            }
            // This launch's hook is waiting on its own publication
            // channel; unrelated hooks and delivery can keep running.
            let binding = self.session_bindings.write().await;
            if !restoring && self.store.session(&session_id).map_err(internal)?.is_some() {
                return Err(IpcError::internal(
                    "the newly allocated native session already exists",
                ));
            }
            // Native SessionEnd may have run while the restore was waiting
            // for the new terminal. Inspect the prior registration under
            // the same lock used by SessionEnd.
            if ignored_codex_listen {
                let notice = "Hosted Codex uses its own app-server. codex.listen applies to native sessions.";
                reply.model_warning = Some(match reply.model_warning.take() {
                    Some(warning) => format!("{warning}\n{notice}"),
                    None => notice.into(),
                });
            }
            let shared_codex = codex_backend.is_none() && restoring
                && runtime == HostedRuntime::Codex
                && self
                    .store
                    .session(&session_id)
                    .map_err(internal)?
                    .is_some_and(|session| session.is_live())
                && self
                    .store
                    .session_host(&session_id)
                    .map_err(internal)?
                    .is_none();
            if shared_codex {
                host::mark_shared_codex_thread(&paths, &id).map_err(IpcError::internal)?;
            }
            let epoch = match cursor {
                Some((generation, _)) => Some(self.intake_guard(generation).await.map_err(intake_error)?),
                None => None,
            };
            self.store
                .register_hosted_session(&SessionUpsert {
                        session_id: session_id.clone(),
                        cwd,
                        git_root: facts.toplevel,
                        branch: facts.branch,
                        inferred_committee: inferred,
                        socket: None,
                        token: None,
                        claude_pid: None,
                        transcript_path: None,
                        ancestor_pids: vec![],
                        runtime: session_runtime,
                        agent: reply.senator.clone(),
                        agent_source: AgentSource::Session,
                    }, &id, &reply.committee, crate::state::HostedRegistration { cursor: cursor.map(|(_, seqs)| seqs), model: &recorded_model, review_mode, private_codex: codex_backend.is_some(), project })
                .map_err(internal)?;
            if !restoring {
                staged = Some(cursor.is_some());
            }
            drop(epoch);
            drop(binding);

            // The server's alias operation also records its owner. Make it
            // the last fallible publication step, after the local transaction.
            // During the call, this launch stays hidden behind its gate.
            if let Some(alias) = &alias {
                alias_may_have_landed = true;
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    self.api.set_alias(&reply.senator, alias, Some(&committee), false),
                )
                .await
                {
                    Ok(Ok(_)) => self.forget_aliases(),
                    Ok(Err(error)) => {
                        alias_may_have_landed = error.status().is_none_or(|status| status >= 500);
                        return Err(server_error(error));
                    }
                    Err(_) => {
                        alias_may_have_landed = true;
                        return Err(self.join_name_timeout());
                    }
                }
            }
                Ok::<_, IpcError>(())
            }).await.map_err(|_| IpcError::new(codes::SERVER, "timed out publishing the hosted session"))??;
            // The publication is committed. Losing the host at this point
            // is a liveness failure, not grounds to undo an acknowledged alias.
            // Clear any pause/wake fence before notifying delivery or releasing
            // hooks waiting on publication so waking SessionStart hooks can claim.
            if restoring {
                if let Err(error) = self.store.clear_paused(&reply.senator) {
                    tracing::warn!(%error, senator = %reply.senator, "clearing a restored pause");
                }
                if let Err(error) = self.store.clear_stopped(&reply.senator) {
                    tracing::warn!(%error, senator = %reply.senator, "clearing a restored stop");
                }
            }
            // A restored agy opens at its input prompt with no seed turn and
            // no hook: the delivery check sees it idle from its terminal.
            self.work.notify_one();
            if codex_backend.is_some() {
                self.codex_routes.set(&session_id, Some(codex_transport.clone()));
            }
            published.send_replace(true);
            if let Some(mut ack) = publication.take()
                && !tokio::time::timeout(Duration::from_secs(1), ack.write_all(&[host::PUBLISHED]))
                    .await.is_ok_and(|result| result.is_ok())
            {
                tracing::warn!(session = %session_id, "the published terminal host closed its acknowledgement pipe");
            }
            // Do not race the first stream reconciliation against the
            // host consuming the acknowledgement.
            for _ in 0..20 {
                if !host::awaiting_publication(&paths, &id) { break; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            drop(publication);
            let mut rollback = Vec::new();
            if let Some(process) = process
                && let Err(stop) = process.stop().await
            {
                rollback.push(format!("could not stop terminal host: {stop}"));
            }
            if let Some(seed_cursor) = staged
                && let Err(error) = self.store.discard_hosted_launch(&reply, &id, seed_cursor)
            {
                rollback.push(format!(
                    "could not discard the provisional binding: {error}"
                ));
            }
            if alias_may_have_landed && let Some(alias) = &alias {
                record_rollback(
                    &mut rollback,
                    "remove alias",
                    self.api
                        .remove_alias(&reply.senator, alias, Some(&committee)),
                )
                .await;
            }
            // A dedicated backend is discarded with its lease. Only the
            // shared app-server retains a fresh thread after rollback.
            if !restoring && app_server.is_some() && codex_backend.is_none() {
                record_rollback(&mut rollback, "archive Codex thread", async {
                    crate::delivery::codex::AppServer::connect(&codex_transport)
                        .await?
                        .archive_thread(&session_id)
                        .await
                })
                .await;
            }
            if audit_written {
                record_rollback(
                    &mut rollback,
                    "record launch rollback",
                    audit(
                        LaunchAudit::RolledBack {
                            reason: error.message.clone(),
                        },
                        reply,
                        runtime,
                    ),
                )
                .await;
            }
            return if rollback.is_empty() {
                Err(error)
            } else {
                Err(IpcError::new(
                    &error.code,
                    format!("{error}. Rollback: {}", rollback.join(", ")),
                ))
            };
        }
        self.committees_changed.notify_one();
        self.work.notify_one();
        if runtime == HostedRuntime::Codex {
            self.reconcile_approvals();
            if codex_backend.is_some() {
                tokio::spawn(crate::delivery::codex::AppServer::check_session_hooks(
                    paths.clone(),
                    id.clone(),
                    codex_transport,
                    session_id.clone(),
                    check_cwd,
                    self.locale,
                ));
            }
        }
        Ok(HostedLaunch {
            reply,
            process: process.ok_or_else(|| IpcError::internal("missing terminal host"))?,
        })
    }

    /// Count pending launches and running hosts once, under the same lock
    /// used to reserve a launch. A host can hold its owner lock while the
    /// reservation is still pending, including across daemon restarts.
    fn check_host_capacity(
        paths: &Paths,
        launches: &BTreeMap<EventId, Pending>,
        limit: usize,
    ) -> Result<(), IpcError> {
        let mut used: BTreeSet<EventId> = launches.keys().cloned().collect();
        // A scratch terminal is no hosted session: it has its own limit.
        used.extend(
            host::running_ids(paths)
                .map_err(IpcError::internal)?
                .into_iter()
                .filter(|id| !host::scratch::is_scratch(paths, id)),
        );
        if used.len() >= limit {
            return Err(IpcError::bad_request(format!(
                "the machine is at its hosted session limit ({limit})"
            )));
        }
        Ok(())
    }
}

fn intake_error(error: Intake) -> IpcError {
    match error {
        Intake::Resync(reason) => IpcError::new(codes::SERVER, reason.to_string()),
        Intake::Failed(error) => IpcError::internal(error),
    }
}

fn report_unverified_switch(paths: &Paths, host: &EventId, native: &str, reason: &str) {
    if let Err(error) = host::note_unverified_switch(paths, host, native) {
        tracing::warn!(%error, %host, "recording a refused hosted context change");
    }
    tracing::warn!(%host, %native, %reason, "keeping the existing hosted binding");
}

fn refuse_verified_conflict(paths: &Paths, host: &EventId, report: &HookReport) -> IpcError {
    let reason = StoreError::HostedNativeConflict.to_string();
    report_unverified_switch(paths, host, &report.session_id, &reason);
    // A verified context transition can leave the inbox pointing at the
    // rejected conversation. A prompt alone can be a delayed report.
    if report.event == HookEvent::SessionStart
        && (report.runtime == Runtime::Agy
            || matches!(report.source.as_deref(), Some("clear" | "resume")))
        && let Err(error) = host::note_unbound_context(paths, host, &report.session_id)
    {
        tracing::warn!(%error, %host, "recording an unbound hosted context");
    }
    IpcError::bad_request(reason)
}

fn owns_claude_hook(tui: u32, reported: Option<u32>, ancestors: &[u32]) -> bool {
    // Claude sets CLAUDE_PID to the runtime that called the hook, even
    // for a nested headless Claude. Mere descent under the TUI is not
    // evidence that the TUI itself changed its native identity.
    reported == Some(tui) && ancestors.contains(&tui)
}

pub(super) fn claude_has_transcript(session: &Session) -> Result<bool, IpcError> {
    let recorded = session
        .transcript_path
        .as_ref()
        .map(|path| session.cwd.join(path));
    if let Some(path) = &recorded
        && path.try_exists().map_err(IpcError::internal)?
    {
        return Ok(true);
    }
    let native = uuid::Uuid::parse_str(&session.session_id)
        .map_err(|_| IpcError::bad_request("the hosted Claude session has an invalid native ID"))?;
    let profile = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".claude")))
        .ok_or_else(|| IpcError::internal("cannot locate Claude Code's profile"))?;
    let projects = session.cwd.join(profile).join("projects");
    let recorded_projects = recorded
        .as_deref()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .filter(|path| path.ends_with("projects") && *path != projects);
    // Claude 2.1.327 accepts a duplicate UUID in another project. Search
    // the profile before opening a fresh conversation with a recorded ID.
    for root in std::iter::once(projects.as_path()).chain(recorded_projects) {
        if profile_has_transcript(root, native).map_err(IpcError::internal)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn profile_has_transcript(projects: &Path, native: uuid::Uuid) -> std::io::Result<bool> {
    let dirs = match std::fs::read_dir(projects) {
        Ok(dirs) => dirs,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let name = format!("{native}.jsonl");
    for dir in dirs {
        match dir?.path().join(&name).try_exists() {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

async fn record_rollback<E: std::fmt::Display>(
    errors: &mut Vec<String>,
    action: &str,
    operation: impl std::future::Future<Output = Result<(), E>>,
) {
    match tokio::time::timeout(Duration::from_secs(5), operation).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => errors.push(format!("could not {action}: {error}")),
        Err(_) => errors.push(format!("timed out attempting to {action}")),
    }
}

async fn claude_reachable(session: &Session) -> bool {
    if session.is_live() && session.claude_pid.is_some_and(session::pid_alive) {
        return true;
    }
    let Some(socket) = &session.socket else {
        return false;
    };
    crate::testenv::confined(socket)
        && tokio::time::timeout(Duration::from_millis(300), local::Stream::connect(socket))
            .await
            .is_ok_and(|result| result.is_ok())
}

async fn await_ready(
    mut child: Child,
    errors: std::fs::File,
) -> Result<(HostProcess, ChildStdin), IpcError> {
    let Some(ack) = child.stdin.take() else {
        let _ = stop_child(&mut child).await;
        return Err(IpcError::internal(
            "the terminal host has no publication pipe",
        ));
    };
    let Some(mut ready) = child.stdout.take() else {
        let _ = stop_child(&mut child).await;
        return Err(IpcError::internal(
            "the terminal host has no readiness pipe",
        ));
    };
    let result = tokio::select! {
        status = child.wait() => status.map_err(IpcError::internal).and_then(|status| {
            Err(IpcError::internal(format!("the terminal host exited during startup ({status})")))
        }),
        marker = tokio::time::timeout(host::START_TIMEOUT, ready.read_u8()) => match marker {
            Ok(Ok(host::READY)) => Ok(()),
            Ok(_) => Err(IpcError::internal("the terminal host closed its startup pipe")),
            Err(_) => Err(IpcError::internal("timed out starting the terminal host")),
        },
    };
    let process = HostProcess::monitor(child);
    if let Err(error) = result {
        if let Err(stop_error) = process.stop().await {
            tracing::warn!(%stop_error, "stopping a failed terminal launch");
        }
        let mut details = String::new();
        let _ = errors.take(4096).read_to_string(&mut details);
        return if details.trim().is_empty() {
            Err(error)
        } else {
            Err(IpcError::new(
                &error.code,
                format!("{error}: {}", details.trim()),
            ))
        };
    }
    Ok((process, ack))
}

/// Why a session whose directory is gone cannot be restored, and the two
/// ways on: put the directory back (a removed git worktree, usually) and
/// restore again, or start a new session elsewhere. A session resumes its
/// conversation in the directory it ran in.
fn restore_directory_gone(
    name: &str,
    directory: &Path,
    branch: Option<&str>,
    locale: Locale,
) -> String {
    let dir = directory.display();
    let branch = branch.unwrap_or("<branch>");
    match locale {
        Locale::Zh => format!(
            "{name} 的项目目录 {dir} 已不存在（多半是被移除的 git worktree），它的会话只能在那里恢复。\
             先把目录放回去（例如 `git worktree add {dir} {branch}`）再恢复；\
             或者用 `senate spawn` 在别处启动一个新会话，它不会带着这段对话。"
        ),
        Locale::En => format!(
            "{name}'s project directory {dir} no longer exists (a removed git worktree, most \
             likely), and its session can only be restored there. Put the directory back (for \
             example `git worktree add {dir} {branch}`) and restore again; or start a new \
             session elsewhere with `senate spawn`, which does not carry this conversation."
        ),
    }
}

/// The project trust a restored session runs with: what its record holds,
/// kept as it is; with none on record, the repository of `cwd` when the
/// person restores it themselves, never on an agent's restore.
fn restore_trust(recorded: Option<PathBuf>, person: bool, cwd: &Path) -> Option<PathBuf> {
    recorded.or_else(|| {
        person
            .then(|| crate::worktree::common_dir(cwd).ok())
            .flatten()
    })
}

#[cfg(test)]
mod tests {
    use super::{owns_claude_hook, profile_has_transcript, restore_directory_gone, restore_trust};
    use senate_core::Locale;

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn silent_agy_needs_one_locked_conversation_owned_by_the_launch() {
        use super::{EventId, Launches, Paths, Pending, host, watch};
        use crate::kernel_process::{BoundProcess, inspect};

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let paths = Paths::new(home.join("senate"));
        let id = EventId::new();
        let dir = host::directory(&paths, &id);
        std::fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        let actor = BoundProcess::capture(inspect(pid).unwrap().identity).unwrap();
        std::fs::write(dir.join("actor"), serde_json::to_vec(&actor).unwrap()).unwrap();
        std::fs::write(dir.join("child-pid"), pid.to_string()).unwrap();
        let launches = Launches::default();
        let (named, rx) = watch::channel(None);
        launches.0.lock().unwrap().insert(
            id.clone(),
            Pending {
                session_id: None,
                published: watch::channel(false).0,
                codex_restore: false,
                unnamed: true,
                named,
            },
        );

        let presence = home.join(".gemini/antigravity-cli/presence");
        std::fs::create_dir_all(&presence).unwrap();
        let conversation = uuid::Uuid::new_v4();
        let file = std::fs::File::create(presence.join(format!("{conversation}.lock"))).unwrap();
        launches.identify_agy(&paths, &id, &home).await;
        assert!(rx.borrow().is_none(), "open without a lock");
        file.lock().unwrap();
        let other =
            std::fs::File::create(presence.join(format!("{}.lock", uuid::Uuid::new_v4()))).unwrap();
        other.lock().unwrap();
        launches.identify_agy(&paths, &id, &home).await;
        assert!(rx.borrow().is_none(), "ambiguous lock ownership");
        drop(other);
        launches.identify_agy(&paths, &id, &home).await;
        let key = format!("agy:{conversation}");
        assert_eq!(rx.borrow().as_ref(), Some(&key));
        assert!(launches.name_agy(&id, &key));
        assert!(!launches.name_agy(&id, "agy:other"));
        assert_eq!(launches.pending_host(&key), Some(id));
    }

    #[test]
    fn only_the_persons_restore_trusts_a_project_with_no_trust_on_record() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().canonicalize().unwrap().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(status.success());
        let common = crate::worktree::common_dir(&repo).unwrap();
        // The person restores it: the repository is trusted now.
        assert_eq!(restore_trust(None, true, &repo), Some(common.clone()));
        // An agent restores it: no trust is added for it.
        assert_eq!(restore_trust(None, false, &repo), None);
        // Trust on record is kept, whoever restores, wherever it runs now.
        let recorded = temp.path().join("elsewhere/.git");
        for person in [true, false] {
            assert_eq!(
                restore_trust(Some(recorded.clone()), person, &repo),
                Some(recorded.clone())
            );
        }
        // Not a repository: nothing to trust.
        let plain = temp.path().canonicalize().unwrap();
        assert_eq!(restore_trust(None, true, &plain), None);
    }

    /// It said only "cannot open project directory …: No such file or
    /// directory (os error 2)".
    #[test]
    fn restoring_into_a_removed_directory_says_what_happened_and_what_to_do() {
        let gone = std::path::Path::new("/repo/.worktree/app-links");
        let en = restore_directory_gone("reviewer", gone, Some("feat/app-links"), Locale::En);
        assert!(
            en.starts_with(
                "reviewer's project directory /repo/.worktree/app-links no longer exists"
            ),
            "{en}"
        );
        assert!(
            en.contains("`git worktree add /repo/.worktree/app-links feat/app-links`"),
            "{en}"
        );
        assert!(en.contains("`senate spawn`"), "{en}");
        let unknown = restore_directory_gone("reviewer", gone, None, Locale::Zh);
        assert!(
            unknown.contains("`git worktree add /repo/.worktree/app-links <branch>`"),
            "{unknown}"
        );
    }

    #[test]
    fn clear_from_the_tui_matches_but_a_nested_claude_does_not() {
        assert!(owns_claude_hook(10, Some(10), &[11, 10]));
        assert!(!owns_claude_hook(10, Some(12), &[12, 11, 10]));
        assert!(!owns_claude_hook(10, Some(10), &[12, 11]));
        assert!(!owns_claude_hook(10, None, &[10]));
    }

    #[test]
    fn a_saved_claude_id_is_found_across_project_directories() {
        let profile = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::new_v4();
        let root = profile.path().join("projects");
        let a = root.join("project-a");
        let b = root.join("project-b");
        assert!(!profile_has_transcript(&root, id).unwrap());
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(root.join("index.json"), "{}").unwrap();
        assert!(!profile_has_transcript(&root, id).unwrap());
        std::fs::write(a.join(format!("{id}.jsonl")), "{}\n").unwrap();
        assert!(!b.join(format!("{id}.jsonl")).exists());
        assert!(profile_has_transcript(&root, id).unwrap());
    }
}
