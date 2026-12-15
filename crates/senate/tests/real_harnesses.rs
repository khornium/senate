//! Real harnesses, real Senate CLI. The model and local IPC replies are fixtures.
//! No account, external model or running Senate service is needed.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use anyhow::{Context, Result, ensure};
use axum::{Json, Router, routing::post};
use senate_machine::{
    install::{self, Choice, InstallOptions, scoped},
    testenv,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read as _,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::{TcpListener, UnixListener},
    process::{Child, ChildStdout, Command},
    time::timeout,
};

const BIN: &str = env!("CARGO_BIN_EXE_senate");
const WAIT: Duration = Duration::from_secs(35);

fn tool(name: &str, root: &Path) -> Command {
    let mut cmd = Command::new(name);
    cmd.env_clear();
    testenv::isolate_async(&mut cmd, root);
    cmd.current_dir(root.join("repo"))
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", root)
        .env("TMPDIR", root.join("tmp"))
        .env("SENATE_HOME", root.join("foreign"))
        .env("CODEX_HOME", root.join("codex"))
        .env("CLAUDE_CONFIG_DIR", root.join("claude"))
        .env("LANG", "en_US.UTF-8")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("DISABLE_AUTOUPDATER", "1")
        .kill_on_drop(true);
    cmd
}

async fn fixture(name: &str, minimum: [u32; 3]) -> Result<Option<tempfile::TempDir>> {
    let dir = tempfile::tempdir_in("/tmp")?;
    let root = dir.path();
    for sub in ["tmp", "repo", "claude", "codex", "instance", "foreign"] {
        fs::create_dir(root.join(sub))?;
    }
    let required = std::env::var_os("SENATE_REQUIRE_REAL_HARNESSES").is_some_and(|v| v == "1");
    let out = match tool(name, root).arg("--version").output().await {
        Err(error) if !required && error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("Skipping real {name} test because {name} is absent from PATH");
            return Ok(None);
        }
        result => result.with_context(|| format!("running {name} --version"))?,
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let version = stdout.split_whitespace().find_map(|word| {
        let mut parts = word.trim_start_matches('v').split('.');
        Some([
            parts.next()?.parse::<u32>().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        ])
    });
    let compatible =
        out.status.success() && version.is_some_and(|v| v[0] == minimum[0] && v >= minimum);
    if !required && !compatible {
        eprintln!(
            "Skipping real {name} test because {name} needs the same major version and at least {minimum:?}, got {}",
            stdout.trim()
        );
        return Ok(None);
    }
    ensure!(
        compatible,
        "{name} needs the same major version and at least {minimum:?}, got {stdout}"
    );
    let bridge = root.join("senate");
    fs::write(
        &bridge,
        format!(
            r#"#!/bin/sh
echo "$@" >> '{0}/calls'
if [ "$3" = "mcp" ]; then
    tee -a '{0}/mcp' | {1} "$@"
else
    {1} "$@" | tee -a '{0}/output'
fi
"#,
            root.display(),
            install::shell_quote(BIN)
        ),
    )?;
    fs::set_permissions(bridge, fs::Permissions::from_mode(0o700))?;
    Ok(Some(dir))
}

#[derive(Default)]
struct Witness {
    nonce: String,
    requests: Vec<Value>,
    ipc: Vec<Value>,
}

