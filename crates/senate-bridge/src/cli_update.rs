//! `senate update`: check for a newer Senate release and install it where
//! this `senate` is. The work is [`crate::update`]'s; this is the command:
//! its flags, what it prints, and the one question it asks. When the
//! installed service runs its own copies in `<home>/bin`, those are updated
//! too, so restarting the service runs the new `senated`. A `senate` Cargo
//! installed (or `--cargo`) is updated with `cargo install`, the version
//! read from the crates.io sparse index: no GitHub involved.
//!
//! Through the daemon (`senated`):
//!
//! - `--status` shows the `[update]` policy in force and where an update
//!   stands (`update_status`); read from the local files when the daemon is
//!   not running.
//! - `--confirm-policy` lets the person confirm a raised `[update]` policy
//!   (`update_policy_confirm`: Touch ID on macOS).
//! - `--restart` has the daemon run the one local update transaction and
//!   restart once idle (`update_apply`); without a daemon that can, the
//!   release is installed here and the service restarted.
//! - `--machines` / `--machine NAME` update compute nodes through their
//!   control plane, the control plane first.

use std::io::{IsTerminal as _, Write as _};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::Args;
use senate_core::Locale;
use serde::Serialize;

use super::{Paths, Request};
use crate::ipc::{self, ClientError, MachineInfo, MachinesReply};
use crate::update::{
    self, ClampReason, DownloadProgress, Plan, Progress, Source, Target, UpdateApplyReply,
    UpdateConfig, UpdatePhase, UpdatePolicyStatus, UpdateStateRecord, UpdateStatusReply, Want,
    newer_release,
};

/// How long `--restart` waits for the daemon to come back on the new
/// version before reporting what it still waits for.
const RESTART_WAIT: Duration = Duration::from_secs(15);
/// How long `--machines` waits for the control plane itself to come back
/// on the new version before asking its nodes.
const CONTROL_PLANE_WAIT: Duration = Duration::from_secs(30);
/// How long `--machines` watches the nodes after asking them.
const FLEET_WAIT: Duration = Duration::from_secs(15);
/// The first release whose daemon takes an update from its control plane:
/// an older node needs one last update by hand.
const FIRST_REMOTE_UPDATE: &str = "0.38.0";

#[derive(Args)]
pub(super) struct Update {
    /// Only say whether a newer release exists; download and change nothing.
    #[arg(long, conflicts_with = "dry_run")]
    check: bool,
    /// Install this release instead of the latest, e.g. 0.18.0 or v0.18.0
    /// (older ones too).
    #[arg(long, value_name = "VERSION")]
    version: Option<String>,
    /// Install even when this version is already the one installed.
    #[arg(long)]
    force: bool,
    /// Print the platform, versions, download URLs and install directory,
    /// and stop before downloading anything.
    #[arg(long)]
    dry_run: bool,
    /// Do not ask before installing.
    #[arg(long, short)]
    yes: bool,
    /// Print the result as JSON (installing with --json needs --yes).
    #[arg(long)]
    json: bool,
    /// Update with `cargo install --locked senate senated`, the version read
    /// from the crates.io sparse index (`SENATE_CRATES_INDEX_URL` for
    /// another registry). The default for a `senate` Cargo installed,
    /// unless `SENATE_DOWNLOAD_BASE_URL` names a mirror.
    #[arg(long)]
    cargo: bool,
    /// Show the [update] policy in force, the running and latest versions,
    /// and where an update stands. Changes nothing.
    #[arg(
        long,
        conflicts_with_all = [
            "check", "dry_run", "version", "force", "cargo", "confirm_policy",
            "restart", "machines", "machine",
        ]
    )]
    status: bool,
    /// Confirm the [update] policy in senate.toml, so a raised mode or
    /// remote is in force (Touch ID on macOS).
    #[arg(
        long,
        conflicts_with_all = [
            "check", "dry_run", "version", "force", "cargo", "restart",
            "machines", "machine",
        ]
    )]
    confirm_policy: bool,
    /// Have senated install the release (its copies, this command,
    /// Senate.app) and restart once idle; without one that can, install
    /// here and restart the service.
    #[arg(long, conflicts_with_all = ["check", "dry_run"])]
    restart: bool,
    /// Also update every online compute node, the control plane first.
    #[arg(long, conflicts_with_all = ["check", "dry_run", "cargo", "force", "machine"])]
    machines: bool,
    /// Update this compute node (repeatable), the control plane first.
    #[arg(
        long,
        value_name = "NAME",
        conflicts_with_all = ["check", "dry_run", "cargo", "force"]
    )]
    machine: Vec<String>,
}

impl Update {
    /// `--machines` or `--machine`: compute nodes are asked too.
    fn fleet(&self) -> bool {
        self.machines || !self.machine.is_empty()
    }
}

/// What `--json` prints: the plan, and what became of it.
#[derive(Serialize)]
struct Report<'a> {
    /// `update_available`, `up_to_date`, `dry_run`, `installed`.
    status: &'static str,
    #[serde(flatten)]
    plan: &'a Plan,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    installed: Vec<PathBuf>,
    /// Why the service's own copies (`service_dir`) are still old.
    #[serde(skip_serializing_if = "Option::is_none")]
    service_warning: Option<String>,
    /// Senate.app manages this `senate`: Senate.app, or `senate update
    /// --restart` through its daemon, updates it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    app_managed: bool,
}

