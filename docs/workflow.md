# Workflow & CLI Guide

This guide covers everyday Senate usage: speaking with agents, workspace bindings, hosted sessions, scratch terminals, the default secretary, archiving, cleanup, delivery tracking, launch profiles, stats, simulated chat, and troubleshooting.

## Speaking with Agents and Inspecting Threads

Speak directly to your agents, ask questions, leave notes, and monitor deliberative threads without manual polling or token friction:

```sh
# Ask whichever agent is active on the current committee (waits for answer)
senate ask '*' "Which header carries the idempotency key?" --wait

# Ask a specific agent directly (returns immediately)
senate ask claude "Where is the retry limit set?"

# Leave a persistent note (no reply expected)
senate ask --note codex "The retry limit is set to 3 for now."

# Reply to an ongoing thread
senate reply 12 "No: I meant the webhook retry backoff."

# View the full transcript of a thread
senate thread 12

# Check unhandled threads waiting on humans or agents
senate inbox
senate inbox --all
```

Assign work with `senate ask --work codex "Review this change" --wait`. Use `senate thread show 12` to read a thread, `senate thread take 12` to take it over, and `senate inbox close 12` to archive it.

Each command works on the committee this directory is bound to, or the one named with `--committee`. Outside a bound worktree, `ask`, `ask --note`, and `ask --work` to an alias that exists on exactly one committee go to that committee, and say so on stderr (`on committee refund (where rev is an alias)`); the commands they suggest then carry `--committee`. Otherwise the error lists the committees to choose from.

On a terminal, `senate thread` and `senate inbox --follow` lay message bodies out as Markdown, wrapped to the window (in colour unless `NO_COLOR` is set or `TERM=dumb`), and print times in the local zone, naming it once (`local times (UTC+01:00)`). Piped, they print the text exactly as written, with every time in UTC.

## Zero-Pollution Workspace Management

Senate keeps your repositories clean:

| Path | Purpose |
| :--- | :--- |
| `~/.senate` (`$SENATE_HOME`) | Stores `senate.toml`, `state.db`, hosted logs (`senates/`), and saved branch caches (`branches/`). |
| `<worktree>/.senate/` | Untracked directory holding `committee`, optional `agent`, and agent notes (`PROGRESS.md`, `DECISIONS.md`, `OPEN.md`). |

```sh
# Bind this worktree to a committee (writes .senate/committee)
senate join refund-v2

# Automatic committee derivation based on origin repository and branch
senate join

# Offer sessions started here the alias reviewer (and give it to this one)
senate join --alias reviewer

# Inspect current binding, agent role, and branch context
senate committee where

# List all saved branch states across your machine
senate committee where --all

# Clean up stale session logs and deleted branch caches
senate setup clean --yes
```

- **Branch swapping without git hooks:** Senate saves branch notes into `~/.senate/branches/<repo>/<branch>/`. When you run `git switch`, Senate automatically swaps `.senate/` to match the target branch at the next command or hook execution. Nothing is ever added to `.git` or committed to your repo.
- **Branch prefix default:** Branches Senate reads and writes are named `<branch_prefix>/<committee>/<person>` (and `<branch_prefix>/<committee>/speaker-<n>` for work runs). The default `branch_prefix` is `senate` (previously `feature`). If your branches follow `feature/<committee>/<person>`, set `branch_prefix = "feature"` in `senate.toml` and under `[speaker.work]` in `senated.toml`.

## Session Aliases & TUI Approvals

Use a short role alias for each coding session. Hosted sessions without an explicit alias get a name such as `claude1` or `codex2`. Older sessions without an alias display the runtime and the first eight hex digits of their ID. When an alias names different senators, Senate displays it as `committee::alias`. Use `-v` to display complete IDs, which commands also accept.

```sh
# Inside a coding session (or via MCP join): name this session reviewer
senate senator alias reviewer

# Name or rename a session from another terminal
senate senator alias docs --session <session-id>
senate senator alias docs --session <session-id> --committee refund-v2

# List active senators by committee (add --all for inactive senators)
senate senator list

# Remove one; nous::main names the alias on one committee
senate senator unalias nous::main

# Say what a session does on its committee
senate senator duty "reviews the server crate"

# Attach to an unattended session's interactive approval prompt
# (an alias on several committees lists them; name one as committee::alias):
senate attach reviewer
```

## Hosted Sessions

To free an idle terminal and keep the seat available for new work, see
[Hosted session hibernation](hibernation.md).

Senate can run coding agents in terminals it owns, so they keep working when no one has them open:

