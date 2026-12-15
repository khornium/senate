//! Updating Senate from the app: what the daemon's machine runs and knows
//! of newer releases, its `[update]` policy, and the person's two acts on
//! them (confirm the policy, install a release here or on the control
//! plane's compute nodes).
//!
//! The daemon decides everything: where a release comes from, whether it
//! is newer, whether it is signed by Senate's Developer ID, and when it may
//! restart. The app only asks, as the person: only a version string and
//! machine names cross the wire ([`Request::UpdateApply`]). Both acts are
//! the person's own (Touch ID on the daemon's Mac); a paired device asks
//! with `user_verified`, like every Speaker-level act.

use senate_core::{Locale, Name};
use senate_machine::config::UpdateConfig;
use senate_machine::ipc::{Request, UpdateApplyReply, UpdatePolicyStatus, UpdateStatusReply};
use senate_machine::update::UpdatePhase;

use crate::ffi::{AppCore, CoreError};

/// An `[update]` policy: `mode` is `off`, `notify` or `auto`; `remote`,
/// whether the machine obeys its control plane's update request.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct UpdateConfigView {
    pub mode: String,
    pub remote: bool,
}

impl From<UpdateConfig> for UpdateConfigView {
    fn from(c: UpdateConfig) -> Self {
        Self {
            mode: c.mode.as_str().to_owned(),
            remote: c.remote,
        }
    }
}

/// The `[update]` policy in force on the daemon's machine, and why.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct UpdatePolicyView {
    /// `[update]` in `senate.toml`.
    pub configured: UpdateConfigView,
    /// What a local person last confirmed.
    pub accepted: UpdateConfigView,
    /// In force: the lower of the two, clamped by the install.
    pub effective: UpdateConfigView,
    /// The file asks for more than was confirmed: what the person is asked
    /// to confirm ([`AppCore::confirm_update_policy`]).
    pub pending_confirmation: Option<UpdateConfigView>,
    /// Why the install holds the policy below what it says
    /// (`not_macos`, `self_built`, `homebrew`, …).
    pub clamp_reason: Option<String>,
    /// The same, as a sentence (English, the daemon's).
    pub clamp_detail: Option<String>,
    /// `[update]` did not parse: `configured` is then `off`.
    pub config_error: Option<String>,
    /// The install may update unattended or on its control plane's word at
    /// all: an official Developer ID signed macOS install.
    pub capable: bool,
}

impl From<UpdatePolicyStatus> for UpdatePolicyView {
    fn from(p: UpdatePolicyStatus) -> Self {
        Self {
            configured: p.configured.into(),
            accepted: p.accepted.into(),
            effective: p.effective.into(),
            pending_confirmation: p.pending_confirmation.map(Into::into),
            clamp_reason: p.clamp_reason.map(|reason| {
                serde_json::to_value(reason)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default()
            }),
            clamp_detail: p.clamp_reason.map(|reason| reason.describe().to_owned()),
            config_error: p.config_error,
            capable: p.capable,
        }
    }
}

/// What the daemon's machine runs, what it knows of newer releases, its
/// policy and where its update stands. Read without any network request.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct UpdateStatusView {
    pub current_version: String,
    /// The latest release it knows of, from its last check.
    pub latest_version: Option<String>,
    /// `latest_version` is newer than `current_version`.
    pub update_available: bool,
    pub policy: UpdatePolicyView,
    /// `idle`, `available`, `staged`, `swapped` or `failed`.
    pub phase: String,
    /// The version the phase is about.
    pub phase_version: Option<String>,
    /// Why the last attempt failed (`failed`).
    pub phase_error: Option<String>,
    /// Installed, but the running daemon is still the old one until it
    /// restarts (`swapped`).
    pub restart_pending: bool,
    /// A verified `Senate.app` staged while the app ran: it is moved into
    /// place when the app quits.
    pub staged_app_path: Option<String>,
    /// The highest version this machine settled on: nothing unattended
    /// goes to it or below.
    pub high_water_version: Option<String>,
    /// When a release was last looked for, Unix seconds.
    pub last_checked_at: Option<i64>,
}

impl From<UpdateStatusReply> for UpdateStatusView {
    fn from(r: UpdateStatusReply) -> Self {
        let (phase_error, staged_app_path) = match &r.state.phase {
            UpdatePhase::Failed { error, .. } => (Some(error.clone()), None),
            UpdatePhase::Swapped {
                staged_app_path, ..
            } => (
                None,
                staged_app_path.as_ref().map(|p| p.display().to_string()),
            ),
            _ => (None, None),
        };
        Self {
            current_version: r.current_version,
            latest_version: r.latest_version,
            update_available: r.update_available,
            policy: r.policy.into(),
            phase: r.state.phase.name().to_owned(),
            phase_version: r.state.phase.version().map(str::to_owned),
            phase_error,
            restart_pending: matches!(r.state.phase, UpdatePhase::Swapped { .. }),
            staged_app_path,
            high_water_version: r.state.high_water_version,
            last_checked_at: r.state.last_checked_at,
        }
    }
}