pub(super) fn run(args: Update, locale: Locale) -> anyhow::Result<()> {
    if args.status {
        return run_status(args.json, locale);
    }
    if args.confirm_policy {
        return run_confirm_policy(args.yes, args.json, locale);
    }
    let exe = std::env::current_exe().context("locating this binary")?;
    // Senate.app's own binaries (a link to them included) are updated by
    // updating the app, or by the daemon's one update transaction
    // (`--restart`, `--machines`): never by this command's installer. A
    // check, a dry run or a status changes nothing, so they still run.
    let home = super::Paths::from_env()
        .ok()
        .map(|paths| paths.home().to_path_buf());
    let app_managed =
        update::app_managed(&exe.canonicalize().unwrap_or(exe.clone()), home.as_deref());
    if app_managed && !(args.check || args.dry_run || args.restart || args.fleet()) {
        anyhow::bail!("{}", update::app_managed_message(locale));
    }
    let current = semver::Version::parse(env!("CARGO_PKG_VERSION"))?;
    let want = Want {
        version: args.version.clone(),
        force: args.force,
    };
    let cellar = std::env::var_os("HOMEBREW_CELLAR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let source = Source::from_env();
    let cargo_bin = update::cargo_bin_dir();
    let use_cargo = args.cargo
        || (source.download_base.is_none() && update::cargo_managed(&exe, cargo_bin.as_deref()));
    // Cargo builds for this machine, prebuilt release or not.
    let target = if use_cargo {
        Target::current(locale).unwrap_or(Target::HOST)
    } else {
        Target::current(locale)?
    };
    let rt = super::runtime(false)?;
    let mut plan = if use_cargo {
        rt.block_on(update::plan_cargo(
            &source,
            &want,
            &current,
            &exe,
            cargo_bin.as_deref(),
            locale,
        ))?
    } else {
        rt.block_on(update::plan(
            &source,
            target,
            &want,
            &current,
            &exe,
            cellar.as_deref(),
            locale,
        ))?
    };
    let service_installed = super::service_spec()
        .map(|(spec, _)| spec.file().exists())
        .unwrap_or(false);
    // Only looked at here; written only after the install below.
    plan.service_dir = home.as_deref().and_then(|home| {
        update::service_copies_dir(&plan.install_dir, home, service_installed, target)
    });
    let plan = plan;

    let report = |status, installed, service_warning| {
        super::print_json(&Report {
            status,
            plan: &plan,
            installed,
            service_warning,
            app_managed,
        })
    };

    if args.fleet() {
        return run_fleet(&args, &plan, &rt, locale);
    }
    if args.check {
        let status = if plan.update_available {
            "update_available"
        } else {
            "up_to_date"
        };
        if args.json {
            return report(status, Vec::new(), None);
        }
        print!("{}", render_check(&plan, args.version.is_some(), locale));
        if app_managed && plan.update_available {
            println!("{}", app_managed_hint(locale));
        }
        return Ok(());
    }
    if args.dry_run {
        if args.json {
            return report("dry_run", Vec::new(), None);
        }
        print!("{}", render_dry_run(&plan, locale));
        if app_managed {
            println!("{}", app_managed_hint(locale));
        }
        return Ok(());
    }
    if args.restart {
        let local = Local {
            plan: &plan,
            target,
            rt: &rt,
            exe: &exe,
            app_managed,
            service_installed,
        };
        return run_restart(&args, use_cargo, &local, locale);
    }
    if !plan.will_install {
        if args.json {
            return report("up_to_date", Vec::new(), None);
        }
        println!("{}", up_to_date(&plan, args.version.is_some(), locale));
        return Ok(());
    }
    if plan.homebrew {
        anyhow::bail!("{}", brew(&plan, locale));
    }
    if !ask(
        &confirm_question(&plan, locale),
        args.yes,
        args.json,
        locale,
    )? {
        println!("{}", locale.pick("没有更新。", "Nothing updated."));
        return Ok(());
    }

    let done = install_here(&plan, target, &rt, &exe, args.json, locale)?;
    if args.json {
        return report("installed", done.installed, done.warning);
    }
    print_installed(&plan, &done, service_installed, locale);
    Ok(())
}

/// What [`install_here`] did.
struct Installed {
    installed: Vec<PathBuf>,
    /// Why the service's copies or pin are not what they should be.
    warning: Option<String>,
    service: update::ServiceSync,
}

/// Install `plan` beside this `senate` (and the service's copies): the
/// command's own installer, as `senate update` always did.
fn install_here(
    plan: &Plan,
    target: Target,
    rt: &tokio::runtime::Runtime,
    exe: &std::path::Path,
    json: bool,
    locale: Locale,
) -> anyhow::Result<Installed> {
    super::require_host_operator()?;
    if let Some(dir) = exe.parent() {
        update::remove_aside(dir, target);
    }
    let mut installed = if plan.cargo.is_some() {
        if !json {
            eprintln!(
                "senate update: {}",
                plan.cargo
                    .as_ref()
                    .map(|cargo| cargo.command.join(" "))
                    .unwrap_or_default()
            );
        }
        update::install_cargo(plan, target, locale)?
    } else {
        let mut reporter = DownloadReporter::new(!json && std::io::stderr().is_terminal());
        let result = rt.block_on(update::install_with_progress(
            plan,
            target,
            locale,
            &mut |event| reporter.handle(event),
        ));
        reporter.finish_line();
        result?
    };
    let service = update::sync_service_copies(plan, target, &installed);
    installed.extend_from_slice(service.paths());
    let warning = [
        service.warning(locale),
        update::refresh_service_pin(&service, locale),
    ]
    .into_iter()
    .flatten()
    .reduce(|a, b| format!("{a}\n{b}"));
    Ok(Installed {
        installed,
        warning,
        service,
    })
}

fn print_installed(plan: &Plan, done: &Installed, service_installed: bool, locale: Locale) {
    if let Some(warning) = &done.warning {
        eprintln!("senate update: {warning}");
    }
    println!(
        "{}",
        locale.pick(
            format!(
                "已把 senate 和 senated 从 v{} 更新到 {}（{}）。",
                plan.current_version,
                plan.tag,
                plan.install_dir.display()
            ),
            format!(
                "Updated senate and senated from v{} to {} in {}.",
                plan.current_version,
                plan.tag,
                plan.install_dir.display()
            ),
        )
    );
    let app_installed =
        cfg!(target_os = "macos") && std::path::Path::new("/Applications/Senate.app").is_dir();
    print!(
        "{}",
        update::next_steps(
            plan,
            service_installed,
            &done.service,
            app_installed,
            locale
        )
    );
}

/// Ask `question` on the terminal: `true` for yes. `--yes` answers it;
/// without a terminal (or with `--json`) it is an error to need it.
fn ask(question: &str, yes: bool, json: bool, locale: Locale) -> anyhow::Result<bool> {
    if yes {
        return Ok(true);
    }
    anyhow::ensure!(
        !json && super::on_a_terminal(),
        "{}",
        locale.pick(
            "没有终端可以确认；加上 --yes 直接继续。",
            "There is no terminal to confirm on; add --yes to go ahead."
        )
    );
    print!("{question}");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

/// What `--check` adds for a `senate` Senate.app manages.
fn app_managed_hint(locale: Locale) -> &'static str {
    locale.pick(
        "这个 senate 由 Senate.app 管理：更新 Senate.app，或运行 senate update --restart 让 senated 更新整套安装。",
        "Senate.app manages this senate: update Senate.app, or run senate update --restart to have senated update the whole install.",
    )
}

// ---------------------------------------------------------------------------
// Talking to the daemon.

/// One request to the local daemon, its error kept typed. A request that
/// asks the person to authenticate waits as long as the prompt can.
async fn call<T: serde::de::DeserializeOwned>(
    paths: &Paths,
    request: &Request,
) -> Result<T, ClientError> {
    let timeout = if super::announce_authentication(request) {
        crate::app_confirmation::LIFETIME + Duration::from_secs(5)
    } else {
        Duration::from_secs(20)
    };
    ipc::request(&paths.socket(), request, Duration::from_secs(1), timeout).await
}

/// No daemon listens on the socket.
fn offline(error: &ClientError) -> bool {
    matches!(error, ClientError::Connect { .. })
}

/// The daemon answered, but does not serve `op` (`update_status`,
/// `update_apply`): an older `senated`, or one that cannot apply updates
/// yet.
fn unsupported(error: &ClientError, op: &str) -> bool {
    match error {
        ClientError::Remote(error) => {
            error.message.contains(&format!("unknown variant `{op}`"))
                || error.message.contains("cannot apply updates yet")
        }
        _ => false,
    }
}

/// `error` from a request only the daemon can serve, said plainly.
fn daemon_needed(error: ClientError, op: &str, locale: Locale) -> anyhow::Error {
    if offline(&error) {
        anyhow::anyhow!(
            "{}",
            locale.pick(
                "senated 没有运行：这一步由它完成。请先启动它（senate setup service restart）。",
                "senated is not running, and this goes through it. Start it first (senate setup service restart).",
            )
        )
    } else if unsupported(&error, op) {
        anyhow::anyhow!(
            "{}",
            locale.pick(
                "正在运行的 senated 比这个 senate 旧，不支持这一步。请先重启它（senate setup service restart）。",
                "The running senated is older than this senate and cannot do this. Restart it first (senate setup service restart).",
            )
        )
    } else {
        error.into()
    }
}

/// `current` runs `version` (`0.38.0`, `v0.38.0`) or newer.
fn runs(current: &str, version: &str) -> bool {
    let version = version.trim_start_matches('v');
    current == version || newer_release(current, version)
}

/// Poll the daemon (`ping`, which every version serves) until it runs
/// `version` or `limit` passes: whether it does, and what it last said it
/// runs (`None`: it never answered).
async fn wait_for_version(paths: &Paths, version: &str, limit: Duration) -> (bool, Option<String>) {
    let deadline = Instant::now() + limit;
    let attempt = Duration::from_millis(800);
    let mut running = None;
    loop {
        if let Ok(pong) =
            ipc::request::<ipc::Pong>(&paths.socket(), &Request::Ping, attempt, attempt).await
        {
            let done = runs(&pong.version, version);
            running = Some(pong.version);
            if done {
                return (true, running);
            }
        }
        if Instant::now() >= deadline {
            return (false, running);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn policy_text(policy: UpdateConfig) -> String {
    format!("mode = {}, remote = {}", policy.mode, policy.remote)
}

fn clamp_text(reason: ClampReason, locale: Locale) -> &'static str {
    match locale {
        Locale::En => reason.describe(),
        Locale::Zh => match reason {
            ClampReason::NotMacos => {
                "自动和远程更新需要以 Senate 的 Developer ID 签名的版本，只有 macOS 会检查；本机保持 notify"
            }
            ClampReason::SelfBuilt => "自行构建的 Senate 不会自动或远程更新；保持 notify",
            ClampReason::UnsafeMixedApp => {
                "设置了 [security] unsafe_allow_mixed_app，自动和远程更新关闭；保持 notify"
            }
            ClampReason::Homebrew => {
                "这个 Senate 由 Homebrew 管理（brew upgrade senate）；保持 notify"
            }
            ClampReason::Cargo => {
                "这个 Senate 由 Cargo 管理（cargo install senate senated）；保持 notify"
            }
            ClampReason::NotDeveloperId => {
                "这个 Senate 没有用 Senate 的 Developer ID（团队 C9389K29F8）签名；保持 notify"
            }
        },
    }
}

fn row(out: &mut String, label: &str, value: &str) {
    let label = format!("{label}:");
    let pad = 14usize.saturating_sub(crate::acp::tui::visible_width(&label));
    out.push_str(&format!("  {label}{} {value}\n", " ".repeat(pad)));
}

// ---------------------------------------------------------------------------
// `--status`.

/// What `--status --json` prints.
#[derive(Serialize)]
struct StatusReport<'a> {
    /// `daemon`: senated answered. `local`: senated is not running (or too
    /// old to say), so this was read from the files in the Senate home, and
    /// `current_version` is this `senate`'s.
    source: &'static str,
    #[serde(flatten)]
    status: &'a UpdateStatusReply,
    /// Seconds left before an unattended update may install
    /// `latest_version`.
    #[serde(skip_serializing_if = "Option::is_none")]
    soak_remaining_secs: Option<i64>,
}

fn run_status(json: bool, locale: Locale) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let rt = super::runtime(false)?;
    let (source, status) =
        match rt.block_on(call::<UpdateStatusReply>(&paths, &Request::UpdateStatus)) {
            Ok(status) => ("daemon", status),
            Err(error) if offline(&error) || unsupported(&error, "update_status") => {
                ("local", local_status(paths.home())?)
            }
            Err(error) => return Err(error.into()),
        };
    let now = chrono::Utc::now().timestamp();
    if json {
        return super::print_json(&StatusReport {
            source,
            status: &status,
            soak_remaining_secs: soak_remaining(&status, now),
        });
    }
    print!(
        "{}",
        render_status(&status, source == "daemon", paths.home(), now, locale)
    );
    Ok(())
}

/// [`UpdateStatusReply`] without the daemon, read from `home` and never
/// written: `state.db` is opened read-only, so nothing is recorded.
fn local_status(home: &std::path::Path) -> anyhow::Result<UpdateStatusReply> {
    use crate::update::policy;
    let facts = update::InstallFacts::current(home);
    let (configured, config_error) = match UpdateConfig::at(&Paths::new(home).config()) {
        Ok(configured) => (configured, None),
        Err(error) => (UpdateConfig::OFF, Some(error)),
    };
    let accepted = policy::accepted_update_policy(home);
    let mut policy = policy::effective_policy(configured, accepted, &facts);
    policy.config_error = config_error;
    let state = UpdateStateRecord::load(home)?;
    let current_version = env!("CARGO_PKG_VERSION").to_owned();
    let latest_version = state.first_seen.as_ref().map(|seen| seen.version.clone());
    let update_available = latest_version
        .as_deref()
        .is_some_and(|latest| newer_release(latest, &current_version));
    Ok(UpdateStatusReply {
        current_version,
        latest_version,
        update_available,
        policy,
        state,
    })
}

/// Seconds left of the soak window of the newer release, if one is known.
fn soak_remaining(status: &UpdateStatusReply, now: i64) -> Option<i64> {
    let seen = status.state.first_seen.as_ref()?;
    newer_release(&seen.version, &status.current_version)
        .then(|| (seen.seen_at.saturating_add(update::engine::SOAK_SECS) - now).max(0))
}

fn ago(at: i64, now: i64) -> String {
    crate::sessions::short((now - at).max(0).unsigned_abs())
}

fn phase_text(phase: &UpdatePhase, locale: Locale) -> String {
    match phase {
        UpdatePhase::Idle => locale.pick("空闲", "idle").to_owned(),
        UpdatePhase::Available { version } => locale.pick(
            format!("{version} 可用，尚未安装"),
            format!("{version} available, not installed"),
        ),
        UpdatePhase::Staged { version } => locale.pick(
            format!("{version} 已下载并验证，尚未安装"),
            format!("{version} downloaded and verified, not installed yet"),
        ),
        UpdatePhase::Swapped {
            version,
            staged_app_path,
            ..
        } => {
            let mut text = locale.pick(
                format!("{version} 已安装；senated 空闲时重启到它"),
                format!("{version} installed; senated restarts onto it once idle"),
            );
            if let Some(app) = staged_app_path {
                text += &locale.pick(
                    format!("（新的 Senate.app 在 {}，退出后替换）", app.display()),
                    format!(
                        " (the new Senate.app waits at {} until the app quits)",
                        app.display()
                    ),
                );
            }
            text
        }
        UpdatePhase::Failed { version, error } => locale.pick(
            format!("更新到 {version} 失败：{error}"),
            format!("updating to {version} failed: {error}"),
        ),
    }
}

/// `senate update --status`, as text. `daemon`: senated answered;
/// otherwise this was read from `home`.
fn render_status(
    status: &UpdateStatusReply,
    daemon: bool,
    home: &std::path::Path,
    now: i64,
    locale: Locale,
) -> String {
    let mut out = if daemon {
        locale
            .pick(
                "Senate 更新（来自 senated）：\n",
                "Senate update (from senated):\n",
            )
            .to_owned()
    } else {
        locale.pick(
            format!(
                "Senate 更新（senated 没有运行；读取自 {}）：\n",
                home.display()
            ),
            format!(
                "Senate update (senated is not running; read from {}):\n",
                home.display()
            ),
        )
    };
    let running = if daemon {
        locale.pick("运行中", "running")
    } else {
        locale.pick("此 senate", "this senate")
    };
    row(&mut out, running, &status.current_version);
    let latest = match &status.latest_version {
        Some(latest) if status.update_available => {
            locale.pick(format!("{latest}（较新）"), format!("{latest} (newer)"))
        }
        Some(latest) => locale.pick(
            format!("{latest}（已是最新）"),
            format!("{latest} (up to date)"),
        ),
        None => locale
            .pick(
                "未知：还没有检查过（senate update --check）",
                "unknown: not checked yet (senate update --check)",
            )
            .to_owned(),
    };
    row(&mut out, locale.pick("最新版本", "latest"), &latest);
    if let Some(at) = status.state.last_checked_at {
        let when = ago(at, now);
        row(
            &mut out,
            locale.pick("上次检查", "last check"),
            &locale.pick(format!("{when}前"), format!("{when} ago")),
        );
    }
    row(
        &mut out,
        locale.pick("更新", "update"),
        &phase_text(&status.state.phase, locale),
    );
    if let (Some(left), Some(seen)) = (soak_remaining(status, now), &status.state.first_seen) {
        let since = ago(seen.seen_at, now);
        let soak = if left == 0 {
            locale.pick(
                format!("{} 已作为最新版本超过 24 小时", seen.version),
                format!("{} has been the latest for over 24h", seen.version),
            )
        } else {
            let left = crate::sessions::short(left.unsigned_abs());
            locale.pick(
                format!(
                    "{} 在 {since}前成为最新；自动更新还需等待 {left}",
                    seen.version
                ),
                format!(
                    "{} became the latest {since} ago; an automatic update waits {left} more",
                    seen.version
                ),
            )
        };
        row(&mut out, locale.pick("观察期", "soak"), &soak);
    }
    let policy = &status.policy;
    out += locale.pick("[update] 策略：\n", "[update] policy:\n");
    row(&mut out, "senate.toml", &policy_text(policy.configured));
    row(
        &mut out,
        locale.pick("已确认", "confirmed"),
        &policy_text(policy.accepted),
    );
    row(
        &mut out,
        locale.pick("生效", "in force"),
        &policy_text(policy.effective),
    );
    if let Some(pending) = policy.pending_confirmation {
        row(
            &mut out,
            locale.pick("待确认", "waiting"),
            &locale.pick(
                format!(
                    "{}：运行 senate update --confirm-policy 确认",
                    policy_text(pending)
                ),
                format!(
                    "{}: confirm with senate update --confirm-policy",
                    policy_text(pending)
                ),
            ),
        );
    }
    if let Some(reason) = policy.clamp_reason {
        row(
            &mut out,
            locale.pick("受限", "held"),
            clamp_text(reason, locale),
        );
    }
    if let Some(error) = &policy.config_error {
        row(
            &mut out,
            locale.pick("配置错误", "config error"),
            &locale.pick(
                format!("{error}（按 off 处理）"),
                format!("{error} (in force as off)"),
            ),
        );
    }
    out
}

// ---------------------------------------------------------------------------
// `--confirm-policy`.

/// What `--confirm-policy --json` prints.
#[derive(Serialize)]
struct PolicyReport<'a> {
    /// `confirmed`, `nothing_to_confirm`, `declined`.
    status: &'static str,
    policy: &'a UpdatePolicyStatus,
}

