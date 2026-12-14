//! `senate update`: find the release to install, download its archive for
//! this platform, check it against the release's `SHA256SUMS.txt`, and put
//! the new `senate` and `senated` where the running `senate` lives.
//!
//! It reads releases exactly as `install.sh` and `install.ps1` do: the
//! latest tag from the `/releases/latest` redirect (the GitHub API as a
//! fallback), the archive `senate-<tag>-<target>.<tar.gz|zip>` with a
//! folder of the same name inside, and `SHA256SUMS.txt` beside it.
//! `SENATE_REPO` and `SENATE_DOWNLOAD_BASE_URL` mean what they mean there.
//!
//! Nothing installed is touched until the archive's checksum matches and
//! both binaries are out of it. A binary is never rewritten in place
//! (macOS kills a signed binary whose pages change under it): the new one
//! is copied beside the old under a temporary name and renamed over it, so
//! a running `senate` or `senated` keeps the file it started from. On
//! Windows, where a running `.exe` cannot be replaced, the old one is first
//! renamed aside to `<name>.old` and removed on a later run.
//!
//! The installed service runs its own copies in `<home>/bin`
//! (`senate setup service install` puts them there). When those exist
//! apart from where this `senate` lives, they are replaced the same way
//! after the install, so a service restart runs the new `senated`.
//!
//! Neither path needs GitHub. A `senate` that Cargo installed (in
//! `$CARGO_HOME/bin`), or `senate update --cargo`, is updated by
//! `cargo install`, the version read from the crates.io sparse index
//! (`SENATE_CRATES_INDEX_URL` for another registry). With
//! `SENATE_DOWNLOAD_BASE_URL` (a mirror) the latest version is the
//! mirror's `LATEST` file, crates.io and GitHub asked only when it has none.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use semver::Version;
use senate_core::Locale;
use serde::Serialize;
use sha2::{Digest, Sha256};

pub const DEFAULT_REPO: &str = "oops-rs/senate";
/// The crates.io sparse index (`SENATE_CRATES_INDEX_URL` replaces it).
pub const CRATES_INDEX: &str = "https://index.crates.io";
/// The crate `cargo install` updates (with `senated`).
pub const CRATE: &str = "senate";
const GITHUB: &str = "https://github.com";
const GITHUB_API: &str = "https://api.github.com";
const SUMS: &str = "SHA256SUMS.txt";
/// The binaries every release archive carries, without `.exe`.
pub const BINARIES: [&str; 2] = ["senate", "senated"];
const WINDOWS_LAUNCHER: &str = "senatedw.exe";

/// How a release archive is packed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveKind {
    TarGz,
    Zip,
}

impl ArchiveKind {
    fn extension(self) -> &'static str {
        match self {
            Self::TarGz => "tar.gz",
            Self::Zip => "zip",
        }
    }
}

/// A platform releases are built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub triple: &'static str,
    pub archive: ArchiveKind,
    /// `.exe` on Windows.
    pub exe_suffix: &'static str,
}

impl Target {
    pub const MACOS_ARM: Self = Self {
        triple: "aarch64-apple-darwin",
        archive: ArchiveKind::TarGz,
        exe_suffix: "",
    };
    pub const LINUX_X64: Self = Self {
        triple: "x86_64-unknown-linux-gnu",
        archive: ArchiveKind::TarGz,
        exe_suffix: "",
    };
    pub const LINUX_ARM: Self = Self {
        triple: "aarch64-unknown-linux-gnu",
        archive: ArchiveKind::TarGz,
        exe_suffix: "",
    };
    /// This machine, for `cargo install`, which builds for it whether or
    /// not releases are published for it.
    pub const HOST: Self = Self {
        triple: "host",
        archive: ArchiveKind::TarGz,
        exe_suffix: if cfg!(windows) { ".exe" } else { "" },
    };
    pub const WINDOWS_X64: Self = Self {
        triple: "x86_64-pc-windows-msvc",
        archive: ArchiveKind::Zip,
        exe_suffix: ".exe",
    };

    /// The platform this `senate` was built for.
    pub fn current(locale: Locale) -> anyhow::Result<Self> {
        let env = if cfg!(target_env = "gnu") {
            "gnu"
        } else if cfg!(target_env = "musl") {
            "musl"
        } else if cfg!(target_env = "msvc") {
            "msvc"
        } else {
            ""
        };
        Self::for_platform(std::env::consts::OS, std::env::consts::ARCH, env, locale)
    }

    /// The release target for `os`/`arch`/`env` as `std::env::consts` and
    /// `target_env` name them; a platform with no prebuilt binaries is
    /// refused with how to build them instead.
    pub fn for_platform(os: &str, arch: &str, env: &str, locale: Locale) -> anyhow::Result<Self> {
        match (os, arch, env) {
            ("macos", "aarch64", _) => Ok(Self::MACOS_ARM),
            ("macos", "x86_64", _) => bail!(
                "{}",
                locale.pick(
                    "Intel macOS（x86_64）没有预编译的版本；请用 Cargo 安装：cargo install senate senated",
                    "Intel macOS (x86_64) prebuilt binaries are not published; install via Cargo: cargo install senate senated",
                )
            ),
            ("linux", "x86_64", "gnu") => Ok(Self::LINUX_X64),
            ("linux", "aarch64", "gnu") => Ok(Self::LINUX_ARM),
            ("windows", "x86_64", _) => Ok(Self::WINDOWS_X64),
            _ => {
                let platform = if env.is_empty() {
                    format!("{os}/{arch}")
                } else {
                    format!("{os}/{arch}/{env}")
                };
                bail!(
                    "{}",
                    locale.pick(
                        format!("{platform} 没有预编译的版本；请用 Cargo 安装：cargo install senate senated"),
                        format!("no prebuilt binaries are published for {platform}; install via Cargo: cargo install senate senated"),
                    )
                )
            }
        }
    }

    /// `senate` or `senate.exe`.
    pub fn exe(&self, name: &str) -> String {
        format!("{name}{}", self.exe_suffix)
    }
}

/// Where releases come from.
#[derive(Debug, Clone)]
pub struct Source {
    /// `owner/name` on GitHub (`SENATE_REPO`).
    pub repo: String,
    /// `https://github.com`, or a test server.
    pub github: String,
    /// `https://api.github.com`, or a test server.
    pub api: String,
    /// The folder a version's assets are in, in place of
    /// `<github>/<repo>/releases/download/<tag>` (`SENATE_DOWNLOAD_BASE_URL`).
    pub download_base: Option<String>,
    /// The sparse registry index versions are read from
    /// (`SENATE_CRATES_INDEX_URL`, else crates.io).
    pub crates_index: String,
}

impl Source {
    pub fn from_env() -> Self {
        let var = |key| {
            std::env::var(key)
                .ok()
                .filter(|v: &String| !v.trim().is_empty())
        };
        Self {
            repo: var("SENATE_REPO").unwrap_or_else(|| DEFAULT_REPO.to_owned()),
            github: GITHUB.to_owned(),
            api: GITHUB_API.to_owned(),
            download_base: var("SENATE_DOWNLOAD_BASE_URL"),
            crates_index: var("SENATE_CRATES_INDEX_URL").unwrap_or_else(|| CRATES_INDEX.to_owned()),
        }
    }

    /// The index file of [`CRATE`] in `crates_index`.
    pub fn crate_index_url(&self) -> String {
        sparse_index_url(&self.crates_index, CRATE)
    }

    fn base(&self, tag: &str) -> String {
        match &self.download_base {
            Some(base) => base.trim_end_matches('/').to_owned(),
            None => format!("{}/{}/releases/download/{tag}", self.github, self.repo),
        }
    }

    /// The release's page, where the Senate app's `.dmg` is too.
    pub fn release_page(&self, tag: &str) -> String {
        format!("{}/{}/releases/tag/{tag}", self.github, self.repo)
    }
}

/// `0.18.0` or `v0.18.0` as the release tag (`v0.18.0`) and its version.
pub fn normalize_tag(text: &str, locale: Locale) -> anyhow::Result<(String, Version)> {
    let text = text.trim();
    let bare = text.strip_prefix('v').unwrap_or(text);
    let version = Version::parse(bare).map_err(|_| {
        anyhow::anyhow!(
            "{}",
            locale.pick(
                format!("不是有效的版本号：{text:?}（应形如 0.18.0 或 v0.18.0）"),
                format!("not a release version: {text:?} (expected e.g. 0.18.0 or v0.18.0)"),
            )
        )
    })?;
    Ok((format!("v{bare}"), version))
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

/// The marker Senate.app writes beside the `senate` and `senated` it
/// installs, and in the Senate home it set up
/// (apps/macos/Senate/ManagedDaemon.swift).
pub const APP_MANAGED_MARKER: &str = ".managed-by-app";

/// Whether `exe` (canonical) is a `senate` Senate.app manages: in an app
/// bundle's `Contents/Helpers`, under the app's
/// `Application Support/ai.elata.senate.macos` (or legacy `dev.senate.app`),
/// or beside its marker; or whether the Senate home `home` is one the
/// app set up. Senate.app updates those
/// binaries itself, so `senate update` leaves them alone. A binary someone
/// installed by hand elsewhere, for a home they set up, is not.
pub fn app_managed(exe: &Path, home: Option<&Path>) -> bool {
    let in_bundle = exe.parent().is_some_and(|helpers| {
        helpers.ends_with("Contents/Helpers")
            && helpers
                .parent()
                .and_then(Path::parent)
                .and_then(Path::extension)
                .is_some_and(|ext| ext == "app")
    });
    let in_support = exe.ancestors().any(|dir| {
        dir.ends_with("Library/Application Support/ai.elata.senate.macos")
            || dir.ends_with("Library/Application Support/dev.senate.app")
    });
    let marked = |dir: Option<&Path>| dir.is_some_and(|d| d.join(APP_MANAGED_MARKER).exists());
    in_bundle || in_support || marked(exe.parent()) || marked(home)
}

/// Why `senate update` refuses an app-managed `senate`.
pub fn app_managed_message(locale: Locale) -> &'static str {
    locale.pick(
        "Senate 由 Senate.app 管理。请更新 Senate.app 来升级 senate 和 senated。",
        "Senate is managed by Senate.app. Update Senate.app to upgrade `senate` and `senated`.",
    )
}

/// What `senate update` would do, before it downloads anything.
#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub repo: String,
    pub target: &'static str,
    pub archive_kind: ArchiveKind,
    pub current_version: String,
    pub tag: String,
    pub target_version: String,
    /// The release is newer than this `senate`.
    pub update_available: bool,
    /// What this run installs: newer for the latest release; any other
    /// version when one was named; anything with `--force`.
    pub will_install: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub archive_url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub checksums_url: String,
    pub install_dir: PathBuf,
    /// The service's own copies (`<home>/bin`), updated after
    /// `install_dir`: see [`service_copies_dir`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_dir: Option<PathBuf>,
    /// The running `senate` is Homebrew's: `brew upgrade senate` updates it.
    pub homebrew: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub release_page: String,
    /// Installed by `cargo install` instead of a release archive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cargo: Option<CargoPlan>,
}

/// How a Cargo install is updated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CargoPlan {
    /// The sparse index file the version came from.
    pub index_url: String,
    /// `cargo install …`, as run.
    pub command: Vec<String>,
}

