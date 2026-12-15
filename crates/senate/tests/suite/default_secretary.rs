//! The machine's default secretary: ensured on the person's ask, never
//! duplicated, resumed, restored, refused when stopped on purpose or when
//! another seat holds its alias.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use common::{FakeServer, Harness, RECORD_HOSTED_ARGV, fast_timing, path};
use senate_bridge::daemon::{DaemonOptions, start_with_host_binary};
use senate_bridge::ipc::{
    self, DefaultSecretary, DefaultSecretaryState, EnsureAction, HostedRuntime, Request, SpawnReply,
};
use senate_core::{CommitteeId, SenatorId};

const BIN: &str = env!("CARGO_BIN_EXE_senate");
const TIMEOUT: Duration = Duration::from_secs(10);

/// alice's machine, where alice is the Speaker; Claude Code is a fixture.
async fn machine() -> Harness {
    machine_presided_by("senator::alice", None).await
}

/// A machine whose Senate's Speaker is `speaker` (a senator id: with a
/// path, a senator of the Senate above), registered under `parent` when
/// given: that server is its uplink.
async fn machine_presided_by(speaker: &str, parent: Option<&FakeServer>) -> Harness {
    let mut h = Harness::new().await;
    h.config.hosted_session_limit = Some(4);
    h.dir = tempfile::tempdir_in("/tmp").unwrap();
    h.paths = senate_bridge::Paths::new(h.dir.path().join("senate"));
    h.paths.ensure_home().unwrap();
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
    h.server
        .state
        .inner
        .lock()
        .unwrap()
        .roster
        .name_speaker(Some(senate_core::SpeakerName::id(
            speaker.parse::<SenatorId>().unwrap(),
        )))
        .unwrap();
    if let Some(parent) = parent {
        h.server.state.inner.lock().unwrap().parent = Some("acme".parse().unwrap());
        h.config.uplink = Some(senate_bridge::config::Uplink {
            url: parent.url.clone(),
            token: "tok-alice".into(),
        });
    }
    start_machine_daemon(&mut h).await;
    h
}

