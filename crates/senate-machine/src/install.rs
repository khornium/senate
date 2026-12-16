//! `senate setup install [--yes]`: opt in to user-wide integration for bare terminals.
//!
//! 1. Register the MCP server `senate` at user scope through the `claude`
//!    CLI (`claude mcp add --scope user senate -- <abs exe> mcp`).
//! 2. Merge four hooks into `<claude config dir>/settings.json`
//!    (SessionStart, UserPromptSubmit, SessionEnd, Stop → `<abs exe> hook …`),
//!    keeping every other key and hook.
//! 3. Set `"crossSessionInbound": "accept"` in the same file.
//! 4. Write the `/senate` slash command to `<claude config dir>/commands/senate.md`
//!    (`/senate inbox`, `/senate take <seq>`, `/senate join <committee>`). A
//!    `senate.md` that `install` did not write is left alone.
//!
//! 5. With Codex (`codex` on PATH, or `--codex`; `--no-codex` skips it):
//!    the same MCP server and hooks in `<codex home>/config.toml`
//!    ([`codex`]), and the lifecycle of the shared app-server ([`runtime`]).
//!
//! 6. With the Antigravity CLI (`agy` on PATH, or `--agy`; `--no-agy`
//!    skips it): the MCP server, the hooks and the approval of Senate's
//!    tools in agy's own files under `~/.gemini` ([`agy`]).
//!
//! What `install` prints, and the slash command it writes (which the agent
//! reads), are in the locale of `senate.toml` (English when there is none
//! yet). The hooks and the MCP server are the same in every language.
//!
//! Without `--yes` it prints exactly what it would do and writes nothing.
//! Running it again changes nothing. The Claude config dir is `--claude-dir`,
//! else `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
//!
//! `settings.json` is rewritten with its keys in their original order
//! (`order`: recorded from the file and written back, at every depth; keys
//! `install` adds follow them). A
//! symlinked `settings.json` (a dotfiles checkout, say) stays a symlink: the
//! file it points to is replaced, atomically, with the same permission mode,
//! and both the file and its directory are synced before `install` reports
//! success. The previous contents are kept as `settings.json.bak` next to
//! the path Claude reads.

use crate::fsmode::OpenOptionsExt;
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};
use senate_core::Locale;
use serde_json::{Map, Value, json};

use crate::mcp::SERVER_NAME;

/// Build private harness registrations without applying a global install.
pub mod scoped {
    pub use crate::host::scoped::{
        agy_permissions, claude_session_for_home, codex_config_for_home, native_agy_ready,
    };
    pub use agentamer::harness::codex::{command_hash, projects_trust_override};
    pub use agentamer::pty::Launch;
}

pub mod agy;
pub mod codex;
mod harness;
mod order;
pub mod runtime;
pub mod uninstall;

use harness::HarnessSetup;

use order::KeyOrder;

/// `(settings.json event name, hook subcommand)`.
pub const HOOKS: [(&str, &str); 4] = [
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "user-prompt-submit"),
    ("SessionEnd", "session-end"),
    ("Stop", "stop"),
];

/// Seconds Claude Code gives each hook before killing it.
pub(crate) const HOOK_TIMEOUT_SECS: u64 = 10;

fn why_cross_session(locale: Locale) -> &'static str {
    locale.pick(
        "为什么要设 \"crossSessionInbound\": \"accept\"：bridge daemon 把问题写进会话的 inbox \
         socket，但它不是那个会话的子进程，所以 Claude Code 把它的消息当作跨会话输入。不设 \
         \"accept\" 的话，这些消息可能会等你批准、5 分钟后被丢弃，队友的问题就会悄无声息地丢掉。",
        "Why \"crossSessionInbound\": \"accept\": the bridge daemon writes questions into a \
         session's inbox socket, but it is not a child process of that session, so Claude Code \
         treats its messages as cross-session input. Without \"accept\" they may be held for your \
         approval and dropped after 5 minutes, and a teammate's question would silently go \
         missing.",
    )
}

/// Marks a `commands/senate.md` as ours, so `install` may update it. The
/// same in every language, so a file written in one language is still
/// recognised and rewritten in another.
const COMMAND_MARKER: &str = "installed by senate install";
/// The marker an install by the old `senate-bridge` binary wrote; its file
/// is still ours to update.
const OLD_COMMAND_MARKER: &str = "installed by senate-bridge";

/// The `/senate` slash command, for the agent to read, in `locale`.
pub fn command_md(locale: Locale) -> String {
    match locale {
        Locale::Zh => "---
description: Senate 收件箱、接管、加入和交接 (installed by senate install)
argument-hint: inbox | take <seq> | join <committee> | handoff
---
Senate 命令：`$ARGUMENTS`

- `inbox`，或什么都不写：调用 mcp__senate__inbox，原样显示它的列表。
- `take <seq>`：接管 thread 只能由本人在终端操作。请直接告诉我在终端里运行 `senate thread take <seq>`：\
执行后这个 thread 就归我了，不再交给任何 agent，由我自己回答。
- `join <committee>`：用 committee=<committee> 调用 mcp__senate__join。
- `handoff`：我要离开一阵。先根据这个会话把三个 checkpoint 文件更新到最新：\
`.senate/PROGRESS.md`（已完成 / 进行中 / 下一步）、`.senate/DECISIONS.md`（本地的决定，\
每条注明来自哪个 Senate seq）和 `.senate/OPEN.md`（在等别人的问题，注明 thread seq）。\
然后调用 mcp__senate__checkpoint，push=true，附一行摘要，把三个文件的新内容作为 progress、\
decisions 和 open 传进去。告诉我它记录的分支和提交，如果推送被拒绝或失败，直说。

我自己也可以在终端里用 `senate ask`、`senate ask --note` 和 `senate reply` 以本人的身份开口；这些不是 /senate 的参数。

其他任何参数：说明 /senate 支持 inbox、take <seq>、join <committee> 和 handoff。

"
        .to_string(),
        Locale::En => "---
description: Senate inbox, take, join and handoff (installed by senate install)
argument-hint: inbox | take <seq> | join <committee> | handoff
---
Senate command: `$ARGUMENTS`

- `inbox`, or nothing: call mcp__senate__inbox and show its list as it is.
- `take <seq>`: taking a thread is a person-only terminal command. Tell me to run \
`senate thread take <seq>` in a terminal; once I do, the thread is mine, nothing more of it goes \
to agents, and I answer it myself.
- `join <committee>`: call mcp__senate__join with committee=<committee>.
- `handoff`: I am about to step away. First bring the three checkpoint files up to date from \
this session: `.senate/PROGRESS.md` (done / in progress / next), `.senate/DECISIONS.md` (local \
decisions, each with the Senate seq it came from) and `.senate/OPEN.md` (questions waiting on \
others, with their thread seqs). Then call mcp__senate__checkpoint with push=true, a one-line \
summary, and the three files' new contents as progress, decisions and open. Tell me the branch \
and commit it recorded, and say plainly if the push was refused or failed.

I can also speak for myself from a terminal with `senate ask`, `senate ask --note` and `senate reply`; those are not /senate arguments.

For anything else, say that /senate supports inbox, take <seq>, join <committee> and handoff.

"
        .to_string(),
    }
}

