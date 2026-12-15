//! `senate spawn` and `senate session` subcommands.

use super::*;
use std::collections::BTreeMap;

#[derive(clap::Args)]
pub(super) struct SpawnArgs {
    #[arg(long, help = cli_help::locale().pick("为会话创建隔离的 Git 工作树。", "Create an isolated Git worktree for the session."))]
    worktree: Option<String>,
    #[arg(long, requires = "worktree", add = ArgValueCandidates::new(completion::base_refs), help = cli_help::locale().pick("新分支的起点（默认 HEAD）。", "Starting ref for the new branch (default HEAD)."))]
    base: Option<String>,
    #[arg(long, requires = "worktree", help = cli_help::locale().pick("工作树使用的分支（默认 feat/<name>）。", "Worktree branch (default feat/<name>)."))]
    branch: Option<String>,
    /// Reuse a spawn attempt UUIDv7 with the same arguments, within seven days.
    #[arg(long)]
    attempt_id: Option<String>,
    /// The coding agent to start. Must agree with --profile if both are given.
    #[arg(value_enum)]
    runtime: Option<HostedRuntime>,
    /// Use a named launch profile from this machine. See `senate session profiles`.
    #[arg(long, add = ArgValueCandidates::new(completion::profiles))]
    profile: Option<String>,
    /// The committee to seat it on (default: the one bound at --dir,
    /// else the one `senate committee where` shows for this directory).
    #[arg(long, add = ArgValueCandidates::new(completion::committees))]
    committee: Option<CommitteeId>,
    /// A role name such as reviewer. Defaults to the profile name or a runtime name and counter.
    #[arg(long)]
    alias: Option<SenatorName>,
    /// One-line duty for the new senator on the committee (shown in the brief and used by the Speaker to route questions).
    #[arg(long)]
    duty: Option<String>,
    /// Appoint the new senator as the committee chair.
    #[arg(long, conflicts_with = "secretary")]
    chair: bool,
    /// Appoint the new senator as a secretary of the Speaker’s desk.
    #[arg(long)]
    secretary: bool,
    /// The directory where the coding session will run.
    #[arg(long, default_value = ".")]
    dir: PathBuf,
    /// A first instruction for the new senator, sent once it is seated
    /// as an ordinary Senate request from you. It is never typed into
    /// the terminal.
    #[arg(long, conflicts_with = "prompt_file")]
    prompt: Option<String>,
    /// Like --prompt, read from a file.
    #[arg(long, value_name = "PATH")]
    prompt_file: Option<PathBuf>,
    /// Attach to the new terminal after it is ready. Requires a TTY.
    #[arg(short = 'a', long)]
    attach: bool,
    /// The compute node to start it on, as `senate machines` lists it
    /// (default: this machine). --dir is then a directory on that node.
    #[arg(long, value_name = "NAME", conflicts_with = "attach")]
    machine: Option<Name>,
    #[command(flatten)]
    model: ModelArgs,
    #[command(flatten)]
    acp: AcpArgs,
}

/// The runtime's own model, effort and speed for a hosted session. Omitted
/// choices leave the runtime's settings in control.
#[derive(Args)]
pub(super) struct ModelArgs {
    /// A model ID or family (e.g. astra). Claude Code resolves its own aliases.
    #[arg(long, add = ArgValueCandidates::new(completion::models))]
    model: Option<String>,
    /// Reasoning effort. Codex: low, medium, high, xhigh.
    /// Claude Code and agy also accept max.
    #[arg(long, add = ArgValueCandidates::new(completion::efforts))]
    effort: Option<String>,
    /// Codex only: its service tier, e.g. fast, ultrafast, flex, or default
    /// for standard speed. Codex judges the value.
    #[arg(long, add = ArgValueCandidates::new(completion::speeds))]
    speed: Option<String>,
}

/// How to start an ACP agent (`senate session acp`, `senate spawn acp`).
#[derive(Args, Debug, Default)]
pub(super) struct AcpArgs {
    /// ACP only: a known agent by name (agy, opencode, gemini, goose, pi).
    #[arg(long, value_name = "NAME", conflicts_with = "command", add = ArgValueCandidates::new(completion::acp_agents))]
    agent: Option<String>,
    /// ACP only: what the agent may do without asking: ask (default),
    /// auto_edits, allow_all or read_only.
    #[arg(long, value_name = "MODE", add = ArgValueCandidates::new(completion::permission_modes))]
    permission_mode: Option<senate_acp::PermissionMode>,
    /// ACP only: allow Senate's own MCP tools without asking.
    #[arg(long)]
    trust_senate_tools: bool,
    /// ACP only: the agent's command and arguments, after --.
    #[arg(last = true, num_args = 1.., value_name = "COMMAND")]
    command: Vec<String>,
}

impl From<AcpArgs> for crate::ipc::AcpLaunch {
    fn from(args: AcpArgs) -> Self {
        Self {
            command: args.command,
            agent: args.agent,
            permission_mode: args.permission_mode,
            trust_senate_tools: args.trust_senate_tools,
        }
    }
}

impl From<ModelArgs> for crate::ipc::HostedModel {
    fn from(args: ModelArgs) -> Self {
        Self::new(args.model, args.effort, args.speed)
    }
}

/// Whose review mode: one runtime's, one launch profile's, or with neither
/// the default for every runtime.
#[derive(clap::Args)]
pub(super) struct ReviewScopeArgs {
    /// The mode for this runtime's sessions (claude, codex or agy).
    #[arg(long, value_enum, conflicts_with = "profile")]
    runtime: Option<HostedRuntime>,
    /// The mode for sessions started from this launch profile.
    #[arg(long, add = ArgValueCandidates::new(completion::profiles))]
    profile: Option<String>,
}

impl From<ReviewScopeArgs> for crate::review_mode::ReviewScope {
    fn from(args: ReviewScopeArgs) -> Self {
        Self {
            runtime: args.runtime,
            profile: args.profile,
        }
    }
}

#[derive(Subcommand)]
pub(super) enum ReviewModeCmd {
    /// Set the mode: plan, manual, accept_edits or auto.
    Set {
        /// plan, manual, accept_edits or auto.
        #[arg(value_enum)]
        mode: crate::review_mode::ReviewMode,
        #[command(flatten)]
        scope: ReviewScopeArgs,
    },
    /// Remove the mode, leaving the next one in line to apply.
    Clear {
        #[command(flatten)]
        scope: ReviewScopeArgs,
    },
}

