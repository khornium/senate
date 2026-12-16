//! `senate.toml` (formerly `bridge.toml`): who this machine is on the Senate server.
//!
//! ```toml
//! server_url = "https://senate.example.com"
//! token = "<the person's token>"
//! person = "alice"
//! # Optional: the language of everything the bridge writes for people and
//! # agents (`zh` or `en`). Defaults to the deployment default (`en`).
//! locale = "zh"
//! # Optional: keep these committee streams open for this machine's agents
//! # even with no session bound.
//! committees = ["refund-v2"]
//! # Optional: characters of the committee brief a session start injects.
//! brief_chars = 6000
//! # Optional: how a committee's chair works. `orchestrator` (default true)
//! # has the chair break a multi-part task its user gives into isolated
//! # worktree senators; `ledger_chars` (default 1200; 0 is off) is the
//! # characters of the chair ledger (workers, unmerged branches, owed
//! # threads) a chair's session start carries.
//! # [chair]
//! # orchestrator = false
//! # ledger_chars = 0
//! # Optional: also bind a session to the committee a branch is named for,
//! # `<prefix>/<committee>/<person>`. Off by default; `branch_prefix` alone
//! # does not turn it on. When on, it is read before `.senate/committee`.
//! committee_from_branch = true
//! # Optional: the first segment of `<prefix>/<committee>/<person>` branches
//! # (the convention above, and the Speaker's work branches).
//! branch_prefix = "senate"
//! # Optional: `senate setup clean` forgets the queued items and cursors of an
//! # agent with no session and no contact for this many days.
//! free_after_days = 30
//! # Optional: at most this many Senate-hosted sessions on the machine.
//! # Absent: no limit. 0: none may start.
//! hosted_session_limit = 4
//! # Optional: on SIGTERM, pause every hosted session (ask it to checkpoint,
//! # then stop it, 90 s at most in all). Off by default: it costs each
//! # session a turn and delays the shutdown.
//! pause_on_shutdown = true
//! # Optional: on start, resume each hosted session recorded paused (by a
//! # graceful `senate session stop` or `pause_on_shutdown`), from Senate's
//! # own launch record. Each pause is tried once: one that fails is not tried
//! # again on the next start. `senate status` says why each did or did not
//! # come back. On by default; `false` opts out.
//! resume_on_start = false
//! # Optional: an auto-resume leaves the launch record's permission-skipping
//! # flags out (`--dangerously-skip-permissions`, `--yolo`, an ACP
//! # `allow_all` permission mode, ...) and reports each it dropped. `true`
//! # keeps them. Off by default.
//! resume_keep_permission_skips = true
//! # Optional: a graceful `senate session stop` asks the agent for a quick
//! # handover checkpoint first (a turn of its tokens). `false` skips the ask;
//! # the daemon's zero-token snapshot (branch, commit, last activity) is
//! # recorded either way. On by default.
//! auto_checkpoint = false
//! # Optional: max consecutive automatic continues when a hosted Claude Code
//! # session stalls on a transient mid-response API disconnect. Default 3;
//! # 0 disables automatic continuation.
//! claude_api_drop_retries = 3
//!
//! # Optional: the agent each kind of coding session speaks as. These are
//! # the defaults.
//! [agents]
//! claude = "claude"
//! codex = "codex"
//!
//! # Optional: what this machine's agents do, by default, on a committee
//! # (one line). Posted as a seat's duty when it joins a committee where it
//! # has none; a duty set on the seat wins.
//! [agent]
//! duty = "reviews the server crate"
//!
//! # Optional: the review mode hosted claude / agy / codex sessions start
//! # in (`plan`, `manual`, `accept_edits` or `auto`): for all of them, and
//! # per runtime. A `[profiles.<name>]` may set its own `review_mode`.
//! # Unset, each runtime keeps its own default. Read at every launch; only
//! # the person sets it ([`crate::review_mode`]).
//! [review_mode]
//! default = "manual"
//! codex = "plan"
//! ```
//!
//! # A machine is a person running agents
//!
//! The token names a **person**. The bridge never speaks as "the person's
//! agent" in the singular: each coding session is one senator, chosen per
//! session ([`crate::agent`]), a flat name the person runs. By default a
//! Claude Code session is `claude` and a Codex session `codex`; `[agents]`
//! renames them, and a session can pin its own name with `SENATE_AGENT` or
//! a `.senate/agent` file.
//!
//! # One Senate
//!
//! A machine serves one Senate: the one at `server_url` (a team's), or the
//! one `senated --machine` hosts for it (`[local]`, which fills in the
//! address and token itself). Senates nested under an agent
//! (`[[preside]]`) are no longer hosted: an agent's own team is a child
//! Senate.
//!
//! Unknown keys are ignored so a newer file still loads.

// A Windows PathBuf is wider than a Unix one, which takes ConfigError past
// clippy's 128 bytes there; it is returned rarely, on a config load.
#![cfg_attr(windows, allow(clippy::result_large_err))]

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use senate_core::{
    BranchNaming, CommitteeId, DEFAULT_BRANCH_PREFIX, Locale, Name, SenatePath, SenatorId,
    SenatorName, SpeakerName,
};
use serde::{Deserialize, Serialize};

pub use crate::a2a_secretary::A2aSecretary;
use crate::ipc::{HostedModel, HostedRuntime};
pub use crate::review_mode::{ReviewMode, ReviewModes};
use crate::session::Runtime;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HibernationConfig {
    pub enabled: bool,
    #[serde(deserialize_with = "idle_duration")]
    pub idle_timeout: String,
    pub wake_on_message: bool,
    pub wake_on_attach: bool,
    pub exclude: Vec<senate_core::SenatorName>,
}

fn idle_duration<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let text = String::deserialize(d)?;
    // Parsing can fail before the file's locale has been decoded.
    if !crate::cleanup::parse_duration(&text).is_ok_and(|duration| !duration.is_zero()) {
        return Err(serde::de::Error::custom(
            "idle_timeout must be a positive duration such as 6h / idle_timeout 必须为正时长，例如 6h",
        ));
    }
    Ok(text)
}

impl Default for HibernationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            idle_timeout: "6h".into(),
            wake_on_message: true,
            wake_on_attach: true,
            exclude: vec![],
        }
    }
}

impl HibernationConfig {
    fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeConfig {
    #[serde(default, skip_serializing_if = "HibernationConfig::is_default")]
    pub hibernation: HibernationConfig,
    #[serde(flatten)]
    pub managed: crate::managed::Config,
    /// `[[a2a_secretaries]]`: external A2A agents that work the Speaker's
    /// desk ([`crate::a2a_secretary`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub a2a_secretaries: Vec<A2aSecretary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktrees: Option<WorktreesConfig>,
    #[serde(default, skip_serializing_if = "ConferenceConfig::is_empty")]
    pub conference: ConferenceConfig,
    /// `[chair]`: what a committee's chair is shown of its own ledger.
    #[serde(default, skip_serializing_if = "ChairConfig::is_empty")]
    pub chair: ChairConfig,
    #[serde(flatten)]
    pub triggers: senate_core::trigger::Config,
    /// Base URL of the Senate server, e.g. `https://senate.example.com`.
    /// Empty in a file for a machine used alone: `senated --machine` fills
    /// it in for the Senate it hosts.
    #[serde(default)]
    pub server_url: String,
    /// The person's bearer token. It names the person to the server.
    #[serde(default)]
    pub token: String,
    /// The person's handle. Every agent this bridge seats is under it.
    pub person: Name,
    /// The language of everything the bridge writes for people and agents.
    #[serde(default)]
    pub locale: Locale,
    /// Committees whose streams stay open with no session bound.
    #[serde(default)]
    pub committees: Vec<CommitteeId>,
    /// Most characters of the committee brief injected at session start; 0
    /// injects none.
    #[serde(default = "default_brief_chars")]
    pub brief_chars: usize,
    /// Whether a `<prefix>/<committee>/<person>` branch name binds a
    /// session to that committee ([`crate::session`]), ahead of
    /// `.senate/committee`. Off unless set: `branch_prefix` alone does not
    /// enable it.
    #[serde(default)]
    pub committee_from_branch: bool,
    /// `senate setup clean` forgets what an agent with no session and no contact
    /// for this many days left in the daemon's state.
    #[serde(default = "default_free_after_days")]
    pub free_after_days: u64,
    /// Maximum running or starting Senate-hosted sessions. `None` (the
    /// key absent): no limit. Zero disables starting and restoring hosted
    /// sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosted_session_limit: Option<usize>,
    /// On SIGTERM (a logout, a shutdown, the service stopping), pause every
    /// running hosted session as a graceful `senate session stop --all --force` does
    /// (not `--force` on the CLI: that skips the checkpoint),
    /// within [`SHUTDOWN_PAUSE_SECS`] in all. Off unless set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pause_on_shutdown: bool,
    /// When the daemon starts, resume each hosted session recorded paused
    /// (never one stopped on purpose), from Senate's own launch record and
    /// once per pause ([`crate::ipc::AutoResume`]). On unless set `false`.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub resume_on_start: bool,
    /// `resume_on_start` keeps the launch record's permission-skipping
    /// flags. Off unless set: they are left out, and each is reported.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resume_keep_permission_skips: bool,
    /// A graceful stop (and a shutdown pause) first asks the agent to write
    /// a handover checkpoint, which costs it a turn. `false`: never ask;
    /// only the daemon's zero-token snapshot is recorded. On unless set.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub auto_checkpoint: bool,
    /// Maximum consecutive auto-continues when a hosted Claude Code session
    /// aborts mid-response on a transient API connection error. Defaults to
    /// [`DEFAULT_CLAUDE_API_DROP_RETRIES`] (`3`); `0` turns it off.
    #[serde(
        default = "default_claude_api_drop_retries",
        skip_serializing_if = "is_default_claude_api_drop_retries"
    )]
    pub claude_api_drop_retries: u32,
    /// First segment of a developer branch, `<prefix>/<committee>/<person>`.
    #[serde(default = "default_branch_prefix")]
    pub branch_prefix: String,
    /// The agent name each kind of session speaks as.
    #[serde(default)]
    pub agents: AgentNames,
    /// Defaults for every agent this machine seats.
    #[serde(default, skip_serializing_if = "AgentDefaults::is_empty")]
    pub agent: AgentDefaults,
    /// `[review_mode]`: the review mode hosted sessions start in. The
    /// daemon reads the file's own table again at each launch
    /// ([`ReviewModes::at`]); this is what it started with.
    #[serde(default, skip_serializing_if = "ReviewModes::is_empty")]
    pub review_mode: ReviewModes,
    /// Receiver-side desk preferences (for cross-committee execution auth).
    #[serde(default, skip_serializing_if = "DeskConfig::is_empty")]
    pub desk: DeskConfig,
    /// Startup-only security preferences (`[security]`, never mutable via agent IPC).
    #[serde(default, skip_serializing_if = "SecurityConfig::is_empty")]
    pub security: SecurityConfig,
    /// `[update]`: whether this machine looks for, or installs, Senate
    /// releases on its own, and whether it obeys its control plane's
    /// update request. Off unless set. What is in force is never above the
    /// policy a local person last confirmed ([`crate::update::policy`]);
    /// the daemon reads the table again each time ([`UpdateConfig::at`]).
    #[serde(default, skip_serializing_if = "UpdateConfig::is_off")]
    pub update: UpdateConfig,
    /// Which sessions the installed runtime hooks serve (`[hooks]`).
    #[serde(default, skip_serializing_if = "HooksConfig::is_empty")]
    pub hooks: HooksConfig,
    /// Named launch settings for hosted coding sessions on this machine.
    #[serde(
        default,
        deserialize_with = "deserialize_profiles",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub profiles: BTreeMap<String, LaunchProfile>,
    /// The Senate above the one this bridge serves, when the machine hosts
    /// its own Senate under a parent (`[local]` with `server_url` and
    /// `token`): `senated --machine` sets it, it is never read from the
    /// file. A qualified name is resolved here, nearest first ([own,
    /// parent]); a person's message for a seat above is posted there as
    /// them, and the desk's forward to a seat above as the child's office.
    #[serde(skip)]
    pub uplink: Option<Uplink>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WorktreesConfig {
    #[serde(default)]
    pub trusted_repos: Vec<PathBuf>,
    pub root: Option<PathBuf>,
}

