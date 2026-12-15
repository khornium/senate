#![cfg_attr(all(doctest, feature = "runtime"), doc = include_str!("../README.md"))]
//! Agent processes and their terminals. Callers own policy, credentials,
//! persistence and the choice of executable.
//!
//! Enable `test-support` only for non-production adapter tests. Cargo
//! feature unification exposes inspection helpers to the whole build.
#[cfg(windows)]
pub mod win;

#[cfg(feature = "runtime")]
pub mod process;
#[cfg(feature = "runtime")]
pub mod pty;

#[cfg(feature = "runtime")]
pub mod terminal;

#[cfg(feature = "runtime")]
pub mod harness;
