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

/// Evidence sampled before the conditional SQLite write. The database
/// checks the host, incarnation, pending and claimed mail again atomically.
#[derive(Clone, Copy)]
struct Eligibility {
    runtime: Runtime,
    native_id: bool,
    persisted: bool,
    registered: bool,
    binding: bool,
    bootstrapping: bool,
    launching: bool,
    replacing: bool,
    recoverable: bool,
    delivery_waiting: bool,
    working: bool,
    prompt: bool,
    needs_person: bool,
    supported_host: bool,
    running: bool,
    attached: bool,
    tier: AttentionTier,
    hook: Option<Hook>,
    program: Option<Program>,
    draft: bool,
    unique: bool,
    backend_alive: bool,
    closing: bool,
    excluded: bool,
    childless: bool,
    last_activity: i64,
    quiet: Option<Duration>,
}

impl Eligibility {
    fn allows(self, now: i64, automatic: Option<Duration>) -> bool {
        self.runtime != Runtime::Acp
            && self.native_id
            && self.persisted
            && self.registered
            && self.binding
            && !self.bootstrapping
            && !self.launching
            && !self.replacing
            && self.recoverable
            && !self.delivery_waiting
            && !self.working
            && !self.prompt
            && !self.needs_person
            && self.supported_host
            && self.running
            && !self.attached
            && self.tier == AttentionTier::Idle
            && !matches!(self.hook, Some(Hook::Working | Hook::Conflicting))
            && !matches!(self.program, Some(Program::Working | Program::Blocked))
            && !self.draft
            && self.unique
            && self.backend_alive
            && !self.closing
            && automatic.is_none_or(|timeout| {
                !matches!(self.program, Some(Program::Error))
                    && (matches!(self.program, Some(Program::Idle | Program::Done))
                        || matches!(self.hook, Some(Hook::Ready | Hook::Stopped)))
                    && !self.excluded
                    && self.childless
                    && idle_long_enough(self.last_activity, now, timeout)
                    && self.quiet.is_some_and(|quiet| quiet >= timeout)
            })
    }
}

fn native_id(s: &Session) -> bool {
    s.runtime
        .native_id(&s.session_id)
        .is_some_and(|id| s.runtime != Runtime::Agy || session::agy_session_key(id).is_some())
}

fn persisted(s: &Session) -> Result<bool, IpcError> {
    Ok(s.runtime != Runtime::Claude || super::hosts::claude_has_transcript(s)?)
}

impl Shared {
    fn lifecycle_closing(&self) -> bool {
        self.sleep_gates.closing.load(Ordering::Acquire)
            || self.update_draining.load(Ordering::Acquire)
    }

    pub(super) fn hook_allowed_while_sleeping(&self, session_id: &str) -> Result<bool, IpcError> {
        let Some(phase) = self.store.sleeping_phase(session_id).map_err(internal)? else {
            return Ok(true);
        };
        if phase != Phase::Waking {
            return Ok(false);
        }
        let paths = Paths::new(&self.home);
        Ok(self.hosts.pending_host(session_id).is_some()
            || self
                .store
                .session_host(session_id)
                .map_err(internal)?
                .is_some_and(|id| host::running(&paths, &id).unwrap_or(false)))
    }