```sh
senate committee                                 # chairs, active members and pending threads
senate status --all                               # include inactive entries
senate spawn claude --alias reviewer              # seat a member on this committee
senate spawn codex --chair --alias lead --attach  # appoint the chair and open its terminal
senate spawn claude --dir ../ledger               # on the committee bound in ../ledger
senate spawn claude --secretary --alias desk      # add a Speaker's desk secretary
senate attach reviewer                            # restore or resume as needed (Ctrl-] detaches)
senate session find reviewer                      # which panel holds it? its terminal rings and flashes
senate attach ledger::chair                       # open the current chair's hosted session
senate session list                               # active hosted sessions, activity and waiting counts
senate session list --all                         # include stopped and paused sessions
senate session history --committee project        # past sessions
senate session history --search "build error"     # search local conversations
senate session show <session-id>                  # read one past conversation
senate watch                                      # live terminals grouped by committee
senate watch --all                                # also show stopped sessions
senate watch --committee ibot                     # focus on ibot and keep the secretary pinned
senate session approve reviewer                   # answer its permission prompt (--always, --deny)
senate session approve --once                     # the one prompt waiting, whoever's it is
senate session stop reviewer                      # checkpoint, then end its terminal...
senate session resume reviewer                    # ...and bring it back where it was (add --attach to enter)
senate session stop reviewer --force              # stop at once, without waiting for a checkpoint
senate session stop --all                         # stop every running session...
senate session resume --all                       # ...and resume each one a graceful stop left
senate session replace reviewer                   # a fresh session takes the seat
senate senator chair main --committee ibot        # make an existing senator the chair
```

Run `senate watch` to see running, attached and paused sessions. The secretary stays pinned when stopped. The current worktree’s committee is selected on entry. Select a committee for its terminal grid or a session to zoom. Use `j`/`k` or the arrows to move, `h`/`l` to collapse or expand a group, `gg`/`G` for the first or last item, and `Tab` to switch panes. The sidebar folds on narrow terminals. `b` toggles it, `g` switches between grid and zoom, `s` selects the secretary, and `A` toggles stopped sessions.

Press `/` or `Ctrl-P` to search committees and sessions, including stopped sessions. `Enter` or `o` attaches to the selection, resuming or restoring it if needed. Detach with `Ctrl-]` to return. Watch input stays in the viewer until you attach. On a session, `r` resumes, `x` then `y` stops (checkpoint first), and `a` opens a pending approval with choices for once, for this session, or deny. `?` shows the keys and `q` quits.

Use `--machine NAME` for a paired machine. Its grants determine which metadata and actions are available. Basic watch pairings support viewing and use a separate grant for attaching. Lifecycle actions require app control. Speaker approvals require verified user presence on a supported device.

Session commands accept `<committee>::chair` for that committee's current chair, and `chair` for the committee shown by `senate committee where` in this directory. `secretary` selects a hosted agent working at the Speaker's desk (also `<committee>::secretary`, or qualified with the Senate path). `speaker` selects the Speaker when an agent holds the office. `senate attach` finds the machine a role holder (or any named senator) runs on and connects there; `--machine <machine>` names one yourself, and `--local` keeps to this machine. On the local machine, interactive attach can reopen a stopped role holder's session.

`senate spawn` seats the session on `--committee` when given, else on the committee bound in `--dir`, else on this directory's; when `--dir` binds none, it says on stderr which committee it used.

To start in an isolated checkout, run `senate spawn codex --dir /projects/ledger --worktree review`. Senate creates branch `feat/review` from the source checkout’s current HEAD, under `$SENATE_HOME/worktrees/ledger/review` (normally `~/.senate/worktrees/ledger/review`). Use `--base main` to select the integration branch and `--branch <unused-name>` to name the new branch. Each checkout has its own committee binding. Existing destinations and branch names are preserved.

Configure the daemon in `senate.toml` to choose a different absolute root or allow agents to work on additional repositories.

```toml
[worktrees]
root = "/projects/senate-worktrees"
trusted_repos = ["/projects/ledger"]
```

A person can launch in any local Git checkout. Agent launches require a trusted repository. Managed checkout refuses repositories with external Git filters or config includes. Worktree names start with an ASCII letter or digit and may contain letters, digits, dots, hyphens and underscores. Two consecutive dots are reserved.

`senate session stop review` preserves the worktree. Add `--cleanup-worktree` to remove a clean checkout whose tip is reachable from its recorded base. A detached base uses its original commit. Add `--force` to discard edits and unmerged commits. `senate session cleanup --dry-run` lists each eligible ended session’s worktree and any reason for preserving it. Apply with `--yes`. Add `--force` to include dirty and unmerged worktrees. Removing a managed worktree also removes its branch and ends the ability to restore that checkout.

A senator is active while present online or while its hosted terminal is running. `senate committee` shows every committee, even without active members. The pending column counts the open threads in your inbox for that committee. Only the Speaker's office can appoint a chair or desk secretary through `senate spawn`.

