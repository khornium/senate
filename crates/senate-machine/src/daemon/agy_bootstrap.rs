//! A new native agy is started and named by Launches. Once the conversation
//! is known, persist its gate before publishing the binding. A daemon restart
//! must preserve the decision until the seed invocation stops. No marker means
//! normal operation (including restores, older hosts and bare terminals).
use super::*;
use crate::ipc::AgyBootstrap;
use serde::{Deserialize, Serialize};

const FILE: &str = "agy-bootstrap.json";
const TIMEOUT: i64 = 30;
static TRANSITION: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
enum Phase {
    Pending,
    Terminating,
    EarlyTurn,
    Expired,
    Idle,
}

#[derive(Serialize, Deserialize)]
struct Gate {
    session: String,
    phase: Phase,
    deadline: i64,
}

pub(super) fn register(paths: &Paths, id: &EventId, session: &str) -> std::io::Result<()> {
    let gate = Gate {
        session: session.to_owned(),
        phase: Phase::Pending,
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
    Prompt,
    Stop,
}

fn advance(
    paths: &Paths,
    id: &EventId,
    session: &str,
    signal: Signal,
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
    let previous = gate.phase;
    // Stop may have run locally during a daemon outage. An unsolicited
    // Stop cannot complete a gate which has never observed a prompt.
    let stopped = crate::host::agy_stopped(paths, id);
    if previous == Phase::Pending && crate::host::agy_terminated_offline(paths, id) {
        gate.phase = Phase::Terminating;
    }
    if (gate.phase == Phase::Terminating && (stopped || matches!(signal, Stop)))
        || (gate.phase == Phase::EarlyTurn && matches!(signal, Stop))
    {
        gate.phase = Phase::Idle;
    } else if !matches!(previous, Phase::Idle | Phase::Expired)
        && chrono::Utc::now().timestamp() >= gate.deadline
    {
        tracing::warn!(%id, "agy bootstrap timed out, check scoped hooks and agy version / agy 启动超时，请检查工作区钩子和版本");
        gate.phase = Phase::Expired;
    }
    let action = match (gate.phase, signal) {
        (Phase::Idle, Delivery) => None,
        (Phase::Idle, BootstrapPrompt) => Some(Hold),
        (_, BootstrapPrompt) if stopped => Some(Hold),
        (Phase::Pending, BootstrapPrompt) => {
            gate.phase = Phase::Terminating;
            Some(Terminate)
        }
        // Retry the same decision even if the first IPC reply was lost.
        (_, BootstrapPrompt) => Some(Terminate),
        (Phase::Pending, Prompt) => {
            gate.phase = Phase::EarlyTurn;
            Some(Hold)
        }
        // Expiry permits recovery on genuine input only. A delivery
        // check, repeated SessionStart or late seed cannot claim work.
        (Phase::Idle | Phase::Expired, Prompt) => {
            std::fs::remove_file(path)?;
            return Ok(Some(FirstTurn));
        }
        _ => Some(Hold),
    };
    if gate.phase != previous {
        crate::host::write_metadata(&path, serde_json::to_vec(&gate)?)?;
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
            HookEvent::UserPromptSubmit => Signal::Prompt,
        };
        advance(&paths, id, &report.session_id, signal).map_err(IpcError::internal)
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

    #[test]
    fn only_a_named_new_host_can_terminate_retries_until_stop() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let paths = Paths::new(root.path());
        let id = EventId::new();
        std::fs::create_dir_all(crate::host::directory(&paths, &id))?;
        let sid = "agy:one";
        let next = |signal| advance(&paths, &id, sid, signal);
        assert_eq!(next(BootstrapPrompt)?, None); // bare or restored
        register(&paths, &id, sid)?;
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
        assert_eq!(next(BootstrapPrompt)?, None);
        assert_eq!(next(Stop)?, None);
        Ok(())
    }

    #[test]
    fn stray_stop_and_early_user_input_do_not_release_work() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let paths = Paths::new(root.path());
        let id = EventId::new();
        std::fs::create_dir_all(crate::host::directory(&paths, &id))?;
        register(&paths, &id, "agy:early")?;
        let next = |signal| advance(&paths, &id, "agy:early", signal);
        for signal in [Stop, Delivery, Prompt, Start, Delivery] {
            assert_eq!(next(signal)?, Some(Hold));
        }
        assert_eq!(next(Stop)?, Some(Hold));
        assert_eq!(next(BootstrapPrompt)?, Some(Hold));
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
        register(&paths, &id, "agy:offline")?;
        let next = |signal| advance(&paths, &id, "agy:offline", signal);
        crate::host::write_metadata(dir.join("agy-bootstrap-local"), id.to_string())?;
        crate::host::record_agy_termination(&paths, &id)?;
        assert_eq!(next(Delivery)?, Some(Hold));
        crate::host::stop_agy_bootstrap(&paths, &id)?;
        assert_eq!(next(BootstrapPrompt)?, Some(Hold));
        assert_eq!(next(Prompt)?, Some(FirstTurn));
        Ok(())
    }

    #[test]
    fn expiry_holds_delivery_until_genuine_input() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let paths = Paths::new(root.path());
        let id = EventId::new();
        let dir = crate::host::directory(&paths, &id);
        std::fs::create_dir_all(&dir)?;
        for phase in [Phase::Pending, Phase::Terminating, Phase::EarlyTurn] {
            let gate = Gate {
                session: "agy:lost".to_owned(),
                phase,
                deadline: 0,
            };
            crate::host::write_metadata(dir.join(FILE), serde_json::to_vec(&gate)?)?;
            let next = |signal| advance(&paths, &id, &gate.session, signal);
            assert_eq!(next(Delivery)?, Some(Hold));
            assert_eq!(next(BootstrapPrompt)?, Some(Terminate));
            assert_eq!(next(BootstrapPrompt)?, Some(Terminate));
            assert_eq!(next(Delivery)?, Some(Hold));
            assert_eq!(next(Prompt)?, Some(FirstTurn));
        }
        Ok(())
    }
}
