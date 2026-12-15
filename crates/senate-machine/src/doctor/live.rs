//! The checks that ask: the daemon over its socket, the Senate this
//! machine's bridge serves, and the Senate above. [`gather`] asks;
//! [`live`] judges what came back.

use std::collections::BTreeMap;
use std::time::Duration;

use senate_core::api::Me;
use senate_core::{CommitteeId, Locale, Seq};

use super::{Check, SERVICE_INSTALL};
use crate::client::ApiClient;
use crate::config::Hosted;
use crate::delivery::codex::{AppServer, CodexConfig, HostedAppServer, Transport};
use crate::ipc::{
    self, Registration, Request, ServerHealthReply, SessionsReply, StatusReply, UplinkStatus,
};
use crate::paths::HOSTED_KEY;
use crate::state::Store;
use crate::{BridgeConfig, Paths, binding};

/// How long one question to the daemon or a Senate may take.
const ASK: Duration = Duration::from_secs(5);

/// One Senate as asked: its address and what `/v1/me` answered.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub url: String,
    pub me: Result<Me, String>,
}

/// What was asked and answered.
#[derive(Debug, Clone, PartialEq)]
pub struct Live {
    pub agy_host_splits: Vec<(senate_core::SenatorName, senate_core::SenatorName)>,
    /// This `senate`'s version.
    pub version: String,
    /// Why senate.toml could not be read, if it could not.
    pub config: Result<(), String>,
    /// `[security] unsafe_allow_mixed_app` in senate.toml, as this `senate`
    /// reads it.
    pub unsafe_allow_mixed_app: bool,
    /// The daemon's status, or why it could not be asked.
    pub daemon: Result<StatusReply, String>,
    /// The hosted sessions; `None` with the daemon down.
    pub sessions: Option<SessionsReply>,
    /// The Senate this machine's bridge serves: the one it hosts, else the
    /// one at `server_url`. `None` when there is none to ask (no config, or
    /// the machine's own Senate with the daemon down).
    pub served: Option<Probe>,
    /// Whether the served Senate is this machine's own (`[local]`).
    pub hosted: bool,
    /// The Senate above, when the machine hosts its own under one.
    pub parent: Option<Probe>,
    /// What the uplink last wrote of its registration, when under a parent.
    pub registration: Option<UplinkStatus>,
    /// The log epoch the daemon last saw from the served Senate.
    pub epoch: Option<String>,
    /// Committees where the daemon's cursor is beyond the Senate's head,
    /// with that cursor.
    pub ahead: Vec<(CommitteeId, Seq)>,
    /// The saved worktree bindings.
    pub bindings: Vec<binding::Row>,
    /// Whether the Codex app-server answered: `None` when there is no
    /// Codex to ask (no `codex` and no `codex.listen`).
    pub codex: Option<Result<(), CodexProbe>>,
    /// The machine's default secretary, or why the daemon could not have
    /// one here; `None` with the daemon down.
    pub secretary: Option<Result<crate::ipc::DefaultSecretary, String>>,
}

/// Why the Codex app-server did not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexProbe {
    /// The endpoint did not answer. Only managed endpoints can be repaired by setup.
    Down {
        text: String,
        managed: bool,
        mode: HostedAppServer,
    },
    /// Something else went wrong.
    Failed(String),
}

/// Connect to the Codex app-server and `initialize`, if there is one to ask.
async fn probe_codex(paths: &Paths) -> Option<Result<(), CodexProbe>> {
    let config = CodexConfig::load(&paths.config()).ok()?;
    let transport = config.transport().ok()?;
    if let Transport::Proxy { program } = &transport {
        let found = if program.is_absolute() {
            program.is_file()
        } else {
            program
                .to_str()
                .and_then(crate::install::find_on_path)
                .is_some()
        };
        if !found {
            return None;
        }
    }
    Some(
        match tokio::time::timeout(ASK, AppServer::connect(&transport)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) if e.is_daemon_down() => Err(CodexProbe::Down {
                text: transport.to_string(),
                mode: config.hosted_app_server,
                managed: matches!(transport, Transport::Proxy { .. }),
            }),
            Ok(Err(e)) => Err(CodexProbe::Failed(e.to_string())),
            Err(_) => Err(CodexProbe::Failed(format!(
                "{transport}: no answer in {}s",
                ASK.as_secs()
            ))),
        },
    )
}

