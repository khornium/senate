//! App-server session overrides. Trust is specific to the exact command,
//! event, timeout and position in Codex's synthetic session-flags layer.
use crate::harness::StdioServer;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

#[cfg(windows)]
const FLAGS_PATH: &str = r"C:\<session-flags>\config.toml";
#[cfg(not(windows))]
const FLAGS_PATH: &str = "/<session-flags>/config.toml";

/// Where an expected Codex lifecycle hook comes from at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExpectedHookSource {
    SessionFlags,
    User,
}

/// Non-secret expectation for one required Codex lifecycle hook, persisted
/// before RPC readiness so post-launch diagnostics compare against the exact
/// launch decision rather than re-reading mutable user configuration on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpectedHook {
    /// PascalCase TOML / camelCase wire event name (`SessionStart`, `UserPromptSubmit`, `Stop`).
    pub event: String,
    pub source: ExpectedHookSource,
    /// Expected `key` reported by `hooks/list` (`<sourcePath>:<label>:<group>:<index>`), if pinned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Expected normalized declaration `sha256:...` (`command_hash`).
    pub expected_hash: String,
    /// Expected synchronous command timeout in seconds.
    pub timeout_sec: u64,
}

/// Synthetic `sourcePath` Codex reports for `-c hooks.*` overrides.
pub const fn session_flags_source_path() -> &'static str {
    FLAGS_PATH
}

/// Codex hashes the normalized single-handler group as sorted compact JSON.
/// `label` is the snake_case event key, e.g. `user_prompt_submit`.
pub fn command_hash(label: &str, command: &str, timeout: i64) -> String {
    let mut identity = json!({
        "event_name": label,
        "hooks": [{"type":"command", "command":command, "timeout":timeout, "async":false}]
    });
    identity.sort_all_objects();
    format!("sha256:{:x}", Sha256::digest(identity.to_string()))
}

/// Stdio MCP servers and up to one trusted command per event.
/// No user or project declarations are copied into this layer.
#[derive(Default)]
pub struct SessionConfig {
    hooks: toml::Table,
    servers: toml::Table,
    states: toml::Table,
}

impl SessionConfig {
    pub fn stdio(&mut self, server: StdioServer<'_>, approval: &str) {
        let mut entry = toml::toml! {
            command = (server.command)
            default_tools_approval_mode = (approval)
        };
        entry.insert(
            "args".into(),
            toml::Value::Array(server.args.iter().map(|arg| (*arg).into()).collect()),
        );
        if !server.env.is_empty() {
            let mut env_table = toml::Table::new();
            for (k, v) in server.env {
                env_table.insert((*k).into(), (*v).into());
            }
            entry.insert("env".into(), toml::Value::Table(env_table));
        }
        self.servers.insert(server.name.into(), entry.into());
    }

    /// Use the event's native name and its snake_case trust label.
    pub fn hook(&mut self, event: &str, label: &str, command: &str, timeout: i64) {
        let hash = command_hash(label, command, timeout);
        let key = format!("{FLAGS_PATH}:{label}:0:0");
        let handler = toml::toml! {
            type = "command"
            command = (command)
            timeout = (timeout)
        };
        let group = toml::toml! { hooks = [(handler)] };
        self.hooks
            .insert(event.into(), toml::Value::Array(vec![group.into()]));
        self.states
            .insert(key, toml::toml! { trusted_hash = (hash) }.into());
    }

