//! The `senate` command for people and agents on a developer machine
//! (`install`, `status`, `inbox`, `take`, `join`, `leave`, `pin`, `unpin`,
//! `where`, `list`, `free`, `init --local`, `service` (keep the daemon
//! running), `update`, and the MCP server and hooks Claude Code and Codex
//! run): [`cli`].
//!
//! The machine side it drives is senate-machine (the daemon `senated
//! --machine` runs, its IPC, sessions, hooks and MCP tools), and below that
//! senate-ipc (paths, the local transport, the HTTP client of a server).
//! Every module of senate-machine is re-exported here under its own name,
//! so `senate_bridge::ipc`, `senate_bridge::daemon` and the rest still name
//! what they always did.
//!
//! Crates on the machine side that need no command line (`senated`, the
//! native apps' core) depend on senate-machine, and build none of the
//! command's own dependencies (`clap`, completions, the updater's archive
//! formats, QR codes).

pub use senate_machine::*;

pub mod cli;
pub mod init;
pub mod speak;
pub mod update;

/// What the command's own unit tests build their fixtures from (the
/// machine's are behind its `cfg(test)`).
#[cfg(test)]
pub(crate) mod test_support {
    use senate_core::{CommitteeId, EventId};

    use crate::ipc::{HostState, SessionRow};
    use crate::session::Runtime;

    /// A hosted session's row in `senate session list`, as the machine's
    /// `sessions` tests make one.
    pub(crate) fn row(name: &str, alias: Option<&str>, state: HostState) -> SessionRow {
        SessionRow {
            hibernation: None,
            attention_tier: Default::default(),
            attention_since: None,
            host_health: None,
            codex_scope_advisory: false,
            paused: false,
            delivery: crate::ipc::SessionDelivery::default(),
            chair: false,
            shown_name: None,
            host_id: EventId::new(),
            session_id: format!("s-{name}"),
            primary: name.parse().unwrap(),
            alias: alias.map(|a| a.parse().unwrap()),
            committee: Some(CommitteeId::new("refund-v2").unwrap()),
            runtime: Runtime::Codex,
            working: false,
            last_activity: chrono::DateTime::default(),
            title: None,
            branch: None,
            model: crate::ipc::HostedModel::default(),
            dir: "/work/refund".into(),
            state,
            started_at: None,
            spawned_at: None,
            attached: false,
            typed_secs_ago: None,
            viewer_tty: None,
            tty: "/home/hosts/x/tty".into(),
            prompt: None,
            machine: None,
        }
    }
}
