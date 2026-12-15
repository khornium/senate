#[cfg(windows)]
use std::io::IsTerminal as _;
use std::io::{self, Write as _};
use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, ensure};
use clap::Subcommand;
use clap_complete::engine::CompletionCandidate;

use crate::BridgeConfig;
use crate::host::{self, view::Session};
use crate::ipc::Request;
use crate::paths::Paths;
use crate::remote::{self, CandidateDetails, Client, Control, Device, Row, Scopes};
use senate_core::{Locale, Name, SenatorName};

#[derive(Subcommand)]
pub(super) enum Command {
    /// Show how to install the separately built administrator helper.
    InstallHelper {
        /// Path to the helper artifact from the trusted build or release.
        artifact: PathBuf,
    },
    /// Show remote listener, authority store, and paired machine status.
    Status,
    /// Prepare the exact host key and address for administrator approval.
    Enable {
        /// Exact IP address and port to authorize on the target.
        #[arg(long)]
        listen: SocketAddr,
    },
    /// Complete a pending enrollment request against the Windows user-owned store.
    Enroll {
        /// Authorization request payload printed by `pair`.
        request: String,
    },
    /// Print or execute the administrator command to disable the listener and its grants.
    Disable,
    /// Create an expiring offer and prepare the administrator enrollment command.
    Pair {
        /// Give the device its own interactive attach grant.
        #[arg(long)]
        attach: bool,
        /// Only grant metadata listing, with no terminal streams.
        #[arg(long, conflicts_with_all = ["attach", "ios"])]
        list_only: bool,
        /// Let the Senate app on the device read what the app shows.
        #[arg(long)]
        app_read: bool,
        /// Let the Senate app on the device write as you: replies, notes,
        /// session lifecycle. Implies --app-read.
        #[arg(long)]
        app_control: bool,
        /// Let the Senate app on the device make Speaker-level decisions,
        /// each after Face ID or Touch ID there. Implies --app-control.
        #[arg(long)]
        app_speaker: bool,
        /// The Senate iPhone or iPad app: watch, attach, --app-read and
        /// --app-control. Add --app-speaker for Speaker-level decisions.
        #[arg(long)]
        ios: bool,
        /// A compute node (`senated --node`): the device may hold the
        /// persistent node tunnel to this machine, report its sessions, and
        /// open the reverse streams this machine asks of it. Combine with
        /// `--expires never` for a long-lived machine grant.
        #[arg(long)]
        node: bool,
        /// Also show the pairing code as a QR code for the device's camera.
        #[arg(long)]
        qr: bool,
        /// Maximum grant lifetime in seconds from the start of enrollment
        /// (at most 30 days, the default).
        #[arg(long, default_value_t = 30 * 86400)]
        valid_secs: u64,
        /// `never` (or `permanent`): a long-lived machine grant that does
        /// not expire and lasts until `senate setup remote revoke`.
        #[arg(long, value_name = "never", value_parser = parse_never, conflicts_with = "valid_secs")]
        expires: Option<Never>,
    },
    /// Connect this machine to an offer. Read the pairing code from stdin.
    Connect {
        /// Local name for the remote machine.
        machine: Name,
        /// This device's label on the target machine.
        #[arg(long)]
        device: Name,
    },
    /// List the device grants on this machine.
    #[command(visible_alias = "list")]
    Devices,
    /// Print or execute the administrator command to revoke a device and end its streams.
    Revoke {
        /// Device ID from the local device list.
        device: String,
    },
}

/// `--expires never`: the grant has no end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Never;

fn parse_never(value: &str) -> Result<Never, String> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("never") || value.eq_ignore_ascii_case("permanent") {
        Ok(Never)
    } else {
        Err("expected `never` (or `permanent`); use --valid-secs for an expiring grant".into())
    }
}

/// A device grant's end for `devices`: `permanent`, or its UTC time.
fn expiry_column(device: &Device, locale: Locale) -> anyhow::Result<String> {
    match device.expires {
        None => Ok(locale.pick("permanent（永久）", "permanent").into()),
        Some(expires) => Ok(chrono::DateTime::from_timestamp(expires, 0)
            .context("invalid expiry")?
            .to_string()),
    }
}