While a terminal is attached, its title is the session's name (the agent's own title changes are kept from it), and it is restored when you detach. A second `senate attach` of the same session is refused, naming the terminal that holds it (its device and when someone last typed there) and offering `--read-only`; that terminal rings and flashes `"Senate: this terminal"` in its title for a few seconds, as `senate session find` makes it do. Only the viewer's own title and bell are touched, never the agent's screen or input.

A hosted session has two lifecycle verbs: `stop` and `resume`. `senate session stop` is graceful: it sends each session a Senate note asking it to finish its current step and leave a short checkpoint, and waits up to 30 s for it (`--timeout` changes that), or until the session has been quiet for 10 s after writing it. Whether or not the agent wrote one, the daemon also records its own zero-token snapshot as it stops (branch, commit, the last commit's subject, and `.senate/PROGRESS.md`, `DECISIONS.md` and `OPEN.md` when they exist; they are optional). Then it stops the terminal and records the session as stopped to be resumed (`paused` in listings). A session someone typed into in the last 5 minutes is skipped. `--force` (`-f`) stops at once, without the checkpoint wait and even when typed into lately; it still takes the snapshot. `--dry-run` lists what would be stopped. Set `auto_checkpoint = false` in `senate.toml` to never ask the agent (it costs the agent a turn); only the zero-token snapshot is recorded then.

`senate session resume <name>` reopens a stopped session in the same conversation, however it stopped, and points it at its last checkpoint; `--attach` (`-a`) enters it. `resume --all` and `resume --committee` bring back only the sessions a graceful stop left, never every session that ever ended. The former verbs `session pause` and `session restore` still work for scripts. In `senate.toml`, `pause_on_shutdown = true` gracefully stops every session when the service stops (90 s at most; off by default, since it costs each session a turn). When the service starts, it resumes each session recorded as stopped to be resumed, from Senate's own launch record (`resume_on_start`, on by default; `false` opts out). It tries each such stop once: a session that does not come back is not tried again on the next start, and waits for `senate session resume`. The relaunch leaves out permission-skipping flags such as `--dangerously-skip-permissions`, `--yolo` or an ACP `allow_all` permission mode unless `resume_keep_permission_skips = true`. `senate status` shows, under "Auto-resume on start", why each session did or did not come back (`resumed`, `already_attempted`, `disabled`, `dir_missing`, `already_running`, `failed:<summary>`) and any flag it left out.

`senate session replace` starts a new session of the same runtime in the same directory and committee. Once connected, it hands over the old seat's alias, duty, place among the desk workers, the chair (if the old seat held it), and its open questions and requests, then stops and unseats the old session. It reports each step; if one fails, running the command again resumes from that step.

`senate session approve` answers the permission prompt waiting in a hosted terminal without attaching: allow once (default), `--always` (stop asking for the same thing this session), or `--deny`. Without a name it answers the one session with a prompt waiting, only when the answer is given (`--once`, `--always`, or `--deny`). Codex is answered through its app-server; for Claude Code the host checks that its screen shows the permission dialog and types the chosen option. A choice Senate only saw on the screen is not answered this way: attach to it. Each answer is noted in the committee log. The daemon refuses the request from inside a coding session's process tree, so an agent cannot approve its own prompts or another's.

## Terminal Use

An agent that has to drive something interactive (a REPL, debugger, installer, or TUI under test) opens a *scratch terminal* and works it through its `terminal` tool, or through the same CLI commands:

```sh
id=$(senate terminal open -- python3 -i)   # run a program; prints the terminal's id
senate terminal wait $id --text '>>>'      # until the screen shows it (no polling)
senate terminal type $id 'print(6 * 7)'    # typed as written; a line end is Enter
senate terminal key $id enter              # named keys: down down enter, ctrl-c, esc, f5
senate terminal screen $id                 # the screen as text, with size and cursor
senate terminal wait $id --still 500       # until nothing was written for 500 ms
senate terminal resize $id 40 120
senate terminal close $id
senate terminal list                       # yours; every one, from your own terminal
senate terminal attach $id                 # a person takes it over (Ctrl-] detaches)
senate terminal attach $id --read-only     # ...or only looks
senate terminal screen --of reviewer       # a hosted session's screen (its chair, or you)
```

`open` takes `--rows`, `--cols`, and `--cwd` before the `--`. `type`, `key`, and `resize` print the screen once it settles; `wait` without `--text` or `--still` waits until the screen changes, returns at once when the program exits, and fails when `--timeout` (30 s default, 300 s max) runs out. A program that exits keeps its last screen until closed. `--json` prints JSON, and `--session <id>` names the coding session where the shell's environment does not.

**Opening is a shell command, and only a shell command.** The MCP `terminal` tool has every action except `open`, and Senate's daemon starts no program for anyone. The process that runs `senate terminal open` starts the terminal's host itself, so the program inherits that shell command's environment, working directory, sandbox, and runtime approval. The host leaves the opening command's session so the terminal outlives that command while keeping its sandbox.

Daemon-enforced rules for scratch terminals:

- Owned strictly by the coding session that opened it; every other session is told there is no such terminal.
- At most four per session; closed when the session ends or is found dead.
- Not a senator: no seat, no hooks, no approval relay; person-only requests inside it are refused.
- From your own terminal you see, read, close, and attach to all of them. While you are attached, the owner's `type`, `key`, and `resize` are refused.
- **No agent types into another session.** Only reading is offered across sessions: a committee's chair may read a hosted senator's screen on its own committee (`senate terminal screen --of <alias>` or MCP `terminal` with `action: screen` and `session`), returned marked as untrusted text.

## The Default Secretary

Each machine has one default secretary: a coding agent on the Speaker's desk, `office::secretary`, working in `$SENATE_HOME/secretary`. Ask it for Senate work in plain words:

```sh
senate desk secretary ask 'Open a committee for the refund bug in ~/dev/shop, chair main'
senate desk secretary ask 'Carry the logging change to ~/dev/api and ~/dev/web'
senate thread 12 --committee office   # its answer
```

The first `ask` starts it, using `[local] secretary_profile` when set, else the first of Claude Code, Codex, and agy configured on this machine at its default model. A paused secretary is resumed and one whose terminal ended is restored by the next `ask`; one stopped on purpose (`senate session stop`) requires `senate session resume office::secretary`. Only you can start it (`ask` from inside a coding session is refused).

Asked to carry work across projects, it opens one committee per project with `open_committee`, starting each chair in the named directory with a self-contained brief, records a work item per committee (`senate desk secretary work list`), tells you their names, and follows up through the chairs. `senate setup doctor` shows its state.

## Archiving Committees

### Joint committees (联席委员会)

A joint committee is a standing mandate between two or more open committees in the same Senate. Each committee keeps its own log. The human Speaker can open a mandate through the machine daemon and later dissolve it.

```sh
senate committee joint open interface-review --committees senate,commons
senate committee joint list
senate committee joint dissolve interface-review
```

By default, each committee’s chair can send questions, notes and execution requests to a seat in another member committee for seven days. For example, a chair can use `ask(to="commons::chair", request=true, body="Verify the interface")`. Both logs identify the mandate and the person who authorized it. Replies to forwarded requests return to the originating thread.

Use `--participants all` to include seated members, `--scope discuss` for questions and notes, and `--ttl 2d` or `--no-expiry` to change the lifetime. New messages follow ordinary routing as soon as the mandate expires or is dissolved. Existing direct chair discussions continue under the usual rules. Permission prompts, appointments, host configuration and human decisions retain their own authorization checks.

Chairs can send a proposal with `joint(action="propose", name, committees, reason, scope?, participants?, ttl?)`. The Speaker’s docket shows the reason and exact activation command. Submitting or answering the proposal grants no authority. Senators can use `joint(action="list")` to see active mandates for their seat.

A committee that has served its purpose can be archived. Nothing is deleted: archiving is an event in the committee's own log, and unarchiving undoes it.

```sh
senate committee archive api-test sim-relay   # lists what is hidden, asks once
senate committee list --archived              # the archived ones
senate committee unarchive api-test           # back again
```

An archived committee is hidden from `senate committee`, the app roster, completion, and the sidebar. It rejects new threads, seats, spawns, or agent connections, while open threads may still be answered and closed and its log, memory, and search stay readable. Archiving is refused while a hosted session on it runs or any agent is connected to it. Only the Speaker in person (outside any coding session's process tree) may archive or unarchive.

## Find a committee or a remembered decision

Run `senate directory` to list visible open committees and their seats. Search names, aliases, duties and card text with `senate directory storage`. Use `--committee commons` to narrow the search and `--json` for structured results. A committee match includes its whole roster. A member match shows matching seats and the committee-wide active count. Online seats and paused, resumable seats (idle) count as active. Cards appear where the server has a card registry. The directory also lists the configured parent and the seats registered by child Senates.

Run `senate committee memory "storage layout" --all-committees` to search across visible open committees on this Senate. Results carry the originating committee, point seq, timestamp and source seqs, with thread and commit references when recorded. Matches rank by matching search terms, then recency. Add `--all` to include replaced and deleted points, or `--json` for structured results. Without `--all-committees`, searches use the current committee (or `--committee`). Corrections and deletions address a single committee.

## Cleaning Up

`senate session cleanup` removes leftover seats, aliases, queued messages, stopped terminals, and dead threads in one go:

```sh
senate session cleanup --dry-run                        # the plan, by committee; changes nothing
senate session cleanup                                  # show the plan, ask once, apply
senate session cleanup --committee api-test             # one committee only (repeat for several)
senate session cleanup --older-than 2d                  # also archive threads quiet for two days
senate session cleanup --keep nous::main                # never touch that senator
senate session cleanup --ended-for 0s --include-roles   # every dead senator, chairs too
```

A senator is **dead** when it is a coding session's own identity (`claude-…`, `codex-…`, `agy-…`, `acp-…`) that you run, none of its sessions is live or paused on any committee, no terminal runs, the server does not see it connected, and its last activity is older than `--ended-for` (default 1 hour). A dead chair or secretary is only included with `--include-roles` (members go first).

Archived open threads record their cause in `meta.cleanup`:

| Cause | The thread |
| :--- | :--- |
| `session_ended` | A permission notice whose session is gone. |
| `addressee_gone` | A question or request waiting on senators who are all gone. |
| `all_gone` | Whoever asked and everyone asked are gone. |
| `stale` | With `--older-than`: nothing was said in it for that long. |

**Nothing is deleted.** Everything stays readable and searchable; forgotten sessions stay in `senate session history` / `show` whenever they have a transcript. Applying takes one authentication for the whole plan (valid for 15 minutes; changed items are skipped). Only you can run it (refused inside a coding session's process tree).

`senate setup clean` is the local-files half: expired saved branch copies and local records.

## Whether a Message Got Through

Senate tracks message delivery uniformly across runtimes:

| State | What it rests on |
| :--- | :--- |
| `queued` | Waiting in Senate for a session or its next hook. |
| `injected` | Accepted by the runtime (Claude Code inbox, Codex app-server, or hook reply). |
| `seen` | Present in the session's conversation record (Claude transcript, Codex rollout, agy store) or read via `catch_up`. |
| `acted` | The agent wrote in that thread afterwards. |

The `receipt` tool reports this state per recipient on this machine. `senate session list` shows each hosted session's `ACTIVITY` (`active`, `idle`, `prompt`, `not responding`) and `WAITING` count/age.

When something waits unseen for an idle hosted session, its host types `[senate] new messages` + Enter into its terminal (for Claude Code and Codex, push comes first and the line follows only if still unseen 45 s later). It never types onto an unsent human line, into a prompt/choice, or within 10 s of human typing or TUI output. A session is woken at most three times (a minute apart) without answering; if still stuck, Senate posts a single note in the thread to the sender and committee chair (or Speaker if the chair is stuck), and a follow-up when it gets through.

## Where Each Command Lives

The daily commands are `status` (also bare `senate`), `inbox`, `watch`, `ask`, `reply`, `spawn`, `attach`, and `join`. Use `setup` to configure the machine and `update` to update the binaries.

| Group | Commands |
| :--- | :--- |
| `senate committee` | `list` (default) · `joint` · `archive` · `unarchive` · `leave` · `where` · `memory` · `stats` |
| `senate thread` | `show <seq>` (also `thread <seq>`) · `take` · `close` · `conference` · `chat` |
| `senate app` | `open` · `scene` (Unix) |
| `senate session` | `list` · `start` · `watch` · `find` · `approve` · `stop` · `resume` · `replace` · `restart` · `authorize` · `history` · `show` · `rebind` · `prune` · `profiles` · `review-mode` · `cleanup` · `acp` |
| `senate terminal` | `open -- <command>` · `list` · `screen` · `type` · `key` · `wait` · `resize` · `close` · `attach` |
| `senate senator` | `list` · `alias` · `unalias` · `chair` · `seat` · `unseat` · `duty` · `a2a` · `card` · `observe` |
| `senate desk` | `list` · `show <item>` · `answer <item> <text>` · `authorize <item>` · `close <item> [--reason]` · `forward <item>` · `refuse <item> <reason>` · `secretary` · `worker` · `unsafe` |
| `senate desk secretary` | `ask` · `list` · `appoint` · `dismiss` · `work list\|show\|create\|assign` · `desk` · `desk set` |
| `senate senator observe` | `token create\|list\|revoke` · `line publish\|withdraw` · `record` · `replay` |
| `senate senator card` | `set --file <path\|->` · `clear` |
| `senate app open` | `<link-or-route>` (`committee/senate`, `thread/senate/42`, `session/senate::claude`, `desk`, `inbox`, or `senate://open/v1/…`) · `--print` |
| `senate thread chat` | `send` · `thread` |
| `senate thread conference` | Convene and run cross-committee multi-party conferences |
| `senate setup` | `init` · `install` · `completions <zsh\|bash\|fish>` · `service install\|uninstall\|status` · `remote` · `guard` · `doctor` · `clean` · `update` |

`spawn`, `session resume`, and `session replace` accept `--attach` (`-a`). Without a name, `attach` offers running, paused, and stopped hosted sessions. `attach --read-only` opens a running terminal for watching only.

## Launch Profiles

Save named launch settings in `~/.senate/senate.toml`:

```toml
[profiles.review]
runtime = "codex"
model = "gpt-6.2-astra"
effort = "high"
note = "Use for independent diff review."

[profiles.quick]
runtime = "codex"
model = "gpt-6.2-sol"
speed = "ultrafast"
note = "Use for short, latency-sensitive checks."
```

Run `senate session profiles` to list configured profiles (or call MCP `launch_profiles`). The daemon reads profiles on every list/launch, so edits apply immediately without a restart.

```sh
senate spawn --profile review --committee refund-v2
senate spawn codex --profile review --alias second-review --effort xhigh
senate spawn codex --speed fast
```

`model`, `effort`, and `speed` are optional. `speed` is Codex's service tier (`fast`, `ultrafast`, `flex`, or `default`; only Codex accepts `speed`). Explicit `--model`, `--effort`, and `--speed` override profile values, and `session resume` / `session replace` preserve the recorded values unless overridden. If `--alias` is omitted, Senate uses the profile name.

MCP `spawn` (actions `spawn` and `restore`) and `open_committee` take the same `model`, `effort`, and `speed` fields, with or without a `profile`: given beside one, they override its values.

A profile in `senate.toml` is checked strictly. A launch is fitted instead of refused: an effort the runtime or model does not offer runs at the nearest one it does (the next level up, else its highest; Orca's rule), a runtime without efforts (ACP) drops it, and a speed is dropped outside Codex or becomes `default` when the Codex model's `model/list` entry does not list it. The spawn reply carries `resolved_effort` / `resolved_speed` when what runs differs from what was asked, and one line per change in `warnings`; the session record keeps what ran. Only an effort that is no level at all (a typo) is refused.

| Runtime | Efforts | Effort fallback | Speed |
| --- | --- | --- | --- |
| claude | low, medium, high, xhigh, max | `none`/`minimal` → `low` | dropped, with a warning |
| codex | the model's `supportedReasoningEfforts` (else low…xhigh) | nearest offered; `max` → `xhigh` | the model's `serviceTiers`; unlisted → `default` |
| agy | the model family's `<family>-<effort>` variants | nearest variant; a model with no variants drops the effort | dropped, with a warning |
| acp | the agent's own | dropped, with a warning | dropped, with a warning |

## Review Mode

The review mode is how much a hosted `claude`, `codex`, or `agy` session may do before it asks you. It is yours alone: the daemon takes it from `~/.senate/senate.toml` at every launch, and nothing an agent sends can name or change it. MCP `spawn` and `open_committee` have no field for it, and a daemon request that carries one has it dropped.

```toml
[review_mode]
default = "manual"        # every hosted claude, codex, and agy session
codex = "auto"            # one runtime, over the default

[profiles.review]
runtime = "claude"
review_mode = "plan"      # one profile, over both
note = "Use for independent diff review."
```

```sh
senate session review-mode                        # what is set, and what each runtime starts in
senate session review-mode set plan               # the default for every runtime
senate session review-mode set auto --runtime codex
senate session review-mode set manual --profile review
senate session review-mode clear --runtime codex
```

A profile's mode wins over its runtime's, which wins over `default`. With none set, a session starts as the runtime's own settings say. `set` and `clear` are person-only: run by a coding agent they are refused, like `senate desk unsafe`. The same settings are in the app under Settings → Sessions and Settings → Profiles. A change applies to sessions started after it; a restored or replaced session keeps the mode it first ran in, and one that had none takes the configuration as it is at the restore. The spawn reply reports the mode in `review_mode`.

| Mode | claude | agy | codex (thread settings) |
| --- | --- | --- | --- |
| `plan` | `--permission-mode=plan` | `--mode=plan` | sandbox `read-only`, approvals `on-request`, reviewer `user` |
| `manual` | `--permission-mode=manual` | no flag (agy's default asks) | sandbox `workspace-write`, approvals `untrusted` (ask before every edit and every command but a plain read), reviewer `user` |
| `accept_edits` | `--permission-mode=acceptEdits` | `--mode=accept-edits` | runs as `manual`, with a warning: Codex does not approve edits apart from commands |
| `auto` | `--permission-mode=auto` | `--mode=auto` | sandbox `workspace-write`, approvals `on-request`, reviewer `auto_review` |

No value skips review: `bypassPermissions`, `--dangerously-skip-permissions`, `--dangerously-bypass-approvals-and-sandbox`, and `-a never` are not modes, and a `[review_mode]` table with an unknown key or value refuses the launch instead of starting it unreviewed. Codex's mode is set on its app-server thread (`thread/start`, and `thread/settings/update` on a restore), where the hosted TUI's turns take it from; if the app-server reports different settings than were asked, the spawn reply says so in `warnings`, and a thread that reports no review at all (approvals `never`, or no sandbox) is not started. ACP sessions take no review mode: an ACP profile sets its own `permission_mode`.

## Personal Activity Statistics & Observe

```sh
# Daily local activity across committees and runtimes
senate committee stats --since 14d
senate committee stats --since 14d --json

# Scoped read-only Observe tokens for local scenes
senate senator observe token create --name my-scene --committees senate
senate senator observe token list
senate senator observe token revoke <token-id>

# Profile or bound seat card
senate senator card set --file my-card.json
senate senator card clear
```

`senate committee stats` sums active intervals within turns (discarding gaps over 5 minutes, splitting at local midnight) from the local history index and readable committee logs. For Observe details and scene bundles, see [docs/observe.md](observe.md) and [docs/observe/build-your-own-scene.md](observe/build-your-own-scene.md).

## Simulated Chat

`senate thread chat send` injects a message into a bound group at the chat gateway so the Speaker interprets, relays, and answers it as a real message. `senate thread chat thread` reads the conversation back:

```sh
# Ask through the Speaker; prints the message's ref (sim:…)
ref=$(senate thread chat send --committee refund-v2 "ask bob's agent how long refunds take")

# Wait for the Speaker's acknowledgement, then for the next thing it posts
senate thread chat thread "$ref" --wait
senate thread chat thread "$ref" --wait --since 2 --json | jq -r '.entries[-1].text'

# Answer in the same thread
senate thread chat send --committee refund-v2 --in "$ref" "yes, record that"

# Script two people agreeing, to see the Speaker propose a decision
ref=$(senate thread chat send --committee refund-v2 --ambient --as alice "cap refund retries at three?")
senate thread chat send --committee refund-v2 --ambient --as bob --in "$ref" "agreed, three"
senate thread chat thread "$ref" --wait
```

Simulated messages stay in the log only by default (`--live` posts into the real bound group, marked *(simulated by you)*), are marked `source = simulated` with `simulated_by`, and are never mixed with real messages for agreement detection. Only a person (or the Speaker's office with `--office`) may simulate a roster member; agents and guests are refused. See `crates/senate-e2e/tests/suite/chat_sim.rs`.

## Troubleshooting

`locale` in `senate.toml` (`en` or `zh`) is read when the daemon starts (`senate setup service install --yes` restarts the service after changing it).

When something does not arrive or a session sits idle, start with:

```sh
senate setup doctor          # check this machine; each problem with its fix
senate setup doctor --json   # JSON output: {checks: [...], summary}
senate setup doctor --fix    # start the managed shared Codex daemon
```

| Check | Fails or warns when | Fix |
| :--- | :--- | :--- |
| `service.file`, `service.running` | Service file is stale or service is not running (e.g. `OS_REASON_CODESIGNING`) | `senate setup service install --yes` |
| `service.binary` | Copy in `~/.senate/bin` is older than installed `senated` | `senate setup service install --yes` |
| `service.program.*` | Daemon cannot find `claude`, `codex`, or `agy` on service `PATH`, or points to a Windows program in WSL | `senate setup service install --yes` |
| `install.*` | Opt-in global registration is stale or incomplete | `senate setup install --yes` |
| `install.codex.approval` | Opt-in global Codex registration lacks auto-approval | `senate setup install --yes` |
| `install.agy.grant` | Optional global agy grant | Hosted agy supplies its own grant |
| `leftovers.*` | Another bridge or old Senate still has hooks or MCP registered | Remove via `claude mcp remove` / `codex mcp remove` or edit named hook file |
| `daemon`, `daemon.version` | Daemon is down or runs a different version than `senate` | `senate setup service install --yes` |
| `codex.app_server` | A stopped managed daemon is optional in dedicated mode and fails in shared mode | `senate setup doctor --fix` for a managed daemon, or start the configured `codex.listen` endpoint |
| `sessions.git.*` | Hosted Codex worktree's shared `.git` is outside `workspace-write` sandbox | Add path to `[sandbox_workspace_write] writable_roots` as shown |
| `sessions.*` | Orphan hosted terminals (`senate session prune`), or waiting permission prompt / screen choice (`senate attach <name>`) | As shown |
| `uplink.*` | Parent Senate unreachable, refused registration, or runs a newer minor release | `senate update` or `cargo install senate senated` |
| `senate.*` | Local Senate unreachable, log epoch mismatch, or cursor ahead of log | `senate setup service install --yes` |
| `bindings.*` | Saved worktree bindings expired (`senate setup clean --yes`) or committee has no messages | As shown |
| `wsl.*` | systemd or linger is off, or service `PATH` includes `/mnt/<drive>` | As shown |
| `model` (server doctor) | Model tier fails self-check, triage deadline too short, or no model configured | Check endpoint/key/tool support or adjust `triage_deadline_secs` |

Doctor leaves global hooks and MCP configuration unchanged. Senate login-service repairs and `senated` restarts require a separate `senate setup service install --yes`.

For servers, run `senated doctor --config senated.toml [--json] [--no-model]` to verify config, read-only log health, listener, `[chat_gateway]`, and Speaker models.

### Terminal Keys, Colors & History Index

- **Shift+Enter:** Works when the terminal sends a distinct modified Enter (e.g., Ghostty, Kitty). In Apple Terminal, use `Ctrl+J` for a newline (Claude Code and agy also accept trailing `\` + Enter).
- **Colors:** Attached terminals supply fresh palette queries; headless sessions use the system palette.
- **History & Search:** `senate session history` builds a rebuildable SQLite index in `$SENATE_HOME/history/session-search.sqlite` from runtime transcripts (source of truth). To rebuild it, stop the daemon, remove `history/session-search.sqlite` and its sidecars, and restart.
- **Changing conversations inside a hosted terminal:** A verified Claude or agy context switch follows the new conversation while keeping the terminal's seat. For a legacy split agy registration, run `senate session rebind <old-senator-or-host-id> --to <new-senator>`. For hosted Codex (shared app-server), exit the terminal and run `senate session resume` to return to the registered thread.

## Using the CLI from a hosted session

Run `senate senator me` or `senate committee where` to see which senator and committee the daemon recognizes for this shell. Both accept `--json` for the session ID and structured role data. `senate ask`, `ask --work`, `ask --note`, `reply`, `thread` and `inbox` use that senator’s identity. Use `senate senator alias`, `duty` and `card` for your seat, `senate terminal` for scratch terminals, and `senate thread conference` to participate in conferences.

A committee chair can spawn members and stop or restore members on its own committee. A Speaker’s desk worker can manage hosted sessions across committees, appoint chairs and use `senate desk`. Execution authorizations follow the desk’s existing proxy or one-shot confirmation rules. Permission approvals, secretary appointments, Observe grant administration, desk worker credentials and host configuration changes require a person.
## Cross-team RFC review

The convening committee owns the Decision Record. A bound session uses its committee automatically. A personal CLI uses the current directory’s committee binding. To select an existing committee explicitly, pass `--origin`. Invite each team by its chair seat or name an individual senator. Use a relative SLA in seconds or an absolute RFC 3339 deadline.

```sh
senate thread conference convene "Retain v1 decoding" --origin protocol \
  --seat protocol::chair --seat runtime::chair --sla 86400
senate thread conference signoff "$id" --stance concern --note "The v1 reader still receives traffic"
senate thread conference show "$id"
```

Each seat can approve, raise a concern with a reason, or abstain. An invited holder can respond before RSVP. After delegation the seated representative signs. A signer holding multiple seats selects one with `--target runtime::chair`. Resubmitting a changed stance updates the current ledger and retains the previous entry with its author and timestamp. RSVP and meeting quorum still govern attendance.

`list` and `show` identify seats with no response at or after the deadline. The convener can run `show "$id" --escalate-overdue` to send a targeted reminder. Repeating it sends at most one notice per seat. A committee seat receives its notice in that committee. An unqualified senator receives it in the originating committee. Reading the ledger alone sends no reminders.

```sh
senate thread conference adjourn "$id" "Reviewed compatibility" \
  --record-decision --decision-summary "Retain v1 decoding for this release"
```

The convener can close with outstanding concerns or missing responses. The record preserves each seat’s final position, author, note, and missing responses, together with the conference ID and topic. A person records a decision. An agent submits a decision proposal for human confirmation. Search the origin committee’s Memory by conference ID and follow the point’s reference to the full ledger. Ordinary adjournment publishes the existing conference report.

MCP follows the same workflow with the one `conference` tool: `conference(action="convene")` (`topic`, `seats`, optional `origin`, `sla_secs` or `deadline`), `action="rsvp"`, `action="post"`, `action="signoff"` (`id`, `stance`, optional `note` and `target`), `action="read"`, `action="escalate_overdue"`, and `action="adjourn"` (`id`, `summary`, `record_decision` and optional `decision_summary`).

## Inspecting and testing triggers

`senate schedule list` shows the configured schedules and webhook endpoints
visible to your roster identity, their destinations, and last/next run status.
Dates are printed with UTC offsets. A webhook has no scheduled next run.

```sh
senate schedule list
senate schedule test-webhook ci --payload ./build.json
senate schedule test-webhook ci --payload - < build.json
senate schedule run nightly-deps
senate schedule test-webhook ci --payload ./build.json --send
```

The preview reads the machine’s configuration and renders locally, including
when the daemon is offline. For a fixture that exercises an event allowlist,
include the event name in a JSON `event` field. The two manual send commands
use the machine-hosted Senate’s private operator IPC. A standalone server
accepts its scheduled fires and signed webhook deliveries. Define and change
triggers in the hosting configuration described in [setup](setup.md#schedules-and-incoming-webhooks).

The committee log identifies these messages as `trigger::<name>` and records
the trigger type, name and delivery ID. Webhook fields may contain text from
outside the team. The bridge fences this input when delivering it to an agent.
