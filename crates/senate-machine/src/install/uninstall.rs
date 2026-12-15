//! `senate setup uninstall [--yes] [--runtime …]`: take out exactly what
//! `setup install` put in, and nothing else.
//!
//! - Claude Code: Senate's hooks in `settings.json` (recognised as
//!   `is_runtime_hook` recognises them, so an older install's are
//!   found too), `crossSessionInbound` when Senate set it, the user-scope
//!   MCP server `senate` when it runs a Senate binary (through
//!   `claude mcp remove`), and `commands/senate.md` when Senate wrote it.
//! - Codex: `[mcp_servers.senate]` when it runs a Senate binary, Senate's
//!   hooks, and the trust records of those hooks. A user hook whose group
//!   index moves up keeps its trust record, re-keyed to the new index.
//! - agy: `mcpServers.senate`, Senate handlers in the named hook `senate`,
//!   and the `mcp(senate/*)` grant.
//!
//! A `senate` entry that does not run Senate is someone else's: it is
//! reported as foreign and left alone. Every other key, hook, server and
//! comment is kept; each file that changes is backed up as `<name>.bak`.
//! Without `--yes` it prints what it would remove and writes nothing.
//! Running it again removes nothing.
//!
//! [`statuses`] reuses the same reading for `setup doctor`: whether each
//! runtime's Senate entries are current, outdated, missing or foreign.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use toml_edit::{DocumentMut, Item, TableLike, Value as TomlValue};

use super::*;

/// A coding agent `setup install` configures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Harness {
    Claude,
    Codex,
    Agy,
}

impl Harness {
    pub const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Agy];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Agy => "Antigravity CLI",
        }
    }
}

/// A `senate` entry found where Senate would put one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Absent,
    /// Senate's; it will be removed. The text says what it is.
    Ours(String),
    /// Named `senate` but not Senate's; it is left alone.
    Foreign(String),
}

impl Entry {
    fn is_ours(&self) -> bool {
        matches!(self, Self::Ours(_))
    }
}

/// One JSON file with Senate's entries taken out, in memory.
#[derive(Debug, Clone, PartialEq)]
pub struct JsonEdit {
    pub path: PathBuf,
    existed: bool,
    after: Value,
    order: KeyOrder,
    /// One `- …` line per entry removed.
    pub removed: Vec<String>,
}

impl JsonEdit {
    fn read(
        path: PathBuf,
        strip: impl FnOnce(&mut Value) -> Result<Vec<String>, String>,
    ) -> anyhow::Result<Self> {
        let (existed, mut after, order) = agy::read(&path)?;
        let removed = if existed {
            strip(&mut after)
                .map_err(|e| anyhow::anyhow!("{}: {e}; nothing was changed", path.display()))?
        } else {
            Vec::new()
        };
        Ok(Self {
            path,
            existed,
            after,
            order,
            removed,
        })
    }