/// How long a candidate's grant lasts, for the pairing prompt.
fn validity_text(valid_secs: Option<u64>, locale: Locale) -> String {
    match valid_secs {
        None => locale
            .pick("永久（直到撤销）", "permanent (until revoked)")
            .into(),
        Some(secs) => locale.pick(format!("{secs} 秒"), format!("{secs}s")),
    }
}

pub(super) fn complete_machines() -> Vec<CompletionCandidate> {
    Paths::from_env().map_or_else(
        |_| Vec::new(),
        |paths| {
            remote::names(&paths)
                .into_iter()
                .map(|name| CompletionCandidate::new(name.to_string()))
                .collect()
        },
    )
}

fn read() -> anyhow::Result<String> {
    let mut value = String::new();
    io::stdin().read_line(&mut value)?;
    ensure!(!value.trim().is_empty(), "no code entered");
    Ok(value.trim().to_owned())
}

fn local<T: serde::de::DeserializeOwned>(
    rt: &tokio::runtime::Runtime,
    paths: &Paths,
    command: Control,
) -> anyhow::Result<T> {
    rt.block_on(super::daemon_call(
        paths,
        &Request::RemoteControl { command },
    ))
}

pub(super) fn run(command: Command) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let rt = super::runtime(false)?;
    // The connecting client needs no local host service. Its process tree
    // is checked here, and the target authorizes the proposed device.
    if matches!(command, Command::Connect { .. }) {
        rt.block_on(crate::daemon::approval_guard::check_host_process_tree(
            locale,
        ))?;
    }
    // Changes to this host's listener and authority store use its guard.
    if matches!(command, Command::Enable { .. })
        || (cfg!(windows)
            && matches!(
                command,
                Command::Enroll { .. }
                    | Command::Disable
                    | Command::Pair { .. }
                    | Command::Revoke { .. }
            ))
    {
        super::require_host_operator()?;
    }
    match command {
        Command::InstallHelper { artifact } => {
            if cfg!(windows) {
                anyhow::bail!(
                    "{}",
                    locale.pick(
                        format!(
                            "Windows 在 {} 下使用用户自有的远程授权存储；无需安装管理员助手。",
                            remote::authority::store_dir(&paths).display()
                        ),
                        format!(
                            "Windows uses a user-owned remote authority store under {}; no administrator helper is needed.",
                            remote::authority::store_dir(&paths).display()
                        ),
                    )
                );
            }
            use sha2::{Digest, Sha256};
            remote::authority::check_install_location()?;
            ensure!(
                artifact.symlink_metadata()?.is_file(),
                "helper source must be a regular file, not a symlink"
            );
            let artifact = artifact.canonicalize()?;
            let source = artifact.to_str().context("helper path must be UTF-8")?;
            ensure!(
                !source.chars().any(remote::authority::unsafe_display),
                "helper path contains unsafe display characters"
            );
            let digest = hex::encode(Sha256::digest(std::fs::read(&artifact)?));
            println!(
                "{}",
                locale.pick(
                    format!("源文件 SHA-256：{digest}。请与受信任发布渠道的校验和核对。"),
                    format!(
                        "Source SHA-256 {digest}. Use the checksum from a trusted release channel as your reference."
                    ),
                )
            );
            println!(
                "{}",
                locale.pick(
                    "请在目标机器的本地终端中运行以下命令：",
                    "Run these commands in your native target terminal:",
                )
            );
            if cfg!(target_os = "macos") {
                println!(
                    "sudo -k /usr/bin/stat -f '%N %Su %Sp' / /usr /usr/local /usr/local/libexec"
                );
            } else {
                println!(
                    "sudo -k /usr/bin/stat -c '%n %U %A' / /usr /usr/local /usr/local/libexec"
                );
            }
            println!(
                "{}",
                locale.pick(
                    "请确认以上每个已存在的目录均归 root 所有，且没有同组或其他用户写权限。",
                    "Check that every existing directory is root-owned and has no group or other write access.",
                )
            );
            println!(
                "sudo -k /usr/bin/install -d -o root -m 0755 /usr/local/libexec {}",
                remote::authority::SYSTEM_DIR
            );
            println!(
                r#"stage=$(sudo -k /usr/bin/mktemp -d /usr/local/libexec/.senate-remote-admin.XXXXXXXX)"#
            );
            println!(
                r#"sudo -k /usr/bin/install -m 0700 /dev/null "${{stage:?create the root staging directory first}}/senate-remote-admin""#
            );
            // The shell opens the source as the ordinary user, before sudo.
            // Root never resolves any pathname from the download directory.
            println!(
                r#"test ! -L '{0}' && sudo -k /bin/sh -c 'exec /bin/cat > "$1"' sh "${{stage:?create the root staging directory first}}/senate-remote-admin" < '{0}'"#,
                source.replace('\'', "'\"'\"'")
            );
            println!(
                r#"sudo -k /usr/bin/shasum -a 256 "${{stage:?create the root staging directory first}}/senate-remote-admin""#
            );
            if cfg!(target_os = "macos")
                && let Some(team) = option_env!("SENATE_REMOTE_ADMIN_TEAM_ID")
            {
                ensure!(
                    team.len() == 10
                        && team
                            .bytes()
                            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit()),
                    "invalid helper signing team"
                );
                println!(
                    r#"sudo -k /usr/bin/codesign --verify --strict -R '=anchor apple generic and identifier "dev.senate.remote-admin" and certificate leaf[subject.OU] = "{team}"' "${{stage:?create the root staging directory first}}/senate-remote-admin""#
                );
            }
            println!(
                "{}",
                locale.pick(
                    "如果暂存文件的 SHA-256 与独立获取的参考值不一致，请在此停止。",
                    "Stop here unless the staged SHA-256 matches the independently obtained reference.",
                )
            );
            println!(
                r#"sudo -k /usr/bin/install -m 0440 /dev/null "${{stage:?create the root staging directory first}}/sudoers""#
            );
            println!(
                r#"printf '%s\n' '{}' | sudo -k /bin/sh -c 'exec /bin/cat > "$1"' sh "${{stage:?create the root staging directory first}}/sudoers""#,
                remote::authority::SUDOERS_RULE
            );
            println!(
                r#"sudo -k /usr/sbin/visudo -cf "${{stage:?create the root staging directory first}}/sudoers" && sudo -k /bin/mv -f "$stage/sudoers" {}"#,
                remote::authority::SUDOERS_PATH
            );
            println!("sudo -k /usr/sbin/visudo -c");
            println!(
                "{}",
                locale.pick(
                    "在启用助手前，请确认解析出的配置包含 /etc/sudoers.d/99-senate-remote-admin。",
                    "Verify the parsed configuration lists /etc/sudoers.d/99-senate-remote-admin before activating the helper.",
                )
            );
            println!(
                r#"sudo -k /bin/mv -f "${{stage:?create the root staging directory first}}/senate-remote-admin" {}"#,
                remote::authority::HELPER
            );
            println!("sudo -k /bin/chmod 0755 {}", remote::authority::HELPER);
            println!(r#"sudo -k /bin/rmdir "${{stage:?create the root staging directory first}}""#);
        }
        Command::Status => {
            for line in status_lines_in(&paths, cfg!(windows), locale) {
                println!("{line}");
            }
        }
        Command::Enable { listen } => {
            let request: String = local(&rt, &paths, Control::PrepareEnable { listen })?;
            #[cfg(windows)]
            {
                validate_admin_argument(Some(&request))?;
                remote::authorize_user(&paths, &["enable".into(), request])?;
                println!(
                    "{}",
                    locale.pick(
                        format!(
                            "请在 {} 中设置 [remote] experimental = true 并重启守护进程。",
                            paths.config().display()
                        ),
                        format!(
                            "Set [remote] experimental = true in {} and restart the daemon.",
                            paths.config().display()
                        ),
                    )
                );
            }
            #[cfg(not(windows))]
            {
                print_admin("enable", Some(&request))?;
                println!(
                    "{}",
                    locale.pick(
                        "授权完成后，请设置 [remote] experimental = true 并重启守护进程。",
                        "Set [remote] experimental = true and restart the daemon after authorization.",
                    )
                );
            }
        }
        Command::Enroll { request } => {
            validate_admin_argument(Some(&request))?;
            #[cfg(windows)]
            {
                remote::authorize_user(&paths, &["enroll".into(), request])?;
            }
            #[cfg(not(windows))]
            {
                print_admin("enroll", Some(&request))?;
            }
        }
        Command::Disable => {
            #[cfg(windows)]
            {
                remote::authorize_user(&paths, &["disable".into()])?;
            }
            #[cfg(not(windows))]
            {
                print_admin("disable", None)?;
            }
        }
        Command::Pair {
            attach,
            list_only,
            app_read,
            app_control,
            app_speaker,
            ios,
            node,
            qr,
            valid_secs,
            expires,
        } => {
            let valid_secs = expires.is_none().then_some(valid_secs);
            let app_control = app_control || app_speaker || ios;
            let code: String = local(
                &rt,
                &paths,
                Control::Pair {
                    scopes: Scopes {
                        watch: !list_only,
                        attach: attach || ios,
                        app_read: app_read || app_control,
                        app_control,
                        app_speaker,
                        node,
                    },
                    valid_secs,
                },
            )?;
            println!(
                "{}\n{code}",
                locale.pick(
                    "配对码（两分钟内有效）：",
                    "Pairing code, valid for two minutes:"
                )
            );
            if qr {
                println!("{}", qr_code(&format!("{}{code}", remote::PAIRING_LINK))?);
                println!(
                    "{}",
                    locale.pick(
                        "用设备相机扫描二维码，或在 Senate 应用中粘贴配对码。",
                        "Scan it with the device's camera, or paste the code in the Senate app.",
                    )
                );
            }
            let candidate = rt.block_on(async {
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
                loop {
                    let pending: Option<CandidateDetails> = super::daemon_call(
                        &paths,
                        &Request::RemoteControl {
                            command: Control::Candidate,
                        },
                    )
                    .await?;
                    if let Some(candidate) = pending {
                        break Ok::<_, anyhow::Error>(candidate);
                    }
                    ensure!(
                        tokio::time::Instant::now() < deadline,
                        "{}",
                        locale.pick("配对已过期", "pairing expired")
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
            })?;
            println!(
                "{}",
                locale.pick(
                    format!(
                        "候选设备 {} · 密钥 {} · {} · 有效期 {}",
                        candidate.name,
                        candidate.key_prefix,
                        candidate.scopes.describe(),
                        validity_text(candidate.valid_secs, locale)
                    ),
                    format!(
                        "Candidate {} · key {} · {} · valid {}",
                        candidate.name,
                        candidate.key_prefix,
                        candidate.scopes.describe(),
                        validity_text(candidate.valid_secs, locale)
                    ),
                )
            );
            let request: String = local(&rt, &paths, Control::PrepareEnroll)?;
            #[cfg(windows)]
            {
                validate_admin_argument(Some(&request))?;
                if io::stdin().is_terminal() && io::stdout().is_terminal() {
                    remote::authorize_user(&paths, &["enroll".into(), request])?;
                } else {
                    println!("senate setup remote enroll {request}");
                }
            }
            #[cfg(not(windows))]
            {
                print_admin("enroll", Some(&request))?;
            }
        }
        Command::Connect { machine, device } => {
            print!(
                "{}",
                locale.pick(
                    "请粘贴目标机器的配对码：",
                    "Paste the target's pairing code: "
                )
            );
            io::stdout().flush()?;
            let code = read()?;
            let id = rt.block_on(Client::pair(&paths, &machine, device, &code))?;
            println!(
                "{}",
                locale.pick(
                    format!("已将 {machine} 配对为 {}", id.name),
                    format!("Paired {machine} as {}", id.name),
                )
            );
        }
        Command::Devices => {
            let devices: Vec<Device> = local(&rt, &paths, Control::Devices)?;
            for device in devices {
                let mut scopes = vec!["list"];
                if device.scopes.watch {
                    scopes.push("watch");
                }
                if device.scopes.attach {
                    scopes.push("attach");
                }
                if device.scopes.app_read {
                    scopes.push("app_read");
                }
                if device.scopes.app_control {
                    scopes.push("app_control");
                }
                if device.scopes.app_speaker {
                    scopes.push("app_speaker");
                }
                if device.scopes.node {
                    scopes.push("node");
                }
                let expiry = expiry_column(&device, locale)?;
                println!(
                    "{}  {}  {}  {}",
                    device.name,
                    device.id,
                    scopes.join(","),
                    expiry
                );
            }
        }
        Command::Revoke { device } => {
            ensure!(
                remote::authority::pin(&device),
                "expected the full device SPKI"
            );
            #[cfg(windows)]
            {
                remote::authorize_user(&paths, &["revoke".into(), device])?;
            }
            #[cfg(not(windows))]
            {
                print_admin("revoke", Some(&device))?;
            }
        }
    }
    Ok(())
}

/// `text` as a QR code drawn with half blocks: two modules a character
/// row, dark on the terminal's light, with the quiet zone a scanner needs.
fn qr_code(text: &str) -> anyhow::Result<String> {
    let code = qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::L)
        .context("the pairing code is too long for a QR code")?;
    let width = code.width();
    let quiet = 2;
    let dark = |x: isize, y: isize| {
        x >= 0
            && y >= 0
            && (x as usize) < width
            && (y as usize) < width
            && code[(x as usize, y as usize)] == qrcode::Color::Dark
    };
    let mut out = String::new();
    let span = width as isize + quiet;
    let mut y = -quiet;
    while y < span {
        for x in -quiet..span {
            out.push(match (dark(x, y), dark(x, y + 1)) {
                (false, false) => '\u{2588}',
                (true, false) => '\u{2584}',
                (false, true) => '\u{2580}',
                (true, true) => ' ',
            });
        }
        out.push('\n');
        y += 2;
    }
    out.pop();
    Ok(out)
}

