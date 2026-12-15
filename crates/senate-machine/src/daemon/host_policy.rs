//! Daemon authorization, capacity, and audit for Senate-hosted sessions.

use senate_core::SenatorKind;

use super::hosts::LaunchAudit;
use super::spawn_attempt::SpawnAttempt;
use super::*;
use crate::ipc::{
    HostedModel, HostedRuntime, RemoteSpawnCaller, SpawnProfile, SpawnReply, StopReply,
};
use crate::review_mode::{ReviewMode, ReviewModes};

const ROLE_TIMEOUT: Duration = Duration::from_secs(4);
const AUDIT_TIMEOUT: Duration = Duration::from_secs(4);

enum CallerSession {
    Local(String),
    // A remote agent has no local session from which to inherit trust.
    Remote,
}

pub(super) struct HostAuthority {
    caller_session: Option<CallerSession>,
    pub(super) sender: Address,
    pub(super) acted_by: Option<SenatorName>,
    committee_scope: Option<CommitteeId>,
    may_appoint: bool,
    committees: Vec<CommitteeId>,
    /// The archived committees: refused by name, with how to unarchive.
    archived: Vec<CommitteeId>,
    desk: Option<SenatorName>,
    /// An external A2A secretary's `allowed_committees` (empty: every
    /// committee). `None` for every other caller.
    a2a_allowed: Option<Vec<String>>,
    locale: Locale,
}

/// Why a session cannot be started on `committee`, which nothing has been
/// written to yet, and how the committee comes to exist: spawn never
/// creates one, `senate join` by a person does.
pub(super) fn unknown_committee(committee: &CommitteeId, locale: Locale) -> String {
    match locale {
        Locale::Zh => format!(
            "unknown committee {committee}：还没有人往这个委员会写过东西，spawn 不会创建委员会。\
             先由人在它的项目目录里运行 `senate join {committee}` 把它开出来，再 spawn。"
        ),
        Locale::En => format!(
            "unknown committee {committee}: nothing has been written to it yet, and spawn does \
             not create a committee. A person opens it first with `senate join {committee}` in \
             its project directory; then spawn again."
        ),
    }
}

impl HostAuthority {
    pub(super) fn desk_holder(&self) -> String {
        role_holder(self.desk.as_ref(), self.locale)
    }

    pub(super) fn check_target(
        &self,
        committee: &CommitteeId,
        appoint_role: bool,
    ) -> Result<(), IpcError> {
        if let Some(allowed) = &self.a2a_allowed {
            let actor = self.actor();
            if appoint_role {
                return Err(IpcError::new(
                    codes::NOT_PRESIDING,
                    self.locale.pick(
                        format!("A2A 秘书 {actor} 不能任命主席或办公桌秘书。"),
                        format!(
                            "A2A secretary {actor} may not appoint a chair or a desk secretary."
                        ),
                    ),
                ));
            }
            if !crate::a2a_secretary::committee_allowed(allowed, committee) {
                let patterns = allowed.join(", ");
                return Err(IpcError::new(
                    codes::NOT_PRESIDING,
                    self.locale.pick(
                        format!("A2A 秘书 {actor} 只能在其 allowed_committees（{patterns}）内启动、恢复或停止托管会话；委员会 `{committee}` 不在其中。"),
                        format!("A2A secretary {actor} may start, restore, or stop a hosted senator only in its allowed_committees ({patterns}); committee `{committee}` is not among them."),
                    ),
                ));
            }
        }
        if (appoint_role && !self.may_appoint)
            || self
                .committee_scope
                .as_ref()
                .is_some_and(|allowed| allowed != committee)
        {
            return Err(IpcError::new(
                codes::NOT_PRESIDING,
                self.locale.pick(
                    format!("只有 Speaker 办公室（{}）可以任命主席或管理其他委员会的托管会话。", self.desk_holder()),
                    format!("only the Speaker's office may start a chair or manage a hosted senator in another committee. Desk: {}.", self.desk_holder())
                ),
            ));
        }
        if self.archived.contains(committee) {
            return Err(IpcError::bad_request(super::archived_refusal(
                committee,
                self.locale,
            )));
        }
        if !self.committees.contains(committee) {
            return Err(IpcError::bad_request(unknown_committee(
                committee,
                self.locale,
            )));
        }
        Ok(())
    }

    pub(super) fn actor(&self) -> String {
        self.acted_by.as_ref().map_or_else(
            || self.sender.in_text(),
            |agent| Address::senator(agent).in_text(),
        )
    }

    pub(super) fn note(&self, committee: CommitteeId, body: String) -> NewEvent {
        self.event(committee, Kind::Note, body)
    }

    /// An event of `kind` from whoever acts, naming the secretary who acts
    /// for the Speaker's office.
    pub(super) fn event(&self, committee: CommitteeId, kind: Kind, body: String) -> NewEvent {
        let event = NewEvent::new(committee, kind, self.sender.clone(), body);
        match &self.acted_by {
            Some(actor) => event.with_meta(meta::ACTED_BY, serde_json::json!(actor)),
            None => event,
        }
    }
}

/// The caller's spawn arguments before applying a machine-local profile.
#[derive(Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(super) struct SpawnInput {
    pub(super) runtime: Option<HostedRuntime>,
    pub(super) profile: Option<SpawnProfile>,
    pub(super) committee: CommitteeId,
    pub(super) alias: Option<SenatorName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) duty: Option<String>,
    pub(super) cwd: crate::ipc::SpawnDirectory,
    pub(super) chair: bool,
    pub(super) secretary: bool,
    pub(super) prompt: Option<String>,
    pub(super) model: HostedModel,
}

