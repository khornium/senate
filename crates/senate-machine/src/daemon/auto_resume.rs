//! `resume_on_start`: when the daemon starts, bring back each hosted
//! session recorded paused (a graceful `senate session stop`, or
//! `pause_on_shutdown`), and record why each did or did not come back.
//!
//! # Rules
//!
//! - **Senate's own record only.** A session is relaunched from what Senate
//!   recorded when it launched it ([`HostedModel`], and for ACP the
//!   session's own launch record), never from a command a program reported.
//! - **Once per pause.** The try is claimed in the state database before
//!   anything starts ([`crate::state::Store::claim_auto_resume`]). A pause
//!   that was tried, whatever came of it (even a daemon that died
//!   mid-launch), is never tried again by a later start: it is reported
//!   `already_attempted` and waits for `senate session resume`. A later
//!   pause of the same session is a new one.
//! - **No permission skips unasked.** The relaunch leaves out the launch
//!   record's permission-skipping flags ([`strip_permission_skips`]) unless
//!   `resume_keep_permission_skips`, and records each it left out.
//! - **Observable.** Each paused session gets a record
//!   ([`AutoResume`]): `resumed`, `already_attempted`, `disabled`,
//!   `dir_missing`, `already_running` or `failed:<summary>`, shown by
//!   `senate status`. The records of sessions no longer paused are
//!   forgotten at the next start.

use super::*;
use crate::ipc::{AcpLaunch, AutoResume, AutoResumeOutcome, HostedModel};
use crate::state::Paused;
use chrono::Utc;

/// Flags that skip a runtime's permission prompts or sandbox, alone.
const SKIP_FLAGS: &[&str] = &[
    "--dangerously-skip-permissions",
    "--allow-dangerously-skip-permissions",
    "--dangerously-bypass-approvals-and-sandbox",
    "--yolo",
];

/// Flags that skip them with one value (`--flag value` or `--flag=value`).
const SKIP_VALUES: &[(&str, &str)] = &[
    ("--permission-mode", "bypassPermissions"),
    ("--approval-mode", "yolo"),
    ("--ask-for-approval", "never"),
    ("--sandbox", "danger-full-access"),
];

/// A failure's summary is at most this many characters.
const SUMMARY_CHARS: usize = 160;

/// `command` without its permission-skipping flags, and those flags as they
/// were written. The program (the first word) is never touched.
pub(super) fn strip_permission_skips(command: &[String]) -> (Vec<String>, Vec<String>) {
    let mut kept = Vec::with_capacity(command.len());
    let mut dropped = Vec::new();
    let mut words = command.iter().enumerate().peekable();
    while let Some((i, word)) = words.next() {
        if i == 0 {
            kept.push(word.clone());
            continue;
        }
        let name = word.split_once('=').map_or(word.as_str(), |(name, _)| name);
        if SKIP_FLAGS.contains(&name) {
            dropped.push(word.clone());
            continue;
        }
        if let Some((_, value)) = SKIP_VALUES.iter().find(|(flag, _)| *flag == name) {
            match word.split_once('=') {
                Some((_, given)) if given == *value => {
                    dropped.push(word.clone());
                    continue;
                }
                None if words
                    .peek()
                    .is_some_and(|(_, next)| next.as_str() == *value) =>
                {
                    let (_, next) = words.next().expect("peeked");
                    dropped.push(format!("{word} {next}"));
                    continue;
                }
                _ => {}
            }
        }
        kept.push(word.clone());
    }
    (kept, dropped)
}

/// `acp` without what lets the agent act unasked: its command's
/// permission-skipping flags and an `allow_all` permission mode (which
/// becomes `ask`). `None` when it has none of them.
pub(super) fn without_permission_skips(acp: &AcpLaunch) -> Option<(AcpLaunch, Vec<String>)> {
    let (command, mut dropped) = strip_permission_skips(&acp.command);
    let allow_all = acp.permission_mode == Some(senate_acp::PermissionMode::AllowAll);
    if allow_all {
        dropped.push("--permission-mode allow_all".to_owned());
    }
    if dropped.is_empty() {
        return None;
    }
    let mut safe = acp.clone();
    safe.command = command;
    // Set, never left out: an empty override would fall back to the record.
    if allow_all || safe.permission_mode.is_none() {
        safe.permission_mode = Some(senate_acp::PermissionMode::Ask);
    }
    Some((safe, dropped))
}

/// One line of an error, at most [`SUMMARY_CHARS`] characters.
fn summary(message: &str) -> String {
    let line = message.lines().next().unwrap_or_default().trim();
    let mut out: String = line.chars().take(SUMMARY_CHARS).collect();
    if line.chars().count() > SUMMARY_CHARS {
        out.push('…');
    }
    out
}

