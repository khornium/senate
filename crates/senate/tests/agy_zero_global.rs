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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_agy_first_user_and_hosted_turns() -> Result<()> {
    let root = tempfile::tempdir_in("/tmp")?;
    if !available(root.path())? {
        return Ok(());
    }
    let cwd = root.path().join("workspace 空");
    fs::create_dir(&cwd)?;
    tokio::try_join!(
        exercise(&cwd, Scenario::User),
        exercise(&cwd, Scenario::Outages),
        exercise(&cwd, Scenario::Late),
    )?;
    assert!(!cwd.join(".senate/runtime").exists());
    Ok(())
}
