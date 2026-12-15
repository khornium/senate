//! Cross-process regression matrix for independent daemon homes and optional installs.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "support/common.rs"]
mod common;

use anyhow::{Result, ensure};
use common::{Harness, WAIT, committee, fast_timing};
use senate_machine::{
    Paths,
    daemon::{DaemonOptions, start_with_host_binary},
    hook::HookKind,
    install::{self, Choice, InstallOptions, scoped},
    ipc::{self, HostedRuntime, Request, SpawnReply, StopReply},
    testenv,
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};

const BIN: &str = env!("CARGO_BIN_EXE_senate");

fn command(root: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.env_clear();
    testenv::isolate_async(&mut cmd, root);
    cmd.current_dir(root)
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("PATH", "/usr/bin:/bin")
        .env("SENATE_HOME", root.join("wrong"))
        .arg("--home")
        .arg(home)
        .kill_on_drop(true);
    cmd
}

fn script(path: &Path, body: &str) -> Result<()> {
    fs::write(path, format!("#!/bin/sh\n{body}\n"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn read(path: impl AsRef<Path>) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

async fn hook(
    root: &Path,
    target: &Path,
    owner: &Path,
    event: &str,
    companion: bool,
) -> Result<String> {
    let mut cmd = command(root, target);
    cmd.env("SENATE_HOSTED_HOME", owner)
        .args(["hook", event, "--runtime", "claude"]);
    if companion {
        cmd.env("SENATE_COMPANION", "1");
    }
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let body = json!({"session_id":"shared-id","cwd":root,"source":"startup","hook_event_name":"SessionStart"});
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.to_string().as_bytes())
        .await?;
    let out = timeout(WAIT, child.wait_with_output()).await??;
    ensure!(out.status.success());
    Ok(String::from_utf8(out.stdout)?)
}

#[tokio::test]
async fn global_and_companion_hooks_never_connect_to_a_second_home() -> Result<()> {
    let dir = tempfile::tempdir_in("/tmp")?;
    let root = dir.path();
    let a = root.join("a");
    let b = root.join("b");
    fs::create_dir(&a)?;
    fs::create_dir(&b)?;
    symlink(&a, root.join("alias"))?;
    let foreign = tokio::net::UnixListener::bind(b.join("bridge.sock"))?;
    for event in [
        "session-start",
        "stop",
        "user-prompt-submit",
        "session-end",
        "hosted-approval",
    ] {
        assert!(hook(root, &b, &a, event, false).await?.is_empty());
        assert!(hook(root, &b, &b, event, true).await?.is_empty());
    }
    assert!(
        timeout(std::time::Duration::from_millis(100), foreign.accept())
            .await
            .is_err()
    );
    let listener = tokio::net::UnixListener::bind(a.join("bridge.sock"))?;
    let receive = tokio::spawn(async move {
        for event in ["session_hook", "waiting"] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut socket)
                .read_line(&mut line)
                .await
                .unwrap();
            let input: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(input["op"], event);
            let reply = json!({"ok":true,"result":{"waiting":0,"unanswered":[7]}});
            socket
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
    });
    hook(
        root,
        Path::new("a"),
        &root.join("alias"),
        "session-start",
        false,
    )
    .await?;
    let stopped = hook(root, &a, &a, "stop", false).await?;
    assert_eq!(
        serde_json::from_str::<Value>(&stopped)?["decision"],
        "block"
    );
    timeout(WAIT, receive).await??;
    Ok(())
}

async fn mcp(root: &Path, home: &Path, session: &str, runtime: &str, meta: Value) -> Result<Value> {
    let mut child = command(root, home)
        .args(["mcp", "--runtime", runtime])
        .env("CLAUDE_CODE_SESSION_ID", session)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut writer = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap()).lines();
    for req in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"claude","version":"1"},"capabilities":{}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"catch_up","arguments":{},"_meta":meta}}),
    ] {
        writer.write_all(format!("{req}\n").as_bytes()).await?;
        if let Some(id) = req.get("id") {
            let reply: Value =
                serde_json::from_str(&timeout(WAIT, reader.next_line()).await??.unwrap())?;
            assert_eq!(reply["id"], *id);
            if id == 2 {
                return Ok(reply["result"].clone());
            }
        }
    }
    unreachable!()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_repo_name_and_id_isolate_delivery_mcp_and_restart() -> Result<()> {
    let mut a = Harness::new().await;
    let mut b = Harness::new().await;
    let repo = a.workdir("repo", Some("refund-v2"));
    ensure!(
        Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(&repo)
            .status()
            .await?
            .success()
    );
    a.start().await;
    b.start().await;
    let ia = a.inbox("same");
    let ib = b.inbox("same");
    for (h, inbox) in [(&a, &ia), (&b, &ib)] {
        h.hook(HookKind::SessionStart, "shared-id", &repo, Some(inbox))
            .await;
        h.wait_stream("refund-v2").await;
    }
    for (h, word) in [(&a, "alpha"), (&b, "bravo")] {
        h.server.append(common::relayed_question(word));
    }
    for (inbox, want, other) in [(&ia, "alpha", "bravo"), (&ib, "bravo", "alpha")] {
        let messages = inbox.wait_messages(1).await.join(" ");
        assert!(
            messages.contains(want) && !messages.contains(other),
            "{messages}"
        );
    }
    let home_a = a.paths.home().to_owned();
    let home_b = b.paths.home().to_owned();
    async fn who(h: &Harness) -> Result<Value> {
        mcp(
            h.dir.path(),
            h.paths.home(),
            "shared-id",
            "claude",
            json!({}),
        )
        .await
    }
    for (h, needle) in [(&a, "alpha"), (&b, "bravo")] {
        let result = who(h).await?;
        assert!(result.to_string().contains(needle), "{result}");
    }
    for (id, runtime, meta) in [
        ("unknown", "claude", json!({})),
        ("shared-id", "claude", json!({"threadId":"shared-id"})),
        (
            "shared-id",
            "codex",
            json!({"threadId":"shared-id","x-codex-turn-metadata":{"thread_id":"different"}}),
        ),
        ("shared-id", "codex", json!({})),
    ] {
        let result = mcp(a.dir.path(), &home_a, id, runtime, meta).await?;
        assert_eq!(result["isError"], true, "{result}");
    }
    let before = fs::read(b.paths.config())?;
    a.stop().await;
    fs::remove_file(a.paths.config())?;
    assert_eq!(fs::read(b.paths.config())?, before);
    assert_eq!(who(&b).await?["isError"], false);
    a.start().await;
    assert!(a.store().session("shared-id")?.is_some());
    assert_ne!(home_a, home_b);
    b.server.append(common::relayed_question("still here"));
    assert!(ib.wait_messages(2).await.join(" ").contains("still here"));
    assert_eq!(ia.messages().len(), 1);
    a.stop().await;
    b.stop().await;
    Ok(())
}

