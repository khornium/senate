//! A new native agy is started and named by Launches. Once the conversation
//! is known, persist its gate before publishing the binding. A daemon restart
//! must preserve the decision until the seed invocation stops. No marker means
//! normal operation. A scoped restore lets the first outer turn start
//! discovery, then delivers on an independent turn with a fresh tool list.
use super::*;
use crate::host::SeedState;
use crate::ipc::AgyBootstrap;
use serde::{Deserialize, Serialize};

const FILE: &str = "agy-bootstrap.json";
const TIMEOUT: i64 = 30;
static TRANSITION: Mutex<()> = Mutex::new(());

// Keep the seed identity for the host's entire lifetime, even after
// delivery has resumed. A delayed seed is never a business turn.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Gate {
    session: String,
    #[serde(default)]
    restore: bool,
    seed: SeedState,
    delivery_released: bool,
    expired: bool,
    first_turn_reported: bool,
    deadline: i64,
}

pub(super) fn register(
    paths: &Paths,
    id: &EventId,
    session: &str,
    restore: bool,
) -> std::io::Result<()> {
    let gate = Gate {
        session: session.to_owned(),
        restore,
        seed: SeedState::Unseen,
        delivery_released: false,
        expired: false,
        first_turn_reported: false,
        deadline: chrono::Utc::now().timestamp() + TIMEOUT,
    };
    crate::host::write_metadata(
        crate::host::directory(paths, id).join(FILE),
        serde_json::to_vec(&gate)?,
    )
}

#[derive(Clone, Copy)]
enum Signal {
    Delivery,
    Start,
    BootstrapPrompt,
    Wake,
    Prompt,
    Stop,
}