/// What `install` does about the slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandPlan {
    Present,
    Write,
    /// A `senate.md` that is not ours.
    Foreign,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOptions {
    /// Absolute path of the `senate` binary to register.
    pub exe: PathBuf,
    /// Holds `settings.json`.
    pub claude_dir: PathBuf,
    /// Exported as `CLAUDE_CONFIG_DIR` to the `claude` CLI when the config
    /// dir is not the default.
    pub config_dir_env: Option<PathBuf>,
    /// Where Claude keeps user-scope MCP servers (`~/.claude.json`, or
    /// `<config dir>/.claude.json`). Read only, to see what is registered.
    pub user_config: PathBuf,
    /// The `claude` CLI.
    pub claude_bin: PathBuf,
    /// Codex's `config.toml`, when Codex is set up too.
    pub codex_config: Option<PathBuf>,
    /// agy's `~/.gemini`, when the Antigravity CLI is set up too.
    pub gemini_dir: Option<PathBuf>,
    /// The language of the report and of the slash command.
    pub locale: Locale,
}

/// Whether `install` sets up a runtime beside Claude Code (Codex, agy).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// When its executable is on PATH.
    Auto,
    Yes,
    No,
}

impl Choice {
    /// A configured executable or shared server also identifies Codex off PATH.
    pub fn including_configured_codex(self, path: &Path) -> Self {
        if self == Self::Auto
            && crate::delivery::codex::CodexConfig::load(path).is_ok_and(|cfg| {
                cfg.bin.is_some()
                    || cfg.hosted_app_server == crate::delivery::codex::HostedAppServer::Shared
            })
        {
            Self::Yes
        } else {
            self
        }
    }
}

/// `name` as an executable file in the first of `path`'s directories that
/// has one. On Windows a bare name also matches `name.exe`, then
/// `name.cmd` (an npm wrapper), in each directory.
fn find_in(path: &str, name: &str) -> Option<PathBuf> {
    let names: Vec<String> = if cfg!(windows) && Path::new(name).extension().is_none() {
        vec![format!("{name}.exe"), format!("{name}.cmd")]
    } else {
        vec![name.to_owned()]
    };
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|p| std::fs::metadata(p).is_ok_and(|m| crate::fsmode::runnable(p, &m)))
}

/// `name` on `$PATH`; in WSL, never a Windows program ([`crate::wsl`]).
pub(crate) fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = crate::wsl::setup_path(std::env::var("PATH").ok())?;
    find_in(&path, name)
}

fn on_path(name: &str) -> bool {
    find_on_path(name).is_some()
}

/// In WSL, the Linux `claude` as an absolute path: a bare `claude` would
/// run whichever comes first on `PATH`, maybe the Windows one, and register
/// Senate with Windows' Claude Code instead of this distro's.
fn wsl_claude(distro: &str) -> anyhow::Result<Option<PathBuf>> {
    if let Some(found) = find_on_path("claude") {
        return Ok(Some(found));
    }
    let windows = std::env::var("PATH")
        .ok()
        .and_then(|path| find_in(&path, "claude"));
    match windows {
        Some(windows) => anyhow::bail!(
            "the only `claude` on PATH is a Windows program ({}). In WSL ({distro}), \
             install Claude Code inside the distro (e.g. `curl -fsSL https://claude.ai/install.sh | bash`) \
             or pass --claude-bin with the Linux one",
            windows.display()
        ),
        None => Ok(None),
    }
}

impl InstallOptions {
    pub fn resolve(
        exe: PathBuf,
        claude_dir: Option<PathBuf>,
        claude_bin: Option<PathBuf>,
        codex: Choice,
        codex_home: Option<PathBuf>,
        agy: Choice,
        gemini_dir: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let mut opts = Self::resolve_claude(exe, claude_dir, claude_bin)?;
        let wanted = match codex {
            Choice::Yes => true,
            Choice::No => false,
            Choice::Auto => codex_home.is_some() || on_path("codex"),
        };
        if wanted {
            let home = codex::home(codex_home)?;
            opts.codex_config = Some(home.join("config.toml"));
        }
        let wanted = match agy {
            Choice::Yes => true,
            Choice::No => false,
            Choice::Auto => gemini_dir.is_some() || on_path("agy"),
        };
        if wanted {
            opts.gemini_dir = Some(match gemini_dir {
                Some(dir) => dir,
                None => dirs::home_dir()
                    .context("cannot find the home directory")?
                    .join(".gemini"),
            });
        }
        Ok(opts)
    }