async fn start_machine_daemon(h: &mut Harness) {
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

async fn refused(h: &Harness, request: &Request) -> String {
    match ipc::request::<serde_json::Value>(&h.socket(), request, TIMEOUT, TIMEOUT).await {
        Err(ipc::ClientError::Remote(error)) => error.message,
        other => panic!("{request:?}: expected a refusal, got {other:?}"),
    }
}

fn office() -> CommitteeId {
    CommitteeId::new("office").unwrap()
}

async fn wait_for_state(h: &Harness, expected: DefaultSecretaryState) -> DefaultSecretary {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let secretary: DefaultSecretary = call(h, &Request::DefaultSecretary).await;
            if secretary.state == expected {
                return secretary;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("secretary did not reach {expected:?}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_boot_restores_a_resident_secretary() {
    use DefaultSecretaryState::*;
    let mut h = machine().await;
    assert_eq!(wait_for_state(&h, NotRecorded).await.senator, None);
    let secretary: DefaultSecretary = call(&h, &Request::EnsureSecretary).await;
    let senator = secretary.senator.unwrap();
    let _: serde_json::Value = call(
        &h,
        &Request::Pause {
            senator: senator.clone().into(),
            force: true,
            timeout_secs: Some(1),
        },
    )
    .await;
    wait_for_state(&h, Paused).await;
    h.stop().await;
    start_machine_daemon(&mut h).await;
    assert_eq!(
        wait_for_state(&h, Running).await.senator,
        Some(senator.clone())
    );

    senate_bridge::host::kill_all(&h.paths);
    wait_for_state(&h, Ended).await;
    h.stop().await;
    start_machine_daemon(&mut h).await;
    assert_eq!(
        wait_for_state(&h, Running).await.senator,
        Some(senator.clone())
    );

    let _: serde_json::Value = call(
        &h,
        &Request::Stop {
            session: Default::default(),
            senator: senator.into(),
            cleanup_worktree: false,
            force: true,
        },
    )
    .await;
    h.stop().await;
    start_machine_daemon(&mut h).await;
    wait_for_state(&h, Stopped).await;
    assert!(
        refused(&h, &Request::EnsureSecretary)
            .await
            .contains("stopped on purpose")
    );
    h.stop().await;
}

// Exercise the real CLI against a disposable IPC listener. The in-process
// daemon treats the CLI child as a descendant and refuses its person writes.
#[tokio::test]
async fn headless_secretary_streams_progress_and_continues_its_thread() {
    use senate_core::{Address, Kind, NewEvent, Seq, StatusPayload, StatusState, meta};
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    async fn exchange(listener: &UnixListener, reply: impl FnOnce(Request) -> ipc::Reply) {
        tokio::time::timeout(TIMEOUT, async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            let response = reply(serde_json::from_str(&line).unwrap());
            let mut wire = serde_json::to_vec(&response).unwrap();
            wire.push(b'\n');
            socket.write_all(&wire).await.unwrap();
        })
        .await
        .expect("the CLI made its next IPC call");
    }

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let paths = senate_bridge::Paths::new(dir.path());
    let listener = UnixListener::bind(paths.socket()).unwrap();
    let name = path("fixture-secretary");
    let secretary = Address::senator(&name);
    let root = Seq(10);
    let mut events = Vec::new();
    for (seq, thread, prompt, answer) in [
        (root, None, "First prompt", "First answer"),
        (Seq(13), Some(root), "Next prompt", "Next answer"),
    ] {
        let mut cmd = tokio::process::Command::new(BIN);
        senate_bridge::testenv::isolate_async(&mut cmd, dir.path());
        cmd.current_dir(dir.path())
            .env("SENATE_HOME", paths.home())
            .arg("secretary")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        if let Some(thread) = thread {
            cmd.args(["--thread", &thread.to_string()]);
        }
        let mut child = cmd.arg("-").spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(prompt.as_bytes())
            .await
            .unwrap();
        exchange(&listener, |request| {
            assert!(matches!(request, Request::EnsureSecretary));
            ipc::Reply::ok(&DefaultSecretary {
                committee: office(),
                alias: path("secretary"),
                senator: Some(name.clone()),
                state: DefaultSecretaryState::Running,
                action: Some(EnsureAction::AlreadyRunning),
            })
        })
        .await;
        exchange(&listener, |request| {
            let Request::Say {
                committee,
                thread: posted_to,
                to,
                body,
                kind: ipc::SayKind::Request,
                ..
            } = request
            else {
                panic!("expected the prompt: {request:?}");
            };
            assert_eq!(committee, Some(office()));
            assert_eq!(posted_to, thread);
            assert_eq!(to.as_slice(), std::slice::from_ref(&secretary));
            assert!(body.starts_with("Context: cwd=\""));
            assert!(body.contains(&dir.path().canonicalize().unwrap().display().to_string()));
            assert!(body.ends_with(prompt));
            ipc::Reply::ok(&ipc::Posted {
                committee: office(),
                seq,
                thread,
                to,
                duplicate: false,
                intended: None,
                notes: Vec::new(),
                unseen_escalation: None,
            })
        })
        .await;

        let mut progress = StatusPayload::new(StatusState::Processing);
        progress.phase = Some("Reading workspace".into());
        events.push(
            NewEvent::new(office(), Kind::Status, secretary.clone(), "")
                .in_thread(root)
                .with_meta(meta::STATUS, progress.value())
                .into_event(Seq(seq.0 + 1), chrono::Utc::now()),
        );
        let thread_reply = |request| {
            let Request::Thread {
                committee, thread, ..
            } = request
            else {
                panic!("expected a thread poll: {request:?}");
            };
            assert_eq!(committee, Some(office()));
            assert_eq!(thread, seq);
            ipc::Reply::ok(&ipc::ThreadReply {
                committee: office(),
                root,
                events: events.clone(),
            })
        };
        exchange(&listener, thread_reply).await;
        let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        tokio::time::timeout(TIMEOUT, async {
            loop {
                let line = stderr
                    .next_line()
                    .await
                    .unwrap()
                    .expect("progress on stderr");
                if line.contains("Reading workspace") {
                    break;
                }
            }
        })
        .await
        .unwrap();

        events.push(
            NewEvent::new(office(), Kind::Answer, secretary.clone(), answer)
                .in_thread(root)
                .into_event(Seq(seq.0 + 2), chrono::Utc::now()),
        );
        exchange(&listener, |request| {
            assert!(matches!(request, Request::Thread { thread, .. } if thread == seq));
            ipc::Reply::ok(&ipc::ThreadReply {
                committee: office(),
                root,
                events: events.clone(),
            })
        })
        .await;
        let output = tokio::time::timeout(TIMEOUT, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("{answer}\n")
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_default_secretary_is_started_once_and_brought_back_as_it_was_left() {
    let mut h = machine().await;
    let before: DefaultSecretary = call(&h, &Request::DefaultSecretary).await;
    assert_eq!(before.state, DefaultSecretaryState::NotRecorded);
    assert!(before.senator.is_none());

    // The first ask: `office` opened, the secretary started on the desk in
    // a directory Senate owns, its brief sent as its first request.
    let started: DefaultSecretary = call(&h, &Request::EnsureSecretary).await;
    assert_eq!(started.action, Some(EnsureAction::Started));
    assert_eq!(started.state, DefaultSecretaryState::Running);
    let senator = started.senator.clone().unwrap();
    {
        let server = h.server.state.inner.lock().unwrap();
        assert_eq!(
            server.aliases.get(&office(), &path("secretary")),
            Some(&senator)
        );
        let desk = server.roster.office().unwrap();
        assert!(desk.agent_workers().any(|w| w == &senator), "{desk:?}");
    }
    let brief = h
        .server
        .events("office")
        .into_iter()
        .find(|e| {
            e.kind == senate_core::Kind::Request
                && e.to.iter().any(|a| a.as_senator() == Some(&senator))
        })
        .expect("its brief");
    assert!(brief.body.contains("open_committee"), "{}", brief.body);
    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(
        rows.rows[0].dir,
        h.paths.home().join("secretary").canonicalize().unwrap()
    );

    // Asked again: nothing new.
    let again: DefaultSecretary = call(&h, &Request::EnsureSecretary).await;
    assert_eq!(again.action, Some(EnsureAction::AlreadyRunning));
    assert_eq!(again.senator.as_ref(), Some(&senator));
    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(rows.rows.len(), 1, "never two");

    // Paused: the next ask resumes it.
    let _: serde_json::Value = call(
        &h,
        &Request::Pause {
            senator: senator.clone().into(),
            force: true,
            timeout_secs: Some(1),
        },
    )
    .await;
    let paused: DefaultSecretary = call(&h, &Request::DefaultSecretary).await;
    assert_eq!(paused.state, DefaultSecretaryState::Paused);
    let resumed: DefaultSecretary = call(&h, &Request::EnsureSecretary).await;
    assert_eq!(resumed.action, Some(EnsureAction::Resumed));

    // Stopped on purpose: refused, saying how to bring it back.
    let _: serde_json::Value = call(
        &h,
        &Request::Stop {
            session: Default::default(),
            senator: senator.clone().into(),
            cleanup_worktree: false,
            force: true,
        },
    )
    .await;
    let stopped: DefaultSecretary = call(&h, &Request::DefaultSecretary).await;
    assert_eq!(stopped.state, DefaultSecretaryState::Stopped);
    let message = refused(&h, &Request::EnsureSecretary).await;
    assert!(
        message.contains("stopped on purpose")
            && message.contains("senate session resume office::secretary"),
        "{message}"
    );

    // Restored by hand, then its terminal ends unasked (a restart): the
    // next ask restores it.
    let _: SpawnReply = call(
        &h,
        &Request::Restore {
            session: Default::default(),
            senator: senator.clone().into(),
            model: Default::default(),
        },
    )
    .await;
    senate_bridge::host::kill_all(&h.paths);
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        let state: DefaultSecretary = call(&h, &Request::DefaultSecretary).await;
        if state.state == DefaultSecretaryState::Ended {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "still {:?}",
            state.state
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let restored: DefaultSecretary = call(&h, &Request::EnsureSecretary).await;
    assert_eq!(restored.action, Some(EnsureAction::Restored));
    assert_eq!(restored.senator.as_ref(), Some(&senator));
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_seat_aliased_secretary_is_never_taken_over() {
    let mut h = machine().await;
    let _: serde_json::Value = call(
        &h,
        &Request::OpenCommittee {
            committee: office(),
            private: false,
        },
    )
    .await;
    let _: SpawnReply = call(
        &h,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Claude),
            profile: None,
            committee: office(),
            alias: Some(path("secretary")),
            duty: None,
            cwd: h.dir.path().to_path_buf().into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
            machine: None,
        },
    )
    .await;
    let message = refused(&h, &Request::EnsureSecretary).await;
    assert!(
        message.contains("office::secretary is already the alias of")
            && message.contains("will not take it over"),
        "{message}"
    );
    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(rows.rows.len(), 1, "nothing started");
    h.stop().await;
}

fn as_session(
    rows: &ipc::SessionsReply,
    senator: &senate_core::SenatorName,
) -> ipc::SessionSelector {
    let row = rows
        .rows
        .iter()
        .find(|row| &row.primary == senator)
        .expect("its session");
    ipc::SessionSelector {
        session_id: Some(row.session_id.clone()),
        claude_pid: None,
    }
}

fn open(session: ipc::SessionSelector, committee: &str, cwd: &std::path::Path) -> Request {
    Request::DeskOpenCommittee {
        session,
        committee: CommitteeId::new(committee).unwrap(),
        cwd: cwd.to_path_buf(),
        runtime: Some(HostedRuntime::Claude),
        profile: None,
        alias: Some(path("main")),
        duty: None,
        prompt: Some("Fix the refund rounding bug; report to the secretary.".into()),
        model: Default::default(),
    }
}

/// `open_committee`: only a desk worker; refused for a committee the
/// office did not open; a failed chair is finished by calling again, with
/// one opening note; a chair is never replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_desk_opens_a_committee_and_a_retry_finishes_it() {
    let mut h = machine().await;
    let secretary: DefaultSecretary = call(&h, &Request::EnsureSecretary).await;
    let secretary = secretary.senator.unwrap();
    // A chair and a member of refund-v2, for the refusals.
    let spawn = |chair: bool, alias: &str| Request::Spawn {
        remote_caller: None,
        attempt_id: None,
        session: Default::default(),
        runtime: Some(HostedRuntime::Claude),
        profile: None,
        committee: common::committee(),
        alias: Some(path(alias)),
        duty: None,
        cwd: h.dir.path().to_path_buf().into(),
        chair,
        secretary: false,
        prompt: None,
        model: Default::default(),
        machine: None,
    };
    let chair: SpawnReply = call(&h, &spawn(true, "lead")).await;
    let member: SpawnReply = call(&h, &spawn(false, "helper")).await;
    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    let project = h.dir.path().join("ledger");

    for who in [&chair.senator, &member.senator] {
        let message = match ipc::request::<serde_json::Value>(
            &h.socket(),
            &open(as_session(&rows, who), "ledger-fix", &project),
            TIMEOUT,
            TIMEOUT,
        )
        .await
        {
            Err(ipc::ClientError::Remote(error)) => {
                assert!(
                    [ipc::codes::NOT_PRESIDING, ipc::codes::NOT_CHAIRING]
                        .contains(&error.code.as_str()),
                    "{who}: {error:?}"
                );
                error.message
            }
            other => panic!("{who}: expected a refusal, got {other:?}"),
        };
        assert!(!message.is_empty());
    }
    assert!(h.server.events("ledger-fix").is_empty(), "nothing opened");
    // This test server keeps one chair for all committees: forget refund-v2's.
    h.server.state.inner.lock().unwrap().chair = None;

    let desk = as_session(&rows, &secretary);
    // A committee the office did not open.
    let message = refused(&h, &open(desk.clone(), "refund-v2", &project)).await;
    assert!(
        message.contains("add a chair or members to it with `spawn`"),
        "{message}"
    );

    // The project directory does not exist yet: opened, chair not started.
    let message = refused(&h, &open(desk.clone(), "ledger-fix", &project)).await;
    assert!(
        message.contains("committee ledger-fix is open, but its chair did not start")
            && message.contains("Call open_committee again"),
        "{message}"
    );
    let opening = h.server.events("ledger-fix");
    assert_eq!(opening.len(), 1);
    assert_eq!(
        opening[0].meta.get(senate_core::meta::ACTED_BY),
        Some(&serde_json::json!(secretary)),
        "recorded as the secretary acting for the office"
    );
    assert_eq!(opening[0].from, senate_core::Address::Speaker);

    // Called again once the directory is there: no second note, a chair.
    std::fs::create_dir_all(&project).unwrap();
    let done: ipc::DeskOpenReply = call(&h, &open(desk.clone(), "ledger-fix", &project)).await;
    assert_eq!(done.opened, None);
    let started = done.chair.expect("the chair started");
    let notes = h
        .server
        .events("ledger-fix")
        .into_iter()
        .filter(|e| e.id == opening[0].id)
        .count();
    assert_eq!(notes, 1, "opened once");
    assert_eq!(
        h.server
            .state
            .inner
            .lock()
            .unwrap()
            .chair
            .as_ref()
            .map(|(c, _)| c),
        Some(&started.senator),
    );
    let brief = h
        .server
        .events("ledger-fix")
        .into_iter()
        .find(|e| e.kind == senate_core::Kind::Request)
        .expect("the chair's first request");
    assert!(brief.body.contains("refund rounding"));

    // The chair's session launched but its appointment never reached the
    // server: called again, the same spawn attempt finds that session (no
    // second one) and the appointment is made.
    h.server.state.inner.lock().unwrap().chair = None;
    let confirmed: ipc::DeskOpenReply = call(&h, &open(desk.clone(), "ledger-fix", &project)).await;
    assert_eq!(
        confirmed.chair.as_ref().map(|c| &c.senator),
        Some(&started.senator),
        "the same session"
    );
    assert_eq!(
        h.server
            .state
            .inner
            .lock()
            .unwrap()
            .chair
            .as_ref()
            .map(|(c, _)| c),
        Some(&started.senator),
    );
    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(rows.rows.len(), 4, "no second chair session");

    // Again: the chair stands; nothing new starts.
    let again: ipc::DeskOpenReply = call(&h, &open(desk, "ledger-fix", &project)).await;
    assert!(again.chair.is_none());
    assert_eq!(again.existing_chair.as_ref(), Some(&started.senator));
    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert_eq!(rows.rows.len(), 4, "secretary, lead, helper, main");
    h.stop().await;
}

/// An agent cannot start the default secretary: `senate secretary ask` from
/// inside a hosted session's process tree is refused, and nothing starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_cannot_start_the_default_secretary() {
    let mut h = machine().await;
    let project = h.dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    // The hosted TUI itself asks, as an agent would from a tool.
    std::fs::write(
        h.dir.path().join("fixture-claude"),
        format!(
            "#!/bin/sh\n{RECORD_HOSTED_ARGV}\n\
             while [ ! -e .go ]; do sleep 0.05; done\n\
             {BIN:?} secretary ask 'open a committee' > .guard.tmp 2>&1; echo \"exit $?\" >> .guard.tmp; mv .guard.tmp .guard\n\
             {BIN:?} schedule run nightly > .schedule.tmp 2>&1; echo \"exit $?\" >> .schedule.tmp; mv .schedule.tmp .schedule\n\
             {BIN:?} observe token list > .observe.tmp 2>&1; echo \"exit $?\" >> .observe.tmp; mv .observe.tmp .observe\n\
             while IFS= read -r line; do :; done\n"
        ),
    )
    .unwrap();
    let _: SpawnReply = call(
        &h,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Claude),
            profile: None,
            committee: common::committee(),
            alias: Some(path("worker")),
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
    std::fs::write(project.join(".go"), "").unwrap();
    let out = common::eventually("the TUI's ask came back", TIMEOUT, || {
        std::fs::read_to_string(project.join(".guard")).ok()
    })
    .await;
    assert!(out.contains("exit 5"), "{out}");
    assert!(
        out.contains("inside the process tree of")
            && out.contains("Only the person starts the default secretary"),
        "{out}"
    );
    let schedule = common::eventually("the hosted schedule command came back", TIMEOUT, || {
        std::fs::read_to_string(project.join(".schedule")).ok()
    })
    .await;
    assert!(
        schedule.contains("exit 5") && schedule.contains("inside the process tree of"),
        "{schedule}"
    );
    let observe = common::eventually("the hosted observe command came back", TIMEOUT, || {
        std::fs::read_to_string(project.join(".observe")).ok()
    })
    .await;
    assert!(
        observe.contains("exit 5")
            && observe.contains("inside the process tree of")
            && observe.contains("Manage Observe grants"),
        "{observe}"
    );
    let state: DefaultSecretary = call(&h, &Request::DefaultSecretary).await;
    assert_eq!(state.state, DefaultSecretaryState::NotRecorded);
    h.stop().await;
}

/// A machine's Senate registered as a child, presided over by its person as
/// a senator of the Senate above: its desk is kept here, under the person's
/// handle, and the default secretary works it. Nothing of it is written to
/// the Senate above.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_presided_over_by_its_person_keeps_its_own_desk() {
    let parent = FakeServer::start(&[("tok-alice", "alice")], &["refund-v2"]).await;
    let mut h = machine_presided_by("/acme::senator::alice", Some(&parent)).await;
    let office = h
        .server
        .state
        .inner
        .lock()
        .unwrap()
        .roster
        .office()
        .unwrap();
    assert_eq!(office.kind, senate_core::SenatorKind::Person);
    assert_eq!(
        office.speaker_here(),
        None,
        "the Speaker is the parent's senator"
    );

    let started: DefaultSecretary = call(&h, &Request::EnsureSecretary).await;
    assert_eq!(started.action, Some(EnsureAction::Started));
    let senator = started.senator.clone().unwrap();
    {
        let child = h.server.state.inner.lock().unwrap();
        assert_eq!(
            child.secretaries.get(&path("alice")),
            Some(&vec![senator.clone()])
        );
        assert!(
            child
                .roster
                .office()
                .unwrap()
                .agent_workers()
                .any(|w| w == &senator)
        );
    }
    // The desk lists it, as this Senate's desk.
    let desk: ipc::DeskReply = call(&h, &Request::Desk { set: None }).await;
    assert_eq!(desk.speaker, path("alice"));
    assert_eq!(desk.secretaries, std::slice::from_ref(&senator));
    // Asked again: the same one.
    let again: DefaultSecretary = call(&h, &Request::EnsureSecretary).await;
    assert_eq!(again.action, Some(EnsureAction::AlreadyRunning));
    // What `senate secretary ask` sends after the ensure: a request to it.
    let sent = senate_bridge::speak::send(
        &h.socket(),
        CommitteeId::new("office").unwrap(),
        ipc::SayKind::Request,
        senator.as_str(),
        "Make agy the chair of ibot".into(),
    )
    .await
    .unwrap();
    assert_eq!(sent.posted.committee, CommitteeId::new("office").unwrap());
    let asked = h.server.last_event("office");
    assert_eq!(asked.body, "Make agy the chair of ibot");
    assert!(
        asked.to.iter().any(|a| a.as_senator() == Some(&senator)),
        "{:?}",
        asked.to
    );

    // Its desk tools act for this Senate's office: it opens a committee
    // for a project here.
    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    let project = h.dir.path().join("ibot");
    std::fs::create_dir_all(&project).unwrap();
    let opened: ipc::DeskOpenReply =
        call(&h, &open(as_session(&rows, &senator), "ibot", &project)).await;
    assert!(
        opened.opened.is_some() && opened.chair.is_some(),
        "{opened:?}"
    );
    assert_eq!(
        h.server.events("ibot")[0].from,
        senate_core::Address::Speaker
    );

    // Nothing crossed upward: no desk change, no event in the Senate above.
    {
        let above = parent.state.inner.lock().unwrap();
        assert!(above.secretaries.is_empty(), "{:?}", above.secretaries);
        assert!(
            above.events.values().all(Vec::is_empty),
            "{:?}",
            above.events.keys().collect::<Vec<_>>()
        );
    }
    h.stop().await;
}

/// A child whose Speaker is an agent of the Senate above has no desk here:
/// the default secretary and a desk appointment are refused, saying where
/// that desk is kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_presided_over_by_an_agent_above_has_no_desk_here() {
    let parent = FakeServer::start(&[("tok-alice", "alice")], &["refund-v2"]).await;
    let mut h = machine_presided_by("/acme::senator::claude-up", Some(&parent)).await;
    let message = refused(&h, &Request::EnsureSecretary).await;
    assert!(
        message.contains("[/acme::senator::claude-up], is an agent of the Senate /acme")
            && message.contains("appoint its secretaries there"),
        "{message}"
    );
    let message = refused(&h, &Request::Desk { set: None }).await;
    assert!(
        message.contains("is an agent of the Senate /acme"),
        "{message}"
    );
    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    assert!(rows.rows.is_empty(), "nothing started");
    h.stop().await;
}

/// `senate senator chair`: the person names a chair (the server's own check
/// decides who may); from inside a coding session it is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_person_names_a_chair_and_an_agent_cannot_in_their_name() {
    let mut h = machine().await;
    let project = h.dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let worker: SpawnReply = call(
        &h,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Claude),
            profile: None,
            committee: common::committee(),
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
    let info: senate_core::api::ChairInfo = call(
        &h,
        &Request::SetChair {
            session: Default::default(),
            committee: Some(common::committee()),
            senator: worker.senator.clone(),
        },
    )
    .await;
    assert_eq!(info.chair.as_ref(), Some(&worker.senator));

    // The same, typed by an agent in its terminal.
    std::fs::write(
        h.dir.path().join("fixture-claude"),
        format!(
            "#!/bin/sh\n{RECORD_HOSTED_ARGV}\n\
             while [ ! -e .go ]; do sleep 0.05; done\n\
             {BIN:?} senator chair {} --committee refund-v2 > .guard.tmp 2>&1; echo \"exit $?\" >> .guard.tmp; mv .guard.tmp .guard\n\
             while IFS= read -r line; do :; done\n",
            worker.senator
        ),
    )
    .unwrap();
    let agent_dir = h.dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let _: SpawnReply = call(
        &h,
        &Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime: Some(HostedRuntime::Claude),
            profile: None,
            committee: common::committee(),
            alias: Some(path("other")),
            duty: None,
            cwd: agent_dir.clone().into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: Default::default(),
            machine: None,
        },
    )
    .await;
    std::fs::write(agent_dir.join(".go"), "").unwrap();
    let out = common::eventually("the TUI's chair command came back", TIMEOUT, || {
        std::fs::read_to_string(agent_dir.join(".guard")).ok()
    })
    .await;
    assert!(out.contains("exit 5"), "{out}");
    assert!(
        out.contains("inside the process tree of") && out.contains("senate senator chair"),
        "{out}"
    );
    h.stop().await;
}

