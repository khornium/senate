//! The `senate` binary itself. Every spawn gets a temp HOME and
//! SENATE_HOME and has the CLAUDE_* session variables removed, so nothing
//! can reach the real Claude Code configuration or a real inbox socket.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::*;
use senate_bridge::state::ItemStatus;
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_senate");

fn bridge(home: &Path, senate_home: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    senate_bridge::testenv::isolate(&mut cmd, home);
    // The full form, which most of these tests read; `brief` is the default.
    cmd.env("HOME", home)
        .env("SENATE_HOME", senate_home)
        .env("SENATE_VERBOSE", "1");
    cmd
}

/// As a person runs it day to day: the brief output.
fn brief(home: &Path, senate_home: &Path) -> Command {
    let mut cmd = bridge(home, senate_home);
    cmd.env_remove("SENATE_VERBOSE");
    cmd
}

fn run_with_stdin(mut cmd: Command, stdin: &str) -> Output {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[tokio::test]
async fn observe_lines_cli_cannot_issue_from_a_terminal_without_app_consent() {
    use tokio::io::AsyncReadExt;

    let home = tempfile::tempdir().unwrap();
    for policy in ["auto", "published"] {
        let mut command = tokio::process::Command::from(bridge(home.path(), home.path()));
        command.args([
            "observe", "token", "create", "--name", "fixture", "--scope", "lines", "--lines",
            policy,
        ]);
        command.kill_on_drop(true);
        let (mut tty, pts) = pty_process::open().unwrap();
        let mut child = pty_process::Command::from(command).spawn(pts).unwrap();
        let (status, output) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut output = Vec::new();
            match tty.read_to_end(&mut output).await {
                // Linux PTYs report EIO after the child closes the slave.
                Ok(_) => {}
                Err(error) if error.raw_os_error() == Some(libc::EIO) => {}
                Err(error) => panic!("could not read terminal: {error}"),
            }
            (child.wait().await.unwrap(), output)
        })
        .await
        .unwrap();
        let output = String::from_utf8_lossy(&output);
        assert!(!status.success(), "{output}");
        assert!(!output.contains("obs1_"), "{output}");
        assert!(
            output.contains("confirmation") || output.contains("daemon is not running"),
            "{output}"
        );
    }
}

fn hook_input(session: &str, cwd: &Path, event: &str) -> String {
    json!({"session_id": session, "cwd": cwd, "hook_event_name": event, "source": "startup"})
        .to_string()
}

#[test]
fn profiles_list_configured_settings_and_doctor_reports_an_invalid_profile() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let paths = senate_bridge::Paths::new(dir.path().join("senate"));
    paths.ensure_home().unwrap();
    let config = r#"
person = "alice"
[local]
[profiles.review]
runtime = "codex"
model = "astra"
effort = "high"
speed = "ultrafast"
note = "Use for independent diff review."
[profiles.investigate]
runtime = "claude"
note = "Use for diagnosis."
"#;
    std::fs::write(paths.config(), config).unwrap();
    let command = || bridge(dir.path(), paths.home());
    let out = command().arg("profiles").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        concat!(
            "investigate\tclaude\tdefault\tdefault\tdefault\tUse for diagnosis.\n",
            "review\tcodex\tastra\thigh\tultrafast\tUse for independent diff review.\n"
        )
    );

    for (broken, expected) in [
        (
            config.replace("high", "unsupported"),
            "codex does not take the effort",
        ),
        (
            config.replace("runtime = \"codex\"", "runtime = \"claude\""),
            "claude does not take a speed",
        ),
    ] {
        std::fs::write(paths.config(), broken).unwrap();
        let out = command()
            .args(["setup", "doctor", "--json"])
            .env("PATH", dir.path())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{out:?}");
        let report = String::from_utf8(out.stdout).unwrap();
        assert!(report.contains("[profiles.review]"), "{report}");
        assert!(report.contains(expected), "{report}");
    }
}

#[test]
fn hooks_exit_zero_and_skip_git_without_a_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let git = dir.path().join("git");
    let git_started = dir.path().join("git-started");
    std::fs::write(&git, "#!/bin/sh\n: > \"$TEST_HOOK_GIT_WITNESS\"\nexit 1\n").unwrap();
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o700)).unwrap();
    let hook = |sub: &str| {
        let mut cmd = bridge(dir.path(), &dir.path().join("senate"));
        cmd.args(["hook", sub])
            .env("PATH", dir.path())
            .env("TEST_HOOK_GIT_WITNESS", &git_started);
        cmd
    };
    for (sub, event) in [
        ("session-start", "SessionStart"),
        ("user-prompt-submit", "UserPromptSubmit"),
        ("session-end", "SessionEnd"),
    ] {
        let out = run_with_stdin(hook(sub), &hook_input("s", dir.path(), event));
        assert!(out.status.success(), "{sub}: {out:?}");
        assert!(
            out.stdout.is_empty(),
            "{sub} printed {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(out.stderr.is_empty(), "{sub}: {out:?}");
        assert!(
            !git_started.exists(),
            "{sub} ran git before contacting the daemon"
        );
    }
    let out = run_with_stdin(hook("user-prompt-submit"), "this is not json");
    assert!(out.status.success() && out.stdout.is_empty());
    assert!(
        !senate_bridge::Paths::new(dir.path().join("senate"))
            .hook_drops_log()
            .exists()
    );
}

