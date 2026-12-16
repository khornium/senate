//! Exercise a real Senate terminal host and attach client with a tiny TUI.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use common::{
    Harness, RECORD_HOSTED_ARGV, agy_fixture, committee, eventually, fast_timing,
    hosted_fixture_argv, path,
};
use senate_bridge::daemon::{DaemonOptions, start_with_host_binary};
use senate_bridge::ipc::{self, HostedModel, HostedRuntime, Request, SpawnReply};
use senate_bridge::testenv;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const BIN: &str = env!("CARGO_BIN_EXE_senate");
const TIMEOUT: Duration = Duration::from_secs(5);
const CLAUDE_ID: &str = "00000000-0000-4000-8000-000000000001";

/// Kills every host under a home, and its TUI, when dropped: for a test
/// that starts `session-host` itself rather than through a [`Harness`].
struct KillHosts(senate_bridge::Paths);

impl Drop for KillHosts {
    fn drop(&mut self) {
        senate_bridge::host::kill_all(&self.0);
    }
}

async fn start(h: &mut Harness) {
    h.daemon = Some(
        start_with_host_binary(
            DaemonOptions {
                paths: h.paths.clone(),
                config: h.config.clone(),
                timing: fast_timing(),
                desktop: None,
            },
            BIN.into(),
        )
        .await
        .unwrap(),
    );
}

async fn call<T: serde::de::DeserializeOwned>(h: &Harness, request: &Request) -> T {
    ipc::request(&h.socket(), request, TIMEOUT, TIMEOUT)
        .await
        .unwrap_or_else(|error| panic!("{request:?}: {error}"))
}

async fn wait_for_session_end(h: &Harness, session_id: &str) {
    eventually(
        &format!("registry session {session_id} ended"),
        TIMEOUT,
        || {
            let session = h.store().session(session_id).unwrap()?;
            (session.state == senate_bridge::SessionState::Ended).then_some(())
        },
    )
    .await;
}

async fn begin_viewer(viewer: &mut tokio::net::UnixStream) {
    assert_eq!(viewer.read_u8().await.unwrap(), 4);
    viewer.write_all(b"\x01\0\x18\0\x50").await.unwrap();
}

async fn attach(h: &Harness, alias: &str, keys: &[u8]) {
    attach_typing(h, alias, true, keys).await;
}

/// [`attach`], asking the fixture to paint first only if `paint`: a line
/// left in its prompt would swallow the request.
async fn attach_typing(h: &Harness, alias: &str, paint: bool, keys: &[u8]) {
    pty_attach_command(h, &["attach", alias], paint, keys).await;
}

