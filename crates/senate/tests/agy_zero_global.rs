//! Native agy PTY → real Senate hooks and MCP → fixture daemon and server.
//! Only agy 1.5.30 is exercised. No login or external provider required.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "support/common.rs"]
mod common;

use anyhow::{Result, ensure};
use axum::{Json, Router, routing::post};
use common::{Harness, committee, eventually, path};
use senate_bridge::{
    Paths,
    daemon::{DaemonOptions, start_with_host_binary},
    ipc::{self, HostedModel, HostedRuntime, Request, SpawnReply},
};
use senate_core::{Address, Kind, NewEvent};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const BIN: &str = env!("CARGO_BIN_EXE_senate");
const WAIT: Duration = Duration::from_secs(25);
const TASK: &str = "spawn-request-28c7";
const QUEUED: &str = "chair-request-ec93";
type Log = Arc<Mutex<Vec<Value>>>;

// The gateway knows a thread number only. It never sees the random body
// until agy executes the actual Senate thread tool.
async fn gateway(seq: u64) -> Result<(String, Log)> {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", socket.local_addr()?);
    let log = Log::default();
    let calls = log.clone();
    let app = Router::new().fallback(post(move |Json(body): Json<Value>| {
        let calls = calls.clone();
        async move {
            let mut log = calls.lock().unwrap();
            let part = if log.is_empty() {
                json!({"functionCall":{
                    "name":"call_mcp_tool",
                    "args":{"ServerName":"senate","ToolName":"thread","Arguments":{"seq":seq,"only":true}}
                }})
            } else {
                json!({"text":"Done."})
            };
            log.push(body);
            let data = json!({
                "candidates":[{"content":{"role":"model","parts":[part]},"finishReason":"STOP"}],
                "usageMetadata":{"promptTokenCount":101,"candidatesTokenCount":14,"totalTokenCount":115}
            });
            ([("Content-Type","text/event-stream")], format!("data: {data}\n\n"))
        }
    }));
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    Ok((url, log))
}

