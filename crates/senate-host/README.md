# senate-host

Run an executable in a PTY on Unix or a ConPTY on Windows. The library also
speaks local Codex App Server and Claude inbox protocols and can prepare
Codex, Claude Code and Antigravity sessions. It has no dependency on any
other Senate package, database, daemon or installed command.

```rust
use senate_host::pty::Launch;
use std::path::Path;

async fn run_once(helper: &Path, work: &Path) -> anyhow::Result<()> {
    let mut session = Launch::new(helper)
        .current_dir(work)
        .env_remove("CLAUDE_CODE_MESSAGING_TOKEN")
        .spawn(24, 80)?;
    let owner = session.child.identity()?;
    assert_eq!(owner.pid, session.child.id());
    session.writer.resize(32, 100)?;
    session.child.stop_group().await
}
```

Run inside Tokio with I/O and timers enabled. Pass a trusted executable
and authorize its working directory first. The child inherits the parent
environment with the requested removals and overrides. The launch builder
does not implement Debug. Keep secrets out of arguments and terminal logs.
For a long-running child, drain the reader concurrently or use
`terminal::Tty::drain`. Keep the child until `wait` or `stop_group` completes.
Check `BoundProcess` for continued ownership. A PID alone can be reused.

Start with `harness::command` for interactive agents. It clears inherited
native session markers. Give `claude::session` or `agy::session` a fresh,
private directory for each launch. The caller keeps files available for
the whole session and removes the directory on failure or completion.
Use `claude::session_with_config` for an observer, additional lifecycle
commands, inbox acceptance and a stdio MCP server. Quote hook commands
for the runtime shell and omit any already installed handlers.
`agy::session_with_grants` accepts per-session allow rules. Use
`agy::session_with_permissions` to retain existing allow, ask and deny rules
when agy replaces the permissions field.
The caller approves the workspace before invoking the Codex project trust or agy workspace helpers.
These helpers write no global configuration.

Use `harness::codex::Server` to own a dedicated local server. Supply the
authentication digest and keep the token in your broker.
`Server::start_with_config` accepts a `codex::SessionConfig` for scoped
MCP servers and exact command hook trust. Only supply trusted commands.
Use the WebSocket
client on a trusted local stream only. The embedding application is
responsible for authenticating peers, setting timeouts, interpreting
events, granting approvals and choosing when to resume a thread. An ACP
client can run as a supplied executable with its own protocol and UI.

The default `runtime` feature provides these APIs. With default features
disabled, only native Windows utilities are available on Windows.
Enable `test-support` only for non-production adapter tests. Cargo unifies
features across dependencies, so enabling it in a production graph exposes
command inspection helpers and test sinks to other consumers.
The [standalone test](tests/standalone.rs) uses its own test executable
as a fake agent, exercises two simultaneous sessions and needs no account.
