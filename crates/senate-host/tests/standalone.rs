//! Also run verbatim as an external crate against the packaged library.
#![cfg(feature = "runtime")]
use senate_host::{
    harness::{self, agy, claude},
    pty::{Launch, Session},
    terminal::emulation::Scheme,
};
use std::{path::Path, time::Duration};

#[test]
fn fixture() {
    let Ok(label) = std::env::var("HOST_FIXTURE") else {
        return;
    };
    assert!(std::env::var_os("HOST_REMOVED").is_none());
    assert_eq!(
        std::env::current_dir().unwrap().canonicalize().unwrap(),
        std::fs::canonicalize(std::env::var_os("HOME").unwrap()).unwrap()
    );
    println!("ready-{label}-{}", std::process::id());
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    println!("got-{label}-{}", line.trim());
    std::io::stdin().read_line(&mut line).unwrap();
    std::process::exit(23);
}

fn prepare(dir: &Path, label: &str) -> Launch {
    harness::command(
        &std::env::current_exe().expect("fixture executable"),
        dir,
        Scheme::Dark,
    )
    .args(["--exact", "fixture", "--nocapture"])
    .env("HOME", dir)
    .env("HOST_FIXTURE", label)
    .env("HOST_REMOVED", "must disappear")
    .env_remove("HOST_REMOVED")
}

async fn expect(session: &mut Session, needle: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut output = Vec::new();
        let mut buf = [0; 1024];
        while !output.windows(needle.len()).any(|s| s == needle.as_bytes()) {
            let n = session.reader.read(&mut buf).await.expect("fixture output");
            assert_ne!(n, 0);
            output.extend_from_slice(&buf[..n]);
        }
    })
    .await
    .expect("fixture did not report expected state");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_helper_is_isolated_and_reaped() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let start = |launch: Launch| tokio::spawn(async move { launch.spawn(24, 80).unwrap() });
    let (one, two) = tokio::join!(start(prepare(a.path(), "a")), start(prepare(b.path(), "b")));
    let (mut one, mut two) = (one.unwrap(), two.unwrap());
    let (pid1, pid2) = (one.child.id(), two.child.id());
    assert_ne!(pid1, pid2);
    expect(&mut one, &format!("ready-a-{pid1}")).await;
    expect(&mut two, &format!("ready-b-{pid2}")).await;
    let actor = one.child.identity().unwrap();
    assert_eq!(actor.pid, pid1);
    assert!(actor.live());
    assert!(one.child.try_wait().unwrap().is_none());
    one.writer.resize(29, 100).unwrap();
    one.writer.write_all(b"hello\r").await.unwrap();
    expect(&mut one, "got-a-hello").await;
    one.child.stop_group().await.unwrap();
    assert_eq!(actor.liveness(), Some(false));
    assert!(one.child.try_wait().unwrap().is_some());
    one.child.stop_group().await.unwrap();
    assert!(one.child.identity().is_err());
    assert!(two.child.identity().unwrap().live());
    two.writer.write_all(b"world\r").await.unwrap();
    expect(&mut two, "got-b-world").await;
    two.writer.write_all(b"quit\r").await.unwrap();
    let status = tokio::time::timeout(Duration::from_secs(5), two.child.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.code(), Some(23));
}

#[tokio::test]
async fn nonexistent_helper_fails_before_returning_a_session() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        Launch::new(dir.path().join("missing"))
            .spawn(24, 80)
            .is_err()
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn overlays_are_local_and_do_not_replace_existing_files() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let cmd = || Launch::new("fixture");
    let _new = claude::session(cmd(), "id", false, a.path(), "hook-a").unwrap();
    let _resume = claude::session(cmd(), "id", true, b.path(), "hook-b").unwrap();
    assert!(claude::session(cmd(), "other", true, a.path(), "replacement").is_err());
    for (dir, hook) in [(a.path(), "hook-a"), (b.path(), "hook-b")] {
        let data = std::fs::read_to_string(dir.join("approval-hooks.json")).unwrap();
        assert_eq!(data.matches(hook).count(), 4);
        let _agy = agy::session(cmd(), dir, dir, agy::Start::Prompt("start")).unwrap();
        assert!(dir.join("agy-settings.json").is_file());
    }
}

#[tokio::test]
async fn abandoning_a_launch_before_publication_stops_the_child() {
    let home = tempfile::tempdir().unwrap();
    let mut session = prepare(home.path(), "lost").spawn(24, 80).unwrap();
    expect(&mut session, "ready-lost-").await;
    let owner = session.child.identity().unwrap();
    drop(session);
    tokio::time::timeout(Duration::from_secs(5), async {
        while owner.liveness() != Some(false) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the abandoned child was not reaped");
}

#[cfg(unix)]
#[test]
fn unrepresentable_workspace_never_trusts_a_lossy_path() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(OsStr::from_bytes(b"work-\xff"));
    assert!(
        !harness::codex::codex_trust_keys(&path)
            .iter()
            .any(|key| key.contains(char::REPLACEMENT_CHARACTER))
    );
    let result = agy::session(
        Launch::new("fixture"),
        &path,
        home.path(),
        agy::Start::Prompt("start"),
    );
    assert!(matches!(result, Err(e) if e.kind() == std::io::ErrorKind::InvalidInput));
    assert!(!home.path().join("agy-settings.json").exists());
}
