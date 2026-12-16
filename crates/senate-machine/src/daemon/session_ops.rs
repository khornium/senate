use chrono::{DateTime, Utc};
use futures::StreamExt;

use super::*;

/// Bound on the zero-token snapshot a stop takes before the terminal ends.
const STOP_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
/// The most stopped sessions whose rows' stored parts are kept, over every
/// Senate home in the process.
const MAX_STOPPED_ROWS: usize = 4096;

/// What a stopped hosted session's row was built from: while it is the
/// same, so is what the row read from the store. A session restarted,
/// seen again or written to, or its host's directory changed, is read
/// again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StoppedKey {
    host: EventId,
    incarnation: u64,
    last_seen: DateTime<Utc>,
    /// The host directory's modification time.
    meta: Option<std::time::SystemTime>,
    /// The transcript's.
    transcript: Option<DateTime<Utc>>,
}

impl StoppedKey {
    fn of(
        paths: &Paths,
        session: &Session,
        host: &EventId,
        transcript: Option<DateTime<Utc>>,
    ) -> Self {
        Self {
            host: host.clone(),
            incarnation: session.incarnation,
            last_seen: session.last_seen,
            meta: std::fs::metadata(crate::host::directory(paths, host))
                .and_then(|meta| meta.modified())
                .ok(),
            transcript,
        }
    }
}

/// The stored parts of stopped hosted sessions' rows, by Senate home and
/// session id: a busy machine lists its sessions several times a second,
/// and its stopped ones (most of them, on a machine used for long) are
/// not read from the store each time. A running session's row is always
/// built afresh.
#[derive(Default)]
pub(super) struct StoppedRows {
    homes: HashMap<PathBuf, HashMap<String, (StoppedKey, crate::ipc::HostedModel)>>,
}

impl StoppedRows {
    fn shared() -> &'static Mutex<Self> {
        static ROWS: std::sync::LazyLock<Mutex<StoppedRows>> =
            std::sync::LazyLock::new(Mutex::default);
        &ROWS
    }

    /// The model of stopped session `id` in `home` when its row was built
    /// from `key`, else what `read` says (kept for next time).
    fn model<E>(
        home: &Path,
        id: &str,
        key: StoppedKey,
        read: impl FnOnce() -> Result<crate::ipc::HostedModel, E>,
    ) -> Result<crate::ipc::HostedModel, E> {
        if let Some((kept, model)) = lock(Self::shared())
            .homes
            .get(home)
            .and_then(|rows| rows.get(id))
            && *kept == key
        {
            return Ok(model.clone());
        }
        let model = read()?;
        let mut rows = lock(Self::shared());
        if rows.homes.values().map(HashMap::len).sum::<usize>() >= MAX_STOPPED_ROWS {
            rows.homes.clear();
        }
        rows.homes
            .entry(home.to_path_buf())
            .or_default()
            .insert(id.to_owned(), (key, model.clone()));
        Ok(model)
    }

    /// Keep only the stopped sessions `home` listed now.
    fn retain(home: &Path, listed: &BTreeSet<String>) {
        if let Some(rows) = lock(Self::shared()).homes.get_mut(home) {
            rows.retain(|id, _| listed.contains(id));
        }
    }

    #[cfg(test)]
    fn kept(home: &Path, id: &str) -> Option<StoppedKey> {
        lock(Self::shared())
            .homes
            .get(home)?
            .get(id)
            .map(|(key, _)| key.clone())
    }
}

impl Shared {
    pub(super) fn on_hook_dropped(&self, report: HookDropReport) {
        // These are unverified diagnostic hints only. Keep session, seat,
        // binding and approval updates in the normal hook handlers.
        let should_log = lock(&self.hook_drops).record(&report, Instant::now(), chrono::Utc::now());
        if should_log {
            tracing::warn!(kind = ?report.kind, runtime_hint = ?report.runtime_hint,
                host_hint = ?report.host_id, parent_pid_hint = report.parent_pid, "hook stdin timed out");
        }
    }

    pub(super) fn on_host_hook_processed(&self, host: &EventId, began: Instant) {
        lock(&self.hook_drops).clear(host, began);
    }

    fn hook_drop_status(
        &self,
        sessions: &[Session],
        hosted: &BTreeMap<String, Option<String>>,
    ) -> Result<Option<HookDropStatus>, IpcError> {
        let drops = lock(&self.hook_drops);
        let Some((last_at, last)) = drops.last.clone() else {
            return Ok(None);
        };
        let count = drops.count;
        let active = drops.active_hosts(Instant::now());
        drop(drops);
        let mut hosted_last_at = BTreeMap::new();
        if !active.is_empty() {
            for session in sessions.iter().filter(|session| {
                session.runtime == Runtime::Claude && hosted.contains_key(&session.session_id)
            }) {
                if let Some(host) = self
                    .store
                    .session_host(&session.session_id)
                    .map_err(internal)?
                    && let Some(at) = active.get(&host)
                {
                    hosted_last_at.insert(session.session_id.clone(), *at);
                }
            }
        }
        Ok(Some(HookDropStatus {
            count,
            last_at,
            last,
            hosted_last_at,
        }))
    }

    /// `senate session list`: each hosted session on record, with its host's
    /// state now, and each host running with no session.
    pub(super) async fn on_sessions(
        &self,
        include_transcript: bool,
    ) -> Result<crate::ipc::SessionsReply, IpcError> {
        // An alias is the Senate's to say; one that does not answer in time
        // leaves each session under its senator's own name.
        let aliases = self.session_aliases().await;
        self.session_rows(include_transcript, aliases).await
    }

