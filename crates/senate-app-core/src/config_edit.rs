//! `senate.toml`, edited from the app's Settings: read into plain fields,
//! written back as the smallest change to the file.
//!
//! A structured save touches only the keys whose value the person changed:
//! comments, the order of the file and every table the app does not edit
//! (`[managed]` seats, `[triggers]`, `[[preside]]`, keys a newer version
//! knows) stay as they were. Either kind of save is checked the way the
//! daemon reads the file before anything is written, and is written whole
//! (a temporary file renamed over it), mode 0600: the file holds a token.
//!
//! Each document carries a `revision` of the text it was read from; a save
//! against another revision is refused, so a change made meanwhile (by the
//! daemon, the CLI or an editor) is never overwritten.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};

use senate_machine::Paths;
use senate_machine::config::{
    AgyConfig, BridgeConfig, Hosted, LaunchProfile, NodeConfig, UiConfig,
};
use senate_machine::notify::NotifyConfig;
use serde::Deserialize;

use crate::ffi::CoreError;

/// What Settings shows of `senate.toml`.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ConfigDocument {
    /// The file.
    pub path: String,
    /// Whether it exists.
    pub exists: bool,
    /// Its text, as it is.
    pub raw: String,
    /// Names the text read; a save passes it back.
    pub revision: String,
    /// The fields, when the file reads as the daemon reads it.
    pub settings: Option<ConfigSettings>,
    /// Why it does not, when it does not (the raw text is still editable).
    pub error: Option<String>,
}

/// A save's outcome.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ConfigSaved {
    pub document: ConfigDocument,
    /// The change reaches the daemon only when it starts again. Launch
    /// profiles, `[review_mode]`, `[ui]` and `[conference]` are read when
    /// used.
    pub restart_required: bool,
}

/// Every setting Settings edits, at its effective value (a default when
/// the file leaves it out). Empty text means "not set".
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ConfigSettings {
    // Connection and identity.
    pub server_url: String,
    pub token: String,
    pub person: String,
    /// `en` or `zh`.
    pub locale: String,
    pub committees: Vec<String>,
    // `[ui]`, `[notify]`.
    pub secretary_peek: bool,
    /// `left` or `right`.
    pub overlay_position: String,
    pub hide_private: bool,
    pub notify_desktop: bool,
    // Session lifecycle.
    /// `None`: no limit.
    pub hosted_session_limit: Option<u64>,
    pub pause_on_shutdown: bool,
    pub resume_on_start: bool,
    pub resume_keep_permission_skips: bool,
    pub auto_checkpoint: bool,
    // Git and context.
    pub committee_from_branch: bool,
    pub branch_prefix: String,
    pub brief_chars: u64,
    pub free_after_days: u64,
    // `[worktrees]`.
    pub worktrees_root: Option<String>,
    pub trusted_repos: Vec<String>,
    // Defaults.
    pub conference_profile: Option<String>,
    pub agent_claude: String,
    pub agent_codex: String,
    pub agent_agy: String,
    pub agent_acp: String,
    pub agent_duty: Option<String>,
    pub agy_bin: Option<String>,
    // `[review_mode]`: `plan`, `manual`, `accept_edits` or `auto`; `None`:
    // the runtime's own default (or, per runtime, `review_mode_default`).
    pub review_mode_default: Option<String>,
    pub review_mode_claude: Option<String>,
    pub review_mode_codex: Option<String>,
    pub review_mode_agy: Option<String>,
    // `[profiles.*]`, by name.
    pub profiles: Vec<ProfileSettings>,
    // `[security]`. `None`: the platform's default (on, on macOS).
    pub user_presence_auth: Option<bool>,
    pub trusted_terminals: Vec<TrustedTerminalSettings>,
    // `[local]`: this machine hosts its own Senate.
    pub local_enabled: bool,
    pub local_name: Option<String>,
    pub local_speaker: Option<String>,
    pub local_secretaries: Vec<String>,
    pub local_listen: Option<String>,
    pub local_secretary_profile: Option<String>,
    // `[node]`, read only: this machine is a compute node of the control
    // plane `node_hub`, which serves its Senate (no `[local]`, no
    // `server_url`/`token` here).
    #[uniffi(default = false)]
    pub is_node: bool,
    #[uniffi(default = None)]
    pub node_hub: Option<String>,
    /// `[remote] machine_name`: this machine's name among its control
    /// plane's machines. `None`: its host name.
    #[uniffi(default = None)]
    pub machine_name: Option<String>,
    // `[chair]`.
    /// `[chair] orchestrator`: a chair splits a multi-part task its user
    /// gives into isolated worktree senators. On by default.
    #[uniffi(default = true)]
    pub chair_orchestrator: bool,
    /// `[chair] ledger_chars`: the chair ledger's budget at a chair's
    /// session start (1200 by default); 0 turns the ledger off.
    #[uniffi(default = 1200)]
    pub chair_ledger_chars: u64,
}

/// `[profiles.<name>]`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ProfileSettings {
    pub name: String,
    /// `claude`, `codex`, `agy` or `acp`.
    pub runtime: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub speed: Option<String>,
    /// `plan`, `manual`, `accept_edits` or `auto`; `None`: the machine's
    /// `[review_mode]`. Not for ACP, which has `permission_mode`.
    pub review_mode: Option<String>,
    pub note: String,
    // ACP only.
    pub command: Vec<String>,
    pub agent: Option<String>,
    /// `ask`, `auto_edits`, `allow_all` or `read_only`.
    pub permission_mode: Option<String>,
    pub trust_senate_tools: bool,
}

/// `[[security.trusted_terminals]]`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TrustedTerminalSettings {
    pub identifier: String,
    pub team: Option<String>,
}

/// `senate.toml` of the Senate home `home`.
#[uniffi::export]
pub fn load_bridge_config(home: String) -> Result<ConfigDocument, CoreError> {
    document(&Paths::new(home).config())
}

/// Save `settings` to the Senate home `home`'s `senate.toml`, read at
/// `revision`: only the keys whose value changed are written.
#[uniffi::export]
pub fn save_bridge_config(
    home: String,
    revision: String,
    settings: ConfigSettings,
) -> Result<ConfigSaved, CoreError> {
    let path = Paths::new(home).config();
    let current = current(&path, &revision)?;
    if !current.exists {
        return Err(invalid(format!(
            "{} does not exist yet: set Senate up first, or write it as text (Advanced).",
            path.display()
        )));
    }
    let Some(before) = &current.settings else {
        return Err(invalid(format!(
            "{} cannot be read field by field: {}. Fix it as text (Advanced).",
            path.display(),
            current.error.as_deref().unwrap_or_default()
        )));
    };
    let mut doc: toml_edit::DocumentMut = current
        .raw
        .parse()
        .map_err(|e: toml_edit::TomlError| invalid(e.to_string()))?;
    apply(&mut doc, before, &settings);
    write(&path, &current.raw, &doc.to_string())
}

