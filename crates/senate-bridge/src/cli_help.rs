//! `senate --help`: the commands under headings, in the order a person
//! meets them, the same whether it is read in a terminal or through a pipe.
//! The words come from the doc comments in `cli.rs`; a terminal adds
//! wrapping to its width and emphasis on the headings.

use std::fmt::Write as _;
use std::io::{Write, stdout};

use crate::terminal::Terminal;
use clap::{Command, CommandFactory, FromArgMatches, error::ErrorKind};

use super::Cli;

/// Every visible command, once, under its heading.
const GROUPS: &[(&str, &str, &[&str])] = &[
    (
        "日常操作",
        "Daily workflow",
        &[
            "status",
            "inbox",
            "watch",
            "secretary",
            "ask",
            "reply",
            "spawn",
            "attach",
            "join",
        ],
    ),
    (
        "资源",
        "Resources",
        &[
            "committee",
            "directory",
            "thread",
            "session",
            "senator",
            "desk",
            "batch",
            "seat",
            "app",
        ],
    ),
    (
        "治理",
        "Governance",
        &["brief", "proposal", "agenda", "order"],
    ),
    (
        "本机管理",
        "Machine",
        &["setup", "machines", "schedule", "update"],
    ),
];

const FOOTER: &str = "\
Run `senate help <command>` for details.
Run `senate help thread` for mailbox operations.

Start here:
  senate                          Watch hosted terminals (status in a pipe)
  senate inbox                    What waits for you?
  senate ask claude \"...\" --wait  Ask an agent and stay for the answer

First time on this machine:
  senate setup                    Set up this machine and verify it
  senate join                     Choose a committee in each repository
";

const FOOTER_ZH: &str = "\
运行 `senate help <command>` 查看用法，或用 `senate help thread` 查看讨论串操作。

从这里开始：
  senate                          查看托管终端（管道中显示状态）
  senate inbox                    查看待处理事项
  senate ask claude \"...\" --wait  提问并等待答复

首次使用这台机器：
  senate setup                    配置并检查本机
  senate join                     在每个仓库中选择委员会
";

/// Clap builds the whole tree even for a hook. Read the help language once.
pub(super) fn locale() -> senate_core::Locale {
    static LOCALE: std::sync::OnceLock<senate_core::Locale> = std::sync::OnceLock::new();
    *LOCALE.get_or_init(super::cli_locale)
}

pub(super) fn parse(terminal: Option<Terminal>) -> Cli {
    let mut command = command(terminal);
    let mut args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if let Some((renamed, old, new)) = super::cli_legacy::rewrite(&args) {
        super::cli_legacy::point(&old, &new);
        args = renamed;
    }
    if let Some(unknown) = unknown_subcommand_help(&command, &args) {
        command
            .error(
                ErrorKind::InvalidSubcommand,
                format!("unrecognized subcommand '{unknown}'"),
            )
            .exit();
    }
    let parsed = command
        .try_get_matches_from_mut(args)
        .and_then(|mut matches| {
            Cli::from_arg_matches_mut(&mut matches).map_err(|error| error.format(&mut command))
        });
    match (parsed, terminal) {
        (Ok(cli), _) => cli,
        (Err(error), Some(terminal)) if error.kind() == ErrorKind::DisplayHelp => {
            let help = render(&error.to_string(), terminal);
            let _ = stdout().lock().write_all(help.as_bytes());
            std::process::exit(error.exit_code());
        }
        (Err(error), _) => error.exit(),
    }
}

fn unknown_subcommand_help(command: &Command, args: &[std::ffi::OsString]) -> Option<String> {
    let mut iter = args.iter().skip(1).peekable();
    while let Some(arg) = iter.peek() {
        let text = arg.to_str()?;
        if matches!(text, "-v" | "--verbose") {
            iter.next();
            continue;
        }
        break;
    }
    let first = iter.next()?.to_str()?;
    if first.starts_with('-') || first == "help" {
        return None;
    }
    let has_help = iter.any(|arg| matches!(arg.to_str(), Some("-h" | "--help")));
    if !has_help {
        return None;
    }
    let known = command
        .get_subcommands()
        .any(|sub| sub.get_name() == first || sub.get_all_aliases().any(|alias| alias == first));
    (!known).then(|| first.to_owned())
}

