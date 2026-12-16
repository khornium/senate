//! Two isolated bridge daemons, the normal pairing CLI, and a real PTY host.
#![allow(clippy::unwrap_used)]
use crate::common;

use common::{Harness, committee, fast_timing, name, path};
use senate_bridge::daemon::{DaemonOptions, start_with_host_binary};
use senate_bridge::ipc::{self, HostedRuntime, Request, SpawnReply};
use senate_bridge::remote::{AppStream, Client, Control, Device, Scopes, authorize_isolated_test};
use senate_bridge::{Paths, testenv};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};

const BIN: &str = env!("CARGO_BIN_EXE_senate");
const WAIT: Duration = Duration::from_secs(10);

fn senate(home: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(BIN);
    let root = std::env::var_os(testenv::CONFINE_ENV).unwrap();
    testenv::isolate_async(&mut cmd, Path::new(&root));
    cmd.env("SENATE_HOME", home).kill_on_drop(true);
    cmd
}

#[tokio::test]
async fn remote_machines_loopback() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    child.args([
        "--exact",
        "remote_machines::remote_test_child",
        "--ignored",
        "--nocapture",
    ]);
    testenv::isolate_async(&mut child, temp.path());
    child.env("TMPDIR", temp.path()).kill_on_drop(true);
    assert!(
        tokio::time::timeout(Duration::from_secs(80), child.status())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

async fn request<T: serde::de::DeserializeOwned>(target: &Harness, request: &Request) -> T {
    ipc::request(&target.socket(), request, WAIT, WAIT)
        .await
        .unwrap()
}

async fn control<T: serde::de::DeserializeOwned>(target: &Harness, command: Control) -> T {
    request(target, &Request::RemoteControl { command }).await
}

fn admin(target: &Harness, args: &[&str], answer: &str) -> String {
    authorize_isolated_test(
        &target.paths,
        &args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>(),
        answer,
    )
    .unwrap()
}

/// What a pairing grants the client: an attach or watch grant (else
/// list-only), how long the code is valid, and extra app-access flags.
struct PairGrant<'a> {
    attach: bool,
    watch: bool,
    valid_secs: u64,
    app: &'a [&'a str],
}

