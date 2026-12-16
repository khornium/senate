//! `senate`: the command for people and their coding agents on a developer
//! machine. It installs Senate into Claude Code and Codex, is the MCP server
//! and the hooks they run, shows what the daemon is doing and what waits for
//! the person, and writes the local profile (`senate setup init --local`). The
//! daemon itself is `senated` (`senated --machine` on a developer machine).

// These two stay beside this file under their own names.
#[path = "cli_a2a.rs"]
mod cli_a2a;
#[path = "cli_agenda.rs"]
mod cli_agenda;
#[path = "cli_batch.rs"]
mod cli_batch;
#[path = "cli_chat.rs"]
mod cli_chat;
#[path = "cli_cleanup.rs"]
mod cli_cleanup;
#[path = "cli_conference.rs"]
mod cli_conference;
#[path = "cli_desk.rs"]
mod cli_desk;
#[path = "cli_help.rs"]
mod cli_help;
#[path = "cli_history.rs"]
mod cli_history;
#[path = "cli_joint.rs"]
mod cli_joint;
#[path = "cli_legacy.rs"]
mod cli_legacy;
#[path = "cli_machines.rs"]
mod cli_machines;
#[path = "cli_observe.rs"]
mod cli_observe;
#[path = "cli_open.rs"]
mod cli_open;
#[path = "cli_order.rs"]
mod cli_order;
#[path = "cli_proposal.rs"]
mod cli_proposal;
#[path = "cli_node.rs"]
mod node_cli;
// Scene bundles are checked with openat and O_NOFOLLOW: Unix only.
#[cfg(unix)]
#[path = "cli_scene.rs"]
mod cli_scene;
#[path = "cli_schedule.rs"]
mod cli_schedule;
#[path = "cli_seat.rs"]
mod cli_seat;
#[path = "cli_secretary.rs"]
mod cli_secretary;
#[path = "cli_terminal.rs"]
mod cli_terminal;
#[path = "cli_update.rs"]
mod cli_update;
#[path = "cli_machine_route.rs"]
mod machine_route;
#[path = "cli_remote.rs"]
mod remote_cli;
#[path = "cli_session_role.rs"]
mod session_role;

#[path = "cli_attach.rs"]
mod cli_attach;
#[path = "cli_committee.rs"]
mod cli_committee;
#[path = "cli_inbox.rs"]
mod cli_inbox;
#[path = "cli_ops.rs"]
mod cli_ops;
#[path = "cli_senator.rs"]
mod cli_senator;
#[path = "cli_session.rs"]
mod cli_session;
#[path = "cli_setup.rs"]
mod cli_setup;
#[path = "cli_thread.rs"]
mod cli_thread;
#[path = "cli_commons.rs"]
mod commons;
#[path = "cli_enroll.rs"]
mod enroll;
#[path = "cli_workspace.rs"]
mod workspace;

use cli_attach::*;
use cli_committee::*;
use cli_inbox::*;
use cli_ops::*;
use cli_senator::*;
use cli_session::*;
use cli_setup::*;
use cli_thread::*;

use std::io::{Read, Write};
#[path = "cli_completion.rs"]
mod completion;
use clap_complete::engine::ArgValueCandidates;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use crate::binding::{self, Settings};
use crate::delivery::{codex, inbox};
use crate::hook::{self, HookEnv, HookKind, HookTimeouts};
use crate::ipc::SayKind;
use crate::ipc::{
    self, DocketReply, HostedRuntime, InboxReply, Posted, Request, SessionSelector, SpawnReply,
    StopReply,
};
use crate::session::Runtime;
use crate::terminal::Terminal;
use crate::{BridgeConfig, Paths, init, install, mcp, person, service, speak, status};
use anyhow::Context;
use clap::{Args, FromArgMatches, Parser, Subcommand};
use senate_core::alias::{AliasMatch, AliasName, KnownAliases, QualifiedAlias};
#[path = "cli_onboarding.rs"]
mod onboarding;

use senate_core::{CommitteeId, CommitteeSeatAction, EventId, Locale, Name, SenatorName, Seq};

#[derive(Parser)]
#[command(
    name = "senate",
    version,
    about = "Reach your coding agents through Senate, and see what waits for you."
)]
struct Cli {
    /// Print every detail and full IDs (also: SENATE_VERBOSE=1).
    #[arg(
        short,
        long,
        global = true,
        env = "SENATE_VERBOSE",
        hide_env = true,
        action = clap::ArgAction::SetTrue,
        // Any value but an empty one, `0`, `false`, `no` or `off` turns it
        // on, so no setting of the variable can make a hook fail to parse.
        value_parser = clap::builder::FalseyValueParser::new()
    )]
    verbose: bool,
    /// Senate instance directory (overrides SENATE_HOME).
    #[arg(long, global = true, value_name = "DIR")]
    home: Option<PathBuf>,
    /// Open watch with an initial prompt for the secretary.
    prompt: Option<String>,
    #[command(subcommand)]
    command: Option<Cmd>,
}

/// How much a command prints: the everyday view, or with `--verbose`
/// everything there is.
#[derive(Clone, Copy)]
struct Output {
    terminal: Option<Terminal>,
    verbose: bool,
}

impl Output {
    /// What a person reads: senators written short unless `--verbose`, and
    /// no blank lines trailing.
    fn text(self, text: &str) -> String {
        let text = text.trim_end_matches('\n');
        if self.verbose {
            text.to_owned()
        } else {
            crate::terminal::brief_names(text)
        }
    }

    fn print(self, text: &str) {
        println!("{}", self.text(text));
    }
}