fn command(terminal: Option<Terminal>) -> Command {
    let locale = locale();
    let mut command = Cli::command();
    if locale == senate_core::Locale::Zh {
        command = command.about("通过 Senate 联系编程智能体并查看待办事项。");
        for (name, about) in [
            ("status", "查看守护进程、委员会、会话与消息投递状态。"),
            ("inbox", "查看或持续关注待办事项。"),
            ("ask", "提问、分派工作或留言。"),
            ("reply", "回复已有讨论串。"),
            ("spawn", "在后台启动编程智能体。"),
            ("attach", "连接托管终端，需要时启动它。"),
            ("join", "将当前工作树绑定到委员会。"),
            ("committee", "列出和管理委员会、绑定、记忆与统计。"),
            ("session", "管理托管会话和启动配置。"),
            ("senator", "管理参议员、别名和职责。"),
            ("desk", "处理议长待办事项并管理秘书和工作凭据。"),
            ("batch", "授予或撤销批次计划。"),
            ("seat", "授予、撤销或查看席位协作者授权。"),
            ("setup", "配置本机并检查运行状态。"),
            ("machines", "列出控制平面及其计算节点。"),
            ("update", "检查并安装 Senate 更新。"),
        ] {
            command = command.mut_subcommand(name, |sub| sub.about(about));
        }
    }
    let footer = locale.pick(FOOTER_ZH, FOOTER);
    let options = locale.pick("选项", "Options");
    let template = format!(
        "{{about}}\n\n{{usage-heading}} {{usage}}\n\n{}{options}:\n{{options}}\n\n{footer}",
        grouped(&command, locale)
    );
    let command = command.help_template(template);
    match terminal {
        Some(terminal) => command
            .term_width(terminal.columns())
            .next_line_help(terminal.columns() < 72),
        None => command,
    }
}

/// The command list of the top-level help: each group's heading, then its
/// commands with their one-line summaries in one column.
fn grouped(command: &Command, locale: senate_core::Locale) -> String {
    let width = GROUPS
        .iter()
        .flat_map(|(_, _, names)| names.iter())
        .map(|name| name.len())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for (zh, en, names) in GROUPS {
        let heading = locale.pick(zh, en);
        let _ = writeln!(out, "{heading}:");
        // A command this platform has not (`scene` off Unix) is left out.
        for name in names
            .iter()
            .filter(|name| command.find_subcommand(name).is_some())
        {
            let about = command
                .find_subcommand(name)
                .and_then(Command::get_about)
                .map(ToString::to_string)
                .unwrap_or_default();
            let _ = writeln!(out, "  {name:width$}  {about}");
        }
        out.push('\n');
    }
    out
}

fn render(help: &str, terminal: Terminal) -> String {
    let mut out = String::new();
    for line in help.lines() {
        let text = line.trim_start_matches(' ');
        if text.is_empty() {
            out.push('\n');
            continue;
        }
        let natural = line.len() - text.len();
        let indent = if terminal.columns() < 72 {
            natural.min(if text.starts_with('-') { 2 } else { 4 })
        } else {
            natural
        };
        let heading = indent == 0 && (text.ends_with(':') || text.starts_with("Usage:"));
        terminal.line_hanging(
            &mut out,
            text,
            indent,
            hang(text, indent, terminal.columns()),
            heading,
        );
    }
    out
}

