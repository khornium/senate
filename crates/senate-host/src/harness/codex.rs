//! Codex app-server process and remote terminal bootstrap.
use crate::{
    process::{BoundProcess, inspect},
    pty::Launch,
};
use anyhow::{Context, Result, ensure};
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, Command},
};
pub mod client;
mod config;
pub use config::{
    ExpectedHook, ExpectedHookSource, SessionConfig, command_hash, session_flags_source_path,
};
pub mod ws;

pub fn native_program(program: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if program
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("codex.cmd"))
        && let Some(dir) = program.parent()
    {
        let package = dir.join(r"node_modules\@openai\codex\node_modules\@openai");
        for (platform, triple) in [
            ("codex-win32-x64", "x86_64-pc-windows-msvc"),
            ("codex-win32-arm64", "aarch64-pc-windows-msvc"),
        ] {
            let exe = package
                .join(platform)
                .join("vendor")
                .join(triple)
                .join(r"bin\codex.exe");
            if exe.is_file() {
                return exe;
            }
        }
    }
    program
}

pub fn background_command(program: &Path) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Strip Windows verbatim prefixes (`\\?\C:\...` -> `C:\...`,
/// `\\?\UNC\server\share\...` -> `\\server\share\...`) cross-platform.
pub fn strip_verbatim_path(path: &Path) -> PathBuf {
    let plain = {
        #[cfg(windows)]
        {
            crate::win::without_verbatim(path)
        }
        #[cfg(not(windows))]
        {
            path.to_path_buf()
        }
    };
    let Some(text) = plain.to_str() else {
        return plain;
    };
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        plain
    }
}

/// Canonicalize `path` and strip any Windows verbatim `\\?\` prefix, falling
/// back to raw `path` (also stripped of `\\?\`) if canonicalization fails.
pub fn canonical_plain_path(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    strip_verbatim_path(&resolved)
}

fn push_unique(keys: &mut Vec<String>, candidate: PathBuf) {
    // A lossy TOML key could grant trust to an entirely different project.
    if let Some(text) = candidate.to_str()
        && !text.is_empty()
        && !keys.iter().any(|existing| existing == text)
    {
        keys.push(text.to_owned());
    }
}

/// Deduplicated workspace keys to mark trusted in Codex's `-c projects={...}`
/// override: canonical cwd, raw cwd (if different), and canonical git repo root
/// (if different).
pub fn codex_trust_keys(cwd: &Path) -> Vec<String> {
    let canonical_cwd = canonical_plain_path(cwd);
    let mut keys = Vec::with_capacity(3);
    push_unique(&mut keys, canonical_cwd.clone());
    push_unique(&mut keys, cwd.to_path_buf());
    if let Some(git_root) = canonical_cwd
        .ancestors()
        .find(|dir| std::fs::symlink_metadata(dir.join(".git")).is_ok())
    {
        push_unique(&mut keys, canonical_plain_path(git_root));
    }
    keys
}

