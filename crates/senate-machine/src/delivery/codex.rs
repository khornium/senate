//! The Codex app-server adapter: push a batch into a Codex
//! thread as a second client of the app-server the developer's TUI
//! (`codex --remote`) is attached to.
//!
//! # Protocol, as observed against codex-cli 0.167
//!
//! The app-server's control socket (`codex app-server --listen unix://…`,
//! and the managed daemon of `codex app-server daemon start`) speaks
//! **WebSocket**, not newline-delimited JSON: an HTTP/1.1 upgrade, then one
//! JSON-RPC 2.0 message per text frame (the `jsonrpc` field is optional).
//! `codex app-server proxy` only tunnels bytes between stdio and that socket,
//! so the WebSocket framing is spoken through it too. [`ws`] is the minimal
//! client this needs.
//!
//! Per connection: `initialize` {clientInfo}, then the `initialized`
//! notification. Per push:
//!
//! 1. `thread/read` {threadId} → `thread.status.type`: `idle`, `active`
//!    (with `activeFlags`), `notLoaded` or `systemError`. A thread the
//!    app-server never loaded fails with `thread not loaded: <id>`.
//! 2. `idle` → `turn/start` {threadId, input: [{type: "text", text}]}.
//! 3. `active` → `thread/turns/list` {threadId, limit: 1, itemsView:
//!    "notLoaded"} (newest first) gives the running turn's id, then
//!    `turn/steer` {threadId, expectedTurnId, input}. A wrong id fails with
//!    `expected active turn id `x` but found `y``; a turn that ended
//!    meanwhile with `no active turn to steer`.
//! 4. A start or steer that fails is retried once from step 1.
//!
//! A thread stays loaded when the client that started it disconnects, and a
//! fresh connection may start or steer it without subscribing to it. (A
//! `turn/start` on a thread that is already active adds the input to the
//! running turn, so the race between step 1 and step 2 is harmless.)
//!
//! # Outcomes
//!
//! - Started or steered → `Injected`.
//! - The queried app-server does not have the thread loaded → `Unavailable`
//!   with `unreachable`. The session is marked stale until its next hook or
//!   a request from its verified native owner proves it is still active.
//! - No app-server, a protocol error, `systemError`, a timeout →
//!   `Unavailable`, not unreachable: the ladder's next rung holds the batch
//!   for the session and the daemon retries with backoff; each hook of the
//!   session retries it again. A Codex hook never hands items over as
//!   context: Codex leaves that context unanswered. A timeout
//!   after the request was written may mean the turn did start; the batch is
//!   then delivered twice rather than lost (at least once, as every path:
//!   [`crate::delivery`], "Delivery guarantee").
//!
//! The session-start brief needs no `thread/inject_items`: Codex runs the
//! SessionStart hook with the same `additionalContext` output as Claude Code.
//!
//! # A hosted thread's review mode, as observed against codex-cli 0.172
//!
//! The thread carries its approval policy, sandbox and approvals reviewer,
//! and that is where a hosted session's review mode
//! ([`crate::review_mode`]) is set, never on the hosted terminal's `codex
//! resume` command line:
//!
//! - `thread/start` takes `approvalPolicy`, `sandbox` (`read-only`,
//!   `workspace-write`) and `approvalsReviewer` (`user`, `auto_review`) and
//!   reports what is in force (`approvalPolicy`, `sandbox.type`,
//!   `approvalsReviewer`).
//! - `thread/resume` takes the same overrides, but only when it loads the
//!   thread: for a thread already loaded it ignores them, bypassing ones
//!   included (the app-server logs `thread/resume overrides ignored for
//!   loaded thread`). The daemon loads a hosted thread before its terminal
//!   resumes it, so the terminal's `-s`, `-a` or `--approve-for-me` would
//!   change nothing.
//! - `thread/settings/update` takes `approvalPolicy`, `approvalsReviewer`
//!   and `sandboxPolicy` (`{type: "readOnly" | "workspaceWrite"}`) for a
//!   loaded thread.
//! - A thread's sandbox is not restored when it is loaded again later (its
//!   reviewer is): a restore sets the mode again.
//! - The remote terminal sends no overrides on its `thread/resume`, and its
//!   `turn/start` for a turn a person types repeats the thread's approval
//!   policy, not `config.toml`'s: with `approval_policy = "never"` and
//!   `sandbox_mode = "danger-full-access"` configured, a typed turn left a
//!   `read-only` thread as it was.

pub use agentamer::harness::codex::ws;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use tokio::process::Child;

use super::{Batch, DeliveryAdapter, DeliveryOutcome};
use crate::review_mode::CodexReview;
use crate::session::{Runtime, Session};
use ws::WebSocket;

/// `clientInfo.name` the bridge introduces itself with.
pub const CLIENT_NAME: &str = "senate";