#[derive(Subcommand)]
enum Cmd {
    #[command(about = cli_help::locale().pick("查找委员会、成员和职责。", "Find committees, senators and their duties."))]
    Directory {
        #[arg(help = cli_help::locale().pick("名称、别名、职责或名片内容。", "Name, alias, duty or card text."), add = ArgValueCandidates::new(completion::directory))]
        query: Option<String>,
        #[arg(long, help = cli_help::locale().pick("限定委员会。", "Limit results to this committee."), add = ArgValueCandidates::new(completion::directory_committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("查看或运行配置的计划和 webhook。", "Inspect or run configured schedules and webhooks."))]
    Schedule(cli_schedule::ScheduleArgs),
    #[command(about = cli_help::locale().pick("按委员会查看托管终端。", "Watch hosted terminals by committee."))]
    Watch(WatchArgs),
    #[command(about = cli_help::locale().pick("向默认秘书提问并等待答复。", "Ask the default secretary and wait for an answer."))]
    Secretary(cli_secretary::PromptArgs),

    /// Check for a newer Senate release and install it.
    ///
    /// Reads the latest release (or the one --version names) from GitHub,
    /// as install.sh does, and replaces `senate` and `senated` beside the
    /// running `senate` once the download matches the release's
    /// SHA256SUMS.txt. Each is written beside the old one and renamed over
    /// it, never rewritten in place; a running daemon keeps its version
    /// until it is restarted. A Homebrew install is left to `brew upgrade
    /// senate`. SENATE_REPO and SENATE_DOWNLOAD_BASE_URL choose where
    /// releases come from.
    ///
    /// --restart has senated install the release itself (its copies, this
    /// command and Senate.app, verified and pinned) and restart once idle,
    /// so hosted sessions keep running; with no senated that can, it
    /// installs here and restarts the service. --machines and --machine
    /// update compute nodes through this control plane, which goes first.
    /// --status shows the [update] policy in force; --confirm-policy
    /// confirms a raised one (Touch ID on macOS).
    #[command(after_help = "Examples:
  senate update --check          Is there a newer release?
  senate update                  Install it (asks first on a terminal)
  senate update --yes            Install it without asking
  senate update --version 0.18.0 Install that release, older ones too
  senate update --dry-run        Show URLs and install dir, download nothing
  senate update --restart        Update everything and restart senated idle
  senate update --machines       Update this control plane, then its nodes
  senate update --machine mini   Update one compute node (control plane 1st)
  senate update --status         Policy in force and where an update stands
  senate update --confirm-policy Confirm a raised [update] policy")]
    Update(cli_update::Update),
    /// Bind this worktree to a committee, and suggest a session alias.
    ///
    /// Writes `.senate/committee` (untracked, kept per branch: switching
    /// branches swaps in that branch's own copy). Live sessions here pick
    /// it up at their next prompt. No daemon needed.
    ///
    /// Without a name, the committee is derived from where this is run, and
    /// printed with how: the repository's name (the last segment of the
    /// `origin` URL without `.git`; else the main worktree's folder; outside
    /// git, the directory's name), plus `-<branch>` unless on the default
    /// branch (what `origin/HEAD` points at, else main, master or trunk) or
    /// detached; lowercased, other characters becoming `-`, at most 63
    /// characters (a longer one ends in `-` and a short hash). Read-only.
    ///
    /// With --alias, `.senate/agent` is written too: a session started here
    /// is offered that alias. Run inside a coding session, that session
    /// takes the alias on the committee as well.
    ///
    /// With --duty, run inside a coding session, that session's seat gets
    /// its one-line duty right after joining (as `senate senator duty`).
    #[command(after_help = "Examples:
  senate join                    Derive the committee from repository and branch
  senate join refund-v2          Bind this worktree to refund-v2
  senate join --alias reviewer   Also name sessions here (and this one) reviewer
  senate join refund-v2 --duty 'reviews the server crate'
                                 Also set this session's duty there
  senate senator alias reviewer --session <id>
                                 Name a session from another terminal")]
    Join {
        #[command(flatten)]
        workspace: workspace::Options,
        /// The committee (default: derived from repository and branch).
        #[arg(add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// The alias sessions in this worktree are offered, e.g. reviewer;
        /// also given to the calling coding session.
        #[arg(long)]
        alias: Option<String>,
        /// This session's one-line duty on the committee, set right after
        /// joining, e.g. 'reviews the server crate'. Needs a coding session.
        #[arg(long, value_name = "TEXT")]
        duty: Option<String>,
        /// Open a brand-new committee directly as private (visible only to
        /// you and members you explicitly add).
        #[arg(long)]
        private: bool,
    },
    /// List, stop or resume this machine's hosted sessions.
    Session {
        #[command(subcommand)]
        command: SessionCmd,
    },
    /// List senators and their aliases, seat them, set their duty.
    Senator {
        #[command(subcommand)]
        command: SenatorCmd,
    },
    /// Operate a program in a scratch terminal: screen, keys, wait.
    ///
    /// Terminal use, for an agent that has to drive something interactive
    /// (a REPL, a debugger, an installer, a TUI under test) and for scripts.
    /// `open` runs the program with this shell's own rights and prints the
    /// terminal's id; the other commands, and an agent's `terminal` tool,
    /// take that id. A scratch terminal belongs to the coding session that
    /// opened it: nobody else's session can read or type into it, and it
    /// is closed when that session ends. From your own terminal you see
    /// them all (`list`), and can look at one or take it over (`attach`).
    #[command(after_help = "Examples:
  id=$(senate terminal open -- python3 -i)
  senate terminal wait $id --text '>>>'
  senate terminal type $id 'print(6 * 7)'
  senate terminal key $id enter
  senate terminal close $id")]
    #[command(hide = true)]
    Terminal(cli_terminal::Terminal),
    /// List and decide what awaits the Speaker.
    ///
    /// Read an item, and answer, close, forward or refuse it: the Speaker
    /// in person (or the owner of the agent serving as Speaker), from your
    /// own terminal.
    Desk(cli_desk::Desk),
    /// Grant or revoke a batch plan for an agent's batch dispatches.
    Batch {
        #[command(subcommand)]
        action: cli_batch::BatchCmd,
    },
    /// Grant, revoke or list collaborator access to your agent seats.
    Seat {
        #[command(subcommand)]
        action: cli_seat::SeatCmd,
    },
    /// List this control plane and its compute nodes.
    ///
    /// Each machine's name, whether it is online, its role, OS and
    /// architecture, how many hosted sessions it runs and its launch
    /// profiles. Pass a node's name to `senate spawn --machine`.
    #[command(after_help = "Examples:
  senate machines                     Every machine, this one first
  senate machines --json              The daemon's reply as JSON
  senate spawn claude --machine mini  Start a senator on node mini")]
    Machines {
        /// Print JSON: the machines as the daemon reports them.
        #[arg(long)]
        json: bool,
    },
    /// Set up and verify this machine.
    #[command(after_help = cli_help::locale().pick("示例：\n  senate setup                  预览并在终端中确认\n  senate setup --dry-run        仅预览\n  senate setup --local --person alice --yes", "Examples:\n  senate setup                  Preview setup and confirm on a terminal\n  senate setup --dry-run        Preview without prompting\n  senate setup --local --person alice --yes"))]
    #[command(args_conflicts_with_subcommands = true)]
    Setup {
        #[command(flatten)]
        onboarding: onboarding::Options,
        #[command(subcommand)]
        command: Option<SetupCmd>,
    },
    /// Show what waits for you; with --follow, as it arrives.
    ///
    /// Default view presents the unified Inbox: Approvals & Prompts (hosted
    /// terminal prompts, Codex approvals, Speaker desk/docket), Waiting
    /// Threads, and My Commissions (deduplicated against Waiting Threads).
    ///
    /// With --follow it stays in the foreground and prints answers, notes,
    /// questions and escalations (with their reason) as they arrive, on the
    /// committees this machine's sessions are on, or the one named. Following
    /// marks nothing as read.
    #[command(
        args_conflicts_with_subcommands = true,
        after_help = "Examples:
  senate inbox                  Unified inbox (approvals, desk, threads)
  senate inbox --approvals      Approvals, terminal prompts, and Speaker desk
  senate inbox --threads        Only threads waiting on you
  senate inbox --commissions    All sponsored commissions
  senate inbox --all            Also settled threads and idle seats
  senate inbox --mark-read      List, then mark what was new as read
  senate inbox close 12         Archive/close a settled thread
  senate inbox --follow         Print what is addressed to you live"
    )]
    Inbox {
        #[command(subcommand)]
        action: Option<InboxCmd>,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Show only approvals, hosted terminal prompts, and Speaker desk items.
        #[arg(long, conflicts_with_all = ["follow", "threads", "commissions"])]
        approvals: bool,
        /// Show only threads waiting on you.
        #[arg(long, conflicts_with_all = ["follow", "approvals", "commissions"])]
        threads: bool,
        /// Show all sponsored commissions.
        #[arg(long, conflicts_with_all = ["follow", "approvals", "threads"])]
        commissions: bool,
        /// Also list threads whose last word is an answer (they wait on no
        /// one) and seated senators with nothing going on.
        #[arg(long, conflicts_with = "follow")]
        all: bool,
        /// Mark every thread listed as new for you as read, after listing
        /// it. An escalation to you keeps waiting until you act on it.
        #[arg(long, conflicts_with = "follow")]
        mark_read: bool,
        /// Stay and print what is addressed to you as it arrives.
        #[arg(long)]
        follow: bool,
        /// With --follow, every committee on this machine.
        #[arg(long, requires = "follow", conflicts_with = "committee")]
        global: bool,
        /// With --follow, one JSON object per line.
        #[arg(long, requires = "follow")]
        json: bool,
    },
    /// Ask a question, assign work or leave a note.
    ///
    /// You speak as yourself. `<TO>` is a senator's name (an agent such as `claude`, or a person
    /// such as `bob`), whichever agent (`*`), `speaker`, a `senator::…`
    /// address, or a qualified name on another committee (`ledger::codex`).
    /// Text `-` is read from stdin; put `--` before text that starts with
    /// `-`. Goes to the primary Senate of this machine.
    #[command(after_help = "Examples:
  senate ask claude \"Where is the retry limit set?\"
  senate ask --work codex \"Review the change\" --wait
  senate ask --note claude \"The release is ready\"
  senate ask '*' \"Which header carries the key?\" --wait
  senate ask ledger::codex \"Is the schema frozen?\"
  git diff | senate ask reviewer -