/// Save `raw` as the Senate home `home`'s `senate.toml`, read at
/// `revision`, if the daemon would read it.
#[uniffi::export]
pub fn save_raw_bridge_config(
    home: String,
    revision: String,
    raw: String,
) -> Result<ConfigSaved, CoreError> {
    let path = Paths::new(home).config();
    let current = current(&path, &revision)?;
    write(&path, &current.raw, &raw)
}

fn invalid(message: String) -> CoreError {
    CoreError::Invalid { message }
}

fn setup(message: String) -> CoreError {
    CoreError::Setup { message }
}

/// The document at `path`, refused unless it is still at `revision`.
fn current(path: &Path, revision: &str) -> Result<ConfigDocument, CoreError> {
    let current = document(path)?;
    if current.revision != revision {
        return Err(invalid(format!(
            "{} changed since Settings read it. Revert to see the change, then edit again.",
            path.display()
        )));
    }
    Ok(current)
}

fn document(path: &Path) -> Result<ConfigDocument, CoreError> {
    let (exists, raw) = match std::fs::read_to_string(path) {
        Ok(raw) => (true, raw),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (false, String::new()),
        Err(e) => return Err(setup(format!("reading {}: {e}", path.display()))),
    };
    let (settings, error) = if exists {
        match read(path, &raw) {
            Ok(settings) => (Some(settings), None),
            Err(e) => (None, Some(e)),
        }
    } else {
        (None, None)
    };
    Ok(ConfigDocument {
        path: path.display().to_string(),
        exists,
        revision: revision(exists, &raw),
        raw,
        settings,
        error,
    })
}

fn revision(exists: bool, raw: &str) -> String {
    if !exists {
        return "absent".into();
    }
    let mut hasher = std::hash::DefaultHasher::new();
    raw.hash(&mut hasher);
    format!("{:016x}-{}", hasher.finish(), raw.len())
}

/// The tables read on their own, outside [`BridgeConfig`].
#[derive(Deserialize)]
struct Extras {
    #[serde(default)]
    ui: UiConfig,
    #[serde(default)]
    notify: NotifyConfig,
    #[serde(default)]
    agy: AgyConfig,
    #[serde(default)]
    node: Option<NodeConfig>,
    #[serde(default)]
    remote: RemoteName,
}

/// `[remote]`'s one key Settings edits; the rest stay as written.
#[derive(Deserialize, Default)]
struct RemoteName {
    #[serde(default)]
    machine_name: Option<String>,
}

/// `raw` checked the way the daemon reads it at start (`senated
/// --machine`), and its fields.
fn read(path: &Path, raw: &str) -> Result<ConfigSettings, String> {
    let config = BridgeConfig::parse_unchecked(path, raw).map_err(|e| e.to_string())?;
    let hosted: Hosted = toml::from_str(raw).map_err(|e| e.to_string())?;
    let extras: Extras = toml::from_str(raw).map_err(|e| e.to_string())?;
    // A compute node (`senated` in node mode) has neither `[local]` nor a
    // Senate above: its control plane serves both.
    match &extras.node {
        Some(node) => node.validate(&hosted, &config)?,
        None => hosted.validate(&config)?,
    }
    if let Some(name) = &extras.remote.machine_name {
        senate_core::Name::new(name.as_str()).map_err(|e| format!("[remote] machine_name: {e}"))?;
    }
    Ok(settings(&config, &hosted, &extras))
}

/// A serde unit enum's name (`codex`, `auto_edits`).
fn word<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn path_text(path: &Path) -> String {
    path.display().to_string()
}

fn settings(config: &BridgeConfig, hosted: &Hosted, extras: &Extras) -> ConfigSettings {
    let local = hosted.local.clone();
    ConfigSettings {
        server_url: config.server_url.clone(),
        token: config.token.clone(),
        person: config.person.to_string(),
        locale: config.locale.to_string(),
        committees: config.committees.iter().map(ToString::to_string).collect(),
        secretary_peek: extras.ui.secretary_peek,
        overlay_position: word(&extras.ui.overlay_position),
        hide_private: extras.ui.hide_private,
        notify_desktop: extras.notify.desktop,
        hosted_session_limit: config.hosted_session_limit.map(|n| n as u64),
        pause_on_shutdown: config.pause_on_shutdown,
        resume_on_start: config.resume_on_start,
        resume_keep_permission_skips: config.resume_keep_permission_skips,
        auto_checkpoint: config.auto_checkpoint,
        committee_from_branch: config.committee_from_branch,
        branch_prefix: config.branch_prefix.clone(),
        brief_chars: config.brief_chars as u64,
        free_after_days: config.free_after_days,
        worktrees_root: config
            .worktrees
            .as_ref()
            .and_then(|w| w.root.as_deref())
            .map(path_text),
        trusted_repos: config
            .worktrees
            .as_ref()
            .map(|w| w.trusted_repos.iter().map(|p| path_text(p)).collect())
            .unwrap_or_default(),
        conference_profile: config.conference.profile.clone(),
        agent_claude: config.agents.claude.to_string(),
        agent_codex: config.agents.codex.to_string(),
        agent_agy: config.agents.agy.to_string(),
        agent_acp: config.agents.acp.to_string(),
        agent_duty: config.agent.duty.clone(),
        agy_bin: extras.agy.bin.as_deref().map(path_text),
        review_mode_default: config.review_mode.default.as_ref().map(word),
        review_mode_claude: config.review_mode.claude.as_ref().map(word),
        review_mode_codex: config.review_mode.codex.as_ref().map(word),
        review_mode_agy: config.review_mode.agy.as_ref().map(word),
        profiles: config
            .profiles
            .iter()
            .map(|(name, p)| profile(name, p))
            .collect(),
        user_presence_auth: config.security.user_presence_auth,
        trusted_terminals: config
            .security
            .trusted_terminals
            .iter()
            .map(|t| TrustedTerminalSettings {
                identifier: t.identifier.clone(),
                team: t.team.clone(),
            })
            .collect(),
        local_enabled: local.is_some(),
        local_name: local
            .as_ref()
            .and_then(|l| l.name.as_ref())
            .map(ToString::to_string),
        local_speaker: local
            .as_ref()
            .and_then(|l| l.speaker.as_ref())
            .map(ToString::to_string),
        local_secretaries: local
            .as_ref()
            .map(|l| l.secretaries.iter().map(ToString::to_string).collect())
            .unwrap_or_default(),
        local_listen: local.as_ref().and_then(|l| l.listen.clone()),
        local_secretary_profile: local.and_then(|l| l.secretary_profile),
        is_node: extras.node.is_some(),
        node_hub: extras.node.as_ref().map(|n| n.hub.to_string()),
        machine_name: extras.remote.machine_name.clone(),
        chair_orchestrator: config.chair.orchestrator,
        chair_ledger_chars: config.chair.ledger_chars as u64,
    }
}