async fn pair(
    target: &Harness,
    client: &Harness,
    person: &Paths,
    alias: &str,
    grant: PairGrant<'_>,
) -> (Device, String) {
    let PairGrant {
        attach,
        watch,
        valid_secs,
        app,
    } = grant;
    let mut command = senate(person.home());
    command.args([
        "setup",
        "remote",
        "pair",
        "--valid-secs",
        &valid_secs.to_string(),
    ]);
    if attach {
        command.arg("--attach");
    } else if !watch {
        command.arg("--list-only");
    }
    command.args(app);
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut pairing = command.spawn().unwrap();
    drop(pairing.stdin.take());
    let mut target_out = BufReader::new(pairing.stdout.take().unwrap());
    let mut header = String::new();
    let mut code = String::new();
    tokio::time::timeout(WAIT, async {
        target_out.read_line(&mut header).await.unwrap();
        target_out.read_line(&mut code).await.unwrap();
    })
    .await
    .unwrap();
    assert!(header.contains("Pairing code"), "{header}");
    let code = code.trim().to_owned();
    let mut cmd = senate(client.paths.home());
    cmd.args([
        "setup",
        "remote",
        "connect",
        alias,
        "--device",
        "test-client",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut joining = cmd.spawn().unwrap();
    // Drain concurrently, but never dump pairing secrets into test logs.
    let mut stderr = joining.stderr.take().unwrap();
    let diagnostic = tokio::spawn(async move {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).await.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        [
            "Manage the host service or configuration from your own terminal.",
            "请从自己的终端管理主机服务或配置。",
        ]
        .into_iter()
        .find(|message| text.contains(message))
        .unwrap_or("unexpected connect diagnostic (redacted)")
    });
    let sent = joining
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{code}\n").as_bytes())
        .await;
    let mut output = BufReader::new(joining.stdout.take().unwrap());
    let mut line = String::new();
    tokio::time::timeout(WAIT, output.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    // A successful connect waits for enrollment below. EOF here means
    // it exited before producing the comparison challenge.
    if line.trim().is_empty() || sent.is_err() {
        let status = tokio::time::timeout(WAIT, joining.wait())
            .await
            .unwrap()
            .unwrap();
        panic!(
            "remote connect exited before comparison ({status}): {}",
            diagnostic.await.unwrap()
        );
    }
    let comparison = line
        .split_once("Comparison code ")
        .expect("remote connect did not print a comparison code")
        .1
        .split('.')
        .next()
        .unwrap();
    let mut client_details = String::new();
    tokio::time::timeout(WAIT, output.read_line(&mut client_details))
        .await
        .unwrap()
        .unwrap();
    assert!(client_details.contains("list, watch=") && client_details.contains("expires"));
    let mut candidate = String::new();
    tokio::time::timeout(WAIT, target_out.read_line(&mut candidate))
        .await
        .unwrap()
        .unwrap();
    assert!(
        candidate.contains("Candidate test-client") && candidate.contains("key "),
        "{candidate}"
    );
    let mut command = String::new();
    tokio::time::timeout(WAIT, target_out.read_line(&mut command))
        .await
        .unwrap()
        .unwrap();
    let command = command.trim();
    let request = command
        .strip_prefix("sudo -k /usr/local/libexec/senate-remote-admin enroll ")
        .unwrap();
    let devices: Vec<Device> = control(target, Control::Devices).await;
    assert!(
        !devices
            .iter()
            .any(|device| candidate.contains(&device.id[..16]))
    );
    assert!(
        authorize_isolated_test(&target.paths, &["enroll".into(), request.into()], "wrong")
            .is_err()
    );
    let approval = admin(target, &["enroll", request], comparison);
    assert!(approval.contains("test-client") && approval.contains("attach="));
    let compact = comparison.replace('-', "");
    for displayed in [&approval, &candidate] {
        assert!(!displayed.contains(comparison));
        assert!(!displayed.contains(&compact));
        assert!(!displayed.as_bytes().windows(20).any(|window| {
            window
                .iter()
                .all(|byte| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(byte))
        }));
    }

    assert!(
        tokio::time::timeout(WAIT, pairing.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let status = tokio::time::timeout(WAIT, joining.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(
        status.success(),
        "remote connect failed ({status}): {}",
        diagnostic.await.unwrap()
    );
    let devices: Vec<Device> = control(target, Control::Devices).await;
    let device = devices
        .into_iter()
        .find(|device| candidate.contains(&device.id[..16]))
        .unwrap();
    (device, code)
}

/// Protocol v5: the Senate app's requests and streams from paired devices,
/// each tier behind its own grant, Speaker acts behind the device's user
/// verification too, and every write in the app audit.
async fn app_protocol(target: &Harness, client: &Harness, person: &Paths, session: &str) {
    let say = |body: &str| Request::Say {
        session: Default::default(),
        committee: Some(committee()),
        kind: ipc::SayKind::Note,
        to: Vec::new(),
        at: None,
        body: body.into(),
        thread: None,
        id: None,
    };
    pair(
        target,
        client,
        person,
        "reader",
        PairGrant {
            attach: false,
            watch: false,
            valid_secs: 60,
            app: &["--app-read"],
        },
    )
    .await;
    let reader = Client::open(&client.paths, &name("reader")).unwrap();
    let status = reader
        .app_call(&Request::Status, false, WAIT)
        .await
        .unwrap();
    assert!(status.ok, "{:?}", status.error);
    let sessions = reader
        .app_call(&Request::Sessions, false, WAIT)
        .await
        .unwrap();
    assert!(
        sessions.result.unwrap().to_string().contains(session),
        "the person's session listing"
    );
    let refused = reader.app_call(&say("from the reader"), false, WAIT).await;
    assert!(
        refused
            .unwrap_err()
            .to_string()
            .contains("no app_control grant"),
        "a read grant writes nothing"
    );
    for local_only in [
        Request::RemoteControl {
            command: Control::Devices,
        },
        Request::PruneHosts,
        Request::Inbox {
            session: ipc::SessionSelector {
                session_id: Some(session.into()),
                claude_pid: None,
            },
            committee: None,
            agent: None,
            all: false,
        },
    ] {
        let error = reader.app_call(&local_only, true, WAIT).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("not available from a paired device"),
            "{error}"
        );
    }
    // The v4 calls still work for a device paired with app grants only.
    assert_eq!(reader.list().await.unwrap().len(), 1);
    let mut watch = reader.app_stream(AppStream::Watch).await.unwrap();
    let mut first = String::new();
    tokio::time::timeout(WAIT, watch.read_line(&mut first))
        .await
        .unwrap()
        .unwrap();
    assert!(first.contains("\"watching\":true"), "{first}");
    let mut timeline = reader
        .app_stream(AppStream::Timeline {
            session_id: session.into(),
            after: 0,
        })
        .await
        .unwrap();
    let mut update = String::new();
    tokio::time::timeout(WAIT, timeline.read_line(&mut update))
        .await
        .unwrap()
        .unwrap();
    assert!(!update.trim().is_empty());
    drop((watch, timeline));

    pair(
        target,
        client,
        person,
        "phone",
        PairGrant {
            attach: false,
            watch: true,
            valid_secs: 60,
            app: &["--ios"],
        },
    )
    .await;
    let phone = Client::open(&client.paths, &name("phone")).unwrap();
    let posted = phone
        .app_call(&say("from the phone"), false, WAIT)
        .await
        .unwrap();
    assert!(posted.ok, "{:?}", posted.error);
    let unsafe_off = Request::SetUnsafeMode { enabled: false };
    let error = phone.app_call(&unsafe_off, true, WAIT).await.unwrap_err();
    assert!(
        error.to_string().contains("no app_speaker grant"),
        "{error}"
    );

    pair(
        target,
        client,
        person,
        "speaker",
        PairGrant {
            attach: false,
            watch: true,
            valid_secs: 60,
            app: &["--app-speaker"],
        },
    )
    .await;
    let speaker = Client::open(&client.paths, &name("speaker")).unwrap();
    let error = speaker
        .app_call(&unsafe_off, false, WAIT)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Face ID"), "{error}");
    let decided = speaker.app_call(&unsafe_off, true, WAIT).await.unwrap();
    assert!(decided.ok, "{:?}", decided.error);

    tokio::time::timeout(WAIT, async {
        loop {
            let audit = std::fs::read_to_string(target.paths.home().join("remote/audit-app.jsonl"))
                .unwrap_or_default();
            let records: Vec<serde_json::Value> = audit
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect();
            let seen = |kind: &str, scope: &str, verified: bool, outcome: &str| {
                records.iter().any(|record| {
                    record["kind"] == kind
                        && record["scope"] == scope
                        && record["user_verified"] == verified
                        && record["outcome"] == outcome
                })
            };
            if seen("say", "control", false, "ok")
                && seen("say", "control", false, "no_grant")
                && seen("remote_control", "none", true, "not_remote")
                && seen("set_unsafe_mode", "speaker", false, "unverified")
                && seen("set_unsafe_mode", "speaker", true, "no_grant")
                && seen("set_unsafe_mode", "speaker", true, "ok")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

async fn until(stream: &mut (impl AsyncRead + Unpin), needle: &[u8]) {
    tokio::time::timeout(WAIT, async {
        let mut bytes = Vec::new();
        while !bytes.windows(needle.len()).any(|part| part == needle) {
            let mut buf = [0u8; 1024];
            let len = stream.read(&mut buf).await.unwrap();
            assert!(len != 0, "stream ended before marker");
            bytes.extend_from_slice(&buf[..len]);
        }
    })
    .await
    .unwrap();
}

async fn closed(stream: &mut (impl AsyncRead + Unpin)) {
    tokio::time::timeout(WAIT, async {
        let mut buf = [0u8; 4096];
        while matches!(stream.read(&mut buf).await, Ok(1..)) {}
    })
    .await
    .unwrap();
}

async fn terminal(client: &Harness, args: &[&str], attach: bool) {
    let mut command = senate(client.paths.home());
    command.args(args);
    let (pty, pts) = pty_process::open().unwrap();
    pty.resize(pty_process::Size::new(24, 80)).unwrap();
    let mut child = pty_process::Command::from(command).spawn(pts).unwrap();
    let (mut output, mut input) = pty.into_split();
    if attach {
        until(&mut output, b"\x1b[c").await;
        input.write_all(b"\x1b[?0u\x1b[?62;22c").await.unwrap();
        until(&mut output, b"\x1b[=7u").await;
        input.write_all(b"remote keys \x1b[1;").await.unwrap();
        input.write_all(b"5:2A\r").await.unwrap();
        until(&mut output, b"got:remote keys \x1b[1;5:2A").await;
        input.write_all(b"\x1d").await.unwrap();
    } else {
        // Watch opens in Chat view on the session's tile (no sidebar at 80
        // columns); `t` shows its terminal.
        until(&mut output, b"refund-v2::main").await;
        input.write_all(b"t").await.unwrap();
        until(&mut output, b"terminal fixture").await;
        input.write_all(b"q").await.unwrap();
    }
    assert!(
        tokio::time::timeout(WAIT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[tokio::test]
#[ignore = "called by the isolated loopback test"]
async fn remote_test_child() {
    assert!(std::env::var_os(testenv::CONFINE_ENV).is_some());
    let mut target = Harness::with_committees(&["refund-v2"]).await;
    let recording = senate_bridge::notify::Recording::new();
    target.desktop = Some(senate_bridge::notify::Desktop::new(recording.clone()));
    let mut client = Harness::new().await;
    let project = target.workdir("project", None);
    let program = target.dir.path().join("fixture");
    let test = std::env::current_exe().unwrap();
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\nprintf '\\033[>7uterminal fixture\\r\\n'\n\
        while IFS= read -r line; do\n\
        if [ \"$line\" = guard ]; then\n\
          {test:?} --exact remote_machines::remote_agent_child --ignored > guard-result 2>&1 && touch guard-passed\n\
        else printf 'got:%s\\r\\n' \"$line\"; fi\n\
        done\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        target.paths.config(),
        format!(
            "[remote]\nexperimental = true\nlisten = \"127.0.0.1:0\"\n[companion]\nclaude_bin = {:?}\n",
            program.to_str().unwrap()
        ),
    )
    .unwrap();
    let valid_config = std::fs::read(target.paths.config()).unwrap();
    std::fs::write(target.paths.config(), "[remote]\nexperimental = \"bad\"\n").unwrap();
    target.start().await;
    let _: ipc::StatusReply = request(&target, &Request::Status).await;
    target.stop().await;
    std::fs::write(target.paths.config(), valid_config).unwrap();
    // The old local listener flag alone cannot enable machine access.
    target.start().await;
    let unauthorized = ipc::request::<String>(
        &target.socket(),
        &Request::RemoteControl {
            command: Control::PrepareEnroll,
        },
        WAIT,
        WAIT,
    )
    .await
    .unwrap_err();
    assert!(unauthorized.to_string().contains("disabled"));
    let enable: String = control(
        &target,
        Control::PrepareEnable {
            listen: "127.0.0.1:0".parse().unwrap(),
        },
    )
    .await;
    admin(&target, &["enable", &enable], "enable");
    target.stop().await;

    // A user-owned legacy registry is outside the authority store.
    std::fs::write(
        target.paths.home().join("remote/devices-v2.json"),
        "tampered user registry",
    )
    .unwrap();
    target.daemon = Some(
        start_with_host_binary(
            DaemonOptions {
                paths: target.paths.clone(),
                config: target.config.clone(),
                timing: fast_timing(),
                desktop: target.desktop.clone(),
            },
            BIN.into(),
        )
        .await
        .unwrap(),
    );
    // The CLI binary speaks its real wire protocol. In-process test clients
    // stand in for an external person because this test itself runs under
    // a coding session. Every hosted-agent refusal below uses the real socket.
    let person = Paths::new(target.dir.path().join("cli"));
    std::fs::create_dir(person.home()).unwrap();
    let forwarding = tokio::net::UnixListener::bind(person.socket()).unwrap();
    let target_socket = target.socket();
    let person_fixture = tokio::spawn(async move {
        while let Ok((mut client, _)) = forwarding.accept().await {
            let Ok(mut bridge) = tokio::net::UnixStream::connect(&target_socket).await else {
                break;
            };
            let _ = tokio::io::copy_bidirectional(&mut client, &mut bridge).await;
        }
    });
    client.start().await;
    let disabled = ipc::request::<String>(
        &client.socket(),
        &Request::RemoteControl {
            command: Control::Pair {
                scopes: Scopes {
                    watch: true,
                    attach: false,
                    ..Default::default()
                },
                valid_secs: Some(60),
            },
        },
        WAIT,
        WAIT,
    )
    .await
    .unwrap_err();
    assert!(disabled.to_string().contains("disabled"));

    let launched: SpawnReply = request(
        &target,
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
    let (device, used) = pair(
        &target,
        &client,
        &person,
        "target",
        PairGrant {
            attach: false,
            watch: true,
            valid_secs: 60,
            app: &[],
        },
    )
    .await;
    let remote = Client::open(&client.paths, &name("target")).unwrap();
    let rows = remote.list().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].label, "refund-v2::main");
    let session = rows[0].session.clone();
    assert_eq!(session, launched.session_id);
    client.server.state.inner.lock().unwrap().chair = Some((launched.senator.clone(), true));
    let role_elsewhere = senate(client.paths.home())
        .args(["attach", "refund-v2::chair"])
        .output()
        .await
        .unwrap();
    // The role's holder runs on the paired machine: attach goes there by
    // itself (and, with no terminal here, stops at needing one).
    assert!(!role_elsewhere.status.success());
    let said = String::from_utf8_lossy(&role_elsewhere.stderr);
    assert!(
        said.contains("Connecting to target") && !said.contains("--machine"),
        "{said}"
    );
    // `--local` never leaves this machine.
    let local_only = senate(client.paths.home())
        .args(["attach", "--local", "refund-v2::chair"])
        .output()
        .await
        .unwrap();
    assert!(!local_only.status.success());
    let said = String::from_utf8_lossy(&local_only.stderr);
    assert!(
        said.contains("has no Senate-owned session on this machine")
            && !said.contains("Connecting to"),
        "{said}"
    );
    pair(
        &target,
        &client,
        &person,
        "metadata",
        PairGrant {
            attach: false,
            watch: false,
            valid_secs: 60,
            app: &[],
        },
    )
    .await;
    let metadata = Client::open(&client.paths, &name("metadata")).unwrap();
    assert_eq!(metadata.list().await.unwrap().len(), 1);
    assert!(
        metadata
            .stream(session.clone(), false)
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("no watch grant")
    );
    assert!(
        metadata
            .app_call(&Request::Status, false, WAIT)
            .await
            .unwrap_err()
            .to_string()
            .contains("no app_read grant")
    );
    app_protocol(&target, &client, &person, &session).await;
    let mut input_watch = remote.stream(session.clone(), false).await.unwrap();
    until(&mut input_watch, b"terminal fixture").await;
    input_watch
        .write_all(b"unexpected watch input")
        .await
        .unwrap();
    closed(&mut input_watch).await;
    let mut viewer = remote.stream(session.clone(), false).await.unwrap();
    until(&mut viewer, b"terminal fixture").await;
    assert!(
        remote
            .stream(session.clone(), true)
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("no attach grant")
    );

    terminal(&client, &["watch", "--machine", "target"], false).await;
    let mut list = senate(client.paths.home());
    let result = list
        .args(["session", "list", "--all-machines"])
        .output()
        .await
        .unwrap();
    assert!(result.status.success());
    let listed = String::from_utf8(result.stdout).unwrap();
    assert!(
        listed.contains("local:") && listed.contains("target · refund-v2::main"),
        "{listed}"
    );

    let mut replay = senate(client.paths.home());
    replay
        .args([
            "setup",
            "remote",
            "connect",
            "replay",
            "--device",
            "test-client",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut replay = replay.spawn().unwrap();
    replay
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{used}\n").as_bytes())
        .await
        .unwrap();
    let result = tokio::time::timeout(WAIT, replay.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("pairing unavailable"));

    let machine_path = client.paths.home().join("remote/machines/target.json");
    let good = std::fs::read(&machine_path).unwrap();
    let mut wrong: serde_json::Value = serde_json::from_slice(&good).unwrap();
    wrong["host"] = wrong["identity"]["cert"].clone();
    std::fs::write(&machine_path, serde_json::to_vec(&wrong).unwrap()).unwrap();
    assert!(
        Client::open(&client.paths, &name("target"))
            .unwrap()
            .list()
            .await
            .is_err()
    );
    std::fs::write(&machine_path, &good).unwrap();

    let root = std::path::PathBuf::from(std::env::var_os(testenv::CONFINE_ENV).unwrap());
    let profile = root
        .join("authorization")
        .join(format!("{}.v3.json", senate_bridge::service::current_uid()));
    let older_profile = std::fs::read(&profile).unwrap();
    admin(&target, &["revoke", &device.id], "revoke");
    closed(&mut viewer).await;
    assert!(
        remote.list().await.is_err(),
        "revoked client key must fail a new handshake"
    );

    let (device, _) = pair(
        &target,
        &client,
        &person,
        "interactive",
        PairGrant {
            attach: true,
            watch: true,
            valid_secs: 60,
            app: &[],
        },
    )
    .await;
    let remote = Client::open(&client.paths, &name("interactive")).unwrap();
    terminal(
        &client,
        &["attach", "--machine", "interactive", "refund-v2::chair"],
        true,
    )
    .await;
    let mut attached = remote.stream(session.clone(), true).await.unwrap();
    assert_eq!(attached.read_u8().await.unwrap(), 4);
    attached.write_all(b"\x01\0\x18\0\x50").await.unwrap();
    let mut busy = remote.stream(session.clone(), true).await.unwrap();
    assert_eq!(busy.read_u8().await.unwrap(), 0);
    until(&mut attached, b"terminal fixture").await;
    attached.write_all(b"\x02\0\x06guard\r").await.unwrap();
    tokio::time::timeout(WAIT, async {
        while !project.join("guard-passed").exists() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|e| {
        panic!(
            "{e}: {:?}",
            std::fs::read_to_string(project.join("guard-result"))
        )
    });
    let audit_path = target.paths.home().join("remote/audit-important.jsonl");
    let audit_backup = audit_path.with_extension("saved");
    tokio::time::timeout(WAIT, async {
        loop {
            if std::fs::read_to_string(target.paths.home().join("remote/audit-attach.jsonl"))
                .is_ok_and(|log| log.contains("\"action\":\"attach\""))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    std::fs::rename(&audit_path, &audit_backup).unwrap();
    std::fs::create_dir(&audit_path).unwrap();
    admin(&target, &["revoke", &device.id], "revoke");
    closed(&mut attached).await;

    let (_, _) = pair(
        &target,
        &client,
        &person,
        "short-lived",
        PairGrant {
            attach: false,
            watch: true,
            valid_secs: 3,
            app: &[],
        },
    )
    .await;
    let short = Client::open(&client.paths, &name("short-lived")).unwrap();
    let mut watch = short.stream(session, false).await.unwrap();
    until(&mut watch, b"terminal fixture").await;
    closed(&mut watch).await;

    let mut list = senate(client.paths.home());
    let result = list
        .args(["session", "list", "--all-machines"])
        .output()
        .await
        .unwrap();
    assert!(result.status.success());
    let listed = String::from_utf8(result.stdout).unwrap();
    assert!(listed.contains("target:\n  unreachable"), "{listed}");

    let audit = std::fs::read_to_string(audit_backup).unwrap()
        + &std::fs::read_to_string(target.paths.home().join("remote/audit.jsonl")).unwrap()
        + &std::fs::read_to_string(target.paths.home().join("remote/audit-attach.jsonl")).unwrap();
    for action in [
        "pair",
        "connect",
        "list",
        "watch",
        "attach_denied",
        "attach",
        "revoke",
        "disconnect",
    ] {
        assert!(
            audit.contains(&format!("\"action\":\"{action}\"")),
            "{audit}"
        );
    }
    assert!(!audit.contains("enrollment_connect"), "{audit}");

    let latest_profile = std::fs::read(&profile).unwrap();
    std::fs::write(&profile, &older_profile).unwrap();
    tokio::time::timeout(WAIT, async {
        while metadata.list().await.is_ok() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let _: ipc::StatusReply = request(&target, &Request::Status).await;
    std::fs::write(&profile, &latest_profile).unwrap();
    tokio::time::timeout(WAIT, async {
        while metadata.list().await.is_err() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        remote.list().await.is_err(),
        "restoring current policy must not restore the revoked grant"
    );
    admin(&target, &["disable"], "disable");
    tokio::time::timeout(WAIT, async {
        while metadata.list().await.is_ok() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let _: ipc::StatusReply = request(&target, &Request::Status).await;
    tokio::time::timeout(WAIT, async {
        loop {
            let entries = recording.posted();
            if entries
                .iter()
                .any(|(_, body)| body.contains("listener was enabled"))
                && entries
                    .iter()
                    .any(|(_, body)| body.contains("device was enrolled"))
                && entries
                    .iter()
                    .any(|(_, body)| body.contains("listener was disabled"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    let status = senate(target.paths.home())
        .arg("status")
        .output()
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("remote listener was disabled"));
    let doctor = senate(target.paths.home())
        .args(["setup", "doctor", "--json"])
        .output()
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&doctor.stdout).contains("remote.last_administration"));
    // A trusted disable also advances the rollback floor.
    std::fs::write(&profile, latest_profile).unwrap();
    tokio::time::sleep(Duration::from_millis(550)).await;
    assert!(metadata.list().await.is_err());
    person_fixture.abort();
    client.stop().await;
    target.stop().await;
}

#[tokio::test]
#[ignore = "called from the hosted fixture's process tree"]
async fn remote_agent_child() {
    assert!(std::env::var_os(testenv::CONFINE_ENV).is_some());
    let paths = Paths::from_env().unwrap();
    for command in [
        Control::Pair {
            scopes: Scopes {
                watch: true,
                attach: true,
                ..Default::default()
            },
            valid_secs: Some(60),
        },
        Control::PrepareEnroll,
    ] {
        let result = ipc::request::<serde_json::Value>(
            &paths.socket(),
            &Request::RemoteControl { command },
            WAIT,
            WAIT,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(result, ipc::ClientError::Remote(error) if error.code == ipc::codes::NOT_A_PERSON && error.message.contains("process tree"))
        );
    }
}

/// A paired-machine fixture for a live check of the iOS app on the
/// simulator: an isolated daemon with its remote listener on loopback, a
/// hosted session, and a pairing offer with the iOS grant (Speaker
/// included) whose enrollment it approves itself. It writes the pairing
/// code to `$SENATE_IOS_FIXTURE_DIR/code` and serves for
/// `$SENATE_IOS_FIXTURE_SECS` (default 300) seconds.
#[tokio::test]
#[ignore = "a live check's machine; run by hand (apps/ios/README.md)"]
async fn ios_fixture() {
    let out = std::env::var("SENATE_IOS_FIXTURE_DIR").expect("SENATE_IOS_FIXTURE_DIR");
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    child.args([
        "--exact",
        "remote_machines::ios_fixture_child",
        "--ignored",
        "--nocapture",
    ]);
    testenv::isolate_async(&mut child, temp.path());
    child
        .env("TMPDIR", temp.path())
        .env("SENATE_IOS_FIXTURE_DIR", out)
        .kill_on_drop(true);
    assert!(child.status().await.unwrap().success());
}

#[tokio::test]
#[ignore = "called by ios_fixture"]
async fn ios_fixture_child() {
    use base64::Engine;
    assert!(std::env::var_os(testenv::CONFINE_ENV).is_some());
    let out = std::path::PathBuf::from(std::env::var("SENATE_IOS_FIXTURE_DIR").unwrap());
    let secs: u64 = std::env::var("SENATE_IOS_FIXTURE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let mut target = Harness::with_committees(&["refund-v2"]).await;
    let project = target.workdir("project", None);
    let program = target.dir.path().join("fixture");
    std::fs::write(
        &program,
        "#!/bin/sh\nprintf 'terminal fixture on the Mac\\r\\n'\n\
         while IFS= read -r line; do printf 'got:%s\\r\\n' \"$line\"; done\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        target.paths.config(),
        format!(
            "[remote]\nexperimental = true\nlisten = \"127.0.0.1:0\"\n[companion]\nclaude_bin = {:?}\n",
            program.to_str().unwrap()
        ),
    )
    .unwrap();
    target.start().await;
    let enable: String = control(
        &target,
        Control::PrepareEnable {
            listen: "127.0.0.1:0".parse().unwrap(),
        },
    )
    .await;
    admin(&target, &["enable", &enable], "enable");
    target.stop().await;
    target.daemon = Some(
        start_with_host_binary(
            DaemonOptions {
                paths: target.paths.clone(),
                config: target.config.clone(),
                timing: fast_timing(),
                desktop: target.desktop.clone(),
            },
            BIN.into(),
        )
        .await
        .unwrap(),
    );
    let _: SpawnReply = request(
        &target,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Claude),
            profile: None,
            committee: committee(),
            alias: Some(path("main")),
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
    let code: String = control(
        &target,
        Control::Pair {
            scopes: Scopes {
                watch: true,
                attach: true,
                app_read: true,
                app_control: true,
                app_speaker: true,
                node: false,
            },
            valid_secs: Some(3600),
        },
    )
    .await;
    std::fs::write(
        out.join("code"),
        format!("{}{code}", senate_bridge::remote::PAIRING_LINK),
    )
    .unwrap();
    println!("ios fixture: pairing code written; waiting for the device");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    let enrolled = loop {
        assert!(tokio::time::Instant::now() < deadline, "no device paired");
        if let Ok(request) = ipc::request::<String>(
            &target.socket(),
            &Request::RemoteControl {
                command: Control::PrepareEnroll,
            },
            WAIT,
            WAIT,
        )
        .await
        {
            break request;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    // The administrator's step, with the comparison code computed here
    // rather than read off the device.
    let decoded: serde_json::Value = serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&enrolled)
            .unwrap(),
    )
    .unwrap();
    let device: Device = serde_json::from_value(decoded["request"]["device"].clone()).unwrap();
    let host_pin = decoded["request"]["policy"]["listener"]["host_pin"]
        .as_str()
        .unwrap()
        .to_owned();
    let comparison = senate_remote_admin::comparison(&host_pin, &device).unwrap();
    admin(&target, &["enroll", &enrolled], &comparison);
    println!("ios fixture: paired {}", device.name);
    std::fs::write(out.join("paired"), &device.name).unwrap();
    tokio::time::sleep_until(deadline).await;
    target.stop().await;
}