Without --wait it returns at once: read the answer with `senate inbox`
(`--follow` to see it arrive) or `senate thread <seq>`. `'*'` is whichever
agent is free, `ledger::codex` an agent on another committee, `-` the text on
stdin.")]
    Ask {
        #[arg(long, conflicts_with = "note", help = cli_help::locale().pick("分派工作。", "Assign work."))]
        work: bool,
        #[arg(long, conflicts_with = "wait", help = cli_help::locale().pick("留下无需回复的便笺。", "Leave a note without requesting an answer."))]
        note: bool,
        /// Who to ask.
        #[arg(add = ArgValueCandidates::new(completion::recipients))]
        to: String,
        /// The question (`-`: read stdin).
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Stay until an answer arrives in the thread, or it is escalated to
        /// you (default 120 seconds), and print it; without it, return at once.
        #[arg(
            long,
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "120",
            value_name = "SECONDS"
        )]
        wait: Option<u64>,
        /// Print the daemon's result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Say something in an existing thread.
    ///
    /// You speak as yourself: a follow-up or a correction, to whoever took part in the thread.
    #[command(after_help = "Examples:
  senate reply 12 \"No: I meant the webhook retry.\"
  senate reply 12 - < notes.txt")]
    Reply {
        /// A seq in the thread (its root's, as `inbox` lists).
        #[arg(add = ArgValueCandidates::new(completion::threads))]
        thread: u64,
        /// What to say (`-`: read stdin).
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Print the daemon's result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run the Senate MCP server over stdio.
    #[command(hide = true)]
    Mcp {
        /// The coding runtime that started this server.
        #[arg(long, value_enum, conflicts_with = "acp_session")]
        runtime: Option<RuntimeFlag>,
        /// Old spelling of `--runtime agy`, kept for one release.
        #[arg(long, hide = true, conflicts_with_all = ["runtime", "acp_session"])]
        agy: bool,
        /// Exact session supplied by the owning Senate ACP client.
        #[arg(long, hide = true)]
        acp_session: Option<String>,
        /// Serve an external A2A secretary declared in `[[a2a_secretaries]]`:
        /// its `spawn` tool acts as that secretary, from an operator's own
        /// terminal only, and no other tool is served.
        #[arg(long, conflicts_with_all = ["runtime", "agy", "acp_session"])]
        a2a_secretary: Option<SenatorName>,
    },
    /// Run a coding session's hook.
    ///
    /// Claude Code / Codex hook entry point; reads the hook JSON on stdin.
    /// Always exits 0.
    #[command(hide = true)]
    Hook {
        /// The hook event.
        #[arg(value_enum)]
        event: HookKind,
        /// The coding runtime running the hook. Without it, the hook
        /// input says (Claude Code unless it names a Codex rollout).
        #[arg(long, value_enum)]
        runtime: Option<RuntimeFlag>,
        /// Old spelling of `--runtime codex`, kept for one release.
        #[arg(long, hide = true, conflicts_with_all = ["runtime", "agy"])]
        codex: bool,
        /// Old spelling of `--runtime agy`, kept for one release.
        #[arg(long, hide = true, conflicts_with = "runtime")]
        agy: bool,
    },
    /// Show the daemon, the Senate, sessions and delivery.
    ///
    /// The daemon and the Senate it is connected to, the committee's chair,
    /// each agent's delivery state, and the registered sessions. Scoped to
    /// this directory's committee unless --global or --committee is given;
    /// outside a bound directory it shows every committee.
    #[command(after_help = "Examples:
  senate status
  senate status --global
  senate status --committee refund-v2
  senate status --full-ids    Complete IDs, e.g. for `senator alias --session`")]
    Status {
        #[command(flatten)]
        scope: DisplayScope,
        /// Show complete session and senator IDs.
        #[arg(long)]
        full_ids: bool,
        /// Include inactive agents and sessions.
        #[arg(long)]
        all: bool,
    },
    /// List, archive or unarchive committees, with chairs and members.
    #[command(after_help = "Examples:
  senate committee                         The open ones
  senate committee list --archived         The archived ones
  senate committee archive api-test sim-relay
                                            Hide them (asks first on a terminal)
  senate committee unarchive api-test      Bring one back")]
    Committee {
        #[command(subcommand)]
        action: Option<CommitteeCmd>,
    },
    /// Start a coding agent in the background as a senator.
    ///
    /// Starts the Claude Code, Codex or Antigravity (agy) TUI, or any
    /// ACP agent under `senate session acp`, in a Senate-owned terminal,
    /// seats it on the committee and prints its senator name. Open its
    /// terminal with `--attach` or `senate attach`.
    #[command(after_help = "Examples:
  senate spawn claude                    On this directory's committee
  senate spawn codex --alias reviewer    With a name to address it by
  senate spawn --profile review          Use this machine's review settings
  senate spawn claude --dir ../refund    On the committee bound in ../refund
  senate spawn codex --prompt 'Review the open PR'
                                         Send it a first request once seated
  senate spawn claude --model opus --effort high
                                         Not the runtime's default model
  senate spawn codex --speed ultrafast   Codex's service tier for this senator
  senate spawn agy --prompt 'Triage the failing tests'
                                         An Antigravity CLI senator
  senate spawn acp -- opencode acp       Any Agent Client Protocol agent
  senate spawn acp --agent gemini --permission-mode auto_edits
  senate spawn claude --machine mini     On compute node mini
  senate attach reviewer                 Open its terminal (Ctrl-] detaches)")]
    Spawn(SpawnArgs),
    /// Open a hosted terminal, starting it if needed.
    ///
    /// Stopped sessions are restored and paused ones resumed. Press Ctrl-] to detach.
    ///
    /// After /new or /clear in hosted Codex, Senate still delivers to the
    /// original thread, which the TUI no longer shows. Exit that TUI and use
    /// senate session resume to return. A Codex session that was live before restore
    /// stays live on host close because a native client may remain.
    ///
    /// Hosted Claude keeps the senator when the same process reports a new
    /// session after /clear or /resume. A refused change appears in status.
    /// The configured executable must be Claude itself or a wrapper that execs it.
    ///
    /// With --read-only the terminal is only shown: nothing typed reaches
    /// the session, its size is left as it is, and any number of people can
    /// look at once, beside whoever is attached. It never starts a session. Ctrl-] leaves.
    Attach {
        /// Connect to an already-running session through this paired
        /// machine. Without it, Senate finds the machine a named senator
        /// runs on and connects there (or looks on `[remote]
        /// default_machine` when senate.toml sets one).
        #[arg(long, add = ArgValueCandidates::new(remote_cli::complete_machines))]
        machine: Option<Name>,
        /// Attach on this machine only: never look on another, and ignore
        /// `[remote] default_machine`.
        #[arg(long, conflicts_with = "machine")]
        local: bool,
        /// Primary name, alias, chair, committee::chair, secretary or speaker.
        /// Bare chair follows this directory's committee. Without a selector,
        /// choose a hosted session in the terminal.
        #[arg(add = ArgValueCandidates::new(completion::sessions))]
        senator: Option<String>,
        /// Select an exact native session ID (used by the app).
        #[arg(long, hide = true, conflicts_with = "senator")]
        session: Option<String>,
        /// Look without typing: every key but Ctrl-] is dropped.
        #[arg(long, visible_alias = "readonly")]
        read_only: bool,
        /// Take the session from the terminal that has it open: that
        /// terminal is restored, told, and let go, and this one attaches.
        #[arg(long, conflicts_with = "read_only")]
        takeover: bool,
    },
    #[command(hide = true)]
    SessionHost {
        id: EventId,
        runtime: HostedRuntime,
        cwd: PathBuf,
        session_id: String,
        #[arg(long)]
        program: PathBuf,
        #[arg(long)]
        resume: bool,
        #[arg(long)]
        codex_remote: Option<String>,
        #[arg(long)]
        codex_lease: Option<PathBuf>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        /// The ACP launch (JSON) an acp session's `senate session acp` is given.
        #[arg(long)]
        acp: Option<String>,
        /// The review mode the daemon resolved from the person's configuration.
        #[arg(long)]
        review_mode: Option<crate::review_mode::ReviewMode>,
        /// See `host::prompt::QUIET`.
        #[arg(long)]
        prompt_quiet_ms: Option<u64>,
    },
    #[command(hide = true)]
    SessionCodexBackend {
        id: EventId,
        program: PathBuf,
        cwd: PathBuf,
    },
    /// The host of a scratch terminal, started by `senate terminal open`.
    #[command(hide = true)]
    TerminalHost {
        id: EventId,
        #[arg(long)]
        rows: u16,
        #[arg(long)]
        cols: u16,
        #[arg(long)]
        cwd: PathBuf,
        #[arg(required = true, last = true)]
        command: Vec<std::ffi::OsString>,
    },
    /// Manual checks of the delivery plumbing.
    #[command(hide = true)]
    Debug {
        #[command(subcommand)]
        command: DebugCmd,
    },
    #[command(about = cli_help::locale().pick("查看讨论串或执行相关操作。", "Read, send, forward, assign, authorize or close a thread."))]
    #[command(args_conflicts_with_subcommands = true, arg_required_else_help = true)]
    Thread {
        #[command(subcommand)]
        command: Option<ThreadCmd>,
        #[command(flatten)]
        show: Option<ShowThread>,
    },
    /// Read a committee's brief, the Senate-wide agendas first.
    ///
    /// What a coding session reads when it starts: the Senate-wide `office`
    /// agendas (when this is another committee and they can be read), then
    /// the committee's brief: top of mind, agendas, open proposals, standing
    /// orders, decisions, open questions, checkpoints and members.
    #[command(about = cli_help::locale().pick("阅读委员会简报，全院议程在前。", "Read a committee's brief, Senate-wide agendas first."))]
    #[command(after_help = "Examples:
  senate brief                     This directory's committee
  senate brief --committee ops     Another committee
  senate brief --json              The brief as JSON")]
    Brief {
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Print the brief as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Read, open, revise, approve or reject proposals (议案).
    ///
    /// A proposal is one exact revision a person approves or rejects: a
    /// decision, an agenda, or a standing order. Approving binds the
    /// revision you read (`--revision`, or the one shown) and asks you to
    /// confirm in person; a revision made after you read it is refused.
    #[command(about = cli_help::locale().pick("阅读、提出、批准或否决议案。", "Read, open, approve or reject proposals."))]
    #[command(after_help = "Examples:
  senate proposal list                 Open proposals on this committee
  senate proposal show 120             Read one whole
  senate proposal approve 120          Approve the revision shown
  senate proposal reject 120 --reason 'Not this quarter'")]
    Proposal {
        #[command(subcommand)]
        command: cli_proposal::ProposalCmd,
    },
    /// List, set, close or propose agendas (议程).
    #[command(about = cli_help::locale().pick("列出、设定、关闭或提出议程。", "List, set, close or propose agendas."))]
    #[command(after_help = "Examples:
  senate agenda list                   Senate-wide, then this committee's
  senate agenda propose q1 --title 'Ship M2' --resolution 'Set the agenda'
  senate agenda close q1")]
    Agenda {
        #[command(subcommand)]
        command: cli_agenda::AgendaCmd,
    },
    /// List, propose, run, pause, resume or revoke standing orders (常设令).
    #[command(about = cli_help::locale().pick("查看、提出、运行或管理常设令。", "Read, propose, run or manage standing orders."))]
    #[command(after_help = "Examples:
  senate order list                    How each order is running
  senate order show nightly            Prompt, schedule, backlog
  senate order run nightly             Run it now
  senate order token issue nightly --label ci")]
    Order {
        #[command(subcommand)]
        command: cli_order::OrderCmd,
    },
    #[command(about = cli_help::locale().pick("打开 Senate 应用页面并管理场景。", "Open Senate app pages and manage scenes."))]
    App {
        #[command(subcommand)]
        command: AppCmd,
    },
}

