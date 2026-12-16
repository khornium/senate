//! `senate status`, `senate app`, `senate desk worker`, `senate debug`, hooks, and MCP.

use super::*;

#[derive(Subcommand)]
pub(super) enum AppCmd {
    /// Show a committee, thread, session or list in the Senate app.
    ///
    /// Takes a `senate://open/v1/…` link, or its route: the part after
    /// `/v1/`, with values written plainly. The link is checked and written
    /// canonically, then handed to the system (macOS `open`), never to a
    /// shell. Opening only navigates: it never sends, approves, attaches,
    /// stops, closes or edits anything.
    #[command(after_help = "Examples:
  senate app open committee/senate          A committee's page
  senate app open thread/senate/42          A thread
  senate app open session/senate::claude    A session's page (never attaches)
  senate app open conference/conf-01abc     A conference room
  senate app open inbox                     Unified inbox (approvals, threads)
  senate app open 'senate://open/v1/desk'   A full link, as Observe gives it
  senate app open --print thread/senate/42  Print the canonical link")]
    Open(cli_open::Open),
    /// Check or package a scene bundle for the Senate app.
    ///
    /// Applies exactly the rules the app applies when a person adds a
    /// scene: the manifest, the files, the archive.
    #[command(after_help = "Examples:
  senate app scene inspect dist/              Check a build folder
  senate app scene inspect town.senatescene   Check an archive
  senate app scene pack dist/ -o town.senatescene")]
    #[cfg(unix)]
    Scene(cli_scene::Scene),
}

#[derive(Subcommand)]
pub(super) enum DeskWorkerCmd {
    /// Issue a worker credential and print its secret once.
    Issue {
        /// A distinct service label, not a person or senator identity.
        #[arg(long)]
        worker: Name,
        /// Existing committee granted to the worker. Repeat to add a committee.
        #[arg(long = "committee", required_unless_present = "desk_inbox", add = ArgValueCandidates::new(completion::committees))]
        committees: Vec<CommitteeId>,
        /// Existing inbox for committee-free questions.
        #[arg(long, value_name = "COMMITTEE", add = ArgValueCandidates::new(completion::committees))]
        desk_inbox: Option<CommitteeId>,
    },
    /// Replace a worker's secret while keeping its scopes and open threads.
    Rotate {
        /// The public credential ID returned by issue.
        id: EventId,
    },
    /// Revoke a previously issued worker credential.
    Revoke {
        /// The public credential ID returned by issue.
        id: EventId,
    },
}

