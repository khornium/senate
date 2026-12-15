//! The review mode a hosted `claude`, `agy` or `codex` session starts in:
//! how much it does before a person (or the runtime's own reviewer) is asked.
//!
//! ```toml
//! [review_mode]
//! default = "manual"      # every hosted claude / agy / codex session
//! codex = "plan"          # over the default, for one runtime
//!
//! [profiles.review]
//! runtime = "claude"
//! review_mode = "plan"    # over both, for sessions started from this profile
//! note = "Read-only review."
//! ```
//!
//! # Only the person sets it
//!
//! A mode is read from the person's `senate.toml` when a session is
//! launched ([`ReviewModes::resolve`]) and from nowhere else: no IPC request
//! and no MCP tool carries one, so an agent that may start sessions (a
//! chair, the Speaker's desk) cannot choose how freely they run. The person
//! changes it in the file, in the app's Settings, or with `senate session
//! review-mode`, which the daemon serves to the person's own terminal only
//! ([`crate::ipc::Request::SetReviewMode`]).
//!
//! The modes that skip review altogether (`bypassPermissions`,
//! `--dangerously-skip-permissions`,
//! `--dangerously-bypass-approvals-and-sandbox`, `-a never`) are not modes
//! here, and nothing in this module produces one.
//!
//! # What each runtime is told
//!
//! | mode           | Claude Code                     | agy                   | Codex (app-server thread)                           |
//! |----------------|---------------------------------|-----------------------|-----------------------------------------------------|
//! | `plan`         | `--permission-mode=plan`        | `--mode=plan`         | `on-request`, `read-only`, reviewer `user`          |
//! | `manual`       | `--permission-mode=manual`      | no flag (agy asks)    | `untrusted`, `workspace-write`, reviewer `user`     |
//! | `accept_edits` | `--permission-mode=acceptEdits` | `--mode=accept-edits` | as `manual`, with a warning: Codex has no such split |
//! | `auto`         | `--permission-mode=auto`        | `--mode=auto`         | `on-request`, `workspace-write`, reviewer `auto_review` |
//!
//! Unset, nothing is passed and each runtime keeps its own default.
//!
//! Hosted Codex is told on its app-server thread, not on its terminal's
//! command line ([`CodexReview`]): the daemon creates and loads the thread
//! before the terminal resumes it, the app-server ignores the overrides of
//! a `thread/resume` for a thread already loaded (so `codex resume -s … -a
//! …` would change nothing), and the terminal then follows the thread's
//! settings rather than its own configuration, on the turns a person types
//! too. Codex's `untrusted` asks before every edit and every command but a
//! plain read, which is `manual`; `on-request` in a `workspace-write`
//! sandbox edits and runs inside the project unasked, so it is `auto`'s
//! (with Codex's reviewer deciding what leaves the sandbox) and never
//! `manual`'s. A thread that reports no review at all where a mode was
//! asked is not started. Checked against Codex 0.172.0.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::ipc::HostedRuntime;

/// How much a hosted session does unasked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[cfg_attr(feature = "clap", value(rename_all = "snake_case"))]
#[serde(rename_all = "snake_case")]
pub enum ReviewMode {
    /// Read and plan only: nothing is edited or run.
    Plan,
    /// Ask before every edit and every command.
    Manual,
    /// Edit files unasked; ask before commands.
    AcceptEdits,
    /// The runtime's own automatic review decides what needs asking.
    Auto,
}

