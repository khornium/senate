//! The daemon's side of updating: settling at start, what holds a restart
//! off, the restart itself, and the checks before a node or a fleet is
//! updated.

use super::*;
use crate::update::{FirstSeen, UpdateConfig};
use semver::Version;

const OFF: UpdateConfig = UpdateConfig::OFF;
const NOTIFY: UpdateConfig = UpdateConfig {
    mode: UpdateMode::Notify,
    remote: false,
};
const AUTO_REMOTE: UpdateConfig = UpdateConfig {
    mode: UpdateMode::Auto,
    remote: true,
};

fn v(text: &str) -> Version {
    Version::parse(text).unwrap()
}

async fn front_in(home: &Path) -> Arc<Front> {
    Arc::new(super::super::machines::tests::test_front_with(home, "studio", None).await)
}

fn swapped(version: &str) -> UpdateStateRecord {
    UpdateStateRecord {
        high_water_version: Some("0.0.1".into()),
        phase: UpdatePhase::Swapped {
            version: version.into(),
            prior_daemon_cdhash: Some("ab".repeat(20)),
            staged_app_path: None,
        },
        ..UpdateStateRecord::default()
    }
}

#[tokio::test]
async fn at_start_a_swap_to_the_running_version_settles_and_raises_the_high_water() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let front = front_in(&home).await;
    swapped(env!("CARGO_PKG_VERSION")).save(&home).unwrap();
    front.settle_update();
    let record = UpdateStateRecord::load(&home).unwrap();
    assert_eq!(record.phase, UpdatePhase::Idle);
    assert_eq!(
        record.high_water_version.as_deref(),
        Some(env!("CARGO_PKG_VERSION"))
    );

    // A swap to another version (this daemon is not the new one) waits.
    let other = swapped("999.0.0");
    other.save(&home).unwrap();
    front.settle_update();
    assert_eq!(UpdateStateRecord::load(&home).unwrap(), other);

    // Nothing pending: nothing changes, not even a missing record.
    let empty = tempfile::tempdir().unwrap();
    let front = front_in(&empty.path().join("home")).await;
    front.settle_update();
    assert!(!UpdateStateRecord::path(&empty.path().join("home")).exists());
}

#[test]
fn an_idle_window_needs_quiet_without_a_break() {
    let start = Instant::now();
    let window = Duration::from_secs(60);
    let mut idle = IdleWindow::default();
    assert!(!idle.observe(&[], start, window));
    assert!(!idle.observe(&[], start + Duration::from_secs(59), window));
    // A moment of work starts the window over.
    assert!(!idle.observe(
        &[Blocker::Writes(1)],
        start + Duration::from_secs(59),
        window
    ));
    assert!(!idle.observe(&[], start + Duration::from_secs(60), window));
    assert!(!idle.observe(&[], start + Duration::from_secs(119), window));
    assert!(idle.observe(&[], start + Duration::from_secs(120), window));
    // A zero window passes on the first idle look.
    let mut at_once = IdleWindow::default();
    assert!(at_once.observe(&[], start, Duration::ZERO));
}