#[derive(Subcommand)]
pub(super) enum DebugCmd {
    /// Show how one event was recorded and delivered on this machine.
    Receipt {
        /// The event's seq.
        seq: u64,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Print the daemon's result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Write one user message into a Claude Code inbox socket (smoke test of the framing).
    Push {
        /// The inbox socket (a session's CLAUDE_CODE_MESSAGING_SOCKET).
        #[arg(long)]
        socket: PathBuf,
        /// Auth token (default: $CLAUDE_CODE_MESSAGING_TOKEN).
        #[arg(long)]
        token: Option<String>,
        /// The message text.
        #[arg(long)]
        text: String,
    },
    /// Check the Codex app-server connection.
    ///
    /// Smoke test of the Codex app-server adapter: connect, initialize, read
    /// a thread's status and, with --text, start or steer a turn with it.
    CodexSmoke {
        /// The Codex thread id (a Codex session's id).
        #[arg(long)]
        thread: String,
        /// Push this text: a new turn when the thread is idle, a steer of the
        /// running turn when it is busy. Without it nothing is sent.
        #[arg(long)]
        text: Option<String>,
        /// The app-server socket, `unix:///path` (default: `[codex] listen`
        /// in senate.toml, else `codex app-server proxy`).
        #[arg(long, value_name = "URL")]
        listen: Option<String>,
    },
}

pub(super) fn run_hook(kind: HookKind, runtime_override: Option<Runtime>) {
    let began = std::time::Instant::now();
    let stdin = match read_stdin(hook::STDIN_BUDGET) {
        Ok(Some(stdin)) => stdin,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            hook::report_stdin_timeout(kind, runtime_override);
            return;
        }
        Ok(None) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
    };
    let Ok(paths) = Paths::from_env() else {
        return;
    };
    let Ok(rt) = runtime(false) else {
        return;
    };
    let env = if runtime_override.is_none_or(|runtime| runtime == Runtime::Claude) {
        HookEnv::from_process()
    } else {
        HookEnv::default()
    };
    let hosted_claude_start = kind == HookKind::SessionStart
        && match runtime_override {
            None | Some(Runtime::Claude) => {
                std::env::var_os(crate::host::HOSTED_CLAUDE_ENV).is_some()
            }
            // A new hosted agy's first hook waits for its launch to publish.
            Some(Runtime::Agy) => std::env::var_os(crate::host::HOSTED_AGY_ENV).is_some(),
            Some(_) => false,
        };
    let mut timeouts = HookTimeouts::default();
    if hosted_claude_start {
        // The installed native hook has a 10s limit. Reserve time for IPC
        // connect, gathering git facts, and writing its brief back.
        timeouts.request = Duration::from_secs(8);
    }
    let seed = hook::hosted_agy_seed(kind, &paths.socket(), &stdin, runtime_override);
    // Reserve headroom to authenticate, write stdout, and exit before the
    // runtime's installed hook timeout (minimum 5s for agy PreInvocation,
    // 3s for Codex SessionEnd, 10s for hosted Claude SessionStart).
    let budget = if kind == HookKind::SessionEnd {
        Duration::from_millis(2_500)
    } else if hosted_claude_start {
        Duration::from_millis(9_500)
    } else if seed {
        Duration::from_millis(3_500)
    } else {
        Duration::from_millis(4_500)
    };
    if seed {
        // The first prompt can name the session and wait for publication.
        // Give it the remaining hook budget, with one deadline for fallback.
        timeouts.request = budget;
    }
    let out = rt.block_on(async {
        tokio::time::timeout(
            budget.saturating_sub(began.elapsed()),
            hook::run_as(
                kind,
                &paths.socket(),
                &stdin,
                &env,
                runtime_override,
                timeouts,
            ),
        )
        .await
        .unwrap_or_else(|_| hook::timeout_fallback(kind, &paths.socket(), &stdin, runtime_override))
    });
    // A timed-out IPC proof can still be unwinding a blocking OS call.
    // This one-shot command must exit without waiting for it.
    rt.shutdown_background();
    if let Some(line) = out {
        let mut stdout = std::io::stdout().lock();
        // A closed stdout means Claude stopped listening; exit 0 regardless.
        let _ = writeln!(stdout, "{line}");
        let _ = stdout.flush();
    }
}

async fn codex_smoke(
    transport: &codex::Transport,
    thread: &str,
    text: Option<&str>,
) -> anyhow::Result<()> {
    const STEP: Duration = Duration::from_secs(10);
    let step = |what: &'static str| move |_| anyhow::anyhow!("{what}: no answer in {STEP:?}");
    println!("connecting: {transport}");
    let mut server = tokio::time::timeout(STEP, codex::AppServer::connect(transport))
        .await
        .map_err(step("connect"))??;
    println!("initialized");
    let state = tokio::time::timeout(STEP, server.thread_state(thread))
        .await
        .map_err(step("thread/read"))??;
    println!("thread {thread}: {state:?}");
    if matches!(state, codex::ThreadState::Active { .. }) {
        let turn = tokio::time::timeout(STEP, server.active_turn(thread))
            .await
            .map_err(step("thread/turns/list"))??;
        println!("active turn: {}", turn.as_deref().unwrap_or("none"));
    }
    let Some(text) = text else {
        println!("no --text: nothing sent");
        return Ok(());
    };
    let pushed = tokio::time::timeout(STEP, server.push(thread, text))
        .await
        .map_err(step("push"))??;
    match pushed {
        codex::Pushed::Started { turn } => {
            println!(
                "turn/start: new turn {turn} with {} chars",
                text.chars().count()
            );
        }
        codex::Pushed::Steered { turn } => {
            println!(
                "turn/steer: {} chars into turn {turn}",
                text.chars().count()
            );
        }
    }
    Ok(())
}