    pub(crate) fn resolve_claude(
        exe: PathBuf,
        claude_dir: Option<PathBuf>,
        claude_bin: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let claude_bin = match (claude_bin, crate::wsl::distro()) {
            (Some(bin), _) => bin,
            (None, Some(distro)) => wsl_claude(&distro)?.unwrap_or_else(|| PathBuf::from("claude")),
            (None, None) => PathBuf::from("claude"),
        };
        let override_dir = claude_dir.or_else(|| {
            std::env::var_os("CLAUDE_CONFIG_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        });
        Ok(match override_dir {
            Some(dir) => Self {
                exe,
                user_config: dir.join(".claude.json"),
                config_dir_env: Some(dir.clone()),
                claude_dir: dir,
                claude_bin,
                codex_config: None,
                gemini_dir: None,
                locale: Locale::default(),
            },
            None => {
                let home = dirs::home_dir().context("cannot find the home directory")?;
                Self {
                    exe,
                    claude_dir: home.join(".claude"),
                    config_dir_env: None,
                    user_config: home.join(".claude.json"),
                    claude_bin,
                    codex_config: None,
                    gemini_dir: None,
                    locale: Locale::default(),
                }
            }
        })
    }

    /// Write the report and the slash command in `locale`.
    pub fn with_locale(mut self, locale: Locale) -> Self {
        self.locale = locale;
        self
    }

    pub fn command_path(&self) -> PathBuf {
        self.claude_dir.join("commands").join("senate.md")
    }

    pub fn settings_path(&self) -> PathBuf {
        self.claude_dir.join("settings.json")
    }

    fn exe_str(&self) -> String {
        self.exe.to_string_lossy().into_owned()
    }
}

/// POSIX-shell quoting, only when needed.
pub fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:=@%,".contains(c));
    if plain {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// One word of a command a coding agent runs through its shell (or one
/// shown to the person): usually the program's path. On Unix:
/// [`shell_quote`]. On Windows, where that
/// shell may be cmd.exe, PowerShell or Git Bash: no verbatim prefix and
/// forward slashes, which all three take; bare unless the path needs
/// quoting, then in double quotes (cmd.exe and Git Bash; PowerShell would
/// need `&`). POSIX single quotes quote nothing to cmd.exe or PowerShell.
pub fn command_word(exe: &str) -> String {
    if cfg!(windows) {
        windows_command_word(exe)
    } else {
        shell_quote(exe)
    }
}

/// [`command_word`]'s Windows form, on every platform for its tests.
fn windows_command_word(exe: &str) -> String {
    let plain = crate::paths::without_verbatim(Path::new(exe))
        .to_string_lossy()
        .replace('\\', "/");
    let plain = plain.strip_prefix("//?/").unwrap_or(&plain).to_owned();
    if !plain.is_empty()
        && plain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:=@,".contains(c))
    {
        plain
    } else {
        format!("\"{plain}\"")
    }
}

pub fn hook_command(exe: &str, subcommand: &str) -> String {
    format!("{} hook {subcommand}", command_word(exe))
}

/// Parse the literal words emitted by command_word. No evaluation, shell
/// operators, command substitution, redirections or unterminated quotes.
pub(crate) fn command_words(command: &str) -> Option<Vec<String>> {
    let mut chars = command.trim().chars().peekable();
    let mut words = Vec::new();
    while chars.peek().is_some() {
        let mut word = String::new();
        let mut quote = None;
        while let Some(c) = chars.next() {
            match (quote, c) {
                (Some(q), c) if q == c => quote = None,
                (None, '\'' | '"') => quote = Some(c),
                (None, ' ' | '\t') => break,
                (None, '\\') if chars.peek() == Some(&'\'') => word.push(chars.next()?),
                (_, '\n' | '\r' | '\0') => return None,
                (None, ';' | '|' | '&' | '<' | '>' | '(' | ')' | '*' | '?' | '[' | '#') => {
                    return None;
                }
                (None | Some('"'), '$' | '`') => return None,
                _ => word.push(c),
            }
        }
        if quote.is_some() {
            return None;
        }
        words.push(word);
        while chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
    }
    Some(words)
}

pub(crate) fn equivalent(current: &Path, exe: &Path, home: &Path) -> bool {
    if ![current, exe]
        .iter()
        .all(|p| p.is_absolute() && crate::host::executable(p))
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a), Ok(b)) = (current.metadata(), exe.metadata())
            && (a.dev(), a.ino()) == (b.dev(), b.ino())
        {
            return true;
        }
    }
    #[cfg(windows)]
    if crate::paths::same_home(current, exe) {
        return true;
    }

    fn digest(path: &Path) -> io::Result<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        io::copy(&mut std::fs::File::open(path)?, &mut hash)?;
        Ok(hash.finalize().into())
    }
    managed_program(exe, home) && matches!((digest(current), digest(exe)), (Ok(a), Ok(b)) if a == b)
}

// A global registration runs in the harness's working directory, which
// need not be where setup or uninstall is running.
pub(crate) fn pin_matches(pin: &Path, home: &Path) -> bool {
    pin.is_absolute() && crate::paths::same_home(pin, home)
}

pub(crate) fn env_matches(env: &Value, home: &Path) -> bool {
    env.get("SENATE_HOME").is_none_or(|value| {
        value
            .as_str()
            .is_some_and(|s| pin_matches(Path::new(s), home))
    })
}

pub(crate) fn split_home<'a>(args: &'a [&'a str]) -> (Option<&'a Path>, &'a [&'a str]) {
    match args {
        ["--home", dir, rest @ ..] => (Some(Path::new(dir)), rest),
        [flag, rest @ ..] if flag.starts_with("--home=") => (Some(Path::new(&flag[7..])), rest),
        _ => (None, args),
    }
}

// The channel and the exact Senate argv identify registrations we can
// migrate across upgrades. Only equivalent() can suppress a scoped overlay.
fn managed_program(exe: &Path, home: &Path) -> bool {
    let managed = |bin: &Path| exe == bin.join("senate") || exe == bin.join("senate.exe");
    exe.is_absolute()
        && (managed(&home.join("bin"))
            || dirs::home_dir().is_some_and(|root| {
                [
                    ".local/bin",
                    ".senate/bin",
                    ".cargo/bin",
                    "Library/Application Support/dev.senate.Senate/bin",
                ]
                .iter()
                .any(|bin| managed(&root.join(bin)))
            })
            || [
                "/Applications/Senate.app/Contents/MacOS",
                "/Applications/Senate.app/Contents/Helpers",
                "/opt/homebrew/bin",
                "/usr/local/bin",
            ]
            .iter()
            .any(|bin| managed(Path::new(bin))))
}

// On Windows,
// `Path::is_absolute` also rejects drive-relative `\tools\senate.exe` / `/tools/senate.exe`.
const WINDOWS_EXECUTABLE_EXTS: [&str; 4] = ["exe", "cmd", "bat", "com"];

pub(crate) fn live_senate_executable(current: &Path, exe: &Path, home: &Path) -> bool {
    crate::kernel_process::same_executable(current, exe)
        || (managed_program(exe, home) && crate::host::executable(exe))
        || equivalent(current, exe, home)
}

fn senate_program(current: &Path, command: &str, home: &Path) -> bool {
    let path = Path::new(command);
    let missing = |candidate: &Path| {
        candidate
            .symlink_metadata()
            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    };
    (managed_program(path, home) && crate::host::executable(path))
        || equivalent(current, path, home)
        || (path.is_absolute()
            && !(command.starts_with('\\') && !command.starts_with(r"\\"))
            && senate_name(command)
            && missing(path)
            && (path.extension().is_some()
                || WINDOWS_EXECUTABLE_EXTS
                    .iter()
                    .all(|ext| missing(&path.with_extension(ext)))))
}

fn runtime_flags(flags: &[&str], runtime: &str) -> bool {
    flags == ["--runtime", runtime]
        || flags == [format!("--runtime={runtime}")]
        || (runtime != "claude" && flags == [format!("--{runtime}")])
}

pub(crate) fn senate_mcp(
    entry: &Value,
    current: &Path,
    home: &Path,
    runtime: &str,
    overlay: bool,
) -> bool {
    let Some(args) = entry["args"]
        .as_array()
        .and_then(|a| a.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
    else {
        return false;
    };
    let (pin, rest) = split_home(&args);
    stdio_entry(entry)
        && matches!(rest, ["mcp", flags @ ..] if flags.is_empty() || runtime_flags(flags, runtime))
        && (overlay
            || (pin.is_none_or(|p| pin_matches(p, home)) && env_matches(&entry["env"], home)))
        && entry["command"]
            .as_str()
            .is_some_and(|cmd| senate_program(current, cmd, home))
}

fn owns_mcp(entry: &Value, current: &Path, runtime: &str) -> bool {
    crate::Paths::from_env()
        .is_ok_and(|paths| senate_mcp(entry, current, paths.home(), runtime, false))
}

fn local_env(entry: &Value) -> bool {
    crate::Paths::from_env().is_ok_and(|paths| env_matches(&entry["env"], paths.home()))
}

pub(crate) fn senate_name(program: &str) -> bool {
    let name = program.rsplit(['/', '\\']).next().unwrap_or_default();
    let name = name
        .strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".EXE"))
        .unwrap_or(name);
    matches!(name, "senate" | "senate-bridge")
}