fn run_confirm_policy(yes: bool, json: bool, locale: Locale) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let rt = super::runtime(false)?;
    let status: UpdateStatusReply = rt
        .block_on(call(&paths, &Request::UpdateStatus))
        .map_err(|error| daemon_needed(error, "update_status", locale))?;
    let policy = &status.policy;
    if let Some(error) = &policy.config_error {
        anyhow::bail!(
            "{}",
            locale.pick(
                format!("senate.toml 中的 [update] 无法解析，没有可确认的内容：{error}"),
                format!("[update] in senate.toml does not parse, so there is nothing to confirm: {error}"),
            )
        );
    }
    let Some(pending) = policy.pending_confirmation else {
        if json {
            return super::print_json(&PolicyReport {
                status: "nothing_to_confirm",
                policy,
            });
        }
        println!("{}", nothing_to_confirm(policy, locale));
        return Ok(());
    };
    if !json {
        print!("{}", render_policy_change(policy, pending, locale));
    }
    let question = locale.pick(
        "确认这个 [update] 策略？[y/N] ",
        "Confirm this [update] policy? [y/N] ",
    );
    if !ask(question, yes, json, locale)? {
        if json {
            return super::print_json(&PolicyReport {
                status: "declined",
                policy,
            });
        }
        println!(
            "{}",
            locale.pick("没有确认任何内容。", "Nothing confirmed.")
        );
        return Ok(());
    }
    super::require_host_operator()?;
    let confirmed: UpdatePolicyStatus = rt
        .block_on(call(
            &paths,
            &Request::UpdatePolicyConfirm {
                expected: Some(pending),
            },
        ))
        .map_err(|error| daemon_needed(error, "update_policy_confirm", locale))?;
    if json {
        return super::print_json(&PolicyReport {
            status: "confirmed",
            policy: &confirmed,
        });
    }
    print!("{}", render_confirmed(&confirmed, locale));
    Ok(())
}

fn nothing_to_confirm(policy: &UpdatePolicyStatus, locale: Locale) -> String {
    locale.pick(
        format!(
            "没有需要确认的内容：生效的 [update] 是 {}。",
            policy_text(policy.effective)
        ),
        format!(
            "Nothing to confirm: [update] in force is {}.",
            policy_text(policy.effective)
        ),
    )
}

fn mode_meaning(mode: update::UpdateMode, locale: Locale) -> &'static str {
    match mode {
        update::UpdateMode::Off => locale.pick("不联网，不设定时器", "no network, no timer"),
        update::UpdateMode::Notify => locale.pick(
            "每天检查一次新版本并提示；不下载",
            "look for a release once a day and say so; download nothing",
        ),
        update::UpdateMode::Auto => locale.pick(
            "新版本作为最新满 24 小时后，验证、安装，并在空闲时重启 senated",
            "once a release has been the latest for 24h: verify, install, restart senated when idle",
        ),
    }
}

/// What confirming `pending` changes, shown in full before the question.
fn render_policy_change(
    policy: &UpdatePolicyStatus,
    pending: UpdateConfig,
    locale: Locale,
) -> String {
    let mut out = locale
        .pick(
            "senate.toml 中的 [update] 要求的比你确认过的更多：\n",
            "[update] in senate.toml asks for more than you confirmed:\n",
        )
        .to_owned();
    row(
        &mut out,
        locale.pick("已确认", "confirmed"),
        &policy_text(policy.accepted),
    );
    row(&mut out, "senate.toml", &policy_text(pending));
    out += locale.pick("确认后生效：\n", "Confirming puts it in force:\n");
    row(
        &mut out,
        &format!("mode = {}", pending.mode),
        mode_meaning(pending.mode, locale),
    );
    let remote = if pending.remote {
        locale.pick(
            "本机的控制平面可以让它更新（senate update --machines）",
            "this machine's control plane may update it (senate update --machines)",
        )
    } else {
        locale.pick("控制平面不能让它更新", "its control plane cannot update it")
    };
    row(&mut out, &format!("remote = {}", pending.remote), remote);
    if !policy.capable && (pending.mode == update::UpdateMode::Auto || pending.remote) {
        out += locale.pick(
            "注意：这个安装不能无人值守或远程更新，会保持在 notify、remote = false。\n",
            "Note: this install cannot update unattended or remotely; it stays at notify, remote = false.\n",
        );
    }
    out
}

fn render_confirmed(policy: &UpdatePolicyStatus, locale: Locale) -> String {
    let mut out = locale.pick(
        format!(
            "已确认。生效的 [update]：{}。\n",
            policy_text(policy.effective)
        ),
        format!(
            "Confirmed. [update] in force: {}.\n",
            policy_text(policy.effective)
        ),
    );
    if let Some(reason) = policy.clamp_reason {
        out += &format!("{}\n", clamp_text(reason, locale));
    }
    out
}

// ---------------------------------------------------------------------------
// `--restart`.

/// What installing here needs: the plan and how it was made.
struct Local<'a> {
    plan: &'a Plan,
    target: Target,
    rt: &'a tokio::runtime::Runtime,
    exe: &'a std::path::Path,
    app_managed: bool,
    service_installed: bool,
}

/// How `--restart` goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// senated runs its one update transaction and restarts once idle.
    Daemon,
    /// This command installs and restarts the service: there is no daemon
    /// to ask, or it is Cargo's, `--force`, or an older release a person
    /// named (the daemon only goes forward).
    Here,
    /// senate and senated already run the release.
    Nothing,
}

/// `daemon`: the version the running senated reported (`None`: no daemon
/// that serves `update_status`).
fn restart_route(daemon: Option<&str>, plan: &Plan, use_cargo: bool, force: bool) -> Route {
    match daemon {
        Some(running) if !use_cargo && !force && newer_release(&plan.target_version, running) => {
            Route::Daemon
        }
        Some(running) if !plan.will_install && runs(running, &plan.target_version) => {
            Route::Nothing
        }
        _ => Route::Here,
    }
}

/// What `--restart --json` prints.
#[derive(Serialize)]
struct RestartReport<'a> {
    /// `daemon` or `here`.
    route: &'static str,
    /// `restarted`, `draining`, `failed`, `installed` (no service to
    /// restart), `up_to_date`.
    status: &'static str,
    version: &'a str,
    /// What senated last said it runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    running: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    apply: Option<&'a UpdateApplyReply>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    installed: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_warning: Option<String>,
}

fn run_restart(
    args: &Update,
    use_cargo: bool,
    local: &Local<'_>,
    locale: Locale,
) -> anyhow::Result<()> {
    let plan = local.plan;
    if plan.homebrew {
        anyhow::bail!("{}", brew(plan, locale));
    }
    let paths = Paths::from_env()?;
    let daemon = match local
        .rt
        .block_on(call::<UpdateStatusReply>(&paths, &Request::UpdateStatus))
    {
        Ok(status) => Some(status.current_version),
        Err(error) if offline(&error) || unsupported(&error, "update_status") => None,
        Err(error) => return Err(error.into()),
    };
    match restart_route(daemon.as_deref(), plan, use_cargo, args.force) {
        Route::Nothing => {
            if args.json {
                return super::print_json(&RestartReport {
                    route: "daemon",
                    status: "up_to_date",
                    version: &plan.target_version,
                    running: daemon.as_deref(),
                    apply: None,
                    installed: Vec::new(),
                    service_warning: None,
                });
            }
            println!(
                "{}",
                locale.pick(
                    format!("senate 和 senated 已经运行 {}。", plan.tag),
                    format!("senate and senated already run {}.", plan.tag),
                )
            );
            Ok(())
        }
        Route::Daemon => {
            let running = daemon.unwrap_or_default();
            if restart_through_daemon(args, local, &paths, &running, locale)? {
                Ok(())
            } else {
                restart_here(args, local, &paths, locale)
            }
        }
        Route::Here => restart_here(args, local, &paths, locale),
    }
}

/// The daemon's way: `false` when it cannot apply updates yet, so the
/// caller installs here instead.
fn restart_through_daemon(
    args: &Update,
    local: &Local<'_>,
    paths: &Paths,
    running: &str,
    locale: Locale,
) -> anyhow::Result<bool> {
    let plan = local.plan;
    let question = locale.pick(
        format!(
            "通过 senated 把 Senate 从 v{running} 更新到 {}（{} 中的副本、这个 senate，以及已安装的 Senate.app），并在空闲时重启 senated（托管会话保持运行）？[y/N] ",
            plan.tag,
            paths.home().join("bin").display()
        ),
        format!(
            "Update Senate from v{running} to {} through senated (its copies in {}, this senate, and Senate.app where installed), and restart senated once idle (hosted sessions keep running)? [y/N] ",
            plan.tag,
            paths.home().join("bin").display()
        ),
    );
    if !ask(&question, args.yes, args.json, locale)? {
        println!("{}", locale.pick("没有更新。", "Nothing updated."));
        return Ok(true);
    }
    super::require_host_operator()?;
    let request = Request::UpdateApply {
        version: args.version.clone(),
        restart: true,
        machines: Vec::new(),
    };
    let reply: UpdateApplyReply = match local.rt.block_on(call(paths, &request)) {
        Ok(reply) => reply,
        Err(error) if unsupported(&error, "update_apply") => {
            eprintln!(
                "senate update: {}",
                locale.pick(
                    "这个 senated 还不能自行更新：改为在这里安装并重启服务。",
                    "this senated cannot update itself yet: installing here and restarting the service instead.",
                )
            );
            return Ok(false);
        }
        Err(error) => return Err(error.into()),
    };
    if !args.json {
        eprintln!(
            "senate update: {}",
            locale.pick(
                format!("senated 正在安装 v{}；等待它重启……", reply.version),
                format!(
                    "senated is installing v{}; waiting for it to restart…",
                    reply.version
                ),
            )
        );
    }
    let (restarted, now_running) =
        local
            .rt
            .block_on(wait_for_version(paths, &reply.version, RESTART_WAIT));
    let phase = if restarted {
        None
    } else {
        local
            .rt
            .block_on(call::<UpdateStatusReply>(paths, &Request::UpdateStatus))
            .ok()
            .map(|status| status.state.phase)
    };
    let outcome = restart_outcome(restarted, phase.as_ref());
    if args.json {
        super::print_json(&RestartReport {
            route: "daemon",
            status: outcome.name(),
            version: &reply.version,
            running: now_running.as_deref(),
            apply: Some(&reply),
            installed: Vec::new(),
            service_warning: None,
        })?;
    } else {
        print!("{}", render_restart(&reply, &outcome, locale));
    }
    if let RestartOutcome::Failed(error) = outcome {
        anyhow::bail!("{error}");
    }
    Ok(true)
}

/// What became of `--restart` through the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RestartOutcome {
    /// senated runs the new version.
    Restarted,
    /// Installed; senated restarts once what it waits for is done.
    Draining,
    /// The update failed; nothing installed was left half changed.
    Failed(String),
}

impl RestartOutcome {
    fn name(&self) -> &'static str {
        match self {
            Self::Restarted => "restarted",
            Self::Draining => "draining",
            Self::Failed(_) => "failed",
        }
    }
}

/// `restarted`: senated came back on the version; else `phase`, where the
/// update stood after the wait.
fn restart_outcome(restarted: bool, phase: Option<&UpdatePhase>) -> RestartOutcome {
    match phase {
        _ if restarted => RestartOutcome::Restarted,
        Some(UpdatePhase::Failed { error, .. }) => RestartOutcome::Failed(error.clone()),
        _ => RestartOutcome::Draining,
    }
}

fn render_restart(reply: &UpdateApplyReply, outcome: &RestartOutcome, locale: Locale) -> String {
    let version = &reply.version;
    let mut out = match outcome {
        RestartOutcome::Restarted => locale.pick(
            format!("senated 已重启到 v{version}；托管会话保持运行。\n"),
            format!("senated restarted onto v{version}; hosted sessions kept running.\n"),
        ),
        RestartOutcome::Draining => locale.pick(
            format!("已安装 v{version}；senated 在空闲后重启到它，不会打断正在进行的工作。\n"),
            format!(
                "Installed v{version}; senated restarts onto it once idle, without cutting off work in flight.\n"
            ),
        ),
        RestartOutcome::Failed(error) => locale.pick(
            format!("更新到 v{version} 失败：{error}\n已安装的内容没有被改动一半。\n"),
            format!(
                "Updating to v{version} failed: {error}\nNothing installed was left half changed.\n"
            ),
        ),
    };
    if !reply.notes.is_empty() {
        out += if *outcome == RestartOutcome::Draining {
            locale.pick("正在等待：\n", "Waiting on:\n")
        } else {
            locale.pick("说明：\n", "Notes:\n")
        };
        for note in &reply.notes {
            out += &format!("  - {note}\n");
        }
    } else if *outcome == RestartOutcome::Draining {
        out += locale.pick(
            "senate update --status 显示进展。\n",
            "senate update --status shows where it stands.\n",
        );
    }
    if let Some(app) = &reply.staged_app_path {
        out += &locale.pick(
            format!(
                "Senate.app 正在运行：新的 Senate.app 在 {}，退出后替换。\n",
                app.display()
            ),
            format!(
                "Senate.app was running: the new one waits at {} and replaces it when it quits.\n",
                app.display()
            ),
        );
    }
    out
}