impl WorktreesConfig {
    /// The `[worktrees]` table the file at `path` has now; `None` when there
    /// is no file. Only that table is read, as the launch profiles and review
    /// modes are ([`BridgeConfig::profiles_at`], [`ReviewModes::at`]): the
    /// daemon asks at each spawn, so adding a trusted repository or changing
    /// the worktree root needs no restart. A table that does not parse is an
    /// error, never the defaults.
    pub fn at(path: &Path) -> Result<Option<Self>, String> {
        #[derive(Deserialize)]
        struct File {
            #[serde(default)]
            worktrees: WorktreesConfig,
        }
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("reading {}: {e}", path.display())),
        };
        toml::from_str::<File>(&text)
            .map(|file| Some(file.worktrees))
            .map_err(|e| format!("parsing [worktrees] in {}: {e}", path.display()))
    }
}

/// Default named launch profile for conference delegates.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConferenceConfig {
    pub profile: Option<String>,
}

impl ConferenceConfig {
    fn is_empty(&self) -> bool {
        self.profile.is_none()
    }
}

/// Default of [`ChairConfig::ledger_chars`].
pub const DEFAULT_CHAIR_LEDGER_CHARS: usize = 1_200;

fn default_chair_ledger_chars() -> usize {
    DEFAULT_CHAIR_LEDGER_CHARS
}

/// `[chair]` in `senate.toml`: how a committee's chair works: as the
/// committee's orchestrator, and with its ledger ([`crate::chair_ledger`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChairConfig {
    /// Whether a chair's session start tells it to act as the committee's
    /// orchestrator: to break a multi-part engineering task its user (or
    /// the Speaker's office) gives into isolated worktree senators, verify,
    /// merge locally and clean up. On by default; `false` keeps the plain
    /// routing chair.
    #[serde(default = "default_true")]
    pub orchestrator: bool,
    /// Most characters of the chair ledger a chair's session start carries
    /// (in place of the brief's checkpoint excerpts), and whether a worker's
    /// answer to the chair carries a one-line ledger hint. Defaults to
    /// [`DEFAULT_CHAIR_LEDGER_CHARS`]; 0 turns both off: no ledger is folded
    /// and no git is run for them.
    #[serde(default = "default_chair_ledger_chars")]
    pub ledger_chars: usize,
}

impl Default for ChairConfig {
    fn default() -> Self {
        Self {
            orchestrator: true,
            ledger_chars: DEFAULT_CHAIR_LEDGER_CHARS,
        }
    }
}

impl ChairConfig {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Load conference preferences without requiring connection settings.
pub fn load_conference_config(path: &Path) -> ConferenceConfig {
    #[derive(Deserialize)]
    struct Config {
        #[serde(default)]
        conference: ConferenceConfig,
    }

    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str::<Config>(&text).ok())
        .map(|config| config.conference)
        .unwrap_or_default()
}

/// Where the watch messaging overlay docks along the bottom edge.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverlayPosition {
    #[default]
    Left,
    Right,
}

/// Local interface preferences from `[ui]` in `senate.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Show the secretary peek in the watch interface. On unless
    /// `secretary_peek = false`.
    pub secretary_peek: bool,
    /// Where the messaging overlay docks (`left` or `right`).
    pub overlay_position: OverlayPosition,
    /// Hide private committees from the sidebar in both `senate watch` (TUI)
    /// and `Senate.app` (GUI). Off unless `hide_private = true`.
    pub hide_private: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            secretary_peek: true,
            overlay_position: OverlayPosition::default(),
            hide_private: false,
        }
    }
}

/// Read UI preferences independently of the daemon's connection settings.
pub fn load_ui_config(path: &Path) -> UiConfig {
    #[derive(Deserialize, Default)]
    struct Config {
        #[serde(default)]
        ui: UiConfig,
    }

    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str::<Config>(&text).ok())
        .unwrap_or_default()
        .ui
}

/// Whether private committees should be hidden in local UI surfaces, from
/// `[ui] hide_private` in `senate.toml` or `SENATE_HIDE_PRIVATE=1|true`.
pub fn hide_private_enabled(path: &Path) -> bool {
    load_ui_config(path).hide_private
        || std::env::var("SENATE_HIDE_PRIVATE")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// `[desk]` in `senate.toml`: receiver-side execution authorization preferences.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeskConfig {
    /// Explicit opt-in receiver bypass for cross-committee execution authorization.
    /// When `None`, defaults to `false` if `user_presence_auth` is enabled, or
    /// `true` if `user_presence_auth` is `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsafe_ignore_execution_auth: Option<bool>,
}

impl DeskConfig {
    pub fn is_empty(&self) -> bool {
        self.unsafe_ignore_execution_auth.is_none()
    }

    /// Persist `[desk].unsafe_ignore_execution_auth` into `path` while preserving formatting.
    pub fn set_unsafe_ignore_execution_auth(path: &Path, enabled: bool) -> Result<(), String> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("reading {}: {e}", path.display())),
        };
        let mut doc: toml_edit::DocumentMut = text
            .parse()
            .map_err(|e: toml_edit::TomlError| format!("parsing {}: {e}", path.display()))?;
        if !doc.contains_table("desk") {
            doc["desk"] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        doc["desk"]["unsafe_ignore_execution_auth"] = toml_edit::value(enabled);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("creating {}: {e}", parent.display()))?;
        }
        std::fs::write(path, doc.to_string())
            .map_err(|e| format!("writing {}: {e}", path.display()))
    }
}

/// `[hooks]` in `senate.toml`: which sessions the installed `claude` /
/// `codex` / `agy` hooks serve.
///
/// Opt-in global hooks fire in bare terminals too. Senate serves hosted sessions and those
/// that asked to join (`mcp__senate__join`); a hook from any other session
/// is answered with nothing and records nothing.
///
/// ```toml
/// [hooks]
/// auto_register_unmanaged = true   # default: false
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HooksConfig {
    /// Register every session whose hook reaches the daemon, hosted or not,
    /// and bind it by its worktree's `.senate/committee`. Off unless set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_register_unmanaged: bool,
}

impl HooksConfig {
    pub fn is_empty(&self) -> bool {
        !self.auto_register_unmanaged
    }
}

/// An extra macOS terminal application allowed under `[security].trusted_terminals`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedTerminal {
    /// macOS code-signing bundle identifier (e.g. `"com.vandyke.SecureCRT"`).
    pub identifier: String,
    /// Optional Apple Developer Team ID (`subject.OU`). When set, the app must
    /// satisfy a Developer ID code signature for both `identifier` and `team`.
    /// When omitted, any app with the matching signing `identifier` is accepted
    /// (for ad-hoc or unsigned terminals such as Alacritty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
}

/// `[update] mode`: how far this machine goes on its own with a new
/// Senate release. Ordered `Off < Notify < Auto`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum UpdateMode {
    /// Never: no network request and no timer.
    #[default]
    Off,
    /// Look for a release once a day and say so; download nothing.
    Notify,
    /// Look, wait out the soak window, verify, install, and restart when
    /// idle. Official Developer ID signed macOS installs only.
    Auto,
}

impl UpdateMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Notify => "notify",
            Self::Auto => "auto",
        }
    }
}

impl fmt::Display for UpdateMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `[update]` in `senate.toml`. Absent, or empty: `mode = "off"`,
/// `remote = false`. There is deliberately no source, mirror, version or
/// force key: an unattended or remote update only ever reads Senate's own
/// releases.
///
/// ```toml
/// [update]
/// mode = "off"     # off | notify | auto
/// remote = false   # obey this machine's paired control plane's update request
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateConfig {
    #[serde(default)]
    pub mode: UpdateMode,
    #[serde(default)]
    pub remote: bool,
}

impl UpdateConfig {
    /// `off`, no remote: the default, and what is in force when nothing
    /// was ever confirmed.
    pub const OFF: Self = Self {
        mode: UpdateMode::Off,
        remote: false,
    };

    pub fn is_off(&self) -> bool {
        *self == Self::OFF
    }

    /// Each setting at the lower of the two: what `self` allows that
    /// `other` allows too.
    pub fn meet(self, other: Self) -> Self {
        Self {
            mode: self.mode.min(other.mode),
            remote: self.remote && other.remote,
        }
    }

    /// Whether `self` allows anything `other` does not.
    pub fn exceeds(self, other: Self) -> bool {
        self.mode > other.mode || (self.remote && !other.remote)
    }

    /// The `[update]` table the file at `path` has now: [`Self::OFF`] when
    /// there is no file or no table. Only that table is read, so a person
    /// lowering the policy needs no restart. A table that does not parse
    /// is an error, never a default that allows more.
    pub fn at(path: &Path) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct File {
            #[serde(default)]
            update: Option<toml::Value>,
        }
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::OFF),
            Err(error) => return Err(format!("reading {}: {error}", path.display())),
        };
        let file: File =
            toml::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
        match file.update {
            None => Ok(Self::OFF),
            Some(table) => table
                .try_into()
                .map_err(|error| format!("{} [update]: {error}", path.display())),
        }
    }
}

/// `[security]` in `senate.toml`: startup-only user-presence authentication
/// settings (never mutable via agent IPC).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityConfig {
    /// Whether interactive user-presence authentication (Touch ID, signed app
    /// confirmation, and SSH write refusal) is required for Speaker-level and
    /// operator writes.
    ///
    /// Absent (`None`): defaults to `true` on macOS, and `false` on Linux and
    /// Windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_presence_auth: Option<bool>,
    /// Additional macOS terminal applications trusted as operator shell origins
    /// alongside the built-in signed terminals.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_terminals: Vec<TrustedTerminal>,
    /// UNSAFE, macOS, for developing Senate: let official (Developer ID)
    /// and `self-built` binaries talk to each other, so a locally built
    /// `senated` or `senate` can be tried with the installed `Senate.app`
    /// (or the reverse). Senate code is then recognized by its signing
    /// identifier alone (`ai.elata.senate.macos` or legacy `dev.senate.app`
    /// for the app, `dev.senate.daemon` for the daemon), signed by anyone,
    /// with no CDHash pin. The other checks stay: same user, never a
    /// process inside a hosted session, Touch ID, the SSH refusals and the
    /// person-only guards. Read once when each process starts; never
    /// changed over agent IPC. Off unless set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsafe_allow_mixed_app: bool,
}

impl SecurityConfig {
    pub fn is_empty(&self) -> bool {
        self.user_presence_auth.is_none()
            && self.trusted_terminals.is_empty()
            && !self.unsafe_allow_mixed_app
    }

    /// Effective `user_presence_auth` setting on the current OS (`true` on
    /// macOS, `false` on Linux and Windows when unset).
    pub fn user_presence_auth_enabled(&self) -> bool {
        self.user_presence_auth_for(cfg!(target_os = "macos"))
    }

    /// Effective `user_presence_auth` setting given an explicit platform default.
    pub fn user_presence_auth_for(&self, platform_default: bool) -> bool {
        self.user_presence_auth.unwrap_or(platform_default)
    }
}

/// A profile to copy into the configuration file, shown where none is
/// configured (`senate profiles`, the `launch_profiles` tool).
pub const PROFILE_EXAMPLE: &str = "[profiles.review]\nruntime = \"codex\"\neffort = \"high\"\nnote = \"Independent diff review.\"";