#[derive(Subcommand)]
pub(super) enum SessionCmd {
    /// List this machine's named launch profiles and when to use them.
    Profiles {
        /// Print JSON: each profile by name, as senate.toml has it.
        #[arg(long)]
        json: bool,
    },
    /// Show or set the review mode hosted sessions start in.
    ///
    /// The review mode is how much a hosted claude, codex or agy session
    /// may do before it asks you: `plan` (read and plan only), `manual`
    /// (ask before every edit and command), `accept_edits` (edits in the
    /// project go through, commands ask) or `auto` (the runtime's own
    /// reviewer decides). With none set, each runtime starts as its own
    /// settings say.
    ///
    /// It is yours alone. A launch profile's mode wins over its runtime's,
    /// which wins over the default; the daemon reads all three from
    /// senate.toml at every launch. A session, the chair or an MCP tool
    /// cannot name or change the mode a launch gets, and `set` and `clear`
    /// are refused when a coding agent runs them. No mode here skips
    /// review altogether.
    ///
    /// A session keeps the mode it started in when it is restored or
    /// replaced; a change applies to sessions started after it.
    #[command(
        name = "review-mode",
        after_help = "Examples:
  senate session review-mode                       What is set, and what runs
  senate session review-mode set plan              The default for every runtime
  senate session review-mode set auto --runtime codex
  senate session review-mode set manual --profile review
  senate session review-mode clear --runtime codex"
    )]
    ReviewMode {
        #[command(subcommand)]
        action: Option<ReviewModeCmd>,
        /// Print JSON: what is set, and what each runtime starts in.
        #[arg(long)]
        json: bool,
    },
    /// Start fresh: remove what ended sessions left behind, in one go.
    ///
    /// For every senator that is dead it removes the seat on each
    /// committee, frees its aliases there (so they can be given again),
    /// drops the messages queued for it, and forgets its session record.
    /// It archives the open threads nobody is left to act on: a permission
    /// notice whose session ended, a question to senators who are all
    /// gone, a thread whose asker and addressees are all gone, and with
    /// --older-than any thread in which nothing was said for that long.
    ///
    /// A senator is dead when it is a coding session's own identity that
    /// you run, none of its sessions is live or paused anywhere, no
    /// terminal of it runs, and its last activity is older than
    /// --ended-for. A person, the Speaker and a named agent never are; a
    /// dead chair or secretary is listed and removed only with
    /// --include-roles.
    ///
    /// Nothing is deleted from the log. Removing a seat, freeing an alias
    /// and archiving a thread are events and registry changes the server
    /// records, each the same one `senate senator unseat`, `senate senator
    /// unalias` and an archive make, so everything said stays readable and
    /// searchable, and the server refuses what you may not do. A forgotten
    /// session stays in `senate session history`, `session show` and
    /// search whenever it has a transcript; it is no longer listed, attached to or
    /// restored as it stands (`senate senator seat <id> --committee <c>`,
    /// then `senate session resume <id>`, brings one back). It never
    /// stops a running session, touches a running terminal or removes a
    /// committee.
    ///
    /// On a terminal it shows the plan and asks once; applying takes one
    /// authentication for the whole run. What changed between the plan
    /// and its approval is left alone, and anything that fails is listed:
    /// running it again finishes the rest. `senate setup clean` is the
    /// other half: saved branch copies and records that expired on this
    /// machine.
    #[command(after_help = "Examples:
  senate session cleanup --dry-run             What it would do, by committee
  senate session cleanup                       Show the plan, ask once, apply
  senate session cleanup --committee api-test  One committee only
  senate session cleanup --older-than 2d       Archive threads quiet for 2 days
  senate session cleanup --keep nous::main     Leave that senator as it is
  senate session cleanup --ended-for 0s --include-roles
                                       Every dead senator, chairs too")]
    Cleanup(cli_cleanup::Cleanup),
    /// Run an Agent Client Protocol agent here as a Senate session.
    ///
    /// Opens an inline terminal UI: replies stream into the terminal's own
    /// scrollback, permission requests are answered in place (or from
    /// `senate session approve` and the app), and Senate's messages arrive
    /// between turns. Without a command, runs the named --agent or the
    /// first known ACP agent on PATH. `senate spawn acp` hosts one instead.
    #[command(after_help = "Examples:
  senate session acp                     The first known ACP agent on PATH
  senate session acp --agent opencode    A known agent (see --list-agents)
  senate session acp -- agy acp          Any ACP agent's command
  senate session acp --permission-mode auto_edits -- gemini --experimental-acp")]
    Acp {
        #[command(flatten)]
        launch: AcpArgs,
        /// List the known ACP agents and whether each is on PATH.
        #[arg(long)]
        list_agents: bool,
        /// The session key a terminal host passes (internal).
        #[arg(long, hide = true)]
        session: Option<String>,
        /// Reopen the recorded session (internal, with --session).
        #[arg(long, hide = true, requires = "session")]
        resume: bool,
    },
    /// Reauthorize a privileged native seat for its current verified process.
    Authorize {
        /// The native session ID awaiting reauthorization.
        session_id: String,
    },
    /// Repair two agy conversation records for one hosted terminal.
    Rebind {
        /// The original senator by name or role, or the terminal's host ID.
        #[arg(add = ArgValueCandidates::new(completion::sessions))]
        host: String,
        /// The live senator that should own this terminal, by name or role.
        #[arg(long, add = ArgValueCandidates::new(completion::sessions))]
        to: String,
    },
    /// List past sessions or search their conversations.
    History {
        /// Restrict history to this committee.
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Search conversation text, commands and paths.
        #[arg(long)]
        search: Option<String>,
        /// Print JSON: one array of every session (or search hit).
        #[arg(long)]
        json: bool,
    },
    /// Read a past conversation.
    Show {
        /// Session ID, name, alias or role (chair, committee::chair, secretary, speaker).
        #[arg(add = ArgValueCandidates::new(completion::history))]
        session: String,
        /// Print JSON: one array of the conversation's items, with no pager.
        #[arg(long)]
        json: bool,
    },
    /// List this machine's hosted sessions.
    ///
    /// Each session's name (`committee::alias`, else its senator),
    /// committee, runtime, model, state, uptime, who is at its terminal,
    /// and directory.
    List {
        /// Only local sessions available on demand.
        #[arg(long, conflicts_with_all=["running","machine","all_machines"])]
        hibernated: bool,
        /// Only local sessions with a resident terminal.
        #[arg(long, conflicts_with_all=["machine","all_machines"])]
        running: bool,
        /// List hosted sessions on this paired machine. Without it (and
        /// without --local, --all-machines or --json), `[remote]
        /// default_machine` in senate.toml when set.
        #[arg(long, conflicts_with = "all_machines", add = ArgValueCandidates::new(remote_cli::complete_machines))]
        machine: Option<Name>,
        /// List this machine's sessions, ignoring `[remote] default_machine`.
        #[arg(long, conflicts_with_all = ["machine", "all_machines"])]
        local: bool,
        /// List this machine and every paired machine.
        #[arg(long)]
        all_machines: bool,
        /// Include stopped hosted sessions.
        #[arg(long)]
        all: bool,
        /// Print JSON: this machine's sessions as the daemon reports them.
        #[arg(long, conflicts_with_all = ["machine", "all_machines"])]
        json: bool,
    },
    /// Release an idle session without requesting a checkpoint turn.
    Hibernate {
        /// Session name, alias or role (for example, committee::chair).
        #[arg(add = ArgValueCandidates::new(completion::sessions))]
        senator: String,
    },
    /// Wake the same native conversation without a resume prompt.
    Wake {
        /// Session name, alias or role (for example, committee::chair).
        #[arg(add = ArgValueCandidates::new(completion::sessions))]
        senator: String,
    },
    /// Stop hosted sessions, to resume them later where they were.
    ///
    /// A graceful stop asks each session to leave a short checkpoint
    /// (unless `auto_checkpoint = false` in senate.toml) and waits up to
    /// 30 s for it (--timeout changes that). When it leaves none, Senate
    /// records its own zero-token snapshot: branch, commit, last commit
    /// subject, `.senate/` notes if present.
    /// Then the terminal is asked to end, then killed, and `senate session
    /// resume` brings it back in the same conversation. A session someone
    /// typed into in the last 5 minutes is skipped unless --force.
    ///
    /// --force stops at once, without waiting for a checkpoint (the snapshot
    /// is still taken).
    #[command(after_help = "Examples:
  senate session stop reviewer           Stop one, by alias or committee::alias
  senate session stop --committee refund-v2
  senate session stop --idle             Stop each one nobody is attached to
  senate session stop --all --dry-run    Show what would be stopped
  senate session stop reviewer --force   Stop now, without waiting")]
    Stop {
        /// Sessions by name, alias or role (chair, committee::chair, secretary, speaker).
        #[arg(required_unless_present_any = ["idle", "all", "committee"], add = ArgValueCandidates::new(completion::sessions))]
        names: Vec<String>,
        /// Every running session nobody is attached to.
        #[arg(long, conflicts_with_all = ["names", "all", "committee"])]
        idle: bool,
        /// Every running session.
        #[arg(long, conflicts_with_all = ["names", "committee"])]
        all: bool,
        /// Every running session on this committee.
        #[arg(long, conflicts_with = "names", add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("停止并移除干净且已合并的托管工作树，不等待检查点（--force 可丢弃修改）。", "Stop without waiting for a checkpoint and remove a clean, merged managed worktree (--force discards changes)."))]
        cleanup_worktree: bool,
        /// Stop now, without waiting for a checkpoint, even a session typed
        /// into in the last 5 minutes or with a viewer attending it.
        #[arg(short, long)]
        force: bool,
        /// List what would be stopped, and stop nothing.
        #[arg(long)]
        dry_run: bool,
        /// Seconds to wait for each session's checkpoint (default 30).
        #[arg(long, value_name = "SECS", conflicts_with = "force")]
        timeout: Option<u64>,
    },
    /// Make the terminal a hosted session is attached in ring and flash its
    /// title, to find the panel that holds it.
    ///
    /// Only that terminal's title and bell are touched, for a few seconds;
    /// nothing reaches the agent's screen or input. A refused `senate
    /// attach` does the same.
    #[command(after_help = "Examples:
  senate session find senate::main    Which panel holds it?")]
    Find {
        /// The senator's alias (`committee::alias` for one on one
        /// committee) or primary name.
        #[arg(add = ArgValueCandidates::new(completion::hosted_names))]
        senator: AliasName,
    },
    /// Answer the permission prompt waiting in a hosted session's terminal,
    /// without attaching.
    ///
    /// Answered as you would in the terminal: Codex through its
    /// app-server, Claude Code by choosing the option of its permission
    /// dialog. A prompt Senate only saw on the screen is not answered this
    /// way: attach to it. The answer is noted in the committee log. Refused
    /// from inside a coding session (an agent cannot approve prompts).
    #[command(after_help = "Examples:
  senate session approve reviewer            Allow it once
  senate session approve reviewer --always   Allow it for the session
  senate session approve reviewer --deny     Refuse it
  senate session approve --once              The only prompt waiting")]
    Approve {
        /// Name, alias or role (chair, committee::chair, secretary, speaker).
        /// Without one, answer the only session with a prompt waiting. Give
        /// --once, --always or --deny, and the command prints the prompt first.
        #[arg(add = ArgValueCandidates::new(completion::sessions))]
        senator: Option<String>,
        /// Allow it this once (the default).
        #[arg(long, conflicts_with_all = ["always", "deny"])]
        once: bool,
        /// Allow it, and stop asking for the same thing this session.
        #[arg(long, conflicts_with = "deny")]
        always: bool,
        /// Refuse it.
        #[arg(long)]
        deny: bool,
    },
    /// Former name of the graceful `session stop`; kept for scripts.
    #[command(hide = true)]
    Pause {
        #[command(flatten)]
        which: PauseSelection,
        /// Pause even a session typed into in the last 5 minutes, or with a
        /// viewer attending it.
        #[arg(long)]
        force: bool,
        /// List what would be paused, and pause nothing.
        #[arg(long)]
        dry_run: bool,
        /// Seconds to wait for each session's checkpoint (default 30).
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
    },
    /// Checkpoint, stop, and restart the same hosted sessions.
    Restart {
        /// Running sessions by name, alias, or role.
        #[arg(required_unless_present = "all_outdated", add = ArgValueCandidates::new(completion::sessions))]
        names: Vec<String>,
        /// Select every running host that needs a protocol upgrade.
        #[arg(long, conflicts_with = "names")]
        all_outdated: bool,
        /// Restart despite recent typing or an active or unknown turn.
        #[arg(long)]
        force: bool,
        /// Show the selection and activity checks without restarting.
        #[arg(long)]
        dry_run: bool,
    },
    /// Resume stopped hosted sessions in the same conversation.
    ///
    /// Each is reopened in a detached Senate-owned terminal, then sent a
    /// note pointing at its last checkpoint. By name, any stopped session
    /// is resumed, however it stopped; --all and --committee resume only
    /// those a graceful stop left. With no name and no --all or
    /// --committee, choose one from a list (in a terminal).
    #[command(after_help = "Examples:
  senate session resume reviewer
  senate session resume reviewer --attach
  senate session resume --all")]
    Resume {
        #[command(flatten)]
        which: PauseSelection,
        /// List what would be resumed, and resume nothing.
        #[arg(long)]
        dry_run: bool,
        /// Attach to the resumed terminal once it is ready (one session;
        /// requires a TTY).
        #[arg(short = 'a', long, conflicts_with = "dry_run")]
        attach: bool,
    },
    /// Former name of `session resume` for a stopped session; kept for
    /// scripts.
    #[command(hide = true)]
    Restore {
        /// Name, alias or role (chair, committee::chair, secretary, speaker).
        #[arg(add = ArgValueCandidates::new(completion::sessions))]
        senator: String,
        /// Attach to the new terminal after it is ready. Requires a TTY.
        #[arg(short = 'a', long)]
        attach: bool,
        #[command(flatten)]
        model: ModelArgs,
    },
    /// Start a fresh hosted session in a senator's place and hand it the
    /// seat.
    ///
    /// The new session has the same runtime, directory and committee. Once
    /// it is seated and connected it takes the old seat's alias on the
    /// committee, its duty, its place among the desk workers, the chair if
    /// the old seat held it, and its open questions and requests (each
    /// handed over in its own thread); then the old session is stopped and
    /// unseated. Each step is reported. If one fails, the command says
    /// where; run it again to resume from there. If starting the new session
    /// fails, nothing is handed over.
    #[command(after_help = "Examples:
  senate session replace reviewer
  senate session replace reviewer --prompt 'Pick up the gateway review'
  senate session replace refund-v2::reviewer --model opus --effort high")]
    Replace {
        /// Name, alias or role (chair, committee::chair, secretary, speaker).
        #[arg(add = ArgValueCandidates::new(completion::sessions))]
        senator: String,
        /// A first instruction for the new session, sent once the seat is
        /// handed over, as an ordinary Senate request from you.
        #[arg(long, conflicts_with = "prompt_file")]
        prompt: Option<String>,
        /// Like --prompt, read from a file.
        #[arg(long, value_name = "PATH")]
        prompt_file: Option<PathBuf>,
        /// Each given replaces the old session's for the new one.
        /// Attach to the new terminal after it is ready. Requires a TTY.
        #[arg(short = 'a', long)]
        attach: bool,
        #[command(flatten)]
        model: ModelArgs,
    },
    /// Stop terminal hosts that no session owns, and clear ended hosts'
    /// leftovers.
    Prune,
}

