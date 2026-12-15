//! Senate policy for process-local harness configuration. Only inspect the
//! user layer for duplicates. Never promote project hooks to trusted flags.
use crate::install::{env_matches, equivalent, split_home};
use crate::{delivery::codex::HostedAppServer, install, ipc::HostedRuntime, mcp::SERVER_NAME};
use agentamer::{
    harness::{StdioServer, claude, codex},
    pty::Launch,
};
use anyhow::{Context, Result};
use senate_core::Locale;
use serde_json::Value;
use std::path::{Path, PathBuf};

fn read(path: &Path) -> Result<String> {
    // Unit tests supply explicit temporary profiles. Never fall back to
    // the developer's default or environment-selected harness profiles.
    #[cfg(test)]
    if dirs::home_dir().is_some_and(|home| {
        [".claude", ".claude.json", ".codex", ".gemini"]
            .iter()
            .any(|name| path.starts_with(home.join(name)))
    }) || ["CLAUDE_CONFIG_DIR", "CODEX_HOME"]
        .iter()
        .filter_map(std::env::var_os)
        .filter(|root| !root.is_empty())
        .any(|root| path.starts_with(root))
    {
        return Ok(String::new());
    }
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

fn default_home() -> Option<PathBuf> {
    dirs::home_dir().map(|p| p.join(".senate"))
}

fn is_default(home: &Path) -> bool {
    default_home().is_some_and(|p| crate::paths::same_home(&p, home))
}

fn disabled(entry: &Value) -> bool {
    entry["enabled"] == false || entry["disabled"] == true
}

fn registered_bridge(
    server: &Value,
    current: &Path,
    args: &[&str],
    home: &Path,
    neutral: bool,
) -> bool {
    let Some(words) = server["args"]
        .as_array()
        .and_then(|v| v.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
    else {
        return false;
    };
    let (pin, rest) = split_home(&words);
    install::stdio_entry(server)
        && !disabled(server)
        && rest == args
        && env_matches(&server["env"], home)
        && pin.map_or_else(
            || neutral || server["env"].get("SENATE_HOME").is_some(),
            |p| install::pin_matches(p, home),
        )
        && server["command"]
            .as_str()
            .is_some_and(|exe| equivalent(current, Path::new(exe), home))
}

fn claude_mcp_installed(opts: &install::InstallOptions, home: &Path) -> Result<bool> {
    let user = json(&opts.user_config)?;
    if user["disabledMcpServers"]
        .as_array()
        .is_some_and(|list| list.iter().any(|s| s == SERVER_NAME))
    {
        anyhow::bail!(
            "{}",
            opts.locale.pick(
                "Claude 已禁用 Senate MCP，请检查 disabledMcpServers。",
                "Claude disabled Senate MCP. Check disabledMcpServers."
            )
        );
    }
    let Some(entry) = user["mcpServers"].get(SERVER_NAME) else {
        return Ok(false);
    };
    // A known Senate registration for a different home can be shadowed
    // by this process's --mcp-config. It is never edited here.
    anyhow::ensure!(install::senate_mcp(entry, &opts.exe, home, "claude", true), "{}", opts.locale.pick(
        "Claude 的 mcpServers.senate 已被其他服务占用，请先重命名。",
        "Claude mcpServers.senate belongs to another server. Rename the conflicting entry first."
    ));
    anyhow::ensure!(
        !disabled(entry),
        "{}",
        opts.locale.pick(
            "Claude 已禁用 mcpServers.senate。",
            "Claude mcpServers.senate is disabled by the user."
        )
    );
    Ok(registered_bridge(
        entry,
        &opts.exe,
        &["mcp"],
        home,
        is_default(home),
    ))
}

#[derive(Debug, PartialEq)]
enum HookStatus {
    ExactAndEffective,
    Incompatible(&'static str),
    DisabledByUser,
    Stale,
    Missing,
    Unknown,
}

fn classify_claude(
    settings: &Value,
    event: &str,
    sub: &str,
    exe: &Path,
    home: &Path,
) -> HookStatus {
    use HookStatus::*;
    if settings["disableAllHooks"] == true {
        return DisabledByUser;
    }
    let mut status = Missing;
    for group in settings["hooks"][event].as_array().into_iter().flatten() {
        for handler in group["hooks"].as_array().into_iter().flatten() {
            let Some(cmd) = handler["command"].as_str() else {
                continue;
            };
            let Some(words) = install::command_words(cmd) else {
                if cmd.contains("senate") && cmd.contains(" hook ") {
                    return Unknown;
                }
                continue;
            };
            let Some(program) = words.first() else {
                continue;
            };
            let path = Path::new(program);
            let exact = equivalent(exe, path, home);
            if !exact && !install::senate_name(program) {
                continue;
            }
            let args: Vec<_> = words[1..].iter().map(String::as_str).collect();
            let (pin, rest) = split_home(&args);
            if !rest.contains(&"hook") {
                continue;
            }
            if disabled(group) || disabled(handler) {
                if status != ExactAndEffective {
                    status = DisabledByUser;
                }
                continue;
            }
            if !exact
                && path.is_absolute()
                && (!super::executable(path) || install::is_runtime_hook(cmd, sub, "claude", exe))
            {
                if status == Missing {
                    status = Stale;
                }
                continue;
            }
            if !exact {
                return Incompatible("command");
            }
            if status == ExactAndEffective {
                return Incompatible("duplicate");
            }
            if !matches!(rest, ["hook",s] | ["hook",s,"--runtime","claude"] | ["hook",s,"--runtime=claude"] if *s == sub)
            {
                return Incompatible("argv");
            }
            if !pin.map_or_else(
                || env_matches(&settings["env"], home),
                |p| install::pin_matches(p, home),
            ) {
                return Incompatible("SENATE_HOME");
            }
            if group.get("matcher").is_some_and(|m| m != "*") {
                return Incompatible("matcher");
            }
            if handler.get("async").is_some_and(|a| a != false) {
                return Incompatible("async");
            }
            let min = match event {
                "SessionStart" => 10,
                "SessionEnd" => 3,
                _ => 5,
            };
            if handler
                .get("timeout")
                .is_some_and(|t| t.as_u64().is_none_or(|v| v < min))
            {
                return Incompatible("timeout");
            }
            if handler["type"] != "command"
                || group.as_object().is_some_and(|obj| {
                    obj.keys().any(|k| {
                        !matches!(k.as_str(), "hooks" | "matcher" | "enabled" | "disabled")
                    })
                })
                || handler.as_object().is_some_and(|obj| {
                    obj.keys().any(|k| {
                        !matches!(
                            k.as_str(),
                            "command" | "type" | "async" | "timeout" | "enabled" | "disabled"
                        )
                    })
                })
            {
                return Incompatible("handler");
            }
            status = ExactAndEffective;
        }
    }
    status
}

struct ClaudePlan {
    lifecycle: Vec<(&'static str, String)>,
    warning: Option<String>,
    installed: bool,
}

fn scoped_command(exe: &str, home: &str, sub: &str) -> String {
    format!(
        "{} --home {} hook {sub}",
        install::command_word(exe),
        install::command_word(home)
    )
}

fn claude_plan(opts: &install::InstallOptions, home: &Path) -> Result<ClaudePlan> {
    let settings = json(&opts.settings_path())?;
    let installed = claude_mcp_installed(opts, home)?;
    let mut lifecycle = Vec::new();
    let mut warning = None;
    let locale = opts.locale;
    for (event, sub) in install::HOOKS {
        match classify_claude(&settings, event, sub, &opts.exe, home) {
            HookStatus::ExactAndEffective => continue,
            HookStatus::DisabledByUser => {
                warning = Some(
                    locale
                        .pick(
                            "Claude 已禁用钩子，请检查 disableAllHooks 或 enabled。",
                            "Claude hooks disabled by user. Check disableAllHooks or enabled.",
                        )
                        .to_owned(),
                );
                continue;
            }
            HookStatus::Missing => {}
            HookStatus::Stale => {
                warning = Some(
                    locale
                        .pick(
                            "Claude 的 Senate 钩子已过期，将使用会话钩子。",
                            "The Claude Senate hook is stale. Using a scoped hook.",
                        )
                        .to_owned(),
                )
            }
            status => {
                let field = if let HookStatus::Incompatible(field) = status {
                    field
                } else {
                    "command"
                };
                anyhow::bail!("{}",locale.pick(
                    format!("Claude {event} 的 Senate 钩子冲突（{field}），请检查 settings.json 以免重复触发。"),
                    format!("Conflicting Claude Senate {event} hook ({field}). Check settings.json to avoid duplicate execution.")));
            }
        }
        let cmd = scoped_command(
            opts.exe.to_str().context("non-UTF-8 bridge")?,
            home.to_str().context("non-UTF-8 home")?,
            sub,
        );
        lifecycle.push((event, format!("{cmd} --runtime claude")));
    }
    Ok(ClaudePlan {
        lifecycle,
        warning,
        installed,
    })
}

const CODEX_ARGS: &[&str] = &["mcp", "--runtime", "codex"];

fn hosted_codex_hooks() -> impl Iterator<Item = (&'static str, &'static str)> {
    install::HOOKS
        .into_iter()
        .filter(|(event, _)| *event != "SessionEnd")
}

struct CodexUser<'a> {
    user: &'a Value,
    path: &'a Path,
    bridge: &'a Path,
    home: &'a Path,
    neutral: bool,
}

impl CodexUser<'_> {
    fn installed(&self, event: &str, sub: &str) -> Result<Option<codex::ExpectedHook>> {
        let label = sub.replace('-', "_");
        let hooks = &self.user["hooks"];
        let mut found = None;
        for (group, entry) in hooks[event].as_array().into_iter().flatten().enumerate() {
            for (index, handler) in entry["hooks"].as_array().into_iter().flatten().enumerate() {
                let Some(cmd) = handler["command"].as_str() else {
                    continue;
                };
                let key = format!("{}:{label}:{group}:{index}", self.path.display());
                let state = &hooks["state"][&key];
                let Some(words) = install::command_words(cmd) else {
                    if cmd.contains("senate")
                        && cmd.contains(" hook ")
                        && state["enabled"] != false
                        && state["trusted_hash"].is_string()
                    {
                        anyhow::bail!(
                            "Conflicting Codex {event} Senate command / Codex {event} 的 Senate 命令冲突"
                        );
                    }
                    continue;
                };
                let Some(program) = words.first() else {
                    continue;
                };
                let path = Path::new(program);
                let exact = equivalent(self.bridge, path, self.home);
                if !exact
                    && (!install::senate_name(program)
                        || (path.is_absolute() && !super::executable(path)))
                {
                    continue;
                }
                let args: Vec<_> = words[1..].iter().map(String::as_str).collect();
                let (pin, rest) = split_home(&args);
                if !rest.contains(&"hook") || handler["type"] != "command" {
                    continue;
                }
                let timeout = handler["timeout"].as_i64().unwrap_or(600);
                let hash = codex::command_hash(&label, cmd, timeout);
                let matches = pin.map_or_else(
                    || {
                        self.neutral
                            && [
                                &self.user["mcp_servers"][SERVER_NAME]["env"],
                                &self.user["shell_environment_policy"]["set"],
                                &self.user["env"],
                                &entry["env"],
                                &handler["env"],
                            ]
                            .iter()
                            .all(|env| env_matches(env, self.home))
                    },
                    |p| install::pin_matches(p, self.home),
                );
                let correct_argv = matches!(rest,
                    ["hook",s,"--runtime","codex"] | ["hook",s,"--codex"] |
                    ["hook",s,"--runtime=codex"] if *s==sub);
                let valid = exact
                    && matches
                    && correct_argv
                    && entry.get("matcher").is_none()
                    && handler.get("async").is_none_or(|a| a == false)
                    && handler.get("timeout").is_none_or(|t| {
                        t.as_i64()
                            .is_some_and(|v| v >= install::codex::timeout_for(event))
                    })
                    && handler.as_object().is_some_and(|obj| {
                        obj.keys()
                            .all(|k| matches!(k.as_str(), "type" | "command" | "timeout" | "async"))
                    });
                if state["enabled"] == false {
                    if !matches || !correct_argv || !exact {
                        continue;
                    }
                } else if valid {
                    if state["trusted_hash"] != hash {
                        continue;
                    }
                } else if !state["trusted_hash"].is_string() {
                    continue;
                } else {
                    anyhow::bail!(
                        "Conflicting Codex {event} Senate hook. Check command, home, matcher, async and timeout / Codex {event} 的 Senate 钩子冲突，请检查命令、目录、匹配和超时。"
                    );
                }
                anyhow::ensure!(
                    found.is_none(),
                    "Duplicate Codex {event} Senate hooks / Codex {event} 的 Senate 钩子重复"
                );
                found = Some(codex::ExpectedHook {
                    event: event.into(),
                    source: codex::ExpectedHookSource::User,
                    key: Some(key),
                    expected_hash: hash,
                    timeout_sec: timeout.max(1) as u64,
                });
            }
        }
        Ok(found)
    }
}

pub(crate) fn shared_codex_ready(path: &Path, bridge: &Path) -> Result<bool> {
    let paths = crate::Paths::from_env()?;
    shared_codex_ready_for(path, bridge, paths.home(), false)
}

fn shared_codex_ready_for(
    path: &Path,
    bridge: &Path,
    home: &Path,
    isolated_profile: bool,
) -> Result<bool> {
    let user = codex_user(path)?;
    let neutral = isolated_profile || is_default(home);
    if !registered_bridge(
        &user["mcp_servers"][SERVER_NAME],
        bridge,
        CODEX_ARGS,
        home,
        neutral,
    ) {
        return Ok(false);
    }
    let profile = CodexUser {
        user: &user,
        path,
        bridge,
        home,
        neutral,
    };
    for (event, sub) in hosted_codex_hooks() {
        let Some(hook) = profile.installed(event, sub)? else {
            return Ok(false);
        };
        if user["hooks"]["state"][hook.key.unwrap_or_default()]["enabled"] == false {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Fail before submitting a space to a CLI that cannot load the scope.
pub(super) async fn check_agy_flags(program: &Path, cwd: &Path) -> Result<()> {
    let mut command = tokio::process::Command::new(program);
    command
        .arg("--help")
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let help = tokio::time::timeout(std::time::Duration::from_secs(3), command.output()).await;
    let compatible = if let Ok(Ok(output)) = help {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let words = stdout.split_whitespace().chain(stderr.split_whitespace());
        output.status.success()
            && [
                "--settings",
                "--add-dir",
                "--prompt-interactive",
                "--conversation",
            ]
            .iter()
            .all(|flag| words.clone().any(|word| word == *flag))
    } else {
        false
    };
    anyhow::ensure!(
        compatible,
        "Native agy requires --add-dir, --settings, --prompt-interactive and --conversation (tested on 1.5.30). Check agy --help. / 原生 agy 需要工作区和交互启动参数，请检查 agy --help（已验证 1.5.30）。"
    );
    Ok(())
}

/// Only generate missing handlers. Never copy user JSON (including env or
/// credentials) into the workspace.
pub(super) struct AgyPlan {
    pub hooks: Option<Value>,
    pub mcp: Option<Value>,
}

pub(super) fn agy_plan(gemini: &Path, bridge: &Path, home: &Path) -> Result<AgyPlan> {
    let config = gemini.join("config");
    let profile = |file: &str| -> Result<Value> {
        let data = read(&config.join(file))?;
        if data.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&data)
            .with_context(|| format!("Invalid agy {file} / agy {file} 格式错误"))
    };
    let servers = profile("mcp_config.json")?;
    let hooks = profile("hooks.json")?;
    let exe = bridge.to_str().context("non-UTF-8 Senate executable")?;
    let dir = home.to_str().context("non-UTF-8 Senate home")?;
    // The host supplies the actor ID at launch. An override can route the
    // hook to a different actor or make skip_hook silently discard it.
    let inherits_host = |env: &Value| {
        env_matches(env, home)
            && env.get(super::HOSTED_AGY_ENV).is_none()
            && env.get(crate::companion::ENV_COMPANION).is_none()
            && env.get(crate::paths::HOSTED_HOME_ENV).is_none_or(|v| {
                v.as_str()
                    .is_some_and(|s| install::pin_matches(Path::new(s), home))
            })
    };
    let mcp = if let Some(server) = servers["mcpServers"].get(SERVER_NAME) {
        anyhow::ensure!(
            registered_bridge(server, bridge, &install::agy::mcp_args(), home, true)
                && inherits_host(&server["env"]),
            "Disabled or conflicting agy mcpServers.senate in ~/.gemini/config/mcp_config.json. Check executable and SENATE_HOME. / agy 全局 mcpServers.senate 已禁用或冲突，请检查程序路径与 SENATE_HOME。"
        );
        None
    } else {
        Some(serde_json::json!({"mcpServers":{"senate":{
            "command":exe, "args":["--home",dir,"mcp","--runtime","agy"],
            "env":{"SENATE_HOME":dir}
        }}}))
    };
    let mut missing = install::agy::hook_entry(exe);
    for (event, sub) in install::agy::HOOKS {
        let mut found = false;
        for group in hooks
            .as_object()
            .into_iter()
            .flat_map(|groups| groups.values())
        {
            for handler in group[event].as_array().into_iter().flatten() {
                let Some(cmd) = handler["command"].as_str() else {
                    continue;
                };
                let words = install::command_words(cmd).unwrap_or_default();
                let Some(program) = words.first() else {
                    continue;
                };
                let exact = equivalent(bridge, Path::new(program), home);
                if !exact && !install::senate_name(program) {
                    continue;
                }
                let args: Vec<_> = words[1..].iter().map(String::as_str).collect();
                let (pin, rest) = split_home(&args);
                if !rest.starts_with(&["hook", sub])
                    || !rest
                        .iter()
                        .any(|s| matches!(*s, "agy" | "--agy" | "--runtime=agy"))
                {
                    continue;
                }
                anyhow::ensure!(
                    !found
                        && exact
                        && handler["type"] == "command"
                        && !disabled(group)
                        && !disabled(handler)
                        && handler["async"] != true
                        && handler.get("matcher").is_none()
                        && handler.get("timeout").is_none_or(|n| n
                            .as_u64()
                            .is_some_and(|t| t >= if event == "SessionStart" { 10 } else { 5 }))
                        && inherits_host(&group["env"])
                        && inherits_host(&handler["env"])
                        && pin.is_none_or(|p| install::pin_matches(p, home))
                        && rest == ["hook", sub, "--runtime", "agy"],
                    "Disabled, duplicate or conflicting agy {event} hook in ~/.gemini/config/hooks.json / agy 全局 {event} 钩子已禁用、重复或冲突"
                );
                found = true;
            }
        }
        if found {
            missing
                .as_object_mut()
                .context("agy hook map")?
                .remove(event);
        } else {
            missing[event][0]["command"] =
                format!("{} --runtime agy", scoped_command(exe, dir, sub)).into();
        }
    }
    let hooks = (!missing.as_object().is_none_or(|m| m.is_empty()))
        .then(|| serde_json::json!({"senate_host":missing}));
    Ok(AgyPlan { hooks, mcp })
}

/// Report native hook and MCP readiness independently, in that order.
pub fn native_agy_ready(gemini: &Path, bridge: &Path, home: &Path) -> Result<(bool, bool)> {
    let plan = agy_plan(gemini, bridge, home)?;
    Ok((plan.hooks.is_none(), plan.mcp.is_none()))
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
    let paths = crate::Paths::from_env()?;
    let senate_home = fixture.unwrap_or(paths.home());
    match runtime {
        HostedRuntime::Claude => {
            let opts = install::InstallOptions::resolve_claude(
                crate::paths::without_verbatim(&bridge.canonicalize()?),
                fixture.map(|home| home.join("fixture-claude-profile")),
                Some(program.to_owned()),
            )?
            .with_locale(locale);
            return Ok(claude_plan(&opts, senate_home)?.warning);
        }
        HostedRuntime::Agy => {
            agy_plan(&gemini_dir(fixture)?, bridge, senate_home)?;
        }
        HostedRuntime::Codex => {
            let home =
                install::codex::home(fixture.map(|home| home.join("fixture-codex-profile")))?;
            let path = home.join("config.toml");
            if mode == HostedAppServer::Dedicated {
                codex_config(bridge, &path)?;
                // The detached supervisor has no stderr. Report malformed
                // input here and let it prepare the complete session flags.
                return Ok(codex_user(&path)?.is_null().then(|| locale.pick(
                    "Codex config.toml 解析失败。Senate 将提供会话配置，Codex 仍可能拒绝损坏的文件。",
                    "Could not parse Codex config.toml. Senate will supply session settings. Codex may still reject the file."
                ).to_owned()));
            }
            let help = locale.pick(
                "共享 Codex 无法隔离多个 SENATE_HOME。共享 Codex app-server 需要在 CODEX_HOME/config.toml 中启用 Senate MCP 及受信任的钩子。请运行 senate setup install --yes 并检查启用状态，或改用 dedicated 模式。",
                "Shared Codex cannot isolate multiple SENATE_HOME instances. Shared Codex requires enabled Senate MCP and trusted hooks in CODEX_HOME/config.toml. Run senate setup install --yes and check they are enabled, or use dedicated mode."
            );
            anyhow::ensure!(
                shared_codex_ready_for(&path, bridge, senate_home, fixture.is_some())
                    .context(help)?,
                "{help}"
            );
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
pub fn agy_permissions(gemini: &Path) -> Result<serde_json::Map<String, Value>> {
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
    claude_session_for_home(cmd, id, resume, dir, opts, crate::Paths::from_env()?.home())
}

/// Create Claude's private launch files and arguments for an explicit instance.
pub fn claude_session_for_home(
    cmd: Launch,
    id: &str,
    resume: bool,
    dir: &Path,
    opts: &install::InstallOptions,
    home: &Path,
) -> Result<Launch> {
    let exe = opts.exe.to_str().context("non-UTF-8 Claude bridge path")?;
    let home = std::path::absolute(home)?;
    let plan = claude_plan(opts, &home)?;
    let home = home.to_str().context("non-UTF-8 Senate home")?;
    let observer = scoped_command(exe, home, "hosted-approval");
    #[cfg(unix)]
    let observer = format!("{observer} >/dev/null 2>&1 || :");
    let args = ["--home", home, "mcp"];
    let env = [("SENATE_HOME", home)];
    let server = (!plan.installed).then_some(StdioServer {
        name: SERVER_NAME,
        command: exe,
        args: &args,
        env: &env,
    });
    Ok(claude::session_with_config(
        cmd,
        id,
        resume,
        dir,
        claude::SessionConfig {
            observer: &observer,
            accept_inbound: true,
            lifecycle: &plan.lifecycle,
            timeout: install::HOOK_TIMEOUT_SECS,
            env: &[("SENATE_HOME", home), ("SENATE_HOSTED_HOME", home)],
            server,
        },
    )?)
}

pub(super) fn codex_config(exe: &Path, path: &Path) -> Result<codex::SessionConfig> {
    Ok(codex_config_for_home(exe, path, Some(crate::Paths::from_env()?.home()))?.0)
}

pub fn codex_config_for_home(
    exe: &Path,
    path: &Path,
    senate_home: Option<&Path>,
) -> Result<(codex::SessionConfig, Vec<codex::ExpectedHook>)> {
    let user = codex_user(path)?;
    let default = default_home();
    let home = senate_home
        .or(default.as_deref())
        .context("missing Senate home")?;
    if let Some(entry) = user["mcp_servers"].get(SERVER_NAME) {
        anyhow::ensure!(
            install::senate_mcp(entry, exe, home, "codex", true),
            "Codex mcp_servers.senate belongs to another server"
        );
    }
    let profile = CodexUser {
        user: &user,
        path,
        bridge: exe,
        home,
        // Dedicated app-servers inherit both Senate home variables.
        neutral: true,
    };
    let pin = senate_home
        .map(|p| p.to_str().context("non-UTF-8 Senate home"))
        .transpose()?;
    let mut args = Vec::new();
    let mut env = Vec::new();
    if let Some(dir) = pin {
        args.extend(["--home", dir]);
        env.push(("SENATE_HOME", dir));
    }
    args.extend_from_slice(CODEX_ARGS);
    let exe = exe.to_str().context("non-UTF-8 Codex bridge path")?;
    let mut config = codex::SessionConfig::default();
    config.stdio(
        StdioServer {
            name: SERVER_NAME,
            command: exe,
            args: &args,
            env: &env,
        },
        "approve",
    );
    let mut expected = Vec::new();
    for (event, sub) in hosted_codex_hooks() {
        if let Some(hook) = profile.installed(event, sub)? {
            expected.push(hook);
        } else {
            let label = sub.replace('-', "_");
            let timeout = install::codex::timeout_for(event);
            let timeout_sec = timeout as u64;
            let command = match pin {
                Some(dir) => format!("{} --runtime codex", scoped_command(exe, dir, sub)),
                None => install::codex::hook_command(exe, sub),
            };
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

    const CLAUDE_ID: &str = "00000000-0000-4000-8000-000000000001";

    fn binary_name() -> String {
        format!("senate{}", std::env::consts::EXE_SUFFIX)
    }

    fn profile(root: &Path) -> Result<install::InstallOptions> {
        let opts = install::InstallOptions::resolve(
            root.join("my bin").join(binary_name()),
            Some(root.join("claude")),
            Some("claude".into()),
            install::Choice::Yes,
            Some(root.join("codex")),
            install::Choice::No,
            None,
        )?;
        fs::create_dir_all(&opts.claude_dir)?;
        fs::create_dir_all(opts.codex_config.as_ref().unwrap().parent().unwrap())?;
        fs::create_dir_all(opts.exe.parent().unwrap())?;
        fs::write(&opts.exe, b"current build")?;
        crate::fsmode::set_mode(&opts.exe, 0o700)?;
        Ok(opts)
    }

    fn overrides(opts: &install::InstallOptions) -> Result<Value> {
        let config = codex_config_for_home(&opts.exe, opts.codex_config.as_ref().unwrap(), None)?.0;
        Ok(toml::from_str(
            &config.overrides().collect::<Vec<_>>().join("\n"),
        )?)
    }

    #[test]
    fn scoped_identity_is_bound_to_a_file_or_the_target_managed_directory() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("one");
        let current = profile(root.path())?.exe;
        let candidate = home
            .join("bin")
            .join(format!("senate{}", std::env::consts::EXE_SUFFIX));
        fs::create_dir_all(candidate.parent().unwrap())?;
        fs::write(&candidate, b"fixture")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(!equivalent(&current, &candidate, &home));
            fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700))?;
        }
        assert!(!equivalent(&current, &candidate, &home));
        #[cfg(unix)]
        {
            let alias = root.path().join("alias");
            std::os::unix::fs::symlink(&current, &alias)?;
            assert!(equivalent(&current, &alias, &home));
        }
        fs::copy(&current, &candidate)?;
        assert!(equivalent(&current, &candidate, &home));
        assert!(!equivalent(&current, &candidate, &root.path().join("two")));
        assert!(!equivalent(Path::new("senate"), &candidate, &home));
        assert!(!equivalent(&current, Path::new("senate"), &home));
        Ok(())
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
        for name in ["custom-a", "custom-b"] {
            let home = root.path().join(name);
            let (config, expected) = codex_config_for_home(&opts.exe, path, Some(&home))?;
            assert!(!config.overrides().any(|arg| arg.contains("hook stop")));
            assert!(expected.iter().any(|hook| hook.key.as_ref() == Some(&key)
                && hook.source == codex::ExpectedHookSource::User));
        }
        user["hooks"]["Stop"][1]["hooks"][0]["async"] = true.into();
        assert!(injected(&user).is_err());
        let old = install::codex::hook_command(
            root.path()
                .join("missing")
                .join(binary_name())
                .to_str()
                .unwrap(),
            "stop",
        );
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
        install::merge_settings(
            &mut settings,
            root.path()
                .join("missing")
                .join(binary_name())
                .to_str()
                .unwrap(),
        )
        .unwrap();
        fs::write(claude.join("settings.json"), settings.to_string())?;
        assert!(check(HostedRuntime::Claude)?.unwrap().contains("stale"));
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
    fn native_agy_supplies_missing_registrations_but_refuses_conflicts() -> Result<()> {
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
        assert!(check(HostedRuntime::Agy)?.is_none());
        let gemini = gemini_dir(Some(root.path()))?;
        let plan = install::agy::plan(&gemini, exe.to_str().unwrap())?;
        fs::create_dir_all(gemini.join("config"))?;
        fs::write(&plan.mcp.path, plan.mcp.after.to_string())?;
        assert!(check(HostedRuntime::Agy)?.is_none());
        let mut hooks = plan.hooks.after.clone();
        hooks["senate"].as_object_mut().unwrap().remove("Stop");
        fs::write(&plan.hooks.path, hooks.to_string())?;
        let partial = agy_plan(&gemini, &exe, root.path())?;
        assert!(partial.mcp.is_none());
        let missing = partial.hooks.unwrap();
        assert_eq!(missing["senate_host"].as_object().unwrap().len(), 1);
        assert!(
            missing["senate_host"]["Stop"][0]["command"]
                .as_str()
                .unwrap()
                .contains("--home")
        );
        fs::write(&plan.hooks.path, plan.hooks.after.to_string())?;
        assert_eq!(native_agy_ready(&gemini, &exe, root.path())?, (true, true));
        for field in [
            serde_json::json!({"disabled":true}),
            serde_json::json!({"env":{"SENATE_HOSTED_HOME":"/elsewhere"}}),
            serde_json::json!({"env":{"SENATE_HOSTED_AGY":"wrong-actor"}}),
        ] {
            let mut hooks = plan.hooks.after.clone();
            hooks["senate"]["PreInvocation"][0]
                .as_object_mut()
                .unwrap()
                .extend(field.as_object().unwrap().clone());
            fs::write(&plan.hooks.path, hooks.to_string())?;
            assert!(
                check(HostedRuntime::Agy)
                    .unwrap_err()
                    .to_string()
                    .contains("PreInvocation")
            );
        }
        fs::write(&plan.hooks.path, plan.hooks.after.to_string())?;
        for field in [
            serde_json::json!({"disabled":true}),
            serde_json::json!({"command":"/foreign"}),
            serde_json::json!({"env":{"SENATE_HOME":"/elsewhere"}}),
        ] {
            let mut mcp = plan.mcp.after.clone();
            mcp["mcpServers"]["senate"]
                .as_object_mut()
                .unwrap()
                .extend(field.as_object().unwrap().clone());
            fs::write(&plan.mcp.path, mcp.to_string())?;
            assert!(
                check(HostedRuntime::Agy)
                    .unwrap_err()
                    .to_string()
                    .contains("mcpServers.senate")
            );
        }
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
            use agentamer::harness::agy;
            let _launch = agy::session_with_permissions(
                Launch::new("agy"),
                dir,
                host.path(),
                agy::Start::Resume("01234567-89ab-4cde-8fab-0123456789ab"),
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
    fn foreign_claude_servers_cannot_be_shadowed() -> Result<()> {
        let root = tempfile::tempdir()?;
        let opts = profile(root.path())?;
        let foreign = root.path().join(binary_name());
        fs::write(&foreign, b"foreign")?;
        crate::fsmode::set_mode(&foreign, 0o700)?;
        for server in [
            serde_json::json!({"command":foreign,"args":["mcp"]}),
            serde_json::json!({"command":opts.exe,"args":["other"]}),
            serde_json::json!({"command":opts.exe,"args":["mcp","--runtime","codex"]}),
            serde_json::json!({"command":opts.exe,"args":["mcp", 42]}),
        ] {
            let user = serde_json::json!({"mcpServers":{"senate":server}}).to_string();
            fs::write(&opts.user_config, &user)?;
            assert!(claude_mcp_installed(&opts, root.path()).is_err());
            assert!(install::plan(&opts).is_err());
            assert!(install::uninstall::plan(&opts, true)?.is_noop());
            assert_eq!(read(&opts.user_config)?, user);
        }
        Ok(())
    }

    #[test]
    fn stale_and_other_instance_claude_servers_are_shadowed_without_writes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let opts = profile(root.path())?;
        for server in [
            serde_json::json!({"command":root.path().join("missing").join(binary_name()),"args":["mcp"]}),
            serde_json::json!({"command":opts.exe,"args":["mcp"],"env":{"SENATE_HOME":root.path().join("other")}}),
        ] {
            let user = serde_json::json!({"mcpServers":{"senate":server}}).to_string();
            fs::write(&opts.user_config, &user)?;
            let dir = tempfile::tempdir()?;
            let launch =
                claude_session(Launch::new("fixture"), CLAUDE_ID, false, dir.path(), &opts)?;
            assert!(launch.arguments().iter().any(|arg| arg == "--mcp-config"));
            assert_eq!(read(&opts.user_config)?, user);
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
        let launch = claude_session(Launch::new("fixture"), CLAUDE_ID, true, root.path(), &opts)?;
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
            let cmd = claude_session(Launch::new("fixture"), CLAUDE_ID, true, dir.path(), &opts)?;
            assert_eq!(
                cmd.arguments().iter().any(|arg| arg == "--mcp-config"),
                !is_default(crate::Paths::from_env()?.home())
            );
            let settings = json(&dir.path().join("approval-hooks.json"))?;
            Ok((settings["hooks"].clone(), overrides(&opts)?))
        };
        let (claude, codex) = launch()?;
        assert_eq!(claude.as_object().unwrap().len(), 4);
        assert!(codex.get("hooks").is_none());
        assert_eq!(
            shared_codex_ready(path, &opts.exe)?,
            is_default(crate::Paths::from_env()?.home())
        );
        assert!(install::plan(&opts)?.is_noop());
        let mut settings = json(&opts.settings_path())?;
        settings["hooks"]["Stop"][0]["hooks"][0]["command"] = install::runtime_hook_command(
            root.path()
                .join("deleted")
                .join(binary_name())
                .to_str()
                .unwrap(),
            "stop",
            "claude",
        )
        .into();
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
        assert!(codex.get("hooks").is_none());
        Ok(())
    }
}