#[cfg(test)]
fn status_lines(paths: &Paths, is_windows: bool) -> Vec<String> {
    status_lines_in(paths, is_windows, Locale::En)
}

fn status_lines_in(paths: &Paths, is_windows: bool, locale: Locale) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(
        remote::experimental_notice(paths)
            .unwrap_or_else(|| {
                locale.pick("尚未配置远程访问。", "Remote access is not configured.")
            })
            .to_owned(),
    );
    if is_windows {
        let store_dir = remote::authority::store_dir(paths);
        lines.push(locale.pick(
            format!(
                "授权存储：{}（用户自有，仅所有者 SID DACL）",
                store_dir.display()
            ),
            format!(
                "Authority store: {} (user-owned, OwnerOnly SID DACL)",
                store_dir.display()
            ),
        ));
        lines.push(locale.pick(
            format!(
                "warn: Windows 上的 remote.authority 使用 {} 下的用户自有存储（仅所有者 SID DACL；弱于 Unix 下 root 所有的 /etc/senate）。",
                store_dir.display()
            ),
            format!(
                "warn: remote.authority on Windows uses an advisory user-owned store at {} (OwnerOnly SID DACL; weaker than Unix root-owned /etc/senate).",
                store_dir.display()
            ),
        ));
    } else {
        lines.push(locale.pick(
            format!("授权存储：{}（root 所有）", remote::authority::SYSTEM_DIR),
            format!(
                "Authority store: {} (root-owned)",
                remote::authority::SYSTEM_DIR
            ),
        ));
    }
    for check in remote::authority::installation_checks(paths) {
        let level = match check.status {
            crate::doctor::Status::Info => "info",
            crate::doctor::Status::Ok => "ok",
            crate::doctor::Status::Warn => "warn",
            crate::doctor::Status::Fail => "fail",
        };
        lines.push(format!("  [{level}] {}: {}", check.id, check.found));
    }
    match remote::authority_for(paths).and_then(|store| store.read()) {
        Ok(profile) => {
            if let Some(policy) = &profile.policy {
                let prefix: String = policy.listener.host_pin.chars().take(16).collect();
                lines.push(locale.pick(
                    format!(
                        "监听策略：{}（主机 SPKI {prefix}，代次 {}，已注册 {} 台设备）",
                        policy.listener.at,
                        profile.generation,
                        profile.devices.len()
                    ),
                    format!(
                        "Listener policy: {} (host SPKI {prefix}, generation {}, {} enrolled device(s))",
                        policy.listener.at,
                        profile.generation,
                        profile.devices.len()
                    ),
                ));
            } else {
                lines.push(locale.pick(
                    format!("监听策略：已停用（代次 {}）", profile.generation),
                    format!(
                        "Listener policy: disabled (generation {})",
                        profile.generation
                    ),
                ));
            }
        }
        Err(error) => {
            lines.push(locale.pick(
                format!("监听策略：无法读取（{error:#}）"),
                format!("Listener policy: unreadable ({error:#})"),
            ));
        }
    }
    if let Some(line) = remote::authority::latest_history(paths) {
        lines.push(line);
    }
    let mut paired = remote::names(paths);
    paired.sort();
    if paired.is_empty() {
        lines.push(
            locale
                .pick("已配对机器：无", "Paired machines: none")
                .to_owned(),
        );
    } else {
        let names: Vec<String> = paired.into_iter().map(|n| n.to_string()).collect();
        lines.push(locale.pick(
            format!("已配对机器：{}", names.join(", ")),
            format!("Paired machines: {}", names.join(", ")),
        ));
    }
    lines
}
fn validate_admin_argument(argument: Option<&str>) -> anyhow::Result<()> {
    if let Some(argument) = argument {
        ensure!(
            !argument.is_empty()
                && argument.len() <= remote::authority::REQUEST_LIMIT
                && argument
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
            "invalid administrator request argument"
        );
    }
    Ok(())
}

