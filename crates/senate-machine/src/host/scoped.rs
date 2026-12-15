//! Senate policy for process-local harness configuration. Only inspect the
//! user layer for duplicates. Never promote project hooks to trusted flags.
use crate::{delivery::codex::HostedAppServer, install, ipc::HostedRuntime, mcp::SERVER_NAME};
use anyhow::{Context, Result};
use senate_core::Locale;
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

fn claude_commands<'a>(hooks: &'a Value, event: &str) -> impl Iterator<Item = &'a str> {
    hooks[event]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|group| group["hooks"].as_array().into_iter().flatten())
        .filter(|handler| handler["type"] == "command")
        .filter_map(|handler| handler["command"].as_str())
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

// A service can use a managed copy of the CLI while the user installed
// their integration with another working Senate executable.
fn registered_bridge<'a>(server: &'a Value, current: &Path, args: &[&str]) -> Option<&'a str> {
    if server["enabled"] == false
        || server["disabled"] == true
        || server["args"] != serde_json::json!(args)
    {
        return None;
    }
    let exe = server["command"].as_str()?;
    let path = Path::new(exe);
    (path == current
        || (path.is_absolute()
            && install::runs_senate(&install::command_word(exe))
            && super::executable(path)))
    .then_some(exe)
}

const CODEX_ARGS: &[&str] = &["mcp", "--runtime", "codex"];

fn hosted_codex_hooks() -> impl Iterator<Item = (&'static str, &'static str)> {
    // The host sends HostedSessionEnd even on crash. Prompt submission
    // still drives checks.alive and Working, independently of WS delivery.
    install::HOOKS
        .into_iter()
        .filter(|(event, _)| *event != "SessionEnd")
}

pub(crate) fn shared_codex_ready(path: &Path, bridge: &Path) -> Result<bool> {
    let user = codex_user(path)?;
    let Some(exe) = registered_bridge(&user["mcp_servers"][SERVER_NAME], bridge, CODEX_ARGS) else {
        return Ok(false);
    };
    Ok(hosted_codex_hooks().all(|(event, sub)| {
        codex_installed(
            &user["hooks"],
            event,
            sub,
            &install::codex::hook_command(exe, sub),
            path,
        )
    }))
}

fn native_agy_ready(gemini: &Path, bridge: &Path) -> Result<bool> {
    let config = gemini.join("config");
    let servers = json(&config.join("mcp_config.json"))?;
    let Some(exe) = registered_bridge(
        &servers["mcpServers"][SERVER_NAME],
        bridge,
        &install::agy::mcp_args(),
    ) else {
        return Ok(false);
    };
    let hooks = json(&config.join("hooks.json"))?;
    if hooks[SERVER_NAME]["enabled"] == false || hooks[SERVER_NAME]["disabled"] == true {
        return Ok(false);
    }
    Ok(install::agy::HOOKS.into_iter().all(|(event, sub)| {
        let want = install::runtime_hook_command(exe, sub, "agy");
        hooks[SERVER_NAME][event]
            .as_array()
            .is_some_and(|handlers| {
                handlers.iter().any(|h| {
                    h["type"] == "command" && h["command"] == want && h["enabled"] != false
                })
            })
    }))
}