fn options(root: &Path) -> Result<InstallOptions> {
    fs::create_dir_all(root.join("profile"))?;
    InstallOptions::resolve(
        BIN.into(),
        Some(root.join("profile")),
        Some(root.join("claude")),
        Choice::Yes,
        Some(root.join("codex")),
        Choice::Yes,
        Some(root.join("agy")),
    )
}

fn overlay(opts: &InstallOptions, home: &Path) -> Result<(Value, Value)> {
    let dir = tempfile::tempdir()?;
    let _launch = scoped::claude_session_for_home(
        scoped::Launch::new("claude"),
        "00000000-0000-4000-8000-000000000001",
        false,
        dir.path(),
        opts,
        home,
    )?;
    let mcp = dir.path().join("claude-mcp.json");
    Ok((
        read(dir.path().join("approval-hooks.json"))?,
        if mcp.exists() {
            read(mcp)?
        } else {
            Value::Null
        },
    ))
}

#[test]
fn claude_legacy_alias_dead_moved_and_manual_edits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let a = dir.path().join("a 空 格's");
    let b = dir.path().join("b");
    let opts = options(&a)?;
    let alias = a.join("senate");
    symlink(BIN, &alias)?;
    let mut settings = json!({});
    install::merge_settings(&mut settings, alias.to_str().unwrap()).unwrap();
    let write = |settings: &Value| fs::write(opts.settings_path(), settings.to_string());
    write(&settings)?;
    assert_eq!(overlay(&opts, &a)?.0["hooks"].as_object().unwrap().len(), 4);
    let mut stale = settings.clone();
    stale["hooks"]["Stop"][0]["hooks"][0]["command"] = json!("/missing/senate hook stop");
    write(&stale)?;
    assert!(overlay(&opts, &a)?.0["hooks"]["Stop"].is_array());
    let other = b.join("senate");
    fs::create_dir_all(&b)?;
    script(&other, "exit 0")?;
    let cmd = install::runtime_hook_command(other.to_str().unwrap(), "stop", "claude");
    for change in [
        json!({"command":cmd}),
        json!({"timeout":1}),
        json!({"async":true}),
        json!({"once":true}),
        json!({"if":"x"}),
        json!({"command":format!("{BIN} hook session-start --runtime claude")}),
        json!({"command":format!("{BIN} --home {} hook stop --runtime claude",b.display())}),
    ] {
        let mut edited = settings.clone();
        edited["hooks"]["Stop"][0]["hooks"][0]
            .as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        write(&edited)?;
        assert!(overlay(&opts, &a).is_err(), "{change}");
        assert_eq!(read(opts.settings_path())?, edited);
    }
    for matcher in ["startup", "*"] {
        settings["hooks"]["Stop"][0]["matcher"] = json!(matcher);
        write(&settings)?;
        assert_eq!(overlay(&opts, &a).is_ok(), matcher == "*");
    }
    let duplicate = settings["hooks"]["Stop"][0].clone();
    settings["hooks"]["Stop"]
        .as_array_mut()
        .unwrap()
        .push(duplicate);
    write(&settings)?;
    assert!(overlay(&opts, &a).is_err());
    settings["disableAllHooks"] = json!(true);
    write(&settings)?;
    assert!(overlay(&opts, &a)?.0["hooks"].get("Stop").is_none());
    assert_eq!(read(opts.settings_path())?, settings);
    Ok(())
}