async fn start(h: &mut Harness) -> Result<()> {
    h.daemon = Some(
        start_with_host_binary(
            DaemonOptions {
                paths: h.paths.clone(),
                config: h.config.clone(),
                timing: common::fast_timing(),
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

async fn exercise(cwd: &Path, delivery: bool) -> Result<()> {
    let mut h = Harness::with_committees(&["refund-v2"]).await;
    h.dir = tempfile::tempdir_in("/tmp")?;
    let root = h.dir.path().to_owned();
    h.paths = Paths::new(root.join("s"));
    h.paths.ensure_home()?;
    h.config.hooks = Default::default();
    h.config.brief_chars = 0;
    let home = h.paths.home().join("fixture-agy-profile");
    let profile = home.join(".gemini/antigravity-cli");
    fs::create_dir_all(&profile)?;
    fs::write(
        profile.join("settings.json"),
        json!({"theme":"terminal","onboardingComplete":true,
        "consumerOnboardingComplete":true,"enterpriseOnboardingComplete":true})
        .to_string(),
    )?;
    let mut bytes = [0u8; 32];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let nonce = hex::encode(bytes);
    let event = h.server.append_silently(NewEvent::new(
        committee(),
        Kind::Note,
        Address::senior(&h.config.person),
        &nonce,
    ));
    let (url, log) = gateway(event.seq.0).await?;
    let wrapper = root.join("agy");
    fs::write(
        &wrapper,
        format!(
            r#"#!/bin/sh
set -eu
test "$HOME" -ef "{home}" || {{ echo "wrong HOME: $HOME expected {home}"; exit 1; }}
test "$SENATE_HOME" -ef "$SENATE_HOSTED_HOME" || {{ echo "wrong home binding"; exit 1; }}
printf '%s\n' "$@" > "{root}/args"
exec env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin HOME="$HOME" TMPDIR="$HOME" LANG=en_US.UTF-8 SHELL=/bin/bash TERM=xterm-256color \
    SENATE_HOME="$SENATE_HOME" SENATE_HOSTED_HOME="$SENATE_HOSTED_HOME" SENATE_HOSTED_AGY="${{SENATE_HOSTED_AGY:-}}" SENATE_CONFINE_TO="{root}" \
    AGY_CLI_FORCE_FILE_TOKEN_STORAGE=true AGY_CLI_DISABLE_AUTO_UPDATE=true AGY_LLM_GATEWAY_URL="{url}" AGY_LLM_GATEWAY_API_KEY=fake AGY_LLM_GATEWAY_MODELS=gemini-2.5-pro \
    HTTPS_PROXY=http://127.0.0.1:1 HTTP_PROXY=http://127.0.0.1:1 NO_PROXY=localhost,127.0.0.1 \
    "$(command -v agy)" --log-file "{root}/log" "$@"
"#,
            home = home.display(),
            root = root.display()
        ),
    )?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
    fs::write(h.paths.config(), format!("[agy]\nbin = {wrapper:?}\n"))?;
    start(&mut h).await?;
    let seat: SpawnReply = call(
        &h,
        Request::Spawn {
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Agy),
            profile: None,
            committee: committee(),
            alias: Some(path("probe")),
            duty: None,
            cwd: cwd.to_path_buf().into(),
            chair: false,
            secretary: false,
            prompt: delivery.then(|| TASK.to_owned()),
            model: HostedModel::default(),
            machine: None,
        },
    )
    .await?;
    if delivery {
        h.server.append(
            NewEvent::new(
                committee(),
                Kind::Request,
                Address::senior(&h.config.person),
                QUEUED,
            )
            .to(Address::senator(&seat.senator)),
        );
    }
    let terminal: PathBuf = call(
        &h,
        Request::Attach {
            senator: path("probe").into(),
        },
    )
    .await?;
    let private = terminal.parent().unwrap();
    let scope = cwd
        .join(".senate/runtime/agy")
        .join(private.file_name().unwrap());
    for file in ["hooks.json", "mcp_config.json"] {
        let config = fs::read_to_string(scope.join(".agents").join(file))?;
        ensure!(config.contains("--home") && config.contains(h.paths.home().to_str().unwrap()));
        ensure!(!config.contains("tok-alice"));
    }
    eventually("bootstrap Stop", WAIT, || {
        let phase = fs::read_to_string(private.join("agy-bootstrap.json")).ok()?;
        phase.contains("Idle").then_some(())
    })
    .await;
    assert!(
        log.lock().unwrap().is_empty(),
        "bootstrap called the gateway"
    );
    if !delivery {
        h.stop().await;
        start(&mut h).await?;
        assert!(scope.exists());
        let mut viewer = senate_bridge::host::open_fixture_viewer(&terminal, true).await?;
        assert_eq!(viewer.read_u8().await?, 4);
        viewer.write_all(b"\x01\0\x18\0\x50").await?;
        let prompt = b"read the test thread\r";
        viewer.write_u8(2).await?;
        viewer.write_u16(prompt.len() as u16).await?;
        viewer.write_all(prompt).await?;
    }
    eventually("model follow-up", WAIT, || {
        (log.lock().unwrap().len() >= 2).then_some(())
    })
    .await;
    let requests = log.lock().unwrap().clone();
    let first = &requests[0];
    assert!(first["tools"].as_array().unwrap().iter().any(|t| {
        t["functionDeclarations"]
            .as_array()
            .is_some_and(|f| f.iter().any(|v| v["name"] == "call_mcp_tool"))
    }));
    assert!(first.to_string().contains(&format!(
        "Command Working Directory: {}",
        cwd.canonicalize()?.display()
    )));
    assert!(!first.to_string().contains(&nonce));
    assert!(
        requests[1]["contents"].to_string().contains(&nonce),
        "missing nonce: {}",
        requests[1]["contents"].as_array().unwrap().last().unwrap()
    );
    let input = first["contents"].to_string();
    if delivery {
        assert_eq!(input.matches(TASK).count(), 1);
        assert_eq!(input.matches(QUEUED).count(), 1);
        assert!(input.contains("[senate] new messages"));
        assert_eq!(
            h.server
                .events("refund-v2")
                .iter()
                .filter(|e| e.body == TASK)
                .count(),
            1
        );
    } else {
        assert!(input.contains("read the test thread"));
    }
    let stop = || Request::Stop {
        session: Default::default(),
        senator: path("probe").into(),
        cleanup_worktree: false,
        force: true,
    };
    let _: ipc::StopReply = call(&h, stop()).await?;
    assert!(!scope.exists());
    if !delivery {
        let restored: SpawnReply = call(
            &h,
            Request::Restore {
                session: Default::default(),
                senator: path("probe").into(),
                model: HostedModel::default(),
            },
        )
        .await?;
        assert_eq!(restored.session_id, seat.session_id);
        let args = fs::read_to_string(root.join("args"))?;
        assert!(args.contains(&format!(
            "--conversation={}",
            seat.session_id.trim_start_matches("agy:")
        )));
        assert!(args.contains("--add-dir"));
        assert!(!args.contains("--prompt"));
        assert_eq!(log.lock().unwrap().len(), requests.len());
        let _: ipc::StopReply = call(&h, stop()).await?;
    }
    for file in ["hooks.json", "mcp_config.json"] {
        // agy itself can create an empty mcp_config.json on first run.
        let data = fs::read_to_string(home.join(".gemini/config").join(file)).unwrap_or_default();
        assert!(!data.contains("senate"), "{file}: {data}");
    }
    h.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_agy_first_user_and_hosted_turns() -> Result<()> {
    let root = tempfile::tempdir_in("/tmp")?;
    let mut check = std::process::Command::new("agy");
    check
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "true");
    let out = check.arg("--version").output()?;
    ensure!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "1.5.30",
        "This native PTY test requires agy 1.5.30"
    );
    let cwd = root.path().join("workspace 空");
    fs::create_dir(&cwd)?;
    let (user, hosted) = tokio::join!(exercise(&cwd, false), exercise(&cwd, true));
    user?;
    hosted?;
    assert!(!cwd.join(".senate/runtime").exists());
    Ok(())
}