#[tokio::test]
async fn codex_hooks_exit_quietly_when_the_daemon_refuses_session_authority() {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

    let dir = tempfile::tempdir().unwrap();
    let paths = senate_bridge::Paths::new(dir.path());
    let listener = tokio::net::UnixListener::bind(paths.socket()).unwrap();
    for (sub, event, op) in [
        ("session-start", "SessionStart", "session_hook"),
        ("user-prompt-submit", "UserPromptSubmit", "session_hook"),
        ("stop", "Stop", "waiting"),
        ("session-end", "SessionEnd", "session_end"),
    ] {
        let mut cmd = bridge(dir.path(), paths.home());
        cmd.args(["hook", sub, "--runtime", "codex"]);
        let input = hook_input("codex-thread", dir.path(), event);
        let child = tokio::task::spawn_blocking(move || run_with_stdin(cmd, &input));
        let (socket, _) = tokio::time::timeout(WAIT, listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut socket = tokio::io::BufReader::new(socket);
        let mut line = String::new();
        tokio::time::timeout(WAIT, socket.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["op"], op);
        socket
            .write_all(b"{\"ok\":false,\"error\":{\"code\":\"bad_request\",\"message\":\"This window lost its Senate connection.\"}}\n")
            .await
            .unwrap();
        let output = child.await.unwrap();
        assert!(
            output.status.success() && output.stdout.is_empty() && output.stderr.is_empty(),
            "{sub}: {output:?}"
        );
    }
}

#[tokio::test]
async fn codex_session_end_exits_when_hook_preparation_stalls() {
    let dir = tempfile::tempdir().unwrap();
    let paths = senate_bridge::Paths::new(dir.path());
    let listener = tokio::net::UnixListener::bind(paths.socket()).unwrap();
    let senate = dir.path().join(".senate");
    std::fs::create_dir(&senate).unwrap();
    // git fact preparation reads this file using Tokio's blocking pool.
    // A pipe with no writer holds that read past the CLI timeout.
    assert!(
        Command::new("mkfifo")
            .arg(senate.join("committee"))
            .status()
            .unwrap()
            .success()
    );
    let mut cmd = tokio::process::Command::from(bridge(dir.path(), paths.home()));
    let mut child = cmd
        .args(["hook", "session-end", "--runtime", "codex"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    {
        use tokio::io::AsyncWriteExt as _;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(hook_input("codex-thread", dir.path(), "SessionEnd").as_bytes())
            .await
            .unwrap();
    }
    let output = tokio::time::timeout(WAIT, async {
        let (_socket, _) = listener.accept().await.unwrap();
        child.wait_with_output().await.unwrap()
    })
    .await
    .expect("SessionEnd exited with the preparation task still blocked");
    assert!(
        output.status.success() && output.stdout.is_empty() && output.stderr.is_empty(),
        "{output:?}"
    );
}

#[tokio::test]
async fn a_hook_timeout_leaves_a_bounded_local_trace_without_a_daemon_reply() {
    use senate_bridge::hook::STDIN_BUDGET;
    use tokio::io::AsyncBufReadExt as _;

    let dir = tempfile::tempdir().unwrap();
    let paths = senate_bridge::Paths::new(dir.path().join("senate"));
    paths.ensure_home().unwrap();

    for stalled in [false, true] {
        let listener = if stalled {
            // The next append must stay under the cap even if the file is full.
            std::fs::write(paths.hook_drops_log(), vec![b'x'; 64 * 1024]).unwrap();
            Some(tokio::net::UnixListener::bind(paths.socket()).unwrap())
        } else {
            None
        };
        let mut cmd = tokio::process::Command::from(bridge(dir.path(), paths.home()));
        cmd.args(["hook", "session-end", "--codex"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let began = std::time::Instant::now();
        let mut child = cmd.spawn().unwrap();
        let _hold_stdin_open = child.stdin.take().unwrap();
        // The unit test pins the internal deadlines. This watchdog keeps an
        // unresponsive child from holding the subprocess fixture open.
        let out = tokio::time::timeout(WAIT, async {
            let _unanswered = if let Some(listener) = listener {
                let (socket, _) = listener.accept().await.unwrap();
                let mut reader = tokio::io::BufReader::new(socket);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["op"], "hook_dropped");
                Some(reader)
            } else {
                None
            };
            child.wait_with_output().await.unwrap()
        })
        .await
        .expect("the hook exited with stdin held open");
        assert!(began.elapsed() >= STDIN_BUDGET);
        assert!(
            out.status.success() && out.stdout.is_empty() && out.stderr.is_empty(),
            "{out:?}"
        );
        let log = std::fs::read_to_string(paths.hook_drops_log()).unwrap();
        assert!(log.len() <= 64 * 1024);
        let lines: Vec<_> = log.lines().collect();
        assert_eq!(lines.len(), 1);
        let drop: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(drop["reason"], "stdin_timeout");
        assert_eq!(drop["report"]["kind"], "session_end");
        assert_eq!(drop["report"]["runtime_hint"], "codex");
        assert_eq!(drop["report"]["parent_pid"], std::process::id());
        assert_eq!(
            std::fs::metadata(paths.hook_drops_log())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[tokio::test]
async fn a_hook_timeout_does_not_create_a_missing_senate_home() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("senate");
    let mut cmd = tokio::process::Command::from(bridge(dir.path(), &home));
    let mut child = cmd
        .args(["hook", "session-start"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let _hold_stdin_open = child.stdin.take().unwrap();
    let out = tokio::time::timeout(WAIT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        out.status.success() && out.stdout.is_empty() && out.stderr.is_empty(),
        "{out:?}"
    );
    assert!(!home.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_hook_binary_registers_and_returns_queued_items() {
    let mut h = Harness::new().await;
    h.start().await;
    let wd = h.workdir("b", Some("refund-v2"));
    let home = h.dir.path().to_path_buf();
    let senate = h.paths.home().to_path_buf();

    let start = {
        let mut cmd = bridge(&home, &senate);
        cmd.args(["hook", "session-start"])
            .env("CLAUDE_PID", std::process::id().to_string());
        let input = hook_input("b1", &wd, "SessionStart");
        tokio::task::spawn_blocking(move || run_with_stdin(cmd, &input))
            .await
            .unwrap()
    };
    assert!(start.status.success());
    let out: Value = serde_json::from_slice(&start.stdout).unwrap();
    assert_eq!(out["hookSpecificOutput"]["hookEventName"], "SessionStart");
    let s = h.store().session("b1").unwrap().unwrap();
    assert_eq!(s.claude_pid, Some(std::process::id()));
    assert_eq!(s.socket, None, "no inbox socket in this environment");
    let status: senate_bridge::ipc::StatusReply = senate_bridge::ipc::request(
        &h.socket(),
        &senate_bridge::ipc::Request::Status,
        WAIT,
        WAIT,
    )
    .await
    .unwrap();
    assert!(status.dropped_hooks.is_none());
    assert!(!h.paths.hook_drops_log().exists());

    h.wait_stream_of("refund-v2", "claude-b1").await;
    h.server
        .append(relayed_to(senator("claude-b1"), "via the real binary"));
    eventually("held for hooks", WAIT, || {
        let i = h.item_of("claude-b1", 1)?;
        (i.status == ItemStatus::Queued).then_some(())
    })
    .await;
    let prompt = {
        let mut cmd = bridge(&home, &senate);
        cmd.args(["hook", "user-prompt-submit"])
            .env("CLAUDE_PID", std::process::id().to_string());
        let input = hook_input("b1", &wd, "UserPromptSubmit");
        tokio::task::spawn_blocking(move || run_with_stdin(cmd, &input))
            .await
            .unwrap()
    };
    assert!(prompt.status.success());
    let out: Value = serde_json::from_slice(&prompt.stdout).unwrap();
    assert_eq!(
        out["hookSpecificOutput"]["hookEventName"],
        "UserPromptSubmit"
    );
    assert!(context(&out).contains("via the real binary"));
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn debug_push_writes_the_inbox_framing() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = FakeInbox::bind(dir.path().join("inbox.sock"));
    let mut cmd = bridge(dir.path(), &dir.path().join("senate"));
    cmd.args(["debug", "push", "--socket"])
        .arg(&inbox.path)
        .args(["--token", "t0k", "--text", "hello\nworld"]);
    let out = tokio::task::spawn_blocking(move || cmd.output().unwrap())
        .await
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("pushed 11 chars"));
    let conns = eventually("the push", WAIT, || {
        let c = inbox.connections();
        (!c.is_empty()).then_some(c)
    })
    .await;
    assert_eq!(conns[0][0], r#"{"type":"auth","token":"t0k"}"#);
    assert_eq!(
        conns[0][1],
        r#"{"type":"user","message":{"role":"user","content":"hello\nworld"}}"#
    );

    let mut no_token = bridge(dir.path(), &dir.path().join("senate"));
    no_token
        .args(["debug", "push", "--socket"])
        .arg(&inbox.path)
        .args(["--text", "x"]);
    let out = tokio::task::spawn_blocking(move || no_token.output().unwrap())
        .await
        .unwrap();
    assert!(!out.status.success(), "a token is required");
}

fn fake_claude(dir: &Path) -> (PathBuf, PathBuf) {
    let log = dir.join("claude.log");
    let bin = dir.join("fake-claude");
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\nprintf '%s|%s\\n' \"$CLAUDE_CONFIG_DIR\" \"$*\" >> '{}'\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

#[test]
fn install_is_a_dry_run_without_yes_and_idempotent_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let claude_dir = dir.path().join("claude-config");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let settings = claude_dir.join("settings.json");
    let original = json!({
        "model": "opus",
        "permissions": {"allow": ["Bash(ls:*)"]},
        "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "say done"}]}]}
    });
    std::fs::write(&settings, serde_json::to_string_pretty(&original).unwrap()).unwrap();
    let before = std::fs::read(&settings).unwrap();
    let (claude_bin, log) = fake_claude(dir.path());
    let exe = std::fs::canonicalize(BIN).unwrap();
    let install = |yes: bool| {
        let mut cmd = bridge(dir.path(), &dir.path().join("senate"));
        cmd.args(["setup", "install", "--no-codex"])
            .arg("--claude-dir")
            .arg(&claude_dir)
            .arg("--claude-bin")
            .arg(&claude_bin);
        if yes {
            cmd.arg("--yes");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };

    // Dry run: shows everything, writes nothing.
    let text = install(false);
    assert!(text.contains("dry run"), "{text}");
    assert!(
        text.contains(&format!(
            "will run: CLAUDE_CONFIG_DIR={} {} mcp add --scope user senate -- {} mcp",
            claude_dir.display(),
            claude_bin.display(),
            exe.display()
        )),
        "{text}"
    );
    assert!(text.contains(&format!(
        "+ hooks.SessionStart: {} hook session-start",
        exe.display()
    )));
    assert!(text.contains("+ hooks.UserPromptSubmit"));
    assert!(text.contains("+ hooks.SessionEnd"));
    assert!(text.contains("+ crossSessionInbound: \"accept\""));
    assert!(text.contains("dropped after 5 minutes"));
    assert!(text.contains("Nothing was written"));
    assert_eq!(std::fs::read(&settings).unwrap(), before);
    assert!(!log.exists(), "dry run must not call claude");
    let command = claude_dir.join("commands").join("senate.md");
    assert!(
        text.contains("will write: the /senate slash command"),
        "{text}"
    );
    assert!(!command.exists(), "dry run writes no command");

    // --yes: merged, other keys and hooks kept, MCP registered via the CLI.
    let text = install(true);
    assert!(text.contains("Done."), "{text}");
    let merged: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    assert_eq!(merged["model"], "opus");
    assert_eq!(merged["permissions"], original["permissions"]);
    assert_eq!(merged["hooks"]["Stop"][0], original["hooks"]["Stop"][0]);
    assert_eq!(
        merged["hooks"]["Stop"][1]["hooks"][0]["command"],
        format!("{} hook stop --runtime claude", exe.display())
    );
    assert_eq!(merged["crossSessionInbound"], "accept");
    for (event, sub) in [
        ("SessionStart", "session-start"),
        ("UserPromptSubmit", "user-prompt-submit"),
        ("SessionEnd", "session-end"),
    ] {
        let groups = merged["hooks"][event].as_array().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["hooks"][0]["type"], "command");
        assert_eq!(
            groups[0]["hooks"][0]["command"],
            format!("{} hook {sub} --runtime claude", exe.display())
        );
    }
    assert_eq!(
        std::fs::read(claude_dir.join("settings.json.bak")).unwrap(),
        before
    );
    let md = std::fs::read_to_string(&command).unwrap();
    assert!(
        md.contains("mcp__senate__inbox") && md.contains("take <seq>"),
        "{md}"
    );
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        calls.trim(),
        format!(
            "{}|mcp add --scope user senate -- {} mcp",
            claude_dir.display(),
            exe.display()
        )
    );

    // Claude records the server where install looks for it; a second run is a no-op.
    std::fs::write(
        claude_dir.join(".claude.json"),
        json!({"mcpServers": {"senate": {"type": "stdio", "command": exe, "args": ["mcp"]}}})
            .to_string(),
    )
    .unwrap();
    let after_first = std::fs::read(&settings).unwrap();
    let text = install(true);
    assert!(
        text.contains("Harness configuration is up to date."),
        "{text}"
    );
    assert!(text.contains("already registered"));
    assert!(text.contains("already up to date"));
    assert_eq!(
        std::fs::read(&settings).unwrap(),
        after_first,
        "byte-identical"
    );
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        calls,
        "claude not called again"
    );

    // A /senate command of the user's own is not overwritten.
    std::fs::write(&command, "my own /senate").unwrap();
    let text = install(true);
    assert!(text.contains("left alone"), "{text}");
    assert_eq!(std::fs::read_to_string(&command).unwrap(), "my own /senate");
}

/// With `locale = "zh"` in bridge.toml, install reports in Chinese and
/// writes the Chinese slash command; the hooks and the MCP server are the
/// same.
#[test]
fn install_reports_in_the_bridges_locale() {
    let dir = tempfile::tempdir().unwrap();
    let senate = dir.path().join("senate");
    std::fs::create_dir_all(&senate).unwrap();
    std::fs::write(senate.join("bridge.toml"), "locale = \"zh\"\n").unwrap();
    let claude_dir = dir.path().join("claude-config");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let (claude_bin, _log) = fake_claude(dir.path());
    let exe = std::fs::canonicalize(BIN).unwrap();
    let install = |yes: bool| {
        let mut cmd = bridge(dir.path(), &senate);
        cmd.args(["setup", "install", "--no-codex"])
            .arg("--claude-dir")
            .arg(&claude_dir)
            .arg("--claude-bin")
            .arg(&claude_bin);
        if yes {
            cmd.arg("--yes");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let text = install(false);
    assert!(
        text.starts_with("senate setup install（演练：不加 --yes 什么都不写）"),
        "{text}"
    );
    assert!(text.contains(&format!(
        "+ hooks.SessionStart: {} hook session-start",
        exe.display()
    )));
    assert!(text.contains("5 分钟后被丢弃"), "{text}");
    assert!(text.contains("什么都没写"), "{text}");
    let text = install(true);
    assert!(text.contains("完成。"), "{text}");
    let md = std::fs::read_to_string(claude_dir.join("commands").join("senate.md")).unwrap();
    assert!(md.contains("Senate 命令：`$ARGUMENTS`"), "{md}");
    assert!(md.contains("mcp__senate__inbox"), "{md}");
}

#[test]
fn install_sets_up_codex_in_its_config_toml() {
    let dir = tempfile::tempdir().unwrap();
    let claude_dir = dir.path().join("claude-config");
    let codex_home = dir.path().join("codex-home");
    std::fs::create_dir_all(&claude_dir).unwrap();
    std::fs::create_dir_all(&codex_home).unwrap();
    let config = codex_home.join("config.toml");
    let original = "# mine\nmodel = \"gpt-6\"\n\n[mcp_servers.other]\nurl = \"https://x/mcp\"\n";
    std::fs::write(&config, original).unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
    let (claude_bin, _log) = fake_claude(dir.path());
    let exe = std::fs::canonicalize(BIN).unwrap();
    let senate = dir.path().join("senate");
    std::fs::create_dir(&senate).unwrap();
    std::fs::write(
        senate.join("senate.toml"),
        "[codex]\nlisten = 'unix:///custom.sock'",
    )
    .unwrap();
    let install = |yes: bool| {
        let mut cmd = bridge(dir.path(), &dir.path().join("senate"));
        cmd.env("PATH", dir.path())
            .args(["setup", "install", "--no-agy", "--codex", "--codex-home"])
            .arg(&codex_home)
            .arg("--claude-dir")
            .arg(&claude_dir)
            .arg("--claude-bin")
            .arg(&claude_bin);
        if yes {
            cmd.arg("--yes");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };

    let text = install(false);
    assert!(
        text.contains(&format!(
            "4. {} (Codex)",
            config.canonicalize().unwrap().display()
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "+ mcp_servers.senate: {} mcp --runtime codex",
            exe.display()
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "+ hooks.SessionStart: {} hook session-start --runtime codex",
            exe.display()
        )),
        "{text}"
    );
    assert!(text.contains("[[hooks.UserPromptSubmit.hooks]]"), "{text}");
    assert!(text.contains("+ hooks.state."), "{text}");
    assert!(!text.contains("codex app-server daemon start"), "{text}");
    assert!(text.contains("codex --remote unix://"), "{text}");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), original);

    let text = install(true);
    assert!(text.contains("Done."), "{text}");
    let written = std::fs::read_to_string(&config).unwrap();
    assert!(written.starts_with(original.trim_end()), "{written}");
    let parsed: toml::Value = toml::from_str(&written).unwrap();
    assert_eq!(
        parsed["mcp_servers"]["senate"]["command"].as_str(),
        exe.to_str()
    );
    for (event, sub) in [
        ("SessionStart", "session-start"),
        ("UserPromptSubmit", "user-prompt-submit"),
        ("SessionEnd", "session-end"),
    ] {
        assert_eq!(
            parsed["hooks"][event][0]["hooks"][0]["command"].as_str(),
            Some(format!("{} hook {sub} --runtime codex", exe.display()).as_str())
        );
    }
    assert_eq!(
        std::fs::read_to_string(codex_home.join("config.toml.bak")).unwrap(),
        original
    );
    let mode = std::fs::metadata(&config).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    // Claude's part is now installed too; the second run touches nothing.
    std::fs::write(
        claude_dir.join(".claude.json"),
        json!({"mcpServers": {"senate": {"type": "stdio", "command": exe, "args": ["mcp"]}}})
            .to_string(),
    )
    .unwrap();
    let text = install(true);
    assert!(
        text.contains("Harness configuration is up to date."),
        "{text}"
    );
    assert_eq!(std::fs::read_to_string(&config).unwrap(), written);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn harness_bootstrap_lifecycle() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let root = dir.path();
    let senate = root.join("senate");
    std::fs::create_dir(&senate).unwrap();
    let codex_home = root.join("custom-home");
    let config = codex_home.join("config.toml");
    common::fake_codex::lifecycle_bin(root);
    let fake = common::fake_codex::FakeCodex::bind(root.join("codex.sock"));
    let (claude, _) = fake_claude(root);
    std::fs::rename(claude, root.join("claude")).unwrap();
    let command = || {
        let mut cmd = brief(root, &senate);
        cmd.env(
            "PATH",
            std::env::join_paths([root, Path::new("/usr/bin"), Path::new("/bin")]).unwrap(),
        )
        .env("CODEX_HOME", &codex_home);
        cmd
    };
    let install = |args: &[&str]| {
        let out = command()
            .args(["setup", "install", "--agy"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let actions = || std::fs::read_to_string(root.join("actions")).unwrap_or_default();
    let preview = install(&[]);
    assert!(!preview.contains("codex app-server daemon"), "{preview}");
    assert!(!config.exists() && actions().is_empty() && !root.join("probes").exists());
    std::fs::write(
        senate.join("senate.toml"),
        "[codex]\nhosted_app_server = 'shared'\n",
    )
    .unwrap();
    let preview = install(&[]);
    assert!(!preview.contains("codex app-server daemon"), "{preview}");
    assert!(!config.exists() && actions().is_empty() && !root.join("probes").exists());
    install(&["--yes"]);
    assert_eq!(actions(), "bootstrap\n");
    assert_eq!(
        std::fs::read_to_string(root.join("homes")).unwrap().trim(),
        codex_home.canonicalize().unwrap().to_str().unwrap()
    );

    // No drift, even with a force flag. Changing only the config now requires restart.
    install(&["--yes", "--restart"]);
    assert_eq!(actions(), "bootstrap\n");
    std::fs::write(&config, "").unwrap();
    assert!(!install(&[]).contains("codex app-server daemon"));
    assert_eq!(actions(), "bootstrap\n");
    install(&["--yes"]);
    assert_eq!(actions(), "bootstrap\nrestart\n");

    fake.state.lock().unwrap().loaded_list_unsupported = true;
    std::fs::write(&config, "").unwrap();
    let unknown = install(&["--yes"]);
    assert!(
        unknown.contains("Could not verify") && unknown.contains("codex app-server daemon restart"),
        "{unknown}"
    );
    assert_eq!(actions(), "bootstrap\nrestart\n");
    fake.state.lock().unwrap().loaded_list_unsupported = false;
    fake.idle("native-session");
    std::fs::write(&config, "").unwrap();
    let deferred = install(&["--yes"]);
    assert!(
        deferred.contains("loaded sessions")
            && deferred.contains("codex app-server daemon restart"),
        "{deferred}"
    );
    assert_eq!(actions(), "bootstrap\nrestart\n");
    std::fs::write(&config, "").unwrap();
    install(&["--yes", "--restart"]);
    assert_eq!(actions(), "bootstrap\nrestart\nrestart\n");

    std::fs::remove_file(root.join("running")).unwrap();
    std::fs::write(root.join("fail-bootstrap"), "").unwrap();
    install(&["--yes"]);
    assert!(actions().ends_with("bootstrap\nstart\n"));
    std::fs::remove_file(root.join("running")).unwrap();
    std::fs::write(root.join("fail-start"), "").unwrap();
    std::fs::write(&config, "").unwrap();
    let agy_config = root.join(".gemini/config/mcp_config.json");
    std::fs::remove_file(&agy_config).unwrap();
    let failed = install(&["--yes"]);
    assert!(
        failed.contains("fixture bootstrap failure") && failed.contains("fixture start failure"),
        "{failed}"
    );
    assert!(
        std::fs::read_to_string(&config)
            .unwrap()
            .contains("hooks.SessionStart")
    );
    assert!(agy_config.exists());
    let before = actions();
    let probes = std::fs::read(root.join("probes")).unwrap();
    std::fs::write(
        senate.join("senate.toml"),
        "[codex]\nlisten = 'unix:///custom.sock'",
    )
    .unwrap();
    std::fs::write(&config, "").unwrap();
    install(&["--yes", "--restart"]);
    assert_eq!(actions(), before);
    assert_eq!(std::fs::read(root.join("probes")).unwrap(), probes);
}

#[test]
fn doctor_accepts_detected_runtimes_with_empty_profiles() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let root = dir.path();
    common::fake_codex::lifecycle_bin(root);
    for name in ["claude", "agy"] {
        std::os::unix::fs::symlink("/usr/bin/true", root.join(name)).unwrap();
    }
    let home = root.join("senate");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("senate.toml"), "person = 'alice'\n[local]\n").unwrap();
    let output = bridge(root, &home)
        .env("PATH", root)
        .args(["setup", "doctor", "--json"])
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let checks = report["checks"].as_array().unwrap();
    for id in [
        "install.claude",
        "install.codex",
        "install.agy",
        "install.agy.grant",
    ] {
        let check = checks.iter().find(|check| check["id"] == id).unwrap();
        assert_eq!(check["status"], "info", "{check}");
        assert!(check.get("fix").is_none());
    }
    std::fs::write(
        home.join("senate.toml"),
        "person = 'alice'\n[local]\n[codex]\nhosted_app_server = 'shared'\n",
    )
    .unwrap();
    let output = bridge(root, &home)
        .env("PATH", root)
        .args(["setup", "doctor", "--json"])
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "install.codex")
        .unwrap();
    assert_eq!(check["status"], "warn", "{check}");
    assert_eq!(check["fix"], "senate setup install --yes");
    assert!(!root.join(".claude.json").exists());
    assert!(!root.join(".claude/settings.json").exists());
    assert!(!root.join(".codex/config.toml").exists());
    assert!(!root.join(".gemini/antigravity-cli/settings.json").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn harness_bootstrap_doctor_and_service_use_the_managed_daemon() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let root = dir.path();
    common::fake_codex::lifecycle_bin(root);
    let _server = common::fake_codex::FakeCodex::bind(root.join("codex.sock"));
    // Keep the service manager off PATH, including when doctor verifies the repair.
    let nc = ["/usr/bin/nc", "/bin/nc"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
        .unwrap();
    std::os::unix::fs::symlink(nc, root.join("nc")).unwrap();
    let (claude, _) = fake_claude(root);
    std::fs::rename(claude, root.join("claude")).unwrap();
    let paths = senate_bridge::Paths::new(root.join("senate"));
    paths.ensure_home().unwrap();
    let run = |args: &[&str]| {
        bridge(root, paths.home())
            .env("PATH", root)
            .args(args)
            .output()
            .unwrap()
    };
    let report = |args: &[&str]| {
        let out = run(args);
        let report: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"));
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "codex.app_server")
            .unwrap()
            .clone()
    };
    std::fs::write(paths.config(), "person = 'alice'\n[local]\n").unwrap();
    assert_eq!(report(&["setup", "doctor", "--json"])["status"], "info");
    assert_eq!(
        report(&["setup", "doctor", "--fix", "--json"])["status"],
        "info"
    );
    assert!(!root.join("actions").exists());
    std::fs::write(
        paths.config(),
        "person = 'alice'\n[local]\n[codex]\nhosted_app_server = 'shared'\n",
    )
    .unwrap();
    assert_eq!(report(&["setup", "doctor", "--json"])["status"], "fail");
    let probes = std::fs::read(root.join("probes")).unwrap();
    let service = run(&[
        "setup",
        "service",
        "install",
        "--senated",
        "/fixture/senated",
    ]);
    assert!(
        service.status.success()
            && !String::from_utf8_lossy(&service.stdout).contains("codex app-server daemon"),
        "{service:?}"
    );
    assert!(!root.join("actions").exists());
    assert_eq!(std::fs::read(root.join("probes")).unwrap(), probes);
    assert_eq!(
        report(&["setup", "doctor", "--fix", "--json"])["status"],
        "ok"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("actions")).unwrap(),
        "bootstrap\n"
    );
    for file in [
        ".codex/config.toml",
        ".claude/settings.json",
        ".claude.json",
        ".gemini/antigravity-cli/settings.json",
    ] {
        assert!(!root.join(file).exists(), "{file}");
    }
    assert!(!paths.home().join("bin").exists());
    assert!(
        !root
            .join("Library/LaunchAgents/dev.senate.senated.plist")
            .exists()
    );
    assert!(!root.join(".config/systemd/user/senated.service").exists());
}

#[test]
fn install_sets_up_agy_in_its_global_files() {
    let dir = tempfile::tempdir().unwrap();
    let claude_dir = dir.path().join("claude");
    let gemini = dir.path().join("gemini");
    std::fs::create_dir_all(&claude_dir).unwrap();
    std::fs::create_dir_all(gemini.join("config")).unwrap();
    std::fs::write(gemini.join("config/mcp_config.json"), "").unwrap();
    let (claude_bin, _log) = fake_claude(dir.path());
    let exe = std::fs::canonicalize(BIN).unwrap();
    let install = |yes: bool| {
        let mut cmd = bridge(dir.path(), &dir.path().join("senate"));
        cmd.args([
            "setup",
            "install",
            "--no-codex",
            "--verbose",
            "--gemini-dir",
        ])
        .arg(&gemini)
        .arg("--claude-dir")
        .arg(&claude_dir)
        .arg("--claude-bin")
        .arg(&claude_bin);
        if yes {
            cmd.arg("--yes");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let text = install(false);
    assert!(text.contains("5. Antigravity CLI (agy)"), "{text}");
    assert!(
        text.contains(&format!(
            "+ senate.SessionStart: {} hook session-start --runtime agy",
            exe.display()
        )),
        "{text}"
    );
    assert!(
        text.contains("+ permissions.allow: mcp(senate/*)"),
        "{text}"
    );
    assert_eq!(
        std::fs::read_to_string(gemini.join("config/mcp_config.json")).unwrap(),
        ""
    );
    assert!(!gemini.join("config/hooks.json").exists());

    install(true);
    let read = |path: &str| -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(gemini.join(path)).unwrap()).unwrap()
    };
    assert_eq!(
        read("config/mcp_config.json")["mcpServers"]["senate"]["args"],
        json!(["mcp", "--runtime", "agy"])
    );
    assert_eq!(
        read("config/hooks.json")["senate"]["PreInvocation"][0]["command"],
        format!("{} hook user-prompt-submit --runtime agy", exe.display())
    );
    assert_eq!(
        read("antigravity-cli/settings.json")["permissions"]["allow"],
        json!(["mcp(senate/*)"])
    );
    assert!(install(false).contains("already up to date"));
}

#[test]
fn install_refuses_a_broken_settings_file() {
    let dir = tempfile::tempdir().unwrap();
    let claude_dir = dir.path().join("c");
    std::fs::create_dir_all(&claude_dir).unwrap();
    std::fs::write(claude_dir.join("settings.json"), "{ not json").unwrap();
    let (claude_bin, log) = fake_claude(dir.path());
    let out = bridge(dir.path(), &dir.path().join("senate"))
        .args(["setup", "install", "--no-codex", "--yes", "--claude-dir"])
        .arg(&claude_dir)
        .arg("--claude-bin")
        .arg(&claude_bin)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not valid JSON"));
    assert_eq!(
        std::fs::read_to_string(claude_dir.join("settings.json")).unwrap(),
        "{ not json"
    );
    assert!(!log.exists());
}

#[test]
fn mcp_binary_speaks_stdio_and_reports_a_missing_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = bridge(dir.path(), &dir.path().join("senate"))
        .arg("mcp")
        .env("CLAUDE_CODE_SESSION_ID", "test-session")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut rpc = |v: Value| -> Value {
        writeln!(stdin, "{v}").unwrap();
        stdin.flush().unwrap();
        let id = v["id"].clone();
        if id.is_null() {
            return Value::Null; // a notification
        }
        loop {
            let mut line = String::new();
            assert!(stdout.read_line(&mut line).unwrap() > 0, "mcp exited");
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == id {
                return reply["result"].clone();
            }
        }
    };
    let init = rpc(
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}}),
    );
    assert_eq!(init["serverInfo"]["name"], "senate");
    rpc(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let tools = rpc(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}));
    // Discovery works even before registration or a daemon connection.
    let tools = tools["tools"].as_array().unwrap();
    for name in ["whoami", "chair", "speaker", "spawn"] {
        assert!(tools.iter().any(|tool| tool["name"] == name));
    }
    assert!(tools.iter().any(|tool| tool["name"] == "card"));
    assert!(tools.iter().any(|tool| tool["name"] == "terminal"));
    assert!(tools.iter().any(|tool| tool["name"] == "thread"));
    assert!(tools.iter().any(|tool| tool["name"] == "launch_profiles"));
    let call = rpc(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "catch_up", "arguments": {}}}));
    assert_eq!(call["isError"], true);
    assert!(
        call["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("daemon is not running")
    );
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "{status:?}");
}

#[test]
fn status_without_a_daemon_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let out = bridge(dir.path(), &dir.path().join("senate"))
        .arg("status")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("daemon: not running"), "{text}");
    assert!(text.contains("none registered"));
}