/// Which sessions graceful `session stop` and `resume` are for.
#[derive(Args)]
pub(super) struct PauseSelection {
    /// Sessions by name, alias or role (chair, committee::chair, secretary, speaker).
    #[arg(add = ArgValueCandidates::new(completion::sessions))]
    names: Vec<String>,
    /// Every one.
    #[arg(long, conflicts_with_all = ["names", "committee"])]
    all: bool,
    /// Every one on this committee.
    #[arg(long, conflicts_with = "names", add = ArgValueCandidates::new(completion::committees))]
    committee: Option<CommitteeId>,
}

/// The committee `senate spawn` seats on: `--committee`; else, with
/// `--dir` elsewhere, the one bound there; else this directory's. When
/// `--dir` binds none, says on stderr which committee was used instead.
async fn spawn_committee(
    named: Option<CommitteeId>,
    dir: &std::path::Path,
) -> anyhow::Result<CommitteeId> {
    if named.is_some() {
        return committee_here(named).await;
    }
    let same = |a: &std::path::Path, b: &std::path::Path| {
        a.canonicalize()
            .ok()
            .is_some_and(|a| b.canonicalize().ok() == Some(a))
    };
    let cwd = std::env::current_dir()?;
    if same(dir, &cwd) {
        return committee_here(None).await;
    }
    let (paths, settings) = settings_here();
    if let Some(committee) = binding::directory_committee(&paths, dir, &settings).await {
        return Ok(committee);
    }
    let committee = committee_here(None).await?;
    eprintln!(
        "{}",
        cli_locale().pick(
            format!(
                "{} 没有绑定委员会；按当前目录，坐到 {committee}（用 --committee 选别的）。",
                dir.display()
            ),
            format!(
                "{} is bound to no committee; seated on {committee}, this directory's \
                 (--committee chooses another).",
                dir.display()
            ),
        )
    );
    Ok(committee)
}

/// The committee a message to `to` goes to: `--committee`, else this
/// directory's; with neither, the one committee where `to` is an alias,
/// said on stderr so it is never a surprise. Otherwise the error names the
/// committees to choose from. Whether it was found that way, so the
/// commands suggested after name it.
pub(super) async fn committee_for(
    paths: &Paths,
    named: Option<CommitteeId>,
    to: &str,
    locale: Locale,
) -> anyhow::Result<(CommitteeId, bool)> {
    let unbound = match committee_here(named).await {
        Ok(committee) => return Ok((committee, false)),
        Err(error) => error,
    };
    let candidates = match to.parse::<SenatorName>() {
        Ok(alias) => match daemon_call::<KnownAliases>(paths, &Request::Aliases).await {
            Ok(KnownAliases::Scoped(table)) => {
                let mut committees: Vec<CommitteeId> = table
                    .matches(&alias)
                    .into_iter()
                    .map(|q| q.committee)
                    .collect();
                committees.dedup();
                committees
            }
            _ => Vec::new(),
        },
        // `*`, `speaker`, a qualified name: not an alias to look up.
        Err(_) => Vec::new(),
    };
    match candidates.as_slice() {
        [committee] => {
            eprintln!(
                "{}",
                locale.pick(
                    format!("在委员会 {committee} 上（{to} 是那里的别名）"),
                    format!("on committee {committee} (where {to} is an alias)"),
                )
            );
            Ok((committee.clone(), true))
        }
        [] => Err(unbound),
        several => {
            let list = several
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            Err(anyhow::anyhow!(locale.pick(
                format!("{to} 是多个委员会上的别名：{list}。用 --committee 选一个。"),
                format!("{to} is an alias on more than one committee: {list}. Choose one with --committee."),
            )))
        }
    }
}

/// The sessions of this machine, as
/// `senate watch` shows them: `senate session list`' rows, each named as
/// a command takes it.
pub(super) async fn hosted_sessions(
    paths: &Paths,
    committees: &[CommitteeId],
    verbose: bool,
) -> anyhow::Result<Vec<crate::host::view::Session>> {
    let (sessions, roles, approvals) = tokio::join!(
        daemon_call::<ipc::SessionsReply>(paths, &Request::Sessions),
        daemon_call::<ipc::DeskReply>(paths, &Request::Desk { set: None }),
        daemon_call::<ipc::ApprovalsReply>(paths, &Request::Approvals),
    );
    let sessions = sessions?;
    let private_committees = sessions.private_committees.clone();
    let mut tiles = cli_attach::local_watch_tiles(
        sessions,
        &roles.map(|r| r.secretaries).unwrap_or_default(),
        approvals.ok(),
        committees,
        verbose,
    );
    cli_attach::filter_private_tiles(
        &mut tiles,
        &private_committees,
        crate::config::hide_private_enabled(&paths.config()),
    );
    Ok(tiles)
}

/// `spawn` and `restore`: stdout carries the senator's name alone, for a
/// script to capture; a person at a terminal is also told the next step.
/// What an interactive command names: a bare alias several agents have is
/// the person's to pick among its candidates, even when one is on their
/// own committee. Anything else goes to the daemon as written.
pub(super) fn pick_alias(name: AliasName) -> anyhow::Result<AliasName> {
    if name.committee.is_some() || name.alias.is_session_name() {
        return Ok(name);
    }
    let paths = Paths::from_env()?;
    let known: KnownAliases = runtime(false)?
        .block_on(ipc::request(
            &paths.socket(),
            &Request::Aliases,
            Duration::from_secs(1),
            Duration::from_secs(2),
        ))
        .with_context(|| format!("look up alias {name}"))?;
    match known.resolve(&name, None) {
        AliasMatch::Ambiguous { candidates, .. } => {
            let chosen = choose_alias(&name, candidates)?;
            Ok(AliasName::bare(chosen.primary))
        }
        _ => Ok(name),
    }
}

fn resolve_session_roles(paths: &Paths, names: Vec<String>) -> anyhow::Result<Vec<String>> {
    names
        .into_iter()
        .map(|name| {
            Ok(session_role::resolve(paths, &name)?
                .map_or(name, |holder| holder.primary.to_string()))
        })
        .collect()
}

fn session_senator(paths: &Paths, written: &str) -> anyhow::Result<AliasName> {
    if let Some(holder) = session_role::resolve(paths, written)? {
        return Ok(AliasName::bare(holder.primary));
    }
    pick_alias(written.parse()?)
}

/// `senate session stop --force` (or `--cleanup-worktree`): stops each
/// chosen session at once as the daemon's `Stop` does, one after another,
/// and says what it left and why. Fails when any stop failed.
async fn stop_sessions(
    paths: &Paths,
    selector: &crate::sessions::StopSelector,
    cleanup_worktree: bool,
    force: bool,
    dry_run: bool,
    locale: Locale,
) -> anyhow::Result<()> {
    let reply: crate::ipc::SessionsReply = daemon_call(paths, &Request::Sessions).await?;
    let crate::sessions::StopPlan { stop, kept } =
        crate::sessions::select_for_stop_or_cleanup(&reply.rows, selector, force, cleanup_worktree)
            .map_err(anyhow::Error::msg)?;
    for (row, ago) in &kept {
        eprintln!(
            "{}",
            locale.pick(
                format!(
                    "跳过 {}：{} 秒前有人在它的终端输入（加 --force 也停止）",
                    row.label(),
                    ago
                ),
                format!(
                    "skipped {}: someone typed into it {ago}s ago (--force stops it too)",
                    row.label()
                ),
            )
        );
    }
    if dry_run {
        for row in &stop {
            println!(
                "{}",
                locale.pick(
                    format!("将停止 {}", row.label()),
                    format!("would stop {}", row.label())
                )
            );
        }
        return Ok(());
    }
    let session = ipc::caller_selector(&paths.socket()).await?;
    let mut failed = 0;
    for row in &stop {
        let request = Request::Stop {
            session: session.clone(),
            senator: AliasName::bare(row.primary.clone()),
            cleanup_worktree,
            force,
        };
        let result: Result<StopReply, _> = ipc::request(
            &paths.socket(),
            &request,
            Duration::from_secs(1),
            crate::host::REQUEST_TIMEOUT,
        )
        .await;
        match result {
            Ok(reply) => {
                println!(
                    "{}",
                    locale.pick(
                        format!("已停止 {}", row.label()),
                        format!("stopped {}", row.label())
                    )
                );
                if let Some(message) = reply.worktree_result {
                    eprintln!("{message}");
                }
                if reply.audit_pending {
                    eprintln!(
                        "{}",
                        locale.pick(
                            "停止记录已排队，稍后写入委员会日志。",
                            "The stop note is queued for the committee log."
                        )
                    );
                }
            }
            Err(error) => {
                failed += 1;
                eprintln!("{}: {error}", row.label());
            }
        }
    }
    if stop.is_empty() && kept.is_empty() {
        println!(
            "{}",
            locale.pick("没有要停止的会话。", "No session to stop.")
        );
    }
    // A session asked for by name and left running is a failure; `--idle`
    // and `--all` only report what they skipped.
    if matches!(selector, crate::sessions::StopSelector::Named(_)) {
        failed += kept.len();
    }
    anyhow::ensure!(failed == 0, "{failed} session(s) could not be stopped");
    Ok(())
}

/// What a graceful `session stop` (or, `resume`, `session resume`) is for:
/// the names given,
/// each resolved as `attach` resolves one (an alias several agents have is
/// the person's to pick), a committee, or all; with none, the session the
/// person picks from the eligible ones. `None` when the person cancels.
fn pause_selector(
    which: PauseSelection,
    resume: bool,
) -> anyhow::Result<Option<crate::sessions::StopSelector>> {
    use crate::sessions::StopSelector;
    if which.all {
        return Ok(Some(StopSelector::All));
    }
    if let Some(committee) = which.committee {
        return Ok(Some(StopSelector::Committee(committee)));
    }
    if which.names.is_empty() {
        let paths = Paths::from_env()?;
        let rt = runtime(false)?;
        let reply: crate::ipc::SessionsReply =
            rt.block_on(daemon_call(&paths, &Request::Sessions))?;
        let eligible: Vec<crate::ipc::SessionRow> = reply
            .rows
            .into_iter()
            .filter(|r| r.is_running() != resume)
            .collect();
        let locale = cli_locale();
        anyhow::ensure!(
            !eligible.is_empty(),
            "{}",
            if resume {
                locale.pick(
                    "没有已停止的托管会话；`senate session list --all` 列出它们。",
                    "no hosted session is stopped; `senate session list --all` lists them",
                )
            } else {
                locale.pick(
                    "没有运行中的托管会话；`senate session list` 列出它们。",
                    "no hosted session is running; `senate session list` lists them",
                )
            }
        );
        let command = if resume {
            "senate session resume"
        } else {
            "senate session stop"
        };
        require_picker_terminal(command, &eligible, true)?;
        let locale = cli_locale();
        let prompt = if resume {
            locale.pick("要恢复哪个会话？", "Resume which session?")
        } else {
            locale.pick("要停止哪个会话？", "Stop which session?")
        };
        return Ok(rt
            .block_on(crate::host::pick_in(
                &session_choices(&eligible, locale),
                prompt,
                locale,
            ))?
            .map(|primary| StopSelector::Named(vec![primary.to_string()])));
    }
    let mut names = Vec::new();
    let paths = Paths::from_env()?;
    for name in which.names {
        names.push(session_senator(&paths, &name)?.to_string());
    }
    Ok(Some(StopSelector::Named(names)))
}