#[derive(Args)]
struct DisplayScope {
    /// Show all committees on this machine.
    #[arg(long, conflicts_with = "committee")]
    global: bool,
    /// Show this committee. Defaults to the current worktree's committee.
    #[arg(long, add = ArgValueCandidates::new(completion::committees))]
    committee: Option<CommitteeId>,
}

impl DisplayScope {
    async fn resolve(self, paths: &Paths) -> anyhow::Result<Option<CommitteeId>> {
        if self.global || self.committee.is_some() {
            return Ok(self.committee);
        }
        let settings = Settings::load(&paths.config());
        let cwd = std::env::current_dir()?;
        Ok(binding::directory_committee(paths, &cwd, &settings).await)
    }
}

fn parse_seat_name(raw: &str) -> Result<SenatorName, senate_core::SenatorNameError> {
    raw.strip_prefix("senator::").unwrap_or(raw).parse()
}

fn init_logging(default: &str) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    // A second init (never expected) is harmless to ignore.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn runtime(multi: bool) -> anyhow::Result<tokio::runtime::Runtime> {
    let mut b = if multi {
        tokio::runtime::Builder::new_multi_thread()
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    Ok(b.enable_all().build()?)
}

/// Read stdin to the end, giving up after `timeout` (Claude closes it, but a
/// hook must never hang on a stdin that stays open).
fn read_stdin(timeout: Duration) -> Result<Option<String>, std::sync::mpsc::RecvTimeoutError> {
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new().spawn(move || {
        let mut s = String::new();
        let r = std::io::stdin().read_to_string(&mut s).map(|_| s);
        // The receiver is gone if we already timed out; nothing to do then.
        let _ = tx.send(r);
    });
    rx.recv_timeout(timeout).map(Result::ok)
}

