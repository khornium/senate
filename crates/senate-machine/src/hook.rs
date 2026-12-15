//! `senate hook <session-start|user-prompt-submit|session-end>`.
//!
//! Claude Code runs this with the hook JSON on stdin (`session_id`, `cwd`,
//! `transcript_path`, `hook_event_name`, `source`, `prompt`, `reason`, …) and
//! the session's environment, which carries `CLAUDE_CODE_MESSAGING_SOCKET`,
//! `CLAUDE_CODE_MESSAGING_TOKEN`, `CLAUDE_CODE_SESSION_ID` and `CLAUDE_PID`.
//!
//! The hooks are installed for the whole machine, so this runs in every
//! session of the runtime. The daemon serves the sessions Senate hosts and
//! the ones on record (`mcp__senate__join` puts one there); for any other
//! it answers nothing and the hook prints nothing, unless `senate.toml`
//! sets `[hooks] auto_register_unmanaged`.
//!
//! The hook registers or refreshes the session with the daemon, reporting
//! what decides which agent the session is ([`crate::agent`]):
//! `SENATE_AGENT` from its environment and the worktree's `.senate/agent`.
//! For
//! SessionStart and UserPromptSubmit, prints
//! `{"hookSpecificOutput":{"hookEventName":…,"additionalContext":…}}` when
//! something is waiting for the session.
//!
//! Claude's pid ties the session to its MCP shim (whose parent is Claude).
//! The hook measures its parent chain when `CLAUDE_PID` is missing or the
//! hook runs under a hosted Claude TUI. A parent shell
//! exits quickly, so the chain is not evidence of liveness.
//!
//! Codex runs the same hooks (`hook <event> --runtime codex`, from its
//! `config.toml`) inside the app-server, with the same input shape and the
//! same `hookSpecificOutput`; `session_id` is the Codex thread id. A Codex
//! session reports no socket, token, pids or `SENATE_AGENT` (the
//! app-server's environment belongs to none of its threads). Its context
//! carries the
//! orientation and brief only: queued messages reach it as turns through
//! the app-server, since Codex leaves hook context unanswered. Without `--runtime codex` a Codex hook
//! is recognised by its rollout transcript ([`detect_runtime`]).
//!
//! agy runs `hook session-start|user-prompt-submit --runtime agy` as its
//! SessionStart and PreInvocation hooks (scoped or globally installed):
//! camelCase input naming the root `conversationId`, and `injectSteps` for
//! output (`agy_output`). It takes what is waiting for it there, before
//! each model call. A Senate-hosted agy's hook also names its host
//! ([`crate::host::HOSTED_AGY_ENV`]): agy picks its own conversation ID, and
//! the host's launch learns it from that first hook.
//!
//! If daemon IPC fails, an authenticated fresh agy still terminates its
//! seed prompt. Other hook failures exit 0 with no output. A stalled stdin read has one
//! second, followed by up to 200 ms of best-effort diagnostics.
//! In a companion session (`SENATE_COMPANION` set, [`crate::companion`])
//! it does nothing at all.

use std::path::{Path, PathBuf};
use std::time::Duration;

use senate_host::harness::claude::approval_signal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::host_approval::observed_at;
use crate::ipc::{self, ClaudeApprovalSignal, HookEvent, HookReply, HookReport, Request};
use crate::session::{self, Runtime};
use senate_core::EventId;

mod diagnostics;
pub use diagnostics::{DROP_REPORT_BUDGET, STDIN_BUDGET, report_stdin_timeout};

/// How many pids above the hook are reported when measuring ancestry.
pub const ANCESTOR_DEPTH: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "snake_case")]
pub enum HookKind {
    SessionStart,
    #[cfg_attr(feature = "clap", value(alias = "pre-invocation"))]
    UserPromptSubmit,
    SessionEnd,
    HostedApproval,
    /// agy's `Stop`: the end of a turn, not of the conversation.
    Stop,
}

impl HookKind {
    /// The `hookEventName` Claude Code expects back.
    pub fn event_name(self) -> &'static str {
        match self {
            Self::SessionStart => "SessionStart",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::SessionEnd => "SessionEnd",
            Self::HostedApproval => "HostedApproval",
            Self::Stop => "Stop",
        }
    }
}