/// Where [`gather`] asks after the Senate this machine's bridge serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Served {
    /// The daemon asks it (`Request::ServerHealth` over its socket): the
    /// machine's own Senate, or a compute node's control plane. `key` is
    /// the server the daemon records the log epoch under.
    Daemon { key: String },
    /// Asked directly at `server_url` with the machine's token.
    Http { url: String, token: String },
}

/// The server a compute node's daemon serves (and records the log epoch
/// under) for control plane `hub`: the name `daemon::start_node` gives it.
pub(crate) fn node_server(hub: &str) -> String {
    format!("http://{hub}.node.invalid")
}

/// Which Senate [`gather`] asks after, and how: `hosted` is `Some` when
/// `[local]` is set, with the machine's own Senate's address when it has
/// one; `node` is the `[node]` table.
/// `None` when there is nothing to ask: the daemon that would ask is down,
/// or no Senate is configured (an empty `server_url` is never asked).
pub(crate) fn served_target(
    config: &BridgeConfig,
    hosted: Option<Option<String>>,
    node: Option<&crate::config::NodeConfig>,
    daemon_up: bool,
) -> Option<Served> {
    if let Some(address) = hosted {
        // The machine's own Senate runs inside the daemon.
        return address
            .filter(|_| daemon_up)
            .map(|key| Served::Daemon { key });
    }
    if config.server_url.trim().is_empty() {
        // A compute node reaches its control plane's Senate only through
        // the daemon's tunnel.
        return node.filter(|_| daemon_up).map(|node| Served::Daemon {
            key: node_server(node.hub.as_str()),
        });
    }
    Some(Served::Http {
        url: config.server_url.clone(),
        token: config.token.clone(),
    })
}

async fn probe(url: &str, token: &str) -> Probe {
    let me = match ApiClient::new(url, token) {
        Ok(client) => match tokio::time::timeout(ASK, client.me()).await {
            Ok(Ok(me)) => Ok(me),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err(format!("no answer in {}s", ASK.as_secs())),
        },
        Err(e) => Err(e.to_string()),
    };
    Probe {
        url: url.to_owned(),
        me,
    }
}

/// The loopback address is display metadata only.
fn hosted_address(paths: &Paths) -> Option<String> {
    let listen = std::fs::read_to_string(paths.hosted(HOSTED_KEY).join("listen")).ok()?;
    Some(format!("http://{}", listen.trim()))
}

