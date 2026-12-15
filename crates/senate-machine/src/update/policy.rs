//! The `[update]` policy in force.
//!
//! `senate.toml` is writable by every hosted coding agent (they run as
//! the same user), so `[update]` is a request, not the authority. The
//! authority is the policy a local person last confirmed, kept in
//! `state.db` (`update_policy`), `off` until they confirm anything. What
//! is in force is each setting at the lower of the two:
//!
//! - **Raising** (`off` to `notify` or `auto`, `notify` to `auto`, or
//!   `remote` to `true`) waits at the confirmed level, with the file's
//!   policy surfaced as [`UpdatePolicyStatus::pending_confirmation`],
//!   until a local person confirms it ([`confirm_update_policy`], behind
//!   `update_policy_confirm`: Touch ID or the person's own terminal, never
//!   an agent, never over SSH).
//! - **Lowering** applies at once, and is recorded as the confirmed policy
//!   too ([`resolve_update_policy`]), so putting the file back up later
//!   needs the person again.
//!
//! Then the install clamps it: `auto` and `remote` only on an official
//! Developer ID signed macOS install (team `C9389K29F8`). Anywhere else
//! (Linux, Windows, a Homebrew or Cargo install, a `self-built` build, or
//! `[security] unsafe_allow_mixed_app`) `auto` becomes `notify` and
//! `remote` becomes `false`, with the [`ClampReason`].

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub use crate::config::{UpdateConfig, UpdateMode};
use crate::paths::Paths;

/// Why the install allows less than the policy: `auto` became `notify`,
/// and `remote` became `false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClampReason {
    /// Not macOS: there is no signer to check a release against.
    NotMacos,
    /// A `self-built` build.
    SelfBuilt,
    /// `[security] unsafe_allow_mixed_app`.
    UnsafeMixedApp,
    /// Homebrew's: `brew upgrade` updates it.
    Homebrew,
    /// Cargo's: `cargo install` updates it.
    Cargo,
    /// The running program is not signed with Senate's Developer ID.
    NotDeveloperId,
}

impl ClampReason {
    pub fn describe(self) -> &'static str {
        match self {
            Self::NotMacos => {
                "automatic and remote updates need a release signed with Senate's Developer ID, which only macOS checks; this machine is held to notify"
            }
            Self::SelfBuilt => {
                "a self-built Senate is not updated automatically or remotely; it is held to notify"
            }
            Self::UnsafeMixedApp => {
                "[security] unsafe_allow_mixed_app is set, so automatic and remote updates are off; this machine is held to notify"
            }
            Self::Homebrew => {
                "Homebrew manages this Senate (brew upgrade senate); it is held to notify"
            }
            Self::Cargo => {
                "Cargo manages this Senate (cargo install senate senated); it is held to notify"
            }
            Self::NotDeveloperId => {
                "this Senate is not signed with Senate's Developer ID (team C9389K29F8); it is held to notify"
            }
        }
    }
}

/// What the install is, as far as the update policy cares.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallFacts {
    pub macos: bool,
    /// The running program satisfies Senate's Developer ID requirement
    /// (Apple anchor, team `C9389K29F8`).
    pub developer_id: bool,
    pub self_built: bool,
    pub unsafe_mixed_app: bool,
    pub homebrew: bool,
    pub cargo: bool,
}

impl InstallFacts {
    /// An official Developer ID signed macOS install: the only one allowed
    /// `auto` and `remote`.
    pub const OFFICIAL_MACOS: Self = Self {
        macos: true,
        developer_id: true,
        self_built: false,
        unsafe_mixed_app: false,
        homebrew: false,
        cargo: false,
    };

    /// Why this install may not update unattended or remotely: `None` for
    /// an official one.
    pub fn clamp_reason(&self) -> Option<ClampReason> {
        if !self.macos {
            Some(ClampReason::NotMacos)
        } else if self.self_built {
            Some(ClampReason::SelfBuilt)
        } else if self.unsafe_mixed_app {
            Some(ClampReason::UnsafeMixedApp)
        } else if self.homebrew {
            Some(ClampReason::Homebrew)
        } else if self.cargo {
            Some(ClampReason::Cargo)
        } else if !self.developer_id {
            Some(ClampReason::NotDeveloperId)
        } else {
            None
        }
    }