pub(super) fn run_desk_worker(command: DeskWorkerCmd) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let command = match command {
        DeskWorkerCmd::Issue {
            worker,
            committees,
            desk_inbox,
        } => senate_core::worker::Admin::Issue {
            worker,
            committees: committees.into_iter().collect(),
            desk_inbox,
        },
        DeskWorkerCmd::Rotate { id } => senate_core::worker::Admin::Rotate { id },
        DeskWorkerCmd::Revoke { id } => senate_core::worker::Admin::Revoke { id },
    };
    let issued: Option<senate_core::worker::Issued> =
        runtime(false)?.block_on(daemon_call(&paths, &Request::DeskWorker { command }))?;
    match issued {
        Some(issued) => print_json(&issued),
        None => {
            println!("Desk-worker credential revoked.");
            Ok(())
        }
    }
}

pub(super) fn run_app(command: AppCmd) -> anyhow::Result<()> {
    match command {
        AppCmd::Open(args) => cli_open::run(args),
        #[cfg(unix)]
        AppCmd::Scene(args) => cli_scene::run(args),
    }
}

/// What went wrong and, when the daemon cannot be reached, what to do next.
pub(super) fn describe_error(error: &anyhow::Error) -> String {
    let client = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ipc::ClientError>());
    let locale = || {
        Paths::from_env()
            .map(|p| BridgeConfig::locale_at(&p.config()))
            .unwrap_or_default()
    };
    match client {
        Some(ipc::ClientError::Connect { path, source })
            if matches!(
                source.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            let socket = path.display();
            locale().pick(
                format!(
                    "Senate daemon 没有运行（{socket} 上没有监听）。\n  \
                     启动：senated --machine\n  \
                     保持运行：senate setup service install --yes\n  \
                     查看：senate status、senate setup service status"
                ),
                format!(
                    "the Senate daemon is not running (nothing listens on {socket}).\n  \
                     Start it:        senated --machine\n  \
                     Keep it running: senate setup service install --yes\n  \
                     Check:           senate status, senate setup service status"
                ),
            )
        }
        Some(ipc::ClientError::Connect { path, source }) => {
            let socket = path.display();
            locale().pick(
                format!("无法连接 {socket} 上的 Senate daemon：{source}"),
                format!("cannot reach the Senate daemon on {socket}: {source}"),
            )
        }
        Some(ipc::ClientError::Timeout) => locale().pick(
            format!(
                "{error:#}\n  `senate status` 显示 daemon 的状态；`senate setup service status` 给出日志位置。"
            ),
            format!(
                "{error:#}\n  `senate status` shows the daemon's state; `senate setup service status` says where its log is."
            ),
        ),
        _ => format!("{error:#}"),
    }
}

pub(super) fn run_mcp(
    flag: Option<RuntimeFlag>,
    agy: bool,
    acp_session: Option<String>,
    a2a_secretary: Option<SenatorName>,
) -> anyhow::Result<()> {
    init_logging("senate_bridge=warn");
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    if flag.is_none() && !agy && acp_session.is_none() && a2a_secretary.is_none() {
        return runtime(false)?.block_on(
            mcp::SenateMcp::flagless(paths.socket())
                .with_locale(locale)
                .serve_stdio(),
        );
    }
    let (harness, selector) = match RuntimeFlag::chosen(flag, false, agy) {
        Some(Runtime::Agy) => (Runtime::Agy, SessionSelector::default()),
        Some(Runtime::Codex) => (Runtime::Codex, SessionSelector::default()),
        _ => {
            if let Some(secretary) = a2a_secretary {
                // Pinned like an ACP client's server: the selector is this
                // process's, never read from a request. It names the
                // secretary and proves nothing; the daemon checks this
                // caller's origin and the secretary's standing.
                (
                    Runtime::Acp,
                    senate_machine::a2a_secretary::selector(&secretary),
                )
            } else if let Some(session_id) = acp_session {
                anyhow::ensure!(
                    Runtime::Acp.native_id(&session_id).is_some(),
                    "invalid ACP session key"
                );
                (
                    Runtime::Acp,
                    SessionSelector {
                        session_id: Some(session_id),
                        claude_pid: None,
                    },
                )
            } else {
                (Runtime::Claude, mcp::selector_from_env())
            }
        }
    };
    runtime(false)?.block_on(mcp::serve_stdio(paths.socket(), selector, locale, harness))
}

