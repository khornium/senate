//! What an update did and is doing: `<home>/update-state.json`, and the
//! replies of `update_status` and `update_apply`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::policy::UpdatePolicyStatus;

/// `<home>/update-state.json`.
pub const STATE_FILE: &str = "update-state.json";
/// `<home>/update.lock`: held for the whole of an update transaction.
pub const LOCK_FILE: &str = "update.lock";
/// `<home>/update/`: downloads and the previous programs.
pub const UPDATE_DIR: &str = "update";
/// `<home>/update/prev/`: the programs an update replaced, for rollback.
pub const PREVIOUS_DIR: &str = "prev";

/// When a version was first seen as the latest release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirstSeen {
    pub version: String,
    /// Unix seconds, by this machine's clock.
    pub seen_at: i64,
}

/// Where an update stands.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum UpdatePhase {
    /// Nothing to do, or nothing known.
    #[default]
    Idle,
    /// A newer release is known, not yet installed.
    Available { version: String },
    /// Downloaded and verified; nothing installed was changed yet.
    Staged { version: String },
    /// Installed: the programs were replaced and the daemon pin moved, but
    /// the running daemon is still the old one until it restarts. No other
    /// update starts until it does ([`UpdateStateRecord::settle_after_restart`]).
    Swapped {
        version: String,
        /// The CDHash (hex) of the daemon that was running when the swap
        /// happened, kept accepted until the new one runs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior_daemon_cdhash: Option<String>,
        /// A verified `Senate.app` staged beside `/Applications/Senate.app`
        /// while the app ran: it is moved into place when the app quits.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        staged_app_path: Option<PathBuf>,
    },
    /// The last attempt failed; nothing installed was left half changed.
    Failed { version: String, error: String },
}

impl UpdatePhase {
    /// `idle`, `available`, `staged`, `swapped` or `failed`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Available { .. } => "available",
            Self::Staged { .. } => "staged",
            Self::Swapped { .. } => "swapped",
            Self::Failed { .. } => "failed",
        }
    }

    pub fn version(&self) -> Option<&str> {
        match self {
            Self::Idle => None,
            Self::Available { version }
            | Self::Staged { version }
            | Self::Swapped { version, .. }
            | Self::Failed { version, .. } => Some(version),
        }
    }
}

/// `<home>/update-state.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStateRecord {
    /// The highest version this machine ever ran after an update settled:
    /// an unattended or remote update never goes to it or below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high_water_version: Option<String>,
    /// The latest release, and when it was first seen as latest: the start
    /// of its soak window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_seen: Option<FirstSeen>,
    #[serde(default)]
    pub phase: UpdatePhase,
    /// Where the programs the last update replaced were kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_dir: Option<PathBuf>,
    /// When a release was last looked for, Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<i64>,
}

impl UpdateStateRecord {
    pub fn path(home: &Path) -> PathBuf {
        home.join(STATE_FILE)
    }

    /// The record in `home`: empty when there is none. A record that does
    /// not parse is an error, so nothing is decided on a guess.
    pub fn load(home: &Path) -> anyhow::Result<Self> {
        let path = Self::path(home);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| anyhow::anyhow!("{}: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(anyhow::anyhow!("reading {}: {error}", path.display())),
        }
    }

    /// Write the record to `home`, whole: a new file renamed over the old.
    pub fn save(&self, home: &Path) -> anyhow::Result<()> {
        use std::io::Write as _;
        let mut file = tempfile::NamedTempFile::new_in(home)?;
        serde_json::to_writer_pretty(&mut file, self)?;
        file.write_all(b"\n")?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(Self::path(home))?;
        Ok(())
    }
}

/// Whether release `candidate` (`0.38.0`, `v0.38.0`) is newer than
/// `current`, without the release engine: plain `major.minor.patch`
/// only. A prerelease or anything else that does not read so is never
/// newer, so nothing is offered on a guess.
pub fn newer_release(candidate: &str, current: &str) -> bool {
    fn triple(text: &str) -> Option<(u64, u64, u64)> {
        let text = text.trim();
        let text = text.strip_prefix('v').unwrap_or(text);
        let mut parts = text.split('.');
        let parsed = (
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        );
        parts.next().is_none().then_some(parsed)
    }
    let current = current.split(['-', '+']).next().unwrap_or_default();
    matches!((triple(candidate), triple(current)), (Some(c), Some(r)) if c > r)
}

/// `update_status`: what is installed, what is known, and what the
/// policy allows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatusReply {
    pub current_version: String,
    /// The latest release this machine knows of (from its last check).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    /// `latest_version` is newer than `current_version`.
    #[serde(default)]
    pub update_available: bool,
    pub policy: UpdatePolicyStatus,
    pub state: UpdateStateRecord,
}

/// `update_apply`: what was started or done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateApplyReply {
    /// The version installed or being installed.
    pub version: String,
    pub phase: UpdatePhase,
    /// The daemon must restart to run it.
    #[serde(default)]
    pub restart_required: bool,
    /// A `Senate.app` was staged while it ran: it is replaced when it quits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_app_path: Option<PathBuf>,
    /// What else to know (warnings included), one line each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_newer_release_is_newer() {
        assert!(newer_release("0.38.0", "0.37.2"));
        assert!(newer_release("v0.10.0", "0.9.9"));
        assert!(newer_release("1.0.0", "0.99.0-rc.1"));
        assert!(!newer_release("0.37.2", "0.37.2"));
        assert!(!newer_release("0.36.0", "0.37.2"));
        assert!(!newer_release("0.38.0-rc.1", "0.37.2"), "a prerelease");
        assert!(!newer_release("latest", "0.37.2"));
        assert!(!newer_release("0.38", "0.37.2"));
    }

    #[test]
    fn the_record_round_trips_and_starts_idle() {
        let dir = tempfile::tempdir().unwrap();
        let empty = UpdateStateRecord::load(dir.path()).unwrap();
        assert_eq!(empty, UpdateStateRecord::default());
        assert_eq!(empty.phase, UpdatePhase::Idle);
        let record = UpdateStateRecord {
            high_water_version: Some("0.37.2".into()),
            first_seen: Some(FirstSeen {
                version: "0.38.0".into(),
                seen_at: 1_800_000_000,
            }),
            phase: UpdatePhase::Swapped {
                version: "0.38.0".into(),
                prior_daemon_cdhash: Some("ab".repeat(20)),
                staged_app_path: Some("/Applications/.Senate-0.38.0-x.app".into()),
            },
            previous_dir: Some(dir.path().join("update/prev")),
            last_checked_at: Some(1_800_000_100),
        };
        record.save(dir.path()).unwrap();
        assert_eq!(UpdateStateRecord::load(dir.path()).unwrap(), record);
        let text = std::fs::read_to_string(dir.path().join(STATE_FILE)).unwrap();
        assert!(text.contains("\"phase\": \"swapped\""), "{text}");
        assert_eq!(record.phase.name(), "swapped");
        assert_eq!(record.phase.version(), Some("0.38.0"));
        std::fs::write(dir.path().join(STATE_FILE), "{not json").unwrap();
        assert!(UpdateStateRecord::load(dir.path()).is_err());
    }
}