    pub(super) async fn session_rows(
        &self,
        include_transcript: bool,
        aliases: Option<senate_core::alias::KnownAliases>,
    ) -> Result<crate::ipc::SessionsReply, IpcError> {
        use crate::ipc::{HostState, LocalSessionRow, SessionRow, SessionsReply};
        let paths = Paths::new(&self.home);
        let chairs: BTreeMap<_, _> = self.known_chairs().into_iter().collect();
        let mut rows = Vec::new();
        let mut known = BTreeSet::new();
        let pauses = self.active_paused().await?;
        let sleeping: BTreeMap<_, _> = pauses
            .iter()
            .filter_map(|p| Some((p.sleep_session.clone()?, p.phase?)))
            .collect();
        let paused: BTreeSet<SenatorName> = pauses
            .into_iter()
            .filter(|p| p.phase.is_none())
            .map(|p| p.agent)
            .collect();
        let mut hosted = self.store.hosted_sessions().map_err(internal)?;
        hosted.retain(|(_, host_id)| known.insert(host_id.clone()));
        let mut local = Vec::new();
        for session in self.store.live_sessions().map_err(internal)? {
            if !self.hosts.unpublished(&session.session_id)
                && self
                    .store
                    .session_host(&session.session_id)
                    .map_err(internal)?
                    .is_none()
            {
                local.push(session);
            }
        }
        let mut transcripts = if include_transcript {
            self.sidebar_transcripts(hosted.iter().map(|(session, _)| session).chain(&local))
                .await
        } else {
            HashMap::new()
        };
        let needs_person = self
            .human_attention(hosted.iter().map(|(s, _)| s).chain(&local))
            .await;
        let mut prompts = self.hosted_prompts();
        let standings = self.standings();
        let mut stopped = BTreeSet::new();
        for (session, host_id) in hosted {
            let facts = crate::host::facts(&paths, &host_id).map_err(IpcError::internal)?;
            let mut host_health = facts
                .running
                .then(|| crate::host::health(&paths, &host_id))
                .flatten();
            if host_health
                .as_ref()
                .is_some_and(|health| health.daemon_unverified && !health.outdated)
            {
                crate::host::control::refresh_daemon_identity(&paths, &host_id).await;
                host_health = crate::host::health(&paths, &host_id);
            }
            let prompt = prompts.remove(&host_id);
            let committee = session.committee().cloned();
            let alias = committee
                .as_ref()
                .and_then(|c| aliases.as_ref()?.alias_of(c, &session.agent).cloned());
            let transcript = transcripts.remove(&session.session_id);
            let transcript_at = transcript.as_ref().and_then(|t| t.modified);
            let (last_activity, title) =
                session_timeline::sidebar_metadata(&session, facts.started_at, transcript);
            let prompt_at = prompt
                .as_ref()
                .map(|p| p.since.timestamp_millis())
                .into_iter()
                .chain(needs_person.get(&session.session_id).copied())
                .min();
            let (evidence, attention_tier, attention_since, model) = if facts.running {
                let (evidence, tier, since) =
                    self.session_attention(&session, prompt_at, Some(&facts))?;
                let model = self
                    .store
                    .hosted_model(&session.session_id)
                    .map_err(internal)?;
                (evidence, tier, since, model)
            } else {
                // A stopped host's session is inactive whatever its record
                // says ([`evidence::fold`]): nothing to read for that, and
                // its model is read again only when its row's sources
                // changed.
                stopped.insert(session.session_id.clone());
                let key = StoppedKey::of(&paths, &session, &host_id, transcript_at);
                let model = StoppedRows::model(&self.home, &session.session_id, key, || {
                    self.store.hosted_model(&session.session_id)
                })
                .map_err(internal)?;
                (
                    evidence::Evidence::Inactive,
                    crate::ipc::AttentionTier::Inactive,
                    None,
                    model,
                )
            };
            rows.push(SessionRow {
                hibernation: sleeping.get(&session.session_id).copied(),
                attention_tier,
                attention_since,
                host_health: host_health.map(Box::new),
                codex_scope_advisory: facts.running
                    && session.runtime == Runtime::Codex
                    && self
                        .store
                        .codex_backend(&session.session_id)
                        .map_err(internal)?
                        .is_none(),
                tty: crate::host::socket(&paths, &host_id),
                host_id,
                session_id: session.session_id.clone(),
                primary: session.agent.clone(),
                shown_name: Some(senate_core::alias::display_name(
                    aliases.as_ref(),
                    committee.as_ref(),
                    &session.agent,
                )),
                alias,
                chair: committee.as_ref().and_then(|c| chairs.get(c)) == Some(&session.agent),
                committee,
                runtime: session.runtime,
                model,
                dir: session.cwd.clone(),
                branch: session.branch.clone(),
                working: matches!(evidence, evidence::Evidence::Working(_)),
                last_activity,
                title,
                state: if facts.running {
                    HostState::Running
                } else {
                    HostState::Stopped
                },
                started_at: facts.started_at,
                spawned_at: Some(session.started_at),
                attached: facts.attached,
                typed_secs_ago: facts.typed_secs_ago,
                viewer_tty: facts.viewer_tty,
                delivery: self.session_delivery(evidence, standings.get(&session.session_id)),
                prompt,
                paused: !facts.running && paused.contains(&session.agent),
                machine: None,
            });
        }
        StoppedRows::retain(&self.home, &stopped);
        rows.sort_by(|a, b| {
            b.is_running()
                .cmp(&a.is_running())
                .then_with(|| a.label().cmp(&b.label()))
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        let orphans = crate::host::running_ids(&paths)
            .map_err(IpcError::internal)?
            .into_iter()
            // A scratch terminal has no session by design: `senate terminal
            // list` shows those.
            .filter(|id| {
                !known.contains(id)
                    && !self.hosts.launching(id)
                    && !crate::host::scratch::is_scratch(&paths, id)
            })
            .collect();
        let mut local_rows = Vec::new();
        for session in local {
            let committee = session.committee().cloned();
            let alias = committee
                .as_ref()
                .and_then(|c| aliases.as_ref()?.alias_of(c, &session.agent).cloned());
            let (last_activity, title) = session_timeline::sidebar_metadata(
                &session,
                None,
                transcripts.remove(&session.session_id),
            );
            let (evidence, attention_tier, attention_since) = self.session_attention(
                &session,
                needs_person.get(&session.session_id).copied(),
                None,
            )?;
            let working = matches!(evidence, evidence::Evidence::Working(_));
            local_rows.push(LocalSessionRow {
                attention_tier,
                attention_since,
                delivery: self.session_delivery(evidence, standings.get(&session.session_id)),
                session_id: session.session_id,
                shown_name: Some(senate_core::alias::display_name(
                    aliases.as_ref(),
                    committee.as_ref(),
                    &session.agent,
                )),
                alias,
                chair: committee.as_ref().and_then(|c| chairs.get(c)) == Some(&session.agent),
                committee,
                primary: session.agent,
                runtime: session.runtime,
                dir: session.cwd,
                branch: session.branch,
                working,
                started_at: Some(session.started_at),
                last_activity,
                title,
                machine: None,
            });
        }
        local_rows.sort_by(|a, b| {
            b.last_activity
                .cmp(&a.last_activity)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        Ok(SessionsReply {
            rows,
            local_rows,
            orphans,
            a2a_secretaries: self.a2a_secretary_rows(),
            private_committees: self
                .private_committees()
                .into_iter()
                .map(|c| c.committee)
                .collect(),
        })
    }

    /// Locally recorded paused sessions that have not been unseated on the
    /// server. Any paused row whose seat the server reports as unseated is
    /// pruned from local state so it stops showing as active/paused across
    /// CLI, TUI, GUI and compute-node session sync. Offline or timed-out
    /// checks leave the pause intact.
    pub(super) async fn active_paused(&self) -> Result<Vec<crate::state::Paused>, IpcError> {
        let all = self.store.all_paused().map_err(internal)?;
        if all.is_empty() {
            return Ok(all);
        }
        let checks: Vec<(crate::state::Paused, bool)> = futures::stream::iter(all)
            .map(|pause| async move {
                let unseated = tokio::time::timeout(
                    Duration::from_secs(2),
                    self.api
                        .committee_seat_status(&pause.committee, &pause.agent),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .is_some_and(|status| status.unseated);
                (pause, unseated)
            })
            .buffered(8)
            .collect()
            .await;
        let mut active = Vec::with_capacity(checks.len());
        let mut pruned = false;
        for (pause, unseated) in checks {
            if unseated {
                match self.store.clear_paused_on(&pause.agent, &pause.committee) {
                    Ok(removed) => pruned |= removed,
                    Err(error) => {
                        tracing::warn!(
                            senator = %pause.agent,
                            committee = %pause.committee,
                            %error,
                            "clearing unseated paused session"
                        );
                    }
                }
            } else {
                active.push(pause);
            }
        }
        if pruned {
            self.publish(WatchEvent::Sessions);
        }
        Ok(active)
    }

    /// `senate senator seat|unseat`, and each seat a cleanup removes: the
    /// server's seat change, then what follows from it here.
    pub(super) async fn set_committee_seat(
        &self,
        committee: &CommitteeId,
        request: &api::SetCommitteeSeat,
    ) -> Result<api::CommitteeSeatInfo, IpcError> {
        let info = self
            .api
            .set_committee_seat(committee, request)
            .await
            .map_err(server_error)?;
        // A seat's aliases go and come with it.
        self.forget_aliases();
        if info.action == senate_core::CommitteeSeatAction::Unseat {
            match self.store.clear_paused_on(&info.senator, committee) {
                Ok(true) => self.publish(WatchEvent::Sessions),
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(
                        senator = %info.senator,
                        %committee,
                        %error,
                        "clearing paused state after unseat"
                    );
                }
            }
        }
        self.seed_chair(committee).await;
        // A seat given back: a stream the server refused for want of it
        // connects now, not at its slow retry.
        for ((_, on), worker) in lock(&self.streams).iter() {
            if on == committee {
                worker.retry_now();
            }
        }
        Ok(info)
    }

    /// `senate session prune`: stop each orphaned host, then remove the
    /// directories of hosts that have ended. A launch still starting is
    /// neither.
    pub(super) async fn on_prune_hosts(&self) -> Result<crate::ipc::PruneReply, IpcError> {
        let paths = Paths::new(&self.home);
        let orphans = self.on_sessions(false).await?.orphans;
        for id in &orphans {
            crate::host::terminate(&paths, id, Duration::from_secs(5))
                .await
                .map_err(IpcError::internal)?;
        }
        let removed = crate::host::remove_ended(&paths, |id| self.hosts.launching(id))
            .map_err(IpcError::internal)?;
        Ok(crate::ipc::PruneReply {
            stopped: orphans,
            removed,
        })
    }

    pub(super) fn on_status(&self) -> Result<StatusReply, IpcError> {
        let mut sessions = self.store.sessions().map_err(internal)?;
        sessions.retain(|session| !self.hosts.unpublished(&session.session_id));
        let cursors: BTreeMap<Seat, _> = self
            .store
            .cursors()
            .map_err(internal)?
            .into_iter()
            .map(|(a, c, row)| ((a, c), row))
            .collect();
        let streams = lock(&self.streams);
        let mut seats: BTreeSet<Seat> = streams.keys().cloned().collect();
        seats.extend(cursors.keys().cloned());
        let committees = seats
            .into_iter()
            .map(|(agent, committee)| {
                let seat = (agent, committee);
                let cursor = cursors.get(&seat);
                let (agent, committee) = seat.clone();
                CommitteeStatus {
                    delivered: cursor.map_or(Seq::ZERO, |c| c.delivered),
                    reported: cursor.map_or(Seq::ZERO, |c| c.reported),
                    stream: streams.get(&seat).map(CommitteeWorker::state),
                    configured: self.config.committees.contains(&committee),
                    sessions: sessions
                        .iter()
                        .filter(|s| {
                            s.is_live() && s.agent == agent && s.committee() == Some(&committee)
                        })
                        .count(),
                    duty: lock(&self.duties)
                        .get(&(committee.clone(), agent.clone()))
                        .cloned(),
                    agent,
                    committee,
                }
            })
            .collect();
        let host_status = crate::host::status(&Paths::new(&self.home), &self.store, &sessions)
            .map_err(internal)?;
        let dropped_hooks = self.hook_drop_status(&sessions, &host_status.hosted)?;
        let shared_codex = sessions.iter().any(|session| {
            session.runtime == Runtime::Codex
                && host_status.hosted.contains_key(&session.session_id)
                && !matches!(self.store.codex_backend(&session.session_id), Ok(Some(_)))
        });
        let mut guard_parts = Vec::new();
        if let Some(notice) = crate::app_confirmation::security_status(&Paths::new(&self.home)).1 {
            guard_parts.push(notice);
        } else if let Some(notice) = approval_guard::advisory_notice(self.locale) {
            guard_parts.push(notice.to_owned());
        } else if shared_codex {
            guard_parts.push(
                self.locale
                    .pick(
                        "共享 Codex app-server 的托管会话仅受提示性守卫保护。",
                        "Hosted Codex sessions on the shared app-server have advisory process protection.",
                    )
                    .to_owned(),
            );
        }
        if let Some(notice) =
            approval_guard::user_presence_auth_notice(self.locale, self.config.user_presence_auth())
        {
            guard_parts.push(notice.to_owned());
        }
        let person_guard_advisory = (!guard_parts.is_empty()).then(|| guard_parts.join(" "));
        let pauses = self.store.all_paused().map_err(internal)?;
        let mut delivery: BTreeMap<_, _> = self
            .standings()
            .into_iter()
            .map(|(session, standing)| {
                (
                    session,
                    crate::ipc::SessionDelivery {
                        activity: None,
                        waiting: standing.waiting,
                        waiting_since: standing.since,
                        stuck: standing.stuck,
                    },
                )
            })
            .collect();
        if pauses.iter().any(|p| p.phase.is_some()) {
            let paths = Paths::new(&self.home);
            for s in &sessions {
                if host_status.hosted.contains_key(&s.session_id)
                    && let Some(host) = self.store.session_host(&s.session_id).map_err(internal)?
                    && let Ok(facts) = crate::host::facts(&paths, &host)
                {
                    delivery.entry(s.session_id.clone()).or_default().activity =
                        self.session_attention(s, None, Some(&facts))?.0.activity();
                }
            }
        }
        Ok(StatusReply {
            self_built: crate::app_confirmation::SELF_BUILT,
            unsafe_allow_mixed_app: crate::app_confirmation::unsafe_mixed_app(),
            managed_senators: self
                .managed_health
                .snapshot()
                .into_iter()
                .chain(lock(&self.server_managed).iter().cloned())
                .collect(),
            managed_worktrees: self.store.managed_worktrees().map_err(internal)?,
            descriptors: Some(crate::fd::snapshot()),
            person_guard_advisory,
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            person: self.config.person.clone(),
            senate: self.senate_path(),
            people: self.people(),
            locale: self.locale,
            server_url: self.api.base_url().to_string(),
            committees,
            private_committees: self.private_committees(),
            hosted: host_status.hosted,
            hosted_unbound: host_status.unbound,
            hosted_viewer_unavailable: host_status.viewer_unavailable,
            hosted_codex_unavailable: host_status.codex_unavailable,
            delivery,
            host_health: host_status.health,
            dropped_hooks,
            sessions,
            hibernation: pauses
                .iter()
                .filter_map(|p| Some((p.sleep_session.clone()?, p.phase?)))
                .collect(),
            paused: pauses.into_iter().map(|p| p.agent).collect(),
            auto_resume: self.store.auto_resumes().map_err(internal)?,
            queue: self.store.counts().map_err(internal)?,
            speaker: self.speaker_seat(),
            roles: Some(self.roles_now()),
            unsafe_ignore_execution_auth: self.unsafe_ignore_execution_auth(),
            node: None,
        })
    }

    /// Whether Senate serves the session a hook reports. Optional global
    /// hooks also fire in bare terminals. Senate serves hosted sessions and those on
    /// record (an explicit `join` puts one there). Any other is served only
    /// under `[hooks] auto_register_unmanaged`.
    pub(super) fn serves_hook(&self, report: &HookReport) -> Result<bool, IpcError> {
        if self.config.hooks.auto_register_unmanaged
            // `senate acp` is Senate's own adapter: running it is the request.
            || report.runtime == Runtime::Acp
            || self
                .store
                .session(&report.session_id)
                .map_err(internal)?
                .is_some()
            // A hosted launch that has not published its session yet.
            || self.hosts.pending_host(&report.session_id).is_some()
            // A new hosted agy, which this hook is about to name.
            || (report.runtime == Runtime::Agy
                && report
                    .host
                    .as_ref()
                    .is_some_and(|host| self.hosts.launching(host)))
        {
            return Ok(true);
        }
        // A hosted TUI that changed its conversation (`/clear`, a resume)
        // reports a native ID not on record yet.
        Ok(matches!(report.runtime, Runtime::Claude | Runtime::Agy)
            && !self
                .hosted_hook_reports(&Paths::new(&self.home), report)?
                .is_empty())
    }

    /// The hook an unserved session last sent, for the `join` that
    /// registers it.
    pub(super) fn take_unmanaged_hook(
        &self,
        selector: &SessionSelector,
    ) -> Option<(HookReport, bool)> {
        lock(&self.unmanaged_hooks)
            .take(selector)
            .map(|hook| (hook.report, hook.native))
    }

    pub(super) fn keep_unmanaged_hook(&self, report: HookReport, native: bool) {
        lock(&self.unmanaged_hooks).remember(report, native);
    }

    /// A hook from a session's runtime. `None` for a session Senate does not
    /// serve ([`Self::serves_hook`]): nothing is recorded, joined or handed
    /// over, and the hook prints nothing.
    pub(super) async fn on_hook(
        &self,
        report: HookReport,
        native: bool,
    ) -> Result<Option<HookReply>, IpcError> {
        if !self.serves_hook(&report)? {
            self.keep_unmanaged_hook(report, native);
            return Ok(None);
        }
        self.register_hook(report, native, true).await.map(Some)
    }

    /// Native hooks bring their session ID. Older local bridge clients report
    /// a fixed senator selected by their harness, file or environment.
    ///
    /// Without `hand_over` the session is registered and nothing more: a
    /// `join` replaying an unserved session's hook has no hook output to
    /// carry a brief or queued messages in.
    pub(super) async fn register_hook(
        &self,
        mut report: HookReport,
        native: bool,
        hand_over: bool,
    ) -> Result<HookReply, IpcError> {
        let began = Instant::now();
        lock(&self.unmanaged_hooks).forget(&report.session_id);
        if report.runtime.native_id(&report.session_id).is_none()
            || (matches!(report.runtime, Runtime::Agy | Runtime::Acp) && !native)
        {
            return Err(IpcError::bad_request(
                "invalid session key for this runtime",
            ));
        }
        if !self.hook_allowed_while_sleeping(&report.session_id)? {
            return Err(IpcError::bad_request(self.locale.pick(
                "此托管会话已休眠；请先通过 Senate 唤醒。",
                "this hosted session is hibernated; wake it through Senate first",
            )));
        }
        let inferred = session::infer_committee(
            report.branch.as_deref(),
            report.committee_file.as_deref(),
            self.convention.as_ref(),
        );
        let (hint, source) = agent::choose(
            &self.config.agents,
            report.runtime,
            agent::Pins {
                env: report.agent_env.as_deref(),
                file: report.agent_file.as_deref(),
            },
        );
        let (agent, agent_source) = if native {
            (
                agent::session_name(report.runtime, &report.session_id),
                AgentSource::Session,
            )
        } else {
            (hint.clone(), source)
        };
        let people = self.people();
        if [&hint, &agent]
            .into_iter()
            .any(|name| name == &self.config.person || people.is_person(name))
        {
            return Err(IpcError::bad_request(
                "a session cannot register under a person's senator name",
            ));
        }
        let mut upsert = SessionUpsert {
            session_id: report.session_id.clone(),
            cwd: report.cwd.clone(),
            git_root: report.git_root.clone(),
            branch: report.branch.clone(),
            inferred_committee: inferred,
            socket: report.socket.clone(),
            token: report.token.take(),
            claude_pid: report.claude_pid,
            transcript_path: report.transcript_path.clone(),
            ancestor_pids: if report.claude_pid.is_none() {
                report.ancestor_pids.clone()
            } else {
                Vec::new()
            },
            runtime: report.runtime,
            agent,
            agent_source,
        };
        // An Antigravity /swarm worker runs inside an ephemeral worktree under
        // `.gemini/antigravity-cli/worktrees/<conversation-id>/...` and can
        // fire hooks carrying the parent conversation's session_id. Preserve
        // the session's real project directory so later restore does not break
        // after the swarm removes its worktree.
        if report.runtime == Runtime::Agy
            && is_ephemeral_agy_worktree(&upsert.cwd)
            && let Some(existing) = self.store.session(&report.session_id).map_err(internal)?
            && !is_ephemeral_agy_worktree(&existing.cwd)
        {
            upsert.cwd = existing.cwd;
            upsert.git_root = existing.git_root;
        }
        // A new hosted agy's first hook names its conversation, once the
        // host's own TUI is among the hook's ancestors.
        if native
            && report.runtime == Runtime::Agy
            && let Some(host_id) = &report.host
            && crate::host::child_pid(&Paths::new(&self.home), host_id)
                .is_some_and(|pid| report.ancestor_pids.contains(&pid))
        {
            self.hosts.name_agy(host_id, &report.session_id);
        }
        if let Some(mut publication) = self.hosts.hook_gate(&report.session_id) {
            publication
                .wait_for(|published| *published)
                .await
                .map_err(|_| IpcError::bad_request("the hosted launch was rolled back"))?;
        }
        let (_binding, switched) =
            if native && matches!(report.runtime, Runtime::Claude | Runtime::Agy) {
                self.bind_hosted_hook(&report, &mut upsert).await?
            } else {
                (self.session_bindings.read().await, None)
            };
        if !self.hook_allowed_while_sleeping(&report.session_id)? {
            return Err(IpcError::bad_request(self.locale.pick(
                "此托管会话已休眠；请先通过 Senate 唤醒。",
                "this hosted session is hibernated; wake it through Senate first",
            )));
        }
        let mut host = if native {
            self.store
                .session_host(&report.session_id)
                .map_err(internal)?
        } else {
            None
        };
        if let Some(id) = &host
            && !crate::host::running(&Paths::new(&self.home), id).map_err(IpcError::internal)?
            && !self.store.sleeping_host(id).map_err(internal)?
        {
            self.store
                .clear_session_host(&report.session_id, id)
                .map_err(internal)?;
            host = None;
        }
        let before = self.store.session(&report.session_id).map_err(internal)?;
        if native && matches!(report.runtime, Runtime::Claude | Runtime::Agy) {
            match self
                .store
                .hosted_native_retired(&report.session_id)
                .map_err(internal)?
            {
                Some(true) => {
                    return Err(IpcError::bad_request(
                        "this native ID was retired by a hosted seat; restore the seat's current session",
                    ));
                }
                Some(false) => {
                    let previous = before.as_ref().ok_or_else(|| {
                        IpcError::internal("the hosted seat has no session record")
                    })?;
                    upsert.agent = previous.agent.clone();
                }
                None => {}
            }
        }
        let bootstrap = self.agy_hook(&report, host.as_ref())?;
        // The seed skips repository discovery. Preserve the project facts
        // established at launch, including on a delayed or duplicate seed.
        if bootstrap.is_some()
            && report.source.as_deref() == Some(crate::hook::AGY_BOOTSTRAP_INPUT)
            && let Some(existing) = &before
        {
            upsert.cwd = existing.cwd.clone();
            upsert.git_root = existing.git_root.clone();
            upsert.branch = existing.branch.clone();
            upsert.inferred_committee = existing
                .inferred_committee
                .clone()
                .zip(existing.committee_source);
        }
        let changed_host_context = switched.is_some();
        let (session, context_event) = match switched {
            Some(session) => (session, HookEvent::SessionStart),
            None => (
                self.store.upsert_session(&upsert).map_err(internal)?,
                report.event,
            ),
        };
        if context_event == HookEvent::SessionStart {
            // An MCP server spawned before SessionStart may have listed tools
            // before this session's pid/agent was recorded; wake follow_roles
            // so role-aware displays can refresh their view.
            self.publish(WatchEvent::Roles);
        }
        // Bootstrap only establishes identity. No delivery, reminders,
        // approval settlement or business-turn observations until real input.
        let (context_event, first_turn) = match bootstrap {
            Some(
                ipc::AgyBootstrap::Hold
                | ipc::AgyBootstrap::Terminate
                | ipc::AgyBootstrap::TerminateWake
                | ipc::AgyBootstrap::Warming,
            ) => {
                let note = if bootstrap == Some(ipc::AgyBootstrap::Warming)
                    && let Some(committee) = session.committee()
                    && !self.hook_items(&session, committee)?.is_empty()
                {
                    Some(self.locale.pick("Senate 工具正在初始化，待处理消息将在下一轮送达。", "Senate tools are initializing. Queued messages will arrive next turn.").to_owned())
                } else {
                    None
                };
                return Ok(HookReply {
                    agy_bootstrap: bootstrap,
                    session,
                    context: note,
                    delivered: 0,
                });
            }
            Some(ipc::AgyBootstrap::FirstTurn) => (HookEvent::SessionStart, true),
            None => (context_event, false),
        };
        if report.event == HookEvent::UserPromptSubmit {
            self.checks.alive(&report.session_id);
        }
        if before.as_ref().is_some_and(|b| b.agent != session.agent) {
            let released = self
                .store
                .release_held_for_others(&session.session_id, &session.agent)
                .map_err(internal)?;
            tracing::info!(
                session = %session.session_id,
                agent = %session.agent,
                released,
                "the session speaks as another agent now"
            );
        }
        // The branch changed under the session and took its committee
        // with it (an explicit join is not disturbed): tell it at this hook.
        if before.as_ref().is_some_and(|b| {
            b.branch != session.branch && b.inferred_committee != session.inferred_committee
        }) && session.joined_committee.is_none()
        {
            lock(&self.rebinds).insert(
                session.session_id.clone(),
                (session.branch.clone(), session.inferred_committee.clone()),
            );
        }
        match report.event {
            HookEvent::UserPromptSubmit if session.runtime != Runtime::Acp => {
                self.store
                    .observe_hook(
                        &session,
                        Hook::Working,
                        chrono::Utc::now().timestamp_millis(),
                    )
                    .map_err(internal)?;
                lock(&self.working_sessions).insert(session.session_id.clone(), began);
            }
            HookEvent::SessionStart if report.source.as_deref() != Some("compact") => {
                self.store
                    .observe_hook(&session, Hook::Ready, chrono::Utc::now().timestamp_millis())
                    .map_err(internal)?;
                self.no_longer_working(&session.session_id);
            }
            _ => {}
        }
        self.publish(WatchEvent::Sessions);
        let was = before.map(|b| (b.agent.clone(), b.committee().cloned(), b.state));
        let now = (
            session.agent.clone(),
            session.committee().cloned(),
            SessionState::Live,
        );
        if was != Some(now) || changed_host_context {
            self.committees_changed.notify_one();
        }
        if !hand_over {
            return Ok(HookReply {
                agy_bootstrap: None,
                session,
                context: None,
                delivered: 0,
            });
        }

        let (brief, chair, owed) = match (context_event, session.committee()) {
            (HookEvent::SessionStart, Some(committee)) => tokio::join!(
                self.hook_brief(committee),
                self.hook_chair(committee, &session.agent),
                self.hook_owed(committee, &session.agent),
            ),
            _ => (None, None, None),
        };
        let reminder = self
            .secretary_hook_reminder(&session)
            .await
            .map(|reminder| {
                let text = secretary_work::reminder_text(self.locale, &reminder);
                (reminder, text)
            });
        let owed = owed.map(|text| {
            let room = text.chars().count() + 2;
            (text, room)
        });
        let reserved = reminder
            .as_ref()
            .map_or(0, |(_, text)| text.chars().count() + 2)
            + owed.as_ref().map_or(0, |(_, room)| *room);
        self.refresh_display_aliases().await;
        let (mut context, delivered) = self
            .hook_context(
                &session,
                context_event,
                first_turn,
                brief.as_ref(),
                chair.as_ref(),
                reserved,
            )
            .await?;
        if let Some((owed, _)) = owed {
            context = Some(match context {
                Some(text) => format!("{text}\n\n{owed}"),
                None => owed,
            });
        }
        if native
            && !changed_host_context
            && (source != AgentSource::Harness || hint.as_str() != report.runtime.as_str())
        {
            let alias = tokio::time::timeout(
                Duration::from_millis(600),
                self.api
                    .set_alias(&session.agent, &hint, session.committee(), true),
            )
            .await;
            if matches!(alias, Ok(Ok(_))) {
                self.forget_aliases();
            }
            let note = match alias {
                Ok(Ok(name)) if report.event == HookEvent::SessionStart => {
                    Some(match self.locale {
                        Locale::En => format!(
                            "Your senator alias is {}.",
                            Address::senator(&name).in_text()
                        ),
                        Locale::Zh => format!(
                            "你的 senator 别名是 {}。",
                            Address::senator(&name).in_text()
                        ),
                    })
                }
                Ok(Ok(_)) => None,
                failure => {
                    let reason = match failure {
                        Ok(Err(e)) => e.to_string(),
                        _ => self.locale.pick("服务器超时", "server timeout").into(),
                    };
                    Some(match self.locale {
                        Locale::En => format!(
                            "Could not register alias [{hint}] for {}: {reason}",
                            Address::senator(&session.agent).in_text()
                        ),
                        Locale::Zh => format!(
                            "无法为 {} 注册别名 [{hint}]：{reason}",
                            Address::senator(&session.agent).in_text()
                        ),
                    })
                }
            };
            if let Some(note) = note {
                context = Some(match context {
                    Some(text) => format!("{text}\n\n{note}"),
                    None => note,
                });
            }
        }
        // The worktree's branch changed under this session since it last
        // spoke: say what it is bound to now.
        let rebound = lock(&self.rebinds).remove(&session.session_id);
        let mut context = match rebound {
            Some((branch, committee)) if session.joined_committee.is_none() => {
                let note = rebind_note(self.locale, branch.as_deref(), committee.as_ref());
                Some(match context {
                    Some(text) => format!("{note}\n\n{text}"),
                    None => note,
                })
            }
            _ => context,
        };
        if let Some((reminder, text)) = reminder
            && context.as_ref().map_or(0, |body| body.chars().count()) + reserved
                <= HOOK_CONTEXT_MAX
        {
            let ack = tokio::time::timeout(
                secretary_work::HOOK_REMINDER_TIMEOUT,
                self.api.ack_secretary_reminder(&reminder),
            )
            .await;
            if !matches!(ack, Ok(Err(error)) if error.status() == Some(403)) {
                context = Some(match context {
                    Some(body) => format!("{body}\n\n{text}"),
                    None => text,
                });
            }
        }
        // The user is active in the session: a held backlog may try its
        // inbox again right away.
        self.note_delivered(&session.session_id);
        self.work.notify_one();
        if session.runtime == Runtime::Claude
            && let Some(id) = &host
        {
            self.on_host_hook_processed(id, began);
        }
        Ok(HookReply {
            agy_bootstrap: bootstrap,
            session,
            context,
            delivered,
        })
    }

    /// The committee's brief for a starting session, or `None` when
    /// `brief_chars` is 0 or the server does not give it in time. A session
    /// start never fails for want of it.
    async fn hook_brief(&self, committee: &CommitteeId) -> Option<Brief> {
        if self.config.brief_chars == 0 {
            return None;
        }
        match tokio::time::timeout(HOOK_COMMITTEE_TIMEOUT, self.api.brief(committee)).await {
            Ok(Ok(brief)) => Some(brief),
            Ok(Err(e)) => {
                tracing::warn!(%committee, "session start without the brief: {e}");
                None
            }
            Err(_) => {
                tracing::warn!(%committee, "session start without the brief: the server was slow");
                None
            }
        }
    }

    /// What a starting session is told of the threads that wait on its
    /// agent ([`owed_line`]), or `None` with none or when the server does
    /// not say in time. A session restored after a stop has no memory of
    /// what it was asked meanwhile, or of what it had left unfinished.
    async fn hook_owed(&self, committee: &CommitteeId, agent: &SenatorName) -> Option<String> {
        let threads =
            tokio::time::timeout(HOOK_COMMITTEE_TIMEOUT, self.api.threads(committee, None))
                .await
                .ok()?
                .ok()?
                .threads;
        let chair = self.chair_of(committee);
        let agents = std::slice::from_ref(agent);
        let mut roots: Vec<Seq> = threads
            .iter()
            .filter(|t| {
                (t.is_for(agent) && t.waits() == Some(senate_core::WaitsOn::Agents))
                    || super::query_ops::awaits_acceptance_of(t, agents, chair.as_ref())
            })
            .map(|t| t.root)
            .collect();
        roots.sort();
        owed_line(committee, &roots, self.locale)
    }

    /// Report the starting session's presence before reading the chair.
    /// The first agent to take a seat may become chair on that contact.
    async fn hook_chair(
        &self,
        committee: &CommitteeId,
        agent: &SenatorName,
    ) -> Option<SenatorName> {
        tokio::time::timeout(HOOK_COMMITTEE_TIMEOUT, async {
            self.heartbeat(agent, committee).await;
            self.current_chair(committee).await
        })
        .await
        .unwrap_or_else(|_| self.chair_of(committee))
    }

    /// Hand the session what is waiting for it: at SessionStart the
    /// orientation line and the `brief`, then items held for its hooks and
    /// pending items of its committee that routing gives to it.
    ///
    /// A Codex session gets no items here: Codex answers the user's prompt
    /// and leaves hook context unanswered, so a question handed over that
    /// way is never answered. Its backlog stays queued, and the delivery
    /// pass the hook wakes pushes it through the app-server as a turn of
    /// its own (a steer while the user's turn runs), like any live push.
    ///
    /// Nor does a hosted session at SessionStart (a spawn, or `senate
    /// restore` resuming it): nobody types in its terminal, so what the
    /// hook hands over sits in an idle conversation until something new
    /// arrives. Its backlog is pushed into its inbox instead, which starts
    /// a turn; the delivery pass this hook wakes does it.
    /// What waits for `session`'s next hook. Claude Code and agy take it in
    /// the hook's reply; Codex is pushed through its app-server instead.
    fn hook_items(
        &self,
        session: &Session,
        committee: &CommitteeId,
    ) -> Result<Vec<QueueItem>, IpcError> {
        if !matches!(session.runtime, Runtime::Claude | Runtime::Agy) {
            return Ok(Vec::new());
        }
        let sid = session.session_id.as_str();
        let agent = &session.agent;
        let mut items = self.store.queued_for(sid).map_err(internal)?;
        let live = self.checked_live_sessions().map_err(internal)?;
        let cands = routing::candidates(&live, agent, committee);
        for item in self.store.pending_for(agent, committee).map_err(internal)? {
            if let Route::To(s) = self.route(&item, &cands).map_err(internal)?
                && s.session_id == sid
            {
                items.push(item);
            }
        }
        items.retain(|item| self.can_deliver_conference_item(item));
        items.sort_by_key(QueueItem::key);
        items.dedup_by_key(|i| i.key());
        Ok(items)
    }

    /// How many messages wait for `session_id`'s next hook.
    pub(super) async fn on_waiting(
        &self,
        session_id: &str,
    ) -> Result<crate::ipc::WaitingReply, IpcError> {
        let stopped_at = chrono::Utc::now().timestamp_millis();
        let turn = lock(&self.working_sessions).get(session_id).copied();
        let session = self.store.session(session_id).map_err(internal)?;
        if let Some(session) = &session
            && self.agy_stop(session)?
        {
            return Ok(ipc::WaitingReply {
                waiting: 0,
                unanswered: Vec::new(),
            });
        }
        // Asked by the Stop hook: the turn ended, so no dialog waits.
        if let Err(error) = self.on_claude_turn_end(session_id).await {
            tracing::warn!(%error, session_id, "settling hosted approvals at turn end");
        }
        let mut waiting = 0;
        let mut unanswered = Vec::new();
        if let Some(session) = &session
            && session.is_live()
            && let Some(committee) = session.committee()
        {
            if session.runtime == Runtime::Agy {
                waiting = self.hook_items(session, committee)?.len();
            }
            if waiting == 0
                && self
                    .store
                    .session_host(session_id)
                    .map_err(internal)?
                    .is_some()
            {
                let mut checked = Vec::new();
                for item in self
                    .store
                    .delivered_relays(session_id, committee, true)
                    .map_err(internal)?
                {
                    let root = item.event;
                    let (_, events) = self.thread_events(committee, root.clone()).await?;
                    let handled = events.iter().any(|e| relay_handled(e, &session.agent));
                    checked.push((root, handled));
                }
                for (root, handled) in checked {
                    if self
                        .store
                        .mark_relay_reminded(session_id, &root)
                        .map_err(internal)?
                        && !handled
                    {
                        unanswered.push(root.seq);
                    }
                }
            }
        }
        if waiting == 0
            && unanswered.is_empty()
            && let Some(session) = &session
        {
            let hosted = self
                .store
                .session_host(session_id)
                .map_err(internal)?
                .is_some();
            let mut working = lock(&self.working_sessions);
            if working.get(session_id).copied() == turn {
                // Only raise a DoneUnread completion for hosted sessions or
                // unmanaged sessions that actually have a transcript; an
                // empty ephemeral session should not leave a phantom blue dot.
                if hosted || session.transcript_path.is_some() {
                    self.store
                        .observe_hook(session, Hook::Stopped, stopped_at)
                        .map_err(internal)?;
                }
                working.remove(session_id);
                let watch = self.watch.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(evidence::DONE_DEBOUNCE as u64)).await;
                    let _ = watch.send(WatchEvent::Sessions);
                });
                self.publish(WatchEvent::Sessions);
            }
        }
        Ok(crate::ipc::WaitingReply {
            waiting,
            unanswered,
        })
    }

    async fn hook_context(
        &self,
        session: &Session,
        event: HookEvent,
        first_turn: bool,
        brief: Option<&Brief>,
        chair: Option<&SenatorName>,
        reserved: usize,
    ) -> Result<(Option<String>, usize), IpcError> {
        let Some(committee) = session.committee().cloned() else {
            if event == HookEvent::SessionStart {
                return Ok((
                    Some(crate::capabilities::unbound_session_hint(self.locale)),
                    0,
                ));
            }
            return Ok((None, 0));
        };
        let sid = session.session_id.as_str();
        let agent = &session.agent;
        let hosted_start = !first_turn
            && event == HookEvent::SessionStart
            && self.store.session_host(sid).map_err(internal)?.is_some();
        let items = if hosted_start {
            Vec::new()
        } else {
            let items = self.hook_items(session, &committee)?;
            // A batch dispatch is checked against its plan again right
            // before a hook hands it over ([`super::batch`]).
            self.recheck_batches(items).await.map_err(internal)?
        };

        let mut parts = Vec::new();
        let mut budget = HOOK_CONTEXT_MAX.saturating_sub(reserved);
        if event == HookEvent::SessionStart {
            let desk = self.desk_role(agent);
            let mut line = orientation_with_desk(
                &committee,
                agent,
                self.senate_path().as_ref(),
                chair,
                self.config.chair.orchestrator,
                desk,
                brief.is_some_and(|b| !b.groups.is_empty()),
                self.locale,
            );
            if let Some(nudge) = brief.and_then(|b| duty_nudge(b, agent, self.locale)) {
                line.push_str("\n\n");
                line.push_str(&nudge);
            }
            budget = budget.saturating_sub(format::char_len(&line) + 2);
            parts.push(line);
            // Senate-wide priorities sit above the committee's own brief.
            if let Some(office) = self.hook_office_agendas(&committee).await
                && format::char_len(&office) + 2 <= budget / 2
            {
                budget = budget.saturating_sub(format::char_len(&office) + 2);
                parts.push(office);
            }
        }
        // A brief_chars near the hook's cap still leaves the backlog room.
        let reserve = if items.is_empty() {
            0
        } else {
            HOOK_BACKLOG_RESERVE
        };
        let mut room = self.config.brief_chars.min(budget.saturating_sub(reserve));
        // A chair's start, with `[chair] ledger_chars` set: the ledger takes
        // the place of the agents' DECISIONS excerpts, inside the brief's
        // own budget. Off (0), nothing of it runs.
        let ledger = match event {
            HookEvent::SessionStart => {
                let cap = self.config.chair.ledger_chars.min(room.saturating_sub(2));
                self.hook_ledger(session, &committee, chair, brief, cap)
                    .await
            }
            _ => None,
        };
        let ledger = ledger.filter(|text| format::char_len(text) + 2 <= room);
        let chair_brief;
        let brief = match (&ledger, brief) {
            (Some(text), Some(b)) => {
                room = room.saturating_sub(format::char_len(text) + 2);
                chair_brief = Brief {
                    decision_notes: Vec::new(),
                    ..b.clone()
                };
                Some(&chair_brief)
            }
            (_, brief) => brief,
        };
        if let Some(text) = brief.and_then(|b| brief_context(b, room, self.locale)) {
            budget = budget.saturating_sub(format::char_len(&text) + 2);
            parts.push(text);
        }
        if let Some(text) = ledger {
            budget = budget.saturating_sub(format::char_len(&text) + 2);
            parts.push(text);
        }
        let mut delivered = 0;
        if !items.is_empty() {
            self.watch_claude_handoff(session).await;
            let dropped = self.store.dropped(agent, &committee).map_err(internal)?;
            let resent: Vec<ItemKey> = items
                .iter()
                .filter(|i| &i.agent == agent && i.redelivered)
                .map(QueueItem::key)
                .collect();
            let mut events: Vec<Event> = items
                .into_iter()
                .filter(|i| &i.agent == agent)
                .map(|i| self.annotate(agent, i.event))
                .collect();
            self.with_ledger_hint(agent, &mut events).await;
            // Sized with the note when anything offered was re-sent, so the
            // batch still fits once it is said.
            let fit = format::render_push_noting(
                &events,
                &self.reader(agent),
                budget,
                0,
                format::PushNotes {
                    dropped,
                    redelivered: !resent.is_empty(),
                },
                self.locale,
            )
            .included;
            let keys = keys_of(agent, &events[..fit]);
            let claimed = self
                .store
                .claim_for_hook(&keys, sid, session.incarnation)
                .map_err(internal)?;
            self.observe_routes(
                &claimed,
                senate_observe_protocol::RoutePhase::Delivered,
                None,
            );
            let mine: Vec<Event> = events
                .iter()
                .filter(|e| claimed.contains(&(agent.clone(), e.committee.clone(), e.seq)))
                .cloned()
                .collect();
            if !mine.is_empty() {
                self.own_roots(agent, &mine, sid).map_err(internal)?;
                let notes = format::PushNotes {
                    dropped,
                    redelivered: claimed.iter().any(|k| resent.contains(k)),
                };
                let rendered = format::render_push_noting(
                    &mine,
                    &self.reader(agent),
                    budget,
                    events.len() - fit,
                    notes,
                    self.locale,
                );
                parts.push(rendered.text);
                delivered = mine.len();
                self.store
                    .consume_dropped(agent, &committee, dropped)
                    .map_err(internal)?;
            }
        }
        let text = parts.join("\n\n");
        Ok(((!text.is_empty()).then_some(text), delivered))
    }

    pub(super) async fn on_session_end(
        self: &Arc<Self>,
        session_id: &str,
        host_id: Option<&EventId>,
    ) -> Result<serde_json::Value, IpcError> {
        let began = Instant::now();
        let _binding = self.session_bindings.write().await;
        // The wire ID is only a hint. Even a fallback must still belong
        // to this host, never a replacement that restored the same session.
        let current = match host_id {
            Some(id) => self.store.session_for_host(id).map_err(internal)?,
            None => None,
        };
        let session_id = current.as_deref().unwrap_or(session_id);
        let registered = self.store.session_host(session_id).map_err(internal)?;
        if self.hosts.unpublished(session_id)
            || host_id.is_some_and(|id| registered.as_ref() != Some(id))
        {
            return Ok(serde_json::json!({}));
        }
        let paths = Paths::new(&self.home);
        if let Some(id) = host_id
            && crate::host::shares_codex_thread(&paths, id)
            && !self.store.sleeping_host(id).map_err(internal)?
        {
            self.store
                .clear_session_host(session_id, id)
                .map_err(internal)?;
            self.publish(WatchEvent::Sessions);
            return Ok(serde_json::json!({}));
        }
        if host_id.is_none()
            && let Some(id) = &registered
            && crate::host::running(&paths, id).map_err(IpcError::internal)?
        {
            crate::host::clear_shared_codex_thread(&paths, id).map_err(IpcError::internal)?;
            self.on_host_hook_processed(id, began);
            self.publish(WatchEvent::Sessions);
            return Ok(serde_json::json!({}));
        }
        // set_session_state releases interrupted deliveries even on a
        // no-op UPDATE. Skip it entirely for a duplicate end.
        let Some(session) = self.store.session(session_id).map_err(internal)? else {
            // An unregistered session can still have a hook cached for join.
            lock(&self.unmanaged_hooks).forget(session_id);
            return Ok(serde_json::json!({}));
        };
        if session.state == SessionState::Ended
            || (host_id.is_some() && !session.is_live())
            || !self
                .store
                .set_session_state(session_id, SessionState::Ended)
                .map_err(internal)?
        {
            return Ok(serde_json::json!({}));
        }
        lock(&self.unmanaged_hooks).forget(session_id);
        if Runtime::Acp.native_id(session_id).is_some() {
            self.relay.drop_session(session_id);
        }
        self.no_longer_working(session_id);
        // agy ends and reopens its conversation on a reconnect. Give
        // it the grace period unless the person explicitly stopped it.
        if session.runtime != Runtime::Agy
            && let Some(committee) = session.committee()
        {
            self.depart_explicitly((session.agent.clone(), committee.clone()));
        }
        self.publish(WatchEvent::Sessions);
        self.close_terminals_of(session_id);
        if let Err(error) = self.remember_history_name(&session) {
            tracing::warn!(%error, "recording the ended session's display name");
        }
        self.committees_changed.notify_one();
        self.work.notify_one();
        // The hook waits for this reply. The checkpoint does not keep it.
        if session.committee().is_some()
            && (registered.is_none() || session.joined_committee.is_some())
        {
            let shared = self.clone();
            tokio::spawn(async move {
                shared
                    .auto_checkpoint(&session, CheckpointTrigger::SessionEnd)
                    .await;
            });
        }
        Ok(serde_json::json!({}))
    }

    // ---- checkpoints -------------------------------------------------------

    /// Refresh the session's branch and binding without running the branch
    /// file-copy workflow from the daemon's checkpoint path.
    async fn follow_branch(&self, session: &Session, root: &Path) -> Result<Session, IpcError> {
        let branch = checkpoint::branch(root).await;
        let directory =
            crate::safe_path::Directory::open(root).and_then(|dir| dir.child(".senate", false));
        let committee_file = match directory {
            Ok(dir) => {
                match dir.read(crate::follow::MARKER, 4096) {
                    Ok(bytes)
                        if crate::follow::checkpoint_marker_matches(&bytes, branch.as_deref()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    _ => {
                        return Err(IpcError::bad_request(
                            "The .senate files are out of step with this branch. Run senate where in the worktree before checkpointing.",
                        ));
                    }
                }
                dir.read("committee", 4096)
                    .ok()
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(IpcError::bad_request(format!(
                    "Cannot open the worktree .senate directory: {error}"
                )));
            }
        };
        let inferred = session::infer_committee(
            branch.as_deref(),
            committee_file.as_deref(),
            self.convention.as_ref(),
        );
        let known = session
            .inferred_committee
            .clone()
            .zip(session.committee_source);
        if branch == session.branch && inferred == known {
            return Ok(session.clone());
        }
        if let Err(e) =
            self.store
                .set_inferred(&session.session_id, branch.as_deref(), inferred.as_ref())
        {
            tracing::warn!("recording the session's branch: {e}");
            return Ok(session.clone());
        }
        if branch != session.branch && session.joined_committee.is_none() {
            lock(&self.rebinds).insert(
                session.session_id.clone(),
                (branch.clone(), inferred.as_ref().map(|(c, _)| c.clone())),
            );
        }
        self.committees_changed.notify_one();
        Ok(self
            .store
            .session(&session.session_id)
            .ok()
            .flatten()
            .unwrap_or_else(|| session.clone()))
    }

    /// Append a snapshot as the session's agent.
    async fn append_checkpoint(
        &self,
        session: &Session,
        committee: CommitteeId,
        payload: &CheckpointPayload,
        summary: Option<String>,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        let body = summary
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_summary(payload));
        let mut event = NewEvent::new(
            committee,
            Kind::Checkpoint,
            Address::senator(&session.agent),
            body,
        )
        .with_refs(Refs {
            commit: Some(payload.commit.clone()),
            path: None,
            branch: Some(payload.branch.clone()),
        })
        .with_meta(meta::CHECKPOINT, payload.value());
        if let Some(id) = id {
            event = event.with_id(id);
        }
        let posted = self.post(event).await?;
        tracing::info!(
            agent = %session.agent,
            committee = %posted.committee,
            seq = %posted.seq,
            trigger = payload.trigger.as_str(),
            at = %payload.at(),
            "checkpoint"
        );
        Ok(posted)
    }

    pub(super) async fn on_checkpoint(
        &self,
        selector: &SessionSelector,
        summary: Option<String>,
        mut files: CheckpointFiles,
        push: bool,
        id: Option<EventId>,
    ) -> Result<CheckpointReply, IpcError> {
        let session = self.resolve(selector)?;
        let Some(root) = self.checkpoint_cwd(&session) else {
            return Err(IpcError::bad_request(format!(
                "{} is not in a git worktree; a checkpoint records a branch and a commit",
                session.cwd.display()
            )));
        };
        let session = self.follow_branch(&session, &root).await?;
        let committee = self.bound(&session)?;
        for text in [&mut files.progress, &mut files.decisions, &mut files.open]
            .into_iter()
            .flatten()
        {
            if !text.ends_with('\n') {
                text.push('\n');
            }
        }
        let written = checkpoint::write_files(&root, &files).map_err(|e| {
            IpcError::internal(format!(
                "writing the checkpoint files under {}: {e}",
                root.display()
            ))
        })?;
        let trigger = if push {
            CheckpointTrigger::Handoff
        } else {
            CheckpointTrigger::Tool
        };
        let (payload, truncated) = checkpoint::snapshot(
            &root,
            trigger,
            session.transcript_path.as_deref(),
            Some(files),
        )
        .await
        .map_err(IpcError::bad_request)?;
        let posted = self
            .append_checkpoint(&session, committee, &payload, summary, id)
            .await?;
        if let Some(entry) = lock(&self.auto).get_mut(&(session.agent.clone(), root.clone())) {
            entry.head.clone_from(&payload.commit);
            entry.branch.clone_from(&session.branch);
            entry.last = Instant::now();
        }
        lock(&self.tool_checkpoints).insert(session.agent.clone(), (Instant::now(), posted.seq));
        let present = [
            (&payload.files.progress, PROGRESS_FILE),
            (&payload.files.decisions, DECISIONS_FILE),
            (&payload.files.open, OPEN_FILE),
        ]
        .into_iter()
        .filter(|(f, _)| f.is_some())
        .map(|(_, name)| name.to_string())
        .collect();
        Ok(CheckpointReply {
            posted,
            branch: payload.branch,
            commit: payload.commit,
            pushed: payload.pushed,
            written: written.into_iter().map(str::to_string).collect(),
            files: present,
            truncated,
            push_output: None,
            push_error: push.then(|| "Run the handoff through the session's MCP checkpoint tool to push from its process scope".into()),
        })
    }

    /// An automatic checkpoint (see the module docs): never pushes, costs
    /// the agent no tokens, and is skipped when the log's latest one of the
    /// session's agent already says the same. Another agent's checkpoint
    /// does not count. The seq of the checkpoint that now stands for the
    /// session (the new one, or the unchanged latest), if any.
    async fn auto_checkpoint(&self, session: &Session, trigger: CheckpointTrigger) -> Option<Seq> {
        let root = self.checkpoint_cwd(session)?;
        let session = self.follow_branch(session, &root).await.ok()?;
        let session = &session;
        let committee = session.committee().cloned()?;
        if trigger == CheckpointTrigger::SessionEnd
            && self.seat_is_unseated(&committee, &session.agent).await != Ok(false)
        {
            return None;
        }
        let (payload, _) =
            checkpoint::snapshot(&root, trigger, session.transcript_path.as_deref(), None)
                .await
                .ok()?;
        let same_notes = match self.api.latest_checkpoint(&committee, &session.agent).await {
            Ok(Some(latest))
                if latest.checkpoint.commit == payload.commit
                    && latest.checkpoint.branch == payload.branch
                    && latest.checkpoint.pushed == payload.pushed
                    && latest.checkpoint.files == payload.files =>
            {
                tracing::debug!(%committee, trigger = trigger.as_str(), "checkpoint unchanged; skipped");
                return Some(latest.seq);
            }
            Ok(latest) => latest.is_some_and(|l| l.checkpoint.files == payload.files),
            Err(e) => {
                tracing::debug!(%committee, "no automatic checkpoint: the latest is unknown ({e})");
                return None;
            }
        };
        let subject = checkpoint::subject(&root).await;
        let summary = if trigger == CheckpointTrigger::Commit && same_notes {
            commit_summary(&payload, subject.as_deref())
        } else {
            auto_summary(&payload, subject.as_deref())
        };
        match self
            .append_checkpoint(session, committee.clone(), &payload, Some(summary), None)
            .await
        {
            Ok(posted) => Some(posted.seq),
            Err(e) => {
                tracing::warn!(%committee, trigger = trigger.as_str(), "automatic checkpoint failed: {e}");
                None
            }
        }
    }

    /// The zero-token handover snapshot of `agent`'s hosted session, taken
    /// while its process still runs (a stopped one has no worktree to
    /// read): branch, commit, the `.senate/` notes if any, and a one-line
    /// summary. Bounded by [`STOP_SNAPSHOT_TIMEOUT`]; `None` when there is
    /// nothing to record or it took too long.
    pub(super) async fn stop_snapshot(&self, agent: &SenatorName) -> Option<Seq> {
        let session = self
            .store
            .current_sessions()
            .ok()?
            .into_iter()
            .find(|s| &s.agent == agent && s.agent_source == AgentSource::Session)?;
        tokio::time::timeout(
            STOP_SNAPSHOT_TIMEOUT,
            self.auto_checkpoint(&session, CheckpointTrigger::SessionEnd),
        )
        .await
        .ok()
        .flatten()
    }

    /// Poll each live bound worktree for a commit or branch change, or an
    /// elapsed checkpoint interval.
    pub(super) async fn poll_checkpoints(&self) {
        let sessions = match self.checked_live_sessions() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("reading sessions for checkpoints: {e}");
                return;
            }
        };
        let mut seen = BTreeSet::new();
        for session in sessions.iter().filter(|s| s.committee().is_some()) {
            let Some(root) = self.checkpoint_cwd(session) else {
                continue;
            };
            let key = (session.agent.clone(), root.clone());
            if !seen.insert(key.clone()) {
                continue;
            }
            let Ok(refreshed) = self.follow_branch(session, &root).await else {
                continue;
            };
            let session = &refreshed;
            if session.committee().is_none() {
                continue;
            }
            let Some(head) = checkpoint::head(&root).await else {
                continue;
            };
            let trigger = {
                let mut auto = lock(&self.auto);
                let entry = auto.entry(key.clone()).or_insert_with(|| AutoCheckpoint {
                    head: head.clone(),
                    branch: session.branch.clone(),
                    last: Instant::now(),
                });
                if entry.head != head || entry.branch != session.branch {
                    entry.head.clone_from(&head);
                    entry.branch.clone_from(&session.branch);
                    Some(CheckpointTrigger::Commit)
                } else if entry.last.elapsed() >= self.timing.checkpoint_interval {
                    Some(CheckpointTrigger::Interval)
                } else {
                    None
                }
            };
            if let Some(trigger) = trigger {
                self.auto_checkpoint(session, trigger).await;
                if let Some(entry) = lock(&self.auto).get_mut(&key) {
                    entry.last = Instant::now();
                }
            }
        }
        lock(&self.auto).retain(|key, _| seen.contains(key));
    }
}