fn profile(name: &str, p: &LaunchProfile) -> ProfileSettings {
    let acp = &p.model.acp;
    ProfileSettings {
        name: name.to_owned(),
        runtime: word(&p.runtime),
        model: p.model.model.clone(),
        effort: p.model.effort.clone(),
        speed: p.model.speed.clone(),
        review_mode: p.review_mode.as_ref().map(word),
        note: p.note.clone(),
        command: acp.command.clone(),
        agent: acp.agent.clone(),
        permission_mode: acp.permission_mode.as_ref().map(word),
        trust_senate_tools: acp.trust_senate_tools,
    }
}

/// A key of the file: its table path and value (`None`: left out).
type Entry = (Vec<String>, Option<toml::Value>);

fn key(path: &[&str], value: Option<toml::Value>) -> Entry {
    (path.iter().map(|s| (*s).to_owned()).collect(), value)
}

fn text(s: &str) -> Option<toml::Value> {
    Some(toml::Value::String(s.trim().to_owned()))
}

fn opt_text(s: &Option<String>) -> Option<toml::Value> {
    s.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| toml::Value::String(s.to_owned()))
}

fn flag(b: bool) -> Option<toml::Value> {
    Some(toml::Value::Boolean(b))
}

fn number(n: u64) -> Option<toml::Value> {
    Some(toml::Value::Integer(i64::try_from(n).unwrap_or(i64::MAX)))
}

fn list(items: &[String]) -> Option<toml::Value> {
    Some(toml::Value::Array(
        items
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| toml::Value::String(s.to_owned()))
            .collect(),
    ))
}

/// Every key Settings edits outside `[profiles.*]` and `[local]`.
fn entries(s: &ConfigSettings) -> Vec<Entry> {
    let terminals = s
        .trusted_terminals
        .iter()
        .filter(|t| !t.identifier.trim().is_empty())
        .map(|t| {
            let mut table = toml::Table::new();
            table.insert(
                "identifier".into(),
                toml::Value::String(t.identifier.trim().into()),
            );
            if let Some(team) = opt_text(&t.team) {
                table.insert("team".into(), team);
            }
            toml::Value::Table(table)
        })
        .collect();
    vec![
        key(&["server_url"], text(&s.server_url)),
        key(&["token"], text(&s.token)),
        key(&["person"], text(&s.person)),
        key(&["locale"], text(&s.locale)),
        key(&["committees"], list(&s.committees)),
        key(&["ui", "secretary_peek"], flag(s.secretary_peek)),
        key(&["ui", "overlay_position"], text(&s.overlay_position)),
        key(&["ui", "hide_private"], flag(s.hide_private)),
        key(&["notify", "desktop"], flag(s.notify_desktop)),
        key(
            &["hosted_session_limit"],
            s.hosted_session_limit.and_then(number),
        ),
        key(&["pause_on_shutdown"], flag(s.pause_on_shutdown)),
        key(&["resume_on_start"], flag(s.resume_on_start)),
        key(
            &["resume_keep_permission_skips"],
            flag(s.resume_keep_permission_skips),
        ),
        key(&["auto_checkpoint"], flag(s.auto_checkpoint)),
        key(&["committee_from_branch"], flag(s.committee_from_branch)),
        key(&["branch_prefix"], text(&s.branch_prefix)),
        key(&["brief_chars"], number(s.brief_chars)),
        key(&["free_after_days"], number(s.free_after_days)),
        key(&["worktrees", "root"], opt_text(&s.worktrees_root)),
        key(&["worktrees", "trusted_repos"], list(&s.trusted_repos)),
        key(&["conference", "profile"], opt_text(&s.conference_profile)),
        key(&["agents", "claude"], text(&s.agent_claude)),
        key(&["agents", "codex"], text(&s.agent_codex)),
        key(&["agents", "agy"], text(&s.agent_agy)),
        key(&["agents", "acp"], text(&s.agent_acp)),
        key(&["agent", "duty"], opt_text(&s.agent_duty)),
        key(&["agy", "bin"], opt_text(&s.agy_bin)),
        key(
            &["review_mode", "default"],
            opt_text(&s.review_mode_default),
        ),
        key(&["review_mode", "claude"], opt_text(&s.review_mode_claude)),
        key(&["review_mode", "codex"], opt_text(&s.review_mode_codex)),
        key(&["review_mode", "agy"], opt_text(&s.review_mode_agy)),
        key(
            &["security", "user_presence_auth"],
            s.user_presence_auth.and_then(flag),
        ),
        key(
            &["security", "trusted_terminals"],
            Some(toml::Value::Array(terminals)),
        ),
        key(&["remote", "machine_name"], opt_text(&s.machine_name)),
        key(&["chair", "orchestrator"], flag(s.chair_orchestrator)),
        key(&["chair", "ledger_chars"], number(s.chair_ledger_chars)),
    ]
}

/// `[local]`'s keys, when it is there.
fn local_entries(s: &ConfigSettings) -> Vec<Entry> {
    vec![
        key(&["local", "name"], opt_text(&s.local_name)),
        key(&["local", "speaker"], opt_text(&s.local_speaker)),
        key(&["local", "secretaries"], list(&s.local_secretaries)),
        key(&["local", "listen"], opt_text(&s.local_listen)),
        key(
            &["local", "secretary_profile"],
            opt_text(&s.local_secretary_profile),
        ),
    ]
}

/// A profile's keys, in the order a new table is written.
type ProfileKeys = Vec<(&'static str, toml::Value)>;

fn profile_keys(p: &ProfileSettings) -> ProfileKeys {
    let mut keys = ProfileKeys::new();
    let mut put = |k: &'static str, v: Option<toml::Value>| {
        if let Some(v) = v {
            keys.push((k, v));
        }
    };
    put("runtime", text(&p.runtime));
    put("model", opt_text(&p.model));
    put("effort", opt_text(&p.effort));
    put("speed", opt_text(&p.speed));
    if p.runtime != "acp" {
        put("review_mode", opt_text(&p.review_mode));
    }
    put("note", Some(toml::Value::String(p.note.trim().to_owned())));
    if p.runtime == "acp" {
        let command: Vec<String> = p
            .command
            .iter()
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .collect();
        if !command.is_empty() {
            put("command", list(&command));
        }
        put("agent", opt_text(&p.agent));
        put("permission_mode", opt_text(&p.permission_mode));
        if p.trust_senate_tools {
            put("trust_senate_tools", flag(true));
        }
    }
    keys
}

fn profiles(s: &ConfigSettings) -> BTreeMap<String, ProfileKeys> {
    s.profiles
        .iter()
        .map(|p| (p.name.trim().to_owned(), profile_keys(p)))
        .collect()
}

