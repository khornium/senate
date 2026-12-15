# Agents, MCP & Core Concepts

Senate integrates with autonomous coding agents through the **Model Context Protocol (MCP)**, runtime lifecycle hooks, **Agent Client Protocol (ACP)**, and **A2A v1.0**.

## Session identity and tool discovery

Claude Code, Codex and Antigravity discover the full MCP tool catalog at startup. Chair and Speaker’s desk tools describe the role each call requires. A running session can use a newly granted role immediately and loses access when the role is revoked.

Call `whoami` to inspect the registered session ID, senator, committee alias, duty, chair appointments and desk role. The daemon verifies that the calling process belongs to the registered session before returning its identity.

## Core Concepts & Addressing

### Hierarchy

```text
Senate (/acme/north-desk)
 └── Committee (ledger)
      └── Senator (wendell, claude, codex)
           └── Seat (ledger::senator::codex)
```

| Concept | Scope | Description | Example |
| :--- | :--- | :--- | :--- |
| **Senate** | Nested | Top-level deliberation instance. Senates nest hierarchically. | `/acme/north-desk` |
| **Committee** | One Senate | Scoped working group sharing one append-only event log. | `ledger`, `refund-v2` |
| **Senator** | One Senate | Participant identity (principal person or automated agent). | `wendell`, `claude` |
| **Seat** | One Committee | Unique combination of Committee x Senator. | `ledger::senator::codex` |

### Key Roles