impl Shared {
    /// Resolve the worktree from a live process already bound to the session.
    /// The hook's git_root/cwd claims are not checkpoint paths.
    fn checkpoint_cwd(&self, session: &Session) -> Option<PathBuf> {
        if self.scope_fixture {
            return Some(session.git_root.as_ref().unwrap_or(&session.cwd).clone());
        }
        let owner = match self.store.session_host(&session.session_id).ok()? {
            Some(host) => crate::host::actor_owner(&Paths::new(&self.home), &host)?,
            None => self
                .store
                .verified_native_owner(&session.session_id)
                .ok()??,
        };
        if !owner.live() {
            return None;
        }
        let cwd = kernel_process::cwd(owner.pid).ok()?;
        if !owner.live() {
            return None;
        }
        for candidate in cwd.ancestors() {
            let dir = crate::safe_path::Directory::open(candidate).ok()?;
            if dir.has_git_entry().ok()? {
                return Some(candidate.to_path_buf());
            }
        }
        None
    }
}

/// The one line a session is told when its worktree's branch changed under
/// it: where it is bound now.
fn rebind_note(locale: Locale, branch: Option<&str>, committee: Option<&CommitteeId>) -> String {
    let (zh_at, en_at) = match branch {
        Some(b) => (
            format!("分支已切换到 `{b}`"),
            format!("The branch changed to `{b}`"),
        ),
        None => (
            "HEAD 已分离（detached）".to_string(),
            "HEAD is now detached".to_string(),
        ),
    };
    match (locale, committee) {
        (Locale::Zh, Some(c)) => format!("{zh_at}：这个会话现在绑定到 {c}。"),
        (Locale::En, Some(c)) => format!("{en_at}: this session is now bound to {c}."),
        (Locale::Zh, None) => format!(
            "{zh_at}：这个会话不再绑定任何委员会（这个分支没有保存的绑定；\
             `senate join <committee>` 可以绑定）。"
        ),
        (Locale::En, None) => format!(
            "{en_at}: this session is no longer bound to a committee (nothing is saved for \
             this branch; `senate join <committee>` binds it)."
        ),
    }
}