#[cfg(test)]
fn runs_senate(command: &str) -> bool {
    command_words(command)
        .and_then(|v| v.into_iter().next())
        .is_some_and(|exe| senate_name(&exe))
}

pub(crate) fn stdio_entry(entry: &Value) -> bool {
    entry.get("url").is_none()
        && entry.get("serverUrl").is_none()
        && entry.get("type").is_none_or(|v| v == "stdio")
}

/// The hook `install` writes for `runtime` (`claude`, `codex`, `agy`).
pub fn runtime_hook_command(exe: &str, subcommand: &str, runtime: &str) -> String {
    format!("{} --runtime {runtime}", hook_command(exe, subcommand))
}

/// A hook command an earlier install wrote for `runtime`, perhaps for
/// another path, by the binary's old name, or with the runtime flag of an
/// earlier release (none for Claude Code, `--codex`, `--agy`).
pub(crate) fn is_runtime_hook(
    command: &str,
    subcommand: &str,
    runtime: &str,
    current: &Path,
) -> bool {
    let (Some(words), Ok(paths)) = (command_words(command), crate::Paths::from_env()) else {
        return false;
    };
    let Some((exe, args)) = words.split_first() else {
        return false;
    };
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let (pin, rest) = split_home(&args);
    matches!(rest, ["hook", sub, flags @ ..] if *sub == subcommand &&
        (runtime_flags(flags, runtime) || (runtime == "claude" && flags.is_empty())))
        && pin.is_none_or(|p| pin_matches(p, paths.home()))
        && senate_program(current, exe, paths.home())
}

/// Merge the bridge's hooks and `crossSessionInbound` into `settings`.
/// Returns one line per change; empty when already up to date.
pub fn merge_settings(settings: &mut Value, exe: &str) -> Result<Vec<String>, String> {
    if !local_env(settings) {
        return Err("settings.json env.SENATE_HOME belongs to another instance".into());
    }
    let obj = settings
        .as_object_mut()
        .ok_or("settings.json is not a JSON object")?;
    let mut changes = Vec::new();
    let hooks = obj
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or("`hooks` in settings.json is not an object")?;
    for (event, sub) in HOOKS {
        let want = runtime_hook_command(exe, sub, "claude");
        let groups = hooks
            .entry(event)
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .ok_or_else(|| format!("`hooks.{event}` in settings.json is not an array"))?;
        let mut found = false;
        for group in groups.iter_mut() {
            if !local_env(group) {
                continue;
            }
            let Some(list) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
                continue;
            };
            for hook in list.iter_mut() {
                let Some(command) = hook.get("command").and_then(Value::as_str) else {
                    continue;
                };
                let command = command.to_string();
                if command == want {
                    found = true;
                } else if local_env(hook)
                    && is_runtime_hook(&command, sub, "claude", Path::new(exe))
                {
                    hook["command"] = Value::String(want.clone());
                    changes.push(format!("~ hooks.{event}: {command}  →  {want}"));
                    found = true;
                }
            }
        }
        if !found {
            groups.push(json!({
                "hooks": [{ "type": "command", "command": want, "timeout": HOOK_TIMEOUT_SECS }]
            }));
            changes.push(format!("+ hooks.{event}: {want}"));
        }
    }
    let current = obj.get("crossSessionInbound").cloned();
    if current.as_ref().and_then(Value::as_str) != Some("accept") {
        obj.insert("crossSessionInbound".into(), json!("accept"));
        changes.push(match current {
            Some(was) => format!("~ crossSessionInbound: {was}  →  \"accept\""),
            None => "+ crossSessionInbound: \"accept\"".into(),
        });
    }
    Ok(changes)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpPlan {
    /// Registered with this exe already.
    Present,
    Add,
    /// Registered with another command, shown here.
    Replace {
        current: String,
    },
}

pub(crate) fn claude_mcp_matches(entry: &Value, exe: &Path) -> bool {
    entry["command"]
        .as_str()
        .is_some_and(|cmd| Some(cmd) == exe.to_str())
        && entry["args"] == json!(["mcp"])
}

fn mcp_plan(opts: &InstallOptions) -> anyhow::Result<McpPlan> {
    let Some(entry) = std::fs::read_to_string(&opts.user_config)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("mcpServers")?.get(SERVER_NAME).cloned())
    else {
        return Ok(McpPlan::Add);
    };
    let command = entry.get("command").and_then(Value::as_str).unwrap_or("");
    let args: Vec<&str> = entry
        .get("args")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    anyhow::ensure!(
        owns_mcp(&entry, &opts.exe, "claude"),
        "mcpServers.senate belongs to another server or instance / 同名 MCP 服务冲突"
    );
    Ok(if claude_mcp_matches(&entry, &opts.exe) {
        McpPlan::Present
    } else {
        McpPlan::Replace {
            current: format!("{command} {}", args.join(" ")).trim().to_string(),
        }
    })
}

fn add_args(opts: &InstallOptions) -> Vec<String> {
    ["mcp", "add", "--scope", "user", SERVER_NAME, "--"]
        .iter()
        .map(|s| s.to_string())
        .chain([opts.exe_str(), "mcp".to_string()])
        .collect()
}

fn remove_args() -> Vec<String> {
    ["mcp", "remove", "--scope", "user", SERVER_NAME]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClaudePlan {
    pub settings_path: PathBuf,
    pub settings_existed: bool,
    pub settings_after: Value,
    /// The key order `settings.json` had, kept when it is written back.
    pub settings_order: KeyOrder,
    pub settings_changes: Vec<String>,
    pub mcp: McpPlan,
    pub command: CommandPlan,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InstallPlan<C = ClaudePlan> {
    pub claude: C,
    pub codex: Option<codex::CodexPlan>,
    pub agy: Option<agy::AgyPlan>,
}

impl InstallPlan {
    pub fn is_noop(&self) -> bool {
        self.harnesses(Some(&self.claude))
            .all(|client| !client.changed())
    }
}

impl<C> InstallPlan<C> {
    fn harnesses<'a>(
        &'a self,
        claude: Option<&'a ClaudePlan>,
    ) -> impl Iterator<Item = &'a dyn HarnessSetup> {
        // Finish the standalone clients before the Claude registration subprocess.
        self.codex
            .iter()
            .map(|p| p as &dyn HarnessSetup)
            .chain(self.agy.iter().map(|p| p as &dyn HarnessSetup))
            .chain(claude.into_iter().map(|p| p as &dyn HarnessSetup))
    }
}

fn command_plan(opts: &InstallOptions) -> CommandPlan {
    match std::fs::read_to_string(opts.command_path()) {
        Ok(text) if text == command_md(opts.locale) => CommandPlan::Present,
        Ok(text) if text.contains(COMMAND_MARKER) || text.contains(OLD_COMMAND_MARKER) => {
            CommandPlan::Write
        }
        Ok(_) => CommandPlan::Foreign,
        Err(_) => CommandPlan::Write,
    }
}