/// `senate brief`: the Senate-wide `office` agendas (best effort, as a
/// SessionStart shows them), then the committee's brief.
pub(super) fn run_brief(
    committee: Option<CommitteeId>,
    json: bool,
    output: Output,
) -> anyhow::Result<()> {
    let (paths, _) = settings_here();
    let l = cli_locale();
    let rt = runtime(false)?;
    let committee = rt.block_on(committee_here(committee))?;
    let brief: senate_core::Brief = rt.block_on(daemon_call(
        &paths,
        &Request::Brief {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
        },
    ))?;
    if json {
        return print_json(&brief);
    }
    output.print(&brief_text(
        &brief,
        super::cli_agenda::office_agendas(&paths, &committee).as_ref(),
        l,
    ));
    Ok(())
}

/// The brief as text, the office agendas above it when there are any.
fn brief_text(
    brief: &senate_core::Brief,
    office: Option<&senate_core::api::AgendasPage>,
    l: Locale,
) -> String {
    let mut text = String::new();
    if let Some(section) =
        office.and_then(|o| crate::host::view::governance::office_agendas_markdown(&o.agendas, l))
    {
        text.push_str(&section);
        text.push('\n');
    }
    text.push_str(&brief.to_markdown(l, usize::MAX));
    text
}

pub(super) fn run_status(
    scope: DisplayScope,
    full_ids: bool,
    all: bool,
    output: Output,
) -> anyhow::Result<()> {
    let Output { terminal, verbose } = output;
    let paths = Paths::from_env()?;
    let (view, committee) = runtime(false)?.block_on(async {
        let scope = scope.resolve(&paths).await?;
        let mut view = status::collect_for(&paths, scope.as_ref()).await?;
        if !all {
            view.retain_active();
        }
        Ok::<_, anyhow::Error>((view, scope))
    })?;
    let now = chrono::Utc::now();
    let full_ids = full_ids || verbose;
    let text = match (verbose, terminal) {
        (true, Some(terminal)) => {
            status::render_terminal(&view, now, full_ids, committee.as_ref(), terminal)
        }
        (true, None) => status::render_scope(&view, now, full_ids, committee.as_ref()),
        // Piped, the everyday view is the terminal's without colour.
        (false, _) => status::render_brief(
            &view,
            now,
            full_ids,
            committee.as_ref(),
            terminal.unwrap_or(Terminal::new(100, false)),
        ),
    };
    print!("{text}");
    if view
        .roles
        .as_ref()
        .is_some_and(|roles| roles.uplink.is_some())
        && let Some(line) = UplinkHealth::read(&paths.hosted(crate::paths::HOSTED_KEY))
            .and_then(|health| health.line(now, view.locale))
    {
        println!("{line}");
    }
    if !view.hosted.is_empty() {
        println!(
            "{}",
            view.locale.pick(
                "提示：运行 `senate watch` 实时查看托管会话。",
                "Tip: run `senate watch` for a live view of hosted sessions."
            )
        );
    }
    if let Some(notice) = view.person_guard_advisory {
        println!("{notice}");
    }
    if let Some(note) = crate::remote::experimental_notice(&paths) {
        println!("{note}");
    }
    if let Some(line) = crate::remote::authority::latest_history(&paths) {
        println!("{line}");
    }
    Ok(())
}

