//! Senate policy for process-local harness configuration. Only inspect the
//! user layer for duplicates. Never promote project hooks to trusted flags.
use crate::{install, mcp::SERVER_NAME};
use anyhow::{Context, Result};
use senate_host::{
    harness::{StdioServer, claude, codex},
    pty::Launch,
};
use serde_json::Value;
use std::path::Path;

fn read(path: &Path) -> Result<String> {
    if !crate::testenv::confined(path) {
        return Ok(String::new());
    }
    match std::fs::read_to_string(path) {
        Ok(data) => Ok(data),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn json(path: &Path) -> Result<Value> {
    let text = read(path)?;
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))
}

fn installed(
    hooks: &Value,
    event: &str,
    sub: &str,
    runtime: &str,
    want: &str,
    codex_path: Option<&Path>,
) -> bool {
    for (group, entry) in hooks[event].as_array().into_iter().flatten().enumerate() {
        for (index, handler) in entry["hooks"].as_array().into_iter().flatten().enumerate() {
            let Some(command) = handler["command"].as_str() else {
                continue;
            };
            if handler["type"] != "command"
                || !(command == want || install::is_runtime_hook(command, sub, runtime))
            {
                continue;
            }
            if let Some(path) = codex_path {
                let key = format!(
                    "{}:{}:{group}:{index}",
                    path.display(),
                    sub.replace('-', "_")
                );
                if hooks["state"][key]["enabled"] == false {
                    continue;
                }
            }
            return true;
        }
    }
    false
}

pub(super) fn claude_session(
    cmd: Launch,
    id: &str,
    resume: bool,
    dir: &Path,
    opts: &install::InstallOptions,
) -> Result<Launch> {
    let exe = opts.exe.to_str().context("non-UTF-8 Claude bridge path")?;
    let settings = json(&opts.settings_path())?;
    let user = json(&opts.user_config)?;
    let lifecycle: Vec<_> = install::HOOKS
        .into_iter()
        .filter_map(|(event, sub)| {
            let command = install::runtime_hook_command(exe, sub, "claude");
            (!installed(&settings["hooks"], event, sub, "claude", &command, None))
                .then_some((event, command))
        })
        .collect();
    let observer = install::hook_command(exe, "hosted-approval");
    #[cfg(unix)]
    let observer = format!("{observer} >/dev/null 2>&1 || :");
    let server = user["mcpServers"][SERVER_NAME]
        .is_null()
        .then_some(StdioServer {
            name: SERVER_NAME,
            command: exe,
            args: &["mcp"],
        });
    Ok(claude::session_with_config(
        cmd,
        id,
        resume,
        dir,
        claude::SessionConfig {
            observer: &observer,
            accept_inbound: true,
            lifecycle: &lifecycle,
            timeout: install::HOOK_TIMEOUT_SECS,
            server,
        },
    )?)
}

pub(super) fn codex_config(exe: &Path, path: &Path) -> Result<codex::SessionConfig> {
    let exe = exe.to_str().context("non-UTF-8 Codex bridge path")?;
    let user: Value = toml::from_str(&read(path)?)
        .map_err(|_| anyhow::anyhow!("invalid TOML in {}", path.display()))?;
    let mut config = codex::SessionConfig::default();
    config.stdio(
        StdioServer {
            name: SERVER_NAME,
            command: exe,
            args: &["mcp", "--runtime", "codex"],
        },
        "approve",
    );
    for (event, sub) in install::HOOKS {
        // The host sends HostedSessionEnd even on crash. Prompt submission
        // still drives checks.alive and Working, independently of WS delivery.
        if event == "SessionEnd" {
            continue;
        }
        let command = install::codex::hook_command(exe, sub);
        if !installed(&user["hooks"], event, sub, "codex", &command, Some(path)) {
            config.hook(
                event,
                &sub.replace('-', "_"),
                &command,
                install::codex::timeout_for(event),
            );
        }
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn opt_in_registration_is_deduplicated_per_event() -> Result<()> {
        let root = tempfile::tempdir()?;
        let opts = install::InstallOptions::resolve(
            root.path().join("my bin/senate"),
            Some(root.path().join("claude")),
            Some("claude".into()),
            install::Choice::Yes,
            Some(root.path().join("codex")),
            install::Choice::No,
            None,
        )?;
        let path = opts.codex_config.as_ref().unwrap();
        fs::create_dir_all(&opts.claude_dir)?;
        fs::create_dir_all(path.parent().unwrap())?;
        // Claude normally writes this via its own CLI.
        fs::write(
            &opts.user_config,
            serde_json::json!({"mcpServers":{
                "senate":{"command":opts.exe,"args":["mcp"]}, "other":{"command":"other"}
            }})
            .to_string(),
        )?;
        install::apply(&install::plan(&opts)?, &opts)?;
        let launch = || -> Result<_> {
            let dir = tempfile::tempdir()?;
            let cmd = claude_session(Launch::new("fixture"), "id", true, dir.path(), &opts)?;
            assert!(!cmd.arguments().iter().any(|arg| arg == "--mcp-config"));
            let settings = json(&dir.path().join("approval-hooks.json"))?;
            let config = codex_config(&opts.exe, path)?;
            let toml: Value = toml::from_str(&config.overrides().collect::<Vec<_>>().join("\n"))?;
            Ok((settings["hooks"].clone(), toml))
        };
        let (claude, codex) = launch()?;
        assert_eq!(claude.as_object().unwrap().len(), 4);
        assert!(codex.get("hooks").is_none());
        assert!(install::plan(&opts)?.is_noop());
        let mut settings = json(&opts.settings_path())?;
        settings["hooks"]["Stop"][0]["hooks"][0]["command"] = "someone-else".into();
        fs::write(opts.settings_path(), settings.to_string())?;
        let key = format!("{}:stop:0:0", path.display());
        let mut user: toml::Table = toml::from_str(&read(path)?)?;
        user.get_mut("hooks").unwrap()["state"][&key]
            .as_table_mut()
            .unwrap()
            .insert("enabled".into(), false.into());
        fs::write(path, toml::to_string(&user)?)?;
        let (claude, codex) = launch()?;
        assert_eq!(claude.as_object().unwrap().len(), 5);
        assert!(claude["Stop"].is_array());
        assert!(codex["hooks"]["Stop"].is_array());
        assert_eq!(codex["hooks"]["state"].as_object().unwrap().len(), 1);
        Ok(())
    }
}
