//! One local upgrade transaction for the whole install: the service's
//! copies in `<home>/bin`, the `senate` command where the person runs it
//! (`~/.local/bin`, or where its links point), `/Applications/Senate.app`
//! on an official macOS install, the daemon and app CDHash pins, and the
//! harness hooks, in step. App-managed and CLI-managed installs are the
//! same transaction.
//!
//! Everything runs under `<home>/update.lock` and is recorded in
//! `<home>/update-state.json` ([`UpdateStateRecord`]):
//!
//! 1. **Gate.** No swap is pending ([`UpdateStateRecord::ensure_can_stage`]):
//!    a second swap before the daemon restarts would pin over the daemon
//!    still running. An unattended or remote update reads only
//!    [`Source::official`] and only on an official macOS install.
//! 2. **Resolve.** The target is newer than what runs and than the high
//!    water mark, and no prerelease unless a person named it
//!    ([`UpdateStateRecord::check_target`]). Unattended, it must also have
//!    been the latest for 24 hours ([`UpdateStateRecord::soak_satisfied`]).
//! 3. **Verify before anything installed changes.** The archive (size
//!    capped) against `SHA256SUMS.txt`; on an official macOS install, each
//!    binary against Senate's Developer ID requirement; the DMG against
//!    `SHA256SUMS.txt` before it is mounted, its app (identifier, version,
//!    Developer ID, helpers) before and after it is copied out.
//! 4. **Keep the old** in `<home>/update/prev/` ([`rollback_previous`]).
//! 5. **Swap**, each file staged beside its destination and renamed over
//!    it: `<home>/bin` (re-verified, never signed ad hoc on an official
//!    install), the daemon pin (the running daemon kept as prior), the
//!    command's directory or link targets (the app's version marker only
//!    after), `Senate.app` when it is not running (else left staged), and
//!    the harness hooks (best effort). Any failure puts back what was kept.
//! 6. **Swapped** until the new daemon starts and calls
//!    [`settle_after_restart`], which advances the high water mark.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use semver::Version;
use senate_core::Locale;
use serde::{Deserialize, Serialize};

use super::record::{
    FirstSeen, LOCK_FILE, PREVIOUS_DIR, UPDATE_DIR, UpdateApplyReply, UpdatePhase,
    UpdateStateRecord,
};
use super::release::{
    APP_MANAGED_MARKER, ArchiveKind, BINARIES, MAX_ARCHIVE_BYTES, MAX_SUMS_BYTES, Plan, Progress,
    SUMS, Source, Target, WINDOWS_LAUNCHER, client, download_capped, extract, latest_tag,
    normalize_tag, replace_binaries, replace_binaries_with, verify,
};

/// How long a release must stay the latest before an unattended update
/// installs it.
pub const SOAK_SECS: i64 = 24 * 60 * 60;

/// Who asked for an update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    /// A local person: `senate update --restart`, or Senate.app's Update
    /// Now.
    Manual,
    /// The daemon on its own (`[update] mode = "auto"`).
    Auto,
    /// A person on this machine's control plane (`senate update
    /// --machines`), obeyed because `[update] remote = true` here.
    Remote,
}

impl Trigger {
    /// A person asked: no soak window.
    pub fn person_triggered(self) -> bool {
        !matches!(self, Self::Auto)
    }

    /// Only Senate's own releases, on an official install.
    pub fn requires_official(self) -> bool {
        !matches!(self, Self::Manual)
    }
}

/// Why a target version is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TargetRefusal {
    #[error("{version} is a prerelease; only a person names one")]
    Prerelease { version: String },
    #[error("{version} is not newer than the running {current}")]
    NotNewer { version: String, current: String },
    #[error("{version} is not newer than {high_water}, which this machine already ran")]
    BelowHighWater { version: String, high_water: String },
}

impl UpdateStateRecord {
    /// Note that `version` is the latest release at `now` (Unix seconds):
    /// its soak window starts the first time it is seen as latest.
    pub fn observe_latest(&mut self, version: &Version, now: i64) {
        let text = version.to_string();
        if self
            .first_seen
            .as_ref()
            .is_none_or(|seen| seen.version != text)
        {
            self.first_seen = Some(FirstSeen {
                version: text,
                seen_at: now,
            });
        }
        self.last_checked_at = Some(now);
    }

    /// Whether `version` may be installed at `now`: at once when a person
    /// asked (`person_triggered`); unattended, only once it has been the
    /// latest for [`SOAK_SECS`].
    pub fn soak_satisfied(&self, version: &Version, now: i64, person_triggered: bool) -> bool {
        person_triggered || self.soak_remaining(version, now) == Some(0)
    }

    /// Seconds left of `version`'s soak window at `now`: `None` when it
    /// was never seen as latest.
    pub fn soak_remaining(&self, version: &Version, now: i64) -> Option<i64> {
        let seen = self
            .first_seen
            .as_ref()
            .filter(|seen| seen.version == version.to_string())?;
        Some((seen.seen_at.saturating_add(SOAK_SECS) - now).max(0))
    }

    /// Refuse a `target` that is not strictly newer than `current` and
    /// than the high water mark, or (unless a local person named it) a
    /// prerelease.
    pub fn check_target(
        &self,
        target: &Version,
        current: &Version,
        trigger: Trigger,
    ) -> Result<(), TargetRefusal> {
        if !target.pre.is_empty() && trigger != Trigger::Manual {
            return Err(TargetRefusal::Prerelease {
                version: target.to_string(),
            });
        }
        if target <= current {
            return Err(TargetRefusal::NotNewer {
                version: target.to_string(),
                current: current.to_string(),
            });
        }
        if let Some(high_water) = self.high_water()
            && *target <= high_water
        {
            return Err(TargetRefusal::BelowHighWater {
                version: target.to_string(),
                high_water: high_water.to_string(),
            });
        }
        Ok(())
    }

    fn high_water(&self) -> Option<Version> {
        self.high_water_version
            .as_deref()
            .and_then(|text| Version::parse(text).ok())
    }

    /// Refuse to start a swap while one waits for the daemon to restart:
    /// it would move the daemon pin over the daemon still running.
    pub fn ensure_can_stage(&self) -> anyhow::Result<()> {
        if let UpdatePhase::Swapped { version, .. } = &self.phase {
            bail!(
                "Senate {version} is installed and waits for senated to restart; restart it (senate setup service restart) before another update"
            );
        }
        Ok(())
    }

    /// The daemon now running is `current`: a pending swap to it is done,
    /// and the high water mark moves up to it. Returns whether it settled.
    pub fn settle_after_restart(&mut self, current: &Version) -> bool {
        let UpdatePhase::Swapped { version, .. } = &self.phase else {
            return false;
        };
        if Version::parse(version).ok().as_ref() != Some(current) {
            return false;
        }
        if self.high_water().is_none_or(|high| high < *current) {
            self.high_water_version = Some(current.to_string());
        }
        self.phase = UpdatePhase::Idle;
        true
    }
}

/// `<home>/update.lock`, held exclusively while it lives.
#[derive(Debug)]
pub struct UpdateLock {
    _file: std::fs::File,
}