/// How long one graceful stop may take the daemon: its checkpoint wait,
/// the snapshot, the stop, and room for the notes.
fn pause_request_timeout(timeout: Option<u64>) -> Duration {
    Duration::from_secs(timeout.unwrap_or(crate::ipc::PAUSE_TIMEOUT_SECS) + 60)
}

/// The graceful `senate session stop` (and the hidden `pause`): stops each
/// chosen session after its checkpoint, all at once, recorded so that
/// `resume` brings it back, and says what it left and why. Fails when any
/// stop failed, or a session named was skipped.
async fn pause_sessions(
    paths: &Paths,
    selector: &crate::sessions::StopSelector,
    force: bool,
    dry_run: bool,
    timeout: Option<u64>,
    locale: Locale,
) -> anyhow::Result<()> {
    let reply: crate::ipc::SessionsReply = daemon_call(paths, &Request::Sessions).await?;
    let crate::sessions::StopPlan { stop, kept } =
        crate::sessions::select_for_stop(&reply.rows, selector, force)
            .map_err(anyhow::Error::msg)?;
    for (row, ago) in &kept {
        eprintln!(
            "{}",
            locale.pick(
                format!(
                    "跳过 {}：{} 秒前有人在它的终端输入（加 --force 立即停止）",
                    row.label(),
                    ago
                ),
                format!(
                    "skipped {}: someone typed into it {ago}s ago (--force stops it at once)",
                    row.label()
                ),
            )
        );
    }
    if stop.is_empty() && kept.is_empty() {
        println!(
            "{}",
            locale.pick("没有要停止的会话。", "No session to stop.")
        );
    }
    // The daemon stops with a checkpoint only on a session's own machine.
    let here = crate::remote::local_machine_name(paths);
    let (stop, away): (Vec<_>, Vec<_>) = stop
        .into_iter()
        .partition(|row| machine_route::elsewhere(row, &here).is_none());
    for row in &away {
        let machine = machine_route::elsewhere(row, &here).unwrap_or_default();
        eprintln!(
            "{}",
            machine_route::graceful_stop_elsewhere(&row.label(), machine, locale)
        );
    }
    let named = matches!(selector, crate::sessions::StopSelector::Named(_));
    if dry_run {
        for row in &stop {
            println!(
                "{}",
                locale.pick(
                    format!("将停止 {}", row.label()),
                    format!("would stop {}", row.label())
                )
            );
        }
        return Ok(());
    }
    let pauses = stop.iter().map(|row| async move {
        let request = Request::Pause {
            senator: AliasName::bare(row.primary.clone()),
            force,
            timeout_secs: timeout,
        };
        let result: Result<crate::ipc::PauseReply, _> = ipc::request(
            &paths.socket(),
            &request,
            Duration::from_secs(1),
            pause_request_timeout(timeout),
        )
        .await;
        (row, result)
    });
    let mut failed = 0;
    for (row, result) in futures::future::join_all(pauses).await {
        match result {
            Ok(reply) => println!("{}", render_graceful_stop(&row.label(), &reply, locale)),
            Err(error) => {
                failed += 1;
                eprintln!("{}: {error}", row.label());
            }
        }
    }
    if named {
        failed += kept.len() + away.len();
    }
    anyhow::ensure!(failed == 0, "{failed} session(s) could not be stopped");
    Ok(())
}

/// One line for a graceful stop: which checkpoint stands for the session.
fn render_graceful_stop(label: &str, reply: &crate::ipc::PauseReply, locale: Locale) -> String {
    match (reply.checkpoint, reply.snapshot, locale) {
        (Some(seq), false, Locale::Zh) => format!("已停止 {label}（检查点 seq {seq}）"),
        (Some(seq), false, Locale::En) => format!("stopped {label} (checkpoint seq {seq})"),
        (Some(seq), true, Locale::Zh) => format!("已停止 {label}（自动快照 seq {seq}）"),
        (Some(seq), true, Locale::En) => format!("stopped {label} (snapshot seq {seq})"),
        (None, _, Locale::Zh) => format!("已停止 {label}（没有检查点）"),
        (None, _, Locale::En) => format!("stopped {label} (no checkpoint)"),
    }
}

/// `senate session resume`: resumes each chosen paused session, one after
/// another. Fails when any could not be resumed.
async fn resume_sessions(
    paths: &Paths,
    selector: &crate::sessions::StopSelector,
    dry_run: bool,
    attach: bool,
    locale: Locale,
) -> anyhow::Result<()> {
    // By name: any stopped session, paused or not (the daemon says when it
    // runs already). A sweep: only those a graceful stop left paused.
    let chosen: Vec<(String, AliasName)> = match selector {
        crate::sessions::StopSelector::Named(names) => names
            .iter()
            .map(|name| Ok((name.clone(), name.parse()?)))
            .collect::<anyhow::Result<_>>()?,
        _ => {
            let reply: crate::ipc::SessionsReply = daemon_call(paths, &Request::Sessions).await?;
            // A sweep resumes this machine's own: the daemon resumes a
            // session only on the machine that has it.
            let here = crate::remote::local_machine_name(paths);
            crate::sessions::select_for_resume(&reply.rows, selector)
                .map_err(anyhow::Error::msg)?
                .into_iter()
                .filter(|row| match machine_route::elsewhere(row, &here) {
                    Some(machine) => {
                        let label = row.label();
                        eprintln!(
                            "{}",
                            machine_route::only_on_its_machine(
                                &label,
                                machine,
                                &format!("senate session resume {label}"),
                                locale,
                            )
                        );
                        false
                    }
                    None => true,
                })
                .map(|row| (row.label(), AliasName::bare(row.primary.clone())))
                .collect()
        }
    };
    anyhow::ensure!(
        !attach || chosen.len() <= 1,
        "{}",
        locale.pick("--attach 只能用于一个会话。", "--attach takes one session.")
    );
    let mut attach_to = None;
    if chosen.is_empty() {
        println!(
            "{}",
            locale.pick("没有要恢复的会话。", "No session to resume.")
        );
    }
    let mut failed = 0;
    for (label, senator) in chosen {
        if dry_run {
            println!(
                "{}",
                locale.pick(
                    format!("将恢复 {}", label.clone()),
                    format!("would resume {}", label.clone())
                )
            );
            continue;
        }
        let request = Request::Resume { senator };
        let result: Result<crate::ipc::ResumeReply, _> = ipc::request(
            &paths.socket(),
            &request,
            Duration::from_secs(1),
            REPLACE_TIMEOUT,
        )
        .await;
        match result {
            Ok(reply) => {
                println!(
                    "{}",
                    match (reply.checkpoint, locale) {
                        (Some(seq), Locale::Zh) =>
                            format!("已恢复 {}（检查点 seq {seq}）", label.clone()),
                        (Some(seq), Locale::En) =>
                            format!("resumed {} (checkpoint seq {seq})", label.clone()),
                        (None, Locale::Zh) => format!("已恢复 {}", label.clone()),
                        (None, Locale::En) => format!("resumed {}", label.clone()),
                    }
                );
                if attach {
                    attach_to = reply.session_id.map(|id| (id, label.clone()));
                }
            }
            Err(error) => {
                failed += 1;
                let error = machine_route::explain_elsewhere(
                    paths,
                    &label,
                    &format!("senate session resume {label}"),
                    error.into(),
                )
                .await;
                eprintln!("{label}: {error:#}");
            }
        }
    }
    anyhow::ensure!(failed == 0, "{failed} session(s) could not be resumed");
    if let Some((session_id, label)) = attach_to {
        use std::io::Write as _;
        std::io::stdout().flush()?;
        return attach_launched(paths, session_id, &label).await;
    }
    Ok(())
}

async fn restart_hosts(
    paths: &Paths,
    names: Vec<String>,
    all_outdated: bool,
    force: bool,
    dry_run: bool,
) -> anyhow::Result<()> {
    use crate::sessions::{StopSelector, TYPED_WINDOW_SECS, select_for_stop};
    let sessions: ipc::SessionsReply = daemon_call(paths, &Request::Sessions).await?;
    let rows: Vec<_> = if all_outdated {
        sessions
            .rows
            .iter()
            .filter(|row| {
                row.is_running()
                    && row
                        .host_health
                        .as_ref()
                        .is_some_and(|health| health.outdated)
            })
            .collect()
    } else {
        select_for_stop(&sessions.rows, &StopSelector::Named(names), true)
            .map_err(anyhow::Error::msg)?
            .stop
    };
    let locale = BridgeConfig::locale_at(&paths.config());
    if rows.is_empty() {
        println!(
            "{}",
            locale.pick("没有运行中的旧版宿主终端。", "No running outdated hosts.")
        );
    }
    let mut failures = 0;
    let here = crate::remote::local_machine_name(paths);
    for row in rows {
        let label = row.label();
        // The daemon restarts a terminal only on the machine that has it:
        // one named here fails, a sweep leaves it to its own machine.
        if let Some(machine) = machine_route::elsewhere(row, &here) {
            eprintln!(
                "{}",
                machine_route::only_on_its_machine(
                    &label,
                    machine,
                    &format!("senate session restart {label}"),
                    locale,
                )
            );
            failures += usize::from(!all_outdated);
            continue;
        }
        let busy = row.working
            || row
                .typed_secs_ago
                .is_some_and(|age| age < TYPED_WINDOW_SECS);
        if busy && !force {
            eprintln!(
                "{}",
                locale.pick(
                    format!("{label}：刚刚有输入或正在工作中。使用 --force 强制重启。"),
                    format!("{label}: recently typed into or working. Use --force to restart."),
                )
            );
            failures += 1;
            continue;
        }
        if dry_run {
            println!(
                "{}",
                locale.pick(
                    format!("{label}：将请求记录检查点并重启终端"),
                    format!("{label}: would request a checkpoint and restart the terminal"),
                )
            );
            continue;
        }
        let request = Request::RestartHost {
            senator: AliasName::bare(row.primary.clone()),
            host: row.host_id.clone(),
            force,
        };
        match ipc::request::<ipc::RestartHostReply>(
            &paths.socket(),
            &request,
            Duration::from_secs(1),
            REPLACE_TIMEOUT,
        )
        .await
        {
            Ok(reply) => {
                let checkpoint = reply.checkpoint.map_or_else(
                    || locale.pick("无新检查点", "no new checkpoint").to_owned(),
                    |seq| locale.pick(format!("检查点 {seq}"), format!("checkpoint {seq}")),
                );
                let conversation = if reply.started_empty {
                    locale.pick(
                        "未找到已保存的 Claude 对话记录；已使用同一 ID 空启动",
                        "no saved Claude transcript; started empty under the same ID",
                    )
                } else {
                    locale.pick(
                        "已恢复保存的运行时对话",
                        "restored saved runtime conversation",
                    )
                };
                println!(
                    "{}",
                    locale.pick(
                        format!(
                            "{label}：已重启同一席位（{checkpoint}；{conversation}）。未发送草稿、终端屏幕、待处理对话框和进行中的轮次不会保留。"
                        ),
                        format!(
                            "{label}: restarted same seat ({checkpoint}; {conversation}). Unsent drafts, terminal screen, pending dialogs and in-flight turns do not carry over."
                        ),
                    )
                );
            }
            Err(error) => {
                eprintln!("{label}: {error}");
                failures += 1;
            }
        }
    }
    anyhow::ensure!(
        failures == 0,
        "{}",
        locale.pick(
            format!("{failures} 个会话未能重启"),
            format!("{failures} session(s) could not be restarted"),
        )
    );
    Ok(())
}

