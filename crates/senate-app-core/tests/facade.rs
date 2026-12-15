//! The FFI facade, from Rust, against the fake daemon: what a native app
//! sees through [`CoreListener`] and what its calls do.

// The macOS app's core, tested against Unix-socket fakes.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use senate_app_core::{
    AppCore, AppState, ApprovalDecision, ApprovalRequest, CoreError, CoreListener, HostedSession,
};
use senate_core::Seq;
use senate_machine::approvals::Decision;
use senate_machine::ipc::Request;

use common::{FakeDaemon, setup};

#[derive(Default)]
struct Listener {
    last: Mutex<Option<AppState>>,
    /// How many states it was handed.
    states: std::sync::atomic::AtomicUsize,
    approvals: Mutex<Vec<ApprovalRequest>>,
    notes: Mutex<Vec<senate_app_core::ffi::PersonNote>>,
    prompts: Mutex<Vec<HostedSession>>,
}

impl CoreListener for Listener {
    fn on_state(&self, state: AppState) {
        self.states
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self.last.lock().unwrap() = Some(state);
    }
    fn on_approval_requested(&self, approval: ApprovalRequest) {
        self.approvals.lock().unwrap().push(approval);
    }
    fn on_for_person(&self, note: senate_app_core::ffi::PersonNote) {
        self.notes.lock().unwrap().push(note);
    }
    fn on_prompt_waiting(&self, session: HostedSession) {
        self.prompts.lock().unwrap().push(session);
    }
}

async fn until(listener: &Listener, what: &str, ok: impl Fn(&AppState) -> bool) -> AppState {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(s) = listener.last.lock().unwrap().clone()
            && ok(&s)
        {
            return s;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}; last: {:#?}",
            listener.last.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(feature = "desktop")]
#[tokio::test]
async fn personal_stats_round_trip_through_the_core() {
    let (dir, socket, world) = setup();
    let _daemon = FakeDaemon::start(&socket, world);
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    core.start(Arc::new(Listener::default())).unwrap();
    let report = core
        .stats(
            "2026-11-01".into(),
            "2026-11-14".into(),
            "Asia/Taipei".into(),
        )
        .await
        .unwrap();
    assert_eq!(report.days[0].prompts, 5);
    assert_eq!(report.days[0].date, "2026-11-14");
    assert_eq!(report.top_repos[0].name, "refund-service");
}

#[tokio::test]
async fn session_drop_uses_the_upload_wire_and_preserves_refusals() {
    let (dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, world);
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    core.start(Arc::new(Listener::default())).unwrap();
    let saved = core
        .session_drop("fixture".into(), "image.png".into(), vec![0, 255])
        .await
        .unwrap();
    assert_eq!(saved, "/tmp/senate-fake/drops/fixture/image.png");
    let problem = core
        .session_drop("unknown".into(), "image.png".into(), vec![])
        .await
        .unwrap_err();
    assert!(
        matches!(problem, senate_app_core::CoreError::Failed { message }
        if message == "no registered session with that ID")
    );
    drop(daemon);
}

/// Hears a transfer's progress.
#[derive(Default)]
struct Progress(Mutex<Vec<(u64, u64)>>);

impl senate_app_core::TransferListener for Progress {
    fn on_progress(&self, transferred: u64, total: u64) {
        self.0.lock().unwrap().push((transferred, total));
    }
}

/// A listener the core owns, reporting to `seen`.
struct Shared(Arc<Progress>);

impl senate_app_core::TransferListener for Shared {
    fn on_progress(&self, transferred: u64, total: u64) {
        self.0.on_progress(transferred, total);
    }
}

#[tokio::test]
async fn files_and_folders_stream_from_disk_and_come_back_with_progress() {
    use senate_machine::transfer::DropKind;
    let (dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, world.clone());
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    core.start(Arc::new(Listener::default())).unwrap();
    let files = tempfile::tempdir().unwrap();

    // Text compresses on the way and arrives as it was.
    let text = "a line of a long log\n".repeat(4000);
    let saved = core
        .session_drop(
            "fixture".into(),
            "log.txt".into(),
            text.clone().into_bytes(),
        )
        .await
        .unwrap();
    assert_eq!(saved, "/tmp/senate-fake/drops/fixture/log.txt");
    assert!(world.lock().unwrap().requests.iter().any(|request| matches!(
        request,
        Request::SessionDrop { gzip: true, wire_size, .. } if (*wire_size as usize) < text.len()
    )));
    assert_eq!(
        world.lock().unwrap().dropped.last().unwrap().2,
        text.as_bytes()
    );

    // A file by its path, with progress to its end.
    let report = files.path().join("report.pdf");
    std::fs::write(&report, vec![7u8; 300_000]).unwrap();
    let seen = Arc::new(Progress::default());
    let saved = core
        .session_drop_path(
            "fixture".into(),
            report.display().to_string(),
            false,
            Some(Box::new(Shared(seen.clone()))),
        )
        .await
        .unwrap();
    assert!(saved.ends_with("/report.pdf"));
    assert_eq!(
        world.lock().unwrap().dropped.last().unwrap().2.len(),
        300_000
    );
    let progress = seen.0.lock().unwrap().clone();
    assert_eq!(progress.last(), Some(&(300_000, 300_000)));
    assert!(progress.windows(2).all(|pair| pair[0].0 <= pair[1].0));

    // A folder (a macOS package) goes as a gzipped tar of its files, its
    // links left out.
    let package = files.path().join("Run.xcresult");
    std::fs::create_dir_all(package.join("Data")).unwrap();
    std::fs::write(package.join("Info.plist"), b"plist").unwrap();
    std::fs::write(package.join("Data/blob"), vec![1u8; 5000]).unwrap();
    std::os::unix::fs::symlink("/etc/passwd", package.join("passwd")).unwrap();
    let saved = core
        .session_drop_path("fixture".into(), package.display().to_string(), false, None)
        .await
        .unwrap();
    assert!(saved.ends_with("/Run.xcresult"));
    let (name, kind, tar) = world.lock().unwrap().dropped.last().cloned().unwrap();
    assert_eq!((name.as_str(), kind), ("Run.xcresult", DropKind::Directory));
    let mut archive = tar::Archive::new(&tar[..]);
    let mut names: Vec<String> = archive
        .entries()
        .unwrap()
        .map(|entry| entry.unwrap().path().unwrap().display().to_string())
        .collect();
    names.sort();
    assert_eq!(names, ["Data", "Data/blob", "Info.plist"]);
    assert!(
        core.session_drop_path("fixture".into(), "relative/path".into(), false, None)
            .await
            .is_err()
    );

    // Back again: into a new private file, a second one beside it.
    let into = tempfile::tempdir().unwrap();
    for expected in ["log.txt", "log 1.txt"] {
        let seen = Arc::new(Progress::default());
        let fetched = core
            .session_fetch_file(
                "fixture".into(),
                "/tmp/senate-fake/drops/fixture/log.txt".into(),
                into.path().display().to_string(),
                Some(Box::new(Shared(seen.clone()))),
            )
            .await
            .unwrap();
        assert_eq!(fetched.name, "log.txt");
        assert_eq!(fetched.size, text.len() as u64);
        assert_eq!(
            fetched.local_path,
            into.path().join(expected).display().to_string()
        );
        assert_eq!(std::fs::read_to_string(&fetched.local_path).unwrap(), text);
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&fetched.local_path)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            seen.0.lock().unwrap().last(),
            Some(&(text.len() as u64, text.len() as u64))
        );
    }
    // A thumbnail's bytes, bounded before any is sent.
    let bytes = core
        .session_read_file_bytes(
            "fixture".into(),
            "/tmp/senate-fake/drops/fixture/report.pdf".into(),
            1 << 20,
        )
        .await
        .unwrap();
    assert_eq!(bytes.len(), 300_000);
    let too_big = core
        .session_read_file_bytes(
            "fixture".into(),
            "/tmp/senate-fake/drops/fixture/report.pdf".into(),
            1000,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&too_big, CoreError::Failed { message } if message.contains("more than")),
        "{too_big:?}"
    );
    let outside = core
        .session_fetch_file(
            "fixture".into(),
            "/etc/secret".into(),
            into.path().display().to_string(),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&outside, CoreError::Failed { message } if message.contains("own drops")),
        "{outside:?}"
    );
    drop(daemon);
}

#[tokio::test]
async fn the_desk_action_returns_its_receipt_and_preserves_a_daemon_refusal() {
    let (dir, socket, world) = setup();
    common::desk_fixture(&mut world.lock().unwrap());
    let daemon = FakeDaemon::start(&socket, world);
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();

    let committee = "refund-v2".to_owned();
    let full = core.desk_item(committee.clone(), 60).await.unwrap();
    assert!(full.item.body.contains("revised refund threshold"));
    assert_eq!(full.thread.root, 60);
    assert!(full.blocked.is_none());
    let snapshot = until(&listener, "desk items", |s| !s.docket.is_empty()).await;
    let entry = snapshot
        .docket
        .iter()
        .flat_map(|s| &s.committees)
        .flat_map(|c| &c.items)
        .find(|entry| entry.seq == 60)
        .unwrap();
    assert_eq!(entry.root_seq, Some(full.thread.root));
    assert!(entry.can_decide && entry.can_forward);

    let id = core.new_desk_action_id();
    let forwarded = core
        .desk_decide(
            committee.clone(),
            60,
            full.event_id.clone(),
            id.clone(),
            senate_app_core::DeskChoice::Forward,
            false,
        )
        .await
        .unwrap();
    assert_eq!(forwarded.seq, 75);
    assert!(forwarded.delivered);
    assert_eq!(
        core.desk_decide(
            committee.clone(),
            60,
            full.event_id,
            id,
            senate_app_core::DeskChoice::Forward,
            false,
        )
        .await
        .unwrap(),
        forwarded
    );
    let original = core.thread(committee.clone(), 60).await.unwrap();
    assert_eq!(original.events[0].body, full.item.body);
    let failed_item = core.desk_item(committee.clone(), 61).await.unwrap();
    let fail = core
        .desk_decide(
            committee.clone(),
            61,
            failed_item.event_id.clone(),
            core.new_desk_action_id(),
            senate_app_core::DeskChoice::Forward,
            false,
        )
        .await
        .unwrap_err();
    assert!(
        fail.to_string().contains("temporarily unavailable"),
        "{fail}"
    );
    let refused = core
        .desk_decide(
            committee.clone(),
            61,
            failed_item.event_id,
            core.new_desk_action_id(),
            senate_app_core::DeskChoice::Refuse {
                reason: "Outside policy".into(),
            },
            false,
        )
        .await
        .unwrap();
    assert!(!refused.delivered);
    let blocked = core.desk_item(committee.clone(), 62).await.unwrap();
    assert!(blocked.blocked.unwrap().contains("Only the Speaker"));
    assert!(blocked.actions.is_empty());
    assert!(blocked.waits_on.unwrap().contains("Only the Speaker"));
    daemon.stop();
}

