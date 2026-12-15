//! The core of the phone and tablet app: a paired Mac over the network.
//! The bridge's stand-in machine speaks remote protocol v5 on loopback
//! with real TLS and pinned keys, admits the app's requests as the Mac's
//! listener does, and serves them from the fake daemon.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use senate_app_core::link::Link;
use senate_app_core::{
    AppCore, AppState, ApprovalDecision, ApprovalRequest, CoreError, CoreListener, HostedSession,
    RemoteConfig,
};
use senate_machine::ipc::Request;
use senate_machine::remote::{Scopes, fake};

use common::{FakeDaemon, setup};

#[derive(Default)]
struct Listener {
    last: Mutex<Option<AppState>>,
}

impl CoreListener for Listener {
    fn on_state(&self, state: AppState) {
        *self.last.lock().unwrap() = Some(state);
    }
    fn on_approval_requested(&self, _: ApprovalRequest) {}
    fn on_for_person(&self, _: senate_app_core::ffi::PersonNote) {}
    fn on_prompt_waiting(&self, _: HostedSession) {}
}

async fn until(listener: &Listener, what: &str, ok: impl Fn(&AppState) -> bool) -> AppState {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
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

#[derive(Default)]
struct Timeline {
    deltas: Mutex<Vec<senate_app_core::TimelineDelta>>,
}

impl senate_app_core::TimelineListener for Timeline {
    fn on_delta(&self, delta: senate_app_core::TimelineDelta) {
        self.deltas.lock().unwrap().push(delta);
    }
    fn on_end(&self, _: Option<String>) {}
}

fn grant(read: bool, control: bool, speaker: bool) -> Scopes {
    Scopes {
        app_read: read,
        app_control: control,
        app_speaker: speaker,
        ..Scopes::default()
    }
}

#[tokio::test]
async fn a_paired_device_reads_writes_and_streams_within_its_grant() {
    let (_dir, socket, world) = setup();
    {
        let mut w = world.lock().unwrap();
        common::busy_senate(&mut w);
        common::session_tree(&mut w);
        w.grow_every = Some(Duration::from_millis(50));
    }
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let (credentials, machine) = fake::listen(socket.clone(), grant(true, true, false))
        .await
        .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    assert!(core.is_remote());
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();

    // The watch stream and the reads it sets off, over TLS.
    let s = until(&listener, "online with the inbox", |s| {
        s.online && !s.inbox.is_empty()
    })
    .await;
    assert!(!s.groups.is_empty());

    // A write the grant covers.
    core.reply("refund-v2".into(), 118, "from the phone".into())
        .await
        .unwrap();
    assert!(world.lock().unwrap().requests.iter().any(|r| matches!(
        r,
        Request::Answer { body, .. } if body == "from the phone"
    )));

    // A Speaker act: no grant, verified or not.
    for verified in [false, true] {
        let refused = core
            .approve("019a-thread:7".into(), ApprovalDecision::Allow, verified)
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, CoreError::Failed { message } if message.contains("no app_speaker grant")),
            "{refused:?}"
        );
    }

    // A session's timeline streams too.
    let page = core
        .timeline("s-claude".into(), None, Some(20))
        .await
        .unwrap();
    assert!(!page.items.is_empty());
    let seen = Arc::new(Timeline::default());
    core.watch_timeline("s-claude".into(), page.last_seq.unwrap(), seen.clone())
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while seen.deltas.lock().unwrap().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "no timeline delta");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    core.stop_timeline("s-claude".into());

    // An attachment goes to the Mac that runs the session.
    let saved = core
        .session_drop("fixture".into(), "a.png".into(), vec![1])
        .await
        .unwrap();
    assert_eq!(saved, "/tmp/senate-fake/drops/fixture/a.png");

    // Found again elsewhere: the same keys, a new address.
    let elsewhere = "127.0.0.1:9".to_string();
    assert!(core.update_endpoint(elsewhere.clone()).unwrap());
    assert!(!core.update_endpoint(elsewhere).unwrap());
    until(&listener, "offline at the wrong address", |s| !s.online).await;
    machine.abort();
}