impl Plan {
    pub fn archive_name(&self) -> String {
        format!(
            "senate-{}-{}.{}",
            self.tag,
            self.target,
            self.archive_kind.extension()
        )
    }

    fn stem(&self) -> String {
        format!("senate-{}-{}", self.tag, self.target)
    }
}

/// What was asked of `senate update`.
#[derive(Debug, Clone, Default)]
pub struct Want {
    /// A release named with `--version`; the latest when none.
    pub version: Option<String>,
    pub force: bool,
}

/// The HTTP client releases are read with.
fn client(redirects: bool) -> anyhow::Result<reqwest::Client> {
    let policy = if redirects {
        reqwest::redirect::Policy::limited(10)
    } else {
        reqwest::redirect::Policy::none()
    };
    Ok(reqwest::Client::builder()
        .user_agent(concat!("senate/", env!("CARGO_PKG_VERSION")))
        .redirect(policy)
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .build()?)
}

/// The latest release's tag: where `/releases/latest` redirects, else what
/// the GitHub API says.
pub async fn latest_tag(source: &Source, locale: Locale) -> anyhow::Result<String> {
    let url = format!("{}/{}/releases/latest", source.github, source.repo);
    if let Ok(response) = client(false)?.get(&url).send().await
        && response.status().is_redirection()
        && let Some(tag) = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .and_then(tag_from_location)
    {
        return Ok(tag);
    }
    #[derive(serde::Deserialize)]
    struct Latest {
        tag_name: String,
    }
    let api = format!("{}/repos/{}/releases/latest", source.api, source.repo);
    let latest: Option<Latest> = async {
        client(true)
            .ok()?
            .get(&api)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()
    }
    .await;
    match latest {
        Some(latest) if !latest.tag_name.trim().is_empty() => Ok(latest.tag_name.trim().to_owned()),
        _ => bail!(
            "{}",
            locale.pick(
                format!(
                    "无法从 {}/{}/releases 获取最新版本（用 --version vX.Y.Z 指定版本）",
                    source.github, source.repo
                ),
                format!(
                    "could not resolve the latest release tag from {}/{}/releases (pass --version vX.Y.Z explicitly)",
                    source.github, source.repo
                ),
            )
        ),
    }
}

/// `v0.18.0` out of `…/releases/tag/v0.18.0` (with any query dropped).
fn tag_from_location(location: &str) -> Option<String> {
    let (_, tag) = location.split_once("/releases/tag/")?;
    let tag = tag.split(['?', '#', '/']).next()?.trim();
    (!tag.is_empty()).then(|| tag.to_owned())
}

/// Resolve what to install, for the `senate` at `exe` at `current`.
pub async fn plan(
    source: &Source,
    target: Target,
    want: &Want,
    current: &Version,
    exe: &Path,
    cellar: Option<&Path>,
    locale: Locale,
) -> anyhow::Result<Plan> {
    let exe = exe
        .canonicalize()
        .with_context(|| format!("resolving {}", exe.display()))?;
    let install_dir = exe
        .parent()
        .context("the running senate has no parent directory")?
        .to_path_buf();
    let tag = match &want.version {
        Some(version) => version.clone(),
        None => match &source.download_base {
            Some(base) => mirror_latest(source, base, locale).await?,
            None => latest_tag(source, locale).await?,
        },
    };
    let (tag, version) = normalize_tag(&tag, locale)?;
    let update_available = version > *current;
    let will_install = want.force
        || if want.version.is_some() {
            version != *current
        } else {
            update_available
        };
    let base = source.base(&tag);
    let mut plan = Plan {
        repo: source.repo.clone(),
        target: target.triple,
        archive_kind: target.archive,
        current_version: current.to_string(),
        target_version: version.to_string(),
        update_available,
        will_install,
        archive_url: String::new(),
        checksums_url: format!("{base}/{SUMS}"),
        install_dir,
        service_dir: None,
        homebrew: homebrew_managed(&exe, cellar),
        release_page: source.release_page(&tag),
        cargo: None,
        tag,
    };
    plan.archive_url = format!("{base}/{}", plan.archive_name());
    Ok(plan)
}

/// The checksum `SHA256SUMS.txt` lists for `name` (`<hex>  <name>` or
/// `<hex> *<name>`), lowercased.
pub fn expected_sum(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let hash = fields.next()?;
        let file = fields.next()?;
        let file = file.strip_prefix('*').unwrap_or(file);
        (file == name && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

/// Check `archive` against the release's checksums.
pub fn verify(archive: &[u8], sums: &str, name: &str, locale: Locale) -> anyhow::Result<String> {
    let expected = expected_sum(sums, name).ok_or_else(|| {
        anyhow::anyhow!(
            "{}",
            locale.pick(
                format!("{SUMS} 中没有 {name} 的校验和"),
                format!("checksum entry for {name} not found in {SUMS}"),
            )
        )
    })?;
    let actual = hex::encode(Sha256::digest(archive));
    if actual != expected {
        bail!(
            "{}",
            locale.pick(
                format!("{name} 的 SHA-256 不符：应为 {expected}，实为 {actual}；没有改动任何已安装的文件"),
                format!("SHA-256 mismatch for {name}: expected {expected}, got {actual}; nothing installed was changed"),
            )
        );
    }
    Ok(actual)
}

/// Take `names` out of the archive's `stem/` folder into `dir`, and nothing
/// else. Older Windows archives can omit the service launcher.
pub fn extract(
    kind: ArchiveKind,
    archive: &[u8],
    stem: &str,
    names: &[String],
    dir: &Path,
) -> anyhow::Result<Vec<PathBuf>> {
    let wanted = |path: &str| -> Option<usize> {
        let path = path.replace('\\', "/");
        let path = path.strip_prefix("./").unwrap_or(&path);
        let (folder, file) = path.split_once('/')?;
        (folder == stem)
            .then(|| names.iter().position(|name| name == file))
            .flatten()
    };
    let mut found: Vec<Option<PathBuf>> = vec![None; names.len()];
    let mut write = |index: usize, reader: &mut dyn Read| -> anyhow::Result<()> {
        let path = dir.join(&names[index]);
        let mut file = std::fs::File::create(&path)?;
        std::io::copy(reader, &mut file)?;
        found[index] = Some(path);
        Ok(())
    };
    match kind {
        ArchiveKind::TarGz => {
            let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(Cursor::new(archive)));
            for entry in tar.entries()? {
                let mut entry = entry?;
                if !entry.header().entry_type().is_file() {
                    continue;
                }
                let path = entry.path()?.to_string_lossy().into_owned();
                if let Some(index) = wanted(&path) {
                    write(index, &mut entry)?;
                }
            }
        }
        ArchiveKind::Zip => {
            let mut zip = zip::ZipArchive::new(Cursor::new(archive))?;
            for i in 0..zip.len() {
                let mut entry = zip.by_index(i)?;
                if !entry.is_file() {
                    continue;
                }
                let path = entry.name()?.into_owned();
                if let Some(index) = wanted(&path) {
                    write(index, &mut entry)?;
                }
            }
        }
    }
    names
        .iter()
        .zip(found)
        .filter_map(|(name, path)| {
            if path.is_none() && kind == ArchiveKind::Zip && name == WINDOWS_LAUNCHER {
                return None;
            }
            Some(path.with_context(|| format!("the archive has no {stem}/{name}")))
        })
        .collect()
}

/// Put each `(new, name)` in `dir` as `name`. All are copied in beside
/// their destinations first; only when every copy is there is any renamed
/// over the old, so a failure before that leaves the old ones untouched.
/// `aside`: rename the old one to `<name>.old` first (Windows).
pub fn replace_binaries(
    dir: &Path,
    files: &[(PathBuf, String)],
    aside: bool,
) -> anyhow::Result<()> {
    replace_binaries_with(dir, files, aside, &mut |_, _| Ok(false)).map(drop)
}

/// [`replace_binaries`], with `prepare(staged, dest)` run on each staged
/// copy before any is renamed into place (where the service's `senated` is
/// signed). Returns, for each file, what `prepare` said.
pub fn replace_binaries_with(
    dir: &Path,
    files: &[(PathBuf, String)],
    aside: bool,
    prepare: &mut dyn FnMut(&Path, &Path) -> anyhow::Result<bool>,
) -> anyhow::Result<Vec<bool>> {
    let pid = std::process::id();
    let mut prepared = Vec::with_capacity(files.len());
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
    let unstage = |staged: &[(PathBuf, PathBuf)]| {
        for (tmp, _) in staged {
            let _ = std::fs::remove_file(tmp);
        }
    };
    for (new, name) in files {
        let tmp = dir.join(format!(".{name}.new.{pid}"));
        let dest = dir.join(name);
        match stage(new, &tmp).and_then(|()| prepare(&tmp, &dest)) {
            Ok(done) => prepared.push(done),
            Err(error) => {
                let _ = std::fs::remove_file(&tmp);
                unstage(&staged);
                return Err(error).with_context(|| format!("writing {}", tmp.display()));
            }
        }
        staged.push((tmp, dest));
    }
    for (done, (tmp, dest)) in staged.iter().enumerate() {
        if let Err(error) = swap(tmp, dest, aside) {
            unstage(&staged[done..]);
            return Err(error).with_context(|| format!("replacing {}", dest.display()));
        }
    }
    Ok(prepared)
}

fn stage(new: &Path, tmp: &Path) -> anyhow::Result<()> {
    std::fs::copy(new, tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Rename `tmp` over `dest`: a new file, never the old one rewritten.
fn swap(tmp: &Path, dest: &Path, aside: bool) -> anyhow::Result<()> {
    let old = aside_name(dest);
    let moved = aside && dest.exists();
    if moved {
        // A `.old` an earlier update left may still be running: then this
        // one goes aside under a name of its own.
        let old = if std::fs::remove_file(&old).is_ok() || !old.exists() {
            old
        } else {
            let mut name = old.into_os_string();
            name.push(format!(".{}", std::process::id()));
            PathBuf::from(name)
        };
        std::fs::rename(dest, &old)?;
        if let Err(error) = std::fs::rename(tmp, dest) {
            let _ = std::fs::rename(&old, dest);
            return Err(error.into());
        }
        return Ok(());
    }
    std::fs::rename(tmp, dest)?;
    Ok(())
}

fn aside_name(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(".old");
    PathBuf::from(name)
}

/// Remove what an earlier update renamed aside in `dir` (`senate.exe.old`
/// and the like), where nothing runs it any more.
pub fn remove_aside(dir: &Path, target: Target) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let launcher = (target.exe_suffix == ".exe").then_some(format!("{WINDOWS_LAUNCHER}.old"));
    let prefixes: Vec<String> = BINARIES
        .iter()
        .map(|bin| format!("{}.old", target.exe(bin)))
        .chain(launcher)
        .collect();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if prefixes.iter().any(|prefix| {
            name.strip_prefix(prefix.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        }) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// On Windows, as `senate` starts: remove the binaries the last update
/// renamed aside next to it. Two removals that fail while those still run.
pub fn remove_aside_beside_self() {
    if !cfg!(windows) {
        return;
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        remove_aside(&dir, Target::WINDOWS_X64);
    }
}

/// Byte-level progress while downloading the release archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
}

/// Status and byte-progress updates emitted by [`install_with_progress`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    Message(String),
    Download(DownloadProgress),
    DownloadFinished(DownloadProgress),
}

/// Download, check and install the plan's release. Progress goes to
/// `progress`. Returns the paths written.
pub async fn install(
    plan: &Plan,
    target: Target,
    locale: Locale,
    progress: &mut dyn FnMut(String),
) -> anyhow::Result<Vec<PathBuf>> {
    install_with_progress(plan, target, locale, &mut |event| {
        if let Progress::Message(line) = event {
            progress(line);
        }
    })
    .await
}

/// Download, check and install the plan's release, streaming byte-level
/// download progress to `progress`. Returns the paths written.
pub async fn install_with_progress(
    plan: &Plan,
    target: Target,
    locale: Locale,
    progress: &mut dyn FnMut(Progress),
) -> anyhow::Result<Vec<PathBuf>> {
    let name = plan.archive_name();
    let client = client(true)?;
    progress(Progress::Message(locale.pick(
        format!("正在下载 {name}（{}）…", plan.tag),
        format!("downloading {name} ({})...", plan.tag),
    )));
    let archive = download_with_progress(&client, &plan.archive_url, progress)
        .await
        .map_err(|error| {
            error.context(locale.pick(
                format!("版本 {} 可能没有 {} 的预编译文件", plan.tag, plan.target),
                format!(
                    "check that release {} has prebuilt binaries for {}",
                    plan.tag, plan.target
                ),
            ))
        })?;
    let sums = client
        .get(&plan.checksums_url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("downloading {}", plan.checksums_url))?
        .bytes()
        .await
        .with_context(|| format!("downloading {}", plan.checksums_url))?;
    let sums = String::from_utf8_lossy(&sums);
    let digest = verify(&archive, &sums, &name, locale)?;
    progress(Progress::Message(locale.pick(
        format!("SHA-256 校验通过（{digest}）"),
        format!("verified SHA-256 ({digest})"),
    )));

    let unpacked = tempfile::tempdir().context("creating a temporary directory")?;
    let mut names: Vec<String> = BINARIES.iter().map(|bin| target.exe(bin)).collect();
    if target.exe_suffix == ".exe" {
        names.push(WINDOWS_LAUNCHER.to_owned());
    }
    let extracted = extract(
        plan.archive_kind,
        &archive,
        &plan.stem(),
        &names,
        unpacked.path(),
    )?;
    // The optional launcher is last, so every returned path matches its name.
    let files: Vec<(PathBuf, String)> = extracted.into_iter().zip(names).collect();
    replace_binaries(&plan.install_dir, &files, target.exe_suffix == ".exe").map_err(|error| {
        error.context(locale.pick(
            format!("无法写入 {}", plan.install_dir.display()),
            format!("could not install into {}", plan.install_dir.display()),
        ))
    })?;
    Ok(files
        .into_iter()
        .map(|(_, name)| plan.install_dir.join(name))
        .collect())
}

/// Where the installed service's own copies of the programs are, when an
/// update must replace them too: `<home>/bin` already holds a `senated` or
/// `senate` (or the service is installed and runs from there), it is not
/// `install_dir` itself, and Senate.app does not manage it. Only looks:
/// creates and changes nothing.
pub fn service_copies_dir(
    install_dir: &Path,
    home: &Path,
    service_installed: bool,
    target: Target,
) -> Option<PathBuf> {
    let dir = home.join("bin").canonicalize().ok()?;
    if !dir.is_dir() {
        return None;
    }
    let same = install_dir
        .canonicalize()
        .is_ok_and(|install_dir| install_dir == dir);
    let managed = [home, dir.as_path()]
        .iter()
        .any(|d| d.join(APP_MANAGED_MARKER).exists());
    if same || managed {
        return None;
    }
    let holds_ours = BINARIES
        .iter()
        .any(|bin| dir.join(target.exe(bin)).is_file());
    (holds_ours || service_installed).then_some(dir)
}

/// What became of the service's own copies after an install.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ServiceSync {
    /// There were none to keep in step (see [`service_copies_dir`]).
    #[default]
    Untouched,
    /// The new programs replaced them: `paths`, in `dir`.
    Synced { dir: PathBuf, paths: Vec<PathBuf> },
    /// They could not be replaced and still are the old version.
    Failed { dir: PathBuf, error: String },
}

impl ServiceSync {
    /// The paths this wrote.
    pub fn paths(&self) -> &[PathBuf] {
        match self {
            Self::Synced { paths, .. } => paths,
            Self::Untouched | Self::Failed { .. } => &[],
        }
    }

    /// What to tell someone whose service copies are still old.
    pub fn warning(&self, locale: Locale) -> Option<String> {
        let Self::Failed { dir, error } = self else {
            return None;
        };
        Some(locale.pick(
            format!(
                "警告：无法更新服务在 {} 中的 senate 和 senated（{error}），服务仍在运行旧版本。准备好后请在你自己的终端运行：senate setup service install --yes",
                dir.display()
            ),
            format!(
                "warning: could not update the service's senate and senated in {} ({error}); the service still runs the old version. When ready, run from your own terminal: senate setup service install --yes",
                dir.display()
            ),
        ))
    }
}

/// Replace the service's own copies in `plan.service_dir` with the
/// programs just `installed` (paths [`install_with_progress`] returned),
/// each staged beside its destination and renamed over it, so a running
/// `senated` keeps the file it started from.
pub fn sync_service_copies(plan: &Plan, target: Target, installed: &[PathBuf]) -> ServiceSync {
    let Some(dir) = plan.service_dir.clone() else {
        return ServiceSync::Untouched;
    };
    let files: Vec<(PathBuf, String)> = installed
        .iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_string_lossy().into_owned();
            Some((path.clone(), name))
        })
        .collect();
    let aside = target.exe_suffix == ".exe";
    if aside {
        remove_aside(&dir, target);
    }
    // The service's `senated` is signed as it is staged, before the
    // rename (see `service::prepare_staged_program`); one signed so is
    // recorded as a current copy of what it was copied from.
    let synced = replace_binaries_with(&dir, &files, aside, &mut |staged, dest| {
        crate::service::prepare_staged_program(staged, dest)
    })
    .and_then(|signed| {
        for ((from, name), signed) in files.iter().zip(signed) {
            let bytes =
                std::fs::read(from).with_context(|| format!("reading {}", from.display()))?;
            crate::service::record_signed_copy(&dir.join(name), &bytes, signed)?;
        }
        Ok(())
    });
    match synced {
        Ok(()) => ServiceSync::Synced {
            paths: files.into_iter().map(|(_, name)| dir.join(name)).collect(),
            dir,
        },
        Err(error) => ServiceSync::Failed {
            dir,
            error: format!("{error:#}"),
        },
    }
}