/// `senate session approve` with no name: the one session whose
/// permission prompt Senate can answer, and the line saying which (and what
/// it asks about). Refused unless the answer was given, when no prompt or
/// several wait.
fn the_waiting_prompt(
    rows: &[ipc::SessionRow],
    answer_given: bool,
    locale: Locale,
) -> Result<(SenatorName, String), String> {
    let waiting: Vec<&ipc::SessionRow> = rows
        .iter()
        .filter(|row| row.prompt.as_ref().is_some_and(|p| !p.screen))
        .collect();
    let about = |row: &ipc::SessionRow| {
        row.prompt
            .as_ref()
            .and_then(|p| p.tool.as_deref())
            .map(crate::host_approval::tool_label)
            .unwrap_or_else(|| locale.pick("（未说明）", "(not said)").to_owned())
    };
    match waiting.as_slice() {
        [] => Err(locale
            .pick(
                "没有托管会话在等权限请求的回答；`senate session list` 列出会话。",
                "No hosted session has a permission prompt waiting; `senate session list` lists them.",
            )
            .to_owned()),
        [row] if answer_given => {
            let name = row.display_name(false);
            let about = about(row);
            Ok((
                row.primary.clone(),
                match locale {
                    Locale::Zh => format!("回答 {name} 的权限请求：{about}"),
                    Locale::En => format!("Answering {name}'s prompt: {about}"),
                },
            ))
        }
        [row] => {
            let name = row.display_name(false);
            let about = about(row);
            Err(match locale {
                Locale::Zh => format!(
                    "{name} 在等权限请求：{about}。不写名字时要写明回答：`senate session approve --once`、`--always` 或 `--deny`（或 `senate session approve {name}`）。"
                ),
                Locale::En => format!(
                    "{name} has a prompt waiting: {about}. Without a name, give the answer: \
                     `senate session approve --once`, `--always` or `--deny` (or `senate session approve {name}`)."
                ),
            })
        }
        several => {
            let list = several
                .iter()
                .map(|row| format!("\n  {}  {}", row.display_name(false), about(row)))
                .collect::<String>();
            Err(match locale {
                Locale::Zh => format!("有 {} 个会话在等权限请求；写出名字：{list}", several.len()),
                Locale::En => format!(
                    "{} sessions have a prompt waiting; name one (`senate session approve <name>`):{list}",
                    several.len()
                ),
            })
        }
    }
}

/// How to add a launch profile, for `senate profiles` with none.
fn profiles_example(config: &std::path::Path, locale: Locale) -> String {
    let example = crate::config::PROFILE_EXAMPLE;
    match locale {
        Locale::Zh => format!(
            "在 {} 里加一个，例如：\n\n{example}\n\n然后用 `senate spawn --profile review` 启动；不用重启 daemon。",
            config.display()
        ),
        Locale::En => format!(
            "Add one to {}, for example:\n\n{example}\n\nthen start it with `senate spawn \
             --profile review`; the daemon needs no restart.",
            config.display()
        ),
    }
}

/// What `senate session find` did.
fn render_found(found: &ipc::FindReply, locale: Locale) -> String {
    let name = &found.name;
    let device = found
        .tty
        .as_deref()
        .map(|t| t.trim_start_matches("/dev/").to_owned());
    match (found.attached, device, locale) {
        (true, Some(d), Locale::Zh) => {
            format!("{name} 在 {d} 打开；那个终端现在会响铃，标题闪烁「Senate: this terminal」。")
        }
        (true, Some(d), Locale::En) => format!(
            "{name} is attached in {d}: that terminal now rings and shows \"Senate: this terminal\" in its title."
        ),
        (true, None, Locale::Zh) => {
            format!(
                "{name} 已在一个终端里打开；那个终端现在会响铃，标题闪烁「Senate: this terminal」。"
            )
        }
        (true, None, Locale::En) => format!(
            "{name} is attached in a terminal: it now rings and shows \"Senate: this terminal\" in its title."
        ),
        (false, _, Locale::Zh) => {
            format!("{name} 没有在任何终端里打开；`senate attach {name}` 在这里打开它。")
        }
        (false, _, Locale::En) => {
            format!("{name} is not attached in any terminal; `senate attach {name}` opens it here.")
        }
    }
}

/// `senate spawn` with neither a runtime nor --profile: what to add.
fn no_runtime(profiles: &[String], locale: Locale) -> String {
    let first = match locale {
        Locale::Zh => {
            "要启动哪个 agent？写出运行时：`senate spawn claude`（或 codex、agy），".to_owned()
        }
        Locale::En => {
            "Which agent? Name a runtime: `senate spawn claude` (or codex, agy), ".to_owned()
        }
    };
    match (profiles.first(), locale) {
        (None, Locale::Zh) => {
            format!("{first}或用 --profile 选一个启动配置（`senate profiles`，目前没有）。")
        }
        (None, Locale::En) => format!(
            "{first}or a launch profile with --profile (`senate profiles`; none is configured yet)."
        ),
        (Some(example), Locale::Zh) => format!(
            "{first}或 `senate spawn --profile {example}`。启动配置：{}。",
            profiles.join(", ")
        ),
        (Some(example), Locale::En) => format!(
            "{first}or `senate spawn --profile {example}`. Launch profiles: {}.",
            profiles.join(", ")
        ),
    }
}

/// Let the person pick one of an alias's `candidates`: on a terminal,
/// in the picker, each line with what `senate session list` knows of that
/// senator here; elsewhere, an error listing them to name one.
pub(super) fn choose_alias(
    name: &AliasName,
    candidates: Vec<QualifiedAlias>,
) -> anyhow::Result<QualifiedAlias> {
    use std::io::IsTerminal as _;
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        let listed: Vec<String> = candidates
            .iter()
            .map(|q| {
                format!(
                    "  {q} -> {}",
                    senate_core::Address::senator(&q.primary).in_text()
                )
            })
            .collect();
        anyhow::bail!(
            "{name} is an alias on several committees; name one as committee::alias:\n{}",
            listed.join("\n")
        );
    }
    let paths = Paths::from_env()?;
    let rt = runtime(false)?;
    // Sessions this machine hosts say more; any other senator is listed by
    // its alias alone.
    let rows = rt
        .block_on(attach_choices(&paths))
        .map(|reply| reply.rows)
        .ok();
    let choices: Vec<crate::host::Choice> = candidates
        .iter()
        .map(|q| {
            match rows
                .as_ref()
                .and_then(|rows| rows.iter().find(|row| row.primary == q.primary))
            {
                Some(row) => crate::host::Choice {
                    label: q.to_string(),
                    ..crate::host::Choice::of_row(row)
                },
                None => crate::host::Choice {
                    label: q.to_string(),
                    detail: {
                        let primary = senate_core::Address::senator(&q.primary).in_text();
                        if rows.is_some() {
                            format!("{primary} · not hosted here")
                        } else {
                            format!("details unavailable · {primary}")
                        }
                    },
                    primary: q.primary.clone(),
                    dim: false,
                },
            }
        })
        .collect();
    let locale = cli_locale();
    let prompt = locale.pick(
        format!("{name} 是多个委员会的别名：选哪一个？"),
        format!("{name} is an alias on several committees: which one?"),
    );
    match rt.block_on(crate::host::pick_in(&choices, &prompt, locale))? {
        Some(primary) => candidates
            .into_iter()
            .find(|q| q.primary == primary)
            .ok_or_else(|| anyhow::anyhow!("the choice is not one of {name}'s")),
        None => anyhow::bail!("cancelled"),
    }
}

fn launch(request: &Request, output: Output, attach: bool) -> anyhow::Result<()> {
    let reply: SpawnReply = if matches!(request, Request::Spawn { .. }) {
        let paths = Paths::from_env()?;
        let timeout = if announce_authentication(request) {
            crate::host::REQUEST_TIMEOUT + crate::app_confirmation::LIFETIME
        } else {
            crate::host::REQUEST_TIMEOUT
        };
        runtime(false)?.block_on(ipc::request_spawn(&paths.socket(), request, timeout))?
    } else {
        host_call(request)?
    };
    let name = if output.verbose {
        reply.senator.to_string()
    } else {
        reply
            .display_name
            .clone()
            .unwrap_or_else(|| reply.senator.to_string())
    };
    println!("{name}");
    if let Some(resolved) = &reply.resolved_model
        && let Request::Spawn { model, .. } | Request::Restore { model, .. } = request
        && let Some(requested) = &model.model
    {
        eprintln!("{requested} → {resolved}");
    }
    if let Some(warning) = &reply.model_warning {
        eprintln!("{warning}");
    }
    // What was fitted to the runtime rather than refused.
    for warning in &reply.warnings {
        eprintln!("{warning}");
    }
    let locale = Paths::from_env()
        .map(|p| BridgeConfig::locale_at(&p.config()))
        .unwrap_or_default();
    if let (Some(path), Some(branch)) = (&reply.worktree_path, &reply.branch) {
        eprintln!(
            "{}",
            locale.pick(
                format!("工作树 {}，分支 {branch}", path.display()),
                format!("Worktree {} on {branch}", path.display())
            )
        );
    }
    if let Some(seq) = reply.request {
        eprintln!(
            "{}",
            locale.pick(
                format!("已把提示作为请求发给它（{} seq {seq}）。", reply.committee),
                format!(
                    "Sent it the prompt as a request ({} seq {seq}).",
                    reply.committee
                ),
            )
        );
    }
    if attach {
        use std::io::Write as _;
        std::io::stdout().flush()?;
        let paths = Paths::from_env()?;
        return runtime(false)?.block_on(attach_launched(&paths, reply.session_id, &name));
    }
    if output.terminal.is_some() {
        eprintln!(
            "{}",
            locale.pick(
                format!(
                    "已在后台运行。用 `senate attach {}` 打开它的终端（Ctrl-] 脱离）。",
                    name
                ),
                format!(
                    "Running in the background. Open its terminal with `senate attach {}` (Ctrl-] detaches).",
                    name
                ),
            )
        );
    }
    Ok(())
}