#[test]
fn a_bare_senate_is_senate_status() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let out = bridge(dir.path(), &dir.path().join("senate"))
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(run(&[]), run(&["status"]));
    assert!(!run(&["status"]).contains("senate watch"));
}

#[test]
fn retired_command_names_are_rejected_and_tell_rewrites_to_ask_note() {
    let dir = tempfile::tempdir().unwrap();
    for retired in [
        &["watch-all"][..],
        &["sessions"],
        &["sessions", "stop"],
        &["stop", "x"],
        &["restore", "x"],
        &["aliases"],
        &["alias", "rm", "x"],
        &["pin", "reviewer"],
        &["unpin"],
        &["seat", "join", "--committee", "c", "--senator", "x"],
        &["list"],
        &["init"],
        &["install"],
        &["service", "status"],
        &["free"],
        &["receipt", "1"],
        &["secretary-team", "members"],
        &["request", "claude", "hi"],
        &["alias", "claude", "rev"],
        &["codex-smoke", "--thread", "t"],
        &["committee", "--archived"],
    ] {
        let out = bridge(dir.path(), &dir.path().join("senate"))
            .args(retired)
            .arg("--help")
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "retired/duplicate `{retired:?}` should fail, got stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    // One-release silent rewrites for deduplicated subcommands.
    for (old, canonical) in [
        (&["session", "watch"][..], &["watch"][..]),
        (&["session", "start"], &["spawn"]),
        (&["setup", "update"], &["update"]),
        (&["thread", "close"], &["inbox", "close"]),
        (&["committee", "memory", "search"], &["committee", "memory"]),
    ] {
        let old_out = bridge(dir.path(), &dir.path().join("senate"))
            .args(old)
            .arg("--help")
            .output()
            .unwrap();
        let new_out = bridge(dir.path(), &dir.path().join("senate"))
            .args(canonical)
            .arg("--help")
            .output()
            .unwrap();
        assert!(old_out.status.success(), "{old:?}: {old_out:?}");
        assert_eq!(old_out.stdout, new_out.stdout, "{old:?}");
        assert!(
            old_out.stderr.is_empty(),
            "{old:?} should rewrite silently, got stderr={}",
            String::from_utf8_lossy(&old_out.stderr)
        );
    }

    let mem_help = bridge(dir.path(), &dir.path().join("senate"))
        .args(["committee", "memory", "--help"])
        .output()
        .unwrap();
    assert!(mem_help.status.success(), "{mem_help:?}");
    assert!(
        !String::from_utf8_lossy(&mem_help.stdout).contains("\n  search "),
        "duplicate `committee memory search` subcommand should be removed"
    );

    let out = bridge(dir.path(), &dir.path().join("senate"))
        .args(["tell", "--help"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "senate: `senate tell` is now `senate ask --note`.\n"
    );
}

#[test]
fn help_groups_the_commands_and_gives_each_one_line_when_piped() {
    let dir = tempfile::tempdir().unwrap();
    let out = bridge(dir.path(), &dir.path().join("senate"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    let groups = text
        .split_once("Daily workflow:\n")
        .unwrap()
        .1
        .split_once("Options:")
        .unwrap()
        .0;
    let commands: Vec<_> = groups
        .lines()
        .filter(|line| line.starts_with("  "))
        .map(|line| line.split_whitespace().next().unwrap())
        .collect();
    assert_eq!(
        commands,
        [
            "status",
            "inbox",
            "watch",
            "secretary",
            "ask",
            "reply",
            "spawn",
            "attach",
            "join",
            "committee",
            "directory",
            "thread",
            "session",
            "senator",
            "desk",
            "batch",
            "seat",
            "app",
            "brief",
            "proposal",
            "agenda",
            "order",
            "setup",
            "machines",
            "schedule",
            "update"
        ]
    );
    for needle in [
        "Resources:\n  committee ",
        "Governance:\n  brief ",
        "Machine:\n  setup ",
        "First time on this machine:\n  senate setup",
    ] {
        assert!(text.contains(needle), "{needle:?} in:\n{text}");
    }
    assert!(
        text.lines().all(|line| line.chars().count() <= 80),
        "{text}"
    );

    // The details and the examples are a command's own help.
    let out = bridge(dir.path(), &dir.path().join("senate"))
        .args(["help", "ask"])
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("whichever agent (`*`)"), "{text}");
    assert!(text.contains("Examples:\n  senate ask claude"), "{text}");
}

#[test]
fn canonical_paths_and_compatibility_names_share_the_command_parser() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    for (old, path, hint) in [
        ("where", "committee where", false),
        ("leave", "committee leave", false),
        ("open", "app open", false),
        ("committees", "committee", true),
        ("desk-worker", "desk worker", true),
        ("profiles", "session profiles", true),
        ("cleanup", "session cleanup", true),
        ("memory", "committee memory", true),
        ("stats", "committee stats", true),
        ("take", "thread take", true),
        ("acp", "session acp", true),
        ("a2a", "senator a2a", true),
        ("scene", "app scene", true),
        ("observe", "senator observe", true),
        ("card", "senator card", true),
        ("chat", "thread chat", true),
        ("conference", "thread conference", true),
    ] {
        let help = |words: Vec<&str>| {
            bridge(home, home)
                .args(words)
                .arg("--help")
                .output()
                .unwrap()
        };
        let old_help = help(vec![old]);
        let new_help = help(path.split_whitespace().collect());
        assert!(
            old_help.status.success() && new_help.status.success(),
            "{old}: {old_help:?} {new_help:?}"
        );
        assert_eq!(old_help.stdout, new_help.stdout, "{old}");
        assert!(new_help.stderr.is_empty(), "{path}");
        let expected = if hint {
            format!("senate: `senate {old}` is now `senate {path}`.\n")
        } else {
            String::new()
        };
        assert_eq!(String::from_utf8_lossy(&old_help.stderr), expected, "{old}");
    }
    let result = bridge(home, home)
        .args(["terminal", "--help"])
        .output()
        .unwrap();
    assert!(
        result.status.success() && result.stderr.is_empty(),
        "terminal: {result:?}"
    );
    for path in [
        "committee list",
        "thread show",
        "thread send",
        "thread forward",
        "thread assign",
        "thread authorize",
        "thread close",
        "inbox close",
        "debug codex-smoke",
    ] {
        let result = bridge(home, home)
            .args(path.split_whitespace())
            .arg("--help")
            .output()
            .unwrap();
        assert!(
            result.status.success() && result.stderr.is_empty(),
            "{path}: {result:?}"
        );
    }
    std::fs::write(home.join("senate.toml"), "locale = \"zh\"\n").unwrap();
    let out = bridge(home, home)
        .args(["profiles", "--help"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "senate：`senate profiles` 已改为 `senate session profiles`。\n"
    );
    let help = bridge(home, home).arg("--help").output().unwrap();
    assert!(String::from_utf8_lossy(&help.stdout).contains("日常操作"));
}

/// Run the test daemon in its own process. A setup CLI that descends from
/// senated is an operator-guard negative case, even in a disposable home.
#[tokio::test]
#[ignore = "subprocess of the setup integration test"]
async fn setup_service_daemon_fixture() {
    use senate_bridge::daemon::{DaemonOptions, start_with_host_binary};
    let Ok(url) = std::env::var("SENATE_FIXTURE_SERVER") else {
        return;
    };
    let paths = senate_bridge::Paths::from_env().unwrap();
    let config = senate_bridge::BridgeConfig::new(&url, "tok-alice", "alice".parse().unwrap());
    let handle = start_with_host_binary(
        DaemonOptions {
            paths: paths.clone(),
            config,
            timing: common::fast_timing(),
            desktop: None,
        },
        BIN.into(),
    )
    .await
    .unwrap();
    std::fs::write(paths.home().join("ready"), "").unwrap();
    tokio::task::spawn_blocking(|| {
        let _ = std::io::stdin().read_line(&mut String::new());
    })
    .await
    .unwrap();
    handle.shutdown().await;
}

/// Doctor talks to a real fixture IPC listener. The only service manager on
/// the child's PATH logs calls under its temporary home.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirmed_setup_can_be_repeated_without_reinstalling_a_running_service() {
    use senate_bridge::service;

    let h = Harness::new().await;
    let mut process = tokio::process::Command::new(std::env::current_exe().unwrap());
    senate_bridge::testenv::isolate_async(&mut process, h.dir.path());
    let mut daemon = process
        .args(["--exact", "cli::setup_service_daemon_fixture", "--ignored"])
        .env("SENATE_HOME", h.paths.home())
        .env("SENATE_FIXTURE_SERVER", &h.server.url)
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    common::eventually("the separate daemon is ready", common::WAIT, || {
        h.paths.home().join("ready").exists().then_some(())
    })
    .await;
    std::fs::remove_file(h.paths.config()).unwrap();
    let home = h.dir.path();
    let bin = home.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let cli = bin.join("senate");
    std::fs::copy(BIN, &cli).unwrap();
    let script = |name: &str, body: &str| {
        let path = bin.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    script("senated", "exit 1");
    script("agy", "exit 1");
    script("claude", "exit 1");
    script("codex", "exit 1");
    script(
        "launchctl",
        r#"echo "$*" >> "$HOME/manager.log"
case "$1" in
    print) echo "state = running" ;;
    *) exit 1 ;;
esac"#,
    );
    script(
        "systemctl",
        r#"echo "$*" >> "$HOME/manager.log"
case "$2" in
    show) echo 'LoadState=loaded'; echo 'ActiveState=active' ;;
esac"#,
    );

    // Code-signature pinning on macOS requires a signed daemon. Use a
    // current service fixture there. Linux exercises first installation.
    if cfg!(target_os = "macos") {
        let spec = service::Spec {
            platform: service::Platform::Macos,
            user_home: home.to_owned(),
            senate_home: h.paths.home().to_owned(),
            uid: service::current_uid(),
            windows_user: None,
            path: Some(bin.display().to_string()),
            config: h.paths.config(),
        };
        let plan = service::plan_install(&spec, &bin.join("senated"));
        std::fs::create_dir_all(plan.file.parent().unwrap()).unwrap();
        std::fs::write(&plan.file, plan.contents).unwrap();
        std::fs::create_dir_all(spec.bin_dir()).unwrap();
        for copy in plan.copies {
            std::fs::hard_link(copy.from, copy.to).unwrap();
        }
    }

    let run = || {
        let mut cmd = Command::new(&cli);
        senate_bridge::testenv::isolate(&mut cmd, home);
        cmd.env("HOME", home)
            .env("SENATE_HOME", h.paths.home())
            .env("PATH", &bin)
            .env("USER", "fixture")
            .args(["setup", "--yes"])
            .output()
            .unwrap()
    };
    let first = run();
    assert!(first.status.success(), "{first:?}");
    assert!(String::from_utf8_lossy(&first.stdout).contains("Senate is ready."));
    let config = std::fs::read_to_string(h.paths.config()).unwrap();
    assert!(config.contains("person = \"fixture\""));
    assert!(!home.join(".claude").exists());
    let no_global_config = || {
        for file in [
            ".claude.json",
            ".claude/settings.json",
            ".codex/config.toml",
            ".gemini/antigravity-cli/settings.json",
            ".gemini/config/hooks.json",
            ".gemini/config/mcp_config.json",
        ] {
            assert!(!home.join(file).exists(), "{file}");
        }
    };
    no_global_config();
    let manager = home.join("manager.log");
    std::fs::write(&manager, "").unwrap();
    let second = run();
    assert!(second.status.success(), "{second:?}");
    assert_eq!(std::fs::read_to_string(h.paths.config()).unwrap(), config);
    no_global_config();
    let calls = std::fs::read_to_string(manager).unwrap();
    assert!(!calls.is_empty());
    assert!(
        calls
            .lines()
            .all(|call| call.starts_with("print ") || call.starts_with("--user show ")),
        "{calls}"
    );
    drop(daemon.stdin.take());
    assert!(daemon.wait().await.unwrap().success());
}

