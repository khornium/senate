//! `senate setup`, `senate setup service`, doctor, and operator auth notices.

use super::*;

#[derive(Subcommand)]
pub(super) enum ServiceCmd {
    /// Write the service file and load the service. Dry run without --yes.
    ///
    /// The service runs `senated --machine` from login, restarts it if it
    /// dies and logs to `senated.log` in the Senate home.
    Install {
        /// Write the file and load the service.
        #[arg(long)]
        yes: bool,
        /// The daemon binary (default: `senated` next to this `senate`, else
        /// on PATH).
        #[arg(long, value_name = "PATH")]
        senated: Option<PathBuf>,
        /// The installed macOS app whose code may answer Speaker-level authentication requests.
        #[arg(long, value_name = "PATH")]
        app: Option<PathBuf>,
    },
    /// Stop the service and remove its file. Dry run without --yes.
    Uninstall {
        /// Stop it and remove the file.
        #[arg(long)]
        yes: bool,
    },
    /// Show whether the service is installed, loaded and running, and where it logs.
    Status,
    /// Restart the installed service.
    Restart,
    /// Record the daemon and app code pins in the Senate home, as install
    /// does, without touching any service: for a staged home
    /// (scripts/deploy/stage-check.sh).
    #[command(hide = true)]
    Pin {
        #[arg(long, value_name = "PATH")]
        senated: PathBuf,
        #[arg(long, value_name = "PATH")]
        app: Option<PathBuf>,
    },
}

/// A coding agent `setup uninstall` can be limited to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum HarnessArg {
    Claude,
    Codex,
    Agy,
}

