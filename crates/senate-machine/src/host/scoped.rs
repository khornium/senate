//! Senate policy for process-local harness configuration. Only inspect the
//! user layer for duplicates. Never promote project hooks to trusted flags.
use crate::{install, mcp::SERVER_NAME};
use anyhow::{Context, Result};
use senate_host::{
    harness::{StdioServer, claude, codex},
    pty::Launch,
};
use serde_json::Value;
use std::path::{Path, PathBuf};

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
    Ok(serde_json::from_str(&text).unwrap_or_else(|_| {
        tracing::warn!(path = %path.display(), "invalid JSON, ignoring user registrations");
        Value::Null
    }))
}

fn codex_user(path: &Path) -> Result<Value> {
    Ok(toml::from_str(&read(path)?).unwrap_or_else(|_| {
        // A TOML parse error can contain the user's credentials.
        tracing::warn!(path = %path.display(), "invalid TOML, ignoring user registrations");
        Value::Null
    }))
}

fn claude_mcp_installed(opts: &install::InstallOptions) -> Result<bool> {
    let user = json(&opts.user_config)?;
    let Some(entry) = user["mcpServers"].get(SERVER_NAME) else {
        return Ok(false);
    };
    anyhow::ensure!(install::claude_mcp_matches(entry, &opts.exe), "{}", opts.locale.pick(
        "Claude 的用户级 mcpServers.senate 命令或参数与当前 Senate 不匹配。请运行 senate setup install --yes 刷新，或运行 senate setup uninstall --yes 移除旧配置。",
        "Claude's user-level mcpServers.senate command or arguments differ from this Senate installation. Run senate setup install --yes to refresh or senate setup uninstall --yes to remove the stale entry."
    ));
    Ok(true)
}

fn claude_installed(hooks: &Value, event: &str, sub: &str, want: &str) -> bool {
    let mut installed = false;
    for group in hooks[event].as_array().into_iter().flatten() {
        for handler in group["hooks"].as_array().into_iter().flatten() {
            let Some(command) = handler["command"].as_str() else {
                continue;
            };
            if handler["type"] != "command" {
                continue;
            }
            if command == want {
                installed = true;
            } else if install::is_runtime_hook(command, sub, "claude") {
                tracing::warn!(
                    event,
                    "stale Claude hook may fire twice if the old binary still exists. Run senate setup install --yes or senate setup uninstall --yes"
                );
            }
        }
    }
    installed
}

// Only the unconditional synchronous command form has the identity built
// by command_hash. A matcher or extra handler fields can change that hash.
fn codex_installed(hooks: &Value, event: &str, sub: &str, want: &str, path: &Path) -> bool {
    let label = sub.replace('-', "_");
    for (group, entry) in hooks[event].as_array().into_iter().flatten().enumerate() {
        if entry.get("matcher").is_some() {
            continue;
        }
        for (index, handler) in entry["hooks"].as_array().into_iter().flatten().enumerate() {
            if handler["type"] != "command"
                || handler["command"] != want
                || handler.get("async").is_some_and(|a| a != false)
                || handler.as_object().is_some_and(|obj| {
                    obj.keys()
                        .any(|k| !matches!(k.as_str(), "type" | "command" | "timeout" | "async"))
                })
            {
                continue;
            }
            let key = format!("{}:{label}:{group}:{index}", path.display());
            let state = &hooks["state"][key];
            let timeout = handler["timeout"].as_i64().unwrap_or(600).max(1);
            if state["enabled"] != false
                && state["trusted_hash"] == codex::command_hash(&label, want, timeout)
            {
                return true;
            }
        }
    }
    false
}

pub(super) fn gemini_dir(fixture: Option<&Path>) -> Result<PathBuf> {
    Ok(fixture
        .map(|home| home.join("fixture-agy-profile"))
        .or_else(dirs::home_dir)
        .context("cannot find the home directory")?
        .join(".gemini"))
}

