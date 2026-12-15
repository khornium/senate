//! `senate acp`: an Agent Client Protocol agent (the scripted fake) hosted
//! by a real bridge and terminal host, delivered to by the committee,
//! asking permissions answered remotely and in its own terminal, paused,
//! resumed and restored, and read back as a structured timeline.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::process::Stdio;
use std::time::Duration;

use common::*;
use senate_bridge::approvals::{ApprovalKind, Decision};
use senate_bridge::daemon::{DaemonOptions, start_with_host_binary};
use senate_bridge::ipc::{
    AcpLaunch, ApprovalsReply, ApproveReply, AttachInfo, AttachTarget, HostedModel, HostedRuntime,
    PauseReply, Request, ResumeReply, SpawnReply, StopReply, TimelineReply,
};
use senate_bridge::{BridgeConfig, testenv};
use senate_core::alias::AliasName;
use senate_core::{Address, Hub, Kind, Locale, NewEvent};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

const CLI: &str = env!("CARGO_BIN_EXE_senate-e2e-cli");
const FAKE: &str = env!("CARGO_BIN_EXE_senate-e2e-fake-acp");
const WAIT: Duration = Duration::from_secs(20);

struct Bench {
    world: World,
    root: tempfile::TempDir,
    desk: Desk,
}

async fn bench() -> Bench {
    let world = Setup::new()
        .without_speaker()
        .server(|c| c.roster.speaker = Some("senator::alice".parse().unwrap()))
        .locale(Locale::En)
        .start()
        .await;
    world
        .hub()
        .append(NewEvent::new(
            committee(),
            Kind::Note,
            person("alice"),
            "Open the committee",
        ))
        .await
        .unwrap();
    // Host sockets live below this root: keep it short for sockaddr_un.
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let mut desk = Desk::new(root.path(), "alice", Locale::En, "");
    let laptop = &mut desk.laptop;
    laptop.config = BridgeConfig::new(&world.server_url(), "tok-alice", name("alice"));
    laptop.config.locale = Locale::En;
    laptop.config.committees.push(committee());
    laptop.daemon = Some(
        start_with_host_binary(
            DaemonOptions {
                paths: laptop.paths.clone(),
                config: laptop.config.clone(),
                timing: fast_timing(),
                desktop: None,
            },
            CLI.into(),
        )
        .await
        .unwrap(),
    );
    Bench { world, root, desk }
}

fn fake_launch(command: &[&str]) -> HostedModel {
    let mut argv: Vec<String> = command.iter().map(|s| (*s).to_owned()).collect();
    argv.push(FAKE.into());
    HostedModel::default().with_acp(AcpLaunch {
        command: argv,
        ..Default::default()
    })
}

impl Bench {
    fn laptop(&self) -> &Laptop {
        &self.desk.laptop
    }

    async fn spawn(&self, alias: &str, model: HostedModel) -> SpawnReply {
        let laptop = self.laptop();
        let spawned: SpawnReply = laptop
            .ipc(Request::Spawn {
                remote_caller: None,
                attempt_id: None,
                session: Default::default(),
                runtime: Some(HostedRuntime::Acp),
                profile: None,
                committee: committee(),
                alias: Some(path(alias)),
                duty: None,
                cwd: laptop.work.clone().into(),
                chair: false,
                secretary: false,
                prompt: None,
                model,
                machine: None,
            })
            .await;
        self.world
            .wait_connected(spawned.senator.as_str(), true)
            .await;
        spawned
    }

    /// Alice asks the senator for `body`.
    async fn request(&self, seat: &SpawnReply, body: &str) {
        self.world
            .hub()
            .append(
                NewEvent::new(committee(), Kind::Request, person("alice"), body)
                    .to(Address::senator(&seat.senator)),
            )
            .await
            .unwrap();
    }

    async fn timeline(&self, session_id: &str) -> String {
        let reply: TimelineReply = self
            .laptop()
            .ipc(Request::Timeline {
                session_id: session_id.into(),
                direction: Default::default(),
                cursor: None,
                limit: Some(500),
            })
            .await;
        serde_json::to_string(&reply.items).unwrap()
    }