/// A machine-local launch profile. Model names are resolved by the runtime
/// at launch, when its model catalog is available.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchProfile {
    pub runtime: HostedRuntime,
    #[serde(flatten)]
    pub model: HostedModel,
    /// The review mode sessions started from this profile run in, over
    /// `[review_mode]`'s defaults. Not for ACP, which has `permission_mode`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_mode: Option<ReviewMode>,
    pub note: String,
}

fn deserialize_profiles<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, LaunchProfile>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    BTreeMap::<String, toml::Value>::deserialize(deserializer)?
        .into_iter()
        .map(|(name, value)| {
            let profile_error = |error: &dyn fmt::Display| {
                serde::de::Error::custom(format!("[profiles.{name}]: {error}"))
            };
            let mut profile: LaunchProfile =
                value.try_into().map_err(|error| profile_error(&error))?;
            profile.model = HostedModel::new(
                profile.model.model,
                profile.model.effort,
                profile.model.speed,
            )
            .with_acp(profile.model.acp);
            profile
                .model
                .check(profile.runtime)
                .map_err(|error| profile_error(&error))?;
            if profile.runtime == HostedRuntime::Acp && profile.review_mode.is_some() {
                return Err(profile_error(
                    &"acp takes no review_mode; set its permission_mode instead",
                ));
            }
            Ok((name, profile))
        })
        .collect()
}

/// The most `pause_on_shutdown` spends pausing, all sessions together;
/// the service managers give the daemon 120 s to exit.
pub const SHUTDOWN_PAUSE_SECS: u64 = 90;

/// `[agent]`: defaults for every agent this machine seats.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDefaults {
    /// Team label for repository-derived seat duties. Grants no access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    /// Enable repository analysis for a custom Commons server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_analysis: Option<bool>,
    /// Exact directory name to duty text, supplied by the local profile.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub workspace_duties: std::collections::BTreeMap<String, String>,
    /// The seat's duty ([`senate_core::duty`]) the bridge posts when an
    /// agent joins a committee where its seat has none. A duty set on the
    /// seat (by the agent, its person or the chair) wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duty: Option<String>,
}

impl AgentDefaults {
    pub fn is_empty(&self) -> bool {
        self.duty.is_none()
            && self.team.is_none()
            && self.workspace_analysis.is_none()
            && self.workspace_duties.is_empty()
    }

    /// The default duty, normalized; `None` when unset or blank.
    pub fn duty(&self) -> Option<String> {
        self.duty
            .as_deref()
            .map(senate_core::duty::normalize)
            .filter(|d| !d.is_empty())
    }
}

/// The Senate above, as the machine reaches it: its address and the
/// person's token there.
#[derive(Clone, PartialEq, Eq)]
pub struct Uplink {
    pub url: String,
    pub token: String,
}

impl fmt::Debug for Uplink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Uplink")
            .field("url", &self.url)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// `[agents]`: the agent a session of each harness speaks as, unless the
/// session pins another ([`crate::agent`]): one flat senator name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentNames {
    #[serde(default = "default_claude")]
    pub claude: SenatorName,
    #[serde(default = "default_codex")]
    pub codex: SenatorName,
    #[serde(default = "default_agy")]
    pub agy: SenatorName,
    #[serde(default = "default_acp")]
    pub acp: SenatorName,
}

fn default_claude() -> SenatorName {
    Runtime::Claude
        .as_str()
        .parse()
        .unwrap_or_else(|_| unreachable!("a valid name"))
}

fn default_codex() -> SenatorName {
    Runtime::Codex
        .as_str()
        .parse()
        .unwrap_or_else(|_| unreachable!("a valid name"))
}

fn default_agy() -> SenatorName {
    "agy"
        .parse()
        .unwrap_or_else(|_| unreachable!("a valid name"))
}

fn default_acp() -> SenatorName {
    "acp"
        .parse()
        .unwrap_or_else(|_| unreachable!("a valid name"))
}

impl Default for AgentNames {
    fn default() -> Self {
        Self {
            claude: default_claude(),
            codex: default_codex(),
            agy: default_agy(),
            acp: default_acp(),
        }
    }
}

impl AgentNames {
    /// The agent for a session of `runtime`.
    pub fn for_runtime(&self, runtime: Runtime) -> &SenatorName {
        match runtime {
            Runtime::Claude => &self.claude,
            Runtime::Codex => &self.codex,
            Runtime::Agy => &self.agy,
            Runtime::Acp => &self.acp,
        }
    }
}

/// Default of [`BridgeConfig::brief_chars`].
pub const DEFAULT_BRIEF_CHARS: usize = 6_000;

fn default_brief_chars() -> usize {
    DEFAULT_BRIEF_CHARS
}

/// Default of [`BridgeConfig::claude_api_drop_retries`].
pub const DEFAULT_CLAUDE_API_DROP_RETRIES: u32 = 3;

fn default_claude_api_drop_retries() -> u32 {
    DEFAULT_CLAUDE_API_DROP_RETRIES
}

fn is_default_claude_api_drop_retries(value: &u32) -> bool {
    *value == DEFAULT_CLAUDE_API_DROP_RETRIES
}

fn default_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

fn default_free_after_days() -> u64 {
    crate::binding::DEFAULT_FREE_AFTER_DAYS
}

fn default_branch_prefix() -> String {
    DEFAULT_BRANCH_PREFIX.to_string()
}

impl fmt::Debug for BridgeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeConfig")
            .field("server_url", &self.server_url)
            .field("token", &"<redacted>")
            .field("person", &self.person)
            .field("locale", &self.locale)
            .field("committees", &self.committees)
            .field("brief_chars", &self.brief_chars)
            .field("chair", &self.chair)
            .field("committee_from_branch", &self.committee_from_branch)
            .field("free_after_days", &self.free_after_days)
            .field("hibernation", &self.hibernation)
            .field("hosted_session_limit", &self.hosted_session_limit)
            .field("pause_on_shutdown", &self.pause_on_shutdown)
            .field("resume_on_start", &self.resume_on_start)
            .field(
                "resume_keep_permission_skips",
                &self.resume_keep_permission_skips,
            )
            .field("auto_checkpoint", &self.auto_checkpoint)
            .field("claude_api_drop_retries", &self.claude_api_drop_retries)
            .field("branch_prefix", &self.branch_prefix)
            .field("agents", &self.agents)
            .field("agent", &self.agent)
            .field("review_mode", &self.review_mode)
            .field("desk", &self.desk)
            .field("security", &self.security)
            .field("update", &self.update)
            .field("hooks", &self.hooks)
            .field("profiles", &self.profiles)
            .field("uplink", &self.uplink)
            .finish()
    }
}

/// What `senated --machine` hosts on this machine, read from the same
/// `senate.toml`: the machine's one Senate (`[local]`).
///
/// ```toml
/// [local]                         # alone, or under the Senate at server_url
/// name = "alice-desk"             # default: <person>-desk
/// speaker = "senator::alice"      # default: the person (see Hosted::office_config)
/// secretaries = ["claude"]        # who works the Speaker's desk, in order
/// listen = "127.0.0.1:7979"
/// ```
///
/// With `server_url` and `token` too, the machine is **under a parent**:
/// it hosts its Senate and registers it with the Senate at `server_url` as
/// a child, its Speaker the person (`/<parent>::senator::<person>`).
///
/// `[[preside]]` (a Senate nested under an agent) is still read, only so
/// the machine can say once that such Senates are no longer hosted and
/// where their logs stay.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Hosted {
    #[serde(default)]
    pub local: Option<LocalSenate>,
    #[serde(default)]
    pub preside: Vec<PresideSenate>,
}

/// `[local]`: this machine's Senate.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct LocalSenate {
    /// The Senate's name. Absent: [`default_desk_name`] of the person.
    #[serde(default)]
    pub name: Option<Name>,
    /// The Speaker, a senator id: `senator::<name>` (a senator of this
    /// Senate: a root's), or `/<parent>::senator::<name>` (the parent's: a
    /// child's). A bare name is read for compatibility
    /// ([`Hosted::office_config`]). Absent: the person.
    #[serde(default)]
    pub speaker: Option<SpeakerName>,
    /// The Speaker's secretaries, in order: agents of this Senate (or the
    /// built-in session, by its name) who work the Speaker's desk; the
    /// first present acts.
    #[serde(default)]
    pub secretaries: Vec<SenatorName>,
    /// A loopback address to serve it on. Default: a free port, kept for
    /// the next start.
    #[serde(default)]
    pub listen: Option<String>,
    /// The launch profile ([`BridgeConfig::profiles`]) the default
    /// secretary starts with. Absent: the first runtime configured on this
    /// machine (`[companion] claude_bin`, `[codex] bin`, `[agy] bin`), else
    /// Claude Code, each with its own default model.
    #[serde(default)]
    pub secretary_profile: Option<String>,
}

/// `[node]`: this machine is a compute node of a control plane, the paired
/// machine (`senate setup node join`) it names. `senated --machine` then
/// runs in node mode: no Senate of its own (`[local]`) and no Senate above
/// (`server_url`, `token`), since the control plane serves both; the
/// machine's daemon reaches the control plane's Senate through it, and the
/// control plane reaches the machine's sessions.
///
/// ```toml
/// [node]
/// hub = "studio"
/// addresses = ["studio.mesh:7443", "10.144.0.2:7443"]
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    /// The control plane: a machine paired here (`~/.senate/remote/machines/<hub>.json`).
    pub hub: Name,
    /// Other `host:port` addresses it answers at, tried in order when its
    /// paired address does not connect (a mesh or VPN address for when this
    /// machine is away from the local network).
    #[serde(default)]
    pub addresses: Vec<String>,
}

impl NodeConfig {
    /// `[node]` of the file at `path`, if it has one.
    pub fn load(path: &Path) -> Result<Option<Self>, ConfigError> {
        #[derive(Deserialize)]
        struct File {
            #[serde(default)]
            node: Option<NodeConfig>,
        }
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(ConfigError::Read {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let file: File = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(file.node)
    }

    /// What node mode refuses: a Senate of the machine's own or one above
    /// it, either of which would make two places decide for one person.
    pub fn validate(&self, hosted: &Hosted, config: &BridgeConfig) -> Result<(), String> {
        if hosted.local.is_some() {
            return Err(format!(
                "[node] hub = \"{}\" and [local] are both set: a compute node serves its control plane's Senate, not one of its own. Remove [local] (or [node]) from senate.toml.",
                self.hub
            ));
        }
        if !config.server_url.is_empty() || !config.token.is_empty() {
            return Err(format!(
                "[node] hub = \"{}\" and server_url/token are both set: a compute node reaches the Senate through its control plane. Remove server_url and token (or [node]) from senate.toml.",
                self.hub
            ));
        }
        for address in &self.addresses {
            let fits = address
                .rsplit_once(':')
                .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok());
            if !fits {
                return Err(format!("[node] addresses: {address:?} is not host:port"));
            }
        }
        Ok(())
    }
}

/// senate.toml's text `text` with `[node]` set to `node` (for `senate setup
/// node join`), and `[remote] machine_name` to `machine` when given. A
/// `[local]` Senate is refused unless `replace_local` (then it is removed),
/// and a Senate above (`server_url`, `token`) always is: a compute node has
/// neither.
pub fn join_node(
    text: &str,
    node: &NodeConfig,
    machine: Option<&Name>,
    replace_local: bool,
) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| format!("senate.toml does not read: {e}"))?;
    if doc.get("local").is_some() {
        if !replace_local {
            return Err("senate.toml has a [local] Senate: a compute node serves its control plane's Senate instead. Pass --replace-local to remove [local] (its log stays on disk under senates/top/), or keep this machine as it is.".into());
        }
        doc.remove("local");
    }
    let set = |key: &str| {
        doc.get(key)
            .and_then(|item| item.as_str())
            .is_some_and(|value| !value.is_empty())
    };
    if set("server_url") || set("token") {
        return Err("senate.toml connects to a Senate above (server_url, token): a compute node reaches the Senate through its control plane. Remove server_url and token first.".into());
    }
    if doc.get("person").is_none() {
        return Err("senate.toml names no person: add `person = \"<your handle>\"` (the same as on the control plane) first".into());
    }
    let mut table = toml_edit::Table::new();
    table.insert("hub", toml_edit::value(node.hub.as_str()));
    if !node.addresses.is_empty() {
        let mut addresses = toml_edit::Array::new();
        for address in &node.addresses {
            addresses.push(address.as_str());
        }
        table.insert("addresses", toml_edit::value(addresses));
    }
    doc.insert("node", toml_edit::Item::Table(table));
    if let Some(machine) = machine {
        let remote = doc
            .entry("remote")
            .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
        let Some(remote) = remote.as_table_like_mut() else {
            return Err("senate.toml's remote is not a table".into());
        };
        remote.insert("machine_name", toml_edit::value(machine.as_str()));
    }
    Ok(doc.to_string())
}