#[derive(Subcommand)]
pub(super) enum SetupCmd {
    /// Pair and administer direct remote machines.
    Remote {
        #[command(subcommand)]
        command: remote_cli::Command,
    },
    /// Make this machine a compute node of a control plane, or show how
    /// it stands.
    Node {
        #[command(subcommand)]
        command: node_cli::Command,
    },
    /// Print shell completion registration for sourcing.
    Completions {
        /// Shell to register with (zsh, bash or fish).
        #[arg(value_enum)]
        shell: completion::Shell,
    },
    /// Write the profile for using Senate alone on this machine.
    ///
    /// Writes `senate.toml` in the Senate home, with a local top Senate
    /// whose Speaker is you or one of your agents. Writes nothing else and
    /// never overwrites an existing profile. Under a team Senate, write
    /// senate.toml from config/senate.example.toml instead.
    #[command(after_help = "Examples:
  senate setup init --local --person alice
  senate setup init --local --person alice --speaker claude --locale zh")]
    Init {
        /// The local profile (the only one `setup init` writes).
        #[arg(long)]
        local: bool,
        /// Your handle (lowercase letters, digits, `-`).
        #[arg(long)]
        person: Name,
        /// The Speaker, as a senator id (`senator::claude`: an agent
        /// presides over an unattended root). Default: you.
        #[arg(long)]
        speaker: Option<String>,
        /// `en` or `zh`.
        #[arg(long, default_value = "en")]
        locale: Locale,
        /// The loopback address the local Senate serves on.
        #[arg(long, default_value = init::DEFAULT_LOCAL_LISTEN)]
        listen: String,
        /// Disable interactive user-presence authentication in `[security]`
        /// (`user_presence_auth = false`) for headless/server deployments.
        /// Coding-agent process trees remain blocked.
        #[arg(long)]
        no_user_presence_auth: bool,
    },
    /// Opt in to global hooks and MCP for bare terminals and native agy. Dry run without --yes.
    ///
    /// Hosted Claude Code and dedicated Codex need no install. Codex and the
    /// Antigravity CLI are each set up when they are on PATH. Without --yes it prints what it would change and
    /// writes nothing.
    #[command(after_help = "Examples:
  senate setup install          Show what would change
  senate setup install --yes    Write it")]
    Install {
        /// Set up Codex even when `codex` is not on PATH.
        #[arg(long, conflicts_with = "no_codex")]
        codex: bool,
        /// Leave Codex alone.
        #[arg(long)]
        no_codex: bool,
        /// Codex home holding config.toml (default: $CODEX_HOME, else ~/.codex).
        #[arg(long, value_name = "DIR")]
        codex_home: Option<PathBuf>,
        /// Set up the Antigravity CLI even when `agy` is not on PATH.
        #[arg(long, conflicts_with = "no_agy")]
        agy: bool,
        /// Leave the Antigravity CLI alone.
        #[arg(long)]
        no_agy: bool,
        /// agy's directory holding config/ and antigravity-cli/ (default: ~/.gemini).
        #[arg(long, value_name = "DIR")]
        gemini_dir: Option<PathBuf>,
        #[arg(long, help = cli_help::locale().pick(
            "更改 Codex 配置后，即使有会话也重启共享 app-server。",
            "Restart the shared app-server after changing Codex configuration, even with loaded sessions."
        ))]
        restart: bool,
        /// Write the changes.
        #[arg(long)]
        yes: bool,
        /// Claude config dir (default: $CLAUDE_CONFIG_DIR, else ~/.claude).
        #[arg(long, value_name = "DIR")]
        claude_dir: Option<PathBuf>,
        /// The `claude` CLI to register the MCP server with.
        #[arg(long, value_name = "PATH")]
        claude_bin: Option<PathBuf>,
    },
    /// Remove Senate's optional global MCP servers and hooks from Claude Code, Codex and agy. Dry run without --yes.
    ///
    /// Takes out exactly what `setup install` writes: Senate's hooks, the
    /// `senate` MCP server when it runs Senate, Senate's `/senate` command,
    /// Codex's trust records of Senate's hooks and agy's `mcp(senate/*)`
    /// grant. Every other server, hook, key and comment is kept, and each
    /// changed file is saved as `<name>.bak`. A `senate` entry that does not
    /// run Senate is left alone. Running it again removes nothing.
    #[command(after_help = "Examples:
  senate setup uninstall                     Show what would be removed
  senate setup uninstall --yes               Remove it
  senate setup uninstall --runtime codex --yes")]
    Uninstall {
        /// Only this coding agent (default: all three).
        #[arg(long, value_enum)]
        runtime: Option<HarnessArg>,
        /// Remove the entries.
        #[arg(long)]
        yes: bool,
        /// Claude config dir (default: $CLAUDE_CONFIG_DIR, else ~/.claude).
        #[arg(long, value_name = "DIR")]
        claude_dir: Option<PathBuf>,
        /// The `claude` CLI that removes the MCP server.
        #[arg(long, value_name = "PATH")]
        claude_bin: Option<PathBuf>,
        /// Codex home holding config.toml (default: $CODEX_HOME, else ~/.codex).
        #[arg(long, value_name = "DIR")]
        codex_home: Option<PathBuf>,
        /// agy's directory holding config/ and antigravity-cli/ (default: ~/.gemini).
        #[arg(long, value_name = "DIR")]
        gemini_dir: Option<PathBuf>,
    },
    /// Keep the daemon running in the background, from login.
    ///
    /// Runs `senated --machine` without a terminal: a launchd user agent on
    /// macOS, a systemd user unit on Linux, or a Task Scheduler logon task on
    /// Windows.
    #[command(after_help = "Examples:
  senate setup service install --yes
  senate setup service status
  senate setup service uninstall --yes")]
    Service {
        #[command(subcommand)]
        command: ServiceCmd,
    },
    /// Install the trusted Linux cgroup launcher as an administrator.
    Guard {
        /// Unprivileged build artifact. Defaults to senate-host-guard beside the CLI.
        #[arg(long)]
        helper: Option<PathBuf>,
        /// SHA-256 of the trusted helper artifact.
        #[arg(long)]
        sha256: String,
    },
    /// Check this machine, and say how to fix what is wrong.
    ///
    /// Each check prints ok, warn or fail, what it found and, where one
    /// command fixes it, that command: the daemon and its service file;
    /// whether the daemon finds claude, codex and agy; any opt-in global MCP
    /// servers and hooks for Claude Code, Codex and agy; hooks and MCP servers other
    /// bridges left behind; the Senate this machine talks to and the one
    /// above it (reachable, registered, version, log epoch, cursors); the
    /// worktree bindings; hosted sessions; and, in WSL, systemd and linger.
    /// Exits non-zero when a check fails. Read-only unless --fix is given.
    #[command(after_help = "Examples:
  senate setup doctor
  senate setup doctor --json")]
    Doctor {
        #[arg(long, help = cli_help::locale().pick(
            "启动托管的共享 Codex 守护进程，不写入全局钩子。",
            "Start the managed shared Codex daemon without installing global hooks."
        ))]
        fix: bool,
        /// Print JSON: {checks: [{id, status, found, fix?}], summary}.
        #[arg(long)]
        json: bool,
    },
    /// Forget expired local data. Dry run without --yes.
    ///
    /// Removes saved copies whose repository, branch or detached worktree is
    /// gone; session records of sessions that ended long ago or whose
    /// process is gone; queued items and cursors of agents with no session
    /// and no contact for `free_after_days` (senate.toml, default 30). A
    /// hosted Senate's log is only listed.
    ///
    /// This is the machine's own files. `senate session cleanup` is the other
    /// half: the seats, aliases and open threads that ended sessions left
    /// on the Senate.
    Clean {
        /// Do it.
        #[arg(long)]
        yes: bool,
        /// With --yes, also delete the data of hosted Senates that
        /// `senate.toml` no longer lists: logs, which nothing else removes.
        #[arg(long, requires = "yes")]
        delete_logs: bool,
    },
}

