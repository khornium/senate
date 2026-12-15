//! JSON-RPC operations on a caller-authenticated Codex WebSocket.
//! Delivery, retries and authorization are the embedding application's.
use std::{path::Path, time::Duration};

use super::ws::{WebSocket, WsReader, WsWriter};
use super::{ExpectedHook, ExpectedHookSource, canonical_plain_path};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, thiserror::Error)]
pub enum RpcError {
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
}

impl RpcError {
    fn from_rpc(method: &str, thread: &str, error: &Value) -> Self {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
        let message = error.get("message").and_then(Value::as_str).unwrap_or("");
        if message.starts_with("thread not loaded") || message.starts_with("thread not found") {
            // A caller may have obtained the thread ID from another RPC.
            let valid = thread.len() <= 128
                && thread
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
            return Self::NotLoaded(if valid { thread } else { "<invalid id>" }.into());
        }
        // Even a short server message can contain a token. Retain only
        // recognized categories, never the free-form suffix or error data.
        let safe = if message.starts_with("expected active turn id") {
            "expected active turn id mismatch"
        } else if message.starts_with("no active turn to steer") {
            "no active turn to steer"
        } else if message.starts_with("no active turn") {
            "no active turn"
        } else {
            match code {
                -32601 => "method not found",
                -32602 => "invalid parameters",
                -32603 => "internal error",
                _ => "request failed",
            }
        };
        Self::Rpc {
            method: method.to_string(),
            code,
            message: safe.into(),
        }
    }
}

/// `thread.status.type`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadState {
    Idle,
    Active { flags: Vec<String> },
    NotLoaded,
    SystemError,
    Other(String),
}

impl ThreadState {
    fn parse(status: &Value) -> Self {
        match status.get("type").and_then(Value::as_str).unwrap_or("") {
            "idle" => Self::Idle,
            "active" => Self::Active {
                flags: status
                    .get("activeFlags")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            "notLoaded" => Self::NotLoaded,
            "systemError" => Self::SystemError,
            other => Self::Other(other.to_string()),
        }
    }
}

/// One row of Codex's `model/list`: supported launch settings. A list
/// the row leaves out is `None`, unknown, and judged by Codex itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexModel {
    pub id: String,
    pub is_default: bool,
    /// `supportedReasoningEfforts[].reasoningEffort`.
    pub efforts: Option<Vec<String>>,
    /// Service tier ids beyond standard: `serviceTiers[].id`, or an older
    /// catalog's bare `additionalSpeedTiers`.
    pub tiers: Option<Vec<String>>,
}

impl CodexModel {
    pub fn from_row(row: &Value) -> Option<Self> {
        let id = row.get("id").or_else(|| row.get("model"))?.as_str()?;
        let strings = |list: &Value, key: Option<&str>| -> Vec<String> {
            list.as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| match key {
                    Some(key) => item.get(key)?.as_str(),
                    None => item.as_str(),
                })
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
                .collect()
        };
        let efforts = row
            .get("supportedReasoningEfforts")
            .filter(|list| list.as_array().is_some_and(|list| !list.is_empty()))
            .map(|list| strings(list, Some("reasoningEffort")))
            .filter(|efforts| !efforts.is_empty());
        let tiers = match (row.get("serviceTiers"), row.get("additionalSpeedTiers")) {
            (Some(modern), _) if modern.as_array().is_some_and(|l| !l.is_empty()) => {
                Some(strings(modern, Some("id")))
            }
            (_, Some(older)) if older.as_array().is_some_and(|l| !l.is_empty()) => {
                Some(strings(older, None))
            }
            // Listed, and empty: standard speed alone.
            (modern, older)
                if modern.is_some_and(Value::is_array) || older.is_some_and(Value::is_array) =>
            {
                Some(Vec::new())
            }
            _ => None,
        };
        Some(Self {
            id: id.to_owned(),
            is_default: row.get("isDefault").and_then(Value::as_bool) == Some(true),
            efforts,
            tiers,
        })
    }
}

/// Codex's sandbox, by the two names its app-server uses for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexSandbox {
    ReadOnly,
    WorkspaceWrite,
}

impl CodexSandbox {
    /// `sandbox` of `thread/start` and `thread/resume`.
    pub fn mode(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
        }
    }

    /// `sandbox.type` of a thread's reported settings, and
    /// `sandboxPolicy.type` of `thread/settings/update`.
    pub fn policy(self) -> &'static str {
        match self {
            Self::ReadOnly => "readOnly",
            Self::WorkspaceWrite => "workspaceWrite",
        }
    }
}

/// Native thread options. Selecting a policy and checking the effective
/// settings returned by a managed app-server belong to the caller.
#[derive(Clone, Copy)]
pub struct Review {
    pub approval_policy: &'static str,
    pub sandbox: CodexSandbox,
    pub approvals_reviewer: &'static str,
}