#[test]
fn claude_live_managed_upgrade() -> Result<()> {
    // Re-exec to give dirs::home_dir a real, isolated legacy install.
    if std::env::var_os("SENATE_TEST_MANAGED_UPGRADE").is_none() {
        let dir = tempfile::tempdir()?;
        let old = dir.path().join(".local/bin/senate");
        fs::create_dir_all(old.parent().unwrap())?;
        script(&old, "exit 42")?;
        let mut cmd = std::process::Command::new(std::env::current_exe()?);
        let result = testenv::isolate(&mut cmd, dir.path())
            .env("HOME", dir.path())
            .env("SENATE_TEST_MANAGED_UPGRADE", dir.path())
            .args(["--exact", "claude_live_managed_upgrade"])
            .status()?;
        ensure!(result.success());
        return Ok(());
    }
    let root = PathBuf::from(std::env::var_os("SENATE_TEST_MANAGED_UPGRADE").unwrap());
    let opts = options(&root)?;
    let old = root.join(".local/bin/senate");
    ensure!(old.is_file());
    let entry = json!({"mcpServers":{"senate":{"command":old,"args":["mcp"]}}});
    fs::write(&opts.user_config, entry.to_string())?;
    let (_, server) = overlay(&opts, &root.join(".senate"))?;
    assert_eq!(server["mcpServers"]["senate"]["command"], BIN);
    assert_eq!(read(&opts.user_config)?, entry);
    assert_eq!(
        install::uninstall::statuses(&opts)[0].state,
        Ok(install::uninstall::HarnessState::Outdated)
    );
    assert!(matches!(
        install::plan(&opts)?.claude.mcp,
        install::McpPlan::Replace { .. }
    ));
    Ok(())
}