/// Ask everything [`live`] judges.
pub async fn gather(paths: &Paths) -> Live {
    let daemon = ipc::request::<StatusReply>(
        &paths.socket(),
        &Request::Status,
        Duration::from_millis(500),
        ASK,
    )
    .await
    .map_err(|e| e.to_string());
    let sessions = match &daemon {
        Ok(_) => ipc::request::<SessionsReply>(
            &paths.socket(),
            &Request::Sessions,
            Duration::from_millis(500),
            ASK,
        )
        .await
        .ok(),
        Err(_) => None,
    };
    let secretary = match &daemon {
        Ok(_) => ipc::request::<crate::ipc::DefaultSecretary>(
            &paths.socket(),
            &Request::DefaultSecretary,
            Duration::from_millis(500),
            ASK,
        )
        .await
        .map_err(|e| e.to_string())
        .into(),
        Err(_) => None,
    };
    let mut live = Live {
        agy_host_splits: Store::open_read_only(&paths.state_db())
            .ok()
            .and_then(|store| store.agy_host_splits(paths).ok())
            .unwrap_or_default(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        config: Ok(()),
        unsafe_allow_mixed_app: BridgeConfig::unsafe_allow_mixed_app_at(&paths.config()),
        daemon,
        sessions,
        served: None,
        hosted: false,
        parent: None,
        registration: None,
        epoch: None,
        ahead: Vec::new(),
        bindings: binding::list(paths),
        codex: probe_codex(paths).await,
        secretary,
    };
    let mut config = match BridgeConfig::load_unchecked(&paths.config()) {
        Ok(config) => config,
        Err(e) => {
            live.config = Err(e.to_string());
            return live;
        }
    };
    let hosted = Hosted::load(&paths.config()).unwrap_or_default();
    live.hosted = hosted.local.is_some();
    config.triggers.resolve_secret_files(&paths.config());
    if let Err(e) = config.triggers.check_secrets(config.locale) {
        live.config = Err(e);
    }
    if !live.hosted
        && (!config.triggers.schedules.is_empty() || !config.triggers.webhooks.is_empty())
    {
        live.config = Err(config
            .locale
            .pick(
                "请在托管委员会的服务器或本机 [local] 上配置触发器",
                "Configure triggers on the hosting server or enable [local] on this machine",
            )
            .into());
    }
    let node = crate::config::NodeConfig::load(&paths.config())
        .ok()
        .flatten();
    let served = served_target(
        &config,
        live.hosted.then(|| hosted_address(paths)),
        node.as_ref(),
        live.daemon.is_ok(),
    );
    if hosted.under_a_parent(&config) {
        live.parent = Some(probe(&config.server_url, &config.token).await);
        live.registration = UplinkStatus::read(&paths.hosted(HOSTED_KEY));
    }
    let Some(served) = served else {
        return live;
    };
    let (url, token) = match served {
        Served::Daemon { key } => (key, None),
        Served::Http { url, token } => (url, Some(token)),
    };
    live.served = Some(match &token {
        Some(token) => probe(&url, token).await,
        None => {
            let me = ipc::request::<ServerHealthReply>(
                &paths.socket(),
                &Request::ServerHealth,
                Duration::from_millis(500),
                ASK,
            )
            .await
            .map(|reply| {
                live.ahead = reply.ahead;
                reply.me
            })
            .map_err(|error| error.to_string());
            // A compute node's server is only a name for its tunnel: say
            // which control plane answers instead.
            let url = match &node {
                Some(node) if !live.hosted => config.locale.pick(
                    format!("控制平面 {}", node.hub),
                    format!("control plane {}", node.hub),
                ),
                _ => url.clone(),
            };
            Probe { url, me }
        }
    });
    let Ok(store) = Store::open_read_only(&paths.state_db()) else {
        return live;
    };
    live.epoch = store.epoch(&url).ok().flatten();
    if let Some(token) = token
        && let Ok(client) = ApiClient::new(&url, &token)
    {
        live.ahead = cursors_ahead(&client, &store).await;
    }
    live
}

pub(crate) async fn cursors_ahead(client: &ApiClient, store: &Store) -> Vec<(CommitteeId, Seq)> {
    // The furthest any agent's cursor got, by committee.
    let mut furthest: BTreeMap<CommitteeId, Seq> = BTreeMap::new();
    for (_, committee, cursor) in store.cursors().unwrap_or_default() {
        let seq = furthest.entry(committee).or_insert(Seq::ZERO);
        *seq = (*seq).max(cursor.delivered);
    }
    let mut ahead = Vec::new();
    for (committee, seq) in furthest {
        if seq != Seq::ZERO
            && let Ok(Err(error)) =
                tokio::time::timeout(ASK, client.events(&committee, seq, Some(1))).await
            && error.is_cursor_ahead()
        {
            ahead.push((committee, seq));
        }
    }
    ahead
}

/// `(major, minor, patch)` of a version like `0.4.0` or `0.4.0-dev`.
fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let core = v.trim().split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    Some((
        parts.next()??,
        parts.next()??,
        parts.next().flatten().unwrap_or(0),
    ))
}

/// This machine against the Senate above it: a parent on a newer minor
/// release may rely on what this machine does not have yet (aliases, seat
/// duty).
fn version_check(id: &str, ours: &str, probe: &Probe, l: Locale) -> Option<Check> {
    let me = probe.me.as_ref().ok()?;
    let Some(theirs) = &me.version else {
        return Some(Check::ok(
            id,
            l.pick(
                format!("{} 的版本未知（较旧的服务器）；本机为 {ours}", probe.url),
                format!(
                    "{}'s version is unknown (an older server); this machine runs {ours}",
                    probe.url
                ),
            ),
        ));
    };
    let newer = match (parse_version(theirs), parse_version(ours)) {
        (Some((a, b, _)), Some((c, d, _))) => (a, b) > (c, d),
        _ => false,
    };
    Some(if newer {
        Check::warn(
            id,
            l.pick(
                format!("{} 运行 {theirs}，本机是 {ours}：请更新本机", probe.url),
                format!(
                    "{} runs {theirs}, this machine {ours}: update this machine",
                    probe.url
                ),
            ),
            Some("cargo install senate senated"),
        )
    } else {
        Check::ok(
            id,
            l.pick(
                format!("{} 运行 {theirs}，本机是 {ours}", probe.url),
                format!("{} runs {theirs}, this machine {ours}", probe.url),
            ),
        )
    })
}