    /// The facts of the running program `exe` for the Senate home `home`.
    pub fn detect(home: &Path, exe: &Path) -> Self {
        let exe = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
        let cellar = std::env::var_os("HOMEBREW_CELLAR").map(PathBuf::from);
        let cargo_bin = cargo_bin_dir();
        Self {
            macos: cfg!(target_os = "macos"),
            developer_id: running_developer_id(),
            self_built: crate::app_confirmation::SELF_BUILT,
            unsafe_mixed_app: crate::app_confirmation::unsafe_mixed_app_at(home),
            homebrew: homebrew_managed(&exe, cellar.as_deref()),
            cargo: cargo_managed(&exe, cargo_bin.as_deref()),
        }
    }

    /// [`Self::detect`] for this process.
    pub fn current(home: &Path) -> Self {
        match std::env::current_exe() {
            Ok(exe) => Self::detect(home, &exe),
            Err(_) => Self::default(),
        }
    }
}

/// Whether this process is signed with Senate's Developer ID.
fn running_developer_id() -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::app_confirmation::macos::running_developer_id()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// The update policy in force, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatePolicyStatus {
    /// `[update]` in `senate.toml`.
    pub configured: UpdateConfig,
    /// What a local person last confirmed (`state.db`).
    pub accepted: UpdateConfig,
    /// In force: the lower of the two, clamped by the install.
    pub effective: UpdateConfig,
    /// The file asks for more than was confirmed: what a local person is
    /// asked to confirm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_confirmation: Option<UpdateConfig>,
    /// Why the install held `effective` below the policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clamp_reason: Option<ClampReason>,
    /// `[update]` did not parse: `configured` is then `off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_error: Option<String>,
    /// This install may update unattended or on its control plane's word
    /// at all, whatever the policy says: an official Developer ID signed
    /// macOS install.
    #[serde(default)]
    pub capable: bool,
}

/// The same thing, by the name the policy's callers use.
pub type EffectiveUpdatePolicy = UpdatePolicyStatus;

/// The policy in force for `configured` (the file) and `accepted` (the
/// person's), on an install with `facts`. Pure.
pub fn effective_policy(
    configured: UpdateConfig,
    accepted: UpdateConfig,
    facts: &InstallFacts,
) -> UpdatePolicyStatus {
    let mut effective = configured.meet(accepted);
    let clamp_reason = facts.clamp_reason();
    if clamp_reason.is_some() {
        effective = effective.meet(UpdateConfig {
            mode: UpdateMode::Notify,
            remote: false,
        });
    }
    UpdatePolicyStatus {
        configured,
        accepted,
        effective,
        pending_confirmation: configured.exceeds(accepted).then_some(configured),
        clamp_reason: clamp_reason.filter(|_| {
            configured.meet(accepted).mode == UpdateMode::Auto || configured.meet(accepted).remote
        }),
        config_error: None,
        capable: clamp_reason.is_none(),
    }
}

const TABLE: &str = "CREATE TABLE IF NOT EXISTS update_policy(
    id INTEGER PRIMARY KEY CHECK(id = 1), record BLOB NOT NULL
)";

/// The policy a local person last confirmed: [`UpdateConfig::OFF`] when
/// none was, or it cannot be read.
pub fn accepted_update_policy(home: &Path) -> UpdateConfig {
    let database = Paths::new(home).state_db();
    let Ok(connection) =
        rusqlite::Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return UpdateConfig::OFF;
    };
    if connection.busy_timeout(Duration::from_millis(200)).is_err() {
        return UpdateConfig::OFF;
    }
    connection
        .query_row("SELECT record FROM update_policy WHERE id = 1", [], |row| {
            row.get::<_, Vec<u8>>(0)
        })
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or(UpdateConfig::OFF)
}

/// Record `policy` as the one a local person confirmed. Only for a
/// verified local person ([`confirm_update_policy`]), or to lower it.
pub fn accept_update_policy(home: &Path, policy: UpdateConfig) -> anyhow::Result<()> {
    let database = Paths::new(home).state_db();
    let connection = rusqlite::Connection::open(database)?;
    connection.busy_timeout(Duration::from_secs(2))?;
    connection.execute_batch(TABLE)?;
    connection.execute(
        "INSERT INTO update_policy (id, record) VALUES (1, ?)
         ON CONFLICT(id) DO UPDATE SET record = excluded.record",
        [serde_json::to_vec(&policy)?],
    )?;
    Ok(())
}