impl Review {
    /// These overrides apply on first load only.
    pub fn apply(self, params: &mut Value) {
        params["approvalPolicy"] = json!(self.approval_policy);
        params["sandbox"] = json!(self.sandbox.mode());
        params["approvalsReviewer"] = json!(self.approvals_reviewer);
    }
}

/// In ascending order of diagnostic priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HookCoverageState {
    Verified,
    Unknown,
    Missing,
    Disabled,
    Untrusted,
}

/// Only fixed labels are retained. Neither the RPC response nor the launch
/// metadata (which can include paths in hook keys) belongs in diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventHookCoverage {
    pub event: &'static str,
    pub state: HookCoverageState,
    pub reason: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookCoverageReport {
    pub overall: HookCoverageState,
    pub events: Vec<EventHookCoverage>,
    pub warnings_count: usize,
}

impl HookCoverageReport {
    fn unknown(expected: &[ExpectedHook]) -> Self {
        Self {
            overall: HookCoverageState::Unknown,
            events: expected
                .iter()
                .map(|hook| EventHookCoverage {
                    event: event_names(&hook.event).0,
                    state: HookCoverageState::Unknown,
                    reason: "unavailable",
                })
                .collect(),
            warnings_count: 0,
        }
    }

    pub fn summary_en(&self) -> Option<&'static str> {
        use HookCoverageState::*;
        Some(match self.overall {
            Verified => return None,
            Missing => "A required Senate hook is missing. Check the Codex hook configuration.",
            Disabled => "A required Senate hook is disabled. Check the Codex hook settings.",
            Untrusted => {
                "A Senate hook changed or lacks trust. Review it in Codex before trusting it."
            }
            Unknown => "Could not verify Senate hooks in Codex.",
        })
    }

    pub fn summary_zh(&self) -> Option<&'static str> {
        use HookCoverageState::*;
        Some(match self.overall {
            Verified => return None,
            Missing => "缺少必要的 Senate 钩子，请检查 Codex 钩子配置。",
            Disabled => "必要的 Senate 钩子已禁用，请检查 Codex 钩子设置。",
            Untrusted => "Senate 钩子已变更或未受信任，请先在 Codex 中审核再决定是否信任。",
            Unknown => "无法验证 Codex 中的 Senate 钩子。",
        })
    }
}

fn event_names(event: &str) -> (&'static str, &'static str) {
    match event {
        "SessionStart" => ("SessionStart", "sessionStart"),
        "UserPromptSubmit" => ("UserPromptSubmit", "userPromptSubmit"),
        "Stop" => ("Stop", "stop"),
        _ => ("Unknown", ""),
    }
}

// A changed command is evidence of drift only when we can identify the
// handler. Never use a command prefix as positive evidence of trust.
fn senate_hook(command: &str) -> bool {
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

fn check_event(expected: &ExpectedHook, hooks: &[Value]) -> EventHookCoverage {
    use HookCoverageState::*;
    let (event, wire) = event_names(&expected.event);
    let outcome = |state, reason| EventHookCoverage {
        event,
        state,
        reason,
    };
    if wire.is_empty() || expected.expected_hash.is_empty() {
        return outcome(Unknown, "invalid expectation");
    }
    let source = match expected.source {
        ExpectedHookSource::SessionFlags => "sessionFlags",
        ExpectedHookSource::User => "user",
    };
    if expected.source == ExpectedHookSource::User
        && expected.key.as_deref().is_none_or(str::is_empty)
    {
        return outcome(Unknown, "missing user hook key");
    }
    let mut runnable = 0;
    let mut best = None;
    for h in hooks {
        if !(h["eventName"] == wire || h["eventName"] == event)
            || !matches!(h["source"].as_str(), Some("user" | "sessionFlags"))
        {
            continue;
        }
        let exact = h["currentHash"] == expected.expected_hash;
        let ours = exact || h["command"].as_str().is_some_and(senate_hook);
        let trusted = h["trustStatus"] == "trusted";
        let command = h["handlerType"] == "command";
        if ours && command && trusted && h["enabled"] == true {
            runnable += 1;
            if runnable > 1 {
                return outcome(Unknown, "duplicate handlers");
            }
        }
        if h["source"] != source {
            continue;
        }
        let pinned = match (&expected.key, h.get("key")) {
            (Some(key), Some(actual)) if actual == key => true,
            (Some(_), _) if exact => return outcome(Unknown, "missing or conflicting hook key"),
            (Some(_), _) => continue,
            _ => false,
        };
        if !ours && !pinned {
            continue;
        }
        let result = if h["enabled"] == false {
            outcome(Disabled, "disabled")
        } else if matches!(h["trustStatus"].as_str(), Some("modified" | "untrusted"))
            || (h["currentHash"].is_string() && !exact)
        {
            outcome(Untrusted, "trust or hash mismatch")
        } else if !trusted || !exact || h["enabled"] != true {
            outcome(Unknown, "invalid trust metadata")
        } else if !command
            || h.get("async").is_some_and(|v| v != false)
            || !h["matcher"].is_null()
            || h.get("timeoutSec")
                .is_some_and(|v| v.as_u64().is_none_or(|t| t < expected.timeout_sec))
        {
            outcome(Unknown, "incompatible handler")
        } else {
            outcome(Verified, "verified")
        };
        // A stale, non-runnable declaration must not mask a verified one.
        if best.as_ref().is_none_or(|prev: &EventHookCoverage| {
            prev.state != Verified && (result.state == Verified || result.state > prev.state)
        }) {
            best = Some(result);
        }
    }
    best.unwrap_or_else(|| outcome(Missing, "no matching handler"))
}

fn hook_row<'a>(result: &'a Value, by_thread: bool, cwd: Option<&Path>) -> Option<&'a Value> {
    let rows = result["data"].as_array()?;
    if by_thread && rows.len() != 1 {
        return None;
    }
    let Some(cwd) = cwd else {
        return (rows.len() == 1).then(|| &rows[0]);
    };
    if rows
        .iter()
        .any(|row| row["cwd"].as_str().is_none_or(str::is_empty))
    {
        return None;
    }
    let target = canonical_plain_path(cwd);
    let mut matches = rows.iter().filter(|row| {
        row["cwd"]
            .as_str()
            .is_some_and(|dir| canonical_plain_path(Path::new(dir)) == target)
    });
    let row = matches.next()?;
    matches.next().is_none().then_some(row)
}