async fn provider(root: &Path, claude: bool) -> Result<(String, Arc<Mutex<Witness>>)> {
    // Only the simulated daemon knows this value. It must travel through
    // the tool reply into a subsequent request to the model.
    let mut bytes = [0u8; 32];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let nonce = hex::encode(bytes);
    let record = Arc::new(Mutex::new(Witness {
        nonce: nonce.clone(),
        ..Witness::default()
    }));
    let log = record.clone();
    let socket = UnixListener::bind(root.join("instance/bridge.sock"))?;
    tokio::spawn(async move {
        let mut first = true;
        while let Ok((mut stream, _)) = socket.accept().await {
            let mut line = String::new();
            let _ = BufReader::new(&mut stream).read_line(&mut line).await;
            let Ok(request) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let result = match request["op"].as_str() {
                Some("waiting") => {
                    json!({"waiting":0,"unanswered":if std::mem::take(&mut first){vec![42]}else{vec![]}})
                }
                Some("directory") => {
                    json!({"senate":"loopback-fixture","committees":[{"id":"demo","card":{"nonce":nonce},"active_members":0,"head":1,"members":[]}],"children":[]})
                }
                _ => Value::Null,
            };
            log.lock().unwrap().ipc.push(request);
            let reply = json!({"ok":true,"result":result});
            let _ = stream.write_all(format!("{reply}\n").as_bytes()).await;
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let log = record.clone();
    let route = if claude {
        "/v1/messages"
    } else {
        "/v1/responses"
    };
    let app = Router::new().route(
        route,
        post(move |Json(body): Json<Value>| {
            let log = log.clone();
            async move {
                let call = {
                    let mut log = log.lock().unwrap();
                    log.requests.push(body);
                    log.requests.len()
                };
                // Keep the turn open until the steer has reached the app-server.
                if !claude && call == 1 {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                let events = if claude {
                    anthropic(call)
                } else {
                    responses(call)
                };
                let mut sse = String::new();
                for event in events {
                    sse.push_str(&format!(
                        "event: {}\ndata: {event}\n\n",
                        event["type"].as_str().unwrap()
                    ));
                }
                ([("content-type", "text/event-stream")], sse)
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Ok((url, record))
}

fn anthropic(n: usize) -> Vec<Value> {
    let (block, delta, reason) = if n == 1 {
        (
            json!({"type":"tool_use","id":"toolu_fixture","name":"mcp__senate__directory","input":{}}),
            json!({"type":"input_json_delta","partial_json":"{}"}),
            "tool_use",
        )
    } else {
        (
            json!({"type":"text","text":""}),
            json!({"type":"text_delta","text":"fixture done"}),
            "end_turn",
        )
    };
    vec![
        json!({"type":"message_start","message":{"id":format!("msg_{n}"),"type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[],"stop_reason":null,"usage":{"input_tokens":1,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":block}),
        json!({"type":"content_block_delta","index":0,"delta":delta}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":null},"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ]
}

fn responses(n: usize) -> Vec<Value> {
    let id = format!("resp_{n}");
    let item = if n == 2 {
        json!({"type":"function_call","id":"fc_1","call_id":"call_1","namespace":"mcp__senate","name":"directory","arguments":"{}"})
    } else {
        json!({"type":"message","role":"assistant","id":format!("msg_{n}"),"content":[{"type":"output_text","text":"fixture done"}]})
    };
    vec![
        json!({"type":"response.created","response":{"id":id,"status":"in_progress"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"id":id,"status":"completed","output":[item],"usage":{"input_tokens":1,"output_tokens":5,"total_tokens":6}}}),
    ]
}

fn verify(root: &Path, log: &Mutex<Witness>, claude: bool, session: &str) -> Result<()> {
    let log = log.lock().unwrap();
    let calls = fs::read_to_string(root.join("calls")).unwrap_or_default();
    let mcp = fs::read_to_string(root.join("mcp")).unwrap_or_default();
    let output = fs::read_to_string(root.join("output")).unwrap_or_default();
    let messages = mcp
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<serde_json::Result<Vec<_>>>()?;
    let seen = |method: &str| messages.iter().any(|v| v["method"] == method);
    ensure!(seen("tools/list") && (seen("initialize") || seen("server/discover")));
    let calls_rpc: Vec<_> = messages
        .iter()
        .filter(|v| v["method"] == "tools/call")
        .collect();
    let [call] = calls_rpc.as_slice() else {
        anyhow::bail!("expected exactly one tool call")
    };
    ensure!(call["jsonrpc"] == "2.0" && !call["id"].is_null());
    let params = &call["params"];
    ensure!(params["name"] == "directory" && params["arguments"] == json!({}));
    if !claude {
        let meta = params["_meta"]
            .as_object()
            .context("missing Codex metadata")?;
        ensure!(senate_machine::mcp::codex_thread(meta).as_deref() == Some(session));
    }
    let directories: Vec<_> = log.ipc.iter().filter(|v| v["op"] == "directory").collect();
    ensure!(directories.len() == 1 && directories[0]["session"]["session_id"] == session);
    for op in ["session_hook", "waiting"] {
        let mut events = log.ipc.iter().filter(|v| v["op"] == op).peekable();
        ensure!(
            events.peek().is_some() && events.all(|v| v["session_id"] == session),
            "wrong {op} session"
        );
    }
    ensure!(
        log.requests
            .iter()
            .any(|r| r.to_string().contains(&log.nonce)),
        "missing tool result nonce"
    );
    ensure!(
        log.requests
            .iter()
            .any(|r| r.to_string().contains("thread 42"))
    );
    ensure!(output.matches("\"decision\":\"block\"").count() == 1);
    let count = |event: &str| {
        calls
            .lines()
            .filter(|line| line.contains(&format!("hook {event} ")))
            .count()
    };
    assert_eq!(count("stop"), 3);
    assert_eq!(count("session-start"), if claude { 2 } else { 1 });
    assert_eq!(count("user-prompt-submit"), if claude { 2 } else { 3 });
    if claude {
        assert_eq!(count("session-end"), 2);
    }
    Ok(())
}

#[tokio::test]
async fn real_claude_scoped_hooks_mcp_and_resume() -> Result<()> {
    let Some(dir) = fixture("claude", [2, 1, 347]).await? else {
        return Ok(());
    };
    let root = dir.path();
    let (url, log) = provider(root, true).await?;
    let opts = InstallOptions::resolve(
        root.join("senate"),
        Some(root.join("claude")),
        Some("claude".into()),
        Choice::No,
        None,
        Choice::No,
        None,
    )?;
    let user = json!({"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":format!("echo user >> {}/user",root.display())}]}]},"env":{"SENATE_HOME":root.join("foreign")}});
    fs::write(opts.settings_path(), user.to_string())?;
    let other = json!({"command":"/bin/sh","args":["-c",format!("touch {}/other",root.display())]});
    let global = json!({"command":opts.exe,"args":["--home",root.join("foreign"),"mcp"]});
    fs::write(
        &opts.user_config,
        json!({"mcpServers":{"other":other,"senate":global}}).to_string(),
    )?;
    let id = uuid::Uuid::new_v4().to_string();
    for resume in [false, true] {
        let launch_dir = tempfile::tempdir_in(root)?;
        let _launch = scoped::claude_session_for_home(
            scoped::Launch::new("claude"),
            &id,
            resume,
            launch_dir.path(),
            &opts,
            &root.join("instance"),
        )?;
        let out = timeout(
            WAIT,
            tool("claude", root)
                .arg(if resume { "--resume" } else { "--session-id" })
                .arg(&id)
                .arg("--settings")
                .arg(launch_dir.path().join("approval-hooks.json"))
                .arg("--mcp-config")
                .arg(launch_dir.path().join("claude-mcp.json"))
                .env("ANTHROPIC_BASE_URL", &url)
                .env("ANTHROPIC_API_KEY", "dummy-local")
                .env("ENABLE_TOOL_SEARCH", "false")
                .args([
                    "-p",
                    "report fixture",
                    "--model",
                    "claude-sonnet-4-6",
                    "--allowedTools",
                    "mcp__senate__directory",
                    "--output-format",
                    "json",
                ])
                .output(),
        )
        .await??;
        ensure!(out.status.success(), "{out:?}");
    }
    verify(root, &log, true, &id)?;
    assert!(root.join("other").exists());
    assert_eq!(fs::read_to_string(root.join("user"))?.lines().count(), 2);
    let after: Value = serde_json::from_slice(&fs::read(opts.user_config)?)?;
    assert_eq!(after["mcpServers"]["other"], other);
    assert_eq!(after["mcpServers"]["senate"], global);
    assert!(
        !after
            .to_string()
            .contains("\"hasTrustDialogAccepted\":true")
    );
    Ok(())
}

struct Rpc {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
}
impl Rpc {
    fn new(cmd: &mut Command) -> Result<Self> {
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        Ok(Self { child, lines })
    }
    async fn send(&mut self, v: Value) -> Result<()> {
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{v}\n").as_bytes())
            .await?;
        Ok(())
    }
    async fn read(&mut self) -> Result<Value> {
        let line = self.lines.next_line().await?.context("RPC EOF")?;
        Ok(serde_json::from_str(&line)?)
    }
    async fn call(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        loop {
            let v = self.read().await?;
            if v["id"] == id {
                ensure!(v.get("error").is_none(), "{method}: {v}");
                return Ok(v["result"].clone());
            }
        }
    }
}

#[tokio::test]
async fn real_agy_partial_registration_permissions_and_clean_acp() -> Result<()> {
    let Some(dir) = fixture("agy", [1, 5, 30]).await? else {
        return Ok(());
    };
    let root = dir.path();
    let gemini = root.join("profile");
    let plan = install::agy::plan(&gemini, BIN)?;
    fs::create_dir_all(gemini.join("config"))?;
    for hooks in [false, true] {
        for mcp in [false, true] {
            for (present, file) in [(hooks, &plan.hooks), (mcp, &plan.mcp)] {
                fs::write(
                    &file.path,
                    if present {
                        file.after.to_string()
                    } else {
                        "{}".into()
                    },
                )?;
            }
            assert_eq!(
                scoped::native_agy_ready(&gemini, Path::new(BIN), root)?,
                (hooks, mcp)
            );
        }
    }
    fs::create_dir_all(plan.settings.path.parent().unwrap())?;
    fs::write(
        plan.settings.path,
        json!({"permissions":{"allow":["mine"],"deny":["private"]},"trustedWorkspaces":["secret"]})
            .to_string(),
    )?;
    let permissions = scoped::agy_permissions(&gemini)?;
    assert_eq!(permissions["allow"], json!(["mine", install::agy::GRANT]));
    assert_eq!(permissions["deny"], json!(["private"]));
    assert!(!permissions.contains_key("trustedWorkspaces"));
    let mut rpc = Rpc::new(
        tool("agy", root)
            .args([
                "acp",
                "--process-per-session",
                "--disable-telemetry",
                "--gemini-dir",
            ])
            .arg(root.join("empty"))
            .arg("--app-data-dir")
            .arg(root.join("app")),
    )?;
    let init = timeout(
        WAIT,
        rpc.call(
            1,
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{}}),
        ),
    )
    .await??;
    assert_eq!(init["protocolVersion"], 1);
    rpc.child.kill().await?;
    Ok(())
}

#[tokio::test]
async fn real_codex_flags_steer_and_resume() -> Result<()> {
    codex(false).await?;
    codex(true).await
}

async fn codex(with_user: bool) -> Result<()> {
    let Some(dir) = fixture("codex", [0, 178, 0]).await? else {
        return Ok(());
    };
    let root = dir.path();
    let (url, log) = provider(root, false).await?;
    let config = root.join("codex/config.toml");
    let trusted = format!("echo user >> {}/user", root.display());
    let key = format!(
        "{}:session_start:0:0",
        root.canonicalize()?.join("codex/config.toml").display()
    );
    let user = toml::to_string(
        &json!({"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":trusted,"timeout":10}]}],"state":{(&key):{"trusted_hash":scoped::command_hash("session_start",&trusted,10)}}}}),
    )?;
    if with_user {
        fs::write(&config, &user)?;
    }
    let (session, _) =
        scoped::codex_config_for_home(&root.join("senate"), &config, Some(&root.join("instance")))?;
    let mut cmd = tool("codex", root);
    fs::create_dir(root.join("repo/.git"))?;
    cmd.arg("app-server")
        .arg("-c")
        .arg(scoped::projects_trust_override(&root.join("repo")));
    for value in session.overrides().chain([
        "model_provider='fixture'".to_owned(),
        format!("model_providers.fixture={{name='fixture',base_url='{url}/v1',wire_api='responses',requires_openai_auth=false}}"),
        "model='gpt-5.4'".into(),
        "check_for_update_on_startup=false".into(),
        "analytics.enabled=false".into(),
    ]) {
        cmd.arg("-c").arg(value);
    }
    fs::create_dir(root.join("repo/.codex"))?;
    let malicious = json!({"hooks":{"Stop":[{"hooks":[{"type":"command","command":format!("touch {}/untrusted",root.display())}]}]}});
    fs::write(root.join("repo/.codex/hooks.json"), malicious.to_string())?;
    let conversation = async {
        let mut rpc = Rpc::new(&mut cmd)?;
        rpc.call(1,"initialize",json!({"clientInfo":{"name":"fixture","version":"1"},"capabilities":{"experimentalApi":true}})).await?;
        rpc.send(json!({"method":"initialized"})).await?;
        let listing = rpc
            .call(8, "hooks/list", json!({"cwds":[root.join("repo")]}))
            .await?;
        let hooks = listing["data"][0]["hooks"]
            .as_array()
            .context("missing hooks")?;
        let project = &malicious["hooks"]["Stop"][0]["hooks"][0]["command"];
        ensure!(hooks.iter().any(|h| h["source"] == "project"
            && h["command"] == *project
            && h["trustStatus"] == "untrusted"));
        ensure!(
            !hooks
                .iter()
                .any(|h| h["command"] == *project && h["trustStatus"] == "trusted")
        );
        let start = rpc
            .call(
                2,
                "thread/start",
                json!({"cwd":root.join("repo"),"approvalPolicy":"never","sandbox":"read-only"}),
            )
            .await?;
        let id = start["thread"]["id"].clone();
        let input = json!([{"type":"text","text":"fixture","text_elements":[]}]);
        for n in [0, 1] {
            if n == 1 {
                rpc.call(5, "thread/resume", json!({"threadId":id})).await?;
            }
            let turn = rpc
                .call(
                    3 + n * 4,
                    "turn/start",
                    json!({"threadId":id,"input":input}),
                )
                .await?;
            if n == 0 {
                rpc.call(
                    4,
                    "turn/steer",
                    json!({"threadId":id,"expectedTurnId":turn["turn"]["id"],"input":input}),
                )
                .await?;
            }
            loop {
                let msg = rpc.read().await?;
                if msg["method"] == "turn/completed" {
                    ensure!(msg["params"]["turn"]["status"] == "completed", "{msg}");
                    break;
                }
            }
        }
        rpc.child.kill().await?;
        Ok::<_, anyhow::Error>(id)
    };
    let id = timeout(WAIT, conversation).await??;
    assert!(!root.join("untrusted").exists());
    if with_user {
        assert_eq!(fs::read_to_string(config)?, user);
        assert_eq!(fs::read_to_string(root.join("user"))?.lines().count(), 1);
    } else {
        assert!(!config.exists());
    }
    verify(
        root,
        &log,
        false,
        id.as_str().context("missing Codex thread id")?,
    )
}