#[cfg(not(windows))]
fn print_admin(action: &str, argument: Option<&str>) -> anyhow::Result<()> {
    validate_admin_argument(argument)?;
    let helper = remote::authority::HELPER;
    print!("sudo -k {helper} {action}");
    if let Some(argument) = argument {
        print!(" {argument}");
    }
    println!();
    Ok(())
}

fn label(row: &Row, machine: &Name) -> String {
    crate::terminal::printable(&format!("{machine} · {} · {}", row.label, row.runtime))
        .chars()
        .filter(|ch| !remote::authority::unsafe_display(*ch))
        .collect()
}

fn state(row: &Row, locale: Locale) -> &'static str {
    if let Some(phase) = row.hibernation {
        phase.label(locale)
    } else if row.running && row.attached {
        locale.pick("已连接", "attached")
    } else if row.running {
        locale.pick("运行中", "running")
    } else if row.paused {
        locale.pick("已暂停", "paused")
    } else {
        locale.pick("已停止", "stopped")
    }
}

pub(super) async fn print_machine(paths: &Paths, machine: &Name, all: bool) -> anyhow::Result<()> {
    let locale = BridgeConfig::locale_at(&paths.config());
    println!("{machine}:");
    let client = Client::open(paths, machine)?;
    let rows = client
        .list()
        .await
        .with_context(|| format!("{machine} is unreachable"))?;
    for row in rows
        .iter()
        .filter(|row| all || row.running || row.paused || row.hibernation.is_some())
    {
        println!("  {}  {}", label(row, machine), state(row, locale));
    }
    Ok(())
}