/// Build a single TOML inline-table `-c` override (`projects={...}`) for
/// `codex app-server`. Using one inline-table flag avoids Codex's naive `.`
/// key splitting (which breaks paths containing `.senate`) and avoids
/// overwriting earlier `-c projects=...` flags.
pub fn projects_trust_override(cwd: &Path) -> String {
    let entries: Vec<String> = codex_trust_keys(cwd)
        .into_iter()
        .map(|key| {
            let escaped = toml::Value::String(key).to_string();
            format!(r#"{escaped}={{trust_level="trusted"}}"#)
        })
        .collect();
    format!("projects={{{}}}", entries.join(","))
}

fn app_server_args(digest: &str, cwd: &Path) -> Vec<String> {
    vec![
        "app-server".to_owned(),
        "--listen".to_owned(),
        "ws://127.0.0.1:0".to_owned(),
        "--ws-auth".to_owned(),
        "capability-token".to_owned(),
        "--ws-token-sha256".to_owned(),
        digest.to_owned(),
        "-c".to_owned(),
        projects_trust_override(cwd),
    ]
}

/// Connect the TUI to a preselected app-server thread. Token material
/// travels only in the named environment variable.
pub fn resume(
    cmd: Launch,
    cwd: &Path,
    remote: &str,
    id: &str,
    auth: Option<(&str, &str)>,
) -> Launch {
    let cmd = cmd.args(["resume", "--remote", remote]);
    let cmd = match auth {
        Some((name, token)) => cmd.args(["--remote-auth-token-env", name]).env(name, token),
        None => cmd,
    };
    cmd.args(["-c", "check_for_update_on_startup=false"])
        .arg("-c")
        .arg(projects_trust_override(cwd))
        .arg("--cd")
        .arg(canonical_plain_path(cwd))
        .arg("--")
        .arg(id)
}

/// An authenticated, dedicated app-server. Keep the handle alive until
/// the lease ends. The embedding broker holds the actual token.
pub struct Server {
    child: Child,
    pub owner: BoundProcess,
    pub address: SocketAddrV4,
    #[cfg(windows)]
    _job: crate::win::JobObject,
}

impl Server {
    pub async fn start(
        program: &Path,
        cwd: &Path,
        digest: &str,
        timeout: Duration,
    ) -> Result<Self> {
        Self::start_with_config(program, cwd, digest, timeout, &SessionConfig::default()).await
    }

    pub async fn start_with_config(
        program: &Path,
        cwd: &Path,
        digest: &str,
        timeout: Duration,
        config: &SessionConfig,
    ) -> Result<Self> {
        let program = native_program(program.to_path_buf());
        let launch_cwd = canonical_plain_path(cwd);
        let mut backend = background_command(&program)
            .args(app_server_args(digest, cwd))
            .args(
                config
                    .overrides()
                    .flat_map(|value| ["-c".to_owned(), value]),
            )
            .current_dir(&launch_cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("start authenticated dedicated Codex app-server")?;
        let backend_pid = backend.id().context("dedicated Codex backend pid")?;
        #[cfg(windows)]
        let _backend_job = {
            let job = crate::win::JobObject::create(true)?;
            job.assign_pid(backend_pid)?;
            job
        };
        let owner = BoundProcess::capture(inspect(backend_pid)?.identity)?;
        let mut report =
            BufReader::new(backend.stderr.take().context("Codex startup report pipe")?);
        let upstream = tokio::time::timeout(timeout, startup_address(&mut report))
            .await
            .context("Codex did not report its authenticated listener")??;
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut report, &mut tokio::io::sink()).await;
        });

        Ok(Self {
            child: backend,
            owner,
            address: upstream,
            #[cfg(windows)]
            _job: _backend_job,
        })
    }
    pub async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.child.wait().await
    }
    pub async fn kill(&mut self) -> std::io::Result<()> {
        self.child.kill().await
    }
}
async fn startup_address(
    report: &mut BufReader<impl tokio::io::AsyncRead + Unpin>,
) -> Result<SocketAddrV4> {
    let mut report = report.take(32 * 1024);
    let mut line = String::new();
    for _ in 0..32 {
        if report.read_line(&mut line).await? == 0 {
            break;
        }
        if let Some(port) = line.trim().strip_prefix("listening on: ws://127.0.0.1:") {
            let port = port.parse::<u16>()?;
            ensure!(port != 0, "Codex reported an invalid port");
            return Ok(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
        }
        line.clear();
    }
    anyhow::bail!("Codex did not report an authenticated loopback listener")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn startup_requires_an_explicit_loopback_address() {
        let mut good =
            BufReader::new(&b"Codex app-server\n  listening on: ws://127.0.0.1:45700\n"[..]);
        assert_eq!(startup_address(&mut good).await.unwrap().port(), 45_700);
        let mut public = BufReader::new(&b"listening on: ws://0.0.0.0:45700\n"[..]);
        assert!(startup_address(&mut public).await.is_err());
    }

    fn parse_projects_override(raw: &str) -> std::collections::BTreeMap<String, String> {
        assert!(raw.starts_with("projects={"), "unexpected format: {raw}");
        assert!(
            !raw.contains('\n'),
            "inline table must be single-line: {raw}"
        );
        let doc: toml::Table =
            toml::from_str(raw).unwrap_or_else(|e| panic!("invalid TOML {raw}: {e}"));
        let projects = doc["projects"].as_table().expect("projects table");
        projects
            .iter()
            .map(|(k, v)| {
                let level = v
                    .as_table()
                    .and_then(|t| t.get("trust_level"))
                    .and_then(toml::Value::as_str)
                    .expect("trust_level = \"trusted\"")
                    .to_owned();
                (k.clone(), level)
            })
            .collect()
    }

    #[test]
    fn trust_override_round_trips_dots_spaces_quotes_and_windows_verbatim_paths() {
        for (input, expected_clean) in [
            (r"/work/.senate/sub dir", r"/work/.senate/sub dir"),
            (
                r#"/work/with "quotes"/.senate"#,
                r#"/work/with "quotes"/.senate"#,
            ),
            (
                r#"\\?\C:\Users\alice\my "repo"\.senate"#,
                r#"C:\Users\alice\my "repo"\.senate"#,
            ),
            (
                r"\\?\UNC\fileserver\share\.senate\team space",
                r"\\fileserver\share\.senate\team space",
            ),
        ] {
            let override_arg = projects_trust_override(Path::new(input));
            let parsed = parse_projects_override(&override_arg);
            assert_eq!(
                parsed.get(expected_clean).map(String::as_str),
                Some("trusted")
            );
            assert_eq!(
                app_server_args("deadbeef", Path::new(input))
                    .iter()
                    .filter(|arg| arg.as_str() == "-c")
                    .count(),
                1,
                "must pass exactly one -c projects={{...}} flag"
            );
        }
    }

    #[test]
    fn trust_override_includes_git_root_and_deduplicates_identical_keys() {
        let dir = tempfile::tempdir().unwrap();
        let base = canonical_plain_path(dir.path());
        let repo = base.join("my repo").join(".senate.wt");
        let nested = repo.join("crates").join("sub dir.v2");
        std::fs::create_dir_all(&nested).unwrap();
        // Worktree-style .git file (also covers .git directory).
        std::fs::write(repo.join(".git"), "gitdir: /somewhere/else\n").unwrap();

        let canonical_repo = canonical_plain_path(&repo);
        let canonical_nested = canonical_plain_path(&nested);

        // Inside nested dir: includes nested cwd and git root without duplicates.
        let nested_keys = codex_trust_keys(&nested);
        assert_eq!(
            nested_keys,
            vec![
                canonical_nested.to_string_lossy().into_owned(),
                canonical_repo.to_string_lossy().into_owned(),
            ]
        );
        let parsed = parse_projects_override(&projects_trust_override(&nested));
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed
                .get(canonical_nested.to_string_lossy().as_ref())
                .map(String::as_str),
            Some("trusted")
        );
        assert_eq!(
            parsed
                .get(canonical_repo.to_string_lossy().as_ref())
                .map(String::as_str),
            Some("trusted")
        );

        // At repo root directly: canonical cwd == git root -> deduplicated to 1 key.
        let root_keys = codex_trust_keys(&canonical_repo);
        assert_eq!(
            root_keys,
            vec![canonical_repo.to_string_lossy().into_owned()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn trust_override_includes_both_symlink_and_canonical_real_path() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real repo").join(".senate");
        std::fs::create_dir_all(real.join(".git")).unwrap();
        let link = dir.path().join("link-dir");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let canonical_real = canonical_plain_path(&real);
        let keys = codex_trust_keys(&link);
        assert_eq!(
            keys,
            vec![
                canonical_real.to_string_lossy().into_owned(),
                link.to_string_lossy().into_owned(),
            ]
        );
        let parsed = parse_projects_override(&projects_trust_override(&link));
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed
                .get(canonical_real.to_string_lossy().as_ref())
                .map(String::as_str),
            Some("trusted")
        );
        assert_eq!(
            parsed
                .get(link.to_string_lossy().as_ref())
                .map(String::as_str),
            Some("trusted")
        );
    }
}
