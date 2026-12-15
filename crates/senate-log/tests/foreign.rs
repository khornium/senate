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
