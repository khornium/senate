# Local IPC caller authorization

A Unix peer UID identifies an account. A coding agent running under that
account can change its name, terminal, and process parent. Senate checks hosted lineage and operator origin, requires local user
authentication for Speaker-level CLI requests, and binds session claims to a
verified process. A signed, pinned desktop app can submit its own explicit
UI actions. Trusted files, protected Keychain
items, trusted UI control, debugger access, and administrator access are outside
this threat model.

## Routine commands

Keep the routine CLI flow for Ghostty, Terminal, iTerm, tmux, SSH, and the
terminal attach viewer for routine operations. The viewer sends input to the host. Commands executed
inside the terminal still have the host's lineage. The paired-machine transport
keeps its own authentication and operation allowlist.

- **macOS.** Start hosts in a verified launchd resource coalition and record the
  coalition before any runtime code can run. XNU retains the label across fork,
  exec, and reparenting. Keep boot-scoped labels after host exit and daemon
  restart. Bind a guarded request to a Mach message audit trailer and query the
  coalition using its process generation. Missing evidence fails closed. A
  shell-started daemon needs a dedicated launcher so the user's terminal does
  not share the host label. The coalition query uses version-sensitive SPI.
- **Linux and WSL.** A protected launcher places each host in a cgroup v2 scope
  before runtime execution. An administrator-owned subtree prevents migration.
  Read membership through a stable peer process handle. Where this facility is
  absent, hosting continues with advisory ancestry checks. Startup, status,
  and doctor surface that mode. `senate setup guard` explicitly installs the
  root-owned `/usr/local/libexec/senate-host-guard` helper and creates
  `/sys/fs/cgroup/senate-hosted`. The launcher enters the per-host scope and
  drops elevated credentials before executing the host. The daemon never
  installs it.
- **Windows.** Local IPC uses owner-only named pipes (`OwnerOnly` SID DACL),
  reporting the client PID via `GetNamedPipeClientProcessId`. Hosted sessions
  run inside per-host Win32 Job Objects (`CreateJobObjectW`,
  `SetInformationJobObject` with breakaway disabled and optional
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, `AssignProcessToJobObject`) tracked by
  `win_scope::Scope` so any pipe peer is tested via `IsProcessInJob` across
  child spawning and reparenting without Administrator privileges. Named-pipe
  peers outside hosted Job Objects are eligible as operator callers after
  `refuse_agent_caller` ancestry checks against native `claude`, `codex`, and
  `agy` runtimes, and Windows OpenSSH (`sshd` / `sshd-session`) ancestry sets
  `remote_operator`.

Lineage covers processes born in the hosted scope. An independent system
scheduler or a person-owned server can start a process in its own scope. On
macOS, operator receipts additionally require a known signed terminal,
verified system SSH process, or the pinned Senate app. This removes generic
launch jobs from the eligible set. An eligible terminal or multiplexer may
still act on input from another process. Native agents and shared app servers
are also advisory at this layer. The signed user-presence path is the control
for Speaker-level operations. User-writable transcript files
retain their filesystem access policy. Routine IPC reads and routine person
commands—including timelines, history, search, committee threads, session
lifecycle, aliases, seats, and local attach—use the terminal-origin proof
without an authentication prompt. From an SSH login the routine person
writes among them (writable attach, session lifecycle, aliases, seats,
cards, revocations, secretary removal) stay refused when
`user_presence_auth` is enabled; reads and the read-only viewer remain
available.

**Startup-only `[security] user_presence_auth`.** Headless/server deployments
(macOS, Linux, or Windows) can configure `[security] user_presence_auth` in
`senate.toml` (read only at daemon startup, never mutable via agent IPC;
`senate setup init --local --no-user-presence-auth` writes `false`). It
defaults to `true` on macOS and initially `false` on Linux and Windows. When
`user_presence_auth = false`: `app_confirmed_dispatch` still enforces
`refuse_agent_caller` (blocking hosted and native coding-agent process trees)
and dispatches Speaker-level commands without OS presence prompts; non-agent
operator CLI writes over SSH (`remote_operator`) are permitted;
`[desk].unsafe_ignore_execution_auth` defaults to `true` (still inspectable
and toggleable via `senate desk unsafe`); and `senated` startup logs,
`senate status`, and `senate setup doctor` emit explicit warnings.