/// `[[preside]]`, as an older file wrote it: a Senate one level down,
/// presided over by `agent`. No longer hosted.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PresideSenate {
    /// The presiding agent, as written (a name or a path).
    pub agent: String,
    #[serde(default)]
    pub listen: Option<String>,
}

/// The name of a Senate hosted on a person's machine when `[local]` gives
/// none: the person's handle followed by `-desk` (`alice-desk`). Not the
/// bare handle: the Senate's name must not be taken for a person's handle
/// in the Senate above. A handle too long for the suffix is cut to fit.
pub fn default_desk_name(person: &Name) -> Name {
    const SUFFIX: &str = "-desk";
    let mut stem = person.as_str().to_owned();
    stem.truncate(63 - SUFFIX.len());
    let stem = stem.trim_end_matches('-');
    Name::new(format!("{stem}{SUFFIX}"))
        .unwrap_or_else(|_| Name::new("desk").unwrap_or_else(|_| unreachable!("a valid name")))
}

impl Hosted {
    /// `[local]` and `[[preside]]` of the file at `path`; none when it has
    /// neither.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let hosted: Self = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(hosted)
    }

    /// The rules: a Senate is served (`[local]`, or the one at
    /// `server_url`); with both, the Senate at `server_url` is the parent
    /// of the machine's own, and its address and token are complete; a
    /// Speaker named in a Senate above needs one; the machine's Senate
    /// listens on loopback; its name is not an address keyword.
    pub fn validate(&self, config: &BridgeConfig) -> Result<(), String> {
        match (&self.local, config.server_url.is_empty()) {
            (Some(_), false) => config
                .validate()
                .map_err(|e| format!("the Senate above (server_url, token): {e}"))?,
            (None, true) => {
                return Err("set server_url and token (the Senate above), or [local]".into());
            }
            _ => {}
        }
        if let Some(local) = &self.local {
            if let Some(speaker) = &local.speaker
                && speaker.id.senate().is_some()
                && config.server_url.is_empty()
            {
                return Err(OfficeError::AboveWithoutParent {
                    written: speaker.to_string(),
                }
                .text(config.locale));
            }
            if let Some(listen) = &local.listen {
                check_loopback(listen)?;
            }
            senate_core::check_not_keyword(self.name(&config.person).as_str(), "a Senate")
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// The name of the Senate this machine hosts.
    pub fn name(&self, person: &Name) -> Name {
        self.local
            .as_ref()
            .and_then(|l| l.name.clone())
            .unwrap_or_else(|| default_desk_name(person))
    }

    /// Whether this machine hosts a Senate.
    pub fn is_empty(&self) -> bool {
        self.local.is_none()
    }

    /// Whether the machine's Senate sits under the Senate at `server_url`.
    pub fn under_a_parent(&self, config: &BridgeConfig) -> bool {
        self.local.is_some() && !config.server_url.is_empty()
    }

    /// The machine's office: its Speaker (a senator id), the Speaker's
    /// secretaries in order, and a note to show once when the file was
    /// read for compatibility. `parent` is the path of the Senate above,
    /// when the machine is under one and it answered.
    ///
    /// - absent: the person (`senator::<person>`; under a parent
    ///   `/<parent>::senator::<person>`);
    /// - `senator::<name>`: a senator of this Senate, for a root (the
    ///   person, an agent of it, or the built-in session). Under a parent,
    ///   `senator::<person>` is read as the parent's (noted); any other is
    ///   refused: a child's Speaker is a senator of its parent;
    /// - `/<path>::senator::<name>`: the parent's senator; `path` must be
    ///   the parent's;
    /// - a bare name, read for compatibility and noted: the person's own
    ///   handle is the person; any other (`speaker = "claude"`, as older
    ///   homes say) makes the person the Speaker and that agent the first
    ///   secretary. Never refused.
    pub fn office_config(
        &self,
        person: &Name,
        parent: Option<&SenatePath>,
    ) -> Result<(SpeakerName, Vec<SenatorName>, Option<OfficeNote>), Box<OfficeError>> {
        let local = self.local.clone().unwrap_or_default();
        let me = SenatorName::new(person.clone())
            .unwrap_or_else(|_| unreachable!("a person's handle is a senator name"));
        let own = |name: SenatorName| match parent {
            Some(parent) => SenatorId::of(parent.clone(), name),
            None => SenatorId::here(name),
        };
        let mut secretaries = Vec::new();
        let (speaker, note) = match local.speaker {
            None => (own(me.clone()), None),
            Some(written) if written.bare => {
                let name = written.id.name().clone();
                let speaker = own(me.clone());
                if name == me {
                    let note = OfficeNote::BareName {
                        written: name,
                        read_as: speaker.clone(),
                    };
                    (speaker, Some(note))
                } else {
                    secretaries.push(name.clone());
                    let note = OfficeNote::AgentWasSpeaker {
                        agent: name,
                        speaker: speaker.clone(),
                    };
                    (speaker, Some(note))
                }
            }
            Some(written) => match (written.id.senate(), parent) {
                (None, None) | (Some(_), None) => (written.id, None),
                (None, Some(_)) if written.id.name() == &me => {
                    let speaker = own(me.clone());
                    let note = OfficeNote::SpeakerIsAbove {
                        written: written.id,
                        read_as: speaker.clone(),
                    };
                    (speaker, Some(note))
                }
                (None, Some(parent)) => {
                    return Err(Box::new(OfficeError::NotAbove {
                        written: written.id,
                        person: own(me),
                        parent: parent.clone().absolute(),
                    }));
                }
                (Some(theirs), Some(parent)) => {
                    if theirs.clone().absolute() != parent.clone().absolute() {
                        return Err(Box::new(OfficeError::OtherParent {
                            written: written.id,
                            parent: parent.clone().absolute(),
                        }));
                    }
                    (written.id, None)
                }
            },
        };
        for secretary in local.secretaries {
            if !secretaries.contains(&secretary) {
                secretaries.push(secretary);
            }
        }
        Ok((SpeakerName::id(speaker), secretaries, note))
    }
}

/// A parent's agent named as the Speaker of the machine's Senate: refused
/// at start, before anything is registered. `agents_above` are the agents
/// the person runs in the Senate above (its `/v1/me`), when it answered;
/// `own_agents` the names this machine's sessions speak as. A Speaker that
/// is the person, or a senator of this Senate, is never refused here.
pub fn check_speaker_above(
    speaker: &SenatorId,
    person: &Name,
    agents_above: &[SenatorName],
    own_agents: &[SenatorName],
) -> Result<(), Box<OfficeError>> {
    if speaker.senate().is_none() || speaker.name().name() == person {
        return Ok(());
    }
    if agents_above.contains(speaker.name()) || own_agents.contains(speaker.name()) {
        return Err(Box::new(OfficeError::ParentAgent {
            speaker: speaker.clone(),
        }));
    }
    Ok(())
}

/// What the machine says once when `[local] speaker` was read for
/// compatibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfficeNote {
    /// A bare name that is the person's handle.
    BareName {
        written: SenatorName,
        read_as: SenatorId,
    },
    /// A bare name of an agent (`speaker = "claude"`): the person is the
    /// Speaker, the agent the first secretary.
    AgentWasSpeaker {
        agent: SenatorName,
        speaker: SenatorId,
    },
    /// `senator::<person>` under a parent: the parent's senator.
    SpeakerIsAbove {
        written: SenatorId,
        read_as: SenatorId,
    },
}

impl OfficeNote {
    /// The note in `locale`.
    pub fn text(&self, locale: Locale) -> String {
        match (self, locale) {
            (Self::BareName { written, read_as }, Locale::Zh) => format!(
                "senate.toml 的 [local] speaker = \"{written}\" 是一个裸名字：按 senator id {} 读取。\
                 写成 speaker = \"{read_as}\"，这条提示就不再出现。",
                read_as.in_text()
            ),
            (Self::BareName { written, read_as }, Locale::En) => format!(
                "senate.toml: [local] speaker = \"{written}\" is a bare name, read as the senator id {}. \
                 Write speaker = \"{read_as}\" and this note stops.",
                read_as.in_text()
            ),
            (Self::AgentWasSpeaker { agent, speaker }, Locale::Zh) => format!(
                "senate.toml 的 [local] speaker = \"{agent}\" 把一个 agent 写成了这个 Senate 的 Speaker。\
                 现在 Speaker 是你 {}，{} 作为你的 secretary 处理 Speaker 的 desk（secretaries = [\"{agent}\"]）。\
                 写成 speaker = \"{speaker}\" 和 secretaries = [\"{agent}\"]，这条提示就不再出现；\
                 要让 agent 继续做这个 Senate 的 Speaker，写 speaker = \"senator::{agent}\"。",
                speaker.in_text(),
                senate_core::Address::senator(agent).in_text()
            ),
            (Self::AgentWasSpeaker { agent, speaker }, Locale::En) => format!(
                "senate.toml: [local] speaker = \"{agent}\" named an agent this Senate's Speaker. \
                 The Speaker is now you, {}; {} works your desk as your secretary \
                 (secretaries = [\"{agent}\"]). Write speaker = \"{speaker}\" and \
                 secretaries = [\"{agent}\"] and this note stops; to keep the agent as this \
                 Senate's Speaker, write speaker = \"senator::{agent}\".",
                speaker.in_text(),
                senate_core::Address::senator(agent).in_text()
            ),
            (Self::SpeakerIsAbove { written, read_as }, Locale::Zh) => format!(
                "senate.toml 的 [local] speaker = \"{written}\"：子 Senate 的 Speaker 是上一级 Senate 的 senator，\
                 按 {} 读取。写成 speaker = \"{read_as}\"，这条提示就不再出现。",
                read_as.in_text()
            ),
            (Self::SpeakerIsAbove { written, read_as }, Locale::En) => format!(
                "senate.toml: [local] speaker = \"{written}\": a child Senate's Speaker is a senator of \
                 the Senate above, read as {}. Write speaker = \"{read_as}\" and this note stops.",
                read_as.in_text()
            ),
        }
    }
}

/// Why the machine's office cannot be what `[local]` says.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", self.text(Locale::En))]
pub enum OfficeError {
    /// Under a parent, a senator of the machine's own Senate other than
    /// the person.
    NotAbove {
        written: SenatorId,
        person: SenatorId,
        parent: SenatePath,
    },
    /// A Senate path that is not the parent's.
    OtherParent {
        written: SenatorId,
        parent: SenatePath,
    },
    /// A Speaker in a Senate above, and no Senate above.
    AboveWithoutParent { written: String },
    /// A parent's agent as the Speaker.
    ParentAgent { speaker: SenatorId },
}

