//! Telling a database Senate made from one it did not.
//!
//! Pointing Senate at a SQLite file some other program made would otherwise
//! end in a migration or query error that says nothing a person can act on.
//! Before any migration runs, [`SqliteStore::open`](crate::SqliteStore::open)
//! looks at what the file holds, reading only, and refuses with
//! [`LogError::ForeignDatabase`] when it is not Senate's.
//!
//! The judgement itself is pure ([`sqlite_refusal`]) so it is tested without
//! a database.

use crate::error::LogError;

/// The columns of `events` that Senate's schema defines.
pub(crate) const EVENT_COLUMNS: &[&str] = &[
    "committee",
    "seq",
    "id",
    "ts",
    "kind",
    "from_addr",
    "thread",
    "body",
    "envelope",
];

pub(crate) fn foreign(detail: impl Into<String>) -> LogError {
    LogError::ForeignDatabase(detail.into())
}

fn missing_event_columns(events: &[String]) -> Vec<&'static str> {
    EVENT_COLUMNS
        .iter()
        .copied()
        .filter(|c| !events.iter().any(|have| have == c))
        .collect()
}

/// Why this SQLite file is not a Senate log, or `None`. `user_version` counts
/// the migrations applied, `tables` are the file's user tables, `events` the
/// columns of its `events` table when it has one, `known` how many
/// migrations this Senate has.
pub(crate) fn sqlite_refusal(
    user_version: i64,
    tables: &[String],
    events: Option<&[String]>,
    known: usize,
) -> Option<String> {
    if user_version == 0 {
        // A file Senate has not touched is empty; one with tables is
        // someone else's.
        return (!tables.is_empty()).then(|| {
            format!(
                "it is a SQLite file with tables of its own ({})",
                tables.join(", ")
            )
        });
    }
    if usize::try_from(user_version).map_or(true, |v| v > known) {
        return Some(format!(
            "it is at schema version {user_version}, which this Senate does not know"
        ));
    }
    // v2 converted names in place. v4 added only an index.
    for table in [
        "log_meta",
        "committee_heads",
        "events",
        "cursors",
        "mirrors",
        "heartbeats",
    ]
    .into_iter()
    .chain((user_version >= 3).then_some("registry"))
    {
        if !tables.iter().any(|name| name == table) {
            return Some(format!("it has no `{table}` table"));
        }
    }
    let Some(events) = events else {
        return Some("it has no `events` table".to_owned());
    };
    let missing = missing_event_columns(events);
    (!missing.is_empty()).then(|| {
        format!(
            "its `events` table has no column {}",
            missing
                .iter()
                .map(|c| format!("`{c}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    fn senate_events() -> Vec<String> {
        cols(EVENT_COLUMNS)
    }

    #[test]
    fn a_sqlite_file_is_senates_when_empty_or_at_a_known_version_with_its_columns() {
        assert_eq!(sqlite_refusal(0, &[], None, 1), None);
        let events = senate_events();
        assert_eq!(
            sqlite_refusal(
                1,
                &cols(&[
                    "events",
                    "log_meta",
                    "committee_heads",
                    "cursors",
                    "mirrors",
                    "heartbeats"
                ]),
                Some(&events),
                1
            ),
            None
        );
    }

    #[test]
    fn a_sqlite_file_of_something_else_is_foreign() {
        assert!(sqlite_refusal(0, &cols(&["notes"]), None, 1).is_some());
        assert!(sqlite_refusal(3, &[], None, 1).is_some());
        assert!(sqlite_refusal(1, &cols(&["notes"]), None, 1).is_some());
        let theirs = cols(&["topic", "seq"]);
        assert!(sqlite_refusal(1, &cols(&["events"]), Some(&theirs), 1).is_some());
    }
}