/// What a hosted spawn asks for ([`Request::Spawn`](crate::ipc::Request::Spawn)).
#[derive(Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(super) struct SpawnOrder {
    pub(super) runtime: HostedRuntime,
    pub(super) committee: CommitteeId,
    pub(super) alias: Option<SenatorName>,
    pub(super) default_alias: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) duty: Option<String>,
    pub(super) cwd: crate::ipc::SpawnDirectory,
    /// Appoint the new senator as the committee's chair.
    pub(super) chair: bool,
    /// Appoint the new senator to the Speaker’s desk.
    pub(super) secretary: bool,
    /// The new seat's first request, if any.
    pub(super) prompt: Option<String>,
    /// The runtime's model and effort; unset, its own default.
    pub(super) model: HostedModel,
    /// The review mode the person's configuration gives this launch
    /// ([`crate::review_mode`]). The daemon fills it in
    /// ([`Shared::resolve_spawn_order`]); [`SpawnInput`], what a caller
    /// asked for, has no such field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) review_mode: Option<ReviewMode>,
}

fn role_holder(senator: Option<&SenatorName>, locale: Locale) -> String {
    senator
        .map(|s| Address::senator(s).in_text())
        .unwrap_or_else(|| locale.pick("空缺", "vacant").into())
}

fn not_hosting(
    locale: Locale,
    chair: Option<&SenatorName>,
    desk: Option<&SenatorName>,
) -> IpcError {
    let (chair, desk) = (role_holder(chair, locale), role_holder(desk, locale));
    IpcError::new(
        codes::NOT_CHAIRING,
        locale.pick(format!("只有 Speaker 办公室（{desk}）或本委员会主席（{chair}）可以启动、恢复或停止托管会话。"), format!("only the Speaker's office or this committee's chair may start, restore, or stop a hosted senator. Chair: {chair}. Desk: {desk}.")),
    )
}

impl Shared {
    pub(super) async fn authorize_host_action(
        &self,
        selector: &SessionSelector,
    ) -> Result<HostAuthority, IpcError> {
        self.authorize_spawn(selector, None).await
    }

    pub(super) async fn authorize_spawn(
        &self,
        selector: &SessionSelector,
        remote: Option<&RemoteSpawnCaller>,
    ) -> Result<HostAuthority, IpcError> {
        let me = self.verified_me().await?;
        let desk = me.office.as_ref().and_then(|o| o.desk_owner()).cloned();
        // The empty selector is the person's CLI. The MCP shim must supply
        // its session identity for every hosted-session action.
        if remote.is_none() && *selector == SessionSelector::default() {
            let speaker = me.office.as_ref().is_some_and(|office| {
                office.speaker.name().name() == &me.person
                    && !matches!(office.kind, SenatorKind::Agent | SenatorKind::BuiltIn)
            });
            return Ok(HostAuthority {
                caller_session: None,
                sender: Address::senior(&me.person),
                acted_by: None,
                committee_scope: None,
                may_appoint: speaker,
                desk,
                a2a_allowed: None,
                committees: me.committees,
                archived: me.archived,
                locale: self.locale,
            });
        }
        // An external A2A secretary: no session of its own to resolve. Its
        // caller's origin was proven as an operator's before this was
        // dispatched (`approval_guard::request_effect`); here, that it is
        // declared on this machine and that a person put it on the desk.
        let a2a = match remote {
            Some(RemoteSpawnCaller::A2aSecretary(name)) => {
                Some(crate::a2a_secretary::selector(name))
            }
            None if crate::a2a_secretary::is_claimed(selector) => Some(selector.clone()),
            _ => None,
        };
        if let Some(selector) = a2a {
            let declared = super::a2a_secretaries::authorized(
                &self.config.a2a_secretaries,
                me.office.as_ref(),
                &selector,
                self.locale,
            )?;
            return Ok(HostAuthority {
                caller_session: Some(if remote.is_some() {
                    CallerSession::Remote
                } else {
                    CallerSession::Local(declared.session_id())
                }),
                sender: Address::Speaker,
                acted_by: Some(declared.name.clone()),
                committee_scope: None,
                may_appoint: false,
                desk,
                a2a_allowed: Some(declared.allowed_committees.clone()),
                committees: me.committees,
                archived: me.archived,
                locale: self.locale,
            });
        }
        let (caller, senator, committee, managed_acp) = match remote {
            Some(RemoteSpawnCaller::Session {
                senator,
                committee,
                managed_acp,
            }) => (
                CallerSession::Remote,
                senator.clone(),
                committee.clone(),
                *managed_acp,
            ),
            Some(RemoteSpawnCaller::A2aSecretary(_)) => unreachable!(),
            None => {
                let session = self.resolve(selector)?;
                if !session.is_live() {
                    return Err(IpcError::new(
                        codes::NO_SESSION,
                        "the calling session is not live",
                    ));
                }
                let managed = Self::is_managed_acp(&session);
                let committee = session.committee().cloned();
                (
                    CallerSession::Local(session.session_id),
                    session.agent,
                    committee,
                    managed,
                )
            }
        };
        if !managed_acp
            && me
                .office
                .is_some_and(|office| office.agent_workers().any(|worker| worker == &senator))
        {
            return Ok(HostAuthority {
                caller_session: Some(caller),
                sender: Address::Speaker,
                acted_by: Some(senator),
                committee_scope: None,
                may_appoint: remote.is_none(),
                desk,
                a2a_allowed: None,
                committees: me.committees,
                archived: me.archived,
                locale: self.locale,
            });
        }
        let committee = committee
            .as_ref()
            .ok_or_else(|| not_hosting(self.locale, None, desk.as_ref()))?;
        let chair = self.verified_chair(committee).await?;
        if chair.as_ref() != Some(&senator) {
            return Err(not_hosting(self.locale, chair.as_ref(), desk.as_ref()));
        }
        Ok(HostAuthority {
            caller_session: Some(caller),
            sender: Address::senator(&senator),
            acted_by: None,
            committee_scope: Some(committee.clone()),
            may_appoint: false,
            desk,
            a2a_allowed: None,
            committees: me.committees,
            archived: me.archived,
            locale: self.locale,
        })
    }

    pub(super) fn resolve_spawn_order(&self, input: SpawnInput) -> Result<SpawnOrder, IpcError> {
        let (runtime, alias, model, profile_mode) =
            self.spawn_settings(input.runtime, input.profile, input.alias, input.model)?;
        let review_mode = self.review_mode_for(runtime, profile_mode)?;
        Ok(SpawnOrder {
            runtime,
            committee: input.committee,
            alias,
            default_alias: true,
            duty: input.duty,
            cwd: input.cwd,
            chair: input.chair,
            secretary: input.secretary,
            prompt: input.prompt,
            model,
            review_mode,
        })
    }

