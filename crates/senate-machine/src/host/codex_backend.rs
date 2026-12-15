use crate::fsmode::{DirBuilderExt, OpenOptionsExt, no_follow};
use std::net::SocketAddrV4;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use agentamer::harness::codex::ExpectedHook;
pub(crate) use agentamer::harness::codex::strip_verbatim_path;
use anyhow::{Context, Result, ensure};
use senate_core::EventId;
use sha2::{Digest, Sha256};
#[cfg(any(windows, all(test, any(target_os = "macos", target_os = "linux"))))]
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::ChildStdin;
use tokio::process::Command;

use crate::Paths;
use crate::delivery::codex::Transport;
use crate::kernel_process::{self, BoundProcess};
use crate::local::{Listener, Stream};

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod upgrade_tests;

const READY: Duration = Duration::from_secs(8);
const HOST_LEASE: Duration = Duration::from_secs(90);

pub(crate) struct Unpublished {
    // Closing this pipe rolls back a backend that has not acquired a host.
    _publication: ChildStdin,
    pub lease: PathBuf,
    pub transport: Transport,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[cfg_attr(unix, allow(dead_code))]
pub(super) struct LeaseEndpoint {
    pub ws_url: String,
    pub token: String,
}

#[cfg(windows)]
pub(super) async fn read_lease_endpoint(lease: &mut Stream) -> Result<LeaseEndpoint> {
    let mut reader = BufReader::new(lease);
    let mut line = String::new();
    let len = tokio::time::timeout(READY, reader.read_line(&mut line))
        .await
        .context("timed out waiting for Codex WebSocket endpoint from backend")??;
    ensure!(
        len != 0,
        "Codex backend closed lease before sending endpoint"
    );
    serde_json::from_str(line.trim()).context("invalid Codex backend lease endpoint")
}

pub(crate) fn socket(paths: &Paths, id: &EventId) -> PathBuf {
    directory(paths, id).join("rpc")
}

pub(crate) async fn listener_gone(paths: &Paths, id: &EventId) -> bool {
    use std::io::ErrorKind;

    matches!(
        tokio::time::timeout(Duration::from_millis(300), Stream::connect(socket(paths, id))).await,
        Ok(Err(error)) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused)
    )
}

/// A status snapshot should avoid probing every running RPC listener.
pub(crate) fn unavailable(paths: &Paths, id: &EventId) -> bool {
    matches!(socket(paths, id).try_exists(), Ok(false))
        || owner(paths, id).is_some_and(|process| !process.live())
}

fn directory(paths: &Paths, id: &EventId) -> PathBuf {
    paths.home().join("cx").join(id.to_string())
}

#[cfg(not(target_os = "linux"))]
use agentamer::harness::codex::background_command;
#[cfg(test)]
pub(crate) use agentamer::harness::codex::canonical_plain_path;
pub use agentamer::harness::codex::{codex_trust_keys, projects_trust_override};

// The supervisor and its app-server must agree on the instance even
// when a global hook is neutral or a different instance launched us.
fn bind_backend_home(cmd: &mut Command, paths: &Paths) {
    cmd.env(crate::paths::HOME_ENV, paths.home())
        .env(crate::paths::HOSTED_HOME_ENV, paths.home());
}