/// `senate session …`: this machine's hosted sessions.
/// A replacement starts a session, waits for it to connect, and stops
/// another: longer than one host request.
pub(super) const REPLACE_TIMEOUT: Duration = Duration::from_secs(300);

pub(super) fn run_spawn(args: SpawnArgs, output: Output) -> anyhow::Result<()> {
    let SpawnArgs {
        worktree,
        base,
        branch,
        attempt_id,
        runtime: harness,
        profile,
        committee,
        alias,
        duty,
        chair,
        secretary,
        dir,
        prompt,
        prompt_file,
        model,
        acp,
        attach,
        machine,
    } = args;
    if harness.is_none() && profile.is_none() {
        let profiles = Paths::from_env()
            .ok()
            .and_then(|paths| BridgeConfig::load_unchecked(&paths.config()).ok())
            .map(|config| config.profiles.into_keys().collect::<Vec<_>>())
            .unwrap_or_default();
        anyhow::bail!("{}", no_runtime(&profiles, cli_locale()));
    }
    if attach {
        require_attach_terminal()?;
    }
    let prompt = match prompt_file {
        Some(path) => Some(
            std::fs::read_to_string(&path)
                .with_context(|| format!("read the prompt file {}", path.display()))?,
        ),
        None => prompt,
    };
    if prompt.as_deref().is_some_and(|p| p.trim().is_empty()) {
        anyhow::bail!("the prompt is empty");
    }
    if duty.as_deref().is_some_and(|d| d.trim().is_empty()) {
        anyhow::bail!("the duty is empty");
    }
    let dir = std::path::absolute(dir)?;
    let paths = Paths::from_env()?;
    let rt = runtime(false)?;
    let caller = match rt.block_on(ipc::caller_session(&paths.socket())) {
        Ok(caller) => caller,
        Err(ipc::ClientError::Connect { .. }) => None,
        Err(error) => return Err(error.into()),
    };
    let committee = rt.block_on(spawn_committee(
        committee.or_else(|| caller.as_ref()?.committee.clone()),
        &dir,
    ))?;
    let (runtime, profile) = match profile {
        Some(name) => (
            None,
            Some(ipc::SpawnProfile {
                name,
                runtime: harness,
            }),
        ),
        None => (harness, None),
    };
    launch(
        &Request::Spawn {
            remote_caller: None,
            attempt_id: Some(attempt_id.unwrap_or_else(ipc::new_spawn_attempt_id)),
            runtime,
            profile,
            committee,
            chair,
            secretary,
            alias,
            duty,
            cwd: ipc::SpawnDirectory::new(dir, worktree, base, branch, cli_locale())
                .map_err(anyhow::Error::msg)?,
            session: caller.map(|c| c.selector()).unwrap_or_default(),
            prompt,
            model: crate::ipc::HostedModel::from(model).with_acp(acp.into()),
            machine,
        },
        output,
        attach,
    )
}

/// What `senate session review-mode` prints: the table and the profiles'
/// modes as senate.toml has them, and what each runtime starts in.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
struct ReviewModeView {
    review_mode: crate::review_mode::ReviewModes,
    profiles: BTreeMap<String, crate::review_mode::ReviewMode>,
    effective: BTreeMap<&'static str, Option<crate::review_mode::ReviewMode>>,
}

const REVIEWED_RUNTIMES: [HostedRuntime; 3] = [
    HostedRuntime::Claude,
    HostedRuntime::Codex,
    HostedRuntime::Agy,
];

impl ReviewModeView {
    /// Read the same way the daemon reads it at a launch.
    fn at(config: &std::path::Path) -> anyhow::Result<Self> {
        let review_mode = crate::review_mode::ReviewModes::at(config)
            .map_err(anyhow::Error::msg)?
            .unwrap_or_default();
        let profiles = match BridgeConfig::profiles_at(config) {
            Ok(profiles) => profiles,
            Err(crate::config::ConfigError::Missing(_)) => BTreeMap::new(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            review_mode,
            profiles: profiles
                .into_iter()
                .filter_map(|(name, profile)| Some((name, profile.review_mode?)))
                .collect(),
            effective: REVIEWED_RUNTIMES
                .into_iter()
                .map(|runtime| {
                    (
                        crate::session::Runtime::from(runtime).as_str(),
                        review_mode.resolve(runtime, None),
                    )
                })
                .collect(),
        })
    }

    /// One line a key, tab-separated: the key, what is set for it (`-`
    /// for nothing), and for a runtime what its sessions start in
    /// (`runtime` for the runtime's own settings).
    fn lines(&self) -> Vec<String> {
        let set = |mode: Option<crate::review_mode::ReviewMode>| {
            mode.map_or("-", crate::review_mode::ReviewMode::as_str)
        };
        let mut lines = vec![format!("default\t{}", set(self.review_mode.default))];
        for runtime in REVIEWED_RUNTIMES {
            let name = crate::session::Runtime::from(runtime).as_str();
            let effective = self.effective.get(name).copied().flatten();
            lines.push(format!(
                "{name}\t{}\t{}",
                set(self.review_mode.for_runtime(runtime)),
                effective.map_or("runtime", crate::review_mode::ReviewMode::as_str)
            ));
        }
        for (name, mode) in &self.profiles {
            lines.push(format!("profile {name}\t{mode}\t{mode}"));
        }
        lines
    }
}

/// `senate session review-mode`: reading is from the file, as the daemon
/// reads it at a launch; a change is the daemon's to make, which refuses a
/// coding agent's process.
fn review_mode(action: Option<ReviewModeCmd>, json: bool) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let (scope, mode) = match action {
        None => {
            let view = ReviewModeView::at(&paths.config())?;
            if json {
                return print_json(&view);
            }
            for line in view.lines() {
                println!("{line}");
            }
            return Ok(());
        }
        Some(ReviewModeCmd::Set { mode, scope }) => (scope, Some(mode)),
        Some(ReviewModeCmd::Clear { scope }) => (scope, None),
    };
    let reply: crate::ipc::ReviewModeReply = runtime(false)?.block_on(daemon_call(
        &paths,
        &Request::SetReviewMode {
            scope: scope.into(),
            mode,
        },
    ))?;
    if json {
        return print_json(&reply);
    }
    let locale = cli_locale();
    println!(
        "{}",
        match reply.mode {
            Some(mode) => locale.pick(
                format!("{} = {mode}（此后启动的会话生效）", reply.key),
                format!("{} = {mode} (for sessions started from now on)", reply.key),
            ),
            None => locale.pick(
                format!("已清除 {}（此后启动的会话生效）", reply.key),
                format!("{} cleared (for sessions started from now on)", reply.key),
            ),
        }
    );
    Ok(())
}