/// The first line of `PROGRESS.md` that says something.
fn progress_line(payload: &CheckpointPayload) -> Option<String> {
    payload.files.progress.as_deref().and_then(|p| {
        p.lines()
            .map(|l| l.trim().trim_start_matches(['#', '-', '*', ' ']).trim())
            .find(|l| !l.is_empty())
            .map(|l| format::truncate_chars(l, 120).0)
    })
}

/// An automatic checkpoint's body: the first line of `PROGRESS.md` that
/// says something, else the last commit's subject, else where the
/// worktree is. Read from the worktree, never asked of the agent.
fn auto_summary(payload: &CheckpointPayload, subject: Option<&str>) -> String {
    progress_line(payload)
        .or_else(|| {
            let subject = subject.map(str::trim).filter(|s| !s.is_empty())?;
            Some(format!(
                "{} · {}",
                payload.at(),
                format::truncate_chars(subject, 120).0
            ))
        })
        .unwrap_or_else(|| default_summary(payload))
}

/// A commit's checkpoint whose notes did not change since the last one:
/// the commit it records (`branch@commit · subject`), not the notes'
/// first line again, which would read as the previous checkpoint. The
/// notes stay in the payload: the latest checkpoint is what the brief and
/// a secretary read them from.
fn commit_summary(payload: &CheckpointPayload, subject: Option<&str>) -> String {
    match subject.map(str::trim).filter(|s| !s.is_empty()) {
        Some(subject) => format!(
            "{} · {}",
            payload.at(),
            format::truncate_chars(subject, 120).0
        ),
        None => default_summary_at(payload),
    }
}