    /// The review mode a session of `runtime` launches in: its profile's
    /// (`profile`), else the runtime's default, else the machine's, from
    /// `[review_mode]` as the configuration file has it now. Read at each
    /// launch like the profiles ([`Self::launch_profiles`]), so the person's
    /// change needs no restart; a table that no longer parses refuses the
    /// launch rather than start it in the runtime's own mode. With no file
    /// (a daemon configured in memory) it is the table the daemon started
    /// with. Nothing a caller sends reaches this.
    pub(super) fn review_mode_for(
        &self,
        runtime: HostedRuntime,
        profile: Option<ReviewMode>,
    ) -> Result<Option<ReviewMode>, IpcError> {
        let modes = ReviewModes::at(&Paths::new(&self.home).config())
            .map_err(|error| {
                IpcError::bad_request(format!("cannot read the review mode: {error}"))
            })?
            .unwrap_or(self.config.review_mode);
        Ok(modes.resolve(runtime, profile))
    }

    /// The launch profiles as the configuration file has them now, so an
    /// added or edited profile needs no restart and `senate profiles`
    /// (which reads the file) and the daemon never disagree. Only the
    /// file's profiles are read, so a mistake elsewhere in it does not
    /// stand in the way of a launch; profiles that no longer parse are an
    /// error naming what is wrong, not the old ones. With no file at all (a
    /// daemon configured in memory) they are the ones it started with.
    pub(super) fn launch_profiles(
        &self,
    ) -> Result<BTreeMap<String, crate::config::LaunchProfile>, IpcError> {
        match crate::config::BridgeConfig::profiles_at(&Paths::new(&self.home).config()) {
            Ok(profiles) => Ok(profiles),
            Err(crate::config::ConfigError::Missing(_)) => Ok(self.config.profiles.clone()),
            Err(error) => Err(IpcError::bad_request(format!(
                "cannot read the launch profiles: {error}"
            ))),
        }
    }

    /// The `[worktrees]` table as `senate.toml` has it now, so adding or
    /// removing a trusted repository or changing the worktree root takes
    /// effect on the next spawn without restarting the daemon. With no file
    /// (a daemon configured in memory) it uses what the daemon started with.
    pub(super) fn worktrees_config(&self) -> Result<crate::config::WorktreesConfig, IpcError> {
        Ok(
            crate::config::WorktreesConfig::at(&Paths::new(&self.home).config())
                .map_err(|error| {
                    IpcError::bad_request(format!("cannot read [worktrees]: {error}"))
                })?
                .or_else(|| self.config.worktrees.clone())
                .unwrap_or_default(),
        )
    }

    fn spawn_settings(
        &self,
        runtime: Option<HostedRuntime>,
        profile: Option<SpawnProfile>,
        alias: Option<SenatorName>,
        model: HostedModel,
    ) -> Result<
        (
            HostedRuntime,
            Option<SenatorName>,
            HostedModel,
            Option<ReviewMode>,
        ),
        IpcError,
    > {
        let Some(SpawnProfile {
            name,
            runtime: asserted_runtime,
        }) = profile
        else {
            return runtime
                .map(|runtime| (runtime, alias, model, None))
                .ok_or_else(|| IpcError::bad_request("specify a runtime or launch profile"));
        };
        let profiles = self.launch_profiles()?;
        settings_from_profile(&profiles, name, asserted_runtime, runtime, alias, model)
    }

    pub(super) async fn on_hosted_spawn(
        &self,
        selector: &SessionSelector,
        order: SpawnOrder,
    ) -> Result<SpawnReply, IpcError> {
        let auth = self.authorize_host_action(selector).await?;
        self.spawn_authorized(&auth, order, None).await
    }

