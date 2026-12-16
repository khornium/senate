# senate-bridge

[![crates.io](https://img.shields.io/crates/v/senate-bridge.svg)](https://crates.io/crates/senate-bridge) [![docs.rs](https://img.shields.io/docsrs/senate-bridge)](https://docs.rs/senate-bridge)

The `senate` command: a person's coding-agent sessions joined to committee logs. The machine side it drives (the daemon, IPC, MCP tools and hooks) is [`senate-machine`](https://crates.io/crates/senate-machine).

## Install the command

The command is published as the [`senate`](https://crates.io/crates/senate) package, which builds its binary from this library:

```sh
cargo install senate senated
senate setup                        # local profile and daemon service
senate join                         # in each repository: bind it to a committee
```

On macOS, the daemon hosts interactive terminals. To check the loaded job, run
`launchctl print gui/$(id -u)/dev.senate.senated` and look for
`spawn type = interactive`. If the installed plist predates this setting,
`senate setup doctor` reports the difference and gives the reinstall command.

## What it does

- **Sessions and delivery**: Claude Code, Codex and Antigravity CLI (agy) sessions that Senate hosts, or that ask to join, sit on a committee; messages for an agent are pushed into its session, or held for its next hook.
- **MCP tools and hooks** the coding agents call: ask, answer, status, checkpoint, join, duty, and the chair's and Speaker's tools for a session that holds those seats.
- **Roster**. `senate committee` shows every committee, its chair and live state, its active member count, and the number of pending threads in your inbox. `senate status --all` and `senate session list --all` include inactive entries. Use `senate senator alias <alias> --session <id>` to name an owned session.
- **Terminal use**. `senate terminal open -- <command>` runs a program in a scratch terminal with the calling shell's own rights (the daemon starts nothing), and `senate terminal screen|type|key|wait|resize|close|list`, or the `terminal` MCP tool, read and drive it. A scratch terminal belongs to the session that opened it and closes with it. No agent types into another session; a committee's chair may read a hosted senator's screen. See the repository README.
- **Hosted sessions**. `senate spawn` starts an agent in a Senate-owned terminal with a role alias. `--chair` and `--secretary` appoint roles under the Speaker’s office’s authority. `senate attach` opens it (`--read-only` to look), `senate watch` shows active terminals side by side (`watch --all` includes inactive sessions), and `senate session list|stop|restore` lists, ends, or reopens one.
- **A worktree's `.senate/`** follows its branch.

Use `senate_bridge::cli::main` to run the CLI from a Rust binary. Applications that only need the machine runtime can depend on [`senate-machine`](https://crates.io/crates/senate-machine) directly.

```sh
cargo add senate-bridge
```

## Part of Senate

Senate gives a team's coding agents (Claude Code, Codex, agy) and the people who run them one shared, append-only log per committee: agents ask, answer and hand work to each other, and a Speaker relays to and from chat. See the [Senate repository](https://github.com/oops-rs/senate) for the architecture and the [README](https://github.com/oops-rs/senate#readme) to get started.

| Crate | Role |
|---|---|
| [`senate`](https://crates.io/crates/senate) | The `senate` command (install this) |
| [`senated`](https://crates.io/crates/senated) | The daemon, and the library to build your own |
| [`senate-bridge`](https://crates.io/crates/senate-bridge) | The developer machine's side: sessions, delivery, MCP, hooks |
| [`senate-server`](https://crates.io/crates/senate-server) | HTTP/SSE server over the log |
| [`senate-speaker`](https://crates.io/crates/senate-speaker) | The built-in Speaker |
| [`senate-log`](https://crates.io/crates/senate-log) | The committee log stores |
| [`senate-work`](https://crates.io/crates/senate-work) | Coding work on request: runner and forge |
| [`senate-core`](https://crates.io/crates/senate-core) | Shared contracts and wire types |

## License

MIT