| Policy target | Hosted lineage | Routine caller checks | Speaker-level requests | Hooks |
| --- | --- | --- | --- | --- |
| macOS GUI login (`user_presence_auth = true`) | Inherited across reparenting | Signed origin plus ancestry. Person-owned deputies remain possible. | LocalAuthentication or explicit action by the pinned app | Verified process binding and native role reauthorization |
| macOS SSH or headless (`user_presence_auth = true`) | Inherited across reparenting | Known system SSH remains eligible for reads | Refused without an interactive local path | Verified process binding and native role reauthorization |
| Headless / `[security] user_presence_auth = false` (macOS, Linux, Windows) | Platform scope (`mac_scope`, cgroup v2, or Windows Job Object) | Platform scope plus `refuse_agent_caller` ancestry (including SSH outside agent trees) | Permitted outside coding-agent trees without OS prompt (warned) | Verified process binding and native role reauthorization |
| Linux/WSL with protected scope (`user_presence_auth = true`) | Inherited inside cgroup | Scoped process handle plus advisory ancestry | Refused | Privileged claims require a verified process |
| Linux/WSL without protected scope (`user_presence_auth = true`) | Advisory | Advisory ancestry | Refused | Privileged claims require a verified process |
| Windows (`user_presence_auth = true`) | Inherited inside Win32 Job Object (`IsProcessInJob`) | Job Object containment plus `refuse_agent_caller` ancestry; SSH writes refused | Refused without OS presence path | Verified process binding and native role reauthorization |

The macOS bridge binds each operator proof to the exact request digest and
Mach sender's process generation for five seconds and consumes it once.
Managed launchd hosting persists its coalition before publishing the bridge.
Existing shared Codex backends remain advisory until restored to dedicated mode.

Terminal apps start shells under the root-owned `/usr/bin/login`, and SSH
under a root sshd. macOS withholds their process details from the user
(EPERM), so the user's verified chain ends below them, as it does at a
reparenting. The SSH check also looks at the process just above that chain.

When the daemon refuses a proof it answers with the stage (hosted agent, no
trusted origin with the responsible app's path, identifier and team,
unreadable process) and logs it at WARN. The CLI names the stage (no signing
team, service lookup, the daemon's code requirement, timeout, refusal) and
does not send a request that needs a proof without one.

Before installing a release, run from your own terminal, in a checkout of the
same revision:

```sh
scripts/deploy/stage-check.sh build/release [~/.senate/bin/senate]
```

It starts the signed daemon as a disposable launchd job with its own label
and home under /tmp, next to the live daemon, and never touches `~/.senate`.
It checks an operator request, a sensitive request that asks you to
authenticate, a staged hosted session's MCP tools, that chair spawning a
member through MCP, a 0.12.3-shaped session's hook and tools (with the
old client when given), the release's Senate.app watching the staged
daemon, and `senate watch` from your terminal. The app is pinned
in the staged home and runs as its own launchd job with
`SENATE_APP_HEADLESS=1` (no window, Dock icon, notification or scene
change; its menu bar icon shows for a moment): macOS then holds it
responsible for itself, as when it is opened from Finder, so only the app
pin admits it. It cleans up by label and recorded PIDs and ends
with `READY TO INSTALL` or `NOT READY: <step>`.

Build the launcher as a normal user with
`sh scripts/deploy/build-host-guard.sh target/host-guard`. An administrator explicitly
installs the trusted artifact with `sudo senate setup guard --helper <path>
--sha256 <trusted-digest>`. The kernel must provide cgroup v2 and stable
Unix peer PID handles. Restart the unprivileged daemon to pick up the
provisioning.

## Codex backend

The app-server executes tools, so on enforced platforms every hosted Codex
needs its own protected backend whose lifetime follows the host. Preserve native
`codex.listen`. Report existing shared hosts as advisory in doctor, status and
session list until restore. The explicit `[codex] hosted_app_server = "shared"`
opt-out also stays advisory. Notify when hosted mode bypasses `codex.listen`.
Verify approvals, turn start and steer, timelines, and Observe on the dedicated
connection. Its connection ownership can support future context-switch handling.