#[tokio::test]
async fn the_speaker_answers_or_closes_a_desk_item_through_one_choice() {
    use senate_app_core::{DeskAction, DeskChoice, DeskOutcomeKind};
    let (dir, socket, world) = setup();
    common::desk_fixture(&mut world.lock().unwrap());
    let daemon = FakeDaemon::start(&socket, world);
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    core.start(Arc::new(Listener::default())).unwrap();
    let committee = "refund-v2".to_owned();

    let forwardable = core.desk_item(committee.clone(), 60).await.unwrap();
    assert_eq!(
        forwardable.actions,
        [
            DeskAction::ForwardAndAuthorize,
            DeskAction::Forward,
            DeskAction::Refuse,
            DeskAction::Answer,
            DeskAction::Close
        ]
    );
    let item = core.desk_item(committee.clone(), 63).await.unwrap();
    assert_eq!(item.actions, [DeskAction::Answer, DeskAction::Close]);
    assert_eq!(item.waits_on, None);

    let id = core.new_desk_action_id();
    let answer = DeskChoice::Answer {
        body: "From Q3.".into(),
    };
    let answered = core
        .desk_decide(
            committee.clone(),
            63,
            item.event_id.clone(),
            id.clone(),
            answer.clone(),
            false,
        )
        .await
        .unwrap();
    assert_eq!(answered.kind, DeskOutcomeKind::Answered);
    assert_eq!(answered.seq, 77);
    assert!(!answered.delivered);
    assert_eq!(
        core.desk_decide(
            committee.clone(),
            63,
            item.event_id.clone(),
            id,
            answer,
            false
        )
        .await
        .unwrap(),
        answered,
        "a retry with the same id is the same answer"
    );

    let closed = core
        .desk_decide(
            committee.clone(),
            61,
            core.desk_item(committee.clone(), 61)
                .await
                .unwrap()
                .event_id,
            core.new_desk_action_id(),
            DeskChoice::Close {
                reason: Some("Settled in chat.".into()),
            },
            false,
        )
        .await
        .unwrap();
    assert_eq!(closed.kind, DeskOutcomeKind::Closed);
    assert_eq!(closed.reason.as_deref(), Some("Settled in chat."));
    daemon.stop();
}

#[tokio::test]
async fn snapshots_and_actions_through_the_facade() {
    let (dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, world);
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en-US".into())).unwrap();
    assert_eq!(
        core.reply("refund-v2".into(), 118, "x".into()).await,
        Err(CoreError::NotStarted)
    );

    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    assert_eq!(core.start(listener.clone()), Err(CoreError::AlreadyStarted));

    let s = until(&listener, "online with inbox, approval and docket", |s| {
        s.online && s.inbox.len() == 2 && s.approvals.len() == 1 && !s.docket.is_empty()
    })
    .await;
    assert_eq!(s.person.as_deref(), Some("alice"));
    assert_eq!(s.menu.title, "Senate: online as alice");
    // Two threads, one approval, two items awaiting the Speaker.
    assert_eq!(s.menu.badge.as_deref(), Some("5"));
    assert_eq!(s.counts.pending, 5);
    assert_eq!(s.counts.docket, 2);
    assert_eq!(s.senates.len(), 1, "the daemon serves one Senate");
    assert_eq!(s.inbox[0].state, "suspended");
    assert_eq!(s.inbox[0].triage.as_deref(), Some("needs_human"));
    assert_eq!(s.codex.len(), 1);
    assert_eq!(s.codex[0].approvals, 1);
    assert_eq!(listener.approvals.lock().unwrap()[0].id, "019a-thread:7");

    // Mentions read as names: `claude` is `lead` on refund-v2 (once the
    // aliases are in), an id elsewhere.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while senate_app_core::ffi::mention_names_version() == 0
        || senate_app_core::ffi::split_mentions(
            "[senator::claude]".into(),
            Some("refund-v2".into()),
        )[0]
        .display
        .as_deref()
            != Some("lead")
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "aliases never arrived"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let parts = senate_app_core::ffi::split_mentions(
        "ask [speaker::claude] or [senator::alice]".into(),
        Some("refund-v2".into()),
    );
    assert_eq!(parts[1].display.as_deref(), Some("lead (Speaker)"));
    assert_eq!(parts[1].id.as_deref(), Some("speaker::claude"));
    assert_eq!(parts[3].display.as_deref(), Some("alice"));

    // Empty replies never reach the daemon, and a bad committee is refused
    // in the language the core was given.
    assert!(matches!(
        core.reply("refund-v2".into(), 118, "  ".into()).await,
        Err(CoreError::Invalid { message }) if message == "the reply is empty"
    ));
    assert!(matches!(
        core.take("Not A Committee".into(), 1).await,
        Err(CoreError::Invalid { .. })
    ));

    core.reply("refund-v2".into(), 118, "走审批。".into())
        .await
        .unwrap();
    // The answered thread leaves the list, the counts and the menu bar in
    // the same snapshot.
    let s = until(&listener, "answered", |s| s.inbox.len() == 1).await;
    assert_eq!(s.counts.threads, 1);
    assert_eq!(s.counts.pending, 4);
    assert_eq!(s.menu.badge.as_deref(), Some("4"));
    assert_eq!(s.menu.pending, "1 pending thread, 1 approval");
    core.close("refund-v2".into(), 131).await.unwrap();
    until(&listener, "closed", |s| s.inbox.is_empty()).await;

    core.approve("019a-thread:7".into(), ApprovalDecision::DenyAndStop, false)
        .await
        .unwrap();
    until(&listener, "approval gone", |s| s.approvals.is_empty()).await;
    let late = core
        .approve("019a-thread:7".into(), ApprovalDecision::Allow, false)
        .await
        .unwrap_err();
    assert!(
        matches!(&late, CoreError::Failed { message } if message.contains("already answered")),
        "{late:?}"
    );

    let requests = daemon.requests();
    assert!(requests.iter().any(|r| matches!(
        r,
        Request::Approve {
            decision: Decision::Cancel,
            ..
        }
    )));
    assert!(requests.iter().any(|r| matches!(
        r,
        Request::Answer {
            thread: Seq(118),
            as_person: true,
            ..
        }
    )));
}

