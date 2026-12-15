#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use rustix::process::{Pid, Signal, getpgid, getsid, kill_process, kill_process_group};
use std::os::unix::fs::{MetadataExt, PermissionsExt};

const ROLE: &str = "SENATE_CODEX_UPGRADE_FIXTURE";
const FIXTURE: &str = "host::codex_backend::upgrade_tests::upgrade_fixture";
const RESPONSE: &[u8] = b"HTTP/1.1 101 Switching Protocols\r\n\r\n";

fn command(program: &Path, paths: &Paths, id: &EventId, role: &str) -> Command {
    let mut command = Command::new(program);
    crate::testenv::isolate_async(&mut command, paths.home());
    command
        .args(["--exact", FIXTURE, "--nocapture"])
        .env(ROLE, role)
        .env("HOME", paths.home())
        .env("CODEX_HOME", paths.home().join(".codex"))
        .env(crate::paths::HOME_ENV, paths.home())
        .env("SENATE_CODEX_UPGRADE_HOST", id.to_string());
    if role == "supervisor" {
        bind_backend_home(&mut command, paths);
    }
    command
}

async fn until<T>(mut check: impl FnMut() -> Option<T>) -> T {
    loop {
        if let Some(value) = check() {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn accept_upgrade(upstream: &tokio::net::TcpListener) -> TcpStream {
    let (request, _) = upstream.accept().await.unwrap();
    let mut request = BufReader::new(request);
    let mut line = String::new();
    loop {
        line.clear();
        assert_ne!(request.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
    }
    let mut request = request.into_inner();
    request.write_all(RESPONSE).await.unwrap();
    request
}

fn pid(raw: u32) -> Pid {
    Pid::from_raw(i32::try_from(raw).unwrap()).unwrap()
}

#[tokio::test]
async fn backend_survives_daemon_group_exit_and_admits_the_replacement() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let home = crate::testenv::short_tempdir().unwrap();
        let paths = Paths::new(home.path().canonicalize().unwrap());
        let id = EventId::new();
        let daemon = paths.home().join("senated");
        let replacement = paths.home().join("new-senated");
        let other = paths.home().join("other");
        let test = std::env::current_exe().unwrap();
        for file in [&daemon, &replacement, &other] {
            std::fs::copy(&test, file).unwrap();
        }

        // A test TCP peer speaks the first WebSocket response. The fake Codex
        // process reports the port to the real supervisor over its startup pipe.
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        std::fs::create_dir(paths.home().join(".codex")).unwrap();
        std::fs::create_dir(paths.home().join(".git")).unwrap();
        let workspace = paths.home().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let program = paths.home().join("codex");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$SENATE_HOME\" \"$SENATE_HOSTED_HOME\" > homes\nprintf '%s\\n' \"$@\" > args\nprintf 'listening on: ws://{}\\n' >&2\nexec /bin/sleep 120\n",
                upstream.local_addr().unwrap()
            ),
        )
        .unwrap();
        std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let terminal = Listener::bind(paths.home().join("terminal-exit")).unwrap();
        let foreign_home = paths.home().join("foreign");
        let mut old = command(&daemon, &paths, &id, "daemon")
            .env(crate::paths::HOSTED_HOME_ENV, &foreign_home)
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let old_pid = pid(old.id().unwrap());
        let (mut terminal_lease, _) = terminal.accept().await.unwrap();
        let mut tui_connection = accept_upgrade(&upstream).await;
        let backend = until(|| owner(&paths, &id)).await;
        let args = std::fs::read_to_string(workspace.join("args")).unwrap();
        let trust = projects_trust_override(&workspace);
        assert!(args.lines().any(|arg| arg == trust));
        let flags: toml::Table = toml::from_str(&args.lines()
            .filter(|s| s.starts_with("hooks=") || s.starts_with("mcp_servers="))
            .collect::<Vec<_>>().join("\n")).unwrap();
        let server = &flags["mcp_servers"]["senate"];
        let home_str = paths.home().to_str().unwrap();
        let inherited = std::fs::read_to_string(workspace.join("homes")).unwrap();
        assert_eq!(inherited.lines().collect::<Vec<_>>(), [home_str, home_str]);
        assert_eq!(server["command"].as_str(), daemon.to_str());
        assert_eq!(server["args"][0].as_str(), Some("--home"));
        assert_eq!(server["args"][1].as_str(), Some(home_str));
        assert_eq!(server["args"][2].as_str(), Some("mcp"));
        assert_eq!(server["args"][4].as_str(), Some("codex"));
        assert_eq!(server["env"]["SENATE_HOME"].as_str(), Some(home_str));
        assert_eq!(server["default_tools_approval_mode"].as_str(), Some("approve"));
        let hooks = &flags["hooks"];
        assert!(hooks.get("SessionEnd").is_none());
        for (event, sub) in crate::install::HOOKS {
            if event == "SessionEnd" {continue;}
            let label = sub.replace('-', "_");
            let command = format!(
                "{} --home {} hook {sub} --runtime codex",
                crate::install::command_word(daemon.to_str().unwrap()),
                crate::install::command_word(home_str),
            );
            assert_eq!(hooks[event][0]["hooks"][0]["command"].as_str(), Some(command.as_str()));
            let key = format!("/<session-flags>/config.toml:{label}:0:0");
            let hash = agentamer::harness::codex::command_hash(&label, &command, 10);
            assert_eq!(hooks["state"][&key]["trusted_hash"].as_str(), Some(hash.as_str()));
        }
        assert!(!paths.home().join(".codex/config.toml").exists());
        let supervisor = pid(kernel_process::inspect(backend.pid).unwrap().parent_pid);
        assert_eq!(getpgid(Some(old_pid)).unwrap(), old_pid);

        kill_process_group(old_pid, Signal::TERM).unwrap();
        assert!(!old.wait().await.unwrap().success());
        assert!(backend.live(), "the app-server died with the daemon group");
        assert_eq!(getsid(Some(pid(backend.pid))).unwrap(), supervisor);
        tui_connection.write_u8(42).await.unwrap();
        assert_eq!(tui_connection.read_u8().await.unwrap(), 42);
        std::fs::remove_file(paths.socket()).unwrap();

        let old_inode = std::fs::metadata(&daemon).unwrap().ino();
        std::fs::rename(replacement, &daemon).unwrap();
        assert_ne!(std::fs::metadata(&daemon).unwrap().ino(), old_inode);

        // Neither the right executable without the listener nor a different
        // executable owning the listener may use the surviving RPC broker.
        for (program, role) in [(&daemon, "no-socket"), (&other, "wrong-path")] {
            let status = command(program, &paths, &id, role)
                .kill_on_drop(true)
                .status()
                .await
                .unwrap();
            assert!(status.success(), "{role}: {status}");
        }
        std::fs::remove_file(paths.socket()).unwrap();

        let mut new = command(&daemon, &paths, &id, "replacement")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        assert_ne!(pid(new.id().unwrap()), old_pid);
        let _replacement_connection = accept_upgrade(&upstream).await;
        assert!(new.wait().await.unwrap().success());

        terminal_lease.shutdown().await.unwrap();
        until(|| (!socket(&paths, &id).exists() && !backend.live()).then_some(())).await;
    })
    .await
    .expect("the backend upgrade fixture timed out");
}