    fn write(&self) -> anyhow::Result<()> {
        if self.removed.is_empty() {
            return Ok(());
        }
        let mut text = order::to_string_pretty(&self.after, &self.order)?;
        text.push('\n');
        write_config(&self.path, self.existed, &text)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeRemoval {
    pub settings: JsonEdit,
    /// The user-scope MCP server, removed through `claude mcp remove`.
    pub mcp: Entry,
    /// `commands/senate.md`.
    pub command: Entry,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexRemoval {
    pub path: PathBuf,
    existed: bool,
    after: String,
    /// Senate's server and hooks, one `- …` line each.
    pub removed: Vec<String>,
    /// Trust records dropped with Senate's hooks, or re-keyed for a user
    /// hook whose index moved.
    pub trust: Vec<String>,
    pub mcp: Entry,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgyRemoval {
    pub mcp: JsonEdit,
    pub hooks: JsonEdit,
    pub settings: JsonEdit,
    pub foreign: Vec<String>,
}

impl AgyRemoval {
    fn files(&self) -> [&JsonEdit; 3] {
        [&self.mcp, &self.hooks, &self.settings]
    }
}

/// What `uninstall` would remove, per runtime asked for.
#[derive(Debug, Clone, PartialEq)]
pub struct UninstallPlan {
    pub claude: Option<ClaudeRemoval>,
    pub codex: Option<CodexRemoval>,
    pub agy: Option<AgyRemoval>,
}

impl ClaudeRemoval {
    pub(crate) fn found(&self) -> bool {
        !self.settings.removed.is_empty() || self.mcp.is_ours() || self.command.is_ours()
    }
}

impl CodexRemoval {
    pub(crate) fn found(&self) -> bool {
        !self.removed.is_empty()
    }
}

impl AgyRemoval {
    pub(crate) fn found(&self) -> bool {
        self.files().iter().any(|f| !f.removed.is_empty())
    }
}

impl UninstallPlan {
    /// Whether there is nothing of Senate's to remove.
    pub fn is_noop(&self) -> bool {
        !self.claude.as_ref().is_some_and(ClaudeRemoval::found)
            && !self.codex.as_ref().is_some_and(CodexRemoval::found)
            && !self.agy.as_ref().is_some_and(AgyRemoval::found)
    }
}

// ---- Claude Code -----------------------------------------------------------

/// Drop Senate's hook entries from Claude Code's `settings.json` value. A
/// group left empty by that goes, then an event left empty, then `hooks`.
fn strip_claude_hooks(settings: &mut Value, exe: &Path) -> Result<Vec<String>, String> {
    let obj = settings
        .as_object_mut()
        .ok_or("settings.json is not a JSON object")?;
    let mut removed = Vec::new();
    let Some(hooks) = obj.get_mut("hooks") else {
        return Ok(removed);
    };
    let hooks = hooks
        .as_object_mut()
        .ok_or("`hooks` in settings.json is not an object")?;
    for (event, sub) in HOOKS {
        let Some(groups) = hooks.get_mut(event) else {
            continue;
        };
        let groups = groups
            .as_array_mut()
            .ok_or_else(|| format!("`hooks.{event}` in settings.json is not an array"))?;
        let mut emptied = BTreeSet::new();
        for (index, group) in groups.iter_mut().enumerate() {
            if !local_env(group) {
                continue;
            }
            let Some(list) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
                continue;
            };
            let before = list.len();
            list.retain(|hook| match hook.get("command").and_then(Value::as_str) {
                Some(command)
                    if local_env(hook) && is_runtime_hook(command, sub, "claude", exe) =>
                {
                    removed.push(format!("- hooks.{event}: {command}"));
                    false
                }
                _ => true,
            });
            if before != list.len() && list.is_empty() {
                emptied.insert(index);
            }
        }
        if emptied.is_empty() {
            continue;
        }
        let mut index = 0;
        groups.retain(|_| {
            index += 1;
            !emptied.contains(&(index - 1))
        });
        if groups.is_empty() {
            hooks.remove(event);
        }
    }
    if hooks.is_empty() && !removed.is_empty() {
        obj.remove("hooks");
    }
    Ok(removed)
}

/// The user-scope `senate` server in `~/.claude.json`.
fn claude_mcp(opts: &InstallOptions) -> Entry {
    let Some(entry) = std::fs::read_to_string(&opts.user_config)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("mcpServers")?.get(SERVER_NAME).cloned())
    else {
        return Entry::Absent;
    };
    server_entry(&entry, &opts.exe, "claude")
}

/// A JSON MCP server entry (`{"command", "args"}`): Senate's when its
/// command runs a Senate binary.
fn server_entry(entry: &Value, exe: &Path, runtime: &str) -> Entry {
    if !owns_mcp(entry, exe, runtime) {
        return Entry::Foreign("conflicting registration".into());
    }
    let command = entry.get("command").and_then(Value::as_str).unwrap_or("");
    let args: Vec<&str> = entry
        .get("args")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let shown = format!("{command} {}", args.join(" ")).trim().to_owned();
    Entry::Ours(shown)
}

fn claude_command(opts: &InstallOptions) -> Entry {
    let path = opts.command_path();
    match std::fs::read_to_string(&path) {
        Ok(text) if text.contains(COMMAND_MARKER) || text.contains(OLD_COMMAND_MARKER) => {
            Entry::Ours(path.display().to_string())
        }
        Ok(_) => Entry::Foreign(path.display().to_string()),
        Err(_) => Entry::Absent,
    }
}

fn plan_claude(opts: &InstallOptions) -> anyhow::Result<ClaudeRemoval> {
    let mcp = claude_mcp(opts);
    let command = claude_command(opts);
    let others = mcp.is_ours() || command.is_ours();
    let settings = JsonEdit::read(opts.settings_path(), |value| {
        if !local_env(value) {
            return Ok(Vec::new());
        }
        let mut removed = strip_claude_hooks(value, &opts.exe)?;
        // Only Senate's install sets this for Senate's sake; leave a value
        // the person set with no Senate entry beside it.
        if (others || !removed.is_empty())
            && let Some(obj) = value.as_object_mut()
            && obj.get("crossSessionInbound").and_then(Value::as_str) == Some("accept")
        {
            obj.remove("crossSessionInbound");
            removed.push("- crossSessionInbound: \"accept\"".into());
        }
        Ok(removed)
    })?;
    Ok(ClaudeRemoval {
        settings,
        mcp,
        command,
    })
}

// ---- Codex -----------------------------------------------------------------

/// Where one hook sat: (group index, hook index in the group).
type Slot = (usize, usize);

/// Take Senate's hooks out of one event's groups. Returns the slots taken
/// and the groups emptied (and so removed).
fn strip_codex_groups(
    original: &Value,
    exe: &Path,
    groups: &mut Item,
    sub: &str,
    removed: &mut Vec<String>,
    event: &str,
) -> Result<(BTreeSet<Slot>, BTreeSet<usize>), String> {
    let mut slots = BTreeSet::new();
    let mut emptied = BTreeSet::new();
    let mut take = |g: usize, h: usize, command: Option<&str>| -> bool {
        if !local_env(&original[g]) || !local_env(&original[g]["hooks"][h]) {
            return false;
        }
        match command {
            Some(command) if is_runtime_hook(command, sub, "codex", exe) => {
                removed.push(format!("- hooks.{event}: {command}"));
                slots.insert((g, h));
                true
            }
            _ => false,
        }
    };
    match groups {
        Item::ArrayOfTables(list) => {
            for (g, group) in list.iter_mut().enumerate() {
                let empty = match group.get_mut("hooks") {
                    Some(Item::ArrayOfTables(hooks)) => {
                        let drop: Vec<usize> = hooks
                            .iter()
                            .enumerate()
                            .filter(|(h, hook)| {
                                take(g, *h, hook.get("command").and_then(Item::as_str))
                            })
                            .map(|(h, _)| h)
                            .collect();
                        for h in drop.iter().rev() {
                            hooks.remove(*h);
                        }
                        !drop.is_empty() && hooks.is_empty()
                    }
                    Some(Item::Value(TomlValue::Array(hooks))) => {
                        let drop = inline_hooks(hooks, |h, command| take(g, h, command));
                        !drop.is_empty() && hooks.is_empty()
                    }
                    _ => false,
                };
                if empty {
                    emptied.insert(g);
                }
            }
            for g in emptied.iter().rev() {
                list.remove(*g);
            }
        }
        Item::Value(TomlValue::Array(list)) => {
            for (g, group) in list.iter_mut().enumerate() {
                let TomlValue::InlineTable(group) = group else {
                    continue;
                };
                if let Some(TomlValue::Array(hooks)) = group.get_mut("hooks") {
                    let drop = inline_hooks(hooks, |h, command| take(g, h, command));
                    if !drop.is_empty() && hooks.is_empty() {
                        emptied.insert(g);
                    }
                }
            }
            for g in emptied.iter().rev() {
                list.remove(*g);
            }
        }
        _ => return Err(format!("`hooks.{event}` in config.toml is not an array")),
    }
    Ok((slots, emptied))
}

/// Remove the inline hooks `take` claims; returns their indices.
fn inline_hooks(
    hooks: &mut toml_edit::Array,
    mut take: impl FnMut(usize, Option<&str>) -> bool,
) -> Vec<usize> {
    let drop: Vec<usize> = hooks
        .iter()
        .enumerate()
        .filter(|(h, hook)| {
            let command = hook
                .as_inline_table()
                .and_then(|t| t.get("command"))
                .and_then(TomlValue::as_str);
            take(*h, command)
        })
        .map(|(h, _)| h)
        .collect();
    for h in drop.iter().rev() {
        hooks.remove(*h);
    }
    drop
}

/// Codex keys a hook's trust by `<config path>:<event label>:<group>:<hook>`.
/// After Senate's hooks go, a record of a removed hook goes too, and a user
/// hook that moved up keeps its record under its new key.
fn rekey_trust(
    states: &mut dyn TableLike,
    path: &str,
    label: &str,
    slots: &BTreeSet<Slot>,
    emptied: &BTreeSet<usize>,
    trust: &mut Vec<String>,
) {
    let moved = |g: usize, h: usize| -> Option<Slot> {
        if emptied.contains(&g) || slots.contains(&(g, h)) {
            return None;
        }
        let g2 = g - emptied.range(..g).count();
        let h2 = h - slots.iter().filter(|(sg, sh)| *sg == g && *sh < h).count();
        Some((g2, h2))
    };
    let mut changes: BTreeMap<String, Option<String>> = BTreeMap::new();
    for (key, _) in states.iter() {
        let mut parts = key.rsplitn(4, ':');
        let (Some(h), Some(g), Some(l), Some(p)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (Ok(h), Ok(g)) = (h.parse::<usize>(), g.parse::<usize>()) else {
            continue;
        };
        if p != path || l != label {
            continue;
        }
        match moved(g, h) {
            None => {
                changes.insert(key.to_owned(), None);
            }
            Some((g2, h2)) if (g2, h2) != (g, h) => {
                changes.insert(key.to_owned(), Some(format!("{path}:{label}:{g2}:{h2}")));
            }
            Some(_) => {}
        }
    }
    let mut reinsert = Vec::new();
    for (key, new) in changes {
        let Some(item) = states.remove(&key) else {
            continue;
        };
        match new {
            None => trust.push(format!("- hooks.state.'{key}'")),
            Some(new) => {
                trust.push(format!("~ hooks.state.'{key}'  →  '{new}'"));
                reinsert.push((new, item));
            }
        }
    }
    for (key, item) in reinsert {
        states.insert(&key, item);
    }
}

/// Take Senate's server, hooks and their trust out of Codex's config.
pub fn strip_codex(
    doc: &mut DocumentMut,
    path: &str,
) -> Result<(Vec<String>, Vec<String>, Entry), String> {
    let exe = std::env::current_exe().map_err(|_| "Cannot identify Senate executable")?;
    strip_codex_for(doc, path, &exe)
}

fn strip_codex_for(
    doc: &mut DocumentMut,
    path: &str,
    exe: &Path,
) -> Result<(Vec<String>, Vec<String>, Entry), String> {
    let user = codex::user_config(doc)?;
    let mut removed = Vec::new();
    let mut trust = Vec::new();
    let root = doc.as_table_mut();

    let mut mcp = Entry::Absent;
    if let Some(servers) = root.get_mut("mcp_servers") {
        let servers = servers
            .as_table_like_mut()
            .ok_or("`mcp_servers` in config.toml is not a table")?;
        if let Some(server) = user["mcp_servers"].get(SERVER_NAME) {
            mcp = server_entry(server, exe, "codex");
            if let Entry::Ours(shown) = &mcp {
                servers.remove(SERVER_NAME);
                removed.push(format!("- mcp_servers.{SERVER_NAME}: {shown}"));
            }
        }
        if mcp.is_ours() && servers.is_empty() {
            root.remove("mcp_servers");
        }
    }

    if !codex::local_hook_env(&user) {
        return Ok((removed, trust, mcp));
    }
    let Some(hooks) = root.get_mut("hooks") else {
        return Ok((removed, trust, mcp));
    };
    let hooks = hooks
        .as_table_like_mut()
        .ok_or("`hooks` in config.toml is not a table")?;
    let mut took_any = false;
    for (event, sub) in HOOKS {
        let Some(groups) = hooks.get_mut(event) else {
            continue;
        };
        let (slots, emptied) =
            strip_codex_groups(&user["hooks"][event], exe, groups, sub, &mut removed, event)?;
        if slots.is_empty() {
            continue;
        }
        took_any = true;
        let empty = match hooks.get(event) {
            Some(Item::ArrayOfTables(list)) => list.is_empty(),
            Some(Item::Value(TomlValue::Array(list))) => list.is_empty(),
            _ => false,
        };
        if empty {
            hooks.remove(event);
        }
        if let Some(states) = hooks.get_mut("state").and_then(Item::as_table_like_mut) {
            let label = sub.replace('-', "_");
            rekey_trust(states, path, &label, &slots, &emptied, &mut trust);
        }
    }
    if took_any {
        if hooks
            .get("state")
            .and_then(Item::as_table_like)
            .is_some_and(TableLike::is_empty)
        {
            hooks.remove("state");
        }
        if hooks.is_empty() {
            root.remove("hooks");
        }
    }
    Ok((removed, trust, mcp))
}

fn plan_codex(path: &Path, exe: &Path) -> anyhow::Result<CodexRemoval> {
    let (existed, text) = match std::fs::read_to_string(path) {
        Ok(text) => (true, text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (false, String::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut doc: DocumentMut = text.parse().map_err(|_| {
        anyhow::anyhow!(
            "{} is not valid TOML; fix it first (nothing was changed)",
            path.display()
        )
    })?;
    let key_path = std::path::absolute(path)?.display().to_string();
    let (removed, trust, mcp) = strip_codex_for(&mut doc, &key_path, exe)
        .map_err(|e| anyhow::anyhow!("{}: {e}; nothing was changed", path.display()))?;
    Ok(CodexRemoval {
        path: path.to_owned(),
        existed,
        after: doc.to_string(),
        removed,
        trust,
        mcp,
    })
}

// ---- agy -------------------------------------------------------------------

fn strip_agy_mcp(
    exe: &Path,
    config: &mut Value,
    foreign: &mut Vec<String>,
) -> Result<Vec<String>, String> {
    let obj = config
        .as_object_mut()
        .ok_or("mcp_config.json is not a JSON object")?;
    let Some(servers) = obj.get_mut("mcpServers") else {
        return Ok(Vec::new());
    };
    let servers = servers
        .as_object_mut()
        .ok_or("`mcpServers` in mcp_config.json is not an object")?;
    let Some(server) = servers.get(SERVER_NAME) else {
        return Ok(Vec::new());
    };
    match server_entry(server, exe, "agy") {
        Entry::Ours(shown) => {
            servers.remove(SERVER_NAME);
            if servers.is_empty() {
                obj.remove("mcpServers");
            }
            Ok(vec![format!("- mcpServers.{SERVER_NAME}: {shown}")])
        }
        Entry::Foreign(shown) => {
            foreign.push(format!("mcpServers.{SERVER_NAME}: {shown}"));
            Ok(Vec::new())
        }
        Entry::Absent => Ok(Vec::new()),
    }
}

/// Remove only our lifecycle commands. A named group may have acquired
/// user commands, disabled flags, or entirely new events since install.
fn strip_agy_hooks(
    exe: &Path,
    hooks: &mut Value,
    foreign: &mut Vec<String>,
) -> Result<Vec<String>, String> {
    let obj = hooks
        .as_object_mut()
        .ok_or("hooks.json is not a JSON object")?;
    let Some(entry) = obj.get_mut(agy::HOOK_NAME) else {
        return Ok(Vec::new());
    };
    let mut removed = Vec::new();
    if local_env(entry)
        && let Some(events) = entry.as_object_mut()
    {
        for (event, sub) in agy::HOOKS {
            let Some(list) = events.get_mut(event).and_then(Value::as_array_mut) else {
                continue;
            };
            let before = list.len();
            list.retain(|h| {
                if let Some(cmd) = h["command"].as_str()
                    && local_env(h)
                    && is_runtime_hook(cmd, sub, "agy", exe)
                {
                    removed.push(format!("- {}.{event}: {cmd}", agy::HOOK_NAME));
                    return false;
                }
                true
            });
            if before > 0 && list.is_empty() {
                events.remove(event);
            }
        }
        if events.is_empty() && !removed.is_empty() {
            obj.remove(agy::HOOK_NAME);
            return Ok(removed);
        }
    }
    if removed.is_empty() {
        foreign.push(format!("hooks.json: {}", agy::HOOK_NAME));
    }
    Ok(removed)
}

fn strip_agy_grant(settings: &mut Value) -> Result<Vec<String>, String> {
    let obj = settings
        .as_object_mut()
        .ok_or("settings.json is not a JSON object")?;
    let Some(permissions) = obj.get_mut("permissions") else {
        return Ok(Vec::new());
    };
    let permissions = permissions
        .as_object_mut()
        .ok_or("`permissions` in settings.json is not an object")?;
    let Some(allow) = permissions.get_mut("allow") else {
        return Ok(Vec::new());
    };
    let allow = allow
        .as_array_mut()
        .ok_or("`permissions.allow` in settings.json is not an array")?;
    let before = allow.len();
    allow.retain(|grant| grant.as_str() != Some(agy::GRANT));
    if allow.len() == before {
        return Ok(Vec::new());
    }
    if allow.is_empty() {
        permissions.remove("allow");
        if permissions.is_empty() {
            obj.remove("permissions");
        }
    }
    Ok(vec![format!("- permissions.allow: {}", agy::GRANT)])
}

fn plan_agy(gemini: &Path, exe: &Path) -> anyhow::Result<AgyRemoval> {
    let config = gemini.join("config");
    let mut foreign = Vec::new();
    let mcp = JsonEdit::read(config.join("mcp_config.json"), |v| {
        strip_agy_mcp(exe, v, &mut foreign)
    })?;
    let hooks = JsonEdit::read(config.join("hooks.json"), |v| {
        strip_agy_hooks(exe, v, &mut foreign)
    })?;
    let mut settings = JsonEdit::read(
        gemini.join("antigravity-cli").join("settings.json"),
        strip_agy_grant,
    )?;
    // The grant approves Senate's tools; with no Senate server or hook
    // beside it, it may be the person's own.
    if !foreign.is_empty() || (mcp.removed.is_empty() && hooks.removed.is_empty()) {
        settings.removed.clear();
    }
    Ok(AgyRemoval {
        mcp,
        hooks,
        settings,
        foreign,
    })
}

// ---- plan, apply, render ---------------------------------------------------

/// Work out what to remove for `claude` (when true) and each runtime whose
/// path `opts` names. Reads only.
pub fn plan(opts: &InstallOptions, claude: bool) -> anyhow::Result<UninstallPlan> {
    Ok(UninstallPlan {
        claude: claude.then(|| plan_claude(opts)).transpose()?,
        codex: opts
            .codex_config
            .as_deref()
            .map(|path| plan_codex(path, &opts.exe))
            .transpose()?,
        agy: opts
            .gemini_dir
            .as_deref()
            .map(|dir| plan_agy(dir, &opts.exe))
            .transpose()?,
    })
}

/// Carry out a plan: Codex's and agy's files, then Claude Code's file and
/// slash command, then `claude mcp remove`.
pub fn apply(plan: &UninstallPlan, opts: &InstallOptions) -> anyhow::Result<()> {
    if let Some(codex) = &plan.codex
        && codex.found()
    {
        write_config(&codex.path, codex.existed, &codex.after)?;
    }
    if let Some(agy) = &plan.agy {
        for file in agy.files() {
            file.write()?;
        }
    }
    if let Some(claude) = &plan.claude {
        claude.settings.write()?;
        if claude.command.is_ours() {
            let path = opts.command_path();
            std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        }
        if claude.mcp.is_ours() {
            run_claude(opts, &remove_args())?;
        }
    }
    Ok(())
}

fn render_json_edit(file: &JsonEdit, l: Locale, out: &mut String) {
    if file.removed.is_empty() {
        return;
    }
    let _ = writeln!(out, "   {}", file.path.display());
    for line in &file.removed {
        let _ = writeln!(out, "     {line}");
    }
    if file.existed {
        let _ = writeln!(
            out,
            "     {}",
            l.pick(
                "其他内容保持不变；原文件另存为 .bak。",
                "Everything else is kept; the previous file is saved as .bak."
            )
        );
    }
}

fn render_foreign(what: &str, l: Locale, out: &mut String) {
    let _ = writeln!(
        out,
        "   {}",
        l.pick(
            format!("保留 {what}，无法确认它属于当前 Senate 实例"),
            format!("kept {what} because ownership by this Senate instance could not be verified"),
        )
    );
}

/// The report: what will be removed (or was, when `applied`).
pub fn render(plan: &UninstallPlan, opts: &InstallOptions, applied: bool) -> String {
    let l = opts.locale;
    let mut out = String::new();
    let verb = match applied {
        true => l.pick("已运行", "ran"),
        false => l.pick("将运行", "will run"),
    };
    let _ = writeln!(
        out,
        "senate setup uninstall{}",
        match applied {
            true => "",
            false => l.pick(
                "（演练：不加 --yes 什么都不写）",
                " (dry run: nothing is written without --yes)",
            ),
        }
    );
    let nothing = l.pick("没有 Senate 的条目", "no Senate entries");
    if let Some(claude) = &plan.claude {
        let _ = writeln!(out, "\n{}", Harness::Claude.label());
        render_json_edit(&claude.settings, l, &mut out);
        match &claude.mcp {
            Entry::Absent => {}
            Entry::Ours(current) => {
                let _ = writeln!(out, "   MCP server `{SERVER_NAME}` ({current})");
                let _ = writeln!(out, "     {verb}: {}", display_cli(opts, &remove_args()));
            }
            Entry::Foreign(current) => {
                render_foreign(
                    &format!("MCP server `{SERVER_NAME}` ({current})"),
                    l,
                    &mut out,
                );
            }
        }
        match &claude.command {
            Entry::Absent => {}
            Entry::Ours(path) => {
                let _ = writeln!(
                    out,
                    "   {}: {path}",
                    match applied {
                        true => l.pick("已删除", "deleted"),
                        false => l.pick("将删除", "will delete"),
                    }
                );
            }
            Entry::Foreign(path) => render_foreign(path, l, &mut out),
        }
        if !claude.found() {
            let _ = writeln!(out, "   {nothing}");
        }
    }
    if let Some(codex) = &plan.codex {
        let _ = writeln!(
            out,
            "\n{} ({})",
            Harness::Codex.label(),
            codex.path.display()
        );
        for line in codex.removed.iter().chain(&codex.trust) {
            let _ = writeln!(out, "   {line}");
        }
        if let Entry::Foreign(current) = &codex.mcp {
            render_foreign(
                &format!("mcp_servers.{SERVER_NAME} ({current})"),
                l,
                &mut out,
            );
        }
        if codex.found() {
            let _ = writeln!(
                out,
                "   {}",
                l.pick(
                    "其他所有表、键和注释都保持不变；原文件另存为 config.toml.bak。\
                     正在运行的 Codex 会话和共享 app-server 重启后才会生效。",
                    "Every other table, key and comment is kept; the previous file is saved as \
                     config.toml.bak. Running Codex sessions and the shared app-server keep \
                     the old configuration until they restart."
                )
            );
        } else {
            let _ = writeln!(out, "   {nothing}");
        }
    }
    if let Some(agy) = &plan.agy {
        let _ = writeln!(out, "\n{}", Harness::Agy.label());
        for file in agy.files() {
            render_json_edit(file, l, &mut out);
        }
        for what in &agy.foreign {
            render_foreign(what, l, &mut out);
        }
        if !agy.found() {
            let _ = writeln!(out, "   {nothing}");
        }
    }
    let _ = writeln!(
        out,
        "\n{}",
        if plan.is_noop() {
            l.pick(
                "没有可移除的 Senate 条目。",
                "Nothing to remove: no Senate entries were found.",
            )
        } else if applied {
            l.pick(
                "完成。Senate 的钩子和 MCP 服务器已移除；新启动的会话不再加载它们。",
                "Done. Senate's hooks and MCP servers are removed; sessions started from now on do not load them.",
            )
        } else {
            l.pick(
                "什么都没写。加 --yes 重新运行以移除。",
                "Nothing was written. Re-run with --yes to remove them.",
            )
        }
    );
    out
}

// ---- status, for doctor ----------------------------------------------------

/// How a runtime's Senate entries compare with what `setup install` writes
/// for this binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessState {
    /// Exactly what `setup install` would write.
    Current,
    /// Senate's entries are there but differ: another path, an older
    /// release's flags, or some missing.
    Outdated,
    /// The runtime is here but has no Senate entries.
    Missing,
    /// A `senate` entry that does not run Senate.
    Foreign,
    /// The runtime is not on this machine.
    NotInstalled,
}

impl HarnessState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Outdated => "outdated",
            Self::Missing => "missing",
            Self::Foreign => "foreign",
            Self::NotInstalled => "not installed",
        }
    }

    fn of(current: bool, found: bool) -> Self {
        if current {
            Self::Current
        } else if !found {
            Self::Missing
        } else {
            Self::Outdated
        }
    }
}

/// One runtime's row in `doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessStatus {
    pub harness: Harness,
    /// The state, or why the files could not be read.
    pub state: Result<HarnessState, String>,
    /// The file(s) read.
    pub location: String,
}

/// Each runtime's state against what `setup install` would write for
/// `opts.exe`. Claude Code is here when its CLI is; Codex and agy when
/// `opts` names their paths.
pub fn statuses(opts: &InstallOptions) -> Vec<HarnessStatus> {
    let claude_here =
        opts.claude_bin.is_absolute() || opts.claude_bin.to_str().is_some_and(on_path);
    let claude = HarnessStatus {
        harness: Harness::Claude,
        location: opts.claude_dir.display().to_string(),
        state: match claude_here {
            false => Ok(HarnessState::NotInstalled),
            true => (|| -> anyhow::Result<HarnessState> {
                let removal = plan_claude(opts)?;
                if matches!(removal.mcp, Entry::Foreign(_)) {
                    return Ok(HarnessState::Foreign);
                }
                let install = ClaudePlan::config_plan(&opts.claude_dir, opts)?;
                Ok(HarnessState::of(!install.changed(), removal.found()))
            })()
            .map_err(|e| format!("{e:#}")),
        },
    };
    let codex = match opts.codex_config.as_deref() {
        None => HarnessStatus {
            harness: Harness::Codex,
            location: String::new(),
            state: Ok(HarnessState::NotInstalled),
        },
        Some(path) => HarnessStatus {
            harness: Harness::Codex,
            location: path.display().to_string(),
            state: (|| -> anyhow::Result<HarnessState> {
                let removal = plan_codex(path, &opts.exe)?;
                if matches!(removal.mcp, Entry::Foreign(_)) {
                    return Ok(HarnessState::Foreign);
                }
                let install = codex::plan(path, &opts.exe_str())?;
                Ok(HarnessState::of(
                    install.changes.is_empty(),
                    removal.found(),
                ))
            })()
            .map_err(|e| format!("{e:#}")),
        },
    };
    let agy = match opts.gemini_dir.as_deref() {
        None => HarnessStatus {
            harness: Harness::Agy,
            location: String::new(),
            state: Ok(HarnessState::NotInstalled),
        },
        Some(dir) => HarnessStatus {
            harness: Harness::Agy,
            location: dir.display().to_string(),
            state: (|| -> anyhow::Result<HarnessState> {
                let removal = plan_agy(dir, &opts.exe)?;
                if !removal.foreign.is_empty() {
                    return Ok(HarnessState::Foreign);
                }
                let install = agy::plan(dir, &opts.exe_str())?;
                Ok(HarnessState::of(
                    install.hooks.changes.is_empty() && install.mcp.changes.is_empty(),
                    removal.found(),
                ))
            })()
            .map_err(|e| format!("{e:#}")),
        },
    };
    vec![claude, codex, agy]
}

#[cfg(test)]
#[path = "uninstall_tests.rs"]
mod tests;