#[tokio::test]
async fn speaker_acts_need_the_grant_and_the_devices_verification() {
    let (_dir, socket, world) = setup();
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let (credentials, machine) = fake::listen(socket.clone(), grant(true, true, true))
        .await
        .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    until(&listener, "an approval", |s| s.approvals.len() == 1).await;

    let unverified = core
        .approve("019a-thread:7".into(), ApprovalDecision::Allow, false)
        .await
        .unwrap_err();
    assert!(
        matches!(&unverified, CoreError::Failed { message } if message.contains("Face ID")),
        "{unverified:?}"
    );
    assert!(
        !world
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|r| matches!(r, Request::Approve { .. }))
    );
    core.approve("019a-thread:7".into(), ApprovalDecision::Allow, true)
        .await
        .unwrap();
    assert!(
        world
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|r| matches!(r, Request::Approve { .. }))
    );
    until(&listener, "approval answered", |s| s.approvals.is_empty()).await;
    machine.abort();
}

#[tokio::test]
async fn a_read_only_device_writes_nothing_and_a_bad_code_is_refused() {
    let (_dir, socket, world) = setup();
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let (credentials, machine) = fake::listen(socket.clone(), grant(true, false, false))
        .await
        .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    until(&listener, "online", |s| s.online).await;
    let refused = core
        .reply("refund-v2".into(), 118, "nope".into())
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, CoreError::Failed { message } if message.contains("no app_control grant")),
        "{refused:?}"
    );
    assert!(
        !world
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|r| matches!(r, Request::Answer { .. }))
    );
    assert!(senate_app_core::parse_offer_code("senate://pair?code=nonsense".into()).is_err());
    machine.abort();
}

#[tokio::test]
async fn a_device_without_any_app_grant_stays_offline() {
    let (_dir, socket, world) = setup();
    let _daemon = FakeDaemon::start(&socket, world);
    let (credentials, machine) = fake::listen(socket.clone(), grant(false, false, false))
        .await
        .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    let s = until(&listener, "an offline reason", |s| {
        !s.online
            && s.offline_reason
                .as_deref()
                .is_some_and(|o| o.contains("app_read"))
    })
    .await;
    assert!(!s.online);
    machine.abort();
}

async fn online(core: &Arc<AppCore>) -> Arc<Listener> {
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    until(&listener, "online", |s| s.online).await;
    listener
}

#[tokio::test]
async fn concurrent_requests_share_one_session_and_it_is_made_again_when_lost() {
    let (_dir, socket, world) = setup();
    common::busy_senate(&mut world.lock().unwrap());
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let (credentials, machine) = fake::listen_with(
        socket.clone(),
        grant(true, true, false),
        fake::Options::default(),
    )
    .await
    .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    let _listener = online(&core).await;
    let before = machine.session_calls();

    // Eight at once: one connection carries them all, answered by id.
    let calls = (0..8).map(|_| core.default_secretary());
    for result in futures::future::join_all(calls).await {
        result.unwrap();
    }
    assert_eq!(machine.sessions(), 1, "one session for every request");
    assert_eq!(machine.single_calls(), 0, "no single calls to a v6 machine");
    assert!(machine.session_calls() >= before + 8);

    // The network drops it: the next request makes another.
    machine.sever();
    tokio::time::sleep(Duration::from_millis(200)).await;
    core.reply("refund-v2".into(), 118, "after the drop".into())
        .await
        .unwrap();
    assert_eq!(machine.sessions(), 2);
    assert!(world.lock().unwrap().requests.iter().any(|r| matches!(
        r,
        Request::Answer { body, .. } if body == "after the drop"
    )));

    // Back from the background: dropped on purpose, and made again.
    core.restart_connection();
    core.default_secretary().await.unwrap();
    assert_eq!(machine.sessions(), 3);
    assert_eq!(machine.single_calls(), 0);
}