/// The policy in force for `configured` on `home`: lowering below what
/// was confirmed is recorded as confirmed at once, so it sticks.
pub fn resolve_update_policy(
    home: &Path,
    configured: UpdateConfig,
    facts: &InstallFacts,
) -> anyhow::Result<UpdatePolicyStatus> {
    let mut accepted = accepted_update_policy(home);
    let lowered = accepted.meet(configured);
    if lowered != accepted {
        accept_update_policy(home, lowered)?;
        accepted = lowered;
    }
    Ok(effective_policy(configured, accepted, facts))
}

/// The policy in force on `home` now, from its `senate.toml`. An
/// `[update]` table that does not parse counts as `off`.
pub fn update_policy_status(
    home: &Path,
    facts: &InstallFacts,
) -> anyhow::Result<UpdatePolicyStatus> {
    let (configured, config_error) = match UpdateConfig::at(&Paths::new(home).config()) {
        Ok(configured) => (configured, None),
        Err(error) => (UpdateConfig::OFF, Some(error)),
    };
    let mut status = resolve_update_policy(home, configured, facts)?;
    status.config_error = config_error;
    Ok(status)
}

/// A verified local person confirms the `[update]` policy in
/// `senate.toml`: it becomes the confirmed one. Refused when the file does
/// not parse, or no longer says what the person was shown (`expected`).
pub fn confirm_update_policy(
    home: &Path,
    expected: Option<UpdateConfig>,
    facts: &InstallFacts,
) -> anyhow::Result<UpdatePolicyStatus> {
    let configured =
        UpdateConfig::at(&Paths::new(home).config()).map_err(|error| anyhow::anyhow!(error))?;
    if let Some(expected) = expected {
        anyhow::ensure!(
            expected == configured,
            "[update] in senate.toml changed while waiting for confirmation; nothing was confirmed"
        );
    }
    accept_update_policy(home, configured)?;
    Ok(effective_policy(configured, configured, facts))
}

/// Whether `exe` (canonical) is a file Homebrew manages: under a Cellar,
/// the standard ones or `cellar` (`HOMEBREW_CELLAR`).
pub fn homebrew_managed(exe: &Path, cellar: Option<&Path>) -> bool {
    const CELLARS: [&str; 3] = [
        "/opt/homebrew/Cellar",
        "/usr/local/Cellar",
        "/home/linuxbrew/.linuxbrew/Cellar",
    ];
    CELLARS
        .iter()
        .map(Path::new)
        .chain(cellar)
        .any(|cellar| exe.starts_with(cellar))
}

/// Where Cargo installs binaries: `$CARGO_HOME/bin`, else `~/.cargo/bin`.
pub fn cargo_bin_dir() -> Option<PathBuf> {
    match std::env::var_os("CARGO_HOME").filter(|home| !home.is_empty()) {
        Some(home) => Some(PathBuf::from(home).join("bin")),
        None => dirs::home_dir().map(|home| home.join(".cargo").join("bin")),
    }
}