    /// TOML assignments suitable for individual app-server `-c` arguments.
    pub fn overrides(&self) -> impl Iterator<Item = String> {
        // Dotted -c paths split the literal ".toml" in each state key.
        let mut hooks = self.hooks.clone();
        if !self.states.is_empty() {
            hooks.insert("state".into(), self.states.clone().into());
        }
        [("hooks", hooks), ("mcp_servers", self.servers.clone())]
            .into_iter()
            .filter(|(_, table)| !table.is_empty())
            .map(|(name, table)| format!("{name}={}", toml::Value::Table(table)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::client::{HookCoverageState, verify_hook_coverage};

    const HOOKS: [(&str, &str, &str); 3] = [
        ("Stop", "stop", "example"),
        (
            "SessionStart",
            "session_start",
            r#""C:\my dir\abc.exe" start"#,
        ),
        ("UserPromptSubmit", "user_prompt_submit", "example prompt"),
    ];

    fn fixture() -> SessionConfig {
        let mut config = SessionConfig::default();
        config.stdio(
            StdioServer {
                name: "example",
                command: "example",
                args: &["mcp", "--runtime", "codex"],
                env: &[],
            },
            "approve",
        );
        for (event, label, command) in HOOKS {
            config.hook(event, label, command, 10);
        }
        config
    }

    #[test]
    fn flags_preserve_quoted_keys_and_exact_handler_hashes() {
        let args = fixture().overrides().collect::<Vec<_>>();
        assert_eq!(args.len(), 2);
        let doc: toml::Table = toml::from_str(&args.join("\n")).unwrap();
        assert_eq!(
            doc["mcp_servers"]["example"]["args"][2].as_str(),
            Some("codex")
        );
        let states = doc["hooks"]["state"].as_table().unwrap();
        assert_eq!(states.len(), 3);
        assert_eq!(
            states[&format!("{FLAGS_PATH}:stop:0:0")]["trusted_hash"].as_str(),
            Some("sha256:314985c3d92d61423c9ee705892d5033138f1ddb4a59cf4a179b52acaa0a2033")
        );
    }

    #[tokio::test]
    async fn codex_accepts_session_flags_when_installed() {
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let isolated = || {
            let mut cmd = tokio::process::Command::new("codex");
            cmd.current_dir(project.path())
                .env("HOME", home.path())
                .env("CODEX_HOME", home.path())
                .kill_on_drop(true);
            cmd
        };
        let required = std::env::var_os("SENATE_REQUIRE_REAL_HARNESSES").is_some_and(|v| v == "1");
        let version = match isolated().arg("--version").output().await {
            Err(e) if !required && e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("Skipping real Codex app-server test because codex is absent from PATH");
                return;
            }
            other => other.expect("codex --version failed"),
        };
        let stdout = String::from_utf8_lossy(&version.stdout);
        let compatible = stdout.split_whitespace().any(|word| {
            let mut parts = word.split('.');
            parts.next() == Some("0")
                && parts
                    .next()
                    .and_then(|n| n.parse::<u32>().ok())
                    .is_some_and(|minor| minor >= 178)
                && parts.next().is_some_and(|n| n.parse::<u32>().is_ok())
        });
        assert!(
            version.status.success() && compatible,
            "Codex 0.178.0 or newer 0.x required, got {stdout}"
        );
        let command = || {
            let mut cmd = isolated();
            cmd.args(["app-server", "--strict-config", "-c"])
                .arg(super::super::projects_trust_override(project.path()))
                .args(
                    fixture()
                        .overrides()
                        .flat_map(|value| ["-c".to_owned(), value]),
                );
            cmd
        };
        let output = command()
            .arg("--print-startup-config")
            .output()
            .await
            .unwrap();
        // A fresh CODEX_HOME can produce benign alias warnings on stderr.
        assert!(output.status.success(), "strict startup config failed");
        let _: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        // Startup validation alone cannot prove trust. Ask the actual
        // discovery engine, including a competing project declaration.
        std::fs::create_dir(project.path().join(".git")).unwrap();
        std::fs::create_dir(project.path().join(".codex")).unwrap();
        std::fs::write(
            project.path().join(".codex/hooks.json"),
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"workspace"}]}]}}"#,
        )
        .unwrap();
        let mut child = command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut reply = serde_json::Value::Null;
            for request in [
                json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"test","version":"1"},"capabilities":{"experimentalApi":true}}}),
                json!({"id":2,"method":"hooks/list","params":{}}),
            ] {
                stdin.write_all(format!("{request}\n").as_bytes()).await.unwrap();
                loop {
                    let line = lines.next_line().await.unwrap().unwrap();
                    let message: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if message["id"] == request["id"] {
                        assert!(message["error"].is_null(), "Codex RPC failed");
                        reply = message;
                        break;
                    }
                }
            }
            reply
        }).await.unwrap();
        child.kill().await.unwrap();
        let expected = HOOKS.map(|(event, label, command)| ExpectedHook {
            event: event.into(),
            source: ExpectedHookSource::SessionFlags,
            key: Some(format!("{FLAGS_PATH}:{label}:0:0")),
            expected_hash: command_hash(label, command, 10),
            timeout_sec: 10,
        });
        let report = verify_hook_coverage(&reply["result"], false, Some(project.path()), &expected);
        assert_eq!(report.overall, HookCoverageState::Verified, "{report:?}");
        let hooks = reply["result"]["data"][0]["hooks"].as_array().unwrap();
        assert!(
            hooks
                .iter()
                .any(|h| h["source"] == "project" && h["trustStatus"] == "untrusted")
        );
        assert!(!home.path().join("config.toml").exists());
    }
}
