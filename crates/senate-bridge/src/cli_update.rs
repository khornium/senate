//! `senate update`: check for a newer Senate release and install it where
//! this `senate` is. The work is [`crate::update`]'s; this is the command:
//! its flags, what it prints, and the one question it asks. When the
//! installed service runs its own copies in `<home>/bin`, those are updated
//! too, so restarting the service runs the new `senated`. A `senate` Cargo
//! installed (or `--cargo`) is updated with `cargo install`, the version
//! read from the crates.io sparse index: no GitHub involved.

use std::io::{IsTerminal as _, Write as _};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::Args;
use senate_core::Locale;
use serde::Serialize;

use crate::update::{self, DownloadProgress, Plan, Progress, Source, Target, Want};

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
}

pub(super) fn run(args: Update, locale: Locale) -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("locating this binary")?;
    // Senate.app's own binaries (a link to them included) are updated by
    // updating the app.
    let home = super::Paths::from_env()
        .ok()
        .map(|paths| paths.home().to_path_buf());
    if update::app_managed(&exe.canonicalize().unwrap_or(exe.clone()), home.as_deref()) {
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
        })
    };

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
        return Ok(());
    }
    if args.dry_run {
        if args.json {
            return report("dry_run", Vec::new(), None);
        }
        print!("{}", render_dry_run(&plan, locale));
        return Ok(());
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
    if !args.yes {
        anyhow::ensure!(
            !args.json && super::on_a_terminal(),
            "{}",
            locale.pick(
                "没有终端可以确认；加上 --yes 直接安装。",
                "There is no terminal to confirm on; add --yes to install."
            )
        );
        print!("{}", confirm_question(&plan, locale));
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!("{}", locale.pick("没有更新。", "Nothing updated."));
            return Ok(());
        }
    }

    super::require_host_operator()?;
    if let Some(dir) = exe.parent() {
        update::remove_aside(dir, target);
    }
    let mut installed = if plan.cargo.is_some() {
        if !args.json {
            eprintln!(
                "senate update: {}",
                plan.cargo
                    .as_ref()
                    .map(|cargo| cargo.command.join(" "))
                    .unwrap_or_default()
            );
        }
        update::install_cargo(&plan, target, locale)?
    } else {
        let mut reporter = DownloadReporter::new(!args.json && std::io::stderr().is_terminal());
        let result = rt.block_on(update::install_with_progress(
            &plan,
            target,
            locale,
            &mut |event| reporter.handle(event),
        ));
        reporter.finish_line();
        result?
    };
    let service = update::sync_service_copies(&plan, target, &installed);
    installed.extend_from_slice(service.paths());
    let warning = [
        service.warning(locale),
        update::refresh_service_pin(&service, locale),
    ]
    .into_iter()
    .flatten()
    .reduce(|a, b| format!("{a}\n{b}"));
    if args.json {
        return report("installed", installed, warning);
    }
    if let Some(warning) = &warning {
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
        update::next_steps(&plan, service_installed, &service, app_installed, locale)
    );
    Ok(())
}

/// The question asked before installing, naming every directory written.
fn confirm_question(plan: &Plan, locale: Locale) -> String {
    let also = plan.service_dir.as_ref().map(|dir| {
        locale.pick(
            format!("（并更新服务在 {} 中的副本）", dir.display()),
            format!(" (and the service's copies in {})", dir.display()),
        )
    });
    let also = also.unwrap_or_default();
    locale.pick(
        format!(
            "把 senate 和 senated 从 v{} 更新到 {}，安装到 {}{also}？[y/N] ",
            plan.current_version,
            plan.tag,
            plan.install_dir.display()
        ),
        format!(
            "Update senate and senated from v{} to {} in {}{also}? [y/N] ",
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
        })
        .unwrap();
        assert_eq!(warned["service_warning"], "warning");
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
