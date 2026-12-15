//! Agent processes and their terminals. Callers own policy, credentials,
//! persistence and the choice of executable.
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
