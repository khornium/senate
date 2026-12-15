//! Pointing Senate at a database it did not make: refused plainly, and left
//! exactly as it was.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use senate_core::{Address, CommitteeId, Kind, NewEvent, SenatorName};
use senate_log::{LogError, LogStore, SqliteStore};

fn is_foreign(error: &LogError) -> bool {
    matches!(error, LogError::ForeignDatabase(_))
}

fn plain_words(error: &LogError) {
    let text = error.to_string();
    for words in [
        "was not created by Senate",
        "incompatible version",
        "Senate did not change it",
        "new, empty database",
    ] {
        assert!(text.contains(words), "{text:?} lacks {words:?}");
    }
}

fn committee() -> CommitteeId {
    CommitteeId::new("refund-v2").unwrap()
}

fn note(body: &str) -> NewEvent {
    NewEvent::new(
        committee(),
        Kind::Note,
        Address::Senator("alice".parse::<SenatorName>().unwrap()),
        body,
    )
}

#[tokio::test]
async fn a_sqlite_file_of_someone_elses_is_refused_and_left_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("theirs.db");
    {
        let conn = rusqlite_open(&path);
        conn.execute_batch("CREATE TABLE notes (id INTEGER PRIMARY KEY, text TEXT); INSERT INTO notes (text) VALUES ('mine');")
            .unwrap();
    }
    let before = std::fs::read(&path).unwrap();
    let error = SqliteStore::open(&path).await.err().expect("refused");
    assert!(is_foreign(&error), "{error}");
    plain_words(&error);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(!dir.path().join("theirs.db-wal").exists());
}

#[tokio::test]
async fn a_file_that_is_not_a_database_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    std::fs::write(
        &path,
        "a plain text file, long enough to be read as a header ".repeat(40),
    )
    .unwrap();
    let before = std::fs::read(&path).unwrap();
    let error = SqliteStore::open(&path).await.err().expect("refused");
    assert!(is_foreign(&error), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[tokio::test]
async fn a_new_sqlite_file_works_and_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("senate.db");
    let epoch = {
        let store = SqliteStore::open(&path).await.unwrap();
        store.append(note("kept")).await.unwrap();
        store.epoch().await.unwrap()
    };
    let store = SqliteStore::open(&path).await.unwrap();
    assert_eq!(store.epoch().await.unwrap(), epoch);
    assert_eq!(
        store
            .read(&committee(), senate_core::Seq::ZERO, 10)
            .await
            .unwrap()
            .len(),
        1
    );
}

fn rusqlite_open(path: &std::path::Path) -> rusqlite::Connection {
    rusqlite::Connection::open(path).unwrap()
}

#[tokio::test]
async fn every_supported_version_opens_and_migrates() {
    for version in 1..=4 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("senate.db");
        let conn = rusqlite_open(&path);
        conn.execute_batch(include_str!("../migrations-sqlite/0001_init.sql"))
            .unwrap();
        if version >= 3 {
            conn.execute_batch(include_str!("../migrations-sqlite/0003_registry.sql"))
                .unwrap();
        }
        if version >= 4 {
            conn.execute_batch(include_str!(
                "../migrations-sqlite/0004_webhook_receipts.sql"
            ))
            .unwrap();
        }
        conn.pragma_update(None, "user_version", version).unwrap();
        drop(conn);
        let store = SqliteStore::open(&path).await.unwrap();
        store.append(note("migrated")).await.unwrap();
        let url = format!("sqlite:{}", path.display());
        assert!(matches!(
            senate_log::inspect(&url).await,
            Ok(senate_log::Inspection::Log { pending: false, .. })
        ));
    }
}

#[tokio::test]
async fn incomplete_versioned_logs_are_refused_before_wal() {
    for version in 1..=4 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial.db");
        let conn = rusqlite_open(&path);
        conn.execute_batch(include_str!("../migrations-sqlite/0001_init.sql"))
            .unwrap();
        if version < 3 {
            conn.execute_batch("DROP TABLE cursors").unwrap();
        } // From v3 onward the missing table is registry.
        conn.pragma_update(None, "user_version", version).unwrap();
        drop(conn);
        let before = std::fs::read(&path).unwrap();
        let url = format!("sqlite:{}", path.display());
        assert!(matches!(
            senate_log::inspect(&url).await,
            Err(LogError::ForeignDatabase(_))
        ));
        assert!(matches!(
            SqliteStore::open(&path).await,
            Err(LogError::ForeignDatabase(_))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(!dir.path().join("partial.db-wal").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sqlite_files_are_private_under_normal_umask() {
    use std::os::unix::fs::PermissionsExt;
    // umask is process-wide. Set it only in a child running this test.
    if std::env::var_os("SENATE_TEST_UMASK_CHILD").is_none() {
        let status = std::process::Command::new("sh")
            .args([
                "-c",
                "umask 022 && exec \"$0\" --exact sqlite_files_are_private_under_normal_umask",
            ])
            .arg(std::env::current_exe().unwrap())
            .env("SENATE_TEST_UMASK_CHILD", "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(dir.path().join("log.db")).await.unwrap();
    store.append(note("private")).await.unwrap();
    for name in ["log.db", "log.db-wal", "log.db-shm"] {
        let mode = dir
            .path()
            .join(name)
            .metadata()
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{name}");
    }
}