#[tokio::test]
async fn an_older_mac_gets_single_calls_and_plain_streams() {
    let (_dir, socket, world) = setup();
    {
        let mut w = world.lock().unwrap();
        common::busy_senate(&mut w);
        common::session_tree(&mut w);
        w.grow_every = Some(Duration::from_millis(50));
    }
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let options = fake::Options {
        v6: false,
        ..fake::Options::default()
    };
    let (credentials, machine) =
        fake::listen_with(socket.clone(), grant(true, true, false), options)
            .await
            .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    let listener = online(&core).await;
    until(&listener, "the inbox", |s| !s.inbox.is_empty()).await;
    core.reply("refund-v2".into(), 118, "from an old mac".into())
        .await
        .unwrap();
    core.default_secretary().await.unwrap();
    assert_eq!(machine.sessions(), 0);
    assert!(machine.single_calls() >= 2);
    assert!(world.lock().unwrap().requests.iter().any(|r| matches!(
        r,
        Request::Answer { body, .. } if body == "from an old mac"
    )));
}

#[tokio::test]
async fn keepalive_lines_leave_the_streams_and_the_answers_alone() {
    let (_dir, socket, world) = setup();
    {
        let mut w = world.lock().unwrap();
        common::busy_senate(&mut w);
        common::session_tree(&mut w);
        w.grow_every = Some(Duration::from_millis(50));
    }
    let _daemon = FakeDaemon::start(&socket, world.clone());
    // A keepalive every few frames' time, on every stream and the session.
    let options = fake::Options {
        keepalive: Duration::from_millis(20),
        ..fake::Options::default()
    };
    let (credentials, machine) =
        fake::listen_with(socket.clone(), grant(true, true, false), options)
            .await
            .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    let listener = online(&core).await;
    until(&listener, "the inbox", |s| !s.inbox.is_empty()).await;

    let page = core
        .timeline("s-claude".into(), None, Some(20))
        .await
        .unwrap();
    let seen = Arc::new(Timeline::default());
    core.watch_timeline("s-claude".into(), page.last_seq.unwrap(), seen.clone())
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while seen.deltas.lock().unwrap().len() < 2 {
        assert!(tokio::time::Instant::now() < deadline, "no timeline deltas");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    core.stop_timeline("s-claude".into());

    // Many keepalives later: still online, and requests still answered.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(listener.last.lock().unwrap().as_ref().unwrap().online);
    core.reply("refund-v2".into(), 118, "between keepalives".into())
        .await
        .unwrap();
    assert_eq!(machine.sessions(), 1);
}

/// `s-claude`'s timeline grown to `extra` more items, long ones: a
/// catch-up and a page of a real conversation's size.
fn long_conversation(w: &mut common::World, extra: u64) -> usize {
    use senate_machine::ipc::{TimelineItem, TimelineKind};
    let items = w.timelines.entry("s-claude".into()).or_default();
    let last = items.iter().map(|i| i.seq).max().unwrap_or(0);
    for seq in last + 1..=last + extra {
        items.push(TimelineItem {
            seq,
            ts: None,
            truncated: false,
            kind: TimelineKind::AssistantMessage {
                text: format!(
                    "Step {seq}: read crates/senate-machine/src/remote/session.rs, \
                     then ran the remote tests again; all of them pass."
                ),
            },
        });
    }
    items.len()
}

fn remote_link(link: &Link) -> &senate_app_core::link::RemoteLink {
    match link {
        Link::Remote(remote) => remote,
        Link::Local(_) => panic!("a remote link"),
    }
}

#[tokio::test]
async fn a_v9_mac_packs_the_long_catch_up_and_the_session_and_they_read_the_same() {
    let (_dir, socket, world) = setup();
    let total = {
        let mut w = world.lock().unwrap();
        common::busy_senate(&mut w);
        common::session_tree(&mut w);
        long_conversation(&mut w, 400)
    };
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let (credentials, machine) = fake::listen_with(
        socket.clone(),
        grant(true, true, false),
        fake::Options::default(),
    )
    .await
    .unwrap();
    let link = Link::remote(&credentials).unwrap();

    // The catch-up: one long line, packed on the wire and whole here.
    let mut timeline = link.timeline_watch("s-claude", 0).await.unwrap();
    let first = timeline.next().await.unwrap().unwrap();
    assert_eq!(first.items.len(), total);
    let expected = world.lock().unwrap().timelines["s-claude"].clone();
    assert_eq!(first.items, expected);
    assert_eq!(machine.packed_streams(), 1);
    let (from_daemon, to_device) = machine.stream_bytes();
    assert!(
        from_daemon > 30_000 && to_device * 3 < from_daemon,
        "{to_device} bytes on the wire for the daemon's {from_daemon}"
    );
    drop(timeline);

    // The watch stream reads as it did.
    let watch = link.watch().await.unwrap();
    assert_eq!(machine.packed_streams(), 2);
    drop(watch);

    // A long reply on the session: packed, and the same page.
    let page: serde_json::Value = link
        .call(&Request::Timeline {
            session_id: "s-claude".into(),
            direction: Default::default(),
            cursor: None,
            limit: Some(300),
        })
        .await
        .unwrap();
    assert_eq!(page["items"].as_array().map(Vec::len), Some(300));
    assert!(remote_link(&link).session_packed());
    assert_eq!(machine.sessions(), 1);
    assert_eq!(machine.packed_sessions(), 1);
    // And a long request: a reply's body, packed going up.
    let long_body = "from the phone, at length. ".repeat(2000);
    let _: serde_json::Value = link
        .call(
            &serde_json::from_value(serde_json::json!({
                "op": "answer",
                "session": {},
                "committee": "refund-v2",
                "thread": 118,
                "body": long_body,
                "as_person": true,
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(world.lock().unwrap().requests.iter().any(|r| matches!(
        r,
        Request::Answer { body, .. } if *body == long_body
    )));
    assert_eq!(machine.single_calls(), 0);
}

#[tokio::test]
async fn a_mac_from_before_v9_gets_unpacked_sessions_and_kept_alive_streams() {
    let (_dir, socket, world) = setup();
    let total = {
        let mut w = world.lock().unwrap();
        common::busy_senate(&mut w);
        common::session_tree(&mut w);
        long_conversation(&mut w, 400)
    };
    let _daemon = FakeDaemon::start(&socket, world.clone());
    // A v8 Mac: it closes a packed call unanswered.
    let options = fake::Options {
        pack: false,
        keepalive: Duration::from_millis(20),
        ..fake::Options::default()
    };
    let (credentials, machine) =
        fake::listen_with(socket.clone(), grant(true, true, false), options)
            .await
            .unwrap();
    let link = Link::remote(&credentials).unwrap();

    let mut timeline = link.timeline_watch("s-claude", 0).await.unwrap();
    let first = timeline.next().await.unwrap().unwrap();
    assert_eq!(first.items.len(), total);
    // Kept alive as v6 has it: quiet past many keepalives, still open.
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(timeline);
    assert_eq!(machine.packed_streams(), 0);
    let (from_daemon, to_device) = machine.stream_bytes();
    assert!(to_device > from_daemon, "keepalives and every byte as is");

    let page: serde_json::Value = link
        .call(&Request::Timeline {
            session_id: "s-claude".into(),
            direction: Default::default(),
            cursor: None,
            limit: Some(300),
        })
        .await
        .unwrap();
    assert_eq!(page["items"].as_array().map(Vec::len), Some(300));
    assert!(remote_link(&link).session_connected());
    assert!(!remote_link(&link).session_packed());
    assert_eq!(machine.sessions(), 1);
    assert_eq!(machine.packed_sessions(), 0);
    assert_eq!(machine.single_calls(), 0);

    // Taken for a v8 Mac for a while: the next stream and session are
    // asked unpacked at once, without a packed try first.
    let before = machine.connections();
    let mut again = link.timeline_watch("s-claude", 0).await.unwrap();
    again.next().await.unwrap().unwrap();
    remote_link(&link).reset();
    let _: serde_json::Value = link.call(&Request::Sessions).await.unwrap();
    assert_eq!(machine.connections(), before + 2);
    assert_eq!(machine.sessions(), 2);
    assert_eq!(machine.packed_sessions(), 0);
}

/// Hears a transfer's progress.
#[derive(Default)]
struct Progress(Mutex<Vec<(u64, u64)>>);

struct Shared(Arc<Progress>);

impl senate_app_core::TransferListener for Shared {
    fn on_progress(&self, transferred: u64, total: u64) {
        self.0.0.lock().unwrap().push((transferred, total));
    }
}

#[allow(clippy::type_complexity)]
async fn paired(
    scopes: Scopes,
) -> (
    tempfile::TempDir,
    Arc<AppCore>,
    Arc<Mutex<common::World>>,
    FakeDaemon,
    tokio::task::JoinHandle<()>,
) {
    let (dir, socket, world) = setup();
    let daemon = FakeDaemon::start(&socket, world.clone());
    let (credentials, machine) = fake::listen(socket.clone(), scopes).await.unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    core.start(Arc::new(Listener::default())).unwrap();
    (dir, core, world, daemon, machine)
}

#[tokio::test]
async fn a_paired_device_drops_files_and_folders_and_reads_them_back_within_its_grant() {
    use senate_machine::transfer::DropKind;
    let (_dir, core, world, _daemon, machine) = paired(grant(true, true, false)).await;
    let files = tempfile::tempdir().unwrap();

    // Bytes, a file and a folder, streamed over TLS with progress.
    let text = "remote log line\n".repeat(3000);
    let seen = Arc::new(Progress::default());
    let saved = core
        .session_drop_terminal_bytes(
            "fixture".into(),
            "paste.txt".into(),
            text.clone().into_bytes(),
            Some(Box::new(Shared(seen.clone()))),
        )
        .await
        .unwrap();
    assert_eq!(saved, "/tmp/senate-fake/drops/fixture/paste.txt");
    assert_eq!(
        world.lock().unwrap().dropped.last().unwrap().2,
        text.as_bytes()
    );
    assert_eq!(
        seen.0.lock().unwrap().last(),
        Some(&(text.len() as u64, text.len() as u64))
    );
    let folder = files.path().join("Results.xcresult");
    std::fs::create_dir_all(folder.join("a/b")).unwrap();
    std::fs::write(folder.join("a/b/c.json"), b"{}").unwrap();
    let seen = Arc::new(Progress::default());
    let saved = core
        .session_drop_path(
            "fixture".into(),
            folder.display().to_string(),
            false,
            Some(Box::new(Shared(seen.clone()))),
        )
        .await
        .unwrap();
    assert!(saved.ends_with("/Results.xcresult"));
    assert_eq!(
        world.lock().unwrap().dropped.last().unwrap().1,
        DropKind::Directory
    );
    assert!(!seen.0.lock().unwrap().is_empty());

    // Read back: whole into a folder, or bounded into memory.
    let into = tempfile::tempdir().unwrap();
    let fetched = core
        .session_fetch_file(
            "fixture".into(),
            "/tmp/senate-fake/drops/fixture/paste.txt".into(),
            into.path().display().to_string(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&fetched.local_path).unwrap(), text);
    let small = core
        .session_read_file_bytes("fixture".into(), "/work/notes.md".into(), 1 << 20)
        .await
        .unwrap();
    assert_eq!(small, b"contents of /work/notes.md");
    assert!(
        core.session_read_file_bytes(
            "fixture".into(),
            "/tmp/senate-fake/drops/fixture/paste.txt".into(),
            10
        )
        .await
        .is_err()
    );
    assert!(
        core.session_drop("unknown".into(), "a.png".into(), vec![1])
            .await
            .is_err()
    );
    machine.abort();
}

#[tokio::test]
async fn drops_need_app_control_or_attach_for_a_terminal_and_reads_need_app_read() {
    // Attach only: a terminal's paste, nothing else.
    let attach = Scopes {
        attach: true,
        ..Scopes::default()
    };
    let (_dir, core, world, _daemon, machine) = paired(attach).await;
    let refused = core
        .session_drop("fixture".into(), "a.png".into(), vec![1, 2])
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, CoreError::Failed { message } if message.contains("app_control")),
        "{refused:?}"
    );
    assert!(world.lock().unwrap().dropped.is_empty());
    core.session_drop_terminal_bytes("fixture".into(), "a.png".into(), vec![1, 2], None)
        .await
        .unwrap();
    assert_eq!(world.lock().unwrap().dropped.len(), 1);
    let refused = core
        .session_read_file_bytes("fixture".into(), "/work/a".into(), 100)
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, CoreError::Failed { message } if message.contains("app_read")),
        "{refused:?}"
    );
    machine.abort();

    // Read only: reads, but no drop of any kind.
    let (_dir, core, world, _daemon, machine) = paired(grant(true, false, false)).await;
    for from_terminal in [false, true] {
        let refused = if from_terminal {
            core.session_drop_terminal_bytes("fixture".into(), "a".into(), vec![1], None)
                .await
        } else {
            core.session_drop("fixture".into(), "a".into(), vec![1])
                .await
        };
        assert!(refused.is_err());
    }
    assert!(world.lock().unwrap().dropped.is_empty());
    core.session_read_file_bytes("fixture".into(), "/work/a".into(), 100)
        .await
        .unwrap();
    machine.abort();
}

#[tokio::test]
async fn a_mac_from_before_v10_says_it_is_too_old_to_transfer_files() {
    let (_dir, socket, world) = setup();
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let options = fake::Options {
        drops: false,
        ..fake::Options::default()
    };
    let (credentials, stand) = fake::listen_with(socket.clone(), grant(true, true, false), options)
        .await
        .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    core.start(Arc::new(Listener::default())).unwrap();
    let refused = core
        .session_drop("fixture".into(), "a.png".into(), vec![1])
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, CoreError::Failed { message } if message.contains("too old")),
        "{refused:?}"
    );
    assert!(world.lock().unwrap().dropped.is_empty());
    drop(stand);
}