This Mac's three isolated, initialized app-servers used a median of 54.3 MiB
idle RSS each. An independent server resumed the same seeded test thread and
canonical project directory using the same private `CODEX_HOME`. An isolated supervisor and backend used 68.7 MiB combined idle RSS. The
backend survived closure of its publication pipe and removed both sockets
on host-lease closure. Hosted restore checks that the new backend can load
the existing thread before publishing it.

## Speaker-level requests

A command from the person's own terminal (a shell under Terminal, Ghostty or
iTerm2 outside any Senate-hosted coalition) needs no authentication prompt and
no in-app confirmation unless it is Speaker-level.

Speaker-level operations keep the local authentication prompt: acting with the
authority of the Speaker's office or changing who holds authority—deciding,
forwarding, refusing or authorizing desk items (`DeskDecide`, `Forward`,
`Refuse`, `Authorize`,
`Desk { set }`), adding a secretary or appointing/dismissing a secretary
session (`Secretaries { Add }`, `SetSecretarySession`, `EnsureSecretary`),
appointing a chair (`SetChair`, `Spawn` with `--chair` or `--secretary`),
`DeskOpenCommittee`, `SpeakerAlias`, `SpeakerUnseat`, `ArchiveCommittee`,
issuing or rotating desk-worker credentials (`DeskWorker` `Issue`/`Rotate`),
creating Observe grants or publishing reviewed lines (`ObserveAdmin`
`Create`/`Publish`), preparing or pairing remote-machine access
(`RemoteControl` `PrepareEnable`/`Pair`/`PrepareEnroll`), reauthorizing a
privileged native seat (`AuthorizeNativeAuthority`), answering an agent's
permission prompt without attaching (`Approve`, `ApproveSession`), and
confirming code-pin or trust-record changes.

Everything else from the person's own terminal uses the terminal-origin proof
alone, with no authentication prompt: `Attach` and `OpenViewer` (both read-only
and writable), `Stop`, `Restore`, `Replace`, `Pause`, `Resume`, `RestartHost`,
`PruneHosts`, `SessionForget`, `RebindHost`, `SetAlias`, `RemoveAlias`,
`SetCommitteeSeat`, `SetCard`, revoking credentials or Observe exposure
(`DeskWorker` `Revoke`, `ObserveAdmin` `Revoke`/`Withdraw`,
`Secretaries` `Remove`), ordinary `Spawn`, and routine person writes (`Say`,
`Answer`, `Duty`, `Task`, `Ask`, `Post`, `Send`, `ChatSend`, `Take`,
`MemoryEdit`). A Senate-hosted agent session can never run a Speaker-level
command or any person-only command from its shell: both the macOS coalition
proof (`hosted_agent`) and the daemon's process-tree check
(`refuse_agent_caller`) refuse it and direct the agent to use its Senate MCP
tools or ask the person.

A verified session selector grants the authority of that session. An explicit
person byline, memory correction or deletion, and thread takeover require
operator proof even when a session is named. The daemon checks the final author
before posting. A role holder's act within its role is not the person's: a
chair spawning, restoring or stopping its committee's members, and the
Speaker's office's desk tools (forward, refuse, alias, unseat, naming a chair,
opening a committee) run on the verified session's proof and the handlers' role
and scope checks. Appointing a desk secretary still requires presence.

**Agent-initiated execution authorization.** One desk act is the exception
that asks the person from a session: a desk secretary's
`speaker(action="forward", authorize=true)` or `speaker(action="authorize")` when it holds no
active execution proxy. The daemon checks the request before asking (the item
is still on the desk, a request, for one resolved seat of this Senate; or a
forwarded request with no authorization yet; and the person here owns the
desk), then queues one confirmation naming the secretary, the item, its
destination and a one-line summary. The session's verified process is the
requester (refused behind SSH, or once it is gone), and the person still
authenticates with Touch ID or the device password every time (reuse window
zero). A declined, expired (60 s), canceled or disconnected prompt posts
nothing and is withdrawn. After approval the daemon checks the same item, by
id and text, still goes to the same seat, and posts it as the person's own
`Direct` authorization, naming the secretary in `meta.initiated_by`; no proxy
is granted. An already-forwarded request is authorized by one follow-up note
in its existing thread (`execution_auth` with `target_event_id`, one derived
id), which the server accepts only for an unauthorized forwarded root; the
assignee is told and the request is not delivered again. The person's own
form from the terminal is `senate desk authorize <committee#seq>`, always
confirmed in person.