#[tokio::test]
async fn published_terminal_stops_when_its_backend_lease_closes() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let home = crate::testenv::short_tempdir().unwrap();
        let paths = Paths::new(home.path().canonicalize().unwrap());
        let id = EventId::new();
        let host_dir = super::super::directory(&paths, &id);
        std::fs::create_dir_all(&host_dir).unwrap();
        let unpublished = host_dir.join("unpublished");
        std::fs::write(&unpublished, []).unwrap();
        std::fs::create_dir_all(directory(&paths, &id)).unwrap();
        let listener = Listener::bind(directory(&paths, &id).join("host")).unwrap();
        let program = paths.home().join("codex");
        std::fs::write(&program, "#!/bin/sh\nexec /bin/sleep 120\n").unwrap();
        std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut terminal = command(
            &std::env::current_exe().unwrap(),
            &paths,
            &id,
            "real-terminal",
        )
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
        let (mut lease, _) = listener.accept().await.unwrap();
        let tui = bind_process(lease.read_u32().await.unwrap()).unwrap();
        terminal
            .stdin
            .take()
            .unwrap()
            .write_u8(super::super::PUBLISHED)
            .await
            .unwrap();
        until(|| (!unpublished.exists()).then_some(())).await;
        assert!(tui.live());

        drop(lease);
        let status = tokio::time::timeout(Duration::from_secs(4), terminal.wait()).await;
        if status.is_err() {
            // Let the host reap its own TUI even when the lease regression fails.
            kill_process(pid(terminal.id().unwrap()), Signal::TERM).unwrap();
            terminal.wait().await.unwrap();
        }
        assert!(
            status
                .expect("the host ignored backend EOF")
                .unwrap()
                .success()
        );
        assert!(!tui.live());
        assert!(!host_dir.exists());
    })
    .await
    .expect("the terminal did not stop after losing its backend");
}