/// Approving an action proposal from a paired device hands a seat a real
/// action: like any vote, it needs the device's own verification first.
#[tokio::test]
async fn a_paired_device_approves_an_action_only_when_verified() {
    let (_dir, socket, world) = setup();
    {
        let mut w = world.lock().unwrap();
        common::governance(&mut w);
        common::action_proposal(&mut w);
    }
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let (credentials, _machine) = fake::listen(socket.clone(), grant(true, true, true))
        .await
        .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    until(&listener, "open proposals", |s| s.open_proposals.len() == 3).await;

    let detail = core.proposal_detail("refund-v2".into(), 320).await.unwrap();
    assert_eq!(
        detail.action_spec.as_ref().map(|a| a.canonical.clone()),
        Some(common::action_spec().render_canonical())
    );
    let unverified = core
        .resolve_proposal(
            "refund-v2".into(),
            320,
            detail.revision.clone(),
            true,
            None,
            false,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&unverified, CoreError::Failed { message } if message.contains("Face ID")),
        "{unverified:?}"
    );
    assert!(
        !world
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|r| matches!(r, Request::ProposalResolve { .. }))
    );
    let approved = core
        .resolve_proposal("refund-v2".into(), 320, detail.revision, true, None, true)
        .await
        .unwrap();
    assert_eq!(approved.state, senate_app_core::ProposalStateView::Approved);
    assert_eq!(approved.dispatch_seq, Some(371));
}