impl UpdateLock {
    /// Take the lock, or fail at once when another update holds it.
    pub fn acquire(home: &Path) -> anyhow::Result<Self> {
        let path = home.join(LOCK_FILE);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!(
                    "another Senate update is in progress ({} is held)",
                    path.display()
                )
            }
            Err(std::fs::TryLockError::Error(error)) => {
                Err(error).with_context(|| format!("locking {}", path.display()))
            }
        }
    }
}

/// The new daemon started as `current`: settle a pending swap to it
/// ([`UpdateStateRecord::settle_after_restart`]). Returns whether it did.
pub fn settle_after_restart(home: &Path, current: &Version) -> anyhow::Result<bool> {
    let _lock = UpdateLock::acquire(home)?;
    let mut record = UpdateStateRecord::load(home)?;
    let settled = record.settle_after_restart(current);
    if settled {
        record.save(home)?;
    }
    Ok(settled)
}

/// Look for the latest release (`notify`): record it, and when it is newer
/// than `current`, that it is available. Downloads nothing.
pub async fn check_latest(
    home: &Path,
    source: &Source,
    current: &Version,
    now: i64,
    locale: Locale,
) -> anyhow::Result<UpdateStateRecord> {
    let tag = latest_tag(source, locale).await?;
    let (_, latest) = normalize_tag(&tag, locale)?;
    let _lock = UpdateLock::acquire(home)?;
    let mut record = UpdateStateRecord::load(home)?;
    record.observe_latest(&latest, now);
    if matches!(
        record.phase,
        UpdatePhase::Idle | UpdatePhase::Available { .. } | UpdatePhase::Failed { .. }
    ) {
        record.phase = if latest > *current && latest.pre.is_empty() {
            UpdatePhase::Available {
                version: latest.to_string(),
            }
        } else {
            UpdatePhase::Idle
        };
    }
    record.save(home)?;
    Ok(record)
}

/// What [`apply_unified_release`] is to do.
#[derive(Debug, Clone)]
pub struct UnifiedOptions {
    pub home: PathBuf,
    pub trigger: Trigger,
    /// A version a person named; the latest release when `None`.
    pub version: Option<String>,
    /// The version running now.
    pub current: Version,
    pub source: Source,
    pub target: Target,
    /// Where the person's `senate` command is (`~/.local/bin`): its files,
    /// or the files its links point to, are replaced too.
    pub cli_dir: Option<PathBuf>,
    /// `/Applications/Senate.app` (macOS).
    pub app_path: Option<PathBuf>,
    /// Whether that app runs now; `None`: look.
    pub app_running: Option<bool>,
    /// The CDHash of the daemon running now, when it is the caller.
    pub running_daemon_cdhash: Option<[u8; 20]>,
    /// An official Developer ID signed macOS install
    /// ([`super::InstallFacts::clamp_reason`] is `None`): release code is
    /// held to Senate's Developer ID, and `Senate.app` is updated too.
    pub official_macos: bool,
    /// Now, Unix seconds.
    pub now: i64,
    pub locale: Locale,
}

/// What [`apply_unified_release`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnifiedOutcome {
    /// Nothing newer than what runs.
    UpToDate { latest: String },
    /// Unattended, and `version` has not been the latest long enough.
    Soaking {
        version: String,
        remaining_secs: i64,
    },
    /// Installed; the daemon must restart to run it.
    Swapped(UpdateApplyReply),
}

/// The programs a swap replaced, kept for [`rollback_previous`]:
/// `<home>/update/prev/manifest.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviousSet {
    /// The version they were.
    pub version: String,
    pub files: Vec<PreviousFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviousFile {
    /// The copy in `prev/`.
    pub saved: PathBuf,
    /// Where it was installed.
    pub dest: PathBuf,
}

const MANIFEST: &str = "manifest.json";

/// `<home>/update/prev/`.
pub fn previous_dir(home: &Path) -> PathBuf {
    home.join(UPDATE_DIR).join(PREVIOUS_DIR)
}

/// Copy each of `dests` that exists into `<home>/update/prev/`, in place
/// of whatever an earlier update kept there.
pub fn save_previous(home: &Path, version: &str, dests: &[PathBuf]) -> anyhow::Result<PreviousSet> {
    let dir = previous_dir(home);
    match std::fs::remove_dir_all(&dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(error).with_context(|| format!("clearing {}", dir.display()));
        }
        _ => {}
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut set = PreviousSet {
        version: version.to_owned(),
        files: Vec::new(),
    };
    for (index, dest) in dests.iter().enumerate() {
        if !dest.is_file() {
            continue;
        }
        let name = dest
            .file_name()
            .context("a program path without a name")?
            .to_string_lossy();
        let saved = dir.join(format!("{index}-{name}"));
        std::fs::copy(dest, &saved)
            .with_context(|| format!("keeping {} in {}", dest.display(), dir.display()))?;
        set.files.push(PreviousFile {
            saved,
            dest: dest.clone(),
        });
    }
    std::fs::write(dir.join(MANIFEST), serde_json::to_vec_pretty(&set)?)
        .with_context(|| format!("writing {}", dir.join(MANIFEST).display()))?;
    Ok(set)
}

/// Put back what `<home>/update/prev/` keeps, each file renamed over its
/// destination. Returns the paths written.
fn restore_previous(home: &Path, aside: bool) -> anyhow::Result<Vec<PathBuf>> {
    let path = previous_dir(home).join(MANIFEST);
    let set: PreviousSet = serde_json::from_slice(
        &std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?,
    )
    .with_context(|| format!("reading {}", path.display()))?;
    let mut by_dir: Vec<(PathBuf, Vec<(PathBuf, String)>)> = Vec::new();
    for file in &set.files {
        let dir = file
            .dest
            .parent()
            .context("an installed program without a directory")?
            .to_path_buf();
        let name = file
            .dest
            .file_name()
            .context("an installed program without a name")?
            .to_string_lossy()
            .into_owned();
        match by_dir.iter_mut().find(|(d, _)| *d == dir) {
            Some((_, files)) => files.push((file.saved.clone(), name)),
            None => by_dir.push((dir, vec![(file.saved.clone(), name)])),
        }
    }
    let mut written = Vec::new();
    for (dir, files) in by_dir {
        replace_binaries(&dir, &files, aside)
            .with_context(|| format!("putting back the programs in {}", dir.display()))?;
        written.extend(files.into_iter().map(|(_, name)| dir.join(name)));
    }
    #[cfg(target_os = "macos")]
    {
        let senated = home.join("bin").join("senated");
        if written.contains(&senated) {
            crate::app_confirmation::macos::refresh_daemon_pin_for(home, &senated, None)
                .context("re-pinning the restored senated")?;
        }
    }
    Ok(written)
}

/// Undo the last update: put back the programs it replaced (kept in
/// `<home>/update/prev/`) and the daemon pin with them. The high water
/// mark is left where it was. Returns the paths written.
pub fn rollback_previous(home: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let _lock = UpdateLock::acquire(home)?;
    let mut record = UpdateStateRecord::load(home)?;
    let written = restore_previous(home, cfg!(windows))?;
    let version = record.phase.version().unwrap_or_default().to_owned();
    record.phase = UpdatePhase::Failed {
        version,
        error: "rolled back to the previous version".to_owned(),
    };
    record.save(home)?;
    Ok(written)
}