pub(super) fn run_session(command: SessionCmd, output: Output) -> anyhow::Result<()> {
    match command {
        SessionCmd::Profiles { json } => {
            let paths = Paths::from_env()?;
            let config = BridgeConfig::load_unchecked(&paths.config())?;
            if json {
                return print_json(&config.profiles);
            }
            if config.profiles.is_empty() {
                println!("No launch profiles configured.");
                // The how-to goes to stderr: stdout stays as scripts read it.
                eprintln!(
                    "{}",
                    profiles_example(&paths.config(), BridgeConfig::locale_at(&paths.config()))
                );
            }
            for (name, profile) in config.profiles {
                println!(
                    "{name}\t{}\t{}\t{}\t{}\t{}",
                    crate::session::Runtime::from(profile.runtime).as_str(),
                    profile.model.model.as_deref().unwrap_or("default"),
                    profile.model.effort.as_deref().unwrap_or("default"),
                    profile.model.speed.as_deref().unwrap_or("default"),
                    profile.note
                );
            }
            Ok(())
        }
        SessionCmd::ReviewMode { action, json } => review_mode(action, json),
        SessionCmd::Cleanup(args) => cli_cleanup::run(args, output),
        SessionCmd::Acp {
            launch,
            list_agents,
            session,
            resume,
        } => {
            if list_agents {
                for (name, command, found) in crate::acp::presets::detect() {
                    let place = found.map_or_else(
                        || "not on PATH".to_owned(),
                        |path| path.display().to_string(),
                    );
                    println!("{name:<10} {:<28} {place}", command.join(" "));
                }
                return Ok(());
            }
            let paths = Paths::from_env()?;
            runtime(true)?.block_on(crate::acp::run(
                &paths,
                &std::env::current_dir()?,
                crate::acp::Options {
                    launch: launch.into(),
                    session,
                    resume,
                },
            ))
        }
        SessionCmd::History {
            committee,
            search,
            json,
        } => cli_history::history(committee, search, json),
        SessionCmd::Show { session, json } => cli_history::show(&session, json),
        SessionCmd::Hibernate { senator } => {
            let paths = Paths::from_env()?;
            let name = session_senator(&paths, &senator)?;
            runtime(false)?.block_on(ipc::request::<()>(
                &paths.socket(),
                &Request::Hibernate { senator: name },
                Duration::from_secs(1),
                REPLACE_TIMEOUT,
            ))?;
            println!(
                "{}",
                cli_locale().pick(format!("{senator} 已休眠"), format!("Hibernated {senator}"))
            );
            Ok(())
        }
        SessionCmd::Wake { senator } => {
            let paths = Paths::from_env()?;
            let name = session_senator(&paths, &senator)?;
            runtime(false)?.block_on(ipc::request::<ipc::ResumeReply>(
                &paths.socket(),
                &Request::Wake {
                    senator: name,
                    attach: None,
                },
                Duration::from_secs(1),
                REPLACE_TIMEOUT,
            ))?;
            println!(
                "{}",
                cli_locale().pick(format!("{senator} 已唤醒"), format!("Restored {senator}"))
            );
            Ok(())
        }
        SessionCmd::List {
            hibernated,
            running,
            all,
            machine,
            local,
            all_machines,
            json,
        } => {
            let paths = Paths::from_env()?;
            let machine = crate::remote::target_machine(
                &paths,
                machine,
                local,
                !all_machines && !json && !hibernated && !running,
            )?;
            if let Some(machine) = machine {
                return runtime(false)?.block_on(remote_cli::print_machine(&paths, &machine, all));
            }
            if all_machines {
                println!("local:");
            }
            let locale = BridgeConfig::locale_at(&paths.config());
            let rt = runtime(false)?;
            let local: anyhow::Result<crate::ipc::SessionsReply> =
                rt.block_on(daemon_call(&paths, &Request::Sessions));
            match local {
                Ok(mut reply) => {
                    if hibernated || running {
                        reply.local_rows.clear();
                        reply.a2a_secretaries.clear();
                        reply.orphans.clear();
                        reply.rows.retain(|r| {
                            if running {
                                r.is_running()
                            } else {
                                r.hibernation == Some(ipc::Hibernation::Hibernated)
                            }
                        });
                    } else if !all {
                        reply.rows.retain(ipc::SessionRow::is_active);
                    }
                    if json {
                        return print_json(&reply);
                    }
                    println!(
                        "{}",
                        crate::sessions::render_with_ids(
                            &reply,
                            chrono::Utc::now(),
                            locale,
                            output.verbose
                        )
                    );
                }
                Err(error) if all_machines => println!("  unreachable: {error}"),
                Err(error) => return Err(error),
            }
            if all_machines {
                rt.block_on(remote_cli::print_all(&paths, all));
            }
            Ok(())
        }
        SessionCmd::Stop {
            cleanup_worktree,
            names,
            idle,
            all,
            committee,
            force,
            dry_run,
            timeout,
        } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let selector = if all {
                crate::sessions::StopSelector::All
            } else if idle {
                crate::sessions::StopSelector::Idle
            } else if let Some(committee) = committee {
                crate::sessions::StopSelector::Committee(committee)
            } else {
                let names = resolve_session_roles(&paths, names)?;
                crate::sessions::StopSelector::Named(names)
            };
            // At once: --force, a stop that removes the worktree (no place
            // left to resume in), or one a coding session asks for (a chair
            // stopping a member: the graceful stop is the person's own).
            // The daemon still takes its zero-token snapshot.
            let rt = runtime(false)?;
            let from_session = rt.block_on(ipc::caller_selector(&paths.socket()))?
                != ipc::SessionSelector::default();
            if force || cleanup_worktree || from_session {
                return rt.block_on(stop_sessions(
                    &paths,
                    &selector,
                    cleanup_worktree,
                    force,
                    dry_run,
                    locale,
                ));
            }
            rt.block_on(pause_sessions(
                &paths, &selector, false, dry_run, timeout, locale,
            ))
        }
        SessionCmd::Pause {
            which,
            force,
            dry_run,
            timeout,
        } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let Some(selector) = pause_selector(which, false)? else {
                return Ok(());
            };
            runtime(false)?.block_on(pause_sessions(
                &paths, &selector, force, dry_run, timeout, locale,
            ))
        }
        SessionCmd::Restart {
            names,
            all_outdated,
            force,
            dry_run,
        } => {
            let paths = Paths::from_env()?;
            let names = resolve_session_roles(&paths, names)?;
            runtime(false)?.block_on(restart_hosts(&paths, names, all_outdated, force, dry_run))
        }
        SessionCmd::Authorize { session_id } => {
            use std::io::IsTerminal as _;

            let paths = Paths::from_env()?;
            runtime(false)?.block_on(async {
                let candidate: Option<ipc::NativeAuthorityDetails> = daemon_call(
                    &paths,
                    &Request::NativeAuthorityCandidate {
                        session_id: session_id.clone(),
                    },
                )
                .await?;
                let Some(candidate) = candidate else {
                    anyhow::bail!("No live process is waiting for authorization for this session");
                };
                anyhow::ensure!(
                    std::io::stdin().is_terminal(),
                    "Confirm this candidate from an interactive terminal on the hosting Mac"
                );
                eprintln!("Native seat {session_id:?}, PID {}", candidate.pid);
                eprintln!("  Executable  {:?}", candidate.executable);
                eprintln!(
                    "  Signing team  {}",
                    candidate.signing_team.as_deref().unwrap_or("none verified")
                );
                eprintln!("  Directory  {:?}", candidate.cwd);
                eprintln!("  Hosted  {}", candidate.hosted);
                eprintln!(
                    "  Started  {}",
                    candidate
                        .started_at
                        .map_or_else(|| "unavailable".into(), |time| time.to_rfc3339())
                );
                eprint!("Authorize this exact candidate? Type yes: ");
                std::io::stderr().flush()?;
                let mut input = String::new();
                std::io::stdin().read_line(&mut input)?;
                anyhow::ensure!(input.trim() == "yes", "Authorization declined");
                let accepted: bool = daemon_call(
                    &paths,
                    &Request::AuthorizeNativeAuthority {
                        session_id: session_id.clone(),
                        approval: candidate.approval,
                    },
                )
                .await?;
                anyhow::ensure!(accepted, "The pending process changed before authorization");
                println!(
                    "Authorized session {session_id} for process {}",
                    candidate.pid
                );
                Ok(())
            })
        }
        SessionCmd::Rebind { host, to } => {
            let paths = Paths::from_env()?;
            let host = session_role::resolve(&paths, &host)?
                .map_or(host, |holder| holder.primary.to_string());
            let to = match session_role::resolve(&paths, &to)? {
                Some(holder) => AliasName::bare(holder.primary),
                None => to.parse()?,
            };
            let reply: ipc::RebindHostReply =
                runtime(false)?.block_on(daemon_call(&paths, &Request::RebindHost { host, to }))?;
            println!(
                "Terminal now follows {} ({})",
                reply.current, reply.session_id
            );
            println!("Undelivered for {}: {}", reply.retired, reply.undelivered);
            for thread in reply.threads {
                println!("  {} #{}", thread.committee, thread.seq);
            }
            Ok(())
        }
        SessionCmd::Resume {
            which,
            dry_run,
            attach,
        } => {
            if attach {
                require_attach_terminal()?;
            }
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let Some(selector) = pause_selector(which, true)? else {
                return Ok(());
            };
            runtime(false)?.block_on(resume_sessions(&paths, &selector, dry_run, attach, locale))
        }
        SessionCmd::Restore {
            senator,
            model,
            attach,
        } => {
            if attach {
                require_attach_terminal()?;
            }
            let paths = Paths::from_env()?;
            let senator = session_senator(&paths, &senator)?;
            let named = senator.to_string();
            launch(
                &Request::Restore {
                    senator,
                    session: runtime(false)?.block_on(ipc::caller_selector(&paths.socket()))?,
                    model: model.into(),
                },
                output,
                attach,
            )
            .or_else(|error| {
                Err(runtime(false)?.block_on(machine_route::explain_elsewhere(
                    &paths,
                    &named,
                    &format!("senate session restore {named}"),
                    error,
                )))
            })
        }
        SessionCmd::Replace {
            senator,
            prompt,
            prompt_file,
            model,
            attach,
        } => {
            if attach {
                require_attach_terminal()?;
            }
            let prompt = match prompt_file {
                Some(path) => Some(
                    std::fs::read_to_string(&path)
                        .with_context(|| format!("read the prompt file {}", path.display()))?,
                ),
                None => prompt,
            };
            if prompt.as_deref().is_some_and(|p| p.trim().is_empty()) {
                anyhow::bail!("the prompt is empty");
            }
            let paths = Paths::from_env()?;
            let senator = session_senator(&paths, &senator)?;
            let named = senator.to_string();
            let locale = BridgeConfig::locale_at(&paths.config());
            let rt = runtime(false)?;
            let reply: crate::ipc::ReplaceReply = match rt.block_on(ipc::request(
                &paths.socket(),
                &Request::Replace {
                    senator,
                    prompt,
                    model: model.into(),
                },
                Duration::from_secs(1),
                REPLACE_TIMEOUT,
            )) {
                Ok(reply) => reply,
                Err(error) => {
                    return Err(rt.block_on(machine_route::explain_elsewhere(
                        &paths,
                        &named,
                        &format!("senate session replace {named}"),
                        error.into(),
                    )));
                }
            };
            println!(
                "{}",
                output.text(&crate::sessions::render_replace(&reply, locale))
            );
            if attach {
                use std::io::Write as _;
                std::io::stdout().flush()?;
                return runtime(false)?.block_on(attach_launched(
                    &paths,
                    reply.session_id,
                    &reply.new.to_string(),
                ));
            }
            Ok(())
        }
        SessionCmd::Find { senator } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let senator = pick_alias(senator)?;
            let found: ipc::FindReply =
                runtime(false)?.block_on(daemon_call(&paths, &Request::FindSession { senator }))?;
            println!("{}", render_found(&found, locale));
            Ok(())
        }
        SessionCmd::Approve {
            senator,
            once,
            always,
            deny,
        } => {
            use crate::approvals::Decision;
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let senator = match senator {
                Some(senator) => session_senator(&paths, &senator)?,
                None => {
                    let rows = runtime(false)?
                        .block_on(daemon_call::<ipc::SessionsReply>(
                            &paths,
                            &Request::Sessions,
                        ))?
                        .rows;
                    let (senator, announcement) =
                        the_waiting_prompt(&rows, once || always || deny, locale)
                            .map_err(|message| anyhow::anyhow!(message))?;
                    // Said before the answer is sent, so it is never a surprise.
                    eprintln!("{announcement}");
                    AliasName::bare(senator)
                }
            };
            let decision = if deny {
                Decision::Deny
            } else if always {
                Decision::AllowForSession
            } else {
                Decision::Allow
            };
            let request = Request::ApproveSession { senator, decision };
            let timeout = if announce_authentication(&request) {
                crate::host::REQUEST_TIMEOUT + crate::app_confirmation::LIFETIME
            } else {
                crate::host::REQUEST_TIMEOUT
            };
            let reply: crate::ipc::ApproveSessionReply = runtime(false)?.block_on(ipc::request(
                &paths.socket(),
                &request,
                Duration::from_secs(1),
                timeout,
            ))?;
            let who = senate_core::Address::senator(&reply.senator).in_text();
            let verb = match (decision, locale) {
                (Decision::Allow, senate_core::Locale::En) => "allowed once",
                (Decision::AllowForSession, senate_core::Locale::En) => "always allowed",
                (_, senate_core::Locale::En) => "denied",
                (Decision::Allow, senate_core::Locale::Zh) => "已允许一次",
                (Decision::AllowForSession, senate_core::Locale::Zh) => "已始终允许",
                (_, senate_core::Locale::Zh) => "已拒绝",
            };
            let tool = reply
                .tool
                .as_deref()
                .map(|tool| format!(": {}", crate::host_approval::tool_label(tool)))
                .unwrap_or_default();
            match locale {
                senate_core::Locale::En => println!("{verb} {who}'s prompt{tool}"),
                senate_core::Locale::Zh => println!("{verb} {who} 的权限请求{tool}"),
            }
            if reply.audit_pending {
                eprintln!(
                    "{}",
                    locale.pick(
                        "记录已排队，稍后写入委员会日志。",
                        "The note is queued for the committee log."
                    )
                );
            }
            Ok(())
        }
        SessionCmd::Prune => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let rt = runtime(false)?;
            let reply: crate::ipc::PruneReply = rt.block_on(ipc::request(
                &paths.socket(),
                &Request::PruneHosts,
                Duration::from_secs(1),
                crate::host::REQUEST_TIMEOUT,
            ))?;
            for id in &reply.stopped {
                println!(
                    "{}",
                    locale.pick(
                        format!("已停止孤立的终端宿主 {id}"),
                        format!("stopped orphaned host {id}"),
                    )
                );
            }
            println!(
                "{}",
                locale.pick(
                    format!(
                        "停止了 {} 个孤立宿主，清理了 {} 个已结束宿主的目录。",
                        reply.stopped.len(),
                        reply.removed.len()
                    ),
                    format!(
                        "Stopped {} orphaned host(s); cleared {} ended host director(ies).",
                        reply.stopped.len(),
                        reply.removed.len()
                    ),
                )
            );
            Ok(())
        }
    }
}