impl Shared {
    /// At start: try each session recorded paused once (or, with
    /// `resume_on_start` off, record why it stays down).
    pub(super) async fn auto_resume_on_start(&self) {
        if let Err(error) = self.store.forget_settled_auto_resumes() {
            tracing::warn!(%error, "forgetting settled auto-resume records");
        }
        let paused = match self.active_paused().await {
            Ok(paused) => paused,
            Err(error) => {
                tracing::warn!(%error, "reading paused sessions to resume");
                return;
            }
        };
        for p in paused.into_iter().filter(|p| p.phase.is_none()) {
            let Some(record) = self.auto_resume_one(&p).await else {
                continue;
            };
            match record.outcome {
                AutoResumeOutcome::Resumed | AutoResumeOutcome::AlreadyRunning => {
                    tracing::info!(senator = %p.agent, reason = %record.reason(), dropped = ?record.dropped, "auto-resume");
                }
                AutoResumeOutcome::Disabled => {
                    tracing::debug!(senator = %p.agent, "auto-resume is off");
                }
                _ => {
                    tracing::warn!(senator = %p.agent, reason = %record.reason(), "auto-resume did not bring a paused session back");
                }
            }
            if let Err(error) = self.store.record_auto_resume(&record) {
                tracing::warn!(senator = %p.agent, %error, "recording an auto-resume");
            }
        }
    }

    /// What this start does with `paused`: `None` leaves its record as it
    /// is (off, and an earlier start already tried this pause).
    async fn auto_resume_one(&self, paused: &Paused) -> Option<AutoResume> {
        let record = |outcome, detail: Option<String>, dropped: Vec<String>| AutoResume {
            agent: paused.agent.clone(),
            paused_at: paused.paused_at,
            at: Utc::now(),
            outcome,
            detail,
            dropped,
        };
        if !self.config.resume_on_start {
            return match self.store.auto_resume(&paused.agent) {
                Ok(Some(earlier))
                    if earlier.paused_at.timestamp_millis()
                        == paused.paused_at.timestamp_millis()
                        && earlier.outcome != AutoResumeOutcome::Disabled =>
                {
                    None
                }
                _ => Some(record(AutoResumeOutcome::Disabled, None, Vec::new())),
            };
        }
        match self.store.claim_auto_resume(paused, Utc::now()) {
            Ok(None) => {}
            Ok(Some(earlier)) => {
                let detail = match earlier.outcome {
                    AutoResumeOutcome::AlreadyAttempted => earlier.detail,
                    _ => Some(earlier.reason()),
                };
                return Some(record(
                    AutoResumeOutcome::AlreadyAttempted,
                    detail,
                    earlier.dropped,
                ));
            }
            Err(error) => {
                // Unclaimed: not tried, so that it can never loop.
                return Some(record(
                    AutoResumeOutcome::Failed,
                    Some(summary(&format!("claiming the try: {error}"))),
                    Vec::new(),
                ));
            }
        }
        let name = AliasName::bare(paused.agent.clone());
        let target = match self.resolve_restore(&name, None).await {
            Ok(target) => target,
            Err(error) => {
                return Some(record(
                    AutoResumeOutcome::Failed,
                    Some(summary(&error.message)),
                    Vec::new(),
                ));
            }
        };
        let paths = Paths::new(&self.home);
        if let Err(error) = self.recover_dead_codex_host(&target.session).await {
            return Some(record(
                AutoResumeOutcome::Failed,
                Some(summary(&error.message)),
                Vec::new(),
            ));
        }
        if let Ok(Some(host)) = self.store.session_host(&target.session.session_id)
            && crate::host::running(&paths, &host).unwrap_or(false)
        {
            // It outlived the daemon: it never stopped, so it is not paused.
            if let Err(error) = self.store.clear_paused(&paused.agent) {
                tracing::warn!(senator = %paused.agent, %error, "clearing a running session's pause");
            }
            return Some(record(AutoResumeOutcome::AlreadyRunning, None, Vec::new()));
        }
        if let Some(dir) = self.missing_directory(&target.session) {
            return Some(record(
                AutoResumeOutcome::DirMissing,
                Some(dir.display().to_string()),
                Vec::new(),
            ));
        }
        let (model, dropped) = match without_permission_skips(&target.model.acp) {
            Some((acp, dropped)) if !self.config.resume_keep_permission_skips => (
                HostedModel {
                    acp,
                    ..HostedModel::default()
                },
                dropped,
            ),
            _ => (HostedModel::default(), Vec::new()),
        };
        match self.resume_with(&name, model).await {
            Ok(_) => Some(record(AutoResumeOutcome::Resumed, None, dropped)),
            Err(error) => Some(record(
                AutoResumeOutcome::Failed,
                Some(summary(&error.message)),
                dropped,
            )),
        }
    }