    pub(super) async fn spawn_authorized(
        &self,
        auth: &HostAuthority,
        order: SpawnOrder,
        mut attempt: Option<&mut SpawnAttempt>,
    ) -> Result<SpawnReply, IpcError> {
        let SpawnOrder {
            runtime,
            committee,
            alias,
            default_alias,
            duty,
            cwd,
            chair: appoint_chair,
            secretary: appoint_secretary,
            prompt,
            model,
            review_mode,
        } = order;
        // Nothing starts for an effort that is no level at all; a level or
        // speed the runtime lacks is fitted at launch, with a warning.
        let model = HostedModel::new(model.model, model.effort, model.speed).with_acp(model.acp);
        model.check_launch(runtime).map_err(IpcError::bad_request)?;
        let prompt = prompt.filter(|p| !p.trim().is_empty());
        let duty = duty
            .map(|d| senate_core::duty::normalize(&d))
            .filter(|d| !d.is_empty());
        if let Some(duty) = &duty {
            let placeholder: SenatorName = "placeholder"
                .parse()
                .map_err(|e| IpcError::internal(format!("placeholder senator: {e}")))?;
            senate_core::DutyPayload {
                senator: placeholder,
                duty: duty.clone(),
            }
            .check()
            .map_err(IpcError::bad_request)?;
        }
        if appoint_chair && appoint_secretary {
            return Err(IpcError::bad_request("choose either chair or secretary"));
        }
        auth.check_target(&committee, appoint_chair || appoint_secretary)?;
        // The Senate's seat duty policy, before anything starts: a seat it
        // would refuse is not launched. A desk secretary is never asked.
        let duty_reminder = if appoint_secretary {
            None
        } else {
            self.check_seat_duty(duty.as_deref())?
        };
        let desk = appoint_secretary
            .then(|| {
                auth.desk.as_ref().ok_or_else(|| {
                    let speaker = self.office().map(|o| o.speaker);
                    IpcError::bad_request(super::roles::roles_text::desk_elsewhere(
                        speaker.as_ref(),
                        self.locale,
                    ))
                })
            })
            .transpose()?;
        let alias_guard = if default_alias {
            Some(self.spawn_aliases.lock().await)
        } else {
            None
        };
        let alias = if alias.is_none() && default_alias {
            // The legacy ordinal would mask a configured committee default.
            // Older servers have no seat-policy endpoint.
            let configured = matches!(
                tokio::time::timeout(ROLE_TIMEOUT, self.api.committee_seat_policy(&committee)).await,
                Ok(Ok(info)) if info.effective.default_alias_template.is_some()
            );
            if configured {
                None
            } else {
                Some(self.next_spawn_alias(runtime.into(), &committee).await?)
            }
        } else {
            alias
        };
        if let Some(alias) = &alias {
            // Refused here before anything starts. An alias claimed between
            // this check and publication still fails at the final alias
            // step, which unwinds the staged session; no test reaches that
            // late path any more (the restart test now stops here), so it
            // wants one that has the server claim the alias mid-launch.
            self.check_alias_free(&committee, alias).await?;
        }
        let _lifecycle = self.worktree_lifecycle.read().await;
        let inherited = match &auth.caller_session {
            Some(CallerSession::Local(id)) => self.store.trusted_project(id).map_err(internal)?,
            _ => None,
        };
        let configured = self.worktrees_config()?;
        let default_root = self.home.join("worktrees");
        let target_committee = committee.clone();
        let locale = self.locale;
        let person = auth.caller_session.is_none();
        let convention = self.convention.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            crate::worktree::prepare(
                cwd,
                configured,
                default_root,
                &target_committee,
                convention.as_ref(),
                crate::worktree::PrepareTrust { person, inherited },
                locale,
            )
        })
        .await
        .map_err(IpcError::internal)?
        .map_err(|e| IpcError::bad_request(format!("{e:#}")))?;
        // Existing directories also require configured trust for remote
        // agents. They cannot inherit a local session's project.
        if matches!(auth.caller_session, Some(CallerSession::Remote))
            && prepared.trusted_common.is_none()
        {
            return Err(IpcError::bad_request(
                "Remote agents require a repository in [worktrees] trusted_repos on the receiving machine.",
            ));
        }
        let project = crate::state::HostedProject {
            trusted_common: prepared.trusted_common.as_deref(),
            worktree: prepared.worktree.as_ref(),
        };
        let audit_auth = auth;
        let launch = self
            .on_spawn_with(
                super::hosts::HostLaunch {
                    runtime,
                    committee,
                    alias,
                    cwd: prepared.path,
                    project,
                    model,
                    review_mode,
                    limit: self.config.hosted_session_limit,
                },
                attempt.as_deref_mut(),
                move |phase, reply, runtime| async move {
                    self.audit_host_launch(audit_auth, false, phase, reply, runtime)
                        .await
                },
            )
            .await;
        let launch = match launch {
            Ok(launch) => launch,
            Err(error) => {
                if let Some(tree) = prepared.worktree {
                    let warnings = match tree.remove(false, self.locale) {
                        Ok(removed) => removed.warnings,
                        Err(reason) => vec![format!("{reason:#}")],
                    };
                    if !warnings.is_empty() {
                        let why = warnings.join("; ");
                        return Err(IpcError::new(
                            &error.code,
                            self.locale.pick(
                                format!(
                                    "{}。回滚 {} 时：{why}",
                                    error.message,
                                    tree.path.display()
                                ),
                                format!(
                                    "{}. Rolling back {}: {why}",
                                    error.message,
                                    tree.path.display()
                                ),
                            ),
                        ));
                    }
                }
                return Err(error);
            }
        };
        drop(_lifecycle);
        let mut reply = launch.finish();
        reply.warnings.extend(duty_reminder);
        if let Some(attempt) = attempt.as_deref_mut() {
            attempt.record_created(&self.store, &reply)?;
        }
        drop(alias_guard);
        if reply.display_name.is_some() {
            *lock(&self.display_aliases) = None;
            self.refresh_display_aliases().await;
            if let Some((_, aliases)) = lock(&self.display_aliases).as_ref() {
                reply.display_name = Some(senate_core::alias::display_name(
                    Some(aliases),
                    Some(&reply.committee),
                    &reply.senator,
                ));
            }
        }
        if appoint_chair {
            self.appoint_hosted_chair(auth, &reply).await?;
        }
        if let Some(desk) = desk {
            self.appoint_hosted_secretary(auth, &reply, desk).await?;
        }
        if let Some(duty) = duty {
            let payload = senate_core::DutyPayload {
                senator: reply.senator.clone(),
                duty,
            };
            payload.check().map_err(IpcError::bad_request)?;
            let mut event = payload.note(reply.committee.clone(), auth.sender.clone());
            if let Some(actor) = &auth.acted_by {
                event = event.with_meta(meta::ACTED_BY, serde_json::json!(actor));
            }
            tokio::time::timeout(AUDIT_TIMEOUT, self.post(event))
                .await
                .map_err(|_| {
                    IpcError::new(
                        codes::SERVER,
                        format!(
                            "{} started, but its duty was not acknowledged",
                            Address::senator(&reply.senator).in_text()
                        ),
                    )
                })?
                .map_err(|e| {
                    IpcError::new(
                        &e.code,
                        format!(
                            "{} started, but its duty was not set: {}",
                            Address::senator(&reply.senator).in_text(),
                            e.message
                        ),
                    )
                })?;
            self.seat_duty_declared(&reply.senator, &reply.committee);
        }
        if let Some(prompt) = prompt {
            // The seat is published: an ordinary request reaches it through
            // its bridge like any other, held for triage as any other.
            let event = auth
                .event(reply.committee.clone(), Kind::Request, prompt)
                .to(Address::senator(&reply.senator));
            let posted = tokio::time::timeout(AUDIT_TIMEOUT, self.post(event))
                .await
                .map_err(|_| {
                    IpcError::new(
                        codes::SERVER,
                        format!(
                            "{} started, but its prompt was not acknowledged",
                            Address::senator(&reply.senator).in_text()
                        ),
                    )
                })?
                .map_err(|e| {
                    IpcError::new(
                        &e.code,
                        format!(
                            "{} started, but its prompt was not sent: {}",
                            Address::senator(&reply.senator).in_text(),
                            e.message
                        ),
                    )
                })?;
            reply.request = Some(posted.seq);
        }
        if let Some(attempt) = attempt {
            attempt.record_created(&self.store, &reply)?;
        }
        Ok(reply)
    }

    pub(super) async fn on_hosted_restore(
        &self,
        selector: &SessionSelector,
        senator: &AliasName,
        model: HostedModel,
    ) -> Result<SpawnReply, IpcError> {
        self.restore_inner(selector, senator, model, None).await
    }

    pub(super) async fn restore_inner(
        &self,
        selector: &SessionSelector,
        senator: &AliasName,
        model: HostedModel,
        waking: Option<&str>,
    ) -> Result<SpawnReply, IpcError> {
        let auth = self.authorize_host_action(selector).await?;
        let target = self
            .resolve_restore(senator, auth.committee_scope.as_ref())
            .await?;
        let _gate = if let Some(sid) = waking {
            if target.session.session_id != sid
                || !self
                    .store
                    .paused(&target.session.agent)
                    .map_err(internal)?
                    .is_some_and(|p| {
                        p.phase == Some(crate::ipc::Hibernation::Waking)
                            && p.sleep_session.as_deref() == Some(sid)
                    })
            {
                return Err(IpcError::bad_request(
                    self.locale
                        .pick("唤醒请求已变更。", "the wake claim changed"),
                ));
            }
            None
        } else {
            let guard = self.sleep_gates.enter(&target.session.agent).await;
            if self
                .store
                .paused(&target.session.agent)
                .map_err(internal)?
                .is_some_and(|p| p.phase.is_some())
            {
                return Err(IpcError::bad_request(self.locale.pick(
                    "请使用 senate session wake 恢复休眠的对话。",
                    "use senate session wake to restore a hibernated conversation",
                )));
            }
            Some(guard)
        };
        // The record, with what this restore changes of it.
        let model = HostedModel::new(model.model, model.effort, model.speed).with_acp(model.acp);
        target
            .model
            .overridden_by(&model)
            .check_launch(target.runtime)
            .map_err(IpcError::bad_request)?;
        auth.check_target(&target.committee, false)?;
        self.check_restore_seat(&target.committee, &target.session.agent)
            .await?;
        let launch_senator = target.session.agent.clone();
        // So a refusal can name the session by its alias.
        self.refresh_display_aliases().await;
        let audit_auth = &auth;
        // As for a spawn: a restore from no session is the person's own.
        let person = waking.is_none() && auth.caller_session.is_none();
        let launch = self
            .on_restore_with(
                target,
                person,
                model,
                self.config.hosted_session_limit,
                move |phase, reply, runtime| async move {
                    self.audit_host_launch(audit_auth, true, phase, reply, runtime)
                        .await
                },
            )
            .await?;
        // Restored: no longer paused nor stopped, however it was brought back.
        if let Err(error) = self.store.clear_paused(&launch_senator) {
            tracing::warn!(%error, senator = %launch_senator, "clearing a restored pause");
        }
        if let Err(error) = self.store.clear_stopped(&launch_senator) {
            tracing::warn!(%error, senator = %launch_senator, "clearing a restored stop");
        }
        Ok(launch.finish())
    }

    async fn check_restore_seat(
        &self,
        committee: &CommitteeId,
        senator: &SenatorName,
    ) -> Result<(), IpcError> {
        if self.seat_is_unseated(committee, senator).await? {
            let who = Address::senator(senator).in_text();
            let join = format!("senate senator seat {senator} --committee {committee}");
            let message = match self.locale {
                Locale::En => format!(
                    "{who} was unseated from committee `{committee}`. Run `{join}` before restoring."
                ),
                Locale::Zh => {
                    format!("{who} 已被委员会 `{committee}` 除席。请先运行 `{join}`，再恢复会话。")
                }
            };
            return Err(IpcError::bad_request(message));
        }
        Ok(())
    }

    pub(super) async fn seat_is_unseated(
        &self,
        committee: &CommitteeId,
        senator: &SenatorName,
    ) -> Result<bool, IpcError> {
        let status = tokio::time::timeout(
            ROLE_TIMEOUT,
            self.api.committee_seat_status(committee, senator),
        )
        .await
        .map_err(|_| {
            IpcError::new(
                codes::SERVER,
                self.locale.pick(
                    "查询委员会席位时服务器超时。",
                    "The server timed out checking the committee seat.",
                ),
            )
        })?
        .map_err(server_error)?;
        Ok(status.unseated)
    }

    pub(super) async fn on_hosted_stop(
        &self,
        selector: &SessionSelector,
        senator: &AliasName,
        force: bool,
        cleanup_worktree: bool,
    ) -> Result<StopReply, IpcError> {
        if force && (selector.session_id.is_some() || selector.claude_pid.is_some()) {
            return Err(IpcError::bad_request(self.locale.pick(
                "只有人员可以强制停止托管会话。",
                "Only a person may force a hosted session to stop.",
            )));
        }
        let auth = self.authorize_host_action(selector).await?;
        let target = self
            .resolve_stop(senator, auth.committee_scope.as_ref(), cleanup_worktree)
            .await?;
        auth.check_target(&target.committee, false)?;
        let primary = &target.senator;
        let _gate = self.sleep_gates.enter(primary).await;
        if auth.committee_scope.is_some() {
            if auth.sender.as_senator() == Some(primary) {
                return Err(IpcError::bad_request(format!(
                    "a chair cannot stop its own terminal through this tool. Ask your operator to run senate session stop {primary} or exit the terminal",
                )));
            }
            if self.seat_is_unseated(&target.committee, primary).await? {
                return Err(IpcError::new(
                    codes::NOT_CHAIRING,
                    "that senator is no longer a member of your committee",
                ));
            }
        }
        if self
            .store
            .sleeping_host(&target.host_id)
            .map_err(internal)?
        {
            if cleanup_worktree {
                return Err(IpcError::bad_request(self.locale.pick(
                    "清理工作树前，请先停止休眠的席位。",
                    "stop the hibernated seat before cleaning its worktree",
                )));
            }
            if self.stop_dormant(&target)? {
                return Ok(StopReply {
                    senator: primary.clone(),
                    session_id: target.session_id,
                    committee: target.committee,
                    audit_pending: false,
                    worktree_result: None,
                });
            }
        }
        if target.ended_session.is_some() && !cleanup_worktree {
            return Err(IpcError::bad_request(self.locale.pick(
                "停止过程中终端已变更，请重新检查会话。",
                "the terminal changed during stop",
            )));
        }
        let mut reply = if let Some(id) = &target.ended_session {
            StopReply {
                senator: primary.clone(),
                session_id: id.clone(),
                committee: target.committee.clone(),
                audit_pending: false,
                worktree_result: None,
            }
        } else {
            self.store.clear_paused(primary).map_err(internal)?;
            // Zero agent tokens: read while its process still runs.
            self.stop_snapshot(primary).await;
            let reply = self
                .stop_audited(&auth, &target, force, false, false)
                .await?;
            self.store
                .mark_stopped(primary, chrono::Utc::now())
                .map_err(internal)?;
            reply
        };
        if cleanup_worktree {
            let _guard = self.worktree_lifecycle.write().await;
            if let Some(tree) = self
                .store
                .managed_worktree(&reply.session_id)
                .map_err(internal)?
            {
                let path = tree.path.display();
                let message = match self.remove_ended_worktree(&reply.session_id, &tree, force).await {
                    Ok(removed) => {
                        let mut lines = vec![self.locale.pick(format!("已移除工作树 {path}。"),format!("Removed worktree {path}."))];
                        lines.extend(removed.warnings);
                        lines.join("\n")
                    }
                    Err(error) => self.locale.pick(
                        format!("工作树 {path}：{error:#}。如要丢弃修改，请使用 --cleanup-worktree --force。"),
                        format!("Worktree {path}: {error:#}. To discard changes, use --cleanup-worktree --force.")),
                };
                reply.worktree_result = Some(message);
            }
        }
        Ok(reply)
    }

    /// Stop `target`'s terminal and leave the audit note for it: `paused`,
    /// that it was paused rather than stopped.
    pub(super) async fn stop_audited(
        &self,
        auth: &HostAuthority,
        target: &super::hosts::StopTarget,
        force: bool,
        paused: bool,
        idle_only: bool,
    ) -> Result<StopReply, IpcError> {
        let primary = &target.senator;
        let actor = auth.actor();
        let who = Address::senator(primary).in_text();
        let committee = &target.committee;
        let sleeping = paused
            && self
                .store
                .sleeping_host(&target.host_id)
                .map_err(internal)?;
        let mut body = if sleeping {
            self.locale.pick(
                format!("{actor} 将 {who} 的托管终端置于休眠状态。"),
                format!("{actor} hibernated the hosted terminal for {who}."),
            )
        } else if paused {
            self.locale.pick(
                format!("{actor} 暂停了委员会 `{committee}` 中 {who} 的托管终端，稍后恢复。"),
                format!(
                    "{actor} paused the hosted terminal for {who} in committee `{committee}`, to be resumed."
                ),
            )
        } else {
            self.locale.pick(
                format!("{actor} 停止了委员会 `{committee}` 中 {who} 的托管终端。"),
                format!(
                    "{actor} stopped the hosted terminal for {who} in committee `{committee}`."
                ),
            )
        };
        if force {
            body.push_str(
                self.locale
                    .pick(" 此操作为强制停止。", " This was a forced stop."),
            );
        }
        let event = auth.note(committee.clone(), body);
        let mut unconfirmed = event.clone();
        let event = event.with_meta(
            super::activity::LIFECYCLE,
            serde_json::json!([
                if sleeping {
                    "hibernated"
                } else if paused {
                    "paused"
                } else {
                    "stopped"
                },
                primary
            ]),
        );
        let verb = if force {
            self.locale.pick("强制停止", "forced stop")
        } else {
            self.locale.pick("停止", "stop")
        };
        unconfirmed.body = self.locale.pick(
            format!("{actor} 请求{verb}委员会 `{committee}` 中 {who} 的托管终端。终端主机已退出，停止结果未获确认。"),
            format!("{actor} requested a {verb} of the hosted terminal for {who} in committee `{committee}`. The host ended with the stop result unconfirmed."),
        );
        let _audit = self.track_stop_notice(event.id.clone(), primary);
        let (session_id, recorded) = self
            .stop_host(target, force, unconfirmed, idle_only)
            .await?;
        if !recorded {
            return Err(IpcError::internal(format!(
                "the terminal for {who} stopped, but the daemon did not acknowledge its session end",
            )));
        }
        let audit_pending = !matches!(
            tokio::time::timeout(AUDIT_TIMEOUT, self.post(event.clone())).await,
            Ok(Ok(_))
        );
        if audit_pending {
            self.store.publish_stop_notice(&event.id, Some(&event)).map_err(|error| {
                IpcError::internal(format!(
                    "the terminal for {who} stopped, but its log note could not be queued: {error}",
                ))
            })?;
        } else if let Err(error) = self.store.remove_hosted_switch_notice(&event.id) {
            tracing::warn!(%error, id = %event.id, "clearing a posted terminal stop notice");
        }
        Ok(StopReply {
            worktree_result: None,
            senator: primary.clone(),
            session_id,
            committee: committee.clone(),
            audit_pending,
        })
    }

    /// Attribute the ready host to its authorized caller before publication.
    /// A publication failure after this audit gets a matching rollback note.
    async fn audit_host_launch(
        &self,
        auth: &HostAuthority,
        restoring: bool,
        phase: LaunchAudit,
        reply: SpawnReply,
        runtime: HostedRuntime,
    ) -> Result<(), IpcError> {
        let committee = &reply.committee;
        let target = Address::senator(&reply.senator).in_text();
        let actor = auth.actor();
        let runtime = Runtime::from(runtime).as_str();
        let ready = matches!(phase, LaunchAudit::Ready);
        let (body, timeout_message) = match phase {
            LaunchAudit::Ready => {
                let body = match self.locale {
                    Locale::En => {
                        let verb = if restoring { "restored" } else { "spawned" };
                        format!(
                            "{actor} {verb} {target} ({runtime}) in the committee `{committee}`."
                        )
                    }
                    Locale::Zh => {
                        let verb = if restoring { "恢复了" } else { "启动了" };
                        format!("{actor} 在委员会 `{committee}` {verb} {target}（{runtime}）。")
                    }
                };
                (body, "the spawn or restore audit was not acknowledged")
            }
            LaunchAudit::RolledBack { reason } => {
                let body = match self.locale {
                    Locale::En => {
                        let action = if restoring { "restore" } else { "spawn" };
                        format!(
                            "The {action} of {target} ({runtime}) by {actor} in committee `{committee}` was rolled back after publication failed. {reason}"
                        )
                    }
                    Locale::Zh => {
                        let action = if restoring { "恢复" } else { "启动" };
                        format!(
                            "{actor} 在委员会 `{committee}` 中{action} {target}（{runtime}）失败，操作已回滚。{reason}"
                        )
                    }
                };
                (body, "the launch rollback audit was not acknowledged")
            }
        };
        let mut event = auth.note(committee.clone(), body);
        if ready {
            event = event.with_meta(
                super::activity::LIFECYCLE,
                serde_json::json!(["started", reply.senator]),
            );
        }
        tokio::time::timeout(AUDIT_TIMEOUT, self.post(event))
            .await
            .map_err(|_| IpcError::new(codes::SERVER, timeout_message))??;
        Ok(())
    }

    /// Refuse, before anything starts, an alias another senator already
    /// goes by on `committee`, saying how to reach that one instead.
    async fn check_alias_free(
        &self,
        committee: &CommitteeId,
        alias: &SenatorName,
    ) -> Result<(), IpcError> {
        use senate_core::alias::AliasMatch;
        let aliases = tokio::time::timeout(ROLE_TIMEOUT, self.api.aliases())
            .await
            .map_err(|_| IpcError::new(codes::SERVER, "could not check available aliases in time"))?
            .map_err(server_error)?;
        let qualified = AliasName {
            committee: Some(committee.clone()),
            alias: alias.clone(),
        };
        let AliasMatch::One(holder) = aliases.resolve(&qualified, Some(committee)) else {
            return Ok(());
        };
        if aliases.alias_of(committee, &holder) != Some(alias) {
            // An older server's Senate-wide alias for a senator elsewhere.
            return Ok(());
        }
        let holder = senate_core::alias::short_name(&holder);
        Err(IpcError::bad_request(self.locale.pick(
            format!(
                "{alias} 已是委员会 {committee} 上 {holder} 的别名。用 `senate attach {alias}` 打开它，或换一个别名。"
            ),
            format!(
                "{alias} is already the alias of {holder} on {committee}. Open that one with \
                 `senate attach {alias}`, or choose another alias."
            ),
        )))
    }

    async fn next_spawn_alias(
        &self,
        runtime: Runtime,
        committee: &CommitteeId,
    ) -> Result<SenatorName, IpcError> {
        use senate_core::alias::AliasMatch;
        let (aliases, me) = tokio::time::timeout(ROLE_TIMEOUT, async {
            tokio::try_join!(self.api.aliases(), self.api.me())
        })
        .await
        .map_err(|_| IpcError::new(codes::SERVER, "could not check available aliases in time"))?
        .map_err(server_error)?;
        for ordinal in 1..=u32::MAX {
            let candidate = format!("{}{ordinal}", runtime.as_str())
                .parse::<SenatorName>()
                .map_err(IpcError::internal)?;
            let qualified = AliasName {
                committee: Some(committee.clone()),
                alias: candidate.clone(),
            };
            if matches!(aliases.resolve(&qualified, None), AliasMatch::NotAlias)
                && !me.people.is_person(&candidate)
                && !me.agents.contains(&candidate)
            {
                return Ok(candidate);
            }
        }
        Err(IpcError::bad_request("no default aliases available"))
    }

    async fn appoint_hosted_secretary(
        &self,
        auth: &HostAuthority,
        reply: &SpawnReply,
        desk: &SenatorName,
    ) -> Result<(), IpcError> {
        let appointment =
            self.api
                .add_secretary(desk, reply.senator.clone(), auth.acted_by.clone());
        match tokio::time::timeout(AUDIT_TIMEOUT, appointment).await {
            Ok(Ok(_)) => {
                self.refresh_me().await;
                Ok(())
            }
            outcome => {
                let error = match outcome {
                    Ok(Err(error)) => self.refusal(error),
                    _ => IpcError::new(
                        codes::SERVER,
                        "the secretary appointment was not acknowledged",
                    ),
                };
                Err(IpcError::new(
                    &error.code,
                    format!(
                        "{} was started and recorded in `{}`. Secretary appointment could not be confirmed. {}",
                        reply
                            .display_name
                            .as_deref()
                            .unwrap_or(reply.senator.as_str()),
                        reply.committee,
                        error.message,
                    ),
                ))
            }
        }
    }

    /// After the launch is audited, appoint the chair on the spawner's
    /// authority. A missing HTTP acknowledgement may hide a successful
    /// appointment, so the caller keeps this registered host running.
    pub(super) async fn appoint_hosted_chair(
        &self,
        auth: &HostAuthority,
        reply: &SpawnReply,
    ) -> Result<(), IpcError> {
        let timeout = IpcError::new(codes::SERVER, "the chair appointment was not acknowledged");
        let result = tokio::time::timeout(AUDIT_TIMEOUT, async {
            // The local hook can register before the stream seats the agent.
            self.heartbeat(&reply.senator, &reply.committee).await;
            self.on_set_chair(
                &SessionSelector::default(),
                Some(reply.committee.clone()),
                reply.senator.clone(),
                auth.acted_by.as_ref(),
            )
            .await
        })
        .await
        .unwrap_or(Err(timeout));
        result.map(|_| ()).map_err(|error| {
            IpcError::new(
                &error.code,
                format!(
                    "{} was started and recorded in `{}`. Chair appointment could not be confirmed. {}",
                    Address::senator(&reply.senator).in_text(),
                    reply.committee,
                    error.message
                ),
            )
        })
    }
}