/// Install a release across the whole install, under `<home>/update.lock`
/// (see the module's documentation). On failure, whatever was swapped is
/// put back and the record says `failed`.
pub async fn apply_unified_release(
    options: &UnifiedOptions,
    progress: &mut dyn FnMut(Progress),
) -> anyhow::Result<UnifiedOutcome> {
    let home = &options.home;
    if options.trigger.requires_official() {
        anyhow::ensure!(
            options.source.is_official(),
            "an unattended or remote update reads only Senate's own releases; nothing was changed"
        );
        anyhow::ensure!(
            options.official_macos,
            "unattended and remote updates are only for an official Developer ID signed macOS install; nothing was changed"
        );
    }
    let _lock = UpdateLock::acquire(home)?;
    let mut record = UpdateStateRecord::load(home)?;
    record.ensure_can_stage()?;
    let mut attempted: Option<String> = None;
    let result = transact(options, &mut record, &mut attempted, progress).await;
    if let Err(error) = &result
        && let Some(version) = attempted
    {
        record.phase = UpdatePhase::Failed {
            version,
            error: format!("{error:#}"),
        };
        if let Err(save) = record.save(home) {
            tracing::warn!(error = %save, "could not record the failed update");
        }
    }
    result
}

/// A swap in progress: what to put back if a later step fails.
struct Undo<'a> {
    home: &'a Path,
    armed: bool,
}

impl Undo<'_> {
    fn undo(&mut self, aside: bool) -> Option<String> {
        if !std::mem::take(&mut self.armed) {
            return None;
        }
        restore_previous(self.home, aside)
            .err()
            .map(|error| format!("{error:#}"))
    }
}

async fn transact(
    options: &UnifiedOptions,
    record: &mut UpdateStateRecord,
    attempted: &mut Option<String>,
    progress: &mut dyn FnMut(Progress),
) -> anyhow::Result<UnifiedOutcome> {
    let home = options.home.as_path();
    let locale = options.locale;
    let target = options.target;

    // Resolve.
    let tag = match &options.version {
        Some(version) => version.clone(),
        None => latest_tag(&options.source, locale).await?,
    };
    let (tag, version) = normalize_tag(&tag, locale)?;
    if options.version.is_none() {
        record.observe_latest(&version, options.now);
        if version <= options.current {
            record.save(home)?;
            return Ok(UnifiedOutcome::UpToDate {
                latest: version.to_string(),
            });
        }
    }
    record.check_target(&version, &options.current, options.trigger)?;
    if !record.soak_satisfied(&version, options.now, options.trigger.person_triggered()) {
        record.phase = UpdatePhase::Available {
            version: version.to_string(),
        };
        record.save(home)?;
        return Ok(UnifiedOutcome::Soaking {
            version: version.to_string(),
            remaining_secs: record
                .soak_remaining(&version, options.now)
                .unwrap_or(SOAK_SECS),
        });
    }
    *attempted = Some(version.to_string());

    // Download and verify, into `<home>/update/<v>/`.
    let work = home.join(UPDATE_DIR).join(version.to_string());
    let _ = std::fs::remove_dir_all(&work);
    let unpacked = work.join("bin");
    std::fs::create_dir_all(&unpacked)
        .with_context(|| format!("creating {}", unpacked.display()))?;
    let base = options.source.base(&tag);
    let plan = release_plan(options, &tag, &version, &base);
    let name = plan.archive_name();
    let client = client(true)?;
    progress(Progress::Message(locale.pick(
        format!("正在下载 {name}（{tag}）…"),
        format!("downloading {name} ({tag})..."),
    )));
    let archive = download_capped(&client, &plan.archive_url, MAX_ARCHIVE_BYTES, progress).await?;
    let sums = download_capped(&client, &plan.checksums_url, MAX_SUMS_BYTES, &mut |_| {}).await?;
    let sums = String::from_utf8_lossy(&sums).into_owned();
    let digest = verify(&archive, &sums, &name, locale)?;
    progress(Progress::Message(locale.pick(
        format!("SHA-256 校验通过（{digest}）"),
        format!("verified SHA-256 ({digest})"),
    )));
    let mut names: Vec<String> = BINARIES.iter().map(|bin| target.exe(bin)).collect();
    if target.archive == ArchiveKind::Zip {
        names.push(WINDOWS_LAUNCHER.to_owned());
    }
    let extracted = extract(plan.archive_kind, &archive, &plan.stem(), &names, &unpacked)?;
    drop(archive);
    let new: Vec<(PathBuf, String)> = extracted.into_iter().zip(names).collect();
    #[cfg(unix)]
    for (path, _) in &new {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    if options.official_macos {
        verify_release_binaries(&new)?;
    }

    // Senate.app, verified and staged beside the installed one; nothing
    // installed changes yet.
    let staged_app = stage_app(options, &version, &base, &sums, &client, progress).await?;
    record.phase = UpdatePhase::Staged {
        version: version.to_string(),
    };
    record.save(home)?;

    // Keep the old programs.
    let aside = target.exe_suffix == ".exe";
    let service_dir = service_dir(home, target);
    let cli = cli_destinations(options, service_dir.as_deref());
    let mut dests: Vec<PathBuf> = Vec::new();
    if let Some(dir) = &service_dir {
        dests.extend(new.iter().map(|(_, name)| dir.join(name)));
    }
    for (dir, files) in &cli.dirs {
        dests.extend(files.iter().map(|(_, real)| dir.join(real)));
    }
    let kept = save_previous(home, &options.current.to_string(), &dests)?;
    let mut undo = Undo {
        home,
        armed: !kept.files.is_empty(),
    };

    let swapped = swap_all(options, &new, service_dir.as_deref(), &cli, aside, &version);
    let mut notes = match swapped {
        Ok(notes) => notes,
        Err(error) => {
            return Err(match undo.undo(aside) {
                Some(undo_error) => error.context(format!(
                    "and putting the previous programs back failed too ({undo_error}); run senate setup service install --yes from your own terminal"
                )),
                None => error.context("the previous programs were put back"),
            });
        }
    };
    let prior_daemon_cdhash = prior_daemon_cdhash(home);

    // Senate.app: in place now when it is not running; else at its quit.
    let staged_app_path = match staged_app {
        Some(staged) => match place_app(options, &staged) {
            Ok(None) => None,
            Ok(Some(waiting)) => Some(waiting),
            Err(error) => {
                notes.push(format!(
                    "Senate.app was not updated ({error:#}); update it from its own menu"
                ));
                None
            }
        },
        None => None,
    };

    if let Some(line) = refresh_hooks(home, locale).await {
        notes.push(line);
    }
    let _ = std::fs::remove_dir_all(&work);

    record.previous_dir = Some(previous_dir(home));
    record.phase = UpdatePhase::Swapped {
        version: version.to_string(),
        prior_daemon_cdhash,
        staged_app_path: staged_app_path.clone(),
    };
    record.save(home)?;
    Ok(UnifiedOutcome::Swapped(UpdateApplyReply {
        version: version.to_string(),
        phase: record.phase.clone(),
        restart_required: true,
        staged_app_path,
        notes,
    }))
}

fn release_plan(options: &UnifiedOptions, tag: &str, version: &Version, base: &str) -> Plan {
    let mut plan = Plan {
        repo: options.source.repo.clone(),
        target: options.target.triple,
        archive_kind: options.target.archive,
        current_version: options.current.to_string(),
        tag: tag.to_owned(),
        target_version: version.to_string(),
        update_available: true,
        will_install: true,
        archive_url: String::new(),
        checksums_url: format!("{base}/{SUMS}"),
        install_dir: options.home.join("bin"),
        service_dir: None,
        homebrew: false,
        release_page: options.source.release_page(tag),
        cargo: None,
    };
    plan.archive_url = format!("{base}/{}", plan.archive_name());
    plan
}

/// The signing identifier a release binary named `name` carries.
pub fn release_identifier(name: &str) -> Option<&'static str> {
    match name.trim_end_matches(".exe") {
        "senate" => Some(crate::app_confirmation::CLI_IDENTIFIER),
        "senated" => Some(crate::app_confirmation::DAEMON_IDENTIFIER),
        _ => None,
    }
}

