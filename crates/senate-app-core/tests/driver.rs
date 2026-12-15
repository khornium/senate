//! The app's driver against a fake daemon on a temp unix socket: the `watch`
//! stream, reconnecting, and the inbox / take / close / approve / docket
//! round trips, all in the bridge's own wire types.

// The macOS app's core, tested against Unix-socket fakes.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use senate_app_core::AppState;
use senate_app_core::link::{Backoff, Driver, Link, PUBLISH_EVERY, Sink};
use senate_app_core::model::{Action, Failure, Model};
use senate_core::{Locale, Seq, StatusState};
use senate_machine::approvals::{Approval, Decision, ResolvedBy};
use senate_machine::ipc::{Request, WatchEvent};

use common::{FakeDaemon, World, alice, approval, committee, path, setup, suspended};

#[derive(Default, Clone)]
struct Recorder {
    notified: Arc<Mutex<Vec<String>>>,
    /// When the sink was handed each model, and the last one.
    handed: Arc<Mutex<(Vec<tokio::time::Instant>, Option<Model>)>>,
    /// Per approval notified: whether the model handed before it held it.
    held: Arc<Mutex<Vec<bool>>>,
}

impl Sink for Recorder {
    fn changed(&self, model: &Model) {
        let mut handed = self.handed.lock().unwrap();
        handed.0.push(tokio::time::Instant::now());
        handed.1 = Some(model.clone());
    }
    fn approval_arrived(&self, approval: &Approval) {
        let held = self
            .handed
            .lock()
            .unwrap()
            .1
            .as_ref()
            .is_some_and(|m| m.approvals.contains_key(&approval.id));
        self.held.lock().unwrap().push(held);
        self.notified.lock().unwrap().push(approval.id.clone());
    }
}

const FAST: Backoff = Backoff {
    min: Duration::from_millis(20),
    max: Duration::from_millis(100),
};

fn driver(socket: &std::path::Path, locale: Locale) -> (Arc<Driver<Recorder>>, Recorder) {
    let sink = Recorder::default();
    let driver = Driver::new(Link::new(socket), sink.clone(), FAST, locale);
    tokio::spawn(Arc::clone(&driver).run());
    (driver, sink)
}

fn state<S: Sink>(driver: &Driver<S>) -> AppState {
    AppState::from_model(&driver.model(), Utc::now())
}