    /// Wait until the session's timeline contains every one of `want`.
    async fn wait_timeline(&self, session_id: &str, want: &[&str]) -> String {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let timeline = self.timeline(session_id).await;
            if want.iter().all(|w| timeline.contains(w)) {
                return timeline;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timeline of {session_id} never showed {want:?}: {timeline}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn wait_approval(&self, session_id: &str) -> senate_bridge::approvals::Approval {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let reply: ApprovalsReply = self.laptop().ipc(Request::Approvals).await;
            if let Some(found) = reply
                .approvals
                .into_iter()
                .find(|a| a.session_id == session_id)
            {
                return found;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no approval from {session_id}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn no_approvals(&self) {
        let reply: ApprovalsReply = self.laptop().ipc(Request::Approvals).await;
        assert!(reply.approvals.is_empty(), "{:?}", reply.approvals);
    }

    async fn attach_info(&self, alias: &str) -> AttachInfo {
        self.laptop()
            .ipc(Request::AttachInfo {
                target: AttachTarget::Senator {
                    senator: alias.parse().unwrap(),
                },
            })
            .await
    }

    fn cli(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(CLI);
        cmd.kill_on_drop(true);
        testenv::isolate_async(&mut cmd, self.root.path())
            .env("SENATE_HOME", self.laptop().paths.home())
            .current_dir(&self.laptop().work);
        cmd
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hosted_acp_agent_takes_deliveries_and_shows_its_tool_calls_in_the_timeline() {
    let bench = bench().await;
    let seat = bench.spawn("tooler", fake_launch(&[])).await;

    bench.request(&seat, "hello").await;
    let timeline = bench
        .wait_timeline(&seat.session_id, &["Hello from fake-acp.", "\"hello\""])
        .await;
    assert!(timeline.contains("reasoning"), "{timeline}");

    // A file written and read through the client's fs, in the checkout.
    bench.request(&seat, "files notes.txt").await;
    bench
        .wait_timeline(&seat.session_id, &["notes.txt", "read back:"])
        .await;
    assert!(bench.laptop().work.join("notes.txt").exists());

    // A command run through the client's terminal.
    bench.request(&seat, "run echo terminal-ok").await;
    bench
        .wait_timeline(&seat.session_id, &["terminal-ok"])
        .await;

    // An edit with its diff.
    bench.request(&seat, "edit lib.rs").await;
    let timeline = bench.wait_timeline(&seat.session_id, &["lib.rs"]).await;
    assert!(timeline.contains("\"edit\""), "{timeline}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_acp_permission_is_answered_remotely_once_and_for_the_session() {
    let bench = bench().await;
    let seat = bench.spawn("asker", fake_launch(&[])).await;

    bench.request(&seat, "permit edit").await;
    let approval = bench.wait_approval(&seat.session_id).await;
    assert_eq!(approval.kind, ApprovalKind::FileChange);
    assert!(approval.summary.contains("edit something"), "{approval:?}");
    // `senate session approve <alias>` (the app's buttons): a hosted
    // session's prompt is answered by its seat, not by the request's ID.
    let _: serde_json::Value = bench
        .laptop()
        .ipc(Request::ApproveSession {
            senator: "asker".parse().unwrap(),
            decision: Decision::Allow,
        })
        .await;
    bench
        .wait_timeline(&seat.session_id, &["permission: allow"])
        .await;
    bench.no_approvals().await;

    // Denied, the turn goes on and the agent is told.
    bench.request(&seat, "permit execute").await;
    bench.wait_approval(&seat.session_id).await;
    let _: serde_json::Value = bench
        .laptop()
        .ipc(Request::ApproveSession {
            senator: "asker".parse().unwrap(),
            decision: Decision::Deny,
        })
        .await;
    bench
        .wait_timeline(&seat.session_id, &["permission: reject"])
        .await;
    bench.no_approvals().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hosted_acp_session_stops_restores_pauses_and_resumes_into_its_agent_session() {
    let bench = bench().await;
    let alias = "keeper";
    let seat = bench.spawn(alias, fake_launch(&[])).await;
    bench.request(&seat, "hello").await;
    bench
        .wait_timeline(&seat.session_id, &["Hello from fake-acp."])
        .await;

    let senator: AliasName = alias.parse().unwrap();
    let _: StopReply = bench
        .laptop()
        .ipc(Request::Stop {
            session: Default::default(),
            senator: senator.clone(),
            cleanup_worktree: false,
            force: true,
        })
        .await;
    let stopped = bench.attach_info(alias).await;
    assert!(stopped.tty.is_none());
    // Stopped, the session is in the history, as an ACP one.
    let history: senate_bridge::ipc::SessionHistoryReply = bench
        .laptop()
        .ipc(Request::SessionHistory {
            committee: Some(committee()),
            before: None,
            limit: None,
        })
        .await;
    assert!(
        history
            .rows
            .iter()
            .any(|row| row.session_id == seat.session_id
                && row.runtime == senate_bridge::session::Runtime::Acp),
        "{history:?}"
    );

    let _: serde_json::Value = bench
        .laptop()
        .ipc(Request::Restore {
            session: Default::default(),
            senator: senator.clone(),
            model: Default::default(),
        })
        .await;
    bench
        .world
        .wait_connected(seat.senator.as_str(), true)
        .await;
    let restored = bench.attach_info(alias).await;
    assert_eq!(restored.session_id, seat.session_id);
    assert!(restored.tty.is_some());
    // The agent's own session was loaded, not begun again: the fake
    // replays it, and the earlier turns stay in the timeline.
    bench.request(&seat, "echo after restore").await;
    let timeline = bench
        .wait_timeline(&seat.session_id, &["echo: echo after restore"])
        .await;
    assert!(timeline.contains("Hello from fake-acp."), "{timeline}");

    let _: PauseReply = bench
        .laptop()
        .ipc(Request::Pause {
            senator: senator.clone(),
            force: true,
            timeout_secs: Some(1),
        })
        .await;
    let paused = bench.attach_info(alias).await;
    assert!(paused.paused && paused.tty.is_none());
    let _: ResumeReply = bench
        .laptop()
        .ipc(Request::Resume {
            senator: senator.clone(),
        })
        .await;
    bench
        .world
        .wait_connected(seat.senator.as_str(), true)
        .await;
    let resumed = bench.attach_info(alias).await;
    assert_eq!(resumed.session_id, seat.session_id);
    assert!(!resumed.paused && resumed.tty.is_some());
    // The resume note reaches the agent through its socket.
    bench
        .wait_timeline(&seat.session_id, &["You are resumed"])
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_without_load_session_is_handed_its_checkpoint_on_restore() {
    let bench = bench().await;
    let alias = "fresher";
    let seat = bench
        .spawn(alias, fake_launch(&["env", "FAKE_ACP_NO_LOAD=1"]))
        .await;
    bench.request(&seat, "hello").await;
    bench
        .wait_timeline(&seat.session_id, &["Hello from fake-acp."])
        .await;
    let senator: AliasName = alias.parse().unwrap();
    let _: StopReply = bench
        .laptop()
        .ipc(Request::Stop {
            session: Default::default(),
            senator: senator.clone(),
            cleanup_worktree: false,
            force: true,
        })
        .await;
    assert!(bench.attach_info(alias).await.tty.is_none());
    let _: serde_json::Value = bench
        .laptop()
        .ipc(Request::Restore {
            session: Default::default(),
            senator,
            model: Default::default(),
        })
        .await;
    bench
        .world
        .wait_connected(seat.senator.as_str(), true)
        .await;
    // A fresh agent session, handed what came before with the next prompt.
    bench.request(&seat, "carry on").await;
    bench
        .wait_timeline(&seat.session_id, &["Hello from fake-acp.", "carry on"])
        .await;
    let transcript =
        senate_bridge::acp::state::transcript_path(&bench.laptop().paths, &seat.session_id)
            .unwrap();
    let transcript = std::fs::read_to_string(transcript).unwrap();
    assert!(
        transcript.contains("cannot reload its earlier conversation")
            && transcript.contains("You: Hello from fake-acp."),
        "{transcript}"
    );
}

/// `senate acp` on a pipe: the plain frontend answers a permission by
/// number and cancels a turn with `/cancel`, while the daemon sees both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_acp_session_answers_its_own_permission_and_cancels_a_turn() {
    let bench = bench().await;
    let mut child = bench
        .cli()
        .args(["acp", "--permission-mode", "ask", "--", FAKE])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut seen = String::new();
    async fn until(
        lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        seen: &mut String,
        want: &str,
    ) {
        tokio::time::timeout(WAIT, async {
            while !seen.contains(want) {
                let Some(line) = lines.next_line().await.unwrap() else {
                    panic!("senate acp ended before {want:?}: {seen}");
                };
                seen.push_str(&line);
                seen.push('\n');
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never saw {want:?}: {seen}"));
    }

    stdin.write_all(b"hello\n").await.unwrap();
    until(&mut lines, &mut seen, "Hello from fake-acp.").await;

    stdin.write_all(b"permit edit\n").await.unwrap();
    until(&mut lines, &mut seen, "Answer with a number.").await;
    // The same request is open to the person's other surfaces meanwhile.
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let reply: ApprovalsReply = bench.laptop().ipc(Request::Approvals).await;
        if !reply.approvals.is_empty() {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            child.start_kill().unwrap();
            let mut err = String::new();
            use tokio::io::AsyncReadExt as _;
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .await
                .unwrap();
            panic!("never relayed; stdout: {seen}\nstderr: {err}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stdin.write_all(b"1\n").await.unwrap();
    until(&mut lines, &mut seen, "permission: allow").await;
    bench.no_approvals().await;

    // The next one is answered elsewhere (`senate inbox`): the terminal's
    // prompt closes with it.
    stdin.write_all(b"permit execute\n").await.unwrap();
    until(&mut lines, &mut seen, "execute something").await;
    let approval = loop {
        let reply: ApprovalsReply = bench.laptop().ipc(Request::Approvals).await;
        if let Some(found) = reply.approvals.into_iter().next() {
            break found;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let answered: ApproveReply = bench
        .laptop()
        .ipc(Request::Approve {
            id: approval.id.clone(),
            decision: Decision::AllowForSession,
        })
        .await;
    assert_eq!(answered.decision, Decision::AllowForSession);
    until(&mut lines, &mut seen, "permission: always").await;
    bench.no_approvals().await;
    // The first answer won: a second finds nothing waiting.
    assert!(
        bench
            .laptop()
            .try_ipc::<ApproveReply>(Request::Approve {
                id: approval.id,
                decision: Decision::Deny,
            })
            .await
            .is_err()
    );

    stdin.write_all(b"wait\n").await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    stdin.write_all(b"/cancel\n").await.unwrap();
    until(&mut lines, &mut seen, "cancelled").await;

    stdin.write_all(b"/quit\n").await.unwrap();
    let status = tokio::time::timeout(WAIT, child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success(), "{seen}");
}

/// A real ACP agent, hosted: `SENATE_LIVE_ACP` is its command, split on
/// whitespace (`/Users/me/.local/bin/agy acp`). Ignored: it costs a model
/// turn and needs the agent's own sign-in. Everything else stays in this
/// test's temporary Senate home.
///
/// ```sh
/// SENATE_LIVE_ACP="$HOME/.local/bin/agy acp" \
///   cargo test -p senate-e2e --test suite acp::live -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "runs a real ACP agent; set SENATE_LIVE_ACP"]
async fn live_a_real_acp_agent_answers_asks_and_is_approved_remotely() {
    let Ok(command) = std::env::var("SENATE_LIVE_ACP") else {
        panic!("set SENATE_LIVE_ACP to the agent's command");
    };
    let argv: Vec<String> = command.split_whitespace().map(str::to_owned).collect();
    let bench = bench().await;
    let seat = bench
        .spawn(
            "live",
            HostedModel::default().with_acp(AcpLaunch {
                command: argv,
                ..Default::default()
            }),
        )
        .await;
    let slow = |what: &'static str| async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        what
    };

    bench
        .request(
            &seat,
            "Without using any tool, reply with exactly the word PONG and nothing else.",
        )
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
    loop {
        let timeline = bench.timeline(&seat.session_id).await;
        if timeline.contains("\"assistant_message\"") && timeline.contains("PONG") {
            eprintln!("live: answered: {timeline}");
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no answer: {timeline}"
        );
        slow("answer").await;
    }

    // A shell command asks first (the default policy), answered remotely.
    bench
        .request(
            &seat,
            "Run the shell command `echo live-acp-ok` in the terminal, then reply DONE.",
        )
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
    loop {
        let reply: ApprovalsReply = bench.laptop().ipc(Request::Approvals).await;
        if let Some(approval) = reply
            .approvals
            .iter()
            .find(|a| a.session_id == seat.session_id)
        {
            eprintln!("live: approval: {approval:?}");
            let _: serde_json::Value = bench
                .laptop()
                .ipc(Request::ApproveSession {
                    senator: "live".parse().unwrap(),
                    decision: Decision::Allow,
                })
                .await;
            continue;
        }
        let timeline = bench.timeline(&seat.session_id).await;
        let items: Vec<serde_json::Value> = serde_json::from_str(&timeline).unwrap();
        let ran = items
            .iter()
            .any(|item| item["kind"] == "tool_call" && item.to_string().contains("live-acp-ok"));
        let done = items.iter().any(|item| {
            item["kind"] == "assistant_message"
                && item["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("DONE"))
        });
        if ran && done {
            eprintln!("live: ran: {timeline}");
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "never ran: {timeline}"
        );
        slow("run").await;
    }

    let _: StopReply = bench
        .laptop()
        .ipc(Request::Stop {
            session: Default::default(),
            senator: "live".parse().unwrap(),
            cleanup_worktree: false,
            force: true,
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unanimous_conference_approval_stops_only_the_hosted_ephemeral_delegate() {
    use senate_bridge::client::ApiClient;
    use senate_core::Locator;
    use senate_core::conference::{
        ConferenceRsvpAction, ConferenceSeatInput, ConferenceState, CreateConferenceRequest,
        SignoffRequest, Stance,
    };

    let bench = bench().await;
    let delegate = bench.spawn("delegate", fake_launch(&[])).await;
    let continuing = bench.spawn("continuing", fake_launch(&[])).await;
    let chair = bench.spawn("standing", fake_launch(&[])).await;
    bench
        .world
        .hub()
        .set_chair(&committee(), chair.senator.clone())
        .await
        .unwrap();
    let api = ApiClient::new(&bench.world.server_url(), "tok-alice").unwrap();

    let enduring_seat = Locator::on(committee(), Address::senator(&continuing.senator));
    let chair_seat = Locator::on(committee(), Address::Chair);
    let room = api
        .convene_conference(&CreateConferenceRequest {
            profile: None,
            review: senate_core::conference::ConferenceReview {
                origin: Some(committee()),
                ..Default::default()
            },
            topic: "Hosted delegate lifecycle".into(),
            seats: vec![
                ConferenceSeatInput {
                    target: chair_seat.clone(),
                },
                ConferenceSeatInput {
                    target: enduring_seat.clone(),
                },
            ],
            linked_threads: vec![],
            from: None,
        })
        .await
        .unwrap();
    let id = &room.id;
    for (target, participant, ephemeral) in [
        (chair_seat, &delegate, true),
        (enduring_seat, &continuing, false),
    ] {
        api.rsvp_conference(
            id,
            &ConferenceRsvpAction::Delegate {
                target: Some(target),
                senator: Address::senator(&participant.senator),
                delegated_by: None,
                brief: Some("Review the lifecycle change".into()),
                ephemeral,
            },
        )
        .await
        .unwrap();
    }
    let sign = |seat: &SpawnReply, stance, note: &str| {
        let request = SignoffRequest {
            from: Some(Address::senator(&seat.senator)),
            target: None,
            stance,
            note: Some(note.to_owned()),
        };
        let api = &api;
        async move { api.signoff_conference(id, &request).await.unwrap() }
    };
    sign(&delegate, Stance::Approve, "Cleanup is scoped").await;
    let pending = sign(&continuing, Stance::Concern, "Verify surviving sessions").await;
    assert_eq!(pending.state, ConferenceState::InSession);
    assert!(pending.needs_attention);
    assert!(bench.attach_info("delegate").await.tty.is_some());
    let closed = sign(&continuing, Stance::Approve, "Lifecycle approved").await;
    assert_eq!(closed.state, ConferenceState::Adjourned);
    assert!(closed.decision_record.is_some());

    eventually_async("the ephemeral delegate's terminal to stop", || async {
        let attached = bench.attach_info("delegate").await;
        (attached.tty.is_none() && attached.session_id == delegate.session_id).then_some(())
    })
    .await;
    assert!(bench.attach_info("continuing").await.tty.is_some());
    assert!(bench.attach_info("standing").await.tty.is_some());
    bench
        .wait_timeline(
            &chair.session_id,
            &["Conference adjourned", "Lifecycle approved"],
        )
        .await;
}