/// How the uplink to the Senate above fares, as `senated --machine` writes
/// it into `uplink.json` beside the registration (its `UplinkHealth`):
/// every field is absent while the link is healthy.
#[derive(Debug, Default, PartialEq, Eq, serde::Deserialize)]
struct UplinkHealth {
    #[serde(default)]
    disconnected_since: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    consecutive_failures: u32,
    #[serde(default)]
    pending_events: usize,
    #[serde(default)]
    oldest_pending_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Events waiting this long on a connected uplink are worth a line: the
/// uplink reads every couple of seconds, so younger ones are in passing.
const UPLINK_BEHIND_SECS: i64 = 60;

impl UplinkHealth {
    fn read(dir: &std::path::Path) -> Option<Self> {
        let text = std::fs::read_to_string(dir.join(crate::ipc::UplinkStatus::FILE)).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// `senate status`'s line on the uplink: how long it has been down,
    /// and what here waits for it. Nothing while it is up and keeping up.
    fn line(&self, now: chrono::DateTime<chrono::Utc>, l: Locale) -> Option<String> {
        let age = |at: chrono::DateTime<chrono::Utc>| {
            crate::sessions::short(u64::try_from((now - at).num_seconds()).unwrap_or(0))
        };
        let waiting = self
            .oldest_pending_at
            .filter(|_| self.pending_events > 0)
            .map(|oldest| {
                let n = self.pending_events;
                let oldest = age(oldest);
                match l {
                    Locale::Zh => format!("本机有 {n} 个事件等待上行，最早的在 {oldest} 前"),
                    Locale::En if n == 1 => {
                        format!("1 event here waits for the uplink, from {oldest} ago")
                    }
                    Locale::En => {
                        format!("{n} events here wait for the uplink, the oldest from {oldest} ago")
                    }
                }
            });
        match (self.disconnected_since, waiting) {
            (Some(since), waiting) => {
                let down = age(since);
                let tries = self.consecutive_failures;
                let mut line = match l {
                    Locale::Zh => {
                        format!("上行：与上一级 Senate 的连接已断开 {down}（连续失败 {tries} 次）")
                    }
                    Locale::En => format!(
                        "uplink: down for {down} ({tries} failed {} in a row)",
                        if tries == 1 { "try" } else { "tries" }
                    ),
                };
                if let Some(waiting) = waiting {
                    line.push_str(l.pick("；", "; "));
                    line.push_str(&waiting);
                }
                Some(line)
            }
            (None, Some(waiting))
                if self
                    .oldest_pending_at
                    .is_some_and(|at| (now - at).num_seconds() >= UPLINK_BEHIND_SECS) =>
            {
                Some(format!("{}{waiting}", l.pick("上行：", "uplink: ")))
            }
            (None, _) => None,
        }
    }
}

pub(super) fn run_debug(command: DebugCmd, output: Output) -> anyhow::Result<()> {
    match command {
        DebugCmd::Receipt {
            seq,
            committee,
            json,
        } => {
            let paths = Paths::from_env()?;
            let reply: ipc::EventReceipt = runtime(false)?.block_on(async {
                let committee = committee_here(committee).await?;
                daemon_call(
                    &paths,
                    &Request::Receipt {
                        committee,
                        seq: Seq(seq),
                    },
                )
                .await
            })?;
            if json {
                return print_json(&reply);
            }
            output.print(&reply.render(BridgeConfig::locale_at(&paths.config())));
            Ok(())
        }
        DebugCmd::Push {
            socket,
            token,
            text,
        } => {
            let token = token
                .or_else(|| std::env::var("CLAUDE_CODE_MESSAGING_TOKEN").ok())
                .filter(|t| !t.is_empty())
                .context("no token: pass --token or set CLAUDE_CODE_MESSAGING_TOKEN")?;
            let options = inbox::PushOptions {
                timeout: Duration::from_secs(5),
                linger: Duration::from_secs(2),
            };
            let reply =
                runtime(false)?.block_on(inbox::push(&socket, Some(&token), &text, &options))?;
            println!(
                "pushed {} chars to {}",
                text.chars().count(),
                socket.display()
            );
            match reply {
                Some(r) => println!("socket replied: {r}"),
                None => println!("socket sent nothing back"),
            }
            Ok(())
        }
        DebugCmd::CodexSmoke {
            thread,
            text,
            listen,
        } => {
            let paths = Paths::from_env()?;
            let mut config =
                codex::CodexConfig::load(&paths.config()).map_err(anyhow::Error::msg)?;
            if listen.is_some() {
                config.listen = listen;
            }
            let transport = config.transport().map_err(anyhow::Error::msg)?;
            runtime(false)?.block_on(codex_smoke(&transport, &thread, text.as_deref()))
        }
    }
}

#[cfg(test)]
#[test]
fn one_verb_one_home_rejects_duplicates_and_accepts_canonical_paths() {
    for removed in [
        &["senate", "session", "start", "claude"][..],
        &["senate", "session", "watch"],
        &["senate", "setup", "update"],
        &["senate", "committee", "--archived"],
        &["senate", "codex-smoke", "--thread", "t"],
        &["senate", "tell", "claude", "hi"],
        &["senate", "request", "claude", "hi"],
        &["senate", "alias", "claude", "rev"],
    ] {
        assert!(
            Cli::try_parse_from(removed).is_err(),
            "`{removed:?}` should no longer parse"
        );
    }

    // `committee memory search` is no longer a subcommand (treated as search word "search").
    let mem = Cli::try_parse_from(["senate", "committee", "memory", "release", "day"]).unwrap();
    assert!(matches!(
        mem.command,
        Some(Cmd::Committee {
            action: Some(CommitteeCmd::Memory {
                action: None,
                search: MemorySearchArgs { ref words, .. },
            }),
        }) if words == &["release", "day"]
    ));

    for canonical in [
        &["senate", "spawn", "claude"][..],
        &["senate", "watch"],
        &["senate", "update", "--check"],
        &["senate", "inbox", "close", "12"],
        &["senate", "thread", "close", "12"],
        &["senate", "committee", "list", "--archived"],
        &["senate", "debug", "codex-smoke", "--thread", "t"],
        &["senate", "mcp", "--agy"],
        &["senate", "hook", "session-start", "--codex"],
        &["senate", "hook", "session-start", "--agy"],
    ] {
        assert!(
            Cli::try_parse_from(canonical).is_ok(),
            "`{canonical:?}` should parse"
        );
    }
}

#[cfg(test)]
#[test]
fn status_says_how_long_the_uplink_is_down_and_what_waits() {
    use chrono::TimeZone as _;
    let now = chrono::Utc
        .with_ymd_and_hms(2026, 12, 15, 10, 0, 0)
        .unwrap();
    let ago = |secs| now - chrono::Duration::seconds(secs);
    // A file from before these fields, or a healthy link: nothing to say.
    let plain: UplinkHealth = serde_json::from_str(
        r#"{"url":"https://above","name":"studio","speaker":"senator::alice",
            "registration":{"state":"registered"},"at":"2026-12-15T09:00:00Z"}"#,
    )
    .unwrap();
    assert_eq!(plain, UplinkHealth::default());
    assert_eq!(plain.line(now, Locale::En), None);