/// Session settings replace a field in agy. Keep allow, deny and any
/// other permission rules together, without copying workspace trust.
pub(super) fn agy_permissions(gemini: &Path) -> Result<serde_json::Map<String, Value>> {
    let path = gemini.join("antigravity-cli/settings.json");
    let text = read(&path)?;
    let mut settings = if text.trim().is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?
    };
    install::agy::merge_settings(&mut settings).map_err(anyhow::Error::msg)?;
    settings["permissions"]
        .as_object_mut()
        .map(std::mem::take)
        .context("missing agy permissions")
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
    let lifecycle: Vec<_> = install::HOOKS
        .into_iter()
        .filter_map(|(event, sub)| {
            let command = install::runtime_hook_command(exe, sub, "claude");
            (!claude_installed(&settings["hooks"], event, sub, &command))
                .then_some((event, command))
        })
        .collect();
    let observer = install::hook_command(exe, "hosted-approval");
    #[cfg(unix)]
    let observer = format!("{observer} >/dev/null 2>&1 || :");
    let server = (!claude_mcp_installed(opts)?).then_some(StdioServer {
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
    let user = codex_user(path)?;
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
        if !codex_installed(&user["hooks"], event, sub, &command, path) {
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

    fn profile(root: &Path) -> Result<install::InstallOptions> {
        let opts = install::InstallOptions::resolve(
            root.join("my bin/senate"),
            Some(root.join("claude")),
            Some("claude".into()),
            install::Choice::Yes,
            Some(root.join("codex")),
            install::Choice::No,
            None,
        )?;
        fs::create_dir_all(&opts.claude_dir)?;
        fs::create_dir_all(opts.codex_config.as_ref().unwrap().parent().unwrap())?;
        Ok(opts)
    }

    fn overrides(opts: &install::InstallOptions) -> Result<Value> {
        let config = codex_config(&opts.exe, opts.codex_config.as_ref().unwrap())?;
        Ok(toml::from_str(
            &config.overrides().collect::<Vec<_>>().join("\n"),
        )?)
    }

    #[test]
    fn codex_dedup_requires_exact_enabled_trust_at_the_handler_index() -> Result<()> {
        let root = tempfile::tempdir()?;
        let opts = profile(root.path())?;
        let path = opts.codex_config.as_ref().unwrap();
        let exe = opts.exe.to_str().unwrap();
        let command = install::codex::hook_command(exe, "stop");
        let key = format!("{}:stop:1:0", path.display());
        let mut user = serde_json::json!({"hooks": {
            "Stop": [{"hooks":[{"type":"command","command":"other"}]},
                     {"hooks":[{"type":"command","command":command,"timeout":17,"async":false}]}],
            "state": {(&key): {}}
        }});
        let injected = |doc: &Value| -> Result<bool> {
            fs::write(path, toml::to_string(doc)?)?;
            Ok(overrides(&opts)?["hooks"]["Stop"].is_array())
        };
        assert!(injected(&user)?);
        user["hooks"]["state"][&key]["trusted_hash"] =
            codex::command_hash("stop", &command, 10).into();
        assert!(injected(&user)?);
        user["hooks"]["state"][&key]["trusted_hash"] =
            codex::command_hash("stop", &command, 17).into();
        assert!(!injected(&user)?);
        user["hooks"]["Stop"][1]["hooks"][0]["async"] = true.into();
        assert!(injected(&user)?);
        let old = install::codex::hook_command("/missing/senate", "stop");
        user["hooks"]["Stop"][1]["hooks"][0] =
            serde_json::json!({"type":"command","command":old,"timeout":17});
        user["hooks"]["state"][&key]["trusted_hash"] = codex::command_hash("stop", &old, 17).into();
        assert!(injected(&user)?);
        Ok(())
    }

    #[test]
    fn agy_preserves_existing_permissions_without_copying_workspace_trust() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let path = dir.join("antigravity-cli/settings.json");
        fs::create_dir_all(path.parent().unwrap())?;
        let want = serde_json::json!({
            "allow":["mcp(other/*)", install::agy::GRANT], "deny":["example"], "ask":["another"]
        });
        for allow in [serde_json::json!(["mcp(other/*)"]), want["allow"].clone()] {
            let mut user = serde_json::json!({"trustedWorkspaces":["other"], "permissions":want});
            user["permissions"]["allow"] = allow;
            fs::write(&path, user.to_string())?;
            let host = tempfile::tempdir()?;
            use senate_host::harness::agy;
            let _launch = agy::session_with_permissions(
                Launch::new("agy"),
                dir,
                host.path(),
                agy::Start::Resume("id"),
                agy_permissions(dir)?,
            )?;
            let settings = json(&host.path().join("agy-settings.json"))?;
            assert_eq!(settings["permissions"], want);
            assert_eq!(
                settings["trustedWorkspaces"],
                serde_json::json!([dir.canonicalize()?])
            );
            assert_eq!(json(&path)?, user);
        }
        Ok(())
    }

    #[test]
    fn stale_claude_server_is_actionable_and_never_overwritten() -> Result<()> {
        let root = tempfile::tempdir()?;
        let opts = profile(root.path())?;
        for server in [
            serde_json::json!({"command":"/missing/senate","args":["mcp"]}),
            serde_json::json!({"command":opts.exe,"args":["mcp","--runtime","codex"]}),
            serde_json::json!({"command":opts.exe,"args":["mcp", 42]}),
        ] {
            let user = serde_json::json!({"mcpServers":{"senate":server}}).to_string();
            fs::write(&opts.user_config, &user)?;
            let err = claude_session(Launch::new("fixture"), "id", false, root.path(), &opts)
                .err()
                .unwrap()
                .to_string();
            assert!(
                err.contains("senate setup install --yes")
                    && err.contains("senate setup uninstall --yes")
            );
            assert_eq!(read(&opts.user_config)?, user);
            assert!(!root.path().join("approval-hooks.json").exists());
        }
        Ok(())
    }

    #[test]
    fn malformed_profiles_still_get_complete_private_overlays() -> Result<()> {
        let root = tempfile::tempdir()?;
        let opts = profile(root.path())?;
        let files = [
            opts.settings_path(),
            opts.user_config.clone(),
            opts.codex_config.clone().unwrap(),
        ];
        for file in &files {
            fs::write(file, "[broken")?;
        }
        let launch = claude_session(Launch::new("fixture"), "id", true, root.path(), &opts)?;
        assert!(launch.arguments().iter().any(|a| a == "--mcp-config"));
        assert_eq!(
            json(&root.path().join("approval-hooks.json"))?["hooks"]
                .as_object()
                .unwrap()
                .len(),
            8
        );
        assert_eq!(
            overrides(&opts)?["hooks"]["state"]
                .as_object()
                .unwrap()
                .len(),
            3
        );
        for file in &files {
            assert_eq!(read(file)?, "[broken");
        }
        Ok(())
    }

    #[test]
    fn opt_in_registration_is_deduplicated_per_event() -> Result<()> {
        let root = tempfile::tempdir()?;
        let opts = profile(root.path())?;
        let path = opts.codex_config.as_ref().unwrap();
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
            Ok((settings["hooks"].clone(), overrides(&opts)?))
        };
        let (claude, codex) = launch()?;
        assert_eq!(claude.as_object().unwrap().len(), 4);
        assert!(codex.get("hooks").is_none());
        assert!(install::plan(&opts)?.is_noop());
        let mut settings = json(&opts.settings_path())?;
        settings["hooks"]["Stop"][0]["hooks"][0]["command"] =
            install::runtime_hook_command("/deleted/senate", "stop", "claude").into();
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