pub(super) async fn print_all(paths: &Paths, all: bool) {
    let locale = BridgeConfig::locale_at(&paths.config());
    let mut names = remote::names(paths);
    names.sort();
    for machine in names {
        if let Err(error) = print_machine(paths, &machine, all).await {
            println!(
                "  {}",
                locale.pick(
                    format!("无法连接：{error:#}"),
                    format!("unreachable: {error:#}"),
                )
            );
        }
    }
}

/// This machine's client for paired machine `machine`: tried at `[node]
/// addresses` too when it is this compute node's control plane.
fn client(paths: &Paths, machine: &Name) -> anyhow::Result<Client> {
    let client = Client::open(paths, machine)?;
    Ok(
        match crate::config::NodeConfig::load(&paths.config())
            .ok()
            .flatten()
        {
            Some(node) if &node.hub == machine => client.with_fallbacks(node.addresses),
            _ => client,
        },
    )
}

/// Every paired machine's listing that answered, by machine name: its own
/// sessions and, each with its machine, its compute nodes'.
pub(super) async fn listings(paths: &Paths) -> Vec<(Name, Vec<Row>)> {
    let mut listings =
        futures::future::join_all(remote::names(paths).into_iter().map(|machine| async move {
            let rows = client(paths, &machine).ok()?.list().await.ok()?;
            Some((machine, rows))
        }))
        .await
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    listings.sort_by(|a, b| a.0.cmp(&b.0));
    listings
}