fn will_prompt_authentication_at(config: Option<&std::path::Path>, request: &Request) -> bool {
    let user_presence_auth = config.map_or(
        cfg!(target_os = "macos"),
        BridgeConfig::user_presence_auth_at,
    );
    cfg!(target_os = "macos") && user_presence_auth && crate::app_confirmation::required(request)
}

fn will_prompt_authentication(request: &Request) -> bool {
    let config = Paths::from_env().ok().map(|paths| paths.config());
    will_prompt_authentication_at(config.as_deref(), request)
}

pub(super) fn announce_authentication(request: &Request) -> bool {
    if will_prompt_authentication(request) {
        eprintln!(
            "{}",
            cli_locale().pick(
                "请在宿主 Mac 上验证此命令。",
                "Authenticate this command on the hosting Mac.",
            )
        );
        true
    } else {
        false
    }
}

pub(super) fn service_spec() -> anyhow::Result<(service::Spec, Locale)> {
    let platform = service::Platform::current().context(
        "`senate setup service` supports macOS (launchd), Linux (systemd), and Windows (Task Scheduler)",
    )?;
    let user_home = dirs::home_dir().context("cannot find the home directory")?;
    let paths = Paths::from_env()?;
    let senate_home = std::path::absolute(paths.home()).context("resolving the Senate home")?;
    let locale = BridgeConfig::locale_at(&paths.config());
    Ok((
        service::Spec {
            platform,
            user_home,
            senate_home,
            uid: service::current_uid(),
            windows_user: service::current_windows_user(),
            // In WSL, without the Windows directories: the daemon must find
            // the Linux `git`, `claude` and `codex`, never a Windows one.
            path: crate::wsl::setup_path(std::env::var("PATH").ok().filter(|p| !p.is_empty())),
            config: std::path::absolute(paths.config()).context("resolving the Senate config")?,
        },
        locale,
    ))
}

pub(super) fn detected_install_options(
    exe: &std::path::Path,
    paths: &Paths,
    locale: Locale,
) -> anyhow::Result<install::InstallOptions> {
    let program = crate::companion::CompanionConfig::load(&paths.config())
        .map_err(anyhow::Error::msg)?
        .claude_bin;
    install::InstallOptions::resolve(
        exe.to_owned(),
        None,
        Some(program),
        install::Choice::Auto.including_configured_codex(&paths.config()),
        None,
        install::Choice::Auto,
        None,
    )
    .map(|opts| opts.with_locale(locale))
}

/// `senate setup doctor`: every check, printed; a failed one fails the
/// command.
pub(super) fn run_doctor(json: bool, fix: bool) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map(|p| crate::paths::without_verbatim(&p))
        .context("locating this binary")?;
    let install = detected_install_options(&exe, &paths, locale).map_err(|e| format!("{e:#}"));
    if fix
        && let Ok(opts) = &install
        && let Some(path) = &opts.codex_config
    {
        let daemon = install::runtime::HarnessRuntime::Codex {
            home: path.parent(),
        };
        if let Some(line) = runtime(false)?.block_on(daemon.ensure(
            &paths.config(),
            install::runtime::ConfigUpdate::Unchanged,
            true,
            locale,
        )) {
            eprintln!("{line}");
        }
    }
    let spec = service_spec().ok().map(|(spec, _)| spec);
    let senated = service::locate_senated(&exe, std::env::var_os("PATH").as_deref());
    let wsl = crate::doctor::Wsl::here();
    let mut checks = crate::doctor::local(&crate::doctor::Local {
        paths: &paths,
        locale,
        install: install.as_ref().map_err(Clone::clone),
        service: spec.as_ref(),
        senated: senated.as_deref(),
        manager: &service::SystemManager,
        wsl: wsl.as_ref(),
    });
    if let Ok(opts) = &install {
        // After the last registration check, so the table reads as one block.
        let at = checks
            .iter()
            .rposition(|c| c.id.starts_with("install"))
            .map_or(checks.len(), |i| i + 1);
        checks.splice(at..at, harness_rows(opts, locale));
    }
    if paths
        .hosted(crate::paths::HOSTED_KEY)
        .join("token")
        .exists()
    {
        checks.push(crate::doctor::Check::warn(
            "server.legacy_person_token",
            locale.pick(
                "磁盘上仍残留旧版本机个人令牌文件",
                "A legacy machine person-token file remains on disk",
            ),
            Some(locale.pick(
                "升级本机守护进程并使用 Senate CLI 或应用 IPC",
                "Upgrade the machine daemon and use Senate CLI or app IPC",
            )),
        ));
    }
    checks.extend(completion::doctor(locale));
    #[cfg(target_os = "macos")]
    checks.push(crate::app_confirmation::macos::pin_doctor(
        paths.home(),
        locale,
    ));
    #[cfg(target_os = "macos")]
    checks.push(crate::app_confirmation::macos::accessibility_doctor(locale));
    #[cfg(target_os = "macos")]
    checks.extend(crate::app_confirmation::macos::app_copies_doctor(
        paths.home(),
        locale,
    ));
    checks.extend(crate::remote::authority::installation_checks(&paths));
    if let Some(line) = crate::remote::authority::latest_history(&paths) {
        checks.push(crate::doctor::Check::ok("remote.last_administration", line));
    }
    let live = runtime(false)?.block_on(crate::doctor::gather(&paths));
    checks.extend(crate::doctor::live(&live, locale));
    checks.extend(crate::doctor::worktree_checks(
        &live,
        install.as_ref().ok(),
        locale,
    ));
    let report = crate::doctor::Report::new(checks);
    if json {
        print_json(&report)?;
    } else {
        print!("{}", report.render(locale));
    }
    if report.failed() {
        std::process::exit(1);
    }
    Ok(())
}