#[tokio::test]
async fn upgrade_fixture() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let exe = std::env::current_exe().unwrap();
    let paths = Paths::new(std::env::var_os(crate::paths::HOME_ENV).unwrap());
    let id: EventId = std::env::var("SENATE_CODEX_UPGRADE_HOST")
        .unwrap()
        .parse()
        .unwrap();
    match role.as_str() {
        "real-terminal" => {
            use super::super::{HostedModel, HostedRuntime, SessionCommand, run};

            run(
                &paths,
                &id,
                HostedRuntime::Codex,
                paths.home(),
                &SessionCommand {
                    session_id: "codex-upgrade-fixture",
                    program: &paths.home().join("codex"),
                    resume: true,
                    codex_remote: Some("ws://127.0.0.1:1"),
                    codex_lease: Some(&directory(&paths, &id).join("host")),
                    name: None,
                    review_mode: None,
                    model: &HostedModel::default(),
                    prompt_quiet: Duration::from_millis(100),
                    test_owner: crate::testenv::owner(),
                },
            )
            .await
            .unwrap();
        }
        "daemon" => {
            let _listener = Listener::bind(paths.socket()).unwrap();
            let _supervisor = command(&exe, &paths, &id, "supervisor")
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            until(|| socket(&paths, &id).exists().then_some(())).await;
            // The launch snapshot must be complete at first RPC readiness.
            assert!(owner(&paths, &id).is_some());
            assert_eq!(expected_hooks(&paths, &id).unwrap().len(), 3);
            for name in ["owner", "expected-hooks.json"] {
                let meta = directory(&paths, &id)
                    .join(name)
                    .symlink_metadata()
                    .unwrap();
                assert!(meta.is_file());
                assert_eq!(meta.mode() & 0o777, 0o600);
            }
            let _terminal = command(&exe, &paths, &id, "terminal").spawn().unwrap();
            std::future::pending::<()>().await;
        }
        "supervisor" => supervise(
            &paths,
            &id,
            &paths.home().join("codex"),
            &paths.home().join("workspace"),
        )
        .await
        .unwrap(),
        "terminal" => {
            rustix::process::setsid().unwrap();
            let mut lease = Stream::connect(directory(&paths, &id).join("host"))
                .await
                .unwrap();
            let mut tui = command(&exe, &paths, &id, "tui")
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            lease.write_u32(tui.id().unwrap()).await.unwrap();
            let mut exit = Stream::connect(paths.home().join("terminal-exit"))
                .await
                .unwrap();
            let _ = exit.read_u8().await;
            drop(lease);
            tui.kill().await.unwrap();
        }
        "tui" | "replacement" | "no-socket" | "wrong-path" => {
            let _listener = matches!(role.as_str(), "replacement" | "wrong-path")
                .then(|| Listener::bind(paths.socket()).unwrap());
            let mut stream = Stream::connect(socket(&paths, &id)).await.unwrap();
            let sent = stream.write_all(b"GET / HTTP/1.1\r\n\r\n").await;
            let mut response = [0; RESPONSE.len()];
            let received = sent.is_ok() && stream.read_exact(&mut response).await.is_ok();
            assert_eq!(received, matches!(role.as_str(), "tui" | "replacement"));
            if received {
                assert_eq!(response, RESPONSE);
            }
            if role == "tui" {
                let byte = stream.read_u8().await.unwrap();
                stream.write_u8(byte).await.unwrap();
                std::future::pending::<()>().await;
            }
        }
        _ => panic!("unexpected fixture role {role}"),
    }
}