fn reach(id: &str, probe: &Probe, l: Locale) -> Check {
    match &probe.me {
        Ok(me) => Check::ok(
            id,
            l.pick(
                format!(
                    "{} 有回应：{}，你是 {}",
                    probe.url,
                    me.senate_path(),
                    me.person
                ),
                format!(
                    "{} answers: {}, you are {}",
                    probe.url,
                    me.senate_path(),
                    me.person
                ),
            ),
        ),
        Err(e) => Check::fail(
            id,
            l.pick(
                format!("无法访问 {}：{e}", probe.url),
                format!("cannot reach {}: {e}", probe.url),
            ),
            None::<String>,
        ),
    }
}

/// Judge what [`gather`] found.
pub fn live(live: &Live, l: Locale) -> Vec<Check> {
    let mut checks = Vec::new();
    if let Err(e) = &live.config {
        checks.push(Check::fail(
            "config",
            l.pick(
                format!("无法读取 senate.toml：{e}"),
                format!("cannot read senate.toml: {e}"),
            ),
            None::<String>,
        ));
    }
    match &live.daemon {
        Ok(status) => {
            for seat in &status.managed_senators {
                let id = format!("managed.{}", seat.name);
                let message = seat.describe(l);
                checks.push(match seat.state {
                    senate_core::managed::State::Online => Check::ok(id, message),
                    senate_core::managed::State::Reconnecting => {
                        Check::warn(id, message, None::<String>)
                    }
                    senate_core::managed::State::Error => Check::fail(id, message, None::<String>),
                });
            }
            checks.push(Check::ok(
                "daemon",
                l.pick(
                    format!("在运行（pid {}，{}）", status.pid, status.version),
                    format!("running (pid {}, {})", status.pid, status.version),
                ),
            ));
            if cfg!(target_os = "macos")
                && let Some(check) = crate::app_confirmation::build_check(
                    status.self_built,
                    status.unsafe_allow_mixed_app,
                    live.unsafe_allow_mixed_app,
                    l,
                )
            {
                checks.push(check);
            }
            if let Some(notice) = &status.person_guard_advisory {
                checks.push(Check::warn("daemon.person_guard", notice, None::<String>));
            }
            if let Some(fd) = &status.descriptors {
                let used = fd
                    .open
                    .map_or_else(|| l.pick("未知", "unknown").to_string(), |n| n.to_string());
                let limit = fd.soft_limit.map_or_else(
                    || l.pick("无限制", "unlimited").to_string(),
                    |n| n.to_string(),
                );
                let text = l.pick(
                    format!("文件描述符：{used} / {limit}"),
                    format!("file descriptors: {used} / {limit}"),
                );
                let name = "daemon.descriptors";
                checks.push(
                    if matches!((fd.open, fd.soft_limit), (Some(n), Some(limit)) if n > limit / 2) {
                        Check::warn(name, text, None::<String>)
                    } else {
                        Check::ok(name, text)
                    },
                );
            }
            if status.version != live.version {
                checks.push(Check::warn(
                    "daemon.version",
                    l.pick(
                        format!(
                            "守护进程运行 {}，这个 senate 是 {}：重启守护进程",
                            status.version, live.version
                        ),
                        format!(
                            "the daemon runs {}, this senate is {}: restart the daemon",
                            status.version, live.version
                        ),
                    ),
                    Some(SERVICE_INSTALL),
                ));
            }
        }
        Err(e) => checks.push(Check::fail(
            "daemon",
            l.pick(
                format!("无法获取状态：{e}"),
                format!("status unavailable: {e}"),
            ),
            Some(SERVICE_INSTALL),
        )),
    }
    for (old, next) in &live.agy_host_splits {
        let command = format!("senate session rebind {old} --to {next}");
        checks.push(Check::warn(
            "session.agy_split",
            l.pick(format!("托管 agy 会话记录分离：{old} 拥有终端，{next} 在同一进程树中。"),
                format!("Split hosted agy registration. {old} owns the terminal and {next} is in its process tree.")),
            Some(command),
        ));
    }
    if let Some(sessions) = &live.sessions {
        checks.extend(session_checks(sessions, l));
    }
    if let Some(codex) = &live.codex {
        checks.push(codex_check(codex, l));
    }
    match &live.secretary {
        Some(Ok(secretary)) => checks.push(secretary_check(secretary, l)),
        Some(Err(why)) => checks.push(Check::warn(
            "secretary.default",
            l.pick(
                format!("这台机器上不能有默认 secretary：{why}"),
                format!("no default secretary on this machine: {why}"),
            ),
            None::<String>,
        )),
        None => {}
    }
    if let Some(parent) = &live.parent {
        checks.push(reach("uplink.parent", parent, l));
        checks.push(registration_check(live.registration.as_ref(), l));
        checks.extend(version_check("uplink.version", &live.version, parent, l));
    }
    if let Some(served) = &live.served {
        checks.push(reach("senate.server", served, l));
        if !live.hosted {
            checks.extend(version_check("senate.version", &live.version, served, l));
        }
        if let Ok(me) = &served.me {
            checks.push(epoch_check(live.epoch.as_deref(), &me.epoch, l));
            checks.push(cursor_check(&live.ahead, l));
            checks.push(committee_check(&live.bindings, &me.committees, l));
        }
    }
    checks
}