#[test]
fn claude_same_name_mcp_and_profile_overrides() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (a, b) = (dir.path().join("a"), dir.path().join("b"));
    let opts = options(&a)?;
    fs::write(
        opts.settings_path(),
        json!({"env":{"SENATE_HOME":b}}).to_string(),
    )?;
    for entry in [
        json!({"command":"foreign","args":["mcp"]}),
        json!({"command":BIN,"url":"http://example.invalid"}),
        json!({"command":BIN,"type":"sse"}),
        json!({"command":BIN,"args":["mcp"],"disabled":true}),
        json!({"command":BIN,"args":["mcp"],"enabled":false}),
    ] {
        fs::write(
            &opts.user_config,
            json!({"mcpServers":{"senate":entry}}).to_string(),
        )?;
        assert!(overlay(&opts, &a).is_err());
        if entry["command"] != "foreign" {
            continue;
        }
        assert!(install::plan(&opts).is_err());
        assert!(install::uninstall::plan(&opts, true)?.is_noop());
    }
    for target in [&a, &b] {
        let user = json!({"mcpServers":{"senate":{"command":BIN,"args":["--home",target,"mcp"]}}});
        fs::write(&opts.user_config, user.to_string())?;
        let (settings, mcp) = overlay(&opts, &a)?;
        assert_eq!(
            settings["env"],
            json!({"SENATE_HOME":a,"SENATE_HOSTED_HOME":a})
        );
        assert_eq!(mcp.is_null(), target == &a);
        if target == &b {
            assert_eq!(
                mcp["mcpServers"]["senate"]["args"],
                json!(["--home", a, "mcp"])
            );
            assert_eq!(mcp["mcpServers"]["senate"]["env"]["SENATE_HOME"], json!(a));
        }
        assert_eq!(read(&opts.user_config)?, user);
    }
    Ok(())
}

#[test]
fn codex_exact_home_hash_disable_and_conflicts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let a = dir.path().join("a b's");
    let path = dir.path().join("config.toml");
    let build = || scoped::codex_config_for_home(Path::new(BIN), &path, Some(&a));
    let (config, expected) = build()?;
    let flags: Value = toml::from_str(&config.overrides().collect::<Vec<_>>().join("\n"))?;
    let server = &flags["mcp_servers"]["senate"];
    assert_eq!(
        server["args"],
        json!(["--home", a, "mcp", "--runtime", "codex"])
    );
    assert_eq!(server["env"]["SENATE_HOME"], json!(a));
    let stop = &flags["hooks"]["Stop"];
    let cmd = stop[0]["hooks"][0]["command"].as_str().unwrap();
    let hash = scoped::command_hash("stop", cmd, 10);
    assert!(
        expected
            .iter()
            .any(|h| h.event == "Stop" && h.expected_hash == hash)
    );
    let key = format!("{}:stop:0:0", path.display());
    let mut user =
        json!({"hooks":{"Stop":stop,"state":{(&key):{"trusted_hash":hash,"enabled":false}}}});
    let write = |user: &Value| fs::write(&path, toml::to_string(user).unwrap());
    write(&user)?;
    let (overrides, expected) = build()?;
    assert!(!overrides.overrides().any(|s| s.contains("hook stop")));
    assert!(expected.iter().any(|h| h.key.as_ref() == Some(&key)));
    user["hooks"]["state"][&key]["enabled"] = true.into();
    write(&user)?;
    assert!(build()?.1.iter().any(|h| h.key.as_ref() == Some(&key)));
    user["hooks"]["Stop"][0]["matcher"] = json!("ignored");
    write(&user)?;
    assert!(build().is_err());
    user["hooks"]["Stop"][0]["hooks"][0]["command"] = json!("other");
    write(&user)?;
    assert!(build()?.0.overrides().any(|s| s.contains("hook stop")));
    Ok(())
}