/// Hooks never fail and never print anything but their one JSON line.
/// `--runtime` on the plumbing commands (`hook`, `mcp`): the coding
/// runtimes that run Senate's hooks and MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum RuntimeFlag {
    Claude,
    Codex,
    Agy,
}

impl RuntimeFlag {
    /// The runtime `--runtime`, or one of the old `--codex` / `--agy`
    /// flags, names. `None`: none was given.
    fn chosen(runtime: Option<Self>, codex: bool, agy: bool) -> Option<Runtime> {
        let flag = runtime
            .or_else(|| codex.then_some(Self::Codex))
            .or_else(|| agy.then_some(Self::Agy))?;
        Some(match flag {
            Self::Claude => Runtime::Claude,
            Self::Codex => Runtime::Codex,
            Self::Agy => Runtime::Agy,
        })
    }
}

/// The committee named, else the one this directory resolves to
/// (`senate where`).
async fn committee_here(named: Option<CommitteeId>) -> anyhow::Result<CommitteeId> {
    let (paths, settings) = settings_here();
    match binding::committee_here(&paths, named, &settings).await {
        Ok(committee) => Ok(committee),
        // Nothing binds one here: name the committees there are to choose.
        Err(error) => {
            match daemon_call::<Vec<ipc::RosterCommittee>>(&paths, &Request::Roster).await {
                Ok(rows) if !rows.is_empty() => {
                    let list = rows
                        .iter()
                        .map(|row| row.committee.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    Err(anyhow::anyhow!(cli_locale().pick(
                        format!("{error:#}。委员会：{list}"),
                        format!("{error:#}. Committees: {list}"),
                    )))
                }
                _ => Err(error),
            }
        }
    }
}

fn settings_here() -> (Paths, Settings) {
    let paths = Paths::from_env().unwrap_or_else(|_| Paths::new("."));
    let settings = Settings::load(&paths.config());
    (paths, settings)
}

async fn daemon_call<T: serde::de::DeserializeOwned>(
    paths: &Paths,
    request: &Request,
) -> anyhow::Result<T> {
    let timeout = if announce_authentication(request) {
        crate::app_confirmation::LIFETIME + Duration::from_secs(5)
    } else {
        Duration::from_secs(20)
    };
    Ok(ipc::request(&paths.socket(), request, Duration::from_secs(1), timeout).await?)
}

fn host_call<T: serde::de::DeserializeOwned>(request: &Request) -> anyhow::Result<T> {
    let paths = Paths::from_env()?;
    Ok(runtime(false)?.block_on(ipc::request(
        &paths.socket(),
        request,
        Duration::from_secs(1),
        crate::host::REQUEST_TIMEOUT,
    ))?)
}

fn on_a_terminal() -> bool {
    use std::io::IsTerminal as _;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn cli_locale() -> Locale {
    Paths::from_env().map_or(Locale::En, |paths| BridgeConfig::locale_at(&paths.config()))
}

/// `command` (`senate attach`, `senate watch`) needs a terminal;
/// `instead` says what works without one.
fn require_terminal(command: &str, instead: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        on_a_terminal(),
        "{}",
        cli_locale().pick(
            format!("`{command}` 需要 stdin 和 stdout 都是终端。{instead}"),
            format!("`{command}` needs a terminal on stdin and stdout. {instead}"),
        )
    );
    Ok(())
}

/// The words of a message, or stdin when they are a lone `-`.
pub(super) fn message_text(words: Vec<String>) -> anyhow::Result<String> {
    let text = if words == ["-"] {
        let mut s = String::new();
        std::io::stdin()
            .read_to_string(&mut s)
            .context("reading the text from stdin")?;
        s.trim_end().to_string()
    } else {
        words.join(" ")
    };
    anyhow::ensure!(!text.trim().is_empty(), "there is no text to send");
    Ok(text)
}

fn print_json(value: &impl serde::Serialize) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn run(command: Cmd, output: Output) -> anyhow::Result<()> {
    match command {
        Cmd::Directory {
            query,
            committee,
            json,
        } => {
            let (paths, settings) = settings_here();
            let reply = runtime(false)?.block_on(daemon_call(
                &paths,
                &Request::Directory {
                    session: SessionSelector::default(),
                    query,
                    committee,
                },
            ))?;
            if json {
                print_json(&reply)
            } else {
                output.print(&mcp::discovery::directory(&reply, settings.locale));
                Ok(())
            }
        }
        Cmd::App { command } => run_app(command),
        Cmd::Brief { committee, json } => run_brief(committee, json, output),
        Cmd::Proposal { command } => cli_proposal::run(command, output),
        Cmd::Agenda { command } => cli_agenda::run(command, output),
        Cmd::Order { command } => cli_order::run(command, output),
        Cmd::Thread {
            command: Some(command),
            ..
        } => run_thread(command, output),
        Cmd::Thread {
            command: None,
            show,
        } => run_thread(
            ThreadCmd::Show(
                show.context(cli_locale().pick("请输入讨论串编号。", "Supply a thread number."))?,
            ),
            output,
        ),
        Cmd::Committee { action } => run_committee(
            action.unwrap_or(CommitteeCmd::List {
                archived: false,
                public: false,
            }),
            output,
        ),
        Cmd::Hook { .. } => Ok(()),
        Cmd::Watch(args) => run_watch(args, output),
        Cmd::Secretary(args) => cli_secretary::run_prompt(args, output),
        Cmd::Session { command } => run_session(command, output),
        Cmd::Senator { command } => run_senator(command, output),
        Cmd::Terminal(args) => cli_terminal::run(args),
        Cmd::Desk(args) => cli_desk::run(args),
        Cmd::Batch { action } => cli_batch::run(action),
        Cmd::Seat { action } => cli_seat::run(action),
        Cmd::Schedule(args) => cli_schedule::run(args),
        Cmd::Update(args) => cli_update::run(args, cli_locale()),
        Cmd::Setup {
            command: Some(command),
            ..
        } => run_setup(command, output),
        Cmd::Setup {
            command: None,
            onboarding,
        } => onboarding::run(onboarding, output),
        Cmd::Join {
            workspace,
            committee,
            alias,
            duty,
            private,
        } => workspace::join(workspace, committee, alias, duty, private, output),
        Cmd::Inbox {
            action,
            committee,
            approvals,
            threads,
            commissions,
            all,
            mark_read,
            follow,
            global,
            json,
        } => run_inbox(
            InboxArgs {
                action,
                committee,
                approvals,
                threads,
                commissions,
                all,
                mark_read,
                follow,
                global,
                json,
            },
            output,
        ),
        Cmd::Ask {
            work,
            note,
            to,
            text,
            committee,
            wait,
            json,
        } => {
            let kind = if work {
                SayKind::Request
            } else if note {
                SayKind::Note
            } else {
                SayKind::Question
            };
            speak_new(kind, to, text, committee, wait, json, output)
        }
        Cmd::Reply {
            thread,
            text,
            committee,
            json,
        } => run_reply(thread, text, committee, json, output),
        Cmd::Spawn(args) => run_spawn(args, output),
        Cmd::Machines { json } => cli_machines::run(json),
        Cmd::Attach {
            machine,
            local,
            senator,
            session,
            read_only,
            takeover,
        } => run_attach(machine, local, senator, session, read_only, takeover),
        Cmd::SessionHost {
            id,
            runtime: harness,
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
        } => run_session_host(SessionHostArgs {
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
        }),
        Cmd::SessionCodexBackend { id, program, cwd } => {
            let paths = Paths::from_env()?;
            runtime(false)?.block_on(crate::host::codex_backend::supervise(
                &paths, &id, &program, &cwd,
            ))
        }
        Cmd::TerminalHost {
            id,
            rows,
            cols,
            cwd,
            command,
        } => {
            let paths = Paths::from_env()?;
            runtime(false)?.block_on(crate::host::scratch::run(
                &paths,
                &id,
                &crate::host::scratch::Program {
                    argv: &command,
                    cwd: &cwd,
                    rows,
                    cols,
                },
            ))
        }
        Cmd::Mcp {
            runtime: flag,
            agy,
            acp_session,
            a2a_secretary,
        } => run_mcp(flag, agy, acp_session, a2a_secretary),
        Cmd::Status {
            scope,
            full_ids,
            all,
        } => run_status(scope, full_ids, all, output),
        Cmd::Debug { command } => run_debug(command, output),
    }
}

/// Recognize only the installer grammar. Leave diagnostics, help and
/// alternate flag order to the full parser. Share its value enums.
fn fast_hook(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Option<(Option<PathBuf>, HookKind, Option<Runtime>)> {
    use clap::ValueEnum;
    let first = args.next()?;
    let home = match first.to_str()? {
        "hook" => None,
        "--home" => {
            let dir = args.next()?;
            if dir.is_empty() || dir.as_encoded_bytes().starts_with(b"-") {
                return None;
            }
            Some(PathBuf::from(dir))
        }
        arg => Some(PathBuf::from(
            arg.strip_prefix("--home=").filter(|v| !v.is_empty())?,
        )),
    };
    if home.is_some() && args.next()? != "hook" {
        return None;
    }
    let event = HookKind::from_str(args.next()?.to_str()?, false).ok()?;
    let runtime = match args.next() {
        None => None,
        Some(flag) => Some(match flag.to_str()? {
            "--codex" => RuntimeFlag::Codex,
            "--agy" => RuntimeFlag::Agy,
            "--runtime" => RuntimeFlag::from_str(args.next()?.to_str()?, false).ok()?,
            arg => RuntimeFlag::from_str(arg.strip_prefix("--runtime=")?, false).ok()?,
        }),
    };
    args.next()
        .is_none()
        .then_some((home, event, RuntimeFlag::chosen(runtime, false, false)))
}

/// Run the `senate` command with the process's arguments. This is all of
/// the command: the `senate-bridge` and `senate` packages both install a
/// binary that only calls it.
pub fn main() -> ExitCode {
    completion::complete();
    crate::update::remove_aside_beside_self();
    if let Some((home, event, runtime)) = fast_hook(std::env::args_os().skip(1)) {
        if let Some(home) = home
            && let Err(error) = Paths::set_process_home(home)
        {
            eprintln!("senate: {error}");
            return ExitCode::FAILURE;
        }
        run_hook(event, runtime);
        return ExitCode::SUCCESS;
    }
    let terminal = Terminal::stdout();
    let mut cli = cli_help::parse(terminal);
    if let Some(home) = cli.home.take()
        && let Err(error) = Paths::set_process_home(home)
    {
        eprintln!("senate: {error}");
        return ExitCode::FAILURE;
    }
    if let Some(Cmd::Hook {
        event,
        runtime,
        codex,
        agy,
    }) = cli.command
    {
        run_hook(event, RuntimeFlag::chosen(runtime, codex, agy));
        return ExitCode::SUCCESS;
    }
    let output = Output {
        terminal,
        verbose: cli.verbose,
    };
    match run_cli(cli, output) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // The program `terminal wait` waited on said how it ended: that
            // is the answer, already printed.
            if let Some(ProgramExit(code)) = e.downcast_ref::<ProgramExit>() {
                return ExitCode::from(*code);
            }
            eprintln!("senate: {}", describe_error(&e));
            ExitCode::from(Status::of(&e) as u8)
        }
    }
}