/// This command's way: install here (when there is something to install),
/// then restart the service, which is not idle-gated.
fn restart_here(
    args: &Update,
    local: &Local<'_>,
    paths: &Paths,
    locale: Locale,
) -> anyhow::Result<()> {
    let plan = local.plan;
    if local.app_managed {
        anyhow::bail!("{}", update::app_managed_message(locale));
    }
    let restart = if local.service_installed {
        locale.pick(
            "，然后重启 Senate 服务（不等待空闲：进行中的工作会被打断）",
            ", then restart the Senate service (not idle-gated: work in flight is cut off)",
        )
    } else {
        ""
    };
    let question = if plan.will_install {
        format!(
            "{}{restart}{}",
            install_sentence(plan, locale),
            locale.pick("？[y/N] ", "? [y/N] ")
        )
    } else if local.service_installed {
        locale.pick(
            format!(
                "重启 Senate 服务以运行 {}（不等待空闲：进行中的工作会被打断）？[y/N] ",
                plan.tag
            ),
            format!(
                "Restart the Senate service to run {} (not idle-gated: work in flight is cut off)? [y/N] ",
                plan.tag
            ),
        )
    } else {
        anyhow::bail!(
            "{}",
            locale.pick(
                "没有可安装的内容，也没有安装 Senate 服务可以重启（senate setup service install）。",
                "There is nothing to install and no Senate service to restart (senate setup service install).",
            )
        );
    };
    if !ask(&question, args.yes, args.json, locale)? {
        println!("{}", locale.pick("没有更新。", "Nothing updated."));
        return Ok(());
    }
    let done = if plan.will_install {
        Some(install_here(
            plan,
            local.target,
            local.rt,
            local.exe,
            args.json,
            locale,
        )?)
    } else {
        super::require_host_operator()?;
        None
    };
    let mut restarted = None;
    if local.service_installed {
        let (spec, _) = super::service_spec()?;
        crate::service::restart(&spec, &crate::service::SystemManager)?;
        let service_paths = Paths::new(&spec.senate_home);
        restarted = Some(local.rt.block_on(wait_for_version(
            &service_paths,
            &plan.target_version,
            Duration::from_secs(5),
        )));
    }
    if args.json {
        let status = match &restarted {
            Some((true, _)) => "restarted",
            Some((false, _)) => "draining",
            None => "installed",
        };
        let (installed, service_warning) = done
            .map(|done| (done.installed, done.warning))
            .unwrap_or_default();
        return super::print_json(&RestartReport {
            route: "here",
            status,
            version: &plan.target_version,
            running: restarted
                .as_ref()
                .and_then(|(_, running)| running.as_deref()),
            apply: None,
            installed,
            service_warning,
        });
    }
    if let Some(done) = &done {
        print_installed(plan, done, local.service_installed, locale);
    }
    match restarted {
        Some((true, _)) => println!(
            "{}",
            locale.pick(
                format!("服务已重启；senated 运行 {}。", plan.tag),
                format!("Service restarted; senated runs {}.", plan.tag),
            )
        ),
        Some((false, running)) => anyhow::bail!(
            "{}",
            locale.pick(
                format!(
                    "服务已重启，但 senated 没有在 5 秒内以 {} 应答（当前：{}）。套接字：{}",
                    plan.tag,
                    running.as_deref().unwrap_or("无应答"),
                    paths.socket().display()
                ),
                format!(
                    "Service restarted, but senated did not answer on {} within 5 seconds (it runs: {}). Socket: {}",
                    plan.tag,
                    running.as_deref().unwrap_or("no answer"),
                    paths.socket().display()
                ),
            )
        ),
        None => println!(
            "{}",
            locale.pick(
                "没有安装 Senate 服务：请自行重启 senated 以运行新版本。",
                "No Senate service is installed: restart senated yourself to run the new version.",
            )
        ),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// `--machines` / `--machine NAME`.

/// What became of one compute node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum NodeOutcome {
    /// It already ran the release (or newer).
    UpToDate,
    /// It runs the release now.
    Updated,
    /// Asked; not on the release yet: installing, or waiting to be idle
    /// to restart. `phase` is what it last reported.
    Updating {
        #[serde(skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
    },
    /// Its update failed.
    Failed,
    /// Its tunnel is down: not asked.
    Offline,
    /// Its own `[update] remote = true` is not confirmed there: not asked.
    NotOptedIn,
    /// It runs a Senate from before remote update: update it once by hand.
    TooOld,
    /// Not asked (the control plane is not on the release yet).
    NotAsked,
}

/// One row of the outcome table.
#[derive(Debug, Clone, Serialize)]
struct NodeRow {
    name: String,
    /// What it runs now (blank: unknown).
    version: String,
    #[serde(flatten)]
    outcome: NodeOutcome,
}

/// What `--machines --json` prints.
#[derive(Serialize)]
struct FleetReport<'a> {
    /// `done`, `nothing_to_do`, `control_plane_pending`, `declined`.
    status: &'static str,
    version: &'a str,
    control_plane: ControlPlaneRow<'a>,
    machines: &'a [NodeRow],
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notes: Vec<String>,
}

#[derive(Serialize)]
struct ControlPlaneRow<'a> {
    name: &'a str,
    /// What it ran before.
    from: &'a str,
    /// What it runs now, as far as is known.
    running: &'a str,
}

/// Whether `node` is asked to update to `version`: online, behind, and
/// it said it takes an update from its control plane.
fn eligible(node: &MachineInfo, version: &str) -> bool {
    node.online && !runs(&node.version, version) && node.update_capable
}

/// What became of `before` (the node as it was) once `after` is how it
/// is now; `asked`: it was sent the update.
fn classify(
    before: &MachineInfo,
    after: Option<&MachineInfo>,
    version: &str,
    asked: bool,
) -> NodeOutcome {
    if runs(&before.version, version) {
        return NodeOutcome::UpToDate;
    }
    let now = after.unwrap_or(before);
    if runs(&now.version, version) {
        return NodeOutcome::Updated;
    }
    if asked {
        return match now.update_phase.as_deref() {
            Some("failed") => NodeOutcome::Failed,
            phase => NodeOutcome::Updating {
                phase: phase.filter(|phase| *phase != "idle").map(str::to_owned),
            },
        };
    }
    if !now.online {
        NodeOutcome::Offline
    } else if newer_release(FIRST_REMOTE_UPDATE, &now.version) {
        NodeOutcome::TooOld
    } else if !now.update_capable {
        NodeOutcome::NotOptedIn
    } else {
        NodeOutcome::NotAsked
    }
}

fn outcome_text(row: &NodeRow, version: &str, locale: Locale) -> String {
    match &row.outcome {
        NodeOutcome::UpToDate => locale.pick("已是最新", "up to date").to_owned(),
        NodeOutcome::Updated => locale.pick(
            format!("已更新到 v{version}"),
            format!("updated to v{version}"),
        ),
        NodeOutcome::Updating { phase } => match phase.as_deref() {
            Some("swapped") => locale
                .pick("已安装；空闲后重启", "installed; restarts once idle")
                .to_owned(),
            Some(phase) => locale.pick(format!("更新中（{phase}）"), format!("updating ({phase})")),
            None => locale
                .pick("已请求；尚未回报", "asked; not reported back yet")
                .to_owned(),
        },
        NodeOutcome::Failed => locale
            .pick(
                "更新失败：在该机器上运行 senate update --status",
                "update failed: run senate update --status there",
            )
            .to_owned(),
        NodeOutcome::Offline => locale.pick("离线：未请求", "offline: not asked").to_owned(),
        NodeOutcome::NotOptedIn => locale
            .pick(
                "拒绝：该机器没有确认 [update] remote = true",
                "refused: [update] remote = true is not confirmed there",
            )
            .to_owned(),
        NodeOutcome::TooOld => locale
            .pick(
                "早于远程更新：请在该机器上手动更新一次",
                "predates remote update: update it by hand there once",
            )
            .to_owned(),
        NodeOutcome::NotAsked => locale.pick("未请求", "not asked").to_owned(),
    }
}

/// The outcome table: one aligned line a node.
fn render_fleet(rows: &[NodeRow], version: &str, locale: Locale) -> String {
    let width = crate::acp::tui::visible_width;
    let header = [
        locale.pick("名称", "NAME"),
        locale.pick("版本", "VERSION"),
        locale.pick("结果", "OUTCOME"),
    ];
    let lines: Vec<[String; 3]> = rows
        .iter()
        .map(|row| {
            let version_cell = if row.version.is_empty() {
                "-".to_owned()
            } else {
                row.version.clone()
            };
            [
                row.name.clone(),
                version_cell,
                outcome_text(row, version, locale),
            ]
        })
        .collect();
    let mut widths = [width(header[0]), width(header[1])];
    for line in &lines {
        widths[0] = widths[0].max(width(&line[0]));
        widths[1] = widths[1].max(width(&line[1]));
    }
    let mut out = String::new();
    let mut push = |cells: [&str; 3]| {
        let a = " ".repeat(widths[0].saturating_sub(width(cells[0])));
        let b = " ".repeat(widths[1].saturating_sub(width(cells[1])));
        out.push_str(&format!("{}{a}  {}{b}  {}\n", cells[0], cells[1], cells[2]));
    };
    push(header);
    for line in &lines {
        push(line.each_ref().map(String::as_str));
    }
    out
}

/// The machine that answered must be the control plane: a node lists its
/// control plane's machines, but cannot update them.
fn ensure_control_plane(reply: &MachinesReply, locale: Locale) -> anyhow::Result<()> {
    let here = reply.machines.iter().find(|m| m.name == reply.local);
    if here.is_some_and(|here| !here.is_local) {
        let plane = reply
            .machines
            .iter()
            .find(|m| m.is_local)
            .map_or("?", |m| m.name.as_str());
        anyhow::bail!(
            "{}",
            locale.pick(
                format!("这台机器（{}）是 {plane} 的计算节点：请在控制平面上运行 senate update --machines。", reply.local),
                format!(
                    "This machine ({}) is a compute node of {plane}: run senate update --machines on the control plane.",
                    reply.local
                ),
            )
        );
    }
    Ok(())
}

/// The compute nodes `--machines` (all) or `--machine NAME` names.
fn pick_nodes(
    reply: &MachinesReply,
    all: bool,
    named: &[String],
    locale: Locale,
) -> anyhow::Result<Vec<MachineInfo>> {
    if all {
        return Ok(reply
            .machines
            .iter()
            .filter(|m| !m.is_local)
            .cloned()
            .collect());
    }
    let mut picked: Vec<MachineInfo> = Vec::new();
    for name in named {
        let Some(machine) = reply.machines.iter().find(|m| &m.name == name) else {
            anyhow::bail!(
                "{}",
                locale.pick(
                    format!("没有名为 {name} 的机器；senate machines 列出它们。"),
                    format!("No machine is named {name}; senate machines lists them."),
                )
            );
        };
        anyhow::ensure!(
            !machine.is_local,
            "{}",
            locale.pick(
                format!("{name} 是控制平面本身：senate update --restart 更新它。"),
                format!("{name} is the control plane itself: senate update --restart updates it."),
            )
        );
        if !picked.iter().any(|m| m.name == machine.name) {
            picked.push(machine.clone());
        }
    }
    Ok(picked)
}