impl ReviewMode {
    pub const ALL: [Self; 4] = [Self::Plan, Self::Manual, Self::AcceptEdits, Self::Auto];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Manual => "manual",
            Self::AcceptEdits => "accept_edits",
            Self::Auto => "auto",
        }
    }

    /// Claude Code's `--permission-mode`.
    fn claude(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Manual => "manual",
            Self::AcceptEdits => "acceptEdits",
            Self::Auto => "auto",
        }
    }

    /// agy's `--mode`; `None` for the mode agy runs in with no flag.
    fn agy(self) -> Option<&'static str> {
        match self {
            Self::Plan => Some("plan"),
            Self::Manual => None,
            Self::AcceptEdits => Some("accept-edits"),
            Self::Auto => Some("auto"),
        }
    }

    /// What Codex's app-server thread is set to.
    pub(crate) fn codex(self) -> CodexReview {
        let (approval_policy, sandbox, reviewer) = match self {
            Self::Plan => ("on-request", CodexSandbox::ReadOnly, "user"),
            Self::Manual | Self::AcceptEdits => ("untrusted", CodexSandbox::WorkspaceWrite, "user"),
            Self::Auto => ("on-request", CodexSandbox::WorkspaceWrite, "auto_review"),
        };
        CodexReview {
            mode: self,
            approval_policy,
            sandbox,
            approvals_reviewer: reviewer,
        }
    }

    /// The flags a hosted terminal of `runtime` is started with. None for
    /// Codex, which is told on its thread, and for ACP, which has its own
    /// `permission_mode`.
    pub(crate) fn runtime_args(self, runtime: HostedRuntime) -> Vec<String> {
        match runtime {
            HostedRuntime::Claude => vec![format!("--permission-mode={}", self.claude())],
            HostedRuntime::Agy => self
                .agy()
                .map(|mode| format!("--mode={mode}"))
                .into_iter()
                .collect(),
            HostedRuntime::Codex | HostedRuntime::Acp => Vec::new(),
        }
    }

    /// What `runtime` cannot tell apart, for the launch's warnings: the
    /// session runs, in the nearest mode the runtime has.
    pub(crate) fn fit_warning(self, runtime: HostedRuntime) -> Option<String> {
        (runtime == HostedRuntime::Codex && self == Self::AcceptEdits).then(|| {
            "codex has no accept_edits review mode (it does not approve edits apart from \
             commands); running as manual"
                .to_owned()
        })
    }
}

impl std::fmt::Display for ReviewMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ReviewMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|mode| mode.as_str() == s)
            .ok_or_else(|| {
                format!(
                    "unknown review mode {s:?}; use one of: {}",
                    Self::ALL.map(Self::as_str).join(", ")
                )
            })
    }
}

use senate_host::harness::codex::client::CodexSandbox;

/// A review mode as Codex's app-server takes it. The approval policy is
/// `untrusted` (ask before every edit and every command that is not a
/// plain read) or `on-request` (work inside the sandbox, ask to leave it),
/// never `never`: that is a permission skip, not a review mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CodexReview {
    pub(crate) mode: ReviewMode,
    pub(crate) approval_policy: &'static str,
    pub(crate) sandbox: CodexSandbox,
    pub(crate) approvals_reviewer: &'static str,
}

impl From<CodexReview> for senate_host::harness::codex::client::Review {
    fn from(review: CodexReview) -> Self {
        Self {
            approval_policy: review.approval_policy,
            sandbox: review.sandbox,
            approvals_reviewer: review.approvals_reviewer,
        }
    }
}

/// `[review_mode]` in `senate.toml`: the person's defaults for hosted
/// sessions. A key this version does not know is refused rather than
/// ignored, so a misspelt runtime never leaves its sessions freer than the
/// person meant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewModes {
    /// Every hosted `claude`, `agy` and `codex` session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<ReviewMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude: Option<ReviewMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<ReviewMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy: Option<ReviewMode>,
}

impl ReviewModes {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// The default set for `runtime` alone; ACP has none.
    pub fn for_runtime(&self, runtime: HostedRuntime) -> Option<ReviewMode> {
        match runtime {
            HostedRuntime::Claude => self.claude,
            HostedRuntime::Codex => self.codex,
            HostedRuntime::Agy => self.agy,
            HostedRuntime::Acp => None,
        }
    }

    /// The mode a session of `runtime` launches in: its profile's, else the
    /// runtime's default, else the machine's; `None` leaves the runtime its
    /// own. An ACP session takes none (its profile's `permission_mode` is
    /// its own setting).
    pub fn resolve(
        &self,
        runtime: HostedRuntime,
        profile: Option<ReviewMode>,
    ) -> Option<ReviewMode> {
        if runtime == HostedRuntime::Acp {
            return None;
        }
        profile.or(self.for_runtime(runtime)).or(self.default)
    }

    /// The `[review_mode]` table the file at `path` has now; `None` when
    /// there is no file. Only that table is read, as the launch profiles
    /// are ([`crate::config::BridgeConfig::profiles_at`]): the daemon asks at
    /// each launch, so a change needs no restart. A table that does not
    /// parse is an error, never the defaults.
    pub fn at(path: &Path) -> Result<Option<Self>, String> {
        #[derive(Deserialize)]
        struct File {
            #[serde(default)]
            review_mode: ReviewModes,
        }
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("reading {}: {e}", path.display())),
        };
        toml::from_str::<File>(&text)
            .map(|file| Some(file.review_mode))
            .map_err(|e| format!("parsing [review_mode] in {}: {e}", path.display()))
    }
}

