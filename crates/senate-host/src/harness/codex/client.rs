//! JSON-RPC operations on a caller-authenticated Codex WebSocket.
//! Delivery, retries and authorization are the embedding application's.
use super::ws::{WebSocket, WsReader, WsWriter};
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
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if message.starts_with("thread not loaded") || message.starts_with("thread not found") {
            return Self::NotLoaded(thread.to_string());
        }
        Self::Rpc {
            method: method.to_string(),
            code,
            message,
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

pub(super) fn session_hooks_trusted(result: &Value) -> Result<bool, RpcError> {
    let hooks = result["data"][0]["hooks"]
        .as_array()
        .ok_or_else(|| RpcError::Protocol("missing hooks in hooks/list response".into()))?;
    // All events may be supplied by the user layer. In that case there
    // are no session declarations to validate.
    Ok(hooks
        .iter()
        .filter(|hook| hook["source"] == "sessionFlags")
        .all(|hook| hook["enabled"] == true && hook["trustStatus"] == "trusted"))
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

    /// Inspect only the process-scoped hooks in the server's startup directory.
    pub async fn session_hooks_trusted(&mut self) -> Result<bool, RpcError> {
        session_hooks_trusted(&self.request("hooks/list", "", json!({})).await?)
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
            .map_err(|e| RpcError::Protocol(format!("thread/loaded/list: {e}")))?;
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
                .map_err(|e| RpcError::Protocol(format!("model/list: {e}")))?;
            for row in &page.data {
                models.push(CodexModel::from_row(row).ok_or_else(|| {
                    RpcError::Protocol(format!("model/list: a model without an id: {row}"))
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
    #[test]
    fn session_trust_probe_ignores_project_hooks_and_reports_disabled_or_modified_flags() {
        let mut list = json!({"data":[{"hooks":[
            {"source":"project","enabled":true,"trustStatus":"untrusted"},
            {"source":"sessionFlags","enabled":true,"trustStatus":"trusted"}
        ]}]});
        assert!(session_hooks_trusted(&list).unwrap());
        list["data"][0]["hooks"][1]["enabled"] = false.into();
        assert!(!session_hooks_trusted(&list).unwrap());
        list["data"][0]["hooks"][1]["enabled"] = true.into();
        list["data"][0]["hooks"][1]["trustStatus"] = "modified".into();
        assert!(!session_hooks_trusted(&list).unwrap());
        assert!(session_hooks_trusted(&json!({})).is_err());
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