/// Work out the changes. Reads only.
pub fn plan(opts: &InstallOptions) -> anyhow::Result<InstallPlan> {
    plan_with(opts, ClaudePlan::config_plan(&opts.claude_dir, opts)?)
}

/// Onboarding configures the clients present on this machine. Explicit
/// `setup install` also supports preparing Claude before it is installed.
pub fn detected_plan(opts: &InstallOptions) -> anyhow::Result<InstallPlan<Option<ClaudePlan>>> {
    let claude = if opts.claude_bin.is_absolute() || opts.claude_bin.to_str().is_some_and(on_path) {
        Some(ClaudePlan::config_plan(&opts.claude_dir, opts)?)
    } else {
        None
    };
    plan_with(opts, claude)
}

fn plan_with<C>(opts: &InstallOptions, claude: C) -> anyhow::Result<InstallPlan<C>> {
    Ok(InstallPlan {
        claude,
        codex: opts
            .codex_config
            .as_deref()
            .map(|path| codex::CodexPlan::config_plan(path, opts))
            .transpose()?,
        agy: opts
            .gemini_dir
            .as_deref()
            .map(|path| agy::AgyPlan::config_plan(path, opts))
            .transpose()?,
    })
}

fn display_cli(opts: &InstallOptions, args: &[String]) -> String {
    let mut out = String::new();
    // Shown to the person, so in their platform's quoting.
    if let Some(dir) = &opts.config_dir_env {
        let _ = write!(
            out,
            "CLAUDE_CONFIG_DIR={} ",
            command_word(&dir.to_string_lossy())
        );
    }
    out.push_str(&command_word(&opts.claude_bin.to_string_lossy()));
    for a in args {
        out.push(' ');
        out.push_str(&command_word(a));
    }
    out
}

/// The everyday report of a dry run: each part's state on one line.
/// [`render`] says what every change is and why.
pub fn render_brief(
    plan: &InstallPlan,
    opts: &InstallOptions,
    terminal: Option<crate::terminal::Terminal>,
) -> String {
    let l = opts.locale;
    let current = || l.pick("已是最新", "up to date").to_owned();
    let changes = |n: usize| match n {
        0 => current(),
        n => l.pick(format!("{n} 处改动"), format!("{n} change(s)")),
    };
    let mut rows = vec![
        (
            "MCP server",
            match &plan.claude.mcp {
                McpPlan::Present => l.pick("已注册", "registered").to_owned(),
                McpPlan::Add => l.pick("将注册", "will be registered").to_owned(),
                McpPlan::Replace { current } => l.pick(
                    format!("将替换 `{current}`"),
                    format!("will replace `{current}`"),
                ),
            },
        ),
        (
            l.pick("Claude Code 设置", "Claude Code settings"),
            changes(plan.claude.settings_changes.len()),
        ),
        (
            l.pick("/senate 命令", "/senate command"),
            match plan.claude.command {
                CommandPlan::Present => current(),
                CommandPlan::Write => l.pick("将写入", "will be written").to_owned(),
                CommandPlan::Foreign => l
                    .pick(
                        "保留：不是 Senate 的文件",
                        "kept: the file there is not Senate's",
                    )
                    .to_owned(),
            },
        ),
    ];
    if let Some(codex) = &plan.codex {
        rows.push(("Codex", changes(codex.changes.len())));
    }
    if let Some(agy) = &plan.agy {
        rows.push(("Antigravity CLI", changes(agy.changes())));
    }
    let mut out = crate::terminal::fields(terminal, &rows);
    let _ = writeln!(
        out,
        "{}",
        if plan.is_noop() {
            l.pick(
                "客户端配置已是最新。",
                "Harness configuration is up to date.",
            )
        } else {
            l.pick(
                "这是预演。加 --yes 执行；--verbose 显示每处改动。",
                "This is a dry run. Add --yes to apply; --verbose shows each change.",
            )
        }
    );
    out
}