pub(super) fn verify_hook_coverage(
    result: &Value,
    by_thread: bool,
    cwd: Option<&Path>,
    expected: &[ExpectedHook],
) -> HookCoverageReport {
    use HookCoverageState::*;
    let Some(row) = hook_row(result, by_thread, cwd) else {
        return HookCoverageReport::unknown(expected);
    };
    let Some(hooks) = row["hooks"].as_array() else {
        return HookCoverageReport::unknown(expected);
    };
    if row
        .get("errors")
        .is_some_and(|v| v.as_array().is_none_or(|errors| !errors.is_empty()))
        || row.get("warnings").is_some_and(|v| !v.is_array())
        || hooks.iter().any(|h| match h["source"].as_str() {
            Some("sessionFlags" | "user") => !h["eventName"].is_string(),
            Some(_) => false,
            None => true,
        })
    {
        return HookCoverageReport::unknown(expected);
    }
    let events: Vec<_> = expected
        .iter()
        .map(|hook| check_event(hook, hooks))
        .collect();
    HookCoverageReport {
        overall: events.iter().map(|e| e.state).max().unwrap_or(Unknown),
        events,
        warnings_count: row["warnings"].as_array().map_or(0, Vec::len),
    }
}

pub struct Client {
    ws: WebSocket,
    next_id: u64,
}

impl Client {
    pub async fn initialize(
        ws: WebSocket,
        name: &str,
        version: &str,
        experimental: bool,
    ) -> Result<Self, RpcError> {
        let mut server = Self { ws, next_id: 1 };
        let mut params = json!({"clientInfo":{"name":name,"version":version}});
        if experimental {
            params["capabilities"] = json!({"experimentalApi":true});
        }
        server.request("initialize", "", params).await?;
        server.notify("initialized", json!({})).await?;
        Ok(server)
    }

    pub fn into_split(self) -> (WsReader, WsWriter) {
        self.ws.into_split()
    }
    async fn notify(&mut self, method: &str, params: Value) -> Result<(), RpcError> {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.ws.send_text(&msg.to_string()).await?;
        Ok(())
    }