/// The desk carries out "make X the chair, alias it main, drop the old
/// chair" with its own tools: speaker_chair, speaker_alias,
/// speaker_unseat. A member cannot; nor can an agent typing the person's
/// commands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_desk_names_and_unseats_with_its_own_tools() {
    let mut h = machine().await;
    let secretary: DefaultSecretary = call(&h, &Request::EnsureSecretary).await;
    let secretary = secretary.senator.unwrap();
    let spawn = |alias: &str, dir: std::path::PathBuf| Request::Spawn {
        remote_caller: None,
        attempt_id: None,
        session: Default::default(),
        runtime: Some(HostedRuntime::Claude),
        profile: None,
        committee: common::committee(),
        alias: Some(path(alias)),
        duty: None,
        cwd: dir.into(),
        chair: false,
        secretary: false,
        prompt: None,
        model: Default::default(),
        machine: None,
    };
    let old_chair: SpawnReply = call(&h, &spawn("old", h.dir.path().to_path_buf())).await;
    let next: SpawnReply = call(&h, &spawn("agy", h.dir.path().to_path_buf())).await;
    let rows: ipc::SessionsReply = call(&h, &Request::Sessions).await;
    let desk = as_session(&rows, &secretary);

    let named: serde_json::Value = call(
        &h,
        &Request::SpeakerAlias {
            session: desk.clone(),
            committee: common::committee(),
            senator: next.senator.clone(),
            alias: path("main"),
        },
    )
    .await;
    assert_eq!(named["alias"], "main");
    assert_eq!(
        h.server
            .state
            .inner
            .lock()
            .unwrap()
            .aliases
            .get(&common::committee(), &path("main")),
        Some(&next.senator)
    );
    let unseated: senate_core::api::CommitteeSeatInfo = call(
        &h,
        &Request::SpeakerUnseat {
            session: desk,
            committee: common::committee(),
            senator: path("old"),
            id: None,
        },
    )
    .await;
    assert_eq!(
        unseated.senator, old_chair.senator,
        "the alias named its senator"
    );
    assert_eq!(unseated.action, senate_core::CommitteeSeatAction::Unseat);

    // A member is not the desk.
    let member = as_session(&rows, &next.senator);
    match ipc::request::<serde_json::Value>(
        &h.socket(),
        &Request::SpeakerAlias {
            session: member,
            committee: common::committee(),
            senator: next.senator.clone(),
            alias: path("boss"),
        },
        TIMEOUT,
        TIMEOUT,
    )
    .await
    {
        Err(ipc::ClientError::Remote(error)) => {
            assert_eq!(error.code, ipc::codes::NOT_PRESIDING, "{error:?}")
        }
        other => panic!("expected a refusal, got {other:?}"),
    }

    // An agent typing the person's seat-management command is refused.
    let agent_dir = h.dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        h.dir.path().join("fixture-claude"),
        format!(
            "#!/bin/sh\n{RECORD_HOSTED_ARGV}\n\
             while [ ! -e .go ]; do sleep 0.05; done\n\
             {BIN:?} senator unseat {} --committee refund-v2 > .guard.tmp 2>&1; echo \"exit $?\" >> .guard.tmp; mv .guard.tmp .guard\n\
             while IFS= read -r line; do :; done\n",
            next.senator
        ),
    )
    .unwrap();
    let _: SpawnReply = call(&h, &spawn("typist", agent_dir.clone())).await;
    std::fs::write(agent_dir.join(".go"), "").unwrap();
    let out = common::eventually("the person's unseat command came back", TIMEOUT, || {
        std::fs::read_to_string(agent_dir.join(".guard")).ok()
    })
    .await;
    assert!(out.contains("exit 5"), "{out}");
    assert!(
        out.contains("inside the process tree of") && out.contains("speaker(action=\"alias\")"),
        "{out}"
    );
    h.stop().await;
}

