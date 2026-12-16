# Local agent hosting

A host owns a process, the master terminal and the state needed to interpret
its output. A machine owns the right to start that process, the assignment
to a seat, the persisted session and the right to reconnect or send input.
A native thread can outlive its terminal. Closing a viewer has no effect on
the process. These distinctions determine the library boundary.

## External dependency

Senate uses [oops-rs/agentamer](https://github.com/oops-rs/agentamer) 0.1.0
with default features disabled. Machine enables `runtime` and adds
`test-support` for tests. IPC uses `agentamer::win` only on Windows.
Packaging and standalone consumer tests live upstream.

During Stage A, with a sibling checkout of `oops-rs/agentamer`, run from the
Senate workspace root and pass the patch on each Cargo invocation.
For Clippy, place `--config` after `clippy` so the subcommand receives it.

```sh
cargo --config 'patch.crates-io.agentamer.path="../agentamer"' test --locked -p senate-machine --lib
cargo clippy --config 'patch.crates-io.agentamer.path="../agentamer"' --locked --workspace --all-targets -- -D warnings
```

The patched lock entry has no registry source or checksum. After publishing
agentamer 0.1.0 to crates.io, run `cargo update -p agentamer` in Senate without
the patch, verify the registry source and checksum and commit the lockfile
before [Senate regression and release](release.md#native-host-dependency).

## Audit and dependency direction

The starting point was a clean local main at `1e2e00ac` after PostgreSQL
removal and the release profile change. The original host was distributed
across terminal code, kernel inspection, delivery and hooks. In particular,
moving the entire `host` module would pull the following cycle across the
crate boundary.

```text
daemon/hosts, host_policy, session_ops -> host::start / session-host
host::run -> session, ipc, paths, fsmode, install, host_approval
host/codex_backend -> BridgeConfig, delivery::codex, linux_scope
host/view, control, look, paste -> daemon, state, remote, transfer,
                                 format, approvals, app_confirmation
daemon -> host (admission, publication, control and reconciliation)
```

The implemented dependency graph below shows normal local hosting paths.
Server assembly and other independent dependencies are omitted.

```text
senate -> senate-bridge -> senate-machine
senated                 -> senate-machine
senate-app-core (UniFFI) -> senate-machine
senate-machine -> senate-ipc -> senate-a2a, senate-core, HTTP/SSE
               -> senate-acp
               -> agentamer (runtime) -> third-party crates only
senate-ipc     -> agentamer (Windows only, default features off)
independent-consumer -> agentamer (runtime)
```

The CLI, service, app and end-to-end fixtures keep their existing entry
points. No extra ABI crosses UniFFI. `senate-core` still defines the domain.
The host crate has no path back to it, even for names, locale or approval
policy. The machine adapter translates native choices, times and evidence
into domain types. Rust types shared with the old API use re-exports, including
the Windows helpers, Claude permission observations, Codex WebSocket module,
trust functions and terminal program status. Existing `senate_machine::host`
and bridge re-exports remain. There is no new wire format or SQLite migration.

## What moved and who owns it

| Original code | Destination under `agentamer/src` | What the adapter still owns |
| --- | --- | --- |
| `kernel_process.rs`, PID probing in `host.rs`, macOS boot query | `process.rs` | Machine scopes, platform signing, path pins and admission using PID, birth and boot identity |
| `senate-ipc/src/win.rs` and Windows path normalization | `win.rs`, re-exported by IPC | Named pipe transport and machine-specific job naming and recovery |
| `host.rs`, `host/conpty.rs`, Unix spawn in `host/scratch.rs` | `pty.rs`, `pty/conpty.rs` | Scratch ownership, command policy, startup and shutdown protocols |
| `host.rs` output pump and mode state, `host/{emulation,input,keyboard,keys,scroll,vt}.rs` | `terminal.rs` and corresponding files in `terminal/` | `host/terminal.rs`, `view/`, picker, title, viewer activity and local terminal attachment |
| `host/watch.rs`, `prompt.rs`, `evidence.rs`, clock in `host_approval.rs` | `terminal/{screen,prompt}.rs`, `terminal.rs` | Watcher wire protocol, marker lookup by host ID, attention tiers, authorization and activity folding |
| `configure_runtime_command` | `harness.rs`, `harness/{codex,claude,agy}.rs` | Choose runtime, executable, model, effort, review policy, seat name, environment markers and quoted observer command |
| `host/codex_backend.rs`, `delivery/codex.rs`, `delivery/codex/ws.rs`, native sandbox names | `harness/codex.rs`, `harness/codex/{client,config,ws}.rs` | Dedicated broker, authenticated relay, proxy selection, approvals, mode enforcement, injection content, retries and delivery outcomes |
| `delivery/inbox.rs`, `hook.rs`, `host_approval.rs` | `harness/claude/inbox.rs`, `harness/claude.rs` | Confinement, registration, hook trust and responses, redelivery, who can grant permission |
| `session.rs` conversation ID and presence checks | `harness/agy.rs` | Session binding, subagent rejection, naming deadline, conversation replacement and wake policy |

`daemon.rs` and `daemon/{hosts,host_policy,hosted_approvals,session_ops,auto_resume}.rs`
own the machine's orchestration and reconciliation. `session.rs`, `sessions.rs`,
`state.rs` and `ipc.rs` continue to own persistent identity, public listings,
queues, epochs and requests. `hook/`, `install/`, `delivery/` and `review_mode.rs`
retain installation, policy, routing and bilingual messages. `terminal.rs`,
`transfer.rs`, `remote/` and `worktree.rs` retain remote and local commands,
upload and file access checks, and worktree authorization. Linux, macOS and
Windows scope modules enforce official containment. Moving those choices into
the runtime would require the caller's machine configuration or its full
security model. Only the common kernel and process operations moved.

The ACP protocol already has its own client in `senate-acp`. Machine's
`acp/` and managed ACP support own the official UI, session, prompt, resume,
permission, MCP and shutdown flows. The host launches their supplied
executable on the same PTY. An embedder can select another ACP client.
There is no second ACP implementation or bundled ACP backend in this library.

## Process lifecycle and recovery

1. The daemon checks seat, capacity, review, workspace and operator policy.
   Its default helper is a sibling `senate` with the platform executable
   suffix. The existing start functions with `host_binary` accept explicit
   paths. On Windows `senatedw.exe` starts `senated.exe`, which still resolves
   the CLI. A dedicated Codex supervisor may be started before the TUI.
2. Machine launches `session-host` through its platform scope and removes
   configured secrets. The bridge dispatches to `host::run`. The helper
   owns the directory lock, process record, private endpoints and protocol
   file. It detaches on Unix. The host runtime spawns the TUI with its own
   process group or assigns the suspended ConPTY process to a job before
   resuming it. The adapter records the actor and registers any backend lease.
3. The terminal pump drains continuously. Startup failure before publication
   rolls back the launch. The existing READY/PUBLISHED exchange distinguishes
   provisional and committed launches. The detached helper survives loss of a
   daemon after publication. The library by itself provides no such daemon.
4. A replacement daemon rediscovers the helper using persisted identity,
   process birth and boot, the live daemon socket and peer checks. The
   existing protocol version, signed helper checks where applicable, ticket
   nonce, expiry, viewer identity and write permissions still apply. A viewer
   can be replaced. A watcher gets snapshots and fit requests only. Joining or
   resynchronizing uses the output gate so a snapshot cannot split a batch.
5. The adapter distinguishes stop, loss of a backend lease, TUI death,
   interrupted turns, unloaded or switched native threads, and temporary
   disconnection. It audits stops and owns restore after a daemon restart.
   Unix stop signals the whole group before reaping the leader, guarding
   against PID reuse. Windows termination uses the job. Dropping an unreaped
   child during failed publication also requests cleanup. A child that has
   independently detached from its group needs the caller's OS containment.

## Rust surface and configuration contract

See the [crate README](https://github.com/oops-rs/agentamer#readme) and
[standalone fixture](https://github.com/oops-rs/agentamer/blob/main/tests/standalone.rs). The
concrete `pty::Launch` accepts a program, OS-native arguments, environment
overrides/removals and a working directory. `spawn` returns independent
reader and writer halves plus `HostedChild` with `identity`, `try_wait`,
`wait` and `stop_group`. Keep the child until reaped. `process::BoundProcess`
provides liveness, ancestry and direct child checks. Only a verified live
process without children returns true from `childless()`.
`terminal::Tty` handles output, resize and rejoin.
`terminal::screen` maintains a bounded VT mirror, changes and
snapshots. Input and prompt classifiers produce observations only.

* `harness::command` clears inherited native session identifiers and applies
  terminal defaults. The caller controls all other inherited environment and
  must strip application credentials before spawning. The launch object has
  no Debug implementation. Command inspection and sink fixtures are enabled
  only by `test-support`.
* `codex::Server` starts and observes a dedicated loopback app-server with a
  caller-provided token digest. The official broker issues the capability,
  verifies ownership and supplies authentication to the local relay. An
  explicitly supplied TUI token travels via the named environment variable.
  `codex::client::Client` handles initialization, model discovery, thread
  start/resume, native settings, context injection, start, steer, interrupt
  and archive. Machine still checks the effective native reply on creation
  and restore, updates already-loaded threads and rejects unreviewed modes.
  The command channel skips unrelated notifications. The separate event
  connection and approval responders remain in Machine. The lightweight
  WebSocket framing assumes a trusted local stream. Senate supplies the
  command matcher to `check_hook_coverage_with_owner` and maps coverage
  states to English and Chinese messages. Matching an executable and hook
  subcommand identifies possible drift. Trust still requires the exact hash.
* `claude::session_with_config` accepts a quoted observer, lifecycle
  commands, an inbox preference and an optional stdio MCP server.
  Machine resolves the bridge executable and selects missing declarations.
  Inbox framing is local, undocumented and bounded. Registration and
  transcript association stay in Machine. A finished tool clears the matching
  approval by fingerprint, including failed and interrupted tools.
* `agy::session_with_permissions` selects an interactive prompt or conversation
  resume and trusts just the selected workspace. Senate passes the complete
  permissions map to preserve allow, ask and deny rules. Presence discovery
  on macOS checks unique descriptors
  and lock ownership against a live actor. Senate validates its session key
  and transcript hint, then falls back to `agy::conversation_db_path` for
  the native database location. Senate owns the read-only timeline reader.
* A trusted caller provides a fresh private session directory. Files are
  exclusive creations with mode 0600 on Unix. The caller retains them for
  the lifetime of the process and cleans up even on launch failure. The
  official helper uses its directory guard. Raw Unix paths stay OS strings.
  Unrepresentable JSON workspace paths are rejected. Lossy names cannot
  become Codex project trust entries. ConPTY rejects invalid arguments and
  applies Windows quoting and case-insensitive environment rules.

A new trait hierarchy, global event bus and embedded daemon were unnecessary.
A synchronous stopping hook must return a decision before the turn ends.
A completed turn is already history. The current channels preserve this
distinction, including late hooks, without synthesizing a second turn.
Native permission requests remain separate from approval decisions.

## Historical measurements of the in-tree extraction

These numbers cover the original move out of Machine, before the library
became an external dependency. They describe that revision’s feature set.

Measurements are from an Apple Silicon Mac, Rust 1.100.1,
`aarch64-apple-darwin`, with unchanged defaults and the workspace lockfile.
For each root, `cargo tree --locked -p PACKAGE -e normal --prefix depth
--format "{p}|{f}"` was counted by unique package name and version, excluding
the root. Direct means depth one. Indirect excludes all direct packages.
The last column counts workspace dependencies, including the packaged host
for the external consumer.

| Root | Direct before → after | Indirect before → after | Total before → after | Local before → after |
| --- | ---: | ---: | ---: | ---: |
| senate-machine | 48 → 48 | 186 → 187 | 234 → 235 | 8 → 9 |
| senate | 1 → 1 | 268 → 269 | 269 → 270 | 12 → 13 |
| senated | 23 → 23 | 281 → 282 | 304 → 305 | 13 → 14 |
| Original host crate | 13 | 39 | 52 | 0 |
| independent-consumer | 3 | 53 | 56 | 1 |

The review follow-up removed `chrono` and its transitive `num-traits` from
both standalone graphs. On macOS `process::started_at` now returns whole
Unix seconds for display. Machine converts that value to UTC for the same
IPC field. Process ownership still uses the full kernel birth identifier.
On Windows, IPC requests only `Win32_Foundation` directly and Host no longer
requests `Win32_Storage_FileSystem`.

Machine replaces its normal direct `pty-process` edge with the host library
and keeps a Unix test dependency. All three existing roots added just one
package. Feature sets of pre-existing packages and duplicate-version names
were unchanged. The host has two versions of `syn` through proc macros.
There is no Basis, MCP framework, clap, SQLite, HTTP/SSE client, Observe
service or Senate domain crate in the consumer's normal dependency graph.
The small new graph is a benefit for independent consumers.

The following sizes and timings compare the baseline with the extraction
at `3593c26f`, before the dependency cleanup. Both builds used clean target
directories and `cargo build --locked --release -p senate -p senated`, ThinLTO,
one codegen unit, opt-level `s` and stripped symbols.

| Executable | Before (bytes) | After (bytes) | Difference |
| --- | ---: | ---: | ---: |
| senate | 30,245,648 | 30,308,800 | +63,152 (+0.209%) |
| senated | 48,165,488 | 48,190,384 | +24,896 (+0.052%) |

Clean elapsed times were 149.88 s and 152.54 s. Another build during the
extraction took 148.56 s. Concurrent checks, filesystem caches and one sample
per revision limit timing conclusions. The official binaries grew slightly.
No symbol-level attribution was attempted. An isolated host test build took
5.97 s. The external fixture compiled in 4.63 s and its debug test executable
was 4,698,616 bytes. This includes libtest and uses a different profile so it
cannot measure a release application size saving.

| Variant | Evidence | What is gained or lost |
| --- | --- | --- |
| A. Original Machine | Built, measured and tested at `1e2e00ac` | Detached recovery works with the official protocol. Consumers inherit the machine graph and configuration. The baseline host filter passed 286 tests when run with fixture process access and the Keychain case excluded. |
| B. Move all of `host/` | Static dependency analysis | Direct calls back into daemon and state form a cycle. Bringing along IPC, transfers, approval, worktrees and viewer commands would reproduce the machine and its authorization dependencies. No viable build or size estimate. |
| C. Launcher only | Static comparison | A command builder could isolate flags. The child, job, authenticated app-server, native session probes, terminal and rejoin state would still need Machine. No independent stop or restore test would be possible with that API alone. |
| D. Runtime and adapters | Built and measured above | Native mechanisms and process identity are independently testable. Official admission, rollback, reattach, protocol and lifecycle survive in the adapter. A machine-free consumer supplies its own lifecycle if it needs detached persistence. |
| E. Consumer outside workspace | Built and executed from Cargo's normalized package | Concurrent PTYs, explicit helper, identity, output, input, resize, failure, cancellation and cleanup work without any domain crate. This exercises a local host and does not claim official daemon recovery. |

Without the kernel code an embedder could only compare untrusted PIDs.
Without the terminal pump and mirror it would lose consistent rejoin and
mode handling. Without the native protocol adapters it would need to
recreate authentication framing, session selection and thread calls.
Sharing the Windows primitives avoids duplicating unsafe OS code or pulling
the IPC client into Host. With default features off the Windows tree was
just `windows-sys` and `windows-link`. On Unix this mode offers no runtime.
The external library now exposes `process`, `pty`, `terminal`, `codex`, `claude`
and `agy` features. Machine requests their union through `runtime`. Codex uses
TOML for trust overrides and Claude uses SHA-256 for permission fingerprints.
ACP remains optional through the caller. Platform code is target-gated.

## Scoped integration references

The following are design references only. No source was imported from
[T3 Code](https://github.com/pingdotgg/t3code),
[Orca](https://github.com/stablyai/orca) or
[cmux](https://github.com/manaflow-ai/cmux). Recheck their respective
licenses before considering any future reuse.

* The [T3 Codex adapter](https://github.com/pingdotgg/t3code/blob/main/apps/server/src/orchestration-v2/Adapters/CodexAdapter.ts#L1917)
  associates thread-specific MCP environment with a shared server. It
  correlates requests by thread and turn. Login belongs to the server.
  Loaded threads can retain old overrides. Its close/unload, resume,
  `thread/inject_items`, start and steer flows illustrate why a caller must
  verify the effective thread configuration. The [Claude SDK adapter](https://github.com/pingdotgg/t3code/blob/main/apps/server/src/orchestration-v2/Adapters/ClaudeAdapter.ts#L3065)
  coordinates hook callbacks and `canUseTool` to avoid answering the same
  permission twice. These SDK capabilities have no automatic PTY equivalent.
* Orca separates [managed home rules](https://github.com/stablyai/orca/blob/main/src/main/codex/configuration/homes/codex-managed-home-rules.ts),
  [pane ownership](https://github.com/stablyai/orca/blob/main/src/main/codex/configuration/homes/codex-pane-account-registry.ts),
  [reconciliation](https://github.com/stablyai/orca/blob/main/src/main/codex/hooks/reconciliation/codex-hook-reconcile.ts)
  and [exact hook hashes](https://github.com/stablyai/orca/blob/main/src/main/codex/trust/hooks/codex-hook-orca-approvals.ts#L110).
  A stable [endpoint lifecycle](https://github.com/stablyai/orca/blob/main/src/main/agent-hooks/server/server-lifecycle.ts#L53)
  helps reconnect old sessions. Its [Claude plugin](https://github.com/stablyai/orca/blob/main/src/main/claude/hooks/claude-hook-plugin.ts)
  and [shell injection](https://github.com/stablyai/orca/blob/main/src/shared/shell/launch/agents/claude-shell-function.ts)
  illustrate duplicate detection. Its [agy home](https://github.com/stablyai/orca/blob/main/src/main/antigravity/antigravity-agy-orca-home.ts#L75),
  [ACP launch](https://github.com/stablyai/orca/blob/main/src/main/antigravity/antigravity-acp-launch-spec.ts#L216)
  and [hook command](https://github.com/stablyai/orca/blob/main/src/main/antigravity/hook-command.ts)
  tie `GEMINI_HOME`, `--gemini-dir`, `--app-data-dir` and process ownership
  to an account. That approach incurs migration, symlink, login and recovery
  work for each runtime version.
* The [cmux Codex wrapper](https://github.com/manaflow-ai/cmux/blob/main/Resources/bin/cmux-codex-wrapper)
  and [hook documentation](https://github.com/manaflow-ai/cmux/blob/main/docs/agent-hooks.md#L175)
  show how process flags can coexist with user and trusted project layers.
  Same-layer keys may collide. The [Claude wrapper](https://github.com/manaflow-ai/cmux/blob/main/Resources/bin/cmux-claude-wrapper#L1229)
  retains settings paths across resume. Its [Codex tests](https://github.com/manaflow-ai/cmux/blob/main/tests/test_codex_wrapper_hook_append.py#L370)
  demonstrate a real executable against a fake provider.

## Hosted launch and restore

`senate-machine/src/host/scoped.rs` selects Senate commands, event policy,
timeouts and MCP approval. The host library owns file creation, native flags
and declaration hashing. It has no Senate dependencies. Default setup
leaves agent configuration alone. The explicit `setup install` path remains
available for [bare terminals](setup.md#optional-global-integration).
If Claude user JSON or Codex user TOML cannot be parsed, Senate logs the
file path and supplies the full process configuration where supported.
The runtime can still reject its own malformed file. Senate leaves it intact.

### Claude Code

Claude launch and restore require a hyphenated UUID and an absolute path
to the private session directory. Invalid selections fail before the
library writes any settings.

Each new or resumed host owns a fresh `approval-hooks.json` and,
when needed, `claude-mcp.json`. The host's directory guard keeps them available
through detach and daemon restart and removes them when the host exits.
`--settings` enables `crossSessionInbound` for this process. Four observer
events report approvals and activity. SessionStart, UserPromptSubmit,
SessionEnd and Stop supply lifecycle events. Claude merges hook arrays,
so only an exact match for the current command suppresses a session hook.
A different Senate command triggers a warning about duplicate events if
the old binary still runs. Senate omits `--mcp-config` only when the
user's `mcpServers.senate` command and arguments match exactly. A conflicting
entry stops launch with refresh and removal instructions. Other MCP servers
remain available.

Machine no longer writes `projects.*.hasTrustDialogAccepted` or creates a
lock in the Claude profile. Claude can ask the user to trust a new workspace
on first use. Attach to review that prompt. The overlay leaves Claude's own
profile, credentials and history management to Claude.

### Dedicated Codex

Agentamer defaults to trusting only the working directory. For an admitted
Senate workspace, the dedicated server opts into enclosing Git root trust
with `trust_git_root(true)`. The hosted TUI passes the same workspace and
repository keys to `resume_with_trust`. Both overrides are process-local.

`Server::start_with_config` applies inline TOML `-c hooks=…` and
`-c mcp_servers=…` to the process that runs the tools. The remote TUI
cannot forward these settings to an existing shared server. Each event
has a single command at group and handler index zero. Codex uses
`/<session-flags>/config.toml` on Unix and
`C:\<session-flags>\config.toml` on Windows. Quoting the entire state key
inside the table keeps the dot in `config.toml` intact. The SHA-256 identity
covers sorted compact JSON with the event label, type, exact command,
timeout and normalized `async=false`. Only the generated declarations
receive hashes. No project command or blanket trust option enters the flags.
A user hook suppresses a session handler only if enabled and trusted at its
actual group and handler indices. Senate checks the normalized declaration
hash and the command against the current bridge or another executable Senate
installation registered for Codex MCP. A missing or stale hash leaves the
session handler in place.

After publication a separate connection checks `hooks/list` in the background
with a three-second timeout. Senate queries the thread first. Only when
thread coverage is unavailable does the dedicated single-session server
get a second query for the workspace, for compatibility with Codex 0.178.0.
The result keeps its workspace scope. A missing, disabled or untrusted
thread hook still produces a warning. Diagnostics include the scope and
omit raw server responses and command text.
An explicitly shared server cannot receive these flags, so the daemon checks
the global MCP registration and required trusted hooks before connecting.

SessionStart delivers orientation. UserPromptSubmit acknowledges liveness
and records Working even though queued messages travel through
`turn/start` or `turn/steer`. The RPC client skips unrelated notifications.
Stop can synchronously request another turn for an unanswered relay.
The dedicated host syncs branch context and sends `HostedSessionEnd` on exit,
including a crash or lost backend lease, so the overlay omits SessionEnd.
The opt-in global installation retains all four hooks for unmanaged sessions.

The optional real Codex test validates startup and checks `hooks/list` in
a private home. With Codex 0.178.0 the three session declarations were
trusted and the workspace Stop declaration remained untrusted.

A separate isolated app-server check used the same Stop command in a user
profile and, when needed, the process flags. Each case had one enabled,
trusted handler, no discovery warnings or errors and an unchanged user file.

| User declaration | User status from `hooks/list` | Enabled, trusted handler |
| --- | --- | --- |
| No saved hash | Untrusted | Session flags |
| Different hash | Modified | Session flags |
| Matching hash, disabled | Trusted, disabled | Session flags |
| Matching hash, enabled | Trusted | User configuration |

### Antigravity

The hosted native TUI receives `mcp(senate/*)` in its private settings
alongside the canonical workspace. The local agy binary applies session
settings via `CliSetting.Effective` and `CopySetting`, which assigns the
settings field. The host preserves the user's complete `permissions` object
and adds the grant once to `allow`. Other settings, including workspace
trust, stay out of that copy.

The native TUI keeps the original `HOME`, login, user configuration and
working directory. Senate checks the user profile for existing registrations
and supplies missing events and MCP via an absolute `--add-dir` under
`.senate/runtime/agy/<host-id>/.agents/`. Each command pins the Senate home.
A disabled or conflicting global server blocks launch. The workspace files
contain no credentials. The host removes those files on exit and dead-host
pruning handles interrupted cleanup. Overlapping hosts share a private
ownership record. The last host removes only a Senate-created runtime
directory and unchanged Senate-created ignore file. The directory stays
in place across a daemon restart. Bare terminals still use optional global
setup. ACP keeps its existing session configuration.

A new host submits one ASCII space. A user `SessionStart` hook can replace
`lastUserInput` with its own context. Senate identifies the startup turn
by the verified host, root conversation and persisted bootstrap phase.
The first `PreInvocation` terminates the startup turn before generation.
After `Stop` and workspace MCP tool discovery, the first real turn
receives orientation and queued messages, including any spawn request.

Restores use `--conversation=<id>` with the same scoped configuration.
They leave the transcript untouched while idle. On agy 1.5.30 a turn
can snapshot tools before discovery finishes. A hook continuation reuses
that snapshot. When the first input is an automatic wake, Senate ends it
before generation and delivers on a separate wake. When a person types
first, their prompt runs normally and Senate holds messages for the next
turn. For both cases the daemon waits for `Stop` and a host-specific
`tools/list` result. If either is missing after 30 seconds, it logs a
warning and releases delivery. On restore this timeout starts at the
first input. The terminal sandbox may block CLI access to the daemon
socket. Senate leaves sandbox policy unchanged.

## Historical verification of the in-tree extraction

On macOS all builds used temporary HOME and SENATE_HOME directories,
with the three inherited `SENATE_HOSTED_*` markers removed, native session
and inbox variables cleared, and the toolchain and Cargo cache preserved.
The agent sandbox denied some process and socket operations. Fixture runs
used local process access with the same temporary homes.

* Formatting, a locked workspace build, all-target checks, strict workspace
  Clippy, host rustdoc with warnings denied, the version consistency check
  and local package verification passed. Cargo warned that the lockfile's
  serde, serde_core and serde_derive 1.0.229 are yanked. The lockfile only
  adds the new package and edges. The debug macOS linker also warned about
  the senated unwind table size.
* The isolated library run passed 76 unit tests and six integration tests.
  The original packaging script created a separate Cargo workspace beside
  the unpacked package, checked the locked consumer dependency tree and ran
  all six tests against that package. The helper is the consumer's own test
  executable. It exercises two simultaneous independent homes, cwd, argument
  and environment handling, a bound PID, resize, terminal I/O, normal stop,
  an exit code of 23, a nonexistent executable, dropping a provisional
  session, exclusive overlays and a workspace that cannot be encoded as UTF-8.
* At `3593c26f` the locked workspace run used four test threads and no
  fail-fast. It passed 3,567 tests, failed 17, ignored 12 and explicitly
  filtered one. Counts use
  each test executable's final result so nested fixture subprocesses do not
  count twice. Machine passed 1,063, Bridge 174, the app core 175, IPC 18,
  ACP 20, senated 125 and end-to-end 133. All failures were in the CLI suite.
  The signed native Codex executable test separately skips itself on macOS.
* Exercised fixtures include scratch terminals, PID reuse, viewer takeover,
  stale host and actor replacement, admission, reconnect, daemon restart,
  stop audits, Codex thread creation, restore, model and review updates,
  steer, injection and approval, Claude inbox and late hook handling,
  agy lock and conversation changes, naming timeout, subagent exclusion and
  idle wake, plus ACP prompting, approval, cancellation and resume. The Codex
  delivery test now observes both publication and clearing the local stuck
  marker within its original deadline. The daemon appends the note before
  clearing that marker in `daemon/delivery_check.rs`, so immediate inspection
  could race. No additional retry, longer timeout or production change was
  needed.
* The same 17 failures reproduced in an archive of the starting revision.
  Nine CLI setup/initialization cases, three `follow::free` cases and the
  updater encounter the host operator guard from this process tree.
  `remote_machines_loopback` fails to obtain a pairing comparison code after
  the same refusal in its child. The other three compare desktop notifications
  in a fixture that also receives pre-existing system remote administration
  history. Re-running all 30 `speak` cases under a private `/tmp` root with
  matching `TMPDIR` and `SENATE_CONFINE_TO` passed. No guard was disabled.
  The filtered `remote::tests::prepare_enable_creates_private_host_identity_in_custom_home`
  attempted macOS Keychain storage in the baseline despite the custom home
  and failed. It was excluded from subsequent runs to avoid a real key store.
* Rust checked Host and Machine with all targets for x86_64 Windows GNU and
  x86_64 Linux GNU using Zig for C dependencies, plus Host for aarch64 Linux
  GNU. The minimal Windows feature configuration also checked.
  Neither Windows ConPTY nor Linux containment was
  executed on its native OS. Native GUI, signing, installed service upgrades,
  production credentials and live model calls were outside these tests.

After review, strict all-target Clippy passed on the macOS workspace and on
the Windows GNU x86_64 target for Host, IPC and Machine. The Windows pass
includes the test modules and the Unix-only listing helper is now gated.
All 82 Host tests and the six packaged consumer tests passed again. Six
targeted Machine tests passed for listing updates and process binding.
The offline script removed both temporary homes and the consumer workspace on
success and on a forced missing-package error. The standalone repository
now owns the package checks. Senate CI exercises the consuming adapters.
