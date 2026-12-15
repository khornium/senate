//! A hibernation owns no new mailbox or native identity. The host lock
//! establishes physical residency, the pause row establishes intent.
use super::*;
use crate::{
    host,
    ipc::{AttentionTier, Hibernation as Phase, HostedModel, ResumeReply},
    state::Paused,
};
use host::evidence::{Hook, Program};

#[derive(Clone, Copy)]
pub(super) enum Trigger<'a> {
    Manual,
    Attach(&'a str),
    Message(&'a str),
    Secretary(&'a str),
}

#[derive(Default)]
pub(super) struct Gates {
    by_agent: Mutex<BTreeMap<SenatorName, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    pub(super) closing: AtomicBool,
}

impl Gates {
    fn gate(&self, agent: &SenatorName) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = lock(&self.by_agent);
        gates.retain(|_, g| g.strong_count() > 0);
        gates
            .get(agent)
            .and_then(std::sync::Weak::upgrade)
            .unwrap_or_else(|| {
                let gate = Arc::new(tokio::sync::Mutex::new(()));
                gates.insert(agent.clone(), Arc::downgrade(&gate));
                gate
            })
    }
    pub(super) async fn enter(&self, agent: &SenatorName) -> tokio::sync::OwnedMutexGuard<()> {
        self.gate(agent).lock_owned().await
    }
}

fn resumable(s: &Session) -> Result<(), IpcError> {
    let native = s.runtime.native_id(&s.session_id);
    if !s.cwd.is_dir()
        || native.is_none()
        || match s.runtime {
            Runtime::Acp => true,
            Runtime::Agy => native.and_then(session::agy_session_key).is_none(),
            Runtime::Claude => !super::hosts::claude_has_transcript(s)?,
            Runtime::Codex => false,
        }
    {
        return Err(IpcError::bad_request(
            "a recoverable native conversation and directory are required",
        ));
    }
    Ok(())
}

impl Shared {
    fn lifecycle_closing(&self) -> bool {
        self.sleep_gates.closing.load(Ordering::Acquire)
            || self.update_draining.load(Ordering::Acquire)
    }

    fn agy_open(&self, sid: &str) -> Option<bool> {
        if self.scope_fixture {
            senate_host::harness::agy::is_open(
                &self.home.join("fixture-agy-profile"),
                Runtime::Agy.native_id(sid)?,
            )
        } else {
            session::agy_conversation_open(sid)
        }
    }

    pub(super) fn stop_dormant(&self, target: &super::hosts::StopTarget) -> Result<bool, IpcError> {
        if self
            .store
            .stop_sleeping(&target.senator, &target.host_id)
            .map_err(internal)?
        {
            self.depart_explicitly((target.senator.clone(), target.committee.clone()));
            self.committees_changed.notify_one();
            return Ok(true);
        }
        if target.ended_session.is_some() {
            return Err(IpcError::bad_request("the terminal changed during stop"));
        }
        Ok(false)
    }

    pub(super) async fn hibernate(
        &self,
        name: &AliasName,
        automatic: Option<Duration>,
    ) -> Result<(), IpcError> {
        let auth = self
            .authorize_host_action(&SessionSelector::default())
            .await?;
        let target = self.resolve_stop(name, None, false).await?;
        auth.check_target(&target.committee, false)?;
        let agent = &target.senator;
        let _gate = self.sleep_gates.enter(agent).await;
        let paths = Paths::new(&self.home);
        let id = &target.host_id;
        let restored = self
            .resolve_restore(&AliasName::bare(agent.clone()), None)
            .await?;
        let s = &restored.session;
        let sid = &s.session_id;
        let busy = || {
            IpcError::bad_request(self.locale.pick(
                "无法确认此会话可安全休眠。",
                "Cannot confirm this session is safe to hibernate.",
            ))
        };
        if !s.is_live()
            || s.agent != *agent
            || s.committee() != Some(&target.committee)
            || self.hosts.launching(id)
            || host::awaiting_publication(&paths, id)
            || host::unverified_switch(&paths, id).is_some()
            || host::unbound_context(&paths, id).is_some()
            || self
                .store
                .replacements()
                .map_err(internal)?
                .iter()
                .any(|(a, _)| a == agent)
            || self.store.worktree_removed(sid).map_err(internal)?
            || self.standings().contains_key(sid)
            || self.session_working(s)
            || self.hosted_prompts().contains_key(id)
            || self
                .human_attention(std::iter::once(s))
                .await
                .contains_key(sid)
        {
            return Err(busy());
        }
        resumable(s)?;
        restored
            .model
            .check_launch(restored.runtime)
            .map_err(IpcError::bad_request)?;
        if let Some(tree) = self.store.managed_worktree(sid).map_err(internal)? {
            tree.verify(self.locale)
                .map_err(|e| IpcError::bad_request(e.to_string()))?;
        }
        let facts = host::facts(&paths, id).map_err(IpcError::internal)?;
        let history = self.store.attention_history(s).map_err(internal)?;
        let (_, tier, _) = self.session_attention(s, None, Some(&facts))?;
        if !host::supports_idle_stop(&paths, id)
            || !facts.running
            || facts.attached
            || tier != AttentionTier::Idle
            || matches!(history.hook, Some((Hook::Working | Hook::Conflicting, _)))
            || matches!(
                facts.program,
                Some((Program::Working | Program::Blocked, _))
            )
            || host::viewer_activity(&paths, id).is_some_and(|v| v.draft)
            || self
                .store
                .live_sessions()
                .map_err(internal)?
                .iter()
                .any(|other| other.agent == *agent && other.session_id != *sid)
        {
            return Err(busy());
        }
        if let Some(timeout) = automatic {
            // Silence is not evidence of idleness. Only the program can
            // positively identify an idle prompt through a long quiet turn.
            let Some((Program::Idle, since)) = facts.program else {
                return Err(busy());
            };
            let last = [
                Some(since),
                facts.input_at,
                facts.viewed_at,
                facts.output_at,
                history.hook.map(|(_, at)| at),
                facts.started_at.map(|t| t.timestamp_millis()),
            ]
            .into_iter()
            .flatten()
            .max()
            .ok_or_else(busy)?;
            if !idle_long_enough(last, chrono::Utc::now().timestamp_millis(), timeout)
                || self.config.hibernation.exclude.contains(agent)
                || facts.quiet_for.is_none_or(|quiet| quiet < timeout)
            {
                return Err(busy());
            }
        }
        let owner = host::host_owner(&paths, id)
            .filter(|p| p.live())
            .ok_or_else(busy)?;
        let actor = host::actor_owner(&paths, id)
            .filter(|p| p.live())
            .ok_or_else(busy)?;
        let backend = host::codex_backend::owner(&paths, id);
        if self.store.codex_backend(sid).map_err(internal)?.is_some()
            && !backend.as_ref().is_some_and(|p| p.live())
        {
            return Err(busy());
        }
        if s.runtime == Runtime::Agy && self.agy_open(sid) != Some(true) {
            return Err(busy());
        }
        if automatic.is_some()
            && (!actor.childless() || backend.as_ref().is_some_and(|p| !p.childless()))
        {
            return Err(busy());
        }
        if self.lifecycle_closing() || !self.store.begin_hibernation(s, id).map_err(internal)? {
            return Err(busy());
        }
        let pause = self
            .store
            .paused(agent)
            .map_err(internal)?
            .ok_or_else(busy)?;
        let result = self.stop_audited(&auth, &target, false, true, true).await;
        let down = !host::running(&paths, id).map_err(IpcError::internal)?;
        if down {
            self.store.mark_host_gone(sid, id).map_err(internal)?;
        }
        let released = down
            && tokio::time::timeout(Duration::from_secs(5), async {
                let mut poll = tokio::time::interval(Duration::from_millis(25));
                while owner.liveness() != Some(false)
                    || actor.liveness() != Some(false)
                    || backend
                        .as_ref()
                        .is_some_and(|p| p.liveness() != Some(false))
                    || (s.runtime == Runtime::Agy && self.agy_open(sid) != Some(false))
                {
                    poll.tick().await;
                }
            })
            .await
            .is_ok();
        let next = down.then_some(if released && result.is_ok() {
            Phase::Hibernated
        } else {
            Phase::Failed
        });
        let changed = self
            .store
            .transition_sleep(&pause, next)
            .map_err(internal)?;
        self.committees_changed.notify_one();
        self.work.notify_one();
        result?;
        if !changed || !released {
            return Err(IpcError::internal(
                "the runtime has not confirmed hibernation",
            ));
        }
        Ok(())
    }

    pub(super) async fn auto_hibernate(&self) {
        let policy = &self.config.hibernation;
        if !policy.enabled || self.lifecycle_closing() {
            return;
        }
        let Ok(timeout) = crate::cleanup::parse_duration(&policy.idle_timeout) else {
            return;
        };
        let Ok(rows) = self.store.hosted_sessions() else {
            return;
        };
        let paths = Paths::new(&self.home);
        for (s, id) in rows {
            if s.is_live()
                && !policy.exclude.contains(&s.agent)
                && host::facts(&paths, &id).is_ok_and(|f| {
                    !f.attached
                        && matches!(f.program, Some((Program::Idle, _)))
                        && f.quiet_for.is_some_and(|q| q >= timeout)
                })
                && let Err(error) = self
                    .hibernate(&AliasName::bare(s.agent.clone()), Some(timeout))
                    .await
            {
                tracing::debug!(%error, %s.agent, "keeping hosted session resident");
            }
        }
    }

    pub(super) fn recover_hibernation(&self) -> Result<(), StoreError> {
        let paths = Paths::new(&self.home);
        for p in self.store.all_paused()? {
            let (Some(phase), Some(sid)) = (p.phase, &p.sleep_session) else {
                continue;
            };
            if !matches!(phase, Phase::Hibernating | Phase::Waking) {
                continue;
            }
            // A cancelled control request has no remaining guard. A host
            // still awaiting publication gets another look on the next sweep.
            let Ok(_guard) = self.sleep_gates.gate(&p.agent).try_lock_owned() else {
                continue;
            };
            let Some(id) = self.store.session_host(sid)? else {
                continue;
            };
            if host::running(&paths, &id)? {
                if !host::awaiting_publication(&paths, &id) {
                    self.store.transition_sleep(&p, None)?;
                }
            } else {
                self.store.mark_host_gone(sid, &id)?;
                if self.store.transition_sleep(&p, Some(Phase::Hibernated))? {
                    self.work.notify_one();
                }
            }
        }
        Ok(())
    }

    pub(super) async fn wake(
        &self,
        name: &AliasName,
        trigger: Trigger<'_>,
    ) -> Result<ResumeReply, IpcError> {
        let automatic = matches!(trigger, Trigger::Message(_) | Trigger::Secretary(_));
        let expected = match trigger {
            Trigger::Manual => None,
            Trigger::Attach(id) | Trigger::Message(id) | Trigger::Secretary(id) => Some(id),
        };
        if matches!(trigger, Trigger::Attach(_)) && !self.config.hibernation.wake_on_attach {
            return Err(IpcError::bad_request("wake_on_attach is disabled"));
        }
        let target = self.resolve_restore(name, None).await?;
        let s = &target.session;
        let sid = &s.session_id;
        let _gate = self.sleep_gates.enter(&s.agent).await;
        let changed = || IpcError::bad_request("the hibernated session changed");
        if matches!(trigger, Trigger::Message(_))
            && !self
                .store
                .pending_for(&s.agent, &target.committee)
                .map_err(internal)?
                .iter()
                .any(|item| {
                    super::delivery::wake_item(&item.event, &item.agent, &self.people())
                        && matches!(self.route(item, &[s]), Ok(Route::To(_)))
                })
        {
            return Err(changed());
        }
        if expected.is_some_and(|id| id != sid) {
            return Err(changed());
        }
        let reply = ResumeReply {
            session_id: Some(sid.clone()),
            senator: s.agent.clone(),
            committee: target.committee.clone(),
            checkpoint: None,
            note: None,
        };
        let Some(p) = self.store.paused(&s.agent).map_err(internal)? else {
            // A concurrent wake published this exact conversation.
            let host = self.store.session_host(sid).map_err(internal)?;
            if host.is_some_and(|id| {
                host::running(&Paths::new(&self.home), &id).unwrap_or(false)
                    && !host::awaiting_publication(&Paths::new(&self.home), &id)
            }) {
                return Ok(reply);
            }
            return Err(changed());
        };
        if self.lifecycle_closing()
            || p.sleep_session.as_ref() != Some(sid)
            || p.committee != target.committee
            || (automatic && p.phase != Some(Phase::Hibernated))
            || !self
                .store
                .transition_sleep(&p, Some(Phase::Waking))
                .map_err(internal)?
        {
            return Err(changed());
        }
        let waking = Paused {
            phase: Some(Phase::Waking),
            ..p
        };
        let result = async {
            resumable(s)?;
            if s.runtime == Runtime::Agy && self.agy_open(sid) != Some(false) {
                return Err(IpcError::bad_request(
                    "cannot verify that the agy conversation was released",
                ));
            }
            self.restore_inner(
                &SessionSelector::default(),
                &AliasName::bare(s.agent.clone()),
                HostedModel::default(),
                Some(sid),
            )
            .await
        }
        .await;
        if let Err(err) = result {
            self.store
                .transition_sleep(&waking, Some(Phase::Failed))
                .map_err(internal)?;
            return Err(err);
        }
        self.work.notify_one();
        self.committees_changed.notify_one();
        Ok(reply)
    }
}

fn idle_long_enough(last: i64, now: i64, timeout: Duration) -> bool {
    last > 0
        && !timeout.is_zero()
        && u64::try_from(now.saturating_sub(last))
            .is_ok_and(|age| Duration::from_millis(age) >= timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hibernation_requires_evidence_and_an_elapsed_positive_timeout() {
        let timeout = Duration::from_secs(6 * 3600);
        assert!(!idle_long_enough(0, 30_000_000, timeout));
        assert!(!idle_long_enough(5, 4, timeout));
        assert!(!idle_long_enough(1, 21_600_000, timeout));
        assert!(idle_long_enough(1, 21_600_001, timeout));
        assert!(!idle_long_enough(1, 2, Duration::ZERO));
    }

    #[test]
    fn hibernation_policy_is_opt_in_and_validates_durations() {
        let config: crate::config::HibernationConfig = toml::from_str("").unwrap();
        assert!(!config.enabled);
        assert!(config.wake_on_message && config.wake_on_attach);
        assert_eq!(config.idle_timeout, "6h");
        for bad in ["0s", "-1h", "7", "never"] {
            assert!(
                toml::from_str::<crate::config::HibernationConfig>(&format!(
                    "idle_timeout='{bad}'"
                ))
                .is_err()
            );
        }
    }
}