/// The parts of Claude Code's hook input the bridge reads.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct HookInput {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub transcript_path: Option<String>,
    #[serde(default)]
    pub hook_event_name: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgyHookInput {
    last_user_input: Option<String>,
    invocation_num: Option<u64>,
    initial_num_steps: Option<u64>,
    root_conversation_id: Option<String>,
    conversation_id: String,
    cwd: Option<PathBuf>,
    transcript_path: Option<String>,
    #[serde(default)]
    workspace_paths: Vec<PathBuf>,
}

pub(crate) const AGY_WAKE: &str = "agy-wake";
pub(crate) const AGY_BOOTSTRAP_INPUT: &str = "agy-bootstrap-input";

impl AgyHookInput {
    fn root(&self) -> bool {
        self.root_conversation_id
            .as_ref()
            .is_none_or(|id| id == &self.conversation_id)
    }

    fn bootstrap_input(&self) -> bool {
        // SessionStart hooks can replace lastUserInput. The first model
        // call of *every* turn is zero, so also require the armed host
        // below. Later turns have history even if the seed Stop was lost.
        self.root()
            && self.invocation_num.is_none_or(|n| n == 0)
            && self.initial_num_steps.is_none_or(|n| n <= 1)
    }

    /// The input as Claude Code's. `cwd` is `None` when agy gave none:
    /// its TUI (1.5.14) sends an empty `cwd` and no `workspacePaths`, while
    /// its print mode sends both.
    fn normalize(mut self) -> Option<HookInput> {
        let cwd = self
            .cwd
            .take()
            .filter(|cwd| !cwd.as_os_str().is_empty())
            .or_else(|| (self.workspace_paths.len() == 1).then(|| self.workspace_paths.remove(0)));
        if cwd.as_ref().is_some_and(|cwd| !cwd.is_absolute()) {
            return None;
        }
        Some(HookInput {
            session_id: Some(session::agy_session_key(&self.conversation_id)?),
            source: (self.root()
                && self.invocation_num.is_none_or(|n| n == 0)
                && self.last_user_input.as_deref().map(str::trim)
                    == Some(crate::host::control::WAKE_LINE))
            .then(|| AGY_WAKE.to_owned()),
            cwd,
            transcript_path: self.transcript_path,
            ..HookInput::default()
        })
    }
}

/// What the hook reads from its environment.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct HookEnv {
    pub socket: Option<PathBuf>,
    pub token: Option<String>,
    pub claude_pid: Option<u32>,
    pub session_id: Option<String>,
    /// `SENATE_AGENT`: the agent name this session pins.
    pub agent: Option<String>,
}

impl std::fmt::Debug for HookEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HookEnv")
            .field("session_id", &self.session_id)
            .field("claude_pid", &self.claude_pid)
            .finish_non_exhaustive()
    }
}

/// Whether a hook JSON payload (or its Codex rollout transcript) belongs to an
/// internal subagent (such as Codex's `guardian` / child subagent or Claude
/// Code's subagent) that must never register as an interactive Senate senator.
fn is_subagent_hook(raw: &Value, runtime: Runtime, transcript_path: Option<&str>) -> bool {
    let nonempty_str = |key: &str| {
        raw.get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    };
    if nonempty_str("agent_id") || nonempty_str("parent_session_id") {
        return true;
    }
    for flag in ["subagent", "is_subagent"] {
        if let Some(v) = raw.get(flag)
            && !v.is_null()
            && v != &Value::Bool(false)
        {
            return true;
        }
    }
    if let Some(source) = raw.get("source")
        && is_subagent_source(source)
    {
        return true;
    }
    if runtime == Runtime::Codex
        && let Some(path) = transcript_path
        && codex_rollout_is_subagent(Path::new(path))
    {
        return true;
    }
    false
}

fn is_subagent_source(source: &Value) -> bool {
    match source {
        Value::String(s) => {
            let lower = s.to_ascii_lowercase();
            lower.contains("subagent") || lower == "guardian"
        }
        Value::Object(map) => map.contains_key("subagent"),
        _ => false,
    }
}