/// `doctor`'s per-runtime table: one info row per coding agent saying
/// whether its Senate hooks and MCP server match this binary. The
/// `install.*` checks above carry the pass/fail; these only summarise.
fn harness_rows(opts: &install::InstallOptions, l: Locale) -> Vec<crate::doctor::Check> {
    use install::uninstall::{HarnessState, statuses};
    statuses(opts)
        .into_iter()
        .map(|row| {
            let id = format!("harness.{}", row.harness.as_str());
            let found = match &row.state {
                Ok(state) => {
                    let meaning = match state {
                        HarnessState::Current => l.pick("与此 senate 一致", "matches this senate"),
                        HarnessState::Outdated => l.pick(
                            "更新或移除全局配置：senate setup install --yes 或 senate setup uninstall --yes",
                            "refresh with senate setup install --yes or remove with senate setup uninstall --yes",
                        ),
                        HarnessState::Missing => l.pick(
                            "未启用可选的全局集成",
                            "optional global integration is off",
                        ),
                        HarnessState::Foreign => l.pick(
                            "名为 senate 的条目不运行 Senate",
                            "an entry named senate does not run Senate",
                        ),
                        HarnessState::NotInstalled => l.pick("本机没有", "not on this machine"),
                    };
                    let location = if row.location.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", row.location)
                    };
                    format!(
                        "{:<13} {:<15} {meaning}{location}",
                        state.as_str(),
                        row.harness.label()
                    )
                }
                Err(error) => format!(
                    "{:<13} {:<15} {error}",
                    l.pick("无法读取", "unreadable"),
                    row.harness.label()
                ),
            };
            crate::doctor::Check::info(id, found)
        })
        .collect()
}

/// `senate setup uninstall`.
fn run_uninstall(
    runtime: Option<HarnessArg>,
    yes: bool,
    dirs: (
        Option<PathBuf>,
        Option<PathBuf>,
        Option<PathBuf>,
        Option<PathBuf>,
    ),
) -> anyhow::Result<()> {
    let (claude_dir, claude_bin, codex_home, gemini_dir) = dirs;
    let wants = |h: HarnessArg| runtime.is_none_or(|r| r == h);
    let choice = |h: HarnessArg| {
        if wants(h) {
            install::Choice::Yes
        } else {
            install::Choice::No
        }
    };
    let config = Paths::from_env()?.config();
    let locale = BridgeConfig::locale_at(&config);
    // The binary path only names what `install` would write; removal
    // matches any Senate binary.
    let exe = std::env::current_exe().context("locating this binary")?;
    let opts = install::InstallOptions::resolve(
        exe,
        claude_dir,
        claude_bin,
        choice(HarnessArg::Codex),
        codex_home,
        choice(HarnessArg::Agy),
        gemini_dir,
    )?
    .with_locale(locale);
    let plan = install::uninstall::plan(&opts, wants(HarnessArg::Claude))?;
    let apply = yes && !plan.is_noop();
    if apply {
        install::uninstall::apply(&plan, &opts)?;
    }
    print!("{}", install::uninstall::render(&plan, &opts, apply));
    Ok(())
}