/// `senate committees archive`: refused while a hosted session on it runs
/// here; once archived it is gone from the roster and listed as archived,
/// spawns on it are refused naming `unarchive`, and unarchive restores it.
/// An agent cannot archive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_committee_is_archived_by_the_speaker_once_its_sessions_stop() {
    let mut h = machine().await;
    let project = h.dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let spawn = |alias: &str, dir: std::path::PathBuf| Request::Spawn {
        remote_caller: None,
        attempt_id: None,
        session: Default::default(),
        runtime: Some(HostedRuntime::Claude),
        profile: None,
        committee: common::committee(),
        alias: Some(path(alias)),
        duty: None,
        cwd: dir.into(),
        chair: false,
        secretary: false,
        prompt: None,
        model: Default::default(),
        machine: None,
    };
    let worker: SpawnReply = call(&h, &spawn("worker", project.clone())).await;
    let archive = |archived| Request::ArchiveCommittee {
        committee: common::committee(),
        archived,
        id: None,
    };
    let message = refused(&h, &archive(true)).await;
    assert!(
        message.contains("still has hosted sessions running")
            && message.contains("`senate session stop refund-v2::worker`"),
        "{message}"
    );
    let _: serde_json::Value = call(
        &h,
        &Request::Stop {
            session: Default::default(),
            senator: worker.senator.clone().into(),
            cleanup_worktree: false,
            force: true,
        },
    )
    .await;
    let info: senate_core::api::CommitteeArchiveInfo = call(&h, &archive(true)).await;
    assert!(info.archived && info.seq.is_some());
    let roster: Vec<ipc::RosterCommittee> = call(&h, &Request::Roster).await;
    assert!(roster.iter().all(|r| r.committee != common::committee()));
    let archived: Vec<CommitteeId> = call(&h, &Request::ArchivedCommittees).await;
    assert_eq!(archived, [common::committee()]);
    let message = refused(&h, &spawn("again", project.clone())).await;
    assert!(
        message
            .contains("committee refund-v2 is archived; `senate committees unarchive refund-v2`"),
        "{message}"
    );

    // An agent typing the command is refused, whatever it asks.
    let agent_dir = h.dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        h.dir.path().join("fixture-claude"),
        format!(
            "#!/bin/sh\n{RECORD_HOSTED_ARGV}\n\
             while [ ! -e .go ]; do sleep 0.05; done\n\
             {BIN:?} committees unarchive refund-v2 > .guard.tmp 2>&1; echo \"exit $?\" >> .guard.tmp; mv .guard.tmp .guard\n\
             while IFS= read -r line; do :; done\n"
        ),
    )
    .unwrap();
    let mut typist = spawn("typist", agent_dir.clone());
    if let Request::Spawn { committee, .. } = &mut typist {
        *committee = CommitteeId::new("other").unwrap();
    }
    let _: SpawnReply = call(&h, &typist).await;
    std::fs::write(agent_dir.join(".go"), "").unwrap();
    let out = common::eventually("the TUI's unarchive came back", TIMEOUT, || {
        std::fs::read_to_string(agent_dir.join(".guard")).ok()
    })
    .await;
    assert!(
        out.contains("exit 5") && out.contains("the Speaker's own act"),
        "{out}"
    );
    let still: Vec<CommitteeId> = call(&h, &Request::ArchivedCommittees).await;
    assert_eq!(still, [common::committee()], "still archived");

    let back: senate_core::api::CommitteeArchiveInfo = call(&h, &archive(false)).await;
    assert!(!back.archived);
    let roster: Vec<ipc::RosterCommittee> = call(&h, &Request::Roster).await;
    assert!(roster.iter().any(|r| r.committee == common::committee()));
    h.stop().await;
}