/// `[codex]` in `senate.toml`.
///
/// ```toml
/// [codex]
/// # Default: spawn `codex app-server proxy` (the managed daemon).
/// listen = "unix:///path/to/app-server.sock"
/// # The codex CLI used for the proxy (default: `codex` on PATH).
/// bin = "/opt/homebrew/bin/codex"
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostedAppServer {
    #[default]
    Dedicated,
    Shared,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct CodexConfig {
    #[serde(default)]
    pub listen: Option<String>,
    #[serde(default)]
    pub bin: Option<PathBuf>,
    #[serde(default)]
    pub hosted_app_server: HostedAppServer,
}

#[derive(Deserialize)]
struct ConfigFile {
    #[serde(default)]
    codex: CodexConfig,
}

impl CodexConfig {
    /// Only explicit shared mode opts into managing a shared app-server.
    pub fn uses_shared_server(path: &Path) -> bool {
        Self::load(path).is_ok_and(|cfg| cfg.hosted_app_server == HostedAppServer::Shared)
    }

    /// The `[codex]` table of the bridge config at `path`; the defaults when
    /// the file or the table is missing.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("reading {}: {e}", path.display())),
        };
        let file: ConfigFile = toml::from_str(&text)
            .map_err(|e| format!("parsing [codex] in {}: {e}", path.display()))?;
        file.codex.transport()?;
        Ok(file.codex)
    }

    pub fn transport(&self) -> Result<Transport, String> {
        match self.listen.as_deref().map(str::trim) {
            None | Some("") => Ok(Transport::Proxy {
                program: self
                    .bin
                    .clone()
                    .map(native_program)
                    .unwrap_or_else(default_program),
            }),
            Some(url) => match url.strip_prefix("unix://") {
                Some(path) if path.starts_with('/') => Ok(Transport::Unix(PathBuf::from(path))),
                _ => Err(format!(
                    "codex.listen must be unix:///absolute/path, got {url:?}"
                )),
            },
        }
    }
}

/// `codex` on `PATH`. On Unix the name, resolved when it runs. On Windows
/// the program found on `PATH`: `codex.exe`, or the Codex binary inside the
/// npm package that `codex.cmd` starts, since `CreateProcess` runs no
/// `.cmd`.
pub(crate) fn default_program() -> PathBuf {
    #[cfg(windows)]
    if let Some(found) = crate::install::find_on_path("codex") {
        return native_program(found);
    }
    PathBuf::from("codex")
}

/// The executable behind `program`. npm installs Codex on Windows as
/// `codex.cmd`, a batch file that runs `node …\@openai\codex\bin\codex.js`,
/// which in turn runs the platform package's `codex.exe`: that binary is
/// the one to start (a batch file cannot be spawned directly, and through
/// `cmd /c` its arguments would be reparsed), and the one a running
/// session's process is. Anything else is returned as it is.
pub(crate) use agentamer::harness::codex::native_program;

/// How the bridge reaches the app-server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    /// `<program> app-server proxy`: stdio tunnelled to the running managed
    /// daemon's control socket, wherever Codex keeps it.
    Proxy { program: PathBuf },
    /// The control socket itself.
    Unix(PathBuf),
}

impl Transport {
    pub(crate) fn remote(&self) -> String {
        match self {
            Self::Unix(path) => format!("unix://{}", path.display()),
            Self::Proxy { .. } => "unix://".into(),
        }
    }
}

impl std::fmt::Display for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Proxy { program } => write!(f, "{} app-server proxy", program.display()),
            Self::Unix(path) => write!(f, "unix://{}", path.display()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CodexError {
    #[error("cannot reach the Codex app-server ({transport}): {reason}")]
    Connect { transport: String, reason: String },
    /// Nothing answers where the app-server should be: its daemon is not
    /// running. Said plainly, with the command that starts it.
    #[error("{}", daemon_down(.transport))]
    DaemonDown { transport: Transport },
    #[error("Codex app-server connection: {0}")]
    Io(#[from] std::io::Error),
    #[error("Codex app-server connection: {0}")]
    Protocol(String),
    #[error("Codex app-server answered {method} with error {code}: {message}")]
    Rpc {
        method: String,
        code: i64,
        message: String,
    },
    #[error("Codex thread {0} is not loaded in the app-server")]
    NotLoaded(String),
    #[error("Codex thread {0} is in systemError")]
    SystemError(String),
    #[error("Codex app-server did not answer in time")]
    Timeout,
}

/// The commands that start the managed app-server daemon.
pub const DAEMON_START: &str = "codex app-server daemon start";
pub const DAEMON_BOOTSTRAP: &str = "codex app-server daemon bootstrap";

fn daemon_down(transport: &Transport) -> String {
    match transport {
        Transport::Proxy { .. } => format!(
            "the Codex app-server daemon is not running. Start it with `{DAEMON_START}`, \
             or `{DAEMON_BOOTSTRAP}` to keep it running"
        ),
        Transport::Unix(path) => format!(
            "no Codex app-server is listening on {} (codex.listen in senate.toml). Start the \
             app-server there, or remove codex.listen and use the managed daemon \
             (`{DAEMON_BOOTSTRAP}`)",
            path.display()
        ),
    }
}

impl CodexError {
    /// Whether this says the app-server is not running at all.
    pub fn is_daemon_down(&self) -> bool {
        matches!(self, Self::DaemonDown { .. })
    }
}
use agentamer::harness::codex::ExpectedHook;
pub(crate) use agentamer::harness::codex::client::CodexModel;
pub use agentamer::harness::codex::client::ThreadState;
use agentamer::harness::codex::client::{
    Client, HookCoverageReport, HookCoverageScope, HookCoverageState, RpcError,
};

// A changed command is evidence of drift only when we can identify the
// handler. Never use a command prefix as positive evidence of trust.
fn is_senate_hook_command(command: &str) -> bool {
    // Only recognize the literal forms used by the launchers, including
    // quoted home directories and Windows executable paths.
    fn word(input: &str) -> Option<(String, &str)> {
        let input = input.trim_start();
        let mut out = String::new();
        let mut quote = None;
        let mut chars = input.char_indices();
        while let Some((i, c)) = chars.next() {
            match quote {
                Some(q) if q == c => quote = None,
                None if matches!(c, '\'' | '"') => quote = Some(c),
                None if c.is_whitespace() => return Some((out, &input[i..])),
                None if c == '\\' && chars.as_str().starts_with('\'') => out.push(chars.next()?.1),
                _ => out.push(c),
            }
        }
        (quote.is_none() && !out.is_empty()).then_some((out, ""))
    }
    let Some((program, args)) = word(command) else {
        return false;
    };
    let name = program.rsplit(['/', '\\']).next().unwrap_or_default();
    if !matches!(
        name.to_ascii_lowercase().as_str(),
        "senate" | "senate.exe" | "senate-bridge" | "senate-bridge.exe"
    ) {
        return false;
    }
    let Some((flag, rest)) = word(args) else {
        return false;
    };
    let args = if flag == "--home" {
        let Some((_, args)) = word(rest) else {
            return false;
        };
        args
    } else if flag.starts_with("--home=") {
        rest
    } else {
        return flag == "hook";
    };
    word(args).is_some_and(|(sub, _)| sub == "hook")
}

fn hook_coverage_summary_en(overall: HookCoverageState) -> Option<&'static str> {
    use HookCoverageState::*;
    Some(match overall {
        Verified => return None,
        Missing => "A required Senate hook is missing. Check the Codex hook configuration.",
        Disabled => "A required Senate hook is disabled. Check the Codex hook settings.",
        Untrusted => "A Senate hook changed or lacks trust. Review it in Codex before trusting it.",
        _ => "Could not verify Senate hooks in Codex.",
    })
}

fn hook_coverage_summary_zh(overall: HookCoverageState) -> Option<&'static str> {
    use HookCoverageState::*;
    Some(match overall {
        Verified => return None,
        Missing => "缺少必要的 Senate 钩子，请检查 Codex 钩子配置。",
        Disabled => "必要的 Senate 钩子已禁用，请检查 Codex 钩子设置。",
        Untrusted => "Senate 钩子已变更或未受信任，请先在 Codex 中审核再决定是否信任。",
        _ => "无法验证 Codex 中的 Senate 钩子。",
    })
}