/// Run in the daemon before spawning a backend, opening a thread or
/// publishing a host. The session helper's stderr may be unavailable.
pub(crate) fn preflight(
    runtime: HostedRuntime,
    mode: HostedAppServer,
    bridge: &Path,
    program: &Path,
    fixture: Option<&Path>,
    locale: Locale,
) -> Result<Option<String>> {
    match runtime {
        HostedRuntime::Claude => {
            let opts = install::InstallOptions::resolve_claude(
                crate::paths::without_verbatim(&bridge.canonicalize()?),
                fixture.map(|home| home.join("fixture-claude-profile")),
                Some(program.to_owned()),
            )?
            .with_locale(locale);
            claude_mcp_installed(&opts)?;
            let settings = json(&opts.settings_path())?;
            let exe = opts.exe.to_str().context("non-UTF-8 Claude bridge path")?;
            for (event, sub) in install::HOOKS {
                let want = install::runtime_hook_command(exe, sub, "claude");
                if claude_commands(&settings["hooks"], event)
                    .any(|cmd| cmd != want && install::is_runtime_hook(cmd, sub, "claude"))
                {
                    let message = locale.pick(
                        format!("Claude 的旧 Senate {event} 钩子仍在配置中。若旧程序仍可运行，事件可能重复触发。请运行 senate setup install --yes 或 senate setup uninstall --yes。"),
                        format!("A stale Claude {event} hook may fire twice if the old Senate binary still exists. Run senate setup install --yes or senate setup uninstall --yes.")
                    );
                    tracing::warn!("{message}");
                    return Ok(Some(message));
                }
            }
        }
        HostedRuntime::Agy => {
            let gemini = gemini_dir(fixture)?;
            let help = locale.pick(
                "原生 agy TUI 需要 ~/.gemini/config/hooks.json 和 mcp_config.json 中的 Senate 集成。请运行 senate setup install --yes，或使用无需全局配置的 senate acp agy。",
                "Native agy TUI requires Senate hooks and MCP in ~/.gemini/config/hooks.json and mcp_config.json. Run senate setup install --yes or use senate acp agy without global setup."
            );
            anyhow::ensure!(native_agy_ready(&gemini, bridge).context(help)?, "{help}");
        }
        HostedRuntime::Codex => {
            let home =
                install::codex::home(fixture.map(|home| home.join("fixture-codex-profile")))?;
            let path = home.join("config.toml");
            if mode == HostedAppServer::Dedicated {
                // The detached supervisor has no stderr. Report malformed
                // input here and let it prepare the complete session flags.
                return Ok(codex_user(&path)?.is_null().then(|| locale.pick(
                    "Codex config.toml 解析失败。Senate 将提供会话配置，Codex 仍可能拒绝损坏的文件。",
                    "Could not parse Codex config.toml. Senate will supply session settings. Codex may still reject the file."
                ).to_owned()));
            }
            let help = locale.pick(
                "共享 Codex app-server 需要在 CODEX_HOME/config.toml 中启用 Senate MCP 及受信任的钩子。请运行 senate setup install --yes 并检查启用状态，或改用 dedicated 模式。",
                "Shared Codex requires enabled Senate MCP and trusted hooks in CODEX_HOME/config.toml. Run senate setup install --yes and check they are enabled, or use dedicated mode."
            );
            anyhow::ensure!(shared_codex_ready(&path, bridge).context(help)?, "{help}");
        }
        HostedRuntime::Acp => {}
    }
    Ok(None)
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
            (!claude_commands(&settings["hooks"], event).any(|cmd| cmd == command))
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
        env: &[],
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
            env: &[],
            server,
        },
    )?)
}

pub(super) fn codex_config(exe: &Path, path: &Path) -> Result<codex::SessionConfig> {
    Ok(codex_config_for_home(exe, path, None)?.0)
}