async fn until<S: Sink>(
    driver: &Driver<S>,
    what: &str,
    mut ok: impl FnMut(&AppState) -> bool,
) -> AppState {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let s = state(driver);
        if ok(&s) {
            return s;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}; last state: {s:#?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn offline_then_online_with_every_part_of_the_model() {
    let (_dir, socket, world) = setup();
    let (driver, sink) = driver(&socket, Locale::En);

    let s = until(&driver, "offline with a reason", |s| {
        !s.online && s.offline_reason.is_some()
    })
    .await;
    assert_eq!(s.menu.title, "Senate: offline");
    assert!(s.offline_reason.unwrap().starts_with("cannot connect to "));
    assert!(s.senates.is_empty() && s.agents.is_empty());

    let _daemon = FakeDaemon::start(&socket, world);
    let s = until(&driver, "inbox, approvals and docket", |s| {
        s.online && s.inbox.len() == 2 && s.approvals.len() == 1 && s.counts.docket == 2
    })
    .await;
    assert_eq!(s.person.as_deref(), Some("alice"));

    // The one Senate the daemon serves, who the person is in it, and the
    // agent of hers presiding.
    assert_eq!(s.senates.len(), 1);
    let senate = &s.senates[0];
    assert_eq!(senate.key, "alice-desk");
    assert_eq!(senate.senate.as_deref(), Some("alice-desk"));
    assert!(senate.primary);
    assert_eq!(senate.me, "[senator::alice]");
    assert_eq!(senate.title, "Senate alice-desk");
    assert_eq!(senate.speaker.as_deref(), Some("[senator::claude]"));
    assert_eq!(senate.presiding_agent.as_deref(), Some("claude"));
    assert_eq!(senate.committees[0].stream, "live");

    // The person's agents, with what waits on each: those with a stream on
    // this machine (not `reviewer` or `tester`, which only the docket names).
    let agents: Vec<_> = s
        .agents
        .iter()
        .map(|a| {
            (
                a.path.as_str(),
                a.senate.as_str(),
                a.pending,
                a.presiding,
                a.inbox,
            )
        })
        .collect();
    assert_eq!(
        agents,
        vec![
            ("claude", "alice-desk", 1, true, true),
            ("codex", "alice-desk", 1, false, true),
        ]
    );
    assert_eq!(s.agents[1].runtime.as_deref(), Some("codex"));

    // The merged inbox lists each thread once, with its mentions bracketed.
    assert_eq!(s.inbox[0].from, "[speaker::copilot]");
    assert_eq!(s.inbox[0].for_agents, vec!["claude".to_string()]);
    assert_eq!(s.inbox[1].for_agents, vec!["codex".to_string()]);
    assert_eq!(s.inbox[0].state, "suspended");
    assert_eq!(s.inbox[0].triage_label.as_deref(), Some("needs a person"));

    // The Codex panel and its approval.
    assert_eq!(s.codex.len(), 1);
    assert_eq!(s.codex[0].agent, "codex");
    assert_eq!(s.codex[0].approvals, 1);
    assert_eq!(
        *sink.notified.lock().unwrap(),
        vec!["019a-thread:7".to_string()]
    );

    // The docket of the Senate claude presides over, read-only.
    assert_eq!(s.docket.len(), 1);
    let d = &s.docket[0];
    assert_eq!(d.senate, "alice-desk");
    assert_eq!(d.title, "Senate alice-desk");
    assert_eq!(d.speaker.as_deref(), Some("[senator::claude]"));
    assert_eq!(d.committees[0].items.len(), 2);
    let pick = &d.committees[0].items[0];
    assert_eq!(pick.awaiting, "pick");
    assert_eq!(pick.by, "[senator::alice]");
    assert!(pick.why.starts_with("route to one of [senator::reviewer]"));
    assert_eq!(d.committees[0].items[1].awaiting, "away");
    assert_eq!(
        d.committees[0].seats[0].checkpoint.as_deref(),
        Some("lint config moved to the repo root")
    );

    // The menu: threads, approvals and what awaits the Speaker the
    // person's agent holds all wait on the person.
    assert_eq!(s.menu.title, "Senate: online as alice");
    assert_eq!(s.menu.pending, "2 pending threads, 1 approval");
    assert_eq!(s.menu.badge.as_deref(), Some("5"));
    assert_eq!(
        s.menu.docket.as_deref(),
        Some("Docket: 2 awaiting the Speaker")
    );
    assert_eq!(s.menu.lines[0], "claude · refund-v2 · live · seq 120");
    assert_eq!(s.counts.pending, 5);
}

#[tokio::test]
async fn the_docket_is_read_only_and_only_asked_for_while_presiding() {
    let (_dir, socket, world) = setup();
    world.lock().unwrap().status = common::status_alone(vec![]);
    let daemon = FakeDaemon::start(&socket, world.clone());
    let (driver, _) = driver(&socket, Locale::En);
    let s = until(&driver, "online", |s| s.online && s.inbox.len() == 2).await;
    assert!(s.docket.is_empty());
    assert_eq!(s.menu.docket, None);
    assert_eq!(s.senates.len(), 1);

    // Nobody presides: no docket is ever requested.
    assert!(
        !daemon
            .requests()
            .iter()
            .any(|r| matches!(r, Request::Docket { .. }))
    );

    // Whatever the app does, it never routes, covers or refers.
    driver
        .act(Action::Answer {
            committee: committee(),
            thread: Seq(118),
            body: "ok".into(),
        })
        .await
        .unwrap();
    assert!(daemon.requests().iter().all(|r| !matches!(
        r,
        Request::Route { .. } | Request::Cover { .. } | Request::Refer { .. }
    )));
}

#[tokio::test]
async fn an_escalated_thread_is_listed_once_and_belongs_to_every_agent() {
    let (_dir, socket, world) = setup();
    {
        let mut w = world.lock().unwrap();
        let mut t = suspended(150, "ship it?", "claude");
        t.escalated_to = Some(alice());
        w.threads = vec![t];
    }
    let _daemon = FakeDaemon::start(&socket, world);
    let (driver, _) = driver(&socket, Locale::En);
    let s = until(&driver, "the escalated thread", |s| s.inbox.len() == 1).await;
    let t = &s.inbox[0];
    assert!(t.escalated);
    assert_eq!(t.escalated_to.as_deref(), Some("[senator::alice]"));
    assert_eq!(t.for_agents, vec!["claude".to_string()]);
    // It waits on the person whichever agent it was for: both agents count it.
    let pending: Vec<_> = s.agents.iter().map(|a| a.pending).collect();
    assert_eq!(&pending[..2], &[1, 1]);
    assert_eq!(s.counts.threads, 1);
}

#[tokio::test]
async fn reply_take_and_close_round_trip() {
    let (_dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, world);
    let (driver, _) = driver(&socket, Locale::En);
    until(&driver, "inbox", |s| s.inbox.len() == 2).await;

    // Reply to the suspended thread, as the person.
    let posted = driver
        .act(Action::Answer {
            committee: committee(),
            thread: Seq(118),
            body: "走审批。".into(),
        })
        .await
        .unwrap();
    assert_eq!(posted["thread"], 118);
    // The daemon still lists it, `active`; it leaves the list and the
    // counts together.
    let s = until(&driver, "answered thread gone", |s| s.inbox.len() == 1).await;
    assert_eq!(s.inbox[0].root, 131);
    assert_eq!(s.menu.pending, "1 pending thread, 1 approval");
    assert_eq!(s.menu.badge.as_deref(), Some("4"));
    assert!(daemon.requests().iter().any(|r| matches!(
        r,
        Request::Answer { thread: Seq(118), body, committee: Some(c), as_person: true, agent: None, .. }
            if body == "走审批。" && *c == committee()
    )));

    // Take it, then close it.
    driver
        .act(Action::Take {
            committee: committee(),
            thread: Seq(131),
        })
        .await
        .unwrap();
    until(&driver, "taken", |s| {
        s.inbox[0].takeover.as_deref() == Some("[senator::alice]")
    })
    .await;
    driver
        .act(Action::Close {
            committee: committee(),
            thread: Seq(131),
        })
        .await
        .unwrap();
    until(&driver, "closed", |s| s.inbox.is_empty()).await;
    assert!(daemon.requests().iter().any(|r| matches!(
        r,
        Request::Task { thread: Seq(131), status, as_person: true, committee: Some(_), .. }
            if status.state == StatusState::Archived
    )));
    assert_eq!(state(&driver).last_error, None);

    // An empty reply never reaches the daemon, and is worded in the language.
    let before = daemon.requests().len();
    let err = driver
        .act(Action::Answer {
            committee: committee(),
            thread: Seq(1),
            body: "  ".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err, Failure::EmptyReply);
    assert_eq!(daemon.requests().len(), before);
}

#[tokio::test]
async fn deny_wins_once_and_resolutions_elsewhere_clear_it() {
    let (_dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, world.clone());
    let (driver, _) = driver(&socket, Locale::En);
    until(&driver, "approval", |s| s.approvals.len() == 1).await;

    let reply = driver
        .act(Action::Approve {
            id: "019a-thread:7".into(),
            decision: Decision::Deny,
        })
        .await
        .unwrap();
    assert_eq!(reply["decision"], "deny");
    until(&driver, "approval gone", |s| s.approvals.is_empty()).await;

    // A second answer loses, and says why, in the daemon's words.
    let err = driver
        .act(Action::Approve {
            id: "019a-thread:7".into(),
            decision: Decision::Allow,
        })
        .await
        .unwrap_err();
    let Failure::Daemon(message) = &err else {
        panic!("{err:?}")
    };
    assert!(message.contains("already answered"), "{message}");
    assert_eq!(state(&driver).last_error.as_deref(), Some(message.as_str()));

    // One answered in the TUI disappears from the app.
    let next = approval("019a-thread:9");
    world.lock().unwrap().approvals.push(next.clone());
    daemon.emit(WatchEvent::ApprovalRequested(Box::new(next)));
    until(&driver, "new approval", |s| s.approvals.len() == 1).await;
    world.lock().unwrap().approvals.clear();
    daemon.emit(WatchEvent::ApprovalResolved {
        id: "019a-thread:9".into(),
        session_id: "019a-thread".into(),
        by: ResolvedBy::Elsewhere,
        decision: None,
    });
    until(&driver, "resolved elsewhere", |s| s.approvals.is_empty()).await;
}

#[tokio::test]
async fn reconnects_after_the_daemon_restarts() {
    let (_dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, world.clone());
    let (driver, _) = driver(&socket, Locale::En);
    until(&driver, "online", |s| s.online && s.approvals.len() == 1).await;

    daemon.stop();
    let s = until(&driver, "offline", |s| !s.online).await;
    assert!(s.approvals.is_empty(), "approvals are not shown offline");
    assert!(s.inbox.is_empty() && s.docket.is_empty() && s.agents.is_empty());
    assert_eq!(
        s.menu.badge, None,
        "nothing is claimed to wait while offline"
    );

    world.lock().unwrap().approvals.clear();
    let _again = FakeDaemon::start(&socket, world);
    let s = until(&driver, "online again", |s| s.online && s.inbox.len() == 2).await;
    assert!(s.approvals.is_empty());
    assert_eq!(s.docket.len(), 1);
}

#[tokio::test]
async fn an_inbox_event_rereads_that_agents_inbox_and_the_docket() {
    let (_dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, world.clone());
    let (driver, _) = driver(&socket, Locale::En);
    until(&driver, "inbox", |s| s.inbox.len() == 2).await;

    world
        .lock()
        .unwrap()
        .threads
        .push(suspended(160, "new one", "codex"));
    daemon.emit(WatchEvent::Inbox {
        agent: path("codex"),
        committee: committee(),
        seq: Seq(160),
        kind: senate_core::Kind::Question,
    });
    until(&driver, "the new thread", |s| s.inbox.len() == 3).await;

    // An event names an agent with no stream on this machine, whose inbox
    // the app cannot read: no inbox request for it, but the docket is read
    // again.
    let before = daemon.requests().len();
    daemon.emit(WatchEvent::Inbox {
        agent: path("reviewer"),
        committee: committee(),
        seq: Seq(161),
        kind: senate_core::Kind::Question,
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let after: Vec<_> = daemon.requests().split_off(before);
    assert!(
        after.iter().all(|r| matches!(r, Request::Docket { .. })),
        "{after:?}"
    );
    assert!(!after.is_empty());
}

#[tokio::test]
async fn lagged_rereads_approvals() {
    let (_dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, world.clone());
    let (driver, _) = driver(&socket, Locale::En);
    until(&driver, "approval", |s| s.approvals.len() == 1).await;

    world
        .lock()
        .unwrap()
        .approvals
        .push(approval("019a-thread:8"));
    daemon.emit(WatchEvent::Lagged { missed: 3 });
    until(&driver, "both approvals", |s| s.approvals.len() == 2).await;
}

#[tokio::test]
async fn the_language_can_change_while_running() {
    let (_dir, socket, world) = setup();
    let _daemon = FakeDaemon::start(&socket, world);
    let (driver, _) = driver(&socket, Locale::En);
    until(&driver, "inbox, approval and docket", |s| {
        s.online && s.inbox.len() == 2 && s.approvals.len() == 1 && s.counts.docket == 2
    })
    .await;

    driver.set_locale(Locale::Zh);
    let s = state(&driver);
    assert_eq!(s.menu.title, "Senate：已作为 alice 在线");
    assert_eq!(s.menu.pending, "2 个待处理线程，1 个审批");
    assert_eq!(s.menu.docket.as_deref(), Some("议程：2 项等待 Speaker"));
    assert_eq!(
        s.senates[0].title, "Senate alice-desk",
        "Senate and its path read the same in every language"
    );
    assert_eq!(s.inbox[0].state_label, "等待中");
    assert_eq!(
        s.inbox[0].from, "[speaker::copilot]",
        "ids read the same in every language"
    );
    assert!(
        s.docket[0].committees[0].items[0]
            .why
            .starts_with("要在 [senator::reviewer]")
    );
    assert_eq!(
        s.docket[0].committees[0].items[0].body, "谁来看一下 [senator::reviewer] 的补丁？",
        "what people wrote is shown as written"
    );
}

#[test]
fn world_is_the_one_the_tests_describe() {
    let w = World::new();
    assert_eq!(
        w.status.senate.as_ref().map(ToString::to_string).as_deref(),
        Some("alice-desk")
    );
    assert!(w.status.people.is_person(&path("alice")));
    assert!(!w.status.people.is_person(&path("claude")));
    assert_eq!(
        w.status.speaker,
        Some(senate_core::SpeakerSeat::Senator(path("claude")))
    );
    assert_eq!(w.threads.len(), 2);
}

#[tokio::test]
async fn reconnect_now_cuts_a_long_wait_short() {
    let (_dir, socket, world) = setup();
    // A minute between tries: only reconnect_now gets it online in time.
    let slow = Backoff {
        min: Duration::from_secs(60),
        max: Duration::from_secs(60),
    };
    let driver = Driver::new(Link::new(&socket), Recorder::default(), slow, Locale::En);
    tokio::spawn(Arc::clone(&driver).run());
    until(&driver, "offline", |s| {
        !s.online && s.offline_reason.is_some()
    })
    .await;
    let _daemon = FakeDaemon::start(&socket, world);
    driver.reconnect_now();
    until(&driver, "online at once", |s| s.online).await;
}

/// Changes that come faster than [`PUBLISH_EVERY`] share snapshots: the sink
/// is handed the model at most that often, and always as the last change
/// left it.
/// A line that only says what to read again (`sessions`, on every hook of
/// every session) hands the sink nothing itself: the read it sets off
/// does, when it comes back.
#[tokio::test]
async fn a_line_that_only_asks_for_a_read_hands_over_nothing_itself() {
    use senate_machine::ipc::{Request, WatchEvent};

    let (_dir, socket, world) = setup();
    world.lock().unwrap().sessions = common::hosted_sessions();
    let daemon = FakeDaemon::start(&socket, Arc::clone(&world));
    let (driver, sink) = driver(&socket, Locale::En);
    until(&driver, "everything read", |s| {
        s.online && s.inbox.len() == 2 && s.sessions.len() == 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    let handed = || sink.handed.lock().unwrap().0.len();
    let reads = || {
        daemon
            .requests()
            .iter()
            .filter(|r| matches!(r, Request::Sessions))
            .count()
    };

    // Forty lines, 50 ms apart: further apart than two snapshots may be,
    // so each line that marked the model would get one of its own.
    let (before, reads_before) = (handed(), reads());
    for _ in 0..40 {
        daemon.emit(WatchEvent::Sessions);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let read = reads() - reads_before;
    assert!(read >= 2, "{read} reads of the sessions");
    assert!(
        handed() - before <= read,
        "{} snapshots for {read} reads",
        handed() - before
    );

    // A line that changes the model still hands it over.
    let before = handed();
    let status = world.lock().unwrap().status.clone();
    daemon.emit(WatchEvent::Status(Box::new(status)));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(handed() > before);
}

#[tokio::test]
async fn changes_in_a_burst_share_snapshots_and_the_last_one_is_the_latest() {
    let (_dir, socket, world) = setup();
    let _daemon = FakeDaemon::start(&socket, world);
    let (driver, sink) = driver(&socket, Locale::En);
    until(&driver, "everything read", |s| {
        s.online && s.inbox.len() == 2 && s.approvals.len() == 1 && s.counts.docket == 2
    })
    .await;
    // Quiet: the reads of connecting (the sessions, 300 ms in) are done.
    tokio::time::sleep(Duration::from_millis(700)).await;
    let handed = || sink.handed.lock().unwrap().0.len();
    let error = |i: usize| Some(Failure::Daemon(format!("change {i}")));
    let last = || sink.handed.lock().unwrap().1.clone().unwrap().last_error;

    // All at once: one snapshot, of the last.
    let before = handed();
    for i in 0..200 {
        driver.model().last_error = error(i);
        driver.changed();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(handed() - before, 1, "200 changes at once");
    assert_eq!(last(), error(199));

    // One every 5 ms: a snapshot at once, then one per interval, and the
    // last change is in the last of them.
    let before = handed();
    let started = tokio::time::Instant::now();
    for i in 200..260 {
        driver.model().last_error = error(i);
        driver.changed();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let burst = started.elapsed();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let times = sink.handed.lock().unwrap().0[before..].to_vec();
    let most = usize::try_from(burst.as_millis() / PUBLISH_EVERY.as_millis()).unwrap() + 2;
    assert!(
        (2..=most).contains(&times.len()),
        "{} snapshots for 60 changes over {burst:?}",
        times.len()
    );
    assert!(
        times.windows(2).all(|w| w[1] - w[0] >= PUBLISH_EVERY),
        "{times:?}"
    );
    assert_eq!(last(), error(259));
}

/// A notice is about something the sink already has: the state goes first,
/// however recently one went, and the notice right behind it.
#[tokio::test]
async fn a_notice_comes_after_the_state_that_holds_what_it_is_about() {
    let (_dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, world.clone());
    let (driver, sink) = driver(&socket, Locale::En);
    until(&driver, "approval", |s| s.approvals.len() == 1).await;

    // A snapshot has just gone: the next one would wait its turn.
    driver.model().last_error = Some(Failure::EmptyReply);
    driver.changed();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let next = approval("019a-thread:9");
    world.lock().unwrap().approvals.push(next.clone());
    daemon.emit(WatchEvent::ApprovalRequested(Box::new(next)));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while sink.notified.lock().unwrap().len() < 2 {
        assert!(tokio::time::Instant::now() < deadline, "no second notice");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(*sink.held.lock().unwrap(), vec![true, true]);
}

/// The daemon says `sessions` on every hook of every session: a burst of
/// them is one read (after the burst), not one each.
#[tokio::test]
async fn a_burst_of_sessions_lines_is_one_read() {
    let (_dir, socket, world) = setup();
    world.lock().unwrap().sessions = common::hosted_sessions();
    let daemon = FakeDaemon::start(&socket, Arc::clone(&world));
    let (driver, _sink) = driver(&socket, Locale::En);
    until(&driver, "the sessions", |s| s.sessions.len() == 2).await;
    let reads = || {
        daemon
            .requests()
            .iter()
            .filter(|r| matches!(r, Request::Sessions))
            .count()
    };
    let before = reads();
    world.lock().unwrap().sessions.rows[0].working = true;
    for _ in 0..50 {
        daemon.emit(WatchEvent::Sessions);
    }
    tokio::time::sleep(Duration::from_millis(700)).await;
    let after = reads() - before;
    assert!((1..=2).contains(&after), "{after} reads for 50 lines");
    // The read came after the change: what changed is in the model.
    let s = until(&driver, "working", |s| {
        s.groups.iter().flat_map(|g| &g.sessions).any(|x| x.working)
    })
    .await;
    assert!(!s.groups.is_empty());
}

/// 0.13.1's app wrote its watch request to the socket by hand, without the
/// caller proof `ipc::request_line` attaches, and a signed daemon refused
/// it: the app said "service offline" on the first Mac it was installed on.
/// The fake daemon refuses such a line as a signed daemon does (every test
/// here runs against that), and this checks it does and that each of the
/// app's own connections carries its proof.
#[tokio::test]
async fn a_request_without_its_caller_proof_is_refused_as_a_signed_daemon_refuses_it() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (_dir, socket, world) = setup();
    world.lock().unwrap().sessions = common::hosted_sessions();
    let _daemon = FakeDaemon::start(&socket, Arc::clone(&world));

    // By hand, as 0.13.1's `Link::watch` wrote it.
    let mut raw = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let mut line = serde_json::to_vec(&Request::Watch { app: true }).unwrap();
    line.push(b'\n');
    raw.write_all(&line).await.unwrap();
    let mut reply = String::new();
    BufReader::new(raw).read_line(&mut reply).await.unwrap();
    // Only macOS has caller proofs; elsewhere the line is what
    // `request_line` makes too.
    let refused = usize::from(cfg!(target_os = "macos"));
    assert_eq!(reply.contains("not_a_person"), refused == 1, "{reply}");
    assert_eq!(world.lock().unwrap().unproven.len(), refused);

    // The app's own connections: the watch, a session's timeline, a call.
    let link = Link::new(&socket);
    let mut watch = link.watch().await.expect("the app's watch is served");
    assert!(watch.next().await.unwrap().is_some());
    let session = world.lock().unwrap().sessions.rows[0].session_id.clone();
    let _ = link.timeline_watch(&session, 0).await;
    let _: senate_machine::ipc::SessionsReply = link.call(&Request::Sessions).await.unwrap();
    let unproven = world.lock().unwrap().unproven.clone();
    assert_eq!(unproven.len(), refused, "refused: {unproven:?}");
}

/// On a slow link (150 ms a reply), `sessions` lines arriving faster than
/// a read takes never put two full-list reads on the wire at once: one
/// read on its way, the lines meanwhile one more read after it.
#[tokio::test]
async fn sessions_reads_are_single_flight_on_a_slow_link() {
    let (_dir, socket, world) = setup();
    world.lock().unwrap().sessions = common::hosted_sessions();
    let daemon = FakeDaemon::start(&socket, Arc::clone(&world));
    let (driver, _sink) = driver(&socket, Locale::En);
    until(&driver, "the sessions", |s| s.sessions.len() == 2).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    world.lock().unwrap().latency = Duration::from_millis(150);
    let reads = || {
        daemon
            .requests()
            .iter()
            .filter(|r| matches!(r, Request::Sessions))
            .count()
    };
    let before = reads();
    // A line every 20 ms for 1.6 s: eighty asks.
    for i in 0..80 {
        if i == 40 {
            world.lock().unwrap().sessions.rows[0].working = true;
        }
        daemon.emit(WatchEvent::Sessions);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let most = world.lock().unwrap().max_in_flight.clone();
    assert_eq!(
        most.get("sessions").copied(),
        Some(1),
        "two sessions reads crossed: {most:?}"
    );
    // One read per 300 ms + 150 ms at most, and the trailing one after the
    // last line.
    let read = reads() - before;
    assert!((2..=8).contains(&read), "{read} reads for 80 lines");
    // The trailing read carried the change made mid-burst.
    until(&driver, "working", |s| {
        s.groups.iter().flat_map(|g| &g.sessions).any(|x| x.working)
    })
    .await;
}

/// A status sweep's reads go a few at a time, not one by one, and never
/// more than the driver's bound (plus the single `sessions` read).
#[tokio::test]
async fn the_connect_sweep_reads_concurrently_within_its_bound() {
    use senate_app_core::link::REFRESH_CONCURRENCY;

    let (_dir, socket, world) = setup();
    world.lock().unwrap().latency = Duration::from_millis(150);
    let _daemon = FakeDaemon::start(&socket, Arc::clone(&world));
    let started = tokio::time::Instant::now();
    let (driver, _sink) = driver(&socket, Locale::En);
    until(&driver, "everything read", |s| {
        s.online && s.inbox.len() == 2 && s.counts.docket == 2
    })
    .await;
    let took = started.elapsed();
    tokio::time::sleep(Duration::from_millis(800)).await;
    let w = world.lock().unwrap();
    let sweep = w.requests.len();
    assert!(
        w.max_in_flight_all >= 2,
        "the sweep went one by one: {:?}",
        w.max_in_flight
    );
    assert!(
        w.max_in_flight_all <= REFRESH_CONCURRENCY + 1,
        "{} at once: {:?}",
        w.max_in_flight_all,
        w.max_in_flight
    );
    // One by one, the inboxes and the docket alone came after the roster,
    // status, conferences and proposals: 150 ms each.
    assert!(
        took < Duration::from_millis(150) * u32::try_from(sweep).unwrap(),
        "{took:?} for {sweep} requests"
    );
}

/// A restart (a network change, the app back in front) keeps the rows the
/// person sees until the next `sessions` read replaces them: the list never
/// goes blank in between.
#[tokio::test]
async fn a_reconnect_keeps_the_sessions_until_the_next_read() {
    let (_dir, socket, world) = setup();
    world.lock().unwrap().sessions = common::hosted_sessions();
    let _daemon = FakeDaemon::start(&socket, Arc::clone(&world));
    let (driver, sink) = driver(&socket, Locale::En);
    until(&driver, "the sessions", |s| {
        s.online && s.sessions.len() == 2
    })
    .await;
    world.lock().unwrap().latency = Duration::from_millis(100);
    let handed = sink.handed.lock().unwrap().0.len();
    // Each connection's first status sweeps the roster once.
    let sweeps = || {
        daemon_requests(&world)
            .iter()
            .filter(|r| matches!(r, Request::Roster))
            .count()
    };
    let swept = sweeps();

    driver.restart();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
    while tokio::time::Instant::now() < deadline {
        let s = state(&driver);
        assert_eq!(s.sessions.len(), 2, "the sessions went blank on reconnect");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(sweeps() > swept, "it reconnected");
    assert!(sink.handed.lock().unwrap().0.len() > handed);
    // Every snapshot handed over since kept them too.
    let last = sink.handed.lock().unwrap().1.clone().unwrap();
    assert_eq!(last.sessions.map(|s| s.rows.len()), Some(2));
}

fn daemon_requests(world: &Mutex<World>) -> Vec<Request> {
    world.lock().unwrap().requests.clone()
}