async fn pty_attach_command(h: &Harness, args: &[&str], paint: bool, keys: &[u8]) {
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, h.dir.path());
    cmd.args(args)
        .env("SENATE_HOME", h.paths.home())
        .kill_on_drop(true);
    let (pty, pts) = pty_process::open().unwrap();
    pty.resize(pty_process::Size::new(24, 80)).unwrap();
    let mut child = pty_process::Command::from(cmd).spawn(pts).unwrap();
    let (mut output, mut input) = pty.into_split();
    tokio::time::timeout(TIMEOUT, async {
        if args == ["attach"] {
            wait_terminal_output(&mut output, b"paused").await;
            input.write_all(b"\r").await.unwrap();
        }
        // The attach CLI sets raw mode and
        // asks this terminal for its colours, the device attributes last.
        // Answer as a light Ghostty does, then type straight on and
        // request fresh fixture output over the actual PTY.
        wait_terminal_output(&mut output, b"\x1b[c").await;
        input
            .write_all(
                b"\x1b]10;rgb:4c4c/4f4f/6969\x1b\\\x1b]11;rgb:efef/f1f1/f5f5\x1b\\\x1b[?997;2n\x1b[?62;22c",
            )
            .await
            .unwrap();
        if paint {
            input.write_all(b"paint\r").await.unwrap();
            wait_terminal_output(&mut output, b"fixture TUI").await;
        } else {
            // Nothing to wait for on the screen: give the attachment time
            // to reach the host.
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .unwrap();

    input.write_all(keys).await.unwrap();
    assert!(
        tokio::time::timeout(TIMEOUT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

async fn wait_terminal_output(output: &mut (impl tokio::io::AsyncRead + Unpin), marker: &[u8]) {
    assert!(
        terminal_contains(output, marker).await.unwrap(),
        "terminal closed before {marker:?}"
    );
}

async fn terminal_contains(
    output: &mut (impl tokio::io::AsyncRead + Unpin),
    marker: &[u8],
) -> std::io::Result<bool> {
    let mut observed = Vec::new();
    let mut buf = [0; 4096];
    loop {
        let n = output.read(&mut buf).await?;
        if n == 0 {
            return Ok(false);
        }
        observed.extend_from_slice(&buf[..n]);
        if observed.windows(marker.len()).any(|bytes| bytes == marker) {
            return Ok(true);
        }
        let discard = observed.len().saturating_sub(marker.len() - 1);
        observed.drain(..discard);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_with_many_sessions_bounds_picker_and_host_startup() {
    use rustix::fs::{FlockOperation, flock};
    use std::time::Instant;

    let mut h = Harness::new().await;
    h.dir = tempfile::tempdir_in("/tmp").unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    h.start().await;
    let db = rusqlite::Connection::open(h.paths.state_db()).unwrap();
    let mut owners = Vec::new();
    let mut sockets = Vec::new();
    let mut brokers = tokio::task::JoinSet::new();
    let mut primaries = Vec::new();
    let now = chrono::Utc::now().timestamp_millis();
    for i in 0..36 {
        let committee = senate_core::CommitteeId::new(format!("desk-{i:02}")).unwrap();
        let primary = path(&format!("claude-00000000-0000-4000-8000-{i:012}"));
        let host = senate_core::EventId::new();
        let native = format!("native-{i}");
        let dir = h.paths.home().join("hosts").join(host.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let running = i < 30;
        db.execute(
            "INSERT INTO sessions
             (session_id, cwd, joined_committee, state, started_at, last_seen, runtime, agent, agent_source, host_id)
             VALUES (?1, ?2, ?3, ?4, ?7, ?7, 'claude', ?5, 'session', ?6)",
            rusqlite::params![
                native, h.dir.path().to_str().unwrap(), committee.as_str(),
                if running { "live" } else { "ended" }, primary.to_string(), host.to_string(), now
            ],
        ).unwrap();
        if i >= 33 {
            db.execute(
                "INSERT INTO hosted_paused (agent, committee, paused_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![primary.to_string(), committee.as_str(), now],
            )
            .unwrap();
        }
        if running {
            let owner = std::fs::File::create(dir.join("owner")).unwrap();
            // A daemon liveness check can briefly hold a shared lock here.
            flock(&owner, FlockOperation::LockExclusive).unwrap();
            owners.push(owner);
        }
        if i < 3 {
            sockets.push(tokio::net::UnixListener::bind(dir.join("tty")).unwrap());
            let control = tokio::net::UnixListener::bind(dir.join("ctl")).unwrap();
            brokers.spawn(async move {
                use tokio::io::AsyncBufReadExt as _;
                loop {
                    let (mut connection, _) = control.accept().await.unwrap();
                    let mut frame = String::new();
                    tokio::io::BufReader::new(&mut connection)
                        .read_line(&mut frame)
                        .await
                        .unwrap();
                    let request: serde_json::Value = serde_json::from_str(&frame).unwrap();
                    assert_eq!(request["viewer"]["writable"], true);
                    connection.write_u8(1).await.unwrap();
                }
            });
        }
        let alias = if i < 6 { path("main") } else { path("worker") };
        h.server
            .state
            .inner
            .lock()
            .unwrap()
            .aliases
            .set(&committee, alias, primary.clone())
            .unwrap();
        primaries.push(primary.to_string());
    }
    let populated: senate_core::alias::KnownAliases = call(&h, &Request::Aliases).await;
    assert!(
        matches!(populated, senate_core::alias::KnownAliases::Scoped(aliases) if aliases.iter().count() == 36)
    );
    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(rows.rows.len(), 36);
    assert_eq!(rows.rows.iter().filter(|row| row.paused).count(), 3);
    let mut iter = sockets.into_iter();
    let healthy = iter.next().unwrap();
    let silent = iter.next().unwrap();
    let no_screen = iter.next().unwrap();
    let healthy_task = tokio::spawn(async move {
        loop {
            let (mut stream, _) = healthy.accept().await.unwrap();
            stream.read_exact(&mut [0; 32]).await.unwrap();
            stream.write_u8(3).await.unwrap();
            let mut size = [0; 5];
            stream.read_exact(&mut size).await.unwrap();
            assert_eq!(size[0], 1);
            stream.write_all(b"fixture screen").await.unwrap();
            let _ = stream.read_to_end(&mut Vec::new()).await;
        }
    });
    let no_screen_task = tokio::spawn(async move {
        let (mut stream, _) = no_screen.accept().await.unwrap();
        stream.read_exact(&mut [0; 32]).await.unwrap();
        stream.write_u8(3).await.unwrap();
        let _ = stream.read_to_end(&mut Vec::new()).await;
    });

    let open = |selector: Option<&str>| {
        let mut cmd = tokio::process::Command::new(BIN);
        testenv::isolate_async(&mut cmd, h.dir.path());
        cmd.arg("attach")
            .args(selector)
            .env("SENATE_HOME", h.paths.home())
            .kill_on_drop(true);
        let (pty, pts) = pty_process::open().unwrap();
        pty.resize(pty_process::Size::new(24, 80)).unwrap();
        // The slave closes when the command exits. Keep its error
        // independently of the PTY so the test can check the exit reason.
        let child = pty_process::Command::from(cmd)
            .stderr(Stdio::piped())
            .spawn(pts)
            .unwrap();
        let (output, input) = pty.into_split();
        (child, output, input)
    };

    let mut picker_times = Vec::new();
    // How long this machine takes, now, from starting `senate attach` to a
    // healthy host's screen with nothing to choose and no delayed lookup.
    let mut healthy_attach = Duration::ZERO;
    for delay in [Duration::ZERO, Duration::from_millis(1100)] {
        h.server.state.inner.lock().unwrap().alias_lookup_delay = delay;
        for (selector, picker) in [
            (Some("main"), Some("which one?")),
            (Some("desk-00::main"), None),
            (Some(primaries[0].as_str()), None),
            (None, Some("Attach to which session?")),
        ] {
            let opening = Instant::now();
            let (mut child, mut output, mut input) = open(selector);
            let start = Instant::now();
            let launch = start.duration_since(opening);
            if let Some(prompt) = picker {
                let shown = tokio::time::timeout(
                    TIMEOUT,
                    terminal_contains(&mut output, prompt.as_bytes()),
                )
                .await
                .unwrap();
                if !matches!(shown, Ok(true)) {
                    let exit = tokio::time::timeout(TIMEOUT, child.wait_with_output())
                        .await
                        .unwrap()
                        .unwrap();
                    let error = String::from_utf8_lossy(&exit.stderr);
                    // The alias table is required to choose safely. On a
                    // delayed lookup the client can reach its own deadline
                    // before the table arrives and report the reason.
                    assert!(
                        selector == Some("main")
                            && !delay.is_zero()
                            && !exit.status.success()
                            && error.contains(
                                "look up alias main: the Senate bridge daemon did not answer in time"
                            )
                            && error.contains("senate attach --session <session-id>"),
                        "{delay:?} {selector:?}: no picker ({shown:?}), {}: {error}",
                        exit.status
                    );
                    continue;
                }
                let painted = start.elapsed();
                eprintln!("{delay:?} {selector:?}: CLI launch {launch:?}, picker {painted:?}");
                let bound = if selector.is_none() { 1 } else { 2 };
                picker_times.push((selector, delay, painted, Duration::from_secs(bound)));
                input.write_all(b"\r").await.unwrap();
            }
            tokio::time::timeout(TIMEOUT, wait_terminal_output(&mut output, b"\x1b[c"))
                .await
                .unwrap();
            input.write_all(b"\x1b[?62;22c").await.unwrap();
            tokio::time::timeout(
                TIMEOUT,
                wait_terminal_output(&mut output, b"fixture screen"),
            )
            .await
            .unwrap();
            eprintln!("{delay:?} {selector:?}: screen {:?}", start.elapsed());
            if picker.is_none() && delay.is_zero() {
                healthy_attach = healthy_attach.max(opening.elapsed());
            }
            input.write_all(b"\x1d").await.unwrap();
            assert!(
                tokio::time::timeout(TIMEOUT, child.wait())
                    .await
                    .unwrap()
                    .unwrap()
                    .success()
            );
        }
    }
    let mut failures = Vec::new();
    for (primary, probe, expected) in [
        (&primaries[1], false, "terminal host did not answer in time"),
        (
            &primaries[2],
            true,
            "terminal host did not send its initial screen in time",
        ),
    ] {
        let (child, mut output, mut input) = open(Some(primary));
        let start = Instant::now();
        let outcome = tokio::time::timeout(Duration::from_secs(4) + healthy_attach, async {
            if probe {
                // Complete the separate terminal capability probe before
                // testing the deadline for the host's initial screen.
                wait_terminal_output(&mut output, b"\x1b[c").await;
                input.write_all(b"\x1b[?62;22c").await.unwrap();
            }
            child.wait_with_output().await.unwrap()
        })
        .await;
        failures.push((primary, expected, outcome, start.elapsed()));
    }
    drop(silent);
    healthy_task.abort();
    no_screen_task.abort();
    h.stop().await;
    for (selector, delay, elapsed, bound) in picker_times {
        assert!(
            elapsed < bound,
            "{selector:?} with {delay:?} alias lookup: picker took {elapsed:?}"
        );
    }
    for (primary, expected, outcome, elapsed) in failures {
        let exit = outcome.unwrap_or_else(|error| panic!("{primary}: {error}"));
        let stderr = String::from_utf8_lossy(&exit.stderr);
        eprintln!("{primary}: exit {elapsed:?} {} {stderr}", exit.status);
        // The client gives a host two seconds. What it spends before that
        // clock starts (its own launch, the lookup, the connection) is what
        // a healthy attach just took on this machine: a fixed second for it
        // failed a loaded run at 3.88 s.
        let bound = Duration::from_secs(3) + healthy_attach;
        assert!(elapsed < bound, "{primary}: {elapsed:?} of {bound:?}");
        assert!(!exit.status.success());
        assert!(
            stderr.contains(primary) && stderr.contains(expected),
            "{stderr}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fixture_terminal_launch_detach_restart_and_restore() {
    let mut h = Harness::new().await;
    h.config.hosted_session_limit = Some(1);
    h.dir = tempfile::tempdir_in("/tmp").unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    let project = h.workdir("terminal", None);
    let fixture = h.dir.path().join("fixture-claude");
    std::fs::write(
        &fixture,
        format!(
            r#"#!/bin/sh
case "$1" in --session-id=?*|--resume=?*) ;; *) exit 64 ;; esac
{RECORD_HOSTED_ARGV}
while IFS= read -r line; do
    case "$line" in
        paint) printf 'fixture TUI\n' ;;
        q) exit 0 ;;
    esac
done
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o700)).unwrap();
    let failing_fixture = h.dir.path().join("failing-claude");
    std::fs::write(&failing_fixture, "#!/senate-test-no-such-interpreter\n").unwrap();
    std::fs::set_permissions(&failing_fixture, std::fs::Permissions::from_mode(0o700)).unwrap();
    h.paths.ensure_home().unwrap();
    let config = h.paths.config();
    let choose = |program: &std::path::Path| {
        std::fs::write(
            &config,
            format!(
                "[companion]\nclaude_bin = {:?}\n",
                program.to_str().unwrap()
            ),
        )
        .unwrap();
    };
    choose(&failing_fixture);
    start(&mut h).await;

    let spawn = |alias| Request::Spawn {
        remote_caller: None,
        attempt_id: None,
        session: Default::default(),
        runtime: Some(HostedRuntime::Claude),
        profile: None,
        committee: committee(),
        alias,
        duty: None,
        cwd: project.clone().into(),
        chair: false,
        secretary: false,
        prompt: None,
        model: Default::default(),
        machine: None,
    };
    let request = spawn(Some(path("fixture")));
    let profile = h.paths.home().join("fixture-claude-profile");
    std::fs::create_dir_all(&profile).unwrap();
    let user = profile.join(".claude.json");
    std::fs::write(
        &user,
        r#"{"mcpServers":{"senate":{"command":"/usr/bin/foreign-mcp","args":["serve"]}}}"#,
    )
    .unwrap();
    let foreign = ipc::request::<SpawnReply>(&h.socket(), &request, TIMEOUT, TIMEOUT)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        foreign.contains("mcpServers.senate") && foreign.contains("another server"),
        "{foreign}"
    );
    assert!(h.store().all_sessions().unwrap().is_empty());
    std::fs::remove_file(user).unwrap();
    let error = ipc::request::<SpawnReply>(&h.socket(), &request, TIMEOUT, TIMEOUT)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("start coding TUI on its PTY"),
        "{error}"
    );
    assert!(h.store().all_sessions().unwrap().is_empty());
    {
        let server = h.server.state.inner.lock().unwrap();
        assert!(server.aliases.is_empty());
        assert!(server.roster.seated().is_empty());
        assert!(server.cursors.is_empty());
        assert!(server.stream_opens.is_empty());
    }

    h.stop().await;
    choose(&fixture);
    h.config.committees.push(committee());
    start(&mut h).await;
    h.server.state.inner.lock().unwrap().reject_appends = true;
    let error = ipc::request::<SpawnReply>(&h.socket(), &request, TIMEOUT, TIMEOUT)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("injected log refusal"),
        "{error}"
    );
    h.server.state.inner.lock().unwrap().reject_appends = false;
    assert!(h.store().all_sessions().unwrap().is_empty());
    assert!(h.server.events(committee().as_str()).is_empty());
    {
        let server = h.server.state.inner.lock().unwrap();
        assert!(server.aliases.is_empty());
        assert!(server.roster.seated().is_empty());
        assert!(server.stream_opens.is_empty());
    }

    let db = rusqlite::Connection::open(h.paths.state_db()).unwrap();
    db.busy_timeout(TIMEOUT).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_host_publication BEFORE INSERT ON sessions
         WHEN NEW.host_id IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'injected publication failure'); END;",
    )
    .unwrap();
    let error = ipc::request::<SpawnReply>(&h.socket(), &spawn(None), TIMEOUT, TIMEOUT)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("injected publication failure"),
        "{error}"
    );
    let notes = h.server.events(committee().as_str());
    let [ready, rollback] = notes.as_slice() else {
        panic!("expected a ready audit and a rollback note: {notes:?}");
    };
    assert!(
        ready
            .body
            .contains("[senator::alice] spawned [senator::claude-"),
        "{ready:?}"
    );
    assert!(
        rollback
            .body
            .contains("was rolled back after publication failed"),
        "{rollback:?}"
    );
    assert!(
        rollback.body.contains("injected publication failure"),
        "{rollback:?}"
    );
    for event in [ready, rollback] {
        assert_eq!(event.from, common::person("alice"));
        assert!(event.body.contains("(claude)"), "{event:?}");
    }
    assert!(h.store().all_sessions().unwrap().is_empty());
    {
        let server = h.server.state.inner.lock().unwrap();
        assert!(server.aliases.is_empty());
        assert!(server.roster.seated().is_empty());
        assert!(server.stream_opens.is_empty());
    }
    db.execute_batch("DROP TRIGGER fail_host_publication;")
        .unwrap();
    drop(db);

    // Success at a limit of one verifies both failures released capacity.
    let launched: SpawnReply = call(&h, &request).await;
    let attach_target = Request::Attach {
        senator: launched.senator.clone().into(),
    };
    let socket: PathBuf = call(&h, &attach_target).await;
    let args = hosted_fixture_argv(&socket, &project, TIMEOUT).await;
    assert_eq!(args[0], format!("--session-id={}", launched.session_id));
    let check_overlays = |args: &[String]| {
        let read = |flag: &str| {
            let path = &args[args.iter().position(|arg| arg == flag).unwrap() + 1];
            let file = std::fs::metadata(path).unwrap();
            assert_eq!(file.permissions().mode() & 0o777, 0o600);
            serde_json::from_slice::<serde_json::Value>(&std::fs::read(path).unwrap()).unwrap()
        };
        let settings = read("--settings");
        assert_eq!(settings["crossSessionInbound"], "accept");
        assert_eq!(settings["hooks"].as_object().unwrap().len(), 8);
        let mcp = read("--mcp-config");
        assert_eq!(mcp["mcpServers"]["senate"]["args"][0], "--home");
        assert_eq!(mcp["mcpServers"]["senate"]["args"][2], "mcp");
    };
    check_overlays(&args);
    let first = socket.clone();
    // The TUI is told the senator's alias as its own session name.
    assert!(args.contains(&"--name=fixture".to_owned()), "{args:?}");
    attach(&h, launched.senator.as_str(), b"\x1b[93;5u").await;
    assert!(socket.exists());

    h.stop().await;
    assert!(socket.exists());
    check_overlays(&args);
    // Give the conflict attempt a slot beside the surviving host.
    h.config.hosted_session_limit = Some(2);
    start(&mut h).await;
    // This second child starts successfully and reaches Ready. Failure of
    // the final alias operation must unwind its staged session and cursor.
    h.server.state.inner.lock().unwrap().alias_delay = Duration::from_millis(350);
    let conflict = ipc::request::<SpawnReply>(&h.socket(), &request, TIMEOUT, TIMEOUT)
        .await
        .unwrap_err();
    // The alias the surviving host holds is refused before a second
    // child starts; nothing is left staged either way.
    assert!(
        conflict
            .to_string()
            .contains("fixture is already the alias of"),
        "{conflict}"
    );
    assert_eq!(h.store().all_sessions().unwrap().len(), 1);
    {
        let server = h.server.state.inner.lock().unwrap();
        assert_eq!(
            server.aliases.get(&committee(), &path("fixture")),
            Some(&launched.senator)
        );
        assert!(
            server
                .roster
                .seated()
                .iter()
                .all(|agent| agent.name == launched.senator)
        );
    }
    assert_eq!(call::<PathBuf>(&h, &attach_target).await, socket);
    attach(&h, launched.senator.as_str(), b"\x1d").await;
    let transcript = project.join("saved-fixture.jsonl");
    std::fs::write(&transcript, "{}\n").unwrap();
    let _: senate_bridge::ipc::HookReply = call(&h, &Request::SessionHook(
        serde_json::from_value(serde_json::json!({
            "event": "user_prompt_submit", "runtime": "claude", "session_id": launched.session_id,
            "cwd": project, "transcript_path": transcript,
        })).unwrap(),
    )).await;

    // The runtime can exit while the daemon is unavailable. No SessionEnd
    // will reach the registry, so the restarted daemon must use the lock.
    h.stop().await;
    let mut terminal = senate_bridge::host::open_fixture_viewer(&socket, true)
        .await
        .unwrap();
    begin_viewer(&mut terminal).await;
    terminal.write_all(b"\x02\x00\x02q\r").await.unwrap();
    tokio::time::timeout(TIMEOUT, async {
        while socket.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    start(&mut h).await;
    assert_eq!(
        h.store()
            .session(&launched.session_id)
            .unwrap()
            .unwrap()
            .state,
        senate_bridge::SessionState::Stale
    );

    let restored: SpawnReply = call(
        &h,
        &Request::Restore {
            session: Default::default(),
            senator: launched.senator.clone().into(),
            model: Default::default(),
        },
    )
    .await;
    assert_eq!(restored, launched);
    let socket: PathBuf = call(&h, &attach_target).await;
    let args = hosted_fixture_argv(&socket, &project, TIMEOUT).await;
    assert_eq!(args[0], format!("--resume={}", restored.session_id));
    assert_ne!(first.parent(), socket.parent());
    assert!(!first.with_file_name("claude-mcp.json").exists());
    check_overlays(&args);
    // Restored by its primary name, it is still named by its alias.
    assert!(args.contains(&"--name=fixture".to_owned()), "{args:?}");
    attach(&h, restored.senator.as_str(), b"q\r").await;
    tokio::time::timeout(TIMEOUT, async {
        while socket.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    h.stop().await;
}

#[tokio::test]
async fn host_ready_without_publication_closes_its_tui_group() {
    use rustix::io::Errno;
    use rustix::process::{Pid, getpgid, test_kill_process_group};
    use std::process::Stdio;

    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = senate_bridge::Paths::new(root.path());
    let id = senate_core::EventId::new();
    let directory = root.path().join("hosts").join(id.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    let program = root.path().join("fixture");
    std::fs::write(
        &program,
        "#!/bin/sh\nprintf '%s %s\\n' \"$TERM\" \"$COLORTERM\" > term\nsleep 300 &\nprintf '%s %s\\n' \"$$\" \"$!\" > group.tmp\nmv group.tmp group\nwait\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, root.path());
    let home = tempfile::tempdir_in(root.path()).unwrap();
    let profile = tempfile::tempdir_in(root.path()).unwrap();
    cmd.env("HOME", home.path())
        .env("CLAUDE_CONFIG_DIR", profile.path());
    cmd.args(["session-host", &id.to_string(), "claude"])
        .arg(root.path())
        .args([CLAUDE_ID, "--program"])
        .arg(program)
        .env("SENATE_HOME", paths.home())
        // A daemon started by launchd has no terminal in its environment.
        // The host is the TUI's terminal and must say what it can show.
        .env("TERM", "dumb")
        .env_remove("COLORTERM")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn().unwrap();
    // Dropped before `child`: the host's TUI goes with it, not only the host.
    let _hosts = KillHosts(paths.clone());
    let ready = tokio::time::timeout(TIMEOUT, child.stdout.as_mut().unwrap().read_u8())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ready, 1);
    let (leader, helper) = eventually("the fixture's process group", TIMEOUT, || {
        let pids = std::fs::read_to_string(root.path().join("group")).ok()?;
        let (leader, helper) = pids.trim().split_once(' ')?;
        Some((
            Pid::from_raw(leader.parse().ok()?)?,
            Pid::from_raw(helper.parse().ok()?)?,
        ))
    })
    .await;
    assert_eq!(getpgid(Some(helper)).unwrap(), leader);
    assert_eq!(
        std::fs::read_to_string(root.path().join("term")).unwrap(),
        "xterm-256color truecolor\n"
    );

    assert!(directory.join("approval-hooks.json").is_file());
    assert!(directory.join("claude-mcp.json").is_file());
    assert_eq!(std::fs::read_dir(profile.path()).unwrap().count(), 0);
    assert!(!home.path().join(".claude.json").exists());
    drop(child.stdin.take()); // The starting daemon stopped before publishing.
    let exit = tokio::time::timeout(TIMEOUT, child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(!exit.success());
    assert!(!directory.exists());
    eventually("the unpublished TUI group to exit", TIMEOUT, || {
        (test_kill_process_group(leader) == Err(Errno::SRCH)).then_some(())
    })
    .await;
}

/// A test process that aborts runs no destructor, so nothing kills its
/// hosts: a host started for a test watches the test's process instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_started_for_a_test_ends_with_the_tests_process() {
    use rustix::io::Errno;
    use rustix::process::{Pid, test_kill_process_group};
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt as _;

    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = senate_bridge::Paths::new(root.path());
    let id = senate_core::EventId::new();
    let directory = root.path().join("hosts").join(id.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    let program = root.path().join("fixture");
    std::fs::write(
        &program,
        "#!/bin/sh\nprintf '%s\\n' \"$$\" > leader.tmp\nmv leader.tmp leader\nsleep 300\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    // A process standing for the test's own: the one this host is told of.
    let mut owner = std::process::Command::new("sleep")
        .arg("300")
        .spawn()
        .unwrap();
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, root.path());
    cmd.args(["session-host", &id.to_string(), "claude"])
        .arg(root.path())
        .args([CLAUDE_ID, "--program"])
        .arg(program)
        .env("SENATE_HOME", paths.home())
        .env(testenv::OWNER_ENV, owner.id().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn().unwrap();
    let _hosts = KillHosts(paths.clone());
    let ready = tokio::time::timeout(TIMEOUT, child.stdout.as_mut().unwrap().read_u8())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ready, 1);
    let mut publication = child.stdin.take().unwrap();
    publication.write_all(&[1]).await.unwrap();
    let leader = eventually("the fixture's process", TIMEOUT, || {
        let pid = std::fs::read_to_string(root.path().join("leader")).ok()?;
        Pid::from_raw(pid.trim().parse().ok()?)
    })
    .await;
    // Published and serving, with its owner alive: it stays.
    assert!(
        tokio::time::timeout(Duration::from_millis(2500), child.wait())
            .await
            .is_err()
    );

    owner.kill().unwrap();
    owner.wait().unwrap();
    tokio::time::timeout(TIMEOUT, child.wait())
        .await
        .expect("the host outlived its test's process")
        .unwrap();
    eventually("the TUI to go with its host", TIMEOUT, || {
        (test_kill_process_group(leader) == Err(Errno::SRCH)).then_some(())
    })
    .await;
    drop(publication);
}

/// A TUI asks its terminal for colours as it starts, when nobody can have
/// attached yet, and turns on reports a later viewer's terminal never saw.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hosted_tui_learns_the_colours_of_the_persons_terminal() {
    use rustix::process::{Pid, Signal, kill_process};
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt as _;

    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = senate_bridge::Paths::new(root.path());
    let id = senate_core::EventId::new();
    let directory = root.path().join("hosts").join(id.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    let program = root.path().join("fixture");
    // Ask for the background and then for device attributes, as Claude
    // Code does at startup: it keeps the colour only once the second
    // answer is in. Then turn on paste and theme reports and wait for a
    // theme report.
    std::fs::write(
        &program,
        r#"#!/bin/sh
stty raw -echo
printf '\033]11;?\033\\'
dd bs=1 count=25 of=background.tmp 2>/dev/null && mv background.tmp background
printf '\033[c'
dd bs=1 count=9 of=attributes.tmp 2>/dev/null && mv attributes.tmp attributes
printf '\033[?2004h\033[?2031h'
dd bs=1 count=9 of=scheme.tmp 2>/dev/null && mv scheme.tmp scheme
sleep 300
"#,
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, root.path());
    cmd.args(["session-host", &id.to_string(), "claude"])
        .arg(root.path())
        .args([CLAUDE_ID, "--program"])
        .arg(program)
        .env("SENATE_HOME", paths.home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn().unwrap();
    // Dropped before `child`: the host's TUI goes with it, not only the host.
    let _hosts = KillHosts(paths.clone());
    let ready = tokio::time::timeout(TIMEOUT, child.stdout.as_mut().unwrap().read_u8())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ready, 1);
    // Publish, as the daemon does, so the host starts taking viewers.
    let mut publication = child.stdin.take().unwrap();
    publication.write_all(&[1]).await.unwrap();

    // Nobody was attached: the host answered with a system palette.
    let background = eventually("the startup colour answer", TIMEOUT, || {
        std::fs::read(root.path().join("background")).ok()
    })
    .await;
    assert!(
        [
            b"\x1b]11;rgb:efef/f1f1/f5f5\x1b\\",
            b"\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\",
        ]
        .iter()
        .any(|color| background == *color),
        "{background:?}"
    );
    let attributes = eventually("the device attributes answer", TIMEOUT, || {
        std::fs::read(root.path().join("attributes")).ok()
    })
    .await;
    assert_eq!(attributes, b"\x1b[?62;22c");

    // A viewer attaching later is told which reports the TUI turned on.
    let socket = directory.join("tty");
    let expected = b"\x1b[?2004;2031h";
    let start = std::time::Instant::now();
    let mut viewer = loop {
        let mut viewer = senate_bridge::host::open_fixture_viewer(&socket, true)
            .await
            .unwrap();
        begin_viewer(&mut viewer).await;
        let mut preamble = [0; 13];
        let read =
            tokio::time::timeout(Duration::from_millis(200), viewer.read_exact(&mut preamble))
                .await;
        if matches!(read, Ok(Ok(_))) && &preamble == expected {
            break viewer;
        }
        // The TUI had not yet turned them on when this viewer attached.
        assert!(start.elapsed() < TIMEOUT, "no mode replay: {preamble:?}");
        drop(viewer);
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(!root.path().join("scheme").exists());

    // This viewer's terminal is dark: the TUI, which asked for theme
    // reports, is told so in the terminal's own words.
    let colors = br#"{"background":"rgb:1e1e/1e1e/2e2e","scheme":"dark"}"#;
    viewer.write_all(&[3, 0, colors.len() as u8]).await.unwrap();
    viewer.write_all(colors).await.unwrap();
    let scheme = eventually("the theme report", TIMEOUT, || {
        std::fs::read(root.path().join("scheme")).ok()
    })
    .await;
    assert_eq!(scheme, b"\x1b[?997;1n");

    let host = Pid::from_raw(child.id().unwrap().cast_signed()).unwrap();
    kill_process(host, Signal::TERM).unwrap();
    let _ = tokio::time::timeout(TIMEOUT, child.wait()).await.unwrap();
    assert!(!directory.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_refuses_a_reachable_claude_and_keeps_the_servers_backlog() {
    use senate_bridge::agent::{self, AgentSource};
    use senate_bridge::session::{CommitteeSource, Runtime};
    use senate_bridge::state::{SessionUpsert, Store};
    use senate_core::{Address, Kind, NewEvent, Seq};

    let mut h = Harness::new().await;
    h.dir = tempfile::tempdir_in("/tmp").unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    h.paths.ensure_home().unwrap();
    let project = h.workdir("restoring", None);
    let program = h.dir.path().join("fixture");
    std::fs::write(
        &program,
        "#!/bin/sh\ntrap 'exit 0' TERM\nwhile :; do sleep 1; done\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        h.paths.config(),
        format!(
            "[companion]\nclaude_bin = {:?}\n",
            program.to_str().unwrap()
        ),
    )
    .unwrap();

    let senator = agent::session_name(Runtime::Claude, CLAUDE_ID);
    let committee = committee();
    let socket = h.dir.path().join("manual.sock");
    let manual = tokio::net::UnixListener::bind(&socket).unwrap();
    {
        let store = Store::open(&h.paths.state_db()).unwrap();
        store
            .upsert_session(&SessionUpsert {
                session_id: CLAUDE_ID.into(),
                cwd: project,
                git_root: None,
                branch: None,
                inferred_committee: Some((committee.clone(), CommitteeSource::File)),
                socket: Some(socket.clone()),
                token: None,
                claude_pid: None,
                transcript_path: None,
                ancestor_pids: Vec::new(),
                runtime: Runtime::Claude,
                agent: senator.clone(),
                agent_source: AgentSource::Session,
            })
            .unwrap();
        store
            .set_session_state(CLAUDE_ID, senate_bridge::SessionState::Ended)
            .unwrap();
    }
    let sender = Address::senior(&h.config.person);
    let first = h.server.append(NewEvent::new(
        committee.clone(),
        Kind::Note,
        sender.clone(),
        "already seen",
    ));
    let waiting = h.server.append(
        NewEvent::new(
            committee.clone(),
            Kind::Question,
            sender,
            "send this after restore",
        )
        .to(Address::senator(&senator)),
    );
    h.server.state.inner.lock().unwrap().cursors.insert(
        (
            committee.to_string(),
            senator.to_string(),
            "delivered".into(),
        ),
        first.seq,
    );
    start(&mut h).await;
    let restore = Request::Restore {
        session: Default::default(),
        senator: senator.clone().into(),
        model: Default::default(),
    };
    let refused = ipc::request::<SpawnReply>(&h.socket(), &restore, TIMEOUT, TIMEOUT)
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("still running"), "{refused}");
    drop(manual);
    std::fs::remove_file(socket).unwrap();

    let hosted: SpawnReply = call(&h, &restore).await;
    assert_eq!(hosted.senator, senator);
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if h.store()
                .item(&senator, &committee, waiting.seq)
                .unwrap()
                .is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(waiting.seq > Seq::ZERO);
    let binding: PathBuf = call(
        &h,
        &Request::Attach {
            senator: senator.into(),
        },
    )
    .await;
    let child_pid = std::fs::read_to_string(binding.parent().unwrap().join("owner"))
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();
    let group = rustix::process::Pid::from_raw(child_pid).unwrap();
    rustix::process::kill_process_group(group, rustix::process::Signal::TERM).unwrap();
    tokio::time::timeout(TIMEOUT, async {
        while binding.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    h.stop().await;
}

#[tokio::test]
async fn a_tui_that_exits_immediately_never_reports_ready() {
    use std::process::Stdio;
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let id = senate_core::EventId::new();
    let dir = root.path().join("hosts").join(id.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    let program = root.path().join("tui");
    std::fs::write(
        &program,
        r#"#!/bin/sh
printf 'Authorization: Bea'
printf 'rer hidden-credential\ntoken=another-secret\n'
exit 2
"#,
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, root.path());
    cmd.args(["session-host", &id.to_string(), "claude"])
        .arg(root.path())
        .args([CLAUDE_ID, "--program"])
        .arg(&program)
        .env("SENATE_HOME", root.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // A duplicate invocation must leave the first host's files intact.
    let owner = std::fs::File::create_new(dir.join("owner")).unwrap();
    owner.lock().unwrap();
    let duplicate = tokio::time::timeout(TIMEOUT, cmd.output())
        .await
        .unwrap()
        .unwrap();
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("own the host directory"));
    assert!(dir.join("owner").exists());
    drop(owner);
    std::fs::remove_file(dir.join("owner")).unwrap();

    let output = tokio::time::timeout(TIMEOUT, cmd.output())
        .await
        .unwrap()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!error.contains("hidden-credential") && !error.contains("another-secret"));
    assert!(!dir.exists());
    assert!(
        error.contains("exited during startup") && error.contains("exit status:"),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_native_end_during_or_after_restore_does_not_leave_a_live_row() {
    use senate_bridge::SessionState;
    use senate_bridge::agent::{self, AgentSource};
    use senate_bridge::session::{CommitteeSource, Runtime};
    use senate_bridge::state::{SessionUpsert, Store};
    use senate_core::{Address, Kind, NewEvent};

    #[derive(Debug, PartialEq, Eq)]
    enum NativeEnd {
        BeforePublication,
        AfterPublication,
        AlreadyEnded,
    }

    for native_end in [
        NativeEnd::BeforePublication,
        NativeEnd::AfterPublication,
        NativeEnd::AlreadyEnded,
    ] {
        let mut h = Harness::new().await;
        h.dir = tempfile::tempdir_in("/tmp").unwrap();
        h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
        h.paths.ensure_home().unwrap();
        // The row below says its committee came from the worktree's file,
        // so the file is there: the daemon's first look at a live session
        // reads it again, and a session whose file is gone has no committee.
        // (That look used to wait on two `git` processes, which let Restore
        // read the row first.)
        let project = h.workdir("codex", Some(committee().as_str()));
        let program = h.dir.path().join("fixture");
        std::fs::write(
            &program,
            "#!/bin/sh\nwhile :; do printf 'fixture TUI\\n'; sleep 0.1; done\n",
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let remote_socket = h.dir.path().join("codex.sock");
        let fake = h.codex();
        let id = "native-codex";
        fake.idle(id);
        std::fs::write(
            h.paths.config(),
            format!(
                "[codex]\nbin = {:?}\nlisten = {:?}\n",
                program.to_str().unwrap(),
                format!("unix://{}", remote_socket.display()),
            ),
        )
        .unwrap();
        let senator = agent::session_name(Runtime::Codex, id);
        let committee = committee();
        let prehistory = h.server.append(NewEvent::new(
            committee.clone(),
            Kind::Note,
            Address::senior(&h.config.person),
            "pre-existing history",
        ));
        {
            let store = Store::open(&h.paths.state_db()).unwrap();
            store
                .upsert_session(&SessionUpsert {
                    session_id: id.into(),
                    cwd: project,
                    git_root: None,
                    branch: None,
                    inferred_committee: Some((committee.clone(), CommitteeSource::File)),
                    socket: None,
                    token: None,
                    claude_pid: None,
                    transcript_path: None,
                    ancestor_pids: Vec::new(),
                    runtime: Runtime::Codex,
                    agent: senator.clone(),
                    agent_source: AgentSource::Session,
                })
                .unwrap();
            if native_end != NativeEnd::AfterPublication {
                // Keep the initial worker from seeding a cursor before this
                // test opens the hosted terminal.
                store.set_session_state(id, SessionState::Ended).unwrap();
            }
        }
        start(&mut h).await;
        let session_end = Request::SessionEnd {
            session_id: id.into(),
            reason: None,
        };
        let request = Request::Restore {
            session: Default::default(),
            senator: senator.clone().into(),
            model: Default::default(),
        };
        let restored: SpawnReply = if native_end == NativeEnd::BeforePublication {
            h.store().set_session_state(id, SessionState::Live).unwrap();
            // Restore posts its ready audit before binding the host. Hold the
            // audit reply until the native end has been applied to the old row.
            let (ready, release) = h.server.hold_next_append(&format!(
                "restored {} (codex)",
                Address::senator(&senator).in_text(),
            ));
            let (result, ()) = tokio::join!(call(&h, &request), async {
                tokio::time::timeout(TIMEOUT, ready).await.unwrap().unwrap();
                let _: serde_json::Value = call(&h, &session_end).await;
                assert_eq!(
                    h.store().session(id).unwrap().unwrap().state,
                    SessionState::Ended,
                    "the native session ended while publication was held",
                );
                release.send(()).unwrap();
            });
            result
        } else {
            call(&h, &request).await
        };
        assert_eq!(restored.session_id, id);
        h.wait_stream_of(committee.as_str(), senator.as_str()).await;
        // The Ready audit itself adds a log event. Check the worker's
        // initial offset rather than a cursor that intake can advance.
        let opening = h
            .server
            .stream_opens()
            .into_iter()
            .find(|stream| {
                stream.accepted
                    && stream.committee == committee.as_str()
                    && stream.senator.as_deref() == Some(senator.as_str())
            })
            .expect("the restored senator opened its stream");
        assert!(
            opening.after >= prehistory.seq.0,
            "the stream should skip pre-existing history: {opening:?}"
        );
        if native_end == NativeEnd::AlreadyEnded {
            assert_eq!(opening.after, prehistory.seq.0);
        }
        let socket: PathBuf = call(
            &h,
            &Request::Attach {
                senator: senator.into(),
            },
        )
        .await;
        let shared = socket.with_file_name("shared-codex");
        if native_end == NativeEnd::AfterPublication {
            assert!(shared.is_file(), "publication should see the native client");
            let _: serde_json::Value = call(&h, &session_end).await;
            assert_eq!(
                h.store().session(id).unwrap().unwrap().state,
                SessionState::Live,
                "the hosted session is still live after the native client exits",
            );
        }
        assert!(!shared.exists(), "shared marker survived {native_end:?}");
        if native_end == NativeEnd::AlreadyEnded {
            // /new and /clear are handled by the shared app-server. Its
            // hook cannot claim this terminal from CWD or a new ID alone.
            let new = serde_json::from_value::<ipc::HookReport>(serde_json::json!({
                "event":"session_start","runtime":"codex","source":"clear",
                "session_id":"new-remote-thread","cwd":h.store().session(id).unwrap().unwrap().cwd
            }))
            .unwrap();
            let reply: ipc::HookReply = call(&h, &Request::SessionHook(new)).await;
            assert_ne!(restored.senator, reply.session.agent);
            let sessions: ipc::SessionsReply = call(&h, &Request::Sessions).await;
            assert!(sessions.rows.iter().any(|row| row.session_id == id));
            assert!(
                !sessions
                    .rows
                    .iter()
                    .any(|row| row.session_id == "new-remote-thread")
            );
            let status = senate_bridge::status::collect(&h.paths).await.unwrap();
            assert!(
                senate_bridge::status::render(&status, chrono::Utc::now())
                    .contains("still delivers to the original thread")
            );
        }

        let pid = std::fs::read_to_string(socket.parent().unwrap().join("owner")).unwrap();
        let group = rustix::process::Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
        rustix::process::kill_process_group(group, rustix::process::Signal::TERM).unwrap();
        tokio::time::timeout(TIMEOUT, async {
            while socket.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        wait_for_session_end(&h, id).await;
        h.stop().await;
    }
}

struct HostedClaude {
    h: Harness,
    seat: SpawnReply,
    project: PathBuf,
    terminal: PathBuf,
}

impl Drop for HostedClaude {
    fn drop(&mut self) {
        let _ = self.signal_terminal();
    }
}

impl HostedClaude {
    async fn launch(companion: bool) -> Self {
        Self::launch_with_limit(companion, 4).await
    }

    async fn launch_with_limit(companion: bool, limit: usize) -> Self {
        Self::launch_with(companion, limit, HostedModel::default()).await
    }

    async fn launch_with(companion: bool, limit: usize, model: HostedModel) -> Self {
        let (h, project) = Self::setup(companion, limit).await;
        let seat = Self::spawn(&h, &project, "seat-fixture", model).await;
        let terminal = call(&h, &Self::attach_request()).await;
        Self {
            h,
            seat,
            project,
            terminal,
        }
    }

    async fn setup(companion: bool, limit: usize) -> (Harness, PathBuf) {
        let mut h = Harness::new().await;
        h.config.hosted_session_limit = Some(limit);
        // As installed: only the hosted seat's own hooks are served.
        h.config.hooks = Default::default();
        h.dir = tempfile::tempdir_in("/tmp").unwrap();
        h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
        h.paths.ensure_home().unwrap();
        let project = h.workdir("switch", None);
        let program = h.dir.path().join("fixture");
        std::fs::write(
            h.dir.path().join("nested-input.json"),
            r#"{"session_id":"fixture-nested","source":"startup"}"#,
        )
        .unwrap();
        let senate = BIN.replace('\'', "'\"'\"'");
        std::fs::write(
            &program,
            format!(
                r#"#!/bin/sh
output="${{0%/*}}"
if [ "$1" = "-p" ]; then
    cat >/dev/null
    printf '%s\n' "$@" > "$output/companion-args.tmp"
    mv "$output/companion-args.tmp" "$output/companion-args"
    printf '%s\n' '{{"type":"result","is_error":false,"result":"ok"}}'
    exit
fi
case "$1" in
    --resume=*)
        if [ -f "$output/empty-restore-fixture" ]; then
            printf 'this fixture has no saved history\n' >&2
            exit 1
        fi
        ;;
    --session-id=*) ;;
    *) exit 1 ;;
esac
if [ -f "$output/report-idle" ]; then
    printf '\033]7501;idle\007'
fi
if [ -f "$output/spawn-mcp" ]; then
    mkfifo "$output/mcp.in"
    '{senate}' mcp < "$output/mcp.in" > "$output/mcp-reply" 2>/dev/null &
    mcp_child="$!"
    exec 9>"$output/mcp.in"
    printf '%s\n' '{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2024-11-05","capabilities":{{}},"clientInfo":{{"name":"test","version":"1"}}}}}}' >&9
    printf '%s\n' "$mcp_child" > "$output/mcp-pid.tmp" && mv "$output/mcp-pid.tmp" "$output/mcp-pid"
fi
if [ -f "$output/spawn-foreign-child" ]; then
    /bin/sleep 60 </dev/null >/dev/null 2>&1 &
    printf '%s\n' "$!" > "$output/foreign-pid.tmp" && mv "$output/foreign-pid.tmp" "$output/foreign-pid"
fi
{RECORD_HOSTED_ARGV}
while :; do
    IFS= read -r line || continue
    printf '%s\n' "$line" >> "$output/typed"
    [ "$line" != "paint" ] || printf 'fixture TUI\n'
    if [ "$line" = "nested" ]; then
        /bin/sh -c '
            CLAUDE_PID=$$ "$1" hook session-start < "$2/nested-input.json" > "$2/nested-hook.log" 2>&1
            printf "%s\n" "$?" > "$2/nested-hook-status.tmp"
            mv "$2/nested-hook-status.tmp" "$2/nested-hook-status"
        ' nested '{senate}' "$output"
    fi
done
"#
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            h.paths.config(),
            format!(
                "[companion]\nenabled = {companion}\nclaude_bin = {:?}\n",
                program.to_str().unwrap()
            ),
        )
        .unwrap();
        h.server.state.inner.lock().unwrap().triaged = false;
        start(&mut h).await;
        (h, project)
    }
    async fn spawn(
        h: &Harness,
        project: &std::path::Path,
        alias: &str,
        model: HostedModel,
    ) -> SpawnReply {
        call(
            h,
            &Request::Spawn {
                remote_caller: None,
                attempt_id: None,
                session: Default::default(),
                runtime: Some(HostedRuntime::Claude),
                profile: None,
                committee: committee(),
                alias: Some(path(alias)),
                duty: None,
                cwd: project.to_path_buf().into(),
                chair: false,
                secretary: false,
                prompt: None,
                model,
                machine: None,
            },
        )
        .await
    }
    async fn sleep(&self) -> (String, u32, PathBuf) {
        use senate_bridge::ipc::{Hibernation, HookEvent, HookReply, SessionsReply};
        let h = &self.h;
        let sid = self.seat.session_id.clone();
        let transcript = self.project.join(format!("{sid}.jsonl"));
        std::fs::write(&transcript, "{}\n").unwrap();
        let old = self.pid();
        let started = self.hook(
            &sid,
            HookEvent::SessionStart,
            Some("startup"),
            Some(old),
            &[old],
        );
        let _: HookReply = call(h, &started).await;
        let senator = path("seat-fixture");
        let _: () = call(
            h,
            &Request::Hibernate {
                senator: senator.clone().into(),
            },
        )
        .await;
        assert!(!self.terminal.exists());
        assert!(!senate_bridge::session::pid_alive(old));
        let list: SessionsReply = call(h, &Request::Sessions).await;
        assert_eq!(list.rows[0].hibernation, Some(Hibernation::Hibernated));
        assert!(!list.rows[0].paused);
        assert!(list.rows[0].is_active());
        assert!(!h.dir.path().join("typed").exists());
        (sid, old, transcript)
    }

    fn attach_request() -> Request {
        Request::Attach {
            senator: path("seat-fixture").into(),
        }
    }

    fn pid(&self) -> u32 {
        std::fs::read_to_string(self.terminal.parent().unwrap().join("owner"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    fn hook(
        &self,
        id: &str,
        event: senate_bridge::ipc::HookEvent,
        source: Option<&str>,
        pid: Option<u32>,
        ancestors: &[u32],
    ) -> Request {
        use senate_bridge::ipc::HookReport;
        use serde_json::json;

        Request::SessionHook(
            serde_json::from_value::<HookReport>(json!({
                "event":event, "runtime":"claude", "session_id":id,
                "cwd": self.project, "source":source, "claude_pid":pid,
                "ancestor_pids":ancestors,
                "transcript_path":self.project.join(format!("{id}.jsonl")),
            }))
            .unwrap(),
        )
    }

    /// An ordinary Claude beside the hosted one, known to Senate the way
    /// one becomes known as installed: its hook is answered with nothing,
    /// then it asks to join. The senator it speaks as.
    async fn ordinary(&self, hook: &Request, id: &str) -> senate_core::SenatorName {
        let unserved: Option<ipc::HookReply> = call(&self.h, hook).await;
        assert_eq!(unserved, None, "an unhosted session's hook was served");
        let joined: ipc::JoinReply = call(
            &self.h,
            &Request::Join {
                session: ipc::SessionSelector {
                    session_id: Some(id.into()),
                    claude_pid: None,
                },
                committee: committee(),
            },
        )
        .await;
        joined.agent
    }

    async fn reject(&self, request: &Request, reason: &str) {
        let error = ipc::request::<serde_json::Value>(&self.h.socket(), request, TIMEOUT, TIMEOUT)
            .await
            .unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }

    fn signal_terminal(&self) -> std::io::Result<()> {
        let owner = std::fs::read_to_string(self.terminal.with_file_name("owner"))?;
        let group = owner
            .trim()
            .parse()
            .ok()
            .and_then(rustix::process::Pid::from_raw)
            .ok_or_else(|| std::io::Error::other("invalid fixture terminal PID"))?;
        rustix::process::kill_process_group(group, rustix::process::Signal::TERM)?;
        Ok(())
    }

    async fn end_terminal(&self) {
        self.signal_terminal().unwrap();
        eventually("host to exit", TIMEOUT, || {
            (!self.terminal.exists()).then_some(())
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chosen_model_and_effort_reach_the_tui_and_are_kept_for_restore() {
    use senate_bridge::ipc::StopReply;

    let choice = |model: Option<&str>, effort: Option<&str>| {
        HostedModel::new(model.map(str::to_owned), effort.map(str::to_owned), None)
    };
    let mut fixture = HostedClaude::launch_with(false, 1, choice(Some("opus"), Some("high"))).await;
    let args = hosted_fixture_argv(&fixture.terminal, &fixture.project, TIMEOUT).await;
    assert!(args.contains(&"--model=opus".to_owned()), "{args:?}");
    assert!(args.contains(&"--effort=high".to_owned()), "{args:?}");
    let listed = |h: &Harness| {
        let h = h.socket();
        async move {
            let reply: senate_bridge::ipc::SessionsReply =
                ipc::request(&h, &Request::Sessions, TIMEOUT, TIMEOUT)
                    .await
                    .unwrap();
            let [row] = reply.rows.as_slice() else {
                panic!("one hosted session: {reply:?}");
            };
            row.model.label()
        }
    };
    assert_eq!(listed(&fixture.h).await, "opus/high");

    // An effort that is no level at all is refused before anything
    // starts, even with no slot left. A level Claude lacks, or a speed, is
    // fitted at launch instead (below).
    let refused = ipc::request::<SpawnReply>(
        &fixture.h.socket(),
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Claude),
            profile: None,
            committee: committee(),
            alias: None,
            duty: None,
            cwd: fixture.project.clone().into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: choice(None, Some("extreme")),
            machine: None,
        },
        TIMEOUT,
        TIMEOUT,
    )
    .await
    .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("unknown effort \"extreme\"; claude takes: low, medium, high, xhigh, max"),
        "{refused}"
    );
    assert_eq!(fixture.h.store().all_sessions().unwrap().len(), 1);

    let mut restore = async |model: HostedModel| {
        let _: StopReply = call(
            &fixture.h,
            &Request::Stop {
                session: Default::default(),
                senator: fixture.seat.senator.clone().into(),
                cleanup_worktree: false,
                force: true,
            },
        )
        .await;
        let mut restored: SpawnReply = call(
            &fixture.h,
            &Request::Restore {
                session: Default::default(),
                senator: path("seat-fixture").into(),
                model,
            },
        )
        .await;
        let fitted = (
            restored.resolved_effort.take(),
            std::mem::take(&mut restored.warnings),
        );
        assert_eq!(restored, fixture.seat);
        fixture.terminal = call(&fixture.h, &HostedClaude::attach_request()).await;
        let args = hosted_fixture_argv(&fixture.terminal, &fixture.project, TIMEOUT).await;
        (args, fitted)
    };
    // Restored as it was: the record brings back the same model and effort.
    let (args, fitted) = restore(HostedModel::default()).await;
    assert!(args.contains(&"--model=opus".to_owned()), "{args:?}");
    assert!(args.contains(&"--effort=high".to_owned()), "{args:?}");
    assert_eq!(fitted, (None, vec![]));
    // What a restore changes is used, and becomes the record.
    let (args, _) = restore(choice(None, Some("low"))).await;
    assert!(args.contains(&"--model=opus".to_owned()), "{args:?}");
    assert!(args.contains(&"--effort=low".to_owned()), "{args:?}");
    let (args, _) = restore(HostedModel::default()).await;
    assert!(args.contains(&"--effort=low".to_owned()), "{args:?}");
    assert!(!args.contains(&"--effort=high".to_owned()), "{args:?}");
    assert_eq!(listed(&fixture.h).await, "opus/low");
    // An effort Claude lacks runs at the nearest it has, and a speed
    // (Codex's alone) is dropped: the session starts, and says so.
    let (args, (effort, warnings)) = restore(HostedModel::new(
        None,
        Some("minimal".into()),
        Some("fast".into()),
    ))
    .await;
    assert!(args.contains(&"--effort=low".to_owned()), "{args:?}");
    assert!(!args.iter().any(|arg| arg.contains("fast")), "{args:?}");
    assert_eq!(effort.as_deref(), Some("low"));
    assert_eq!(
        warnings,
        [
            "claude has no effort \"minimal\"; using \"low\" (offers: low, medium, high, xhigh, max)",
            "claude takes no speed; dropped \"fast\" (only codex has speeds)",
        ]
    );
    // What ran is the record: nothing left to fit next time.
    assert_eq!(listed(&fixture.h).await, "opus/low");
    let (_, fitted) = restore(HostedModel::default()).await;
    assert_eq!(fitted, (None, vec![]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_senator_group_names_a_session_and_sets_its_duty() {
    let fixture = HostedClaude::launch(false).await;
    let h = &fixture.h;
    let id = fixture.seat.session_id.clone();

    let (ok, out) = senate(h, &["senator", "alias", "renamed", "--session", &id]).await;
    assert!(ok, "{out}");
    assert!(
        out.contains("renamed ->") && out.contains("(refund-v2)"),
        "{out}"
    );
    let (ok, out) = senate(h, &["senator", "list"]).await;
    assert!(ok && out.contains("refund-v2  renamed"), "{out}");

    let (ok, out) = senate(
        h,
        &[
            "senator",
            "duty",
            "reviews the server crate",
            "--session",
            &id,
        ],
    )
    .await;
    assert!(ok && out.contains("Set the duty on refund-v2"), "{out}");
    let (ok, out) = senate(h, &["senator", "duty", "", "--session", &id]).await;
    assert!(ok && out.contains("Cleared the duty on refund-v2"), "{out}");

    // Re-aliasing the session uses the canonical `senate senator alias` command.
    let (ok, out) = senate(h, &["senator", "alias", "again", "--session", &id]).await;
    assert!(ok, "{out}");
    assert!(out.contains("again ->"), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_cli_protects_an_attending_viewer_and_releases_the_slot() {
    use senate_bridge::SessionState;
    use senate_bridge::ipc::StopReply;
    use senate_core::Kind;

    let mut fixture = HostedClaude::launch_with_limit(false, 1).await;
    let h = &fixture.h;
    let spare = Request::Spawn {
        remote_caller: None,
        attempt_id: None,
        session: Default::default(),
        runtime: Some(HostedRuntime::Claude),
        profile: None,
        committee: committee(),
        alias: None,
        duty: None,
        cwd: fixture.project.clone().into(),
        chair: false,
        secretary: false,
        prompt: None,
        model: Default::default(),
        machine: None,
    };
    fixture.reject(&spare, "hosted session limit (1)").await;
    let mut viewer = senate_bridge::host::open_fixture_viewer(&fixture.terminal, true)
        .await
        .unwrap();
    begin_viewer(&mut viewer).await;
    viewer.write_all(b"\x02\x00\x01x").await.unwrap();
    eventually("the host to observe viewer input", TIMEOUT, || {
        let fact: serde_json::Value = serde_json::from_slice(
            &std::fs::read(fixture.terminal.with_file_name("viewer.json")).ok()?,
        )
        .ok()?;
        (fact["input_at"].as_u64()? > 0).then_some(())
    })
    .await;
    let cli = |force| {
        let mut cmd = tokio::process::Command::new(BIN);
        testenv::isolate_async(&mut cmd, h.dir.path());
        cmd.env("SENATE_HOME", h.paths.home())
            .args(["session", "stop", "seat-fixture"]);
        if force {
            cmd.arg("--force");
        }
        cmd
    };
    let refused = cli(false).output().await.unwrap();
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("someone typed into it"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(fixture.terminal.exists());
    let mut host_errors = std::fs::File::open(fixture.terminal.with_file_name("errors")).unwrap();
    let stopped = cli(true).output().await.unwrap();
    let mut host_details = String::new();
    std::io::Read::read_to_string(&mut host_errors, &mut host_details).unwrap();
    assert!(
        stopped.status.success(),
        "{}\n{host_details}",
        String::from_utf8_lossy(&stopped.stderr),
    );
    assert_eq!(
        String::from_utf8_lossy(&stopped.stdout).trim(),
        "stopped refund-v2::seat-fixture"
    );
    assert!(!fixture.terminal.parent().unwrap().exists());
    assert_eq!(
        h.store()
            .session(&fixture.seat.session_id)
            .unwrap()
            .unwrap()
            .state,
        SessionState::Ended
    );
    // Its seat is away from now on: the bridge tells the server it left,
    // instead of letting the presence threshold run out.
    eventually(
        "the bridge to tell the server the seat left",
        TIMEOUT,
        || {
            h.server
                .heartbeats_of(committee().as_str(), fixture.seat.senator.as_str())
                .into_iter()
                .find(|beat| beat.left && beat.sessions == 0)
        },
    )
    .await;
    let notes = h.server.events(committee().as_str());
    let note = notes
        .iter()
        .find(|event| event.body.contains("stopped the hosted terminal"))
        .unwrap();
    assert_eq!(note.kind, Kind::Note);
    assert_eq!(note.from, common::person("alice"));
    assert!(note.body.contains(fixture.seat.senator.as_str()));
    assert!(note.body.contains("This was a forced stop."));

    std::fs::write(h.dir.path().join("empty-restore-fixture"), "").unwrap();
    let restored: SpawnReply = call(
        h,
        &Request::Restore {
            session: Default::default(),
            senator: path("seat-fixture").into(),
            model: Default::default(),
        },
    )
    .await;
    assert_eq!(restored, fixture.seat);
    fixture.terminal = call(&fixture.h, &HostedClaude::attach_request()).await;
    let args = hosted_fixture_argv(&fixture.terminal, &fixture.project, TIMEOUT).await;
    assert_eq!(args[0], format!("--session-id={}", restored.session_id));
    // An attachment that has sent no human input does not prevent stop.
    let mut passive = senate_bridge::host::open_fixture_viewer(&fixture.terminal, true)
        .await
        .unwrap();
    begin_viewer(&mut passive).await;
    fixture
        .h
        .server
        .state
        .inner
        .lock()
        .unwrap()
        .transient_append_delay = Some(Duration::ZERO);
    let stopped: StopReply = call(
        &fixture.h,
        &Request::Stop {
            session: Default::default(),
            senator: restored.senator.into(),
            cleanup_worktree: false,
            force: false,
        },
    )
    .await;
    assert_eq!(stopped.session_id, restored.session_id);
    assert!(stopped.audit_pending);
    assert!(!fixture.terminal.exists());
    fixture
        .h
        .server
        .state
        .inner
        .lock()
        .unwrap()
        .transient_append_delay = None;
    eventually(
        "the queued stop note to reach the committee log",
        TIMEOUT,
        || {
            (fixture
                .h
                .server
                .events(committee().as_str())
                .iter()
                .filter(|event| event.body.contains("stopped the hosted terminal"))
                .count()
                == 2)
                .then_some(())
        },
    )
    .await;
    fixture.h.stop().await;
}

/// A chair removes a finished senator's worktree, then restores it for a
/// follow-up: the refusal says what happened and what to do, not only
/// that a path cannot be opened.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restoring_into_a_removed_directory_is_refused_with_the_way_on() {
    use senate_bridge::ipc::StopReply;

    let mut fixture = HostedClaude::launch(false).await;
    let _: StopReply = call(
        &fixture.h,
        &Request::Stop {
            session: Default::default(),
            senator: fixture.seat.senator.clone().into(),
            cleanup_worktree: false,
            force: false,
        },
    )
    .await;
    // The session records the directory by its real path.
    let project = fixture
        .project
        .canonicalize()
        .unwrap()
        .display()
        .to_string();
    std::fs::remove_dir_all(&fixture.project).unwrap();
    let error = ipc::request::<SpawnReply>(
        &fixture.h.socket(),
        &Request::Restore {
            session: Default::default(),
            senator: fixture.seat.senator.clone().into(),
            model: Default::default(),
        },
        TIMEOUT,
        TIMEOUT,
    )
    .await
    .unwrap_err();
    let ipc::ClientError::Remote(error) = error else {
        panic!("expected a daemon error, got {error}");
    };
    assert!(
        error
            .message
            .contains(&format!("project directory {project} no longer exists")),
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .contains(&format!("`git worktree add {project} ")),
        "{}",
        error.message
    );
    fixture.h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unconfirmed_forced_stop_audits_the_ended_host() {
    use senate_bridge::ipc::StopReply;

    let mut fixture = HostedClaude::launch(false).await;
    let h = &fixture.h;
    let db = rusqlite::Connection::open(h.paths.state_db()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse_end BEFORE UPDATE OF state ON sessions
         WHEN NEW.state = 'ended'
         BEGIN SELECT RAISE(ABORT, 'injected session-end refusal'); END;",
    )
    .unwrap();
    let refused = ipc::request::<StopReply>(
        &h.socket(),
        &Request::Stop {
            session: Default::default(),
            senator: path("seat-fixture").into(),
            cleanup_worktree: false,
            force: true,
        },
        TIMEOUT,
        common::WAIT,
    )
    .await
    .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("did not acknowledge its session end"),
        "{refused}"
    );
    assert!(!fixture.terminal.parent().unwrap().exists());
    let note = eventually("the unconfirmed stop audit", TIMEOUT, || {
        h.server
            .events(committee().as_str())
            .into_iter()
            .find(|event| {
                event
                    .body
                    .contains("The host ended with the stop result unconfirmed")
            })
    })
    .await;
    assert_eq!(note.from, common::person("alice"));
    assert!(note.body.contains("requested a forced stop"));
    assert!(note.body.contains(fixture.seat.senator.as_str()));
    fixture.h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_host_retains_an_accepted_stop_audit_without_its_daemon() {
    use senate_core::{Kind, NewEvent};

    let mut fixture = HostedClaude::launch(false).await;
    let note = NewEvent::new(
        committee(),
        Kind::Note,
        common::person("alice"),
        "host ended after an unconfirmed stop",
    );
    // Deliver a prepared control request with the daemon offline. The host
    // must keep the audit before ending on its own.
    fixture.h.stop().await;
    let mut control = tokio::net::UnixStream::connect(fixture.terminal.with_file_name("ctl"))
        .await
        .unwrap();
    let mut request =
        serde_json::to_vec(&serde_json::json!({"force":false, "unconfirmed_audit":note})).unwrap();
    request.push(b'\n');
    control.write_all(&request).await.unwrap();
    assert_eq!(control.read_u8().await.unwrap(), 1);
    drop(control);
    eventually("the detached host to exit", TIMEOUT, || {
        (!fixture.terminal.parent().unwrap().exists()).then_some(())
    })
    .await;
    start(&mut fixture.h).await;
    let posted = eventually(
        "the restarted bridge to recover the stop audit",
        TIMEOUT,
        || {
            fixture
                .h
                .server
                .events(committee().as_str())
                .into_iter()
                .find(|event| event.id == note.id)
        },
    )
    .await;
    assert_eq!(posted.body, note.body);
    fixture.h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_hook_changes_native_context_without_moving_the_seat_or_its_mail() {
    use senate_bridge::SessionState;
    use senate_bridge::ipc::{HookEvent, HookReply, SessionsReply, StatusReply};
    use senate_bridge::state::ItemStatus;
    use senate_core::{Address, Kind, NewEvent};

    let mut fixture = HostedClaude::launch(true).await;
    let pid = fixture.pid();
    let h = &fixture.h;
    let spawned = &fixture.seat;
    let primary = &spawned.senator;

    // The nested process runs the actual hook CLI under the fixture's TUI.
    let mut viewer = senate_bridge::host::open_fixture_viewer(&fixture.terminal, true)
        .await
        .unwrap();
    begin_viewer(&mut viewer).await;
    viewer.write_all(b"\x02\x00\x07nested\n").await.unwrap();
    let status = eventually("the nested Claude CLI to finish", TIMEOUT, || {
        std::fs::read_to_string(h.dir.path().join("nested-hook-status")).ok()
    })
    .await;
    let output = std::fs::read_to_string(h.dir.path().join("nested-hook.log")).unwrap();
    assert_eq!(status.trim(), "0", "nested Claude CLI output: {output:?}");
    // A Claude started inside the hosted TUI is a session of its own, and
    // not one Senate hosts: its hook prints nothing and leaves no record.
    assert_eq!(output, "");
    assert!(h.store().session("fixture-nested").unwrap().is_none());
    // Exit zero with no output is also the CLI's fail-open result.
    // Independently observe that the daemon heard the hook: the session
    // can ask to join, and is then its own senator under its own Claude.
    let joined: ipc::JoinReply = call(
        h,
        &Request::Join {
            session: ipc::SessionSelector {
                session_id: Some("fixture-nested".into()),
                claude_pid: None,
            },
            committee: committee(),
        },
    )
    .await;
    drop(viewer);
    assert_eq!(joined.agent, path("claude-fixture-nested"));
    let nested = h.store().session("fixture-nested").unwrap().unwrap();
    assert!(
        nested
            .claude_pid
            .is_some_and(|nested_pid| nested_pid != pid)
    );
    assert_eq!(
        call::<PathBuf>(h, &HostedClaude::attach_request()).await,
        fixture.terminal
    );

    let current_hook = fixture.hook(
        &spawned.session_id,
        HookEvent::UserPromptSubmit,
        None,
        Some(pid),
        &[pid],
    );
    let ambiguous = fixture.hook(
        "unattributed",
        HookEvent::UserPromptSubmit,
        None,
        None,
        &[pid],
    );
    fixture.reject(&ambiguous, "could not attribute").await;
    assert!(h.store().session("unattributed").unwrap().is_none());
    let status: StatusReply = call(h, &Request::Status).await;
    assert_eq!(
        status.hosted[&spawned.session_id].as_deref(),
        Some("unattributed")
    );
    let _: HookReply = call(h, &current_hook).await;
    let status: StatusReply = call(h, &Request::Status).await;
    assert_eq!(status.hosted[&spawned.session_id], None);

    let committee = committee();
    h.server.append(
        NewEvent::new(
            committee.clone(),
            Kind::Note,
            Address::Committee,
            "chair set",
        )
        .with_meta(
            senate_core::meta::CHAIR,
            senate_core::chair::ChairPayload {
                senator: primary.clone(),
            }
            .value(),
        ),
    );
    let question = h.server.append(
        NewEvent::new(
            committee.clone(),
            Kind::Question,
            Address::senior(&h.config.person),
            "queued before the native context changed",
        )
        .to(Address::senator(primary)),
    );
    eventually("question held for the original hook", TIMEOUT, || {
        h.store()
            .item(primary, &committee, question.seq)
            .unwrap()
            .filter(|item| item.status == ItemStatus::Queued)
    })
    .await;

    // The daemon missed SessionStart. The first user prompt must still
    // recover the seat and see the question already held for its old ID.
    let cleared = fixture.hook(
        "cleared",
        HookEvent::UserPromptSubmit,
        None,
        Some(pid),
        &[pid],
    );
    let clear: HookReply = call(h, &cleared).await;
    assert_eq!(clear.session.agent, *primary);
    assert_eq!(
        h.store()
            .session(&spawned.session_id)
            .unwrap()
            .unwrap()
            .state,
        SessionState::Ended
    );
    assert_eq!(
        call::<PathBuf>(h, &HostedClaude::attach_request()).await,
        fixture.terminal
    );
    assert!(
        clear
            .context
            .as_deref()
            .is_some_and(|text| text.contains(&question.body))
    );

    let notice = eventually("context change notice", TIMEOUT, || {
        h.server
            .events(committee.as_str())
            .into_iter()
            .find(|event| {
                event.body.contains("changed session context")
                    && event.body.contains(&spawned.session_id)
                    && event.body.contains("cleared")
            })
    })
    .await;
    assert_eq!(notice.to, vec![Address::Speaker]);
    assert!(notice.body.contains(primary.as_str()));
    assert!(
        notice
            .body
            .contains("committee chair's session context changed")
    );

    let appoint = |id: &str| Request::SetSecretarySession {
        target_session: Some(id.into()),
        senator: None,
        principal: None,
        appointed: true,
    };
    let team: senate_core::api::Secretaries = call(h, &appoint("cleared")).await;
    assert_eq!(team[&path(h.config.person.as_str())], vec![primary.clone()]);
    fixture
        .reject(&appoint(&spawned.session_id), "name the full ID")
        .await;
    let from_old_terminal = fixture.hook(
        &spawned.session_id,
        HookEvent::SessionStart,
        Some("startup"),
        None,
        &[],
    );
    fixture.reject(&from_old_terminal, "was retired").await;
    fixture
        .reject(&current_hook, "requires a verified resume")
        .await;
    let status: StatusReply = call(h, &Request::Status).await;
    assert_eq!(
        status.hosted["cleared"].as_deref(),
        Some(spawned.session_id.as_str())
    );

    let back = fixture.hook(
        &spawned.session_id,
        HookEvent::SessionStart,
        Some("resume"),
        Some(pid),
        &[pid],
    );
    let back: HookReply = call(h, &back).await;
    assert_eq!(back.session.agent, *primary);
    let status: StatusReply = call(h, &Request::Status).await;
    assert_eq!(status.hosted[&spawned.session_id], None);
    assert_eq!(
        h.store().session("cleared").unwrap().unwrap().state,
        SessionState::Ended
    );
    // Stale inbox state does not change who owns the host.
    h.store()
        .set_session_state(&spawned.session_id, SessionState::Stale)
        .unwrap();
    let resumed = fixture.hook(
        CLAUDE_ID,
        HookEvent::SessionStart,
        Some("resume"),
        Some(pid),
        &[pid],
    );
    let resumed: HookReply = call(h, &resumed).await;
    assert_eq!(resumed.session.agent, *primary);
    assert_eq!(
        h.store()
            .session(&spawned.session_id)
            .unwrap()
            .unwrap()
            .state,
        SessionState::Ended
    );

    fixture.end_terminal().await;
    wait_for_session_end(h, CLAUDE_ID).await;

    let sessions: SessionsReply = call(h, &Request::Sessions).await;
    assert_eq!(
        sessions
            .rows
            .iter()
            .find(|r| r.primary == *primary)
            .map(|r| r.session_id.as_str()),
        Some(CLAUDE_ID)
    );
    assert_eq!(
        h.store().session(CLAUDE_ID).unwrap().unwrap().agent,
        *primary
    );

    // Make a retired row newer than the current one to exercise the
    // companion's real choice of --resume argument.
    h.store().touch_session("cleared").unwrap();
    h.server.append(
        NewEvent::new(
            committee,
            Kind::Question,
            Address::senior(&h.config.person),
            "which conversation is the latest one for this seat?",
        )
        .to(Address::senator(primary)),
    );
    let args = eventually("companion command", TIMEOUT, || {
        std::fs::read_to_string(h.dir.path().join("companion-args")).ok()
    })
    .await;
    assert_eq!(
        args.lines().take(4).collect::<Vec<_>>(),
        ["-p", "--resume", CLAUDE_ID, "--fork-session"]
    );
    std::fs::write(fixture.project.join(format!("{CLAUDE_ID}.jsonl")), "{}\n").unwrap();

    let restored: SpawnReply = call(
        h,
        &Request::Restore {
            session: Default::default(),
            senator: path("seat-fixture").into(),
            model: Default::default(),
        },
    )
    .await;
    assert_eq!(restored.senator, *primary);
    assert_eq!(restored.session_id, CLAUDE_ID);
    fixture.terminal = call(&fixture.h, &HostedClaude::attach_request()).await;
    let args = hosted_fixture_argv(&fixture.terminal, &fixture.project, TIMEOUT).await;
    assert_eq!(args[0], format!("--resume={CLAUDE_ID}"));
    fixture.end_terminal().await;
    fixture.h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_refuses_known_native_ids_without_refreshing_the_other_session() {
    use senate_bridge::SessionState;
    use senate_bridge::ipc::{HookEvent, StatusReply};

    let mut fixture = HostedClaude::launch(false).await;
    let h = &fixture.h;
    let pid = fixture.pid();
    for (target, state) in [
        ("ended-ordinary", SessionState::Ended),
        ("stale-ordinary", SessionState::Stale),
    ] {
        let independent = std::process::id();
        let existing = fixture.hook(
            target,
            HookEvent::SessionStart,
            Some("startup"),
            Some(independent),
            &[independent, pid],
        );
        let existing = fixture.ordinary(&existing, target).await;
        assert_ne!(existing, fixture.seat.senator);
        h.store().set_session_state(target, state).unwrap();
        let before = h.store().session(target).unwrap().unwrap();

        for (event, source) in [
            (HookEvent::SessionStart, Some("resume")),
            (HookEvent::UserPromptSubmit, None),
        ] {
            let foreign = fixture.hook(target, event, source, Some(pid), &[pid]);
            fixture
                .reject(&foreign, "target native ID belongs to another senator")
                .await;
            assert_eq!(h.store().session(target).unwrap().unwrap(), before);
            let status: StatusReply = call(h, &Request::Status).await;
            assert_eq!(
                status.hosted[&fixture.seat.session_id].as_deref(),
                Some(target)
            );
        }
        assert_eq!(
            call::<PathBuf>(h, &HostedClaude::attach_request()).await,
            fixture.terminal
        );
    }
    fixture.end_terminal().await;
    fixture.h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_notice_expires_and_a_non_chair_switch_stays_in_the_committee() {
    use senate_bridge::ipc::{HookEvent, HookReply};
    use senate_core::{Address, Kind, NewEvent};

    let mut fixture = HostedClaude::launch(false).await;
    let h = &fixture.h;
    let pid = fixture.pid();
    let committee = committee();
    let chair = h.server.append(
        NewEvent::new(
            committee.clone(),
            Kind::Note,
            Address::Committee,
            "chair set",
        )
        .with_meta(
            senate_core::meta::CHAIR,
            senate_core::chair::ChairPayload {
                senator: path("another-chair"),
            }
            .value(),
        ),
    );
    eventually("the hosted seat to observe the new chair", TIMEOUT, || {
        (h.store()
            .delivered_cursor(&fixture.seat.senator, &committee)
            .unwrap()
            >= chair.seq)
            .then_some(())
    })
    .await;
    // Model a persisted, permanently refused head of the durable outbox.
    let mut blocked = NewEvent::new(
        committee.clone(),
        Kind::Note,
        Address::senior(&h.config.person),
        "refused fixture note",
    );
    blocked.id = "00000000000000000000000000".parse().unwrap();
    h.server
        .state
        .inner
        .lock()
        .unwrap()
        .reject_append_containing = Some(blocked.body.clone());
    let conn = rusqlite::Connection::open(h.paths.state_db()).unwrap();
    conn.execute(
        "INSERT INTO hosted_switch_notices (id, event) VALUES (?1, ?2)",
        [
            blocked.id.to_string(),
            serde_json::to_string(&blocked).unwrap(),
        ],
    )
    .unwrap();

    let next = fixture.hook(
        "announced",
        HookEvent::SessionStart,
        Some("clear"),
        Some(pid),
        &[pid],
    );
    let _: HookReply = call(h, &next).await;
    let published = eventually("later context notice to reach the server", TIMEOUT, || {
        h.server
            .events(committee.as_str())
            .into_iter()
            .find(|event| {
                event.body.contains("changed session context") && event.body.contains("announced")
            })
    })
    .await;
    assert!(published.to.is_empty());
    assert!(
        !published
            .body
            .contains("committee chair's session context changed")
    );
    eventually("refused notice to exhaust its attempts", TIMEOUT, || {
        let count: u32 = conn
            .query_row(
                "SELECT count(*) FROM hosted_switch_notices WHERE id = ?1",
                [blocked.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        (count == 0).then_some(())
    })
    .await;

    fixture.end_terminal().await;
    fixture.h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_context_notice_survives_server_errors_and_timeouts() {
    use senate_bridge::ipc::{HookEvent, HookReply};
    use senate_core::{Address, Kind, NewEvent};

    let mut fixture = HostedClaude::launch(false).await;
    let h = &fixture.h;
    let committee = committee();
    let primary = &fixture.seat.senator;
    let chair = h.server.append(
        NewEvent::new(
            committee.clone(),
            Kind::Note,
            Address::Committee,
            "chair set",
        )
        .with_meta(
            senate_core::meta::CHAIR,
            senate_core::chair::ChairPayload {
                senator: primary.clone(),
            }
            .value(),
        ),
    );
    eventually(
        "the hosted seat to observe its chair appointment",
        TIMEOUT,
        || (h.store().delivered_cursor(primary, &committee).unwrap() >= chair.seq).then_some(()),
    )
    .await;
    let pid = fixture.pid();
    let conn = rusqlite::Connection::open(h.paths.state_db()).unwrap();
    let stored = || {
        conn.query_row(
            "SELECT id, failures FROM hosted_switch_notices",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?)),
        )
        .unwrap()
    };
    for delay in [Duration::ZERO, Duration::from_secs(2)] {
        let baseline = {
            let mut server = h.server.state.inner.lock().unwrap();
            server.transient_append_delay = Some(delay);
            server.transient_append_attempts
        };
        if delay.is_zero() {
            let switch = fixture.hook(
                "outage-context",
                HookEvent::SessionStart,
                Some("clear"),
                Some(pid),
                &[pid],
            );
            let _: HookReply = call(h, &switch).await;
        }
        // Once a fourth attempt starts, three have failed or timed out.
        eventually(
            "four append attempts during the outage",
            common::WAIT,
            || {
                (h.server
                    .state
                    .inner
                    .lock()
                    .unwrap()
                    .transient_append_attempts
                    >= baseline + 4)
                    .then_some(())
            },
        )
        .await;
        assert_eq!(stored().1, 0);
    }
    let (id, _) = stored();
    h.server.state.inner.lock().unwrap().transient_append_delay = None;
    let notice = eventually(
        "the original notice after server recovery",
        common::WAIT,
        || {
            h.server
                .events(committee.as_str())
                .into_iter()
                .find(|event| event.id.to_string() == id)
        },
    )
    .await;
    assert_eq!(notice.to, vec![Address::Speaker]);
    assert!(notice.body.contains("outage-context"));
    fixture.end_terminal().await;
    fixture.h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pruning_keeps_an_expired_stale_seat_until_its_host_exits() {
    use senate_bridge::SessionState;
    use senate_bridge::ipc::{HookEvent, HookReply};

    let mut fixture = HostedClaude::launch(false).await;
    let h = &fixture.h;
    let pid = fixture.pid();
    let native = "aged-context";
    let hook = fixture.hook(
        native,
        HookEvent::SessionStart,
        Some("clear"),
        Some(pid),
        &[pid],
    );
    let changed: HookReply = call(h, &hook).await;
    assert_eq!(changed.session.agent, fixture.seat.senator);
    h.store()
        .set_session_state(native, SessionState::Stale)
        .unwrap();
    let conn = rusqlite::Connection::open(h.paths.state_db()).unwrap();
    conn.execute(
        "UPDATE sessions SET last_seen = 0 WHERE session_id = ?1",
        [native],
    )
    .unwrap();

    let retention = Duration::from_secs(7 * 24 * 3600);
    h.store().prune(retention, &h.paths).unwrap();
    assert_eq!(
        h.store()
            .delete_sessions(&[native.into()], &h.paths)
            .unwrap(),
        0
    );
    assert_eq!(
        h.store().session(native).unwrap().unwrap().state,
        SessionState::Stale
    );
    assert_eq!(
        call::<PathBuf>(h, &HostedClaude::attach_request()).await,
        fixture.terminal
    );

    fixture.end_terminal().await;
    h.store().prune(retention, &h.paths).unwrap();
    assert!(h.store().session(native).unwrap().is_none());
    let identity_rows: u32 = conn
        .query_row(
            "SELECT count(*) FROM hosted_native_seats WHERE session_id = ?1",
            [native],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(identity_rows, 0);
    fixture.h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unbound_claude_tui_holds_committee_mail_and_secretary_reminders() {
    use senate_bridge::ipc::{HookEvent, HookReply, StatusReply};
    use senate_bridge::state::ItemStatus;
    use senate_core::secretary_work::SecretaryReminder;
    use senate_core::{Address, EventId, Kind, NewEvent};

    let mut fixture = HostedClaude::launch(false).await;
    let h = &fixture.h;
    let pid = fixture.pid();
    let inbox = common::FakeInbox::bind(h.dir.path().join("fixture-inbox.sock"));
    let native = &fixture.seat.session_id;
    let primary = &fixture.seat.senator;
    let mut hook = fixture.hook(native, HookEvent::UserPromptSubmit, None, Some(pid), &[pid]);
    let Request::SessionHook(report) = &mut hook else {
        unreachable!()
    };
    report.socket = Some(inbox.path.clone());
    let _: HookReply = call(h, &hook).await;
    let independent = std::process::id();
    let occupied = fixture.hook(
        "unbound-context",
        HookEvent::SessionStart,
        Some("startup"),
        Some(independent),
        &[independent, pid],
    );
    fixture.ordinary(&occupied, "unbound-context").await;
    let refused = fixture.hook(
        "unbound-context",
        HookEvent::SessionStart,
        Some("resume"),
        Some(pid),
        &[pid],
    );
    fixture
        .reject(&refused, "target native ID belongs to another senator")
        .await;
    let uncertain = fixture.hook(
        "uncertain-context",
        HookEvent::UserPromptSubmit,
        None,
        None,
        &[pid],
    );
    fixture.reject(&uncertain, "could not attribute").await;
    let status: StatusReply = call(h, &Request::Status).await;
    assert_eq!(status.hosted[native].as_deref(), Some("uncertain-context"));
    assert_eq!(status.hosted_unbound[native], "unbound-context");

    let committee = committee();
    let note = h.server.append(
        NewEvent::new(
            committee.clone(),
            Kind::Note,
            Address::senior(&h.config.person),
            "held committee note",
        )
        .to(Address::senator(primary)),
    );
    let reminder = SecretaryReminder {
        principal: path("alice"),
        item: EventId::new(),
        id: EventId::new(),
        to: primary.clone(),
    };
    let baseline = {
        let mut server = h.server.state.inner.lock().unwrap();
        server.secretary_reminders.push(reminder.clone());
        server.secretary_reminder_polls
    };
    eventually("the committee message to wait for a hook", TIMEOUT, || {
        h.store()
            .item(primary, &committee, note.seq)
            .unwrap()
            .filter(|row| row.status == ItemStatus::Queued)
    })
    .await;
    // Once the next poll starts, the delivery attempt for the previous poll has completed.
    eventually(
        "the secretary reminder worker to check the held session",
        common::WAIT,
        || {
            (h.server
                .state
                .inner
                .lock()
                .unwrap()
                .secretary_reminder_polls
                >= baseline + 2)
                .then_some(())
        },
    )
    .await;
    assert!(inbox.connections().is_empty());
    assert_eq!(
        h.server.state.inner.lock().unwrap().secretary_reminders,
        vec![reminder.clone()]
    );

    let recovered: HookReply = call(h, &hook).await;
    let status: StatusReply = call(h, &Request::Status).await;
    assert!(status.hosted_unbound.is_empty());
    let context = recovered.context.unwrap();
    assert!(context.contains(&note.body));
    eventually(
        "the verified session to receive its pending reminder",
        TIMEOUT,
        || {
            inbox
                .messages()
                .into_iter()
                .find(|text| text.contains(&reminder.item.to_string()))
        },
    )
    .await;
    fixture.end_terminal().await;
    fixture.h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diagnostic_only_reports_do_not_stop_pushes_to_an_idle_host() {
    use senate_bridge::ipc::{HookEvent, HookReply, StatusReply};
    use senate_core::{Address, Kind, NewEvent};

    let mut fixture = HostedClaude::launch(false).await;
    let h = &fixture.h;
    let pid = fixture.pid();
    let inbox = common::FakeInbox::bind(h.dir.path().join("current-inbox.sock"));
    let prior = &fixture.seat.session_id;
    let current = "current-context";
    let stale = fixture.hook(prior, HookEvent::UserPromptSubmit, None, Some(pid), &[pid]);
    let mut cleared = fixture.hook(
        current,
        HookEvent::SessionStart,
        Some("clear"),
        Some(pid),
        &[pid],
    );
    let Request::SessionHook(report) = &mut cleared else {
        unreachable!()
    };
    report.socket = Some(inbox.path.clone());
    let _: HookReply = call(h, &cleared).await;

    let ambiguous = fixture.hook(
        "uncertain-resume",
        HookEvent::SessionStart,
        Some("resume"),
        None,
        &[pid],
    );
    for (hook, native, reason) in [
        (stale, prior.as_str(), "requires a verified resume"),
        (ambiguous, "uncertain-resume", "could not attribute"),
    ] {
        fixture.reject(&hook, reason).await;
        let status: StatusReply = call(h, &Request::Status).await;
        assert_eq!(status.hosted[current].as_deref(), Some(native));
        assert!(status.hosted_unbound.is_empty());
        let body = format!("idle inbox delivery after refused hook for {native}");
        h.server.append(
            NewEvent::new(
                committee(),
                Kind::Note,
                Address::senior(&h.config.person),
                &body,
            )
            .to(Address::senator(&fixture.seat.senator)),
        );
        eventually(
            "the idle inbox to receive a note without another hook",
            TIMEOUT,
            || {
                inbox
                    .messages()
                    .into_iter()
                    .find(|text| text.contains(&body))
            },
        )
        .await;
    }
    let view = senate_bridge::status::collect(&h.paths).await.unwrap();
    let status = senate_bridge::status::render(&view, chrono::Utc::now());
    assert!(status.contains("refused a hook reporting native session uncertain-resume"));
    assert!(!status.contains("Messages wait for the original session"));
    fixture.end_terminal().await;
    fixture.h.stop().await;
}

/// Every process whose command line names `root`: a host started there (its
/// cwd and program are under it) or the TUI it runs.
fn processes_under(root: &std::path::Path) -> Vec<String> {
    // `/tmp` is a link to `/private/tmp` on macOS: match either spelling.
    let names: Vec<String> = [root.to_path_buf(), root.canonicalize().unwrap_or_default()]
        .iter()
        .map(|p| p.display().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    let out = std::process::Command::new("ps")
        .args(["-axww", "-o", "pid=,command="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| names.iter().any(|n| line.contains(n.as_str())))
        .map(str::to_owned)
        .collect()
}

/// A harness in a temporary home with one hosted session running (its
/// host and TUI), and that home.
async fn one_hosted_session() -> (Harness, PathBuf) {
    let mut h = Harness::new().await;
    h.config.hosted_session_limit = Some(1);
    h.dir = tempfile::tempdir_in("/tmp").unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    h.paths.ensure_home().unwrap();
    let project = h.workdir("leak", None);
    let fixture = h.dir.path().join("fixture-claude");
    std::fs::write(
        &fixture,
        format!("#!/bin/sh\n{RECORD_HOSTED_ARGV}\nwhile IFS= read -r line; do :; done\n"),
    )
    .unwrap();
    std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        h.paths.config(),
        format!(
            "[companion]\nclaude_bin = {:?}\n",
            fixture.to_str().unwrap()
        ),
    )
    .unwrap();
    h.config.committees.push(committee());
    start(&mut h).await;
    let _: SpawnReply = call(
        &h,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Claude),
            profile: None,
            committee: committee(),
            alias: None,
            duty: None,
            cwd: project.into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
            machine: None,
        },
    )
    .await;
    let root = h.dir.path().to_path_buf();
    assert!(
        processes_under(&root).len() >= 2,
        "a host and its TUI run: {:?}",
        processes_under(&root)
    );
    (h, root)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_drop_uploads_binary_data_to_the_session_and_keeps_it_after_stop() {
    let (h, _) = one_hosted_session().await;
    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    let row = &rows.rows[0];
    let session_id = &row.session_id;
    // Larger than a normal JSON line, and not UTF-8.
    let bytes = vec![0xff; ipc::MAX_LINE + 1];
    let saved = ipc::IpcClient::connect(&h.socket(), TIMEOUT)
        .await
        .unwrap()
        .session_drop(session_id.clone(), "a file.png".into(), &bytes)
        .await
        .unwrap();
    let saved = PathBuf::from(saved);
    // The session's own drops, not its host's: they outlive the host.
    let drops = h.socket().parent().unwrap().join("drops").join(session_id);
    assert!(
        saved.starts_with(&drops) || saved.starts_with(drops.canonicalize().unwrap()),
        "{}",
        saved.display()
    );
    assert_eq!(saved.file_name().unwrap(), "a file.png");
    assert_eq!(std::fs::read(&saved).unwrap(), bytes);
    assert_eq!(
        std::fs::metadata(&saved).unwrap().permissions().mode() & 0o777,
        0o600
    );

    async fn reject(h: &Harness, session_id: &str, name: &str, wire_size: u64, message: &str) {
        // Sending only the header proves that the server refuses without
        // asking for file bytes.
        let result = ipc::request::<()>(
            &h.socket(),
            &Request::SessionDrop {
                session_id: session_id.into(),
                name: name.into(),
                wire_size,
                kind: Default::default(),
                gzip: false,
            },
            TIMEOUT,
            TIMEOUT,
        )
        .await;
        assert!(
            matches!(&result, Err(ipc::ClientError::Remote(error)) if error.message.contains(message)),
            "{result:?}"
        );
    }
    for name in [
        "../escape.png",
        "folder/escape.png",
        "folder\\escape.png",
        ".",
        "/escape.png",
    ] {
        reject(&h, session_id, name, 0, "file name").await;
    }
    reject(
        &h,
        session_id,
        "large.png",
        ipc::MAX_SESSION_DROP_BYTES + 1,
        "100 MiB",
    )
    .await;
    reject(&h, "unknown", "image.png", 0, "no registered session").await;

    let _: ipc::StopReply = call(
        &h,
        &Request::Stop {
            session: Default::default(),
            senator: row.primary.clone().into(),
            cleanup_worktree: false,
            force: false,
        },
    )
    .await;
    // A stopped session keeps its attachments and takes more.
    assert!(saved.exists(), "the session owns the attachment lifetime");
    let again = ipc::IpcClient::connect(&h.socket(), TIMEOUT)
        .await
        .unwrap()
        .session_drop(session_id.clone(), "after.png".into(), b"after")
        .await
        .unwrap();
    assert_eq!(std::fs::read(again).unwrap(), b"after");
}

/// Waits until no process names `root`, failing after `within`.
async fn none_left_under(root: &std::path::Path, within: Duration) {
    let deadline = std::time::Instant::now() + within;
    while !processes_under(root).is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "left behind: {:#?}",
            processes_under(root)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_test_leaves_no_host_or_tui_behind() {
    let (h, root) = one_hosted_session().await;
    // The test ends: the harness, and its temporary home, are dropped.
    drop(h);
    none_left_under(&root, Duration::from_secs(10)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_harness_kills_its_hosts_while_their_home_remains() {
    let (mut h, root) = one_hosted_session().await;
    // Keep the home: only the harness's own guard can end the host here.
    let home = std::mem::replace(&mut h.dir, tempfile::tempdir_in("/tmp").unwrap());
    drop(h);
    none_left_under(&root, Duration::from_secs(3)).await;
    assert!(home.path().exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_whose_directory_is_gone_stops_with_its_tui() {
    let (h, root) = one_hosted_session().await;
    // The harness lives on; the host's home goes, as a deleted test home does.
    std::fs::remove_dir_all(h.paths.home().join("hosts")).unwrap();
    none_left_under(&root, Duration::from_secs(5)).await;
    drop(h);
}

// ---- looking without typing ---------------------------------------------------

/// A hosted session whose TUI paints a line as it starts, answers `paint`
/// with `fixture TUI`, and records every other line it is typed.
async fn watched_session() -> (Harness, String, PathBuf) {
    let (h, typed) = watched_sessions(&["watched"]).await;
    (h, "watched".to_owned(), typed)
}

/// A running daemon whose hosted Claude is the fixture TUI, with room for
/// `limit` hosted sessions: the harness, the project, and the file the
/// fixture records typed lines in.
async fn fixture_daemon(limit: usize) -> (Harness, PathBuf, PathBuf) {
    fixture_daemon_in(limit, std::path::Path::new("/tmp")).await
}

async fn fixture_daemon_in(limit: usize, root: &std::path::Path) -> (Harness, PathBuf, PathBuf) {
    let mut h = Harness::new().await;
    h.config.hosted_session_limit = Some(limit);
    // Fixture TUIs never write a checkpoint: a graceful stop takes the
    // zero-token snapshot at once instead of waiting for one.
    h.config.auto_checkpoint = false;
    h.dir = tempfile::tempdir_in(root).unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    h.paths.ensure_home().unwrap();
    let project = h.workdir("watched", None);
    let typed = project.join(".typed");
    let fixture = h.dir.path().join("fixture-claude");
    // A trapped WINCH can interrupt the shell's read mid-line. A separate
    // reader inherits the terminal but handles no resize signals.
    std::fs::write(
        &fixture,
        format!(
            "#!/bin/sh\n{RECORD_HOSTED_ARGV}\n\
             trap 'printf \"resized to %s\\r\\n\" \"$(stty size)\"' WINCH\n\
             printf '\\033[2J\\033[H\\033[32mpainted before anyone looked\\033[m\\r\\n'\n\
             exec 3<&0\n\
             while IFS= read -r line; do\n\
             \x20 if [ \"$line\" = paint ]; then printf 'fixture TUI\\r\\n'\n\
             \x20 else printf '%s\\n' \"$line\" >> {typed:?}; fi\n\
             done <&3 & reader=$!\n\
             while kill -0 \"$reader\" 2>/dev/null; do wait \"$reader\"; done\n",
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        h.paths.config(),
        format!(
            "[companion]\nclaude_bin = {:?}\n",
            fixture.to_str().unwrap()
        ),
    )
    .unwrap();
    h.config.committees.push(committee());
    start(&mut h).await;
    (h, project, typed)
}

/// One such session for each of `aliases`.
async fn watched_sessions(aliases: &[&str]) -> (Harness, PathBuf) {
    let (h, project, typed) = fixture_daemon(aliases.len()).await;
    spawn_watched(&h, &project, aliases).await;
    // Every fixture has painted, so its WINCH trap is set: a fit from here
    // on is answered with a repaint.
    eventually("every session's watch socket", TIMEOUT, || {
        (watched_hosts(&h).len() == aliases.len()).then_some(())
    })
    .await;
    for dir in watched_hosts(&h) {
        RawWatcher::at(&dir)
            .await
            .until_said("painted before anyone looked")
            .await;
    }
    (h, typed)
}

async fn spawn_watched(h: &Harness, project: &std::path::Path, aliases: &[&str]) {
    for alias in aliases {
        let _: SpawnReply = call(
            h,
            &Request::Spawn {
                remote_caller: None,
                attempt_id: None,
                session: Default::default(),
                runtime: Some(HostedRuntime::Claude),
                profile: None,
                committee: committee(),
                alias: Some(path(alias)),
                duty: None,
                cwd: project.to_path_buf().into(),
                chair: false,
                secretary: false,
                prompt: None,
                model: Default::default(),
                machine: None,
            },
        )
        .await;
    }
}

const DROP_IMAGE: &[u8] = b"\x89PNG\r\n\x1a\n\x00terminal-only data";
const DROP_NAME: &str = "Screenshot 2026-12-16 at 3.26.32 AM.png";

/// Run attach as the in-process daemon's test operator. A CLI child of
/// that daemon would rightly be refused a person-only SessionDrop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "driven through a PTY by local_osc72_screenshot_drop_is_readable_by_the_hosted_session"]
async fn osc72_attach_fixture() {
    let root = PathBuf::from(std::env::var_os(testenv::CONFINE_ENV).unwrap());
    let (h, project, typed) = fixture_daemon_in(1, &root).await;
    let received = project.join(".received");
    // Extract the single quoted path from the bracketed paste without
    // evaluating any input as a shell command.
    std::fs::write(
        h.dir.path().join("fixture-claude"),
        format!(
            r#"#!/bin/sh
{RECORD_HOSTED_ARGV}
while IFS= read -r line; do
    printf '%s\n' "$line" >> {typed:?}
    file=$(printf '%s' "$line" | cut -d"'" -f2)
    cat "$file" > {received:?}
done
"#
        ),
    )
    .unwrap();
    spawn_watched(&h, &project, &["shot"]).await;
    let sessions: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    let drops = h
        .paths
        .home()
        .join("drops")
        .join(&sessions.rows[0].session_id);
    senate_bridge::host::attach(&sessions.rows[0].tty, &h.paths, "shot")
        .await
        .unwrap();
    eventually(
        "the hosted process to read the staged screenshot",
        TIMEOUT,
        || (std::fs::read(&received).ok()?.as_slice() == DROP_IMAGE).then_some(()),
    )
    .await;
    let line = std::fs::read_to_string(typed).unwrap();
    let path = line
        .strip_prefix("\x1b[200~'")
        .unwrap()
        .strip_suffix("'\x1b[201~ \n")
        .unwrap();
    let path = std::fs::canonicalize(path).unwrap();
    assert_eq!(path.file_name().unwrap(), DROP_NAME);
    assert!(path.starts_with(drops.canonicalize().unwrap()));
}

/// Only the simulated terminal has the screenshot bytes. Neither the
/// attach client nor the hosted TUI can open the original URI.
#[tokio::test]
async fn local_osc72_screenshot_drop_is_readable_by_the_hosted_session() {
    use base64::Engine as _;

    let root = testenv::short_tempdir().unwrap();
    let source = root
        .path()
        .join("TemporaryItems/NSIRD_screencaptureui_example")
        .join(DROP_NAME);
    assert!(!source.exists());
    let list = format!(
        "file://{}\r\n",
        source.display().to_string().replace(' ', "%20")
    );
    let encoded = base64::engine::general_purpose::STANDARD.encode(list);
    let png = base64::engine::general_purpose::STANDARD.encode(DROP_IMAGE);
    let (first, last) = png.split_at(8);

    let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
    testenv::isolate_async(&mut cmd, root.path());
    cmd.args([
        "--exact",
        "hosted::osc72_attach_fixture",
        "--ignored",
        "--nocapture",
    ])
    .env("HOME", root.path())
    .env("TMPDIR", root.path())
    .kill_on_drop(true);
    let (pty, pts) = pty_process::open().unwrap();
    pty.resize(pty_process::Size::new(24, 80)).unwrap();
    let mut child = pty_process::Command::from(cmd).spawn(pts).unwrap();
    let (mut output, mut input) = pty.into_split();
    tokio::time::timeout(common::WAIT + TIMEOUT, async {
        wait_terminal_output(&mut output, b"\x1b[c").await;
        input
            .write_all(b"\x1b]72;t=q;\x1b\\\x1b[?62;22c")
            .await
            .unwrap();
        wait_terminal_output(&mut output, b"\x1b]72;t=a;text/uri-list image/png\x1b\\").await;
        input
            .write_all(b"\x1b]72;t=M;text/uri-list\x1b\\")
            .await
            .unwrap();
        wait_terminal_output(&mut output, b"\x1b]72;t=r:x=1\x1b\\").await;
        input
            .write_all(format!("\x1b]72;t=r:x=1;{encoded}\x1b\\").as_bytes())
            .await
            .unwrap();
        wait_terminal_output(&mut output, b"\x1b]72;t=r:x=1:y=1\x1b\\").await;
        input
            .write_all(
                format!("\x1b]72;t=r:x=1:y=1:m=1;{first}\x1b\\\x1b]72;m=0;{last}\x1b\\").as_bytes(),
            )
            .await
            .unwrap();
        wait_terminal_output(&mut output, b"\x1b]72;t=r:o=1\x1b\\").await;
        input.write_all(b"\r\x1d").await.unwrap();
        wait_terminal_output(&mut output, b"\x1b]72;t=A\x1b\\").await;
        let mut log = Vec::new();
        let _ = output.read_to_end(&mut log).await;
        assert!(
            child.wait().await.unwrap().success(),
            "{}",
            String::from_utf8_lossy(&log)
        );
    })
    .await
    .expect("OSC 72 drop and detach");
}

/// A screenshot dragged from its thumbnail lives in a temporary folder the
/// system soon cleans up. A paste (⌘V) of its quoted path reaches the TUI
/// byte for byte: nothing is staged or rewritten. A drop (`SessionDrop`,
/// what the app and an OSC 72 attach send) is staged in the session's own
/// drops, which outlive the original and the session's stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quoted_screenshot_drop_outlives_the_original() {
    let (h, alias, typed) = watched_session().await;
    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    let session_id = rows.rows[0].session_id.clone();
    let ephemeral = h
        .dir
        .path()
        .join("TemporaryItems/NSIRD_screencaptureui_fixture");
    std::fs::create_dir_all(&ephemeral).unwrap();
    let original = ephemeral.join("Screenshot with spaces.png");
    std::fs::write(&original, b"fixture image bytes").unwrap();

    let paste = format!("\x1b[200~\"{}\"\x1b[201~", original.display());
    attach(&h, &alias, format!("{paste}\r\x1d").as_bytes()).await;
    let pasted = eventually("the hosted TUI to receive the paste", TIMEOUT, || {
        std::fs::read_to_string(&typed).ok()
    })
    .await;
    assert_eq!(
        pasted.trim_end_matches('\n'),
        paste,
        "a paste reaches the TUI as it was typed"
    );

    let staged = ipc::IpcClient::connect(&h.socket(), TIMEOUT)
        .await
        .unwrap()
        .session_drop(
            session_id.clone(),
            original.file_name().unwrap().to_str().unwrap().into(),
            &std::fs::read(&original).unwrap(),
        )
        .await
        .unwrap();
    let staged = PathBuf::from(staged);
    std::fs::remove_file(&original).unwrap();
    assert_eq!(
        std::fs::read(&staged).expect("the drop is readable after temporary-file cleanup"),
        b"fixture image bytes"
    );
    let drops = h.socket().parent().unwrap().join("drops").join(&session_id);
    assert!(
        staged.starts_with(&drops) || staged.starts_with(drops.canonicalize().unwrap()),
        "{}",
        staged.display()
    );
    assert_eq!(staged.file_name(), original.file_name());

    let _: senate_bridge::ipc::StopReply = call(
        &h,
        &Request::Stop {
            session: Default::default(),
            senator: common::path(&alias).into(),
            cleanup_worktree: false,
            force: false,
        },
    )
    .await;
    assert!(staged.exists(), "the session owns the drop's lifetime");
}

/// Read the PTY as one screen, including markers arriving in the same read.
pub(super) async fn wait_for_screen(
    output: &mut (impl tokio::io::AsyncRead + Unpin),
    rows: u16,
    cols: u16,
    ready: impl Fn(&str) -> bool,
) {
    let mut parser = vt100::Parser::new(rows.try_into().unwrap(), cols.try_into().unwrap(), 0);
    let mut buf = [0; 4096];
    let mut screen = String::new();
    tokio::time::timeout(TIMEOUT, async {
        while !ready(&screen) {
            let n = output.read(&mut buf).await.unwrap();
            assert_ne!(n, 0, "terminal closed: {screen}");
            parser.process(&buf[..n]);
            screen = parser.screen().contents();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for screen: {screen}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_attach_and_automatic_restore_use_the_hosted_session() {
    let (h, _root, _typed) = fixture_daemon(1).await;
    let alias = "new-viewer";
    let project = h.workdir("spawn-attach", Some("refund-v2"));
    let dir = project.to_str().unwrap();
    let prompt = project.join("prompt.txt");
    std::fs::write(&prompt, "Investigate the isolated fixture").unwrap();

    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, h.dir.path());
    let rejected = cmd
        .env("SENATE_HOME", h.paths.home())
        .args([
            "spawn",
            "claude",
            "--committee",
            "refund-v2",
            "--alias",
            "without-tty",
            "--attach",
        ])
        .output()
        .await
        .unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("needs a terminal"));
    assert!(
        !h.store()
            .all_sessions()
            .unwrap()
            .iter()
            .any(|s| s.cwd == project)
    );

    pty_attach_command(
        &h,
        &[
            "spawn",
            "claude",
            "--committee",
            "refund-v2",
            "--alias",
            "new-viewer",
            "--dir",
            dir,
            "--prompt-file",
            prompt.to_str().unwrap(),
            "-a",
        ],
        true,
        b"\x1d",
    )
    .await;
    let listing: senate_bridge::ipc::SessionsReply = call(&h, &Request::Sessions).await;
    let spawned = listing
        .rows
        .iter()
        .find(|row| row.alias.as_ref() == Some(&path("new-viewer")))
        .unwrap();
    assert!(spawned.is_running() && spawned.dir == project.canonicalize().unwrap());
    assert!(
        h.server
            .events("refund-v2")
            .iter()
            .any(|event| event.body == "Investigate the isolated fixture")
    );

    // The qualified primary ID offered by completion must resolve only
    // on the session's committee, including when the session has an alias.
    let selector = |scope: &str| Request::AttachInfo {
        target: senate_bridge::ipc::AttachTarget::Senator {
            senator: format!("{scope}::{}", spawned.primary).parse().unwrap(),
        },
    };
    let found: senate_bridge::ipc::AttachInfo = call(&h, &selector("refund-v2")).await;
    assert_eq!(found.session_id, spawned.session_id);
    let wrong_scope = ipc::request::<ipc::AttachInfo>(
        &h.paths.socket(),
        &selector("elsewhere"),
        Duration::from_secs(1),
        Duration::from_secs(2),
    )
    .await;
    assert!(
        matches!(wrong_scope, Err(ipc::ClientError::Remote(error)) if error.code == ipc::codes::NO_SESSION)
    );
    let senator: senate_core::alias::AliasName = alias.parse().unwrap();
    let _: senate_bridge::ipc::StopReply = call(
        &h,
        &Request::Stop {
            session: Default::default(),
            senator: senator.clone(),
            cleanup_worktree: false,
            force: true,
        },
    )
    .await;
    let stopped: senate_bridge::ipc::AttachInfo = call(
        &h,
        &Request::AttachInfo {
            target: senate_bridge::ipc::AttachTarget::Senator {
                senator: senator.clone(),
            },
        },
    )
    .await;
    assert!(stopped.tty.is_none() && !stopped.paused);
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, h.dir.path());
    let watching = cmd
        .env("SENATE_HOME", h.paths.home())
        .args(["attach", "--read-only", alias])
        .output()
        .await
        .unwrap();
    assert!(!watching.status.success());
    assert!(String::from_utf8_lossy(&watching.stderr).contains("not running"));
    let still_stopped: senate_bridge::ipc::AttachInfo = call(
        &h,
        &Request::AttachInfo {
            target: senate_bridge::ipc::AttachTarget::Senator {
                senator: senator.clone(),
            },
        },
    )
    .await;
    assert_eq!(still_stopped, stopped);

    attach(&h, alias, b"\x1d").await;
    let restored: senate_bridge::ipc::AttachInfo = call(
        &h,
        &Request::AttachInfo {
            target: senate_bridge::ipc::AttachTarget::Senator {
                senator: senator.clone(),
            },
        },
    )
    .await;
    assert_eq!(restored.session_id, stopped.session_id);
    assert!(restored.tty.is_some());

    let _: ipc::PauseReply = call(
        &h,
        &Request::Pause {
            senator: senator.clone(),
            force: true,
            timeout_secs: Some(1),
        },
    )
    .await;
    let paused: ipc::AttachInfo = call(
        &h,
        &Request::AttachInfo {
            target: ipc::AttachTarget::Senator {
                senator: senator.clone(),
            },
        },
    )
    .await;
    assert!(paused.paused && paused.tty.is_none());
    // With no name, the picker lists and opens the paused terminal.
    pty_attach_command(&h, &["attach"], true, b"\x1d").await;
    let resumed: ipc::AttachInfo = call(
        &h,
        &Request::AttachInfo {
            target: ipc::AttachTarget::Senator { senator },
        },
    )
    .await;
    assert_eq!(resumed.session_id, paused.session_id);
    assert!(!resumed.paused && resumed.tty.is_some());
    assert!(
        h.server
            .events("refund-v2")
            .iter()
            .any(|event| event.body.contains("You are resumed"))
    );
}

/// A real attach CLI and a hosted PTY, with no graphical terminal required.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_attach_uses_the_native_screen_and_cleans_up_on_detach() {
    let (h, alias, _typed) = watched_session().await;
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, h.dir.path());
    cmd.args(["attach", &alias])
        .env("SENATE_HOME", h.paths.home())
        .kill_on_drop(true);
    let (pty, pts) = pty_process::open().unwrap();
    pty.resize(pty_process::Size::new(24, 80)).unwrap();
    let mut child = pty_process::Command::from(cmd).spawn(pts).unwrap();
    let (mut output, mut input) = pty.into_split();
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    let initial = b"painted before anyone looked";
    let mut answered = false;
    tokio::time::timeout(TIMEOUT, async {
        while !bytes.windows(initial.len()).any(|part| part == initial) {
            let n = output.read(&mut chunk).await.unwrap();
            assert_ne!(n, 0);
            bytes.extend_from_slice(&chunk[..n]);
            if !answered && bytes.windows(3).any(|part| part == b"\x1b[c") {
                input.write_all(b"\x1b[?62;22c").await.unwrap();
                answered = true;
            }
        }
    })
    .await
    .unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains(&format!("\x1b[2m── {alias} · ")));
    assert!(!bytes.windows(6).any(|part| part == b"?1049h"));
    assert!(!bytes.windows(5).any(|part| part == b"?1000"));
    assert!(!bytes.windows(4).any(|part| part == b"\x1b[3J"));

    input.write_all(b"\x1d").await.unwrap();
    tokio::time::timeout(
        TIMEOUT,
        wait_terminal_output(&mut output, b"\x1b[?25h\x1b[9999;1H\r\n"),
    )
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(TIMEOUT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

/// `senate attach --read-only` shows the screen as it is, though it was
/// painted before the viewer came, and what the session writes after. What
/// is typed into it goes nowhere and is no activity of the session's
/// viewer; it runs beside a normal attach, and Ctrl-] ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_attach_shows_the_screen_and_types_nothing() {
    let (h, alias, typed) = watched_session().await;
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, h.dir.path());
    cmd.args(["attach", "--read-only", &alias])
        .env("SENATE_HOME", h.paths.home())
        .kill_on_drop(true);
    let (pty, pts) = pty_process::open().unwrap();
    pty.resize(pty_process::Size::new(30, 100)).unwrap();
    let mut child = pty_process::Command::from(cmd).spawn(pts).unwrap();
    let (mut output, mut input) = pty.into_split();
    // It opens in Chat view; `t` shows the terminal.
    wait_for_screen(&mut output, 30, 100, |screen| {
        screen.contains("refund-v2::watched") && screen.contains("read-only")
    })
    .await;
    input.write_all(b"t").await.unwrap();
    wait_for_screen(&mut output, 30, 100, |screen| {
        screen.contains("painted before anyone looked")
    })
    .await;

    // Typing into it: a line, an arrow, and `q` (but not `t`, which
    // switches back to Chat view).
    input.write_all(b"hello world\r\x1b[Aq").await.unwrap();
    // A normal attach beside it types `paint`, which the session answers;
    // the read-only viewer shows the answer.
    attach(&h, &alias, b"\x1d").await;
    tokio::time::timeout(TIMEOUT, wait_terminal_output(&mut output, b"fixture TUI"))
        .await
        .expect("what the session wrote next");
    assert!(
        child.try_wait().unwrap().is_none(),
        "`q` is typing, not leaving"
    );
    // Nothing the read-only viewer typed reached the session.
    let reached = std::fs::read_to_string(&typed).unwrap_or_default();
    assert!(!reached.contains("hello"), "{reached:?}");
    assert!(!reached.contains('q'), "{reached:?}");

    // A terminal goes on taking what is painted on it.
    let draining = tokio::spawn(async move {
        let mut buf = [0; 4096];
        while output.read(&mut buf).await.is_ok_and(|n| n > 0) {}
    });
    // Ctrl-] leaves, and the session runs on.
    input.write_all(b"\x1d").await.unwrap();
    assert!(
        tokio::time::timeout(TIMEOUT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    draining.abort();
    attach(&h, &alias, b"\x1d").await;
}

/// A raw watcher of a host's `see` socket: the sizes it was told and the
/// text the TUI wrote, as they come.
struct RawWatcher {
    stream: tokio::net::UnixStream,
    sizes: Vec<(u16, u16)>,
    text: Vec<u8>,
}

/// Every host's directory with a watch socket.
fn watched_hosts(h: &Harness) -> Vec<PathBuf> {
    std::fs::read_dir(h.paths.home().join("hosts"))
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().path())
                .filter(|dir| dir.join("see").exists())
                .collect()
        })
        .unwrap_or_default()
}

impl RawWatcher {
    async fn open(h: &Harness) -> Self {
        let dir = watched_hosts(h)
            .into_iter()
            .next()
            .expect("a host with a watch socket");
        Self::at(&dir).await
    }

    async fn at(dir: &std::path::Path) -> Self {
        let mut stream = senate_bridge::host::open_fixture_viewer(&dir.join("see"), false)
            .await
            .unwrap();
        assert_eq!(stream.read_u8().await.unwrap(), 1, "the watch greeting");
        Self {
            stream,
            sizes: Vec::new(),
            text: Vec::new(),
        }
    }

    async fn fit(&mut self, rows: u16, cols: u16) {
        let mut frame = vec![1u8];
        frame.extend_from_slice(&rows.to_be_bytes());
        frame.extend_from_slice(&cols.to_be_bytes());
        self.stream.write_all(&frame).await.unwrap();
    }

    async fn frame(&mut self) {
        match self.stream.read_u8().await.unwrap() {
            1 => {
                let rows = self.stream.read_u16().await.unwrap();
                let cols = self.stream.read_u16().await.unwrap();
                self.sizes.push((rows, cols));
            }
            2 => {
                let n = usize::from(self.stream.read_u16().await.unwrap());
                let mut bytes = vec![0; n];
                self.stream.read_exact(&mut bytes).await.unwrap();
                self.text.extend(bytes);
            }
            3 => {
                let n = usize::try_from(self.stream.read_u32().await.unwrap()).unwrap();
                let mut bytes = vec![0; n];
                self.stream.read_exact(&mut bytes).await.unwrap();
                self.text.extend(bytes);
            }
            tag => panic!("unknown watch frame {tag}"),
        }
    }

    /// Read frames until the TUI has said `text`.
    async fn until_said(&mut self, text: &str) {
        let wait = async {
            while !self.text.windows(text.len()).any(|w| w == text.as_bytes()) {
                self.frame().await;
            }
        };
        tokio::time::timeout(TIMEOUT, wait)
            .await
            .unwrap_or_else(|_| panic!("never said {text:?}"));
        self.text.clear();
    }

    /// Read frames until the session is `size` and the TUI has said `text`.
    async fn until(&mut self, size: (u16, u16), text: &str) {
        let wait = async {
            while self.sizes.last() != Some(&size)
                || !self.text.windows(text.len()).any(|w| w == text.as_bytes())
            {
                self.frame().await;
            }
        };
        tokio::time::timeout(TIMEOUT, wait)
            .await
            .unwrap_or_else(|_| panic!("never {size:?} with {text:?}: {:?}", self.sizes));
        self.text.clear();
    }

    /// Read whatever comes for `how_long`.
    async fn drain_for(&mut self, how_long: Duration) {
        let _ = tokio::time::timeout(how_long, async {
            loop {
                self.frame().await;
            }
        })
        .await;
    }
}

/// With nobody attached, a watcher's fit resizes the session and the TUI
/// repaints at that size; the latest fit wins. An attached viewer's size
/// wins instead, and the fit standing applies again when it detaches.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watcher_fits_an_unattached_session_and_never_an_attached_one() {
    let (h, alias, _typed) = watched_session().await;
    let mut watcher = RawWatcher::open(&h).await;
    watcher.fit(12, 50).await;
    watcher.until((12, 50), "resized to 12 50").await;
    // The latest fit wins: a re-fit, as a tile does on a terminal resize.
    watcher.fit(15, 70).await;
    watcher.until((15, 70), "resized to 15 70").await;

    // Attached: the viewer's size, and a fit asked meanwhile is not applied.
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, h.dir.path());
    cmd.args(["attach", &alias])
        .env("SENATE_HOME", h.paths.home())
        .kill_on_drop(true);
    let (pty, pts) = pty_process::open().unwrap();
    pty.resize(pty_process::Size::new(24, 80)).unwrap();
    let mut child = pty_process::Command::from(cmd).spawn(pts).unwrap();
    let (mut output, mut input) = pty.into_split();
    tokio::time::timeout(TIMEOUT, wait_terminal_output(&mut output, b"\x1b[c"))
        .await
        .unwrap();
    input.write_all(b"\x1b[?62;22c").await.unwrap();
    watcher.until((24, 80), "resized to 24 80").await;
    watcher.fit(9, 40).await;
    watcher.drain_for(Duration::from_millis(600)).await;
    assert_eq!(
        watcher.sizes.last(),
        Some(&(24, 80)),
        "the attached viewer's size stands: {:?}",
        watcher.sizes
    );
    let draining = tokio::spawn(async move {
        let mut buf = [0; 4096];
        while output.read(&mut buf).await.is_ok_and(|n| n > 0) {}
    });
    input.write_all(b"\x1d").await.unwrap();
    assert!(
        tokio::time::timeout(TIMEOUT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    draining.abort();
    // Detached: the fit standing applies again.
    watcher.until((9, 40), "resized to 9 40").await;
}

/// Whoever decides the size, the TUI (its `stty size`, printed on each
/// WINCH) and the host's screen (the size it tells watchers) end at the
/// same one: a session started with nobody looking and then attached at
/// another size; a burst of resizes; a tile's fit once the viewer leaves;
/// and an attach again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tui_and_the_hosts_screen_agree_on_the_size_after_every_change() {
    let (h, alias, _typed) = watched_session().await;
    let mut watcher = RawWatcher::open(&h).await;
    let tty: PathBuf = call(
        &h,
        &Request::Attach {
            senator: path(&alias).into(),
        },
    )
    .await;
    let resize = |rows: u16, cols: u16| {
        let mut frame = vec![1];
        frame.extend_from_slice(&rows.to_be_bytes());
        frame.extend_from_slice(&cols.to_be_bytes());
        frame
    };
    // Started at 24 × 80 with nobody attached; attached at 30 × 100.
    let mut viewer = senate_bridge::host::open_fixture_viewer(&tty, true)
        .await
        .unwrap();
    assert_eq!(viewer.read_u8().await.unwrap(), 4);
    viewer.write_all(&resize(30, 100)).await.unwrap();
    watcher.until((30, 100), "resized to 30 100").await;
    let (mut screen, mut viewer) = viewer.into_split();
    let draining = tokio::spawn(async move {
        let mut buf = [0; 4096];
        while screen.read(&mut buf).await.is_ok_and(|n| n > 0) {}
    });
    // A burst, as a window being dragged sends: the last one stands.
    let mut burst = resize(30, 100);
    for (rows, cols) in [(20, 70), (12, 40), (31, 101), (40, 120)] {
        burst.extend_from_slice(&resize(rows, cols));
    }
    viewer.write_all(&burst).await.unwrap();
    watcher.until((40, 120), "resized to 40 120").await;
    // The viewer leaves; a tile's fit applies.
    drop(viewer);
    draining.await.unwrap();
    watcher.fit(15, 60).await;
    watcher.until((15, 60), "resized to 15 60").await;
    // Attached again, at the viewer's size whatever the tile asked.
    let mut viewer = senate_bridge::host::open_fixture_viewer(&tty, true)
        .await
        .unwrap();
    assert_eq!(viewer.read_u8().await.unwrap(), 4);
    viewer.write_all(&resize(40, 120)).await.unwrap();
    watcher.until((40, 120), "resized to 40 120").await;
    drop(viewer);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_completed_turn_stays_unread_until_its_viewer_attaches() {
    use ipc::AttentionTier;
    let (h, _) = watched_sessions(&["north"]).await;
    let listed: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    let id = listed.rows[0].session_id.clone();
    let _: ipc::WaitingReply = call(
        &h,
        &Request::Waiting {
            session_id: id.clone(),
        },
    )
    .await;
    let observe = |tier| {
        let h = &h;
        let id = id.clone();
        async move {
            tokio::time::timeout(TIMEOUT, async {
                loop {
                    let listed: ipc::SessionsReply = call(h, &Request::Sessions).await;
                    if let Some(row) = listed
                        .rows
                        .into_iter()
                        .find(|r| r.session_id == id && r.attention_tier == tier)
                    {
                        return row;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("daemon changed attention tier")
        }
    };
    let done = observe(AttentionTier::DoneUnread).await;
    let listed: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(
        (
            listed.rows[0].attention_tier,
            listed.rows[0].attention_since
        ),
        (AttentionTier::DoneUnread, done.attention_since)
    );
    let mut viewer = senate_bridge::host::open_fixture_viewer(&done.tty, true)
        .await
        .unwrap();
    begin_viewer(&mut viewer).await;
    assert!(observe(AttentionTier::Idle).await.attached);
    drop(viewer);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_includes_an_attached_session_without_all() {
    let (h, _) = watched_sessions(&["north"]).await;
    let tty: PathBuf = call(
        &h,
        &Request::Attach {
            senator: path("north").into(),
        },
    )
    .await;
    let mut interactive = senate_bridge::host::open_fixture_viewer(&tty, true)
        .await
        .unwrap();
    begin_viewer(&mut interactive).await;

    let command = || {
        let mut cmd = tokio::process::Command::new(BIN);
        testenv::isolate_async(&mut cmd, h.dir.path());
        cmd.arg("watch")
            .env("SENATE_HOME", h.paths.home())
            .kill_on_drop(true);
        cmd
    };
    let (pty, pts) = pty_process::open().unwrap();
    pty.resize(pty_process::Size::new(24, 100)).unwrap();
    let cmd = command();
    let mut child = pty_process::Command::from(cmd).spawn(pts).unwrap();
    let (mut output, mut input) = pty.into_split();
    // Watch opens on the committee's Brief; `j` selects its first session.
    wait_for_screen(&mut output, 24, 100, |s| {
        s.contains("refund-v2 · Brief") && s.contains("north")
    })
    .await;
    input.write_all(b"j").await.unwrap();
    wait_for_screen(&mut output, 24, 100, |s| {
        s.contains("refund-v2::north · claude")
    })
    .await;
    input.write_all(b"q").await.unwrap();
    assert!(
        tokio::time::timeout(TIMEOUT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn viewer_diagnostics_link_success_busy_and_early_eof_without_viewer_content() {
    use serde_json::Value;
    use tokio::net::UnixListener;

    let (h, typed) = watched_sessions(&["north"]).await;
    let tty = watched_hosts(&h).pop().unwrap().join("tty");
    let log = h.paths.home().join("viewer-diagnostics.jsonl");
    let read_log = || std::fs::read_to_string(&log).unwrap();
    let records = || {
        read_log()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    let attempt = |component: &str, phase: &str, field: &str, expected: &str| {
        records()
            .into_iter()
            .find(|entry| {
                entry["component"] == component
                    && entry["phase"] == phase
                    && entry["detail"][field] == expected
            })
            .unwrap_or_else(|| {
                panic!(
                    "missing {component}/{phase}/{field}={expected}: {}",
                    read_log()
                )
            })["attempt_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let linked = |id: &str, expected: &[(&str, &str)]| {
        let records = records();
        for (component, phase) in expected {
            assert!(
                records.iter().any(|entry| entry["attempt_id"] == id
                    && entry["component"] == *component
                    && entry["phase"] == *phase),
                "{id} missing {component}/{phase}"
            );
        }
        let phases = records
            .iter()
            .filter(|entry| entry["attempt_id"] == id)
            .map(|entry| format!("{}/{}", entry["component"], entry["phase"]))
            .collect::<Vec<_>>();
        eprintln!("{id}: {}", phases.join(" "));
    };

    // Direct CLI control: real authorization, ticket, resize, screen and keys.
    let sentinel = "private-viewer-input-71259";
    let input = format!("{sentinel}\r\x1d");
    attach(&h, "north", input.as_bytes()).await;
    eventually("host records the normal detach", TIMEOUT, || {
        read_log().contains("viewer_closed").then_some(())
    })
    .await;
    assert!(std::fs::read_to_string(&typed).unwrap().contains(sentinel));
    let success = attempt("client", "detach", "reason", "detach_key");
    linked(
        &success,
        &[
            ("daemon", "authorization"),
            ("daemon", "broker_target"),
            ("host", "viewer_admitted"),
            ("host", "initial_screen"),
            ("client", "initial_screen"),
            ("host", "detach"),
        ],
    );

    let mut held = senate_bridge::host::open_fixture_viewer(&tty, true)
        .await
        .unwrap();
    begin_viewer(&mut held).await;
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, h.dir.path());
    cmd.args(["watch", "--all"])
        .env("SENATE_HOME", h.paths.home())
        .kill_on_drop(true);
    let (pty, pts) = pty_process::open().unwrap();
    pty.resize(pty_process::Size::new(24, 100)).unwrap();
    let mut watch = pty_process::Command::from(cmd).spawn(pts).unwrap();
    let (mut output, mut input) = pty.into_split();
    // Watch opens on the committee's Brief: select the session (`j`) and
    // switch it to Terminal mode (`t`) to see its screen.
    wait_for_screen(&mut output, 24, 100, |screen| {
        screen.contains("refund-v2 · Brief") && screen.contains("north")
    })
    .await;
    input.write_all(b"jt").await.unwrap();
    wait_for_screen(&mut output, 24, 100, |screen| {
        screen.contains("fixture TUI")
    })
    .await;

    // Send an unrecognized CSI-u followed by Kitty Enter. Only the class
    // count and trigger kind belong in the diagnostics.
    input
        .write_all(b"\t\x1b[771239;8u\x1b[13;1:1u")
        .await
        .unwrap();
    wait_for_screen(&mut output, 24, 100, |screen| {
        screen.contains("Attach failed (busy)")
    })
    .await;
    let busy = attempt("client", "failed", "category", "busy");
    assert_eq!(
        attempt("watch", "attach_selected", "trigger", "kitty_enter"),
        busy
    );
    assert_eq!(attempt("host", "reply", "reply", "BUSY"), busy);
    linked(
        &busy,
        &[
            ("watch", "attach_selected"),
            ("daemon", "broker_result"),
            ("host", "reply"),
            ("client", "failed"),
            ("watch", "attach_result"),
        ],
    );
    let before_idle = read_log();
    assert!(before_idle.contains("\"kitty_count\":1"));
    assert!(before_idle.contains("unrecognized_csi"));
    // Cross two ordinary listing refresh intervals while the banner remains.
    tokio::time::sleep(Duration::from_millis(4200)).await;
    assert_eq!(read_log(), before_idle);
    input.write_all(b"?").await.unwrap();
    wait_for_screen(&mut output, 24, 100, |screen| screen.contains("close help")).await;
    input.write_all(b"?").await.unwrap();
    wait_for_screen(&mut output, 24, 100, |screen| {
        screen.contains("Attach failed (busy)") && screen.contains(&busy)
    })
    .await;
    drop(held);
    eventually("held viewer fully detached", TIMEOUT, || {
        std::fs::read_to_string(tty.with_file_name("viewer.json"))
            .ok()
            .filter(|state| state.contains("\"attached\":false"))
    })
    .await;

    // A viewer with an unusable terminal still takes the real ticket and
    // startup reply. The size check fails locally, and the real host sees
    // EOF before resize and records a detach in viewer.json.
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, h.dir.path());
    cmd.args(["attach", "north"])
        .env("SENATE_HOME", h.paths.home())
        .kill_on_drop(true);
    let (pty, pts) = pty_process::open().unwrap();
    pty.resize(pty_process::Size::new(0, 0)).unwrap();
    let mut client = pty_process::Command::from(cmd).spawn(pts).unwrap();
    assert!(
        !tokio::time::timeout(TIMEOUT, client.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let no_size = attempt("client", "failed", "category", "tty_size_failed");
    eventually("host classifies EOF before resize", TIMEOUT, || {
        records()
            .iter()
            .any(|entry| {
                entry["attempt_id"] == no_size
                    && entry["component"] == "host"
                    && entry["detail"]["reason"] == "early_eof"
            })
            .then_some(())
    })
    .await;
    linked(
        &no_size,
        &[
            ("daemon", "broker_result"),
            ("host", "viewer_admitted"),
            ("host", "reply"),
            ("client", "failed"),
            ("host", "detach"),
        ],
    );

    // Replace only the isolated tty endpoint. The actual daemon and host
    // still broker a ticket, then the test endpoint replies and closes
    // after reading the initial frames without ever providing a screen.
    std::fs::rename(&tty, tty.with_file_name("real-tty")).unwrap();
    let proxy = UnixListener::bind(&tty).unwrap();
    let bridge = tokio::spawn(async move {
        let (mut client, _) = proxy.accept().await.unwrap();
        let mut nonce = [0; 32];
        client.read_exact(&mut nonce).await.unwrap();
        client.write_u8(3).await.unwrap(); // ATTACHED_NATIVE
        let mut resize = [0; 5];
        client.read_exact(&mut resize).await.unwrap();
        assert_eq!(resize[0], 1);
        assert_eq!(client.read_u8().await.unwrap(), 3); // COLORS
        let size = client.read_u16().await.unwrap();
        client
            .read_exact(&mut vec![0; usize::from(size)])
            .await
            .unwrap();
        client.shutdown().await.unwrap();
        hex::encode(nonce)
    });
    input.write_all(b"o").await.unwrap();
    wait_for_screen(&mut output, 24, 100, |screen| {
        screen.contains("Attach failed (early_eof)")
    })
    .await;
    let nonce = bridge.await.unwrap();
    let early = attempt("client", "failed", "category", "early_eof");
    linked(
        &early,
        &[
            ("watch", "attach_selected"),
            ("daemon", "broker_result"),
            ("host", "ticket"),
            ("client", "initial_screen_wait"),
            ("client", "failed"),
        ],
    );
    assert_eq!(attempt("watch", "attach_selected", "trigger", "o"), early);

    for private in [sentinel, "fixture TUI", "771239", &nonce, "nonce", "token"] {
        assert!(
            !read_log().contains(private),
            "viewer diagnostics contained private data"
        );
    }
    assert_eq!(
        std::fs::metadata(&log).unwrap().permissions().mode() & 0o777,
        0o600
    );
    input.write_all(b"q").await.unwrap();
    assert!(
        tokio::time::timeout(TIMEOUT, watch.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

/// Start with a real hosted terminal, stop it from the watch prompt, then
/// use Enter on the stopped row to restore and type into the new PTY.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_stop_restore_attach_returns_to_the_same_session() {
    let (h, typed) = watched_sessions(&["reviewer"]).await;
    let (ok, status) = senate(&h, &["status"]).await;
    assert!(ok && status.contains("senate watch"), "{status}");
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, h.dir.path());
    cmd.args(["watch", "--all"])
        .env("SENATE_HOME", h.paths.home())
        .kill_on_drop(true);
    let (pty, pts) = pty_process::open().unwrap();
    pty.resize(pty_process::Size::new(30, 120)).unwrap();
    let mut child = pty_process::Command::from(cmd).spawn(pts).unwrap();
    let (mut output, mut input) = pty.into_split();
    // Watch opens on the committee's Brief: `j` selects the session and
    // `t` shows its terminal, where a stopped session says so.
    wait_for_screen(&mut output, 30, 120, |s| {
        s.contains("refund-v2 · Brief") && s.contains("reviewer")
    })
    .await;
    tokio::time::timeout(TIMEOUT, async {
        input.write_all(b"jtx").await.unwrap();
        wait_terminal_output(&mut output, b"Stop refund-v2::reviewer (checkpoint first)?").await;
        input.write_all(b"n").await.unwrap();
        wait_terminal_output(&mut output, b"? help").await;
        input.write_all(b"x").await.unwrap();
        wait_terminal_output(&mut output, b"Stop refund-v2::reviewer (checkpoint first)?").await;
        input.write_all(b"y").await.unwrap();
        wait_terminal_output(&mut output, b"Stopped").await;
        input.write_all(b"o").await.unwrap();
        wait_terminal_output(&mut output, b"\x1b[c").await;
        input.write_all(b"\x1b[?62;22c").await.unwrap();
        wait_terminal_output(&mut output, b"resized to 30 120").await;
        input.write_all(b"watch-restored\rpaint\r").await.unwrap();
        wait_terminal_output(&mut output, b"fixture TUI").await;
        input.write_all(b"\x1d").await.unwrap();
        wait_terminal_output(&mut output, b"? help").await;
        input.write_all(b"q").await.unwrap();
        assert!(
            tokio::time::timeout(TIMEOUT, child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        assert_eq!(std::fs::read_to_string(typed).unwrap(), "watch-restored\n");
    })
    .await
    .expect("watch stopped, restored, attached and returned");
}

/// `senate watch` shows unattached sessions side by side, each under
/// its name. Enter attaches to the focused one as `senate attach` does,
/// detaching comes back to the grid, and `q` leaves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_all_shows_every_session_and_enter_attaches_to_one() {
    let (h, typed) = watched_sessions(&["north", "south"]).await;
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, h.dir.path());
    cmd.arg("watch")
        .env("SENATE_HOME", h.paths.home())
        .kill_on_drop(true);
    let (pty, pts) = pty_process::open().unwrap();
    pty.resize(pty_process::Size::new(30, 120)).unwrap();
    let mut child = pty_process::Command::from(cmd).spawn(pts).unwrap();
    let (mut output, mut input) = pty.into_split();
    // Watch opens on the committee's Brief beside the sidebar: `b` hides
    // the sidebar, showing the committee's tiles, and `t` their terminals.
    wait_for_screen(&mut output, 30, 120, |screen| {
        screen.contains("refund-v2 · Brief") && screen.contains("north") && screen.contains("south")
    })
    .await;
    input.write_all(b"bt").await.unwrap();
    wait_for_screen(&mut output, 30, 120, |screen| {
        screen.contains("refund-v2::north · claude")
            && screen.contains("refund-v2::south · claude")
            && screen.matches("painted before anyone looked").count() == 2
            && screen.matches("resized to 28 59").count() == 2
            && screen.contains("? help")
    })
    .await;

    // Typing in the grid reaches no session; the arrow moves to `south`,
    // and `o` attaches there directly.
    input.write_all(b"zu\x1b[Co").await.unwrap();
    tokio::time::timeout(TIMEOUT, async {
        // A normal attach: it asks this terminal for its colours first.
        wait_terminal_output(&mut output, b"\x1b[c").await;
        input.write_all(b"\x1b[?62;22c").await.unwrap();
        wait_terminal_output(&mut output, b"resized to 30 120").await;
        input.write_all(b"from the grid \x1b[1;").await.unwrap();
        input.write_all(b"2:1D\rpaint\r").await.unwrap();
        wait_terminal_output(&mut output, b"fixture TUI").await;
        // Detaching comes back to the grid.
        input.write_all(b"\x1d").await.unwrap();
        wait_terminal_output(&mut output, b"? help").await;
    })
    .await
    .expect("attached from the grid, and back");
    let reached = std::fs::read_to_string(&typed).unwrap_or_default();
    assert_eq!(
        reached, "from the grid \x1b[1;2:1D\n",
        "only what the attach typed"
    );

    let draining = tokio::spawn(async move {
        let mut buf = [0; 4096];
        while output.read(&mut buf).await.is_ok_and(|n| n > 0) {}
    });
    input.write_all(b"q").await.unwrap();
    assert!(
        tokio::time::timeout(TIMEOUT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    draining.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spawn_prompt_is_an_ordinary_request_to_the_new_seat() {
    let mut h = Harness::new().await;
    h.config.hosted_session_limit = Some(1);
    h.dir = tempfile::tempdir_in("/tmp").unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    h.paths.ensure_home().unwrap();
    let project = h.workdir("prompted", None);
    // The TUI records every line typed into it.
    let fixture = h.dir.path().join("fixture-claude");
    std::fs::write(
        &fixture,
        format!(
            "#!/bin/sh\n{RECORD_HOSTED_ARGV}\nwhile IFS= read -r line; do printf '%s\\n' \"$line\" >> typed; done\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        h.paths.config(),
        format!(
            "[companion]\nclaude_bin = {:?}\n",
            fixture.to_str().unwrap()
        ),
    )
    .unwrap();
    h.config.committees.push(committee());
    start(&mut h).await;
    let reply: SpawnReply = call(
        &h,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Claude),
            profile: None,
            committee: committee(),
            alias: Some(path("reviewer")),
            duty: Some("reviews gateway PRs".into()),
            cwd: project.clone().into(),
            chair: false,
            secretary: false,
            prompt: Some("Review the open PR on the gateway".into()),
            model: Default::default(),
            machine: None,
        },
    )
    .await;
    let seq = reply.request.expect("the prompt's request");
    let sent = h
        .server
        .events(committee().as_str())
        .into_iter()
        .find(|e| e.seq.0 == seq.0)
        .expect("the request in the log");
    assert_eq!(sent.kind, senate_core::Kind::Request);
    // From the person who spawned it (the CLI), to the new seat.
    assert_eq!(sent.from, common::person("alice"));
    assert_eq!(sent.to, vec![senate_core::Address::senator(&reply.senator)]);
    assert_eq!(sent.body, "Review the open PR on the gateway");
    assert!(sent.thread.is_none());
    let duty_note = h
        .server
        .events(committee().as_str())
        .into_iter()
        .find_map(|e| {
            senate_core::DutyPayload::of(&e)
                .filter(|d| d.senator == reply.senator)
                .map(|d| (e.seq, d.duty))
        })
        .expect("the duty note in the log");
    assert_eq!(duty_note.1, "reviews gateway PRs");
    assert!(
        duty_note.0 < seq,
        "duty should be recorded before the initial prompt"
    );
    // The prompt is never typed into its terminal: it is a message, and
    // goes the way of any other. Nor is anything else typed this soon: a
    // wake waits for the terminal to have been quiet, even asked as a
    // turn's end asks.
    let waiting: senate_bridge::ipc::WaitingReply = call(
        &h,
        &Request::Waiting {
            session_id: reply.session_id.clone(),
        },
    )
    .await;
    let _ = waiting;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let typed = std::fs::read_to_string(project.join("typed")).unwrap_or_default();
    assert!(!typed.contains("Review the open PR"), "{typed}");
    assert!(!typed.contains("[senate] new messages"), "{typed}");

    h.stop().await;
}

fn tracked_spawn(project: PathBuf, prompt: Option<&str>) -> Request {
    Request::Spawn {
        remote_caller: None,
        attempt_id: Some(uuid::Uuid::now_v7().to_string()),
        session: Default::default(),
        runtime: Some(HostedRuntime::Claude),
        profile: None,
        committee: committee(),
        alias: None,
        duty: None,
        cwd: project.into(),
        chair: false,
        secretary: false,
        prompt: prompt.map(str::to_owned),
        model: Default::default(),
        machine: None,
    }
}

async fn disconnect_spawn_after_creation(h: &Harness, request: &Request, prompt: &str) -> String {
    let (arrived, release) = h.server.hold_next_append(prompt);
    let mut connection = tokio::net::UnixStream::connect(h.socket()).await.unwrap();
    let mut line = serde_json::to_vec(request).unwrap();
    line.push(b'\n');
    connection.write_all(&line).await.unwrap();
    // The session already exists and the held prompt keeps the handler from
    // trying to write its IPC reply until this connection is gone.
    tokio::time::timeout(TIMEOUT, arrived)
        .await
        .unwrap()
        .unwrap();
    let sessions = h.store().all_sessions().unwrap();
    assert_eq!(sessions.len(), 1);
    drop(connection);
    release.send(()).unwrap();
    sessions[0].session_id.clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_attempt_replays_the_same_session_after_ipc_disconnect() {
    let (mut h, project, _) = fixture_daemon(2).await;
    let prompt = "Starting prompt for a spawn with a lost reply";
    let request = tracked_spawn(project, Some(prompt));
    let session_id = disconnect_spawn_after_creation(&h, &request, prompt).await;

    let retry: SpawnReply = call(&h, &request).await;
    assert_eq!(retry.session_id, session_id);
    assert!(retry.request.is_some());
    h.stop().await;
    start(&mut h).await;
    assert_eq!(call::<SpawnReply>(&h, &request).await, retry);
    assert_eq!(h.store().all_sessions().unwrap().len(), 1);
    assert_eq!(
        h.server
            .events(committee().as_str())
            .iter()
            .filter(|e| e.body == prompt)
            .count(),
        1
    );
    h.stop().await;
}

async fn expect_spawn_outcome_unknown(h: &Harness, request: &Request) -> ipc::IpcError {
    let error = ipc::request::<SpawnReply>(&h.socket(), request, TIMEOUT, TIMEOUT)
        .await
        .unwrap_err();
    let ipc::ClientError::Remote(error) = error else {
        panic!("expected a daemon error, got {error}");
    };
    assert_eq!(error.code, ipc::codes::SPAWN_OUTCOME_UNKNOWN);
    assert!(error.message.contains("senate session list"));
    error
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_attempt_stays_unknown_if_the_session_receipt_was_not_saved() {
    let (mut h, project, _) = fixture_daemon(2).await;
    let request = tracked_spawn(project, None);
    let db = rusqlite::Connection::open(h.paths.state_db()).unwrap();
    db.busy_timeout(TIMEOUT).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_spawn_receipt BEFORE UPDATE ON spawn_attempts
         WHEN json_type(NEW.record, '$.phase.Created') IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'injected receipt failure'); END;",
    )
    .unwrap();

    expect_spawn_outcome_unknown(&h, &request).await;
    let sessions = h.store().all_sessions().unwrap();
    assert_eq!(sessions.len(), 1);
    db.execute_batch("DROP TRIGGER fail_spawn_receipt").unwrap();
    h.stop().await;
    start(&mut h).await;
    expect_spawn_outcome_unknown(&h, &request).await;
    let Request::Spawn {
        attempt_id: Some(id),
        cwd: ipc::SpawnDirectory::Existing(cwd),
        ..
    } = &request
    else {
        unreachable!();
    };
    let (ok, output) = senate(
        &h,
        &[
            "spawn",
            "claude",
            "--attempt-id",
            id,
            "--committee",
            committee().as_str(),
            "--dir",
            cwd.to_str().unwrap(),
        ],
    )
    .await;
    assert!(
        !ok && output.contains("Spawn outcome unknown") && output.contains(id),
        "{output}"
    );
    let remaining = h.store().all_sessions().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].session_id, sessions[0].session_id);
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_attempt_resumes_with_original_order_after_profile_is_removed() {
    let (mut h, project, _) = fixture_daemon(2).await;
    let missing = project.join("not-yet-created");
    h.stop().await;
    // The profile is in the file, where the daemon reads it at each launch.
    let without = std::fs::read_to_string(h.paths.config()).unwrap();
    std::fs::write(
        h.paths.config(),
        format!("{without}\n[profiles.review]\nruntime = \"claude\"\nnote = \"Review\"\n"),
    )
    .unwrap();
    start(&mut h).await;
    let mut request = tracked_spawn(missing.clone(), None);
    let Request::Spawn {
        runtime, profile, ..
    } = &mut request
    else {
        unreachable!();
    };
    *runtime = None;
    *profile = Some(ipc::SpawnProfile {
        name: "review".into(),
        runtime: None,
    });
    let error = ipc::request::<SpawnReply>(&h.socket(), &request, TIMEOUT, TIMEOUT)
        .await
        .unwrap_err();
    let ipc::ClientError::Remote(error) = error else {
        panic!("expected a daemon error, got {error}");
    };
    assert_eq!(error.code, ipc::codes::BAD_REQUEST);
    assert!(h.store().all_sessions().unwrap().is_empty());
    h.stop().await;
    std::fs::write(h.paths.config(), &without).unwrap();
    std::fs::create_dir(missing).unwrap();
    start(&mut h).await;

    let resumed: SpawnReply = call(&h, &request).await;
    assert_eq!(resumed.display_name.as_deref(), Some("review"));
    assert_eq!(call::<SpawnReply>(&h, &request).await, resumed);

    let Request::Spawn { attempt_id, .. } = &mut request else {
        unreachable!();
    };
    *attempt_id = Some(uuid::Uuid::now_v7().to_string());
    let fresh_error = ipc::request::<SpawnReply>(&h.socket(), &request, TIMEOUT, TIMEOUT)
        .await
        .unwrap_err();
    assert!(
        fresh_error.to_string().contains("unknown launch profile"),
        "{fresh_error}"
    );
    let sessions = h.store().all_sessions().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, resumed.session_id);
    h.stop().await;
}

// Control for the lost-reply test: retrying the same untracked wire
// request still launches a distinct session, including for older clients.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_attempt_legacy_requests_are_independent_launches() {
    let (mut h, project, _) = fixture_daemon(2).await;
    let prompt = "Starting prompt for a spawn with a lost reply";
    let mut request = tracked_spawn(project, Some(prompt));
    let Request::Spawn { attempt_id, .. } = &mut request else {
        unreachable!();
    };
    *attempt_id = None;

    let session_id = disconnect_spawn_after_creation(&h, &request, prompt).await;
    let retry: SpawnReply = call(&h, &request).await;
    assert_ne!(session_id, retry.session_id);
    assert_eq!(h.store().all_sessions().unwrap().len(), 2);
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_attempt_expiry_prunes_the_receipt_and_refuses_reuse() {
    let (mut h, project, _) = fixture_daemon(2).await;
    let mut request = tracked_spawn(project, None);
    let Request::Spawn { attempt_id, .. } = &mut request else {
        unreachable!();
    };
    let days_ago = chrono::Utc::now().timestamp() - 8 * 24 * 60 * 60;
    let timestamp = uuid::Timestamp::from_unix(uuid::NoContext, days_ago.try_into().unwrap(), 0);
    let id = uuid::Uuid::new_v7(timestamp).to_string();
    *attempt_id = Some(id.clone());

    let db = rusqlite::Connection::open(h.paths.state_db()).unwrap();
    db.busy_timeout(TIMEOUT).unwrap();
    let expires = (days_ago + 7 * 24 * 60 * 60) * 1000;
    db.execute(
        "INSERT INTO spawn_attempts (id, record, expires) VALUES (?1, '{}', ?2)",
        rusqlite::params![id, expires],
    )
    .unwrap();
    h.store()
        .prune(Duration::from_secs(3600), &h.paths)
        .unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM spawn_attempts", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );

    let error = expect_spawn_outcome_unknown(&h, &request).await;
    assert!(error.message.contains("retry window has expired"));
    assert!(h.store().all_sessions().unwrap().is_empty());
    h.stop().await;
}

/// `senate <args>` against the harness's daemon; its output and success.
async fn senate(h: &Harness, args: &[&str]) -> (bool, String) {
    senate_in(h, &h.paths, h.dir.path(), args).await
}

async fn senate_in(
    h: &Harness,
    paths: &senate_bridge::Paths,
    cwd: &std::path::Path,
    args: &[&str],
) -> (bool, String) {
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, h.dir.path());
    let out = cmd
        .args(args)
        .current_dir(cwd)
        .env("SENATE_HOME", paths.home())
        .output()
        .await
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_role_addresses_follow_the_chair_and_desk() {
    let (mut h, _) = one_hosted_session().await;
    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    let row = &rows.rows[0];
    let primary = row.primary.clone();
    let cwd = h.workdir("role-commands", Some("refund-v2"));
    // The in-process daemon regards this test as a local operator, but
    // refuses its children for person-only requests like transcript reads.
    let person = senate_bridge::Paths::new(h.dir.path().join("cli"));
    person.ensure_home().unwrap();
    let listener = tokio::net::UnixListener::bind(person.socket()).unwrap();
    let daemon = h.socket();
    let person_proxy = tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let mut bridge = tokio::net::UnixStream::connect(&daemon).await.unwrap();
            let _ = tokio::io::copy_bidirectional(&mut client, &mut bridge).await;
        }
    });

    let (ok, error) = senate(&h, &["attach", "other::chair"]).await;
    assert!(!ok && error.contains("other has no chair"), "{error}");
    let (ok, error) = senate(&h, &["attach", "chair"]).await;
    assert!(
        !ok && error.contains("this directory has no committee"),
        "{error}"
    );
    for args in [
        &["spawn", "claude", "--alias", "chair"][..],
        &["senator", "alias", "chair"],
    ] {
        let (ok, error) = senate(&h, args).await;
        assert!(!ok && error.contains("address keyword"), "{error}");
    }

    {
        let mut server = h.server.state.inner.lock().unwrap();
        server.chair = Some((path("alice"), true));
        server
            .roster
            .name_speaker(Some(path("alice").into()))
            .unwrap();
    }
    let (ok, error) = senate(&h, &["attach", "refund-v2::chair"]).await;
    assert!(!ok && error.contains("alice, a person"), "{error}");
    let (ok, error) = senate(&h, &["session", "show", "speaker"]).await;
    assert!(
        !ok && error.contains("alice") && error.contains("no hosted session"),
        "{error}"
    );
    let (ok, error) = senate(&h, &["session", "show", "secretary"]).await;
    assert!(!ok && error.contains("desk has no secretary"), "{error}");

    {
        let mut server = h.server.state.inner.lock().unwrap();
        server.chair = Some((path("claude-away"), true));
        server
            .roster
            .set_secretaries(path("alice"), vec![path("claude-away"), primary.clone()])
            .unwrap();
    }
    let (ok, error) = senate(&h, &["attach", "refund-v2::chair"]).await;
    assert!(
        !ok && error.contains("claude-away")
            && error.contains("no Senate-owned session on this machine"),
        "{error}"
    );
    for selector in ["secretary", "refund-v2::secretary"] {
        let (ok, error) = senate_in(&h, &person, &cwd, &["session", "show", selector]).await;
        assert!(!ok && error.contains("no readable conversation"), "{error}");
    }
    {
        let mut server = h.server.state.inner.lock().unwrap();
        server.chair = Some((primary.clone(), true));
        server
            .roster
            .name_speaker(Some(primary.clone().into()))
            .unwrap();
    }
    let (ok, show) = senate_in(&h, &person, &cwd, &["session", "show", "speaker"]).await;
    assert!(!ok && show.contains("no readable conversation"), "{show}");
    let (ok, pause) = senate_in(
        &h,
        &h.paths,
        &cwd,
        &["session", "pause", "chair", "--dry-run"],
    )
    .await;
    assert!(ok && pause.contains("would stop"), "{pause}");
    let names: Vec<String> = call(&h, &Request::SessionRoleNames).await;
    assert!(
        names.iter().any(|name| name == "refund-v2::chair"),
        "{names:?}"
    );
    assert!(names.iter().any(|name| name == "speaker"), "{names:?}");

    let (plain_ok, plain) = senate_in(
        &h,
        &person,
        &cwd,
        &["session", "approve", primary.as_str(), "--once"],
    )
    .await;
    let (role_ok, role) = senate_in(
        &h,
        &person,
        &cwd,
        &["session", "approve", "refund-v2::chair", "--once"],
    )
    .await;
    assert_eq!((role_ok, role), (plain_ok, plain));
    let (ok, running) = senate(&h, &["session", "restore", "refund-v2::chair"]).await;
    assert!(
        !ok && running.contains("already has a running terminal"),
        "{running}"
    );
    let (ok, paused) = senate(
        &h,
        &[
            "session",
            "pause",
            "refund-v2::chair",
            "--timeout",
            "0",
            "--force",
        ],
    )
    .await;
    assert!(ok && paused.contains("stopped"), "{paused}");
    let (ok, resume) = senate(&h, &["session", "resume", "refund-v2::chair", "--dry-run"]).await;
    assert!(ok && resume.contains("would resume"), "{resume}");
    let (ok, resume) = senate(&h, &["session", "resume", "refund-v2::chair"]).await;
    assert!(ok && resume.contains("resumed"), "{resume}");
    let (ok, stopped) = senate(&h, &["session", "stop", "refund-v2::chair", "--force"]).await;
    assert!(ok && stopped.contains("stopped"), "{stopped}");
    pty_attach_command(&h, &["attach", "refund-v2::chair"], false, b"\x1d").await;
    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert!(
        rows.rows
            .iter()
            .any(|row| row.primary == primary && row.is_running())
    );
    person_proxy.abort();
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_spawn_profile_uses_its_alias_and_accepts_model_and_effort_overrides() {
    let mut h = Harness::new().await;
    h.dir = tempfile::tempdir_in("/tmp").unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    h.paths.ensure_home().unwrap();
    let project = h.workdir("profile-cli", None);
    let fixture = agy_fixture(h.dir.path(), "3f2b8c1e-6d4a-4e7b-9c0d-1a2b3c4d5e6f");
    let config = toml::to_string(&h.config).unwrap();
    std::fs::write(
        h.paths.config(),
        format!(
            r#"{config}
[agy]
bin = {fixture:?}
[profiles.review]
runtime = "agy"
model = "not-in-catalog"
effort = "low"
note = "Use for review."
"#
        ),
    )
    .unwrap();
    h.config = senate_bridge::BridgeConfig::load(&h.paths.config()).unwrap();
    h.config.committees.push(committee());
    common::native_agy_profile(&h);
    start(&mut h).await;

    let committee = committee();
    let spawn = [
        "--profile",
        "review",
        "--committee",
        committee.as_str(),
        "--dir",
        project.to_str().unwrap(),
    ];
    let (ok, text) = senate(&h, &[&["spawn", "claude"], &spawn[..]].concat()).await;
    assert!(
        !ok && text.contains("conflicts with launch profile"),
        "{text}"
    );
    let (ok, text) = senate(
        &h,
        &[
            &["spawn", "agy"][..],
            &spawn,
            &["--model", "flash", "--effort", "extreme"],
        ]
        .concat(),
    )
    .await;
    assert!(
        !ok && text.contains("unknown effort \"extreme\"; agy takes:"),
        "{text}"
    );
    let (ok, text) = senate(
        &h,
        &[
            &["spawn", "agy"][..],
            &spawn,
            &["--model", "flash", "--effort", "high"],
        ]
        .concat(),
    )
    .await;
    assert!(ok, "{text}");
    assert!(text.contains("flash → gemini-3.8-flash-high"), "{text}");
    let terminal: PathBuf = call(
        &h,
        &Request::Attach {
            senator: path("review").into(),
        },
    )
    .await;
    let argv = hosted_fixture_argv(&terminal, &project, TIMEOUT).await;
    assert!(
        argv.contains(&"--model=gemini-3.8-flash-high".to_owned()),
        "{argv:?}"
    );
    assert!(
        !argv.iter().any(|arg| arg.starts_with("--effort")),
        "{argv:?}"
    );
    assert!(!argv.contains(&"--effort=low".to_owned()), "{argv:?}");
    h.stop().await;
}

/// `senate join` on a name the server has no event of opens the committee
/// there with one note from the person, so a spawn right after it works;
/// spawn itself still refuses a committee nobody opened, and joining again
/// posts nothing more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joining_a_new_committee_opens_it_so_a_spawn_works() {
    let (h, project, _typed) = fixture_daemon(1).await;
    let fresh = senate_core::CommitteeId::new("fresh-work").unwrap();
    let spawn = Request::Spawn {
        remote_caller: None,
        attempt_id: None,
        session: Default::default(),
        runtime: Some(HostedRuntime::Claude),
        profile: None,
        committee: fresh.clone(),
        alias: Some(path("main")),
        duty: None,
        cwd: project.clone().into(),
        chair: false,
        secretary: false,
        prompt: None,
        model: Default::default(),
        machine: None,
    };
    let refused = ipc::request::<SpawnReply>(
        &h.paths.socket(),
        &spawn,
        Duration::from_secs(1),
        Duration::from_secs(20),
    )
    .await
    .expect_err("spawn never creates a committee");
    assert!(
        refused.to_string().contains("unknown committee fresh-work"),
        "{refused}"
    );
    // The refusal says how the committee comes to exist.
    assert!(
        refused.to_string().contains("`senate join fresh-work`"),
        "{refused}"
    );

    let join = || {
        let mut cmd = tokio::process::Command::new(BIN);
        testenv::isolate_async(&mut cmd, h.dir.path());
        cmd.args(["join", "fresh-work"])
            .current_dir(&project)
            .env("SENATE_HOME", h.paths.home());
        cmd
    };
    let out = join().output().await.unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{said}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        said.contains("Opened committee fresh-work on the server"),
        "{said}"
    );
    let opened = h.server.events("fresh-work");
    assert_eq!(opened.len(), 1, "{opened:#?}");
    assert_eq!(opened[0].kind, senate_core::Kind::Note);
    assert_eq!(opened[0].body, "alice opened committee fresh-work");
    assert_eq!(opened[0].from, common::person("alice"), "from the person");

    // Joining again posts nothing more.
    let out = join().output().await.unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(said.contains("is already open on the server"), "{said}");
    assert_eq!(h.server.events("fresh-work").len(), 1);

    let spawned: SpawnReply = call(&h, &spawn).await;
    assert_eq!(spawned.committee, fresh);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_lists_stops_by_name_and_prunes_an_orphan() {
    let (mut h, root) = one_hosted_session().await;
    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(reply.rows.len(), 1, "{reply:?}");
    let row = &reply.rows[0];
    assert_eq!(row.state, ipc::HostState::Running);
    assert_eq!(row.committee.as_ref(), Some(&committee()));
    assert!(row.tty.exists(), "the attach socket: {}", row.tty.display());
    assert!(row.started_at.is_some());
    assert!(reply.orphans.is_empty());
    let (ok, listed) = senate(&h, &["session", "list"]).await;
    assert!(ok, "{listed}");
    assert!(
        listed.contains(&row.display_name(false)) && listed.contains("running"),
        "{listed}"
    );

    // A host that no session owns: started by hand under the same home.
    let orphan = senate_core::EventId::new();
    std::fs::create_dir_all(h.paths.home().join("hosts").join(orphan.to_string())).unwrap();
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, h.dir.path());
    cmd.args(["session-host", &orphan.to_string(), "claude"])
        .arg(h.dir.path())
        .args([CLAUDE_ID, "--program"])
        .arg(h.dir.path().join("fixture-claude"))
        .env("SENATE_HOME", h.paths.home())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut host = cmd.spawn().unwrap();
    let ready = tokio::time::timeout(TIMEOUT, host.stdout.as_mut().unwrap().read_u8())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ready, 1);
    host.stdin.take().unwrap().write_all(&[1]).await.unwrap();
    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(reply.orphans, vec![orphan.clone()]);

    let (ok, pruned) = senate(&h, &["session", "prune"]).await;
    assert!(ok, "{pruned}");
    assert!(
        pruned.contains(&format!("stopped orphaned host {orphan}")),
        "{pruned}"
    );
    let _ = tokio::time::timeout(TIMEOUT, host.wait()).await.unwrap();
    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert!(reply.orphans.is_empty());
    assert!(
        !h.paths
            .home()
            .join("hosts")
            .join(orphan.to_string())
            .exists()
    );
    assert_eq!(
        reply.rows[0].state,
        ipc::HostState::Running,
        "prune leaves owned hosts"
    );

    // Stop by name, as listed; nobody typed into it, so no --force.
    let (ok, stopped) = senate(&h, &["session", "stop", &row.label()]).await;
    assert!(ok, "{stopped}");
    assert!(
        stopped.contains(&format!("stopped {}", row.label())),
        "{stopped}"
    );
    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(reply.rows[0].state, ipc::HostState::Stopped, "{reply:?}");
    let (ok, again) = senate(&h, &["session", "stop", &row.label()]).await;
    assert!(
        !ok && again.contains("no running hosted session"),
        "{again}"
    );
    none_left_under(&root, Duration::from_secs(5)).await;
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_without_a_name_picks_from_the_running_sessions() {
    let (mut h, root) = one_hosted_session().await;
    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    // Named as `senate session list` names it.
    let label = reply.rows[0].display_name(false);
    let open = || {
        let mut cmd = tokio::process::Command::new(BIN);
        testenv::isolate_async(&mut cmd, h.dir.path());
        cmd.arg("attach")
            .env("SENATE_HOME", h.paths.home())
            .kill_on_drop(true);
        let (pty, pts) = pty_process::open().unwrap();
        pty.resize(pty_process::Size::new(24, 80)).unwrap();
        let child = pty_process::Command::from(cmd).spawn(pts).unwrap();
        let (output, input) = pty.into_split();
        (child, output, input)
    };

    // Cancelled: nothing attaches.
    let (mut child, mut output, mut input) = open();
    tokio::time::timeout(TIMEOUT, async {
        wait_terminal_output(&mut output, b"Attach to which session?").await;
    })
    .await
    .unwrap();
    input.write_all(b"\x1b").await.unwrap();
    assert!(
        tokio::time::timeout(TIMEOUT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );

    // Enter on the one listed attaches to it: the attach asks the terminal
    // for its colours, then Ctrl-] detaches.
    let (mut child, mut output, mut input) = open();
    tokio::time::timeout(TIMEOUT, async {
        wait_terminal_output(&mut output, label.as_bytes()).await;
        input.write_all(b"\r").await.unwrap();
        wait_terminal_output(&mut output, b"\x1b[c").await;
        input
            .write_all(b"\x1b]11;rgb:efef/f1f1/f5f5\x1b\\\x1b[?62;22c")
            .await
            .unwrap();
    })
    .await
    .unwrap();
    // Attached once it has the answer; then Ctrl-] detaches.
    tokio::time::sleep(Duration::from_millis(500)).await;
    input.write_all(b"\x1d").await.unwrap();
    assert!(
        tokio::time::timeout(TIMEOUT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    h.stop().await;
    drop(h);
    none_left_under(&root, Duration::from_secs(5)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bare_alias_on_several_committees_opens_the_picker_on_a_terminal() {
    let (mut h, root) = one_hosted_session().await;
    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    let primary = reply.rows[0].primary.clone();
    {
        let mut inner = h.server.state.inner.lock().unwrap();
        inner
            .aliases
            .set(&committee(), path("reviewer"), primary.clone())
            .unwrap();
        inner
            .aliases
            .set(
                &senate_core::CommitteeId::new("other").unwrap(),
                path("reviewer"),
                path("codex"),
            )
            .unwrap();
    }

    // Not on a terminal: an error that lists them to name one.
    let (ok, text) = senate(&h, &["attach", "reviewer"]).await;
    assert!(!ok, "{text}");
    assert!(
        text.contains("reviewer is an alias on several committees"),
        "{text}"
    );
    assert!(
        text.contains("refund-v2::reviewer") && text.contains("other::reviewer"),
        "{text}"
    );

    // On a terminal: the picker, the hosted one described, the other not.
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, h.dir.path());
    cmd.args(["attach", "reviewer"])
        .env("SENATE_HOME", h.paths.home())
        .kill_on_drop(true);
    let (pty, pts) = pty_process::open().unwrap();
    pty.resize(pty_process::Size::new(24, 100)).unwrap();
    let mut child = pty_process::Command::from(cmd).spawn(pts).unwrap();
    let (mut output, mut input) = pty.into_split();
    tokio::time::timeout(TIMEOUT, async {
        // The prompt, then each choice: the other committee's ends its line
        // saying it is not hosted here.
        wait_terminal_output(&mut output, b"not hosted here").await;
    })
    .await
    .unwrap();
    input.write_all(b"\x1b").await.unwrap();
    let status = tokio::time::timeout(TIMEOUT, child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(!status.success(), "cancelled");
    h.stop().await;
    drop(h);
    none_left_under(&root, Duration::from_secs(5)).await;
}

/// Offline, `senate join` still binds the worktree, and says when the
/// committee will be opened on the server instead of failing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joining_offline_binds_and_says_when_the_committee_opens() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let home = dir.path().join("senate");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, dir.path());
    let out = cmd
        .args(["join", "fresh-work"])
        .current_dir(&work)
        .env("SENATE_HOME", &home)
        .output()
        .await
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{said}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(said.contains("Bound"), "{said}");
    assert!(
        said.contains(
            "committee fresh-work is not open there yet: it opens the next time a session starts \
             there, or when you run `senate join fresh-work` again"
        ),
        "{said}"
    );
    assert_eq!(
        std::fs::read_to_string(work.join(".senate/committee")).unwrap(),
        "fresh-work\n"
    );
}

/// A message for a stopped hosted senator waits; once `senate session resume`
/// brings it back and its terminal reports in, it is pushed into the
/// session's inbox with nothing new arriving for it, not left as start
/// context in a conversation nobody is typing in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mail_held_while_stopped_is_pushed_once_restored() {
    use senate_bridge::ipc::{HookEvent, HookReply, StopReply};
    use senate_core::{Address, Kind, NewEvent};

    let fixture = HostedClaude::launch(false).await;
    let h = &fixture.h;
    let native = fixture.seat.session_id.clone();
    let report = |pid: u32, event, source, inbox: &common::FakeInbox| {
        let mut hook = fixture.hook(&native, event, source, Some(pid), &[pid]);
        let Request::SessionHook(report) = &mut hook else {
            unreachable!()
        };
        report.socket = Some(inbox.path.clone());
        hook
    };
    let first = common::FakeInbox::bind(h.dir.path().join("first-inbox.sock"));
    let _: HookReply = call(
        h,
        &report(fixture.pid(), HookEvent::UserPromptSubmit, None, &first),
    )
    .await;

    let _: StopReply = call(
        h,
        &Request::Stop {
            session: Default::default(),
            senator: fixture.seat.senator.clone().into(),
            cleanup_worktree: false,
            force: false,
        },
    )
    .await;
    // Its Claude Code is gone with the terminal.
    std::fs::remove_file(&first.path).unwrap();
    drop(first);
    let body = "a note for the stopped senator";
    h.server.append(
        NewEvent::new(
            committee(),
            Kind::Note,
            Address::senior(&h.config.person),
            body,
        )
        .to(Address::senator(&fixture.seat.senator)),
    );
    let restored: SpawnReply = call(
        h,
        &Request::Restore {
            session: Default::default(),
            senator: path("seat-fixture").into(),
            model: Default::default(),
        },
    )
    .await;
    assert_eq!(restored, fixture.seat);
    let terminal: PathBuf = call(h, &HostedClaude::attach_request()).await;
    let pid: u32 = std::fs::read_to_string(terminal.with_file_name("owner"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // The resumed terminal reports in, as Claude Code does on resume.
    let inbox = common::FakeInbox::bind(h.dir.path().join("restored-inbox.sock"));
    let started: HookReply = call(
        h,
        &report(pid, HookEvent::SessionStart, Some("resume"), &inbox),
    )
    .await;
    // Not as hook context: a resumed hosted terminal is idle, and nothing
    // would act on it until something new arrived.
    assert!(
        !started.context.unwrap_or_default().contains(body),
        "not left in the idle session's start context"
    );
    // Pushed into its inbox, which starts a turn.
    eventually(
        "the held note pushed into the restored session",
        TIMEOUT,
        || {
            inbox
                .messages()
                .into_iter()
                .find(|text| text.contains(body))
        },
    )
    .await;
    rustix::process::kill_process_group(
        rustix::process::Pid::from_raw(pid as i32).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    drop(fixture);
}

/// The hosted agy was given session settings that trust its directory,
/// by its real path, and nothing else.
fn agy_trusts_only(args: &[String], project: &std::path::Path) {
    let at = args
        .iter()
        .position(|a| a == "--settings")
        .expect("--settings");
    let settings: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&args[at + 1]).unwrap()).unwrap();
    let real = std::fs::canonicalize(project).unwrap();
    assert_eq!(
        settings,
        serde_json::json!({ "trustedWorkspaces": [real], "permissions":{"allow":["mcp(senate/*)"]} }),
        "{args:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hosted_agy_names_its_conversation_through_its_first_hook_and_resumes_it() {
    use senate_bridge::ipc::StopReply;
    use senate_bridge::session::Runtime;

    let mut h = Harness::new().await;
    h.config.hosted_session_limit = Some(1);
    // As installed: a hosted agy's hooks need no `[hooks]` opt-in.
    h.config.hooks = Default::default();
    h.dir = tempfile::tempdir_in("/tmp").unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    h.paths.ensure_home().unwrap();
    let project = h.workdir("agy-hosted", None);
    let conversation = "3f2b8c1e-6d4a-4e7b-9c0d-1a2b3c4d5e6f";
    let fixture = agy_fixture(h.dir.path(), conversation);
    std::fs::write(
        h.paths.config(),
        format!("[agy]\nbin = {:?}\n", fixture.to_str().unwrap()),
    )
    .unwrap();
    h.config.committees.push(committee());
    start(&mut h).await;

    // An effort that is no level at all is refused; one agy lacks would
    // be fitted to the nearest it has.
    let refused = ipc::request::<SpawnReply>(
        &h.socket(),
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Agy),
            profile: None,
            committee: committee(),
            alias: None,
            duty: None,
            cwd: project.clone().into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: HostedModel::new(None, Some("extreme".into()), None),
            machine: None,
        },
        TIMEOUT,
        TIMEOUT,
    )
    .await
    .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("unknown effort \"extreme\"; agy takes: low, medium, high, xhigh, max"),
        "{refused}"
    );

    let request = Request::Spawn {
        remote_caller: None,
        attempt_id: None,
        session: Default::default(),
        runtime: Some(HostedRuntime::Agy),
        profile: None,
        committee: committee(),
        alias: Some(path("triage")),
        duty: None,
        cwd: project.clone().into(),
        chair: false,
        secretary: false,
        prompt: None,
        model: HostedModel::new(Some("flash".into()), Some("high".into()), None),
        machine: None,
    };
    let seat: SpawnReply = call(&h, &request).await;
    let key = Runtime::Agy.session_key(conversation);
    assert_eq!(seat.session_id, key);
    assert_eq!(seat.senator.as_str(), format!("agy-{conversation}"));
    let session = h.store().session(&key).unwrap().unwrap();
    assert_eq!(session.runtime, Runtime::Agy);

    let attach_target = Request::Attach {
        senator: path("triage").into(),
    };
    let terminal: PathBuf = call(&h, &attach_target).await;
    let args = hosted_fixture_argv(&terminal, &project, TIMEOUT).await;
    assert!(args[0] == "--prompt-interactive= ", "{args:?}");
    assert!(
        args.contains(&"--model=gemini-3.8-flash-high".to_owned()),
        "{args:?}"
    );
    assert!(
        !args.iter().any(|arg| arg.starts_with("--effort")),
        "{args:?}"
    );
    agy_trusts_only(&args, &project);
    // The hook waited for the launch to publish, then answered as agy
    // takes it: the identity alone. Orientation waits for the real turn.
    let hook = eventually("the fixture's hook output", TIMEOUT, || {
        std::fs::read_to_string(project.join(".fixture-hook")).ok()
    })
    .await;
    let hook: serde_json::Value = serde_json::from_str(&hook).unwrap();
    let identity = hook["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap();
    assert_eq!(
        identity,
        format!("[senate] {} · [senator::agy-{conversation}]", committee())
    );
    assert_eq!(hook["injectSteps"].as_array().unwrap().len(), 1);
    let scope = PathBuf::from(&args[args.iter().position(|a| a == "--add-dir").unwrap() + 1]);
    assert!(scope.starts_with(project.canonicalize().unwrap().join(".senate/runtime/agy")));
    for name in ["hooks.json", "mcp_config.json"] {
        let data = std::fs::read_to_string(scope.join(".agents").join(name)).unwrap();
        assert!(
            data.contains("--home") && data.contains(h.paths.home().to_str().unwrap()),
            "{data}"
        );
    }
    eventually("terminate and stop bootstrap", TIMEOUT, || {
        project.join(".fixture-ended").exists().then_some(())
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(project.join(".fixture-terminate"))
            .unwrap()
            .trim(),
        r#"{"terminationBehavior":"terminate"}"#
    );
    assert_eq!(
        std::fs::read_to_string(project.join(".fixture-ended")).unwrap(),
        ""
    );

    let _: StopReply = call(
        &h,
        &Request::Stop {
            session: Default::default(),
            senator: path("triage").into(),
            cleanup_worktree: false,
            force: true,
        },
    )
    .await;
    assert!(!scope.exists());
    let restored: SpawnReply = call(
        &h,
        &Request::Restore {
            session: Default::default(),
            senator: path("triage").into(),
            model: HostedModel::default(),
        },
    )
    .await;
    assert_eq!(restored.session_id, key);
    assert_eq!(restored.senator, seat.senator);
    let terminal: PathBuf = call(&h, &attach_target).await;
    let args = hosted_fixture_argv(&terminal, &project, TIMEOUT).await;
    assert_eq!(args[0], format!("--conversation={conversation}"));
    assert!(
        args.contains(&"--model=gemini-3.8-flash-high".to_owned()),
        "{args:?}"
    );
    agy_trusts_only(&args, &project);
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hosted_agy_that_never_names_its_conversation_is_rolled_back() {
    let mut h = Harness::new().await;
    h.config.hosted_session_limit = Some(1);
    h.dir = tempfile::tempdir_in("/tmp").unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    h.paths.ensure_home().unwrap();
    let project = h.workdir("agy-silent", None);
    let scope_parent = project.join(".senate/runtime");
    // agy without Senate's hooks: it runs, but no hook names it.
    let fixture = h.dir.path().join("silent-agy");
    std::fs::write(&fixture, "#!/bin/sh\nif [ \"$1\" = --help ]; then echo '--settings --add-dir --prompt-interactive --conversation'; exit; fi\nwhile IFS= read -r line; do :; done\n").unwrap();
    std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        h.paths.config(),
        format!("[agy]\nbin = {:?}\n", fixture.to_str().unwrap()),
    )
    .unwrap();
    h.config.committees.push(committee());
    common::native_agy_profile(&h);
    start(&mut h).await;
    let error = ipc::request::<SpawnReply>(
        &h.socket(),
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Agy),
            profile: None,
            committee: committee(),
            alias: None,
            duty: None,
            cwd: project.into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
            machine: None,
        },
        TIMEOUT,
        Duration::from_secs(30),
    )
    .await
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("no verified agy conversation ID"),
        "{error}"
    );
    assert!(h.store().all_sessions().unwrap().is_empty());
    let hosts = h.paths.home().join("hosts");
    eventually("the unnamed host removed", TIMEOUT, || {
        std::fs::read_dir(&hosts)
            .map_or(true, |mut entries| entries.next().is_none())
            .then_some(())
    })
    .await;
    assert!(!scope_parent.exists());
    h.stop().await;
}

/// A stand-in for agy that takes turns: every line typed into it (but
/// `paint`, `q` and `spin`) is recorded in `.fixture-typed` and, unless
/// `.fixture-hold` exists, starts a turn as agy's does: its PreInvocation
/// hook (output appended to `.fixture-prompts`), then its Stop hook, again
/// while Stop says to go on. It ends its seed turn the same way. `spin`
/// makes it write to its terminal, as a running turn does, until
/// `.fixture-spin` is removed.
const AGY_SWITCHED: &str = "a9d49af4-cc85-445f-9f85-e80aae712e71";

fn agy_turn_fixture(dir: &std::path::Path, conversation: &str) -> PathBuf {
    let fixture = dir.join("fixture-agy-turns");
    std::fs::write(
        &fixture,
        format!(
            r#"#!/bin/sh
case "$1" in
    --help) echo '--settings --add-dir --prompt-interactive --conversation'; exit ;;
    --prompt-interactive=?*) conversation={conversation} ;;
    --conversation=?*) conversation="${{1#--conversation=}}" ;;
    *) exit 64 ;;
esac
# This fixture has no MCP process. Simulate completed discovery.
rm -f "$SENATE_HOME/hosts/$SENATE_HOSTED_AGY/agy-mcp-pending"
input() {{ printf '{{"conversationId":"%s","cwd":"%s"}}' "$conversation" "$PWD"; }}
stop() {{ input | {BIN:?} hook stop --runtime agy; }}
turn() {{
    while :; do
        input | {BIN:?} hook user-prompt-submit --runtime agy >> .fixture-prompts
        printf '\n' >> .fixture-prompts
        [ -n "$(stop)" ] || break
    done
    printf 'stop\n' >> .fixture-stops
}}
case "$1" in
    --conversation=*)
        stty -icanon -echo
        printf 'New features\r\nEsc to dismiss\r\n'
        dd bs=1 count=1 of=.fixture-dismiss 2>/dev/null
        stty sane
        printf '\033[2J\033[H'
        ;;
esac
input | {BIN:?} hook session-start --runtime agy > /dev/null
case "$1" in
    --prompt-interactive=*)
        while [ -e .hold-pre ]; do sleep 0.02; done
        printf '{{"conversationId":"%s","cwd":"%s","lastUserInput":" ","invocationNum":0}}' "$conversation" "$PWD" | {BIN:?} hook user-prompt-submit --runtime agy > .fixture-bootstrap
        while [ -e .hold-stop ]; do sleep 0.02; done
        stop > .bootstrap-stop; printf 'stop\n' >> .fixture-stops ;;
esac
while IFS= read -r line; do
    case "$line" in
        paint) printf 'fixture TUI\n' ;;
        q) exit 0 ;;
        new-context|resume-context)
            case "$line" in
                new-context) conversation={AGY_SWITCHED} ;;
                resume-context) conversation={conversation} ;;
            esac
            input | {BIN:?} hook session-start --runtime agy > .fixture-switch.tmp
            mv .fixture-switch.tmp .fixture-switch
            ;;
        check-process)
            {BIN:?} stats > .fixture-guard.tmp 2>&1
            mv .fixture-guard.tmp .fixture-guard
            ;;
        spin)
            # A running turn keeps repainting until `.fixture-spin` is gone.
            : > .fixture-spin
            (while [ -e .fixture-spin ]; do printf '.'; sleep 0.2; done) &
            ;;
        *)
            printf '%s\n' "$line" >> .fixture-typed
            [ -e .fixture-hold ] || turn
            ;;
    esac
done
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o700)).unwrap();
    fixture
}

async fn hosted_agy_for_switch() -> (Harness, SpawnReply, PathBuf) {
    let mut h = Harness::new().await;
    h.dir = tempfile::tempdir_in("/tmp").unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    h.paths.ensure_home().unwrap();
    let project = h.workdir("agy-switch", None);
    let old = "7c1d2e3f-4a5b-4c6d-8e9f-0a1b2c3d4e5f";
    let fixture = agy_turn_fixture(h.dir.path(), old);
    std::fs::write(
        h.paths.config(),
        format!("[agy]\nbin = {:?}\n", fixture.to_str().unwrap()),
    )
    .unwrap();
    h.config.committees.push(committee());
    common::native_agy_profile(&h);
    start(&mut h).await;
    let seat: SpawnReply = call(
        &h,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Agy),
            profile: None,
            committee: committee(),
            alias: Some(path("switcher")),
            duty: None,
            cwd: project.clone().into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
            machine: None,
        },
    )
    .await;
    let api = senate_bridge::client::ApiClient::new(&h.config.server_url, &h.config.token).unwrap();
    api.set_chair(&committee(), &seat.senator).await.unwrap();
    (h, seat, project)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_agy_session_start_moves_the_conversation_and_can_resume_the_previous_id() {
    let (mut h, seat, project) = hosted_agy_for_switch().await;
    let before: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    let original = before
        .rows
        .iter()
        .find(|row| row.session_id == seat.session_id)
        .unwrap();

    // A real in-terminal SessionStart, from a child of the fixture TUI.
    attach(&h, "switcher", b"new-context\r\x1d").await;
    let new = format!("agy:{AGY_SWITCHED}");
    eventually("the published conversation changed", TIMEOUT, || {
        let row = h.store().session(&new).unwrap()?;
        (row.agent == seat.senator && project.join(".fixture-switch").exists()).then_some(())
    })
    .await;
    let after: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    let current = after.rows.iter().find(|row| row.session_id == new).unwrap();
    assert_eq!(current.host_id, original.host_id);
    assert_eq!(current.alias, original.alias);
    assert!(current.chair);
    assert!(
        after
            .rows
            .iter()
            .all(|row| row.session_id != seat.session_id)
    );
    assert!(
        h.store()
            .session(&seat.session_id)
            .unwrap()
            .is_some_and(|s| !s.is_live())
    );
    let history: ipc::SessionHistoryReply = call(
        &h,
        &Request::SessionHistory {
            committee: Some(committee()),
            before: None,
            limit: None,
        },
    )
    .await;
    assert!(
        history
            .rows
            .iter()
            .any(|row| row.session_id == seat.session_id)
    );
    let old = ipc::request::<ipc::AttachInfo>(
        &h.socket(),
        &Request::AttachInfo {
            target: ipc::AttachTarget::Session {
                session_id: seat.session_id.clone(),
            },
        },
        TIMEOUT,
        TIMEOUT,
    )
    .await;
    assert!(
        matches!(old, Err(ipc::ClientError::Remote(error)) if error.code == ipc::codes::NO_SESSION)
    );
    let tty: PathBuf = call(
        &h,
        &Request::Attach {
            senator: seat.senator.clone().into(),
        },
    )
    .await;
    assert_eq!(
        tty.canonicalize().unwrap(),
        original.tty.canonicalize().unwrap()
    );
    attach(&h, "switcher", b"check-process\r\x1d").await;
    let guarded = eventually("the process-tree check", TIMEOUT, || {
        std::fs::read_to_string(project.join(".fixture-guard")).ok()
    })
    .await;
    assert!(guarded.contains("process tree"));
    assert!(guarded.contains(seat.senator.as_str()));
    // An ordinary turn on the switched conversation must clear Working on Stop
    // so the next queued message wakes the terminal promptly.
    attach(&h, "switcher", b"after-switch\r\x1d").await;
    eventually("switched turn stopped", TIMEOUT, || {
        (std::fs::read_to_string(project.join(".fixture-stops"))
            .unwrap_or_default()
            .lines()
            .count()
            >= 2)
            .then_some(())
    })
    .await;
    note_to(&h, &seat, "note after conversation switch");
    eventually(
        "wake delivered after conversation switch Stop",
        Duration::from_secs(10),
        || {
            std::fs::read_to_string(project.join(".fixture-prompts"))
                .unwrap_or_default()
                .contains("note after conversation switch")
                .then_some(())
        },
    )
    .await;
    attach(&h, "switcher", b"resume-context\r\x1d").await;
    eventually("the old conversation was resumed", TIMEOUT, || {
        h.store()
            .session(&seat.session_id)
            .unwrap()
            .filter(|s| s.is_live())
    })
    .await;
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repair_a_legacy_hosted_agy_split_preserves_each_seats_authority_and_queue() {
    use senate_bridge::{
        agent::AgentSource,
        session::{CommitteeSource, Runtime},
        state::SessionUpsert,
    };
    use senate_core::{Address, Kind, NewEvent};
    let (mut h, old, project) = hosted_agy_for_switch().await;
    let before: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    let host = &before.rows[0];
    let child: u32 = std::fs::read_to_string(host.tty.parent().unwrap().join("owner"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let native = format!("agy:{AGY_SWITCHED}");
    let selected = path(&format!("agy-{AGY_SWITCHED}"));
    // The exact split shape produced by the older bridge.
    h.store()
        .upsert_session(&SessionUpsert {
            session_id: native.clone(),
            cwd: project,
            git_root: None,
            branch: None,
            inferred_committee: Some((committee(), CommitteeSource::Join)),
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            ancestor_pids: vec![child],
            runtime: Runtime::Agy,
            agent: selected.clone(),
            agent_source: AgentSource::Session,
        })
        .unwrap();
    let client =
        senate_bridge::client::ApiClient::new(&h.config.server_url, &h.config.token).unwrap();
    client
        .set_alias(&selected, &path("selected-seat"), Some(&committee()), false)
        .await
        .unwrap();
    client.set_chair(&committee(), &selected).await.unwrap();
    assert_eq!(
        h.store().agy_host_splits(&h.paths).unwrap(),
        [(old.senator.clone(), selected.clone())]
    );
    let change = Request::RebindHost {
        host: host.host_id.to_string(),
        to: selected.clone().into(),
    };
    let denied = ipc::request::<ipc::RebindHostReply>(&h.socket(), &change, TIMEOUT, TIMEOUT).await;
    assert!(matches!(denied, Err(ipc::ClientError::Remote(_))));
    // A reported PID is a hint. A request from outside the terminal cannot
    // use that PID as proof.
    let forged = serde_json::from_value::<ipc::HookReport>(serde_json::json!({
        "event":"session_start","runtime":"agy","session_id":native,"cwd":h.dir.path(),
        "ancestor_pids":[child],"host":host.host_id,
    }))
    .unwrap();
    let denied = ipc::request::<ipc::HookReply>(
        &h.socket(),
        &Request::SessionHook(forged),
        TIMEOUT,
        TIMEOUT,
    )
    .await;
    assert!(
        matches!(denied, Err(ipc::ClientError::Remote(error)) if error.message.contains("not inside"))
    );

    attach(&h, "switcher", b"new-context\r\x1d").await;
    eventually("the verified conflicting hook returned", TIMEOUT, || {
        host.tty
            .parent()
            .unwrap()
            .join("unbound-context")
            .exists()
            .then_some(())
    })
    .await;
    {
        let item = h.server.append_silently(
            NewEvent::new(
                committee(),
                Kind::Question,
                Address::senior(&h.config.person),
                "undelivered work",
            )
            .to(Address::senator(&old.senator)),
        );
        h.store().enqueue(&old.senator, &item).unwrap();
        h.store()
            .hold_pending_for_hooks(
                &[(old.senator.clone(), committee(), item.seq)],
                &old.session_id,
                h.store()
                    .session(&old.session_id)
                    .unwrap()
                    .unwrap()
                    .incarnation,
            )
            .unwrap();
        let repaired = call::<ipc::RebindHostReply>(&h, &change).await;
        assert_eq!(repaired.session_id, native);
        assert_eq!(repaired.current, selected);
        assert_eq!(repaired.undelivered, 1);
        let listed: ipc::SessionsReply = call(&h, &Request::Sessions).await;
        let row = listed
            .rows
            .iter()
            .find(|row| row.session_id == repaired.session_id)
            .unwrap();
        assert_eq!(row.alias, Some(path("selected-seat")));
        assert_eq!(
            client.chair(&committee()).await.unwrap().chair,
            Some(selected.clone())
        );
        assert_eq!(repaired.threads[0].seq, item.seq);
        assert_eq!(
            h.store()
                .item(&old.senator, &committee(), item.seq)
                .unwrap()
                .unwrap()
                .session_id,
            None
        );
        assert!(h.store().agy_host_splits(&h.paths).unwrap().is_empty());
        let stopped = ipc::request::<ipc::StopReply>(
            &h.socket(),
            &Request::Stop {
                session: Default::default(),
                senator: old.senator.clone().into(),
                cleanup_worktree: false,
                force: true,
            },
            TIMEOUT,
            TIMEOUT,
        )
        .await;
        assert!(
            matches!(stopped,Err(ipc::ClientError::Remote(error)) if error.code == ipc::codes::NO_SESSION)
        );
        attach(&h, selected.as_str(), b"check-process\r\x1d").await;
        let guarded = eventually("the repaired process-tree check", TIMEOUT, || {
            std::fs::read_to_string(before.rows[0].dir.join(".fixture-guard")).ok()
        })
        .await;
        assert!(guarded.contains(selected.as_str()));
        h.stop().await;
    }
}

/// How long the delivery check may take at test speed: a quiet terminal,
/// then its wakes or its bound, each a few seconds ([`fast_timing`]).
const CHECKED: Duration = Duration::from_secs(25);

/// A hosted stand-in agy (`agy_turn_fixture`) on a daemon of its own, its
/// bootstrap over: the harness, its seat and its directory.
async fn idle_hosted_agy(alias: &str) -> (Harness, SpawnReply, PathBuf) {
    start_agy_turns(alias, false).await
}
async fn start_agy_turns(alias: &str, hold: bool) -> (Harness, SpawnReply, PathBuf) {
    let mut h = Harness::new().await;
    h.config.hosted_session_limit = Some(1);
    h.dir = tempfile::tempdir_in("/tmp").unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    h.paths.ensure_home().unwrap();
    let project = h.workdir("agy-idle", None);
    if hold {
        for file in [".hold-pre", ".hold-stop"] {
            std::fs::write(project.join(file), "").unwrap();
        }
    }
    let conversation = "7c1d2e3f-4a5b-4c6d-8e9f-0a1b2c3d4e5f";
    let fixture = agy_turn_fixture(h.dir.path(), conversation);
    std::fs::write(
        h.paths.config(),
        format!("[agy]\nbin = {:?}\n", fixture.to_str().unwrap()),
    )
    .unwrap();
    h.config.committees.push(committee());
    common::native_agy_profile(&h);
    start(&mut h).await;
    let seat: SpawnReply = call(
        &h,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Agy),
            profile: None,
            committee: committee(),
            alias: Some(path(alias)),
            duty: None,
            cwd: project.clone().into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
            machine: None,
        },
    )
    .await;
    if hold {
        return (h, seat, project);
    }
    eventually("the bootstrap ended", TIMEOUT, || {
        std::fs::read_to_string(project.join(".fixture-stops"))
            .is_ok_and(|stops| !stops.is_empty())
            .then_some(())
    })
    .await;
    (h, seat, project)
}

/// A note from the person to `seat`.
fn note_to(h: &Harness, seat: &SpawnReply, body: &str) -> senate_core::Event {
    use senate_core::{Address, Kind, NewEvent};
    h.server.append(
        NewEvent::new(
            committee(),
            Kind::Note,
            Address::senior(&h.config.person),
            body,
        )
        .to(Address::senator(&seat.senator)),
    )
}

/// What the session list says the delivery check knows of `session`.
async fn delivery_of(h: &Harness, session: &str) -> ipc::SessionDelivery {
    let list: ipc::SessionsReply = call(h, &Request::Sessions).await;
    list.rows
        .into_iter()
        .find(|row| row.session_id == session)
        .expect("the hosted session is listed")
        .delivery
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_hosted_agy_is_woken_a_bounded_number_of_times_and_never_over_a_person() {
    use senate_bridge::ipc::SessionActivity;
    use senate_core::Address;

    let (mut h, seat, project) = idle_hosted_agy("idler").await;
    let agent = seat.senator.as_str();
    let read = |name: &str| std::fs::read_to_string(project.join(name)).unwrap_or_default();
    let typed = || read(".fixture-typed");
    let wakes = || {
        typed()
            .lines()
            .filter(|l| *l == "[senate] new messages")
            .count()
    };
    let note = |body: &str| note_to(&h, &seat, body);

    // Idle with something waiting: one wake, and its prompt hook takes it.
    note("first note for the idle agy");
    eventually("the first wake delivered", CHECKED, || {
        read(".fixture-prompts")
            .contains("first note for the idle agy")
            .then_some(())
    })
    .await;
    assert_eq!(typed(), "[senate] new messages\n");
    // Its turn ends idle: what arrives from here on is a new batch.
    let turns = || read(".fixture-stops").lines().count();
    eventually("the woken turn ended", TIMEOUT, || {
        (turns() == 2).then_some(())
    })
    .await;

    // A new batch, and this time the agy takes no turn however it is
    // woken. It is woken three times and no more; then the person who
    // wrote and the Speaker (no chair here) are told, in the note's thread.
    std::fs::write(project.join(".fixture-hold"), "").unwrap();
    let second = note("second note");
    let stuck = eventually("the sender is told", CHECKED, || {
        h.delivery_notes("stuck").into_iter().next()
    })
    .await;
    assert_eq!(wakes(), 4, "one answered, three not: {}", typed());
    assert_eq!(stuck.from, Address::senator(&seat.senator));
    assert_eq!(stuck.kind, senate_core::Kind::Note);
    assert_eq!(stuck.thread, Some(second.seq));
    // To its sender, who chairs this committee: told once.
    assert_eq!(stuck.to, [Address::senior(&h.config.person)]);
    assert!(
        stuck
            .body
            .contains(&format!("has not taken in seq {}", second.seq))
            && stuck.body.contains("did not respond to 3 wake attempts")
            && stuck.body.contains(&format!("senate attach {agent}")),
        "{}",
        stuck.body
    );
    // The note is posted first and the item marked right after it.
    eventually("the item is marked stuck", TIMEOUT, || {
        (h.reach_of(agent, second.seq.0) == Some(("queued", true))).then_some(())
    })
    .await;
    // What comes next is not typed for again; its sender is told as well,
    // and the note that says so is never itself reported.
    let third = note("third note");
    eventually("the third note's sender is told", CHECKED, || {
        (h.delivery_notes("stuck").len() == 2).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(wakes(), 4, "{}", typed());
    assert_eq!(h.delivery_notes("stuck").len(), 2);
    assert!(!read(".fixture-prompts").contains("third note"));
    let listed = delivery_of(&h, &seat.session_id).await;
    assert_eq!(listed.activity, Some(SessionActivity::NotResponding));
    assert_eq!((listed.waiting, listed.stuck), (2, true));

    // A person types a prompt and that turn takes what waited: one note
    // per thread says it got through. The host's quiet period starts with
    // those keys. The turn and hooks can use part or all of it before the
    // fourth note arrives.
    std::fs::remove_file(project.join(".fixture-hold")).unwrap();
    let typed_at = std::time::Instant::now();
    attach(&h, "idler", b"prompt\r\x1d").await;
    eventually("the person's turn took the waiting notes", TIMEOUT, || {
        read(".fixture-prompts")
            .contains("third note")
            .then_some(())
    })
    .await;
    eventually("the person's turn ended", TIMEOUT, || {
        (turns() == 3).then_some(())
    })
    .await;
    let through = eventually("the senders are told it got through", CHECKED, || {
        let notes = h.delivery_notes("through");
        (notes.len() == 2 && h.reach_of(agent, second.seq.0)? == ("injected", false))
            .then_some(notes)
    })
    .await;
    assert_eq!(through[0].thread, Some(second.seq));
    assert_eq!(through[1].thread, Some(third.seq));
    assert!(
        through[0]
            .body
            .ends_with(&format!("has now taken seq {} at its prompt.", second.seq)),
        "{}",
        through[0].body
    );
    assert_eq!(h.reach_of(agent, second.seq.0), Some(("injected", false)));
    let listed = delivery_of(&h, &seat.session_id).await;
    assert_eq!((listed.waiting, listed.stuck), (0, false));
    // It answered: wakes count from nothing again.
    note("fourth note");
    eventually("the fourth note is delivered by a wake", CHECKED, || {
        read(".fixture-prompts")
            .contains("fourth note")
            .then_some(())
    })
    .await;
    assert_eq!(wakes(), 5, "{}", typed());
    assert!(typed_at.elapsed() >= fast_timing().check.wake_quiet);
    eventually("the fifth turn ended", TIMEOUT, || {
        (turns() == 4).then_some(())
    })
    .await;

    // A person leaves half a line in the prompt: nothing is typed onto it,
    // however long it sits there, and past the bound the sender is told
    // why. Once they clear it, the wake comes.
    attach(&h, "idler", b"dra\x1d").await;
    let fifth = note("fifth note");
    let told = eventually("the sender is told of the draft", CHECKED, || {
        h.delivery_notes("stuck").into_iter().nth(2)
    })
    .await;
    assert_eq!(told.thread, Some(fifth.seq));
    assert!(
        told.body.contains("left text unsent in its input")
            && told.body.contains("Senate does not type over it"),
        "{}",
        told.body
    );
    assert_eq!(wakes(), 5, "typed onto a draft: {}", typed());
    attach_typing(&h, "idler", false, b"\x15\x1d").await;
    eventually("the wake once the draft is cleared", CHECKED, || {
        read(".fixture-prompts")
            .contains("fifth note")
            .then_some(())
    })
    .await;
    assert_eq!(wakes(), 6, "{}", typed());
    assert!(
        !typed().contains("dra"),
        "the draft was submitted: {}",
        typed()
    );
    eventually("the sender is told the fifth got through", CHECKED, || {
        (h.delivery_notes("through").len() == 3).then_some(())
    })
    .await;
    let _: ipc::PauseReply = call(
        &h,
        &Request::Pause {
            senator: seat.senator.clone().into(),
            force: true,
            timeout_secs: Some(0),
        },
    )
    .await;
    note("backlog while paused");
    let _: ipc::ResumeReply = call(
        &h,
        &Request::Resume {
            senator: seat.senator.clone().into(),
        },
    )
    .await;
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let list: ipc::SessionsReply = call(&h, &Request::Sessions).await;
            if list.rows.iter().any(|row| {
                row.session_id == seat.session_id
                    && row.prompt.as_ref().is_some_and(|prompt| prompt.screen)
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the resumed agy's dismissal overlay appeared in session list");
    attach_typing(&h, "idler", false, b"\x1b\x1d").await;
    eventually("the viewer dismissed the overlay", TIMEOUT, || {
        (read(".fixture-dismiss") == "\x1b").then_some(())
    })
    .await;
    eventually(
        "resumed without a seed turn and received the backlog",
        CHECKED,
        || {
            read(".fixture-prompts")
                .contains("backlog while paused")
                .then_some(())
        },
    )
    .await;
    h.stop().await;
}

/// For Claude Code the push into its inbox is the first move. When its own
/// transcript shows the message, that is the end of it: seen, nothing typed.
/// Only a push the transcript never shows is followed by the wake line, the
/// message offered again and marked as sent again; three wakes unanswered
/// and its sender is told; when the transcript shows it at last, told again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hosted_claude_is_typed_into_only_when_its_transcript_never_shows_a_push() {
    use senate_bridge::ipc::{HookEvent, HookReply, SessionActivity};
    use std::io::Write as _;

    let mut fixture = HostedClaude::launch(false).await;
    let h = &fixture.h;
    let pid = fixture.pid();
    let native = fixture.seat.session_id.clone();
    let agent = fixture.seat.senator.as_str().to_owned();
    let inbox = common::FakeInbox::bind(h.dir.path().join("fixture-inbox.sock"));
    let transcript = fixture.project.join(format!("{native}.jsonl"));
    std::fs::write(&transcript, "").unwrap();
    let mut hook = fixture.hook(
        &native,
        HookEvent::SessionStart,
        Some("startup"),
        Some(pid),
        &[pid],
    );
    let Request::SessionHook(report) = &mut hook else {
        unreachable!()
    };
    report.socket = Some(inbox.path.clone());
    let _: HookReply = call(h, &hook).await;
    let typed = || std::fs::read_to_string(h.dir.path().join("typed")).unwrap_or_default();
    // Claude Code writes a pushed message into its transcript when it takes
    // it off its queue: a `user` record carrying the text.
    let record = |text: &str| {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        let row = serde_json::json!({
            "type": "user", "isMeta": true, "origin": {"kind": "peer"},
            "timestamp": chrono::Utc::now(),
            "message": {"role": "user",
                "content": format!("Another Claude session sent a message:\n{text}")},
        });
        writeln!(file, "{row}").unwrap();
    };

    // Pushed, and its transcript shows it: seen, and nothing is typed.
    let first = note_to(h, &fixture.seat, "first note for claude");
    let pushed = inbox.wait_messages(1).await;
    assert!(pushed[0].contains("first note for claude"), "{}", pushed[0]);
    assert_eq!(h.reach_of(&agent, first.seq.0), Some(("injected", false)));
    record(&pushed[0]);
    eventually("its transcript shows the first", CHECKED, || {
        (h.reach_of(&agent, first.seq.0)? == ("seen", false)).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(typed(), "", "typed into a Claude that had the message");
    assert_eq!(inbox.messages().len(), 1);
    assert_eq!(delivery_of(h, &native).await.waiting, 0);

    // Pushed, and its transcript never shows it. The wake line follows, and
    // the message is pushed again, saying it is sent again.
    let second = note_to(h, &fixture.seat, "second note for claude");
    let pushed = inbox.wait_messages(2).await;
    assert!(!pushed[1].contains("are sent again"), "{}", pushed[1]);
    let again = eventually("the wake and the second push", CHECKED, || {
        let messages = inbox.messages();
        (typed().contains("[senate] new messages") && messages.len() >= 3)
            .then(|| messages[2].clone())
    })
    .await;
    assert!(
        again.contains("second note for claude") && again.contains("are sent again"),
        "{again}"
    );
    assert!(!again.contains("first note for claude"), "{again}");
    // Three wakes unanswered: its sender is told, once.
    let stuck = eventually("the sender is told", CHECKED, || {
        h.delivery_notes("stuck").into_iter().next()
    })
    .await;
    assert_eq!(stuck.thread, Some(second.seq));
    assert!(
        stuck.body.contains("did not respond to 3 wake attempts"),
        "{}",
        stuck.body
    );
    assert_eq!(
        typed().matches("[senate] new messages").count(),
        3,
        "{}",
        typed()
    );
    let listed = delivery_of(h, &native).await;
    assert_eq!(listed.activity, Some(SessionActivity::NotResponding));
    assert_eq!((listed.waiting, listed.stuck), (1, true));
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(typed().matches("[senate] new messages").count(), 3);
    assert_eq!(h.delivery_notes("stuck").len(), 1);

    // Its transcript shows it at last: its sender is told it was read.
    record(&again);
    let through = eventually("the sender is told it was read", CHECKED, || {
        let note = h.delivery_notes("through").into_iter().next()?;
        (h.reach_of(&agent, second.seq.0)? == ("seen", false)).then_some(note)
    })
    .await;
    assert!(
        through
            .body
            .ends_with(&format!("has now read seq {}.", second.seq)),
        "{}",
        through.body
    );
    assert_eq!(h.reach_of(&agent, second.seq.0), Some(("seen", false)));
    let listed = delivery_of(h, &native).await;
    assert_eq!(listed.activity, Some(SessionActivity::Idle));
    assert_eq!((listed.waiting, listed.stuck), (0, false));
    fixture.h.stop().await;
}

/// Idle is what the terminal shows, not what the daemon remembers of the
/// last hook: an agy that went idle before the daemon restarted is woken
/// for what arrives after it. (It used to wait for a person to type.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_hosted_agy_is_woken_after_a_daemon_restart() {
    let (mut h, seat, project) = idle_hosted_agy("sleeper").await;
    h.stop().await;
    start(&mut h).await;
    let read = |name: &str| std::fs::read_to_string(project.join(name)).unwrap_or_default();
    let note = note_to(&h, &seat, "arrived after the restart");
    eventually("the wake delivered it", CHECKED, || {
        read(".fixture-prompts")
            .contains("arrived after the restart")
            .then_some(())
    })
    .await;
    assert_eq!(read(".fixture-typed"), "[senate] new messages\n");
    assert_eq!(
        h.reach_of(seat.senator.as_str(), note.seq.0),
        Some(("injected", false))
    );
    assert!(h.delivery_notes("stuck").is_empty());
    h.stop().await;
}

/// Hosted agy delivery-stall coverage:
/// 1. Control: normal idle delivery wakes and delivers once.
/// 2. False positives / stale drafts: X10 mouse reports, Kitty Enter after
///    typing, and backspacing all typed characters to empty never stall
///    subsequent idle delivery.
/// 3. True draft protection & recovery: a real unsent draft blocks wake,
///    stays intact, emits an actionable notice, and once cleared resumes
///    delivery automatically and exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_agy_draft_guard_avoids_false_positives_protects_real_drafts_and_recovers() {
    let (mut h, seat, project) = idle_hosted_agy("drafty").await;
    let read = |name: &str| std::fs::read_to_string(project.join(name)).unwrap_or_default();
    let count_in_prompts = |needle: &str| read(".fixture-prompts").matches(needle).count();

    // 1. Control: normal idle delivery works cleanly and once.
    note_to(&h, &seat, "control idle delivery");
    eventually("control idle delivery", CHECKED, || {
        (count_in_prompts("control idle delivery") == 1).then_some(())
    })
    .await;
    assert!(h.delivery_notes("stuck").is_empty());

    // 2a. X10 mouse report while attached must not set a false draft.
    attach(&h, "drafty", b"\x1b[M !\"\x1d").await;
    note_to(&h, &seat, "after x10 mouse");
    eventually("delivery after x10 mouse", CHECKED, || {
        (count_in_prompts("after x10 mouse") == 1).then_some(())
    })
    .await;
    assert!(h.delivery_notes("stuck").is_empty());

    // 2b. Kitty keyboard Enter (\x1b[13u) after typing clears the draft.
    attach(&h, "drafty", b"kitty-submit\x1b[13u\x1d").await;
    note_to(&h, &seat, "after kitty enter");
    eventually("delivery after kitty enter", CHECKED, || {
        (count_in_prompts("after kitty enter") == 1).then_some(())
    })
    .await;
    assert!(h.delivery_notes("stuck").is_empty());

    // 2c. Plain text backspaced all the way back to empty clears the draft.
    attach(&h, "drafty", b"abc\x7f\x7f\x7f\x1d").await;
    note_to(&h, &seat, "after backspace clear");
    eventually("delivery after backspace clear", CHECKED, || {
        (count_in_prompts("after backspace clear") == 1).then_some(())
    })
    .await;
    assert!(h.delivery_notes("stuck").is_empty());

    // 3. A real human draft stays protected, emits an actionable notice, and
    // resumes exactly-once delivery automatically once cleared.
    let typed_before_draft = read(".fixture-typed").lines().count();
    attach(&h, "drafty", b"keep-my-draft\x1d").await;
    let blocked = note_to(&h, &seat, "behind real draft");
    let told = eventually("actionable draft notice", CHECKED, || {
        h.delivery_notes("stuck").into_iter().next()
    })
    .await;
    assert_eq!(told.thread, Some(blocked.seq));
    assert!(
        told.body.contains("left text unsent in its input") && told.body.contains("senate attach"),
        "{}",
        told.body
    );
    assert_eq!(
        read(".fixture-typed").lines().count(),
        typed_before_draft,
        "must never type over or submit a real draft: {}",
        read(".fixture-typed")
    );
    assert_eq!(count_in_prompts("behind real draft"), 0);

    // Clear the draft (Ctrl-U): delivery resumes automatically and exactly once,
    // without submitting the human's draft text.
    attach_typing(&h, "drafty", false, b"\x15\x1d").await;
    eventually("post-clear recovery delivery", CHECKED, || {
        (count_in_prompts("behind real draft") == 1).then_some(())
    })
    .await;
    eventually("recovery notice posted", CHECKED, || {
        (h.delivery_notes("through").len() == 1).then_some(())
    })
    .await;
    assert_eq!(
        count_in_prompts("behind real draft"),
        1,
        "pending delivery must be delivered exactly once"
    );
    assert!(
        !read(".fixture-typed").contains("keep-my-draft"),
        "real draft must never be submitted: {}",
        read(".fixture-typed")
    );
    h.stop().await;
}

/// A session whose TUI keeps writing is in a turn: nothing is typed into
/// it, and it is not reported as stuck. Only work without a pause past the
/// long bound is told, as busy. When the turn ends, the wake comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_hosted_session_is_never_typed_into_and_is_not_called_stuck() {
    use senate_bridge::ipc::SessionActivity;

    let (mut h, seat, project) = idle_hosted_agy("worker").await;
    let read = |name: &str| std::fs::read_to_string(project.join(name)).unwrap_or_default();
    attach(&h, "worker", b"spin\r\x1d").await;
    let note = note_to(&h, &seat, "while it works");
    // Well past the wake's quiet period and the bound for a blocked
    // session: still nothing typed, nobody told.
    tokio::time::sleep(Duration::from_millis(6500)).await;
    assert_eq!(read(".fixture-typed"), "", "typed into a running turn");
    assert!(h.delivery_notes("stuck").is_empty());
    let listed = delivery_of(&h, &seat.session_id).await;
    assert_eq!(listed.activity, Some(SessionActivity::Active));
    assert_eq!((listed.waiting, listed.stuck), (1, false));

    // Past the long bound: one note, and it says busy, not stuck.
    let busy = eventually("the sender is told it is busy", CHECKED, || {
        h.delivery_notes("busy").into_iter().next()
    })
    .await;
    assert_eq!(busy.thread, Some(note.seq));
    assert!(
        busy.body.contains(&format!(
            "is busy and has not taken in seq {} yet",
            note.seq
        )),
        "{}",
        busy.body
    );
    assert_eq!(read(".fixture-typed"), "");
    let listed = delivery_of(&h, &seat.session_id).await;
    assert_eq!(
        (listed.activity, listed.stuck),
        (Some(SessionActivity::Active), false),
        "busy shows as active, not as not responding"
    );
    // Said once, however long the turn goes on.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(h.delivery_notes("busy").len(), 1);

    // The turn ends: the terminal goes quiet and the wake delivers it.
    std::fs::remove_file(project.join(".fixture-spin")).unwrap();
    eventually("the wake after the turn", CHECKED, || {
        read(".fixture-prompts")
            .contains("while it works")
            .then_some(())
    })
    .await;
    assert_eq!(read(".fixture-typed"), "[senate] new messages\n");
    // It was never stuck: nothing more is said of it.
    assert!(h.delivery_notes("stuck").is_empty());
    assert!(h.delivery_notes("through").is_empty());
    h.stop().await;
}

/// An unavailable proxy is recoverable before the first thread is created.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn harness_bootstrap_shared_launch_starts_once_and_retries() {
    let mut h = Harness::new().await;
    h.dir = tempfile::tempdir_in("/tmp").unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    h.paths.ensure_home().unwrap();
    let bin = common::fake_codex::lifecycle_bin(h.dir.path());
    let fake = h.codex();
    std::fs::write(
        h.paths.config(),
        format!("[codex]\nbin = {bin:?}\nhosted_app_server = 'shared'\n"),
    )
    .unwrap();
    h.config.committees.push(committee());
    let cwd = h.workdir("shared", None);
    start(&mut h).await;
    let request = Request::Spawn {
        remote_caller: None,
        attempt_id: None,
        session: Default::default(),
        runtime: Some(HostedRuntime::Codex),
        profile: None,
        committee: committee(),
        alias: None,
        duty: None,
        cwd: cwd.into(),
        chair: false,
        secretary: false,
        prompt: None,
        model: Default::default(),
        machine: None,
    };
    let missing = ipc::request::<SpawnReply>(&h.socket(), &request, TIMEOUT, TIMEOUT)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        missing.contains("senate setup install --yes") && missing.contains("dedicated"),
        "{missing}"
    );
    assert!(!fake.methods().iter().any(|m| m == "thread/start"));
    assert!(!h.dir.path().join("actions").exists());
    common::shared_codex_profile(&h);
    let fail = h.dir.path().join("fail-start");
    std::fs::write(&fail, "").unwrap();
    let error = ipc::request::<SpawnReply>(&h.socket(), &request, TIMEOUT, TIMEOUT)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("fixture start failure"),
        "{error}"
    );
    assert!(!fake.methods().iter().any(|m| m == "thread/start"));
    let actions = h.dir.path().join("actions");
    assert_eq!(std::fs::read_to_string(&actions).unwrap(), "start\n");

    std::fs::remove_file(fail).unwrap();
    let reply: SpawnReply = call(&h, &request).await;
    assert!(reply.session_id.starts_with("hosted-thread-"));
    assert_eq!(std::fs::read_to_string(actions).unwrap(), "start\nstart\n");
    assert_eq!(
        fake.methods()
            .iter()
            .filter(|m| *m == "thread/start")
            .count(),
        1
    );
    h.stop().await;
}

/// As installed (no `[hooks]` opt-in), a hosted Codex thread's hooks are
/// served, and another thread of the same app-server stays out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hosted_codex_threads_hooks_are_served_without_the_unmanaged_opt_in() {
    use senate_bridge::ipc::{HookReply, HookReport};

    let mut h = Harness::new().await;
    h.config.hooks = Default::default();
    h.dir = tempfile::tempdir_in("/tmp").unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    h.paths.ensure_home().unwrap();
    let bin = common::fake_codex::lifecycle_bin(h.dir.path());
    let _fake = h.codex();
    std::fs::write(
        h.paths.config(),
        format!("[codex]\nbin = {bin:?}\nhosted_app_server = 'shared'\n"),
    )
    .unwrap();
    h.config.committees.push(committee());
    let cwd = h.workdir("codex-default", None);
    common::shared_codex_profile(&h);
    start(&mut h).await;
    let seat: SpawnReply = call(
        &h,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Codex),
            profile: None,
            committee: committee(),
            alias: None,
            duty: None,
            cwd: cwd.clone().into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
            machine: None,
        },
    )
    .await;
    let hook = |thread: &str| {
        Request::SessionHook(
            serde_json::from_value::<HookReport>(serde_json::json!({
                "event": "session_start", "runtime": "codex", "source": "startup",
                "session_id": thread, "cwd": cwd,
            }))
            .unwrap(),
        )
    };
    let served: Option<HookReply> = call(&h, &hook(&seat.session_id)).await;
    let served = served.expect("the hosted thread's hook is served");
    assert_eq!(served.session.agent, seat.senator);
    assert!(
        served
            .context
            .as_deref()
            .is_some_and(|text| text.contains("This session is joined")),
        "{served:?}"
    );
    let other: Option<HookReply> = call(&h, &hook("someone-elses-thread")).await;
    assert_eq!(other, None);
    assert!(h.store().session("someone-elses-thread").unwrap().is_none());
    h.stop().await;
}

/// With no Codex app-server running, spawning a hosted Codex says that,
/// and how to start one, instead of a raw socket error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_spawn_without_an_app_server_says_the_daemon_is_not_running() {
    let mut h = Harness::new().await;
    h.dir = tempfile::tempdir_in("/tmp").unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    h.paths.ensure_home().unwrap();
    let fake_codex = h.dir.path().join("fake-codex");
    std::fs::write(&fake_codex, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(
        h.paths.config(),
        format!(
            "[codex]\nbin = {:?}\nlisten = {:?}\n",
            fake_codex.to_str().unwrap(),
            format!("unix://{}", h.dir.path().join("codex.sock").display()),
        ),
    )
    .unwrap();
    h.config.committees.push(committee());
    let project = h.workdir("codex-down", None);
    start(&mut h).await;
    let request = Request::Spawn {
        remote_caller: None,
        attempt_id: None,
        session: Default::default(),
        runtime: Some(HostedRuntime::Codex),
        profile: None,
        committee: committee(),
        alias: None,
        duty: None,
        cwd: project.into(),
        chair: false,
        secretary: false,
        prompt: None,
        model: Default::default(),
        machine: None,
    };
    let error = ipc::request::<SpawnReply>(&h.socket(), &request, TIMEOUT, TIMEOUT)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("no Codex app-server is listening")
            && error.contains("codex app-server daemon bootstrap"),
        "{error}"
    );
    assert!(!error.contains("WebSocket"), "{error}");
    assert!(h.store().all_sessions().unwrap().is_empty());
    h.stop().await;
}

/// `senate session replace`: a fresh hosted session takes the seat. Once it
/// is connected it gets the alias, the duty, the old seat's place on the
/// desk, the chair and its open question (handed over in the question's own
/// thread), then the starting prompt; the old session is stopped and
/// unseated. A failure partway (the desk) stops at that step and the same
/// command resumes there without starting a second session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replace_hands_the_seat_to_a_fresh_session_and_resumes_after_a_failure() {
    use senate_core::{Address, Kind, meta};
    let (h, project, _typed) = fixture_daemon(3).await;
    let old: SpawnReply = call(
        &h,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Claude),
            profile: None,
            committee: committee(),
            alias: Some(path("reviewer")),
            duty: Some("reviews gateway PRs".into()),
            cwd: project.clone().into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
            machine: None,
        },
    )
    .await;
    let (ok, out) = senate(
        &h,
        &[
            "senator",
            "duty",
            "reviews the gateway",
            "--session",
            &old.session_id,
        ],
    )
    .await;
    assert!(ok, "{out}");
    // The daemon learns the duty from its stream.
    let duty = h
        .server
        .events(committee().as_str())
        .into_iter()
        .rev()
        .find(|e| senate_core::DutyPayload::of(e).is_some())
        .unwrap();
    {
        let mut inner = h.server.state.inner.lock().unwrap();
        inner.chair = Some((old.senator.clone(), true));
        inner
            .secretaries
            .insert(path("alice"), vec![path("codex"), old.senator.clone()]);
        // The desk refuses once: the first run stops there.
        inner.refuse_secretaries = 1;
    }
    let open = h.server.append(common::question(
        common::person("bob"),
        Address::senator(&old.senator),
        "Which retry limit did you settle on?",
    ));
    // Wait until the daemon has taken in what came before the replace.
    eventually(
        "the daemon to know the duty and the question",
        TIMEOUT,
        || {
            (h.store()
                .delivered_cursor(&old.senator, &committee())
                .ok()?
                >= open.seq.max(duty.seq))
            .then_some(())
        },
    )
    .await;

    let (ok, out) = senate(
        &h,
        &[
            "session",
            "replace",
            "reviewer",
            "--prompt",
            "Pick up the gateway review",
        ],
    )
    .await;
    assert!(!ok, "{out}");
    assert!(out.contains("stopped at the desk step"), "{out}");
    assert!(out.contains("Done: spawn, alias, duty"), "{out}");
    assert!(out.contains("Run the same command again"), "{out}");

    let (ok, out) = senate(&h, &["session", "replace", "reviewer"]).await;
    assert!(ok, "{out}");
    assert!(out.contains("(done earlier)"), "{out}");
    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    // One new session, not two: the second run resumed.
    assert_eq!(rows.rows.len(), 2, "{rows:?}");
    let new = rows
        .rows
        .iter()
        .find(|r| r.primary != old.senator)
        .unwrap()
        .primary
        .clone();
    assert!(
        out.contains(" replaced ") && out.contains("on `refund-v2`"),
        "{out}"
    );
    for step in [
        "spawn", "alias", "duty", "desk", "chair", "handover", "prompt", "stop", "unseat",
    ] {
        assert!(out.contains(&format!("\n  {step} ")), "{step} in {out}");
    }
    let old_row = rows.rows.iter().find(|r| r.primary == old.senator).unwrap();
    assert_ne!(old_row.state, ipc::HostState::Running, "{rows:?}");

    let events = h.server.events(committee().as_str());
    {
        let inner = h.server.state.inner.lock().unwrap();
        assert_eq!(
            inner.aliases.alias_of(&committee(), &new),
            Some(&path("reviewer"))
        );
        assert_eq!(inner.aliases.alias_of(&committee(), &old.senator), None);
        assert_eq!(inner.chair.as_ref().map(|c| &c.0), Some(&new));
        assert_eq!(
            inner.secretaries.get(&path("alice")).unwrap(),
            &[path("codex"), new.clone()],
            "the same place on the desk"
        );
        assert_eq!(inner.unseated.as_ref(), Some(&old.senator));
    }
    let duties: Vec<_> = events
        .iter()
        .filter_map(senate_core::DutyPayload::of)
        .filter(|d| d.senator == new)
        .collect();
    assert_eq!(duties.len(), 1, "one duty note, though the step ran once");
    assert_eq!(duties[0].duty, "reviews the gateway");
    let handed: Vec<_> = events
        .iter()
        .filter(|e| e.thread == Some(open.seq) && e.meta.contains_key(meta::HANDED_TO))
        .collect();
    assert_eq!(handed.len(), 1, "{handed:?}");
    assert_eq!(handed[0].to, [Address::senator(&new)]);
    assert_eq!(handed[0].kind, Kind::Question);
    assert!(
        handed[0].body.contains("Which retry limit"),
        "{}",
        handed[0].body
    );
    let prompts: Vec<_> = events
        .iter()
        .filter(|e| e.kind == Kind::Request && e.body == "Pick up the gateway review")
        .collect();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].to, [Address::senator(&new)]);
    // The handover and the prompt come after the alias moved, so nothing
    // for the seat reached a session that had not started.
    assert!(handed[0].seq < prompts[0].seq);
    assert!(h.store().replacements().unwrap().is_empty());
}

/// Starting the TUI succeeds, but the new senator never gets its SSE stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replace_stops_the_unconnected_session_and_preserves_the_old_seat() {
    let (h, project, _) = fixture_daemon(2).await;
    let old: SpawnReply = call(
        &h,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Claude),
            profile: None,
            committee: committee(),
            alias: Some(path("reviewer")),
            duty: None,
            cwd: project.into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
            machine: None,
        },
    )
    .await;
    let (ok, out) = senate(
        &h,
        &[
            "senator",
            "duty",
            "reviews the gateway",
            "--session",
            &old.session_id,
        ],
    )
    .await;
    assert!(ok, "{out}");
    let duty = h
        .server
        .events(committee().as_str())
        .into_iter()
        .find(|e| senate_core::DutyPayload::of(e).is_some())
        .unwrap();
    let open = h.server.append(common::question(
        common::person("bob"),
        senate_core::Address::senator(&old.senator),
        "What remains to review?",
    ));
    eventually("old seat received its duty and question", TIMEOUT, || {
        (h.store()
            .delivered_cursor(&old.senator, &committee())
            .ok()?
            >= open.seq.max(duty.seq))
        .then_some(())
    })
    .await;
    let desk = vec![path("codex"), old.senator.clone()];
    {
        let mut inner = h.server.state.inner.lock().unwrap();
        inner.secretaries.insert(path("alice"), desk.clone());
        inner.chair = Some((old.senator.clone(), true));
        inner.only_stream = Some(old.senator.to_string());
    }
    let (ok, out) = senate(
        &h,
        &[
            "session",
            "replace",
            "reviewer",
            "--prompt",
            "Continue the review",
        ],
    )
    .await;
    assert!(!ok, "{out}");
    assert!(
        out.contains("started but was not seated and connected"),
        "{out}"
    );
    assert!(out.contains("stopped at the spawn step"), "{out}");

    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(rows.rows.len(), 2, "{rows:?}");
    let new = rows.rows.iter().find(|r| r.primary != old.senator).unwrap();
    assert_eq!(new.state, ipc::HostState::Stopped);
    assert!(!new.tty.exists());
    let kept = rows.rows.iter().find(|r| r.primary == old.senator).unwrap();
    assert_eq!(kept.state, ipc::HostState::Running);
    assert!(kept.tty.exists());
    assert!(h.store().replacements().unwrap().is_empty());
    let events = h.server.events(committee().as_str());
    assert_eq!(
        events
            .iter()
            .filter_map(senate_core::DutyPayload::of)
            .collect::<Vec<_>>(),
        [senate_core::DutyPayload::of(&duty).unwrap()]
    );
    assert!(
        !events
            .iter()
            .any(|e| e.meta.contains_key(senate_core::meta::HANDED_TO)
                || e.body == "Continue the review")
    );
    let inner = h.server.state.inner.lock().unwrap();
    assert!(
        inner
            .stream_opens
            .iter()
            .any(|s| s.senator.as_deref() == Some(new.primary.as_str()) && !s.accepted)
    );
    assert_eq!(
        inner.aliases.alias_of(&committee(), &old.senator),
        Some(&path("reviewer"))
    );
    assert_eq!(inner.chair.as_ref().map(|c| &c.0), Some(&old.senator));
    assert_eq!(inner.secretaries[&path("alice")], desk);
    assert!(inner.unseated.is_none());
}

/// A name that is no hosted session here is refused, and so is a
/// replacement whose new session cannot start (here: the machine is at its
/// limit of hosted sessions): the spawn step fails, nothing is handed over,
/// the old seat keeps its alias and terminal, and nothing is left under way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replace_refuses_an_unknown_seat_and_hands_nothing_over_when_the_spawn_fails() {
    let (h, project, _typed) = fixture_daemon(1).await;
    let (ok, out) = senate(&h, &["session", "replace", "nobody-here"]).await;
    assert!(!ok, "{out}");
    assert!(out.contains("unknown alias nobody-here"), "{out}");

    let old: SpawnReply = call(
        &h,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Claude),
            profile: None,
            committee: committee(),
            alias: Some(path("reviewer")),
            duty: None,
            cwd: project.into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
            machine: None,
        },
    )
    .await;
    let (ok, out) = senate(&h, &["session", "replace", "reviewer"]).await;
    assert!(!ok, "{out}");
    assert!(out.contains("stopped at the spawn step"), "{out}");
    assert!(out.contains("Nothing was handed over"), "{out}");
    assert_eq!(
        h.server
            .state
            .inner
            .lock()
            .unwrap()
            .aliases
            .alias_of(&committee(), &old.senator),
        Some(&path("reviewer"))
    );
    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(rows.rows.len(), 1, "{rows:?}");
    assert_eq!(rows.rows[0].state, ipc::HostState::Running);
    assert!(h.store().replacements().unwrap().is_empty());
}

// ---- pause and resume -------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_upgrades_an_outdated_host_without_changing_its_seat() {
    let fixture = HostedClaude::launch(false).await;
    let h = &fixture.h;
    git(&fixture.project, &["init", "-q", "-b", "main"]);
    std::fs::write(fixture.project.join("README.md"), "fixture\n").unwrap();
    git(&fixture.project, &["add", "README.md"]);
    git(&fixture.project, &["commit", "-q", "-m", "fixture"]);
    let original: ipc::SessionsReply = call(h, &Request::Sessions).await;
    let old = original
        .rows
        .iter()
        .find(|row| row.primary == fixture.seat.senator)
        .unwrap();
    // Simulate an outdated protocol while retaining the live process
    // identity required to authenticate the host's final IPC request.
    let protocol = fixture.terminal.with_file_name("host-protocol.json");
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&protocol).unwrap()).unwrap();
    record["version"] = serde_json::json!(0);
    std::fs::write(protocol, serde_json::to_vec(&record).unwrap()).unwrap();
    let (ok, dry) = senate(h, &["session", "restart", "--all-outdated", "--dry-run"]).await;
    assert!(ok && dry.contains("would request a checkpoint"), "{dry}");
    assert!(fixture.terminal.exists(), "dry run left the terminal live");
    let restarting = tokio::spawn({
        let socket = h.socket();
        let request = Request::RestartHost {
            senator: old.primary.clone().into(),
            host: old.host_id.clone(),
            force: false,
        };
        async move {
            ipc::request::<ipc::RestartHostReply>(
                &socket,
                &request,
                TIMEOUT,
                Duration::from_secs(35),
            )
            .await
        }
    });
    eventually("checkpoint request", TIMEOUT, || {
        h.server
            .events("refund-v2")
            .into_iter()
            .find(|event| event.body.contains("about to stop"))
    })
    .await;
    let checkpoint: ipc::CheckpointReply = call(
        h,
        &Request::Checkpoint {
            session: ipc::SessionSelector {
                session_id: Some(old.session_id.clone()),
                claude_pid: None,
            },
            summary: Some("work saved before host upgrade".into()),
            progress: Some("- fixture checkpoint\n".into()),
            decisions: None,
            open: None,
            push: false,
            id: None,
        },
    )
    .await;
    let reply = restarting.await.unwrap().unwrap();
    assert_eq!(reply.checkpoint, Some(checkpoint.posted.seq));
    assert_eq!(reply.resumed.senator, old.primary);
    assert_eq!(
        reply.resumed.session_id.as_deref(),
        Some(old.session_id.as_str())
    );
    let current: ipc::SessionsReply = call(h, &Request::Sessions).await;
    let restored = current
        .rows
        .iter()
        .find(|row| row.primary == old.primary)
        .unwrap();
    assert_ne!(old.host_id, restored.host_id);
    assert!(
        restored.is_running() && restored.host_health.is_none(),
        "{restored:?}"
    );
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A graceful `session stop` asks the session for a checkpoint with a Senate note,
/// waits for it and for the session to go quiet, stops the terminal and
/// records it paused: its presence goes absent and paused, and mail for it
/// waits. `session resume` restores it into the same conversation, points
/// it at that checkpoint, and the held mail reaches it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_waits_for_the_checkpoint_and_resume_points_at_it() {
    use senate_bridge::ipc::{HookEvent, HookReply, PauseReply, ResumeReply, SessionSelector};
    use senate_core::{Address, Kind, NewEvent};

    let fixture = HostedClaude::launch(false).await;
    let h = &fixture.h;
    git(&fixture.project, &["init", "-q", "-b", "main"]);
    std::fs::write(fixture.project.join("README.md"), "hi\n").unwrap();
    git(&fixture.project, &["add", "README.md"]);
    git(&fixture.project, &["commit", "-q", "-m", "first"]);
    let native = fixture.seat.session_id.clone();
    let senator = fixture.seat.senator.clone();
    let report = |pid: u32, event, source, inbox: &common::FakeInbox| {
        let mut hook = fixture.hook(&native, event, source, Some(pid), &[pid]);
        let Request::SessionHook(report) = &mut hook else {
            unreachable!()
        };
        report.socket = Some(inbox.path.clone());
        hook
    };
    let first = common::FakeInbox::bind(h.dir.path().join("first-inbox.sock"));
    let _: HookReply = call(
        h,
        &report(fixture.pid(), HookEvent::UserPromptSubmit, None, &first),
    )
    .await;

    let started = std::time::Instant::now();
    let pausing = tokio::spawn({
        let socket = h.socket();
        let senator = senator.clone();
        async move {
            ipc::request::<PauseReply>(
                &socket,
                &Request::Pause {
                    senator: senator.into(),
                    force: false,
                    timeout_secs: Some(20),
                },
                TIMEOUT,
                Duration::from_secs(40),
            )
            .await
        }
    });
    // The note asking for a checkpoint reaches the session.
    eventually("the pause note pushed", TIMEOUT, || {
        first
            .messages()
            .into_iter()
            .find(|text| text.contains("about to stop") && text.contains("checkpoint"))
    })
    .await;
    assert!(!pausing.is_finished(), "it waits for the checkpoint");
    let checkpoint: senate_bridge::ipc::CheckpointReply = call(
        h,
        &Request::Checkpoint {
            session: SessionSelector {
                session_id: Some(native.clone()),
                claude_pid: None,
            },
            summary: Some("paused mid-review".into()),
            progress: Some("- reviewing the gateway\n".into()),
            decisions: None,
            open: None,
            push: false,
            id: None,
        },
    )
    .await;
    let paused = pausing.await.unwrap().unwrap();
    assert_eq!(paused.checkpoint, Some(checkpoint.posted.seq));
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "not the whole timeout: {:?}",
        started.elapsed()
    );

    // Stopped, and recorded paused.
    let reply: ipc::SessionsReply = call(h, &Request::Sessions).await;
    let row = reply.rows.iter().find(|r| r.primary == senator).unwrap();
    assert_eq!(row.state, ipc::HostState::Stopped);
    assert!(row.paused, "{row:?}");
    for args in [&["session", "list"][..], &["session", "list", "--all"]] {
        let (ok, listed) = senate(h, args).await;
        assert!(ok && listed.contains("paused"), "{listed}");
    }
    // The same, for a script: the daemon's own rows as JSON.
    let (ok, listed) = senate(h, &["session", "list", "--all", "--json"]).await;
    assert!(ok, "{listed}");
    let listed: ipc::SessionsReply = serde_json::from_str(&listed).expect("JSON alone");
    assert!(
        listed
            .rows
            .iter()
            .any(|row| row.primary == senator && row.paused),
        "{listed:?}"
    );
    let events = h.server.events("refund-v2");
    assert!(
        events
            .iter()
            .any(|e| e.kind == Kind::Note && e.body.contains("paused the hosted terminal")),
        "the audit note says paused: {events:#?}"
    );
    eventually("the leave says paused", TIMEOUT, || {
        h.server
            .heartbeats_of("refund-v2", senator.as_str())
            .into_iter()
            .find(|beat| beat.left && beat.paused)
    })
    .await;
    std::fs::remove_file(&first.path).unwrap();
    drop(first);

    // Mail for it waits.
    let body = "a note for the paused senator";
    h.server.append(
        NewEvent::new(
            committee(),
            Kind::Note,
            Address::senior(&h.config.person),
            body,
        )
        .to(Address::senator(&senator)),
    );

    // Resume restores it in the same conversation and points it at the
    // checkpoint.
    let resumed: ResumeReply = ipc::request(
        &h.socket(),
        &Request::Resume {
            senator: path("seat-fixture").into(),
        },
        TIMEOUT,
        Duration::from_secs(30),
    )
    .await
    .unwrap();
    assert_eq!(resumed.senator, senator);
    assert_eq!(resumed.checkpoint, Some(checkpoint.posted.seq));
    let note = resumed.note.expect("the resumed note was posted");
    let note = h
        .server
        .events("refund-v2")
        .into_iter()
        .find(|e| e.seq == note)
        .unwrap();
    assert!(
        note.body.contains("resumed")
            && note
                .body
                .contains(&format!("seq {}", checkpoint.posted.seq)),
        "{}",
        note.body
    );
    assert_eq!(note.to, vec![Address::senator(&senator)]);
    let reply: ipc::SessionsReply = call(h, &Request::Sessions).await;
    let row = reply.rows.iter().find(|r| r.primary == senator).unwrap();
    assert_eq!(row.state, ipc::HostState::Running);
    assert!(!row.paused);
    // Resuming again: it is not paused.
    let again = ipc::request::<ResumeReply>(
        &h.socket(),
        &Request::Resume {
            senator: path("seat-fixture").into(),
        },
        TIMEOUT,
        TIMEOUT,
    )
    .await
    .unwrap_err();
    assert!(
        again.to_string().contains("already has a running terminal"),
        "{again}"
    );

    // The held mail and the resumed note reach the restored terminal.
    let terminal: PathBuf = call(h, &HostedClaude::attach_request()).await;
    let pid: u32 = std::fs::read_to_string(terminal.with_file_name("owner"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let inbox = common::FakeInbox::bind(h.dir.path().join("resumed-inbox.sock"));
    let _: HookReply = call(
        h,
        &report(pid, HookEvent::SessionStart, Some("resume"), &inbox),
    )
    .await;
    eventually("the held note and the resumed note pushed", TIMEOUT, || {
        let all = inbox.messages().join("\n");
        (all.contains(body) && all.contains("You are resumed")).then_some(())
    })
    .await;
    rustix::process::kill_process_group(
        rustix::process::Pid::from_raw(pid as i32).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    drop(fixture);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_claude_and_agy_remain_on_the_hosted_roster() {
    let (mut h, project, _) = fixture_daemon(3).await;
    common::native_agy_profile(&h);
    let agy = agy_fixture(h.dir.path(), "3f2b8c1e-6d4a-4e7b-9c0d-1a2b3c4d5e6f");
    let config = h.paths.config();
    let claude_config = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{claude_config}\n[agy]\nbin = {agy:?}\n")).unwrap();
    for (runtime, alias) in [
        (HostedRuntime::Claude, "dev"),
        (HostedRuntime::Agy, "docs"),
        (HostedRuntime::Claude, "ended"),
    ] {
        let _: SpawnReply = call(
            &h,
            &Request::Spawn {
                remote_caller: None,
                attempt_id: None,
                session: Default::default(),
                runtime: Some(runtime),
                profile: None,
                committee: committee(),
                alias: Some(path(alias)),
                duty: None,
                cwd: project.clone().into(),
                chair: false,
                secretary: false,
                prompt: None,
                model: Default::default(),
                machine: None,
            },
        )
        .await;
    }
    let (ok, out) = senate(&h, &["session", "stop", "ended", "--force"]).await;
    assert!(ok, "{out}");
    let (ok, out) = senate(
        &h,
        &[
            "session",
            "pause",
            "refund-v2::dev",
            "refund-v2::docs",
            "--timeout",
            "1",
        ],
    )
    .await;
    assert!(ok, "{out}");

    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    let mut paused_ids = Vec::new();
    for (alias, runtime) in [
        ("dev", senate_bridge::session::Runtime::Claude),
        ("docs", senate_bridge::session::Runtime::Agy),
    ] {
        let row = reply
            .rows
            .iter()
            .find(|r| r.alias.as_ref() == Some(&path(alias)))
            .unwrap();
        assert_eq!(row.runtime, runtime);
        assert_eq!(row.state, ipc::HostState::Stopped);
        assert!(row.paused, "{row:?}");
        paused_ids.push(row.session_id.clone());
    }
    for all in [true, false] {
        let mut args = vec!["session", "list"];
        if all {
            args.push("--all");
        }
        let (ok, listed) = senate(&h, &args).await;
        assert!(ok, "{listed}");
        for alias in ["dev", "docs"] {
            assert!(
                listed
                    .lines()
                    .any(|line| line.split_whitespace().next() == Some(alias)
                        && line.split_whitespace().any(|word| word == "paused")),
                "{alias} missing or not paused in {args:?}: {listed}"
            );
        }
        assert_eq!(
            listed
                .lines()
                .any(|line| line.split_whitespace().next() == Some("ended")),
            all,
            "{listed}"
        );
    }
    let roster: Vec<ipc::RosterCommittee> = call(&h, &Request::Roster).await;
    let row = roster
        .iter()
        .find(|row| row.committee == committee())
        .unwrap();
    let active: Vec<_> = row
        .members
        .iter()
        .filter(|m| m.active)
        .map(|m| m.display_name.as_str())
        .collect();
    assert_eq!(active.len(), 2, "{roster:?}");
    assert!(
        active.contains(&"dev") && active.contains(&"docs"),
        "{roster:?}"
    );

    // Cleanup can remove the stopped row but must keep both resumable sessions.
    let store = h.store();
    assert_eq!(store.delete_sessions(&paused_ids, &h.paths).unwrap(), 0);
    store.prune(Duration::ZERO, &h.paths).unwrap();
    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(reply.rows.len(), 2, "{reply:?}");
    assert!(reply.rows.iter().all(|row| row.paused), "{reply:?}");

    let original = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("locale = \"zh\"\n{original}")).unwrap();
    let (ok, listed) = senate(&h, &["session", "list"]).await;
    assert!(ok, "{listed}");
    assert_eq!(listed.matches("已暂停").count(), 2, "{listed}");

    let mut cmd = tokio::process::Command::new(BIN);
    testenv::isolate_async(&mut cmd, h.dir.path());
    // Paused sessions are visible without --all.
    cmd.args(["watch"])
        .env("SENATE_HOME", h.paths.home())
        .kill_on_drop(true);
    let (pty, pts) = pty_process::open().unwrap();
    pty.resize(pty_process::Size::new(24, 120)).unwrap();
    let mut child = pty_process::Command::from(cmd).spawn(pts).unwrap();
    let (mut output, mut input) = pty.into_split();
    // Watch opens on the committee's Brief beside the sidebar; `b` hides
    // the sidebar, showing the committee's tiles.
    wait_for_screen(&mut output, 24, 120, |screen| {
        screen.contains("refund-v2 · 简报") && screen.contains("dev") && screen.contains("docs")
    })
    .await;
    input.write_all(b"b").await.unwrap();
    wait_for_screen(&mut output, 24, 120, |screen| {
        screen.contains("refund-v2::dev · claude")
            && screen.contains("refund-v2::docs · agy")
            && screen.matches("已暂停").count() >= 2
    })
    .await;
    input.write_all(b"q").await.unwrap();
    assert!(
        tokio::time::timeout(TIMEOUT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    h.stop().await;
}

/// A session typed into lately is skipped unless `--force`; `--dry-run`
/// stops nothing; a graceful stop with no checkpoint in time still records
/// it paused; `session resume --all` brings back only what is paused, and
/// `session resume <name>` any stopped session. The hidden `pause` alias
/// still works.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_cli_spares_recent_typing_dry_runs_and_resumes() {
    let (h, _typed) = watched_sessions(&["main"]).await;
    let label = "refund-v2::main";
    attach(&h, label, b"hello\r\x1d").await;
    eventually("the typing is seen", TIMEOUT, || {
        let reply = futures::executor::block_on(ipc::request::<ipc::SessionsReply>(
            &h.socket(),
            &Request::Sessions,
            TIMEOUT,
            TIMEOUT,
        ))
        .ok()?;
        reply.rows[0].typed_secs_ago.map(|_| ())
    })
    .await;

    let (ok, said) = senate(&h, &["session", "stop", "--all", "--dry-run"]).await;
    assert!(ok, "{said}");
    assert!(said.contains(&format!("skipped {label}")), "{said}");
    assert!(!said.contains("would stop"), "{said}");
    let (ok, said) = senate(&h, &["session", "stop", label]).await;
    assert!(!ok && said.contains("someone typed into it"), "{said}");
    let (ok, said) = senate(&h, &["session", "pause", "--all", "--force", "--dry-run"]).await;
    assert!(
        ok && said.contains(&format!("would stop {label}")),
        "{said}"
    );
    let (ok, said) = senate(&h, &["session", "stop", "--all", "--force", "--dry-run"]).await;
    assert!(
        ok && said.contains(&format!("would stop {label}")),
        "{said}"
    );
    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(reply.rows[0].state, ipc::HostState::Running, "dry run");

    let (ok, said) = senate(
        &h,
        &[
            "session",
            "pause",
            "--committee",
            "refund-v2",
            "--force",
            "--timeout",
            "1",
        ],
    )
    .await;
    assert!(ok, "{said}");
    assert!(said.contains(&format!("stopped {label} (")), "{said}");
    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert!(reply.rows[0].paused, "{reply:?}");
    assert_eq!(reply.rows[0].state, ipc::HostState::Stopped);

    let (ok, said) = senate(&h, &["session", "resume", "--all", "--dry-run"]).await;
    assert!(
        ok && said.contains(&format!("would resume {label}")),
        "{said}"
    );
    let (ok, said) = senate(&h, &["session", "resume", "main"]).await;
    assert!(ok, "{said}");
    assert!(said.contains("resumed main"), "{said}");
    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(reply.rows[0].state, ipc::HostState::Running);
    assert!(!reply.rows[0].paused);

    // Stopped at once, it is not paused: a sweep leaves it, its name
    // brings it back.
    let (ok, said) = senate(&h, &["session", "stop", label, "--force"]).await;
    assert!(ok, "{said}");
    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert!(!reply.rows[0].paused, "{reply:?}");
    let (ok, said) = senate(&h, &["session", "resume", "--all", "--dry-run"]).await;
    assert!(ok && !said.contains("would resume"), "{said}");
    let (ok, said) = senate(&h, &["session", "resume", "main"]).await;
    assert!(ok && said.contains("resumed main"), "{said}");
    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(reply.rows[0].state, ipc::HostState::Running);
}

/// With `pause_on_shutdown`, the daemon's SIGTERM step pauses every
/// running session within its cap: one that never checkpoints is recorded
/// paused all the same. With `resume_on_start`, the next daemon resumes
/// what is recorded paused, and never a session stopped on purpose.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_pauses_within_its_cap_and_start_resumes_only_the_paused() {
    let (mut h, project, _typed) = fixture_daemon(2).await;
    for alias in ["kept", "ended"] {
        let _: SpawnReply = call(
            &h,
            &Request::Spawn {
                remote_caller: None,
                attempt_id: None,
                session: Default::default(),
                runtime: Some(HostedRuntime::Claude),
                profile: None,
                committee: committee(),
                alias: Some(path(alias)),
                duty: None,
                cwd: project.clone().into(),
                chair: false,
                secretary: false,
                prompt: None,
                model: Default::default(),
                machine: None,
            },
        )
        .await;
    }
    let (ok, said) = senate(&h, &["session", "stop", "refund-v2::ended", "--force"]).await;
    assert!(ok, "{said}");

    // Off: SIGTERM's step does nothing.
    h.daemon.as_ref().unwrap().pause_for_shutdown().await;
    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert!(reply.rows.iter().all(|r| !r.paused), "{reply:?}");

    // On, with a cap of 2 s: the session never checkpoints.
    h.stop().await;
    h.config.pause_on_shutdown = true;
    let mut timing = fast_timing();
    timing.shutdown_pause = Duration::from_secs(2);
    h.daemon = Some(
        start_with_host_binary(
            DaemonOptions {
                paths: h.paths.clone(),
                config: h.config.clone(),
                timing,
                desktop: None,
            },
            BIN.into(),
        )
        .await
        .unwrap(),
    );
    let began = std::time::Instant::now();
    h.daemon.as_ref().unwrap().pause_for_shutdown().await;
    assert!(
        began.elapsed() < Duration::from_secs(6),
        "within the cap: {:?}",
        began.elapsed()
    );
    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    let row = |reply: &ipc::SessionsReply, label: &str| {
        reply
            .rows
            .iter()
            .find(|r| r.label() == label)
            .cloned()
            .unwrap()
    };
    let kept = row(&reply, "refund-v2::kept");
    assert!(kept.paused, "{kept:?}");
    assert_eq!(kept.state, ipc::HostState::Stopped);
    assert!(
        !row(&reply, "refund-v2::ended").paused,
        "stopped on purpose"
    );
    h.stop().await;

    // The next start resumes the paused one only.
    h.config.resume_on_start = true;
    start(&mut h).await;
    eventually(
        "the paused session resumed",
        Duration::from_secs(15),
        || {
            let reply = futures::executor::block_on(ipc::request::<ipc::SessionsReply>(
                &h.socket(),
                &Request::Sessions,
                TIMEOUT,
                TIMEOUT,
            ))
            .ok()?;
            (row(&reply, "refund-v2::kept").state == ipc::HostState::Running).then_some(reply)
        },
    )
    .await;
    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert!(!row(&reply, "refund-v2::kept").paused);
    assert_eq!(
        row(&reply, "refund-v2::ended").state,
        ipc::HostState::Stopped,
        "never resumed"
    );
    // `senate status` says why: the paused one was resumed; the one stopped
    // on purpose was never a candidate. The try is recorded once the resume
    // returns, which can be a moment after its terminal shows running: until
    // then it reads as the claimed try (`interrupted`).
    let kept = reply
        .rows
        .iter()
        .find(|r| r.label() == "refund-v2::kept")
        .unwrap()
        .primary
        .clone();
    let status = eventually("the resume recorded", Duration::from_secs(15), || {
        let status = futures::executor::block_on(ipc::request::<ipc::StatusReply>(
            &h.socket(),
            &Request::Status,
            TIMEOUT,
            TIMEOUT,
        ))
        .ok()?;
        (!status.auto_resume.is_empty()
            && status
                .auto_resume
                .iter()
                .all(|record| record.reason() != "interrupted"))
        .then_some(status)
    })
    .await;
    assert_eq!(status.auto_resume.len(), 1, "{:?}", status.auto_resume);
    assert_eq!(status.auto_resume[0].agent, kept);
    assert_eq!(status.auto_resume[0].reason(), "resumed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_taken_alias_is_refused_before_anything_starts() {
    let (mut h, project) = watched_sessions(&["rev"]).await;
    let spawn = |attempt_id: Option<String>| Request::Spawn {
        remote_caller: None,
        attempt_id,
        session: Default::default(),
        runtime: Some(HostedRuntime::Claude),
        profile: None,
        committee: committee(),
        alias: Some(path("rev")),
        duty: None,
        cwd: project.clone().into(),
        chair: false,
        secretary: false,
        prompt: None,
        model: Default::default(),
        machine: None,
    };
    // Untracked and tracked (as the CLI sends it) alike: a plain refusal,
    // never an unknown outcome to retry.
    for attempt in [None, Some(uuid::Uuid::now_v7().to_string())] {
        let error = ipc::request::<SpawnReply>(&h.socket(), &spawn(attempt), TIMEOUT, TIMEOUT)
            .await
            .unwrap_err();
        let ipc::ClientError::Remote(error) = error else {
            panic!("expected a daemon error, got {error}");
        };
        assert_eq!(error.code, ipc::codes::BAD_REQUEST, "{}", error.message);
        assert!(
            error.message.contains("rev is already the alias of")
                && error.message.contains("`senate attach rev`")
                && !error.message.contains("--attempt-id"),
            "{}",
            error.message
        );
    }
    let reply: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(reply.rows.len(), 1, "nothing else started");
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restoring_a_running_session_says_how_to_open_it() {
    let (mut h, _) = watched_sessions(&["rev"]).await;
    let error = ipc::request::<SpawnReply>(
        &h.socket(),
        &Request::Restore {
            session: Default::default(),
            senator: "rev".parse().unwrap(),
            model: Default::default(),
        },
        TIMEOUT,
        TIMEOUT,
    )
    .await
    .unwrap_err();
    let ipc::ClientError::Remote(error) = error else {
        panic!("expected a daemon error, got {error}");
    };
    assert!(
        error
            .message
            .contains("rev already has a running terminal; open it with `senate attach rev`."),
        "{}",
        error.message
    );
    h.stop().await;
}

/// `senate spawn --dir`: an explicit `--committee` wins; else the committee
/// bound at `--dir`; else this directory's, said on stderr.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_seats_on_the_committee_bound_at_its_dir() {
    let (mut h, here, _) = fixture_daemon(3).await;
    std::fs::write(here.join(".senate/committee"), "refund-v2\n").unwrap();
    let bound = h.workdir("bound", Some("other"));
    let unbound = h.workdir("unbound", None);
    // The CLI runs as its own process, awaited: a blocking wait would hold
    // one of the two runtime threads the in-process daemon also needs.
    let spawn = |dir: PathBuf, extra: &'static [&'static str]| {
        let mut cmd = tokio::process::Command::new(BIN);
        testenv::isolate_async(&mut cmd, h.dir.path());
        cmd.env("SENATE_HOME", h.paths.home())
            .current_dir(&here)
            .args(["spawn", "claude", "--dir"])
            .arg(dir)
            .args(extra)
            .kill_on_drop(true);
        async move {
            let out = tokio::time::timeout(Duration::from_secs(60), cmd.output())
                .await
                .expect("the spawn finished")
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stderr).unwrap()
        }
    };
    // Which committee each spawn seated on, read from the sessions it added
    // (display names depend on the alias cache's timing; labels do not).
    let labels = || async {
        let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
        rows.rows
            .iter()
            .map(ipc::SessionRow::label)
            .collect::<std::collections::BTreeSet<_>>()
    };
    let added = |before: &std::collections::BTreeSet<String>,
                 after: &std::collections::BTreeSet<String>| {
        let new: Vec<_> = after.difference(before).cloned().collect();
        assert_eq!(new.len(), 1, "one session per spawn: {new:?}");
        new[0].clone()
    };

    let none = labels().await;
    let quiet = spawn(bound.clone(), &[]).await;
    assert!(!quiet.contains("bound to no committee"), "{quiet}");
    let one = labels().await;
    assert!(
        added(&none, &one).starts_with("other::"),
        "--dir's committee"
    );

    let _ = spawn(bound.clone(), &["--committee", "refund-v2"]).await;
    let two = labels().await;
    assert!(
        added(&one, &two).starts_with("refund-v2::"),
        "--committee wins"
    );

    let said = spawn(unbound.clone(), &[]).await;
    assert!(
        said.contains("is bound to no committee; seated on refund-v2, this directory's"),
        "{said}"
    );
    let three = labels().await;
    assert!(
        added(&two, &three).starts_with("refund-v2::"),
        "this directory's"
    );
    h.stop().await;
}

/// Read the viewer's stream into `seen` until it holds `want`.
async fn read_until(seen: &mut Vec<u8>, viewer: &mut tokio::net::UnixStream, want: &[u8]) {
    let found = tokio::time::timeout(TIMEOUT, async {
        let mut buf = [0u8; 4096];
        while !seen.windows(want.len()).any(|w| w == want) {
            let n = viewer.read(&mut buf).await.unwrap();
            assert!(n > 0, "the host closed the viewer");
            seen.extend_from_slice(&buf[..n]);
        }
    })
    .await;
    assert!(
        found.is_ok(),
        "waited for {:?} in {:?}",
        String::from_utf8_lossy(want),
        String::from_utf8_lossy(seen)
    );
}

/// The attached terminal shows the session's name, not the agent's own
/// titles; a refused second attach and `senate session find` make it ring
/// and flash its title. All of it goes to the viewer only: nothing reaches
/// the agent's input.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_attached_terminal_keeps_the_sessions_title_and_rings_when_sought() {
    let mut h = Harness::new().await;
    h.config.hosted_session_limit = Some(1);
    h.dir = tempfile::tempdir_in("/tmp").unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    h.paths.ensure_home().unwrap();
    let project = h.workdir("titled", None);
    let typed = project.join(".typed");
    let fixture = h.dir.path().join("fixture-claude");
    // On `paint`, the agent sets its own title, then paints.
    std::fs::write(
        &fixture,
        format!(
            "#!/bin/sh\n{RECORD_HOSTED_ARGV}\n\
             while IFS= read -r line; do\n\
             \x20 if [ \"$line\" = paint ]; then printf '\\033]0;agent title\\007fixture TUI\\r\\n'\n\
             \x20 else printf '%s\\n' \"$line\" >> {typed:?}; fi\n\
             done\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        h.paths.config(),
        format!(
            "[companion]\nclaude_bin = {:?}\n",
            fixture.to_str().unwrap()
        ),
    )
    .unwrap();
    h.config.committees.push(committee());
    start(&mut h).await;
    let _: SpawnReply = call(
        &h,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Claude),
            profile: None,
            committee: committee(),
            alias: Some(path("titled")),
            duty: None,
            cwd: project.clone().into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
            machine: None,
        },
    )
    .await;
    let tty: PathBuf = call(
        &h,
        &Request::Attach {
            senator: path("titled").into(),
        },
    )
    .await;

    // The first viewer attaches and asks the agent to paint.
    let mut first = senate_bridge::host::open_fixture_viewer(&tty, true)
        .await
        .unwrap();
    begin_viewer(&mut first).await;
    first.write_all(&[2, 0, 6]).await.unwrap();
    first.write_all(b"paint\r").await.unwrap();
    let mut seen = Vec::new();
    read_until(&mut seen, &mut first, b"fixture TUI").await;
    assert!(
        !seen
            .windows(b"agent title".len())
            .any(|w| w == b"agent title"),
        "the agent's own title is kept from the viewer: {:?}",
        String::from_utf8_lossy(&seen)
    );

    // A second viewer is refused, and the first rings and flashes.
    let mut second = senate_bridge::host::open_fixture_viewer(&tty, true)
        .await
        .unwrap();
    assert_eq!(second.read_u8().await.unwrap(), 0, "busy");
    seen.clear();
    read_until(&mut seen, &mut first, b"Senate: this terminal\x07").await;
    assert!(
        seen.windows(2).any(|w| w == b"\x07\x1b"),
        "the bell, then the title"
    );
    read_until(&mut seen, &mut first, b"\x1b[23;0t").await;

    // `senate session find` does the same, and says the terminal holds it.
    let found: senate_bridge::ipc::FindReply = call(
        &h,
        &Request::FindSession {
            senator: path("titled").into(),
        },
    )
    .await;
    assert!(found.attached, "{found:?}");
    seen.clear();
    read_until(&mut seen, &mut first, b"Senate: this terminal\x07").await;
    assert!(seen.starts_with(b"\x07"), "the bell first: {seen:?}");

    // None of it reached the agent: only `paint` was typed, which the
    // fixture paints rather than records.
    assert!(
        std::fs::read_to_string(&typed)
            .unwrap_or_default()
            .is_empty(),
        "{:?}",
        std::fs::read_to_string(&typed)
    );
    drop(first);
    h.stop().await;
}

/// `senate attach` of a name that resolves to a session Senate does not
/// host: says which session and committee it is, that it runs in its own
/// terminal, and the hosted sessions with the same alias elsewhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attaching_a_session_senate_does_not_host_says_what_it_is() {
    let (mut h, project, _) = fixture_daemon(1).await;
    // A hosted `main` on refund-v2.
    let hosted: SpawnReply = call(
        &h,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Claude),
            profile: None,
            committee: committee(),
            alias: Some(path("main")),
            duty: None,
            cwd: project.clone().into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
            machine: None,
        },
    )
    .await;
    // A session of alice's own on `other`, not hosted, also `main` there:
    // registered by the real hook, as Claude Code runs it.
    let wd = h.workdir("native", Some("other"));
    let run_hook = |event: &'static str, hook_event: &'static str| {
        let mut cmd = tokio::process::Command::new(BIN);
        testenv::isolate_async(&mut cmd, h.dir.path());
        cmd.args(["hook", event])
            .env("SENATE_HOME", h.paths.home())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true);
        let input = serde_json::json!({
            "session_id": "native-1", "cwd": wd, "hook_event_name": hook_event, "source": "startup"
        })
        .to_string();
        async move {
            let mut child = cmd.spawn().unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .await
                .unwrap();
            assert!(
                tokio::time::timeout(TIMEOUT, child.wait())
                    .await
                    .unwrap()
                    .unwrap()
                    .success()
            );
        }
    };
    run_hook("session-start", "SessionStart").await;
    let other = senate_core::CommitteeId::new("other").unwrap();
    let native_session = h.store().session("native-1").unwrap().unwrap();
    let native = native_session.agent;
    h.server
        .state
        .inner
        .lock()
        .unwrap()
        .aliases
        .set(&other, path("main"), native.clone())
        .unwrap();
    let refused = |name: &str| {
        let request = Request::AttachInfo {
            target: ipc::AttachTarget::Senator {
                senator: name.parse().unwrap(),
            },
        };
        let socket = h.socket();
        async move {
            match ipc::request::<serde_json::Value>(&socket, &request, TIMEOUT, TIMEOUT).await {
                Err(ipc::ClientError::Remote(error)) => error.message,
                other => panic!("expected a refusal, got {other:?}"),
            }
        }
    };
    let message = refused("other::main").await;
    assert!(
        message.starts_with(&format!("other::main is [senator::{native}] on other."))
            && message.contains("It runs in its own terminal, not one Senate hosts")
            && message.contains("Hosted sessions with the same alias: `refund-v2::main`."),
        "{message}"
    );
    // Once it has ended: how to reopen it in a terminal Senate hosts.
    run_hook("session-end", "SessionEnd").await;
    common::eventually("the native session ended", TIMEOUT, || {
        let s = h.store().session("native-1").unwrap()?;
        (!s.is_live()).then_some(())
    })
    .await;
    let message = refused("other::main").await;
    assert!(
        message.contains("It has ended; `senate session resume other::main` reopens it"),
        "{message}"
    );
    let _ = hosted;
    h.stop().await;
}

// The second push forces a real wake and replay. A compacted transcript
// can justify that retry for the new push only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_compaction_excludes_the_older_push_from_the_next_wake() {
    use senate_bridge::ipc::{HookEvent, HookReply};

    let mut fixture = HostedClaude::launch(false).await;
    let h = &fixture.h;
    let native = fixture.seat.session_id.clone();
    let inbox = common::FakeInbox::bind(h.dir.path().join("compact-inbox.sock"));
    let transcript = fixture.project.join(format!("{native}.jsonl"));
    std::fs::write(&transcript, "").unwrap();
    let pid = fixture.pid();
    let mut hook = fixture.hook(
        &native,
        HookEvent::SessionStart,
        Some("startup"),
        Some(pid),
        &[pid],
    );
    let Request::SessionHook(report) = &mut hook else {
        unreachable!()
    };
    report.socket = Some(inbox.path.clone());
    let _: HookReply = call(h, &hook).await;

    let old = note_to(h, &fixture.seat, "answer omitted from the summary");
    inbox.wait_messages(1).await;
    eventually("original handoff recorded", CHECKED, || {
        (h.reach_of(fixture.seat.senator.as_str(), old.seq.0)? == ("injected", false)).then_some(())
    })
    .await;
    let summary = serde_json::json!({"type":"user", "isCompactSummary":true,
        "timestamp":chrono::Utc::now(), "message":{"role":"user","content":"Continued from summary"}});
    std::fs::write(&transcript, format!("{summary}\n")).unwrap();
    note_to(h, &fixture.seat, "new push missing after compaction");
    let messages = inbox.wait_messages(3).await;
    assert!(
        messages[2].contains("are sent again")
            && messages[2].contains("new push missing after compaction"),
        "{}",
        messages[2]
    );
    assert!(
        !messages[2].contains("answer omitted from the summary"),
        "{}",
        messages[2]
    );
    fixture.h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn managed_worktree_cli_stop_and_cleanup() {
    let (mut h, project, _) = fixture_daemon(8).await;
    git(&project, &["init", "-b", "main"]);
    std::fs::write(project.join(".gitignore"), ".fixture-argv-*\n.senate/\n").unwrap();
    git(&project, &["add", ".gitignore"]);
    git(&project, &["commit", "-m", "base"]);
    let base_dir = h
        .paths
        .home()
        .canonicalize()
        .unwrap()
        .join("worktrees/watched");
    let launch = |name: &str| {
        let args = [
            "spawn",
            "claude",
            "--dir",
            project.to_str().unwrap(),
            "--committee",
            "refund-v2",
            "--alias",
            name,
            "--worktree",
            name,
        ];
        let h = &h;
        let args = args.map(str::to_string);
        async move { senate(h, &args.iter().map(String::as_str).collect::<Vec<_>>()).await }
    };
    let (ok, error) = senate(
        &h,
        &[
            "spawn",
            "claude",
            "--dir",
            project.to_str().unwrap(),
            "--committee",
            "refund-v2",
            "--worktree",
            "../escape",
        ],
    )
    .await;
    assert!(!ok && error.contains("worktree name"), "{error}");
    for name in ["keep", "clean", "dirty", "ahead", "forced", "retry"] {
        let (ok, msg) = launch(name).await;
        assert!(ok, "{msg}");
        let dir = base_dir.join(name);
        assert_eq!(
            std::fs::read_to_string(dir.join(".senate/committee"))
                .unwrap()
                .trim(),
            "refund-v2"
        );
        let row = h
            .store()
            .all_sessions()
            .unwrap()
            .into_iter()
            .find(|r| r.cwd == dir)
            .unwrap();
        assert_eq!(row.branch.unwrap(), format!("feat/{name}"));
        if matches!(name, "dirty" | "forced" | "retry") {
            std::fs::write(dir.join("unfinished"), "edits").unwrap();
        }
        if name == "ahead" {
            git(&dir, &["commit", "--allow-empty", "-m", "unmerged"]);
        }
        // At once: a graceful stop would leave it paused, to be resumed,
        // and so out of the cleanup plan.
        let mut args = vec!["session", "stop", name];
        if name != "keep" {
            args.push("--cleanup-worktree");
        }
        if matches!(name, "forced" | "keep") {
            args.push("--force");
        }
        let (ok, msg) = senate(&h, &args).await;
        assert!(ok, "{msg}");
        assert_eq!(
            dir.is_dir(),
            matches!(name, "keep" | "dirty" | "ahead" | "retry"),
            "{name}: {msg}"
        );
        if name == "dirty" {
            assert!(msg.contains("uncommitted"), "{msg}");
        }
        if name == "retry" {
            let (ok, msg) = senate(
                &h,
                &["session", "stop", name, "--cleanup-worktree", "--force"],
            )
            .await;
            assert!(ok && !dir.exists(), "{msg}");
        }
        if name == "ahead" {
            assert!(msg.contains("unmerged"), "{msg}");
        }
    }
    // A launch refused after Git creation unwinds the checkout and branch.
    let fixture = h.dir.path().join("fixture-claude");
    std::fs::write(&fixture, "#!/fixture-no-such-interpreter\n").unwrap();
    let (ok, msg) = launch("rolled-back").await;
    assert!(!ok && !base_dir.join("rolled-back").exists(), "{msg}");
    assert!(
        !std::process::Command::new("git")
            .current_dir(&project)
            .args([
                "show-ref",
                "--verify",
                "--quiet",
                "refs/heads/feat/rolled-back"
            ])
            .status()
            .unwrap()
            .success()
    );
    let scope = senate_bridge::cleanup::Scope {
        ended_for_secs: 0,
        ..Default::default()
    };
    let plan: senate_bridge::cleanup::Plan = call(&h, &Request::CleanupPlan { scope }).await;
    for (name, reason) in [
        ("keep", None),
        ("ahead", Some("unmerged")),
        ("dirty", Some("uncommitted")),
    ] {
        let tree = plan
            .sessions
            .iter()
            .filter_map(|s| s.worktree.as_ref())
            .find(|t| t.path == base_dir.join(name))
            .unwrap();
        assert_eq!(
            tree.preserve
                .as_deref()
                .map(|s| s.contains(reason.unwrap_or(""))),
            reason.map(|_| true)
        );
        assert!(tree.path.exists());
    }
    let report: senate_bridge::cleanup::Report = call(
        &h,
        &Request::CleanupApply {
            plan: Box::new(plan),
        },
    )
    .await;
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(report.removed_worktrees, vec![base_dir.join("keep")]);
    assert!(base_dir.join("dirty/unfinished").is_file() && base_dir.join("ahead").is_dir());
    // The test client holds the operator proof. Child CLI processes of this
    // daemon fixture are intentionally refused a person-only CleanupApply.
    let plan: senate_bridge::cleanup::Plan = call(
        &h,
        &Request::CleanupPlan {
            scope: senate_bridge::cleanup::Scope {
                ended_for_secs: 0,
                force_worktrees: true,
                ..Default::default()
            },
        },
    )
    .await;
    assert!(plan.scope.force_worktrees);
    let report: senate_bridge::cleanup::Report = call(
        &h,
        &Request::CleanupApply {
            plan: Box::new(plan),
        },
    )
    .await;
    assert!(report.failed.is_empty(), "{report:?}");
    assert!(!base_dir.join("dirty").exists() && !base_dir.join("ahead").exists());
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_bootstrap_preserves_the_queue_across_restart_and_ends_without_continuation() {
    use senate_bridge::{ipc::AttentionTier, state::ItemStatus};
    let (mut h, seat, project) = start_agy_turns("pending", true).await;
    let note = note_to(&h, &seat, "during registration");
    let queued = |h: &Harness, seq: u64| {
        h.item_of(seat.senator.as_str(), seq)
            .is_some_and(|i| i.status == ItemStatus::Queued)
    };
    eventually("queued before PreInvocation", TIMEOUT, || {
        queued(&h, note.seq.0).then_some(())
    })
    .await;
    std::fs::remove_file(project.join(".hold-pre")).unwrap();
    eventually("terminated without a handoff", TIMEOUT, || {
        let text = std::fs::read_to_string(project.join(".fixture-bootstrap")).ok()?;
        (text.trim() == r#"{"terminationBehavior":"terminate"}"#).then_some(())
    })
    .await;
    assert!(queued(&h, note.seq.0));
    h.stop().await;
    start(&mut h).await;
    let other = note_to(&h, &seat, "during termination");
    eventually("queued before Stop", TIMEOUT, || {
        queued(&h, other.seq.0).then_some(())
    })
    .await;
    assert!(!project.join(".fixture-typed").exists());
    std::fs::remove_file(project.join(".hold-stop")).unwrap();
    eventually("bootstrap Stop", TIMEOUT, || {
        project.join(".fixture-stops").exists().then_some(())
    })
    .await;
    assert!(
        std::fs::read(project.join(".bootstrap-stop"))
            .unwrap()
            .is_empty()
    );
    let list: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    let row = list
        .rows
        .iter()
        .find(|r| r.session_id == seat.session_id)
        .unwrap();
    assert_ne!(row.attention_tier, AttentionTier::DoneUnread);
    let text = eventually("first real turn", CHECKED, || {
        let text = std::fs::read_to_string(project.join(".fixture-prompts")).ok()?;
        (!text.trim().is_empty()).then_some(text)
    })
    .await;
    for body in [
        "during registration",
        "during termination",
        "This session is joined",
    ] {
        assert_eq!(text.matches(body).count(), 1, "{text}");
    }
    assert_eq!(
        std::fs::read_to_string(project.join(".fixture-typed")).unwrap(),
        "[senate] new messages\n"
    );
    h.stop().await;
}

#[tokio::test]
async fn hibernation_releases_terminal_and_wakes_for_a_routed_question() {
    use senate_bridge::ipc::{HookEvent, HookReply};
    use senate_core::{Address, Kind, NewEvent};
    let mut fixture = HostedClaude::launch(false).await;
    let repo = fixture.project.clone();
    git(&repo, &["init", "-q", "-b", "feat/dirty"]);
    let file = repo.join("source.txt");
    std::fs::write(&file, "original").unwrap();
    git(&repo, &["add", "source.txt"]);
    git(&repo, &["commit", "-qm", "fixture"]);
    let tip = repo.join(".git/refs/heads/feat/dirty");
    let before = std::fs::read(&tip).unwrap();
    std::fs::write(&file, "uncommitted").unwrap();
    let preserve = || {
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "uncommitted");
        assert_eq!(
            std::fs::read_to_string(repo.join(".git/HEAD"))
                .unwrap()
                .trim(),
            "ref: refs/heads/feat/dirty"
        );
        assert_eq!(std::fs::read(&tip).unwrap(), before);
        git(
            &repo,
            &["diff", "--cached", "--exit-code", "--", "source.txt"],
        );
    };
    let (sid, old, transcript) = fixture.sleep().await;
    preserve();
    let h = &fixture.h;
    let first_message = std::time::Instant::now();
    let body = "please inspect this after sleep";
    h.server.append(
        NewEvent::new(
            committee(),
            Kind::Question,
            Address::senior(&h.config.person),
            body,
        )
        .to(Address::senator(&fixture.seat.senator)),
    );
    eventually("same conversation launched", TIMEOUT, || {
        h.store().session(&sid).unwrap().filter(|s| s.is_live())
    })
    .await;
    fixture.terminal = call(h, &HostedClaude::attach_request()).await;
    let pid = fixture.pid();
    assert_ne!(old, pid);
    let inbox = common::FakeInbox::bind(h.dir.path().join("fresh.sock"));
    let mut resume = fixture.hook(
        &sid,
        HookEvent::SessionStart,
        Some("resume"),
        Some(pid),
        &[pid],
    );
    let Request::SessionHook(r) = &mut resume else {
        unreachable!()
    };
    r.socket = Some(inbox.path.clone());
    let _: HookReply = call(h, &resume).await;
    eventually("question pushed", TIMEOUT, || {
        inbox.messages().into_iter().find(|m| m.contains(body))
    })
    .await;
    println!("first_message_ms={}", first_message.elapsed().as_millis());
    assert_eq!(inbox.messages().len(), 1);
    preserve();
    assert_eq!(std::fs::read_to_string(transcript).unwrap(), "{}\n");
}

/// Always exercise one complete release and resume. Opt into the large
/// matrix and Darwin accounting explicitly on an isolated test host.
#[tokio::test]
async fn hibernation_resource_matrix() {
    use std::time::Instant;
    let measure =
        cfg!(target_os = "macos") && std::env::var_os("SENATE_HIBERNATION_BENCH").is_some();
    let counts: &[usize] = if measure { &[0, 1, 5, 20, 30] } else { &[1] };
    for &count in counts {
        let (mut h, project) = HostedClaude::setup(false, count).await;
        let sample = |stage: &str| {
            if measure {
                let home = h.paths.home();
                let mut pids = vec![std::process::id().to_string()];
                for dir in std::fs::read_dir(home.join("hosts"))
                    .into_iter()
                    .flatten()
                    .flatten()
                {
                    if !dir.path().join("host-process").exists() {
                        continue;
                    }
                    for file in ["host-process", "actor"] {
                        let v: serde_json::Value =
                            serde_json::from_slice(&std::fs::read(dir.path().join(file)).unwrap())
                                .unwrap();
                        pids.push(v["pid"].as_u64().unwrap().to_string());
                    }
                }
                let sqlite: u64 = std::fs::read_dir(home)
                    .unwrap()
                    .flatten()
                    .filter(|f| f.file_name().to_string_lossy().starts_with("state.db"))
                    .map(|f| f.metadata().unwrap().len())
                    .sum();
                let output = std::process::Command::new(
                    std::env::var_os("SENATE_HIBERNATION_BENCH").unwrap(),
                )
                .args(&pids)
                .output()
                .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                println!(
                    "sample {count} {stage} sqlite={sqlite} processes={} {}",
                    pids.len(),
                    String::from_utf8_lossy(&output.stdout).trim()
                );
            }
        };
        let mut seats = vec![];
        for i in 0..count {
            let seat =
                HostedClaude::spawn(&h, &project, &format!("bench-{i}"), HostedModel::default())
                    .await;
            let tty: PathBuf = call(
                &h,
                &Request::Attach {
                    senator: seat.senator.clone().into(),
                },
            )
            .await;
            let pid: u32 = std::fs::read_to_string(tty.with_file_name("owner"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let transcript = project.join(format!("{}.jsonl", seat.session_id));
            std::fs::write(&transcript, "{}\n").unwrap();
            let report = serde_json::from_value(serde_json::json!({
                "event":"session_start","runtime":"claude","session_id":seat.session_id,"cwd":project,
                "source":"startup","claude_pid":pid,"ancestor_pids":[pid],"transcript_path":transcript,
            })).unwrap();
            let _: ipc::HookReply = call(&h, &Request::SessionHook(report)).await;
            seats.push((seat, pid));
        }
        sample("resident");
        for (seat, pid) in &seats {
            let _: () = call(
                &h,
                &Request::Hibernate {
                    senator: seat.senator.clone().into(),
                },
            )
            .await;
            assert!(!senate_bridge::session::pid_alive(*pid));
        }
        sample("hibernated");
        let start = Instant::now();
        let latencies = futures::future::join_all(seats.iter().map(|(seat, _)| async {
            let reply: ipc::ResumeReply = ipc::request(
                &h.socket(),
                &Request::Wake {
                    senator: seat.senator.clone().into(),
                    attach: None,
                },
                TIMEOUT,
                senate_bridge::host::REQUEST_TIMEOUT,
            )
            .await
            .unwrap();
            assert_eq!(reply.session_id.as_ref(), Some(&seat.session_id));
            assert!(reply.note.is_none());
            start.elapsed().as_millis()
        }))
        .await;
        println!("wake_ms {count} {latencies:?}");
        sample("restored");
        assert!(!h.dir.path().join("typed").exists());
        h.stop().await;
    }
}

#[tokio::test]
async fn hibernation_survives_restart_and_coalesces_attach_resume_and_mail() {
    use senate_core::{Address, Kind, NewEvent};
    let mut fixture = HostedClaude::launch_with_limit(false, 1).await;
    let (sid, _, _) = fixture.sleep().await;
    let h = &mut fixture.h;
    h.stop().await;
    start(h).await;
    let list: ipc::SessionsReply = call(h, &Request::Sessions).await;
    assert_eq!(list.rows[0].hibernation, Some(ipc::Hibernation::Hibernated));
    let initial = h.store().session(&sid).unwrap().unwrap().incarnation;
    let h = &fixture.h;
    let gate = tokio::sync::Barrier::new(104);
    let senator = fixture.seat.senator.clone();
    let calls = (0..104).map(|n| {
        let senator = senator.clone();
        let barrier = &gate;
        async move {
            barrier.wait().await;
            if n < 100 {
                h.server.append(
                    NewEvent::new(
                        committee(),
                        Kind::Question,
                        Address::senior(&h.config.person),
                        format!("concurrent {n}"),
                    )
                    .to(Address::senator(&senator)),
                );
            } else if n < 103 {
                let _: PathBuf = call(
                    h,
                    &Request::Attach {
                        senator: senator.into(),
                    },
                )
                .await;
            } else {
                let _: ipc::ResumeReply = call(
                    h,
                    &Request::Resume {
                        senator: senator.into(),
                    },
                )
                .await;
            }
        }
    });
    futures::future::join_all(calls).await;
    let list: ipc::SessionsReply = call(h, &Request::Sessions).await;
    assert_eq!(list.rows.len(), 1);
    assert!(list.rows[0].is_running());
    assert!(list.orphans.is_empty());
    assert_eq!(
        h.store().session(&sid).unwrap().unwrap().incarnation,
        initial + 1
    );
    assert_eq!(
        std::fs::read_dir(&fixture.project)
            .unwrap()
            .flatten()
            .filter(|e| e
                .file_name()
                .to_string_lossy()
                .starts_with(".fixture-argv-"))
            .count(),
        2
    );
}

#[tokio::test]
async fn hibernation_missing_transcript_keeps_queue_and_stop_blocks_wake() {
    use senate_core::{Address, Kind, NewEvent};
    let fixture = HostedClaude::launch(false).await;
    let (sid, _, transcript) = fixture.sleep().await;
    let h = &fixture.h;
    let agent = &fixture.seat.senator;
    std::fs::remove_file(transcript).unwrap();
    let event = h.server.append(
        NewEvent::new(
            committee(),
            Kind::Question,
            Address::senior(&h.config.person),
            "pending",
        )
        .to(Address::senator(agent)),
    );
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let list: ipc::SessionsReply = call(h, &Request::Sessions).await;
            if list.rows[0].hibernation == Some(ipc::Hibernation::Failed) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let pending = || {
        h.store()
            .item(agent, &committee(), event.seq)
            .unwrap()
            .unwrap()
            .status
    };
    assert_eq!(pending(), senate_bridge::state::ItemStatus::Pending);
    let _: ipc::StopReply = call(
        h,
        &Request::Stop {
            session: Default::default(),
            senator: agent.clone().into(),
            force: true,
            cleanup_worktree: false,
        },
    )
    .await;
    let reply = ipc::request::<ipc::ResumeReply>(
        &h.socket(),
        &Request::Wake {
            senator: agent.clone().into(),
            attach: None,
        },
        TIMEOUT,
        TIMEOUT,
    )
    .await;
    assert!(reply.is_err());
    assert!(!h.store().session(&sid).unwrap().unwrap().is_live());
    assert_eq!(pending(), senate_bridge::state::ItemStatus::Pending);
}

#[cfg(unix)]
#[tokio::test]
async fn hibernation_automatic_is_opt_in_and_never_requests_a_checkpoint_turn() {
    let (mut h, project) = HostedClaude::setup(false, 1).await;
    h.stop().await;
    h.config.hibernation.enabled = true;
    h.config.hibernation.idle_timeout = "1s".into();
    h.config.auto_checkpoint = true;
    std::fs::write(h.dir.path().join("report-idle"), "").unwrap();
    start(&mut h).await;
    let seat = HostedClaude::spawn(&h, &project, "seat-fixture", HostedModel::default()).await;
    let terminal = call(&h, &HostedClaude::attach_request()).await;
    let fixture = HostedClaude {
        h,
        project,
        seat,
        terminal,
    };
    let sid = &fixture.seat.session_id;
    let pid = fixture.pid();
    std::fs::write(fixture.project.join(format!("{sid}.jsonl")), "{}\n").unwrap();
    let _: ipc::HookReply = call(
        &fixture.h,
        &fixture.hook(
            sid,
            ipc::HookEvent::SessionStart,
            Some("startup"),
            Some(pid),
            &[pid],
        ),
    )
    .await;
    eventually("automatic idle release", TIMEOUT, || {
        (!senate_bridge::session::pid_alive(pid)).then_some(())
    })
    .await;
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let rows: ipc::SessionsReply = call(&fixture.h, &Request::Sessions).await;
            if rows.rows[0].hibernation == Some(ipc::Hibernation::Hibernated) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!fixture.h.dir.path().join("typed").exists());
    assert!(fixture.h.store().pending().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn hibernation_automatic_accepts_hook_idle_with_senate_mcp_and_rejects_foreign_child() {
    // 1. Real hook-only idle (no OSC 7501) + persistent `senate mcp` direct child auto-hibernates.
    let (mut h, project) = HostedClaude::setup(false, 1).await;
    h.stop().await;
    h.config.hibernation.enabled = true;
    h.config.hibernation.idle_timeout = "1s".into();
    std::fs::write(h.dir.path().join("spawn-mcp"), "").unwrap();
    start(&mut h).await;
    let seat = HostedClaude::spawn(&h, &project, "seat-fixture", HostedModel::default()).await;
    let terminal = call(&h, &HostedClaude::attach_request()).await;
    let mut fixture = HostedClaude {
        h,
        project,
        seat,
        terminal,
    };
    let sid = fixture.seat.session_id.clone();
    let pid = fixture.pid();
    let mcp_pid: u32 = eventually("mcp child initialized", TIMEOUT, || {
        let pid: u32 = std::fs::read_to_string(fixture.h.dir.path().join("mcp-pid"))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let reply = std::fs::read_to_string(fixture.h.dir.path().join("mcp-reply")).ok()?;
        reply.contains("\"serverInfo\"").then_some(pid)
    })
    .await;
    assert!(senate_bridge::session::pid_alive(mcp_pid));
    std::fs::write(fixture.project.join(format!("{sid}.jsonl")), "{}\n").unwrap();
    let _: ipc::HookReply = call(
        &fixture.h,
        &fixture.hook(
            &sid,
            ipc::HookEvent::SessionStart,
            Some("startup"),
            Some(pid),
            &[pid],
        ),
    )
    .await;
    eventually(
        "automatic idle release with senate mcp child",
        TIMEOUT,
        || {
            (!senate_bridge::session::pid_alive(pid) && !senate_bridge::session::pid_alive(mcp_pid))
                .then_some(())
        },
    )
    .await;
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let rows: ipc::SessionsReply = call(&fixture.h, &Request::Sessions).await;
            if rows.rows[0].hibernation == Some(ipc::Hibernation::Hibernated) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    fixture.h.stop().await;
    drop(fixture);

    // 2. A foreign direct child (/bin/sleep) prevents automatic hibernation.
    let (mut h2, project2) = HostedClaude::setup(false, 1).await;
    h2.stop().await;
    h2.config.hibernation.enabled = true;
    h2.config.hibernation.idle_timeout = "1s".into();
    std::fs::write(h2.dir.path().join("spawn-foreign-child"), "").unwrap();
    start(&mut h2).await;
    let seat2 = HostedClaude::spawn(&h2, &project2, "seat-fixture", HostedModel::default()).await;
    let terminal2 = call(&h2, &HostedClaude::attach_request()).await;
    let mut fixture2 = HostedClaude {
        h: h2,
        project: project2,
        seat: seat2,
        terminal: terminal2,
    };
    let sid2 = fixture2.seat.session_id.clone();
    let pid2 = fixture2.pid();
    let foreign_pid: u32 = eventually("foreign child pid recorded", TIMEOUT, || {
        std::fs::read_to_string(fixture2.h.dir.path().join("foreign-pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    })
    .await;
    std::fs::write(fixture2.project.join(format!("{sid2}.jsonl")), "{}\n").unwrap();
    let _: ipc::HookReply = call(
        &fixture2.h,
        &fixture2.hook(
            &sid2,
            ipc::HookEvent::SessionStart,
            Some("startup"),
            Some(pid2),
            &[pid2],
        ),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(1400)).await;
    let rows2: ipc::SessionsReply = call(&fixture2.h, &Request::Sessions).await;
    assert_eq!(rows2.rows[0].hibernation, None);
    assert!(senate_bridge::session::pid_alive(pid2));
    assert!(senate_bridge::session::pid_alive(foreign_pid));
    let _: ipc::StopReply = call(
        &fixture2.h,
        &Request::Stop {
            session: Default::default(),
            senator: fixture2.seat.senator.clone().into(),
            force: true,
            cleanup_worktree: false,
        },
    )
    .await;
    fixture2.h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hibernation_agy_releases_presence_and_resumes_without_seed() {
    let mut h = Harness::new().await;
    h.dir = tempfile::tempdir_in("/tmp").unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    h.paths.ensure_home().unwrap();
    let project = h.workdir("agy-sleep", None);
    let conversation = "8f3bfd5c-8289-4ae3-a477-afaee15f2bad";
    let program = agy_fixture(h.dir.path(), conversation);
    let presence = h
        .paths
        .home()
        .join("fixture-agy-profile/.gemini/antigravity-cli/presence");
    std::fs::create_dir_all(&presence).unwrap();
    let file = presence.join(format!("{conversation}.lock"));
    let script = std::fs::read_to_string(&program).unwrap().replacen(
        "#!/bin/sh",
        &format!(
            r#"#!/bin/sh
if [ "$1" != models ] && [ -z "$FIXTURE_LOCK" ]; then
    exec python3 -I -c 'import os,fcntl,sys
f=open(sys.argv[1],"a")
fcntl.flock(f,fcntl.LOCK_EX|fcntl.LOCK_NB)
os.set_inheritable(f.fileno(),True)
os.environ["FIXTURE_LOCK"]="1"
os.execv(sys.argv[2],sys.argv[2:])' {file:?} "$0" "$@"
fi"#
        ),
        1,
    );
    std::fs::write(&program, script).unwrap();
    std::fs::write(h.paths.config(), format!("[agy]\nbin = {program:?}\n")).unwrap();
    common::native_agy_profile(&h);
    start(&mut h).await;
    let seat: SpawnReply = call(
        &h,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Agy),
            profile: None,
            committee: committee(),
            alias: None,
            duty: None,
            cwd: project.clone().into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
            machine: None,
        },
    )
    .await;
    let lock = std::fs::File::open(&file).unwrap();
    assert!(matches!(
        lock.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    eventually("agy bootstrap stop finished", TIMEOUT, || {
        project.join(".fixture-ended").exists().then_some(())
    })
    .await;
    let _: () = call(
        &h,
        &Request::Hibernate {
            senator: seat.senator.clone().into(),
        },
    )
    .await;
    lock.try_lock_shared().unwrap();
    drop(lock);
    let reply: ipc::ResumeReply = call(
        &h,
        &Request::Wake {
            senator: seat.senator.clone().into(),
            attach: None,
        },
    )
    .await;
    assert_eq!(reply.session_id.as_ref(), Some(&seat.session_id));
    let tty: PathBuf = call(
        &h,
        &Request::Attach {
            senator: seat.senator.into(),
        },
    )
    .await;
    let argv = hosted_fixture_argv(&tty, &project, TIMEOUT).await;
    assert_eq!(argv[0], format!("--conversation={conversation}"));
    assert!(!argv.iter().any(|s| s.starts_with("--prompt-interactive")));
    h.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn hibernation_rejects_forged_and_late_hooks_and_remains_wakeable() {
    use senate_bridge::session::Runtime;
    use tokio::io::AsyncWriteExt as _;

    let mut fixture = HostedClaude::launch(false).await;
    let actor_meta = fixture.terminal.parent().unwrap().join("actor");
    let (sid, _old, _transcript) = fixture.sleep().await;
    let h = &fixture.h;
    // Simulate pruned host metadata (5m sweep or dedicated Codex teardown) so
    // `hosted_actor` cannot save an unfenced hook registration.
    let _ = std::fs::remove_file(&actor_meta);

    // 1. Runtime-mismatch forged hook on an ended/hibernated session is rejected.
    let mut forged = fixture.hook(
        &sid,
        ipc::HookEvent::SessionStart,
        Some("resume"),
        None,
        &[],
    );
    if let Request::SessionHook(report) = &mut forged {
        report.runtime = Runtime::Codex;
    }
    assert!(
        ipc::request::<Option<ipc::HookReply>>(&h.socket(), &forged, TIMEOUT, TIMEOUT)
            .await
            .is_err()
    );

    // 2. External subprocess hook (distinct peer PID) claiming the hibernated session ID
    //    cannot overwrite native ownership, clear `host_id`, or flip the seat live.
    let mut child_cmd = tokio::process::Command::new(BIN);
    senate_bridge::testenv::isolate_async(&mut child_cmd, h.dir.path());
    child_cmd
        .args(["hook", "session-start"])
        .env("SENATE_HOME", h.paths.home())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut hook_child = child_cmd.spawn().unwrap();
    let payload = serde_json::json!({
        "session_id": sid,
        "cwd": fixture.project,
    })
    .to_string();
    let mut stdin = hook_child.stdin.take().unwrap();
    stdin.write_all(payload.as_bytes()).await.unwrap();
    drop(stdin);
    let _ = tokio::time::timeout(TIMEOUT, hook_child.wait_with_output())
        .await
        .unwrap()
        .unwrap();

    assert!(!h.store().session(&sid).unwrap().unwrap().is_live());
    let listed: ipc::SessionsReply = call(h, &Request::Sessions).await;
    assert_eq!(
        listed.rows[0].hibernation,
        Some(ipc::Hibernation::Hibernated)
    );
    assert!(!listed.rows[0].paused);

    // 3. `Request::Resume` (used by macOS/iOS app-core `resumeSession`) wakes the seat cleanly.
    let resumed: ipc::ResumeReply = call(
        h,
        &Request::Resume {
            senator: fixture.seat.senator.clone().into(),
        },
    )
    .await;
    assert_eq!(resumed.session_id.as_deref(), Some(sid.as_str()));
    assert!(h.store().session(&sid).unwrap().unwrap().is_live());
    fixture.h.stop().await;
}