/// What `--machines` is about to do, shown before the question.
fn render_fleet_plan(
    plane: &str,
    plane_version: &str,
    plane_first: bool,
    nodes: &[MachineInfo],
    version: &str,
    locale: Locale,
) -> String {
    let mut out = locale.pick(
        format!("更新到 v{version}：\n"),
        format!("Update to v{version}:\n"),
    );
    if plane_first {
        out += &locale.pick(
            format!("  1. {plane}（控制平面）：{plane_version} → {version}，空闲后重启\n"),
            format!(
                "  1. {plane} (control plane): {plane_version} -> {version}, restarts once idle\n"
            ),
        );
    }
    let asked: Vec<&str> = nodes
        .iter()
        .filter(|node| eligible(node, version))
        .map(|node| node.name.as_str())
        .collect();
    if !asked.is_empty() {
        let step = if plane_first { "2" } else { "1" };
        let names = asked.join(", ");
        out += &if plane_first {
            locale.pick(
                format!("  {step}. {names}：在控制平面运行 {version} 之后请求，各自空闲后重启\n"),
                format!(
                    "  {step}. {names}: asked once the control plane runs {version}; each restarts once idle\n"
                ),
            )
        } else {
            locale.pick(
                format!("  {step}. {names}：各自空闲后重启\n"),
                format!("  {step}. {names}: each restarts once idle\n"),
            )
        };
    }
    let rest: Vec<NodeRow> = nodes
        .iter()
        .filter(|node| !eligible(node, version))
        .map(|node| NodeRow {
            name: node.name.clone(),
            version: node.version.clone(),
            outcome: classify(node, None, version, false),
        })
        .collect();
    if !rest.is_empty() {
        out += locale.pick("不请求：\n", "Not asked:\n");
        for row in &rest {
            let name = if row.version.is_empty() {
                row.name.clone()
            } else {
                format!("{} ({})", row.name, row.version)
            };
            out += &format!("  {name}: {}\n", outcome_text(row, version, locale));
        }
    }
    out
}

fn run_fleet(
    args: &Update,
    plan: &Plan,
    rt: &tokio::runtime::Runtime,
    locale: Locale,
) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let before: MachinesReply = rt
        .block_on(call(&paths, &Request::Machines))
        .map_err(|error| daemon_needed(error, "machines", locale))?;
    ensure_control_plane(&before, locale)?;
    let nodes = pick_nodes(&before, args.machines, &args.machine, locale)?;
    let version = plan.target_version.as_str();
    let status: UpdateStatusReply = rt
        .block_on(call(&paths, &Request::UpdateStatus))
        .map_err(|error| daemon_needed(error, "update_status", locale))?;
    let plane = before.local.as_str();
    let plane_from = status.current_version.clone();
    let plane_first = newer_release(version, &plane_from);
    let ask_nodes: Vec<String> = nodes
        .iter()
        .filter(|node| eligible(node, version))
        .map(|node| node.name.clone())
        .collect();
    let rows_for = |after: Option<&MachinesReply>, asked: &[String]| -> Vec<NodeRow> {
        nodes
            .iter()
            .map(|node| {
                let now =
                    after.and_then(|after| after.machines.iter().find(|m| m.name == node.name));
                NodeRow {
                    name: node.name.clone(),
                    version: now.unwrap_or(node).version.clone(),
                    outcome: classify(node, now, version, asked.contains(&node.name)),
                }
            })
            .collect()
    };
    let report = |status, running: &str, rows: &[NodeRow], notes: Vec<String>| {
        super::print_json(&FleetReport {
            status,
            version,
            control_plane: ControlPlaneRow {
                name: plane,
                from: &plane_from,
                running,
            },
            machines: rows,
            notes,
        })
    };

    if !plane_first && ask_nodes.is_empty() {
        let rows = rows_for(None, &[]);
        if args.json {
            return report("nothing_to_do", &plane_from, &rows, Vec::new());
        }
        println!(
            "{}",
            locale.pick(
                format!("没有要更新的机器：{plane} 运行 {plane_from}。"),
                format!("Nothing to update: {plane} runs {plane_from}."),
            )
        );
        if !rows.is_empty() {
            print!("{}", render_fleet(&rows, version, locale));
        }
        return Ok(());
    }
    if !args.json {
        print!(
            "{}",
            render_fleet_plan(plane, &plane_from, plane_first, &nodes, version, locale)
        );
    }
    let question = locale.pick("更新这些机器？[y/N] ", "Update these machines? [y/N] ");
    if !ask(question, args.yes, args.json, locale)? {
        if args.json {
            return report("declined", &plane_from, &rows_for(None, &[]), Vec::new());
        }
        println!("{}", locale.pick("没有更新。", "Nothing updated."));
        return Ok(());
    }
    super::require_host_operator()?;
    let apply = |machines: Vec<String>| -> anyhow::Result<UpdateApplyReply> {
        let request = Request::UpdateApply {
            version: Some(version.to_owned()),
            restart: true,
            machines,
        };
        rt.block_on(call(&paths, &request))
            .map_err(|error| daemon_needed(error, "update_apply", locale))
    };
    let mut notes = Vec::new();
    let mut plane_running = plane_from.clone();
    if plane_first {
        let reply = apply(Vec::new())?;
        notes.extend(reply.notes.iter().cloned());
        if !args.json {
            eprintln!(
                "senate update: {}",
                locale.pick(
                    format!("控制平面正在安装 v{version}；等待 senated 重启……"),
                    format!("the control plane is installing v{version}; waiting for senated to restart…"),
                )
            );
        }
        let (restarted, running) =
            rt.block_on(wait_for_version(&paths, version, CONTROL_PLANE_WAIT));
        if let Some(running) = running {
            plane_running = running;
        }
        if !restarted {
            let rows = rows_for(None, &[]);
            if args.json {
                return report("control_plane_pending", &plane_running, &rows, notes);
            }
            let mut out = locale.pick(
                format!(
                    "{plane} 已安装 v{version}，但 senated 还没有重启到它（运行中：{plane_running}）。计算节点没有被请求：等 senate update --status 显示 {version} 运行后，再运行同一命令。\n"
                ),
                format!(
                    "{plane} installed v{version}, but senated has not restarted onto it yet (it runs {plane_running}). The compute nodes were not asked: run the same command again once senate update --status shows {version} running.\n"
                ),
            );
            if !notes.is_empty() {
                out += locale.pick("正在等待：\n", "Waiting on:\n");
                for note in &notes {
                    out += &format!("  - {note}\n");
                }
            }
            print!("{out}");
            return Ok(());
        }
    }
    let mut after = None;
    if !ask_nodes.is_empty() {
        let reply = apply(ask_nodes.clone())?;
        notes.extend(reply.notes.iter().cloned());
        if !args.json {
            eprintln!(
                "senate update: {}",
                locale.pick(
                    format!("已请求 {}；观察结果……", ask_nodes.join(", ")),
                    format!("asked {}; watching for the outcome…", ask_nodes.join(", ")),
                )
            );
        }
        after = Some(rt.block_on(watch_nodes(&paths, &ask_nodes, version, FLEET_WAIT)));
    }
    let rows = rows_for(after.as_ref(), &ask_nodes);
    if args.json {
        return report("done", &plane_running, &rows, notes);
    }
    if plane_first {
        println!(
            "{}",
            locale.pick(
                format!("{plane}（控制平面）已运行 v{version}。"),
                format!("{plane} (control plane) runs v{version}."),
            )
        );
    }
    print!("{}", render_fleet(&rows, version, locale));
    for note in &notes {
        println!("  - {note}");
    }
    Ok(())
}