/// Each binary of an official macOS release meets Senate's Developer ID
/// requirement.
fn verify_release_binaries(files: &[(PathBuf, String)]) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        for (path, name) in files {
            if let Some(identifier) = release_identifier(name) {
                crate::app_confirmation::macos::verify_developer_id(path, identifier)?;
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = files;
        bail!("release binaries are only checked against Senate's Developer ID on macOS")
    }
}

/// `<home>/bin` when it holds the service's copies.
fn service_dir(home: &Path, target: Target) -> Option<PathBuf> {
    let dir = home.join("bin");
    BINARIES
        .iter()
        .any(|bin| dir.join(target.exe(bin)).is_file())
        .then_some(dir)
}

/// Where the person's `senate` command is replaced: per directory, each
/// `(name in the release, file name there)`, and the directories whose
/// app version marker follows.
#[derive(Debug, Default)]
struct CliDestinations {
    dirs: Vec<(PathBuf, Vec<(String, String)>)>,
    notes: Vec<String>,
}

fn cli_destinations(options: &UnifiedOptions, service_dir: Option<&Path>) -> CliDestinations {
    let mut out = CliDestinations::default();
    let Some(cli_dir) = &options.cli_dir else {
        return out;
    };
    let service = service_dir.and_then(|dir| dir.canonicalize().ok());
    let cellar = std::env::var_os("HOMEBREW_CELLAR").map(PathBuf::from);
    let cargo_bin = super::policy::cargo_bin_dir();
    for bin in BINARIES {
        let name = options.target.exe(bin);
        let path = cli_dir.join(&name);
        // A link is kept: the file it points to is replaced.
        let Ok(real) = path.canonicalize() else {
            continue;
        };
        let (Some(dir), Some(file)) = (real.parent(), real.file_name()) else {
            continue;
        };
        if service.as_deref() == Some(dir) {
            continue;
        }
        if dir.ends_with("Contents/Helpers") {
            // Inside Senate.app: the app's own update replaces it.
            continue;
        }
        if super::policy::homebrew_managed(&real, cellar.as_deref())
            || super::policy::cargo_managed(&real, cargo_bin.as_deref())
        {
            out.notes.push(format!(
                "{} is Homebrew's or Cargo's and was left to it",
                path.display()
            ));
            continue;
        }
        let entry = (name, file.to_string_lossy().into_owned());
        match out.dirs.iter_mut().find(|(d, _)| d == dir) {
            Some((_, files)) => files.push(entry),
            None => out.dirs.push((dir.to_path_buf(), vec![entry])),
        }
    }
    out
}

/// Swap `<home>/bin`, re-pin the daemon, and swap the command's
/// directories, marking an app-managed one with the new version after.
fn swap_all(
    options: &UnifiedOptions,
    new: &[(PathBuf, String)],
    service_dir: Option<&Path>,
    cli: &CliDestinations,
    aside: bool,
    version: &Version,
) -> anyhow::Result<Vec<String>> {
    let home = options.home.as_path();
    let notes = cli.notes.clone();
    if let Some(dir) = service_dir {
        let signed = replace_binaries_with(dir, new, aside, &mut |staged, dest| {
            crate::service::prepare_staged_program(staged, dest)
        })
        .with_context(|| format!("replacing the service's programs in {}", dir.display()))?;
        for ((from, name), signed) in new.iter().zip(signed) {
            let bytes =
                std::fs::read(from).with_context(|| format!("reading {}", from.display()))?;
            crate::service::record_signed_copy(&dir.join(name), &bytes, signed)?;
        }
        #[cfg(target_os = "macos")]
        {
            let senated = dir.join("senated");
            if senated.is_file() {
                crate::app_confirmation::macos::refresh_daemon_pin_for(
                    home,
                    &senated,
                    options.running_daemon_cdhash,
                )
                .context("re-pinning the new senated")?;
            }
        }
    }
    for (dir, files) in &cli.dirs {
        let files: Vec<(PathBuf, String)> = files
            .iter()
            .filter_map(|(name, real)| {
                let from = new.iter().find(|(_, n)| n == name)?.0.clone();
                Some((from, real.clone()))
            })
            .collect();
        let official = options.official_macos;
        replace_binaries_with(dir, &files, aside, &mut |staged, dest| {
            if official {
                verify_staged_release(staged, dest)?;
            }
            Ok(false)
        })
        .with_context(|| format!("replacing senate in {}", dir.display()))?;
        let marker = dir.join(APP_MANAGED_MARKER);
        if marker.is_file() {
            std::fs::write(&marker, format!("{version}\n"))
                .with_context(|| format!("writing {}", marker.display()))?;
        }
    }
    let _ = home;
    Ok(notes)
}

/// A staged copy of a release binary still meets Senate's Developer ID
/// requirement (an official macOS install).
fn verify_staged_release(staged: &Path, dest: &Path) -> anyhow::Result<()> {
    let name = dest
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Some(identifier) = release_identifier(&name) else {
        return Ok(());
    };
    #[cfg(target_os = "macos")]
    {
        crate::app_confirmation::macos::verify_developer_id(staged, identifier)?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (staged, identifier);
        bail!("release binaries are only checked against Senate's Developer ID on macOS")
    }
}

fn prior_daemon_cdhash(home: &Path) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        crate::app_confirmation::macos::prior_daemon_cdhash(home)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = home;
        None
    }
}

/// Re-run what `senate setup service install` ensures of the harnesses
/// (Codex's proxy transport), best effort: a line to show when it did or
/// failed something.
async fn refresh_hooks(home: &Path, locale: Locale) -> Option<String> {
    let config = crate::paths::Paths::new(home).config();
    if !crate::delivery::codex::CodexConfig::uses_shared_server(&config) {
        return None;
    }
    crate::install::runtime::HarnessRuntime::Codex { home: None }
        .ensure(
            &config,
            crate::install::runtime::ConfigUpdate::Unchanged,
            true,
            locale,
        )
        .await
}