// Preserve the error variants exposed by the existing delivery API.
impl From<RpcError> for CodexError {
    fn from(error: RpcError) -> Self {
        match error {
            RpcError::Io(e) => Self::Io(e),
            RpcError::Protocol(e) => Self::Protocol(e),
            RpcError::Rpc {
                method,
                code,
                message,
            } => Self::Rpc {
                method,
                code,
                message,
            },
            RpcError::NotLoaded(thread) => Self::NotLoaded(thread),
        }
    }
}

/// What a push did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pushed {
    /// The thread was idle: a new turn.
    Started { turn: String },
    /// The thread was busy: the text joined its running turn.
    Steered { turn: String },
}

/// One JSON-RPC connection to the app-server.
pub struct AppServer {
    client: Client,
    /// The proxy process, killed when the connection is dropped.
    _child: Option<Child>,
}

impl AppServer {
    /// Connect, upgrade, `initialize`.
    pub async fn connect(transport: &Transport) -> Result<Self, CodexError> {
        Self::connect_with_settings(transport, false, None).await
    }

    pub(crate) async fn connect_with_settings(
        transport: &Transport,
        experimental: bool,
        home: Option<&Path>,
    ) -> Result<Self, CodexError> {
        let connect_error = |reason: String| CodexError::Connect {
            transport: transport.to_string(),
            reason,
        };
        let down = || CodexError::DaemonDown {
            transport: transport.clone(),
        };
        let (ws, child) = match transport {
            Transport::Unix(path) => {
                let stream = crate::local::Stream::connect(path).await.map_err(|e| {
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound
                            | std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::BrokenPipe
                    ) {
                        down()
                    } else {
                        connect_error(e.to_string())
                    }
                })?;
                let ws = WebSocket::handshake(Box::new(stream))
                    .await
                    .map_err(|e| connect_error(e.to_string()))?;
                (ws, None)
            }
            Transport::Proxy { program } => {
                let mut command = tokio::process::Command::new(program);
                if let Some(home) = home {
                    command.env("CODEX_HOME", home);
                }
                let mut child = command
                    .args(["app-server", "proxy"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(|e| connect_error(e.to_string()))?;
                let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
                    return Err(connect_error("the proxy has no stdio".into()));
                };
                // With no daemon running, the proxy exits and the upgrade
                // reads end of file (or its stdin is already closed).
                let ws = WebSocket::handshake(Box::new(tokio::io::join(stdout, stdin)))
                    .await
                    .map_err(|e| {
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::BrokenPipe
                        ) {
                            down()
                        } else {
                            connect_error(e.to_string())
                        }
                    })?;
                (ws, Some(child))
            }
        };
        let client =
            Client::initialize(ws, CLIENT_NAME, env!("CARGO_PKG_VERSION"), experimental).await?;
        Ok(Self {
            client,
            _child: child,
        })
    }

    // Only a dedicated, single-session server can use workspace diagnostics
    // when Codex cannot list hooks by thread. Preserve any thread result.
    async fn dedicated_hook_coverage(
        &mut self,
        thread_id: &str,
        cwd: &Path,
        expected: &[ExpectedHook],
    ) -> HookCoverageReport {
        let report = self
            .client
            .check_hook_coverage_with_owner(
                Some(thread_id),
                Some(cwd),
                expected,
                is_senate_hook_command,
            )
            .await;
        if report.scope == HookCoverageScope::Unavailable {
            return self
                .client
                .check_hook_coverage_with_owner(None, Some(cwd), expected, is_senate_hook_command)
                .await;
        }
        report
    }

    /// A short-lived, unsubscribed connection keeps diagnostics off the
    /// thread's approval stream and out of the launch critical path.
    pub(crate) async fn check_session_hooks(
        paths: crate::Paths,
        host_id: senate_core::EventId,
        transport: Transport,
        thread_id: String,
        cwd: PathBuf,
        locale: senate_core::Locale,
    ) {
        use HookCoverageState::*;
        let probe = async {
            let expected = crate::host::codex_backend::expected_hooks(&paths, &host_id).ok()?;
            let mut server = Self::connect(&transport).await.ok()?;
            Some(
                server
                    .dedicated_hook_coverage(&thread_id, &cwd, &expected)
                    .await,
            )
        };
        let Ok(Some(report)) = tokio::time::timeout(Duration::from_secs(3), probe).await else {
            tracing::debug!("Codex session hook check unavailable");
            return;
        };
        let Some(message) = locale.pick(
            hook_coverage_summary_zh(report.overall),
            hook_coverage_summary_en(report.overall),
        ) else {
            return;
        };
        match report.overall {
            Verified => {}
            Missing | Disabled | Untrusted => tracing::warn!(
                scope = ?report.scope, state = ?report.overall, events = ?report.events,
                warnings_count = report.warnings_count, "{message}"
            ),
            _ => tracing::debug!(scope = ?report.scope, events = ?report.events, "{message}"),
        }
    }

    pub async fn has_loaded_threads(&mut self) -> Result<bool, CodexError> {
        self.client.has_loaded_threads().await.map_err(Into::into)
    }

    pub(crate) async fn models(&mut self) -> Result<Vec<CodexModel>, CodexError> {
        self.client.models().await.map_err(Into::into)
    }

    /// A new thread in `cwd`, in `review`'s mode when one is set
    /// ([`crate::review_mode`]). The second value warns when the thread did
    /// not take the mode as asked (a managed Codex may hold it to another);
    /// a thread that came up with no review at all is an error.
    pub(crate) async fn create_thread(
        &mut self,
        cwd: &Path,
        review: Option<CodexReview>,
    ) -> Result<(String, Option<String>), CodexError> {
        let (id, result) = self
            .client
            .start_thread(cwd, review.map(Into::into))
            .await?;
        let warning = review
            .map(|review| Self::review_checked(&result, review))
            .transpose()?
            .flatten();
        Ok((id, warning))
    }

    /// Why the settings a thread reports (`thread/start`'s or
    /// `thread/resume`'s result) are not `review`'s; `None` when they are.
    pub(crate) fn review_warning(effective: &Value, review: CodexReview) -> Option<String> {
        let text = |pointer: &str| effective.pointer(pointer).and_then(Value::as_str);
        let differs: Vec<String> = [
            (
                "approval policy",
                review.approval_policy,
                text("/approvalPolicy"),
            ),
            ("sandbox", review.sandbox.policy(), text("/sandbox/type")),
            (
                "reviewer",
                review.approvals_reviewer,
                text("/approvalsReviewer"),
            ),
        ]
        .into_iter()
        .filter(|(_, wanted, actual)| *actual != Some(*wanted))
        .map(|(label, wanted, actual)| {
            format!(
                "{label} {} (wanted {wanted})",
                actual.unwrap_or("unreported")
            )
        })
        .collect();
        (!differs.is_empty()).then(|| {
            format!(
                "Codex: review mode {} is not in force: {}",
                review.mode,
                differs.join(", ")
            )
        })
    }

    /// What [`Self::review_warning`] says of a thread a mode was asked
    /// for, unless the thread reports no review at all (it never asks, or
    /// has no sandbox): then the launch is refused instead of run so.
    fn review_checked(
        effective: &Value,
        review: CodexReview,
    ) -> Result<Option<String>, CodexError> {
        let text = |pointer: &str| effective.pointer(pointer).and_then(Value::as_str);
        let unreviewed = text("/approvalPolicy") == Some("never")
            || matches!(
                text("/sandbox/type"),
                Some("dangerFullAccess" | "externalSandbox")
            );
        match Self::review_warning(effective, review) {
            Some(warning) if unreviewed => Err(CodexError::Protocol(format!(
                "{warning}; not starting a session that skips review"
            ))),
            warning => Ok(warning),
        }
    }

    /// Put an existing thread in `review`'s mode, before its terminal
    /// resumes it. Codex does not restore a thread's sandbox with the
    /// thread, so a restore sets the mode again: on the `thread/resume` that
    /// loads it, and, when the thread was loaded already (those overrides
    /// are then ignored), with `thread/settings/update`. The warning says
    /// what is still not in force after both; a thread left with no review
    /// at all is an error.
    pub(crate) async fn apply_review(
        &mut self,
        id: &str,
        review: CodexReview,
    ) -> Result<Option<String>, CodexError> {
        let effective = self.load_hosted_thread(id, Some(review)).await?;
        if Self::review_warning(&effective, review).is_none() {
            return Ok(None);
        }
        self.client.update_review(id, review.into()).await?;
        let effective = self.hosted_settings(id).await?;
        Self::review_checked(&effective, review)
    }

    pub(crate) async fn update_hosted_settings(
        &mut self,
        id: &str,
        choice: &crate::ipc::HostedModel,
    ) -> Result<(), CodexError> {
        self.client
            .update_model(
                id,
                choice.model.as_deref(),
                choice.effort.as_deref(),
                Self::service_tier(choice),
            )
            .await?;
        Ok(())
    }

    /// The `serviceTier` a speed asks the app-server for. Codex's own
    /// `service_tier = "fast"` reaches the wire as `priority`, the id its
    /// model catalog lists for Fast (the app-server still maps a `fast` it
    /// receives, as a legacy value). Any other speed (`ultrafast`, `flex`,
    /// `default`) is sent as given, for Codex to judge.
    pub(crate) fn service_tier(choice: &crate::ipc::HostedModel) -> Option<&str> {
        choice.speed.as_deref().map(|speed| match speed {
            "fast" => "priority",
            other => other,
        })
    }

    /// A resume without overrides reports effective server settings. It also
    /// loads an existing thread when a restore's TUI has not resumed it yet.
    pub(crate) async fn hosted_settings(&mut self, id: &str) -> Result<Value, CodexError> {
        self.load_hosted_thread(id, None).await
    }

    /// [`Self::hosted_settings`], asking for `review`'s mode on the way: it
    /// is taken when this resume is what loads the thread.
    pub(crate) async fn load_hosted_thread(
        &mut self,
        id: &str,
        review: Option<CodexReview>,
    ) -> Result<Value, CodexError> {
        self.client
            .resume_thread(id, review.map(Into::into))
            .await
            .map_err(Into::into)
    }

    pub(crate) fn hosted_settings_warning(
        effective: &Value,
        choice: &crate::ipc::HostedModel,
    ) -> Option<String> {
        let messages: Vec<_> = [
            ("model", "model", choice.model.as_deref()),
            ("reasoningEffort", "effort", choice.effort.as_deref()),
            ("serviceTier", "speed", Self::service_tier(choice)),
        ]
        .into_iter()
        .filter_map(|(key, label, requested)| {
            let expected = requested?;
            match effective.get(key) {
                Some(Value::String(actual)) if actual == expected => None,
                Some(Value::String(actual)) => Some(format!(
                    "requested {label} {expected}, running with {actual}"
                )),
                Some(Value::Null) => Some(format!(
                    "requested {label} {expected}, app-server reports no explicit {label}"
                )),
                _ => Some(format!(
                    "app-server did not report the requested {label} {expected}"
                )),
            }
        })
        .collect();
        (!messages.is_empty()).then(|| format!("Codex: {}", messages.join(", ")))
    }

    pub(crate) async fn seed_hosted_thread(&mut self, id: &str) -> Result<(), CodexError> {
        // A newly created thread needs history for the TUI's resume bootstrap.
        self.client
            .inject_context(id, "Senate started this session.")
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn name_thread(&mut self, id: &str, name: &str) -> Result<(), CodexError> {
        self.client.name_thread(id, name).await.map_err(Into::into)
    }

    pub(crate) async fn archive_thread(&mut self, id: &str) -> Result<(), CodexError> {
        self.client.archive_thread(id).await.map_err(Into::into)
    }

    pub async fn thread_state(&mut self, thread: &str) -> Result<ThreadState, CodexError> {
        self.client.thread_state(thread).await.map_err(Into::into)
    }

    pub async fn active_turn(&mut self, thread: &str) -> Result<Option<String>, CodexError> {
        self.client.active_turn(thread).await.map_err(Into::into)
    }

    /// An interrupt acknowledgement precedes completion. Check the turn again,
    /// including when it finished naturally while the request was in flight.
    pub(crate) async fn interrupt_for_stop(&mut self, thread: &str) -> Result<(), CodexError> {
        let mut interrupted = None;
        loop {
            let turn = match self.active_turn(thread).await {
                Ok(Some(turn)) => turn,
                Ok(None) | Err(CodexError::NotLoaded(_)) => return Ok(()),
                Err(error) => return Err(error),
            };
            if interrupted.as_ref() != Some(&turn) {
                if let Err(error) = self
                    .client
                    .interrupt(thread, &turn)
                    .await
                    .map_err(CodexError::from)
                {
                    match error {
                        CodexError::NotLoaded(_) => return Ok(()),
                        CodexError::Rpc { .. } => match self.active_turn(thread).await {
                            Ok(None) | Err(CodexError::NotLoaded(_)) => return Ok(()),
                            Ok(Some(active)) if active != turn => continue,
                            _ => return Err(error),
                        },
                        _ => return Err(error),
                    }
                }
                interrupted = Some(turn);
            }
            tokio::time::sleep(Duration::from_millis(75)).await;
        }
    }

    pub async fn turn_start(&mut self, thread: &str, text: &str) -> Result<String, CodexError> {
        self.client
            .turn_start(thread, text)
            .await
            .map_err(Into::into)
    }

    pub async fn turn_steer(
        &mut self,
        thread: &str,
        turn: &str,
        text: &str,
    ) -> Result<String, CodexError> {
        self.client
            .turn_steer(thread, turn, text)
            .await
            .map_err(Into::into)
    }

    /// Put `text` into the thread: a new turn when idle, the running turn
    /// when busy. A start or steer the app-server refuses (the turn changed
    /// under us) is retried once from a fresh read.
    pub async fn push(&mut self, thread: &str, text: &str) -> Result<Pushed, CodexError> {
        let mut retried = false;
        loop {
            let attempt = match self.thread_state(thread).await? {
                ThreadState::Idle => self
                    .turn_start(thread, text)
                    .await
                    .map(|turn| Pushed::Started { turn }),
                ThreadState::Active { .. } => match self.active_turn(thread).await? {
                    Some(turn) => self
                        .turn_steer(thread, &turn, text)
                        .await
                        .map(|turn| Pushed::Steered { turn }),
                    // Between turns: read again.
                    None => Err(CodexError::Protocol(format!(
                        "thread {thread} is active but has no turn in progress"
                    ))),
                },
                ThreadState::NotLoaded => return Err(CodexError::NotLoaded(thread.to_string())),
                ThreadState::SystemError => {
                    return Err(CodexError::SystemError(thread.to_string()));
                }
                ThreadState::Other(s) => {
                    return Err(CodexError::Protocol(format!(
                        "thread {thread} has an unknown status {s:?}"
                    )));
                }
            };
            match attempt {
                Err(e @ (CodexError::Rpc { .. } | CodexError::Protocol(_))) if !retried => {
                    tracing::debug!(thread, "Codex push refused ({e}); reading the thread again");
                    retried = true;
                }
                other => return other,
            }
        }
    }
}