/// Watch the machine list until every node in `names` runs `version`, or
/// `limit` passes: the last list seen.
async fn watch_nodes(
    paths: &Paths,
    names: &[String],
    version: &str,
    limit: Duration,
) -> MachinesReply {
    let deadline = Instant::now() + limit;
    let mut last = MachinesReply::default();
    loop {
        if let Ok(reply) = ipc::request::<MachinesReply>(
            &paths.socket(),
            &Request::Machines,
            Duration::from_secs(1),
            Duration::from_secs(5),
        )
        .await
        {
            let done = names.iter().all(|name| {
                reply
                    .machines
                    .iter()
                    .any(|m| &m.name == name && runs(&m.version, version))
            });
            last = reply;
            if done {
                return last;
            }
        }
        if Instant::now() >= deadline {
            return last;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// The question asked before installing, naming every directory written.
fn confirm_question(plan: &Plan, locale: Locale) -> String {
    format!(
        "{}{}",
        install_sentence(plan, locale),
        locale.pick("？[y/N] ", "? [y/N] ")
    )
}

/// What installing does, as the body of a question.
fn install_sentence(plan: &Plan, locale: Locale) -> String {
    let also = plan.service_dir.as_ref().map(|dir| {
        locale.pick(
            format!("（并更新服务在 {} 中的副本）", dir.display()),
            format!(" (and the service's copies in {})", dir.display()),
        )
    });
    let also = also.unwrap_or_default();
    locale.pick(
        format!(
            "把 senate 和 senated 从 v{} 更新到 {}，安装到 {}{also}",
            plan.current_version,
            plan.tag,
            plan.install_dir.display()
        ),
        format!(
            "Update senate and senated from v{} to {} in {}{also}",
            plan.current_version,
            plan.tag,
            plan.install_dir.display()
        ),
    )
}

fn brew(plan: &Plan, locale: Locale) -> String {
    locale.pick(
        format!(
            "这个 senate 由 Homebrew 管理（{}）；请运行：brew upgrade senate",
            plan.install_dir.display()
        ),
        format!(
            "This senate is managed by Homebrew ({}); update it with: brew upgrade senate",
            plan.install_dir.display()
        ),
    )
}

fn up_to_date(plan: &Plan, named: bool, locale: Locale) -> String {
    if named {
        locale.pick(
            format!("已经是 {}；加上 --force 重新安装。", plan.tag),
            format!("Already on {}; pass --force to reinstall.", plan.tag),
        )
    } else {
        locale.pick(
            format!(
                "senate {} 已是最新（最新版本：{}）。",
                plan.current_version, plan.tag
            ),
            format!(
                "senate {} is up to date (latest release: {}).",
                plan.current_version, plan.tag
            ),
        )
    }
}

fn render_check(plan: &Plan, named: bool, locale: Locale) -> String {
    let mut out = source_line(plan, locale);
    out += &locale.pick(
        format!(
            "当前版本：{}\n目标版本：{}（{}）\n",
            plan.current_version, plan.target_version, plan.tag
        ),
        format!(
            "Current version: {}\nRelease:         {} ({})\n",
            plan.current_version, plan.target_version, plan.tag
        ),
    );
    let line = if !plan.update_available {
        locale.pick("已是最新。".to_owned(), "Up to date.".to_owned())
    } else if plan.homebrew {
        locale.pick(
            "有新版本。这个 senate 由 Homebrew 管理：运行 brew upgrade senate。".to_owned(),
            "An update is available. This senate is managed by Homebrew: run brew upgrade senate."
                .to_owned(),
        )
    } else {
        let command = match (named, plan.cargo.is_some()) {
            (true, false) => format!("senate update --version {}", plan.tag),
            (false, false) => "senate update".to_owned(),
            (true, true) => format!("senate update --cargo --version {}", plan.tag),
            (false, true) => "senate update --cargo".to_owned(),
        };
        locale.pick(
            format!("有新版本：运行 {command} 安装。"),
            format!("An update is available: run {command} to install it."),
        )
    };
    out.push_str(&line);
    out.push('\n');
    out
}

/// Where the version came from, for `--check`.
fn source_line(plan: &Plan, locale: Locale) -> String {
    match &plan.cargo {
        Some(cargo) => locale.pick(
            format!("来源：cargo（{}）\n", cargo.index_url),
            format!("Source:          cargo ({})\n", cargo.index_url),
        ),
        None => String::new(),
    }
}

fn render_dry_run(plan: &Plan, locale: Locale) -> String {
    if let Some(cargo) = &plan.cargo {
        return render_cargo_dry_run(plan, cargo, locale);
    }
    let would = match (plan.will_install, plan.homebrew) {
        (_, true) => locale.pick(
            "否：由 Homebrew 管理，请运行 brew upgrade senate",
            "no: managed by Homebrew, run brew upgrade senate",
        ),
        (true, false) => locale.pick("是", "yes"),
        (false, false) => locale.pick(
            "否：已是这个版本（--force 重新安装）",
            "no: already on this version (--force reinstalls)",
        ),
    };
    let rows = [
        (locale.pick("仓库", "repo"), plan.repo.clone()),
        (
            locale.pick("当前版本", "current"),
            plan.current_version.clone(),
        ),
        (locale.pick("目标版本", "version"), plan.tag.clone()),
        (locale.pick("平台", "target"), plan.target.to_owned()),
        (locale.pick("压缩包", "archive"), plan.archive_url.clone()),
        (
            locale.pick("校验和", "checksums"),
            plan.checksums_url.clone(),
        ),
        (
            locale.pick("安装目录", "install dir"),
            plan.install_dir.display().to_string(),
        ),
    ];
    let service = plan.service_dir.as_ref().map(|dir| {
        (
            locale.pick("服务副本", "service copies"),
            dir.display().to_string(),
        )
    });
    let rows = rows
        .into_iter()
        .chain(service)
        .chain([(locale.pick("将安装", "would install"), would.to_owned())]);
    let mut out = locale
        .pick("senate update（演习）：\n", "senate update (dry run):\n")
        .to_owned();
    for (label, value) in rows {
        out.push_str(&format!("  {:<14} {value}\n", format!("{label}:")));
    }
    out
}

/// `--dry-run` of a `cargo install` update: the index, the command, and
/// where it installs; no release archive.
fn render_cargo_dry_run(plan: &Plan, cargo: &update::CargoPlan, locale: Locale) -> String {
    let would = if plan.will_install {
        locale.pick("是", "yes")
    } else {
        locale.pick(
            "否：已是这个版本（--force 重新安装）",
            "no: already on this version (--force reinstalls)",
        )
    };
    let rows = [
        (locale.pick("来源", "source"), "cargo".to_owned()),
        (locale.pick("索引", "index"), cargo.index_url.clone()),
        (
            locale.pick("当前版本", "current"),
            plan.current_version.clone(),
        ),
        (
            locale.pick("目标版本", "version"),
            plan.target_version.clone(),
        ),
        (locale.pick("命令", "command"), cargo.command.join(" ")),
        (
            locale.pick("安装目录", "install dir"),
            plan.install_dir.display().to_string(),
        ),
    ];
    let service = plan.service_dir.as_ref().map(|dir| {
        (
            locale.pick("服务副本", "service copies"),
            dir.display().to_string(),
        )
    });
    let rows = rows
        .into_iter()
        .chain(service)
        .chain([(locale.pick("将安装", "would install"), would.to_owned())]);
    let mut out = locale
        .pick("senate update（演习）：\n", "senate update (dry run):\n")
        .to_owned();
    for (label, value) in rows {
        out.push_str(&format!("  {:<14} {value}\n", format!("{label}:")));
    }
    out
}

/// Renders live download progress on a TTY `stderr` (throttled single-line
/// bar with percentage, bytes, and speed), and falls back to plain status
/// lines when `stderr` is redirected or `--json` is requested.
struct DownloadReporter {
    interactive: bool,
    started_at: Option<Instant>,
    last_draw: Option<Instant>,
    line_open: bool,
}

impl DownloadReporter {
    const REDRAW_INTERVAL: Duration = Duration::from_millis(80);

    fn new(interactive: bool) -> Self {
        Self {
            interactive,
            started_at: None,
            last_draw: None,
            line_open: false,
        }
    }

    fn handle(&mut self, event: Progress) {
        match event {
            Progress::Message(line) => {
                self.finish_line();
                eprintln!("senate update: {line}");
            }
            Progress::Download(progress) => {
                if !self.interactive {
                    return;
                }
                let now = Instant::now();
                let started = *self.started_at.get_or_insert(now);
                if let Some(last) = self.last_draw
                    && now.saturating_duration_since(last) < Self::REDRAW_INTERVAL
                {
                    return;
                }
                self.last_draw = Some(now);
                let line = format_progress(progress, now.saturating_duration_since(started));
                let mut err = std::io::stderr().lock();
                let _ = write!(err, "\r\x1b[2Ksenate update: {line}");
                let _ = err.flush();
                self.line_open = true;
            }
            Progress::DownloadFinished(progress) => {
                if !self.interactive {
                    return;
                }
                let elapsed = self
                    .started_at
                    .map(|s| s.elapsed())
                    .unwrap_or(Duration::ZERO);
                let line = format_progress(progress, elapsed);
                let mut err = std::io::stderr().lock();
                let _ = writeln!(err, "\r\x1b[2Ksenate update: {line}");
                let _ = err.flush();
                self.line_open = false;
                self.started_at = None;
                self.last_draw = None;
            }
        }
    }

    fn finish_line(&mut self) {
        if self.line_open {
            let mut err = std::io::stderr().lock();
            let _ = writeln!(err);
            let _ = err.flush();
            self.line_open = false;
        }
    }
}

fn format_progress(progress: DownloadProgress, elapsed: Duration) -> String {
    let speed = format_speed(progress.downloaded, elapsed);
    match progress.total {
        Some(total) if total > 0 => {
            let ratio = (progress.downloaded as f64 / total as f64).clamp(0.0, 1.0);
            let percent = (ratio * 100.0).round() as u8;
            let bar = progress_bar(ratio, 24);
            let done = format_bytes(progress.downloaded);
            let all = format_bytes(total);
            if speed.is_empty() {
                format!("[{bar}] {percent:3}%  {done} / {all}")
            } else {
                format!("[{bar}] {percent:3}%  {done} / {all}  {speed}")
            }
        }
        _ => {
            let done = format_bytes(progress.downloaded);
            if speed.is_empty() {
                done
            } else {
                format!("{done}  {speed}")
            }
        }
    }
}

fn progress_bar(ratio: f64, width: usize) -> String {
    let filled = ((ratio * width as f64).round() as usize).min(width);
    let mut bar = String::with_capacity(width * 3);
    for _ in 0..filled {
        bar.push('█');
    }
    for _ in filled..width {
        bar.push('░');
    }
    bar
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn format_speed(downloaded: u64, elapsed: Duration) -> String {
    let secs = elapsed.as_secs_f64();
    if downloaded == 0 || secs < 0.05 {
        return String::new();
    }
    format!("{}/s", format_bytes((downloaded as f64 / secs) as u64))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn plan(current: &str, target: &str, homebrew: bool) -> Plan {
        Plan {
            repo: "oops-rs/senate".into(),
            target: Target::MACOS_ARM.triple,
            archive_kind: update::ArchiveKind::TarGz,
            current_version: current.into(),
            tag: format!("v{target}"),
            target_version: target.into(),
            update_available: semver::Version::parse(target).unwrap()
                > semver::Version::parse(current).unwrap(),
            will_install: current != target,
            archive_url: "https://x/a.tar.gz".into(),
            checksums_url: "https://x/SHA256SUMS.txt".into(),
            install_dir: PathBuf::from("/home/me/.local/bin"),
            service_dir: None,
            homebrew,
            release_page: "https://x".into(),
            cargo: None,
        }
    }

    fn cargo_plan(current: &str, target: &str) -> Plan {
        Plan {
            repo: update::CRATE.into(),
            target: "cargo",
            archive_url: String::new(),
            checksums_url: String::new(),
            release_page: String::new(),
            install_dir: PathBuf::from("/home/me/.cargo/bin"),
            service_dir: Some(PathBuf::from("/home/me/.senate/bin")),
            cargo: Some(update::CargoPlan {
                index_url: "https://index.crates.io/se/na/senate".into(),
                command: [
                    "cargo",
                    "install",
                    "--locked",
                    "--version",
                    target,
                    "senate",
                    "senated",
                ]
                .map(str::to_owned)
                .into(),
            }),
            ..plan(current, target, false)
        }
    }

    #[test]
    fn a_cargo_check_and_dry_run_name_the_index_and_command_not_github() {
        let en = Locale::En;
        let plan = cargo_plan("0.35.1", "0.36.0");
        let check = render_check(&plan, false, en);
        assert!(
            check.contains("cargo (https://index.crates.io/se/na/senate)"),
            "{check}"
        );
        assert!(check.contains("run senate update --cargo to"), "{check}");
        let dry = render_dry_run(&plan, en);
        for want in [
            "source:",
            "cargo",
            "index:",
            "https://index.crates.io/se/na/senate",
            "current:       0.35.1",
            "version:       0.36.0",
            "cargo install --locked --version 0.36.0 senate senated",
            "/home/me/.cargo/bin",
            "service copies: /home/me/.senate/bin",
            "would install: yes",
        ] {
            assert!(dry.contains(want), "{want}: {dry}");
        }
        let json = serde_json::to_value(Report {
            status: "dry_run",
            plan: &plan,
            installed: Vec::new(),
            service_warning: None,
            app_managed: false,
        })
        .unwrap();
        assert_eq!(json["cargo"]["command"][1], "install");
        assert!(json.get("archive_url").is_none());
        for text in [check, dry, json.to_string()] {
            assert!(!text.contains("github"), "{text}");
        }
        let same = render_dry_run(&cargo_plan("0.36.0", "0.36.0"), Locale::Zh);
        assert!(same.contains("--force"), "{same}");
    }

    #[test]
    fn check_and_dry_run_say_what_would_happen() {
        let en = Locale::En;
        let newer = render_check(&plan("0.17.2", "0.18.0", false), false, en);
        assert!(newer.contains("An update is available"), "{newer}");
        assert!(newer.contains("run senate update to"), "{newer}");
        let named = render_check(&plan("0.17.2", "0.18.0", false), true, en);
        assert!(named.contains("senate update --version v0.18.0"), "{named}");
        let same = render_check(&plan("0.18.0", "0.18.0", false), false, en);
        assert!(same.contains("Up to date."), "{same}");
        let brewed = render_check(&plan("0.17.2", "0.18.0", true), false, en);
        assert!(brewed.contains("brew upgrade senate"), "{brewed}");
        let zh = render_check(&plan("0.17.2", "0.18.0", false), false, Locale::Zh);
        assert!(zh.contains("有新版本"), "{zh}");

        let dry = render_dry_run(&plan("0.17.2", "0.18.0", false), en);
        for needle in [
            "aarch64-apple-darwin",
            "https://x/a.tar.gz",
            "https://x/SHA256SUMS.txt",
            "/home/me/.local/bin",
            "would install: yes",
        ] {
            assert!(dry.contains(needle), "{needle:?} in\n{dry}");
        }
        let json = serde_json::to_value(Report {
            status: "dry_run",
            plan: &plan("0.17.2", "0.18.0", false),
            installed: Vec::new(),
            service_warning: None,
            app_managed: false,
        })
        .unwrap();
        assert_eq!(json["status"], "dry_run");
        assert_eq!(json["tag"], "v0.18.0");
        assert_eq!(json["update_available"], true);
        assert!(json.get("installed").is_none());
    }

    #[test]
    fn dry_run_json_and_the_question_name_the_service_copies() {
        let en = Locale::En;
        let bare = plan("0.17.2", "0.18.0", false);
        assert!(!render_dry_run(&bare, en).contains("service copies"));
        assert!(!confirm_question(&bare, en).contains("service"));

        let mut synced = bare.clone();
        synced.service_dir = Some(PathBuf::from("/home/me/.senate/bin"));
        let dry = render_dry_run(&synced, en);
        assert!(dry.contains("service copies:"), "{dry}");
        assert!(dry.contains("/home/me/.senate/bin"), "{dry}");
        assert!(render_dry_run(&synced, Locale::Zh).contains("服务副本"));
        let question = confirm_question(&synced, en);
        assert!(
            question.contains(
                "in /home/me/.local/bin (and the service's copies in /home/me/.senate/bin)? [y/N]"
            ),
            "{question}"
        );
        assert!(confirm_question(&synced, Locale::Zh).contains("/home/me/.senate/bin"));

        let json = serde_json::to_value(Report {
            status: "installed",
            plan: &synced,
            installed: vec![
                PathBuf::from("/home/me/.local/bin/senated"),
                PathBuf::from("/home/me/.senate/bin/senated"),
            ],
            service_warning: None,
            app_managed: false,
        })
        .unwrap();
        assert_eq!(json["service_dir"], "/home/me/.senate/bin");
        assert_eq!(json["installed"][1], "/home/me/.senate/bin/senated");
        assert!(json.get("service_warning").is_none());
        let warned = serde_json::to_value(Report {
            status: "installed",
            plan: &synced,
            installed: Vec::new(),
            service_warning: Some("warning".into()),
            app_managed: false,
        })
        .unwrap();
        assert_eq!(warned["service_warning"], "warning");
    }

    // -- Flags ---------------------------------------------------------------

    fn parse(args: &[&str]) -> Result<Update, clap::error::ErrorKind> {
        use clap::Parser as _;
        let mut argv = vec!["senate", "update"];
        argv.extend_from_slice(args);
        match super::super::Cli::try_parse_from(argv) {
            Ok(cli) => match cli.command {
                Some(super::super::Cmd::Update(update)) => Ok(update),
                _ => panic!("not `senate update`"),
            },
            Err(error) => Err(error.kind()),
        }
    }

    #[test]
    fn the_old_flags_still_parse_and_the_new_ones_conflict_where_they_must() {
        use clap::error::ErrorKind::ArgumentConflict;
        for old in [
            &[][..],
            &["--check"],
            &["--check", "--json"],
            &["--version", "v0.18.0", "--force", "--yes"],
            &["--dry-run", "--json"],
            &["--cargo", "--yes", "--json"],
            &["-y"],
        ] {
            let update = parse(old).unwrap_or_else(|e| panic!("{old:?}: {e:?}"));
            assert!(!update.status && !update.confirm_policy && !update.restart);
            assert!(!update.fleet(), "{old:?}");
        }
        let restart = parse(&["--restart", "--version", "0.38.0", "--yes"]).unwrap();
        assert!(restart.restart && restart.yes);
        assert_eq!(restart.version.as_deref(), Some("0.38.0"));
        assert!(parse(&["--restart", "--cargo"]).unwrap().cargo);
        assert!(parse(&["--machines"]).unwrap().fleet());
        let named = parse(&["--machine", "mini", "--machine", "laptop", "--yes"]).unwrap();
        assert_eq!(named.machine, ["mini", "laptop"]);
        assert!(named.fleet() && !named.machines);
        assert!(parse(&["--machines", "--version", "0.38.0", "--restart"]).is_ok());
        assert!(parse(&["--status", "--json"]).unwrap().status);
        assert!(
            parse(&["--confirm-policy", "--yes", "--json"])
                .unwrap()
                .confirm_policy
        );
        for bad in [
            &["--status", "--restart"][..],
            &["--status", "--check"],
            &["--status", "--confirm-policy"],
            &["--confirm-policy", "--machines"],
            &["--restart", "--check"],
            &["--restart", "--dry-run"],
            &["--machines", "--machine", "mini"],
            &["--machines", "--cargo"],
            &["--machine", "mini", "--force"],
            &["--machines", "--check"],
        ] {
            assert_eq!(parse(bad).err(), Some(ArgumentConflict), "{bad:?}");
        }
    }

    // -- Status and policy ---------------------------------------------------

    use crate::update::{FirstSeen, InstallFacts, UpdateMode, policy::effective_policy};

    const OFF: UpdateConfig = UpdateConfig::OFF;
    const NOTIFY: UpdateConfig = UpdateConfig {
        mode: UpdateMode::Notify,
        remote: false,
    };
    const AUTO_REMOTE: UpdateConfig = UpdateConfig {
        mode: UpdateMode::Auto,
        remote: true,
    };
    const NOW: i64 = 1_800_000_000;

    fn status_reply(
        configured: UpdateConfig,
        accepted: UpdateConfig,
        facts: InstallFacts,
    ) -> UpdateStatusReply {
        UpdateStatusReply {
            current_version: "0.37.2".into(),
            latest_version: Some("0.38.0".into()),
            update_available: true,
            policy: effective_policy(configured, accepted, &facts),
            state: UpdateStateRecord {
                first_seen: Some(FirstSeen {
                    version: "0.38.0".into(),
                    seen_at: NOW - 3 * 3600,
                }),
                last_checked_at: Some(NOW - 600),
                ..UpdateStateRecord::default()
            },
        }
    }

    #[test]
    fn the_status_shows_the_policy_three_ways_and_what_waits() {
        let home = std::path::Path::new("/home/me/.senate");
        let reply = status_reply(AUTO_REMOTE, NOTIFY, InstallFacts::OFFICIAL_MACOS);
        let text = render_status(&reply, true, home, NOW, Locale::En);
        for want in [
            "Senate update (from senated):",
            "running:       0.37.2",
            "latest:        0.38.0 (newer)",
            "last check:    10m ago",
            "update:        idle",
            "soak:          0.38.0 became the latest 3h ago; an automatic update waits 21h more",
            "[update] policy:",
            "senate.toml:   mode = auto, remote = true",
            "confirmed:     mode = notify, remote = false",
            "in force:      mode = notify, remote = false",
            "waiting:       mode = auto, remote = true: confirm with senate update --confirm-policy",
        ] {
            assert!(text.contains(want), "{want:?} in\n{text}");
        }
        assert!(!text.contains("held:"), "{text}");
        assert_eq!(soak_remaining(&reply, NOW), Some(21 * 3600));
        assert_eq!(soak_remaining(&reply, NOW + 86_400), Some(0));

        let zh = render_status(&reply, true, home, NOW, Locale::Zh);
        for want in [
            "来自 senated",
            "较新",
            "待确认",
            "--confirm-policy",
            "观察期",
        ] {
            assert!(zh.contains(want), "{want:?} in\n{zh}");
        }

        // Read from the files: this senate, not a daemon; clamped; swapped.
        let mut local = status_reply(AUTO_REMOTE, AUTO_REMOTE, InstallFacts::default());
        local.state.phase = UpdatePhase::Swapped {
            version: "0.38.0".into(),
            prior_daemon_cdhash: None,
            staged_app_path: Some("/Applications/.Senate-0.38.0-x.app".into()),
        };
        local.state.first_seen.as_mut().unwrap().seen_at = NOW - 2 * 86_400;
        local.policy.config_error = Some("unknown field `url`".into());
        let text = render_status(&local, false, home, NOW, Locale::En);
        for want in [
            "senated is not running; read from /home/me/.senate",
            "this senate:   0.37.2",
            "0.38.0 installed; senated restarts onto it once idle",
            "/Applications/.Senate-0.38.0-x.app",
            "0.38.0 has been the latest for over 24h",
            "in force:      mode = notify, remote = false",
            "held:          automatic and remote updates need a release signed",
            "config error:  unknown field `url` (in force as off)",
        ] {
            assert!(text.contains(want), "{want:?} in\n{text}");
        }
        assert!(!text.contains("waiting:"), "{text}");
        let zh = render_status(&local, false, home, NOW, Locale::Zh);
        assert!(zh.contains("保持 notify"), "{zh}");

        let json = serde_json::to_value(StatusReport {
            source: "local",
            status: &local,
            soak_remaining_secs: soak_remaining(&local, NOW),
        })
        .unwrap();
        assert_eq!(json["source"], "local");
        assert_eq!(json["current_version"], "0.37.2");
        assert_eq!(json["policy"]["effective"]["mode"], "notify");
        assert_eq!(json["policy"]["clamp_reason"], "not_macos");
        assert_eq!(json["state"]["phase"]["phase"], "swapped");
        assert_eq!(json["soak_remaining_secs"], 0);

        // Nothing known yet.
        let mut fresh = status_reply(OFF, OFF, InstallFacts::OFFICIAL_MACOS);
        fresh.latest_version = None;
        fresh.update_available = false;
        fresh.state = UpdateStateRecord::default();
        let text = render_status(&fresh, true, home, NOW, Locale::En);
        assert!(text.contains("unknown: not checked yet"), "{text}");
        assert!(
            !text.contains("soak:") && !text.contains("last check:"),
            "{text}"
        );
    }

    #[test]
    fn every_clamp_reason_reads_in_both_languages() {
        for reason in [
            ClampReason::NotMacos,
            ClampReason::SelfBuilt,
            ClampReason::UnsafeMixedApp,
            ClampReason::Homebrew,
            ClampReason::Cargo,
            ClampReason::NotDeveloperId,
        ] {
            assert_eq!(clamp_text(reason, Locale::En), reason.describe());
            assert!(clamp_text(reason, Locale::Zh).contains("notify"));
        }
    }

    #[test]
    fn a_status_without_the_daemon_reads_and_never_writes() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("senate.toml"),
            "[update]\nmode = \"auto\"\nremote = true\n",
        )
        .unwrap();
        let status = local_status(home.path()).unwrap();
        assert_eq!(status.current_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(status.policy.configured, AUTO_REMOTE);
        assert_eq!(status.policy.accepted, OFF);
        assert_eq!(status.policy.effective, OFF);
        assert_eq!(status.policy.pending_confirmation, Some(AUTO_REMOTE));
        assert_eq!(status.latest_version, None);
        assert!(!status.update_available);
        let left: Vec<_> = std::fs::read_dir(home.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["senate.toml"], "nothing written");

        std::fs::write(home.path().join("senate.toml"), "[update]\nurl = \"x\"\n").unwrap();
        let broken = local_status(home.path()).unwrap();
        assert!(broken.policy.config_error.is_some());
        assert_eq!(broken.policy.effective, OFF);
    }

    #[test]
    fn confirming_shows_the_change_in_full_and_the_result() {
        let official = effective_policy(AUTO_REMOTE, NOTIFY, &InstallFacts::OFFICIAL_MACOS);
        let text = render_policy_change(&official, AUTO_REMOTE, Locale::En);
        for want in [
            "[update] in senate.toml asks for more than you confirmed:",
            "confirmed:     mode = notify, remote = false",
            "senate.toml:   mode = auto, remote = true",
            "Confirming puts it in force:",
            "mode = auto:   once a release has been the latest for 24h",
            "remote = true: this machine's control plane may update it",
        ] {
            assert!(text.contains(want), "{want:?} in\n{text}");
        }
        assert!(!text.contains("Note:"), "{text}");
        let clamped = effective_policy(AUTO_REMOTE, OFF, &InstallFacts::default());
        let text = render_policy_change(&clamped, AUTO_REMOTE, Locale::En);
        assert!(
            text.contains("it stays at notify, remote = false"),
            "{text}"
        );
        let zh = render_policy_change(&clamped, AUTO_REMOTE, Locale::Zh);
        assert!(zh.contains("确认后生效") && zh.contains("notify"), "{zh}");

        let done = effective_policy(AUTO_REMOTE, AUTO_REMOTE, &InstallFacts::OFFICIAL_MACOS);
        assert_eq!(
            render_confirmed(&done, Locale::En),
            "Confirmed. [update] in force: mode = auto, remote = true.\n"
        );
        let held = effective_policy(AUTO_REMOTE, AUTO_REMOTE, &InstallFacts::default());
        assert!(render_confirmed(&held, Locale::En).contains("held to notify"));
        assert_eq!(
            nothing_to_confirm(&done, Locale::En),
            "Nothing to confirm: [update] in force is mode = auto, remote = true."
        );
        let json = serde_json::to_value(PolicyReport {
            status: "confirmed",
            policy: &done,
        })
        .unwrap();
        assert_eq!(json["status"], "confirmed");
        assert_eq!(json["policy"]["effective"]["remote"], true);
    }

    // -- Restart ---------------------------------------------------------------

    #[test]
    fn runs_means_that_version_or_newer() {
        assert!(runs("0.38.0", "0.38.0"));
        assert!(runs("0.38.0", "v0.38.0"));
        assert!(runs("0.39.0", "0.38.0"));
        assert!(!runs("0.37.2", "0.38.0"));
        assert!(!runs("", "0.38.0"));
        assert!(runs("0.38.0-rc.1", "0.38.0-rc.1"));
    }

    #[test]
    fn restart_goes_through_senated_only_forward_and_never_for_cargo_or_force() {
        let newer = plan("0.37.2", "0.38.0", false);
        assert_eq!(
            restart_route(Some("0.37.2"), &newer, false, false),
            Route::Daemon
        );
        assert_eq!(restart_route(None, &newer, false, false), Route::Here);
        assert_eq!(
            restart_route(Some("0.37.2"), &newer, true, false),
            Route::Here
        );
        assert_eq!(
            restart_route(Some("0.37.2"), &newer, false, true),
            Route::Here
        );
        // This senate already updated; the daemon still runs the old one.
        let same = plan("0.38.0", "0.38.0", false);
        assert_eq!(
            restart_route(Some("0.37.2"), &same, false, false),
            Route::Daemon
        );
        assert_eq!(
            restart_route(Some("0.38.0"), &same, false, false),
            Route::Nothing
        );
        assert_eq!(restart_route(None, &same, false, false), Route::Here);
        // An older release a person named: only this command goes back.
        let older = plan("0.38.0", "0.36.0", false);
        assert_eq!(
            restart_route(Some("0.38.0"), &older, false, false),
            Route::Here
        );
    }

    fn applied(notes: &[&str], staged_app: bool) -> UpdateApplyReply {
        UpdateApplyReply {
            version: "0.38.0".into(),
            phase: UpdatePhase::Swapped {
                version: "0.38.0".into(),
                prior_daemon_cdhash: None,
                staged_app_path: None,
            },
            restart_required: true,
            staged_app_path: staged_app.then(|| "/Applications/.Senate-0.38.0-x.app".into()),
            notes: notes.iter().map(|note| (*note).to_owned()).collect(),
        }
    }

    #[test]
    fn a_restart_reports_restarted_draining_with_its_blockers_or_failed() {
        let swapped = UpdatePhase::Swapped {
            version: "0.38.0".into(),
            prior_daemon_cdhash: None,
            staged_app_path: None,
        };
        assert_eq!(restart_outcome(true, None), RestartOutcome::Restarted);
        assert_eq!(
            restart_outcome(false, Some(&swapped)),
            RestartOutcome::Draining
        );
        assert_eq!(restart_outcome(false, None), RestartOutcome::Draining);
        let failed = UpdatePhase::Failed {
            version: "0.38.0".into(),
            error: "checksum mismatch".into(),
        };
        assert_eq!(
            restart_outcome(false, Some(&failed)),
            RestartOutcome::Failed("checksum mismatch".into())
        );
        assert_eq!(
            restart_outcome(true, Some(&failed)),
            RestartOutcome::Restarted
        );

        let en = Locale::En;
        let done = render_restart(&applied(&[], true), &RestartOutcome::Restarted, en);
        assert!(done.starts_with("senated restarted onto v0.38.0; hosted sessions kept running."));
        assert!(done.contains("the new one waits at /Applications/.Senate-0.38.0-x.app"));
        let draining = render_restart(
            &applied(&["2 order runs in flight", "a Speaker turn"], false),
            &RestartOutcome::Draining,
            en,
        );
        assert!(
            draining.contains("restarts onto it once idle"),
            "{draining}"
        );
        assert!(
            draining.contains("Waiting on:\n  - 2 order runs in flight\n  - a Speaker turn\n"),
            "{draining}"
        );
        let quiet = render_restart(&applied(&[], false), &RestartOutcome::Draining, en);
        assert!(
            quiet.contains("senate update --status shows where it stands"),
            "{quiet}"
        );
        let failed = render_restart(
            &applied(&[], false),
            &RestartOutcome::Failed("checksum mismatch".into()),
            en,
        );
        assert!(failed.contains("failed: checksum mismatch"), "{failed}");
        let zh = render_restart(
            &applied(&["x"], false),
            &RestartOutcome::Draining,
            Locale::Zh,
        );
        assert!(zh.contains("正在等待") && zh.contains("空闲"), "{zh}");

        let json = serde_json::to_value(RestartReport {
            route: "daemon",
            status: RestartOutcome::Draining.name(),
            version: "0.38.0",
            running: Some("0.37.2"),
            apply: Some(&applied(&["a Speaker turn"], false)),
            installed: Vec::new(),
            service_warning: None,
        })
        .unwrap();
        assert_eq!(json["status"], "draining");
        assert_eq!(json["apply"]["notes"][0], "a Speaker turn");
        assert_eq!(json["apply"]["phase"]["phase"], "swapped");
        assert!(json.get("installed").is_none());
    }

    #[test]
    fn an_older_or_unready_daemon_is_told_apart_from_a_refusal() {
        let remote =
            |message: &str| ClientError::Remote(ipc::IpcError::new("bad_request", message));
        let old = remote("unknown variant `update_apply`, expected one of `ping`");
        assert!(unsupported(&old, "update_apply"));
        assert!(!unsupported(&old, "update_status"));
        let wave1 = remote(
            "this senated cannot apply updates yet; run `senate update` from your own terminal",
        );
        assert!(unsupported(&wave1, "update_apply"));
        assert!(!unsupported(
            &remote("Touch ID was cancelled"),
            "update_apply"
        ));
        let gone = ClientError::Connect {
            path: "/tmp/s.sock".into(),
            source: std::io::Error::from(std::io::ErrorKind::NotFound),
        };
        assert!(offline(&gone) && !unsupported(&gone, "update_apply"));
        assert!(!offline(&ClientError::Timeout));
        let said = daemon_needed(gone, "update_status", Locale::En).to_string();
        assert!(said.contains("senated is not running"), "{said}");
        let said = daemon_needed(old, "update_apply", Locale::En).to_string();
        assert!(said.contains("older than this senate"), "{said}");
    }

    // -- Fleet ---------------------------------------------------------------

    fn node(name: &str, version: &str, online: bool, capable: bool) -> MachineInfo {
        MachineInfo {
            name: name.to_owned(),
            is_local: false,
            online,
            os: "macos".to_owned(),
            arch: "aarch64".to_owned(),
            version: version.to_owned(),
            connected_at: None,
            last_seen: None,
            profiles: Vec::new(),
            trusted_repos: Vec::new(),
            session_count: 0,
            hardware: None,
            update_capable: capable,
            update_available: None,
            update_phase: None,
        }
    }

    fn fleet() -> MachinesReply {
        let mut studio = node("studio", "0.37.2", true, true);
        studio.is_local = true;
        MachinesReply {
            local: "studio".into(),
            machines: vec![
                studio,
                node("mini", "0.38.0", true, true),
                node("laptop", "0.38.1", true, false),
                node("old-mac", "0.36.0", true, false),
                node("away", "0.37.0", false, true),
            ],
        }
    }

    #[test]
    fn each_node_gets_an_outcome_from_before_and_after() {
        let v = "0.38.1";
        let mini = node("mini", "0.38.0", true, true);
        // Behind, capable, online: asked.
        assert!(eligible(&mini, v));
        let mut swapped = mini.clone();
        swapped.update_phase = Some("swapped".into());
        assert_eq!(
            classify(&mini, Some(&swapped), v, true),
            NodeOutcome::Updating {
                phase: Some("swapped".into())
            }
        );
        let mut done = mini.clone();
        done.version = v.into();
        assert_eq!(classify(&mini, Some(&done), v, true), NodeOutcome::Updated);
        let mut failed = mini.clone();
        failed.update_phase = Some("failed".into());
        assert_eq!(classify(&mini, Some(&failed), v, true), NodeOutcome::Failed);
        // Asked, then its tunnel dropped while it restarts.
        let mut restarting = mini.clone();
        restarting.online = false;
        assert_eq!(
            classify(&mini, Some(&restarting), v, true),
            NodeOutcome::Updating { phase: None }
        );
        assert_eq!(classify(&mini, None, v, false), NodeOutcome::NotAsked);
        // Not asked, and why.
        let laptop = node("laptop", v, true, false);
        assert!(!eligible(&laptop, v));
        assert_eq!(classify(&laptop, None, v, false), NodeOutcome::UpToDate);
        let refusing = node("laptop", "0.38.0", true, false);
        assert_eq!(classify(&refusing, None, v, false), NodeOutcome::NotOptedIn);
        let old = node("old-mac", "0.36.0", true, false);
        assert_eq!(classify(&old, None, v, false), NodeOutcome::TooOld);
        let away = node("away", "0.37.0", false, true);
        assert!(!eligible(&away, v));
        assert_eq!(classify(&away, None, v, false), NodeOutcome::Offline);
    }

    #[test]
    fn the_fleet_table_and_plan_say_what_happens_to_each_machine() {
        let v = "0.38.1";
        let reply = fleet();
        let nodes = pick_nodes(&reply, true, &[], Locale::En).unwrap();
        assert_eq!(
            nodes.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(),
            ["mini", "laptop", "old-mac", "away"]
        );
        let plan = render_fleet_plan("studio", "0.37.2", true, &nodes, v, Locale::En);
        for want in [
            "Update to v0.38.1:",
            "1. studio (control plane): 0.37.2 -> 0.38.1, restarts once idle",
            "2. mini: asked once the control plane runs 0.38.1",
            "Not asked:",
            "laptop (0.38.1): up to date",
            "old-mac (0.36.0): predates remote update: update it by hand there once",
            "away (0.37.0): offline: not asked",
        ] {
            assert!(plan.contains(want), "{want:?} in\n{plan}");
        }
        let plan = render_fleet_plan("studio", "0.38.1", false, &nodes, v, Locale::En);
        assert!(plan.contains("1. mini: each restarts once idle"), "{plan}");
        assert!(!plan.contains("control plane"), "{plan}");

        let mut refusing = node("laptop", "0.38.0", true, false);
        refusing.update_available = Some(v.into());
        let rows = vec![
            NodeRow {
                name: "mini".into(),
                version: v.into(),
                outcome: NodeOutcome::Updated,
            },
            NodeRow {
                name: "laptop".into(),
                version: "0.38.0".into(),
                outcome: classify(&refusing, None, v, false),
            },
            NodeRow {
                name: "old-mac".into(),
                version: "0.36.0".into(),
                outcome: NodeOutcome::TooOld,
            },
            NodeRow {
                name: "busy".into(),
                version: "0.38.0".into(),
                outcome: NodeOutcome::Updating {
                    phase: Some("swapped".into()),
                },
            },
            NodeRow {
                name: "away".into(),
                version: String::new(),
                outcome: NodeOutcome::Offline,
            },
        ];
        let table = render_fleet(&rows, v, Locale::En);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(
            lines[0].split_whitespace().collect::<Vec<_>>(),
            ["NAME", "VERSION", "OUTCOME"]
        );
        let outcome = |line: &str| line[lines[0].find("OUTCOME").unwrap()..].to_owned();
        assert_eq!(outcome(lines[1]), "updated to v0.38.1");
        assert_eq!(
            outcome(lines[2]),
            "refused: [update] remote = true is not confirmed there"
        );
        assert_eq!(
            outcome(lines[3]),
            "predates remote update: update it by hand there once"
        );
        assert_eq!(outcome(lines[4]), "installed; restarts once idle");
        assert_eq!(outcome(lines[5]), "offline: not asked");
        assert!(lines[5].starts_with("away     -"), "{table}");
        assert!(
            table.lines().all(|line| line.chars().count() <= 80),
            "{table}"
        );
        let zh = render_fleet(&rows, v, Locale::Zh);
        assert!(
            zh.contains("已更新到 v0.38.1") && zh.contains("remote = true"),
            "{zh}"
        );

        let json = serde_json::to_value(FleetReport {
            status: "done",
            version: v,
            control_plane: ControlPlaneRow {
                name: "studio",
                from: "0.37.2",
                running: v,
            },
            machines: &rows,
            notes: Vec::new(),
        })
        .unwrap();
        assert_eq!(json["machines"][0]["outcome"], "updated");
        assert_eq!(json["machines"][1]["outcome"], "not_opted_in");
        assert_eq!(json["machines"][2]["outcome"], "too_old");
        assert_eq!(json["machines"][3]["phase"], "swapped");
        assert_eq!(json["control_plane"]["from"], "0.37.2");
        assert!(json.get("notes").is_none());
    }

    #[test]
    fn only_the_control_plane_updates_its_nodes_by_name() {
        let reply = fleet();
        ensure_control_plane(&reply, Locale::En).unwrap();
        let named = pick_nodes(
            &reply,
            false,
            &["mini".into(), "away".into(), "mini".into()],
            Locale::En,
        )
        .unwrap();
        assert_eq!(
            named.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(),
            ["mini", "away"]
        );
        let unknown = pick_nodes(&reply, false, &["nope".into()], Locale::En).unwrap_err();
        assert!(
            unknown.to_string().contains("No machine is named nope"),
            "{unknown}"
        );
        let itself = pick_nodes(&reply, false, &["studio".into()], Locale::En).unwrap_err();
        assert!(
            itself.to_string().contains("control plane itself"),
            "{itself}"
        );

        let mut on_a_node = fleet();
        on_a_node.local = "mini".into();
        let refused = ensure_control_plane(&on_a_node, Locale::En).unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("This machine (mini) is a compute node of studio"),
            "{refused}"
        );
    }

    #[test]
    fn format_progress_renders_bar_percent_sizes_and_speed() {
        let half = format_progress(
            DownloadProgress {
                downloaded: 10 * 1024 * 1024,
                total: Some(20 * 1024 * 1024),
            },
            Duration::from_secs(2),
        );
        assert!(half.contains(" 50%"), "{half}");
        assert!(half.contains("10.0 MB / 20.0 MB"), "{half}");
        assert!(half.contains("5.0 MB/s"), "{half}");
        assert!(half.contains('█') && half.contains('░'), "{half}");

        let done = format_progress(
            DownloadProgress {
                downloaded: 20 * 1024 * 1024,
                total: Some(20 * 1024 * 1024),
            },
            Duration::from_secs(2),
        );
        assert!(done.contains("100%"), "{done}");
        assert!(!done.contains('░'), "{done}");

        let unknown = format_progress(
            DownloadProgress {
                downloaded: 512 * 1024,
                total: None,
            },
            Duration::from_secs(1),
        );
        assert_eq!(unknown, "512.0 KB  512.0 KB/s");
    }
}