/// Write into `doc` what changed from `before` to `after`.
fn apply(doc: &mut toml_edit::DocumentMut, before: &ConfigSettings, after: &ConfigSettings) {
    for ((path, old), (_, new)) in entries(before).into_iter().zip(entries(after)) {
        if old != new {
            set(doc, &path, new.as_ref());
        }
    }

    match (before.local_enabled, after.local_enabled) {
        (true, false) => {
            doc.remove("local");
        }
        (false, true) | (true, true) => {
            if !doc.contains_key("local") {
                doc["local"] = toml_edit::Item::Table(toml_edit::Table::new());
            }
            let old = if before.local_enabled {
                local_entries(before)
            } else {
                local_entries(&empty())
            };
            for ((path, old), (_, new)) in old.into_iter().zip(local_entries(after)) {
                if old != new {
                    set(doc, &path, new.as_ref());
                }
            }
        }
        (false, false) => {}
    }

    let (old, new) = (profiles(before), profiles(after));
    for name in old.keys().filter(|name| !new.contains_key(*name)) {
        if let Some(table) = doc
            .get_mut("profiles")
            .and_then(toml_edit::Item::as_table_like_mut)
        {
            table.remove(name);
        }
    }
    for (name, keys) in &new {
        match old.get(name) {
            Some(was) if was == keys => {}
            // Edited in place: its comments and order stay.
            Some(was) => {
                let value = |keys: &ProfileKeys, k: &str| {
                    keys.iter()
                        .find(|(key, _)| *key == k)
                        .map(|(_, v)| v.clone())
                };
                let names = was.iter().chain(keys).map(|(k, _)| *k);
                let mut seen = Vec::new();
                for k in names {
                    if seen.contains(&k) {
                        continue;
                    }
                    seen.push(k);
                    let new = value(keys, k);
                    if value(was, k) != new {
                        let path = ["profiles".to_owned(), name.clone(), k.to_owned()];
                        set(doc, &path, new.as_ref());
                    }
                }
            }
            None => {
                if !doc.contains_key("profiles") {
                    let mut parent = toml_edit::Table::new();
                    parent.set_implicit(true);
                    doc["profiles"] = toml_edit::Item::Table(parent);
                }
                let mut table = toml_edit::Table::new();
                for (k, v) in keys {
                    table.insert(k, toml_edit::value(edit_value(v)));
                }
                if let Some(parent) = doc
                    .get_mut("profiles")
                    .and_then(toml_edit::Item::as_table_like_mut)
                {
                    parent.insert(name, toml_edit::Item::Table(table));
                }
            }
        }
    }
}

/// Nothing set, to compare a new `[local]` against.
fn empty() -> ConfigSettings {
    ConfigSettings {
        server_url: String::new(),
        token: String::new(),
        person: String::new(),
        locale: String::new(),
        committees: Vec::new(),
        secretary_peek: true,
        overlay_position: String::new(),
        hide_private: false,
        notify_desktop: true,
        hosted_session_limit: None,
        pause_on_shutdown: false,
        resume_on_start: true,
        resume_keep_permission_skips: false,
        auto_checkpoint: true,
        committee_from_branch: false,
        branch_prefix: String::new(),
        brief_chars: 0,
        free_after_days: 0,
        worktrees_root: None,
        trusted_repos: Vec::new(),
        conference_profile: None,
        agent_claude: String::new(),
        agent_codex: String::new(),
        agent_agy: String::new(),
        agent_acp: String::new(),
        agent_duty: None,
        agy_bin: None,
        review_mode_default: None,
        review_mode_claude: None,
        review_mode_codex: None,
        review_mode_agy: None,
        profiles: Vec::new(),
        user_presence_auth: None,
        trusted_terminals: Vec::new(),
        local_enabled: false,
        local_name: None,
        local_speaker: None,
        local_secretaries: Vec::new(),
        local_listen: None,
        local_secretary_profile: None,
        is_node: false,
        node_hub: None,
        machine_name: None,
        chair_orchestrator: true,
        chair_ledger_chars: 0,
    }
}

/// Set (or, for `None`, remove) the key at `path`, making its tables.
fn set(doc: &mut toml_edit::DocumentMut, path: &[String], value: Option<&toml::Value>) {
    let Some((last, tables)) = path.split_last() else {
        return;
    };
    let mut table: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for name in tables {
        if !table.contains_key(name) {
            if value.is_none() {
                return;
            }
            table.insert(name, toml_edit::Item::Table(toml_edit::Table::new()));
        }
        let Some(next) = table
            .get_mut(name)
            .and_then(toml_edit::Item::as_table_like_mut)
        else {
            return;
        };
        table = next;
    }
    match value {
        Some(value) => {
            match table.get_mut(last).and_then(toml_edit::Item::as_value_mut) {
                // Keep the key's own decoration (a trailing comment).
                Some(existing) => {
                    let decor = existing.decor().clone();
                    *existing = edit_value(value);
                    *existing.decor_mut() = decor;
                }
                None => {
                    table.insert(last, toml_edit::value(edit_value(value)));
                }
            }
        }
        None => {
            table.remove(last);
        }
    }
}

fn edit_value(value: &toml::Value) -> toml_edit::Value {
    match value {
        toml::Value::String(s) => s.as_str().into(),
        toml::Value::Integer(i) => (*i).into(),
        toml::Value::Float(f) => (*f).into(),
        toml::Value::Boolean(b) => (*b).into(),
        toml::Value::Datetime(d) => d.to_string().into(),
        toml::Value::Array(items) => {
            toml_edit::Value::Array(items.iter().map(edit_value).collect())
        }
        toml::Value::Table(t) => {
            let mut inline = toml_edit::InlineTable::new();
            for (k, v) in t {
                inline.insert(k, edit_value(v));
            }
            toml_edit::Value::InlineTable(inline)
        }
    }
}

/// Write `raw` at `path` if the daemon would read it, and say whether the
/// daemon has to start again to see the change from `before`.
fn write(path: &Path, before: &str, raw: &str) -> Result<ConfigSaved, CoreError> {
    read(path, raw).map_err(invalid)?;
    write_private(path, raw).map_err(|e| setup(format!("writing {}: {e}", path.display())))?;
    Ok(ConfigSaved {
        document: document(path)?,
        restart_required: restart_required(before, raw),
    })
}

/// The tables read when used: a change in them alone needs no restart.
const READ_WHEN_USED: [&str; 5] = ["profiles", "review_mode", "ui", "conference", "worktrees"];

fn restart_required(before: &str, after: &str) -> bool {
    let started = |raw: &str| {
        raw.parse::<toml::Table>().ok().map(|mut t| {
            for key in READ_WHEN_USED {
                t.remove(key);
            }
            t
        })
    };
    match (started(before), started(after)) {
        (Some(old), Some(new)) => old != new,
        _ => true,
    }
}