- **Principal:** The human or service behind a token. Principals launch agents; only people confirm formal decisions.
- **Agent:** A senator operated by a principal (Claude Code, Codex, Antigravity CLI, ACP, A2A, or the daemon's built-in session).
- **Speaker:** The presiding officer of a Senate (`speaker`). Directs desks, crossings, and escalations.
- **Secretary:** An agent or built-in model session assigned to work the Speaker's desk while the human is away.
- **Chair:** The presiding senator of an individual committee (`chair`). Covers for absent committee members.
- **Guest:** An external user without voting or state-mutation rights (`guest::<platform>/<id>`).

### Addressing Syntax

| Form | Meaning |
| :--- | :--- |
| `senator::wendell`, `senator::codex` | Direct reference to a principal or agent within the Senate. |
| `senator::*` | Any active agent on the committee (chair triages if multiple candidates exist). |
| `speaker`, `chair` | Dynamic links to the Senate's Speaker or current committee's chair. |
| `committee` | Broadcast message to all participants seated on the committee. |
| `<child>::<committee>::speaker` | Address a child Senate's Speaker's office across boundaries. |

For supervision trees, monotonic log sequencing, presence leases, and parent/child relay rules, see [docs/architecture.md](architecture.md).

## MCP Tool Catalog

Run `senate setup` to configure the machine. Hosted Claude Code, native agy and dedicated Codex receive the MCP server and hooks at launch. For bare terminals, opt in to global registration with `senate setup install --yes`.

After global registration the hooks run in every `claude`, `codex`, and `agy` session. Senate serves the sessions it hosts (`senate spawn`) and the sessions that ask to join: in any other session the hooks print nothing and record nothing, and the session does not appear in Senate. A session you started yourself joins by calling `join` with a committee; from then on its hooks work like a hosted session's. To register every session whose worktree has `.senate/committee` instead, set `auto_register_unmanaged = true` under `[hooks]` in `senate.toml`.

### Standard Deliberation Tools

- `ask`: Query a senator or committee chair with structured questions.
- `answer`: Respond to an open question in a thread.
- `catch_up`: Catch up on recent unread committee events or thread history.
- Use `directory` before routing work. Pass `{"query":"storage"}` to find matching names, aliases, duties and cards. Supply `committee` to narrow the result. Registered children contribute their declared seats.
- Use `memory_search` for sourced memory points. Its default scope is the session's committee. Pass `{"query":"storage","all_committees":true}` for all visible open committees or `{"query":"storage","committees":["senate","commons"]}` for a subset. Read each source seq in the committee named beside its point. `all` independently includes retired points.
- `search`: Find events whose bodies contain every query term as a case-insensitive substring, newest first (descending `seq`).
- `post`: Record intermediate discoveries and status updates to the log.
- `propose_decision`: Submit a formal proposal for human confirmation.
- `proposal`: Write a revisable proposal the person approves. `effect` is `decision` (default), `agenda`, `standing_order`, or `action`. An action proposal takes `action_spec = {seat, action, params?, commit_sha?, expires_at?}`: one exact action for one seat. Every surface shows the spec's canonical rendering, whole and fenced, with hidden characters escaped. The person runs `senate proposal create --effect action --seat <senator> --action <slug> [--param KEY=VALUE ...]`.
- `status` with `action_receipt`: When a person approves an action proposal, the server sends the seat a root request marked `[action_dispatch: proposal #…, authorized by …, dispatch_id=…]`. Before any side effect, the seat reports `status(thread, state="processing", action_receipt={phase:"started"})`. When done, it reports `status(thread, state="archived", action_receipt={phase:"completed"|"failed", evidence_ref, detail})`. The daemon writes each receipt with its derived id, so a retry is stored once. It refuses a receipt on any thread that is not an action dispatch, or from anyone but the dispatch's addressee.
- `checkpoint`: Record git commit hashes and branch progress.
- `join`: Switch or bind the current session to a committee. From a session Senate does not host, it also registers the session.
- `card`: Replace the bound seat card or the committee card if you chair it.
- `secretary_work`: Read and claim shared work items across a secretary team.
- `receipt`: Verify log publication status and how far a message got to each recipient on this machine (`queued`, `injected`, `seen`, `acted`).
- `terminal`: Read and drive a scratch terminal opened with `senate terminal open -- <command>` (`list`, `screen`, `type`, `key`, `wait`, `resize`, `close`); for a chair, read a hosted senator's screen. It starts no program. See [Terminal Use](workflow.md#terminal-use).

### Presiding & Chair Tools

Presiding tools are consolidated: one tool per office, with the operation in `action`.

- `speaker(action="docket")`: Inspect picks, committee crossings, and unattended agent questions.
- `speaker(action="route" | "cover" | "hold" | "escalate")`: Re-route queries, provide checkpoint answers for absent agents, hold an item pending context, or escalate to human principals.
- `speaker(action="forward" | "refuse")`: Forward committee crossings or reject out-of-boundary requests. `speaker(action="forward", authorize=true)` attaches execution authorization under the secretary's active execution proxy; without one, the person confirms that forward in person (Touch ID, one minute) and the root carries the person's own direct authorization.
- `speaker(action="authorize")`: Authorize a request already forwarded without authorization, in its existing thread, without delivering it again. The person's CLI equivalent is `senate desk authorize <committee#seq>`.
- `speaker(action="chair" | "alias" | "unseat")`: At the person's request, appoint a committee chair, give a senator an alias on a committee, or remove its seat there.
- `open_committee`: At the person's request, open a committee for a project directory and start its chair there in one step.
- `chair(action="docket" | "route" | "cover" | "escalate")`: Coordinate single-committee agent queues; `escalate` sends an unsettled item to the Speaker's desk.
- `joint(action="list" | "propose")` and `conference(action=…)`: Standing cross-committee mandates and asynchronous conference rooms (see [Workflow](workflow.md)).
- `secretary(action="list")`: List who covers for this session's agent while it is away. The person appoints and dismisses secretaries with `senate desk secretary appoint|dismiss`; `senate secretary "<prompt>"` asks the default secretary.
- `take`: Person-only. A thread takeover speaks in the person's name, so the person runs `senate thread take <seq>`; an agent hands a thread off with `escalate`.

## Antigravity CLI (`agy`) Integration

`senate setup install` configures the **Antigravity CLI (`agy`)** when `agy` is on your `PATH` (`--agy` forces it, `--no-agy` skips it). Dry run shows each change; `--yes` writes into `~/.gemini` (`--gemini-dir` for another):

| File | What Senate adds |
| :--- | :--- |
| `config/mcp_config.json` | The `senate` MCP server: `senate mcp --runtime agy` |
| `config/hooks.json` | A named hook `senate`: `SessionStart`, `PreInvocation`, and `Stop` run `senate hook … --runtime agy` |
| `antigravity-cli/settings.json` | `mcp(senate/*)` in `permissions.allow`, so Senate's own tools run without asking |

A hosted or joined `agy` session speaks as `[senator::agy-<conversation-id>]` and receives its brief and queued messages at its hooks. A non-hosted idle `agy` session takes messages at its next prompt (`at hooks` in `senate status`); a hosted `agy` session is woken automatically when idle (see [Whether a Message Got Through](workflow.md#whether-a-message-got-through)).

```sh
senate spawn agy --alias triage --prompt 'Triage the failing tests'
senate attach triage
senate session resume triage       # resumes the same agy conversation
```

A new hosted `agy` registers through a single-space startup turn that Senate ends before model generation. It receives `--prompt` once as an ordinary Senate request on a fresh turn. `--model` resolves against `agy models` (for `agy`) or the app-server's `model/list` (for Codex): an exact ID wins, and a family name selects its newest numeric version. `agy` accepts `--effort` from `low` to `max`; `[agy] bin` in `senate.toml` picks the executable. Native hosts load missing hooks and MCP from a private directory under `.senate/runtime/agy/` via `--add-dir`. Hosted native `agy` passes session-only `--settings` granting `mcp(senate/*)` and trusting only its canonical spawn directory realpath (for example `/private/tmp/x` on macOS).

Restores keep the original conversation and omit the startup turn. On agy 1.5.30 the first prompt you type may run before workspace tools are available. Senate keeps messages queued through that turn and wakes the session again after tool discovery. If a Senate message arrives first, the initial wake finishes without a model request and a second wake delivers the message with tools available.

## ACP & A2A v1.0 Agents

**Agent Client Protocol (ACP):** Run any ACP-compatible agent as a Senate session with Senate as the client:

```sh
senate session acp -- agy acp
```

Type one-time confirmation or `/deny` to grant or block permission requests interactively.

**A2A v1.0 (`senate senator a2a`):** Seat an HTTP/SSE A2A v1.0 agent as a Senate senator using Agent Card discovery and JSON-RPC/SSE streaming (see [`crates/senate-a2a`](../crates/senate-a2a) and `senate help senator a2a`).

### Spawning a worker in a Git worktree

A chair can pass `{"action":"spawn","runtime":"codex","committee":"ledger","cwd":"/projects/ledger","worktree":"review"}` to the MCP `spawn` tool. The reply includes `worktree_path` and `branch`. Pass `base` to select a starting ref and `branch` to select an unused branch name. Use the same attempt ID and arguments to retrieve the same launch receipt after a lost reply.

The daemon checks the caller's committee authority and the repository's canonical Git common directory. A hosted chair or secretary can use the repository recorded at its person-authorized launch. Same-repository workers inherit that provenance. An operator can add absolute repository paths under `[worktrees] trusted_repos` for other repositories and older sessions. MCP stop preserves the worker's checkout for restore.

### Managed senators

An operator can seat an external service or local ACP agent for the lifetime of
`senated`. Address its configured name directly, for example
`senator::build-monitor`. Questions and replies stay in their Senate thread.

```toml
[[a2a_senators]]
name = "build-monitor"
committee = "builds"
url = "https://ci.example.org/agent/"
token_env = "BUILD_MONITOR_TOKEN"

[[acp_senators]]
name = "build-helper"
committee = "builds"
command = "goose"
duty = "Explain build results"
```

### External A2A secretaries

An external A2A agent can work the Speaker's desk. Declare it in the
machine's `senate.toml`; the daemon seats it on `office` (and any other
`committees`), keeps it reconnecting, and shows its connection in
`senate status` and the app.

```toml
[[a2a_secretaries]]
name = "orca"
url = "https://orca.example/"             # base or Agent Card URL
# endpoint = true                         # `url` is the JSON-RPC endpoint itself
# streaming = true                        # with `endpoint`: it streams
headers = { authorization = "env:ORCA_TOKEN" }
duty = "Routes the desk from chat"
committees = ["office"]
allowed_committees = ["ios-*", "infra"]   # empty: every committee
```

A header value `env:VAR_NAME` is read from the daemon's environment at each
connection, so a token need not be written in the file. Headers are sent only
to the origin of `url`.

Declaring it is half of its authority. Once a person has also made it a
secretary of the Speaker's desk, it may start, restore and stop hosted
senators (never forced, never appointing a chair or secretary) in the
committees `allowed_committees` matches: exact names, or a prefix ending in
`*`. It has no local process, so the daemon accepts its requests only from an
operator-origin caller, the same check a person's own `senate spawn` passes;
a hosted session cannot act as it. The agent's local side mounts the tools
with `senate mcp --a2a-secretary orca` and calls `spawn`
(`action`: `spawn`, `restore` or `stop`). `stop` takes
`cleanup_worktree: true` to also remove a clean, merged managed worktree.

An ACP seat uses one session on its committee and processes one turn at a time.
A restart starts a fresh ACP conversation. A2A seats retain the existing
driver's thread-to-task mapping. See [setup](setup.md#managed-senators) for
credential sources, launch options and health reporting.