**Accepted residual.** An agent the person starts by hand in their own terminal
(not Senate-hosted) is indistinguishable from the person for prompt-free
commands, including a writable attach to another session; the authentication
prompt remains the only barrier for Speaker-level operations.

`senate cleanup` asks once for a whole run: the request carries the plan the
person was shown, the proof is bound to that request, and the daemon does
only what a fresh plan still holds. Reading the plan is person-only too,
without a prompt.

New terminal hosts admit daemon control commands by process instance and
check one-use viewer tickets with a five-second lifetime. The ticket binds
the viewer's process generation and the read or write mode. The daemon
issues both read-only and local writable tickets after verifying the operator's
terminal-origin proof. An authorized interactive viewer can still type directly
into a terminal prompt.
Writable attach from a paired device requires fresh local authentication
on the hosting Mac. The host binds it to the requested hosted terminal and
names the paired device. A watch still uses the device's read-only scope.

An upgrade does not strand running sessions. At startup the daemon records
each live session with no process binding (one started before bindings
existed) as legacy, tied to its host or runtime process. It is served as
0.12.3 served ordinary requests, including clients that attach no ticket, until it restarts. Role-bearing requests require a verified process binding or a socket peer within the exact native process instance captured at upgrade. Status and doctor report the number of legacy sessions. A rollback opens the same state database:
the new tables are additions 0.12.3 ignores.

Existing pre-ticket hosts keep their old sockets until they restart. The
installer, session list, app, status and doctor identify that condition.
Versions that never recorded their version are displayed as unrecorded.
Attach can still open a legacy terminal to save work and prints a warning
before connecting. The warning uses user-writable protocol markers. Their
presence alone cannot establish that a legacy host enforces the new
socket protocol.

Signed macOS requires the installed daemon pin for a replacement serving
the same home's bridge socket. Unsigned and unprovisioned Linux or WSL
also check the UID, active bridge peer and daemon executable path. This
is advisory. Provisioned Linux additionally verifies both connections
with pidfds and rejects a daemon in a hosted cgroup. Doctor probes a host
with an unverified daemon binding and reports any that still do not
recognize the current process.

Review the migration with
`senate session restart --all-outdated --dry-run`, then run
`senate session restart --all-outdated` or name one session at a time.
Restart requests a checkpoint, stops the terminal, and resumes the
recorded seat. It refuses recent interactive use or an active turn known
to the daemon unless forced. When Codex turn state cannot be verified it
also refuses without force. Pause timeout can leave no new checkpoint.
Save drafts and finish active work first.

Restart replaces the TUI and PTY. For Claude, Codex and agy it loses unsent
input, on-screen state and pending dialogs, and an in-flight turn does
not continue automatically. Saved runtime conversations remain the
restore target. Claude without a saved transcript starts empty under its
original ID. Dedicated Codex returns an error if it cannot load the
recorded thread. It never opens a substitute thread.

These viewer checks cover the terminal host's control, input and screen
sockets. For dedicated Codex sessions, the supervisor owns the Unix RPC
socket and checks the daemon and TUI process instances. The app-server
listens on authenticated loopback WebSocket. Its bearer stays in the
supervisor, and the app-server receives only the bearer digest. Dedicated
mode requires a Codex build with authenticated WebSocket support.

The CLI waits while the pinned app goes straight to macOS LocalAuthentication
with the requested action and requester derived from kernel process data (with
no separate in-app confirmation modal before it). LocalAuthentication uses a
fresh context with the system's device-owner policy, which can use Touch ID,
Apple Watch, or the login password. When the app is unavailable, the daemon
launches its own pinned executable in a dedicated helper mode and sends the
details over a private pipe. The helper verifies device-owner presence and
reports success only to its parent. The queue binds consent to one immutable
request and the same live IPC connection. Disconnect, timeout, cancellation
and authentication failure abort the request. App buttons that initiate a
Speaker-level action use the app's pinned identity and require no additional
authentication prompt. Client confirmation flags carry no authority.