#[test]
fn bare_setup_only_previews_without_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("senate");
    for args in [
        vec!["setup"],
        vec!["setup", "--local", "--person", "alice", "--dry-run"],
    ] {
        let out = bridge(dir.path(), &home)
            .args(args)
            .env("PATH", dir.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("Preview complete"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}

#[test]
fn the_default_output_is_brief_and_verbose_says_everything() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("senate");
    let run = |args: &[&str]| {
        let out = brief(dir.path(), &home)
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };

    let status = run(&["status"]);
    assert!(
        status.contains("Daemon     offline · start with senated --machine"),
        "{status}"
    );
    assert!(status.contains("No live sessions"), "{status}");
    assert!(status.contains("--verbose adds"), "{status}");
    assert!(
        !status.contains("Socket") && !status.contains("queue:"),
        "{status}"
    );
    // The flag goes before or after the command, and has a short form.
    for args in [["status", "--verbose"], ["-v", "status"]] {
        let full = run(&args);
        assert!(full.contains("daemon: not running"), "{full}");
        assert!(full.contains("queue: 0 pending"), "{full}");
    }

    let here = run(&["where"]);
    assert!(here.starts_with("Committee         unbound\n"), "{here}");
    assert!(
        here.contains("Sessions join as  claude-<session-id> · codex-<session-id>"),
        "{here}"
    );
    assert!(here.contains("senate join <committee>"), "{here}");
    assert!(!here.contains("directory "), "{here}");
    assert!(run(&["where", "-v"]).starts_with("directory "));

    // The variable takes any spelling of yes or no, and never fails to parse.
    for (value, verbose) in [("true", true), ("yes", true), ("0", false), ("", false)] {
        let out = brief(dir.path(), &home)
            .current_dir(dir.path())
            .env("SENATE_VERBOSE", value)
            .arg("where")
            .output()
            .unwrap();
        assert!(out.status.success(), "{value:?}: {out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert_eq!(text.starts_with("directory "), verbose, "{value:?}: {text}");
    }

    assert_eq!(run(&["setup", "clean"]), "Nothing has expired.\n");
    let free = run(&["setup", "clean", "--verbose"]);
    assert!(free.contains("Session records would free 0"), "{free}");
}

#[test]
fn a_command_that_needs_the_daemon_says_how_to_start_it() {
    let dir = tempfile::tempdir().unwrap();
    let out = bridge(dir.path(), &dir.path().join("senate"))
        .args(["thread", "1", "--committee", "refund-v2"])
        .output()
        .unwrap();
    // 4: the daemon cannot be reached, so a script can tell.
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    let text = String::from_utf8(out.stderr).unwrap();
    for needle in [
        "senate: the Senate daemon is not running",
        "senated --machine",
        "senate setup service install --yes",
        "senate status",
    ] {
        assert!(text.contains(needle), "{needle:?} in:\n{text}");
    }
    // The cause is said once.
    assert_eq!(text.matches("No such file").count(), 0, "{text}");
}

#[test]
fn spawn_defaults_to_the_directory_committee_and_says_so_when_there_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let out = bridge(dir.path(), &dir.path().join("senate"))
        .current_dir(dir.path())
        .args(["spawn", "claude"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = String::from_utf8(out.stderr).unwrap();
    assert!(
        text.contains("--committee") && text.contains("senate join"),
        "{text}"
    );
}

#[test]
fn init_local_writes_one_profile_and_never_overwrites_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("senate");
    let out = bridge(dir.path(), &home)
        .args([
            "setup", "init", "--local", "--person", "alice", "--locale", "zh",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let written = home.join("senate.toml");
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        written.display().to_string()
    );
    let text = std::fs::read_to_string(&written).unwrap();
    assert!(text.contains("person = \"alice\""));
    // The person presides; an agent is a secretary, commented out.
    assert!(text.contains("speaker = \"senator::alice\""));
    assert!(text.contains("# secretaries = [\"claude\"]"));
    assert!(text.contains("listen = \"127.0.0.1:7979\""));
    assert!(text.contains("locale = \"zh\""));
    // Only that file and the commented secretary.toml, under the Senate
    // home; HOME is untouched.
    assert_eq!(std::fs::read_dir(&home).unwrap().count(), 2);
    assert!(home.join("secretary.toml").exists());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

    let again = bridge(dir.path(), &home)
        .args(["setup", "init", "--local", "--person", "bob"])
        .output()
        .unwrap();
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("already exists"));
    assert_eq!(std::fs::read_to_string(&written).unwrap(), text);

    let no_flag = bridge(dir.path(), &dir.path().join("other"))
        .args(["setup", "init", "--person", "alice"])
        .output()
        .unwrap();
    assert!(!no_flag.status.success());
    assert!(!dir.path().join("other").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_defaults_to_the_directory_committee_and_global_includes_both_queues() {
    use senate_bridge::hook::HookKind;
    use senate_core::{CommitteeId, Kind, NewEvent, Seq};

    let mut h = Harness::new().await;
    h.start().await;
    let first = h.workdir("first", Some("refund-v2"));
    let second = h.workdir("second", Some("other"));
    let nested = first.join("src");
    std::fs::create_dir(&nested).unwrap();
    h.hook(HookKind::SessionStart, "first-session", &first, None)
        .await;
    h.hook(HookKind::SessionStart, "second-session", &second, None)
        .await;
    for (committee, seq) in [("refund-v2", 50), ("other", 51), ("other", 52)] {
        let event = NewEvent::new(
            CommitteeId::new(committee).unwrap(),
            Kind::Note,
            person("pm"),
            "waiting",
        )
        .to(senator("away"))
        .into_event(Seq(seq), chrono::Utc::now());
        h.store().enqueue(&path("away"), &event).unwrap();
    }
    let check = |dir: &Path, args: &[&str]| {
        let out = bridge(h.dir.path(), h.paths.home())
            .current_dir(dir)
            .arg("status")
            .arg("--full-ids")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    for dir in [&first, &nested] {
        let local = check(dir, &[]);
        assert!(local.contains("Committee refund-v2") && local.contains("first-session"));
        assert!(!local.contains("second-session"));
        assert!(local.contains("queue: 1 pending"), "{local}");
    }
    let global = check(&nested, &["--global"]);
    assert!(global.contains("first-session") && global.contains("second-session"));
    assert!(global.contains("queue: 3 pending"), "{global}");
    let named = check(&first, &["--committee", "other"]);
    assert!(named.contains("second-session") && !named.contains("first-session"));
    assert!(named.contains("queue: 2 pending"));
    assert!(check(h.dir.path(), &[]).contains("second-session"));
    h.stop().await;
}

/// `secretary desk` says it is the Speaker's secretaries, not the team, and
/// `set` takes the workers in order.
#[test]
fn the_desk_is_told_apart_from_the_secretary_team() {
    let dir = tempfile::tempdir().unwrap();
    let help = |args: &[&str]| {
        let out = bridge(dir.path(), &dir.path().join("senate"))
            .args(args)
            .arg("--help")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let prompt = help(&["secretary"]);
    assert!(prompt.contains("[PROMPT]"), "{prompt}");
    assert!(prompt.contains("senate desk secretary"), "{prompt}");
    let group = help(&["desk", "secretary"]);
    assert!(group.contains("desk "), "{group}");
    assert!(group.contains("secretary team"), "{group}");
    let desk = help(&["secretary", "desk"]);
    assert!(
        desk.contains("desk workers: its secretaries, in order"),
        "{desk}"
    );
    assert!(desk.contains("not the secretary"), "{desk}");
    assert!(
        desk.contains("senate desk secretary desk set claude-1 codex"),
        "{desk}"
    );
    let set = help(&["secretary", "desk", "set"]);
    assert!(set.contains("[SENATORS]..."), "{set}");
    // The desk is the Speaker's: no --for.
    let out = bridge(dir.path(), &dir.path().join("senate"))
        .args(["secretary", "--for", "alice", "desk"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--for does not apply"),
        "{out:?}"
    );
}

/// Outside any bound worktree, a message to an alias found on exactly one
/// committee goes there and says so; an alias on two committees, or none,
/// is refused with the committees to choose from.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn outside_a_worktree_the_one_committee_with_the_alias_is_used_and_named() {
    use senate_core::CommitteeId;

    let mut h = Harness::with_committees(&["refund-v2", "other"]).await;
    {
        let mut inner = h.server.state.inner.lock().unwrap();
        let primary = path("claude-1");
        let _ = inner
            .roster
            .seat(primary.clone(), &senate_core::Name::new("alice").unwrap());
        inner
            .aliases
            .set(
                &CommitteeId::new("refund-v2").unwrap(),
                path("rev"),
                primary.clone(),
            )
            .unwrap();
        for committee in ["refund-v2", "other"] {
            inner
                .aliases
                .set(
                    &CommitteeId::new(committee).unwrap(),
                    path("lead"),
                    path("codex-2"),
                )
                .unwrap();
        }
    }
    h.start().await;
    let unbound = h.dir.path().join("nowhere");
    std::fs::create_dir(&unbound).unwrap();
    let ask = |to: &str| {
        brief(h.dir.path(), h.paths.home())
            .current_dir(&unbound)
            .args(["ask", "--note", to, "hello"])
            .output()
            .unwrap()
    };
    // Said before it is sent, and sent there. (This stand-in server does
    // not resolve aliases on delivery; the real one does.)
    let out = ask("rev");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with("on committee refund-v2 (where rev is an alias)\n"),
        "{stderr}"
    );
    assert!(stderr.contains("::refund-v2"), "{stderr}");
    let two = ask("lead");
    assert!(!two.status.success());
    let stderr = String::from_utf8_lossy(&two.stderr);
    assert!(
        stderr.contains("lead is an alias on more than one committee: other, refund-v2"),
        "{stderr}"
    );
    let none = ask("nobody");
    assert!(!none.status.success());
    let stderr = String::from_utf8_lossy(&none.stderr);
    assert!(
        stderr.contains("--committee") && stderr.contains("Committees:"),
        "{stderr}"
    );
    h.stop().await;
}

#[test]
fn doctor_rejects_an_invalid_schedule_and_cli_has_no_registration_command() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let paths = senate_bridge::Paths::new(dir.path().join("senate"));
    paths.ensure_home().unwrap();
    std::fs::write(
        paths.config(),
        r#"
person = "alice"
locale = "zh"
[local]
[[schedules]]
name = "broken"
committee = "reports"
prompt = "review"
cron = "* 79 * * *"
"#,
    )
    .unwrap();
    let output = bridge(dir.path(), paths.home())
        .args(["setup", "doctor", "--json"])
        .env("PATH", dir.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(
        report.contains("broken") && report.contains("无效的 cron"),
        "{report}"
    );
    let output = bridge(dir.path(), paths.home())
        .args(["schedule", "register", "example"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        serde_json::from_value::<senate_bridge::ipc::Request>(
            json!({"op":"schedule","command":{"action":"register"}})
        )
        .is_err()
    );
}

#[test]
fn setup_doctor_identifies_an_invalid_managed_command() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let paths = senate_bridge::Paths::new(dir.path().join("senate"));
    paths.ensure_home().unwrap();
    std::fs::write(paths.config(), "person='alice'\nlocale='en'\n[local]\n[[acp_senators]]\nname='helper'\ncommittee='ops'\ncommand=' '\n").unwrap();
    let output = bridge(dir.path(), paths.home())
        .args(["setup", "doctor", "--json"])
        .env("PATH", dir.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["id"] == "config"
                && check.to_string().contains("acp_senators helper: command"))
    );
}