#[tokio::test]
async fn setup_profiles_idempotence_surgical_removal_and_downgrade() -> Result<()> {
    use senate_machine::update::{
        UpdateStateRecord,
        engine::{TargetRefusal, Trigger},
    };
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let opts = options(root)?;
    let other = options(&root.join("other"))?;
    let home = root.join("home");
    fs::create_dir(&home)?;
    let codex = root.join("codex-spy");
    script(
        &codex,
        &format!("touch '{}/daemon-touched'", root.display()),
    )?;
    fs::write(
        home.join("senate.toml"),
        format!("person = 'alice'\n[codex]\nbin = {codex:?}\nhosted_app_server = 'dedicated'\n"),
    )?;
    script(
        &opts.claude_bin,
        &format!(
            r#"case "$2" in
add) echo '{{"mcpServers":{{"senate":{{"command":"{BIN}","args":["mcp"]}}}}}}' > "$CLAUDE_CONFIG_DIR/.claude.json";;
remove) echo '{{}}' > "$CLAUDE_CONFIG_DIR/.claude.json";;
*) exit 1;;
esac"#
        ),
    )?;
    for _ in 0..2 {
        let out = command(root, &home)
            .args(["setup", "--dry-run"])
            .output()
            .await?;
        ensure!(out.status.success(), "{out:?}");
    }
    let preview = command(root, &home)
        .args(["setup", "install", "--claude-dir"])
        .arg(&opts.claude_dir)
        .arg("--claude-bin")
        .arg(&opts.claude_bin)
        .arg("--codex-home")
        .arg(root.join("codex"))
        .arg("--gemini-dir")
        .arg(root.join("agy"))
        .output()
        .await?;
    ensure!(preview.status.success(), "{preview:?}");
    assert!(!opts.settings_path().exists());
    for _ in 0..2 {
        // Apply only to the explicit disposable profiles. CLI --yes is
        // restricted to a human operator, including in agent-run tests.
        install::plan(&opts)?
            .setup(&opts, &home.join("senate.toml"), true, false, |_| {})
            .await?;
        assert!(install::plan(&opts)?.is_noop());
    }
    assert!(!other.settings_path().exists());
    assert!(!root.join("daemon-touched").exists());
    let mut settings = read(opts.settings_path())?;
    let mine = json!({"type":"command","command":"echo mine","timeout":33,"async":true});
    settings["hooks"]["Stop"][0]["hooks"]
        .as_array_mut()
        .unwrap()
        .push(mine.clone());
    fs::write(opts.settings_path(), settings.to_string())?;
    for _ in 0..2 {
        install::uninstall::apply(&install::uninstall::plan(&opts, true)?, &opts)?;
        assert_eq!(
            read(opts.settings_path())?["hooks"]["Stop"][0]["hooks"],
            json!([mine])
        );
    }
    assert!(overlay(&opts, &home)?.1["mcpServers"]["senate"].is_object());
    let state = UpdateStateRecord::default();
    assert!(matches!(
        state.check_target(&"1.0.0".parse()?, &"2.0.0".parse()?, Trigger::Manual),
        Err(TargetRefusal::NotNewer { .. })
    ));
    Ok(())
}

async fn start(h: &mut Harness) -> Result<()> {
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
        .await?,
    );
    Ok(())
}

async fn call<T: serde::de::DeserializeOwned>(h: &Harness, request: Request) -> Result<T> {
    Ok(ipc::request(&h.socket(), &request, WAIT, WAIT).await?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uninstall_spawn_survival_and_restore_preserve_home() -> Result<()> {
    let mut h = Harness::new().await;
    h.dir = tempfile::tempdir_in("/tmp")?;
    h.paths = Paths::new(h.dir.path().join("a"));
    h.paths.ensure_home()?;
    let repo = h.workdir("repo", Some("refund-v2"));
    let fake = h.dir.path().join("fake");
    script(
        &fake,
        &format!(
            "{}\nwhile read -r line; do :; done",
            common::RECORD_HOSTED_ARGV
        ),
    )?;
    fs::write(
        h.paths.config(),
        format!("[companion]\nclaude_bin={fake:?}\n"),
    )?;
    let profile = h.paths.home().join("fixture-claude-profile");
    let opts = InstallOptions::resolve(
        BIN.into(),
        Some(profile.clone()),
        Some(fake),
        Choice::No,
        None,
        Choice::No,
        None,
    )?;
    fs::create_dir_all(&profile)?;
    let mut settings = json!({});
    install::merge_settings(&mut settings, BIN).unwrap();
    fs::write(opts.settings_path(), settings.to_string())?;
    install::uninstall::apply(&install::uninstall::plan(&opts, true)?, &opts)?;
    start(&mut h).await?;
    let launched: SpawnReply = call(
        &h,
        Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Claude),
            profile: None,
            committee: committee(),
            alias: None,
            duty: None,
            cwd: repo.clone().into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
            machine: None,
        },
    )
    .await?;
    let attach = Request::Attach {
        senator: launched.senator.clone().into(),
    };
    let socket: PathBuf = call(&h, attach.clone()).await?;
    let owner = h.paths.home().canonicalize()?;
    let check = |file: &Path| -> Result<()> {
        assert_eq!(
            read(file.with_file_name("claude-mcp.json"))?["mcpServers"]["senate"]["args"],
            json!(["--home", owner, "mcp"])
        );
        Ok(())
    };
    check(&socket)?;
    h.stop().await;
    assert!(socket.exists());
    start(&mut h).await?;
    assert_eq!(call::<PathBuf>(&h, attach.clone()).await?, socket);
    let transcript = repo.join("transcript.jsonl");
    fs::write(&transcript, "{}\n")?;
    let report = serde_json::from_value(json!({
        "event":"user_prompt_submit", "runtime":"claude",
        "session_id":launched.session_id, "cwd":repo, "transcript_path":transcript
    }))?;
    let _: ipc::HookReply = call(&h, Request::SessionHook(report)).await?;
    let _: StopReply = call(
        &h,
        Request::Stop {
            session: Default::default(),
            senator: launched.senator.clone().into(),
            force: true,
            cleanup_worktree: false,
        },
    )
    .await?;
    let restored: SpawnReply = call(
        &h,
        Request::Restore {
            session: Default::default(),
            senator: launched.senator.clone().into(),
            model: Default::default(),
        },
    )
    .await?;
    assert_eq!(restored.session_id, launched.session_id);
    let socket: PathBuf = call(&h, attach).await?;
    check(&socket)?;
    let args = common::hosted_fixture_argv(&socket, &repo, WAIT).await;
    assert_eq!(args[0], format!("--resume={}", launched.session_id));
    h.stop().await;
    Ok(())
}