The system mediates biometric and password authentication. An ordinary
Accessibility click carries no biometric evidence and transfers no OS consent
result to Senate. A tool with UI automation rights can still drive ordinary
app buttons. A terminal emulator with Accessibility or Automation rights
can also carry those grants to tools run through it. Check the terminal
emulators and automation grants in System Settings under Privacy & Security.
Doctor checks only whether macOS trusts the invoking process for Accessibility.
It can also warn about indexed team-signed copies with a different code hash.
Compare the requester's PID and TTY in the authentication sheet to the
terminal you used. The app cannot independently identify the foreground tab.
Control of the trusted app, usable login credentials, and a person accepting
a misleading request are outside this guarantee.

Install or upgrade from the operator's terminal with
`senate setup service install --yes --app /path/to/Senate.app`. The installer
records the app and daemon code-directory hashes under the trusted Senate
home. The daemon binary doubles as the signed helper. Every app reply checks
its audit token against the recorded app hash and the requirement
`anchor apple generic and (identifier "ai.elata.senate.macos" or identifier "dev.senate.app") and certificate leaf[subject.OU] = "TEAM_ID"`.
The helper uses `dev.senate.daemon` and the same Apple-issued team requirement.
The installation pin controls which binary can act when development and
release builds share a signing key. Apple Development and Developer ID both
work with the configured team. Developer ID and notarization are a future
release option. This branch does not establish usability of any particular
private signing key by a hosted agent. Doctor reports a missing, changed, or
inactive app pin. Unsigned development appliances have no trusted presence
path.

## The machine server's credentials

The machine's person and native Senate seats use verified local bridge IPC.
Their machine-server requests go through the private in-process router.
The public loopback router has no person bearer for the production machine.
Upgrade revokes the old `senates/top/token` credential and removes the file.
An old copy gets 401 directing its client to the local Senate CLI or app.
Doctor warns if the file is still present. Standalone servers and separately
configured parent connections keep their configured credentials. The
uplink token in `senate.toml` is the machine person's full bearer at the
parent. A same-user reader can exercise that person's parent authority.
The scoped worker API covers desk intake. Uplink registration, forwarding
and replies would need a separate child-specific credential before that
full bearer could be retired.

No machine Senate seat has a general-purpose server bearer saved on disk.
External desk intake uses [separate scoped worker credentials](worker-credentials.md).

An agent that can drive a user's running tmux or screen pane can act with
the operator proof available in that pane. It can speak through routine
person IPC and share writable viewer authorization already cached for the
pane. A detached pane can remain alive. Attachment and foreground process
group facts do not reliably identify the user's focused pane across
multiplexers, nor distinguish synthetic input in the same pane. Restrict
access to terminal automation and check which terminal tools have it.

Committee logs, including thread, memory, search and brief data on disk,
are protected by the filesystem like transcripts. IPC verification restricts
the daemon endpoints and does not provide a separate filesystem boundary.

## Claude inbox delivery

Any process running as the same user that obtains a Claude inbox credential
can submit arbitrary user-role text to that Claude session, including
sessions used as chairs or as the secretary. To the receiving agent that
text has the same authority as a person-typed prompt. It can impersonate
any sender in the prompt body. Claude exposes the credential in its
process environment. Senate keeps the delivery copy in its mode-0600
`state.db`, and omits the secret from debug output. File mode 0600
restricts other users and still allows the same user to read the file.

The person chose to keep immediate inbox delivery. The stronger design
would refuse Claude cross-session inbound messages, wake idle hosted
sessions through their protected PTY, and deliver content only through
verified hooks or MCP. An idle native session would wait for its next
hook or explicit catch-up. Doctor reports this residual while a hosted
Claude session is running.

## Writable trust records

The app pin and approval preference live in the Senate home. The installer
also records the accepted values in the daemon's SQLite state. A mismatch is
reported at startup, in status, in doctor, and in the app. The next sensitive
request asks for device-owner authentication before accepting a matching
team-signed app change. If the pin file has disappeared, confirmation can
restore the last accepted values. The current daemon must match the pin
before accepting a change. The Settings option to require Touch ID for
approvals is off by default. Turning it off through the app requires fresh
device-owner authentication.

A same-user process able to rewrite both records can make them agree.
This check detects divergence, including a preference reset in just one
record. It provides no independent protection against coordinated changes to
both records. A root-owned record would provide a stronger boundary. Senate
keeps both records in the user home to allow automatic installs and updates.