/// The default secretary's state. Nothing here is wrong in itself: one not
/// started yet, paused or ended starts with the next `senate secretary
/// ask`; only one stopped on purpose needs a command to come back.
fn secretary_check(secretary: &crate::ipc::DefaultSecretary, l: Locale) -> Check {
    use crate::ipc::DefaultSecretaryState as S;
    let name = format!("{}::{}", secretary.committee, secretary.alias);
    let who = secretary
        .senator
        .as_ref()
        .map(|s| format!(" ({s})"))
        .unwrap_or_default();
    let found = match (secretary.state, l) {
        (S::NotRecorded, Locale::Zh) => "还没有；第一次 `senate secretary ask` 会启动它".to_owned(),
        (S::NotRecorded, Locale::En) => {
            "not recorded yet; the first `senate secretary ask` starts it".to_owned()
        }
        (S::Running, Locale::Zh) => format!("{name}{who} 在运行"),
        (S::Running, Locale::En) => format!("{name}{who} running"),
        (S::Paused, Locale::Zh) => format!("{name}{who} 已暂停；下次提问时恢复"),
        (S::Paused, Locale::En) => format!("{name}{who} paused; the next ask resumes it"),
        (S::Ended, Locale::Zh) => format!("{name}{who} 的终端已结束；下次提问时重新打开"),
        (S::Ended, Locale::En) => {
            format!("{name}{who} not running; the next ask restores it")
        }
        (S::Stopped, Locale::Zh) => format!("{name}{who} 被有意停止；提问不会启动它"),
        (S::Stopped, Locale::En) => {
            format!("{name}{who} stopped on purpose; an ask does not start it")
        }
        (S::Elsewhere, Locale::Zh) => format!("{name}{who} 在别的机器上"),
        (S::Elsewhere, Locale::En) => format!("{name}{who} has no session on this machine"),
    };
    let id = "secretary.default";
    match secretary.state {
        S::Stopped => Check::warn(id, found, Some("senate session resume office::secretary")),
        _ => Check::ok(id, found),
    }
}