/// The report: what will change (or changed, when `applied`), in the
/// options' locale.
pub fn render(plan: &InstallPlan, opts: &InstallOptions, applied: bool) -> String {
    let l = opts.locale;
    let zh = l == Locale::Zh;
    let mut out = String::new();
    let verb = match (applied, zh) {
        (true, true) => "已运行",
        (false, true) => "将运行",
        (true, false) => "ran",
        (false, false) => "will run",
    };
    let _ = writeln!(
        out,
        "senate setup install{}",
        match (applied, zh) {
            (true, _) => "",
            (false, true) => "（演练：不加 --yes 什么都不写）",
            (false, false) => " (dry run: nothing is written without --yes)",
        }
    );
    let _ = writeln!(
        out,
        "\n1. {}",
        match l {
            Locale::Zh => format!("MCP server `{SERVER_NAME}`（用户级）"),
            Locale::En => format!("MCP server `{SERVER_NAME}` at user scope"),
        }
    );
    match &plan.claude.mcp {
        McpPlan::Present => {
            let _ = writeln!(
                out,
                "   {}: {} mcp",
                l.pick("已注册", "already registered"),
                opts.exe.display()
            );
        }
        McpPlan::Add => {
            let _ = writeln!(out, "   {verb}: {}", display_cli(opts, &add_args(opts)));
        }
        McpPlan::Replace { current } => {
            let _ = match l {
                Locale::Zh => writeln!(out, "   当前注册为 `{current}`；替换它："),
                Locale::En => writeln!(out, "   registered as `{current}`; replacing it:"),
            };
            let _ = writeln!(out, "   {verb}: {}", display_cli(opts, &remove_args()));
            let _ = writeln!(out, "   {verb}: {}", display_cli(opts, &add_args(opts)));
        }
    }
    let _ = writeln!(
        out,
        "   {}",
        l.pick(
            "Claude Code 为每个会话启动 `senate mcp`；工具显示为 \
             mcp__senate__ask / answer / catch_up / join / search / post / status / escalate / …。\
             Claude Code 会话以 [senator::claude-<session-id>] 的身份加入；SENATE_AGENT 或工作区里的 \
             .senate/agent 可以建议初始别名。",
            "Claude Code starts `senate mcp` for each session; its tools appear as \
             mcp__senate__ask / answer / catch_up / join / search / post / status / escalate / …. \
             Claude Code sessions join as [senator::claude-<session-id>]. SENATE_AGENT or a \
             .senate/agent file in the worktree suggests an initial alias."
        )
    );
    let _ = writeln!(out, "\n2. {}", plan.claude.settings_path.display());
    if plan.claude.settings_changes.is_empty() {
        let _ = writeln!(out, "   {}", l.pick("已是最新", "already up to date"));
    } else {
        for c in &plan.claude.settings_changes {
            let _ = writeln!(out, "   {c}");
        }
        let excerpt = json!({
            "hooks": plan.claude.settings_after.get("hooks").cloned().unwrap_or(Value::Null),
            "crossSessionInbound": plan.claude.settings_after.get("crossSessionInbound").cloned().unwrap_or(Value::Null),
        });
        let _ = writeln!(
            out,
            "   {}",
            l.pick(
                "得到的 hooks 和 crossSessionInbound：",
                "Resulting hooks and crossSessionInbound:"
            )
        );
        for line in serde_json::to_string_pretty(&excerpt)
            .unwrap_or_default()
            .lines()
        {
            let _ = writeln!(out, "     {line}");
        }
        let _ = writeln!(
            out,
            "   {}{}",
            l.pick(
                "其他所有键和钩子都保留，顺序不变",
                "Every other key and hook is kept, in its original order"
            ),
            match (plan.claude.settings_existed, zh) {
                (true, true) => "；原文件另存为 settings.json.bak。",
                (true, false) => "; the previous file is saved as settings.json.bak.",
                (false, true) => "。",
                (false, false) => ".",
            }
        );
    }
    let _ = writeln!(out, "\n3. {}", opts.command_path().display());
    let _ = match (&plan.claude.command, zh) {
        (CommandPlan::Present, _) => {
            writeln!(out, "   {}", l.pick("已是最新", "already up to date"))
        }
        (CommandPlan::Write, true) => writeln!(
            out,
            "   {}：/senate 斜杠命令（inbox、take <seq>、join <committee>、handoff）",
            if applied { "已写入" } else { "将写入" }
        ),
        (CommandPlan::Write, false) => writeln!(
            out,
            "   {}: the /senate slash command (inbox, take <seq>, join <committee>, handoff)",
            if applied { "wrote" } else { "will write" }
        ),
        (CommandPlan::Foreign, true) => writeln!(
            out,
            "   保持不动：它已存在且不是 senate setup install 写的，所以 /senate 归你自己"
        ),
        (CommandPlan::Foreign, false) => writeln!(
            out,
            "   left alone: it exists and senate setup install did not write it, so /senate is yours"
        ),
    };
    match &plan.codex {
        Some(c) => {
            let _ = writeln!(out, "\n4. {} (Codex)", c.path.display());
            codex::render(c, &opts.exe_str(), applied, l, &mut out);
        }
        None => {
            let _ = writeln!(
                out,
                "\n4. {}",
                l.pick(
                    "Codex：未设置（`codex` 不在 PATH 上，或用了 --no-codex；--codex 会设置它）",
                    "Codex: not set up (`codex` is not on PATH, or --no-codex; --codex sets it up)"
                )
            );
        }
    }
    match &plan.agy {
        Some(a) => {
            let _ = writeln!(out, "\n5. Antigravity CLI (agy)");
            agy::render(a, applied, l, &mut out);
        }
        None => {
            let _ = writeln!(
                out,
                "\n5. {}",
                l.pick(
                    "Antigravity CLI：未设置（`agy` 不在 PATH 上，或用了 --no-agy；--agy 会设置它）",
                    "Antigravity CLI: not set up (`agy` is not on PATH, or --no-agy; --agy sets it up)"
                )
            );
        }
    }
    let _ = writeln!(out, "\n{}", why_cross_session(l));
    let _ = writeln!(
        out,
        "\n{}",
        if plan.is_noop() {
            l.pick(
                "客户端配置已是最新。",
                "Harness configuration is up to date.",
            )
        } else if applied {
            l.pick(
                "完成。用 `senated --machine` 启动 daemon（它读取 ~/.senate/senate.toml）。",
                "Done. Start the daemon with `senated --machine` (it reads ~/.senate/senate.toml).",
            )
        } else {
            l.pick(
                "什么都没写。加 --yes 重新运行以应用。",
                "Nothing was written. Re-run with --yes to apply.",
            )
        }
    );
    out
}

fn run_claude(opts: &InstallOptions, args: &[String]) -> anyhow::Result<()> {
    let mut cmd = Command::new(&opts.claude_bin);
    cmd.args(args);
    if let Some(dir) = &opts.config_dir_env {
        cmd.env("CLAUDE_CONFIG_DIR", dir);
    }
    let out = cmd
        .output()
        .with_context(|| format!("running {}", opts.claude_bin.display()))?;
    if !out.status.success() {
        bail!(
            "`{}` failed: {}",
            display_cli(opts, args),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// The file `path` finally names, following symlinks (even to a target that
/// does not exist yet).
fn resolve_symlinks(path: &Path) -> io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..40 {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::read_link(&current)?;
                current = match current.parent() {
                    Some(dir) if target.is_relative() => dir.join(target),
                    _ => target,
                };
            }
            _ => return Ok(current),
        }
    }
    Err(io::Error::other(format!(
        "{}: too many levels of symbolic links",
        path.display()
    )))
}

/// Write `text` to `target` atomically: a temp file beside it with `mode`,
/// synced, renamed over it, then the directory synced.
pub(crate) fn replace_file(target: &Path, text: &str, mode: Option<u32>) -> io::Result<()> {
    let dir = target
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings.json".into());
    let tmp = dir.join(format!(".{name}.senate-tmp"));
    if std::fs::symlink_metadata(&tmp).is_ok() {
        std::fs::remove_file(&tmp)?;
    }
    let write = || -> io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        if let Some(mode) = mode {
            options.mode(mode);
        }
        let mut file = options.open(&tmp)?;
        if let Some(mode) = mode {
            // The umask may have narrowed the mode `open` used.
            crate::fsmode::set_mode(&tmp, mode)?;
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, target)?;
        // A directory cannot be opened as a file on Windows, nor synced.
        #[cfg(unix)]
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    };
    let result = write();
    if result.is_err() && std::fs::symlink_metadata(&tmp).is_ok() {
        // Best effort: the error being returned is the one that matters.
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn write_settings(
    path: &Path,
    existed: bool,
    value: &Value,
    order: &KeyOrder,
) -> anyhow::Result<()> {
    let mut text = order::to_string_pretty(value, order)?;
    text.push('\n');
    write_config(path, existed, &text)
}

/// Replace a config file the user owns: through a symlink, atomically, in
/// its old mode, the previous contents kept as `<name>.bak` beside `path`.
fn write_config(path: &Path, existed: bool, text: &str) -> anyhow::Result<()> {
    let target = resolve_symlinks(path).with_context(|| format!("resolving {}", path.display()))?;
    if let Some(dir) = target.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mode = match std::fs::metadata(&target) {
        #[cfg(unix)]
        Ok(meta) => Some(std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o7777),
        // No mode to keep: the file inherits its directory's ACL.
        #[cfg(windows)]
        Ok(_) => None,
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", target.display())),
    };
    if existed {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".bak");
        let backup = path.with_file_name(name);
        std::fs::copy(path, &backup)
            .with_context(|| format!("backing up to {}", backup.display()))?;
    }
    replace_file(&target, text, mode).with_context(|| format!("replacing {}", target.display()))?;
    Ok(())
}

/// Carry out a plan.
pub fn apply(plan: &InstallPlan, opts: &InstallOptions) -> anyhow::Result<()> {
    for client in plan
        .harnesses(Some(&plan.claude))
        .filter(|client| client.changed())
    {
        client.apply_config(opts)?;
    }
    Ok(())
}