/// What `senate` exits with when a command fails: a contract scripts and
/// agents rely on, so a value never changes meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    /// Anything not below.
    Failure = 1,
    /// The command was used wrongly: invalid arguments (clap's own errors
    /// exit with 2 too).
    Usage = 2,
    /// What the command names is not there, or names more than one thing.
    NotFound = 3,
    /// The Senate daemon could not be reached, or stopped answering.
    Unreachable = 4,
    /// Refused at an authorization boundary: only a person may do it, or
    /// only a chair, or the person declined a confirmation.
    Refused = 5,
}

impl Status {
    /// The status `error` ends `senate` with: the first cause in its chain
    /// that says.
    pub(crate) fn of(error: &anyhow::Error) -> Self {
        error
            .chain()
            .find_map(|cause| {
                if let Some(classified) = cause.downcast_ref::<Classified>() {
                    return Some(classified.status);
                }
                // A check made here rather than by the daemon.
                if let Some(local) = cause.downcast_ref::<ipc::IpcError>() {
                    return Some(Self::of_code(&local.code));
                }
                match cause.downcast_ref::<ipc::ClientError>()? {
                    ipc::ClientError::Connect { .. }
                    | ipc::ClientError::Timeout
                    | ipc::ClientError::Io(_) => Some(Self::Unreachable),
                    ipc::ClientError::Protocol(_) => Some(Self::Failure),
                    ipc::ClientError::Remote(remote) => Some(Self::of_code(&remote.code)),
                }
            })
            .unwrap_or(Self::Failure)
    }