/// The `Senate.app` that replaces `options.app_path`, verified and copied
/// out beside it (`/Applications/.Senate-<v>-<nonce>.app`): only on an
/// official macOS install whose installed app is the official one, in a
/// folder this user can write.
async fn stage_app(
    options: &UnifiedOptions,
    version: &Version,
    base: &str,
    sums: &str,
    client: &reqwest::Client,
    progress: &mut dyn FnMut(Progress),
) -> anyhow::Result<Option<PathBuf>> {
    #[cfg(target_os = "macos")]
    {
        app::stage(options, version, base, sums, client, progress).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (options, version, base, sums, client, progress);
        Ok(None)
    }
}

/// Put the staged app in place when the app is not running: `None` once
/// done; else the staged path, for the app to swap in at quit.
fn place_app(options: &UnifiedOptions, staged: &Path) -> anyhow::Result<Option<PathBuf>> {
    #[cfg(target_os = "macos")]
    {
        app::place(options, staged)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = options;
        Ok(Some(staged.to_path_buf()))
    }
}

#[cfg(target_os = "macos")]
mod app {
    use super::*;
    use crate::app_confirmation::{
        APP_IDENTIFIER, CLI_IDENTIFIER, DAEMON_IDENTIFIER, macos::is_developer_id,
        macos::verify_developer_id,
    };
    use crate::update::release::MAX_DMG_BYTES;

    /// `/Applications/Senate.app`.
    pub(super) const DEFAULT_APP: &str = "/Applications/Senate.app";