/// A launch from profile `name`: its runtime (which `runtime` and the
/// profile selection's `asserted_runtime` may only repeat), an alias from
/// its name, its model, effort and speed under what `model` sets, and its
/// review mode, which nothing a caller sends overrides.
fn settings_from_profile(
    profiles: &BTreeMap<String, crate::config::LaunchProfile>,
    name: String,
    asserted_runtime: Option<HostedRuntime>,
    runtime: Option<HostedRuntime>,
    alias: Option<SenatorName>,
    model: HostedModel,
) -> Result<
    (
        HostedRuntime,
        Option<SenatorName>,
        HostedModel,
        Option<ReviewMode>,
    ),
    IpcError,
> {
    let profile = profiles.get(&name).ok_or_else(|| {
        IpcError::bad_request(format!(
            "unknown launch profile {name:?}; see senate profiles"
        ))
    })?;
    if let Some(runtime) = [runtime, asserted_runtime]
        .into_iter()
        .flatten()
        .find(|runtime| *runtime != profile.runtime)
    {
        return Err(IpcError::bad_request(format!(
            "runtime {} conflicts with launch profile {name:?}, which uses {}",
            Runtime::from(runtime).as_str(),
            Runtime::from(profile.runtime).as_str()
        )));
    }
    let alias = match alias {
        Some(alias) => alias,
        None => name.parse().map_err(|error| {
            IpcError::bad_request(format!(
                "launch profile {name:?} cannot be used as a default alias: {error}; supply an alias"
            ))
        })?,
    };
    let model = HostedModel::new(model.model, model.effort, model.speed).with_acp(model.acp);
    Ok((
        profile.runtime,
        Some(alias),
        profile.model.overridden_by(&model),
        profile.review_mode,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_is_the_base_and_explicit_settings_override_it() {
        let config: crate::config::BridgeConfig = toml::from_str(
            "person = \"alice\"\n[local]\n[profiles.review]\nruntime = \"codex\"\n\
             model = \"astra\"\neffort = \"high\"\nspeed = \"fast\"\nnote = \"Review\"\n",
        )
        .unwrap();
        let settings = |runtime, model| {
            settings_from_profile(
                &config.profiles,
                "review".into(),
                None,
                runtime,
                None,
                model,
            )
        };
        // The profile alone.
        let (runtime, alias, model, _) = settings(None, HostedModel::default()).unwrap();
        assert_eq!(runtime, HostedRuntime::Codex);
        assert_eq!(alias.unwrap().as_str(), "review");
        assert_eq!(model.label(), "astra/high (fast)");
        // An effort beside it overrides the profile's, and only that.
        let (_, _, model, _) =
            settings(None, HostedModel::new(None, Some("xhigh".into()), None)).unwrap();
        assert_eq!(model.label(), "astra/xhigh (fast)");
        let (_, _, model, _) = settings(
            Some(HostedRuntime::Codex),
            HostedModel::new(Some("sol".into()), None, Some(" ".into())),
        )
        .unwrap();
        assert_eq!(model.label(), "sol/high (fast)");
        // The runtime is still the profile's.
        assert!(settings(Some(HostedRuntime::Claude), HostedModel::default()).is_err());
    }

    fn authority(a2a_allowed: Option<&[&str]>, locale: Locale) -> HostAuthority {
        let a2a = a2a_allowed.is_some();
        HostAuthority {
            caller_session: a2a.then(|| CallerSession::Local("a2a:secretary-orca".to_owned())),
            sender: Address::Speaker,
            acted_by: Some("orca".parse().unwrap()),
            committee_scope: None,
            // A hosted desk worker may appoint; an A2A secretary never.
            may_appoint: !a2a,
            committees: ["ios-bugfix", "ios-release", "infra", "billing"]
                .map(|c| c.parse().unwrap())
                .to_vec(),
            archived: vec!["ios-legacy".parse().unwrap()],
            desk: Some("alice".parse().unwrap()),
            a2a_allowed: a2a_allowed.map(|p| p.iter().map(ToString::to_string).collect()),
            locale,
        }
    }

    fn check(auth: &HostAuthority, committee: &str, appoint: bool) -> Result<(), IpcError> {
        auth.check_target(&committee.parse().unwrap(), appoint)
    }

    #[test]
    fn an_a2a_secretary_is_held_to_its_allowed_committees() {
        let auth = authority(Some(&["ios-*", "infra"]), Locale::En);
        assert_eq!(check(&auth, "ios-bugfix", false), Ok(()));
        assert_eq!(check(&auth, "ios-release", false), Ok(()));
        assert_eq!(check(&auth, "infra", false), Ok(()));

        let refused = check(&auth, "billing", false).unwrap_err();
        assert_eq!(refused.code, codes::NOT_PRESIDING);
        assert!(
            refused
                .message
                .contains("allowed_committees (ios-*, infra)")
                && refused.message.contains("`billing`")
                && refused.message.contains("senator::orca"),
            "{refused:?}"
        );
        let zh = check(&authority(Some(&["ios-*"]), Locale::Zh), "billing", false).unwrap_err();
        assert_eq!(zh.code, codes::NOT_PRESIDING);
        assert!(zh.message.contains("allowed_committees（ios-*）"), "{zh:?}");

        // The allowlist narrows; it never opens what any caller is refused.
        assert!(
            check(&auth, "ios-legacy", false)
                .unwrap_err()
                .message
                .contains("archive")
        );
        assert!(
            check(&auth, "ios-unknown", false)
                .unwrap_err()
                .message
                .contains("unknown committee")
        );
    }

    #[test]
    fn an_a2a_secretary_never_appoints_and_an_empty_allowlist_is_unrestricted() {
        let unrestricted = authority(Some(&[]), Locale::En);
        assert_eq!(check(&unrestricted, "billing", false), Ok(()));
        for auth in [&unrestricted, &authority(Some(&["billing"]), Locale::En)] {
            let refused = check(auth, "billing", true).unwrap_err();
            assert_eq!(refused.code, codes::NOT_PRESIDING);
            assert!(refused.message.contains("may not appoint"), "{refused:?}");
        }
        // Every other caller is untouched by the allowlist.
        let desk_worker = authority(None, Locale::En);
        assert_eq!(check(&desk_worker, "billing", true), Ok(()));
    }
}