/// After the service's copies were synced: pin the new `<home>/bin/senated`
/// in place of the old one (macOS, when a pin is recorded), so the service
/// restarted onto it still proves itself. `Some` warning when that failed.
pub fn refresh_service_pin(service: &ServiceSync, locale: Locale) -> Option<String> {
    let ServiceSync::Synced { dir, .. } = service else {
        return None;
    };
    #[cfg(target_os = "macos")]
    {
        let home = dir.parent()?;
        let senated = dir.join("senated");
        if !senated.is_file() {
            return None;
        }
        crate::app_confirmation::macos::refresh_daemon_pin(home, &senated)
            .err()
            .map(|error| {
                locale.pick(
                    format!(
                        "警告：无法更新已固定的 senated 代码哈希（{error:#}）。准备好后请在你自己的终端运行：senate setup service install --yes"
                    ),
                    format!(
                        "warning: could not re-pin the updated senated's code hash ({error:#}). When ready, run from your own terminal: senate setup service install --yes"
                    ),
                )
            })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (dir, locale);
        None
    }
}

async fn download_with_progress(
    client: &reqwest::Client,
    url: &str,
    progress: &mut dyn FnMut(Progress),
) -> anyhow::Result<Vec<u8>> {
    let mut response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("downloading {url}"))?;
    let total = response.content_length();
    let capacity = total
        .and_then(|n| usize::try_from(n).ok())
        .map(|n| n.min(256 * 1024 * 1024))
        .unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    let mut downloaded: u64 = 0;
    progress(Progress::Download(DownloadProgress { downloaded, total }));
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("downloading {url}"))?
    {
        bytes.extend_from_slice(&chunk);
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        progress(Progress::Download(DownloadProgress { downloaded, total }));
    }
    progress(Progress::DownloadFinished(DownloadProgress {
        downloaded,
        total,
    }));
    Ok(bytes)
}

/// What to run after an install: the service runs the new `senated` once
/// restarted when its copies were updated, else once reinstalled; the
/// Senate app is updated on its own.
pub fn next_steps(
    plan: &Plan,
    service_installed: bool,
    service: &ServiceSync,
    app_installed: bool,
    locale: Locale,
) -> String {
    let mut out = String::new();
    if let ServiceSync::Synced { dir, .. } = service {
        out.push_str(&locale.pick(
            format!(
                "服务在 {} 中的 senate 和 senated 也已更新。\n",
                dir.display()
            ),
            format!(
                "The service's senate and senated in {} were updated too.\n",
                dir.display()
            ),
        ));
    }
    out.push_str(locale.pick("\n下一步：\n", "\nNext steps:\n"));
    if let ServiceSync::Failed { dir, .. } = service {
        out.push_str(&locale.pick(
            format!(
                "  senate setup service install --yes   {} 中的服务程序仍是旧版本：重新安装服务以运行新的 senated\n",
                dir.display()
            ),
            format!(
                "  senate setup service install --yes   The service's programs in {} are still the old version: reinstall the service to run the new senated\n",
                dir.display()
            ),
        ));
    } else if service_installed && matches!(service, ServiceSync::Synced { .. }) {
        out.push_str(locale.pick(
            "  senate setup service restart         准备好后在你自己的终端运行，让后台守护进程切换到新的 senated（正在运行的守护进程未被重启）\n",
            "  senate setup service restart         Run from your own terminal when ready, so the background daemon switches to the new senated (the running daemon was not restarted)\n",
        ));
    } else if service_installed {
        out.push_str(locale.pick(
            "  senate setup service install --yes   让服务运行新的 senated（正在运行的守护进程未被重启）\n",
            "  senate setup service install --yes   Run the new senated as the service (the running daemon was not restarted)\n",
        ));
    } else {
        out.push_str(locale.pick(
            "  重启正在运行的 senated，让它运行新版本\n",
            "  Restart senated if it is running, to run the new version\n",
        ));
    }
    out.push_str(locale.pick(
        "  senate setup doctor                  检查一切正常\n",
        "  senate setup doctor                  Check that everything is in order\n",
    ));
    if app_installed && !plan.release_page.is_empty() {
        out.push_str(&locale.pick(
            format!(
                "\n也在用 Senate 应用？在 {} 下载 Senate-{}.dmg。\n",
                plan.release_page, plan.target_version
            ),
            format!(
                "\nAlso using the Senate app? Senate-{}.dmg is on {}\n",
                plan.target_version, plan.release_page
            ),
        ));
    }
    out
}