/// A paired device sees open proposals and reads them with its read
/// grant; voting is a Speaker act that needs the grant and the device's
/// own verification; running an order is control.
#[tokio::test]
async fn a_paired_device_votes_on_proposals_only_when_verified() {
    let (_dir, socket, world) = setup();
    common::governance(&mut world.lock().unwrap());
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let (credentials, machine) = fake::listen(socket.clone(), grant(true, true, true))
        .await
        .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    let s = until(&listener, "open proposals", |s| s.open_proposals.len() == 2).await;
    assert_eq!(s.counts.proposals, 2);

    let detail = core.proposal_detail("refund-v2".into(), 300).await.unwrap();
    assert!(
        detail
            .order_spec
            .unwrap()
            .prompt
            .contains("Flag any above 1,000 EUR")
    );
    let unverified = core
        .resolve_proposal(
            "refund-v2".into(),
            300,
            detail.revision.clone(),
            true,
            None,
            false,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&unverified, CoreError::Failed { message } if message.contains("Face ID")),
        "{unverified:?}"
    );
    assert!(
        !world
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|r| matches!(r, Request::ProposalResolve { .. }))
    );
    let approved = core
        .resolve_proposal("refund-v2".into(), 300, detail.revision, true, None, true)
        .await
        .unwrap();
    assert_eq!(approved.state, senate_app_core::ProposalStateView::Approved);
    until(&listener, "one open proposal", |s| {
        s.open_proposals.len() == 1
    })
    .await;

    // Control: no verification needed.
    assert_eq!(
        core.run_order_now("refund-v2".into(), "nightly-audit".into(), Vec::new())
            .await
            .unwrap(),
        900
    );
    let g = core.committee_governance("refund-v2".into()).await.unwrap();
    assert_eq!(g.orders.len(), 1);
    // Speaker: pausing needs the verification too.
    let refused = core
        .set_order_state(
            "refund-v2".into(),
            "nightly-audit".into(),
            senate_app_core::OrderLifecycleAction::Pause,
            false,
        )
        .await
        .unwrap_err();
    assert!(matches!(&refused, CoreError::Failed { message } if message.contains("Face ID")));
    core.set_order_state(
        "refund-v2".into(),
        "nightly-audit".into(),
        senate_app_core::OrderLifecycleAction::Pause,
        true,
    )
    .await
    .unwrap();
    let token = core
        .issue_order_intake_token("refund-v2".into(), "nightly-audit".into(), None, true)
        .await
        .unwrap();
    assert!(token.starts_with("so1."));
    machine.abort();
}

/// A read-only device reads governance and changes none of it.
#[tokio::test]
async fn a_read_only_device_reads_governance_and_runs_nothing() {
    let (_dir, socket, world) = setup();
    common::governance(&mut world.lock().unwrap());
    let _daemon = FakeDaemon::start(&socket, world.clone());
    let (credentials, machine) = fake::listen(socket.clone(), grant(true, false, false))
        .await
        .unwrap();
    let core = AppCore::new_remote(RemoteConfig::from(credentials), Some("en".into())).unwrap();
    let listener = Arc::new(Listener::default());
    core.start(listener.clone()).unwrap();
    until(&listener, "open proposals", |s| s.open_proposals.len() == 2).await;
    let g = core.committee_governance("refund-v2".into()).await.unwrap();
    assert_eq!(g.agendas.len(), 2);
    let refused = core
        .run_order_now("refund-v2".into(), "nightly-audit".into(), Vec::new())
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, CoreError::Failed { message } if message.contains("no app_control grant")),
        "{refused:?}"
    );
    machine.abort();
}