#[test]
fn install_and_uninstall_preserve_foreign_and_other_instance_registrations() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let opts = options(root)?;
    let other = root.join("other instance");
    let foreign = root.join("senate");
    script(&foreign, "exit 1")?;
    let codex = opts.codex_config.as_ref().unwrap();
    let agy = opts.gemini_dir.as_ref().unwrap().join("config");
    fs::create_dir_all(codex.parent().unwrap())?;
    fs::create_dir_all(&agy)?;
    for (entry, hook) in [
        (
            json!({"command":foreign,"args":["mcp"]}),
            install::command_word(foreign.to_str().unwrap()),
        ),
        (
            json!({"command":BIN,"args":["--home",other,"mcp"]}),
            format!(
                "{BIN} --home {}",
                install::command_word(other.to_str().unwrap())
            ),
        ),
        (
            json!({"command":BIN,"args":[format!("--home={}",other.display()),"mcp"]}),
            format!(
                "{BIN} --home={}",
                install::command_word(other.to_str().unwrap())
            ),
        ),
        (
            json!({"command":BIN,"args":["mcp"],"env":{"SENATE_HOME":other}}),
            format!(
                "{BIN} --home {}",
                install::command_word(other.to_str().unwrap())
            ),
        ),
    ] {
        let mcp = json!({"mcpServers":{"senate":entry}}).to_string();
        let handler = |runtime: &str| json!({"type":"command","command":format!("{hook} hook stop --runtime {runtime}")});
        let groups = |runtime: &str| json!({"Stop":[{"hooks":[handler(runtime)]}]});
        let files = [
            (opts.user_config.clone(), mcp.clone()),
            (
                opts.settings_path(),
                json!({"hooks":groups("claude")}).to_string(),
            ),
            (
                codex.clone(),
                toml::to_string(&json!({"mcp_servers":{"senate":entry},"hooks":groups("codex")}))?,
            ),
            (agy.join("mcp_config.json"), mcp),
            (
                agy.join("hooks.json"),
                json!({"senate":{"Stop":[handler("agy")]}}).to_string(),
            ),
        ];
        for (path, content) in &files {
            fs::write(path, content)?;
        }
        assert!(install::plan(&opts).is_err());
        assert!(install::codex::plan(codex, BIN).is_err());
        assert!(install::agy::plan(opts.gemini_dir.as_ref().unwrap(), BIN).is_err());
        let removal = install::uninstall::plan(&opts, true)?;
        assert!(removal.is_noop(), "{removal:?}");
        install::uninstall::apply(&removal, &opts)?;
        for (path, content) in files {
            assert_eq!(fs::read_to_string(path)?, content);
        }
    }
    Ok(())
}