/// A connection subscribed to one thread ([`AppServer::subscribe`]), split
/// so one task reads while answers are written.
pub struct Subscription {
    pub reader: ws::WsReader,
    pub writer: ws::WsWriter,
    pub(crate) approvals_clear: bool,
    _child: Option<Child>,
}

impl AppServer {
    /// `thread/resume {threadId, excludeTurns: true}`: rejoin the running
    /// thread, so this connection hears its events and server requests
    /// ([`crate::approvals`]).
    pub async fn subscribe(mut self, thread: &str) -> Result<Subscription, CodexError> {
        let resumed = self.client.resume_thread(thread, None).await?;
        let approvals_clear = resumed
            .pointer("/thread/status")
            .is_some_and(|status| match status.get("type").and_then(Value::as_str) {
                Some("idle") => true,
                Some("active") => status
                    .get("activeFlags")
                    .and_then(Value::as_array)
                    .is_some_and(|flags| !flags.iter().any(|flag| flag == "waitingOnApproval")),
                _ => false,
            });
        let (reader, writer) = self.client.into_split();
        Ok(Subscription {
            reader,
            writer,
            approvals_clear,
            _child: self._child,
        })
    }
}

/// Connect, push, disconnect, all within `timeout`.
pub async fn push_once(
    transport: &Transport,
    thread: &str,
    text: &str,
    timeout: Duration,
) -> Result<Pushed, CodexError> {
    let run = async {
        let mut server = AppServer::connect(transport).await?;
        server.push(thread, text).await
    };
    tokio::time::timeout(timeout, run)
        .await
        .unwrap_or(Err(CodexError::Timeout))
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Routes(
    std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, Transport>>>,
);

impl Routes {
    pub(crate) fn select(&self, session: &str, fallback: &Transport) -> Transport {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session)
            .cloned()
            .unwrap_or_else(|| fallback.clone())
    }

    pub(crate) fn set(&self, session: &str, transport: Option<Transport>) {
        let mut routes = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(transport) = transport {
            routes.insert(session.to_owned(), transport);
        } else {
            routes.remove(session);
        }
    }

    pub(crate) fn retain(&self, sessions: &[String]) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|session, _| sessions.contains(session));
    }
}