impl Unpublished {
    pub(crate) async fn start(
        config: &crate::BridgeConfig,
        fixture: bool,
        paths: &Paths,
        id: &EventId,
        bridge: &Path,
        program: &Path,
        cwd: &Path,
    ) -> Result<Self> {
        let rpc = socket(paths, id);
        let lease = directory(paths, id).join("host");
        ensure!(
            crate::testenv::confined(&rpc),
            "Codex backend socket is outside the test home"
        );
        #[cfg(unix)]
        ensure!(
            lease.as_os_str().len() <= crate::paths::SOCKET_PATH_LIMIT,
            "hosted Codex socket path is too long"
        );
        #[cfg(target_os = "linux")]
        let mut launcher = crate::linux_scope::command(bridge, id);
        #[cfg(not(target_os = "linux"))]
        let mut launcher = background_command(bridge);
        config.remove_webhook_secrets(&mut launcher);
        bind_backend_home(&mut launcher, paths);
        if fixture {
            launcher
                .env("CODEX_HOME", paths.home().join("fixture-codex-profile"))
                .env("HOME", paths.home());
        }
        let mut child = launcher
            .arg("session-codex-backend")
            .arg(id.to_string())
            .arg(program)
            .arg(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("start the dedicated Codex backend supervisor")?;
        let publication = child
            .stdin
            .take()
            .context("open Codex backend startup lease")?;
        tokio::time::timeout(READY, async {
            loop {
                if let Some(status) = child.try_wait()? {
                    anyhow::bail!("dedicated Codex backend stopped before launch ({status})");
                }
                if Stream::connect(&rpc).await.is_ok() && lease.exists() {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .context("dedicated Codex app-server did not open its socket")??;
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        Ok(Self {
            _publication: publication,
            lease,
            transport: Transport::Unix(rpc),
        })
    }
}

fn ensure_backend_parent(parent: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let meta = parent.symlink_metadata()?;
    #[cfg(windows)]
    ensure!(
        !crate::safe_path::is_link(&meta),
        "Codex backend parent cannot be a reparse point"
    );
    ensure!(
        meta.is_dir() && crate::fsmode::private(parent, &meta),
        "Codex backend parent must be a private directory"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            meta.mode() & 0o7777 == 0o700 && meta.uid() == rustix::process::geteuid().as_raw(),
            "Codex backend parent must be owned by the current user with mode 0700"
        );
    }
    Ok(())
}

fn write_metadata(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    serde_json::to_writer(file, value)?;
    Ok(())
}

fn read_metadata<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let file = no_follow(std::fs::OpenOptions::new().read(true)).open(path)?;
    ensure!(file.metadata()?.is_file(), "invalid Codex backend metadata");
    Ok(serde_json::from_reader(std::io::BufReader::new(file))?)
}

pub(crate) fn expected_hooks(paths: &Paths, id: &EventId) -> Result<Vec<ExpectedHook>> {
    read_metadata(&directory(paths, id).join("expected-hooks.json"))
}

pub(crate) fn owner(paths: &Paths, id: &EventId) -> Option<crate::kernel_process::BoundProcess> {
    read_metadata(&directory(paths, id).join("owner")).ok()
}

struct BackendDirectory(PathBuf);

impl Drop for BackendDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn open_publication() -> Result<tokio::net::unix::pipe::Receiver> {
    Ok(tokio::net::unix::pipe::Receiver::from_owned_fd(
        rustix::io::fcntl_dupfd_cloexec(std::io::stdin(), 3)?,
    )?)
}

#[cfg(windows)]
struct StdinPublicationClosed(tokio::sync::mpsc::Receiver<()>);

#[cfg(windows)]
impl StdinPublicationClosed {
    fn open() -> Self {
        use std::io::Read as _;
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        std::thread::Builder::new()
            .name("senate-codex-pub".into())
            .spawn(move || {
                let mut byte = [0u8; 1];
                let _ = std::io::stdin().read(&mut byte);
                let _ = tx.blocking_send(());
            })
            .ok();
        Self(rx)
    }

    async fn closed(&mut self) {
        let _ = self.0.recv().await;
    }
}

pub async fn supervise(paths: &Paths, id: &EventId, program: &Path, cwd: &Path) -> Result<()> {
    let daemon = super::DaemonIdentity::capture(crate::kernel_process::parent_id())?;
    // The terminal lease owns this supervisor after publication. Both it
    // and the app-server must be outside the launching daemon's group.
    #[cfg(unix)]
    rustix::process::setsid().context("detach the dedicated Codex backend")?;
    let executable = std::env::current_exe()?.canonicalize()?;
    let dir = directory(paths, id);
    ensure!(
        crate::testenv::confined(&dir),
        "Codex backend directory is outside the test home"
    );
    ensure_backend_parent(
        dir.parent()
            .context("missing Codex backend directory parent")?,
    )?;
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let _cleanup = BackendDirectory(dir.clone());
    let lease = private_listener(&dir.join("host"))?;
    let mut secret = [0_u8; 32];
    getrandom::fill(&mut secret).map_err(|error| anyhow::anyhow!("{error}"))?;
    let token = hex::encode(secret);
    let digest = hex::encode(Sha256::digest(token.as_bytes()));
    let (mut config, expected_hooks) = super::scoped::codex_config_for_home(
        &crate::paths::without_verbatim(&executable),
        &crate::install::codex::home(None)?.join("config.toml"),
        Some(paths.home()),
    )?;
    // Use the same approved workspace and enclosing repository as the hosted TUI.
    config.trust_git_root(true);
    let mut backend =
        agentamer::harness::codex::Server::start_with_config(program, cwd, &digest, READY, &config)
            .await?;
    let owner = backend.owner.clone();
    let upstream = backend.address;
    write_metadata(&dir.join("owner"), &owner)?;
    write_metadata(&dir.join("expected-hooks.json"), &expected_hooks)?;
    let rpc = private_listener(&socket(paths, id))?;
    #[cfg(unix)]
    let mut publication = open_publication()?;
    #[cfg(windows)]
    let mut publication = StdinPublicationClosed::open();
    let (host_tx, host_rx) = tokio::sync::watch::channel(None);
    let (tui_tx, tui_rx) = tokio::sync::watch::channel(None);
    let broker = serve_rpc(
        paths,
        &rpc,
        &daemon,
        RpcUpstream {
            backend: &owner,
            upstream,
            token: &token,
        },
        host_rx,
        tui_rx,
    );
    tokio::pin!(broker);
    #[cfg(unix)]
    let wait_publication_close = async {
        let mut byte = [0];
        let _ = publication.read(&mut byte).await;
    };
    #[cfg(windows)]
    let wait_publication_close = publication.closed();
    let shutdown_signal = async {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            let mut sigint = signal(SignalKind::interrupt()).ok();
            tokio::select! {
                _ = async {
                    if let Some(s) = sigterm.as_mut() {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
                _ = async {
                    if let Some(s) = sigint.as_mut() {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    };
    tokio::pin!(shutdown_signal);
    let (mut attached, host) = tokio::select! {
        biased;
        result = tokio::time::timeout(HOST_LEASE, accept_host(&lease, &daemon.process, &executable)) => {
            match result {
                Ok(Ok(pair)) => pair,
                Ok(Err(error)) => {
                    let _ = backend.kill().await;
                    return Err(error);
                }
                Err(_) => {
                    let _ = backend.kill().await;
                    anyhow::bail!("terminal host did not acquire its Codex backend");
                }
            }
        }
        _ = wait_publication_close => {
            let _ = backend.kill().await;
            return Ok(());
        }
        _ = &mut shutdown_signal => {
            let _ = backend.kill().await;
            return Ok(());
        }
        result = &mut broker => {
            let _ = backend.kill().await;
            return result;
        }
        status = backend.wait() => anyhow::bail!("dedicated Codex app-server exited ({})", status?),
    };
    host_tx.send_replace(Some(host.clone()));
    #[cfg(windows)]
    {
        let mut line = serde_json::to_vec(&LeaseEndpoint {
            ws_url: format!("ws://{upstream}"),
            token: token.clone(),
        })?;
        line.push(b'\n');
        let result = tokio::time::timeout(READY, attached.write_all(&line)).await;
        if !matches!(result, Ok(Ok(()))) {
            let _ = backend.kill().await;
            result
                .context("timed out sending Codex endpoint to terminal host")?
                .context("failed to send Codex endpoint to terminal host")?;
        }
    }
    let tui = tokio::select! {
        result = tokio::time::timeout(READY, attached.read_u32()) => {
            match result {
                Ok(Ok(pid)) => pid,
                Ok(Err(error)) => {
                    let _ = backend.kill().await;
                    return Err(error.into());
                }
                Err(_) => {
                    let _ = backend.kill().await;
                    anyhow::bail!("terminal host did not identify its TUI");
                }
            }
        }
        _ = &mut shutdown_signal => {
            let _ = backend.kill().await;
            return Ok(());
        }
        result = &mut broker => {
            let _ = backend.kill().await;
            return result;
        }
        status = backend.wait() => anyhow::bail!("dedicated Codex app-server exited ({})", status?),
    };
    if !is_child(tui, &host) {
        let _ = backend.kill().await;
        anyhow::bail!("Codex TUI is not a child of the terminal host");
    }
    tui_tx.send_replace(Some(bind_process(tui)?));
    let mut byte = [0];
    tokio::select! {
        _ = attached.read(&mut byte) => { let _ = backend.kill().await; }
        _ = &mut shutdown_signal => { let _ = backend.kill().await; }
        result = &mut broker => {
            let _ = backend.kill().await;
            result?;
        }
        status = backend.wait() => { status?; }
    }
    Ok(())
}

fn private_listener(path: &Path) -> Result<Listener> {
    let listener = Listener::bind(path)?;
    #[cfg(unix)]
    crate::fsmode::set_mode(path, 0o600)?;
    Ok(listener)
}

fn bind_process(pid: u32) -> std::io::Result<BoundProcess> {
    BoundProcess::capture(kernel_process::inspect(pid)?.identity)
}

fn is_child(pid: u32, parent: &BoundProcess) -> bool {
    parent.live()
        && kernel_process::inspect(pid)
            .is_ok_and(|process| process.parent_pid == parent.pid && parent.contains(pid, 2))
}

async fn accept_host(
    listener: &Listener,
    daemon: &BoundProcess,
    executable: &Path,
) -> Result<(Stream, BoundProcess)> {
    loop {
        let (stream, _) = listener.accept().await?;
        if let Some(pid) = super::Admission::peer(&stream)
            && is_child(pid, daemon)
            && kernel_process::executable(pid)
                .is_ok_and(|path| kernel_process::same_executable(&path, executable))
        {
            return Ok((stream, bind_process(pid)?));
        }
    }
}

type OwnerWatch = tokio::sync::watch::Receiver<Option<BoundProcess>>;

/// The Codex backend the broker relays to: its process, its loopback
/// address, and the bearer token it expects.
struct RpcUpstream<'a> {
    backend: &'a BoundProcess,
    upstream: SocketAddrV4,
    token: &'a str,
}

async fn serve_rpc(
    paths: &Paths,
    listener: &Listener,
    daemon: &super::DaemonIdentity,
    upstream: RpcUpstream<'_>,
    host: OwnerWatch,
    tui: OwnerWatch,
) -> Result<()> {
    let RpcUpstream {
        backend,
        upstream,
        token,
    } = upstream;
    let mut clients = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if clients.len() < 64 => {
                let (stream, _) = accepted?;
                let Some(pid) = super::Admission::peer(&stream) else { continue };
                let local_daemon = daemon.admits(paths, &stream).await;
                let terminal = host.borrow().as_ref().is_some_and(|host| is_child(pid, host));
                if !local_daemon && !terminal { continue }
                let Ok(peer) = bind_process(pid) else { continue };
                let backend = backend.clone();
                let token = token.to_owned();
                let mut tui = tui.clone();
                clients.spawn(async move {
                    if !local_daemon {
                        let admitted = tokio::time::timeout(READY, tui.wait_for(Option::is_some))
                            .await.is_ok_and(|result| result.is_ok_and(|known| known.as_ref() == Some(&peer)));
                        if !admitted { return }
                    }
                    if peer.live() && backend.live() {
                        let _ = relay(stream, upstream, &token, &backend).await;
                    }
                });
            }
            _ = clients.join_next(), if !clients.is_empty() => {}
        }
    }
}

async fn relay(
    mut local: Stream,
    address: SocketAddrV4,
    token: &str,
    backend: &BoundProcess,
) -> Result<()> {
    let mut head = Vec::new();
    let end = tokio::time::timeout(READY, async {
        let mut buf = [0; 1024];
        loop {
            if let Some(end) = head.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                return Ok(end + 2);
            }
            ensure!(head.len() < 16 * 1024, "Codex upgrade header is too long");
            let len = local.read(&mut buf).await?;
            ensure!(len != 0, "Codex client closed before the upgrade");
            head.extend_from_slice(&buf[..len]);
        }
    })
    .await??;
    let headers = std::str::from_utf8(&head[..end])?;
    ensure!(
        headers.starts_with("GET ")
            && !headers.lines().any(|line| {
                line.split_once(':')
                    .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("authorization"))
            }),
        "unexpected Codex upgrade"
    );
    ensure!(backend.live(), "Codex backend exited");
    let mut remote = TcpStream::connect(address).await?;
    ensure!(backend.live(), "Codex backend exited");
    remote.write_all(&head[..end]).await?;
    remote
        .write_all(format!("Authorization: Bearer {token}\r\n").as_bytes())
        .await?;
    remote.write_all(&head[end..]).await?;
    tokio::io::copy_bidirectional(&mut local, &mut remote).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn backend_metadata_is_private_exclusive_and_link_safe() -> Result<()> {
        use std::os::unix::fs::{MetadataExt, symlink};
        let home = tempfile::tempdir()?;
        let paths = Paths::new(home.path().to_owned());
        let id = EventId::new();
        let dir = directory(&paths, &id);
        let parent = paths.home().join("cx");
        ensure_backend_parent(&parent)?;
        assert_eq!(parent.metadata()?.mode() & 0o777, 0o700);
        std::fs::create_dir(&dir)?;
        let path = dir.join("expected-hooks.json");
        let (_, expected) = super::super::scoped::codex_config_for_home(
            &home.path().join("secret-program"),
            &home.path().join("config.toml"),
            Some(home.path()),
        )?;
        write_metadata(&path, &expected)?;
        assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
        assert!(!std::fs::read_to_string(&path)?.contains("secret-program"));
        assert!(write_metadata(&path, &0).is_err());
        assert_eq!(expected_hooks(&paths, &id)?, expected);
        let other = dir.join("other");
        std::fs::rename(&path, &other)?;
        symlink(other, &path)?;
        assert!(expected_hooks(&paths, &id).is_err());
        crate::fsmode::set_mode(&parent, 0o755)?;
        assert!(ensure_backend_parent(&parent).is_err());
        let link = home.path().join("link");
        crate::fsmode::set_mode(&parent, 0o700)?;
        symlink(parent, &link)?;
        assert!(ensure_backend_parent(&link).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn relay_injects_bearer_token_and_rejects_client_authorization() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("rpc");
        let listener = Listener::bind(&sock).unwrap();

        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = match upstream.local_addr().unwrap() {
            std::net::SocketAddr::V4(v4) => v4,
            _ => unreachable!(),
        };
        let me = bind_process(std::process::id()).unwrap();

        let accept_upstream = tokio::spawn(async move {
            let (mut sock, _) = upstream.accept().await.unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 512];
            loop {
                let n = sock.read(&mut buf).await.unwrap();
                req.extend_from_slice(&buf[..n]);
                if req.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            sock.write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8(req).unwrap()
        });

        let relay_task = tokio::spawn({
            let me = me.clone();
            async move {
                let (stream, _) = listener.accept().await.unwrap();
                relay(stream, addr, "secret-token", &me).await
            }
        });

        let mut client = Stream::connect(&sock).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n\r\n")
            .await
            .unwrap();
        let mut resp = [0u8; 64];
        let n = client.read(&mut resp).await.unwrap();
        assert!(std::str::from_utf8(&resp[..n]).unwrap().contains("101"));
        drop(client);

        let forwarded = accept_upstream.await.unwrap();
        assert!(forwarded.contains("Authorization: Bearer secret-token\r\n"));
        relay_task.await.unwrap().unwrap();

        // Client attempting to supply its own Authorization header is rejected.
        let sock2 = dir.path().join("rpc2");
        let listener2 = Listener::bind(&sock2).unwrap();
        let reject_task = tokio::spawn(async move {
            let (stream, _) = listener2.accept().await.unwrap();
            relay(stream, addr, "secret-token", &me).await
        });
        let mut bad_client = Stream::connect(&sock2).await.unwrap();
        bad_client
            .write_all(b"GET / HTTP/1.1\r\nAuthorization: Bearer evil\r\n\r\n")
            .await
            .unwrap();
        assert!(reject_task.await.unwrap().is_err());
    }
}