    /// The status a daemon error code ([`ipc::codes`]) stands for.
    fn of_code(code: &str) -> Self {
        use ipc::codes;
        match code {
            codes::BAD_REQUEST => Self::Usage,
            codes::NO_SESSION | codes::AMBIGUOUS_RECIPIENT => Self::NotFound,
            codes::VIEWER_HOST_UNREACHABLE => Self::Unreachable,
            codes::NOT_A_PERSON
            | codes::NOT_PRESIDING
            | codes::NOT_CHAIRING
            | codes::CONFIRMATION_DECLINED
            | codes::CONFIRMATION_EXPIRED => Self::Refused,
            // `server` is the server refusing as often as it being away:
            // no promise either way.
            _ => Self::Failure,
        }
    }
}

/// A failure the CLI itself found, with the [`Status`] it exits with.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(crate) struct Classified {
    pub(crate) status: Status,
    pub(crate) message: String,
}

impl Classified {
    pub(crate) fn error(status: Status, message: impl Into<String>) -> anyhow::Error {
        Self {
            status,
            message: message.into(),
        }
        .into()
    }
}

/// `senate terminal wait` mirrors the waited program's exit status: exit
/// with this, printing nothing more.
#[derive(Debug, thiserror::Error)]
#[error("the program exited with status {0}")]
pub(crate) struct ProgramExit(pub(crate) u8);

fn run_cli(cli: Cli, output: Output) -> anyhow::Result<()> {
    match (cli.command, cli.prompt) {
        (Some(command), _) => run(command, output),
        (None, Some(prompt)) => run_watch_with_secretary_prompt(output, prompt),
        (None, None) if on_a_terminal() => run_watch(default_watch_args()?, output),
        (None, None) => run(
            Cmd::Status {
                scope: DisplayScope {
                    global: false,
                    committee: None,
                },
                full_ids: false,
                all: false,
            },
            output,
        ),
    }
}