    fn agy_open(&self, sid: &str) -> Option<bool> {
        if self.scope_fixture {
            agentamer::harness::agy::is_open(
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
            return Err(IpcError::bad_request(self.locale.pick(
                "停止过程中终端已变更，请重新检查会话。",
                "the terminal changed during stop",
            )));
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
        restored
            .model
            .check_launch(restored.runtime)
            .map_err(IpcError::bad_request)?;
        if let Some(tree) = self.store.managed_worktree(sid).map_err(internal)? {
            tree.verify(self.locale)
                .map_err(|e| IpcError::bad_request(e.to_string()))?;
        }
        let needs_person = self
            .human_attention(std::iter::once(s))
            .await
            .contains_key(sid);
        let facts = host::facts(&paths, id).map_err(IpcError::internal)?;
        let history = self.store.attention_history(s).map_err(internal)?;
        let (_, tier, _) = self.session_attention(s, None, Some(&facts))?;
        let owner = host::host_owner(&paths, id)
            .filter(|p| p.live())
            .ok_or_else(busy)?;
        let actor = host::actor_owner(&paths, id)
            .filter(|p| p.live())
            .ok_or_else(busy)?;
        let backend = host::codex_backend::owner(&paths, id);
        let actor_mcp = idle_process_tree(&actor, &self.host_binary, &self.home);
        let backend_mcp = backend
            .as_ref()
            .map(|p| idle_process_tree(p, &self.host_binary, &self.home));
        let hook = history.hook.and_then(|(kind, at)| {
            let superseded = !matches!(kind, Hook::Working | Hook::Conflicting)
                && facts
                    .input_at
                    .zip(facts.output_at)
                    .is_some_and(|(typed, wrote)| typed > at && wrote >= typed);
            (!superseded).then_some(kind)
        });
        let last_activity = [
            facts.program.map(|(_, at)| at),
            facts.input_at,
            facts.viewed_at,
            facts.output_at,
            history.hook.map(|(_, at)| at),
            facts.started_at.map(|t| t.timestamp_millis()),
        ]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or_default();
        let evidence = Eligibility {
            runtime: s.runtime,
            native_id: native_id(s),
            persisted: persisted(s)?
                && (s.runtime != Runtime::Agy || self.agy_open(sid) == Some(true)),
            registered: s.is_live()
                && s.agent == *agent
                && s.committee() == Some(&target.committee),
            binding: host::unverified_switch(&paths, id).is_none()
                && host::unbound_context(&paths, id).is_none(),
            bootstrapping: self.agy_bootstrapping(s).unwrap_or(true),
            launching: self.hosts.launching(id) || host::awaiting_publication(&paths, id),
            replacing: self
                .store
                .replacements()
                .map_err(internal)?
                .iter()
                .any(|(a, _)| a == agent),
            recoverable: s.cwd.is_dir() && !self.store.worktree_removed(sid).map_err(internal)?,
            delivery_waiting: self.standings().contains_key(sid),
            working: self.session_working(s),
            prompt: self.hosted_prompts().contains_key(id),
            needs_person,
            supported_host: host::supports_idle_stop(&paths, id),
            running: facts.running && owner.live() && actor.live(),
            attached: facts.attached,
            tier,
            hook,
            program: facts.program.map(|(p, _)| p),
            draft: host::viewer_activity(&paths, id).is_some_and(|v| v.draft),
            unique: !self
                .store
                .live_sessions()
                .map_err(internal)?
                .iter()
                .any(|other| other.agent == *agent && other.session_id != *sid),
            backend_alive: self.store.codex_backend(sid).map_err(internal)?.is_none()
                || backend.as_ref().is_some_and(|p| p.live()),
            closing: self.lifecycle_closing(),
            excluded: self.config.hibernation.exclude.contains(agent),
            childless: automatic.is_none()
                || (actor_mcp.is_some() && backend_mcp.as_ref().is_none_or(Option::is_some)),
            last_activity,
            quiet: facts.quiet_for,
        };
        if !evidence.allows(chrono::Utc::now().timestamp_millis(), automatic)
            || !self.store.begin_hibernation(s, id).map_err(internal)?
        {
            return Err(busy());
        }
        let mcp_children: Vec<_> = actor_mcp
            .into_iter()
            .flatten()
            .chain(backend_mcp.into_iter().flatten().flatten())
            .collect();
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
                    || mcp_children.iter().any(|p| p.liveness() != Some(false))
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
            return Err(IpcError::internal(self.locale.pick(
                "尚未确认运行时已休眠。",
                "the runtime has not confirmed hibernation",
            )));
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
                        && !matches!(
                            f.program,
                            Some((Program::Working | Program::Blocked | Program::Error, _))
                        )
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
            return Err(IpcError::bad_request(self.locale.pick(
                "已禁用连接时唤醒（wake_on_attach）。",
                "wake_on_attach is disabled",
            )));
        }
        let target = self.resolve_restore(name, None).await?;
        let s = &target.session;
        let sid = &s.session_id;
        let _gate = self.sleep_gates.enter(&s.agent).await;
        let changed = || {
            IpcError::bad_request(
                self.locale
                    .pick("休眠会话已变更。", "the hibernated session changed"),
            )
        };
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
            if !s.cwd.is_dir() || !native_id(s) || s.runtime == Runtime::Acp || !persisted(s)? {
                return Err(IpcError::bad_request(self.locale.pick(
                    "需要可恢复的原生对话和原工作目录。",
                    "A recoverable native conversation and directory are required.",
                )));
            }
            if s.runtime == Runtime::Agy && self.agy_open(sid) != Some(false) {
                return Err(IpcError::bad_request(self.locale.pick(
                    "无法确认 agy 对话锁已释放。",
                    "cannot verify that the agy conversation was released",
                )));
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

/// Confirm `parent` is live and owns either zero children or only childless
/// Senate helper processes (`senate mcp`). Any foreign child, grandchild, or
/// ambiguous snapshot returns `None`.
fn idle_process_tree(
    parent: &crate::kernel_process::BoundProcess,
    host_binary: &Path,
    home: &Path,
) -> Option<Vec<crate::kernel_process::BoundProcess>> {
    if parent.childless() {
        return Some(Vec::new());
    }
    if !parent.live() {
        return None;
    }
    let pids = direct_child_pids(parent)?;
    if !parent.live() {
        return None;
    }
    let mut helpers = Vec::with_capacity(pids.len());
    for pid in pids {
        if !parent.contains(pid, 2) {
            return None;
        }
        let info = crate::kernel_process::inspect(pid).ok()?;
        if info.parent_pid != parent.pid {
            return None;
        }
        let child = crate::kernel_process::BoundProcess::capture(info.identity).ok()?;
        let exe = crate::kernel_process::executable(pid).ok()?;
        if !crate::install::live_senate_executable(host_binary, &exe, home) || !child.childless() {
            return None;
        }
        helpers.push(child);
    }
    parent.live().then_some(helpers)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn direct_child_pids(parent: &crate::kernel_process::BoundProcess) -> Option<Vec<u32>> {
    let pid = libc::pid_t::try_from(parent.pid).ok()?;
    let list = |buffer: &mut [libc::pid_t]| -> Option<usize> {
        let bytes = i32::try_from(std::mem::size_of_val(buffer)).ok()?;
        let ptr = if buffer.is_empty() {
            std::ptr::null_mut()
        } else {
            buffer.as_mut_ptr().cast()
        };
        // SAFETY: null with zero bytes queries required capacity; otherwise
        // `ptr` is valid and writable for `bytes`. `errno` is thread-local.
        let count = unsafe {
            *libc::__error() = 0;
            let n = libc::proc_listchildpids(pid, ptr, bytes);
            if n < 0 || (n == 0 && *libc::__error() != 0) {
                return None;
            }
            n as usize
        };
        Some(count)
    };
    let mut capacity = list(&mut [])? + 1;
    loop {
        let mut children = vec![0; capacity];
        let n = list(&mut children)?;
        if n < capacity {
            return children[..n]
                .iter()
                .copied()
                .filter(|&child| child != pid)
                .map(|child| u32::try_from(child).ok())
                .collect();
        }
        capacity = n.checked_mul(2)?;
    }
}

#[cfg(target_os = "linux")]
fn direct_child_pids(parent: &crate::kernel_process::BoundProcess) -> Option<Vec<u32>> {
    let tasks = PathBuf::from(format!("/proc/{}/task", parent.pid));
    let tids = || -> std::io::Result<Vec<u32>> {
        let mut ids: Vec<u32> = std::fs::read_dir(&tasks)?
            .map(|entry| {
                entry?
                    .file_name()
                    .to_str()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| std::io::ErrorKind::InvalidData.into())
            })
            .collect::<std::io::Result<_>>()?;
        if ids.is_empty() {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        ids.sort_unstable();
        Ok(ids)
    };
    for _ in 0..3 {
        let Ok(before) = tids() else {
            return None;
        };
        let mut children = BTreeSet::new();
        let mut read_all = true;
        for &tid in &before {
            match std::fs::read_to_string(tasks.join(tid.to_string()).join("children")) {
                Ok(text) => {
                    for word in text.split_ascii_whitespace() {
                        let pid = word.parse::<u32>().ok()?;
                        if pid != parent.pid {
                            children.insert(pid);
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    read_all = false;
                    break;
                }
                Err(_) => return None,
            }
        }
        if read_all && tids().is_ok_and(|after| before == after) {
            return Some(children.into_iter().collect());
        }
    }
    None
}

#[cfg(windows)]
fn direct_child_pids(parent: &crate::kernel_process::BoundProcess) -> Option<Vec<u32>> {
    let parent_birth = crate::kernel_process::inspect(parent.pid)
        .ok()?
        .identity
        .birth;
    let entries = agentamer::win::processes().ok()?;
    Some(
        entries
            .into_iter()
            .filter(|e| e.parent == parent.pid && e.pid != parent.pid)
            .filter(|e| agentamer::win::alive(e.pid))
            .filter(|e| !matches!(agentamer::win::birth(e.pid), Ok(b) if b < parent_birth))
            .map(|e| e.pid)
            .collect(),
    )
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn direct_child_pids(_parent: &crate::kernel_process::BoundProcess) -> Option<Vec<u32>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hibernation_negative_eligibility_matrix() {
        const TIMEOUT: Duration = Duration::from_secs(3600);
        let now = 3_600_001;
        let idle = Eligibility {
            runtime: Runtime::Codex,
            native_id: true,
            persisted: true,
            registered: true,
            binding: true,
            bootstrapping: false,
            launching: false,
            replacing: false,
            recoverable: true,
            delivery_waiting: false,
            working: false,
            prompt: false,
            needs_person: false,
            supported_host: true,
            running: true,
            attached: false,
            tier: AttentionTier::Idle,
            hook: Some(Hook::Ready),
            program: Some(Program::Idle),
            draft: false,
            unique: true,
            backend_alive: true,
            closing: false,
            excluded: false,
            childless: true,
            last_activity: 1,
            quiet: Some(TIMEOUT),
        };
        assert!(idle.allows(now, Some(TIMEOUT)));
        type Mutation = fn(&mut Eligibility);
        let cases: [(&str, Mutation); 34] = [
            ("nonpersistent ACP", |e| e.runtime = Runtime::Acp),
            ("missing ID", |e| e.native_id = false),
            ("missing history", |e| e.persisted = false),
            ("unregistered", |e| e.registered = false),
            ("unverified switch", |e| e.binding = false),
            ("agy bootstrap", |e| e.bootstrapping = true),
            ("unpublished launch", |e| e.launching = true),
            ("handoff", |e| e.replacing = true),
            ("missing worktree", |e| e.recoverable = false),
            ("unseen delivery", |e| e.delivery_waiting = true),
            ("active turn", |e| e.working = true),
            ("interactive confirmation", |e| e.prompt = true),
            ("human escalation", |e| e.needs_person = true),
            ("old host", |e| e.supported_host = false),
            ("owner gone", |e| e.running = false),
            ("attached viewer", |e| e.attached = true),
            ("done unread", |e| e.tier = AttentionTier::DoneUnread),
            ("waiting for human", |e| e.tier = AttentionTier::NeedsYou),
            ("quiet working", |e| e.tier = AttentionTier::Working),
            ("active hook", |e| e.hook = Some(Hook::Working)),
            ("ambiguous hook", |e| e.hook = Some(Hook::Conflicting)),
            ("working program", |e| e.program = Some(Program::Working)),
            ("blocked program", |e| e.program = Some(Program::Blocked)),
            ("error program", |e| e.program = Some(Program::Error)),
            ("unverified idle without hook or program", |e| {
                e.hook = None;
                e.program = None;
            }),
            ("unsent draft", |e| e.draft = true),
            ("another binding", |e| e.unique = false),
            ("backend gone", |e| e.backend_alive = false),
            ("shutdown", |e| e.closing = true),
            ("excluded", |e| e.excluded = true),
            ("tool or background child", |e| e.childless = false),
            ("recent input", |e| e.last_activity = 2),
            ("recent output", |e| {
                e.quiet = Some(TIMEOUT - Duration::from_millis(1))
            }),
            ("unknown output", |e| e.quiet = None),
        ];
        for (reason, change) in cases {
            let mut case = idle;
            change(&mut case);
            assert!(!case.allows(now, Some(TIMEOUT)), "accepted {reason}");
        }
        // Real native harnesses report idle via SessionStart/Stop hooks with no OSC 7501 program status.
        for hook in [Hook::Ready, Hook::Stopped] {
            let hooked = Eligibility {
                hook: Some(hook),
                program: None,
                ..idle
            };
            assert!(hooked.allows(now, Some(TIMEOUT)));
        }
    }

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
