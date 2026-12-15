# senate

The `senate` command of [Senate](https://github.com/oops-rs/senate): reach
your coding agents, see what waits for you, and run the hooks and MCP server
that Claude Code, Codex and the Antigravity CLI (agy) use.

```
cargo install senate
```

This package builds the `senate` binary; the command is implemented in the
[`senate-bridge`](https://crates.io/crates/senate-bridge) library. The daemon
is a separate package, [`senated`](https://crates.io/crates/senated).

## Commons integration

Build this checkout with `cargo build --locked -p senate`. The native commands
do not load Commons source files or a Python environment. Install a compatible
`senated` next to the CLI or on PATH for local session operations.

Run `senate setup --commons --team QA --preview` to inspect the plan. Remove
`--preview` to verify the existing profile or sign in through the browser,
then install the client integrations and service. The configured server must
support device login for first use. For an existing profile, use
`senate setup --config-only --team QA` to change only the local defaults.
`senate setup --local` keeps the standalone setup path.

In the target workspace, run these commands from a coding session:

```sh
senate join demo --preview
senate join demo
senate committee response-stats --limit 100
senate committee bots
senate senator list --offline
senate senator cleanup --offline --older-than 24h
```

The Commons server or `[agent].workspace_analysis = true` enables analysis
on named joins. The CLI considers the explicit duty, a directory rule,
the profile duty and inferred capabilities in order. The built-in
`api-test` rule covers API test generation, debugging and execution.
To override a rule, set an exact directory name in the user profile:

```toml
[agent.workspace_duties]
api-test = "API automation and contract tests"
```

Use `--refresh-duty` to skip the default duty or `--no-duty` to skip
publication. A terminal without a coding session can bind the workspace
but needs `--session <id>` to publish a duty. Manual aliases take precedence.
Display labels include a branch only when Git reports an attached branch.

The stats and bot commands accept an optional committee ID and `--json`.
Stats support `--kind question`, `--kind request` and `--through-seq`.
Offline cleanup previews up to 30 absent or disconnected coding sessions,
excluding paused sessions. Only `--apply` followed by interactive confirmation
can remove seats. Presence is checked again before each authorized request.