/// The parsed `senate session-host` command line.
pub(super) struct SessionHostArgs {
    pub(super) id: EventId,
    pub(super) harness: HostedRuntime,
    pub(super) cwd: PathBuf,
    pub(super) session_id: String,
    pub(super) program: PathBuf,
    pub(super) resume: bool,
    pub(super) codex_remote: Option<String>,
    pub(super) codex_lease: Option<PathBuf>,
    pub(super) name: Option<String>,
    pub(super) model: Option<String>,
    pub(super) effort: Option<String>,
    pub(super) acp: Option<String>,
    pub(super) review_mode: Option<crate::review_mode::ReviewMode>,
    pub(super) prompt_quiet_ms: Option<u64>,
}

pub(super) fn run_session_host(args: SessionHostArgs) -> anyhow::Result<()> {
    let SessionHostArgs {
        id,
        harness,
        cwd,
        session_id,
        program,
        resume,
        codex_remote,
        codex_lease,
        name,
        model,
        effort,
        acp,
        review_mode,
        prompt_quiet_ms,
    } = args;
    let paths = Paths::from_env()?;
    // Codex's speed goes to its app-server from the daemon; the
    // terminal host passes only command-line settings.
    let acp = acp
        .map(|json| serde_json::from_str(&json))
        .transpose()
        .context("--acp is not an ACP launch")?
        .unwrap_or_default();
    let model = crate::ipc::HostedModel::new(model, effort, None).with_acp(acp);
    let prompt_quiet =
        prompt_quiet_ms.map_or(crate::host::prompt::QUIET, std::time::Duration::from_millis);
    runtime(false)?.block_on(crate::host::run(
        &paths,
        &id,
        harness,
        &cwd,
        &crate::host::SessionCommand {
            session_id: &session_id,
            program: &program,
            resume,
            codex_remote: codex_remote.as_deref(),
            codex_lease: codex_lease.as_deref(),
            name: name.as_deref(),
            model: &model,
            review_mode,
            prompt_quiet,
            // Told to this process in its environment, by whoever
            // started it.
            test_owner: None,
        },
    ))
}

#[test]
#[allow(clippy::unwrap_used)]
fn hosted_launch_commands_parse_attach_in_both_spellings() {
    let spawn = Cli::try_parse_from([
        "senate", "spawn", "codex", "--attach", "--prompt", "fixture",
    ])
    .unwrap();
    assert!(matches!(
        spawn.command,
        Some(Cmd::Spawn(SpawnArgs { attach: true, .. }))
    ));
    for operation in ["replace", "restore"] {
        let cmd =
            Cli::try_parse_from(["senate", "session", operation, "refund-v2::reviewer", "-a"])
                .unwrap();
        assert!(matches!(
            cmd.command,
            Some(Cmd::Session {
                command: SessionCmd::Restore { attach: true, .. }
                    | SessionCmd::Replace { attach: true, .. }
            })
        ));
    }
}

#[cfg(test)]
#[test]
fn a_spawn_without_a_runtime_names_the_runtimes_and_profiles() {
    let none = no_runtime(&[], Locale::En);
    assert!(
        none.contains("`senate spawn claude` (or codex, agy)")
            && none.contains("none is configured yet"),
        "{none}"
    );
    let some = no_runtime(&["review".to_owned(), "fast".to_owned()], Locale::En);
    assert!(
        some.ends_with("or `senate spawn --profile review`. Launch profiles: review, fast."),
        "{some}"
    );
    let zh = no_runtime(&["review".to_owned()], Locale::Zh);
    assert!(zh.contains("`senate spawn --profile review`"), "{zh}");
}

#[cfg(test)]
#[test]
fn no_profiles_shows_one_to_copy_and_where() {
    let text = profiles_example(
        std::path::Path::new("/home/a/.senate/senate.toml"),
        Locale::En,
    );
    assert!(
        text.starts_with("Add one to /home/a/.senate/senate.toml"),
        "{text}"
    );
    assert!(
        text.contains("[profiles.review]\nruntime = \"codex\""),
        "{text}"
    );
    assert!(text.contains("`senate spawn --profile review`"), "{text}");
    // The daemon reads the file at each use.
    assert!(text.ends_with("the daemon needs no restart."), "{text}");
    // What it shows parses as a profile.
    let toml = text.split("\n\n").nth(1).unwrap();
    let parsed: toml::Table = toml.parse().unwrap();
    assert_eq!(
        parsed["profiles"]["review"]["runtime"].as_str(),
        Some("codex")
    );
}

#[cfg(test)]
#[test]
fn approve_without_a_name_takes_only_the_one_waiting_prompt_and_says_so() {
    use crate::ipc::{HostState, HostedPrompt};
    use crate::test_support::row;
    let asking = |name: &str, alias: &str, screen: bool| {
        let mut row = row(name, Some(alias), HostState::Running);
        row.prompt = Some(HostedPrompt {
            notice_id: None,
            tool: Some("Bash".into()),
            since: chrono::Utc::now(),
            screen,
        });
        row
    };
    let quiet = row("codex-9", Some("quiet"), HostState::Running);
    let one = [asking("claude-1", "reviewer", false), quiet.clone()];
    let (senator, said) = the_waiting_prompt(&one, true, Locale::En).unwrap();
    assert_eq!(senator.as_str(), "claude-1");
    assert!(said.starts_with("Answering reviewer's prompt: "), "{said}");
    // The answer is never assumed when the session is.
    let refused = the_waiting_prompt(&one, false, Locale::En).unwrap_err();
    assert!(
        refused.contains("give the answer: `senate session approve --once`"),
        "{refused}"
    );
    // A choice only seen on the screen is not one approve can answer.
    let screen = [asking("claude-1", "reviewer", true), quiet.clone()];
    assert!(
        the_waiting_prompt(&screen, true, Locale::En)
            .unwrap_err()
            .starts_with("No hosted session")
    );
    let two = [
        asking("claude-1", "reviewer", false),
        asking("claude-2", "builder", false),
    ];
    let listed = the_waiting_prompt(&two, true, Locale::En).unwrap_err();
    assert!(
        listed.starts_with("2 sessions have a prompt waiting") && listed.contains("\n  builder  "),
        "{listed}"
    );
}

#[cfg(test)]
#[test]
fn find_says_which_terminal_rings_or_that_none_holds_it() {
    let found = |attached, tty: Option<&str>| ipc::FindReply {
        name: "senate::main".into(),
        attached,
        tty: tty.map(str::to_owned),
    };
    assert_eq!(
        render_found(&found(true, Some("/dev/ttys012")), Locale::En),
        "senate::main is attached in ttys012: that terminal now rings and shows \"Senate: this terminal\" in its title."
    );
    assert_eq!(
        render_found(&found(false, None), Locale::En),
        "senate::main is not attached in any terminal; `senate attach senate::main` opens it here."
    );
}

#[cfg(test)]
#[test]
fn review_mode_shows_what_is_set_and_what_each_runtime_starts_in() {
    use crate::review_mode::{ReviewMode, ReviewScope};

    let parse = |args: &[&str]| {
        let line = [&["senate", "session", "review-mode"], args].concat();
        match Cli::try_parse_from(line).map(|cli| cli.command) {
            Ok(Some(Cmd::Session {
                command: SessionCmd::ReviewMode { action, json },
            })) => Ok((
                action.map(|action| match action {
                    ReviewModeCmd::Set { mode, scope } => (ReviewScope::from(scope), Some(mode)),
                    ReviewModeCmd::Clear { scope } => (ReviewScope::from(scope), None),
                }),
                json,
            )),
            Ok(_) => panic!("not review-mode: {args:?}"),
            Err(error) => Err(error.to_string()),
        }
    };
    let scope = |runtime, profile: Option<&str>| ReviewScope {
        runtime,
        profile: profile.map(str::to_owned),
    };
    assert_eq!(parse(&[]), Ok((None, false)));
    assert_eq!(parse(&["--json"]), Ok((None, true)));
    assert_eq!(
        parse(&["set", "accept_edits"]),
        Ok((
            Some((scope(None, None), Some(ReviewMode::AcceptEdits))),
            false
        ))
    );
    assert_eq!(
        parse(&["set", "auto", "--runtime", "codex"]),
        Ok((
            Some((
                scope(Some(HostedRuntime::Codex), None),
                Some(ReviewMode::Auto)
            )),
            false
        ))
    );
    assert_eq!(
        parse(&["clear", "--profile", "review"]),
        Ok((Some((scope(None, Some("review")), None)), false))
    );
    // One scope at a time, and only the four modes: nothing that skips
    // review is a value here.
    assert!(parse(&["set", "plan", "--runtime", "agy", "--profile", "review"]).is_err());
    for refused in [
        "bypassPermissions",
        "bypass_permissions",
        "dontAsk",
        "never",
        "yolo",
        "acceptEdits",
    ] {
        let error = parse(&["set", refused]).unwrap_err();
        assert!(
            error.contains("plan") && error.contains("accept_edits"),
            "{error}"
        );
    }

    // What it shows is what the daemon reads at a launch.
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("senate.toml");
    let view = ReviewModeView::at(&config).unwrap();
    assert_eq!(
        view.lines(),
        [
            "default\t-",
            "claude\t-\truntime",
            "codex\t-\truntime",
            "agy\t-\truntime"
        ]
    );
    std::fs::write(
        &config,
        "[review_mode]\ndefault = \"plan\"\ncodex = \"auto\"\n\
         [profiles.review]\nruntime = \"claude\"\nnote = \"Review\"\nreview_mode = \"manual\"\n\
         [profiles.fast]\nruntime = \"codex\"\nnote = \"Fast\"\n",
    )
    .unwrap();
    let view = ReviewModeView::at(&config).unwrap();
    assert_eq!(
        view.lines(),
        [
            "default\tplan",
            "claude\t-\tplan",
            "codex\tauto\tauto",
            "agy\t-\tplan",
            "profile review\tmanual\tmanual"
        ]
    );
    assert_eq!(
        serde_json::to_value(&view).unwrap(),
        serde_json::json!({
            "review_mode": {"default": "plan", "codex": "auto"},
            "profiles": {"review": "manual"},
            "effective": {"agy": "plan", "claude": "plan", "codex": "auto"},
        })
    );
    // A table that does not parse is an error, as it is to the daemon.
    std::fs::write(&config, "[review_mode]\ndefault = \"bypassPermissions\"\n").unwrap();
    assert!(ReviewModeView::at(&config).is_err());
}