/// `checkpoint · <trigger> · <branch>@<commit>`.
fn default_summary_at(payload: &CheckpointPayload) -> String {
    format!(
        "checkpoint · {} · {}",
        payload.trigger.as_str(),
        payload.at()
    )
}

/// A checkpoint's body when the agent gave none: the first line of
/// `PROGRESS.md` that says something, else where the worktree is.
fn default_summary(payload: &CheckpointPayload) -> String {
    progress_line(payload).unwrap_or_else(|| default_summary_at(payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(progress: Option<&str>) -> CheckpointPayload {
        CheckpointPayload {
            branch: "feat/x".into(),
            commit: "a".repeat(40),
            pushed: false,
            remote_url: None,
            files: CheckpointFiles {
                progress: progress.map(str::to_string),
                ..CheckpointFiles::default()
            },
            session_transcript: false,
            trigger: CheckpointTrigger::SessionEnd,
        }
    }

    #[test]
    fn an_automatic_summary_reads_progress_then_the_last_commit() {
        assert_eq!(
            auto_summary(&payload(Some("# Progress\n- parser done\n")), Some("wip")),
            "Progress"
        );
        let at = payload(None).at();
        assert_eq!(
            auto_summary(&payload(None), Some("Fix the parser")),
            format!("{at} · Fix the parser")
        );
        assert_eq!(
            auto_summary(&payload(None), Some("  ")),
            default_summary(&payload(None))
        );
        assert_eq!(
            auto_summary(&payload(None), None),
            format!("checkpoint · session_end · {at}")
        );
    }

    #[test]
    fn a_commit_with_unchanged_notes_is_summarised_by_its_commit() {
        let mut p = payload(Some("# Progress\n- parser done\n"));
        p.trigger = CheckpointTrigger::Commit;
        let at = p.at();
        // Not the notes' first line again: the commit it records.
        assert_eq!(
            commit_summary(&p, Some("Fix the parser")),
            format!("{at} · Fix the parser")
        );
        assert_eq!(
            commit_summary(&p, None),
            format!("checkpoint · commit · {at}")
        );
        // The notes are still the payload's.
        assert!(p.files.progress.is_some());
    }

    #[test]
    fn a_stopped_rows_store_parts_are_read_again_only_when_its_sources_change() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::new(home.path());
        let host = EventId::new();
        let t0 = Utc::now();
        let session = Session {
            incarnation: 1,
            session_id: "stopped-1".into(),
            runtime: Runtime::Claude,
            agent: "claude-x".parse().unwrap(),
            agent_source: crate::agent::AgentSource::Harness,
            cwd: "/work".into(),
            git_root: None,
            branch: None,
            inferred_committee: None,
            committee_source: None,
            joined_committee: None,
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            state: crate::session::SessionState::Stale,
            started_at: t0,
            last_seen: t0,
            socket_ok: None,
        };
        let reads = std::cell::Cell::new(0);
        let read = || -> Result<crate::ipc::HostedModel, std::convert::Infallible> {
            reads.set(reads.get() + 1);
            Ok(crate::ipc::HostedModel {
                model: Some(format!("model-{}", reads.get())),
                ..Default::default()
            })
        };
        let key = |transcript| StoppedKey::of(&paths, &session, &host, transcript);
        let first = StoppedRows::model(home.path(), "stopped-1", key(None), read).unwrap();
        let again = StoppedRows::model(home.path(), "stopped-1", key(None), read).unwrap();
        assert_eq!(reads.get(), 1, "an unchanged stopped row is not read again");
        assert_eq!(first, again);
        // Its transcript was written to: read again.
        let written = Some(Utc::now());
        let changed = StoppedRows::model(home.path(), "stopped-1", key(written), read).unwrap();
        assert_eq!(reads.get(), 2);
        assert_ne!(changed, first);
        // Seen again (restarted and stopped): read again.
        let seen = Session {
            last_seen: session.last_seen + chrono::Duration::seconds(1),
            ..session.clone()
        };
        StoppedRows::model(
            home.path(),
            "stopped-1",
            StoppedKey::of(&paths, &seen, &host, written),
            read,
        )
        .unwrap();
        assert_eq!(reads.get(), 3);
        // No longer listed: forgotten.
        assert!(StoppedRows::kept(home.path(), "stopped-1").is_some());
        StoppedRows::retain(home.path(), &BTreeSet::new());
        assert!(StoppedRows::kept(home.path(), "stopped-1").is_none());
    }
}