/// What an `apply_update` started or did.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct UpdateApplyView {
    /// The version installed or being installed.
    pub version: String,
    /// Where the update stands now (as [`UpdateStatusView::phase`]).
    pub phase: String,
    /// The daemon must restart to run it.
    pub restart_required: bool,
    /// A `Senate.app` staged while it ran: replaced when it quits.
    pub staged_app_path: Option<String>,
    /// What else to know, one line each (the daemon's).
    pub notes: Vec<String>,
}

impl From<UpdateApplyReply> for UpdateApplyView {
    fn from(r: UpdateApplyReply) -> Self {
        Self {
            version: r.version,
            phase: r.phase.name().to_owned(),
            restart_required: r.restart_required,
            staged_app_path: r.staged_app_path.map(|p| p.display().to_string()),
            notes: r.notes,
        }
    }
}

/// A version as the person typed it (`0.38.0`, `v0.38.0`): trimmed, `None`
/// when blank (the latest). Only `[0-9A-Za-z.+-]` after an optional `v`, so
/// nothing but a version crosses the wire; the daemon decides whether it
/// is one it will install.
pub(crate) fn update_version(
    version: Option<String>,
    locale: Locale,
) -> Result<Option<String>, CoreError> {
    let Some(version) = version else {
        return Ok(None);
    };
    let version = version.trim();
    if version.is_empty() {
        return Ok(None);
    }
    let bare = version.strip_prefix(['v', 'V']).unwrap_or(version);
    let valid = bare.len() <= 64
        && bare.starts_with(|c: char| c.is_ascii_digit())
        && bare
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'));
    if valid {
        Ok(Some(version.to_owned()))
    } else {
        Err(CoreError::Invalid {
            message: match locale {
                Locale::Zh => format!("版本 {version:?} 无效：应为 0.38.0 这样的版本号"),
                Locale::En => format!("version {version:?}: a release such as 0.38.0"),
            },
        })
    }
}

/// The compute nodes named, each a machine name; blanks dropped, each once.
pub(crate) fn update_machines(
    machines: Vec<String>,
    locale: Locale,
) -> Result<Vec<String>, CoreError> {
    let mut out: Vec<String> = Vec::new();
    for machine in machines {
        let machine = machine.trim();
        if machine.is_empty() {
            continue;
        }
        Name::new(machine).map_err(|e| CoreError::Invalid {
            message: match locale {
                Locale::Zh => format!("机器 {machine:?} 无效：{e}"),
                Locale::En => format!("machine {machine:?}: {e}"),
            },
        })?;
        if !out.iter().any(|m| m == machine) {
            out.push(machine.to_owned());
        }
    }
    Ok(out)
}

#[uniffi::export]
impl AppCore {
    /// What the daemon's machine runs, what it knows of newer releases, its
    /// `[update]` policy and where its update stands. A read: the daemon
    /// looks nothing up on the network for it.
    pub async fn update_status(&self) -> Result<UpdateStatusView, CoreError> {
        let reply: UpdateStatusReply = self
            .on_runtime(|driver| async move { driver.read(&Request::UpdateStatus).await })
            .await?;
        Ok(reply.into())
    }

    /// The person confirms the `[update]` policy `senate.toml` asks for, so
    /// it is in force above what they confirmed before: the one waiting
    /// ([`UpdatePolicyView::pending_confirmation`]) as the daemon reports
    /// it now, refused by the daemon if the file changed since. With
    /// nothing waiting, nothing is sent. The person's own act (Touch ID on
    /// the daemon's Mac); `user_verified` as for [`Self::approve`]. The
    /// status after it.
    #[uniffi::method(default(user_verified = false))]
    pub async fn confirm_update_policy(
        &self,
        user_verified: bool,
    ) -> Result<UpdateStatusView, CoreError> {
        let reply: UpdateStatusReply = self
            .on_runtime_as(user_verified, |driver| async move {
                let status: UpdateStatusReply = driver.read(&Request::UpdateStatus).await?;
                let Some(expected) = status.policy.pending_confirmation else {
                    return Ok(status);
                };
                let _: UpdatePolicyStatus = driver
                    .read(&Request::UpdatePolicyConfirm {
                        expected: Some(expected),
                    })
                    .await?;
                driver.read(&Request::UpdateStatus).await
            })
            .await?;
        Ok(reply.into())
    }