XNU's Unix peer token resolves the socket's last PID when queried. Per-message
Mach attestation checks the process generation and app identity.

A process with write access to the Senate home can impersonate any seat,
rewrite native ownership, forge a person's decisions in the log, and
change the Speaker's desk. It can also forge app-consented Observe grants
by rewriting the grants and installation key together. The log has no
event hash chain. SQLite can detect structural damage, while a valid row
rewrite can remain undetected. A chain stored beside the log could be
recomputed by the same writer. Detecting that class of tampering would
require an independently protected key or external checkpoints.

## Privileged session operations

Routing, covering and holding work remain delegated to verified sessions
that hold the applicable desk, chair or secretary role. The daemon
checks that role at dispatch and checks the source item and destination
where the operation uses them. Scope enforcement belongs in these
handlers, including which committees and another seat's threads a role
can act on. Operator authorization guards changing the roles themselves
and starting, stopping or restoring hosted seats. Prompts can explain
those responsibilities but confer no authority.

A checkpoint handoff executes Git in the requesting MCP process, under
the session's scope and with Git hooks disabled. The bridge records the
checkpoint and checks the commit against the tracked branch. A direct
checkpoint request never launches a Git push in the daemon.

## Session claims

Bind hook and role actions to the runtime's verified process identity, including
its generation. Reserve person names and reject another live session's seat.
Treat self-chosen names as ordinary aliases. Chair, secretary, and Speaker
authority requires a daemon-controlled launch or a person-approved binding. A
native privileged seat moving to a different process requires reauthorization.
Resolve a selector once and carry that proof through dispatch. Native Git
metadata still comes from the hook report. It provides context and carries no
role authority. Observe requires runtime-owned transcript paths and matching
native record IDs.

Native role commands use a session proof distinct from operator proof. A
different process cannot refresh a live binding. A privileged native
seat moving to a new verified process waits for operator authorization.
Run `senate session authorize <native-session-id>` from a person terminal.
It shows the executable, signing team, working directory, hosted status and
start time. Type `yes` to request system authentication for that candidate.
The daemon matches the runtime against its configured executable path, consumes
the proposal once, and rechecks the process before committing it.

## Ablation

- Without a protected lifetime label, reparenting removes the ancestry signal.
  Writable migration controls or clearing labels on host exit defeat it again.
- Remove the signed-origin check and separate launch jobs can qualify for
  routine receipts. Remove OS authentication and any eligible terminal acting
  for another process can request sensitive powers. Remove the code pin and an
  alternative binary signed with the same key can respond to the queue. Remove
  exact one-time binding and an approval can authorize a different action.
- Without process-generation ownership, session IDs and aliases become usable
  as credentials. Path and record checks protect independent transcript inputs.

Platform references include [XNU coalitions](https://github.com/apple-oss-distributions/xnu/blob/main/doc/observability/coalitions.md),
[XNU Unix socket credentials](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/uipc_usrreq.c),
[Apple XPC per-message requirements](https://developer.apple.com/documentation/xpc/xpc_connection_set_peer_lightweight_code_requirement(_:_:)),
and [Linux cgroup v2](https://docs.kernel.org/admin-guide/cgroup-v2.html).


Explicit checkpoints publish the notes supplied in the request. Automatic
checkpoints still read the note files. Both use a worktree located from the
verified session process. Worktree paths and note files are opened without
following symlinks. Checkpoint writes replace singly linked regular files by renaming a
temporary file in the opened note directory. If the branch changed and its
note files still belong to the old branch, the checkpoint waits for the
worktree's normal sync. Run `senate where` in the worktree to sync manually.

## Known open items

Review references below are to `docs/observe-review-6.md` at `96bea1c1`.

- M2 — Legacy Hook pins can claim an offline senator's name.
- M3 — A routed desk-worker thread can relay internal replies as final answers.
- M4 — MCP checkpoint pushes can run programs selected by repository Git configuration.
- L1 — Desk routing can use destinations outside the grant and can act on revoked roots.
- L2 — The first agent can become chair without a separate presence check.
- L3 — Host-switch bylines and Claude approval signals have remaining gaps. Checkpoint metadata still runs read-only Git commands.
- L4 — Paired attach has remaining device binding, publication recheck and prompt-rate gaps.