/// The daemon says `sessions` on every hook of every session and sweeps
/// every half minute; while none of it changes what the app shows, the
/// listener is not handed the state it already has. (The names the app
/// splits mentions with count as part of the state, and are the process's:
/// another test may change them meanwhile, which is the one push allowed.)
#[tokio::test]
async fn a_state_the_listener_already_has_is_not_pushed_again() {
    use senate_machine::ipc::WatchEvent;
    use std::sync::atomic::Ordering;

    let (dir, socket, world) = setup();
    world.lock().unwrap().sessions = common::hosted_sessions();
    let daemon = FakeDaemon::start(&socket, Arc::clone(&world));
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    until(&listener, "everything read", |s| {
        s.online
            && s.inbox.len() == 2
            && s.approvals.len() == 1
            && !s.docket.is_empty()
            && s.sessions.len() == 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let states = || listener.states.load(Ordering::SeqCst);
    let names = senate_app_core::ffi::mention_names_version;
    // The names are the process's, and another test may have changed them
    // since this listener's last state: that state is owed, and one line
    // from the daemon brings it. Counting starts once it has come.
    loop {
        let version = names();
        daemon.emit(WatchEvent::Sessions);
        // The line asks for a read of the sessions, made up to 300 ms
        // later; the state comes when that read is back.
        tokio::time::sleep(Duration::from_millis(700)).await;
        if names() == version {
            break;
        }
    }

    // Forty hooks, a status sweep and a refresh, none changing anything.
    let (before, names_before) = (states(), names());
    let was = listener.last.lock().unwrap().clone();
    for _ in 0..40 {
        daemon.emit(WatchEvent::Sessions);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let status = world.lock().unwrap().status.clone();
    daemon.emit(WatchEvent::Status(Box::new(status)));
    core.refresh().unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    let renamed = usize::try_from(names() - names_before).unwrap();
    let reads = |what: fn(&Request) -> bool| daemon.requests().iter().filter(|r| what(r)).count();
    assert!(
        reads(|r| matches!(r, Request::Sessions)) >= 2
            && reads(|r| matches!(r, Request::Inbox { .. })) >= 4,
        "the hooks and the sweep were read"
    );
    if states() - before > renamed {
        // Say what differed: a state is pushed for a reason.
        let now = listener.last.lock().unwrap().clone();
        let (was, now) = (format!("{was:#?}"), format!("{now:#?}"));
        let differ: Vec<_> = was
            .lines()
            .zip(now.lines())
            .filter(|(a, b)| a != b)
            .take(6)
            .collect();
        panic!(
            "{} states for nothing new ({renamed} changes of names): {differ:#?}",
            states() - before
        );
    }

    // What does change arrives, once.
    let (before, names_before) = (states(), names());
    world.lock().unwrap().sessions.rows[0].working = true;
    daemon.emit(WatchEvent::Sessions);
    until(&listener, "the session at work", |s| {
        s.groups.iter().flat_map(|g| &g.sessions).any(|x| x.working)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let renamed = usize::try_from(names() - names_before).unwrap();
    assert!(
        (1..=1 + renamed).contains(&(states() - before)),
        "{} states for one change",
        states() - before
    );
}

#[tokio::test]
async fn reading_a_thread_returns_its_events_and_marks_it_seen() {
    let (dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, world);
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    until(&listener, "online", |s| s.online && s.inbox.len() == 2).await;

    let view = core.thread("refund-v2".into(), 131).await.unwrap();
    assert_eq!(view.root, 131);
    assert_eq!(view.committee, "refund-v2");
    assert_eq!(view.events[0].body, "which env?");
    assert_eq!(view.events[0].kind_label, "question");
    assert_eq!(view.events[1].kind, "note");
    assert!(view.events.iter().all(|e| !e.mine));

    assert!(matches!(
        core.thread("refund-v2".into(), 999).await,
        Err(CoreError::Failed { message }) if message.contains("no thread 999")
    ));
    assert!(daemon.requests().iter().any(|r| matches!(
        r,
        Request::Thread {
            thread: Seq(131),
            mark_seen: true,
            ..
        }
    )));
}

#[tokio::test]
async fn hosted_sessions_show_their_waiting_prompt_and_stop_and_restore() {
    let (dir, socket, world) = setup();
    world.lock().unwrap().sessions = common::hosted_sessions();
    let daemon = FakeDaemon::start(&socket, world);
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    let s = until(&listener, "sessions read", |s| s.sessions.len() == 2).await;
    let lead = &s.sessions[0];
    assert_eq!(lead.label, "refund-v2::lead");
    assert!(lead.running);
    assert_eq!(lead.prompt_tool.as_deref(), Some("cargo publish"));
    assert_eq!(lead.model.as_deref(), Some("opus · high"));
    assert_eq!(s.counts.prompts, 1);
    // Two threads, one approval, one waiting terminal, two docket items.
    assert_eq!(s.menu.badge.as_deref(), Some("6"));
    assert_eq!(
        s.menu.prompts.as_deref(),
        Some("1 terminal waiting for your permission")
    );
    assert_eq!(listener.prompts.lock().unwrap().len(), 1, "notified once");

    #[cfg(feature = "desktop")]
    {
        // Attaching is a terminal command; the decision is the person's, there.
        let attach = core.attach_terminal(lead.label.clone()).unwrap();
        assert_eq!(
            attach.argv,
            ["senate", "attach", "--local", "refund-v2::lead"]
        );
        assert!(attach.shell_line.starts_with("SENATE_HOME="));
        assert!(
            attach
                .shell_line
                .ends_with("senate attach --local refund-v2::lead")
        );
        let exact = core.attach_terminal_for_session(lead.session_id.clone());
        assert_eq!(
            exact.argv,
            [
                "senate",
                "attach",
                "--local",
                &format!("--session={}", lead.session_id)
            ]
        );
        assert_eq!(core.watch_terminal().argv, ["senate", "watch", "--local"]);
        // Once the service install has put its `senate` beside the daemon, that
        // signed copy runs, not whatever `senate` the PATH finds first.
        let installed = dir.path().join("bin").join("senate");
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::write(&installed, b"").unwrap();
        let installed = installed.display().to_string();
        assert_eq!(
            core.watch_terminal().argv,
            [installed.as_str(), "watch", "--local"]
        );
        assert_eq!(
            core.attach_terminal(lead.label.clone()).unwrap().argv,
            [installed.as_str(), "attach", "--local", "refund-v2::lead"]
        );
    }

    // The prompt is a permission prompt: the app may answer it, as the
    // person, through the daemon.
    assert!(lead.prompt_answerable);
    core.approve_session(
        "refund-v2::lead".into(),
        ApprovalDecision::AllowForSession,
        false,
    )
    .await
    .unwrap();
    until(&listener, "answered", |s| s.counts.prompts == 0).await;
    assert!(matches!(
        core.approve_session("refund-v2::lead".into(), ApprovalDecision::Deny, false).await,
        Err(CoreError::Failed { message }) if message.contains("no permission prompt waiting")
    ));
    assert!(daemon.requests().iter().any(|r| matches!(
        r,
        Request::ApproveSession { senator, decision: Decision::AllowForSession }
            if senator.to_string() == "refund-v2::lead"
    )));

    core.stop_session("refund-v2::lead".into()).await.unwrap();
    let s = until(&listener, "stopped", |s| {
        s.sessions.iter().all(|x| !x.running) && s.counts.prompts == 0
    })
    .await;
    assert_eq!(s.menu.prompts, None);
    core.restore_session("reviewer".into()).await.unwrap();
    until(&listener, "restored", |s| {
        s.sessions
            .iter()
            .any(|x| x.label == "reviewer" && x.running)
    })
    .await;
    assert!(matches!(
        core.stop_session("nobody-here".into()).await,
        Err(CoreError::Failed { message }) if message.contains("no session")
    ));
    assert_eq!(listener.prompts.lock().unwrap().len(), 1, "never twice");
    assert!(
        daemon
            .requests()
            .iter()
            .any(|r| matches!(r, Request::Stop { force: false, .. }))
    );
}

#[tokio::test]
async fn the_senate_shows_its_chairs_children_and_uplink() {
    let (dir, socket, world) = setup();
    world.lock().unwrap().status.roles = Some(common::roles());
    let _daemon = FakeDaemon::start(&socket, world);
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    let s = until(&listener, "roles", |s| {
        s.senates.first().is_some_and(|x| !x.chairs.is_empty())
    })
    .await;
    let senate = &s.senates[0];
    let claude = senate
        .committees
        .iter()
        .find(|c| c.agent == "claude")
        .unwrap();
    assert_eq!(claude.duty.as_deref(), Some("reviews refunds"));
    assert_eq!(senate.chairs[0].committee, "refund-v2");
    assert_eq!(senate.chairs[0].chair.as_deref(), Some("[senator::claude]"));
    let child = &senate.children[0];
    assert_eq!(child.name, "carol-desk");
    assert!(child.online);
    assert_eq!(child.seats[0].name, "refund-dev (carol-desk)");
    assert_eq!(child.seats[0].duty.as_deref(), Some("reviews refunds"));
    assert_eq!(
        senate.uplink.as_deref(),
        Some("registered as alice-desk with /acme")
    );
}

/// What a timeline watch saw.
#[derive(Default)]
struct Timeline {
    deltas: Mutex<Vec<senate_app_core::TimelineDelta>>,
    ended: Mutex<Option<Option<String>>>,
}

impl senate_app_core::TimelineListener for Timeline {
    fn on_delta(&self, delta: senate_app_core::TimelineDelta) {
        self.deltas.lock().unwrap().push(delta);
    }
    fn on_end(&self, error: Option<String>) {
        *self.ended.lock().unwrap() = Some(error);
    }
}

#[tokio::test]
async fn sessions_by_committee_their_timelines_and_the_composer() {
    use senate_app_core::{EntryBody, InboxFilter, SessionStatus};

    let (dir, socket, world) = setup();
    {
        let mut w = world.lock().unwrap();
        common::busy_senate(&mut w);
        common::session_tree(&mut w);
        let mut unbound = w.sessions.rows[0].clone();
        unbound.host_id = senate_core::EventId::new();
        unbound.session_id = "unbound-host".into();
        unbound.primary = common::path("codex-unbound");
        unbound.runtime = senate_machine::session::Runtime::Codex;
        unbound.committee = None;
        unbound.prompt = None;
        let mut approval = common::approval("unbound-approval");
        approval.session_id = unbound.session_id.clone();
        w.sessions.rows.push(unbound);
        w.approvals.push(approval);
        w.grow_every = Some(Duration::from_millis(50));
    }
    let _daemon = FakeDaemon::start(&socket, Arc::clone(&world));
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en-US".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    let s = until(&listener, "the session tree", |s| {
        s.sessions.iter().any(|x| x.session_id == "unbound-host")
            && s.approvals.iter().any(|a| a.id == "unbound-approval")
    })
    .await;

    // Every committee, by name. The same tree feeds the sidebar and Quick Jump.
    let names: Vec<_> = s.groups.iter().map(|g| g.title.as_str()).collect();
    assert_eq!(names, ["docs", "infra", "payments", "refund-v2"]);
    assert_eq!(s.groups.iter().map(|g| g.sessions.len()).sum::<usize>(), 8);
    assert!(
        s.inbox_feed
            .filtered(InboxFilter::Gates)
            .iter()
            .any(|item| { item.id == "approval:unbound-approval" })
    );
    let group = |name: &str| s.groups.iter().find(|g| g.title == name).unwrap();
    // refund-v2: its oldest known session is the chair, waiting at a prompt.
    let refund = group("refund-v2");
    assert_eq!(refund.sessions[0].display_name, "lead");
    assert!(refund.sessions[0].chair);
    assert_eq!(refund.sessions[0].status, SessionStatus::NeedsYou);
    assert_eq!(refund.status, Some(SessionStatus::NeedsYou));
    assert!(
        refund
            .sessions
            .iter()
            .any(|x| x.hosted.is_none() && x.status == SessionStatus::Working)
    );
    assert!(
        refund
            .sessions
            .iter()
            .any(|x| x.status == SessionStatus::Stopped)
    );
    // payments: the chair works; the request it put to alice counts there.
    let payments = group("payments");
    assert_eq!(payments.sessions[0].display_name, "ledger");
    assert_eq!(payments.sessions[0].status, SessionStatus::Working);
    assert!(payments.waiting >= 2, "the request and the docket item");
    // docs: its chair is paused, but what it escalated to alice is unread,
    // which comes first.
    let scribe = &group("docs").sessions[0];
    assert_eq!(scribe.status, SessionStatus::Unread);
    assert!(scribe.hosted.as_ref().unwrap().paused);
    let oncall = group("infra")
        .sessions
        .iter()
        .find(|x| x.display_name == "oncall")
        .unwrap();
    assert!(oncall.readable, "Antigravity timelines are supported");
    // A request put to alice is hers to decide; a plain question is not.
    let request = s.inbox.iter().find(|t| t.root == 210).unwrap();
    assert!(request.to_decide);

    // lead's conversation: the tail, then older pages back to the start.
    let page = core
        .timeline("s-claude".into(), None, Some(20))
        .await
        .unwrap();
    assert!(page.available && page.has_older);
    assert_eq!(page.items.len(), 20);
    let last = page.items.last().unwrap();
    assert!(matches!(&last.body, EntryBody::Tool { call } if call.status == "running"));
    let older = core
        .timeline("s-claude".into(), page.first_seq, Some(300))
        .await
        .unwrap();
    assert!(!older.has_older);
    assert_eq!(older.last_seq.unwrap() + 1, page.first_seq.unwrap());
    // This Antigravity fixture has not created a conversation database yet.
    let none = core.timeline("ops-1".into(), None, None).await.unwrap();
    assert!(!none.available);
    assert!(none.unavailable.unwrap().contains("No transcript"));

    // Watched, the running call completes in place, then more is said.
    let seen = Arc::new(Timeline::default());
    core.watch_timeline("s-claude".into(), page.last_seq.unwrap(), seen.clone())
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while seen.deltas.lock().unwrap().len() < 4 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the timeline did not grow"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    core.stop_timeline("s-claude".into());
    let deltas = seen.deltas.lock().unwrap().clone();
    assert!(deltas[0].items.is_empty(), "nothing after the tail yet");
    let done = &deltas[1].items[0];
    assert_eq!(done.seq, last.seq, "the same item, updated");
    assert!(matches!(&done.body, EntryBody::Tool { call } if call.status == "completed"));
    assert!(
        matches!(&deltas[2].items[0].body, EntryBody::Senate { message } if message.thread == Some(140))
    );
    assert!(!deltas[3].working);

    // The composer: a note to lead on refund-v2, as alice.
    // It comes back as the log took it: the card that will show it in the
    // session's conversation carries the same committee and seq.
    let sent = core
        .say("s-claude".into(), "Ship it.".into())
        .await
        .unwrap();
    assert_eq!(sent.committee, "refund-v2");
    assert_eq!(sent.seq, 300);
    let said = world
        .lock()
        .unwrap()
        .requests
        .iter()
        .rev()
        .find_map(|r| match r {
            Request::Say {
                committee,
                to,
                body,
                kind,
                ..
            } => Some((committee.clone(), to.clone(), body.clone(), *kind)),
            _ => None,
        });
    let (committee, to, body, kind) = said.expect("a say request");
    assert_eq!(committee.unwrap().as_str(), "refund-v2");
    assert_eq!(
        to,
        vec![senate_core::Address::senator(&common::path("claude"))]
    );
    assert_eq!(body, "Ship it.");
    assert_eq!(kind, senate_machine::ipc::SayKind::Note);
    assert!(
        matches!(
            core.say("scratch-1".into(), "hi".into()).await,
            Err(CoreError::Invalid { .. })
        ),
        "a session on no committee has nowhere to be spoken to"
    );

    // Pause: stopped and recorded paused.
    let lead = refund.sessions[0].hosted.clone().unwrap();
    core.pause_session(lead.label.clone()).await.unwrap();
    until(&listener, "lead paused", |s| {
        s.groups
            .iter()
            .flat_map(|g| &g.sessions)
            .any(|x| x.session_id == "s-claude" && x.status == SessionStatus::Paused)
    })
    .await;
}

#[tokio::test]
async fn a_settled_thread_reads_with_its_title_without_an_inbox_row() {
    let (dir, socket, world) = setup();
    {
        let mut w = world.lock().unwrap();
        common::busy_senate(&mut w);
        common::session_tree(&mut w);
    }
    let _daemon = FakeDaemon::start(&socket, Arc::clone(&world));
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en-US".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    until(&listener, "online", |s| s.online).await;
    let view = core.thread("refund-v2".into(), 140).await.unwrap();
    assert!(!view.events.is_empty());
    assert_eq!(view.title, "Reviewed the threshold change; fine by me.");
    assert!(!view.kind_label.is_empty());
}

#[tokio::test]
async fn the_default_secretary_is_read_then_ensured_and_a_stopped_one_refused() {
    use senate_app_core::ffi::SecretaryState;
    let (dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, Arc::clone(&world));
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();

    // Read: none yet, and reading changes nothing.
    let none = core.default_secretary().await.unwrap();
    assert_eq!(
        (none.committee.as_str(), none.alias.as_str()),
        ("office", "secretary")
    );
    assert_eq!(none.state, SecretaryState::NotRecorded);
    assert_eq!((none.senator, none.action), (None, None));
    assert_eq!(
        core.default_secretary().await.unwrap().state,
        SecretaryState::NotRecorded
    );

    // Ensure: started, then seated where the sidebar finds it.
    let started = core.ensure_secretary(false).await.unwrap();
    assert_eq!(started.state, SecretaryState::Running);
    assert_eq!(started.action.as_deref(), Some("started"));
    assert_eq!(started.senator.as_deref(), Some(common::SECRETARY));
    until(&listener, "the secretary's session", |s| {
        s.groups.iter().any(|g| {
            g.sessions
                .iter()
                .any(|l| l.committee.as_deref() == Some("office") && l.display_name == "secretary")
        })
    })
    .await;
    assert_eq!(
        core.ensure_secretary(false)
            .await
            .unwrap()
            .action
            .as_deref(),
        Some("already_running")
    );
    assert!(daemon.requests().contains(&Request::EnsureSecretary));

    // Stopped on purpose: refused, with the daemon's words.
    common::seat_secretary(
        &mut world.lock().unwrap(),
        senate_machine::ipc::DefaultSecretaryState::Stopped,
    );
    match core.ensure_secretary(false).await {
        Err(e) => assert!(
            e.to_string()
                .contains("senate session resume office::secretary"),
            "{e}"
        ),
        Ok(s) => panic!("a stopped secretary was ensured: {s:?}"),
    }
}

#[tokio::test]
async fn secretary_prompt_tracks_only_activity_after_its_own_post() {
    use senate_app_core::ffi::{secretary_activity, send_secretary_prompt};
    use senate_core::{Address, CommitteeId, Event, EventId, Kind, meta};
    use senate_machine::ipc::{SayKind, SessionSelector};

    let (dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, Arc::clone(&world));
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    core.start(Arc::new(Listener::default())).unwrap();
    let receipt = send_secretary_prompt(
        core.clone(),
        "What is the status?\n\n[ctx: refund-v2 #140]".into(),
        None,
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        (receipt.committee.as_str(), receipt.root, receipt.seq),
        ("office", 300, 300)
    );

    let committee = CommitteeId::new("office").unwrap();
    let make_answer = |seq, body: &str, provisional| {
        let mut event = Event {
            seq: Seq(seq),
            committee: committee.clone(),
            id: EventId::new(),
            ts: chrono::Utc::now(),
            kind: Kind::Answer,
            from: Address::senator(&common::SECRETARY.parse().unwrap()),
            to: Vec::new(),
            thread: Some(Seq(receipt.root)),
            on_behalf_of: None,
            source: None,
            body: body.into(),
            refs: None,
            mirror: None,
            meta: Default::default(),
        };
        if provisional {
            event.meta.insert(meta::PROVISIONAL.into(), true.into());
        }
        event
    };
    for (seq, body, provisional, progress, reply) in [
        (299, "An earlier answer", false, None, None),
        (301, "Checking", true, Some("Checking"), None),
        (302, "Ready", false, None, Some("Ready")),
    ] {
        world.lock().unwrap().desk_sources.insert(
            (committee.clone(), Seq(receipt.root)),
            make_answer(seq, body, provisional),
        );
        let activity = secretary_activity(core.clone(), receipt.clone())
            .await
            .unwrap();
        assert_eq!(activity.progress.as_deref(), progress);
        assert_eq!(activity.reply.as_deref(), reply);
    }

    let follow_up = send_secretary_prompt(core, "What's next?".into(), Some(receipt.root), false)
        .await
        .unwrap();
    assert_eq!(follow_up.root, receipt.root);
    let requests = daemon.requests();
    // Started once; running after that, it is only read (a paired device
    // would otherwise have to verify a Speaker act for every prompt).
    assert_eq!(
        requests
            .iter()
            .filter(|r| matches!(r, Request::EnsureSecretary))
            .count(),
        1
    );
    assert!(requests.contains(&Request::DefaultSecretary));
    assert!(requests.iter().any(|r| matches!(r,
        Request::Say { session, kind: SayKind::Request, body, thread: None, .. }
        if *session == SessionSelector::default() && body.ends_with("[ctx: refund-v2 #140]"))));
    assert!(requests.iter().any(|r| matches!(
        r,
        Request::Say {
            kind: SayKind::Note,
            thread: Some(Seq(300)),
            ..
        }
    )));
    assert!(requests.iter().any(|r| matches!(
        r,
        Request::Thread {
            thread: Seq(300),
            mark_seen: false,
            ..
        }
    )));
}

#[tokio::test]
async fn direct_overlay_follows_its_recipient_in_the_right_committee() {
    use senate_app_core::ffi::{secretary_activity, send_senator_overlay_prompt};
    use senate_core::{Address, CommitteeId, Event, EventId, Kind, meta};
    use senate_machine::ipc::{SayKind, SessionSelector};

    let (dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, Arc::clone(&world));
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    core.start(Arc::new(Listener::default())).unwrap();
    let committee = CommitteeId::new("refund-v2").unwrap();
    let recipient: Address = "senator::ledger".parse().unwrap();
    let other: Address = "senator::other".parse().unwrap();
    let receipt = send_senator_overlay_prompt(
        core.clone(),
        committee.to_string(),
        recipient.to_string(),
        "Check the ledger".into(),
        None,
    )
    .await
    .unwrap();

    assert_eq!(receipt.committee, committee.to_string());
    assert_eq!(receipt.root, receipt.seq);
    for (from, on_behalf_of, provisional, progress, reply) in [
        (other.clone(), None, false, None, None),
        (recipient.clone(), None, true, Some("Checking"), None),
        (
            Address::Speaker,
            Some(recipient.clone()),
            false,
            None,
            Some("Checking"),
        ),
    ] {
        let event = Event {
            seq: Seq(receipt.seq + 1),
            committee: committee.clone(),
            id: EventId::new(),
            ts: chrono::Utc::now(),
            kind: Kind::Answer,
            from,
            to: Vec::new(),
            thread: Some(Seq(receipt.root)),
            on_behalf_of,
            source: None,
            body: "Checking".into(),
            refs: None,
            mirror: None,
            meta: if provisional {
                [(meta::PROVISIONAL.into(), true.into())]
                    .into_iter()
                    .collect()
            } else {
                Default::default()
            },
        };
        world
            .lock()
            .unwrap()
            .desk_sources
            .insert((committee.clone(), Seq(receipt.root)), event);
        let activity = secretary_activity(core.clone(), receipt.clone())
            .await
            .unwrap();
        assert_eq!(activity.progress.as_deref(), progress);
        assert_eq!(activity.reply.as_deref(), reply);
    }

    let follow_up = send_senator_overlay_prompt(
        core,
        committee.to_string(),
        recipient.to_string(),
        "What's next?".into(),
        Some(receipt.root),
    )
    .await
    .unwrap();
    assert_eq!(follow_up.root, receipt.root);
    let requests = daemon.requests();
    assert!(requests.iter().any(|r| matches!(r,
        Request::Say { session, committee: Some(c), to, kind: SayKind::Request, thread: None, .. }
        if *session == SessionSelector::default() && c == &committee && to == std::slice::from_ref(&recipient))));
    assert!(requests.iter().any(|r| matches!(r,
        Request::Say { committee: Some(c), to, kind: SayKind::Note, thread: Some(root), .. }
        if c == &committee && to == std::slice::from_ref(&recipient) && root.0 == receipt.root)));
    assert!(requests.iter().any(|r| matches!(r,
        Request::Thread { committee: Some(c), thread, mark_seen: false, .. }
        if c == &committee && thread.0 == receipt.root)));
    assert!(
        !requests
            .iter()
            .any(|r| matches!(r, Request::EnsureSecretary))
    );
}

#[cfg(feature = "desktop")]
#[tokio::test]
async fn history_pages_filters_searches_forgets_and_restores() {
    use senate_app_core::history::SearchKind;
    let (dir, socket, world) = setup();
    {
        let mut w = world.lock().unwrap();
        w.sessions = common::hosted_sessions();
        common::busy_senate(&mut w);
        common::session_tree(&mut w);
        common::history(&mut w, 20);
    }
    let daemon = FakeDaemon::start(&socket, Arc::clone(&world));
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();

    // Newest first, a page at a time, to the end.
    let first = core.history(None, None, 8).await.unwrap();
    assert_eq!(first.rows.len(), 8);
    assert!(
        first
            .rows
            .windows(2)
            .all(|w| w[0].last_activity >= w[1].last_activity)
    );
    let mut all = first.rows.clone();
    let mut next = first.next.clone();
    while let Some(cursor) = next {
        let page = core.history(None, Some(cursor), 8).await.unwrap();
        all.extend(page.rows);
        next = page.next;
    }
    assert_eq!(all.len(), 20);
    let gone = all.iter().find(|r| !r.readable).expect("an unreadable one");
    assert!(!gone.restorable);
    let named = &all[0];
    assert!(
        named.label.contains("::"),
        "committee::alias: {}",
        named.label
    );

    // On one committee.
    let payments = core
        .history(Some("payments".into()), None, 50)
        .await
        .unwrap();
    assert!(!payments.rows.is_empty());
    assert!(
        payments
            .rows
            .iter()
            .all(|r| r.committee.as_deref() == Some("payments"))
    );

    // Search: past conversations, and live ones.
    let hits = core
        .search_sessions("ledger migration".into(), None, None, 50)
        .await
        .unwrap();
    assert!(!hits.indexing);
    assert!(
        hits.hits
            .iter()
            .any(|h| !h.live && h.session_id.starts_with("past-")),
        "{hits:?}"
    );
    let hit = &hits.hits[0];
    assert!(
        hit.snippet.to_lowercase().contains("ledger migration"),
        "{}",
        hit.snippet
    );
    let live = core
        .search_sessions("cargo publish".into(), None, None, 50)
        .await
        .unwrap();
    assert!(
        live.hits
            .iter()
            .any(|h| h.live && h.kind == SearchKind::Tool),
        "{live:?}"
    );

    // Forget: the record goes; a live session cannot be forgotten.
    let forgotten = all.iter().find(|r| r.readable).unwrap().session_id.clone();
    core.forget_session(forgotten.clone()).await.unwrap();
    let after = core.history(None, None, 50).await.unwrap();
    assert!(!after.rows.iter().any(|r| r.session_id == forgotten));
    assert!(core.forget_session("s-claude".into()).await.is_err());

    // Restore: it leaves History and runs again, in the sidebar.
    let back = after.rows.iter().find(|r| r.restorable).unwrap().clone();
    core.restore_session(back.label.clone()).await.unwrap();
    until(&listener, "the restored session in the sidebar", |s| {
        s.groups
            .iter()
            .any(|g| g.sessions.iter().any(|l| l.session_id == back.session_id))
    })
    .await;
    let later = core.history(None, None, 50).await.unwrap();
    assert!(!later.rows.iter().any(|r| r.session_id == back.session_id));
    drop(daemon);
}

#[tokio::test]
async fn archived_committees_are_listed_and_unarchived_through_the_facade() {
    let (dir, socket, world) = setup();
    world
        .lock()
        .unwrap()
        .archived
        .push(senate_core::CommitteeId::new("api-test").unwrap());
    let daemon = FakeDaemon::start(&socket, Arc::clone(&world));
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();

    assert_eq!(core.archived_committees().await.unwrap(), ["api-test"]);
    core.unarchive_committee("api-test".into()).await.unwrap();
    assert!(core.archived_committees().await.unwrap().is_empty());
    let requests = daemon.requests();
    assert!(requests.iter().any(|r| matches!(
        r,
        Request::ArchiveCommittee { committee, archived: false, .. } if committee.as_str() == "api-test"
    )));
    // The roster is read again after.
    let unarchived_at = requests
        .iter()
        .position(|r| matches!(r, Request::ArchiveCommittee { .. }))
        .unwrap();
    assert!(
        requests[unarchived_at..]
            .iter()
            .any(|r| matches!(r, Request::Roster)),
        "{requests:?}"
    );
    assert!(matches!(
        core.unarchive_committee("Not A Name".into()).await,
        Err(senate_app_core::ffi::CoreError::Invalid { .. })
    ));
}

#[tokio::test]
async fn committee_activity_records_are_exposed_through_the_facade() {
    use senate_app_core::activity::{ActivityBatch, ActivityListener};
    struct Activity(tokio::sync::mpsc::UnboundedSender<ActivityBatch>);
    impl ActivityListener for Activity {
        fn on_batch(&self, batch: ActivityBatch) {
            let _ = self.0.send(batch);
        }
        fn on_end(&self, error: Option<String>) {
            assert!(error.is_none(), "{error:?}");
        }
    }

    let (dir, socket, world) = setup();
    let _daemon = FakeDaemon::start(&socket, world);
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    core.start(Arc::new(Listener::default())).unwrap();
    let page = core
        .committee_threads("refund-v2".into(), true, Some(1), None)
        .await
        .unwrap();
    assert_eq!(page.rows[0].other_committee.as_deref(), Some("payments"));
    assert_eq!(page.rows[0].last_author.as_deref(), Some("senator::tester"));
    assert_eq!(page.next_cursor.as_deref(), Some("430"));

    let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
    let id = core
        .watch_activity(
            Some(vec!["refund-v2".into()]),
            [("refund-v2".into(), 501)].into_iter().collect(),
            Arc::new(Activity(send)),
        )
        .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(5), receive.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.cursors["refund-v2"], 501);
    let update = tokio::time::timeout(Duration::from_secs(5), receive.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(update.events[0].seq, 502);
    assert_eq!(update.events[0].thread, Some(502));
    core.stop_activity(id);
}

#[cfg(feature = "desktop")]
#[tokio::test]
async fn app_links_read_the_installation_and_resolve_history_ids_without_acting() {
    let (dir, socket, world) = setup();
    common::history(&mut world.lock().unwrap(), 3);
    let ended = world.lock().unwrap().history[0].session_id.clone();
    let daemon = FakeDaemon::start(&socket, Arc::clone(&world));
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    core.start(Arc::new(Listener::default())).unwrap();

    assert_eq!(
        core.observe_installation_id().await.unwrap(),
        common::FAKE_INSTALLATION
    );
    assert_eq!(
        core.observe_history_session(format!("obs-{ended}"))
            .await
            .unwrap(),
        Some(ended)
    );
    assert_eq!(
        core.observe_history_session("obs-missing".into())
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        core.observe_seat_identity(common::FAKE_SEAT.into(), "refund-v2".into())
            .await
            .unwrap()
            .as_deref(),
        Some("claude")
    );
    assert_eq!(
        core.observe_seat_identity(common::FAKE_SEAT.into(), "payments".into())
            .await
            .unwrap(),
        None
    );
    // Reads only: no request that sends, approves, attaches, stops or edits.
    for request in daemon.requests() {
        assert!(
            !matches!(
                request,
                Request::ObserveAdmin {
                    command: senate_observe::AdminRequest::Create { .. }
                        | senate_observe::AdminRequest::Revoke { .. }
                        | senate_observe::AdminRequest::Publish { .. }
                        | senate_observe::AdminRequest::Withdraw { .. }
                }
            ),
            "{request:?}"
        );
    }
    drop(daemon);
}

/// The human's gavel: a decision recorded as the person, alone or as a
/// thread is closed; a refused decision leaves the thread open.
#[tokio::test]
async fn the_person_records_decisions_and_closes_threads_with_one() {
    use senate_app_core::working_set::{close_thread_with_decision, record_decision};

    let (dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, world.clone());
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    core.start(Arc::new(Listener::default())).unwrap();
    let decisions = |world: &Mutex<common::World>| -> Vec<Request> {
        world
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| matches!(r, Request::RecordDecision { .. } | Request::Task { .. }))
            .cloned()
            .collect()
    };

    // Empty: refused here, nothing sent.
    let empty = record_decision(core.clone(), "refund-v2".into(), None, "  ".into()).await;
    assert!(matches!(empty, Err(CoreError::Invalid { .. })), "{empty:?}");
    assert!(decisions(&world).is_empty());

    record_decision(
        core.clone(),
        "refund-v2".into(),
        Some(118),
        "  Refunds over $500 need approval ".into(),
    )
    .await
    .unwrap();
    match decisions(&world).as_slice() {
        [
            Request::RecordDecision {
                committee,
                thread,
                summary,
                id,
            },
        ] => {
            assert_eq!(committee.as_str(), "refund-v2");
            assert_eq!(*thread, Some(Seq(118)));
            assert_eq!(summary, "Refunds over $500 need approval");
            assert!(id.is_some());
        }
        other => panic!("{other:?}"),
    }

    // A refused decision leaves the thread open.
    world.lock().unwrap().requests.clear();
    let refused = close_thread_with_decision(
        core.clone(),
        "refund-v2".into(),
        131,
        Some("refuse this".into()),
    )
    .await;
    assert!(
        matches!(refused, Err(CoreError::Failed { .. })),
        "{refused:?}"
    );
    let sent = decisions(&world);
    assert_eq!(sent.len(), 1);
    assert!(matches!(sent[0], Request::RecordDecision { .. }));

    // Recorded in the thread, then closed.
    world.lock().unwrap().requests.clear();
    close_thread_with_decision(
        core.clone(),
        "refund-v2".into(),
        131,
        Some("Use staging".into()),
    )
    .await
    .unwrap();
    let sent = decisions(&world);
    assert!(
        matches!(
            sent.as_slice(),
            [
                Request::RecordDecision {
                    thread: Some(Seq(131)),
                    ..
                },
                Request::Task {
                    thread: Seq(131),
                    as_person: true,
                    ..
                },
            ]
        ),
        "{sent:?}"
    );

    // Without a decision (or a blank one) it only closes.
    for decision in [None, Some(" ".to_string())] {
        world.lock().unwrap().requests.clear();
        close_thread_with_decision(core.clone(), "refund-v2".into(), 118, decision)
            .await
            .unwrap();
        let sent = decisions(&world);
        assert!(
            matches!(
                sent.as_slice(),
                [Request::Task {
                    thread: Seq(118),
                    ..
                }]
            ),
            "{sent:?}"
        );
    }
    drop(daemon);
}

/// A thread's checklist, a paused session's auto-resume outcome and what
/// holds a session up reach the app.
#[tokio::test]
async fn step_counts_auto_resume_notes_and_status_details_reach_the_app() {
    use senate_machine::ipc::{AutoResume, AutoResumeOutcome};

    let (dir, socket, world) = setup();
    {
        let mut w = world.lock().unwrap();
        w.sessions = common::hosted_sessions();
        // `reviewer` is paused, and the last start could not bring it back.
        w.sessions.rows[1].paused = true;
        let at = chrono::Utc::now();
        w.status.auto_resume = vec![
            AutoResume {
                agent: "reviewer".parse().unwrap(),
                paused_at: at,
                at,
                outcome: AutoResumeOutcome::DirMissing,
                detail: Some("/Users/alice/dev/gone".into()),
                dropped: Vec::new(),
            },
            // Resumed: nothing to say, even were it paused again.
            AutoResume {
                agent: "claude".parse().unwrap(),
                paused_at: at,
                at,
                outcome: AutoResumeOutcome::Resumed,
                detail: None,
                dropped: Vec::new(),
            },
        ];
        let step = |id: &str, done| senate_core::Step {
            id: id.into(),
            label: id.into(),
            done,
        };
        w.threads[0].steps = vec![step("read", true), step("fix", true), step("test", false)];
    }
    let daemon = FakeDaemon::start(&socket, world);
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    let s = until(&listener, "sessions, status and inbox read", |s| {
        s.sessions.len() == 2 && s.inbox.len() == 2 && s.sessions[1].auto_resume_note.is_some()
    })
    .await;

    let lead = &s.sessions[0];
    assert_eq!(lead.status_detail.as_deref(), Some("permission"));
    assert_eq!(lead.auto_resume_note, None);
    let reviewer = &s.sessions[1];
    assert_eq!(reviewer.auto_resume_note.as_deref(), Some("dir_missing"));
    assert_eq!(reviewer.status_detail, None);

    let t118 = s.inbox.iter().find(|t| t.root == 118).unwrap();
    assert_eq!((t118.steps_done, t118.steps_total), (2, 3));
    let t131 = s.inbox.iter().find(|t| t.root == 131).unwrap();
    assert_eq!((t131.steps_done, t131.steps_total), (0, 0));
    drop(daemon);
}

/// Multi-machine groundwork: each line names the compute node its session
/// runs on, `machines` lists the control plane's machines, and a session
/// is started on the machine asked for.
#[tokio::test]
async fn sessions_name_their_machine_and_spawn_goes_where_asked() {
    let (dir, socket, world) = setup();
    {
        let mut w = world.lock().unwrap();
        w.sessions = common::hosted_sessions();
        w.sessions.rows[1].machine = Some("studio".into());
        w.machines.machines.push(senate_machine::ipc::MachineInfo {
            name: "studio".into(),
            is_local: false,
            online: false,
            os: "linux".into(),
            arch: "x86_64".into(),
            version: "0.35.0".into(),
            connected_at: None,
            last_seen: Some(1_700_000_000),
            profiles: vec![senate_machine::ipc::NodeProfile {
                name: "deep".into(),
                runtime: "claude".into(),
                note: "long reviews".into(),
            }],
            trusted_repos: vec!["/srv/repo".into()],
            session_count: 1,
            hardware: Some("macstudio".into()),
            update_capable: true,
            update_available: Some("0.38.0".into()),
            update_phase: Some("available".into()),
        });
    }
    let daemon = FakeDaemon::start(&socket, Arc::clone(&world));
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    let s = until(&listener, "the session tree", |s| {
        s.groups.iter().flat_map(|g| &g.sessions).count() == 2
    })
    .await;
    let machine = |id: &str| {
        s.groups
            .iter()
            .flat_map(|g| &g.sessions)
            .find(|l| l.session_id == id)
            .unwrap()
            .machine
            .clone()
    };
    assert_eq!(machine("s-claude"), None, "on the machine that answered");
    assert_eq!(machine("s-reviewer").as_deref(), Some("studio"));

    let machines = core.machines().await.unwrap();
    assert_eq!(
        machines,
        vec![
            senate_app_core::MachineSummary {
                name: "alice-mac".into(),
                is_local: true,
                is_here: true,
                online: true,
                os: "macos".into(),
                arch: "aarch64".into(),
                version: "0.0.0".into(),
                session_count: 0,
                profiles: vec![],
                hardware: None,
                update_capable: false,
                update_available: None,
                update_phase: None,
            },
            senate_app_core::MachineSummary {
                name: "studio".into(),
                is_local: false,
                is_here: false,
                online: false,
                os: "linux".into(),
                arch: "x86_64".into(),
                version: "0.35.0".into(),
                session_count: 1,
                profiles: vec![senate_app_core::LaunchProfileView {
                    name: "deep".into(),
                    runtime: "claude".into(),
                    model: None,
                    note: "long reviews".into(),
                }],
                hardware: Some("macstudio".into()),
                update_capable: true,
                update_available: Some("0.38.0".into()),
                update_phase: Some("available".into()),
            },
        ]
    );

    let spawn = |machine: Option<&str>| {
        core.spawn_session(
            "refund-v2".into(),
            None,
            Some("claude".into()),
            "/srv/repo".into(),
            None,
            None,
            machine.map(Into::into),
        )
    };
    assert_eq!(
        spawn(Some("studio")).await.unwrap().session_id,
        "s-spawned@studio"
    );
    assert_eq!(spawn(None).await.unwrap().session_id, "s-spawned@here");
    assert_eq!(
        spawn(Some("  ")).await.unwrap().session_id,
        "s-spawned@here",
        "a blank machine is the daemon's own"
    );
    assert!(matches!(
        spawn(Some("no such/machine")).await,
        Err(CoreError::Invalid { message }) if message.contains("machine")
    ));
    let spawned: Vec<_> = daemon
        .requests()
        .into_iter()
        .filter_map(|r| match r {
            Request::Spawn { machine, .. } => Some(machine.map(|m| m.to_string())),
            _ => None,
        })
        .collect();
    assert_eq!(spawned, [Some("studio".to_string()), None, None]);
}

/// Open proposals are in the snapshot and the Inbox; the reader gets one
/// whole; a vote names the revision read, and a newer one is refused as
/// stale rather than voted on.
#[tokio::test]
async fn proposals_reach_the_inbox_and_a_vote_names_the_revision_read() {
    use senate_app_core::{InboxFilter, InboxItemPayload, ProposalEffectKind, ProposalStateView};
    let (dir, socket, world) = setup();
    common::governance(&mut world.lock().unwrap());
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    let s = until(&listener, "two open proposals", |s| {
        s.open_proposals.len() == 2
    })
    .await;
    // Longest open first, and each is one Inbox item that needs the person.
    assert_eq!(
        s.open_proposals
            .iter()
            .map(|p| p.root_seq)
            .collect::<Vec<_>>(),
        [300, 310]
    );
    assert_eq!(s.counts.proposals, 2);
    assert_eq!(s.inbox_feed.counts.proposals, 2);
    let needs_me = senate_app_core::filter_inbox_items(s.inbox_feed.clone(), InboxFilter::NeedsMe);
    let proposal_ids: Vec<_> = needs_me
        .iter()
        .filter(|i| matches!(i.payload, InboxItemPayload::Proposal { .. }))
        .map(|i| i.id.as_str())
        .collect();
    assert_eq!(
        proposal_ids,
        ["proposal:refund-v2:300", "proposal:refund-v2:310"]
    );
    let first = &s.open_proposals[0];
    assert_eq!(first.effect_kind, ProposalEffectKind::StandingOrder);
    assert_eq!(first.origin_order.as_deref(), Some("triage"));
    assert_eq!(first.revision_short.len(), 6);

    // The reader: the whole execution contract, prompt and all.
    let detail = core.proposal_detail("refund-v2".into(), 300).await.unwrap();
    assert_eq!(detail.state, ProposalStateView::Open);
    assert_eq!(detail.revision_count, 1);
    assert_eq!(detail.matters, ["REF-1"]);
    let spec = detail.order_spec.clone().unwrap();
    assert_eq!(spec.prompt, common::order_spec("nightly-audit").prompt);
    assert_eq!(spec.scope_label, "Worktree: alice-mac · refund-service");
    assert_eq!(spec.cron.as_deref(), Some("0 3 * * *"));
    assert_eq!(spec.tz.as_deref(), Some("Europe/Berlin"));
    assert!(spec.silent_when_green && spec.has_intake);
    assert_eq!(
        spec.intake_dispatch,
        Some(senate_app_core::IntakeDispatchView::OnSchedule)
    );
    assert_eq!((spec.batch_limit, spec.max_pending), (5, 50));
    assert!(detail.body_markdown.contains("## Why"));
    assert!(
        detail.body_html.contains("<strong>a person"),
        "{}",
        detail.body_html
    );

    // A newer revision arrives while the person reads the old one.
    let read = detail.revision.clone();
    common::revise(&mut world.lock().unwrap(), &common::committee(), 300);
    let stale = core
        .resolve_proposal("refund-v2".into(), 300, read.clone(), true, None, false)
        .await
        .unwrap_err();
    assert!(
        matches!(&stale, CoreError::Stale { message } if message.contains("newer revision (Rev 2)")),
        "{stale:?}"
    );
    assert!(world.lock().unwrap().requests.iter().any(|r| matches!(
        r,
        Request::ProposalResolve { expected_revision, .. } if expected_revision.to_string() == read
    )));
    let again = core.proposal_detail("refund-v2".into(), 300).await.unwrap();
    assert_eq!(again.revision_count, 2);
    let approved = core
        .resolve_proposal(
            "refund-v2".into(),
            300,
            again.revision.clone(),
            true,
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(approved.state, ProposalStateView::Approved);
    assert!(approved.vote.as_ref().unwrap().approved);

    // A rejection carries its reason, trimmed, for the order's next runs.
    let decision = core.proposal_detail("refund-v2".into(), 310).await.unwrap();
    assert_eq!(decision.effect_kind, ProposalEffectKind::Decision);
    assert!(decision.order_spec.is_none() && decision.agenda_spec.is_none());
    let rejected = core
        .resolve_proposal(
            "refund-v2".into(),
            310,
            decision.revision.clone(),
            false,
            Some("  not now  ".into()),
            false,
        )
        .await
        .unwrap();
    let vote = rejected.vote.unwrap();
    assert!(!vote.approved);
    assert_eq!(vote.reason.as_deref(), Some("not now"));
    assert!(world.lock().unwrap().requests.iter().any(|r| matches!(
        r,
        Request::ProposalResolve {
            action: senate_core::api::ProposalAction::Reject { reason: Some(reason) },
            ..
        } if reason == "not now"
    )));
    // Voting again on what is already resolved is stale too.
    let late = core
        .resolve_proposal(
            "refund-v2".into(),
            310,
            decision.revision,
            true,
            None,
            false,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&late, CoreError::Stale { message } if message.contains("already rejected")),
        "{late:?}"
    );
    let s = until(&listener, "no open proposals", |s| {
        s.open_proposals.is_empty()
    })
    .await;
    assert_eq!(s.inbox_feed.counts.proposals, 0);

    // Listing by state.
    let all = core
        .proposals("refund-v2".into(), senate_app_core::ProposalFilterView::All)
        .await
        .unwrap();
    assert_eq!(
        all.iter().map(|p| p.root_seq).collect::<Vec<_>>(),
        [310, 300, 290]
    );
    let bad = core
        .resolve_proposal(
            "refund-v2".into(),
            300,
            "not-a-revision".into(),
            true,
            None,
            false,
        )
        .await
        .unwrap_err();
    assert!(matches!(bad, CoreError::Invalid { .. }));
}

/// An action proposal reaches the Inbox as one; its reader gets the exact
/// canonical rendering every surface shows, hidden characters escaped; and
/// approving it reports the dispatch the server wrote to the seat.
#[tokio::test]
async fn an_action_proposal_shows_its_exact_spec_and_reports_its_dispatch() {
    use senate_app_core::{
        ActionParamView, InboxFilter, InboxItemPayload, ProposalEffectKind, ProposalStateView,
    };
    let (dir, socket, world) = setup();
    {
        let mut w = world.lock().unwrap();
        common::governance(&mut w);
        common::action_proposal(&mut w);
    }
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    let s = until(&listener, "three open proposals", |s| {
        s.open_proposals.len() == 3
    })
    .await;
    let action = s.open_proposals.iter().find(|p| p.root_seq == 320).unwrap();
    assert_eq!(action.effect_kind, ProposalEffectKind::Action);
    let needs_me = senate_app_core::filter_inbox_items(s.inbox_feed.clone(), InboxFilter::NeedsMe);
    assert!(needs_me.iter().any(|i| {
        i.id == "proposal:refund-v2:320" && matches!(i.payload, InboxItemPayload::Proposal { .. })
    }));
    let listed = core
        .proposals(
            "refund-v2".into(),
            senate_app_core::ProposalFilterView::Open,
        )
        .await
        .unwrap();
    assert_eq!(
        listed
            .iter()
            .find(|p| p.root_seq == 320)
            .map(|p| p.effect_kind),
        Some(ProposalEffectKind::Action)
    );

    // The reader: the exact bytes, shared with every other surface.
    let detail = core.proposal_detail("refund-v2".into(), 320).await.unwrap();
    assert_eq!(detail.effect_kind, ProposalEffectKind::Action);
    assert!(detail.agenda_spec.is_none() && detail.order_spec.is_none());
    assert_eq!(detail.dispatch_seq, None);
    let spec = detail.action_spec.clone().unwrap();
    assert_eq!(spec.canonical, common::action_spec().render_canonical());
    assert_eq!(
        spec.canonical,
        "action: deploy\n\
         seat: senator::deployer\n\
         commit_sha: 0123456789abcdef0123456789abcdef01234567\n\
         expires_at: 2030-01-02T03:04:05Z\n\
         params:\n  \
         region: eu\\u{200b}-west\n  \
         target: prod\\u{202e}gnp.exe"
    );
    assert!(!spec.canonical.contains(['\u{202E}', '\u{200B}']));
    assert_eq!(spec.seat, "senator::deployer");
    assert_eq!(spec.action, "deploy");
    assert_eq!(
        spec.commit_sha.as_deref(),
        Some("0123456789abcdef0123456789abcdef01234567")
    );
    assert_eq!(
        spec.expires_at,
        Some(std::time::UNIX_EPOCH + Duration::from_secs(1_893_553_445))
    );
    // Params in key order, each value escaped as the canonical shows it.
    assert_eq!(
        spec.params,
        [
            ActionParamView {
                key: "region".into(),
                value: "eu\\u{200b}-west".into(),
            },
            ActionParamView {
                key: "target".into(),
                value: "prod\\u{202e}gnp.exe".into(),
            },
        ]
    );

    // Approving it names the revision read and reports the dispatch.
    let approved = core
        .resolve_proposal(
            "refund-v2".into(),
            320,
            detail.revision.clone(),
            true,
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(approved.state, ProposalStateView::Approved);
    assert_eq!(approved.dispatch_seq, Some(371));
    assert_eq!(approved.action_spec, Some(spec));
    assert!(world.lock().unwrap().requests.iter().any(|r| matches!(
        r,
        Request::ProposalResolve {
            root_seq: Seq(320),
            action: senate_core::api::ProposalAction::Approve,
            expected_revision,
            ..
        } if expected_revision.to_string() == detail.revision
    )));
    // A rejection writes no dispatch.
    let decision = core.proposal_detail("refund-v2".into(), 310).await.unwrap();
    let rejected = core
        .resolve_proposal(
            "refund-v2".into(),
            310,
            decision.revision,
            false,
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(rejected.dispatch_seq, None);
}

/// The Governance sheet's one read, and what the person does from it.
#[tokio::test]
async fn committee_governance_reads_agendas_and_orders_and_acts_on_them() {
    use senate_app_core::{OrderLifecycleAction, OrderOutcomeView, OrderStateView};
    let (dir, socket, world) = setup();
    common::governance(&mut world.lock().unwrap());
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    until(&listener, "online", |s| s.online).await;

    let g = core.committee_governance("refund-v2".into()).await.unwrap();
    // The Senate-wide agendas in force only, read-only beside the committee's.
    assert_eq!(
        g.office_agendas
            .iter()
            .map(|a| (a.name.as_str(), a.read_only, a.committee.as_str()))
            .collect::<Vec<_>>(),
        [("security", true, "office")]
    );
    assert_eq!(
        g.agendas
            .iter()
            .map(|a| (a.name.as_str(), a.active, a.read_only))
            .collect::<Vec<_>>(),
        [("q4-refunds", true, false), ("ledger", false, false)]
    );
    assert_eq!(g.proposals.len(), 3);
    let order = &g.orders[0];
    assert_eq!(order.spec.name, "nightly-audit");
    assert_eq!(order.spec.state, OrderStateView::Active);
    assert_eq!(order.last_outcome, Some(OrderOutcomeView::Finding));
    assert_eq!(order.pending, 3);
    assert_eq!(order.pending_matters, ["REF-1", "REF-2", "REF-3"]);
    assert_eq!(order.rejections[0].reason.as_deref(), Some("too broad"));
    assert!(order.next_tick.is_some());

    // On office itself, its agendas are its own.
    let office = core.committee_governance("office".into()).await.unwrap();
    assert!(office.office_agendas.is_empty());
    assert_eq!(office.agendas.len(), 2);

    // An office the person cannot read leaves the committee's view whole.
    world
        .lock()
        .unwrap()
        .governance
        .forbidden
        .push(senate_core::CommitteeId::new("office").unwrap());
    let g = core.committee_governance("refund-v2".into()).await.unwrap();
    assert!(g.office_agendas.is_empty());
    assert_eq!(g.agendas.len(), 2);

    // New, edit and close an agenda.
    core.save_agenda(
        "refund-v2".into(),
        "launch".into(),
        " Launch ".into(),
        true,
        "Ship it.".into(),
        false,
    )
    .await
    .unwrap();
    core.save_agenda(
        "refund-v2".into(),
        "q4-refunds".into(),
        "Q4 refunds".into(),
        false,
        String::new(),
        false,
    )
    .await
    .unwrap();
    let g = core.committee_governance("refund-v2".into()).await.unwrap();
    assert_eq!(
        g.agendas
            .iter()
            .map(|a| (a.name.as_str(), a.title.as_str(), a.active))
            .collect::<Vec<_>>(),
        [
            ("q4-refunds", "Q4 refunds", false),
            ("launch", "Launch", true),
            ("ledger", "Ledger", false)
        ]
    );
    let refused = core
        .save_agenda(
            "refund-v2".into(),
            "bad name!".into(),
            "x".into(),
            true,
            String::new(),
            false,
        )
        .await
        .unwrap_err();
    assert!(matches!(refused, CoreError::Invalid { .. }), "{refused:?}");

    // Run now, pause, the backlog and a dismissal, a new intake token.
    let run = core
        .run_order_now(
            "refund-v2".into(),
            "nightly-audit".into(),
            vec!["REF-2".into()],
        )
        .await
        .unwrap();
    assert_eq!(run, 900);
    assert!(world.lock().unwrap().requests.iter().any(|r| matches!(
        r,
        Request::OrderRunNow { matters, .. } if matters == &["REF-2".to_string()]
    )));
    core.set_order_state(
        "refund-v2".into(),
        "nightly-audit".into(),
        OrderLifecycleAction::Pause,
        false,
    )
    .await
    .unwrap();
    let g = core.committee_governance("refund-v2".into()).await.unwrap();
    assert_eq!(g.orders[0].spec.state, OrderStateView::Paused);
    assert_eq!(g.orders[0].state_changed_by.as_deref(), Some("alice"));
    let matters = core
        .order_pending_matters("refund-v2".into(), "nightly-audit".into())
        .await
        .unwrap();
    assert_eq!(matters.len(), 3);
    assert_eq!(matters[1].body, "Refund REF-2 looks off.");
    core.dismiss_order_matter("refund-v2".into(), "nightly-audit".into(), "REF-2".into())
        .await
        .unwrap();
    let matters = core
        .order_pending_matters("refund-v2".into(), "nightly-audit".into())
        .await
        .unwrap();
    assert_eq!(
        matters
            .iter()
            .map(|m| m.matter.as_str())
            .collect::<Vec<_>>(),
        ["REF-1", "REF-3"]
    );
    let token = core
        .issue_order_intake_token(
            "refund-v2".into(),
            "nightly-audit".into(),
            Some("ci".into()),
            false,
        )
        .await
        .unwrap();
    assert!(token.starts_with("so1."), "{token}");
    assert!(world.lock().unwrap().requests.iter().any(|r| matches!(
        r,
        Request::OrderTokenManage {
            admin: senate_core::api::OrderTokenAdmin::Issue { label: Some(l) },
            ..
        } if l == "ci"
    )));
    let missing = core
        .run_order_now("refund-v2".into(), "nope".into(), Vec::new())
        .await
        .unwrap_err();
    assert!(
        matches!(&missing, CoreError::Failed { message } if message.contains("404")),
        "{missing:?}"
    );
}

/// What a terminal stream said.
#[derive(Default)]
struct Screen {
    sizes: Mutex<Vec<(u16, u16)>>,
    screens: Mutex<Vec<Vec<u8>>>,
    output: Mutex<Vec<u8>>,
    ended: Mutex<Option<Option<String>>>,
}

impl senate_app_core::TerminalListener for Screen {
    fn on_size(&self, rows: u16, cols: u16) {
        self.sizes.lock().unwrap().push((rows, cols));
    }
    fn on_screen(&self, bytes: Vec<u8>) {
        self.screens.lock().unwrap().push(bytes);
    }
    fn on_output(&self, bytes: Vec<u8>) {
        self.output.lock().unwrap().extend(bytes);
    }
    fn on_end(&self, error: Option<String>) {
        *self.ended.lock().unwrap() = Some(error);
    }
}

async fn eventually(what: &str, ok: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// On this Mac's own daemon, a session another machine of its cluster
/// runs is watched and attached through the daemon, which relays it: the
/// same frames as from a paired Mac, and the daemon's refusal as it said
/// it.
#[tokio::test]
async fn a_cluster_sessions_terminal_opens_through_the_local_daemon() {
    let (dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, world);
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    assert!(!core.is_remote());

    // Watched: the size, a whole screen, then output.
    let watched = Arc::new(Screen::default());
    let watch = core
        .open_watch("node-session-1".into(), watched.clone())
        .unwrap();
    assert!(!watch.interactive());
    eventually("the watch's output", || {
        watched.output.lock().unwrap().as_slice() == b"more"
    })
    .await;
    assert_eq!(watched.sizes.lock().unwrap().as_slice(), &[(24, 80)]);
    assert_eq!(
        watched.screens.lock().unwrap().as_slice(),
        &[b"hello".to_vec()]
    );
    watch.close();

    // Attached: the size first, then the keys, as the remote protocol's
    // frames (the fake sends them back as output).
    let attached = Arc::new(Screen::default());
    let attach = core
        .open_attach("node-session-1".into(), 30, 100, attached.clone(), true)
        .unwrap();
    assert!(attach.interactive());
    let mut expected = vec![1];
    expected.extend_from_slice(&30u16.to_be_bytes());
    expected.extend_from_slice(&100u16.to_be_bytes());
    eventually("the resize frame", || {
        attached.output.lock().unwrap().as_slice() == expected.as_slice()
    })
    .await;
    assert!(attach.send_keys(b"ls\r".to_vec()));
    expected.extend_from_slice(&[2, 0, 3]);
    expected.extend_from_slice(b"ls\r");
    eventually("the keys frame", || {
        attached.output.lock().unwrap().as_slice() == expected.as_slice()
    })
    .await;
    attach.close();
    let asked: Vec<Request> = daemon
        .requests()
        .into_iter()
        .filter(|request| matches!(request, Request::SessionTerminal { .. }))
        .collect();
    assert_eq!(
        asked,
        vec![
            Request::SessionTerminal {
                session_id: "node-session-1".into(),
                attach: false,
                report_views: false,
            },
            Request::SessionTerminal {
                session_id: "node-session-1".into(),
                attach: true,
                report_views: false,
            },
        ]
    );

    // Refused by the daemon: the stream ends with what it said.
    let refused = Arc::new(Screen::default());
    let _stream = core.open_watch("unknown".into(), refused.clone()).unwrap();
    eventually("the refusal", || refused.ended.lock().unwrap().is_some()).await;
    let error = refused.ended.lock().unwrap().clone().unwrap().unwrap();
    assert!(
        error.contains("machine macbook cannot be reached now"),
        "{error}"
    );
    drop(daemon);
}

/// Updating from the app: the status reads the daemon's policy and
/// release; confirming sends exactly the policy the daemon said waits, and
/// nothing when none does; applying sends a version and machine names only,
/// refusing anything else before the wire.
#[tokio::test]
async fn update_status_confirm_and_apply_speak_the_daemons_terms() {
    use senate_machine::config::{UpdateConfig, UpdateMode};
    let (dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, Arc::clone(&world));
    let core = AppCore::new(Some(dir.path().display().to_string()), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();

    let status = core.update_status().await.unwrap();
    assert_eq!(status.current_version, "0.37.2");
    assert_eq!(status.latest_version.as_deref(), Some("0.38.0"));
    assert!(status.update_available);
    assert_eq!(status.phase, "available");
    assert_eq!(status.policy.effective.mode, "off");
    assert!(!status.policy.effective.remote);
    let pending = status.policy.pending_confirmation.clone().unwrap();
    assert_eq!((pending.mode.as_str(), pending.remote), ("auto", true));
    assert!(status.policy.capable);

    let confirmed = core.confirm_update_policy(false).await.unwrap();
    assert_eq!(confirmed.policy.pending_confirmation, None);
    assert_eq!(confirmed.policy.effective.mode, "auto");
    assert!(confirmed.policy.effective.remote);
    let asked = UpdateConfig {
        mode: UpdateMode::Auto,
        remote: true,
    };
    let confirms = |daemon: &FakeDaemon| {
        daemon
            .requests()
            .into_iter()
            .filter(|r| matches!(r, Request::UpdatePolicyConfirm { .. }))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        confirms(&daemon),
        vec![Request::UpdatePolicyConfirm {
            expected: Some(asked)
        }]
    );
    // Nothing waits now: nothing is sent.
    let again = core.confirm_update_policy(false).await.unwrap();
    assert_eq!(again.policy.effective.mode, "auto");
    assert_eq!(confirms(&daemon).len(), 1);

    // The file changed after the person was shown it: the daemon refuses.
    world.lock().unwrap().update.policy.pending_confirmation = Some(UpdateConfig {
        mode: UpdateMode::Notify,
        remote: false,
    });
    assert!(matches!(
        core.confirm_update_policy(false).await,
        Err(CoreError::Failed { message }) if message.contains("changed")
    ));

    let applied = core
        .apply_update(
            Some(" v0.38.0 ".into()),
            true,
            vec!["macbook".into(), "".into(), "macbook".into()],
            false,
        )
        .await
        .unwrap();
    assert_eq!(applied.version, "v0.38.0");
    assert_eq!(applied.phase, "swapped");
    assert!(!applied.restart_required);
    assert_eq!(applied.notes, vec!["macbook: requested".to_string()]);
    let latest = core.apply_update(None, false, vec![], false).await.unwrap();
    assert_eq!(latest.version, "0.38.0");
    assert!(latest.restart_required);
    assert_eq!(core.update_status().await.unwrap().phase, "swapped");

    for (version, machines) in [
        (
            Some("https://example.com/senate.tar.gz".to_string()),
            vec![],
        ),
        (None, vec!["no such/machine".to_string()]),
    ] {
        assert!(matches!(
            core.apply_update(version, true, machines, false).await,
            Err(CoreError::Invalid { .. })
        ));
    }
    let applies: Vec<Request> = daemon
        .requests()
        .into_iter()
        .filter(|r| matches!(r, Request::UpdateApply { .. }))
        .collect();
    assert_eq!(
        applies,
        vec![
            Request::UpdateApply {
                version: Some("v0.38.0".into()),
                restart: true,
                machines: vec!["macbook".into()],
            },
            Request::UpdateApply {
                version: None,
                restart: false,
                machines: vec![],
            },
        ],
        "the refused ones never reached the daemon"
    );
    drop(daemon);
}