fn default_watch_args() -> anyhow::Result<WatchArgs> {
    let matches =
        WatchArgs::augment_args(clap::Command::new("watch")).try_get_matches_from(["watch"])?;
    Ok(WatchArgs::from_arg_matches(&matches)?)
}

fn run_watch_with_secretary_prompt(output: Output, prompt: String) -> anyhow::Result<()> {
    cli_attach::run_watch_with_secretary_prompt(default_watch_args()?, output, prompt)
}

#[cfg(test)]
mod exit_tests {
    use super::*;

    fn remote(code: &str) -> anyhow::Error {
        ipc::ClientError::Remote(ipc::IpcError::new(code, "no")).into()
    }

    #[test]
    fn each_failure_exits_with_its_own_status() {
        use ipc::codes;
        let cases: [(anyhow::Error, Status); 15] = [
            (anyhow::anyhow!("anything else"), Status::Failure),
            (remote(codes::INTERNAL), Status::Failure),
            (remote(codes::SERVER), Status::Failure),
            (remote(codes::BAD_REQUEST), Status::Usage),
            (remote(codes::NO_SESSION), Status::NotFound),
            (remote(codes::AMBIGUOUS_RECIPIENT), Status::NotFound),
            (
                ipc::ClientError::Connect {
                    path: "/nowhere".into(),
                    source: std::io::ErrorKind::NotFound.into(),
                }
                .into(),
                Status::Unreachable,
            ),
            (ipc::ClientError::Timeout.into(), Status::Unreachable),
            (remote(codes::NOT_A_PERSON), Status::Refused),
            (
                ipc::IpcError::new(codes::NOT_A_PERSON, "from your own terminal").into(),
                Status::Refused,
            ),
            (remote(codes::NOT_CHAIRING), Status::Refused),
            (remote(codes::NOT_PRESIDING), Status::Refused),
            (remote(codes::CONFIRMATION_DECLINED), Status::Refused),
            (
                Classified::error(Status::NotFound, "no such terminal"),
                Status::NotFound,
            ),
            (Classified::error(Status::Usage, "bad id"), Status::Usage),
        ];
        for (error, status) in cases {
            assert_eq!(Status::of(&error), status, "{error:#}");
        }
        assert_eq!(
            [
                Status::Failure,
                Status::Usage,
                Status::NotFound,
                Status::Unreachable,
                Status::Refused
            ]
            .map(|status| status as u8),
            [1, 2, 3, 4, 5],
            "the numbers are a contract"
        );
    }

    #[test]
    fn a_status_survives_added_context() {
        let error = Err::<(), _>(remote(ipc::codes::NOT_A_PERSON))
            .context("opening the terminal")
            .unwrap_err();
        assert_eq!(Status::of(&error), Status::Refused);
        let error = Err::<(), _>(Classified::error(Status::NotFound, "gone"))
            .context("waiting")
            .unwrap_err();
        assert_eq!(Status::of(&error), Status::NotFound);
    }

    #[test]
    fn clap_usage_errors_exit_with_the_usage_status() {
        let error = <Cli as clap::CommandFactory>::command()
            .try_get_matches_from(["senate", "terminal", "wait"])
            .unwrap_err();
        assert_eq!(error.exit_code(), Status::Usage as i32);
    }

    #[test]
    fn session_list_and_inspect_commands_take_json() {
        for args in [
            &["senate", "session", "list", "--json"][..],
            &["senate", "session", "list", "--all", "--json"],
            &["senate", "session", "history", "--json"],
            &["senate", "session", "history", "--search", "x", "--json"],
            &["senate", "session", "show", "reviewer", "--json"],
            &["senate", "session", "profiles", "--json"],
            &["senate", "terminal", "wait", "5FAV", "--exit"],
            &[
                "senate",
                "terminal",
                "wait",
                "5FAV",
                "--text",
                "ok",
                "--exit-status",
            ],
        ] {
            let matches = <Cli as clap::CommandFactory>::command().try_get_matches_from(args);
            assert!(matches.is_ok(), "{args:?}: {}", matches.unwrap_err());
        }
        for args in [
            &["senate", "session", "list", "--json", "--all-machines"][..],
            &[
                "senate", "terminal", "wait", "5FAV", "--exit", "--text", "ok",
            ],
        ] {
            let error = <Cli as clap::CommandFactory>::command()
                .try_get_matches_from(args)
                .unwrap_err();
            assert_eq!(error.exit_code(), 2, "{args:?}");
        }
    }
}

#[cfg(test)]
#[test]
fn fast_hook_matches_clap() {
    for prefix in ["", "--home foo", "--home=dir"] {
        for event in [
            "session-start",
            "session-end",
            "stop",
            "hosted-approval",
            "pre-invocation",
            "user-prompt-submit",
        ] {
            for suffix in [
                "",
                "--runtime codex",
                "--runtime=codex",
                "--runtime claude",
                "--runtime=claude",
                "--runtime agy",
                "--runtime=agy",
                "--codex",
                "--agy",
            ] {
                let line = format!("{prefix} hook {event} {suffix}");
                let args = line.split_whitespace();
                let cli =
                    Cli::try_parse_from(std::iter::once("senate").chain(args.clone())).unwrap();
                let Some(Cmd::Hook {
                    event,
                    runtime,
                    codex,
                    agy,
                }) = cli.command
                else {
                    panic!("{line}")
                };
                assert_eq!(
                    fast_hook(args.map(Into::into)),
                    Some((cli.home, event, RuntimeFlag::chosen(runtime, codex, agy))),
                    "{line}"
                );
            }
        }
    }
    for suffix in [
        "--runtime x",
        "--agy --codex",
        "--codex --runtime=codex",
        "--runtime claude --agy",
        "--runtime",
        "--runtime=codex --runtime codex",
        "--runtime=agy x",
        "--other",
        "--help",
        "-h",
        "-V",
        "--version",
        "-v",
        "--verbose",
    ] {
        let args = ["hook", "stop"]
            .into_iter()
            .chain(suffix.split_whitespace());
        assert!(fast_hook(args.clone().map(Into::into)).is_none());
        assert_eq!(
            Cli::try_parse_from(std::iter::once("senate").chain(args)).is_ok(),
            matches!(suffix, "-v" | "--verbose"),
            "{suffix}"
        );
    }
}
