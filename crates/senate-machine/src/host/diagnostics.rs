//! Viewer lifecycle events shared by the CLI, daemon and host. This sink
//! works before the CLI has a terminal and outside the daemon's subscriber.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::paths::Paths;

const LOG_LIMIT: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptId(u64);

impl AttemptId {
    /// A fresh random id: not a `Default`, since no two attempts share one.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        let (random, _) = uuid::Uuid::new_v4().as_u64_pair();
        Self(random)
    }
}

impl std::fmt::Display for AttemptId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

#[derive(Clone, Copy)]
pub struct Trace<'a> {
    path: &'a Paths,
    pub(crate) id: AttemptId,
    component: &'static str,
}

impl<'a> Trace<'a> {
    pub fn new(path: &'a Paths, id: AttemptId, component: &'static str) -> Self {
        Self {
            path,
            id,
            component,
        }
    }

    pub(crate) fn paths(self) -> &'a Paths {
        self.path
    }

    // Pass only fixed vocabulary and identifiers from the attach protocol.
    // In particular, never record a request, error message, ticket or frame.
    pub fn event(self, phase: &'static str, fields: Value) {
        let path = self.path.home().join("viewer-diagnostics.jsonl");
        if !crate::testenv::confined(&path) {
            return;
        }
        let mut line = json!({
            "at": chrono::Utc::now(),
            "attempt_id": self.id.to_string(),
            "component": self.component,
            "phase": phase,
            "detail": fields,
        })
        .to_string();
        line.push('\n');
        let _ = append(&path, line.as_bytes(), LOG_LIMIT);
    }
}

fn open_file(path: &Path, append: bool) -> io::Result<File> {
    use crate::fsmode::OpenOptionsExt as _;
    let mut options = fs::OpenOptions::new();
    options.write(true).append(append).create(true).mode(0o600);
    crate::fsmode::no_follow(&mut options);
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

fn append(path: &Path, line: &[u8], limit: u64) -> io::Result<()> {
    if line.len() as u64 > limit {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let lock = open_file(&path.with_extension("jsonl.lock"), false)?;
    lock.lock()?;
    let mut file = open_file(path, true)?;
    if file.metadata()?.len().saturating_add(line.len() as u64) > limit {
        drop(file);
        fs::rename(path, path.with_extension("jsonl.1"))?;
        file = open_file(path, true)?;
    }
    file.write_all(line)
}

// An anyhow context lets the caller retain its original error (including Busy)
// while Watch and the diagnostics sink show only a safe category.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Failure(pub(crate) &'static str);

pub(crate) fn category(error: &anyhow::Error) -> &'static str {
    error.downcast_ref::<Failure>().map_or_else(
        || {
            if error.is::<super::Busy>() {
                "busy"
            } else {
                "attach_io_failed"
            }
        },
        |failure| failure.0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_keeps_complete_records_and_one_backup() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("viewer-diagnostics.jsonl");
        let backup = path.with_extension("jsonl.1");
        append(&path, b"{}\n", 6)?;
        append(&path, b"{}\n", 6)?;
        assert!(!backup.exists());
        append(&path, b"[]\n", 6)?;
        assert_eq!(fs::read(&backup)?, b"{}\n{}\n");
        assert_eq!(fs::read(&path)?, b"[]\n");
        append(&path, b"null\n", 6)?;
        assert_eq!(fs::read(&backup)?, b"[]\n");
        assert_eq!(fs::read(&path)?, b"null\n");
        Ok(())
    }
}