impl OfficeError {
    /// The refusal in `locale`.
    pub fn text(&self, locale: Locale) -> String {
        match (self, locale) {
            (
                Self::NotAbove {
                    written,
                    person,
                    parent,
                },
                Locale::Zh,
            ) => format!(
                "senate.toml 的 [local] speaker = \"{written}\"：这台机器的 Senate 在 Senate [{parent}] 之下，\
                 它的 Speaker 是上一级的 senator（通常就是你：speaker = \"{person}\"）；\
                 让本 Senate 的 agent 做子 Senate 的 Speaker 暂不支持，把它写进 secretaries。"
            ),
            (
                Self::NotAbove {
                    written,
                    person,
                    parent,
                },
                Locale::En,
            ) => format!(
                "senate.toml: [local] speaker = \"{written}\": this machine's Senate is under the Senate \
                 [{parent}], so its Speaker is a senator of the Senate above (usually you: \
                 speaker = \"{person}\"); an agent of this Senate as a child Senate's Speaker is not \
                 supported yet: list it in secretaries."
            ),
            (Self::OtherParent { written, parent }, Locale::Zh) => format!(
                "senate.toml 的 [local] speaker = \"{written}\" 指向另一个 Senate：这台机器的上一级是 Senate [{parent}]。"
            ),
            (Self::OtherParent { written, parent }, Locale::En) => format!(
                "senate.toml: [local] speaker = \"{written}\" names another Senate: the Senate above this \
                 machine's is [{parent}]."
            ),
            (Self::AboveWithoutParent { written }, Locale::Zh) => format!(
                "senate.toml 的 [local] speaker = \"{written}\" 指向上一级 Senate 的 senator，但没有配置上一级\
                 （server_url 和 token）。单独使用时写 speaker = \"senator::<你的名字>\"。"
            ),
            (Self::AboveWithoutParent { written }, Locale::En) => format!(
                "senate.toml: [local] speaker = \"{written}\" names a senator of a Senate above, and no \
                 Senate above is configured (server_url and token). Alone, write \
                 speaker = \"senator::<your handle>\"."
            ),
            (Self::ParentAgent { speaker }, Locale::Zh) => format!(
                "senate.toml 的 [local] speaker = \"{speaker}\" 是上一级 Senate 的 agent：\
                 由上一级的 agent 做子 Senate 的 Speaker 暂不支持。写你自己（或上一级的另一个 principal），\
                 把 agent 写进 secretaries。"
            ),
            (Self::ParentAgent { speaker }, Locale::En) => format!(
                "senate.toml: [local] speaker = \"{speaker}\" is an agent of the Senate above: a parent's \
                 agent as a child Senate's Speaker is not supported yet. Name yourself (or another \
                 principal of the Senate above) and list the agent in secretaries."
            ),
        }
    }
}

/// A hosted Senate listens on loopback only: its token never leaves the
/// machine, and neither does its traffic.
pub fn check_loopback(listen: &str) -> Result<(), String> {
    let addr: std::net::SocketAddr = listen
        .parse()
        .map_err(|e| format!("listen = {listen:?} is not an address: {e}"))?;
    if addr.ip().is_loopback() {
        Ok(())
    } else {
        Err(format!(
            "listen = {listen:?}: a Senate on this machine listens on loopback only"
        ))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error(
        "no configuration at {0}; write one with server_url, token and person (under a team's Senate), or run `senate setup init --local` (alone)"
    )]
    Missing(PathBuf),
    #[error("reading {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("parsing {path}: {source}")]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("{path}: {message}")]
    Invalid { path: PathBuf, message: String },
}

impl BridgeConfig {
    /// Webhook credentials authenticate external messages. Hosted runtimes
    /// and their child processes have no use for the daemon's signing keys.
    pub(crate) fn remove_webhook_secrets(&self, child: &mut tokio::process::Command) {
        for name in self
            .triggers
            .webhooks
            .iter()
            .filter_map(|w| w.secret_env.as_ref())
        {
            child.env_remove(name);
        }
    }

    /// A configuration with every optional key at its default.
    pub fn new(server_url: &str, token: &str, person: Name) -> Self {
        Self {
            server_url: server_url.to_string(),
            token: token.to_string(),
            person,
            locale: Locale::default(),
            committees: Vec::new(),
            brief_chars: DEFAULT_BRIEF_CHARS,
            committee_from_branch: false,
            free_after_days: default_free_after_days(),
            hibernation: Default::default(),
            hosted_session_limit: None,
            worktrees: None,
            conference: ConferenceConfig::default(),
            chair: ChairConfig::default(),
            pause_on_shutdown: false,
            resume_on_start: true,
            resume_keep_permission_skips: false,
            auto_checkpoint: true,
            claude_api_drop_retries: DEFAULT_CLAUDE_API_DROP_RETRIES,
            branch_prefix: default_branch_prefix(),
            agents: AgentNames::default(),
            agent: AgentDefaults::default(),
            review_mode: ReviewModes::default(),
            desk: DeskConfig::default(),
            security: SecurityConfig::default(),
            update: UpdateConfig::default(),
            hooks: HooksConfig::default(),
            managed: Default::default(),
            a2a_secretaries: Vec::new(),
            triggers: Default::default(),
            profiles: BTreeMap::new(),
            uplink: None,
        }
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let config = Self::load_unchecked(path)?;
        config.validate().map_err(|message| ConfigError::Invalid {
            path: path.to_path_buf(),
            message,
        })?;
        Ok(config)
    }

    /// The launch profiles the file at `path` has now. Only its
    /// `[profiles.*]` tables are read: the daemon asks at each launch, and
    /// nothing else in the file has to be complete or even known to this
    /// version for a profile to be used.
    pub fn profiles_at(path: &Path) -> Result<BTreeMap<String, LaunchProfile>, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ConfigError::Missing(path.to_path_buf()));
            }
            Err(source) => {
                return Err(ConfigError::Read {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        Self::profiles_in(&text).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })
    }

    /// [`BridgeConfig::profiles_at`] of `text`, a file's contents.
    pub fn profiles_in(text: &str) -> Result<BTreeMap<String, LaunchProfile>, toml::de::Error> {
        #[derive(Deserialize)]
        struct Profiles {
            #[serde(default, deserialize_with = "deserialize_profiles")]
            profiles: BTreeMap<String, LaunchProfile>,
        }
        toml::from_str::<Profiles>(text).map(|file| file.profiles)
    }

    /// Read and parse, without [`BridgeConfig::validate`]: for `senated
    /// --machine`, which fills in the Senate it hosts itself before the
    /// configuration is complete.
    pub fn load_unchecked(path: &Path) -> Result<Self, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ConfigError::Missing(path.to_path_buf()));
            }
            Err(source) => {
                return Err(ConfigError::Read {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        Self::parse_unchecked(path, &text)
    }

    /// [`BridgeConfig::load_unchecked`] of `text`, the file's contents;
    /// `path` names it in errors. For an editor, to check a file before it
    /// is written.
    pub fn parse_unchecked(path: &Path, text: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(text).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        config
            .managed
            .validate_machine(&config.person)
            .and_then(|()| {
                crate::a2a_secretary::validate(
                    &config.a2a_secretaries,
                    &config.person,
                    config.managed.seats().map(|seat| &seat.name),
                )
            })
            .map_err(|message| ConfigError::Invalid {
                path: path.to_owned(),
                message,
            })?;
        config
            .triggers
            .validate(config.locale)
            .map_err(|message| ConfigError::Invalid {
                path: path.to_owned(),
                message,
            })?;
        Ok(config)
    }

    /// The `locale` of the file at `path`, for the thin clients (the MCP
    /// shim, `install`) that need only the language. Anything unreadable,
    /// including a missing file, gives the default: these clients must
    /// still work before the bridge is configured.
    pub fn locale_at(path: &Path) -> Locale {
        #[derive(Deserialize)]
        struct OnlyLocale {
            #[serde(default)]
            locale: Locale,
        }
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| toml::from_str::<OnlyLocale>(&text).ok())
            .map(|f| f.locale)
            .unwrap_or_default()
    }

    /// `[security] unsafe_allow_mixed_app` from `path`: `false` when unset,
    /// unreadable or invalid.
    pub fn unsafe_allow_mixed_app_at(path: &Path) -> bool {
        #[derive(Deserialize)]
        struct OnlySecurity {
            #[serde(default)]
            security: SecurityConfig,
        }
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| toml::from_str::<OnlySecurity>(&text).ok())
            .is_some_and(|f| f.security.unsafe_allow_mixed_app)
    }

    /// Effective `user_presence_auth` from `path` (defaults to `true` on macOS,
    /// `false` on Linux and Windows when unset or unreadable).
    pub fn user_presence_auth_at(path: &Path) -> bool {
        #[derive(Deserialize)]
        struct OnlySecurity {
            #[serde(default)]
            security: SecurityConfig,
        }
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| toml::from_str::<OnlySecurity>(&text).ok())
            .map_or_else(
                || SecurityConfig::default().user_presence_auth_enabled(),
                |f| f.security.user_presence_auth_enabled(),
            )
    }

    /// Whether interactive user-presence authentication is enabled at startup.
    pub fn user_presence_auth(&self) -> bool {
        self.security.user_presence_auth_enabled()
    }

    /// Effective `unsafe_ignore_execution_auth` setting: explicit `[desk]` value
    /// when set, else `false` when `user_presence_auth` is enabled and `true`
    /// when `user_presence_auth` is `false`.
    pub fn effective_unsafe_ignore_execution_auth(&self) -> bool {
        self.effective_unsafe_ignore_execution_auth_for(cfg!(target_os = "macos"))
    }

    /// Platform-parameterized variant of [`Self::effective_unsafe_ignore_execution_auth`].
    pub fn effective_unsafe_ignore_execution_auth_for(&self, platform_default: bool) -> bool {
        self.desk
            .unsafe_ignore_execution_auth
            .unwrap_or_else(|| !self.security.user_presence_auth_for(platform_default))
    }

    /// The Senate's address is an http(s) URL, and the token is set.
    pub fn validate(&self) -> Result<(), String> {
        if self.server_url.is_empty() {
            return Err("server_url is empty".into());
        }
        if !(self.server_url.starts_with("http://") || self.server_url.starts_with("https://")) {
            return Err(format!(
                "server_url must start with http:// or https://, got {:?}",
                self.server_url
            ));
        }
        if self.token.trim().is_empty() {
            return Err(format!("the token for {} is empty", self.server_url));
        }
        Ok(())
    }

    /// How developer branches are named on this machine.
    pub fn branches(&self) -> BranchNaming {
        BranchNaming::new(&self.branch_prefix)
    }

    /// The naming a branch is read by to find its committee, when
    /// `committee_from_branch` is on.
    pub fn branch_convention(&self) -> Option<BranchNaming> {
        self.committee_from_branch.then(|| self.branches())
    }
}

/// `[agy]` in `senate.toml`: the Antigravity CLI a hosted agy session
/// runs.
///
/// ```toml
/// [agy]
/// bin = "/Users/me/.local/bin/agy"   # default: `agy` on PATH
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct AgyConfig {
    #[serde(default)]
    pub bin: Option<PathBuf>,
}