fn session_checks(sessions: &SessionsReply, l: Locale) -> Vec<Check> {
    let running = sessions.rows.iter().filter(|r| r.is_running()).count();
    let sleeping = sessions
        .rows
        .iter()
        .filter(|r| !r.is_running() && r.hibernation.is_some())
        .count();
    let stopped = sessions.rows.len() - running - sleeping;
    let mut checks = vec![Check::ok(
        "sessions.hosted",
        l.pick(
            format!("{running} 个托管会话在运行，{stopped} 个已停止"),
            format!("{running} hosted sessions running, {stopped} stopped"),
        ),
    )];
    for row in &sessions.rows {
        if let Some(phase) = row.hibernation {
            let detail = format!("{} · {}", row.label(), phase.label(l));
            checks.push(if phase == crate::ipc::Hibernation::Failed {
                Check::warn(
                    "sessions.hibernation",
                    detail,
                    Some("senate session wake <alias>"),
                )
            } else {
                Check::info("sessions.hibernation", detail)
            });
        }
    }
    if sessions
        .rows
        .iter()
        .any(|row| row.is_running() && row.runtime == crate::session::Runtime::Claude)
    {
        checks.push(Check::info(
            "sessions.claude_inbox_trust",
            l.pick(
                "取得 Claude 收件箱凭据的同用户进程可以向该会话提交任意用户消息，包括主席和秘书会话。",
                "A same-user process with a Claude inbox credential can submit arbitrary user messages to that session, including chair and secretary sessions.",
            ),
        ));
    }
    let outdated = sessions
        .rows
        .iter()
        .filter(|row| {
            row.host_health
                .as_ref()
                .is_some_and(|health| health.outdated)
        })
        .count();
    if outdated > 0 {
        let versions: std::collections::BTreeSet<_> = sessions
            .rows
            .iter()
            .filter_map(|row| {
                row.host_health
                    .as_deref()
                    .filter(|health| health.outdated)
                    .map(|health| health.started_by.as_str())
            })
            .collect();
        let versions = versions.into_iter().collect::<Vec<_>>().join(", ");
        checks.push(Check::warn(
            "sessions.outdated_hosts",
            l.pick(
                format!("{outdated} 个运行中的宿主终端需要重启以获得保护（由 {versions} 启动）"),
                format!("{outdated} running host(s) need restart to be protected (started by {versions})"),
            ),
            Some("senate session restart --all-outdated"),
        ));
    }
    for row in sessions.rows.iter().filter(|row| {
        row.host_health
            .as_ref()
            .is_some_and(|health| health.daemon_unverified)
    }) {
        checks.push(Check::warn(
            format!("sessions.daemon_identity.{}", row.session_id),
            l.pick(
                format!("{} 尚未验证当前守护进程", row.label()),
                format!("{} has not verified the current daemon", row.label()),
            ),
            Some(l.pick(
                "请检查守护进程安装并先保存工作，再重启宿主终端",
                "Check the daemon installation and save work before restarting the host",
            )),
        ));
    }
    if !sessions.orphans.is_empty() {
        checks.push(Check::warn(
            "sessions.orphans",
            l.pick(
                format!("{} 个托管终端在运行但没有会话记录", sessions.orphans.len()),
                format!(
                    "{} hosted terminals run with no session on record",
                    sessions.orphans.len()
                ),
            ),
            Some("senate session prune"),
        ));
    }
    for row in sessions.rows.iter().filter(|r| r.is_running()) {
        let Some(prompt) = &row.prompt else {
            continue;
        };
        let label = row.label();
        let tool = prompt.tool.as_deref().unwrap_or("?");
        let since = prompt.since.format("%H:%M");
        checks.push(Check::warn(
            format!("sessions.prompt.{label}"),
            if prompt.screen {
                l.pick(
                    format!("{label} 自 {since} 起停在终端里一个 Senate 不会回答的提示上"),
                    format!(
                        "{label} waits on a prompt in its terminal that Senate does not answer, since {since}"
                    ),
                )
            } else {
                l.pick(
                    format!("{label} 自 {since} 起在等待权限确认（{tool}）"),
                    format!("{label} waits on a permission prompt ({tool}) since {since}"),
                )
            },
            Some(format!("senate attach {label}")),
        ));
    }
    checks
}

/// Only shared mode requires the app-server daemon.
fn codex_check(codex: &Result<(), CodexProbe>, l: Locale) -> Check {
    match codex {
        Ok(()) => Check::ok(
            "codex.app_server",
            l.pick("Codex app-server 有回应", "the Codex app-server answers"),
        ),
        Err(CodexProbe::Down {
            text,
            managed,
            mode,
        }) => {
            let fix = managed.then_some("senate setup doctor --fix");
            match mode {
                HostedAppServer::Shared => Check::fail("codex.app_server", l.pick(
                    format!("共享 Codex app-server 未运行，托管会话无法启动或恢复：{text}"),
                    format!("The shared Codex app-server is down. Hosted sessions cannot start or restore: {text}")
                ), fix),
                HostedAppServer::Dedicated if *managed => Check::info("codex.app_server", l.pick(
                    "托管 Codex 使用专用 app-server，无需启动共享守护进程。",
                    "Hosted Codex uses dedicated app-servers. The shared daemon is optional."
                )),
                HostedAppServer::Dedicated => Check::warn("codex.app_server", l.pick(
                    format!("Codex app-server 未运行（{text}）。只有原生 `codex --remote unix://` 会话需要它；托管会话使用各自的 app-server。"),
                    format!("The Codex app-server is down ({text}). Only native `codex --remote unix://` sessions need it. Hosted sessions use dedicated app-servers.")
                ), fix),
            }
        }
        Err(CodexProbe::Failed(e)) => Check::warn(
            "codex.app_server",
            l.pick(
                format!("Codex app-server 没有正常回应：{e}"),
                format!("the Codex app-server did not answer properly: {e}"),
            ),
            None::<String>,
        ),
    }
}