    /// The directory `session` would resume in, when it is gone: its
    /// managed worktree, else where it ran (an agy session falls back to its
    /// repository's root, as a restore does).
    fn missing_directory(&self, session: &Session) -> Option<PathBuf> {
        let dir = match self.store.managed_worktree(&session.session_id) {
            Ok(Some(tree)) => tree.path,
            _ => session.cwd.clone(),
        };
        if dir.is_dir()
            || (session.runtime == Runtime::Agy
                && session.git_root.as_ref().is_some_and(|root| root.is_dir()))
        {
            return None;
        }
        Some(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn permission_skipping_flags_are_left_out_and_named() {
        let (kept, dropped) = strip_permission_skips(&words(
            "gemini --experimental-acp --yolo --model pro --approval-mode yolo \
             --dangerously-skip-permissions --permission-mode=bypassPermissions \
             --sandbox danger-full-access --ask-for-approval=never \
             --dangerously-bypass-approvals-and-sandbox",
        ));
        assert_eq!(kept, words("gemini --experimental-acp --model pro"));
        assert_eq!(
            dropped,
            vec![
                "--yolo",
                "--approval-mode yolo",
                "--dangerously-skip-permissions",
                "--permission-mode=bypassPermissions",
                "--sandbox danger-full-access",
                "--ask-for-approval=never",
                "--dangerously-bypass-approvals-and-sandbox",
            ]
        );
    }

    /// A review mode is a safe value: what a hosted session's mode adds to
    /// its command survives the strip whole, in every mode and runtime.
    #[test]
    fn a_review_modes_flags_are_never_stripped() {
        use crate::ipc::HostedRuntime;
        use crate::review_mode::ReviewMode;
        for runtime in [
            HostedRuntime::Claude,
            HostedRuntime::Codex,
            HostedRuntime::Agy,
            HostedRuntime::Acp,
        ] {
            for mode in ReviewMode::ALL {
                let mut command = vec!["program".to_owned()];
                command.extend(mode.runtime_args(runtime));
                let (kept, dropped) = strip_permission_skips(&command);
                assert_eq!(kept, command, "{runtime:?} {mode}");
                assert!(dropped.is_empty(), "{runtime:?} {mode}: {dropped:?}");
                // And no mode is one of the flags that skip review.
                for word in &command[1..] {
                    assert!(!word.contains("bypass") && !word.contains("danger"));
                    assert!(!word.contains("never") && !word.contains("yolo"));
                }
            }
        }
    }

    #[test]
    fn safe_values_and_the_program_are_kept() {
        let command = words(
            "--yolo --permission-mode plan --sandbox workspace-write --approval-mode=default \
             --ask-for-approval",
        );
        let (kept, dropped) = strip_permission_skips(&command);
        assert_eq!(kept, command, "the first word is the program");
        assert!(dropped.is_empty());
    }

    #[test]
    fn an_allow_all_acp_launch_asks_again() {
        let acp = AcpLaunch {
            command: words("opencode acp"),
            agent: None,
            permission_mode: Some(senate_acp::PermissionMode::AllowAll),
            trust_senate_tools: true,
        };
        let (safe, dropped) = without_permission_skips(&acp).unwrap();
        assert_eq!(safe.permission_mode, Some(senate_acp::PermissionMode::Ask));
        assert_eq!(safe.command, acp.command);
        assert!(safe.trust_senate_tools, "Senate's own tools only");
        assert_eq!(dropped, vec!["--permission-mode allow_all"]);

        // Only a flag: still an override, never the record again.
        let acp = AcpLaunch {
            command: words("agent --yolo"),
            ..AcpLaunch::default()
        };
        let (safe, dropped) = without_permission_skips(&acp).unwrap();
        assert!(!safe.is_empty());
        assert_eq!(safe.command, words("agent"));
        assert_eq!(dropped, vec!["--yolo"]);

        let plain = AcpLaunch {
            command: words("opencode acp"),
            permission_mode: Some(senate_acp::PermissionMode::AutoEdits),
            ..AcpLaunch::default()
        };
        assert_eq!(without_permission_skips(&plain), None);
        assert_eq!(without_permission_skips(&AcpLaunch::default()), None);
    }

    #[test]
    fn a_failure_is_summed_up_in_a_line() {
        assert_eq!(summary("no such agent\nmore"), "no such agent");
        let long = "x".repeat(SUMMARY_CHARS + 5);
        assert_eq!(summary(&long).chars().count(), SUMMARY_CHARS + 1);
    }
}