/// The latest version a mirror (`SENATE_DOWNLOAD_BASE_URL`) offers: its
/// `LATEST` file (`v0.36.0` or `0.36.0`). Only when it has none (404) is
/// the version read from the crates index, then GitHub.
pub async fn mirror_latest(source: &Source, base: &str, locale: Locale) -> anyhow::Result<String> {
    let url = format!("{}/LATEST", base.trim_end_matches('/'));
    let response = client(true)?
        .get(&url)
        .send()
        .await
        .with_context(|| format!("reading {url}"))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return match crates_latest(source, None, locale).await {
            Ok(version) => Ok(format!("v{version}")),
            Err(_) => latest_tag(source, locale).await,
        };
    }
    let body = response
        .error_for_status()
        .with_context(|| format!("reading {url}"))?
        .bytes()
        .await
        .with_context(|| format!("reading {url}"))?;
    let text = std::str::from_utf8(&body).unwrap_or_default().trim();
    if text.is_empty() || text.len() > 64 || text.contains(char::is_whitespace) {
        bail!(
            "{}",
            locale.pick(
                format!("{url} 不是一个版本号（应为一行，形如 v0.36.0）"),
                format!("{url} does not name a version (expected one line such as v0.36.0)"),
            )
        );
    }
    normalize_tag(text, locale).map(|(tag, _)| tag)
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

/// The index file of crate `name` in the sparse registry at `index`
/// (`sparse+` and a trailing `/` allowed): `se/na/senate` for `senate`.
pub fn sparse_index_url(index: &str, name: &str) -> String {
    let index = index.strip_prefix("sparse+").unwrap_or(index);
    let index = index.trim_end_matches('/');
    let lower = name.to_ascii_lowercase();
    let path = match lower.len() {
        1 => format!("1/{lower}"),
        2 => format!("2/{lower}"),
        3 => format!("3/{}/{lower}", &lower[..1]),
        _ => format!("{}/{}/{lower}", &lower[..2], &lower[2..4]),
    };
    format!("{index}/{path}")
}

/// The version to install out of a sparse index file (one JSON object a
/// line): `want` when it is there and not yanked, else the highest
/// version not yanked (pre-releases only when nothing else is).
pub fn version_from_sparse_index(body: &str, want: Option<&Version>) -> Option<Version> {
    #[derive(serde::Deserialize)]
    struct Entry {
        vers: String,
        #[serde(default)]
        yanked: bool,
    }
    let versions: Vec<Version> = body
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Entry>(line).ok())
        .filter(|entry| !entry.yanked)
        .filter_map(|entry| Version::parse(entry.vers.trim()).ok())
        .collect();
    if let Some(want) = want {
        return versions.into_iter().find(|version| version == want);
    }
    let stable = versions
        .iter()
        .filter(|version| version.pre.is_empty())
        .max();
    stable.or_else(|| versions.iter().max()).cloned()
}

/// The newest `senate` in the crates index, or `want` if it is there.
pub async fn crates_latest(
    source: &Source,
    want: Option<&Version>,
    locale: Locale,
) -> anyhow::Result<Version> {
    let url = source.crate_index_url();
    let body = client(true)?
        .get(&url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("reading {url}"))?
        .text()
        .await
        .with_context(|| format!("reading {url}"))?;
    version_from_sparse_index(&body, want).ok_or_else(|| {
        anyhow::anyhow!(
            "{}",
            match want {
                Some(want) => locale.pick(
                    format!("{url} 中没有可安装的 {CRATE} {want}（不存在或已撤回）"),
                    format!("{url} has no installable {CRATE} {want} (missing or yanked)"),
                ),
                None => locale.pick(
                    format!("{url} 中没有可安装的 {CRATE} 版本"),
                    format!("{url} lists no installable {CRATE} version"),
                ),
            }
        )
    })
}

/// The `cargo` to run: `$CARGO`, else `cargo` on `PATH`.
pub fn cargo_program() -> std::ffi::OsString {
    std::env::var_os("CARGO")
        .filter(|cargo| !cargo.is_empty())
        .unwrap_or_else(|| "cargo".into())
}

/// Resolve a `cargo install` of `senate` and `senated` for the `senate` at
/// `exe` at `current`. Into Cargo's own bin directory when `exe` is
/// there; else (`--cargo`) into `exe`'s, through `--root`.
pub async fn plan_cargo(
    source: &Source,
    want: &Want,
    current: &Version,
    exe: &Path,
    cargo_bin: Option<&Path>,
    locale: Locale,
) -> anyhow::Result<Plan> {
    let exe = exe
        .canonicalize()
        .with_context(|| format!("resolving {}", exe.display()))?;
    let dir = exe
        .parent()
        .context("the running senate has no parent directory")?
        .to_path_buf();
    let named = want
        .version
        .as_deref()
        .map(|text| normalize_tag(text, locale))
        .transpose()?;
    let version = match &named {
        // A named version is checked against the index when it can be
        // read; cargo itself refuses one that is not there.
        Some((_, version)) => match crates_latest(source, Some(version), locale).await {
            Ok(version) => version,
            Err(error) if error.chain().any(|cause| cause.is::<reqwest::Error>()) => {
                version.clone()
            }
            Err(error) => return Err(error),
        },
        None => crates_latest(source, None, locale).await?,
    };
    let root = if cargo_managed(&exe, cargo_bin) {
        None
    } else {
        anyhow::ensure!(
            dir.file_name().is_some_and(|name| name == "bin"),
            "{}",
            locale.pick(
                format!(
                    "{} 不是 bin 目录，cargo install 无法安装到这里；请运行 cargo install --locked senate senated",
                    dir.display()
                ),
                format!(
                    "{} is not a bin directory cargo install can install into; run cargo install --locked senate senated",
                    dir.display()
                ),
            )
        );
        dir.parent().map(Path::to_path_buf)
    };
    let update_available = version > *current;
    let will_install = want.force
        || if named.is_some() {
            version != *current
        } else {
            update_available
        };
    let mut command: Vec<String> = [
        cargo_program().to_string_lossy().into_owned(),
        "install".into(),
        "--locked".into(),
        "--version".into(),
        version.to_string(),
    ]
    .into();
    if want.force {
        command.push("--force".into());
    }
    if let Some(root) = &root {
        command.push("--root".into());
        command.push(root.display().to_string());
    }
    command.extend(BINARIES.map(str::to_owned));
    Ok(Plan {
        repo: CRATE.to_owned(),
        target: "cargo",
        archive_kind: ArchiveKind::TarGz,
        current_version: current.to_string(),
        tag: format!("v{version}"),
        target_version: version.to_string(),
        update_available,
        will_install,
        archive_url: String::new(),
        checksums_url: String::new(),
        install_dir: dir,
        service_dir: None,
        homebrew: false,
        release_page: String::new(),
        cargo: Some(CargoPlan {
            index_url: source.crate_index_url(),
            command,
        }),
    })
}