/// Where the wrapped rest of a line starts. A row of two columns (a
/// command and its summary, an example and its note) continues under the
/// second one when that leaves room to read it.
fn hang(text: &str, indent: usize, columns: usize) -> usize {
    let second = text.find("  ").map(|gap| {
        let rest = &text[gap..];
        indent + gap + (rest.len() - rest.trim_start_matches(' ').len())
    });
    match second {
        Some(column) if indent > 0 && column + 24 <= columns => column,
        _ => indent + 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visible(command: &Command) -> Vec<&Command> {
        command
            .get_subcommands()
            .filter(|sub| !sub.is_hide_set())
            .collect()
    }

    #[test]
    fn join_takes_a_duty_for_the_calling_session() {
        use super::super::Cmd;
        use clap::{CommandFactory as _, Parser as _};

        let join = Cli::try_parse_from([
            "senate",
            "join",
            "refund-v2",
            "--alias",
            "reviewer",
            "--duty",
            "reviews the server crate",
        ])
        .unwrap();
        let Some(Cmd::Join {
            committee,
            alias,
            duty,
            private,
            ..
        }) = join.command
        else {
            panic!("not a join");
        };
        assert!(!private);
        assert_eq!(committee.unwrap().as_str(), "refund-v2");
        assert_eq!(alias.as_deref(), Some("reviewer"));
        assert_eq!(duty.as_deref(), Some("reviews the server crate"));

        let bare = Cli::try_parse_from(["senate", "join"]).unwrap();
        assert!(matches!(
            bare.command,
            Some(Cmd::Join {
                committee: None,
                alias: None,
                duty: None,
                private: false,
                ..
            })
        ));
        assert_eq!(
            Cli::try_parse_from(["senate", "join", "--duty"])
                .err()
                .unwrap()
                .kind(),
            ErrorKind::InvalidValue
        );
        // Shown in `senate join --help`, no longer a hidden legacy flag.
        let command = Cli::command();
        let join = command.find_subcommand("join").unwrap();
        let flag = join.get_arguments().find(|a| a.get_id() == "duty").unwrap();
        assert!(!flag.is_hide_set());
    }

    #[test]
    fn the_root_prompt_preserves_commands_and_global_options() {
        use super::super::Cmd;
        use clap::Parser as _;

        let prompt = Cli::try_parse_from(["senate", "--verbose", "Watch this thread"]).unwrap();
        assert_eq!(prompt.prompt.as_deref(), Some("Watch this thread"));
        assert!(prompt.command.is_none());
        assert!(prompt.verbose);
        let watch = Cli::try_parse_from(["senate", "--verbose", "watch"]).unwrap();
        assert!(matches!(watch.command, Some(Cmd::Watch(_))));
        assert!(watch.verbose);
        for (flag, kind) in [
            ("--help", ErrorKind::DisplayHelp),
            ("--version", ErrorKind::DisplayVersion),
        ] {
            assert_eq!(
                Cli::try_parse_from(["senate", flag]).err().unwrap().kind(),
                kind
            );
        }
        assert!(super::super::default_watch_args().is_ok());
    }

    #[test]
    fn local_overrides_the_default_machine_and_conflicts_with_machine() {
        use super::super::Cmd;
        use clap::Parser as _;
        for args in [
            &["senate", "watch", "--local"][..],
            &["senate", "attach", "--local", "refund-v2::lead"],
            &["senate", "session", "list", "--local"],
        ] {
            assert!(Cli::try_parse_from(args).is_ok(), "{args:?}");
        }
        assert!(matches!(
            Cli::try_parse_from(["senate", "attach", "--local", "lead"])
                .unwrap()
                .command,
            Some(Cmd::Attach { local: true, .. })
        ));
        for args in [
            &["senate", "watch", "--local", "--machine", "mac-studio"][..],
            &[
                "senate",
                "attach",
                "--local",
                "--machine",
                "mac-studio",
                "lead",
            ],
            &[
                "senate",
                "session",
                "list",
                "--local",
                "--machine",
                "mac-studio",
            ],
            &["senate", "session", "list", "--local", "--all-machines"],
        ] {
            assert_eq!(
                Cli::try_parse_from(args).err().map(|e| e.kind()),
                Some(ErrorKind::ArgumentConflict),
                "{args:?}"
            );
        }
    }

    #[test]
    fn plumbing_takes_one_runtime_flag_and_the_old_ones_for_now() {
        use super::super::{Cmd, RuntimeFlag};
        use crate::session::Runtime;
        use clap::Parser as _;
        let hook = |args: &[&str]| match Cli::try_parse_from(args).unwrap().command {
            Some(Cmd::Hook {
                runtime,
                codex,
                agy,
                ..
            }) => RuntimeFlag::chosen(runtime, codex, agy),
            _ => unreachable!(),
        };
        let start = ["senate", "hook", "session-start"];
        assert_eq!(hook(&start), None);
        for (flag, runtime) in [
            (&["--runtime", "claude"][..], Runtime::Claude),
            (&["--runtime", "codex"], Runtime::Codex),
            (&["--runtime", "agy"], Runtime::Agy),
            (&["--codex"], Runtime::Codex),
            (&["--agy"], Runtime::Agy),
        ] {
            assert_eq!(
                hook(&[&start[..], flag].concat()),
                Some(runtime),
                "{flag:?}"
            );
        }
        assert!(
            Cli::try_parse_from([&start[..], &["--runtime", "agy", "--codex"]].concat()).is_err()
        );
        let mcp = |args: &[&str]| match Cli::try_parse_from(args).unwrap().command {
            Some(Cmd::Mcp { runtime, agy, .. }) => RuntimeFlag::chosen(runtime, false, agy),
            _ => unreachable!(),
        };
        assert_eq!(
            mcp(&["senate", "mcp", "--runtime", "agy"]),
            Some(Runtime::Agy)
        );
        assert_eq!(
            mcp(&["senate", "mcp", "--runtime", "codex"]),
            Some(Runtime::Codex)
        );
        assert_eq!(mcp(&["senate", "mcp", "--agy"]), Some(Runtime::Agy));
        assert_eq!(mcp(&["senate", "mcp"]), None);
    }

    #[test]
    fn every_visible_command_is_listed_once_with_a_one_line_summary() {
        let command = Cli::command();
        let listed: Vec<&str> = GROUPS
            .iter()
            .flat_map(|(_, _, names)| names.iter().copied())
            .collect();
        for sub in visible(&command) {
            let name = sub.get_name();
            assert_eq!(
                listed.iter().filter(|n| **n == name).count(),
                1,
                "`{name}` needs exactly one place in GROUPS"
            );
            let about = sub.get_about().map(ToString::to_string).unwrap_or_default();
            assert!(!about.is_empty(), "`{name}` has no summary");
            assert!(
                about.len() <= 62 && !about.contains(['{', '}', '\n']),
                "the summary of `{name}` must fit one line of an 80-column terminal: {about}"
            );
        }
        for name in listed.iter().filter(|name| cfg!(unix) || **name != "scene") {
            assert!(
                command.find_subcommand(name).is_some(),
                "GROUPS lists `{name}`, which is not a command"
            );
        }
    }

    fn walk<'a>(command: &'a Command, path: String, each: &mut impl FnMut(&str, &'a Command)) {
        each(&path, command);
        for sub in command.get_subcommands() {
            walk(sub, format!("{path} {}", sub.get_name()), each);
        }
    }

    #[test]
    fn every_argument_is_described_and_examples_fit_80_columns() {
        let command = Cli::command();
        walk(&command, "senate".to_owned(), &mut |path, command| {
            if command.is_hide_set() {
                return;
            }
            for arg in command.get_arguments() {
                assert!(
                    arg.is_hide_set() || arg.get_help().is_some(),
                    "`{path}`: `{}` has no help",
                    arg.get_id()
                );
            }
            let examples = command
                .get_after_help()
                .map(ToString::to_string)
                .unwrap_or_default();
            for line in examples.lines() {
                assert!(
                    line.chars().count() <= 80,
                    "`{path}`: this example is wider than 80 columns: {line}"
                );
            }
        });
        for line in FOOTER
            .lines()
            .chain(grouped(&command, senate_core::Locale::En).lines())
        {
            assert!(line.chars().count() <= 80, "wider than 80 columns: {line}");
        }
    }

    #[test]
    fn the_top_level_help_groups_the_commands_piped_or_in_a_terminal() {
        let piped = command(None).render_help().to_string();
        for needle in [
            "Daily workflow:\n  status",
            "Watch hosted terminals by committee.",
            "Ask the default secretary and wait for an answer.",
            "Resources:\n  committee",
            "Options:\n  -v, --verbose",
            "senate help <command>",
        ] {
            assert!(piped.contains(needle), "{needle:?} in:\n{piped}");
        }
        for hidden in ["session-host", "mcp", "hook", "debug", "watch-all"] {
            assert!(
                !piped.contains(&format!("\n  {hidden} ")),
                "{hidden} in {piped}"
            );
        }

        let narrow = Terminal::new(60, false);
        let text = render(&command(Some(narrow)).render_help().to_string(), narrow);
        assert!(
            text.lines().all(|line| line.chars().count() <= 60),
            "{text}"
        );
        // A wrapped summary continues under the summary column.
        let wrapped = render(
            "  free            Forget expired local data. Dry run without --yes, as ever it was\n",
            Terminal::new(60, false),
        );
        let lines: Vec<&str> = wrapped.lines().collect();
        assert!(lines.len() > 1, "{wrapped}");
        assert!(lines[1].starts_with("                  ") && !lines[1][18..].starts_with(' '));
    }

    #[test]
    fn a_command_help_carries_its_details_and_examples() {
        let mut command = command(None);
        let ask = command.find_subcommand_mut("ask").unwrap();
        let short = ask.render_help().to_string();
        let long = ask.render_long_help().to_string();
        assert!(
            short.starts_with("Ask a question, assign work or leave a note\n"),
            "{short}"
        );
        assert!(long.contains("`senator::…` address"), "{long}");
        assert!(long.contains("Examples:\n  senate ask claude"), "{long}");
    }
}