    let mut down = UplinkHealth {
        disconnected_since: Some(ago(720)),
        consecutive_failures: 3,
        ..UplinkHealth::default()
    };
    assert_eq!(
        down.line(now, Locale::En).unwrap(),
        "uplink: down for 12m (3 failed tries in a row)"
    );
    down.pending_events = 7;
    down.oldest_pending_at = Some(ago(600));
    assert_eq!(
        down.line(now, Locale::En).unwrap(),
        "uplink: down for 12m (3 failed tries in a row); \
         7 events here wait for the uplink, the oldest from 10m ago"
    );
    assert_eq!(
        down.line(now, Locale::Zh).unwrap(),
        "上行：与上一级 Senate 的连接已断开 12m（连续失败 3 次）；本机有 7 个事件等待上行，最早的在 10m 前"
    );

    // Connected: only a backlog older than a pass or two is shown.
    let behind = UplinkHealth {
        pending_events: 1,
        oldest_pending_at: Some(ago(5)),
        ..UplinkHealth::default()
    };
    assert_eq!(behind.line(now, Locale::En), None);
    let behind = UplinkHealth {
        oldest_pending_at: Some(ago(120)),
        ..behind
    };
    assert_eq!(
        behind.line(now, Locale::En).unwrap(),
        "uplink: 1 event here waits for the uplink, from 2m ago"
    );
}

#[cfg(test)]
#[test]
fn the_brief_puts_the_senate_wide_agendas_first() {
    use senate_core::{AgendaRecord, AgendaSpec, AgendaState};
    let committee = CommitteeId::new("senate").unwrap();
    let brief =
        senate_core::Brief::from_events(committee, std::iter::empty::<&senate_core::Event>());
    let office = senate_core::api::AgendasPage {
        committee: CommitteeId::new("office").unwrap(),
        agendas: vec![AgendaRecord::new(
            AgendaSpec {
                name: Name::new("q1").unwrap(),
                title: "Ship M2".into(),
                state: AgendaState::Active,
                body: "Governance first".into(),
            },
            Name::new("wendell").unwrap(),
            None,
        )],
    };
    let en = brief_text(&brief, Some(&office), Locale::En);
    let senate_wide = en.find("## Senate Agenda (office)").unwrap();
    let own = en.find("# Brief: senate").unwrap();
    assert!(senate_wide < own, "{en}");
    assert!(
        en.contains("- **Ship M2** (`q1`): Governance first"),
        "{en}"
    );
    let zh = brief_text(&brief, Some(&office), Locale::Zh);
    assert!(zh.starts_with("## 全院议程 (office)"), "{zh}");
    // Nothing above the brief when office has nothing active, or is unreadable.
    assert!(brief_text(&brief, None, Locale::En).starts_with("# Brief: senate"));
}
