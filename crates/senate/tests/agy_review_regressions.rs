//! Native agy PTY with a loopback model and isolated profiles.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "support/common.rs"]
mod common;
#[path = "support/native_agy.rs"]
pub mod native_agy;
use anyhow::Result;
use native_agy::{Scenario, available, exercise};
use std::fs;

use std::os::unix::fs::PermissionsExt;
async fn probe(scenario: Scenario) -> Result<()> {
    let root = tempfile::tempdir_in("/tmp")?;
    if !available(root.path())? {
        return Ok(());
    }
    let cwd = root.path().join("worker");
    fs::create_dir(&cwd)?;
    if scenario == Scenario::Ignore {
        let dir = cwd.join(".senate/runtime");
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let f = dir.join(".gitignore");
        fs::write(&f, b"*\n")?;
        fs::set_permissions(&f, fs::Permissions::from_mode(0o600))?;
    }
    exercise(&cwd, scenario).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restore() -> Result<()> {
    probe(Scenario::Restore).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restore_human() -> Result<()> {
    probe(Scenario::Typed).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty() -> Result<()> {
    probe(Scenario::Empty).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn custom() -> Result<()> {
    probe(Scenario::Custom).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn custom2() -> Result<()> {
    probe(Scenario::CustomWake).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ignore() -> Result<()> {
    probe(Scenario::Ignore).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn noop() -> Result<()> {
    probe(Scenario::Noop).await
}