#[derive(Clone)]
pub(crate) struct BackendLookup {
    pub store: std::sync::Arc<crate::state::Store>,
    pub home: PathBuf,
}

impl std::fmt::Debug for BackendLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackendLookup")
            .field("home", &self.home)
            .finish_non_exhaustive()
    }
}

impl BackendLookup {
    pub(crate) fn dedicated(
        &self,
        session: &str,
    ) -> Result<Option<Transport>, crate::state::StoreError> {
        let paths = crate::Paths::new(&self.home);
        Ok(self
            .store
            .codex_backend(session)?
            .map(|id| Transport::Unix(crate::host::codex_backend::socket(&paths, &id))))
    }
}

/// The ladder rung for Codex sessions.
#[derive(Debug, Clone)]
pub struct CodexAppServerAdapter {
    pub transport: Transport,
    pub(crate) routes: Routes,
    pub(crate) lookup: Option<BackendLookup>,
    /// Bound on one whole push (connect, read, start or steer).
    pub timeout: Duration,
}

#[async_trait]
impl DeliveryAdapter for CodexAppServerAdapter {
    fn name(&self) -> &'static str {
        "codex-app-server"
    }

    fn can_push(&self, session: &Session) -> bool {
        session.runtime == Runtime::Codex
    }

    async fn deliver(&self, session: &Session, batch: &Batch) -> DeliveryOutcome {
        if session.runtime != Runtime::Codex {
            return DeliveryOutcome::unavailable("not a Codex session");
        }
        let transport = match self
            .lookup
            .as_ref()
            .map(|lookup| lookup.dedicated(&session.session_id))
            .transpose()
        {
            Ok(route) => route.flatten().unwrap_or_else(|| self.transport.clone()),
            Err(error) => {
                return DeliveryOutcome::unavailable(format!(
                    "could not resolve Codex backend: {error}"
                ));
            }
        };
        match push_once(&transport, &session.session_id, &batch.text, self.timeout).await {
            Ok(pushed) => {
                tracing::debug!(session = %session.session_id, ?pushed, "pushed into Codex");
                DeliveryOutcome::Injected
            }
            Err(e @ CodexError::NotLoaded(_)) => DeliveryOutcome::Unavailable {
                reason: e.to_string(),
                unreachable: true,
            },
            Err(e) => DeliveryOutcome::unavailable(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dedicated_hooks_only_fall_back_when_thread_scope_is_unavailable() {
        use agentamer::harness::codex::ExpectedHookSource;
        use tokio::io::AsyncWriteExt;

        let expected = [ExpectedHook {
            event: "Stop".into(),
            source: ExpectedHookSource::SessionFlags,
            key: None,
            expected_hash: "stop-hash".into(),
            timeout_sec: 10,
        }];
        let listing = json!({"data":[{"cwd":"/work","hooks":[]}]});
        for (thread_reply, scope) in [
            (json!({"id":2,"result":listing}), HookCoverageScope::Thread),
            (
                json!({"id":2,"error":{"code":-32602}}),
                HookCoverageScope::Workspace,
            ),
        ] {
            // Preload short WebSocket replies for initialize, thread and workspace.
            let (stream, mut peer) = tokio::io::duplex(4096);
            peer.write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
                .await
                .unwrap();
            for reply in [
                json!({"id":1,"result":{}}),
                thread_reply,
                json!({"id":3,"result":listing}),
            ] {
                let bytes = serde_json::to_vec(&reply).unwrap();
                assert!(bytes.len() < 126);
                peer.write_all(&[0x81, bytes.len() as u8]).await.unwrap();
                peer.write_all(&bytes).await.unwrap();
            }
            peer.shutdown().await.unwrap();
            let ws = WebSocket::handshake(Box::new(stream)).await.unwrap();
            let client = Client::initialize(ws, CLIENT_NAME, "test", false)
                .await
                .unwrap();
            let mut server = AppServer {
                client,
                _child: None,
            };
            let report = server
                .dedicated_hook_coverage("thread-1", Path::new("/work"), &expected)
                .await;
            assert_eq!(report.scope, scope);
            assert_eq!(report.overall, HookCoverageState::Missing);
        }
    }

    #[test]
    fn recognizes_only_senate_hook_invocations() {
        for command in [
            "senate hook start",
            "/opt/bin/senate-bridge hook stop",
            "'/a b/senate' --home '/tmp/a b' hook start",
            r#""C:\Program Files\senate.exe" hook stop"#,
            r#""C:\x y\Senate-Bridge.EXE" --home="C:\my home" hook start"#,
            r#"'/tmp/it'\''s/senate' --home=/tmp/dir hook"#,
        ] {
            assert!(is_senate_hook_command(command), "{command}");
        }
        for command in [
            "echo senate hook",
            "other --home=/tmp/senate hook",
            "not-senate hook",
            "senate-helper hook",
            "senate hooks",
            "senate --home hook",
            "senate --home 'unfinished hook",
            "senate --other hook",
            "senate --home=/tmp/a status hook",
            "senate",
            "",
        ] {
            assert!(!is_senate_hook_command(command), "{command}");
        }
    }

    #[test]
    fn hook_diagnostics_are_localized_and_silent_when_verified() {
        use HookCoverageState::*;
        assert_eq!(hook_coverage_summary_en(Verified), None);
        assert_eq!(hook_coverage_summary_zh(Verified), None);
        for (state, en, zh) in [
            (
                Missing,
                "A required Senate hook is missing. Check the Codex hook configuration.",
                "缺少必要的 Senate 钩子，请检查 Codex 钩子配置。",
            ),
            (
                Disabled,
                "A required Senate hook is disabled. Check the Codex hook settings.",
                "必要的 Senate 钩子已禁用，请检查 Codex 钩子设置。",
            ),
            (
                Untrusted,
                "A Senate hook changed or lacks trust. Review it in Codex before trusting it.",
                "Senate 钩子已变更或未受信任，请先在 Codex 中审核再决定是否信任。",
            ),
            (
                Unknown,
                "Could not verify Senate hooks in Codex.",
                "无法验证 Codex 中的 Senate 钩子。",
            ),
        ] {
            assert_eq!(hook_coverage_summary_en(state), Some(en));
            assert_eq!(hook_coverage_summary_zh(state), Some(zh));
        }
    }

    /// The overrides a review mode sends, and the check of what a thread
    /// reports back, in the shapes Codex 0.172's app-server uses.
    #[test]
    fn a_review_mode_is_sent_and_checked_in_the_app_servers_words() {
        use crate::review_mode::ReviewMode;
        let overrides = |mode: ReviewMode| {
            let mut params = json!({"cwd": "/w"});
            agentamer::harness::codex::client::Review::from(mode.codex()).apply(&mut params);
            params
        };
        assert_eq!(
            overrides(ReviewMode::Plan),
            json!({"cwd": "/w", "approvalPolicy": "on-request", "sandbox": "read-only", "approvalsReviewer": "user"})
        );
        assert_eq!(
            overrides(ReviewMode::Manual),
            json!({"cwd": "/w", "approvalPolicy": "untrusted", "sandbox": "workspace-write", "approvalsReviewer": "user"})
        );
        assert_eq!(
            overrides(ReviewMode::AcceptEdits),
            overrides(ReviewMode::Manual)
        );
        assert_eq!(
            overrides(ReviewMode::Auto),
            json!({"cwd": "/w", "approvalPolicy": "on-request", "sandbox": "workspace-write", "approvalsReviewer": "auto_review"})
        );
        // No mode asks Codex to stop asking or to drop its sandbox.
        for mode in ReviewMode::ALL {
            let sent = overrides(mode).to_string();
            assert!(
                !sent.contains("never") && !sent.contains("danger"),
                "{sent}"
            );
        }

        // What `thread/start` and `thread/resume` report.
        let reported = |policy: &str, sandbox: &str, reviewer: &str| {
            json!({
                "approvalPolicy": policy,
                "approvalsReviewer": reviewer,
                "sandbox": {"type": sandbox, "networkAccess": false},
                "thread": {"id": "t"}
            })
        };
        let warning = |effective: &Value, mode: ReviewMode| {
            AppServer::review_warning(effective, mode.codex())
        };
        let plan = reported("on-request", "readOnly", "user");
        let auto = reported("on-request", "workspaceWrite", "auto_review");
        assert_eq!(warning(&plan, ReviewMode::Plan), None);
        assert_eq!(warning(&auto, ReviewMode::Auto), None);
        let manual = reported("untrusted", "workspaceWrite", "user");
        assert_eq!(warning(&manual, ReviewMode::Manual), None);
        assert_eq!(warning(&manual, ReviewMode::AcceptEdits), None);
        // Working unasked inside the project is not manual.
        assert_eq!(
            warning(
                &reported("on-request", "workspaceWrite", "user"),
                ReviewMode::Manual
            )
            .as_deref(),
            Some(
                "Codex: review mode manual is not in force: approval policy on-request \
                 (wanted untrusted)"
            )
        );
        // A restored thread that came back without its sandbox.
        assert_eq!(
            warning(&plan, ReviewMode::Auto).as_deref(),
            Some(
                "Codex: review mode auto is not in force: sandbox readOnly (wanted \
                 workspaceWrite), reviewer user (wanted auto_review)"
            )
        );
        // A thread that skips review is never taken for one in a mode.
        let bypass = reported("never", "dangerFullAccess", "user");
        for mode in ReviewMode::ALL {
            let warned = warning(&bypass, mode).unwrap();
            assert!(warned.contains("approval policy never"), "{warned}");
            assert!(warned.contains("sandbox dangerFullAccess"), "{warned}");
        }
        assert!(
            warning(&json!({}), ReviewMode::Plan)
                .unwrap()
                .contains("unreported")
        );

        // A difference is a warning while the thread is still reviewed; a
        // thread with no review at all is refused.
        let checked = |effective: &Value, mode: ReviewMode| {
            AppServer::review_checked(effective, mode.codex()).map_err(|e| e.to_string())
        };
        assert_eq!(checked(&plan, ReviewMode::Plan), Ok(None));
        assert!(checked(&plan, ReviewMode::Auto).unwrap().is_some());
        assert!(checked(&json!({}), ReviewMode::Plan).unwrap().is_some());
        for mode in ReviewMode::ALL {
            for unreviewed in [
                reported("never", "readOnly", "user"),
                reported("on-request", "dangerFullAccess", "user"),
                reported("untrusted", "externalSandbox", "auto_review"),
                bypass.clone(),
            ] {
                let refused = checked(&unreviewed, mode).unwrap_err();
                assert!(refused.contains("skips review"), "{refused}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn an_npm_codex_cmd_resolves_to_its_codex_exe() {
        let npm = tempfile::tempdir().unwrap();
        let cmd = npm.path().join("codex.cmd");
        std::fs::write(&cmd, "@echo off\r\n").unwrap();
        assert_eq!(native_program(cmd.clone()), cmd, "no package beside it");
        let exe = npm.path().join(
            r"node_modules\@openai\codex\node_modules\@openai\codex-win32-x64\vendor\x86_64-pc-windows-msvc\bin\codex.exe",
        );
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "").unwrap();
        assert_eq!(native_program(cmd), exe);
        let direct = npm.path().join("codex.exe");
        assert_eq!(native_program(direct.clone()), direct);
        let c: ConfigFile = toml::from_str(&format!(
            "[codex]\nbin = '{}'\n",
            npm.path().join("codex.cmd").display()
        ))
        .unwrap();
        assert_eq!(
            c.codex.transport().unwrap(),
            Transport::Proxy { program: exe }
        );
    }

    #[test]
    fn config_and_transport() {
        let c: ConfigFile = toml::from_str("server_url = \"x\"\n").unwrap();
        // Windows resolves the default on PATH (`default_program`).
        #[cfg(unix)]
        assert_eq!(
            c.codex.transport().unwrap(),
            Transport::Proxy {
                program: "codex".into()
            }
        );
        #[cfg(windows)]
        assert!(matches!(
            c.codex.transport().unwrap(),
            Transport::Proxy { .. }
        ));
        let c: ConfigFile =
            toml::from_str("[codex]\nlisten = \"unix:///tmp/cx.sock\"\nbin = \"/opt/codex\"\n")
                .unwrap();
        assert_eq!(
            c.codex.transport().unwrap(),
            Transport::Unix("/tmp/cx.sock".into())
        );
        let bad = CodexConfig {
            listen: Some("ws://127.0.0.1:1".into()),
            ..Default::default()
        };
        assert!(bad.transport().is_err());
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            CodexConfig::load(&dir.path().join("none.toml")).unwrap(),
            CodexConfig::default()
        );
    }
}