pub(super) fn codex_config_for_home(
    exe: &Path,
    path: &Path,
    _senate_home: Option<&Path>,
) -> Result<(codex::SessionConfig, Vec<codex::ExpectedHook>)> {
    let user = codex_user(path)?;
    let installed = registered_bridge(&user["mcp_servers"][SERVER_NAME], exe, CODEX_ARGS);
    let exe = exe.to_str().context("non-UTF-8 Codex bridge path")?;
    let mut config = codex::SessionConfig::default();
    config.stdio(
        StdioServer {
            name: SERVER_NAME,
            command: exe,
            args: CODEX_ARGS,
            env: &[],
        },
        "approve",
    );
    let mut expected = Vec::new();
    for (event, sub) in hosted_codex_hooks() {
        let label = sub.replace('-', "_");
        let timeout = install::codex::timeout_for(event);
        let timeout_sec = u64::try_from(timeout.max(1)).unwrap_or(10);
        let command = install::codex::hook_command(exe, sub);
        let matches = |cmd: &str| codex_installed(&user["hooks"], event, sub, cmd, path);
        if matches(&command) {
            expected.push(codex::ExpectedHook {
                event: event.to_owned(),
                source: codex::ExpectedHookSource::User,
                key: None,
                expected_hash: codex::command_hash(&label, &command, timeout),
                timeout_sec,
            });
        } else if let Some(other) = installed
            .filter(|other| *other != exe && matches(&install::codex::hook_command(other, sub)))
        {
            let other_cmd = install::codex::hook_command(other, sub);
            expected.push(codex::ExpectedHook {
                event: event.to_owned(),
                source: codex::ExpectedHookSource::User,
                key: None,
                expected_hash: codex::command_hash(&label, &other_cmd, timeout),
                timeout_sec,
            });
        } else {
            config.hook(event, &label, &command, timeout);
            expected.push(codex::ExpectedHook {
                event: event.to_owned(),
                source: codex::ExpectedHookSource::SessionFlags,
                key: Some(format!(
                    "{}:{label}:0:0",
                    codex::session_flags_source_path()
                )),
                expected_hash: codex::command_hash(&label, &command, timeout),
                timeout_sec,
            });
        }
    }
    Ok((config, expected))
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
    fn preflight_returns_nonfatal_profile_warnings_to_the_launcher() -> Result<()> {
        let root = tempfile::tempdir()?;
        let exe = std::env::current_exe()?;
        let check = |runtime| {
            preflight(
                runtime,
                HostedAppServer::Dedicated,
                &exe,
                &exe,
                Some(root.path()),
                Locale::En,
            )
        };
        assert!(check(HostedRuntime::Claude)?.is_none());
        assert!(check(HostedRuntime::Codex)?.is_none());
        let claude = root.path().join("fixture-claude-profile");
        fs::create_dir_all(&claude)?;
        let mut settings = serde_json::json!({});
        install::merge_settings(&mut settings, "/missing/senate").unwrap();
        fs::write(claude.join("settings.json"), settings.to_string())?;
        assert!(
            check(HostedRuntime::Claude)?
                .unwrap()
                .contains("fire twice")
        );
        let codex = root.path().join("fixture-codex-profile");
        fs::create_dir_all(&codex)?;
        fs::write(codex.join("config.toml"), "[broken")?;
        assert!(
            check(HostedRuntime::Codex)?
                .unwrap()
                .contains("config.toml")
        );
        Ok(())
    }

    #[test]
    fn native_agy_requires_both_registrations_but_acp_does_not() -> Result<()> {
        let root = tempfile::tempdir()?;
        let exe = std::env::current_exe()?;
        let check = |runtime| {
            preflight(
                runtime,
                HostedAppServer::Dedicated,
                &exe,
                &exe,
                Some(root.path()),
                Locale::Zh,
            )
        };
        assert!(check(HostedRuntime::Acp)?.is_none());
        let err = check(HostedRuntime::Agy).unwrap_err().to_string();
        assert!(err.contains("原生 agy") && err.contains("senate acp agy"));
        let gemini = gemini_dir(Some(root.path()))?;
        let plan = install::agy::plan(&gemini, exe.to_str().unwrap())?;
        fs::create_dir_all(gemini.join("config"))?;
        fs::write(&plan.mcp.path, plan.mcp.after.to_string())?;
        assert!(check(HostedRuntime::Agy).is_err());
        fs::write(&plan.hooks.path, plan.hooks.after.to_string())?;
        assert!(check(HostedRuntime::Agy)?.is_none());
        fs::write(&plan.mcp.path, "{}")?;
        assert!(check(HostedRuntime::Agy).is_err());
        assert!(!plan.settings.path.exists());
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
        assert!(shared_codex_ready(path, &opts.exe)?);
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
        assert!(!shared_codex_ready(path, &opts.exe)?);
        assert!(codex["hooks"]["Stop"].is_array());
        assert_eq!(codex["hooks"]["state"].as_object().unwrap().len(), 1);
        Ok(())
    }
}