/// Run the plan's `cargo install`, its output passed through to stderr.
/// Returns the `senate` and `senated` it put in `install_dir`.
pub fn install_cargo(plan: &Plan, target: Target, locale: Locale) -> anyhow::Result<Vec<PathBuf>> {
    let cargo = plan
        .cargo
        .as_ref()
        .context("this update is not a cargo install")?;
    let (program, args) = cargo
        .command
        .split_first()
        .context("an empty cargo command")?;
    let status = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .status()
        .with_context(|| {
            locale.pick(
                format!("无法运行 {program}（设置 CARGO 指向 cargo）"),
                format!("could not run {program} (set CARGO to cargo's path)"),
            )
        })?;
    anyhow::ensure!(
        status.success(),
        "{}",
        locale.pick(
            format!(
                "{} 失败（{status}）；没有改动服务的副本",
                cargo.command.join(" ")
            ),
            format!(
                "{} failed ({status}); the service's copies were not changed",
                cargo.command.join(" ")
            ),
        )
    );
    let installed: Vec<PathBuf> = BINARIES
        .iter()
        .map(|bin| plan.install_dir.join(target.exe(bin)))
        .collect();
    for path in &installed {
        anyhow::ensure!(
            path.is_file(),
            "cargo install did not leave {}",
            path.display()
        );
    }
    Ok(installed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::io::Write as _;

    const EN: Locale = Locale::En;

    #[test]
    fn versions_compare_as_semver_and_take_an_optional_v() {
        let (tag, v) = normalize_tag("0.18.0", EN).unwrap();
        assert_eq!(
            (tag.as_str(), v.to_string().as_str()),
            ("v0.18.0", "0.18.0")
        );
        let (tag, v2) = normalize_tag(" v0.18.0 ", EN).unwrap();
        assert_eq!(tag, "v0.18.0");
        assert_eq!(v, v2);
        assert!(Version::parse("0.17.2").unwrap() < v);
        assert!(Version::parse("0.9.0").unwrap() < Version::parse("0.10.0").unwrap());
        assert!(
            normalize_tag("v0.18.0-rc.1", EN).unwrap().1 < normalize_tag("0.18.0", EN).unwrap().1
        );
        for bad in ["latest", "", "v", "0.18", "vv0.18.0"] {
            assert!(normalize_tag(bad, EN).is_err(), "{bad:?}");
        }
        let zh = normalize_tag("nope", Locale::Zh).unwrap_err().to_string();
        assert!(zh.contains("版本号"), "{zh}");
    }

    #[test]
    fn targets_match_the_release_matrix_and_intel_macs_are_sent_to_cargo() {
        let t = |os, arch, env| Target::for_platform(os, arch, env, EN);
        assert_eq!(t("macos", "aarch64", "").unwrap(), Target::MACOS_ARM);
        assert_eq!(t("linux", "x86_64", "gnu").unwrap(), Target::LINUX_X64);
        assert_eq!(t("linux", "aarch64", "gnu").unwrap(), Target::LINUX_ARM);
        assert_eq!(t("windows", "x86_64", "msvc").unwrap(), Target::WINDOWS_X64);
        assert_eq!(Target::WINDOWS_X64.archive, ArchiveKind::Zip);
        assert_eq!(Target::WINDOWS_X64.exe("senated"), "senated.exe");
        let intel = t("macos", "x86_64", "").unwrap_err().to_string();
        assert!(intel.contains("Intel macOS"), "{intel}");
        assert!(intel.contains("cargo install senate senated"), "{intel}");
        let musl = t("linux", "x86_64", "musl").unwrap_err().to_string();
        assert!(musl.contains("linux/x86_64/musl"), "{musl}");
        assert!(t("freebsd", "x86_64", "").is_err());
        Target::current(EN).ok();
    }

    #[test]
    fn homebrew_cellars_are_recognised() {
        let brew = |p: &str| homebrew_managed(Path::new(p), None);
        assert!(brew("/opt/homebrew/Cellar/senate/0.17.2/bin/senate"));
        assert!(brew("/usr/local/Cellar/senate/0.17.2/bin/senate"));
        assert!(brew(
            "/home/linuxbrew/.linuxbrew/Cellar/senate/0.17.2/bin/senate"
        ));
        assert!(!brew("/Users/me/.local/bin/senate"));
        assert!(!brew("/opt/homebrew-not/Cellar/senate"));
        assert!(!brew("/usr/local/bin/senate"));
        assert!(homebrew_managed(
            Path::new("/custom/brew/Cellar/senate/1/bin/senate"),
            Some(Path::new("/custom/brew/Cellar"))
        ));
    }

    #[test]
    fn app_managed_binaries_are_recognised_by_place_or_marker() {
        let none = |p: &str| app_managed(Path::new(p), None);
        assert!(none("/Applications/Senate.app/Contents/Helpers/senate"));
        assert!(none(
            "/Users/me/Applications/Senate.app/Contents/Helpers/senate"
        ));
        assert!(none(
            "/Users/me/Library/Application Support/dev.senate.app/bin/senate"
        ));
        assert!(none(
            "/Users/me/Library/Application Support/ai.elata.senate.macos/bin/senate"
        ));
        assert!(!none(
            "/Users/me/Library/Application Support/ai.elata.senate.macos.old/bin/senate"
        ));
        assert!(!none("/Users/me/.local/bin/senate"));
        assert!(!none("/opt/homebrew/Cellar/senate/0.25.0/bin/senate"));
        assert!(!none("/Users/me/src/Contents/Helpers/senate"));
        assert!(!none(
            "/Users/me/Library/Application Support/dev.senate.app.old/bin/senate"
        ));

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let exe = bin.join("senate");
        assert!(!app_managed(&exe, Some(&home)));
        std::fs::write(home.join(APP_MANAGED_MARKER), "Senate.app\n").unwrap();
        assert!(app_managed(&exe, Some(&home)));
        assert!(!app_managed(&exe, None));
        std::fs::write(bin.join(APP_MANAGED_MARKER), "0.25.0\n").unwrap();
        assert!(app_managed(&exe, None));
    }

    #[test]
    fn the_app_managed_refusal_names_the_app() {
        assert!(app_managed_message(EN).contains("Update Senate.app"));
        assert!(app_managed_message(Locale::Zh).contains("Senate.app"));
    }

    #[test]
    fn checksum_lines_are_read_as_sha256sum_writes_them() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        let sums = format!("{a}  senate-v1.0.0-x.tar.gz\n{b} *senate-v1.0.0-y.zip\nbogus line\n");
        assert_eq!(expected_sum(&sums, "senate-v1.0.0-x.tar.gz"), Some(a));
        assert_eq!(
            expected_sum(&sums, "senate-v1.0.0-y.zip"),
            Some(b.to_lowercase())
        );
        assert_eq!(expected_sum(&sums, "senate-v1.0.0"), None);
        assert_eq!(expected_sum("abc  name\n", "name"), None);
    }

    #[test]
    fn tags_come_out_of_the_latest_redirect() {
        assert_eq!(
            tag_from_location("https://github.com/oops-rs/senate/releases/tag/v0.18.0").as_deref(),
            Some("v0.18.0")
        );
        assert_eq!(
            tag_from_location("/o/r/releases/tag/v1.2.3?x=1").as_deref(),
            Some("v1.2.3")
        );
        assert_eq!(tag_from_location("https://github.com/o/r/releases"), None);
    }

    // Archives as the release workflow packs them.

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

    fn zip(stem: &str, files: &[(&str, &[u8])], separator: char) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in files {
            writer
                .start_file(format!("{stem}{separator}{name}"), options)
                .unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn sums_for(name: &str, archive: &[u8]) -> String {
        format!("{}  {name}\n", hex::encode(Sha256::digest(archive)))
    }

    #[test]
    fn only_the_two_binaries_come_out_of_either_archive() {
        let names = vec!["senate.exe".to_owned(), "senated.exe".to_owned()];
        for separator in ['/', '\\'] {
            let dir = tempfile::tempdir().unwrap();
            let archive = zip(
                "senate-v1.0.0-x86_64-pc-windows-msvc",
                &[
                    ("senate.exe", b"new senate"),
                    ("senated.exe", b"new senated"),
                    ("README.md", b"readme"),
                ],
                separator,
            );
            let out = extract(
                ArchiveKind::Zip,
                &archive,
                "senate-v1.0.0-x86_64-pc-windows-msvc",
                &names,
                dir.path(),
            )
            .unwrap();
            assert_eq!(std::fs::read(&out[1]).unwrap(), b"new senated");
            assert!(!dir.path().join("README.md").exists());
        }
        let dir = tempfile::tempdir().unwrap();
        let archive = tar_gz("s", &[("senate", b"x"), ("nested/senated", b"y")]);
        let names = vec!["senate".to_owned(), "senated".to_owned()];
        let error = extract(ArchiveKind::TarGz, &archive, "s", &names, dir.path()).unwrap_err();
        assert!(error.to_string().contains("s/senated"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn binaries_are_replaced_by_a_new_file_never_rewritten_in_place() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let dir = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("senate"), b"old").unwrap();
        let before = std::fs::metadata(dir.path().join("senate")).unwrap().ino();
        // As a running binary holds it.
        let mut held = std::fs::File::open(dir.path().join("senate")).unwrap();
        std::fs::write(new.path().join("senate"), b"new").unwrap();
        std::fs::write(new.path().join("senated"), b"newd").unwrap();
        replace_binaries(
            dir.path(),
            &[
                (new.path().join("senate"), "senate".into()),
                (new.path().join("senated"), "senated".into()),
            ],
            false,
        )
        .unwrap();
        let meta = std::fs::metadata(dir.path().join("senate")).unwrap();
        assert_ne!(meta.ino(), before);
        assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read(dir.path().join("senate")).unwrap(), b"new");
        assert_eq!(std::fs::read(dir.path().join("senated")).unwrap(), b"newd");
        let mut old = String::new();
        held.read_to_string(&mut old).unwrap();
        assert_eq!(old, "old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn a_running_exe_is_moved_aside_and_removed_on_a_later_run() {
        let dir = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        for bin in ["senate.exe", "senated.exe"] {
            std::fs::write(dir.path().join(bin), b"old").unwrap();
            std::fs::write(new.path().join(bin), b"new").unwrap();
        }
        // An earlier update's leftover.
        std::fs::write(dir.path().join("senate.exe.old"), b"older").unwrap();
        let files: Vec<(PathBuf, String)> = ["senate.exe", "senated.exe"]
            .iter()
            .map(|bin| (new.path().join(bin), (*bin).to_owned()))
            .collect();
        replace_binaries(dir.path(), &files, true).unwrap();
        for bin in ["senate.exe", "senated.exe"] {
            assert_eq!(std::fs::read(dir.path().join(bin)).unwrap(), b"new");
            assert_eq!(
                std::fs::read(dir.path().join(format!("{bin}.old"))).unwrap(),
                b"old"
            );
        }
        std::fs::write(dir.path().join("senate.exe.old.123"), b"x").unwrap();
        std::fs::write(dir.path().join("senate.exe.older"), b"keep").unwrap();
        remove_aside(dir.path(), Target::WINDOWS_X64);
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["senate.exe", "senate.exe.older", "senated.exe"]);
    }

    #[test]
    fn a_failed_staging_leaves_the_old_binaries_and_no_temporaries() {
        let dir = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("senate"), b"old").unwrap();
        std::fs::write(new.path().join("senate"), b"new").unwrap();
        let error = replace_binaries(
            dir.path(),
            &[
                (new.path().join("senate"), "senate".into()),
                (new.path().join("missing"), "senated".into()),
            ],
            false,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains(".senated.new."), "{error:#}");
        assert_eq!(std::fs::read(dir.path().join("senate")).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    // A release server: GitHub's `/releases/latest` redirect (or its API),
    // and a release's assets.

    struct Server {
        url: String,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    #[derive(Clone, Default)]
    struct Release {
        tag: &'static str,
        /// Answer `/releases/latest` with a redirect; else only the API.
        redirect: bool,
        assets: Vec<(String, Vec<u8>)>,
    }

    async fn serve(release: Release) -> Server {
        use axum::extract::{Path as UrlPath, State};
        use axum::http::{StatusCode, header};
        use axum::response::IntoResponse;
        use axum::routing::get;
        use std::sync::Arc;

        let release = Arc::new(release);
        let app = axum::Router::new()
            .route(
                "/{owner}/{repo}/releases/latest",
                get(
                    |State(r): State<Arc<Release>>, UrlPath((o, n)): UrlPath<(String, String)>| async move {
                        if r.redirect {
                            (
                                StatusCode::FOUND,
                                [(header::LOCATION, format!("/{o}/{n}/releases/tag/{}", r.tag))],
                            )
                                .into_response()
                        } else {
                            StatusCode::NOT_FOUND.into_response()
                        }
                    },
                ),
            )
            .route(
                "/repos/{owner}/{repo}/releases/latest",
                get(|State(r): State<Arc<Release>>| async move {
                    axum::Json(serde_json::json!({ "tag_name": r.tag }))
                }),
            )
            .route(
                "/{owner}/{repo}/releases/download/{tag}/{file}",
                get(
                    |State(r): State<Arc<Release>>,
                     UrlPath((_, _, tag, file)): UrlPath<(String, String, String, String)>| async move {
                        match r.assets.iter().find(|(name, _)| *name == file) {
                            Some((_, body)) if tag == r.tag => body.clone().into_response(),
                            _ => StatusCode::NOT_FOUND.into_response(),
                        }
                    },
                ),
            )
            .with_state(release);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Server { url, task }
    }

    fn source(server: &Server) -> Source {
        Source {
            repo: "oops-rs/senate".into(),
            github: server.url.clone(),
            api: server.url.clone(),
            download_base: None,
            crates_index: server.url.clone(),
        }
    }

    /// An install dir with an old `senate` and `senated`; the `senate` path.
    fn installed(dir: &Path) -> PathBuf {
        std::fs::write(dir.join("senate"), b"old senate").unwrap();
        std::fs::write(dir.join("senated"), b"old senated").unwrap();
        dir.join("senate")
    }

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[tokio::test]
    async fn the_latest_release_is_read_from_the_redirect_or_the_api() {
        for redirect in [true, false] {
            let server = serve(Release {
                tag: "v0.18.0",
                redirect,
                ..Release::default()
            })
            .await;
            assert_eq!(latest_tag(&source(&server), EN).await.unwrap(), "v0.18.0");
        }
    }

    #[tokio::test]
    async fn check_says_whether_the_latest_is_newer() {
        let server = serve(Release {
            tag: "v0.18.0",
            redirect: true,
            ..Release::default()
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let want = Want::default();
        let plan = |current| {
            let source = source(&server);
            let exe = exe.clone();
            let want = want.clone();
            async move {
                plan(
                    &source,
                    Target::MACOS_ARM,
                    &want,
                    &v(current),
                    &exe,
                    None,
                    EN,
                )
                .await
                .unwrap()
            }
        };
        let older = plan("0.17.2").await;
        assert!(older.update_available && older.will_install);
        assert_eq!(older.tag, "v0.18.0");
        assert_eq!(older.target_version, "0.18.0");
        assert_eq!(older.install_dir, dir.path().canonicalize().unwrap());
        assert!(!older.homebrew);
        let same = plan("0.18.0").await;
        assert!(!same.update_available && !same.will_install);
        // A build newer than the latest release is not downgraded.
        let newer = plan("0.19.0").await;
        assert!(!newer.update_available && !newer.will_install);
    }

    #[tokio::test]
    async fn a_named_version_or_force_decides_what_is_installed() {
        let server = serve(Release::default()).await;
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let mut src = source(&server);
        let run = |version: &str, force, current: &str, src: Source| {
            let exe = exe.clone();
            let want = Want {
                version: Some(version.into()),
                force,
            };
            let current = v(current);
            async move {
                plan(&src, Target::LINUX_X64, &want, &current, &exe, None, EN)
                    .await
                    .unwrap()
            }
        };
        assert!(
            !run("0.17.2", false, "0.17.2", src.clone())
                .await
                .will_install
        );
        assert!(
            run("v0.17.2", true, "0.17.2", src.clone())
                .await
                .will_install
        );
        let down = run("0.16.0", false, "0.17.2", src.clone()).await;
        assert!(down.will_install && !down.update_available);
        assert_eq!(
            down.archive_url,
            format!(
                "{}/oops-rs/senate/releases/download/v0.16.0/senate-v0.16.0-x86_64-unknown-linux-gnu.tar.gz",
                server.url
            )
        );
        src.download_base = Some("https://mirror.example/senate/".into());
        let mirrored = run("0.18.0", false, "0.17.2", src).await;
        assert_eq!(
            mirrored.archive_url,
            "https://mirror.example/senate/senate-v0.18.0-x86_64-unknown-linux-gnu.tar.gz"
        );
        assert_eq!(
            mirrored.checksums_url,
            "https://mirror.example/senate/SHA256SUMS.txt"
        );
        assert_eq!(
            mirrored.release_page,
            format!("{}/oops-rs/senate/releases/tag/v0.18.0", server.url)
        );
    }

    async fn release_with(
        tag: &'static str,
        archive: Vec<u8>,
        sums: String,
        target: Target,
    ) -> Server {
        let name = format!(
            "senate-{tag}-{}.{}",
            target.triple,
            target.archive.extension()
        );
        serve(Release {
            tag,
            redirect: true,
            assets: vec![(name, archive), (SUMS.into(), sums.into_bytes())],
        })
        .await
    }

    async fn plan_latest(server: &Server, exe: &Path, target: Target) -> Plan {
        plan(
            &source(server),
            target,
            &Want::default(),
            &v("0.17.2"),
            exe,
            None,
            EN,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn an_update_downloads_verifies_and_replaces_both_binaries() {
        let target = Target::MACOS_ARM;
        let stem = format!("senate-v0.18.0-{}", target.triple);
        let archive = tar_gz(
            &stem,
            &[
                ("senate", b"new senate"),
                ("senated", b"new senated"),
                ("README.md", b"readme"),
            ],
        );
        let name = format!("{stem}.tar.gz");
        let other = "0".repeat(64);
        let sums = format!(
            "{other}  senate-v0.18.0-x86_64-unknown-linux-gnu.tar.gz\n{}",
            sums_for(&name, &archive)
        );
        let server = release_with("v0.18.0", archive, sums, target).await;
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let plan = plan_latest(&server, &exe, target).await;
        let mut said = Vec::new();
        let written = install(&plan, target, EN, &mut |line| said.push(line))
            .await
            .unwrap();
        let canonical = dir.path().canonicalize().unwrap();
        assert_eq!(
            written,
            vec![canonical.join("senate"), canonical.join("senated")]
        );
        assert_eq!(std::fs::read(&exe).unwrap(), b"new senate");
        assert_eq!(
            std::fs::read(dir.path().join("senated")).unwrap(),
            b"new senated"
        );
        assert!(!dir.path().join("README.md").exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for bin in ["senate", "senated"] {
                let mode = std::fs::metadata(dir.path().join(bin))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o755, "{bin}");
            }
        }
        assert!(
            said.iter().any(|line| line.starts_with("verified SHA-256")),
            "{said:?}"
        );
    }

    #[tokio::test]
    async fn install_with_progress_reports_download_bytes_and_completion() {
        let target = Target::MACOS_ARM;
        let stem = format!("senate-v0.18.0-{}", target.triple);
        let archive = tar_gz(
            &stem,
            &[("senate", b"new senate"), ("senated", b"new senated")],
        );
        let expected_len = archive.len() as u64;
        let name = format!("{stem}.tar.gz");
        let sums = sums_for(&name, &archive);
        let server = release_with("v0.18.0", archive, sums, target).await;
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let plan = plan_latest(&server, &exe, target).await;
        let mut events = Vec::new();
        install_with_progress(&plan, target, EN, &mut |event| events.push(event))
            .await
            .unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            Progress::Download(DownloadProgress { downloaded: 0, total: Some(t) }) if *t == expected_len
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            Progress::DownloadFinished(DownloadProgress { downloaded, total: Some(t) })
                if *downloaded == expected_len && *t == expected_len
        )));
    }

    #[tokio::test]
    async fn a_windows_zip_installs_with_the_old_exe_moved_aside() {
        let target = Target::WINDOWS_X64;
        let stem = format!("senate-v0.18.0-{}", target.triple);
        let archive = zip(
            &stem,
            &[("senate.exe", b"new"), ("senated.exe", b"newd")],
            '/',
        );
        let sums = sums_for(&format!("{stem}.zip"), &archive);
        let server = release_with("v0.18.0", archive, sums, target).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("senate.exe"), b"old").unwrap();
        let exe = dir.path().join("senate.exe");
        let plan = plan_latest(&server, &exe, target).await;
        let installed = install(&plan, target, EN, &mut |_| {}).await.unwrap();
        assert_eq!(installed.len(), 2);
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert_eq!(
            std::fs::read(dir.path().join("senated.exe")).unwrap(),
            b"newd"
        );
        assert_eq!(
            std::fs::read(dir.path().join("senate.exe.old")).unwrap(),
            b"old"
        );
    }

    #[tokio::test]
    async fn a_windows_update_replaces_the_launcher_when_the_zip_includes_it() {
        let target = Target::WINDOWS_X64;
        let stem = format!("senate-v0.18.0-{}", target.triple);
        let archive = zip(
            &stem,
            &[
                ("senate.exe", b"new"),
                ("senated.exe", b"newd"),
                (WINDOWS_LAUNCHER, b"new launcher"),
            ],
            '/',
        );
        let sums = sums_for(&format!("{stem}.zip"), &archive);
        let server = release_with("v0.18.0", archive, sums, target).await;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("senate.exe");
        std::fs::write(&exe, b"old senate").unwrap();
        let plan = plan_latest(&server, &exe, target).await;
        let launcher = plan.install_dir.join(WINDOWS_LAUNCHER);
        std::fs::write(&launcher, b"old launcher").unwrap();
        let installed = install(&plan, target, EN, &mut |_| {}).await.unwrap();
        assert_eq!(installed.last(), Some(&launcher));
        assert_eq!(std::fs::read(&launcher).unwrap(), b"new launcher");
        let old = aside_name(&launcher);
        assert_eq!(std::fs::read(&old).unwrap(), b"old launcher");
        remove_aside(dir.path(), target);
        assert!(!old.exists());
    }

    #[tokio::test]
    async fn a_checksum_mismatch_changes_nothing() {
        let target = Target::MACOS_ARM;
        let stem = format!("senate-v0.18.0-{}", target.triple);
        let archive = tar_gz(&stem, &[("senate", b"evil"), ("senated", b"evil")]);
        let sums = format!("{}  {stem}.tar.gz\n", "ab".repeat(32));
        let server = release_with("v0.18.0", archive, sums, target).await;
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let plan = plan_latest(&server, &exe, target).await;
        let error = install(&plan, target, EN, &mut |_| {}).await.unwrap_err();
        assert!(error.to_string().contains("SHA-256 mismatch"), "{error:#}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"old senate");
        assert_eq!(
            std::fs::read(dir.path().join("senated")).unwrap(),
            b"old senated"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn a_missing_checksum_or_binary_changes_nothing() {
        let target = Target::MACOS_ARM;
        let stem = format!("senate-v0.18.0-{}", target.triple);
        // No entry for this archive.
        let archive = tar_gz(&stem, &[("senate", b"new"), ("senated", b"new")]);
        let sums = sums_for("senate-v0.18.0-other.tar.gz", &archive);
        let server = release_with("v0.18.0", archive, sums, target).await;
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let plan = plan_latest(&server, &exe, target).await;
        let error = install(&plan, target, EN, &mut |_| {}).await.unwrap_err();
        assert!(
            error.to_string().contains("not found in SHA256SUMS.txt"),
            "{error:#}"
        );
        assert_eq!(std::fs::read(&exe).unwrap(), b"old senate");
        drop(server);

        // A checked archive without senated.
        let archive = tar_gz(&stem, &[("senate", b"new")]);
        let sums = sums_for(&format!("{stem}.tar.gz"), &archive);
        let server = release_with("v0.18.0", archive, sums, target).await;
        let plan = plan_latest(&server, &exe, target).await;
        let error = install(&plan, target, EN, &mut |_| {}).await.unwrap_err();
        assert!(format!("{error:#}").contains("senated"), "{error:#}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"old senate");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn a_release_without_this_platform_says_so() {
        let server = serve(Release {
            tag: "v0.18.0",
            redirect: true,
            ..Release::default()
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let plan = plan_latest(&server, &exe, Target::LINUX_ARM).await;
        let error = install(&plan, Target::LINUX_ARM, EN, &mut |_| {})
            .await
            .unwrap_err();
        let error = format!("{error:#}");
        assert!(
            error.contains("has prebuilt binaries for aarch64-unknown-linux-gnu"),
            "{error}"
        );
    }

    #[test]
    fn next_steps_name_the_service_doctor_and_the_app() {
        let plan = Plan {
            repo: DEFAULT_REPO.into(),
            target: Target::MACOS_ARM.triple,
            archive_kind: ArchiveKind::TarGz,
            current_version: "0.17.2".into(),
            tag: "v0.18.0".into(),
            target_version: "0.18.0".into(),
            update_available: true,
            will_install: true,
            archive_url: String::new(),
            checksums_url: String::new(),
            install_dir: PathBuf::from("/x"),
            service_dir: None,
            homebrew: false,
            release_page: "https://github.com/oops-rs/senate/releases/tag/v0.18.0".into(),
            cargo: None,
        };
        let none = ServiceSync::Untouched;
        let both = next_steps(&plan, true, &none, true, EN);
        assert!(
            both.contains("senate setup service install --yes"),
            "{both}"
        );
        assert!(both.contains("senate setup doctor"), "{both}");
        assert!(both.contains("Senate-0.18.0.dmg"), "{both}");
        let bare = next_steps(&plan, false, &none, false, EN);
        assert!(!bare.contains("service install"), "{bare}");
        assert!(!bare.contains(".dmg"), "{bare}");
        assert!(next_steps(&plan, true, &none, false, Locale::Zh).contains("下一步"));
    }

    #[test]
    fn next_steps_restart_a_synced_service_and_reinstall_a_stale_one() {
        let plan = Plan {
            repo: DEFAULT_REPO.into(),
            target: Target::MACOS_ARM.triple,
            archive_kind: ArchiveKind::TarGz,
            current_version: "0.17.2".into(),
            tag: "v0.18.0".into(),
            target_version: "0.18.0".into(),
            update_available: true,
            will_install: true,
            archive_url: String::new(),
            checksums_url: String::new(),
            install_dir: PathBuf::from("/home/me/.local/bin"),
            service_dir: Some(PathBuf::from("/home/me/.senate/bin")),
            homebrew: false,
            release_page: String::new(),
            cargo: None,
        };
        let synced = ServiceSync::Synced {
            dir: PathBuf::from("/home/me/.senate/bin"),
            paths: vec![PathBuf::from("/home/me/.senate/bin/senated")],
        };
        let out = next_steps(&plan, true, &synced, false, EN);
        assert!(
            out.contains("/home/me/.senate/bin were updated too"),
            "{out}"
        );
        assert!(out.contains("senate setup service restart"), "{out}");
        assert!(out.contains("from your own terminal"), "{out}");
        assert!(!out.contains("service install"), "{out}");
        assert_eq!(synced.warning(EN), None);
        let zh = next_steps(&plan, true, &synced, false, Locale::Zh);
        assert!(
            zh.contains("也已更新") && zh.contains("senate setup service restart"),
            "{zh}"
        );

        let failed = ServiceSync::Failed {
            dir: PathBuf::from("/home/me/.senate/bin"),
            error: "permission denied".into(),
        };
        let out = next_steps(&plan, true, &failed, false, EN);
        assert!(out.contains("senate setup service install --yes"), "{out}");
        assert!(out.contains("still the old version"), "{out}");
        assert!(!out.contains("service restart"), "{out}");
        let warning = failed.warning(EN).unwrap();
        assert!(warning.contains("permission denied"), "{warning}");
        assert!(
            warning.contains("senate setup service install"),
            "{warning}"
        );
        assert!(failed.warning(Locale::Zh).unwrap().contains("警告"));
        assert!(failed.paths().is_empty());
    }

    /// A Senate home whose `bin` holds the service's old copies, and a
    /// separate install dir with the running `senate`.
    fn home_with_service_copies(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let home = root.join("home");
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("senate"), b"old service senate").unwrap();
        std::fs::write(bin.join("senated"), b"old service senated").unwrap();
        let local = root.join("local-bin");
        std::fs::create_dir_all(&local).unwrap();
        let exe = installed(&local);
        (home, local, exe)
    }

    async fn release_v018(target: Target) -> Server {
        let stem = format!("senate-v0.18.0-{}", target.triple);
        let archive = tar_gz(
            &stem,
            &[("senate", b"new senate"), ("senated", b"new senated")],
        );
        let sums = sums_for(&format!("{stem}.tar.gz"), &archive);
        release_with("v0.18.0", archive, sums, target).await
    }

    #[tokio::test]
    async fn an_update_also_replaces_the_services_own_copies() {
        let target = Target::MACOS_ARM;
        let server = release_v018(target).await;
        let dir = tempfile::tempdir().unwrap();
        let (home, local, exe) = home_with_service_copies(dir.path());
        let mut plan = plan_latest(&server, &exe, target).await;
        plan.service_dir = service_copies_dir(&plan.install_dir, &home, false, target);
        let bin = home.join("bin").canonicalize().unwrap();
        assert_eq!(plan.service_dir.as_deref(), Some(bin.as_path()));

        let mut written = install(&plan, target, EN, &mut |_| {}).await.unwrap();
        let service = sync_service_copies(&plan, target, &written);
        written.extend_from_slice(service.paths());

        let local = local.canonicalize().unwrap();
        assert_eq!(
            written,
            vec![
                local.join("senate"),
                local.join("senated"),
                bin.join("senate"),
                bin.join("senated"),
            ]
        );
        assert_eq!(
            service,
            ServiceSync::Synced {
                dir: bin.clone(),
                paths: vec![bin.join("senate"), bin.join("senated")],
            }
        );
        for dir in [&local, &bin] {
            assert_eq!(std::fs::read(dir.join("senate")).unwrap(), b"new senate");
            assert_eq!(std::fs::read(dir.join("senated")).unwrap(), b"new senated");
            // Renamed into place: no staged temporaries are left behind.
            assert_eq!(std::fs::read_dir(dir).unwrap().count(), 2, "{dir:?}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for bin in ["senate", "senated"] {
                let mode = std::fs::metadata(home.join("bin").join(bin))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o755, "{bin}");
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_running_service_senated_keeps_its_file_when_replaced() {
        use std::os::unix::fs::MetadataExt as _;
        let target = Target::MACOS_ARM;
        let server = release_v018(target).await;
        let dir = tempfile::tempdir().unwrap();
        let (home, _, exe) = home_with_service_copies(dir.path());
        let service_senated = home.join("bin").join("senated");
        // What a running daemon holds: the old file, open.
        let running = std::fs::File::open(&service_senated).unwrap();
        let old_inode = running.metadata().unwrap().ino();
        let mut plan = plan_latest(&server, &exe, target).await;
        plan.service_dir = service_copies_dir(&plan.install_dir, &home, true, target);
        let written = install(&plan, target, EN, &mut |_| {}).await.unwrap();
        assert!(matches!(
            sync_service_copies(&plan, target, &written),
            ServiceSync::Synced { .. }
        ));
        assert_ne!(
            std::fs::metadata(&service_senated).unwrap().ino(),
            old_inode
        );
        let mut kept = Vec::new();
        std::io::Read::read_to_end(&mut &running, &mut kept).unwrap();
        assert_eq!(kept, b"old service senated");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unwritable_service_dir_is_reported_and_left_old() {
        use std::os::unix::fs::PermissionsExt as _;
        let target = Target::MACOS_ARM;
        let server = release_v018(target).await;
        let dir = tempfile::tempdir().unwrap();
        let (home, local, exe) = home_with_service_copies(dir.path());
        let bin = home.join("bin");
        let mut plan = plan_latest(&server, &exe, target).await;
        plan.service_dir = service_copies_dir(&plan.install_dir, &home, true, target);
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o555)).unwrap();
        let written = install(&plan, target, EN, &mut |_| {}).await.unwrap();
        let service = sync_service_copies(&plan, target, &written);
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Running as root writes anyway; then there is nothing to report.
        if matches!(service, ServiceSync::Synced { .. }) {
            return;
        }
        assert!(matches!(service, ServiceSync::Failed { .. }), "{service:?}");
        assert!(service.paths().is_empty());
        assert!(
            service
                .warning(EN)
                .unwrap()
                .contains("setup service install")
        );
        assert_eq!(
            std::fs::read(local.join("senated")).unwrap(),
            b"new senated"
        );
        assert_eq!(
            std::fs::read(bin.join("senated")).unwrap(),
            b"old service senated"
        );
        assert_eq!(std::fs::read_dir(&bin).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn an_install_into_the_service_dir_itself_writes_once() {
        let target = Target::MACOS_ARM;
        let server = release_v018(target).await;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = installed(&bin);
        let mut plan = plan_latest(&server, &exe, target).await;
        plan.service_dir = service_copies_dir(&plan.install_dir, &home, true, target);
        assert_eq!(plan.service_dir, None);
        let written = install(&plan, target, EN, &mut |_| {}).await.unwrap();
        let service = sync_service_copies(&plan, target, &written);
        assert_eq!(service, ServiceSync::Untouched);
        assert_eq!(written.len(), 2);
        assert_eq!(std::fs::read(bin.join("senated")).unwrap(), b"new senated");
        assert_eq!(std::fs::read_dir(&bin).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn without_service_copies_no_home_bin_is_made() {
        let target = Target::MACOS_ARM;
        let server = release_v018(target).await;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let local = dir.path().join("local-bin");
        std::fs::create_dir_all(&local).unwrap();
        let exe = installed(&local);
        let mut plan = plan_latest(&server, &exe, target).await;
        // Even with the service installed: no `<home>/bin` is created.
        plan.service_dir = service_copies_dir(&plan.install_dir, &home, true, target);
        assert_eq!(plan.service_dir, None);
        let written = install(&plan, target, EN, &mut |_| {}).await.unwrap();
        assert_eq!(
            sync_service_copies(&plan, target, &written),
            ServiceSync::Untouched
        );
        assert!(!home.join("bin").exists());

        // An empty `<home>/bin` with no service: left alone.
        std::fs::create_dir_all(home.join("bin")).unwrap();
        assert_eq!(
            service_copies_dir(&plan.install_dir, &home, false, target),
            None
        );
        // The service installed and running from `<home>/bin`: kept in step.
        assert!(service_copies_dir(&plan.install_dir, &home, true, target).is_some());
    }

    #[test]
    fn app_managed_service_copies_are_left_to_the_app() {
        let target = Target::MACOS_ARM;
        let dir = tempfile::tempdir().unwrap();
        let (home, local, _) = home_with_service_copies(dir.path());
        assert!(service_copies_dir(&local, &home, true, target).is_some());
        std::fs::write(home.join("bin").join(APP_MANAGED_MARKER), "Senate.app\n").unwrap();
        assert_eq!(service_copies_dir(&local, &home, true, target), None);
        std::fs::remove_file(home.join("bin").join(APP_MANAGED_MARKER)).unwrap();
        std::fs::write(home.join(APP_MANAGED_MARKER), "Senate.app\n").unwrap();
        assert_eq!(service_copies_dir(&local, &home, true, target), None);
    }

    #[tokio::test]
    async fn planning_for_check_or_dry_run_never_touches_the_service_copies() {
        let target = Target::MACOS_ARM;
        let server = release_v018(target).await;
        let dir = tempfile::tempdir().unwrap();
        let (home, local, exe) = home_with_service_copies(dir.path());
        // What `--check` and `--dry-run` run: the plan and where the
        // service copies are, and nothing after.
        let mut plan = plan_latest(&server, &exe, target).await;
        plan.service_dir = service_copies_dir(&plan.install_dir, &home, true, target);
        assert!(plan.service_dir.is_some());
        let bin = home.join("bin");
        assert_eq!(
            std::fs::read(bin.join("senate")).unwrap(),
            b"old service senate"
        );
        assert_eq!(
            std::fs::read(bin.join("senated")).unwrap(),
            b"old service senated"
        );
        assert_eq!(std::fs::read_dir(&bin).unwrap().count(), 2);
        assert_eq!(
            std::fs::read(local.join("senated")).unwrap(),
            b"old senated"
        );
        let json = serde_json::to_value(&plan).unwrap();
        assert_eq!(
            json["service_dir"],
            bin.canonicalize().unwrap().display().to_string()
        );
    }

    // ---- Cargo installs, the crates index and mirrors: no GitHub ----

    /// A server answering `files` (path → body; a missing path is 404) and
    /// counting every request, and those to GitHub's paths.
    struct Mock {
        server: Server,
        hits: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Mock {
        fn github_hits(&self) -> usize {
            self.hits
                .lock()
                .unwrap()
                .iter()
                .filter(|path| path.contains("/releases") || path.starts_with("/repos/"))
                .count()
        }
    }

    async fn mock(files: Vec<(&'static str, String)>) -> Mock {
        use axum::http::{StatusCode, Uri};
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let hits: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = hits.clone();
        let app = axum::Router::new().fallback(move |uri: Uri| {
            let seen = seen.clone();
            let files = files.clone();
            async move {
                seen.lock().unwrap().push(uri.path().to_owned());
                match files.iter().find(|(path, _)| *path == uri.path()) {
                    Some((_, body)) => body.clone().into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Mock {
            server: Server { url, task },
            hits,
        }
    }

    fn mock_source(mock: &Mock, download_base: Option<String>) -> Source {
        Source {
            repo: "oops-rs/senate".into(),
            github: mock.server.url.clone(),
            api: mock.server.url.clone(),
            download_base,
            crates_index: mock.server.url.clone(),
        }
    }

    const INDEX: &str = concat!(
        r#"{"name":"senate","vers":"0.34.0","deps":[],"cksum":"a","features":{},"yanked":false}"#,
        "\n",
        r#"{"name":"senate","vers":"0.36.0","deps":[],"cksum":"b","features":{},"yanked":false}"#,
        "\n",
        r#"{"name":"senate","vers":"0.37.0","deps":[],"cksum":"c","features":{},"yanked":true}"#,
        "\n",
        r#"{"name":"senate","vers":"0.38.0-rc.1","deps":[],"cksum":"d","features":{},"yanked":false}"#,
        "\n",
        r#"{"name":"senate","vers":"0.35.1","deps":[],"cksum":"e","features":{},"yanked":false}"#,
        "\n",
    );

    #[cfg(unix)]
    #[test]
    fn cargo_installs_are_recognised_by_cargo_s_bin_directory() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("cargo/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("senate"), b"senate").unwrap();
        let elsewhere = root.path().join("local/bin");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("senate"), b"senate").unwrap();
        assert!(cargo_managed(&bin.join("senate"), Some(&bin)));
        assert!(!cargo_managed(&elsewhere.join("senate"), Some(&bin)));
        assert!(!cargo_managed(&bin.join("senate"), None));
        assert!(
            !cargo_managed(&bin.join("senate"), Some(&root.path().join("missing"))),
            "a missing cargo bin holds nothing"
        );
        // A link to the cargo binary is the cargo binary.
        let link = elsewhere.join("linked");
        std::os::unix::fs::symlink(bin.join("senate"), &link).unwrap();
        assert!(cargo_managed(&link, Some(&bin)));
        // A subdirectory of cargo's bin is not cargo's.
        std::fs::create_dir_all(bin.join("nested")).unwrap();
        std::fs::write(bin.join("nested/senate"), b"senate").unwrap();
        assert!(!cargo_managed(&bin.join("nested/senate"), Some(&bin)));
    }

    #[test]
    fn the_sparse_index_path_follows_cargo_s_layout() {
        assert_eq!(
            sparse_index_url(CRATES_INDEX, "senate"),
            "https://index.crates.io/se/na/senate"
        );
        assert_eq!(
            sparse_index_url("sparse+https://r.internal/index/", "Senate"),
            "https://r.internal/index/se/na/senate"
        );
        assert_eq!(sparse_index_url("http://x", "a"), "http://x/1/a");
        assert_eq!(sparse_index_url("http://x", "ab"), "http://x/2/ab");
        assert_eq!(sparse_index_url("http://x", "abc"), "http://x/3/a/abc");
    }

    #[test]
    fn the_sparse_index_gives_the_newest_version_not_yanked() {
        assert_eq!(version_from_sparse_index(INDEX, None), Some(v("0.36.0")));
        assert_eq!(
            version_from_sparse_index(INDEX, Some(&v("0.34.0"))),
            Some(v("0.34.0"))
        );
        assert_eq!(
            version_from_sparse_index(INDEX, Some(&v("0.37.0"))),
            None,
            "a yanked version is not installable"
        );
        assert_eq!(version_from_sparse_index(INDEX, Some(&v("9.9.9"))), None);
        // One line, no trailing newline; blank and broken lines skipped.
        let one = r#"{"name":"senate","vers":"0.18.0","yanked":false}"#;
        assert_eq!(version_from_sparse_index(one, None), Some(v("0.18.0")));
        let messy = format!("\n{one}\nnot json\n\n");
        assert_eq!(version_from_sparse_index(&messy, None), Some(v("0.18.0")));
        // Only pre-releases: the newest of them.
        let pre = r#"{"name":"senate","vers":"1.0.0-rc.2"}"#;
        assert_eq!(version_from_sparse_index(pre, None), Some(v("1.0.0-rc.2")));
        assert_eq!(version_from_sparse_index("", None), None);
        let yanked = r#"{"name":"senate","vers":"0.1.0","yanked":true}"#;
        assert_eq!(version_from_sparse_index(yanked, None), None);
    }

    #[tokio::test]
    async fn a_cargo_update_reads_the_crates_index_and_plans_cargo_install() {
        let mock = mock(vec![("/se/na/senate", INDEX.to_owned())]).await;
        let source = mock_source(&mock, None);
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("cargo/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = installed(&bin);

        let plan = plan_cargo(
            &source,
            &Want::default(),
            &v("0.35.1"),
            &exe,
            Some(&bin),
            EN,
        )
        .await
        .unwrap();
        assert!(plan.update_available && plan.will_install);
        assert_eq!(
            (plan.tag.as_str(), plan.target_version.as_str()),
            ("v0.36.0", "0.36.0")
        );
        let cargo = plan.cargo.as_ref().unwrap();
        assert_eq!(cargo.index_url, format!("{}/se/na/senate", mock.server.url));
        assert_eq!(
            cargo.command[1..],
            [
                "install",
                "--locked",
                "--version",
                "0.36.0",
                "senate",
                "senated"
            ],
            "into cargo's own bin: no --root"
        );
        assert_eq!(plan.install_dir, bin.canonicalize().unwrap());
        assert!(plan.archive_url.is_empty() && plan.release_page.is_empty());
        let json = serde_json::to_string(&plan).unwrap();
        assert!(
            !json.contains("github") && !json.contains("archive_url"),
            "{json}"
        );

        // Up to date: nothing to install, unless forced.
        let same = plan_cargo(
            &source,
            &Want::default(),
            &v("0.36.0"),
            &exe,
            Some(&bin),
            EN,
        )
        .await
        .unwrap();
        assert!(!same.update_available && !same.will_install);
        let forced = Want {
            version: None,
            force: true,
        };
        let forced = plan_cargo(&source, &forced, &v("0.36.0"), &exe, Some(&bin), EN)
            .await
            .unwrap();
        assert!(forced.will_install);
        assert!(
            forced
                .cargo
                .unwrap()
                .command
                .contains(&"--force".to_owned())
        );

        // A named version is checked against the index: an older one is
        // installed, a yanked one refused.
        let older = Want {
            version: Some("v0.34.0".into()),
            force: false,
        };
        let older = plan_cargo(&source, &older, &v("0.36.0"), &exe, Some(&bin), EN)
            .await
            .unwrap();
        assert!(older.will_install && !older.update_available);
        assert!(older.cargo.unwrap().command.contains(&"0.34.0".to_owned()));
        let yanked = Want {
            version: Some("0.37.0".into()),
            force: false,
        };
        let error = plan_cargo(&source, &yanked, &v("0.36.0"), &exe, Some(&bin), EN)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("missing or yanked"),
            "{error:#}"
        );

        // `--cargo` for a senate outside cargo's bin installs beside it.
        let local = root.path().join("local/bin");
        std::fs::create_dir_all(&local).unwrap();
        let other = installed(&local);
        let plan = plan_cargo(
            &source,
            &Want::default(),
            &v("0.35.1"),
            &other,
            Some(&bin),
            EN,
        )
        .await
        .unwrap();
        let command = plan.cargo.unwrap().command;
        let root_at = command.iter().position(|arg| arg == "--root").unwrap();
        assert_eq!(
            Path::new(&command[root_at + 1]),
            local.canonicalize().unwrap().parent().unwrap()
        );
        assert_eq!(mock.github_hits(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cargo_install_runs_cargo_and_returns_both_binaries() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = root.path().join("fake-cargo");
        let log = root.path().join("args");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\necho \"$@\" > '{}'\nprintf new > '{}/senate'\nprintf new > '{}/senated'\n",
                log.display(),
                bin.display(),
                bin.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let plan = Plan {
            cargo: Some(CargoPlan {
                index_url: "http://index".into(),
                command: vec![
                    fake.display().to_string(),
                    "install".into(),
                    "--locked".into(),
                    "--version".into(),
                    "0.36.0".into(),
                    "senate".into(),
                    "senated".into(),
                ],
            }),
            install_dir: bin.clone(),
            ..dry_plan()
        };
        let installed = install_cargo(&plan, Target::LINUX_X64, EN).unwrap();
        assert_eq!(installed, [bin.join("senate"), bin.join("senated")]);
        assert_eq!(
            std::fs::read_to_string(&log).unwrap().trim(),
            "install --locked --version 0.36.0 senate senated"
        );

        let failing = Plan {
            cargo: Some(CargoPlan {
                index_url: "http://index".into(),
                command: vec!["/usr/bin/false".into()],
            }),
            ..plan
        };
        assert!(install_cargo(&failing, Target::LINUX_X64, EN).is_err());
    }

    /// A plan with nothing in it, for tests to fill in.
    #[cfg(unix)]
    fn dry_plan() -> Plan {
        Plan {
            repo: CRATE.into(),
            target: "cargo",
            archive_kind: ArchiveKind::TarGz,
            current_version: "0.35.1".into(),
            tag: "v0.36.0".into(),
            target_version: "0.36.0".into(),
            update_available: true,
            will_install: true,
            archive_url: String::new(),
            checksums_url: String::new(),
            install_dir: PathBuf::new(),
            service_dir: None,
            homebrew: false,
            release_page: String::new(),
            cargo: None,
        }
    }

    #[tokio::test]
    async fn a_mirror_names_its_latest_version_without_github() {
        let mock = mock(vec![("/mirror/LATEST", "v0.36.0\n".to_owned())]).await;
        let base = format!("{}/mirror", mock.server.url);
        let source = mock_source(&mock, Some(base.clone()));
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let plan = plan(
            &source,
            Target::MACOS_ARM,
            &Want::default(),
            &v("0.35.1"),
            &exe,
            None,
            EN,
        )
        .await
        .unwrap();
        assert_eq!(plan.tag, "v0.36.0");
        assert!(plan.update_available);
        assert_eq!(
            plan.archive_url,
            format!("{base}/senate-v0.36.0-aarch64-apple-darwin.tar.gz")
        );
        assert_eq!(plan.checksums_url, format!("{base}/SHA256SUMS.txt"));
        assert_eq!(*mock.hits.lock().unwrap(), ["/mirror/LATEST"]);
        assert_eq!(mock.github_hits(), 0);

        // A bare version is read the same.
        let bare = mock_with_latest("0.36.0").await;
        let source = mock_source(&bare, Some(format!("{}/mirror", bare.server.url)));
        assert_eq!(
            mirror_latest(&source, source.download_base.as_deref().unwrap(), EN)
                .await
                .unwrap(),
            "v0.36.0"
        );
        // Something that is not one version is refused, not guessed at.
        for junk in ["", "v0.36.0 v0.37.0", &"9".repeat(65), "<html>"] {
            let bad = mock_with_latest(junk).await;
            let source = mock_source(&bad, Some(format!("{}/mirror", bad.server.url)));
            assert!(
                mirror_latest(&source, source.download_base.as_deref().unwrap(), EN)
                    .await
                    .is_err(),
                "{junk:?}"
            );
            assert_eq!(bad.github_hits(), 0);
        }
    }

    async fn mock_with_latest(latest: &str) -> Mock {
        mock(vec![("/mirror/LATEST", latest.to_owned())]).await
    }

    #[tokio::test]
    async fn a_mirror_without_latest_asks_the_crates_index_before_github() {
        let mock = mock(vec![("/se/na/senate", INDEX.to_owned())]).await;
        let base = format!("{}/mirror", mock.server.url);
        let index = mock_source(&mock, Some(base));
        assert_eq!(
            mirror_latest(&index, index.download_base.as_deref().unwrap(), EN)
                .await
                .unwrap(),
            "v0.36.0"
        );
        assert_eq!(
            *mock.hits.lock().unwrap(),
            ["/mirror/LATEST", "/se/na/senate"]
        );
        assert_eq!(mock.github_hits(), 0);

        // Neither: GitHub's redirect is the last resort.
        let server = serve(Release {
            tag: "v0.18.0",
            redirect: true,
            ..Release::default()
        })
        .await;
        let mut github = source(&server);
        github.download_base = Some(format!("{}/mirror", server.url));
        assert_eq!(
            mirror_latest(&github, github.download_base.as_deref().unwrap(), EN)
                .await
                .unwrap(),
            "v0.18.0"
        );
    }
}