    pub(super) fn app_path(options: &UnifiedOptions) -> PathBuf {
        options
            .app_path
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_APP))
    }

    pub(super) async fn stage(
        options: &UnifiedOptions,
        version: &Version,
        base: &str,
        sums: &str,
        client: &reqwest::Client,
        progress: &mut dyn FnMut(Progress),
    ) -> anyhow::Result<Option<PathBuf>> {
        if !options.official_macos {
            return Ok(None);
        }
        let installed = app_path(options);
        if !installed.is_dir() || !is_developer_id(&installed, APP_IDENTIFIER) {
            return Ok(None);
        }
        let Some(folder) = installed.parent() else {
            return Ok(None);
        };
        if tempfile::Builder::new()
            .prefix(".senate-update-check")
            .tempdir_in(folder)
            .is_err()
        {
            return Ok(None);
        }
        let name = format!("Senate-{version}.dmg");
        progress(Progress::Message(format!("downloading {name}...")));
        let dmg =
            download_capped(client, &format!("{base}/{name}"), MAX_DMG_BYTES, progress).await?;
        // The image is checked before it is ever mounted.
        verify(&dmg, sums, &name, options.locale)?;
        let work = options.home.join(UPDATE_DIR).join(version.to_string());
        std::fs::create_dir_all(&work)?;
        let image = work.join(&name);
        std::fs::write(&image, &dmg).with_context(|| format!("writing {}", image.display()))?;
        drop(dmg);

        let mount = tempfile::Builder::new()
            .prefix("senate-dmg.")
            .tempdir()
            .context("creating a mount point")?;
        run(
            "/usr/bin/hdiutil",
            &[
                "attach".as_ref(),
                "-nobrowse".as_ref(),
                "-readonly".as_ref(),
                "-noautoopen".as_ref(),
                "-plist".as_ref(),
                "-mountpoint".as_ref(),
                mount.path().as_os_str(),
                image.as_os_str(),
            ],
        )?;
        let copied = copy_out(options, version, &mount.path().join("Senate.app"), folder);
        let detached = run(
            "/usr/bin/hdiutil",
            &[
                "detach".as_ref(),
                mount.path().as_os_str(),
                "-quiet".as_ref(),
            ],
        );
        let staged = copied?;
        if let Err(error) = detached {
            tracing::warn!(%error, "could not detach the Senate disk image");
        }
        // Again, as it now is on disk.
        if let Err(error) = check_app(&staged, version) {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(error);
        }
        Ok(Some(staged))
    }

    fn copy_out(
        options: &UnifiedOptions,
        version: &Version,
        app: &Path,
        folder: &Path,
    ) -> anyhow::Result<PathBuf> {
        check_app(app, version)?;
        let nonce = format!("{:x}", options.now ^ i64::from(std::process::id()));
        let staged = folder.join(format!(".Senate-{version}-{nonce}.app"));
        let _ = std::fs::remove_dir_all(&staged);
        run("/usr/bin/ditto", &[app.as_os_str(), staged.as_os_str()])?;
        Ok(staged)
    }

    /// The app is Senate.app at `version`, signed with Senate's Developer
    /// ID, its helpers too.
    pub(super) fn check_app(app: &Path, version: &Version) -> anyhow::Result<()> {
        let info = app.join("Contents/Info.plist");
        let identifier = plist_value(&info, "CFBundleIdentifier")?;
        anyhow::ensure!(
            identifier == APP_IDENTIFIER,
            "{} is {identifier}, not {APP_IDENTIFIER}",
            app.display()
        );
        let short = plist_value(&info, "CFBundleShortVersionString")?;
        anyhow::ensure!(
            short == version.to_string(),
            "{} is version {short}, not {version}",
            app.display()
        );
        verify_developer_id(app, APP_IDENTIFIER)?;
        verify_developer_id(&app.join("Contents/Helpers/senate"), CLI_IDENTIFIER)?;
        verify_developer_id(&app.join("Contents/Helpers/senated"), DAEMON_IDENTIFIER)?;
        Ok(())
    }

    fn plist_value(plist: &Path, key: &str) -> anyhow::Result<String> {
        let out = std::process::Command::new("/usr/bin/plutil")
            .args(["-extract", key, "raw", "-o", "-"])
            .arg(plist)
            .stdin(std::process::Stdio::null())
            .output()
            .context("running /usr/bin/plutil")?;
        anyhow::ensure!(out.status.success(), "{} has no {key}", plist.display());
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    fn run(program: &str, args: &[&std::ffi::OsStr]) -> anyhow::Result<()> {
        let out = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .with_context(|| format!("running {program}"))?;
        anyhow::ensure!(
            out.status.success(),
            "{program} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    /// Whether the app at `app` is running.
    fn running(app: &Path) -> bool {
        std::process::Command::new("/usr/bin/pgrep")
            .arg("-f")
            .arg(app.join("Contents/MacOS/"))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    pub(super) fn place(
        options: &UnifiedOptions,
        staged: &Path,
    ) -> anyhow::Result<Option<PathBuf>> {
        let installed = app_path(options);
        if options.app_running.unwrap_or_else(|| running(&installed)) {
            return Ok(Some(staged.to_path_buf()));
        }
        swap_app(&options.home, &installed, staged)?;
        Ok(None)
    }

    /// Move `staged` over `installed` (the old one aside, put back on any
    /// failure), then re-pin the app.
    pub fn swap_app(home: &Path, installed: &Path, staged: &Path) -> anyhow::Result<()> {
        let folder = installed.parent().context("Senate.app has no folder")?;
        let backup = folder.join(format!(".Senate-old-{}.app", std::process::id()));
        let _ = std::fs::remove_dir_all(&backup);
        std::fs::rename(installed, &backup)
            .with_context(|| format!("moving {} aside", installed.display()))?;
        if let Err(error) = std::fs::rename(staged, installed) {
            let _ = std::fs::rename(&backup, installed);
            return Err(error).with_context(|| format!("replacing {}", installed.display()));
        }
        if let Err(error) = crate::app_confirmation::macos::refresh_app_pin(home, installed) {
            let _ = std::fs::rename(installed, staged);
            let _ = std::fs::rename(&backup, installed);
            return Err(error.context("re-pinning the new Senate.app; the old one was put back"));
        }
        let _ = std::fs::remove_dir_all(&backup);
        Ok(())
    }
}

/// Put a `Senate.app` an update staged while the app ran
/// (`staged_app_path`) in place of the installed one, and re-pin it: what
/// the app does as it quits. Only an app that still verifies is moved.
#[cfg(target_os = "macos")]
pub fn swap_staged_app(home: &Path, installed: &Path, staged: &Path) -> anyhow::Result<()> {
    let _lock = UpdateLock::acquire(home)?;
    let mut record = UpdateStateRecord::load(home)?;
    let UpdatePhase::Swapped {
        version,
        staged_app_path,
        ..
    } = &mut record.phase
    else {
        bail!("no Senate.app update is staged");
    };
    anyhow::ensure!(
        staged_app_path.as_deref() == Some(staged),
        "{} is not the staged Senate.app",
        staged.display()
    );
    let version = Version::parse(version)?;
    app::check_app(staged, &version)?;
    app::swap_app(home, installed, staged)?;
    *staged_app_path = None;
    record.save(home)?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    #[tokio::test]
    async fn dedicated_install_update_skips_shared_codex() {
        let root = tempfile::tempdir().unwrap();
        let paths = crate::Paths::new(root.path());
        std::fs::write(
            paths.config(),
            "[codex]\nhosted_app_server='dedicated'\nbin='/missing/codex'",
        )
        .unwrap();
        assert!(
            super::refresh_hooks(root.path(), senate_core::Locale::En)
                .await
                .is_none()
        );
    }

    use super::*;
    use sha2::{Digest as _, Sha256};

    const EN: Locale = Locale::En;
    const T0: i64 = 1_800_000_000;
    const HOUR: i64 = 60 * 60;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn unattended_updates_wait_24_hours_and_a_person_does_not() {
        let mut record = UpdateStateRecord::default();
        let latest = v("0.38.0");
        assert!(!record.soak_satisfied(&latest, T0, false), "never seen");
        assert!(record.soak_satisfied(&latest, T0, true), "a person asked");
        record.observe_latest(&latest, T0);
        assert_eq!(record.first_seen.as_ref().unwrap().seen_at, T0);
        assert_eq!(record.last_checked_at, Some(T0));
        // Seen again later: the window does not restart.
        record.observe_latest(&latest, T0 + 5 * HOUR);
        assert_eq!(record.first_seen.as_ref().unwrap().seen_at, T0);
        assert!(!record.soak_satisfied(&latest, T0 + 23 * HOUR, false));
        assert_eq!(record.soak_remaining(&latest, T0 + 23 * HOUR), Some(HOUR));
        assert!(record.soak_satisfied(&latest, T0 + 24 * HOUR, false));
        assert!(record.soak_satisfied(&latest, T0 + 23 * HOUR, true));
        // A newer latest starts its own window.
        let newer = v("0.38.1");
        record.observe_latest(&newer, T0 + 30 * HOUR);
        assert!(!record.soak_satisfied(&newer, T0 + 31 * HOUR, false));
        assert!(
            !record.soak_satisfied(&latest, T0 + 31 * HOUR, false),
            "no longer latest"
        );
        assert!(record.soak_satisfied(&newer, T0 + 54 * HOUR, false));
        assert!(Trigger::Manual.person_triggered() && Trigger::Remote.person_triggered());
        assert!(!Trigger::Auto.person_triggered());
    }

    #[test]
    fn targets_only_move_up_past_the_high_water_mark() {
        let current = v("0.37.2");
        let mut record = UpdateStateRecord::default();
        for trigger in [Trigger::Auto, Trigger::Remote, Trigger::Manual] {
            assert_eq!(record.check_target(&v("0.38.0"), &current, trigger), Ok(()));
            assert!(matches!(
                record.check_target(&v("0.37.2"), &current, trigger),
                Err(TargetRefusal::NotNewer { .. })
            ));
            assert!(matches!(
                record.check_target(&v("0.36.0"), &current, trigger),
                Err(TargetRefusal::NotNewer { .. })
            ));
        }
        for trigger in [Trigger::Auto, Trigger::Remote] {
            assert!(matches!(
                record.check_target(&v("0.38.0-rc.1"), &current, trigger),
                Err(TargetRefusal::Prerelease { .. })
            ));
        }
        assert_eq!(
            record.check_target(&v("0.38.0-rc.1"), &current, Trigger::Manual),
            Ok(())
        );
        // This machine ran 0.39.0 before (then went back): never to it or
        // below again, unattended or not.
        record.high_water_version = Some("0.39.0".into());
        for trigger in [Trigger::Auto, Trigger::Remote, Trigger::Manual] {
            assert!(matches!(
                record.check_target(&v("0.38.0"), &current, trigger),
                Err(TargetRefusal::BelowHighWater { .. })
            ));
            assert!(matches!(
                record.check_target(&v("0.39.0"), &current, trigger),
                Err(TargetRefusal::BelowHighWater { .. })
            ));
            assert_eq!(record.check_target(&v("0.39.1"), &current, trigger), Ok(()));
        }
        let message = TargetRefusal::BelowHighWater {
            version: "0.38.0".into(),
            high_water: "0.39.0".into(),
        }
        .to_string();
        assert!(message.contains("0.39.0"), "{message}");
    }

    #[test]
    fn a_pending_swap_refuses_another_until_the_daemon_restarts_on_it() {
        let mut record = UpdateStateRecord {
            high_water_version: Some("0.37.2".into()),
            phase: UpdatePhase::Swapped {
                version: "0.38.0".into(),
                prior_daemon_cdhash: Some("01".repeat(20)),
                staged_app_path: None,
            },
            ..UpdateStateRecord::default()
        };
        let error = record.ensure_can_stage().unwrap_err().to_string();
        assert!(
            error.contains("0.38.0") && error.contains("restart"),
            "{error}"
        );
        // Still the old daemon: nothing settles.
        assert!(!record.settle_after_restart(&v("0.37.2")));
        assert!(record.ensure_can_stage().is_err());
        // The new daemon is up.
        assert!(record.settle_after_restart(&v("0.38.0")));
        assert_eq!(record.phase, UpdatePhase::Idle);
        assert_eq!(record.high_water_version.as_deref(), Some("0.38.0"));
        assert!(record.ensure_can_stage().is_ok());
        assert!(!record.settle_after_restart(&v("0.38.0")), "once");
    }

    #[test]
    fn one_update_holds_the_lock_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let held = UpdateLock::acquire(dir.path()).unwrap();
        let error = UpdateLock::acquire(dir.path()).unwrap_err().to_string();
        assert!(error.contains("in progress"), "{error}");
        drop(held);
        UpdateLock::acquire(dir.path()).unwrap();
    }

    // A release server, as GitHub serves one.

    struct Server {
        url: String,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn serve(app: axum::Router) -> Server {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Server { url, task }
    }

    #[tokio::test]
    async fn downloads_past_the_cap_are_refused_by_length_or_by_bytes() {
        use axum::routing::get;
        let app = axum::Router::new()
            .route("/sized", get(|| async { vec![7u8; 4096] }))
            .route(
                "/streamed",
                get(|| async {
                    let chunks =
                        (0..8).map(|_| Ok::<_, std::io::Error>(bytes::Bytes::from(vec![7u8; 512])));
                    axum::body::Body::from_stream(futures::stream::iter(chunks))
                }),
            )
            .route("/small", get(|| async { vec![7u8; 100] }));
        let server = serve(app).await;
        let client = client(true).unwrap();
        let mut events = Vec::new();
        let error = download_capped(&client, &format!("{}/sized", server.url), 1024, &mut |e| {
            events.push(e)
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("over the 1024-byte limit"), "{error}");
        assert!(
            events.is_empty(),
            "nothing read before the length was checked"
        );
        let error = download_capped(
            &client,
            &format!("{}/streamed", server.url),
            1024,
            &mut |_| {},
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("passed the 1024-byte limit"), "{error}");
        let small = download_capped(&client, &format!("{}/small", server.url), 1024, &mut |_| {})
            .await
            .unwrap();
        assert_eq!(small.len(), 100);
        assert_eq!(MAX_ARCHIVE_BYTES, 256 * 1024 * 1024);
        assert_eq!(super::super::release::MAX_DMG_BYTES, 512 * 1024 * 1024);
    }

    fn tar_gz(stem: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (name, data) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, format!("{stem}/{name}"), *data)
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    /// A GitHub-like release `v0.38.0` for linux x86_64.
    async fn release_v038() -> Server {
        use axum::extract::Path as UrlPath;
        use axum::http::{StatusCode, header};
        use axum::response::IntoResponse;
        use axum::routing::get;
        let stem = "senate-v0.38.0-x86_64-unknown-linux-gnu";
        let archive = tar_gz(
            stem,
            &[("senate", b"new senate"), ("senated", b"new senated")],
        );
        let name = format!("{stem}.tar.gz");
        let sums = format!("{}  {name}\n", hex::encode(Sha256::digest(&archive)));
        let assets =
            std::sync::Arc::new(vec![(name, archive), (SUMS.to_owned(), sums.into_bytes())]);
        let app = axum::Router::new()
            .route(
                "/{owner}/{repo}/releases/latest",
                get(|UrlPath((o, n)): UrlPath<(String, String)>| async move {
                    (
                        StatusCode::FOUND,
                        [(header::LOCATION, format!("/{o}/{n}/releases/tag/v0.38.0"))],
                    )
                        .into_response()
                }),
            )
            .route(
                "/{owner}/{repo}/releases/download/{tag}/{file}",
                get(
                    move |UrlPath((_, _, _, file)): UrlPath<(String, String, String, String)>| {
                        let assets = assets.clone();
                        async move {
                            match assets.iter().find(|(name, _)| *name == file) {
                                Some((_, body)) => body.clone().into_response(),
                                None => StatusCode::NOT_FOUND.into_response(),
                            }
                        }
                    },
                ),
            );
        serve(app).await
    }

    fn test_source(server: &Server) -> Source {
        Source {
            repo: "oops-rs/senate".into(),
            github: server.url.clone(),
            api: server.url.clone(),
            download_base: None,
            crates_index: server.url.clone(),
        }
    }

    /// A Senate home with the service's copies, and a `~/.local/bin` whose
    /// links point into an app-managed folder with its version marker.
    struct Install {
        _root: tempfile::TempDir,
        home: PathBuf,
        cli: PathBuf,
        support: PathBuf,
    }

    impl Install {
        /// Where `cli` resolves: `support` behind the Unix symlinks, or `cli`
        /// itself on Windows where the test fixture writes plain files.
        fn cli_target(&self) -> &Path {
            if cfg!(unix) { &self.support } else { &self.cli }
        }
    }

    fn install() -> Install {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let cli = root.path().join("local/bin");
        let support = root
            .path()
            .join("Application Support/ai.elata.senate.macos/bin");
        for dir in [home.join("bin"), cli.clone(), support.clone()] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for bin in BINARIES {
            std::fs::write(home.join("bin").join(bin), format!("old {bin}")).unwrap();
            std::fs::write(support.join(bin), format!("old app {bin}")).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(support.join(bin), cli.join(bin)).unwrap();
            #[cfg(not(unix))]
            std::fs::write(cli.join(bin), format!("old app {bin}")).unwrap();
        }
        let target = if cfg!(unix) { &support } else { &cli };
        std::fs::write(target.join(APP_MANAGED_MARKER), "0.37.2\n").unwrap();
        Install {
            _root: root,
            home,
            cli,
            support,
        }
    }

    fn options(install: &Install, server: &Server, trigger: Trigger) -> UnifiedOptions {
        UnifiedOptions {
            home: install.home.clone(),
            trigger,
            version: None,
            current: v("0.37.2"),
            source: test_source(server),
            target: Target::LINUX_X64,
            cli_dir: Some(install.cli.clone()),
            app_path: None,
            app_running: None,
            running_daemon_cdhash: None,
            official_macos: false,
            now: T0,
            locale: EN,
        }
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[tokio::test]
    async fn one_transaction_updates_the_service_copies_and_the_command_behind_its_links() {
        let server = release_v038().await;
        let install = install();
        let outcome =
            apply_unified_release(&options(&install, &server, Trigger::Manual), &mut |_| {})
                .await
                .unwrap();
        let UnifiedOutcome::Swapped(reply) = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(reply.version, "0.38.0");
        assert!(reply.restart_required);
        for bin in BINARIES {
            assert_eq!(
                read(&install.home.join("bin").join(bin)),
                format!("new {bin}")
            );
            assert_eq!(read(&install.cli_target().join(bin)), format!("new {bin}"));
            #[cfg(unix)]
            assert!(
                std::fs::symlink_metadata(install.cli.join(bin))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "the link is kept"
            );
        }
        assert_eq!(
            read(&install.cli_target().join(APP_MANAGED_MARKER)),
            "0.38.0\n"
        );
        // The old programs are kept, and the record says what is pending.
        let record = UpdateStateRecord::load(&install.home).unwrap();
        assert!(
            matches!(&record.phase, UpdatePhase::Swapped { version, .. } if version == "0.38.0")
        );
        assert_eq!(record.previous_dir, Some(previous_dir(&install.home)));
        assert_eq!(record.first_seen.as_ref().unwrap().version, "0.38.0");
        assert!(
            !install.home.join(UPDATE_DIR).join("0.38.0").exists(),
            "work removed"
        );

        // No second swap before the daemon restarts.
        let again =
            apply_unified_release(&options(&install, &server, Trigger::Manual), &mut |_| {})
                .await
                .unwrap_err()
                .to_string();
        assert!(again.contains("restart"), "{again}");

        // Rolled back: the old programs, links kept.
        let written = rollback_previous(&install.home).unwrap();
        assert_eq!(written.len(), 4);
        for bin in BINARIES {
            assert_eq!(
                read(&install.home.join("bin").join(bin)),
                format!("old {bin}")
            );
            assert_eq!(
                read(&install.cli_target().join(bin)),
                format!("old app {bin}")
            );
        }
        let record = UpdateStateRecord::load(&install.home).unwrap();
        assert!(matches!(record.phase, UpdatePhase::Failed { .. }));
        assert_eq!(record.high_water_version, None, "never ran 0.38.0");
    }

    #[tokio::test]
    async fn a_swap_settles_when_the_new_daemon_runs_and_then_never_goes_back() {
        let server = release_v038().await;
        let install = install();
        apply_unified_release(&options(&install, &server, Trigger::Manual), &mut |_| {})
            .await
            .unwrap();
        assert!(!settle_after_restart(&install.home, &v("0.37.2")).unwrap());
        assert!(settle_after_restart(&install.home, &v("0.38.0")).unwrap());
        let record = UpdateStateRecord::load(&install.home).unwrap();
        assert_eq!(record.phase, UpdatePhase::Idle);
        assert_eq!(record.high_water_version.as_deref(), Some("0.38.0"));
        // Running 0.37.2 again (put back by hand): 0.38.0 is not newer
        // than what this machine already ran.
        let mut named = options(&install, &server, Trigger::Manual);
        named.version = Some("0.38.0".into());
        let error = apply_unified_release(&named, &mut |_| {})
            .await
            .unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<TargetRefusal>(),
                Some(TargetRefusal::BelowHighWater { .. })
            ),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn the_latest_already_running_changes_nothing() {
        let server = release_v038().await;
        let install = install();
        let mut current = options(&install, &server, Trigger::Manual);
        current.current = v("0.38.0");
        let outcome = apply_unified_release(&current, &mut |_| {}).await.unwrap();
        assert_eq!(
            outcome,
            UnifiedOutcome::UpToDate {
                latest: "0.38.0".into()
            }
        );
        assert_eq!(read(&install.home.join("bin/senated")), "old senated");
        assert!(!previous_dir(&install.home).exists());
    }

    #[tokio::test]
    async fn a_bad_checksum_changes_nothing_and_is_recorded() {
        use axum::routing::get;
        let stem = "senate-v0.38.0-x86_64-unknown-linux-gnu";
        let archive = tar_gz(stem, &[("senate", b"evil"), ("senated", b"evil")]);
        let sums = format!("{}  {stem}.tar.gz\n", "0".repeat(64));
        let app = axum::Router::new()
            .route(
                &format!("/o/r/releases/download/v0.38.0/{stem}.tar.gz"),
                get(move || {
                    let archive = archive.clone();
                    async move { archive }
                }),
            )
            .route(
                &format!("/o/r/releases/download/v0.38.0/{SUMS}"),
                get(move || {
                    let sums = sums.clone();
                    async move { sums }
                }),
            );
        let server = serve(app).await;
        let install = install();
        let mut named = options(&install, &server, Trigger::Manual);
        named.source.repo = "o/r".into();
        named.version = Some("v0.38.0".into());
        let error = apply_unified_release(&named, &mut |_| {})
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("SHA-256 mismatch"),
            "{error:#}"
        );
        assert_eq!(read(&install.home.join("bin/senated")), "old senated");
        assert_eq!(read(&install.cli_target().join("senate")), "old app senate");
        let record = UpdateStateRecord::load(&install.home).unwrap();
        assert!(
            matches!(record.phase, UpdatePhase::Failed { ref version, .. } if version == "0.38.0")
        );
    }

    #[tokio::test]
    async fn unattended_and_remote_updates_need_the_official_source_and_install() {
        let server = release_v038().await;
        let install = install();
        for trigger in [Trigger::Auto, Trigger::Remote] {
            let error = apply_unified_release(&options(&install, &server, trigger), &mut |_| {})
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("Senate's own releases"), "{error}");
            let mut official = options(&install, &server, trigger);
            official.source = Source::official();
            let error = apply_unified_release(&official, &mut |_| {})
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("official Developer ID"), "{error}");
        }
        assert_eq!(read(&install.home.join("bin/senated")), "old senated");
        assert!(
            !install.home.join(LOCK_FILE).exists(),
            "refused before the lock"
        );
    }

    #[test]
    fn the_official_source_ignores_the_environment() {
        let official = Source::official();
        assert!(official.is_official());
        assert_eq!(official.repo, super::super::release::DEFAULT_REPO);
        assert_eq!(official.download_base, None);
        assert_eq!(official.crates_index, super::super::release::CRATES_INDEX);
        let mirror = Source {
            download_base: Some("https://mirror.example".into()),
            ..Source::official()
        };
        assert!(!mirror.is_official());
        let fork = Source {
            repo: "someone/senate".into(),
            ..Source::official()
        };
        assert!(!fork.is_official());
    }

    #[test]
    fn release_binaries_are_held_to_their_own_identifiers() {
        use crate::app_confirmation::{CLI_IDENTIFIER, DAEMON_IDENTIFIER};
        assert_eq!(release_identifier("senate"), Some(CLI_IDENTIFIER));
        assert_eq!(release_identifier("senated"), Some(DAEMON_IDENTIFIER));
        assert_eq!(release_identifier("senated.exe"), Some(DAEMON_IDENTIFIER));
        assert_eq!(release_identifier("senatedw.exe"), None);
    }

    /// On an official macOS install, a release whose binaries are not
    /// signed with Senate's Developer ID is refused before anything
    /// installed changes.
    #[cfg(target_os = "macos")]
    #[test]
    fn unsigned_release_binaries_are_refused_on_an_official_install() {
        let dir = tempfile::tempdir().unwrap();
        let senate = dir.path().join("senate");
        let senated = dir.path().join("senated");
        std::fs::copy("/usr/bin/true", &senate).unwrap();
        std::fs::write(&senated, b"not code").unwrap();
        let files = vec![
            (senate.clone(), "senate".to_owned()),
            (senated, "senated".to_owned()),
        ];
        let error = verify_release_binaries(&files).unwrap_err().to_string();
        assert!(
            error.contains("dev.senate.cli") && error.contains("C9389K29F8"),
            "{error}"
        );
        assert!(verify_staged_release(&senate, Path::new("/x/senate")).is_err());
        assert!(verify_staged_release(&senate, Path::new("/x/README.md")).is_ok());
    }
}