fn registration_check(status: Option<&UplinkStatus>, l: Locale) -> Check {
    let id = "uplink.registration";
    let Some(status) = status else {
        return Check::warn(
            id,
            l.pick(
                "还没有登记记录：守护进程还没连上上级 Senate",
                "no registration recorded: the daemon has not reached the Senate above yet",
            ),
            None::<String>,
        );
    };
    let name = &status.name;
    match &status.registration {
        Registration::Registered => Check::ok(
            id,
            l.pick(
                format!("已作为 {name} 在 {} 登记", status.url),
                format!("registered as {name} at {}", status.url),
            ),
        ),
        Registration::Pending => Check::warn(
            id,
            l.pick(
                format!("{name} 在 {} 的登记尚未完成", status.url),
                format!("{name}'s registration at {} is pending", status.url),
            ),
            None::<String>,
        ),
        Registration::Refused { reason } => Check::fail(
            id,
            l.pick(
                format!("{} 拒绝了 {name} 的登记：{reason}", status.url),
                format!("{} refused {name}'s registration: {reason}", status.url),
            ),
            None::<String>,
        ),
        Registration::Unreachable { error } => Check::fail(
            id,
            l.pick(
                format!("登记时无法访问 {}：{error}", status.url),
                format!("{} was unreachable to register: {error}", status.url),
            ),
            None::<String>,
        ),
    }
}

fn epoch_check(recorded: Option<&str>, server: &str, l: Locale) -> Check {
    match recorded {
        Some(recorded) if !server.is_empty() && recorded != server => Check::warn(
            "senate.epoch",
            l.pick(
                format!(
                    "守护进程记录的日志纪元是 {recorded}，服务器现在是 {server}：重启后会重置游标"
                ),
                format!(
                    "the daemon recorded log epoch {recorded}, the server is at {server}: a restart resets the cursors"
                ),
            ),
            Some(SERVICE_INSTALL),
        ),
        _ => Check::ok(
            "senate.epoch",
            l.pick("日志纪元一致", "the log epoch matches"),
        ),
    }
}

fn cursor_check(ahead: &[(CommitteeId, Seq)], l: Locale) -> Check {
    match ahead {
        [] => Check::ok(
            "senate.cursors",
            l.pick("没有超前于日志的游标", "no cursor is ahead of the log"),
        ),
        [(committee, seq), ..] => Check::fail(
            "senate.cursors",
            l.pick(
                format!(
                    "{} 个委员会的游标超前于日志，例如 {committee} 在 {seq}",
                    ahead.len()
                ),
                format!(
                    "cursors are ahead of the log on {} committees, e.g. {committee} at {seq}",
                    ahead.len()
                ),
            ),
            Some(SERVICE_INSTALL),
        ),
    }
}

fn committee_check(rows: &[binding::Row], known: &[CommitteeId], l: Locale) -> Check {
    let unknown: Vec<(&binding::Row, &str)> = rows
        .iter()
        .filter(|r| r.stale.is_none())
        .filter_map(|r| Some((r, r.committee.as_deref()?)))
        .filter(|(_, c)| !known.iter().any(|k| k.as_str() == *c))
        .collect();
    match unknown.as_slice() {
        [] => Check::ok(
            "bindings.committee",
            l.pick(
                "每个工作区绑定的委员会服务器都认得",
                "every bound committee is known to the server",
            ),
        ),
        [(row, committee), ..] => Check::warn(
            "bindings.committee",
            l.pick(
                format!(
                    "{} 个绑定的委员会服务器还不认得（还没有消息），例如 {} 绑定的 {committee}",
                    unknown.len(),
                    row.worktree.display()
                ),
                format!(
                    "{} bound committees are unknown to the server (no messages yet), e.g. {committee} for {}",
                    unknown.len(),
                    row.worktree.display()
                ),
            ),
            None::<String>,
        ),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_minor_release() {
        assert_eq!(parse_version("0.4.0"), Some((0, 4, 0)));
        assert_eq!(parse_version("1.2.3-dev+abc"), Some((1, 2, 3)));
        assert_eq!(parse_version("1.2"), Some((1, 2, 0)));
        assert_eq!(parse_version("x"), None);
    }
}