fn tile(row: Row) -> Session {
    use crate::host::view::State;
    use crate::ipc::AttentionTier;

    let chair = if row.chair { "♛ " } else { "" };
    let title = crate::terminal::printable(&format!("{chair}{} · {}", row.label, row.runtime))
        .chars()
        .filter(|ch| !remote::authority::unsafe_display(*ch))
        .collect();
    Session {
        title,
        attention_tier: row.attention_tier.unwrap_or_default(),
        attention_since: row.attention_since,
        chair: row.chair,
        key: row.session,
        committee: row.label.split_once("::").map_or("", |(c, _)| c).to_owned(),
        primary: row.primary,
        runtime: row.runtime,
        alias: row.label,
        tty: Default::default(),
        state: if let Some(phase) = row.hibernation {
            State::Sleep(phase)
        } else if row.paused {
            State::Paused
        } else if !row.running {
            State::Stopped
        } else if row.attention_tier == Some(AttentionTier::Working) {
            State::Working
        } else {
            State::Running
        },
        attached: row.attached,
        ..Default::default()
    }
}

pub(super) async fn watch(
    paths: &Paths,
    machine: Name,
    all: bool,
    committees: Vec<senate_core::CommitteeId>,
    preferred: Option<senate_core::CommitteeId>,
    verbose: bool,
) -> anyhow::Result<()> {
    let client = Client::open(paths, &machine)?;
    // Basic terminal pairings grant only list/watch. Richer app-read
    // pairings can use the same committee, office and approval projection.
    let rich = host::view::remote_request::<crate::ipc::Pong>(&client, &Request::Ping)
        .await
        .is_ok();
    host::view::watch_remote(
        paths,
        all,
        preferred,
        || {
            let committees = committees.clone();
            let client = client.clone();
            let machine = machine.clone();
            let config_path = paths.config();
            Box::pin(async move {
                if rich {
                    let (sessions, roles, approvals) = tokio::join!(
                        host::view::remote_request::<crate::ipc::SessionsReply>(
                            &client,
                            &Request::Sessions
                        ),
                        host::view::remote_request::<crate::ipc::DeskReply>(
                            &client,
                            &Request::Desk { set: None }
                        ),
                        host::view::remote_request::<crate::ipc::ApprovalsReply>(
                            &client,
                            &Request::Approvals
                        ),
                    );
                    let sessions = sessions?;
                    let private_committees = sessions.private_committees.clone();
                    let mut tiles = super::watch_tiles(
                        sessions.rows,
                        &roles.map(|r| r.secretaries).unwrap_or_default(),
                        approvals.ok().as_ref(),
                        &committees,
                        verbose,
                    );
                    super::cli_attach::filter_private_tiles(
                        &mut tiles,
                        &private_committees,
                        crate::config::hide_private_enabled(&config_path),
                    );
                    return Ok(tiles);
                }
                let rows = client
                    .watch_list()
                    .await
                    .with_context(|| format!("{machine} is unreachable"))?;
                Ok(rows
                    .into_iter()
                    .map(tile)
                    .filter(|s| {
                        committees.is_empty()
                            || committees.iter().any(|c| c.as_str() == s.committee)
                    })
                    .collect())
            })
        },
        client.clone(),
    )
    .await
}