/// Which review mode of `senate.toml` a change is to: a profile's, a
/// runtime's default, or (neither named) the machine's default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewScope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<HostedRuntime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

impl ReviewScope {
    /// The key in the file, for people.
    pub fn key(&self) -> String {
        match (&self.profile, self.runtime) {
            (Some(profile), _) => format!("[profiles.{profile}] review_mode"),
            (None, Some(runtime)) => format!(
                "[review_mode] {}",
                crate::session::Runtime::from(runtime).as_str()
            ),
            (None, None) => "[review_mode] default".to_owned(),
        }
    }

    /// Set the mode at this scope in the file at `path` (`None` removes the
    /// key), leaving the rest of the file as it is. The result is checked
    /// the way a launch reads it before anything is written.
    pub fn set_at(&self, path: &Path, mode: Option<ReviewMode>) -> Result<(), String> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!("no configuration at {}", path.display()));
            }
            Err(e) => return Err(format!("reading {}: {e}", path.display())),
        };
        let edited = self.edit(&text, mode)?;
        if edited == text {
            return Ok(());
        }
        crate::install::replace_file(path, &edited, Some(0o600))
            .map_err(|e| format!("writing {}: {e}", path.display()))
    }

    fn edit(&self, text: &str, mode: Option<ReviewMode>) -> Result<String, String> {
        let mut doc: toml_edit::DocumentMut = text
            .parse()
            .map_err(|e: toml_edit::TomlError| format!("parsing the configuration: {e}"))?;
        let (table, key) = match (&self.profile, self.runtime) {
            (Some(_), Some(_)) => {
                return Err("name a runtime or a profile, not both".to_owned());
            }
            (Some(name), None) => {
                let profile = doc
                    .get_mut("profiles")
                    .and_then(toml_edit::Item::as_table_like_mut)
                    .and_then(|profiles| profiles.get_mut(name))
                    .and_then(toml_edit::Item::as_table_like_mut)
                    .ok_or_else(|| {
                        format!("unknown launch profile {name:?}; see senate session profiles")
                    })?;
                (profile, "review_mode")
            }
            (None, Some(HostedRuntime::Acp)) => {
                return Err(
                    "acp takes no review mode; an ACP profile sets its own permission_mode"
                        .to_owned(),
                );
            }
            (None, runtime) => {
                if mode.is_some() && !doc.contains_key("review_mode") {
                    doc["review_mode"] = toml_edit::Item::Table(toml_edit::Table::new());
                }
                let key = runtime.map_or("default", |runtime| {
                    crate::session::Runtime::from(runtime).as_str()
                });
                match doc
                    .get_mut("review_mode")
                    .map(|item| item.as_table_like_mut().ok_or("review_mode is not a table"))
                    .transpose()?
                {
                    Some(table) => (table, key),
                    // Nothing set, and nothing to remove.
                    None => return Ok(text.to_owned()),
                }
            }
        };
        match mode {
            Some(mode) => {
                table.insert(key, toml_edit::value(mode.as_str()));
            }
            None => {
                table.remove(key);
            }
        }
        if doc
            .get("review_mode")
            .and_then(toml_edit::Item::as_table_like)
            .is_some_and(toml_edit::TableLike::is_empty)
        {
            doc.remove("review_mode");
        }
        let edited = doc.to_string();
        // What a launch would read of it: the table and every profile.
        #[derive(Deserialize)]
        struct Check {
            #[serde(default)]
            #[allow(dead_code)]
            review_mode: ReviewModes,
        }
        toml::from_str::<Check>(&edited).map_err(|e| e.to_string())?;
        crate::config::BridgeConfig::profiles_in(&edited).map_err(|e| e.to_string())?;
        Ok(edited)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNTIMES: [HostedRuntime; 3] = [
        HostedRuntime::Claude,
        HostedRuntime::Agy,
        HostedRuntime::Codex,
    ];

    #[test]
    fn modes_are_named_as_the_file_names_them() {
        for mode in ReviewMode::ALL {
            assert_eq!(
                serde_json::to_value(mode).unwrap(),
                serde_json::json!(mode.as_str())
            );
            assert_eq!(mode.as_str().parse::<ReviewMode>().unwrap(), mode);
            assert_eq!(mode.to_string(), mode.as_str());
        }
        let error = "bypassPermissions".parse::<ReviewMode>().unwrap_err();
        assert!(
            error.contains("plan, manual, accept_edits, auto"),
            "{error}"
        );
    }

    /// A mode that skips review is no review mode: none parses as one, and
    /// no mode becomes one on any runtime.
    #[test]
    fn no_mode_skips_review() {
        for skip in [
            "bypassPermissions",
            "bypass_permissions",
            "dontAsk",
            "never",
            "yolo",
            "allow_all",
            "danger-full-access",
            "dangerously-skip-permissions",
        ] {
            assert!(skip.parse::<ReviewMode>().is_err(), "{skip}");
            assert!(
                toml::from_str::<ReviewModes>(&format!("default = {skip:?}")).is_err(),
                "{skip}"
            );
        }
        for mode in ReviewMode::ALL {
            for runtime in RUNTIMES {
                for arg in mode.runtime_args(runtime) {
                    let arg = arg.to_lowercase();
                    for word in ["bypass", "danger", "never", "dontask", "yolo", "skip"] {
                        assert!(!arg.contains(word), "{mode} on {runtime:?}: {arg}");
                    }
                }
            }
            let codex = mode.codex();
            assert!(matches!(codex.approval_policy, "untrusted" | "on-request"));
            assert_ne!(codex.sandbox.mode(), "danger-full-access");
            assert!(matches!(codex.approvals_reviewer, "user" | "auto_review"));
        }
    }

    #[test]
    fn each_runtime_is_told_in_its_own_words() {
        let args = |mode: ReviewMode, runtime| mode.runtime_args(runtime);
        use HostedRuntime::{Acp, Agy, Claude, Codex};
        use ReviewMode::{AcceptEdits, Auto, Manual, Plan};
        assert_eq!(args(Plan, Claude), ["--permission-mode=plan"]);
        assert_eq!(args(Manual, Claude), ["--permission-mode=manual"]);
        assert_eq!(args(AcceptEdits, Claude), ["--permission-mode=acceptEdits"]);
        assert_eq!(args(Auto, Claude), ["--permission-mode=auto"]);
        assert_eq!(args(Plan, Agy), ["--mode=plan"]);
        // agy asks by default: manual is the absence of a mode.
        assert!(args(Manual, Agy).is_empty());
        assert_eq!(args(AcceptEdits, Agy), ["--mode=accept-edits"]);
        assert_eq!(args(Auto, Agy), ["--mode=auto"]);
        for mode in ReviewMode::ALL {
            // Codex is told on its thread; ACP has its own permission mode.
            assert!(args(mode, Codex).is_empty());
            assert!(args(mode, Acp).is_empty());
        }
        let codex = |mode: ReviewMode| {
            let review = mode.codex();
            (
                review.approval_policy,
                review.sandbox.mode(),
                review.approvals_reviewer,
            )
        };
        assert_eq!(codex(Plan), ("on-request", "read-only", "user"));
        assert_eq!(codex(Manual), ("untrusted", "workspace-write", "user"));
        assert_eq!(codex(AcceptEdits), codex(Manual));
        assert_eq!(
            codex(Auto),
            ("on-request", "workspace-write", "auto_review")
        );
        // Only Codex's accept_edits is fitted, and says so.
        for mode in ReviewMode::ALL {
            for runtime in [Claude, Agy, Codex, Acp] {
                assert_eq!(
                    mode.fit_warning(runtime).is_some(),
                    (mode, runtime) == (AcceptEdits, Codex),
                    "{mode} on {runtime:?}"
                );
            }
        }
    }

    #[test]
    fn a_profile_wins_over_the_runtime_which_wins_over_the_default() {
        let modes: ReviewModes = toml::from_str("default = \"manual\"\ncodex = \"plan\"").unwrap();
        use HostedRuntime::{Acp, Agy, Claude, Codex};
        use ReviewMode::{Auto, Manual, Plan};
        assert_eq!(modes.resolve(Codex, Some(Auto)), Some(Auto));
        assert_eq!(modes.resolve(Codex, None), Some(Plan));
        assert_eq!(modes.resolve(Claude, None), Some(Manual));
        assert_eq!(modes.resolve(Agy, None), Some(Manual));
        assert_eq!(modes.resolve(Claude, Some(Plan)), Some(Plan));
        // Nothing set: the runtime's own default.
        assert_eq!(ReviewModes::default().resolve(Claude, None), None);
        assert!(ReviewModes::default().is_empty());
        assert!(!modes.is_empty());
        // ACP has its own permission mode and takes none of these.
        assert_eq!(modes.resolve(Acp, None), None);
        assert_eq!(modes.resolve(Acp, Some(Plan)), None);
    }

    #[test]
    fn the_table_is_read_fresh_and_strictly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("senate.toml");
        assert_eq!(ReviewModes::at(&path), Ok(None));
        // Nothing else in the file has to be complete or known.
        std::fs::write(&path, "[companion]\nunknown_here = 1\n").unwrap();
        assert_eq!(ReviewModes::at(&path), Ok(Some(ReviewModes::default())));
        std::fs::write(&path, "[review_mode]\ndefault = \"plan\"\nagy = \"auto\"\n").unwrap();
        let modes = ReviewModes::at(&path).unwrap().unwrap();
        assert_eq!(modes.default, Some(ReviewMode::Plan));
        assert_eq!(modes.agy, Some(ReviewMode::Auto));
        // An edit is seen by the next read: no restart.
        std::fs::write(&path, "[review_mode]\ndefault = \"auto\"\n").unwrap();
        assert_eq!(
            ReviewModes::at(&path).unwrap().unwrap().default,
            Some(ReviewMode::Auto)
        );
        // A mistake is an error, never the runtime's default.
        for bad in [
            "[review_mode]\ndefault = \"bypassPermissions\"\n",
            "[review_mode]\ncluade = \"plan\"\n",
            "[review_mode]\nacp = \"plan\"\n",
            "review_mode = \"plan\"\n",
        ] {
            std::fs::write(&path, bad).unwrap();
            let error = ReviewModes::at(&path).unwrap_err();
            assert!(error.contains("[review_mode]"), "{bad}: {error}");
        }
    }

    #[test]
    fn a_change_touches_only_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("senate.toml");
        let original = "# mine\nperson = \"alice\" # me\n\n[profiles.review]\n# read-only\nruntime = \"claude\"\nnote = \"Review.\"\n\n[profiles.oc]\nruntime = \"acp\"\nnote = \"ACP.\"\n";
        std::fs::write(&path, original).unwrap();
        let default = ReviewScope::default();
        let runtime = |runtime| ReviewScope {
            runtime: Some(runtime),
            profile: None,
        };
        let profile = |name: &str| ReviewScope {
            runtime: None,
            profile: Some(name.to_owned()),
        };
        // Removing what is not set writes nothing.
        default.set_at(&path, None).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        default.set_at(&path, Some(ReviewMode::Manual)).unwrap();
        runtime(HostedRuntime::Codex)
            .set_at(&path, Some(ReviewMode::Plan))
            .unwrap();
        profile("review")
            .set_at(&path, Some(ReviewMode::Plan))
            .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("# mine\nperson = \"alice\" # me\n"),
            "{text}"
        );
        assert!(text.contains("# read-only\nruntime = \"claude\""), "{text}");
        let modes = ReviewModes::at(&path).unwrap().unwrap();
        assert_eq!(modes.default, Some(ReviewMode::Manual));
        assert_eq!(modes.codex, Some(ReviewMode::Plan));
        let profiles = crate::config::BridgeConfig::profiles_at(&path).unwrap();
        assert_eq!(profiles["review"].review_mode, Some(ReviewMode::Plan));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // Clearing every key leaves the file as it was.
        default.set_at(&path, None).unwrap();
        runtime(HostedRuntime::Codex).set_at(&path, None).unwrap();
        profile("review").set_at(&path, None).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        // What a launch would refuse is not written.
        let unknown = profile("nope")
            .set_at(&path, Some(ReviewMode::Plan))
            .unwrap_err();
        assert!(unknown.contains("unknown launch profile"), "{unknown}");
        let acp = profile("oc")
            .set_at(&path, Some(ReviewMode::Plan))
            .unwrap_err();
        assert!(acp.contains("permission_mode"), "{acp}");
        let acp = runtime(HostedRuntime::Acp)
            .set_at(&path, Some(ReviewMode::Plan))
            .unwrap_err();
        assert!(acp.contains("acp takes no review mode"), "{acp}");
        let both = ReviewScope {
            runtime: Some(HostedRuntime::Claude),
            profile: Some("review".into()),
        }
        .set_at(&path, Some(ReviewMode::Plan))
        .unwrap_err();
        assert!(both.contains("not both"), "{both}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(
            default
                .set_at(&dir.path().join("none.toml"), Some(ReviewMode::Plan))
                .is_err()
        );
    }
}