    /// Install a Senate release on the daemon's machine now: `version`, or
    /// the latest when `None`; `restart`, the daemon restarts onto it once
    /// idle; then on the control plane's compute nodes `machines`
    /// ([`crate::MachineSummary::name`]) that opted in. The person's own
    /// act (Touch ID on the daemon's Mac); `user_verified` as for
    /// [`Self::approve`]. It may take as long as a download.
    #[uniffi::method(default(version = None, restart = false, machines = [], user_verified = false))]
    pub async fn apply_update(
        &self,
        version: Option<String>,
        restart: bool,
        machines: Vec<String>,
        user_verified: bool,
    ) -> Result<UpdateApplyView, CoreError> {
        let locale = self.locale();
        let request = Request::UpdateApply {
            version: update_version(version, locale)?,
            restart,
            machines: update_machines(machines, locale)?,
        };
        let reply: UpdateApplyReply = self
            .on_runtime_as(user_verified, move |driver| async move {
                let reply = driver.read(&request).await?;
                tokio::spawn(async move { driver.refresh_status().await });
                Ok(reply)
            })
            .await?;
        Ok(reply.into())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use senate_machine::config::UpdateMode;
    use senate_machine::update::{ClampReason, FirstSeen, UpdateStateRecord};

    fn policy() -> UpdatePolicyStatus {
        UpdatePolicyStatus {
            configured: UpdateConfig {
                mode: UpdateMode::Auto,
                remote: true,
            },
            accepted: UpdateConfig::OFF,
            effective: UpdateConfig::OFF,
            pending_confirmation: Some(UpdateConfig {
                mode: UpdateMode::Auto,
                remote: true,
            }),
            clamp_reason: Some(ClampReason::Homebrew),
            config_error: None,
            capable: false,
        }
    }

    #[test]
    fn the_status_names_its_policy_phase_and_staged_app() {
        let reply = UpdateStatusReply {
            current_version: "0.37.2".into(),
            latest_version: Some("0.38.0".into()),
            update_available: true,
            policy: policy(),
            state: UpdateStateRecord {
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
                previous_dir: None,
                last_checked_at: Some(1_800_000_100),
            },
        };
        let view = UpdateStatusView::from(reply);
        assert_eq!(view.phase, "swapped");
        assert_eq!(view.phase_version.as_deref(), Some("0.38.0"));
        assert!(view.restart_pending);
        assert_eq!(
            view.staged_app_path.as_deref(),
            Some("/Applications/.Senate-0.38.0-x.app")
        );
        assert_eq!(view.policy.configured.mode, "auto");
        assert_eq!(view.policy.effective.mode, "off");
        assert!(!view.policy.effective.remote);
        assert_eq!(
            view.policy.pending_confirmation,
            Some(UpdateConfigView {
                mode: "auto".into(),
                remote: true
            })
        );
        assert_eq!(view.policy.clamp_reason.as_deref(), Some("homebrew"));
        assert!(view.policy.clamp_detail.unwrap().contains("Homebrew"));
        assert_eq!(view.high_water_version.as_deref(), Some("0.37.2"));
        assert_eq!(view.last_checked_at, Some(1_800_000_100));
    }

    #[test]
    fn a_failed_update_says_why() {
        let reply = UpdateStatusReply {
            current_version: "0.37.2".into(),
            latest_version: None,
            update_available: false,
            policy: UpdatePolicyStatus {
                pending_confirmation: None,
                clamp_reason: None,
                ..policy()
            },
            state: UpdateStateRecord {
                phase: UpdatePhase::Failed {
                    version: "0.38.0".into(),
                    error: "checksum mismatch".into(),
                },
                ..Default::default()
            },
        };
        let view = UpdateStatusView::from(reply);
        assert_eq!(view.phase, "failed");
        assert_eq!(view.phase_error.as_deref(), Some("checksum mismatch"));
        assert!(!view.restart_pending);
        assert_eq!(view.policy.clamp_reason, None);
        assert_eq!(view.policy.clamp_detail, None);
    }

    #[test]
    fn only_a_version_crosses_the_wire() {
        let en = Locale::En;
        assert_eq!(update_version(None, en).unwrap(), None);
        assert_eq!(update_version(Some("  ".into()), en).unwrap(), None);
        assert_eq!(
            update_version(Some(" v0.38.0 ".into()), en)
                .unwrap()
                .as_deref(),
            Some("v0.38.0")
        );
        assert_eq!(
            update_version(Some("0.38.0-rc.1".into()), en)
                .unwrap()
                .as_deref(),
            Some("0.38.0-rc.1")
        );
        for bad in [
            "https://evil.example/senate.tar.gz",
            "../../bin/senated",
            "latest",
            "0.38.0; rm -rf",
            "v",
        ] {
            assert!(
                matches!(
                    update_version(Some(bad.into()), en),
                    Err(CoreError::Invalid { .. })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn machines_are_names_each_once() {
        let en = Locale::En;
        assert_eq!(
            update_machines(
                vec![
                    "studio".into(),
                    " ".into(),
                    "macbook".into(),
                    "studio".into()
                ],
                en
            )
            .unwrap(),
            vec!["studio".to_string(), "macbook".to_string()]
        );
        assert!(matches!(
            update_machines(vec!["no such/machine".into()], en),
            Err(CoreError::Invalid { message }) if message.contains("machine")
        ));
    }

    #[test]
    fn modes_read_as_the_file_writes_them() {
        for (mode, name) in [
            (UpdateMode::Off, "off"),
            (UpdateMode::Notify, "notify"),
            (UpdateMode::Auto, "auto"),
        ] {
            let view = UpdateConfigView::from(UpdateConfig {
                mode,
                remote: false,
            });
            assert_eq!(view.mode, name);
        }
    }
}
