//! Real agy, an isolated gateway and a disposable Senate host.
use crate::common::{self, Harness, committee, eventually, path};
use anyhow::{Result, ensure};
use axum::{Json, Router, routing::post};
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

fn offers_mcp(request: &Value) -> bool {
    request["tools"].as_array().is_some_and(|tools| {
        tools.iter().any(|t| {
            t["functionDeclarations"]
                .as_array()
                .is_some_and(|f| f.iter().any(|v| v["name"] == "call_mcp_tool"))
        })
    })
}

// The gateway knows a thread number only. It never sees the random body
// until agy executes the actual Senate thread tool.
async fn gateway(
    seq: u64,
    restored: u64,
    scenario: Scenario,
) -> Result<(String, Log, Arc<tokio::sync::Notify>)> {
    let release = Arc::new(tokio::sync::Notify::new());
    let barrier = release.clone();
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", socket.local_addr()?);
    let log = Log::default();
    let calls = log.clone();
    let app = Router::new().fallback(post(move |Json(body): Json<Value>| {
        let calls = calls.clone();
        let barrier = barrier.clone();
        async move {
            let index = {
                let mut log = calls.lock().unwrap();
                log.push(body);
                log.len() - 1
            };
            if scenario == Scenario::Typed && index == 2 {
                tokio::time::timeout(WAIT, barrier.notified()).await.unwrap();
            }
            let seq = if index == 0 { seq } else { restored };
            let part = if index == 0 || (scenario == Scenario::Restore && index == 2) || (scenario == Scenario::Typed && index == 3) {
                json!({"functionCall":{
                    "name":"call_mcp_tool",
                    "args":{"ServerName":"senate","ToolName":"thread","Arguments":{"seq":seq,"only":true}}
                }})
            } else {
                json!({"text":"Done."})
            };
            let data = json!({
                "candidates":[{"content":{"role":"model","parts":[part]},"finishReason":"STOP"}],
                "usageMetadata":{"promptTokenCount":101,"candidatesTokenCount":14,"totalTokenCount":115}
            });
            ([("Content-Type","text/event-stream")], format!("data: {data}\n\n"))
        }
    }));
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    Ok((url, log, release))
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

fn snapshot(home: &Path) -> Result<Vec<Option<Vec<u8>>>> {
    [
        "config/hooks.json",
        "config/mcp_config.json",
        "antigravity-cli/settings.json",
    ]
    .map(|file| match fs::read(home.join(".gemini").join(file)) {
        Ok(data) => Ok(Some(data)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    })
    .into_iter()
    .collect()
}

async fn type_prompt(terminal: &Path, prompt: &[u8]) -> Result<()> {
    let mut viewer = senate_bridge::host::open_fixture_viewer(terminal, true).await?;
    assert_eq!(viewer.read_u8().await?, 4);
    viewer.write_all(b"\x01\0\x18\0\x50").await?;
    viewer.write_u8(2).await?;
    viewer.write_u16(prompt.len() as u16).await?;
    viewer.write_all(prompt).await?;
    Ok(())
}

// Wrap the generated command only for the first real PreInvocation.
// Replay its exact stdin across two outages and a daemon restart, then
// give agy the offline reply. All hooks run under the actual PTY actor.
fn intercept(root: &Path) -> Result<()> {
    let file = root.join("intercept");
    fs::write(
        &file,
        r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
case "$*" in
    *user-prompt-submit*) ;;
    *) exec "$@" ;;
esac
if [ -e "$dir/input" ]; then exec "$@"; fi
cat > "$dir/in.tmp"
mv "$dir/in.tmp" "$dir/input"
if [ -e "$dir/late" ]; then
    while [ ! -e "$dir/early.go" ]; do sleep 0.02; done
    "$@" < "$dir/early.input" > "$dir/out"
    mv "$dir/out" "$dir/early.reply"
    while [ ! -e "$dir/late.go" ]; do sleep 0.02; done
    "$@" < "$dir/input" > "$dir/out"
    mv "$dir/out" "$dir/late.reply"
    cat "$dir/late.reply"
    exit
fi
for step in offline stalled interrupted online retry; do
    while [ ! -e "$dir/$step.go" ]; do sleep 0.02; done
    if [ "$step" = offline ]; then
        env -u SENATE_HOSTED_AGY "$@" < "$dir/input" > "$dir/bare"
        env -u SENATE_HOSTED_HOME "$@" < "$dir/input" > "$dir/no-home"
        SENATE_HOSTED_HOME="" "$@" < "$dir/input" > "$dir/empty-home"
        "$@" < "$dir/other.input" > "$dir/other-id"
        "$1" --home "$SENATE_HOME" hook stop --runtime agy < "$dir/input" > "$dir/stray-stop"
        SENATE_HOSTED_HOME="$dir" "$@" < "$dir/input" > "$dir/other-home"
        "$@" < "$dir/early.input" > "$dir/tool-followup"
    fi
    "$@" < "$dir/input" > "$dir/out"
    mv "$dir/out" "$dir/$step.reply"
done
while [ ! -e "$dir/release" ]; do sleep 0.02; done
cat "$dir/offline.reply"
"#,
    )?;
    fs::set_permissions(file, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

async fn check_bootstrap(
    h: &mut Harness,
    seat: &SpawnReply,
    seq: u64,
    private: &Path,
    root: &Path,
    log: &Log,
) -> Result<()> {
    use senate_bridge::state::ItemStatus;
    let queued = |h: &Harness| {
        h.item_of(seat.senator.as_str(), seq)
            .is_some_and(|item| item.status == ItemStatus::Queued)
    };
    eventually("queued before bootstrap", WAIT, || {
        (root.join("input").exists() && queued(h)).then_some(())
    })
    .await;
    let reply = async |step: &str| {
        let data = eventually(step, WAIT, || {
            fs::read(root.join(format!("{step}.reply"))).ok()
        })
        .await;
        assert_eq!(
            serde_json::from_slice::<Value>(&data).unwrap(),
            json!({"terminationBehavior":"terminate"})
        );
        assert!(log.lock().unwrap().is_empty());
    };
    let mut input: Value = serde_json::from_slice(&fs::read(root.join("input"))?)?;
    assert_eq!(input["lastUserInput"], " ");
    input["invocationNum"] = json!(1);
    fs::write(root.join("early.input"), serde_json::to_vec(&input)?)?;
    if root.join("late").exists() {
        fs::write(root.join("early.go"), [])?;
        let early = eventually("early input", WAIT, || {
            fs::read(root.join("early.reply")).ok()
        })
        .await;
        assert!(early.is_empty());
        assert!(queued(h));
        // Move the deadline into the past while the daemon is down.
        h.stop().await;
        let gate = private.join("agy-bootstrap.json");
        let mut data: Value = serde_json::from_slice(&fs::read(&gate)?)?;
        assert_eq!(data["seed"], "unseen");
        assert_eq!(data["delivery_released"], false);
        data["deadline"] = json!(0);
        fs::write(&gate, serde_json::to_vec(&data)?)?;
        start(h).await?;
        fs::write(root.join("late.go"), [])?;
        reply("late").await;
        assert!(queued(h));
        return Ok(());
    }
    h.stop().await;
    assert!(!h.socket().exists());
    input["invocationNum"] = json!(0);
    input["conversationId"] = json!("11111111-2222-4333-8444-555555555555");
    input["rootConversationId"] = input["conversationId"].clone();
    fs::write(root.join("other.input"), serde_json::to_vec(&input)?)?;
    fs::write(root.join("offline.go"), [])?;
    reply("offline").await;
    for control in [
        "bare",
        "no-home",
        "empty-home",
        "other-home",
        "other-id",
        "stray-stop",
        "tool-followup",
    ] {
        assert!(fs::read(root.join(control))?.is_empty(), "{control}");
    }
    let socket = tokio::net::UnixListener::bind(h.socket())?;
    // Leave the actual CLI's socket open and silent beyond its seed hook
    // budget while remaining strictly inside the minimum accepted 5s runtime
    // PreInvocation timeout so fallback completes before agy's deadline.
    let started = std::time::Instant::now();
    fs::write(root.join("stalled.go"), [])?;
    let (mut stalled, _) = tokio::time::timeout(WAIT, socket.accept()).await??;
    tokio::time::timeout(WAIT, stalled.read_u8()).await??;
    reply("stalled").await;
    let elapsed = started.elapsed();
    assert!(
        (Duration::from_millis(3_400)..Duration::from_millis(4_900)).contains(&elapsed),
        "expected seed fallback between 3.4s and 4.9s (under 5s runtime deadline), got {elapsed:?}"
    );
    drop(stalled);
    fs::write(root.join("interrupted.go"), [])?;
    let (mut connection, _) = tokio::time::timeout(WAIT, socket.accept()).await??;
    tokio::time::timeout(WAIT, connection.read_u8()).await??;
    drop(connection);
    drop(socket);
    fs::remove_file(h.socket())?;
    reply("interrupted").await;
    start(h).await?;
    assert!(queued(h));
    for step in ["online", "retry"] {
        fs::write(root.join(format!("{step}.go")), [])?;
        reply(step).await;
        assert!(queued(h));
    }
    h.stop().await;
    start(h).await?;
    assert!(queued(h));
    fs::write(root.join("release"), [])?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scenario {
    Restore,
    Typed,
    Empty,
    Custom,
    CustomWake,
    Ignore,
    Noop,
    User,
    Outages,
    Late,
}

pub async fn exercise(cwd: &Path, scenario: Scenario) -> Result<()> {
    let delivery = matches!(scenario, Scenario::Late | Scenario::Outages);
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
        // Match agy's native formatting so its own settings rewrite
        // leaves byte-for-byte evidence of changes by Senate.
        b"{\n  \"consumerOnboardingComplete\": true,\n  \"enterpriseOnboardingComplete\": true,\n  \"onboardingComplete\": true,\n  \"theme\": \"terminal\"\n}\n",
    )?;
    // agy creates an empty MCP config on first run. Start with a valid
    // empty config so every byte of the profile can be compared.
    fs::create_dir_all(home.join(".gemini/config"))?;
    fs::write(
        home.join(".gemini/config/mcp_config.json"),
        b"{\n  \"mcpServers\": {}\n}\n",
    )?;
    let custom = matches!(scenario, Scenario::Custom | Scenario::CustomWake);
    if custom || scenario == Scenario::Noop {
        let command = if custom {
            r#"echo '{"injectSteps":[{"userMessage":"custom context"}]}'"#
        } else {
            "echo {}"
        };
        fs::write(
            home.join(".gemini/config/hooks.json"),
            json!({"user":{"SessionStart":[{"type":"command","command":command,"timeout":5}]}})
                .to_string(),
        )?;
    }
    if scenario == Scenario::Empty {
        fs::remove_file(home.join(".gemini/config/mcp_config.json"))?;
    }
    let before = snapshot(&home)?;
    let mut bytes = [0u8; 32];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let nonce = hex::encode(bytes);
    let event = h.server.append_silently(NewEvent::new(
        committee(),
        Kind::Note,
        Address::senior(&h.config.person),
        &nonce,
    ));
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let restored_nonce = hex::encode(bytes);
    let restored_event = h.server.append_silently(NewEvent::new(
        committee(),
        Kind::Note,
        Address::senior(&h.config.person),
        &restored_nonce,
    ));
    let (url, log, release) = gateway(event.seq.0, restored_event.seq.0, scenario).await?;
    if delivery {
        intercept(&root)?;
        if scenario == Scenario::Late {
            fs::write(root.join("late"), [])?;
        }
    }
    let wrapper = root.join("agy");
    fs::write(
        &wrapper,
        format!(
            r#"#!/bin/sh
set -eu
test "$HOME" -ef "{home}" || {{ echo "wrong HOME: $HOME expected {home}"; exit 1; }}
test "$SENATE_HOME" -ef "$SENATE_HOSTED_HOME" || {{ echo "wrong home binding"; exit 1; }}
printf '%s\n' "$@" > "{root}/args"
if [ -x "{root}/intercept" ] && [ -n "${{SENATE_HOSTED_AGY:-}}" ]; then
    hooks="$PWD/.senate/runtime/agy/$SENATE_HOSTED_AGY/.agents/hooks.json"
    sed 's|"command":"|"command":"{root}/intercept |g' "$hooks" > "{root}/hooks"
    cat "{root}/hooks" > "$hooks"
fi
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
            remote_caller: None,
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
            prompt: (delivery || scenario == Scenario::CustomWake).then(|| TASK.to_owned()),
            model: HostedModel::default(),
            machine: None,
        },
    )
    .await?;
    let terminal: PathBuf = call(
        &h,
        Request::Attach {
            senator: path("probe").into(),
        },
    )
    .await?;
    let private = terminal.parent().unwrap();
    if delivery {
        let note = h.server.append(
            NewEvent::new(
                committee(),
                Kind::Request,
                Address::senior(&h.config.person),
                QUEUED,
            )
            .to(Address::senator(&seat.senator)),
        );
        check_bootstrap(&mut h, &seat, note.seq.0, private, &root, &log).await?;
    }
    let scope = cwd
        .join(".senate/runtime/agy")
        .join(private.file_name().unwrap());
    for file in ["hooks.json", "mcp_config.json"] {
        let config = fs::read_to_string(scope.join(".agents").join(file))?;
        ensure!(config.contains("--home") && config.contains(h.paths.home().to_str().unwrap()));
        ensure!(!config.contains("tok-alice"));
    }
    eventually("bootstrap Stop", WAIT, || {
        let state =
            |name| serde_json::from_slice::<Value>(&fs::read(private.join(name)).ok()?).ok();
        let gate = state("agy-bootstrap.json")?;
        let local = state("agy-bootstrap-local")?;
        (gate["seed"] == "stopped"
            && local["state"] == "stopped"
            && local["conversation_id"] == seat.session_id.strip_prefix("agy:")?
            && gate["delivery_released"] == true)
            .then_some(())
    })
    .await;
    assert!(
        log.lock().unwrap().is_empty(),
        "bootstrap called the gateway"
    );
    if !matches!(scenario, Scenario::Outages | Scenario::CustomWake) {
        h.stop().await;
        start(&mut h).await?;
        assert!(scope.exists());
        type_prompt(&terminal, b"read the test thread\r").await?;
    }
    eventually("model follow-up", WAIT, || {
        (log.lock().unwrap().len() >= 2).then_some(())
    })
    .await;
    let requests = log.lock().unwrap().clone();
    let first = &requests[0];
    assert!(offers_mcp(first));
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
    if custom {
        assert!(input.contains("custom context"));
    }
    if scenario == Scenario::CustomWake {
        assert_eq!(input.matches(TASK).count(), 1);
        assert!(input.contains("[senate] new messages"));
    } else if delivery {
        assert_eq!(input.matches(TASK).count(), 1);
        assert_eq!(input.matches(QUEUED).count(), 1);
        if scenario == Scenario::Outages {
            assert!(input.contains("[senate] new messages"));
        } else {
            assert!(input.contains("read the test thread"));
        }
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
    if scenario == Scenario::Ignore {
        assert_eq!(fs::read(cwd.join(".senate/runtime/.gitignore"))?, b"*\n");
    } else if !delivery {
        let transcript = profile
            .join("brain")
            .join(seat.session_id.trim_start_matches("agy:"))
            .join(".system_generated/logs/transcript_full.jsonl");
        let saved = fs::read(&transcript)?;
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
        let terminal: PathBuf = call(
            &h,
            Request::Attach {
                senator: path("probe").into(),
            },
        )
        .await?;
        assert!(
            !terminal
                .parent()
                .unwrap()
                .join("agy-bootstrap-local")
                .exists()
        );
        if matches!(scenario, Scenario::Restore | Scenario::Typed) {
            use senate_bridge::state::ItemStatus;
            assert!(
                fs::read(&transcript)? == saved,
                "idle restore changed the transcript"
            );
            let human = scenario == Scenario::Typed;
            let note = h.server.append(
                NewEvent::new(
                    committee(),
                    Kind::Request,
                    Address::senior(&h.config.person),
                    QUEUED,
                )
                .to(Address::senator(&seat.senator)),
            );
            let queued = || {
                h.item_of(seat.senator.as_str(), note.seq.0)
                    .is_some_and(|i| i.status == ItemStatus::Queued)
            };
            eventually("queued restored work", WAIT, || queued().then_some(())).await;
            if human {
                type_prompt(&terminal, b"check the restored conversation\r").await?;
                eventually("human first request", WAIT, || {
                    (log.lock().unwrap().len() >= 3).then_some(())
                })
                .await;
                let input = log.lock().unwrap()[2]["contents"].to_string();
                assert!(input.contains("check the restored conversation"));
                assert!(!input.contains(QUEUED));
                assert!(queued());
                release.notify_one();
            }
            let index = 2 + usize::from(human);
            eventually("restored tool response", WAIT, || {
                (log.lock().unwrap().len() > index + 1).then_some(())
            })
            .await;
            let calls = log.lock().unwrap();
            let first = &calls[index];
            assert!(offers_mcp(first));
            let content = first["contents"].to_string();
            assert!(content.contains("[senate] new messages"));
            assert_eq!(content.matches(QUEUED).count(), 1);
            assert!(!first.to_string().contains(&restored_nonce));
            assert!(
                calls[index + 1]["contents"]
                    .to_string()
                    .contains(&restored_nonce)
            );
        } else {
            type_prompt(&terminal, b"check the restored conversation\r").await?;
            eventually("restored user turn", WAIT, || {
                log.lock()
                    .unwrap()
                    .iter()
                    .skip(requests.len())
                    .any(|r| {
                        r["contents"]
                            .to_string()
                            .contains("check the restored conversation")
                    })
                    .then_some(())
            })
            .await;
        }
        let _: ipc::StopReply = call(&h, stop()).await?;
    }
    let mut after = snapshot(&home)?;
    if scenario == Scenario::Empty && after[1].as_ref().is_some_and(Vec::is_empty) {
        after[1] = None;
    }
    assert_eq!(after, before);
    h.stop().await;
    Ok(())
}

pub fn available(root: &Path) -> Result<bool> {
    let mut check = std::process::Command::new("agy");
    check
        .env_clear()
        .env("HOME", root)
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "true");
    let out = match check.arg("--version").output() {
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && std::env::var_os("SENATE_REQUIRE_REAL_HARNESSES").as_deref()
                    != Some(std::ffi::OsStr::new("1")) =>
        {
            eprintln!("skipping native PTY test because agy is unavailable");
            return Ok(false);
        }
        result => result?,
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut parts = stdout.trim().trim_start_matches('v').split('.');
    let version = [(); 3].map(|_| parts.next().and_then(|p| p.parse::<u32>().ok()));
    ensure!(
        out.status.success()
            && matches!(version, [Some(1), Some(minor), Some(patch)] if (minor,patch) >= (5,30)),
        "Expected agy 1.x >= 1.5.30, got {stdout}"
    );
    Ok(true)
}