impl AgyConfig {
    /// The `[agy]` table of the bridge config at `path`; the defaults when
    /// the file or the table is missing.
    pub fn load(path: &Path) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct File {
            #[serde(default)]
            agy: AgyConfig,
        }
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("reading {}: {e}", path.display())),
        };
        toml::from_str::<File>(&text)
            .map(|file| file.agy)
            .map_err(|e| format!("parsing [agy] in {}: {e}", path.display()))
    }

    /// The executable to run: `bin`, else `agy` on PATH.
    pub fn bin(&self) -> PathBuf {
        self.bin.clone().unwrap_or_else(|| PathBuf::from("agy"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conference_profile_loads_with_or_without_connection_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("senate.toml");
        assert_eq!(load_conference_config(&path), ConferenceConfig::default());
        std::fs::write(&path, "[conference]\nprofile = 'sol'\n").unwrap();
        assert_eq!(
            load_conference_config(&path).profile.as_deref(),
            Some("sol")
        );
        std::fs::write(&path, "person = 'alice'\n[conference]\nprofile = 'sol'\n").unwrap();
        let config = BridgeConfig::load_unchecked(&path).unwrap();
        assert_eq!(config.conference, load_conference_config(&path));
        let encoded = toml::to_string(&config).unwrap();
        assert_eq!(
            toml::from_str::<BridgeConfig>(&encoded).unwrap().conference,
            config.conference
        );
    }

    #[test]
    fn secretary_peek_is_optional_and_on_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("senate.toml");
        assert!(load_ui_config(&path).secretary_peek);
        assert!(!load_ui_config(&path).hide_private);
        for (text, enabled) in [
            ("[local]\nspeaker = \"senator::alice\"\n", true),
            ("[ui]\n", true),
            ("[ui]\nsecretary_peek = false\n", false),
            ("[ui]\nsecretary_peek = true\n", true),
            ("[ui]\nsecretary_peek = \"yes\"\n", true),
        ] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(load_ui_config(&path).secretary_peek, enabled, "{text}");
        }
        std::fs::write(&path, "[ui]\nhide_private = true\n").unwrap();
        assert!(load_ui_config(&path).hide_private);
        std::fs::write(&path, "[ui]\nhide_private = false\n").unwrap();
        assert!(!load_ui_config(&path).hide_private);
    }

    #[test]
    fn acp_profiles_carry_their_agent_and_permission_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("senate.toml");
        std::fs::write(
            &path,
            "[profiles.opencode]\nruntime = \"acp\"\ncommand = [\"opencode\", \"acp\"]\npermission_mode = \"auto_edits\"\nnote = \"OpenCode over ACP.\"",
        )
        .unwrap();
        let profiles = BridgeConfig::profiles_at(&path).unwrap();
        let profile = &profiles["opencode"];
        assert_eq!(profile.runtime, HostedRuntime::Acp);
        assert_eq!(profile.model.acp.command, ["opencode", "acp"]);
        assert_eq!(
            profile.model.acp.permission_mode,
            Some(senate_acp::PermissionMode::AutoEdits)
        );
        std::fs::write(
            &path,
            "[profiles.p]\nruntime = \"acp\"\nagent = \"gemini\"\ntrust_senate_tools = true\nnote = \"n\"\n",
        )
        .unwrap();
        let profiles = BridgeConfig::profiles_at(&path).unwrap();
        assert_eq!(profiles["p"].model.acp.agent.as_deref(), Some("gemini"));
        assert!(profiles["p"].model.acp.trust_senate_tools);
        // Only acp takes a command.
        std::fs::write(
            &path,
            "[profiles.bad]\nruntime = \"codex\"\ncommand = [\"x\"]\nnote = \"n\"\n",
        )
        .unwrap();
        let error = BridgeConfig::profiles_at(&path).unwrap_err().to_string();
        assert!(error.contains("only acp"), "{error}");
        std::fs::write(
            &path,
            "[profiles.bad]\nruntime = \"acp\"\npermission_mode = \"yolo\"\nnote = \"n\"\n",
        )
        .unwrap();
        assert!(BridgeConfig::profiles_at(&path).is_err());
    }

    #[test]
    fn review_modes_load_serialize_and_are_refused_for_acp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("senate.toml");
        std::fs::write(
            &path,
            "person = \"alice\"\n[local]\n[review_mode]\ndefault = \"manual\"\nclaude = \"auto\"\n\
             [profiles.review]\nruntime = \"codex\"\nreview_mode = \"plan\"\nnote = \"Review.\"\n\
             [profiles.plain]\nruntime = \"claude\"\nnote = \"Plain.\"\n",
        )
        .unwrap();
        let config = BridgeConfig::load_unchecked(&path).unwrap();
        assert_eq!(config.review_mode.default, Some(ReviewMode::Manual));
        assert_eq!(config.review_mode.claude, Some(ReviewMode::Auto));
        assert_eq!(config.review_mode.codex, None);
        assert_eq!(
            config.profiles["review"].review_mode,
            Some(ReviewMode::Plan)
        );
        assert_eq!(config.profiles["plain"].review_mode, None);
        // What the daemon reads at each launch is the same.
        assert_eq!(ReviewModes::at(&path).unwrap(), Some(config.review_mode));
        assert_eq!(BridgeConfig::profiles_at(&path).unwrap(), config.profiles);
        // It survives being written out, and an unset mode writes no key.
        let encoded = toml::to_string(&config).unwrap();
        let again: BridgeConfig = toml::from_str(&encoded).unwrap();
        assert_eq!(again.review_mode, config.review_mode);
        assert_eq!(again.profiles, config.profiles);
        assert_eq!(encoded.matches("review_mode").count(), 2, "{encoded}");
        let bare =
            toml::to_string(&BridgeConfig::new("http://x", "t", config.person.clone())).unwrap();
        assert!(!bare.contains("review_mode"), "{bare}");

        // A mode that skips review is not a review mode, anywhere.
        for bad in [
            "person = \"alice\"\n[review_mode]\ndefault = \"bypassPermissions\"\n",
            "person = \"alice\"\n[review_mode]\ncodex = \"never\"\n",
            "person = \"alice\"\n[profiles.p]\nruntime = \"claude\"\nreview_mode = \"yolo\"\nnote = \"n\"\n",
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(BridgeConfig::load_unchecked(&path).is_err(), "{bad}");
        }
        // ACP keeps its own permission_mode: a review_mode there is refused
        // rather than left ambiguous.
        std::fs::write(
            &path,
            "[profiles.oc]\nruntime = \"acp\"\nreview_mode = \"plan\"\nnote = \"n\"\n",
        )
        .unwrap();
        let error = BridgeConfig::profiles_at(&path).unwrap_err().to_string();
        assert!(error.contains("permission_mode"), "{error}");
    }

    #[test]
    fn launch_profiles_load_without_a_remote_senate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("senate.toml");
        std::fs::write(
            &path,
            r#"
person = "alice"
[local]
[profiles.review]
runtime = "codex"
model = "astra"
effort = "high"
speed = "ultrafast"
note = "Use for independent diff review."
[profiles.investigate]
runtime = "claude"
note = "Use for diagnosis."
"#,
        )
        .unwrap();

        let config = BridgeConfig::load_unchecked(&path).unwrap();
        // The daemon reads the profiles alone at each launch, and the same
        // ones; what else the file holds, or lacks, is not its concern.
        assert_eq!(BridgeConfig::profiles_at(&path).unwrap(), config.profiles);
        let fragment = dir.path().join("fragment.toml");
        std::fs::write(
            &fragment,
            "[companion]\nunknown_here = 1\n[profiles.quick]\nruntime = \"claude\"\nnote = \"Quick.\"\n",
        )
        .unwrap();
        assert!(BridgeConfig::load_unchecked(&fragment).is_err());
        assert_eq!(
            BridgeConfig::profiles_at(&fragment)
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["quick"]
        );
        std::fs::write(&fragment, "[companion]\n").unwrap();
        assert!(BridgeConfig::profiles_at(&fragment).unwrap().is_empty());
        std::fs::write(
            &fragment,
            "[profiles.bad]\nruntime = \"nope\"\nnote = \"x\"\n",
        )
        .unwrap();
        let error = BridgeConfig::profiles_at(&fragment)
            .unwrap_err()
            .to_string();
        assert!(error.contains("[profiles.bad]"), "{error}");
        assert!(matches!(
            BridgeConfig::profiles_at(&dir.path().join("none.toml")),
            Err(ConfigError::Missing(_))
        ));
        let review = &config.profiles["review"];
        assert_eq!(review.runtime, HostedRuntime::Codex);
        assert_eq!(review.model.model.as_deref(), Some("astra"));
        assert_eq!(review.model.effort.as_deref(), Some("high"));
        assert_eq!(review.model.speed.as_deref(), Some("ultrafast"));
        assert_eq!(review.note, "Use for independent diff review.");
        assert!(config.profiles["investigate"].model.is_default());
        let encoded = toml::to_string(&config).unwrap();
        assert_eq!(toml::from_str::<BridgeConfig>(&encoded).unwrap(), config);
    }

    #[test]
    fn worktrees_at_reads_live_table_without_requiring_full_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("senate.toml");

        assert_eq!(WorktreesConfig::at(&path), Ok(None));

        std::fs::write(&path, "person = \"alice\"\n").unwrap();
        assert_eq!(
            WorktreesConfig::at(&path),
            Ok(Some(WorktreesConfig::default()))
        );

        std::fs::write(
            &path,
            "[worktrees]\nroot = \"/tmp/wt\"\ntrusted_repos = [\"/repos/a\", \"/repos/b\"]\n",
        )
        .unwrap();
        assert_eq!(
            WorktreesConfig::at(&path),
            Ok(Some(WorktreesConfig {
                root: Some(PathBuf::from("/tmp/wt")),
                trusted_repos: vec![PathBuf::from("/repos/a"), PathBuf::from("/repos/b")],
            }))
        );

        std::fs::write(&path, "[worktrees]\ntrusted_repos = \"not-a-list\"\n").unwrap();
        let err = WorktreesConfig::at(&path).unwrap_err();
        assert!(err.contains("[worktrees]"), "{err}");
    }

    #[test]
    fn launch_profile_errors_name_the_profile_even_in_local_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("senate.toml");
        for (runtime, setting, expected) in [
            ("bogus", "effort = \"high\"", "unknown variant"),
            ("acp", "effort = \"high\"", "acp does not take an effort"),
            (
                "claude",
                "effort = \"minimal\"",
                "claude does not take the effort",
            ),
            (
                "claude",
                "speed = \"fast\"",
                "claude does not take a speed (\"fast\"); only codex does",
            ),
            ("agy", "speed = \"ultrafast\"", "agy does not take a speed"),
        ] {
            std::fs::write(
                &path,
                format!(
                    "person = \"alice\"\n[local]\n[profiles.review]\nruntime = {runtime:?}\n{setting}\nnote = \"Review\"\n"
                ),
            )
            .unwrap();

            let error = BridgeConfig::load_unchecked(&path).unwrap_err().to_string();
            assert!(error.contains("[profiles.review]"), "{error}");
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn parses_and_redacts() {
        let c: BridgeConfig = toml::from_str(
            r#"
            server_url = "http://localhost:8080"
            token = "secret"
            person = "alice"
            committees = ["refund-v2"]
            future_key = 1
            "#,
        )
        .unwrap();
        assert!(c.validate().is_ok());
        assert_eq!(c.person.as_str(), "alice");
        assert_eq!(c.committees, vec![CommitteeId::new("refund-v2").unwrap()]);
        assert_eq!(c.brief_chars, DEFAULT_BRIEF_CHARS);
        assert_eq!(c.locale, Locale::default());
        assert_eq!(c.branches().prefix(), "senate");
        assert_eq!(c.agents, AgentNames::default());
        assert!(!format!("{c:?}").contains("secret"));
        let c: BridgeConfig = toml::from_str(
            "server_url = \"http://x\"\ntoken = \"t\"\nperson = \"a\"\nbrief_chars = 0\n",
        )
        .unwrap();
        assert_eq!(c.brief_chars, 0);
        // The chair orchestrates and carries its ledger unless `[chair` says.
        assert_eq!(c.chair, ChairConfig::default());
        assert!(c.chair.orchestrator);
        assert_eq!(c.chair.ledger_chars, DEFAULT_CHAIR_LEDGER_CHARS);
        let c: BridgeConfig = toml::from_str(
            "server_url = \"http://x\"\ntoken = \"t\"\nperson = \"a\"\n[chair]\nledger_chars = 0\n",
        )
        .unwrap();
        assert_eq!(c.chair.ledger_chars, 0);
        assert!(c.chair.orchestrator, "an absent key keeps its default");
        let c: BridgeConfig = toml::from_str(
            "server_url = \"http://x\"\ntoken = \"t\"\nperson = \"a\"\n[chair]\norchestrator = false\n",
        )
        .unwrap();
        assert!(!c.chair.orchestrator);
        assert_eq!(c.chair.ledger_chars, DEFAULT_CHAIR_LEDGER_CHARS);
        // At its defaults, it is not written back; an explicit off is.
        let mut config = BridgeConfig::new("http://x", "t", "a".parse().unwrap());
        let text = toml::to_string(&config).unwrap();
        assert!(!text.contains("[chair]"), "{text}");
        config.chair.ledger_chars = 0;
        config.chair.orchestrator = false;
        let text = toml::to_string(&config).unwrap();
        assert!(text.contains("[chair]"), "{text}");
        let back: BridgeConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.chair, config.chair);
    }

    #[test]
    fn unmanaged_sessions_are_registered_only_when_asked() {
        let base = "server_url = \"http://x\"\ntoken = \"t\"\nperson = \"a\"\n";
        let parse =
            |extra: &str| toml::from_str::<BridgeConfig>(&format!("{base}{extra}")).unwrap();
        assert!(!parse("").hooks.auto_register_unmanaged);
        assert!(!parse("[hooks]\n").hooks.auto_register_unmanaged);
        let on = parse("[hooks]\nauto_register_unmanaged = true\n");
        assert!(on.hooks.auto_register_unmanaged);
        // Written back only when set.
        assert!(!toml::to_string(&parse("")).unwrap().contains("hooks"));
        let encoded = toml::to_string(&on).unwrap();
        assert_eq!(toml::from_str::<BridgeConfig>(&encoded).unwrap(), on);
    }

    #[test]
    fn the_hosted_session_limit_is_none_unless_set() {
        let base = "server_url = \"http://x\"\ntoken = \"t\"\nperson = \"a\"\n";
        let limit = |extra: &str| {
            toml::from_str::<BridgeConfig>(&format!("{base}{extra}"))
                .unwrap()
                .hosted_session_limit
        };
        assert_eq!(limit(""), None, "absent: no limit");
        assert_eq!(limit("hosted_session_limit = 6\n"), Some(6));
        assert_eq!(
            limit("hosted_session_limit = 0\n"),
            Some(0),
            "0: none allowed"
        );
        assert_eq!(
            BridgeConfig::new("http://x", "t", Name::new("a").unwrap()).hosted_session_limit,
            None
        );
    }

    #[test]
    fn locale_agents_and_branch_prefix_are_configurable() {
        let c: BridgeConfig = toml::from_str(
            r#"
            server_url = "http://x"
            token = "t"
            person = "alice"
            locale = "zh-CN"
            branch_prefix = "team/work"
            [agents]
            codex = "reviewer"
            "#,
        )
        .unwrap();
        assert_eq!(c.locale, Locale::Zh);
        assert_eq!(c.branches().prefix(), "team/work");
        assert_eq!(c.agents.for_runtime(Runtime::Claude).to_string(), "claude");
        assert_eq!(c.agents.for_runtime(Runtime::Codex).to_string(), "reviewer");
        // An agent name is one flat senator name: validated where it is
        // written. A path (an owner, or a nested agent) is not one.
        for bad in [
            "[agents]\nclaude = \"Claude\"",
            "[agents]\ncodex = \"a//b\"",
            "[agents]\ncodex = \"claude/codex\"",
            "[agents]\ncodex = \"alice/codex\"",
            "locale = \"fr\"",
            "person = \"Alice\"",
        ] {
            let text = "server_url = \"http://x\"\ntoken = \"t\"\nperson = \"alice\"\n".to_string();
            let text = if bad.starts_with("person") {
                text.replace("person = \"alice\"", bad)
            } else {
                format!("{text}{bad}\n")
            };
            assert!(toml::from_str::<BridgeConfig>(&text).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_thin_clients_read_only_the_locale() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bridge.toml");
        assert_eq!(BridgeConfig::locale_at(&path), Locale::default());
        std::fs::write(&path, "locale = \"zh\"\n[codex]\nlisten = \"x\"\n").unwrap();
        assert_eq!(BridgeConfig::locale_at(&path), Locale::Zh);
        std::fs::write(&path, "locale = \"fr\"\n").unwrap();
        assert_eq!(BridgeConfig::locale_at(&path), Locale::default());
    }

    #[test]
    fn missing_file_is_named() {
        let err = BridgeConfig::load(Path::new("/nonexistent/bridge.toml")).unwrap_err();
        assert!(matches!(err, ConfigError::Missing(_)));
    }

    #[test]
    fn a_machine_serves_one_senate() {
        // Replaces "several Senates are listed with their presiders": no
        // Senate is nested under an agent, so `[[senates]]` is gone; an
        // older file that still has it loads, and the entries are ignored.
        let c: BridgeConfig = toml::from_str(
            r#"
            server_url = "https://senate.example.com"
            token = "t"
            person = "alice"
            [[senates]]
            presider = "claude"
            server_url = "http://127.0.0.1:7979"
            token = "nested-secret"
            "#,
        )
        .unwrap();
        assert!(c.validate().is_ok());
        assert_eq!(c.server_url, "https://senate.example.com");
        for bad in [
            "person = \"a\"\n",
            "person = \"a\"\nserver_url = \"ftp://y\"\ntoken = \"u\"\n",
            "person = \"a\"\nserver_url = \"http://y\"\ntoken = \" \"\n",
        ] {
            let c: BridgeConfig = toml::from_str(bad).unwrap();
            assert!(c.validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn what_a_machine_hosts_is_checked_against_the_rest() {
        let parse = |text: &str| -> (BridgeConfig, Hosted) {
            (toml::from_str(text).unwrap(), toml::from_str(text).unwrap())
        };
        let (config, hosted) = parse(
            "person = \"alice\"\n[local]\nspeaker = \"claude\"\nlisten = \"127.0.0.1:7979\"\n",
        );
        assert_eq!(hosted.validate(&config), Ok(()));
        let local = hosted.local.clone().unwrap();
        assert_eq!(local.speaker.unwrap().to_string(), "claude");
        // The Senate's name: given, or the person's handle and `-desk`.
        assert_eq!(hosted.name(&config.person).as_str(), "alice-desk");
        let (config, hosted) = parse("person = \"alice\"\n[local]\nname = \"north-desk\"\n");
        assert_eq!(hosted.validate(&config), Ok(()));
        assert_eq!(hosted.name(&config.person).as_str(), "north-desk");
        // An older file's nested Senates are read, to be named, not hosted.
        let (config, hosted) = parse(
            "person = \"alice\"\n[local]\nspeaker = \"claude\"\n[[preside]]\nagent = \"claude\"\n",
        );
        assert_eq!(hosted.validate(&config), Ok(()));
        assert_eq!(hosted.preside[0].agent, "claude");

        // Under a parent: the machine's Senate and the Senate above it.
        let (config, hosted) = parse(
            "person = \"alice\"\nserver_url = \"https://s\"\ntoken = \"t\"\n[local]\nspeaker = \"/acme::senator::alice\"\n",
        );
        assert_eq!(hosted.validate(&config), Ok(()));
        assert!(hosted.under_a_parent(&config));

        for bad in [
            // Under a parent with no token there.
            "person = \"a\"\nserver_url = \"https://s\"\ntoken = \" \"\n[local]\n",
            // A Speaker above, and no Senate above.
            "person = \"a\"\n[local]\nspeaker = \"/acme::senator::a\"\n",
            // Neither.
            "person = \"a\"\n[[preside]]\nagent = \"claude\"\n",
            // Off the machine.
            "person = \"a\"\n[local]\nlisten = \"0.0.0.0:7979\"\n",
            // A keyword is not a Senate's name.
            "person = \"a\"\n[local]\nname = \"speaker\"\n",
        ] {
            let (config, hosted) = parse(bad);
            assert!(hosted.validate(&config).is_err(), "{bad}");
        }
        // The speaker is one flat name.
        assert!(toml::from_str::<Hosted>("[local]\nspeaker = \"alice/claude\"\n").is_err());
    }

    fn office(
        local: &str,
        parent: Option<&str>,
    ) -> Result<(String, Vec<String>, Option<OfficeNote>), Box<OfficeError>> {
        let hosted: Hosted = toml::from_str(&format!("[local]\n{local}")).unwrap();
        let parent: Option<SenatePath> = parent.map(|p| p.parse().unwrap());
        hosted
            .office_config(&Name::new("alice").unwrap(), parent.as_ref())
            .map(|(speaker, secretaries, note)| {
                (
                    speaker.to_string(),
                    secretaries.iter().map(ToString::to_string).collect(),
                    note,
                )
            })
    }

    #[test]
    fn the_office_defaults_to_the_person_at_either_level() {
        assert_eq!(
            office("", None).unwrap(),
            ("senator::alice".into(), vec![], None)
        );
        assert_eq!(
            office("", Some("/acme")).unwrap(),
            ("/acme::senator::alice".into(), vec![], None)
        );
        assert_eq!(
            office("secretaries = [\"claude\", \"codex\"]\n", Some("acme")).unwrap(),
            (
                "/acme::senator::alice".into(),
                vec!["claude".into(), "codex".into()],
                None
            )
        );
        // An agent as the Speaker of a root, as written: today's alone.
        assert_eq!(
            office("speaker = \"senator::claude\"\n", None).unwrap(),
            ("senator::claude".into(), vec![], None)
        );
        assert_eq!(
            office(
                "speaker = \"senator::claude\"\nsecretaries = [\"codex\"]\n",
                None
            )
            .unwrap(),
            ("senator::claude".into(), vec!["codex".into()], None)
        );
        assert_eq!(
            office("speaker = \"/acme::senator::alice\"\n", Some("/acme"))
                .unwrap()
                .0,
            "/acme::senator::alice"
        );
    }

    #[test]
    fn an_agent_named_speaker_by_an_older_home_becomes_the_persons_secretary() {
        let (speaker, secretaries, note) = office(
            "speaker = \"claude\"\nsecretaries = [\"codex\", \"claude\"]\n",
            None,
        )
        .unwrap();
        assert_eq!(speaker, "senator::alice");
        assert_eq!(secretaries, ["claude", "codex"]);
        let note = note.expect("said once");
        assert!(matches!(note, OfficeNote::AgentWasSpeaker { .. }));
        let en = note.text(Locale::En);
        let zh = note.text(Locale::Zh);
        for text in [&en, &zh] {
            assert!(text.contains("[senator::alice]"), "{text}");
            assert!(text.contains("[senator::claude]"), "{text}");
            assert!(
                text.contains("Speaker") && text.contains("Senate"),
                "{text}"
            );
        }
        assert!(en.contains("works your desk as your secretary"), "{en}");
        assert!(zh.contains("secretary"), "{zh}");
        // Under a parent the same: the person, as the parent's senator.
        let (speaker, secretaries, _) = office("speaker = \"claude\"\n", Some("/acme")).unwrap();
        assert_eq!(speaker, "/acme::senator::alice");
        assert_eq!(secretaries, ["claude"]);
        // The person's bare handle is the person, noted.
        let (speaker, secretaries, note) = office("speaker = \"alice\"\n", None).unwrap();
        assert_eq!((speaker.as_str(), secretaries.len()), ("senator::alice", 0));
        assert!(matches!(note, Some(OfficeNote::BareName { .. })));
    }

    #[test]
    fn a_childs_speaker_is_the_parents_senator() {
        // The person written as this Senate's: read as the parent's, noted.
        let (speaker, _, note) = office("speaker = \"senator::alice\"\n", Some("/acme")).unwrap();
        assert_eq!(speaker, "/acme::senator::alice");
        assert!(matches!(note, Some(OfficeNote::SpeakerIsAbove { .. })));
        // An agent of the child: not supported.
        let err = office("speaker = \"senator::claude\"\n", Some("/acme")).unwrap_err();
        assert!(matches!(*err, OfficeError::NotAbove { .. }));
        assert!(err.text(Locale::En).contains("not supported yet"));
        assert!(err.text(Locale::Zh).contains("暂不支持"));
        // Another Senate's senator: the path must be the parent's.
        let err = office("speaker = \"/other::senator::alice\"\n", Some("/acme")).unwrap_err();
        assert!(matches!(*err, OfficeError::OtherParent { .. }));
        assert!(
            err.text(Locale::En).contains("[/acme]"),
            "{}",
            err.text(Locale::En)
        );
    }

    #[test]
    fn a_parents_agent_as_speaker_is_refused_in_both_languages() {
        let alice = Name::new("alice").unwrap();
        let claude: SenatorName = "claude".parse().unwrap();
        let above: SenatorId = "/acme::senator::claude".parse().unwrap();
        let err =
            check_speaker_above(&above, &alice, &[], std::slice::from_ref(&claude)).unwrap_err();
        assert!(err.text(Locale::En).contains("not supported yet"), "{err}");
        assert!(err.text(Locale::Zh).contains("暂不支持"));
        assert!(err.text(Locale::En).contains("/acme::senator::claude"));
        assert!(check_speaker_above(&above, &alice, std::slice::from_ref(&claude), &[]).is_err());
        // The person, a principal above, or a senator here: not refused here.
        for ok in [
            "/acme::senator::alice",
            "/acme::senator::bob",
            "senator::claude",
        ] {
            let id: SenatorId = ok.parse().unwrap();
            assert!(
                check_speaker_above(
                    &id,
                    &alice,
                    std::slice::from_ref(&claude),
                    std::slice::from_ref(&claude)
                )
                .is_ok(),
                "{ok}"
            );
        }
    }

    #[test]
    fn the_default_desk_name_is_never_the_bare_handle() {
        let name = |s: &str| Name::new(s).unwrap();
        assert_eq!(default_desk_name(&name("wendell")).as_str(), "wendell-desk");
        let long = "a".repeat(63);
        let desk = default_desk_name(&name(&long));
        assert!(desk.as_str().ends_with("-desk") && desk.as_str().len() <= 63);
        assert_ne!(default_desk_name(&name("bob")).as_str(), "bob");
    }

    #[test]
    fn rejects_bad_url() {
        let c: BridgeConfig =
            toml::from_str("server_url = \"ftp://x\"\ntoken = \"t\"\nperson = \"a\"\n").unwrap();
        assert!(c.validate().is_err());
    }

    #[test]
    fn desk_unsafe_ignore_execution_auth_defaults_false_and_parses() {
        let default_cfg: BridgeConfig =
            toml::from_str("server_url = \"http://x\"\ntoken = \"t\"\nperson = \"a\"\n").unwrap();
        let default_toml = toml::to_string(&default_cfg).unwrap();
        assert!(!default_toml.contains("unsafe_ignore_execution_auth"));
        assert_eq!(default_cfg.desk.unsafe_ignore_execution_auth, None);
        assert!(!default_cfg.effective_unsafe_ignore_execution_auth_for(true));
        assert!(default_cfg.effective_unsafe_ignore_execution_auth_for(false));

        let unsafe_cfg: BridgeConfig = toml::from_str(
            "server_url = \"http://x\"\ntoken = \"t\"\nperson = \"a\"\n[desk]\nunsafe_ignore_execution_auth = true\n",
        )
        .unwrap();
        let roundtrip = toml::to_string(&unsafe_cfg).unwrap();
        assert!(
            roundtrip.contains("unsafe_ignore_execution_auth = true"),
            "{roundtrip}"
        );
        assert!(unsafe_cfg.effective_unsafe_ignore_execution_auth_for(true));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("senate.toml");
        std::fs::write(
            &path,
            "server_url = \"http://x\"\ntoken = \"t\"\nperson = \"a\"\n[security]\nuser_presence_auth = false\n",
        )
        .unwrap();
        let loaded = BridgeConfig::load(&path).unwrap();
        assert_eq!(loaded.security.user_presence_auth, Some(false));
        assert!(
            loaded.effective_unsafe_ignore_execution_auth(),
            "user_presence_auth = false defaults unsafe_ignore_execution_auth = true"
        );
        DeskConfig::set_unsafe_ignore_execution_auth(&path, false).unwrap();
        let loaded = BridgeConfig::load(&path).unwrap();
        assert_eq!(loaded.desk.unsafe_ignore_execution_auth, Some(false));
        assert!(
            !loaded.effective_unsafe_ignore_execution_auth(),
            "explicit false persists even when user_presence_auth = false"
        );
        DeskConfig::set_unsafe_ignore_execution_auth(&path, true).unwrap();
        let loaded = BridgeConfig::load(&path).unwrap();
        assert_eq!(loaded.desk.unsafe_ignore_execution_auth, Some(true));
        assert!(loaded.effective_unsafe_ignore_execution_auth());
        assert_eq!(loaded.token, "t");
    }

    #[test]
    fn security_user_presence_auth_defaults_and_overrides_by_platform() {
        let default_cfg: BridgeConfig =
            toml::from_str("server_url = \"http://x\"\ntoken = \"t\"\nperson = \"a\"\n").unwrap();
        assert_eq!(default_cfg.security.user_presence_auth, None);
        assert!(default_cfg.security.user_presence_auth_for(true));
        assert!(!default_cfg.security.user_presence_auth_for(false));
        assert_eq!(default_cfg.user_presence_auth(), cfg!(target_os = "macos"));

        let disabled: BridgeConfig = toml::from_str(
            "server_url = \"http://x\"\ntoken = \"t\"\nperson = \"a\"\n[security]\nuser_presence_auth = false\n",
        )
        .unwrap();
        assert_eq!(disabled.security.user_presence_auth, Some(false));
        assert!(!disabled.security.user_presence_auth_for(true));
        assert!(!disabled.security.user_presence_auth_for(false));
        assert!(!disabled.user_presence_auth());
        assert!(disabled.effective_unsafe_ignore_execution_auth_for(true));

        let enabled: BridgeConfig = toml::from_str(
            "server_url = \"http://x\"\ntoken = \"t\"\nperson = \"a\"\n[security]\nuser_presence_auth = true\n",
        )
        .unwrap();
        assert_eq!(enabled.security.user_presence_auth, Some(true));
        assert!(enabled.security.user_presence_auth_for(true));
        assert!(enabled.security.user_presence_auth_for(false));
        assert!(enabled.user_presence_auth());
        assert!(!enabled.effective_unsafe_ignore_execution_auth_for(false));

        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.toml");
        assert_eq!(
            BridgeConfig::user_presence_auth_at(&missing),
            cfg!(target_os = "macos")
        );
        let file = dir.path().join("senate.toml");
        std::fs::write(&file, "[security]\nuser_presence_auth = false\n").unwrap();
        assert!(!BridgeConfig::user_presence_auth_at(&file));
        std::fs::write(&file, "[security]\nuser_presence_auth = true\n").unwrap();
        assert!(BridgeConfig::user_presence_auth_at(&file));
    }

    #[test]
    fn security_unsafe_allow_mixed_app_is_off_unless_set() {
        let base = "server_url = \"http://x\"\ntoken = \"t\"\nperson = \"a\"\n";
        let default_cfg: BridgeConfig = toml::from_str(base).unwrap();
        assert!(!default_cfg.security.unsafe_allow_mixed_app);
        assert!(default_cfg.security.is_empty());
        let text = toml::to_string(&default_cfg).unwrap();
        assert!(!text.contains("unsafe_allow_mixed_app"), "{text}");

        let off: BridgeConfig = toml::from_str(&format!(
            "{base}[security]\nunsafe_allow_mixed_app = false\n"
        ))
        .unwrap();
        assert!(!off.security.unsafe_allow_mixed_app);
        assert!(
            !toml::to_string(&off)
                .unwrap()
                .contains("unsafe_allow_mixed_app")
        );

        let on: BridgeConfig = toml::from_str(&format!(
            "{base}[security]\nunsafe_allow_mixed_app = true\n"
        ))
        .unwrap();
        assert!(on.security.unsafe_allow_mixed_app);
        assert!(!on.security.is_empty());
        let text = toml::to_string(&on).unwrap();
        assert!(text.contains("unsafe_allow_mixed_app = true"), "{text}");
        let back: BridgeConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.security, on.security);

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("senate.toml");
        assert!(!BridgeConfig::unsafe_allow_mixed_app_at(&file));
        std::fs::write(&file, "[security]\nunsafe_allow_mixed_app = true\n").unwrap();
        assert!(BridgeConfig::unsafe_allow_mixed_app_at(&file));
        std::fs::write(&file, "[security]\nunsafe_allow_mixed_app = \"yes\"\n").unwrap();
        assert!(!BridgeConfig::unsafe_allow_mixed_app_at(&file));
    }

    #[test]
    fn security_trusted_terminals_round_trip() {
        let cfg: BridgeConfig = toml::from_str(
            r#"
server_url = "http://x"
token = "t"
person = "a"

[security]
trusted_terminals = [
  { identifier = "com.vandyke.SecureCRT" },
  { identifier = "com.github.wez.wezterm", team = "TEAM123456" },
]
"#,
        )
        .unwrap();
        assert!(!cfg.security.is_empty());
        assert_eq!(cfg.security.trusted_terminals.len(), 2);
        assert_eq!(
            cfg.security.trusted_terminals[0],
            TrustedTerminal {
                identifier: "com.vandyke.SecureCRT".into(),
                team: None,
            }
        );
        assert_eq!(
            cfg.security.trusted_terminals[1],
            TrustedTerminal {
                identifier: "com.github.wez.wezterm".into(),
                team: Some("TEAM123456".into()),
            }
        );
    }

    #[test]
    fn joining_as_a_node_sets_node_and_refuses_a_senate_of_its_own_or_above() {
        let node = NodeConfig {
            hub: "studio".parse().unwrap(),
            addresses: vec!["studio.mesh:7443".into()],
        };
        let laptop: Name = "laptop".parse().unwrap();
        let plain = "person = \"alice\"\n";
        let joined = join_node(plain, &node, Some(&laptop), false).unwrap();
        let back: toml::Value = toml::from_str(&joined).unwrap();
        assert_eq!(back["node"]["hub"].as_str(), Some("studio"));
        assert_eq!(back["remote"]["machine_name"].as_str(), Some("laptop"));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("senate.toml");
        std::fs::write(&path, &joined).unwrap();
        assert_eq!(NodeConfig::load(&path).unwrap(), Some(node.clone()));

        let local = "person = \"alice\"\n[local]\nname = \"desk\"\n";
        let refused = join_node(local, &node, None, false).unwrap_err();
        assert!(refused.contains("--replace-local"), "{refused}");
        let replaced = join_node(local, &node, None, true).unwrap();
        assert!(!replaced.contains("[local]"));
        let above = "person = \"alice\"\nserver_url = \"https://x\"\ntoken = \"t\"\n";
        assert!(join_node(above, &node, None, true).is_err());
        assert!(join_node("", &node, None, false).is_err());
    }

    #[test]
    fn node_mode_refuses_a_senate_of_its_own_or_above() {
        let node = NodeConfig {
            hub: "studio".parse().unwrap(),
            addresses: Vec::new(),
        };
        let config = BridgeConfig::new("", "", "alice".parse().unwrap());
        assert!(node.validate(&Hosted::default(), &config).is_ok());
        let hosted = Hosted {
            local: Some(LocalSenate::default()),
            preside: Vec::new(),
        };
        assert!(
            node.validate(&hosted, &config)
                .unwrap_err()
                .contains("[local]")
        );
        let above = BridgeConfig::new("https://x", "t", "alice".parse().unwrap());
        assert!(node.validate(&Hosted::default(), &above).is_err());
        let bad = NodeConfig {
            addresses: vec!["no-port".into()],
            ..node
        };
        assert!(bad.validate(&Hosted::default(), &config).is_err());
    }
}