    /// One request; notifications and server requests that arrive first
    /// are skipped. `thread` names the thread errors are about.
    async fn request(
        &mut self,
        method: &str,
        thread: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.ws.send_text(&msg.to_string()).await?;
        loop {
            let text = self.ws.recv_text().await?;
            let Ok(reply) = serde_json::from_str::<Value>(&text) else {
                // Malformed replies can echo secrets or prompt text.
                return Err(RpcError::Protocol("not JSON".into()));
            };
            if reply.get("method").is_some() || reply.get("id") != Some(&json!(id)) {
                continue;
            }
            if let Some(error) = reply.get("error") {
                return Err(RpcError::from_rpc(method, thread, error));
            }
            return Ok(reply.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// Best-effort diagnostics on a dedicated connection. Discard the
    /// connection after a timeout since a write may have been interrupted.
    pub async fn check_hook_coverage(
        &mut self,
        thread_id: Option<&str>,
        cwd: Option<&Path>,
        expected: &[ExpectedHook],
    ) -> HookCoverageReport {
        let query = async {
            if let Some(id) = thread_id.filter(|id| !id.is_empty()) {
                match self.request("hooks/list", id, json!({"threadId":id})).await {
                    Ok(result) => return Ok((result, true)),
                    Err(RpcError::Rpc { .. } | RpcError::NotLoaded(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            let params = cwd
                .and_then(Path::to_str)
                .map_or_else(|| json!({}), |dir| json!({"cwds":[dir]}));
            self.request("hooks/list", "", params)
                .await
                .map(|result| (result, false))
        };
        match tokio::time::timeout(Duration::from_secs(3), query).await {
            Ok(Ok((result, by_thread))) => verify_hook_coverage(&result, by_thread, cwd, expected),
            _ => HookCoverageReport::unknown(expected),
        }
    }

    /// The first page suffices: a continuation also rules out a proven idle daemon.
    pub async fn has_loaded_threads(&mut self) -> Result<bool, RpcError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            data: Vec<String>,
            next_cursor: Option<String>,
        }
        let result = self
            .request("thread/loaded/list", "", json!({"limit": 1}))
            .await?;
        let page: Page = serde_json::from_value(result)
            .map_err(|_| RpcError::Protocol("thread/loaded/list: invalid page".into()))?;
        Ok(!page.data.is_empty() || page.next_cursor.is_some())
    }

    /// Codex's `model/list` catalog, hidden models included.
    pub async fn models(&mut self) -> Result<Vec<CodexModel>, RpcError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            data: Vec<Value>,
            next_cursor: Option<String>,
        }

        let mut models = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut cursor = None;
        loop {
            let result = self
                .request(
                    "model/list",
                    "",
                    json!({"includeHidden": true, "cursor": cursor}),
                )
                .await?;
            let page: Page = serde_json::from_value(result)
                .map_err(|_| RpcError::Protocol("model/list: invalid page".into()))?;
            for row in &page.data {
                models.push(CodexModel::from_row(row).ok_or_else(|| {
                    RpcError::Protocol("model/list: a model without an id".into())
                })?);
            }
            let Some(next) = page.next_cursor else {
                return Ok(models);
            };
            if !seen.insert(next.clone()) {
                return Err(RpcError::Protocol("model/list repeated its cursor".into()));
            }
            cursor = Some(next);
        }
    }

    /// The returned object is the server's actual settings, which may differ
    /// from the request. Always check it before handing off to a terminal.
    pub async fn start_thread(
        &mut self,
        cwd: &std::path::Path,
        review: Option<Review>,
    ) -> Result<(String, Value), RpcError> {
        let cwd = cwd
            .to_str()
            .ok_or_else(|| RpcError::Protocol("non-UTF-8 workspace".into()))?;
        let mut params = json!({"cwd":cwd});
        if let Some(review) = review {
            review.apply(&mut params);
        }
        let result = self.request("thread/start", "", params).await?;
        let id = result
            .pointer("/thread/id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| RpcError::Protocol("thread/start returned no thread ID".into()))?;

        Ok((id, result))
    }

    pub async fn resume_thread(
        &mut self,
        id: &str,
        review: Option<Review>,
    ) -> Result<Value, RpcError> {
        let mut params = json!({"threadId":id,"excludeTurns":true});
        if let Some(review) = review {
            review.apply(&mut params);
        }
        self.request("thread/resume", id, params).await
    }

    pub async fn update_review(&mut self, id: &str, review: Review) -> Result<(), RpcError> {
        self.request(
            "thread/settings/update",
            id,
            json!({
                "threadId": id,
                "approvalPolicy": review.approval_policy,
                "approvalsReviewer": review.approvals_reviewer,
                "sandboxPolicy": {"type": review.sandbox.policy()},
            }),
        )
        .await?;

        Ok(())
    }

    pub async fn update_model(
        &mut self,
        id: &str,
        model: Option<&str>,
        effort: Option<&str>,
        service_tier: Option<&str>,
    ) -> Result<(), RpcError> {
        let mut params = json!({"threadId": id});
        if let Some(model) = model {
            params["model"] = json!(model);
        }
        if let Some(effort) = effort {
            params["effort"] = json!(effort);
        }
        if let Some(tier) = service_tier {
            params["serviceTier"] = json!(tier);
        }
        self.request("thread/settings/update", id, params).await?;
        Ok(())
    }

    pub async fn interrupt(&mut self, thread: &str, turn: &str) -> Result<(), RpcError> {
        self.request(
            "turn/interrupt",
            thread,
            json!({"threadId": thread, "turnId": turn}),
        )
        .await?;
        Ok(())
    }
    pub async fn inject_context(&mut self, id: &str, text: &str) -> Result<(), RpcError> {
        self.request(
            "thread/inject_items",
            id,
            json!({
                "threadId": id,
                "items": [{
                    "type": "message",
                    "role": "developer",
                    "content": [{"type": "input_text", "text": text}]
                }]
            }),
        )
        .await?;
        Ok(())
    }

    /// Give the thread the name the TUI and `codex resume` show for it.
    pub async fn name_thread(&mut self, id: &str, name: &str) -> Result<(), RpcError> {
        self.request("thread/name/set", id, json!({"threadId": id, "name": name}))
            .await?;
        Ok(())
    }

    pub async fn archive_thread(&mut self, id: &str) -> Result<(), RpcError> {
        self.request("thread/archive", id, json!({"threadId": id}))
            .await?;
        Ok(())
    }

    pub async fn thread_state(&mut self, thread: &str) -> Result<ThreadState, RpcError> {
        let r = self
            .request("thread/read", thread, json!({"threadId": thread}))
            .await?;
        let status = r
            .pointer("/thread/status")
            .ok_or_else(|| RpcError::Protocol("thread/read: no thread.status".into()))?;
        Ok(ThreadState::parse(status))
    }

    /// The running turn's id, newest turn first.
    pub async fn active_turn(&mut self, thread: &str) -> Result<Option<String>, RpcError> {
        let r = self
            .request(
                "thread/turns/list",
                thread,
                json!({"threadId": thread, "limit": 1, "itemsView": "notLoaded"}),
            )
            .await?;
        let turns = r["data"]
            .as_array()
            .ok_or_else(|| RpcError::Protocol("thread/turns/list: missing data".into()))?;
        let Some(turn) = turns.first() else {
            return Ok(None);
        };
        match turn["status"].as_str() {
            Some("inProgress") => turn["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(|id| Some(id.to_owned()))
                .ok_or_else(|| RpcError::Protocol("active turn has no ID".into())),
            Some("completed" | "interrupted" | "failed") => Ok(None),
            _ => Err(RpcError::Protocol(
                "thread/turns/list: unknown turn status".into(),
            )),
        }
    }

    pub async fn turn_start(&mut self, thread: &str, text: &str) -> Result<String, RpcError> {
        let r = self
            .request(
                "turn/start",
                thread,
                json!({"threadId": thread, "input": [{"type": "text", "text": text}]}),
            )
            .await?;
        Ok(r.pointer("/turn/id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    pub async fn turn_steer(
        &mut self,
        thread: &str,
        turn: &str,
        text: &str,
    ) -> Result<String, RpcError> {
        let r = self
            .request(
                "turn/steer",
                thread,
                json!({
                    "threadId": thread,
                    "expectedTurnId": turn,
                    "input": [{"type": "text", "text": text}],
                }),
            )
            .await?;
        Ok(r.get("turnId")
            .and_then(Value::as_str)
            .unwrap_or(turn)
            .to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ExpectedHookSource::{SessionFlags, User};
    use HookCoverageState::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    fn fixture(sources: [ExpectedHookSource; 3]) -> ([ExpectedHook; 3], Value) {
        let events = ["SessionStart", "UserPromptSubmit", "Stop"];
        let expected: [_; 3] = std::array::from_fn(|i| ExpectedHook {
            event: events[i].into(),
            source: sources[i],
            key: Some(format!("/private/{i}")),
            expected_hash: format!("hash{i}"),
            timeout_sec: 10,
        });
        let hooks = expected.each_ref().map(|h| {
            json!({
                "eventName":event_names(&h.event).1, "source":h.source, "key": h.key,
                "currentHash":h.expected_hash, "trustStatus":"trusted", "enabled":true,
                "handlerType":"command", "async":false, "matcher":null, "timeoutSec":10,
                "command":"senate hook secret"
            })
        });
        (
            expected,
            json!({"data":[{"hooks":hooks,"cwd":"/work","errors":[],"warnings":[]}]}),
        )
    }

    fn coverage(expected: &[ExpectedHook], list: &Value) -> HookCoverageState {
        verify_hook_coverage(list, true, None, expected).overall
    }

    #[test]
    fn verifies_all_three_session_hooks() {
        let (expected, mut list) = fixture([SessionFlags; 3]);
        assert_eq!(coverage(&expected, &list), Verified);
        list["data"][0]["hooks"][0]["eventName"] = json!("SessionStart");
        let report = verify_hook_coverage(&list, true, None, &expected);
        assert_eq!(report.overall, Verified);
        assert_eq!(report.events.len(), 3);
        assert_eq!((report.summary_en(), report.summary_zh()), (None, None));
        assert_eq!(coverage(&[], &list), Unknown);
    }

    #[test]
    fn empty_hooks_cannot_prove_coverage() {
        let (expected, mut list) = fixture([SessionFlags; 3]);
        list["data"][0]["hooks"] = json!([]);
        list["data"][0]["warnings"] = json!(["secret"]);
        let report = verify_hook_coverage(&list, true, None, &expected);
        assert_eq!(report.overall, Missing);
        assert_eq!(report.warnings_count, 1);
        assert!(report.summary_en().is_some() && report.summary_zh().is_some());
        assert!(!format!("{report:?}").contains("secret"));
    }

    #[test]
    fn missing_stop_is_reported_by_event() {
        let (expected, mut list) = fixture([SessionFlags; 3]);
        list["data"][0]["hooks"].as_array_mut().unwrap().pop();
        let report = verify_hook_coverage(&list, true, None, &expected);
        assert_eq!(report.overall, Missing);
        assert_eq!(report.events[2].event, "Stop");
        assert_eq!(report.events[2].state, Missing);
    }

    #[test]
    fn disabled_handler() {
        let (expected, mut list) = fixture([SessionFlags; 3]);
        list["data"][0]["hooks"][1]["enabled"] = false.into();
        assert_eq!(coverage(&expected, &list), Disabled);
    }

    #[test]
    fn modified_handler() {
        let (expected, mut list) = fixture([SessionFlags; 3]);
        list["data"][0]["hooks"][1]["trustStatus"] = "modified".into();
        assert_eq!(coverage(&expected, &list), Untrusted);
    }

    #[test]
    fn untrusted_or_changed_hash() {
        let (expected, mut list) = fixture([SessionFlags; 3]);
        list["data"][0]["hooks"][2]["trustStatus"] = "untrusted".into();
        assert_eq!(coverage(&expected, &list), Untrusted);
        list["data"][0]["hooks"][2]["trustStatus"] = "trusted".into();
        list["data"][0]["hooks"][2]["currentHash"] = "changed".into();
        assert_eq!(coverage(&expected, &list), Untrusted);
    }

    #[test]
    fn user_layer_can_cover_all_events() {
        let (expected, list) = fixture([User; 3]);
        assert_eq!(coverage(&expected, &list), Verified);
    }

    #[test]
    fn mixed_layers_require_the_expected_source() {
        let (expected, mut list) = fixture([User, SessionFlags, User]);
        assert_eq!(coverage(&expected, &list), Verified);
        list["data"][0]["hooks"][0]["source"] = "sessionFlags".into();
        assert_eq!(coverage(&expected, &list), Missing);
        list["data"][0]["hooks"]
            .as_array_mut()
            .unwrap()
            .retain(|h| h["source"] != "user");
        assert_eq!(coverage(&expected, &list), Missing);
    }

    #[test]
    fn unrelated_hooks_neither_interfere_nor_substitute() {
        let (expected, mut list) = fixture([User; 3]);
        for source in ["project", "plugin", "mdm", "system", "user"] {
            let mut other = list["data"][0]["hooks"][0].clone();
            other["source"] = source.into();
            if source == "user" {
                other["key"] = "unrelated".into();
                other["command"] = "unrelated".into();
                other["currentHash"] = "other".into();
            }
            other["trustStatus"] = "untrusted".into();
            list["data"][0]["hooks"].as_array_mut().unwrap().push(other);
        }
        assert_eq!(coverage(&expected, &list), Verified);
        let hooks = list["data"][0]["hooks"].as_array_mut().unwrap();
        hooks.remove(0);
        for h in hooks {
            h["trustStatus"] = "trusted".into();
        }
        assert_eq!(coverage(&expected, &list), Missing);
    }

    #[test]
    fn trusted_handlers_for_wrong_events_are_missing() {
        let (expected, mut list) = fixture([SessionFlags; 3]);
        for h in list["data"][0]["hooks"].as_array_mut().unwrap() {
            h["eventName"] = "preToolUse".into();
        }
        assert_eq!(coverage(&expected, &list), Missing);
    }

    #[test]
    fn only_duplicate_runnable_senate_handlers_conflict() {
        let (expected, mut list) = fixture([SessionFlags; 3]);
        let mut other = list["data"][0]["hooks"][0].clone();
        other["source"] = "user".into();
        other["command"] = "echo senate hook".into();
        other["currentHash"] = "other".into();
        list["data"][0]["hooks"].as_array_mut().unwrap().push(other);
        assert_eq!(coverage(&expected, &list), Verified);
        list["data"][0]["hooks"][3]["command"] =
            r#""C:\Program Files\senate.exe" hook start"#.into();
        assert_eq!(coverage(&expected, &list), Unknown);
        list["data"][0]["hooks"][3]["enabled"] = false.into();
        assert_eq!(coverage(&expected, &list), Verified);
    }

    async fn peer(replies: &[&str]) -> (Client, DuplexStream) {
        let (stream, mut peer) = tokio::io::duplex(8192);
        peer.write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
            .await
            .unwrap();
        for reply in replies {
            peer.write_all(&super::super::ws::client_frame(1, reply.as_bytes(), [0; 4]))
                .await
                .unwrap();
        }
        let ws = WebSocket::handshake(Box::new(stream)).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(peer.read_u8().await.unwrap());
        }
        (Client { ws, next_id: 1 }, peer)
    }

    async fn params(peer: &mut DuplexStream) -> Value {
        assert_eq!(peer.read_u8().await.unwrap(), 0x81);
        let len = peer.read_u8().await.unwrap() & 0x7f;
        assert!(len < 126);
        let mut mask = [0; 4];
        peer.read_exact(&mut mask).await.unwrap();
        let mut data = vec![0; len.into()];
        peer.read_exact(&mut data).await.unwrap();
        for (i, b) in data.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
        let mut request: Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(request["method"], "hooks/list");
        request["params"].take()
    }

    #[tokio::test(start_paused = true)]
    async fn unavailable_method_malformed_reply_and_timeout_are_unknown() {
        let (expected, _) = fixture([SessionFlags; 3]);
        for replies in [
            vec![r#"{"id":1,"error":{"code":-32601}}"#],
            vec!["bad JSON"],
            vec![],
        ] {
            let (mut client, _peer) = peer(&replies).await;
            assert_eq!(
                client
                    .check_hook_coverage(None, None, &expected)
                    .await
                    .overall,
                Unknown
            );
        }
    }

    #[tokio::test]
    async fn thread_rpc_error_falls_back_to_requested_cwd() {
        let (expected, list) = fixture([SessionFlags; 3]);
        let reply = json!({"id":2,"result":list}).to_string();
        let (mut client, mut stream) = peer(&[r#"{"id":1,"error":{"code":-32602}}"#, &reply]).await;
        let report = client
            .check_hook_coverage(Some("tid"), Some(Path::new("/work")), &expected)
            .await;
        assert_eq!(report.overall, Verified);
        assert_eq!(params(&mut stream).await, json!({"threadId":"tid"}));
        assert_eq!(params(&mut stream).await, json!({"cwds":["/work"]}));
    }

    #[test]
    fn malformed_ambiguous_or_error_rows_are_unknown() {
        let (expected, mut list) = fixture([SessionFlags; 3]);
        assert_eq!(coverage(&expected, &json!({})), Unknown);
        let by_cwd = |list: &Value| {
            verify_hook_coverage(list, false, Some(Path::new("/work")), &expected).overall
        };
        let row = list["data"][0].clone();
        list["data"].as_array_mut().unwrap().push(row);
        assert_eq!(coverage(&expected, &list), Unknown);
        assert_eq!(by_cwd(&list), Unknown);
        list["data"][0]["cwd"] = "/other".into();
        list["data"][0]["hooks"] = json!([]);
        assert_eq!(by_cwd(&list), Verified);
        // A handler in a different workspace cannot fill a local gap.
        let stop = list["data"][1]["hooks"]
            .as_array_mut()
            .unwrap()
            .pop()
            .unwrap();
        list["data"][0]["hooks"] = json!([stop]);
        assert_eq!(by_cwd(&list), Missing);
        list["data"][1]["errors"] = json!(["secret"]);
        assert_eq!(by_cwd(&list), Unknown);
        list["data"][1]["cwd"] = "/elsewhere".into();
        assert_eq!(by_cwd(&list), Unknown);
    }

    #[test]
    fn thread_and_workspace_queries_require_consistent_cwd() {
        let (expected, mut list) = fixture([SessionFlags; 3]);
        for cwd in [json!("/different"), Value::Null] {
            list["data"][0]["cwd"] = cwd;
            for thread in [true, false] {
                assert_eq!(
                    verify_hook_coverage(&list, thread, Some(Path::new("/work")), &expected)
                        .overall,
                    Unknown
                );
            }
        }
        list["data"]
            .as_array_mut()
            .unwrap()
            .push(json!({"cwd":"/work","hooks":[]}));
        assert_eq!(
            verify_hook_coverage(&list, false, Some(Path::new("/work")), &expected).overall,
            Unknown
        );
    }

    #[test]
    fn user_layer_requires_matching_key_even_with_exact_hash() {
        let (mut expected, mut list) = fixture([User; 3]);
        list["data"][0]["hooks"][0]
            .as_object_mut()
            .unwrap()
            .remove("key");
        assert_eq!(coverage(&expected, &list), Unknown);
        list["data"][0]["hooks"][0]["key"] = json!("different");
        assert_eq!(coverage(&expected, &list), Unknown);
        expected[0].key = None;
        assert_eq!(coverage(&expected, &list), Unknown);
    }

    #[test]
    fn pinned_duplicate_conflicts_even_with_a_different_home() {
        for pin in ["--home '/other instance'", "--home=/different"] {
            let (expected, mut list) = fixture([User; 3]);
            let mut duplicate = list["data"][0]["hooks"][0].clone();
            duplicate["command"] =
                format!("/bin/senate {pin} hook session-start --runtime codex").into();
            duplicate["currentHash"] = "different".into();
            duplicate["key"] = "different".into();
            list["data"][0]["hooks"]
                .as_array_mut()
                .unwrap()
                .push(duplicate);
            assert_eq!(coverage(&expected, &list), Unknown);
        }
    }

    #[test]
    fn user_hook_mutation_after_launch_decision() {
        let (expected, mut list) = fixture([User; 3]);
        list["data"][0]["hooks"][2]["currentHash"] = "different".into();
        assert_eq!(coverage(&expected, &list), Untrusted);
        list["data"][0]["hooks"].as_array_mut().unwrap().pop();
        assert_eq!(coverage(&expected, &list), Missing);
    }

    #[test]
    fn require_pinned_key_and_synchronous_unconditional_command() {
        let (expected, list) = fixture([SessionFlags; 3]);
        for (field, value) in [
            ("key", json!("other")),
            ("handlerType", json!("prompt")),
            ("async", json!(true)),
            ("matcher", json!("conditional")),
            ("timeoutSec", json!(9)),
        ] {
            let mut invalid = list.clone();
            invalid["data"][0]["hooks"][0][field] = value;
            assert_ne!(coverage(&expected, &invalid), Verified, "{field}");
        }
    }

    #[tokio::test]
    async fn rpc_errors_do_not_echo_payloads() {
        let secret = "secret".repeat(500);
        let err = RpcError::from_rpc(
            "thread/read",
            &secret,
            &json!({"message":"thread not found"}),
        );
        assert!(!format!("{err} {err:?}").contains("secret"));
        for reply in [
            json!({"id":1,"error":{"code":-32602,"message":secret}}).to_string(),
            json!({"id":1,"result":{"data":[{"private":secret}]}}).to_string(),
            json!({"id":1,"result":{"data":secret}}).to_string(),
            secret,
        ] {
            let (mut client, _peer) = peer(&[&reply]).await;
            let err = client.models().await.unwrap_err();
            let text = format!("{err} {err:?}");
            assert!(!text.contains("secret") && text.len() < 256);
        }
    }

    #[test]
    fn a_model_list_row_gives_its_efforts_and_speed_tiers() {
        let row = json!({
            "id": "gpt-6-sol",
            "isDefault": true,
            "supportedReasoningEfforts": [
                {"reasoningEffort": "low", "description": "Fast"},
                {"reasoningEffort": "high"}
            ],
            "serviceTiers": [{"id": "priority", "name": "Fast"}]
        });
        assert_eq!(
            CodexModel::from_row(&row).unwrap(),
            CodexModel {
                id: "gpt-6-sol".into(),
                is_default: true,
                efforts: Some(vec!["low".into(), "high".into()]),
                tiers: Some(vec!["priority".into()]),
            }
        );
        // An older catalog's bare tier ids; an empty list is standard alone.
        let older = json!({"id": "a", "serviceTiers": [], "additionalSpeedTiers": ["fast"]});
        assert_eq!(
            CodexModel::from_row(&older).unwrap().tiers,
            Some(vec!["fast".into()])
        );
        let standard = json!({"id": "b", "serviceTiers": []});
        assert_eq!(CodexModel::from_row(&standard).unwrap().tiers, Some(vec![]));
        // Lists left out are unknown, not empty.
        let bare = CodexModel::from_row(&json!({"id": "c"})).unwrap();
        assert_eq!(
            (bare.efforts, bare.tiers, bare.is_default),
            (None, None, false)
        );
        assert!(CodexModel::from_row(&json!({"name": "no id"})).is_none());
    }

    #[test]
    fn thread_states() {
        assert_eq!(
            ThreadState::parse(&json!({"type": "idle"})),
            ThreadState::Idle
        );
        assert_eq!(
            ThreadState::parse(&json!({"type": "active", "activeFlags": ["waitingOnApproval"]})),
            ThreadState::Active {
                flags: vec!["waitingOnApproval".into()]
            }
        );
        assert_eq!(
            ThreadState::parse(&json!({"type": "notLoaded"})),
            ThreadState::NotLoaded
        );
        assert!(matches!(
            RpcError::from_rpc("thread/read", "t", &json!({"code": -32600, "message": "thread not loaded: t"})),
            RpcError::NotLoaded(t) if t == "t"
        ));
    }
}