impl InstallPlan {
    /// Apply each selected client's configuration before reconciling its runtime.
    pub async fn setup(
        &self,
        opts: &InstallOptions,
        config: &Path,
        yes: bool,
        force: bool,
        report: impl FnMut(String),
    ) -> anyhow::Result<()> {
        setup_clients(
            self.harnesses(Some(&self.claude)),
            opts,
            config,
            yes,
            force,
            report,
        )
        .await
    }
}

async fn setup_clients<'a>(
    clients: impl Iterator<Item = &'a dyn HarnessSetup>,
    opts: &InstallOptions,
    config: &Path,
    yes: bool,
    force: bool,
    mut report: impl FnMut(String),
) -> anyhow::Result<()> {
    for client in clients {
        if yes && client.changed() {
            client.apply_config(opts)?;
        }
        let update = runtime::ConfigUpdate::from_plan(client.changed(), force);
        if let Some(line) = client
            .runtime()
            .ensure(config, update, yes, opts.locale)
            .await
        {
            report(line);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn global_registrations_cannot_pin_an_installer_relative_home() -> anyhow::Result<()> {
        let home = std::env::current_dir()?;
        let exe = std::env::current_exe()?;
        for args in [json!(["--home", ".", "mcp"]), json!(["--home=.", "mcp"])] {
            let entry = json!({"command":exe, "args":args});
            assert!(!senate_mcp(&entry, &exe, &home, "claude", false));
        }
        assert!(!env_matches(&json!({"SENATE_HOME":"."}), &home));
        assert!(env_matches(&json!({"SENATE_HOME":home}), &home));
        Ok(())
    }

    #[test]
    fn extensionless_legacy_path_must_have_no_executable_sibling() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = std::env::current_exe()?;
        let base = dir.path().join("senate");
        let legacy = || senate_program(&exe, base.to_str().unwrap(), dir.path());
        assert!(legacy());
        for ext in ["exe", "cmd", "bat", "com"] {
            let sibling = base.with_extension(ext);
            std::fs::write(&sibling, b"foreign")?;
            crate::fsmode::set_mode(&sibling, 0o700)?;
            assert!(!legacy());
            std::fs::remove_file(sibling)?;
        }
        assert!(!senate_program(&exe, r"\tools\senate.exe", dir.path()));
        #[cfg(windows)]
        assert!(!senate_program(&exe, "/tools/senate.exe", dir.path()));
        Ok(())
    }

    #[test]
    fn live_managed_upgrade_requires_senate_argv_and_is_not_equivalent() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        let current = std::env::current_exe()?;
        for (bin, managed) in [("bin", true), ("foreign", false)] {
            let path = home
                .join(bin)
                .join(format!("senate{}", std::env::consts::EXE_SUFFIX));
            std::fs::create_dir(home.join(bin))?;
            std::fs::write(&path, b"previous build")?;
            crate::fsmode::set_mode(&path, 0o700)?;
            assert!(!equivalent(&current, &path, home));
            for arg in ["mcp", "other"] {
                let entry = json!({"command":path,"args":[arg]});
                assert_eq!(
                    senate_mcp(&entry, &current, home, "claude", true),
                    managed && arg == "mcp"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn quoting() {
        let root = if cfg!(windows) { "C:" } else { "" };
        let spaced = format!("{root}/a b/it's/汉字/senate");
        let plain = format!("{root}/opt/bin/senate.exe");
        for path in [spaced.as_str(), plain.as_str()] {
            let cmd = format!("{} hook stop --runtime claude", shell_quote(path));
            assert_eq!(command_words(&cmd).unwrap()[0], path);
            assert!(is_runtime_hook(&cmd, "stop", "claude", Path::new(path)));
            for chain in [";", "&&", "||", "|", "\n"] {
                assert!(!runs_senate(&format!("{cmd}{chain}echo unsafe")));
            }
        }
        assert_eq!(shell_quote("/usr/bin/x"), "/usr/bin/x");
        assert_eq!(shell_quote("/a b/x"), "'/a b/x'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    /// What Windows hooks run: no verbatim prefix, forward slashes (cmd.exe,
    /// PowerShell and Git Bash all take them), double quotes only when the
    /// path needs them, never POSIX single quotes.
    #[test]
    fn windows_commands_have_plain_paths_and_windows_quoting() {
        assert_eq!(
            windows_command_word(r"\\?\C:\Users\pc\.cargo\bin\senate.exe"),
            "C:/Users/pc/.cargo/bin/senate.exe"
        );
        assert_eq!(
            windows_command_word(r"C:\Users\pc\.cargo\bin\senate.exe"),
            "C:/Users/pc/.cargo/bin/senate.exe"
        );
        assert_eq!(
            windows_command_word(r"\\?\C:\Program Files\Senate\senate.exe"),
            "\"C:/Program Files/Senate/senate.exe\""
        );
        for exe in [r"C:\a b\senate.exe", r"C:\Users\Zoë\senate.exe"] {
            let word = windows_command_word(exe);
            assert!(
                word.starts_with('"') && word.ends_with('"') && !word.contains('\''),
                "{word}"
            );
        }
        // Earlier installs' Windows hooks are ours, so they are replaced.
        assert!(runs_senate(
            r"'\\?\D:\x\target\debug\senate.exe' hook session-start --runtime codex"
        ));
        assert!(runs_senate(
            "C:/Users/pc/.cargo/bin/senate.exe hook stop --runtime codex"
        ));
        assert!(runs_senate(r#""C:\a b\senate.exe" hook stop"#));
        assert!(runs_senate("'/a b/senate' hook stop"));
        assert!(!runs_senate(r"C:\tools\senators.exe hook stop"));
    }

    #[test]
    fn merge_adds_once_and_keeps_others() {
        let bin = if cfg!(windows) {
            "C:/bin/senate"
        } else {
            "/bin/senate"
        };
        let mut s = json!({
            "model": "opus",
            "hooks": {
                "SessionStart": [{"matcher": "startup", "hooks": [{"type": "command", "command": "echo hi"}]}],
                "Stop": [{"hooks": [{"type": "command", "command": "say done"}]}]
            }
        });
        let changes = merge_settings(&mut s, bin).unwrap();
        assert_eq!(changes.len(), 5);
        assert_eq!(s["model"], "opus");
        assert_eq!(s["hooks"]["Stop"][0]["hooks"][0]["command"], "say done");
        assert_eq!(
            s["hooks"]["SessionStart"][0]["hooks"][0]["command"],
            "echo hi"
        );
        assert_eq!(
            s["hooks"]["SessionStart"][1]["hooks"][0]["command"],
            format!("{bin} hook session-start --runtime claude")
        );
        assert_eq!(s["crossSessionInbound"], "accept");
        let again = merge_settings(&mut s, bin).unwrap();
        assert!(again.is_empty(), "{again:?}");
    }

    #[test]
    fn hooks_of_an_earlier_release_take_the_runtime_flag_in_place() {
        let bin = if cfg!(windows) {
            "C:/bin/senate"
        } else {
            "/bin/senate"
        };
        let x = if cfg!(windows) {
            "C:/x/senate"
        } else {
            "/x/senate"
        };
        let mut s = json!({"hooks": {"SessionStart": [{"hooks": [
            {"type": "command", "command": format!("{bin} hook session-start")}
        ]}]}});
        let changes = merge_settings(&mut s, bin).unwrap();
        assert!(
            changes.contains(&format!(
                "~ hooks.SessionStart: {bin} hook session-start  →  {bin} hook session-start --runtime claude"
            )),
            "{changes:?}"
        );
        assert_eq!(s["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
        assert!(is_runtime_hook(
            &format!("{x} hook session-end --agy"),
            "session-end",
            "agy",
            Path::new(x)
        ));
        assert!(is_runtime_hook(
            &format!("{x} hook session-end --runtime agy"),
            "session-end",
            "agy",
            Path::new(x)
        ));
        assert!(!is_runtime_hook(
            &format!("{x} hook session-end --codex"),
            "session-end",
            "claude",
            Path::new(x)
        ));
        assert!(!is_runtime_hook(
            &format!("{x} hook session-end --runtime codex"),
            "session-end",
            "claude",
            Path::new(x)
        ));
    }

    #[test]
    fn merge_updates_a_moved_binary() {
        let old = if cfg!(windows) {
            "C:/old/senate-bridge"
        } else {
            "/old/senate-bridge"
        };
        let new = if cfg!(windows) {
            "C:/new/senate"
        } else {
            "/new/senate"
        };
        let mut s = json!({});
        merge_settings(&mut s, old).unwrap();
        let changes = merge_settings(&mut s, new).unwrap();
        assert_eq!(changes.len(), 4);
        assert!(changes.iter().all(|c| c.starts_with('~')));
        assert_eq!(s["hooks"]["SessionEnd"].as_array().unwrap().len(), 1);
        assert_eq!(
            s["hooks"]["SessionEnd"][0]["hooks"][0]["command"],
            format!("{new} hook session-end --runtime claude")
        );
    }

    #[cfg(unix)]
    #[test]
    fn writing_keeps_key_order_mode_and_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let dotfiles = dir.path().join("dotfiles");
        let claude = dir.path().join("claude");
        std::fs::create_dir_all(&dotfiles).unwrap();
        std::fs::create_dir_all(&claude).unwrap();
        let real = dotfiles.join("claude-settings.json");
        let original =
            "{\n  \"zeta\": 1,\n  \"model\": \"opus\",\n  \"alpha\": {\"b\": 1, \"a\": 2}\n}\n";
        std::fs::write(&real, original).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = claude.join("settings.json");
        std::os::unix::fs::symlink("../dotfiles/claude-settings.json", &link).unwrap();

        let opts = InstallOptions {
            exe: if cfg!(windows) {
                "C:/opt/senate".into()
            } else {
                "/opt/senate".into()
            },
            claude_dir: claude.clone(),
            config_dir_env: None,
            user_config: claude.join(".claude.json"),
            claude_bin: "/nonexistent/claude".into(),
            codex_config: None,
            gemini_dir: None,
            locale: Locale::default(),
        };
        let plan = plan(&opts).unwrap();
        write_settings(
            &plan.claude.settings_path,
            plan.claude.settings_existed,
            &plan.claude.settings_after,
            &plan.claude.settings_order,
        )
        .unwrap();

        let meta = std::fs::symlink_metadata(&link).unwrap();
        assert!(meta.file_type().is_symlink(), "the link is kept");
        let mode = std::fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "the target keeps its mode");
        let text = std::fs::read_to_string(&real).unwrap();
        let at = |k: &str| text.find(&format!("\"{k}\"")).unwrap();
        assert!(
            at("zeta") < at("model") && at("model") < at("alpha"),
            "{text}"
        );
        assert!(at("b") < at("a"), "nested order kept: {text}");
        assert!(at("alpha") < at("hooks"), "new keys go last: {text}");
        assert_eq!(
            std::fs::read_to_string(claude.join("settings.json.bak")).unwrap(),
            original
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dotfiles)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers.len(), 1, "no temp file left: {leftovers:?}");
    }

    #[test]
    fn a_new_settings_file_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c/settings.json");
        write_settings(&path, false, &json!({"a": 1}), &KeyOrder::default()).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&std::fs::read_to_string(&path).unwrap()).unwrap(),
            json!({"a": 1})
        );
        assert!(!path.with_extension("json.bak").exists());
    }

    #[test]
    fn the_slash_command_and_report_follow_the_locale() {
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path().join("claude");
        let opts = InstallOptions {
            exe: if cfg!(windows) {
                "C:/opt/senate".into()
            } else {
                "/opt/senate".into()
            },
            claude_dir: claude.clone(),
            config_dir_env: None,
            user_config: claude.join(".claude.json"),
            claude_bin: "/nonexistent/claude".into(),
            codex_config: None,
            gemini_dir: None,
            locale: Locale::Zh,
        };
        let zh = command_md(Locale::Zh);
        let en = command_md(Locale::En);
        for md in [&zh, &en] {
            assert!(md.contains(COMMAND_MARKER));
            assert!(md.contains("senate thread take <seq>") && md.contains("$ARGUMENTS"));
            assert!(!md.contains("mcp__senate__take"));
            assert!(
                md.contains("`senate ask`, `senate ask --note` and `senate reply`")
                    || md.contains("`senate ask`、`senate ask --note` 和 `senate reply`")
            );
        }
        assert!(zh.contains("在终端里运行 `senate thread take <seq>`"));
        assert!(en.contains("run `senate thread take <seq>` in a terminal"));
        std::fs::create_dir_all(claude.join("commands")).unwrap();
        // Ours in one language is rewritten in the other.
        std::fs::write(opts.command_path(), &en).unwrap();
        assert_eq!(command_plan(&opts), CommandPlan::Write);
        std::fs::write(opts.command_path(), &zh).unwrap();
        assert_eq!(command_plan(&opts), CommandPlan::Present);
        let p = plan(&opts).unwrap();
        let text = render(&p, &opts, false);
        assert!(
            text.starts_with("senate setup install（演练：不加 --yes 什么都不写）"),
            "{text}"
        );
        assert!(
            text.contains("什么都没写。加 --yes 重新运行以应用。"),
            "{text}"
        );
        let text = render(&p, &opts.clone().with_locale(Locale::En), false);
        assert!(
            text.contains("(dry run: nothing is written without --yes)"),
            "{text}"
        );
        assert!(
            text.contains("Nothing was written. Re-run with --yes to apply."),
            "{text}"
        );
    }

    #[test]
    fn merge_refuses_odd_shapes() {
        assert!(merge_settings(&mut json!([]), "/x").is_err());
        assert!(merge_settings(&mut json!({"hooks": []}), "/x").is_err());
        assert!(merge_settings(&mut json!({"hooks": {"SessionStart": {}}}), "/x").is_err());
    }
}