async fn wait_for_service(paths: &Paths, limit: Duration) -> bool {
    let socket = paths.socket();
    let attempt = Duration::from_millis(500);
    tokio::time::timeout(limit, async {
        loop {
            if ipc::request::<ipc::Pong>(&socket, &Request::Ping, attempt, attempt)
                .await
                .is_ok()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .is_ok()
}

#[cfg(test)]
#[tokio::test]
async fn service_readiness_requires_a_pong_before_the_deadline() {
    use crate::local::Listener as UnixListener;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let home = crate::testenv::short_tempdir().expect("test home");
    let paths = Paths::new(home.path());
    let server = async {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let listener = UnixListener::bind(paths.socket()).expect("bind socket");
        let (socket, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
            .await
            .expect("install must ping the socket")
            .expect("client");
        let mut socket = BufReader::new(socket);
        let mut line = String::new();
        socket.read_line(&mut line).await.expect("read request");
        assert!(matches!(serde_json::from_str(&line), Ok(Request::Ping)));
        let pong = ipc::Reply::ok(
            &serde_json::json!({"protocol":1,"pid":1,"person":"alice","locale":"en","version":"test"}),
        );
        let response = format!("{}\n", serde_json::to_string(&pong).expect("encode reply"));
        socket
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .expect("send pong");
        listener
    };
    let (ready, listener) = tokio::join!(wait_for_service(&paths, Duration::from_secs(3)), server);
    assert!(ready);
    // A listening socket without a responding daemon still times out.
    assert!(!wait_for_service(&paths, Duration::from_millis(100)).await);
    drop(listener);
}

pub(super) fn require_host_operator() -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    runtime(false)?.block_on(async {
        // A selectable socket cannot vouch for a mutation of the host OS.
        crate::daemon::approval_guard::check_host_process_tree(locale).await?;
        match ipc::request::<()>(
            &paths.socket(),
            &Request::VerifyHostOperator,
            Duration::from_secs(1),
            Duration::from_secs(5),
        )
        .await
        {
            Err(ipc::ClientError::Connect { source, .. })
                if matches!(
                    source.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                // Bootstrapping before the daemon listens uses the local check above.
            }
            Err(ipc::ClientError::Remote(ref err))
                if err
                    .message
                    .contains("unknown variant `verify_host_operator`") =>
            {
                // Upgrading an older (<= 0.20.0) daemon falls back to the local process-tree check above.
            }
            result => result?,
        }
        Ok(())
    })
}

pub(super) fn run_service(command: ServiceCmd, output: Output) -> anyhow::Result<()> {
    if !matches!(
        command,
        ServiceCmd::Status
            | ServiceCmd::Install { yes: false, .. }
            | ServiceCmd::Uninstall { yes: false }
    ) {
        require_host_operator()?;
    }
    let (spec, locale) = service_spec()?;
    match command {
        ServiceCmd::Install { yes, senated, app } => {
            let senated = match senated {
                Some(path) => std::path::absolute(path)?,
                None => {
                    let exe = std::env::current_exe().context("locating this binary")?;
                    service::locate_senated(&exe, std::env::var_os("PATH").as_deref()).context(
                        "`senated` is neither next to `senate` nor on PATH: pass it with --senated",
                    )?
                }
            };
            let plan = service::plan_install(&spec, &senated);
            if yes {
                let paths = Paths::new(&spec.senate_home);
                if paths
                    .hosted(crate::paths::HOSTED_KEY)
                    .join("token")
                    .exists()
                {
                    eprintln!(
                        "The legacy machine person token will be revoked. Check external integrations and use Senate CLI or app IPC for person actions."
                    );
                }
                #[cfg(target_os = "macos")]
                {
                    let paths = Paths::new(&spec.senate_home);
                    paths.ensure_home()?;
                    let default_app = std::path::Path::new("/Applications/Senate.app");
                    let app = app
                        .as_deref()
                        .or_else(|| default_app.is_dir().then_some(default_app));
                    // The pin is the CDHash of the copy the service runs,
                    // `<home>/bin/senated` as staged (and signed
                    // `dev.senate.daemon` when it was not), taken before
                    // launchd starts it.
                    service::apply_install_then(
                        &plan,
                        &senated,
                        &service::SystemManager,
                        &mut |program| {
                            if crate::app_confirmation::code_identity() {
                                crate::app_confirmation::macos::sign_daemon_by_replacing(program)?;
                            }
                            crate::app_confirmation::macos::install_pins(paths.home(), app, program)
                        },
                    )?;
                }
                #[cfg(not(target_os = "macos"))]
                {
                    anyhow::ensure!(app.is_none(), "--app requires macOS");
                    service::apply_install(&plan, &senated, &service::SystemManager)?;
                }
                let paths = Paths::new(&spec.senate_home);
                if !runtime(false)?.block_on(wait_for_service(&paths, Duration::from_secs(5))) {
                    anyhow::bail!(
                        "{} {}",
                        locale.pick(
                            "服务已安装，但守护进程未在 5 秒内响应。套接字：",
                            "Service installed, but the daemon did not answer within 5 seconds on"
                        ),
                        paths.socket().display()
                    );
                }
            }
            print!(
                "{}",
                service::render_install(&plan, spec.platform, yes, locale)
            );
            // Dedicated sessions bootstrap their own server when launched.
            let shared =
                crate::delivery::codex::CodexConfig::load(&spec.config).is_ok_and(|config| {
                    config.hosted_app_server == crate::delivery::codex::HostedAppServer::Shared
                });
            if shared {
                let rt = runtime(false)?;
                for program in &plan.programs {
                    let harness = install::runtime::HarnessRuntime::for_service(program);
                    if let Some(line) = rt.block_on(harness.ensure(
                        &spec.config,
                        install::runtime::ConfigUpdate::Unchanged,
                        yes,
                        locale,
                    )) {
                        println!("{line}");
                    }
                }
            }
            if let Some(distro) = crate::wsl::distro() {
                print!("{}", crate::wsl::notes(&distro, locale));
            }
            if yes {
                let paths = Paths::new(&spec.senate_home);
                match runtime(false)?.block_on(daemon_call::<ipc::SessionsReply>(
                    &paths,
                    &Request::Sessions,
                )) {
                    Ok(sessions) => {
                        let outdated = sessions
                            .rows
                            .iter()
                            .filter(|row| {
                                row.host_health
                                    .as_ref()
                                    .is_some_and(|health| health.outdated)
                            })
                            .count();
                        println!(
                            "{outdated} running host(s) need restart to be protected. Review with senate session restart --all-outdated --dry-run."
                        );
                    }
                    Err(error) => eprintln!(
                        "Could not check the host protocol after install: {error}. Run senate setup doctor."
                    ),
                }
            }
        }
        ServiceCmd::Uninstall { yes } => {
            let plan = service::plan_uninstall(&spec);
            if yes {
                service::apply_uninstall(&plan, &service::SystemManager)?;
            }
            print!("{}", service::render_uninstall(&plan, yes, locale));
        }
        ServiceCmd::Pin { senated, app } => {
            let paths = Paths::new(&spec.senate_home);
            paths.ensure_home()?;
            #[cfg(target_os = "macos")]
            {
                use crate::app_confirmation::macos;
                let senated = std::path::absolute(senated)?;
                if crate::app_confirmation::code_identity()
                    && !macos::has_daemon_code_identity(&senated)
                {
                    // Only Senate's own copy is re-signed, by a new file
                    // renamed over it; a binary elsewhere (`~/.cargo/bin`)
                    // is never changed.
                    let own_bin = spec.bin_dir().canonicalize().ok();
                    let inside = senated
                        .canonicalize()
                        .ok()
                        .zip(own_bin)
                        .is_some_and(|(path, dir)| path.parent() == Some(dir.as_path()));
                    anyhow::ensure!(
                        inside,
                        "{} is not signed as dev.senate.daemon. Pin the service's own copy with senate setup service install --yes, which copies senated into {} and signs it there",
                        senated.display(),
                        spec.bin_dir().display()
                    );
                    macos::sign_daemon_by_replacing(&senated)?;
                }
                macos::install_pins(paths.home(), app.as_deref(), &senated)?;
                println!("pinned in {}", paths.home().display());
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (senated, app);
                anyhow::bail!("code pins are macOS only");
            }
        }
        ServiceCmd::Restart => {
            service::restart(&spec, &service::SystemManager)?;
            let paths = Paths::new(&spec.senate_home);
            if !runtime(false)?.block_on(wait_for_service(&paths, Duration::from_secs(5))) {
                anyhow::bail!(
                    "{} {}",
                    locale.pick(
                        "服务已重启，但守护进程未在 5 秒内响应。套接字：",
                        "Service restarted, but the daemon did not answer within 5 seconds on"
                    ),
                    paths.socket().display()
                );
            }
            println!("{}", locale.pick("服务已重启。", "Service restarted."));
        }
        ServiceCmd::Status => {
            let status = service::status(&spec, &service::SystemManager);
            if output.verbose {
                print!("{}", service::render_status(&status, locale));
            } else {
                print!(
                    "{}",
                    service::render_status_brief(&status, locale, output.terminal)
                );
            }
            if spec.platform == service::Platform::Linux
                && status.file_exists
                && std::fs::read_to_string(&status.file)
                    .is_ok_and(|unit| !unit.lines().any(|line| line.trim() == "KillMode=process"))
            {
                println!("{}", locale.pick(
                    "请重新运行 senate setup service install --yes，以便托管终端在 systemd 重启 Senate 守护进程时继续运行。",
                    "Run senate setup service install --yes to update the systemd unit so hosted terminals survive a daemon restart.",
                ));
            }
        }
    }
    Ok(())
}

/// `senate setup …`: this machine's profile, agents and daemon service.
pub(super) fn run_setup(command: SetupCmd, output: Output) -> anyhow::Result<()> {
    let Output { terminal, verbose } = output;
    if matches!(
        command,
        SetupCmd::Init { .. }
            | SetupCmd::Install { yes: true, .. }
            | SetupCmd::Uninstall { yes: true, .. }
            | SetupCmd::Guard { .. }
            | SetupCmd::Doctor { fix: true, .. }
            | SetupCmd::Clean { yes: true, .. }
            | SetupCmd::Node {
                command: node_cli::Command::Join { .. }
            }
    ) {
        require_host_operator()?;
    }
    match command {
        SetupCmd::Node { command } => node_cli::run(command),
        SetupCmd::Completions { shell } => completion::register(shell),
        SetupCmd::Remote { command } => remote_cli::run(command),
        SetupCmd::Init {
            local,
            person,
            speaker,
            locale,
            listen,
            no_user_presence_auth,
        } => {
            if !local {
                anyhow::bail!(
                    "`senate setup init` writes the local profile only: run `senate setup init --local`. \
                     Under a team Senate, write senate.toml from config/senate.example.toml."
                );
            }
            let paths = Paths::from_env()?;
            let profile = init::LocalProfile {
                person,
                speaker: speaker
                    .map(|s| {
                        let s = if s.contains("::") {
                            s
                        } else {
                            format!("senator::{s}")
                        };
                        s.parse::<senate_core::SenatorId>()
                    })
                    .transpose()
                    .map_err(anyhow::Error::msg)?,
                locale,
                listen,
                user_presence_auth: no_user_presence_auth.then_some(false),
            };
            let path = init::init_local(&paths, &profile)?;
            println!("{}", path.display());
            if let Some(distro) = crate::wsl::distro() {
                let locale = BridgeConfig::locale_at(&paths.config());
                print!("{}", crate::wsl::notes(&distro, locale));
            }
            Ok(())
        }
        SetupCmd::Install {
            codex,
            no_codex,
            codex_home,
            agy,
            no_agy,
            gemini_dir,
            restart,
            yes,
            claude_dir,
            claude_bin,
        } => {
            let exe = std::env::current_exe()
                .and_then(|p| p.canonicalize())
                // The plain path is what hooks and agents' configs name.
                .map(|p| crate::paths::without_verbatim(&p))
                .context("locating this binary")?;
            let choice = |no: bool, yes: bool| {
                if no {
                    install::Choice::No
                } else if yes {
                    install::Choice::Yes
                } else {
                    install::Choice::Auto
                }
            };
            // The report is in the bridge's language; before senate.toml
            // exists, the default.
            let config = Paths::from_env()?.config();
            let locale = BridgeConfig::locale_at(&config);
            let opts = install::InstallOptions::resolve(
                exe,
                claude_dir,
                claude_bin,
                choice(no_codex, codex).including_configured_codex(&config),
                codex_home,
                choice(no_agy, agy),
                gemini_dir,
            )?
            .with_locale(locale);
            let plan = install::plan(&opts)?;
            let apply = yes && !plan.is_noop();
            let mut notes = Vec::new();
            let result =
                runtime(false)?
                    .block_on(plan.setup(&opts, &config, yes, restart, |line| notes.push(line)));
            if result.is_ok() {
                if apply || verbose {
                    print!("{}", install::render(&plan, &opts, yes));
                } else {
                    print!("{}", install::render_brief(&plan, &opts, terminal));
                }
            }
            for line in notes {
                println!("{line}");
            }
            result?;
            println!("{}", completion::install_hint(locale));
            // An upgrade does not reach a service that runs its own copy.
            if let Ok((spec, _)) = service_spec()
                && let Some(senated) = std::env::current_exe().ok().and_then(|exe| {
                    service::locate_senated(&exe, std::env::var_os("PATH").as_deref())
                })
                && let Some(note) = service::upgrade_note(&spec, &senated, locale)
            {
                println!("{note}");
            }
            Ok(())
        }
        SetupCmd::Uninstall {
            runtime,
            yes,
            claude_dir,
            claude_bin,
            codex_home,
            gemini_dir,
        } => run_uninstall(
            runtime,
            yes,
            (claude_dir, claude_bin, codex_home, gemini_dir),
        ),
        SetupCmd::Service { command } => run_service(command, output),
        SetupCmd::Guard { helper, sha256 } => {
            #[cfg(target_os = "linux")]
            return crate::linux_scope::install(helper.as_deref(), &sha256);
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (helper, sha256);
                anyhow::bail!("The cgroup launcher is only used on Linux and WSL");
            }
        }
        SetupCmd::Doctor { json, fix } => run_doctor(json, fix),
        SetupCmd::Clean { yes, delete_logs } => {
            let (paths, settings) = settings_here();
            let report = binding::free(&paths, &settings, yes, delete_logs)?;
            print!(
                "{}",
                if verbose {
                    binding::render_free(&report, settings.locale)
                } else {
                    binding::render_free_brief(&report, settings.locale, terminal)
                }
            );
            Ok(())
        }
    }
}

#[cfg(test)]
#[test]
fn cli_only_announces_authentication_for_speaker_level_commands() {
    let committee = CommitteeId::new("senate").unwrap();
    let senator: SenatorName = "codex-1".parse().unwrap();
    let bare = AliasName::bare(senator.clone());
    let prompt_free = [
        Request::Attach {
            senator: bare.clone(),
        },
        Request::OpenViewer {
            host: EventId::new(),
            writable: true,
            attempt_id: None,
        },
        Request::Stop {
            session: SessionSelector::default(),
            senator: bare.clone(),
            cleanup_worktree: false,
            force: false,
        },
        Request::Restore {
            session: SessionSelector::default(),
            senator: bare.clone(),
            model: ipc::HostedModel::default(),
        },
        Request::Replace {
            senator: bare.clone(),
            prompt: None,
            model: ipc::HostedModel::default(),
        },
        Request::Pause {
            senator: bare.clone(),
            force: false,
            timeout_secs: None,
        },
        Request::Resume {
            senator: bare.clone(),
        },
        Request::RestartHost {
            senator: bare.clone(),
            host: EventId::new(),
            force: false,
        },
        Request::PruneHosts,
        Request::SessionForget {
            session_id: "s-1".into(),
        },
        Request::RebindHost {
            host: EventId::new().to_string(),
            to: bare.clone(),
        },
        Request::SetAlias {
            senator: bare.clone(),
            alias: "main".parse().unwrap(),
            committee: Some(committee.clone()),
        },
        Request::RemoveAlias {
            primary: senator.clone(),
            alias: "main".parse().unwrap(),
            committee: Some(committee.clone()),
        },
        Request::SetCommitteeSeat {
            committee: committee.clone(),
            request: senate_core::api::SetCommitteeSeat {
                senator: senator.clone(),
                action: senate_core::CommitteeSeatAction::Unseat,
                id: Default::default(),
                acted_by: None,
                duty: None,
                keep_alias: false,
            },
        },
        Request::SetCard {
            session: SessionSelector::default(),
            target: ipc::CardTarget::Own,
            document: "{}".into(),
        },
        Request::DeskWorker {
            command: senate_core::worker::Admin::Revoke { id: EventId::new() },
        },
        Request::ObserveAdmin {
            command: senate_observe::AdminRequest::Revoke {
                id: "grant-1".into(),
            },
        },
        Request::ObserveAdmin {
            command: senate_observe::AdminRequest::Withdraw {
                committee: committee.clone(),
                seq: Seq(1),
            },
        },
        Request::Secretaries {
            session: SessionSelector::default(),
            action: ipc::SecretaryOp::Remove,
            for_: None,
            secretary: Some(senator.clone()),
            expires_at: None,
        },
    ];
    for request in &prompt_free {
        assert!(
            !will_prompt_authentication(request),
            "CLI must not print authentication notice for {request:?}"
        );
    }

    let speaker_level = [
        Request::EnsureSecretary,
        Request::SetChair {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
            senator: senator.clone(),
        },
        Request::Spawn {
            attempt_id: None,
            session: SessionSelector::default(),
            runtime: Some(ipc::HostedRuntime::Claude),
            profile: None,
            committee: committee.clone(),
            chair: true,
            secretary: false,
            alias: None,
            duty: None,
            cwd: PathBuf::from("/tmp").into(),
            prompt: None,
            model: ipc::HostedModel::default(),
            machine: None,
        },
        Request::ArchiveCommittee {
            committee,
            archived: true,
            id: None,
        },
        Request::ApproveSession {
            senator: bare,
            decision: crate::approvals::Decision::Allow,
        },
    ];
    for request in &speaker_level {
        assert_eq!(
            will_prompt_authentication(request),
            cfg!(target_os = "macos"),
            "CLI authentication notice mismatch for {request:?}"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("senate.toml");
    std::fs::write(&cfg, "[security]\nuser_presence_auth = false\n").unwrap();
    for request in &speaker_level {
        assert!(
            !will_prompt_authentication_at(Some(&cfg), request),
            "CLI must not print Touch ID prompt when user_presence_auth = false for {request:?}"
        );
    }
}

#[test]
fn setup_init_parses_no_user_presence_auth_flag() {
    use clap::Parser as _;
    let cli = Cli::try_parse_from([
        "senate",
        "setup",
        "init",
        "--local",
        "--person",
        "alice",
        "--no-user-presence-auth",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Some(Cmd::Setup {
            command: Some(SetupCmd::Init {
                local: true,
                no_user_presence_auth: true,
                ..
            }),
            ..
        })
    ));
}

#[test]
fn setup_uninstall_parses_runtime_and_is_a_dry_run_by_default() {
    use clap::Parser as _;
    let cli = Cli::try_parse_from(["senate", "setup", "uninstall", "--runtime", "codex"]).unwrap();
    assert!(matches!(
        cli.command,
        Some(Cmd::Setup {
            command: Some(SetupCmd::Uninstall {
                runtime: Some(HarnessArg::Codex),
                yes: false,
                ..
            }),
            ..
        })
    ));
    assert!(Cli::try_parse_from(["senate", "setup", "uninstall", "--runtime", "acp"]).is_err());
}