/// Whether `exe` is a binary Cargo installed: it lives in `cargo_bin`
/// (both compared canonical).
pub fn cargo_managed(exe: &Path, cargo_bin: Option<&Path>) -> bool {
    let Some(bin) = cargo_bin.and_then(|bin| bin.canonicalize().ok()) else {
        return false;
    };
    exe.canonicalize()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .is_some_and(|dir| dir == bin)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const OFF: UpdateConfig = UpdateConfig::OFF;
    const NOTIFY: UpdateConfig = UpdateConfig {
        mode: UpdateMode::Notify,
        remote: false,
    };
    const AUTO: UpdateConfig = UpdateConfig {
        mode: UpdateMode::Auto,
        remote: false,
    };
    const AUTO_REMOTE: UpdateConfig = UpdateConfig {
        mode: UpdateMode::Auto,
        remote: true,
    };
    const OFFICIAL: InstallFacts = InstallFacts::OFFICIAL_MACOS;

    fn home() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn write_config(home: &Path, text: &str) {
        std::fs::write(home.join("senate.toml"), text).unwrap();
    }

    #[test]
    fn update_is_off_by_default_everywhere() {
        assert_eq!(UpdateConfig::default(), OFF);
        assert_eq!(UpdateMode::default(), UpdateMode::Off);
        let dir = home();
        // No file, no table, an empty table: all off.
        assert_eq!(
            UpdateConfig::at(&dir.path().join("senate.toml")).unwrap(),
            OFF
        );
        write_config(dir.path(), "person = \"me\"\n");
        assert_eq!(
            UpdateConfig::at(&dir.path().join("senate.toml")).unwrap(),
            OFF
        );
        write_config(dir.path(), "person = \"me\"\n[update]\n");
        assert_eq!(
            UpdateConfig::at(&dir.path().join("senate.toml")).unwrap(),
            OFF
        );
        // Nothing was ever confirmed.
        assert_eq!(accepted_update_policy(dir.path()), OFF);
        let status = update_policy_status(dir.path(), &OFFICIAL).unwrap();
        assert_eq!(status.effective, OFF);
        assert_eq!(status.pending_confirmation, None);
        // A BridgeConfig without the table serializes without it.
        let config: crate::BridgeConfig = toml::from_str("person = \"me\"\n").unwrap();
        assert!(config.update.is_off());
        assert!(!toml::to_string(&config).unwrap().contains("[update]"));
    }

    #[test]
    fn the_update_table_takes_only_mode_and_remote() {
        let dir = home();
        let path = dir.path().join("senate.toml");
        write_config(dir.path(), "[update]\nmode = \"auto\"\nremote = true\n");
        assert_eq!(UpdateConfig::at(&path).unwrap(), AUTO_REMOTE);
        write_config(dir.path(), "[update]\nmode = \"notify\"\n");
        assert_eq!(UpdateConfig::at(&path).unwrap(), NOTIFY);
        for bad in [
            "[update]\nmode = \"always\"\n",
            "[update]\nmode = \"auto\"\nurl = \"https://evil.example\"\n",
            "[update]\nforce = true\n",
            "[update]\nremote = \"yes\"\n",
        ] {
            write_config(dir.path(), bad);
            assert!(UpdateConfig::at(&path).is_err(), "{bad}");
        }
        // A broken table is held off, with the reason.
        write_config(dir.path(), "[update]\nmode = \"auto\"\nmirror = \"x\"\n");
        let status = update_policy_status(dir.path(), &OFFICIAL).unwrap();
        assert_eq!(status.effective, OFF);
        assert!(status.config_error.is_some());
    }

    #[test]
    fn modes_are_ordered_off_notify_auto() {
        assert!(UpdateMode::Off < UpdateMode::Notify && UpdateMode::Notify < UpdateMode::Auto);
        assert_eq!(AUTO_REMOTE.meet(NOTIFY), NOTIFY);
        assert!(AUTO.exceeds(NOTIFY));
        assert!(
            UpdateConfig {
                mode: UpdateMode::Off,
                remote: true
            }
            .exceeds(AUTO)
        );
        assert!(!NOTIFY.exceeds(AUTO_REMOTE));
        assert!(!OFF.exceeds(OFF));
    }

    #[test]
    fn non_official_installs_are_clamped_to_notify_without_remote() {
        let cases = [
            (
                InstallFacts {
                    macos: false,
                    ..InstallFacts::default()
                },
                ClampReason::NotMacos,
            ),
            (
                InstallFacts {
                    self_built: true,
                    ..OFFICIAL
                },
                ClampReason::SelfBuilt,
            ),
            (
                InstallFacts {
                    unsafe_mixed_app: true,
                    ..OFFICIAL
                },
                ClampReason::UnsafeMixedApp,
            ),
            (
                InstallFacts {
                    homebrew: true,
                    ..OFFICIAL
                },
                ClampReason::Homebrew,
            ),
            (
                InstallFacts {
                    cargo: true,
                    ..OFFICIAL
                },
                ClampReason::Cargo,
            ),
            (
                InstallFacts {
                    developer_id: false,
                    ..OFFICIAL
                },
                ClampReason::NotDeveloperId,
            ),
        ];
        for (facts, reason) in cases {
            let status = effective_policy(AUTO_REMOTE, AUTO_REMOTE, &facts);
            assert_eq!(status.effective, NOTIFY, "{reason:?}");
            assert_eq!(status.clamp_reason, Some(reason));
            assert!(!status.capable);
            assert!(!reason.describe().is_empty());
            // Notify alone is not clamped, and needs no reason; the
            // install is still not capable.
            let notify = effective_policy(NOTIFY, NOTIFY, &facts);
            assert_eq!(notify.effective, NOTIFY);
            assert_eq!(notify.clamp_reason, None);
            assert!(!notify.capable);
        }
        let official = effective_policy(AUTO_REMOTE, AUTO_REMOTE, &OFFICIAL);
        assert_eq!(official.effective, AUTO_REMOTE);
        assert_eq!(official.clamp_reason, None);
        assert!(official.capable);
        assert!(effective_policy(OFF, OFF, &OFFICIAL).capable);
    }

    #[test]
    fn a_raise_waits_for_the_person_and_a_lowering_applies_at_once() {
        let dir = home();
        let home = dir.path();
        // An agent edits senate.toml up to auto + remote.
        write_config(home, "[update]\nmode = \"auto\"\nremote = true\n");
        let status = update_policy_status(home, &OFFICIAL).unwrap();
        assert_eq!(status.configured, AUTO_REMOTE);
        assert_eq!(status.accepted, OFF);
        assert_eq!(status.effective, OFF, "held at what the person confirmed");
        assert_eq!(status.pending_confirmation, Some(AUTO_REMOTE));

        // The person confirms notify only.
        write_config(home, "[update]\nmode = \"notify\"\n");
        let confirmed = confirm_update_policy(home, Some(NOTIFY), &OFFICIAL).unwrap();
        assert_eq!(confirmed.effective, NOTIFY);
        assert_eq!(accepted_update_policy(home), NOTIFY);

        // Raised again in the file: held at notify.
        write_config(home, "[update]\nmode = \"auto\"\nremote = true\n");
        let status = update_policy_status(home, &OFFICIAL).unwrap();
        assert_eq!(status.effective, NOTIFY);
        assert_eq!(status.pending_confirmation, Some(AUTO_REMOTE));
        // A confirmation of what the person was not shown is refused.
        assert!(confirm_update_policy(home, Some(NOTIFY), &OFFICIAL).is_err());
        assert_eq!(accepted_update_policy(home), NOTIFY);
        let confirmed = confirm_update_policy(home, Some(AUTO_REMOTE), &OFFICIAL).unwrap();
        assert_eq!(confirmed.effective, AUTO_REMOTE);
        assert_eq!(confirmed.pending_confirmation, None);

        // Lowered in the file: in force at once, and recorded, so putting
        // it back up needs the person again.
        write_config(home, "[update]\nmode = \"notify\"\n");
        let status = update_policy_status(home, &OFFICIAL).unwrap();
        assert_eq!(status.effective, NOTIFY);
        assert_eq!(status.pending_confirmation, None);
        assert_eq!(accepted_update_policy(home), NOTIFY);
        write_config(home, "[update]\nmode = \"auto\"\nremote = true\n");
        let status = update_policy_status(home, &OFFICIAL).unwrap();
        assert_eq!(status.effective, NOTIFY);
        assert_eq!(status.pending_confirmation, Some(AUTO_REMOTE));

        // Removing the table turns it all off.
        write_config(home, "person = \"me\"\n");
        let status = update_policy_status(home, &OFFICIAL).unwrap();
        assert_eq!(status.effective, OFF);
        assert_eq!(accepted_update_policy(home), OFF);
    }

    #[test]
    fn a_confirmed_policy_is_still_clamped_on_a_non_official_install() {
        let dir = home();
        write_config(dir.path(), "[update]\nmode = \"auto\"\nremote = true\n");
        let linux = InstallFacts::default();
        let confirmed = confirm_update_policy(dir.path(), None, &linux).unwrap();
        assert_eq!(confirmed.accepted, AUTO_REMOTE);
        assert_eq!(confirmed.effective, NOTIFY);
        assert_eq!(confirmed.clamp_reason, Some(ClampReason::NotMacos));
    }
}