/// Peek the first line of a Codex rollout JSONL (`session_meta`) and check
/// whether `payload.source` marks it as a subagent (e.g. `{"subagent":{"other":"guardian"}}`).
fn codex_rollout_is_subagent(path: &Path) -> bool {
    use std::io::{BufRead, BufReader, Read};
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut reader = BufReader::new(file.take(8192));
    let mut first = String::new();
    if reader.read_line(&mut first).is_err() || first.trim().is_empty() {
        return false;
    }
    let Ok(meta) = serde_json::from_str::<Value>(&first) else {
        return false;
    };
    if meta.get("type").and_then(Value::as_str) != Some("session_meta") {
        return false;
    }
    meta.get("payload")
        .and_then(|p| p.get("source"))
        .is_some_and(is_subagent_source)
}

/// Codex hook input looks like Claude Code's; what tells them apart is the
/// transcript, a Codex rollout file (`…/sessions/…/rollout-<ts>-<thread>.jsonl`).
pub fn detect_runtime(input: &HookInput) -> Runtime {
    let rollout = input
        .transcript_path
        .as_deref()
        .and_then(|p| Path::new(p).file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"));
    if rollout {
        Runtime::Codex
    } else {
        Runtime::Claude
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

impl HookEnv {
    /// The pid comes only from `CLAUDE_PID`. The hook's parent may be a
    /// short-lived `sh -c` wrapper, and a wrong pid would get the session
    /// marked stale; with no pid, liveness rests on the inbox socket alone.
    ///
    /// A process confined to a test's directory ([`crate::testenv`]) takes
    /// no inbox socket from outside it, nor its token.
    pub fn from_process() -> Self {
        let socket = env_nonempty("CLAUDE_CODE_MESSAGING_SOCKET").map(PathBuf::from);
        let (socket, token) = match socket {
            Some(socket) if !crate::testenv::confined(&socket) => {
                eprintln!(
                    "senate hook: ignoring the inbox socket {}: outside the directory this \
                     process is confined to",
                    socket.display()
                );
                (None, None)
            }
            socket => (socket, env_nonempty("CLAUDE_CODE_MESSAGING_TOKEN")),
        };
        Self {
            socket,
            token,
            claude_pid: env_nonempty("CLAUDE_PID").and_then(|p| p.parse().ok()),
            session_id: env_nonempty("CLAUDE_CODE_SESSION_ID"),
            agent: env_nonempty(crate::agent::AGENT_ENV),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct HookTimeouts {
    pub connect: Duration,
    pub request: Duration,
    pub git: Duration,
}

impl Default for HookTimeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_millis(300),
            request: Duration::from_secs(2),
            git: Duration::from_millis(800),
        }
    }
}

/// The JSON line to print, if any.
pub fn output_for(kind: HookKind, context: &str) -> String {
    json!({
        "hookSpecificOutput": {
            "hookEventName": kind.event_name(),
            "additionalContext": context,
        }
    })
    .to_string()
}

fn terminate_agy() -> String {
    json!({"terminationBehavior":"terminate"}).to_string()
}

// Environment pins are necessary but cannot authenticate a caller alone.
fn local_agy(socket: &Path, input: &AgyHookInput) -> Option<(crate::Paths, EventId)> {
    input.root().then(|| verified_agy_host(socket))?
}

pub(crate) fn verified_agy_host(socket: &Path) -> Option<(crate::Paths, EventId)> {
    let paths = crate::Paths::new(socket.parent()?);
    let id = env_nonempty(crate::host::HOSTED_AGY_ENV)?.parse().ok()?;
    let home = std::env::var_os(crate::paths::HOSTED_HOME_ENV).filter(|v| !v.is_empty())?;
    if !crate::paths::same_home(Path::new(&home), paths.home()) {
        return None;
    }
    let actor = crate::host::actor_owner(&paths, &id)?;
    let ancestors = crate::kernel_process::ancestors(std::process::id(), ANCESTOR_DEPTH).ok()?;
    (ancestors.iter().any(|p| p.pid == actor.pid) && actor.live()).then_some((paths, id))
}

fn active_hosted_agy_seed(socket: &Path, input: &AgyHookInput) -> bool {
    input.bootstrap_input()
        && local_agy(socket, input).is_some_and(|(paths, id)| {
            session::agy_session_key(&input.conversation_id)
                .and_then(|key| Runtime::Agy.native_id(&key).map(str::to_owned))
                .is_some_and(|conv| crate::host::local_seed_active(&paths, &id, &conv))
        })
}

/// The hosted seed may have to wait for the launch to publish.
pub fn hosted_agy_seed(
    kind: HookKind,
    socket: &Path,
    stdin: &str,
    runtime: Option<Runtime>,
) -> bool {
    runtime == Some(Runtime::Agy)
        && kind == HookKind::UserPromptSubmit
        && !skip_hook(socket)
        && serde_json::from_str::<AgyHookInput>(stdin)
            .is_ok_and(|input| active_hosted_agy_seed(socket, &input))
}

fn record_seed(socket: &Path, stdin: &str) -> Option<String> {
    use crate::host::SeedState;
    let input: AgyHookInput = serde_json::from_str(stdin).ok()?;
    if !input.bootstrap_input() {
        return None;
    }
    let (paths, id) = local_agy(socket, &input)?;
    let key = session::agy_session_key(&input.conversation_id)?;
    let conversation = Runtime::Agy.native_id(&key)?;
    let state =
        crate::host::update_local_seed(&paths, &id, conversation, SeedState::Terminating).ok()?;
    (state == SeedState::Terminating).then(terminate_agy)
}

/// Recover a verified fresh seed when IPC or the entire hook times out.
pub fn timeout_fallback(
    kind: HookKind,
    socket: &Path,
    stdin: &str,
    runtime: Option<Runtime>,
) -> Option<String> {
    if kind != HookKind::UserPromptSubmit || runtime != Some(Runtime::Agy) || skip_hook(socket) {
        return None;
    }
    record_seed(socket, stdin)
}

/// What an agy hook prints: `injectSteps` for agy to add to the
/// conversation. A `systemMessage` step carries system authority there, so
/// only the identity Senate itself constructs goes in one. Everything else
/// the daemon hands back (the brief, messages from the log) is one
/// `userMessage` step, already framed as peer input, the way agy's own
/// `send-message` would put it.
fn agy_output(kind: HookKind, reply: &HookReply) -> Option<String> {
    if reply.agy_bootstrap == Some(ipc::AgyBootstrap::TerminateWake) {
        // An empty system step lets the restored TUI settle back to idle.
        return Some(json!({"injectSteps":[{"systemMessage":{"systemMessage":"","metadata":{"user_markdown":""}}}],"terminationBehavior":"terminate"}).to_string());
    }
    if reply.agy_bootstrap == Some(ipc::AgyBootstrap::Warming) {
        return reply.context.as_ref().map(|note| {
            json!({"injectSteps":[{"systemMessage":{"systemMessage":note}}]}).to_string()
        });
    }
    if kind == HookKind::UserPromptSubmit
        && reply.agy_bootstrap == Some(ipc::AgyBootstrap::Terminate)
    {
        return Some(terminate_agy());
    }
    let mut steps = Vec::new();
    if kind == HookKind::SessionStart
        && let Some(committee) = reply.session.committee()
    {
        let seat = senate_core::Address::senator(&reply.session.agent).in_text();
        let identity = format!("[senate] {committee} · {seat}");
        steps.push(json!({"systemMessage": {"systemMessage": identity}}));
    }
    if let Some(context) = reply.context.as_deref().filter(|c| !c.is_empty()) {
        steps.push(json!({"userMessage": context}));
    }
    (!steps.is_empty()).then(|| json!({"injectSteps": steps}).to_string())
}

/// agy's `Stop` hook. When something is waiting for the session as its turn
/// ends, keep the agent going: its next model call's PreInvocation hook
/// hands the messages over as a user message. The reason, which agy adds
/// as a system message, is Senate's own fixed text.
async fn turn_end(
    daemon_socket: &Path,
    stdin: &str,
    runtime: Option<Runtime>,
    timeouts: HookTimeouts,
) -> Option<String> {
    if skip_hook(daemon_socket) {
        return None;
    }
    let session_id = if runtime == Some(Runtime::Agy) {
        let input = serde_json::from_str::<AgyHookInput>(stdin).ok()?;
        if !input.root() {
            return None;
        }
        let key = session::agy_session_key(&input.conversation_id)?;
        if let Some((paths, id)) = local_agy(daemon_socket, &input)
            && let Err(error) = crate::host::update_local_seed(
                &paths,
                &id,
                Runtime::Agy.native_id(&key)?,
                crate::host::SeedState::Stopped,
            )
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(%id, %error, "ignoring unrelated local agy Stop");
        }
        key
    } else {
        let raw: Value = serde_json::from_str(stdin).ok()?;
        let input: HookInput = HookInput::deserialize(&raw).ok()?;
        let detected = runtime.unwrap_or_else(|| detect_runtime(&input));
        if is_subagent_hook(&raw, detected, input.transcript_path.as_deref()) {
            return None;
        }
        input.session_id?
    };
    let reply: ipc::WaitingReply = ipc::request(
        daemon_socket,
        &Request::Waiting { session_id },
        timeouts.connect,
        timeouts.request,
    )
    .await
    .ok()?;
    if !reply.unanswered.is_empty() {
        let threads = reply
            .unanswered
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        return Some(json!({
            "decision": if runtime == Some(Runtime::Agy) { "continue" } else { "block" },
            "reason": format!("[senate] Your relayed question is still open (thread {threads}). Use mcp__senate__answer on each thread to send your conclusion to the asker, or report progress with mcp__senate__status.")
        }).to_string());
    }
    (reply.waiting > 0).then(|| {
        json!({
            "decision": "continue",
            "reason": "[senate] New Senate messages arrived for this session. They are given to you next; read and act on them.",
        })
        .to_string()
    })
}

fn skip_hook(socket: &Path) -> bool {
    std::env::var_os(crate::companion::ENV_COMPANION).is_some()
        || std::env::var_os(crate::paths::HOSTED_HOME_ENV)
            .filter(|v| !v.is_empty())
            .is_some_and(|owner| {
                socket
                    .parent()
                    .is_none_or(|home| !crate::paths::same_home(Path::new(&owner), home))
            })
}

/// Run one hook against the daemon at `daemon_socket`. Returns the line to
/// print on stdout, or `None` (print nothing). Never fails.
pub async fn run(
    kind: HookKind,
    daemon_socket: &Path,
    stdin: &str,
    env: &HookEnv,
    timeouts: HookTimeouts,
) -> Option<String> {
    run_as(kind, daemon_socket, stdin, env, None, timeouts).await
}

/// [`run`] for a known runtime: `Some(Codex)` for `hook <event> --runtime codex`
/// (what `install` writes for Codex); `None` infers it from the input
/// ([`detect_runtime`]).
pub async fn run_as(
    kind: HookKind,
    daemon_socket: &Path,
    stdin: &str,
    env: &HookEnv,
    runtime: Option<Runtime>,
    timeouts: HookTimeouts,
) -> Option<String> {
    if skip_hook(daemon_socket) {
        return None;
    }
    if kind == HookKind::Stop {
        return turn_end(daemon_socket, stdin, runtime, timeouts).await;
    }
    if kind == HookKind::HostedApproval {
        // A tool result from a live host also refreshes its turn evidence.
        let request = prepare(kind, daemon_socket, stdin, env, runtime, timeouts.git).await?;
        let _: Value = ipc::request(daemon_socket, &request, timeouts.connect, timeouts.request)
            .await
            .ok()?;
        return None;
    }
    // Connect before asking git anything: a down daemon costs milliseconds.
    let offline = || timeout_fallback(kind, daemon_socket, stdin, runtime);
    let Ok(mut client) = ipc::IpcClient::connect(daemon_socket, timeouts.connect).await else {
        return offline();
    };
    let request = prepare(kind, daemon_socket, stdin, env, runtime, timeouts.git).await?;
    match kind {
        HookKind::SessionEnd => {
            let _: serde_json::Value = client.call(&request, timeouts.request).await.ok()?;
            None
        }
        _ => {
            // Nothing comes back for a session Senate does not serve.
            let Ok(Some(reply)) = client
                .call::<Option<HookReply>>(&request, timeouts.request)
                .await
            else {
                return offline();
            };
            if reply.session.runtime == Runtime::Agy {
                // The matching Stop might run while the daemon is down.
                if reply.agy_bootstrap == Some(ipc::AgyBootstrap::Terminate) {
                    let _ = record_seed(daemon_socket, stdin);
                }
                return agy_output(kind, &reply);
            }
            reply.context.map(|context| output_for(kind, &context))
        }
    }
}

/// Build a hook's IPC report without sending it.
pub async fn prepare(
    kind: HookKind,
    daemon_socket: &Path,
    stdin: &str,
    env: &HookEnv,
    runtime: Option<Runtime>,
    git_timeout: Duration,
) -> Option<Request> {
    // A companion session (a headless fork the daemon runs) is not an
    // interactive session: it must not register, nor take pushes.
    if skip_hook(daemon_socket) {
        return None;
    }
    if kind == HookKind::HostedApproval {
        let host_id = std::env::var(crate::host::HOSTED_CLAUDE_ENV)
            .ok()?
            .parse()
            .ok()?;
        let hook: Value = serde_json::from_str(stdin).ok()?;
        let signal = approval_signal(&hook)?;
        if matches!(signal, ClaudeApprovalSignal::Finished { .. }) {
            let paths = crate::paths::Paths::new(daemon_socket.parent()?);
            if !crate::host::approval_candidate(&paths, &host_id).exists()
                && !crate::host::running(&paths, &host_id).unwrap_or(false)
            {
                return None;
            }
        }
        return Some(Request::HostedClaudeApproval {
            host_id,
            at: observed_at(),
            session_id: hook.get("session_id")?.as_str()?.to_owned(),
            signal,
        });
    }
    let (input, raw_hook, fresh_agy_seed): (HookInput, Option<Value>, bool) =
        if runtime == Some(Runtime::Agy) {
            // Antigravity's Stop ends an invocation, not the conversation.
            if kind == HookKind::SessionEnd {
                return None;
            }
            let agy_input = serde_json::from_str::<AgyHookInput>(stdin).ok()?;
            let fresh_seed = kind == HookKind::UserPromptSubmit
                && active_hosted_agy_seed(daemon_socket, &agy_input);
            let mut input = agy_input.normalize()?;
            if fresh_seed {
                input.source = Some(AGY_BOOTSTRAP_INPUT.to_owned());
            }
            if input.cwd.is_none() {
                // agy runs its hooks in the directory of hooks.json; agy itself
                // runs where the session works.
                input.cwd = session::ancestor_cwd(git_timeout).await;
            }
            (input, None, fresh_seed)
        } else {
            let raw: Value = serde_json::from_str(stdin).ok()?;
            let input: HookInput = HookInput::deserialize(&raw).ok()?;
            (input, Some(raw), false)
        };
    let runtime = runtime.unwrap_or_else(|| detect_runtime(&input));
    if let Some(raw) = &raw_hook
        && is_subagent_hook(raw, runtime, input.transcript_path.as_deref())
    {
        return None;
    }
    // A Codex hook runs in the app-server, whose environment may carry a
    // Claude Code session's variables (a daemon started from inside one):
    // none of them describe this session.
    let empty_env = HookEnv::default();
    let env = match runtime {
        Runtime::Claude => env,
        Runtime::Codex | Runtime::Agy | Runtime::Acp => &empty_env,
    };
    let session_id = input.session_id.or_else(|| env.session_id.clone())?;
    // The Senate home is where the daemon's socket is.
    let home = crate::paths::Paths::new(daemon_socket.parent().unwrap_or(Path::new(".")));
    let request = match kind {
        HookKind::SessionEnd => {
            // The notes the daemon's last checkpoint reads belong to the
            // branch now checked out.
            if let Some(cwd) = input.cwd.clone() {
                let _ = session::gather_synced(&home, &cwd, git_timeout).await;
            }
            Request::SessionEnd {
                session_id,
                reason: input.reason,
            }
        }
        HookKind::SessionStart | HookKind::UserPromptSubmit => {
            let cwd = input.cwd.or_else(|| std::env::current_dir().ok())?;
            let event = if kind == HookKind::SessionStart {
                HookEvent::SessionStart
            } else {
                HookEvent::UserPromptSubmit
            };
            // A hosted agy's hook says which host it runs under; the
            // daemon checks that against the host's TUI among its ancestors.
            let host: Option<EventId> = (runtime == Runtime::Agy)
                .then(|| {
                    std::env::var(crate::host::HOSTED_AGY_ENV)
                        .ok()?
                        .parse()
                        .ok()
                })
                .flatten();
            let ancestors = async {
                if host.is_some() {
                    let parent = crate::kernel_process::parent_id();
                    return session::ancestor_pids(parent, ANCESTOR_DEPTH, git_timeout).await;
                }
                let in_host = std::env::var_os(crate::host::HOSTED_CLAUDE_ENV).is_some();
                if runtime != Runtime::Claude || (env.claude_pid.is_some() && !in_host) {
                    return Vec::new();
                }
                let parent = crate::kernel_process::parent_id();
                if env.claude_pid == Some(parent) {
                    return vec![parent];
                }
                session::ancestor_pids(parent, ANCESTOR_DEPTH, git_timeout).await
            };
            let facts = async {
                // Only an active fresh hosted seed skips branch context so it
                // cannot wait behind another hook's repository lock.
                if fresh_agy_seed {
                    session::GitFacts::default()
                } else {
                    session::gather_synced(&home, &cwd, git_timeout).await.0
                }
            };
            let (facts, ancestor_pids) = tokio::join!(facts, ancestors);
            Request::SessionHook(HookReport {
                event,
                session_id,
                cwd,
                transcript_path: input.transcript_path,
                source: input.source,
                branch: facts.branch,
                git_root: facts.toplevel,
                committee_file: facts.committee_file,
                socket: env.socket.clone(),
                token: env.token.clone(),
                claude_pid: env.claude_pid,
                ancestor_pids,
                runtime,
                agent_env: env.agent.clone(),
                agent_file: facts.agent_file,
                host,
            })
        }
        HookKind::HostedApproval | HookKind::Stop => return None,
    };
    Some(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Unix paths and programs; remote authority is Unix only.
    #[cfg(unix)]
    #[test]
    fn agy_input_without_a_directory_leaves_it_to_the_hook() {
        let id = "0b1f6e9a-2c3d-4e5f-8a9b-0c1d2e3f4a5b";
        let parse = |input: Value| {
            serde_json::from_value::<AgyHookInput>(input)
                .unwrap()
                .normalize()
        };
        // The TUI's input: an empty cwd and no workspace paths.
        let tui = parse(json!({"conversationId": id, "cwd": "", "workspacePaths": []})).unwrap();
        assert_eq!(tui.session_id.as_deref(), Some(&*format!("agy:{id}")));
        assert_eq!(tui.cwd, None);
        // Print mode's: the real one.
        let print = parse(json!({"conversationId": id, "cwd": "/w", "workspacePaths": ["/w"]}));
        assert_eq!(print.unwrap().cwd, Some(PathBuf::from("/w")));
        let one = parse(json!({"conversationId": id, "cwd": "", "workspacePaths": ["/x"]}));
        assert_eq!(one.unwrap().cwd, Some(PathBuf::from("/x")));
        assert!(parse(json!({"conversationId": id, "cwd": "rel"})).is_none());
    }

    #[test]
    fn output_shape() {
        let out: serde_json::Value =
            serde_json::from_str(&output_for(HookKind::UserPromptSubmit, "hi")).unwrap();
        assert_eq!(
            out,
            json!({"hookSpecificOutput":{"hookEventName":"UserPromptSubmit","additionalContext":"hi"}})
        );
    }

    #[test]
    fn codex_is_recognised_by_its_rollout_transcript() {
        let input = |t: Option<&str>| HookInput {
            transcript_path: t.map(Into::into),
            ..HookInput::default()
        };
        assert_eq!(
            detect_runtime(&input(Some(
                "/Users/b/.codex/sessions/2026/11/08/rollout-2026-11-08T23-24-12-01a1bbc2.jsonl"
            ))),
            Runtime::Codex
        );
        assert_eq!(
            detect_runtime(&input(Some("/Users/b/.claude/projects/x/6c58.jsonl"))),
            Runtime::Claude
        );
        assert_eq!(detect_runtime(&input(None)), Runtime::Claude);
    }

    #[tokio::test(start_paused = true)]
    async fn no_daemon_means_no_output() {
        let dir = tempfile::tempdir().unwrap();
        let stdin = r#"{"session_id":"s","cwd":"/","hook_event_name":"UserPromptSubmit"}"#;
        let started = tokio::time::Instant::now();
        let out = run(
            HookKind::UserPromptSubmit,
            &dir.path().join("bridge.sock"),
            stdin,
            &HookEnv::default(),
            HookTimeouts::default(),
        )
        .await;
        assert_eq!(out, None);
        assert_eq!(
            started.elapsed(),
            Duration::ZERO,
            "missing socket spent the IPC deadline"
        );
    }

    #[tokio::test]
    async fn garbage_input_means_no_output() {
        let dir = tempfile::tempdir().unwrap();
        let out = run(
            HookKind::SessionStart,
            &dir.path().join("bridge.sock"),
            "not json",
            &HookEnv::default(),
            HookTimeouts::default(),
        )
        .await;
        assert_eq!(out, None);
    }

    #[tokio::test]
    async fn subagent_hooks_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("bridge.sock");

        // Codex rollout with session_meta.payload.source.subagent (e.g. guardian).
        let rollout = dir.path().join("rollout-2026-12-10-01a25fb4.jsonl");
        std::fs::write(
            &rollout,
            r#"{"type":"session_meta","payload":{"id":"01a25fb4","source":{"subagent":{"other":"guardian"}}}}"#,
        )
        .unwrap();
        let codex_stdin = serde_json::json!({
            "session_id": "01a25fb4",
            "cwd": dir.path(),
            "transcript_path": rollout.display().to_string(),
            "hook_event_name": "SessionStart",
        })
        .to_string();
        assert!(
            prepare(
                HookKind::SessionStart,
                &sock,
                &codex_stdin,
                &HookEnv::default(),
                Some(Runtime::Codex),
                Duration::from_secs(1),
            )
            .await
            .is_none()
        );

        // Hook payload carrying agent_id or subagent source is also ignored.
        let claude_sub = serde_json::json!({
            "session_id": "sub-1",
            "cwd": dir.path(),
            "agent_id": "a123",
            "hook_event_name": "SessionStart",
        })
        .to_string();
        assert!(
            prepare(
                HookKind::SessionStart,
                &sock,
                &claude_sub,
                &HookEnv::default(),
                Some(Runtime::Claude),
                Duration::from_secs(1),
            )
            .await
            .is_none()
        );

        // Normal Codex rollout without subagent source still registers.
        let normal = dir.path().join("rollout-2026-12-10-normal.jsonl");
        std::fs::write(
            &normal,
            r#"{"type":"session_meta","payload":{"id":"normal-1","source":"cli"}}"#,
        )
        .unwrap();
        let normal_stdin = serde_json::json!({
            "session_id": "normal-1",
            "cwd": dir.path(),
            "transcript_path": normal.display().to_string(),
            "hook_event_name": "SessionStart",
        })
        .to_string();
        assert!(
            prepare(
                HookKind::SessionStart,
                &sock,
                &normal_stdin,
                &HookEnv::default(),
                Some(Runtime::Codex),
                Duration::from_secs(1),
            )
            .await
            .is_some()
        );
    }

    #[tokio::test]
    async fn bare_agy_single_space_prompt_still_gathers_git_facts() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("senate");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
        let stdin = serde_json::json!({
            "conversationId": "11111111-2222-4333-8444-555555555555",
            "cwd": repo,
            "lastUserInput": " ",
        })
        .to_string();
        let Some(Request::SessionHook(report)) = prepare(
            HookKind::UserPromptSubmit,
            &home.join("bridge.sock"),
            &stdin,
            &HookEnv::default(),
            Some(Runtime::Agy),
            Duration::from_secs(2),
        )
        .await
        else {
            panic!("expected SessionHook");
        };
        assert!(
            report.git_root.is_some(),
            "bare agy space prompt must retain git_root"
        );
    }
}