pub(super) enum AttachSelector {
    Name(String),
    Role(Vec<SenatorName>),
}

pub(super) async fn attach(
    paths: &Paths,
    machine: &Name,
    selector: AttachSelector,
    read_only: bool,
) -> anyhow::Result<()> {
    let client = client(paths, machine)?;
    let rows = client
        .list()
        .await
        .with_context(|| format!("{machine} is unreachable"))?;
    let row = match selector {
        AttachSelector::Name(selector) => {
            let mut matches = rows.into_iter().filter(|row| {
                row.session == selector
                    || row.label == selector
                    || row.primary == selector
                    || row.alias.as_deref() == Some(selector.as_str())
            });
            let row = matches
                .next()
                .context("unknown hosted session on paired machine")?;
            ensure!(
                matches.next().is_none(),
                "ambiguous remote session, use its committee-qualified name"
            );
            row
        }
        AttachSelector::Role(candidates) => candidates
            .iter()
            .flat_map(|senator| {
                rows.iter()
                    .filter(move |row| row.primary == senator.as_str())
            })
            .min_by_key(|row| !row.running)
            .cloned()
            .with_context(|| format!("no session for that role on {machine}"))?,
    };
    ensure!(
        row.running,
        "remote session is not running; restore it on its host"
    );
    if read_only {
        return host::view::watch_remote_one(tile(row), client).await;
    }
    super::require_attach_terminal()?;
    eprintln!("Requesting writable remote attach (confirm on the target host if prompted).");
    use host::diagnostics::{AttemptId, Trace};
    let trace = Trace::new(paths, AttemptId::new(), "client");
    // A compute node's session, relayed by `machine`, is named by its own.
    let host = row
        .machine
        .as_deref()
        .and_then(|name| Name::new(name).ok())
        .unwrap_or_else(|| machine.clone());
    let title = label(&row, &host);
    host::attach_remote(&client, row.session, &title, trace).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pairing_link_fits_a_terminal_qr_code() -> anyhow::Result<()> {
        // A pairing code is about a kilobyte: a host certificate and a secret.
        let link = format!("{}{}", remote::PAIRING_LINK, "A".repeat(1100));
        let drawn = qr_code(&link)?;
        let rows: Vec<&str> = drawn.lines().collect();
        assert!(rows.len() < 50, "{} rows", rows.len());
        assert!(
            rows.iter()
                .all(|row| row.chars().count() == rows[0].chars().count())
        );
        Ok(())
    }

    #[test]
    fn administrator_argument_has_a_bounded_shell_safe_alphabet() -> anyhow::Result<()> {
        validate_admin_argument(None)?;
        validate_admin_argument(Some("Ab9_-"))?;
        for invalid in ["", "has space", "has\nnewline", "'", "a;b", "=padding"] {
            assert!(validate_admin_argument(Some(invalid)).is_err());
        }
        assert!(
            validate_admin_argument(Some(&"a".repeat(remote::authority::REQUEST_LIMIT + 1)))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn devices_and_candidates_show_permanent_grants() -> anyhow::Result<()> {
        let mut device = Device {
            id: "a".repeat(64),
            name: "mac-studio".into(),
            scopes: Scopes::default(),
            expires: None,
            deadline: 0,
        };
        assert_eq!(expiry_column(&device, Locale::En)?, "permanent");
        assert!(expiry_column(&device, Locale::Zh)?.contains("永久"));
        device.expires = Some(1_750_000_000);
        assert_eq!(
            expiry_column(&device, Locale::En)?,
            "2025-06-15 15:06:40 UTC"
        );
        assert_eq!(validity_text(Some(60), Locale::En), "60s");
        assert!(validity_text(None, Locale::En).starts_with("permanent"));
        Ok(())
    }

    #[test]
    fn remote_status_reports_explicit_advisory_warning_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let lines = status_lines(&paths, true);
        let joined = lines.join("\n");
        assert!(
            joined.contains("warn: remote.authority on Windows uses an advisory user-owned store")
                && joined.contains("OwnerOnly SID DACL"),
            "{joined}"
        );
    }

    #[test]
    fn remote_cli_parses_status_enroll_and_list_alias() {
        use clap::Parser as _;
        #[derive(clap::Parser)]
        struct Wrapper {
            #[command(subcommand)]
            cmd: Command,
        }
        assert!(matches!(
            Wrapper::try_parse_from(["remote", "status"]).unwrap().cmd,
            Command::Status
        ));
        assert!(matches!(
            Wrapper::try_parse_from(["remote", "list"]).unwrap().cmd,
            Command::Devices
        ));
        for never in ["never", "NEVER", "Permanent"] {
            assert!(matches!(
                Wrapper::try_parse_from(["remote", "pair", "--expires", never])
                    .unwrap()
                    .cmd,
                Command::Pair {
                    expires: Some(Never),
                    ..
                }
            ));
        }
        assert!(matches!(
            Wrapper::try_parse_from(["remote", "pair"]).unwrap().cmd,
            Command::Pair {
                expires: None,
                valid_secs: 2_592_000,
                ..
            }
        ));
        assert!(matches!(
            Wrapper::try_parse_from(["remote", "pair", "--node", "--expires", "never"])
                .unwrap()
                .cmd,
            Command::Pair {
                node: true,
                expires: Some(Never),
                ..
            }
        ));
        assert!(matches!(
            Wrapper::try_parse_from(["remote", "pair", "--node", "--list-only", "--app-read"])
                .unwrap()
                .cmd,
            Command::Pair {
                node: true,
                list_only: true,
                app_read: true,
                ..
            }
        ));
        assert!(matches!(
            Wrapper::try_parse_from(["remote", "pair"]).unwrap().cmd,
            Command::Pair { node: false, .. }
        ));
        assert!(Wrapper::try_parse_from(["remote", "pair", "--expires", "30d"]).is_err());
        assert!(
            Wrapper::try_parse_from(["remote", "pair", "--expires", "never", "--valid-secs", "60"])
                .is_err()
        );
        assert!(matches!(
            Wrapper::try_parse_from(["remote", "enroll", "REQ"])
                .unwrap()
                .cmd,
            Command::Enroll { .. }
        ));
    }
}