fn advance(
    paths: &Paths,
    id: &EventId,
    session: &str,
    signal: Signal,
    work: &Notify,
) -> std::io::Result<Option<AgyBootstrap>> {
    use AgyBootstrap::*;
    use Signal::*;
    let _guard = lock(&TRANSITION);
    let path = crate::host::directory(paths, id).join(FILE);
    let data = match crate::host::read_metadata(&path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut gate: Gate = serde_json::from_str(&data)?;
    if gate.session != session {
        return Ok(None);
    }
    let previous = gate.clone();
    // Restores stay inert indefinitely until real input or a normal
    // delivery wake. A continuation from Stop would reuse the old tools.
    if gate.restore && gate.seed == SeedState::Unseen {
        match signal {
            Delivery => return Ok(None),
            Prompt | Wake => {
                gate.deadline = chrono::Utc::now().timestamp() + TIMEOUT;
                gate.seed = SeedState::Terminating;
                crate::host::write_metadata(&path, serde_json::to_vec(&gate)?)?;
                return Ok(Some(if matches!(signal, Wake) {
                    TerminateWake
                } else {
                    Warming
                }));
            }
            _ => return Ok(Some(Hold)),
        }
    }
    let signal = if matches!(signal, Wake) {
        Prompt
    } else {
        signal
    };
    // The local marker advances monotonically, including during IPC loss.
    let local = Runtime::Agy
        .native_id(session)
        .and_then(|conversation| crate::host::local_seed_state(paths, id, conversation));
    if gate.seed != SeedState::Stopped
        && let Some(local) = local
    {
        gate.seed = gate.seed.max(local);
    }
    let local_armed = crate::host::has_local_seed(paths, id);
    if matches!(signal, Stop)
        && gate.seed == SeedState::Terminating
        && (!local_armed || local == Some(SeedState::Stopped))
    {
        gate.seed = SeedState::Stopped;
    }
    if gate.seed == SeedState::Stopped && !crate::host::agy_mcp_pending(paths, id)? {
        gate.delivery_released = true;
    } else if !gate.delivery_released
        && (gate.expired || chrono::Utc::now().timestamp() >= gate.deadline)
    {
        tracing::warn!(%id, "agy bootstrap timed out, check scoped hooks, MCP and agy version / agy 启动超时，请检查工作区钩子、MCP 和版本");
        gate.expired = true;
        gate.delivery_released = true;
    }
    let action = match signal {
        BootstrapPrompt if gate.seed == SeedState::Stopped => Some(Hold),
        BootstrapPrompt => {
            gate.seed = SeedState::Terminating;
            Some(Terminate)
        }
        Delivery if gate.delivery_released => None,
        Prompt if gate.first_turn_reported => None,
        Prompt if gate.delivery_released => {
            gate.first_turn_reported = true;
            Some(FirstTurn)
        }
        Stop if previous.seed != SeedState::Stopped && gate.seed == SeedState::Stopped => {
            Some(Hold)
        }
        Start | Stop if gate.first_turn_reported => None,
        _ => Some(Hold),
    };
    if gate != previous {
        crate::host::write_metadata(&path, serde_json::to_vec(&gate)?)?;
        if !previous.delivery_released && gate.delivery_released {
            work.notify_one();
        }
    }
    Ok(action)
}

impl Shared {
    pub(super) fn agy_hook(
        &self,
        report: &HookReport,
        host: Option<&EventId>,
    ) -> Result<Option<AgyBootstrap>, IpcError> {
        let Some(id) = host.filter(|_| report.runtime == Runtime::Agy) else {
            return Ok(None);
        };
        let paths = Paths::new(&self.home);
        // bind_hook_process_claims replaced the supplied ancestry using the
        // IPC peer. Also require the original host actor and its birth.
        if report.host.as_ref() != Some(id)
            || !crate::host::actor_owner(&paths, id)
                .is_some_and(|owner| report.ancestor_pids.contains(&owner.pid) && owner.live())
        {
            if crate::host::directory(&paths, id).join(FILE).exists() {
                return Err(IpcError::bad_request("unverified agy bootstrap hook"));
            }
            return Ok(None);
        }
        let signal = match report.event {
            HookEvent::SessionStart => Signal::Start,
            HookEvent::UserPromptSubmit
                if report.source.as_deref() == Some(crate::hook::AGY_BOOTSTRAP_INPUT) =>
            {
                Signal::BootstrapPrompt
            }
            HookEvent::UserPromptSubmit
                if report.source.as_deref() == Some(crate::hook::AGY_WAKE) =>
            {
                Signal::Wake
            }
            HookEvent::UserPromptSubmit => Signal::Prompt,
        };
        advance(&paths, id, &report.session_id, signal, &self.work).map_err(IpcError::internal)
    }

    /// Waiting is already authenticated against the live session owner.
    pub(super) fn agy_stop(&self, session: &Session) -> Result<bool, IpcError> {
        if session.runtime == Runtime::Agy
            && let Some(id) = self
                .store
                .session_host(&session.session_id)
                .map_err(internal)?
            && advance(
                &Paths::new(&self.home),
                &id,
                &session.session_id,
                Signal::Stop,
                &self.work,
            )
            .map_err(IpcError::internal)?
            .is_some()
        {
            self.store
                .observe_hook(
                    session,
                    crate::host::evidence::Hook::Ready,
                    chrono::Utc::now().timestamp_millis(),
                )
                .map_err(internal)?;
            self.checks.alive(&session.session_id);
            self.work.notify_one();
            self.publish(WatchEvent::Sessions);
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn agy_bootstrapping(&self, session: &Session) -> anyhow::Result<bool> {
        if session.runtime == Runtime::Agy
            && let Some(id) = self.store.session_host(&session.session_id)?
        {
            return Ok(advance(
                &Paths::new(&self.home),
                &id,
                &session.session_id,
                Signal::Delivery,
                &self.work,
            )?
            .is_some());
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AgyBootstrap::*;
    use Signal::*;

    fn advance(
        paths: &Paths,
        id: &EventId,
        session: &str,
        signal: Signal,
    ) -> std::io::Result<Option<AgyBootstrap>> {
        super::advance(paths, id, session, signal, &Notify::new())
    }

    #[test]
    fn only_a_named_new_host_can_terminate_retries_until_stop() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let paths = Paths::new(root.path());
        let id = EventId::new();
        std::fs::create_dir_all(crate::host::directory(&paths, &id))?;
        let sid = "agy:one";
        let next = |signal| advance(&paths, &id, sid, signal);
        assert_eq!(next(BootstrapPrompt)?, None); // bare or restored
        register(&paths, &id, sid, false)?;
        assert_eq!(
            advance(&paths, &EventId::new(), sid, BootstrapPrompt)?,
            None
        );
        assert_eq!(advance(&paths, &id, "agy:other", BootstrapPrompt)?, None);
        assert_eq!(next(Delivery)?, Some(Hold));
        assert_eq!(next(Start)?, Some(Hold));
        assert_eq!(next(BootstrapPrompt)?, Some(Terminate));
        assert_eq!(next(BootstrapPrompt)?, Some(Terminate));
        assert_eq!(next(Prompt)?, Some(Hold));
        assert_eq!(next(Delivery)?, Some(Hold));
        assert_eq!(next(Stop)?, Some(Hold));
        assert_eq!(next(Delivery)?, None);
        assert_eq!(next(Stop)?, Some(Hold));
        assert_eq!(next(BootstrapPrompt)?, Some(Hold));
        assert_eq!(next(Prompt)?, Some(FirstTurn));
        assert_eq!(next(Prompt)?, None);
        assert_eq!(next(BootstrapPrompt)?, Some(Hold));
        assert_eq!(next(Stop)?, None);
        Ok(())
    }

    #[test]
    fn stray_stop_and_early_user_input_do_not_release_work() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let paths = Paths::new(root.path());
        let id = EventId::new();
        std::fs::create_dir_all(crate::host::directory(&paths, &id))?;
        register(&paths, &id, "agy:early", false)?;
        let next = |signal| advance(&paths, &id, "agy:early", signal);
        for signal in [Stop, Delivery, Prompt, Start, Delivery] {
            assert_eq!(next(signal)?, Some(Hold));
        }
        assert_eq!(next(Stop)?, Some(Hold));
        assert_eq!(next(Delivery)?, Some(Hold));
        assert_eq!(next(BootstrapPrompt)?, Some(Terminate));
        assert_eq!(next(Delivery)?, Some(Hold));
        assert_eq!(next(Stop)?, Some(Hold));
        assert_eq!(next(Delivery)?, None);
        assert_eq!(next(Prompt)?, Some(FirstTurn));
        Ok(())
    }

    #[test]
    fn restart_recovers_an_offline_termination_only_after_local_stop() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let paths = Paths::new(root.path());
        let id = EventId::new();
        let dir = crate::host::directory(&paths, &id);
        std::fs::create_dir_all(&dir)?;
        register(&paths, &id, "agy:offline", false)?;
        let next = |signal| advance(&paths, &id, "agy:offline", signal);
        crate::host::arm_agy_bootstrap(&paths, &id)?;
        crate::host::update_local_seed(&paths, &id, "offline", SeedState::Terminating)?;
        assert_eq!(next(Delivery)?, Some(Hold));
        // An earlier Stop reordered behind the seed cannot complete it before local Stop.
        assert_eq!(next(Stop)?, Some(Hold));
        assert_eq!(next(Delivery)?, Some(Hold));
        assert_eq!(next(BootstrapPrompt)?, Some(Terminate));
        crate::host::update_local_seed(&paths, &id, "offline", SeedState::Stopped)?;
        assert_eq!(next(BootstrapPrompt)?, Some(Hold));
        assert_eq!(next(Prompt)?, Some(FirstTurn));
        Ok(())
    }

    #[test]
    fn restored_work_waits_for_both_stop_and_tool_discovery() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let paths = Paths::new(root.path());
        for (input, action) in [(Prompt, Warming), (Wake, TerminateWake)] {
            let id = EventId::new();
            let dir = crate::host::directory(&paths, &id);
            std::fs::create_dir_all(&dir)?;
            let pending = dir.join(crate::host::AGY_MCP_PENDING);
            crate::host::write_metadata(&pending, [])?;
            register(&paths, &id, "agy:idle", true)?;
            let path = dir.join(FILE);
            let mut gate: Gate = serde_json::from_str(&crate::host::read_metadata(&path)?)?;
            gate.deadline = 0; // long idle before discovery even starts
            crate::host::write_metadata(&path, serde_json::to_vec(&gate)?)?;
            let next = |signal| advance(&paths, &id, "agy:idle", signal);
            assert_eq!(next(Delivery)?, None);
            assert_eq!(next(input)?, Some(action));
            assert_eq!(next(Prompt)?, Some(Hold));
            assert_eq!(next(Stop)?, Some(Hold));
            assert_eq!(next(Delivery)?, Some(Hold));
            std::fs::remove_file(pending)?;
            assert_eq!(next(Delivery)?, None);
            assert_eq!(next(Wake)?, Some(FirstTurn));
            assert_eq!(next(Prompt)?, None);
        }
        Ok(())
    }

    #[test]
    fn expiry_releases_delivery_even_without_input() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let paths = Paths::new(root.path());
        let id = EventId::new();
        let dir = crate::host::directory(&paths, &id);
        std::fs::create_dir_all(&dir)?;
        crate::host::write_metadata(dir.join(crate::host::AGY_MCP_PENDING), [])?;
        for seed in [SeedState::Unseen, SeedState::Terminating] {
            let gate = Gate {
                session: "agy:lost".to_owned(),
                restore: false,
                seed,
                delivery_released: false,
                expired: false,
                first_turn_reported: false,
                deadline: 0,
            };
            crate::host::write_metadata(dir.join(FILE), serde_json::to_vec(&gate)?)?;
            let work = Notify::new();
            let next = |signal| super::advance(&paths, &id, &gate.session, signal, &work);
            assert_eq!(next(Delivery)?, None);
            assert!(futures::FutureExt::now_or_never(work.notified()).is_some());
            assert_eq!(next(Start)?, Some(Hold));
            assert_eq!(next(Prompt)?, Some(FirstTurn));
            if seed == SeedState::Unseen {
                assert_eq!(next(Stop)?, None);
            }
            assert_eq!(next(Delivery)?, None);
            assert_eq!(next(Prompt)?, None);
            if seed == SeedState::Unseen {
                assert_eq!(next(Stop)?, None);
            }
            assert_eq!(next(BootstrapPrompt)?, Some(Terminate));
            assert_eq!(next(BootstrapPrompt)?, Some(Terminate));
            assert_eq!(next(Stop)?, Some(Hold));
            assert_eq!(next(BootstrapPrompt)?, Some(Hold));
            assert_eq!(next(Prompt)?, None);
            assert_eq!(next(Stop)?, None);
        }
        Ok(())
    }
}
