//! The foundation every client of a Senate developer machine shares, below
//! the daemon (senate-machine), the `senate` command (senate-bridge) and the
//! native apps (senate-app-core):
//!
//! - [`paths`]: where the machine's files live ([`paths::Paths`]:
//!   `~/.senate`, or `$SENATE_HOME`);
//! - [`local`]: the transport between the daemon and its clients on the
//!   same machine, a Unix domain socket on Unix and a named pipe on Windows;
//! - [`client`]: the HTTP and SSE client of a Senate server.
//!
//! It names no daemon, terminal, MCP or command-line type: a client that
//! needs only these pulls in none of them.

mod a2a;
pub mod client;
pub mod local;
pub mod paths;
#[cfg(windows)]
#[doc(hidden)]
pub use senate_host::win;

pub use paths::Paths;