#[tokio::test(start_paused = true)]
async fn every_kind_of_work_in_flight_holds_the_restart_off() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let front = front_in(&home).await;
    assert_eq!(front.update_blockers().await, Vec::<Blocker>::new());

    // A write being served and a confirmation waiting for the person.
    let write = front.update.write();
    let confirming = front.update.confirmation();
    assert_eq!(
        front.update_blockers().await,
        vec![Blocker::Confirmations(1), Blocker::Writes(1)]
    );
    drop((write, confirming));

    // A drop being received.
    let permit = front.session_drops.acquire().await.unwrap();
    assert_eq!(
        front.update_blockers().await,
        vec![Blocker::SessionDrops(1)]
    );
    drop(permit);

    // The Speaker thinking.
    let busy = Arc::new(AtomicBool::new(true));
    let probe_busy = busy.clone();
    front.update.set_speaker_probe(Arc::new(move || {
        let busy = probe_busy.load(Ordering::SeqCst);
        Box::pin(async move { !busy })
    }));
    assert_eq!(front.update_blockers().await, vec![Blocker::Speaker]);
    busy.store(false, Ordering::SeqCst);
    assert!(front.update_blockers().await.is_empty());

    // A standing order run being launched, and one that reported and is
    // being retired; one whose session runs holds nothing off (it runs in
    // its own host, across the restart). The runs are read once, at the
    // first look: another machine's.
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let front = front_in(&home).await;
    let run = |id: &str, session: Option<&str>, report: bool| {
        let mut run = serde_json::json!({
            "committee": "senate", "order": "sync", "order_rev": 1,
            "run_id": id, "run_seq": 4, "worktree_name": format!("order-{id}"),
            "started_at": chrono::Utc::now(),
        });
        if let Some(session) = session {
            run["session_id"] = session.into();
        }
        if report {
            run["report"] = serde_json::json!({"outcome": "clear"});
        }
        run
    };
    std::fs::write(
        home.join("order-runs.json"),
        serde_json::to_vec(&serde_json::json!([
            run("01JZ0000000000000000000001", None, false),
            run("01JZ0000000000000000000002", Some("s-2"), true),
            run("01JZ0000000000000000000003", Some("s-3"), false),
        ]))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(front.primary().order_run_blockers(), (1, 1));
    assert_eq!(
        front.update_blockers().await,
        vec![
            Blocker::OrderRunsLaunching(1),
            Blocker::OrderRunsReporting(1)
        ]
    );
    for blocker in front.update_blockers().await {
        assert!(!blocker.to_string().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_drain_waits_for_quiet_and_gives_up_naming_what_was_busy() {
    let dir = tempfile::tempdir().unwrap();
    let front = front_in(&dir.path().join("home")).await;
    assert!(!front.update.draining());

    // Busy for the whole wait: it gives up, saying with what.
    let write = front.update.write();
    let started = Instant::now();
    let refused = front
        .drain(PERSON_QUIET, Some(Duration::from_secs(5)))
        .await
        .unwrap_err();
    assert_eq!(refused, vec![Blocker::Writes(1)]);
    assert!(started.elapsed() >= Duration::from_secs(5));
    assert!(
        front.update.draining(),
        "no standing order run is claimed while it drains"
    );

    // Quiet: it passes once quiet for the whole window, and not before.
    drop(write);
    let started = Instant::now();
    front.drain(PERSON_QUIET, Some(PERSON_WAIT)).await.unwrap();
    assert!(started.elapsed() >= PERSON_QUIET);
    assert!(started.elapsed() < PERSON_QUIET + Duration::from_secs(1));

    // An unattended drain needs a minute, and starts over at any work.
    let front2 = front.clone();
    let blip = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let write = front2.update.write();
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(write);
    });
    let started = Instant::now();
    front.drain(AUTO_IDLE, None).await.unwrap();
    assert!(started.elapsed() >= Duration::from_secs(31) + AUTO_IDLE);
    blip.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_restart_is_signalled_once_and_refuses_new_writes() {
    let dir = tempfile::tempdir().unwrap();
    let front = front_in(&dir.path().join("home")).await;
    let mut restart = front.update.restart_requested();
    assert!(!restart.is_requested());
    assert!(!front.update.restarting());
    front.update.begin_restart();
    front.update.begin_restart();
    assert!(front.update.restarting());
    tokio::time::timeout(Duration::from_secs(5), restart.requested())
        .await
        .expect("the restart was asked for");
    assert!(restart.is_requested());
    assert!(
        restarting_refusal()
            .message
            .contains("restarting onto an installed Senate update")
    );
}

#[test]
fn writes_are_told_from_reads_and_streams() {
    let request = |value: serde_json::Value| -> Request { serde_json::from_value(value).unwrap() };
    for read in [
        serde_json::json!({"op": "ping"}),
        serde_json::json!({"op": "status"}),
        serde_json::json!({"op": "sessions"}),
        serde_json::json!({"op": "machines"}),
        serde_json::json!({"op": "update_status"}),
        serde_json::json!({"op": "update_apply", "restart": true}),
        serde_json::json!({"op": "watch"}),
    ] {
        assert!(!counts_as_write(&request(read.clone())), "{read}");
    }
    for write in [
        serde_json::json!({"op": "say", "session": {}, "kind": "note", "body": "hi"}),
        serde_json::json!({"op": "update_policy_confirm"}),
        serde_json::json!({"op": "set_unsafe_mode", "enabled": true}),
    ] {
        assert!(counts_as_write(&request(write.clone())), "{write}");
    }
}

#[test]
fn a_fleet_names_this_machine_and_its_nodes() {
    let online = vec!["macbook".to_owned(), "mini".to_owned()];
    let names = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        plan_fleet(&[], "studio", &online),
        FleetPlan {
            local: true,
            nodes: vec![]
        }
    );
    assert_eq!(
        plan_fleet(&names(&["*"]), "studio", &online),
        FleetPlan {
            local: true,
            nodes: online.clone()
        }
    );
    assert_eq!(
        plan_fleet(&names(&["macbook", "gone"]), "studio", &online),
        FleetPlan {
            local: false,
            nodes: names(&["macbook", "gone"])
        }
    );
    assert_eq!(
        plan_fleet(&names(&["studio", "macbook", "macbook"]), "studio", &online),
        FleetPlan {
            local: true,
            nodes: names(&["macbook"])
        }
    );
}

#[test]
fn the_control_plane_goes_first_and_an_older_node_is_never_asked() {
    let target = v("0.39.0");
    // The control plane runs the target: a newer node is asked.
    assert_eq!(
        node_step(&target, &target, Some(("0.38.0", true))),
        NodeStep::Send
    );
    // It does not yet: the node waits for it.
    assert_eq!(
        node_step(&target, &v("0.38.0"), Some(("0.38.0", true))),
        NodeStep::Queued
    );
    // An older Senate is never sent a request it does not know, whatever
    // the control plane runs.
    assert_eq!(
        node_step(&target, &target, Some(("0.37.2", false))),
        NodeStep::Older
    );
    assert_eq!(
        node_step(&target, &v("0.38.0"), Some(("0.37.2", false))),
        NodeStep::Older
    );
    assert_eq!(
        node_step(&target, &target, Some(("0.39.0", true))),
        NodeStep::UpToDate
    );
    assert_eq!(node_step(&target, &target, None), NodeStep::Offline);
}

fn policy(accepted: UpdateConfig, facts: InstallFacts) -> UpdatePolicyStatus {
    policy::effective_policy(accepted, accepted, &facts)
}

#[test]
fn a_node_obeys_its_control_plane_only_under_its_own_remote_policy_and_for_the_person() {
    let official = InstallFacts::OFFICIAL_MACOS;
    let none: &[String] = &[];
    // Off by default: refused, naming the setting and how to confirm it.
    for refused in [
        policy(OFF, official),
        policy(NOTIFY, official),
        // Confirmed, but not an official install.
        policy(AUTO_REMOTE, InstallFacts::default()),
        policy(
            AUTO_REMOTE,
            InstallFacts {
                homebrew: true,
                ..official
            },
        ),
    ] {
        let error = node_gate(&refused, true, false, none).unwrap_err();
        assert!(error.contains("[update] remote = true"), "{error}");
        assert!(error.contains("senate update policy --confirm"), "{error}");
    }
    let open = policy(AUTO_REMOTE, official);
    assert_eq!(node_gate(&open, true, false, none), Ok(()));
    // Never for an agent, never unverified.
    assert!(
        node_gate(&open, true, true, none)
            .unwrap_err()
            .contains("only the person")
    );
    assert!(
        node_gate(&open, false, false, none)
            .unwrap_err()
            .contains("only the person")
    );
    // A node never fans out.
    assert!(
        node_gate(&open, true, false, &["mini".to_owned()])
            .unwrap_err()
            .contains("updates only itself")
    );
}

#[test]
fn a_node_takes_only_a_newer_version_no_newer_than_the_latest_it_finds() {
    let current = v("0.38.0");
    let latest = v("0.39.1");
    assert_eq!(remote_target(&current, None, &latest), Ok(latest.clone()));
    assert_eq!(
        remote_target(&current, Some("v0.39.0"), &latest),
        Ok(v("0.39.0"))
    );
    for (asked, why) in [
        ("0.38.0", "not newer"),
        ("0.37.0", "not newer"),
        ("0.40.0", "newer than the latest"),
        ("0.39.2-rc.1", "prerelease"),
        ("latest", "not a release version"),
        (
            "https://evil.example/senate.tar.gz",
            "not a release version",
        ),
    ] {
        let error = remote_target(&current, Some(asked), &latest).unwrap_err();
        assert!(error.contains(why), "{asked}: {error}");
    }
}

#[test]
fn lookups_are_due_by_their_interval() {
    let now = 1_800_000_000;
    assert_eq!(due_in(None, now, NOTIFY_EVERY), Duration::ZERO);
    assert_eq!(
        due_in(Some(now - 3600), now, NOTIFY_EVERY),
        NOTIFY_EVERY - Duration::from_secs(3600)
    );
    assert_eq!(
        due_in(Some(now - 7 * 3600), now, AUTO_EVERY),
        Duration::ZERO
    );
    // A clock set back does not wait longer than one interval.
    assert_eq!(due_in(Some(now + 999_999), now, AUTO_EVERY), AUTO_EVERY);
}

#[test]
fn this_machines_update_reads_from_its_policy_and_record() {
    let record = UpdateStateRecord {
        first_seen: Some(FirstSeen {
            version: "999.0.0".into(),
            seen_at: 1,
        }),
        phase: UpdatePhase::Available {
            version: "999.0.0".into(),
        },
        ..UpdateStateRecord::default()
    };
    let info = LocalUpdateInfo::of(
        &policy(AUTO_REMOTE, InstallFacts::OFFICIAL_MACOS),
        &record,
        env!("CARGO_PKG_VERSION"),
    );
    assert_eq!(
        info,
        LocalUpdateInfo {
            capable: true,
            remote: true,
            available: Some("999.0.0".into()),
            phase: Some("available".into()),
        }
    );
    let quiet = LocalUpdateInfo::of(
        &policy(AUTO_REMOTE, InstallFacts::default()),
        &UpdateStateRecord::default(),
        env!("CARGO_PKG_VERSION"),
    );
    assert_eq!(quiet, LocalUpdateInfo::default());
}

#[tokio::test]
async fn a_node_refuses_its_control_planes_update_by_default_and_never_takes_a_policy() {
    use crate::remote::node::NodeHandler as _;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let front = front_in(&home).await;
    front.update.set_facts(InstallFacts::OFFICIAL_MACOS);
    let node = node_mode::FrontNode::new(front.clone(), "studio".into());

    // It says it serves update calls, and that it does not obey them.
    let hello = node.hello().await;
    assert!(hello.update);
    assert!(!hello.update_remote);

    let apply = Request::UpdateApply {
        version: Some("999.0.0".into()),
        restart: true,
        machines: Vec::new(),
    };
    let error = node.call(apply.clone(), true, false).await.unwrap_err();
    assert!(error.contains("[update] remote = true"), "{error}");

    // The person confirmed it here: still never for an agent, nor for
    // other machines.
    std::fs::write(
        home.join("senate.toml"),
        format!(
            "{}\n[update]\nmode = \"auto\"\nremote = true\n",
            std::fs::read_to_string(home.join("senate.toml")).unwrap()
        ),
    )
    .unwrap();
    assert_eq!(front.update.policy().unwrap().effective, OFF, "unconfirmed");
    policy::confirm_update_policy(&home, Some(AUTO_REMOTE), &InstallFacts::OFFICIAL_MACOS).unwrap();
    let error = node.call(apply.clone(), true, true).await.unwrap_err();
    assert!(error.contains("only the person"), "{error}");
    let fan_out = Request::UpdateApply {
        version: Some("999.0.0".into()),
        restart: true,
        machines: vec!["mini".into()],
    };
    let error = node.call(fan_out, true, false).await.unwrap_err();
    assert!(error.contains("updates only itself"), "{error}");
    front.update.refresh_info(None);
    assert!(node.hello().await.update_remote);

    // Confirming a policy is the node's own person's, never a control
    // plane's.
    let confirm = Request::UpdatePolicyConfirm { expected: None };
    let error = node.call(confirm, true, false).await.unwrap_err();
    assert!(error.contains("not served"), "{error}");
    assert!(node_mode::node_admits(&Request::UpdateStatus));
}