/// `raw` at `path` whole: a temporary file beside it, mode 0600, renamed
/// over it.
fn write_private(path: &Path, raw: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path.file_name().map_or_else(
        || "senate.toml".into(),
        |n| n.to_string_lossy().into_owned(),
    );
    let temp: PathBuf = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| {
        let mut file = options.open(&temp)?;
        #[cfg(unix)]
        {
            // An older temporary file keeps its mode through `open`.
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(raw.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = r#"# My machine.
server_url = "https://senate.example.com" # the team's
token = "secret"
person = "alice"
committees = ["refund-v2"]

# Seats the daemon runs itself.
[[acp_senators]]
name = "gemini"
committee = "refund-v2"
command = "gemini"
args = ["--acp"]

# An external agent on the Speaker's desk.
[[a2a_secretaries]]
name = "orca"
url = "https://orca.example/"
headers = { authorization = "env:ORCA_TOKEN" } # never the token itself
committees = ["refund-v2"]
allowed_committees = ["ios-*", "refund-v2"]

[[schedules]]
name = "nightly"
committee = "refund-v2"
cron = "0 3 * * *"
prompt = "Run the nightly checks."

[profiles.review]
runtime = "codex"
effort = "high"
note = "Independent diff review."
"#;

    fn home(text: Option<&str>) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        if let Some(text) = text {
            std::fs::write(dir.path().join("senate.toml"), text).unwrap();
        }
        let home = dir.path().display().to_string();
        (dir, home)
    }

    fn on_disk(home: &str) -> String {
        std::fs::read_to_string(Path::new(home).join("senate.toml")).unwrap()
    }

    #[test]
    fn loads_fields_and_text() {
        let (_dir, home) = home(Some(FILE));
        let doc = load_bridge_config(home).unwrap();
        assert!(doc.exists);
        assert_eq!(doc.raw, FILE);
        assert_eq!(doc.error, None);
        let s = doc.settings.unwrap();
        assert_eq!(s.server_url, "https://senate.example.com");
        assert_eq!(s.person, "alice");
        assert_eq!(s.locale, "en");
        assert_eq!(s.committees, ["refund-v2"]);
        assert!(s.resume_on_start && s.auto_checkpoint && s.secretary_peek && s.notify_desktop);
        assert_eq!(s.overlay_position, "left");
        assert_eq!(s.agent_claude, "claude");
        assert_eq!(s.profiles.len(), 1);
        assert_eq!(s.profiles[0].runtime, "codex");
        assert_eq!(s.profiles[0].effort.as_deref(), Some("high"));
        assert!(!s.local_enabled);
    }

    #[test]
    fn a_missing_file_and_a_broken_one_still_load() {
        let (_dir, missing) = home(None);
        let doc = load_bridge_config(missing).unwrap();
        assert!(!doc.exists && doc.settings.is_none() && doc.error.is_none());

        let (_dir, broken) = home(Some("person = \"alice\"\nbrief_chars = \"lots\"\n"));
        let doc = load_bridge_config(broken).unwrap();
        assert!(doc.settings.is_none());
        assert!(doc.error.unwrap().contains("brief_chars"));
    }

    #[test]
    fn a_structured_save_changes_only_what_changed() {
        // `[hooks]` is not a setting here: a save leaves it as written.
        let hooks = "\n[hooks]\nauto_register_unmanaged = true # every terminal session\n";
        let (_dir, home) = home(Some(&format!("{FILE}{hooks}")));
        let doc = load_bridge_config(home.clone()).unwrap();
        let mut s = doc.settings.clone().unwrap();
        s.server_url = "https://other.example.com".into();
        s.secretary_peek = false;
        s.hosted_session_limit = Some(4);
        s.trusted_repos = vec!["/src/app".into()];
        s.profiles[0].effort = Some("medium".into());
        s.profiles.push(ProfileSettings {
            name: "fast".into(),
            runtime: "claude".into(),
            model: Some("sonnet".into()),
            effort: None,
            speed: None,
            review_mode: None,
            note: "Quick fixes.".into(),
            command: vec!["ignored".into()],
            agent: None,
            permission_mode: None,
            trust_senate_tools: false,
        });
        let saved = save_bridge_config(home.clone(), doc.revision, s).unwrap();
        assert!(saved.restart_required);
        let text = on_disk(&home);
        // Comments, seats and schedules are as they were.
        assert!(text.starts_with("# My machine.\n"));
        assert!(text.contains("server_url = \"https://other.example.com\" # the team's"));
        assert!(text.contains("# Seats the daemon runs itself.\n[[acp_senators]]"));
        // An A2A secretary is not a setting: a structured save leaves its
        // table, comments and `env:` header exactly as written.
        assert!(text.contains(
            "# An external agent on the Speaker's desk.\n[[a2a_secretaries]]\nname = \"orca\"\nurl = \"https://orca.example/\"\nheaders = { authorization = \"env:ORCA_TOKEN\" } # never the token itself\ncommittees = [\"refund-v2\"]\nallowed_committees = [\"ios-*\", \"refund-v2\"]\n"
        ));
        assert!(text.contains("cron = \"0 3 * * *\""));
        assert!(text.contains(hooks));
        // Defaults nobody changed stay out of the file.
        assert!(!text.contains("resume_on_start"));
        assert!(!text.contains("brief_chars"));
        assert!(text.contains("[profiles.review]\nruntime = \"codex\"\neffort = \"medium\"\nnote"));
        assert!(text.contains(
            "[profiles.fast]\nruntime = \"claude\"\nmodel = \"sonnet\"\nnote = \"Quick fixes.\""
        ));
        assert!(!text.contains("ignored"));
        let s = saved.document.settings.unwrap();
        assert!(!s.secretary_peek);
        assert_eq!(s.hosted_session_limit, Some(4));
        assert_eq!(s.trusted_repos, ["/src/app"]);
        assert_eq!(s.profiles[1].effort.as_deref(), Some("medium"));
        assert_eq!(s.profiles[0].model.as_deref(), Some("sonnet"));
    }

    /// `[chair]` as written: a save that leaves it alone keeps it byte for
    /// byte, comments included, and the daemon reads it.
    #[test]
    fn a_structured_save_keeps_the_chair_setting() {
        let chair = "\n[chair]\nledger_chars = 800 # the chair ledger\n";
        let (_dir, home) = home(Some(&format!("{FILE}{chair}")));
        let doc = load_bridge_config(home.clone()).unwrap();
        let mut s = doc.settings.clone().unwrap();
        assert_eq!(s.chair_ledger_chars, 800);
        assert!(s.chair_orchestrator, "an absent key is its default");
        s.brief_chars = 4_000;
        save_bridge_config(home.clone(), doc.revision, s).unwrap();
        let text = on_disk(&home);
        assert!(text.contains(chair), "{text}");
        assert!(!text.contains("orchestrator"), "{text}");
        let config = BridgeConfig::load(&Path::new(&home).join("senate.toml")).unwrap();
        assert_eq!(config.chair.ledger_chars, 800);
        assert!(config.chair.orchestrator);
        assert_eq!(config.brief_chars, 4_000);
    }

    /// With no `[chair]`, Settings shows the defaults (orchestrator on,
    /// ledger 1200) and a save that does not touch them writes none.
    #[test]
    fn the_chair_defaults_load_and_stay_out_of_the_file() {
        let (_dir, home) = home(Some(FILE));
        let doc = load_bridge_config(home.clone()).unwrap();
        let mut s = doc.settings.clone().unwrap();
        assert!(s.chair_orchestrator);
        assert_eq!(
            s.chair_ledger_chars,
            senate_machine::config::DEFAULT_CHAIR_LEDGER_CHARS as u64
        );
        s.brief_chars = 4_000;
        save_bridge_config(home.clone(), doc.revision, s).unwrap();
        assert!(!on_disk(&home).contains("[chair]"), "{}", on_disk(&home));
    }

    /// Turning the orchestrator and the ledger off writes `[chair]` with
    /// just those keys, keeps the rest of the file, needs a restart, and
    /// reads back; turning them on again round-trips too.
    #[test]
    fn the_chair_settings_round_trip_off_and_on() {
        let chair = "\n# How the chair works.\n[chair]\nledger_chars = 1200 # its ledger\n";
        let (_dir, home) = home(Some(&format!("{FILE}{chair}")));
        let doc = load_bridge_config(home.clone()).unwrap();
        let mut s = doc.settings.clone().unwrap();
        s.chair_orchestrator = false;
        s.chair_ledger_chars = 0;
        let saved = save_bridge_config(home.clone(), doc.revision, s).unwrap();
        assert!(saved.restart_required);
        let text = on_disk(&home);
        assert!(text.starts_with("# My machine.\n"), "{text}");
        assert!(
            text.contains("# How the chair works.\n[chair]\nledger_chars = 0 # its ledger\n"),
            "{text}"
        );
        assert!(text.contains("orchestrator = false"), "{text}");
        let config = BridgeConfig::load(&Path::new(&home).join("senate.toml")).unwrap();
        assert!(!config.chair.orchestrator);
        assert_eq!(config.chair.ledger_chars, 0);
        let s = saved.document.settings.unwrap();
        assert!(!s.chair_orchestrator);
        assert_eq!(s.chair_ledger_chars, 0);

        // On again, with a ledger of another size.
        let mut s2 = s.clone();
        s2.chair_orchestrator = true;
        s2.chair_ledger_chars = 2_400;
        let saved = save_bridge_config(home.clone(), saved.document.revision, s2).unwrap();
        assert!(saved.restart_required);
        let text = on_disk(&home);
        assert!(
            text.contains("ledger_chars = 2400 # its ledger\n"),
            "{text}"
        );
        assert!(text.contains("orchestrator = true"), "{text}");
        let config = BridgeConfig::load(&Path::new(&home).join("senate.toml")).unwrap();
        assert!(config.chair.orchestrator);
        assert_eq!(config.chair.ledger_chars, 2_400);

        // Only the one key that changed is written: from no `[chair]`,
        // the ledger alone off adds `ledger_chars = 0`, not orchestrator.
        let (_fresh, fresh) = self::home(Some(FILE));
        let doc = load_bridge_config(fresh.clone()).unwrap();
        let mut s = doc.settings.unwrap();
        s.chair_ledger_chars = 0;
        let saved = save_bridge_config(fresh.clone(), doc.revision, s).unwrap();
        assert!(saved.restart_required);
        let text = on_disk(&fresh);
        assert!(text.contains("[chair]\nledger_chars = 0\n"), "{text}");
        assert!(!text.contains("orchestrator"), "{text}");
        let s = saved.document.settings.unwrap();
        assert!(s.chair_orchestrator);
        assert_eq!(s.chair_ledger_chars, 0);
    }

    /// `[security] unsafe_allow_mixed_app` is not a setting here: the app
    /// can neither show nor change it, and a structured save, even one
    /// that edits `[security]`, keeps it byte for byte.
    #[test]
    fn a_structured_save_keeps_unsafe_allow_mixed_app() {
        let security = "\n[security]\nunsafe_allow_mixed_app = true # developing Senate\n";
        let (_dir, home) = home(Some(&format!("{FILE}{security}")));
        let doc = load_bridge_config(home.clone()).unwrap();
        let mut s = doc.settings.clone().unwrap();
        s.brief_chars = 4_000;
        s.user_presence_auth = Some(true);
        s.trusted_terminals = vec![TrustedTerminalSettings {
            identifier: "com.vandyke.SecureCRT".into(),
            team: None,
        }];
        save_bridge_config(home.clone(), doc.revision, s).unwrap();
        let text = on_disk(&home);
        assert!(
            text.contains("unsafe_allow_mixed_app = true # developing Senate\n"),
            "{text}"
        );
        let config = BridgeConfig::load(&Path::new(&home).join("senate.toml")).unwrap();
        assert!(config.security.unsafe_allow_mixed_app);
        assert_eq!(config.security.user_presence_auth, Some(true));
        assert_eq!(config.security.trusted_terminals.len(), 1);
        assert_eq!(config.brief_chars, 4_000);

        let doc = load_bridge_config(home.clone()).unwrap();
        let mut s = doc.settings.clone().unwrap();
        s.user_presence_auth = None;
        s.trusted_terminals.clear();
        save_bridge_config(home.clone(), doc.revision, s).unwrap();
        let config = BridgeConfig::load(&Path::new(&home).join("senate.toml")).unwrap();
        assert!(config.security.unsafe_allow_mixed_app, "{}", on_disk(&home));
    }

    #[test]
    fn profiles_and_local_come_and_go() {
        let (_dir, home) = home(Some(FILE));
        let doc = load_bridge_config(home.clone()).unwrap();
        let mut s = doc.settings.unwrap();
        s.profiles.clear();
        s.local_enabled = true;
        s.local_secretaries = vec!["claude".into()];
        let saved = save_bridge_config(home.clone(), doc.revision, s).unwrap();
        let text = on_disk(&home);
        assert!(!text.contains("profiles"));
        assert!(text.contains("[local]\nsecretaries = [\"claude\"]"));

        let mut s = saved.document.settings.unwrap();
        s.local_enabled = false;
        save_bridge_config(home.clone(), saved.document.revision, s).unwrap();
        assert!(!on_disk(&home).contains("[local]"));
    }

    #[test]
    fn a_change_to_profiles_or_ui_alone_needs_no_restart() {
        let (_dir, home) = home(Some(FILE));
        let doc = load_bridge_config(home.clone()).unwrap();
        let mut s = doc.settings.unwrap();
        s.overlay_position = "right".into();
        s.hide_private = true;
        s.profiles[0].note = "Reviews.".into();
        s.trusted_repos = vec!["/src/webway".into()];
        let saved = save_bridge_config(home, doc.revision, s).unwrap();
        assert!(!saved.restart_required);
        assert!(saved.document.settings.unwrap().hide_private);
    }

    const REVIEW: &str = r#"person = "alice"
server_url = "https://senate.example.com"
token = "secret"

# How freely hosted sessions run.
[review_mode]
default = "manual" # every runtime
codex = "plan"

[profiles.review]
runtime = "claude"
# Read-only.
review_mode = "plan"
note = "Review."

[profiles.oc]
runtime = "acp"
command = ["opencode", "acp"]
permission_mode = "ask"
note = "OpenCode."
"#;

    #[test]
    fn loads_review_modes() {
        let (_dir, home) = home(Some(REVIEW));
        let doc = load_bridge_config(home).unwrap();
        assert_eq!(doc.error, None);
        let s = doc.settings.unwrap();
        assert_eq!(s.review_mode_default.as_deref(), Some("manual"));
        assert_eq!(s.review_mode_claude, None);
        assert_eq!(s.review_mode_codex.as_deref(), Some("plan"));
        assert_eq!(s.review_mode_agy, None);
        let review = s.profiles.iter().find(|p| p.name == "review").unwrap();
        assert_eq!(review.review_mode.as_deref(), Some("plan"));
        let oc = s.profiles.iter().find(|p| p.name == "oc").unwrap();
        assert_eq!(oc.review_mode, None);
    }

    #[test]
    fn review_modes_are_set_changed_and_cleared_in_place() {
        let (_dir, home) = home(Some(REVIEW));
        let doc = load_bridge_config(home.clone()).unwrap();
        let mut s = doc.settings.unwrap();
        s.review_mode_default = Some("auto".into());
        s.review_mode_claude = Some("accept_edits".into());
        s.review_mode_codex = None;
        s.review_mode_agy = Some("plan".into());
        let review = s.profiles.iter_mut().find(|p| p.name == "review").unwrap();
        review.review_mode = Some("manual".into());
        let saved = save_bridge_config(home.clone(), doc.revision, s).unwrap();
        assert!(!saved.restart_required);
        let text = on_disk(&home);
        assert!(
            text.contains(
                "# How freely hosted sessions run.\n[review_mode]\ndefault = \"auto\" # every runtime\n"
            ),
            "{text}"
        );
        assert!(text.contains("claude = \"accept_edits\""), "{text}");
        assert!(text.contains("agy = \"plan\""), "{text}");
        assert!(!text.contains("codex"), "{text}");
        assert!(
            text.contains("runtime = \"claude\"\n# Read-only.\nreview_mode = \"manual\"\nnote"),
            "{text}"
        );
        assert!(text.contains("permission_mode = \"ask\""), "{text}");
        let s = saved.document.settings.unwrap();
        assert_eq!(s.review_mode_default.as_deref(), Some("auto"));
        assert_eq!(s.review_mode_claude.as_deref(), Some("accept_edits"));
        assert_eq!(s.review_mode_codex, None);
        assert_eq!(s.review_mode_agy.as_deref(), Some("plan"));

        // Cleared, every key: the file still reads, and nothing else moved.
        let mut s = s;
        s.review_mode_default = None;
        s.review_mode_claude = Some(String::new());
        s.review_mode_agy = None;
        for p in &mut s.profiles {
            p.review_mode = None;
        }
        let saved = save_bridge_config(home.clone(), saved.document.revision, s).unwrap();
        assert!(!saved.restart_required);
        let text = on_disk(&home);
        assert!(!text.contains("default ="), "{text}");
        assert!(!text.contains("review_mode ="), "{text}");
        assert!(text.starts_with("person = \"alice\"\n"), "{text}");
        BridgeConfig::parse_unchecked(&Path::new(&home).join("senate.toml"), &text).unwrap();
        let s = saved.document.settings.unwrap();
        assert_eq!(
            (
                s.review_mode_default,
                s.review_mode_claude,
                s.review_mode_codex,
                s.review_mode_agy
            ),
            (None, None, None, None)
        );
    }

    #[test]
    fn an_acp_profile_never_gets_a_review_mode() {
        let (_dir, home) = home(Some(REVIEW));
        let doc = load_bridge_config(home.clone()).unwrap();
        let mut s = doc.settings.unwrap();
        let oc = s.profiles.iter_mut().find(|p| p.name == "oc").unwrap();
        oc.review_mode = Some("plan".into());
        s.profiles.push(ProfileSettings {
            name: "gemini".into(),
            runtime: "acp".into(),
            model: None,
            effort: None,
            speed: None,
            review_mode: Some("auto".into()),
            note: "Gemini.".into(),
            command: vec!["gemini".into(), "--acp".into()],
            agent: None,
            permission_mode: None,
            trust_senate_tools: false,
        });
        // A profile moved to ACP drops the review mode it had.
        let review = s.profiles.iter_mut().find(|p| p.name == "review").unwrap();
        review.runtime = "acp".into();
        review.command = vec!["opencode".into(), "acp".into()];
        save_bridge_config(home.clone(), doc.revision, s).unwrap();
        let text = on_disk(&home);
        assert!(!text.contains("review_mode ="), "{text}");
        assert!(text.contains("[profiles.gemini]"), "{text}");
    }

    #[test]
    fn an_unknown_review_mode_is_refused() {
        let (_dir, home) = home(Some(REVIEW));
        let doc = load_bridge_config(home.clone()).unwrap();
        let mut s = doc.settings.clone().unwrap();
        s.review_mode_default = Some("bypassPermissions".into());
        let error = save_bridge_config(home.clone(), doc.revision.clone(), s).unwrap_err();
        assert!(matches!(error, CoreError::Invalid { .. }), "{error:?}");
        assert_eq!(on_disk(&home), REVIEW);

        let mut s = doc.settings.unwrap();
        let review = s.profiles.iter_mut().find(|p| p.name == "review").unwrap();
        review.review_mode = Some("yolo".into());
        assert!(save_bridge_config(home.clone(), doc.revision, s).is_err());
        assert_eq!(on_disk(&home), REVIEW);
    }

    #[test]
    fn an_invalid_save_leaves_the_file_alone() {
        let (_dir, home) = home(Some(FILE));
        let doc = load_bridge_config(home.clone()).unwrap();
        let mut s = doc.settings.clone().unwrap();
        s.server_url = "senate.example.com".into();
        s.local_enabled = true;
        s.local_listen = Some("0.0.0.0:7979".into());
        let error = save_bridge_config(home.clone(), doc.revision.clone(), s).unwrap_err();
        assert!(matches!(error, CoreError::Invalid { .. }), "{error:?}");
        assert_eq!(on_disk(&home), FILE);

        let mut s = doc.settings.clone().unwrap();
        s.profiles[0].speed = Some("fast".into());
        s.profiles[0].runtime = "claude".into();
        assert!(save_bridge_config(home.clone(), doc.revision.clone(), s).is_err());
        assert_eq!(on_disk(&home), FILE);

        let error =
            save_raw_bridge_config(home.clone(), doc.revision, "person = [".into()).unwrap_err();
        assert!(matches!(error, CoreError::Invalid { .. }), "{error:?}");
        assert_eq!(on_disk(&home), FILE);
        // No temporary file is left behind.
        let left = std::fs::read_dir(&home).unwrap().count();
        assert_eq!(left, 1);
    }

    #[test]
    fn a_stale_revision_is_refused() {
        let (_dir, home) = home(Some(FILE));
        let doc = load_bridge_config(home.clone()).unwrap();
        let changed = format!("{FILE}\n[desk]\nunsafe_ignore_execution_auth = false\n");
        std::fs::write(Path::new(&home).join("senate.toml"), &changed).unwrap();
        let error = save_bridge_config(home.clone(), doc.revision.clone(), doc.settings.unwrap())
            .unwrap_err();
        assert!(error.to_string().contains("changed since"), "{error}");
        assert!(save_raw_bridge_config(home.clone(), doc.revision, FILE.into()).is_err());
        assert_eq!(on_disk(&home), changed);
    }

    #[test]
    fn a_raw_save_writes_the_text_as_given() {
        let (_dir, home) = home(Some(FILE));
        let doc = load_bridge_config(home.clone()).unwrap();
        let raw = format!("{FILE}\n# Later.\n[ui]\noverlay_position = \"right\"\n");
        let saved = save_raw_bridge_config(home.clone(), doc.revision, raw.clone()).unwrap();
        assert_eq!(on_disk(&home), raw);
        assert!(!saved.restart_required);
        assert_eq!(saved.document.settings.unwrap().overlay_position, "right");
    }

    #[test]
    fn a_new_file_is_written() {
        let (_dir, home) = home(None);
        let doc = load_bridge_config(home.clone()).unwrap();
        let raw = "person = \"alice\"\n\n[local]\n";
        let saved = save_raw_bridge_config(home.clone(), doc.revision, raw.into()).unwrap();
        assert!(saved.document.exists && saved.restart_required);
        assert_eq!(on_disk(&home), raw);
    }

    /// A compute node's file: `[node]`, no `[local]`, no Senate above.
    const NODE: &str = r#"person = "alice"

# Joined with `senate setup node join`.
[node]
hub = "studio" # the Mac Studio
addresses = ["studio.mesh:7443"]

[remote]
machine_name = "air"

[profiles.fast]
runtime = "claude"
model = "sonnet"
note = "Quick fixes."
"#;

    #[test]
    fn a_compute_node_loads_field_by_field() {
        let (_dir, home) = home(Some(NODE));
        let doc = load_bridge_config(home).unwrap();
        assert_eq!(doc.error, None);
        let s = doc.settings.unwrap();
        assert!(s.is_node);
        assert_eq!(s.node_hub.as_deref(), Some("studio"));
        assert_eq!(s.machine_name.as_deref(), Some("air"));
        assert!(!s.local_enabled);
        assert_eq!((s.server_url.as_str(), s.token.as_str()), ("", ""));
        assert_eq!(s.profiles[0].name, "fast");
    }

    #[test]
    fn a_compute_node_saves_sessions_profiles_and_its_name_keeping_node() {
        let (_dir, home) = home(Some(NODE));
        let doc = load_bridge_config(home.clone()).unwrap();
        let mut s = doc.settings.unwrap();
        s.resume_on_start = false;
        s.hosted_session_limit = Some(3);
        s.profiles[0].effort = Some("high".into());
        s.profiles.push(ProfileSettings {
            name: "review".into(),
            runtime: "codex".into(),
            model: None,
            effort: Some("high".into()),
            speed: None,
            review_mode: Some("plan".into()),
            note: "Reviews.".into(),
            command: Vec::new(),
            agent: None,
            permission_mode: None,
            trust_senate_tools: false,
        });
        s.machine_name = Some("laptop".into());
        let saved = save_bridge_config(home.clone(), doc.revision, s).unwrap();
        assert!(saved.restart_required);
        let text = on_disk(&home);
        assert!(
            text.contains(
                "# Joined with `senate setup node join`.\n[node]\nhub = \"studio\" # the Mac Studio\naddresses = [\"studio.mesh:7443\"]\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("[remote]\nmachine_name = \"laptop\"\n"),
            "{text}"
        );
        assert!(
            !text.contains("[local]") && !text.contains("server_url") && !text.contains("token")
        );
        assert!(text.contains("[profiles.review]"), "{text}");
        let s = saved.document.settings.unwrap();
        assert!(s.is_node && !s.resume_on_start);
        assert_eq!(s.hosted_session_limit, Some(3));
        assert_eq!(s.machine_name.as_deref(), Some("laptop"));
        assert_eq!(s.profiles.len(), 2);

        // Cleared: back to the host name, `[node]` as it was.
        let mut cleared = s;
        cleared.machine_name = Some(String::new());
        let saved = save_bridge_config(home.clone(), saved.document.revision, cleared).unwrap();
        let text = on_disk(&home);
        assert!(!text.contains("machine_name"), "{text}");
        assert!(text.contains("hub = \"studio\" # the Mac Studio"), "{text}");
        assert_eq!(saved.document.settings.unwrap().machine_name, None);
    }

    #[test]
    fn a_compute_node_refuses_a_senate_of_its_own_or_above() {
        let (_dir, home) = home(Some(NODE));
        let doc = load_bridge_config(home.clone()).unwrap();
        let mut s = doc.settings.clone().unwrap();
        s.local_enabled = true;
        let error = save_bridge_config(home.clone(), doc.revision.clone(), s).unwrap_err();
        assert!(error.to_string().contains("[local]"), "{error}");

        let mut s = doc.settings.clone().unwrap();
        s.server_url = "https://senate.example.com".into();
        s.token = "secret".into();
        let error = save_bridge_config(home.clone(), doc.revision, s).unwrap_err();
        assert!(error.to_string().contains("server_url"), "{error}");
        assert_eq!(on_disk(&home), NODE);
    }

    #[test]
    fn a_machine_name_is_set_on_a_control_plane_and_checked() {
        let (_dir, home) = home(Some(FILE));
        let doc = load_bridge_config(home.clone()).unwrap();
        let s = doc.settings.clone().unwrap();
        assert!(!s.is_node && s.node_hub.is_none() && s.machine_name.is_none());

        let mut bad = s.clone();
        bad.machine_name = Some("Mac Studio!".into());
        let error = save_bridge_config(home.clone(), doc.revision.clone(), bad).unwrap_err();
        assert!(matches!(error, CoreError::Invalid { .. }), "{error:?}");
        assert!(error.to_string().contains("machine_name"), "{error}");
        assert_eq!(on_disk(&home), FILE);

        let mut s = s;
        s.machine_name = Some(" studio ".into());
        let saved = save_bridge_config(home.clone(), doc.revision, s).unwrap();
        assert!(on_disk(&home).ends_with("[remote]\nmachine_name = \"studio\"\n"));
        assert_eq!(
            senate_machine::remote::local_machine_name(&Paths::new(home)),
            "studio"
        );
        assert_eq!(
            saved.document.settings.unwrap().machine_name.as_deref(),
            Some("studio")
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, home) = home(Some(FILE));
        let file = Path::new(&home).join("senate.toml");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let doc = load_bridge_config(home.clone()).unwrap();
        let mut s = doc.settings.unwrap();
        s.token = "another".into();
        save_bridge_config(home, doc.revision, s).unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
