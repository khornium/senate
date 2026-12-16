# Hosted session hibernation

Use hibernation to release a terminal while keeping the senator seated. The daemon
continues to follow the committee and accepts work for the seat. A wake starts
the recorded conversation in its existing worktree. Keep the native history,
launch record and worktree available.

```sh
senate session hibernate reviewer
senate session list --hibernated --json
senate session wake reviewer
senate session list --running
senate attach project::chair
```

A named stop of a sleeping seat cancels on-demand availability. A graceful stop
of a running session can request an agent checkpoint and participate in
`resume_on_start`. A forced stop skips that turn. Hibernation bypasses both
the checkpoint request and the directed resume note. Standard lifecycle audit
events remain in the log. A real incoming question can start a billable turn
after wake. The daemon never runs git reset, commit, push or worktree cleanup
as part of hibernation.

## Configuration

Defaults in `senate.toml` are shown below. Enabling the sweep is optional.
The two wake settings apply to explicitly hibernated sessions too.

```toml
[hibernation]
enabled = false
idle_timeout = "6h"
wake_on_message = true
wake_on_attach = true
exclude = []
```

Use positive whole durations with `s`, `m`, `h`, `d` or `w`. Entries in
`exclude` are primary senator names exempt from automatic hibernation.
With `wake_on_attach = false`, wake explicitly before attaching.
A failed wake leaves the work queued. Fix missing history, directory, seat
access or capacity, then run `senate session wake <name>`. Automatic delivery
does not repeatedly launch a failing conversation.

自动休眠默认关闭。使用 `senate session hibernate <别名>` 释放空闲终端，
用 `senate session wake <别名>` 恢复原会话。休眠不会要求模型撰写检查点。
唤醒失败时，待投递消息留在队列中。请检查原工作目录、会话记录和可用的托管名额。
对休眠席位执行停止操作会取消按需唤醒。

## Eligibility and runtime support

Automatic checks require positive idle evidence (either terminal status
reporting via OSC 7501 / OSC 133 completion or an uninvalidated native
`SessionStart` / `Stop` hook), elapsed quiet time since activity, a current
hosted binding, no active `agy` bootstrap gate, and no evidence of a working
turn, conflicting hook, viewer, draft, prompt, approval, human escalation,
replacement, queued delivery or outstanding claim. The host rechecks viewer,
draft, program and prompt state before accepting the stop. On macOS, Linux
and Windows, automatic hibernation requires the runtime actor and any
dedicated backend to own no child processes other than childless `senate`
helper processes (such as the session's stdio `senate mcp` server); any
foreign or nested subprocess keeps the session resident. There is no generic
native API to prove absence of remote vendor-side background work. Explicit
hibernation skips the elapsed-time and child-tree requirements. Older hosts
without the idle-stop capability must be restarted first.

| Runtime | Restore contract |
| --- | --- |
| Dedicated Codex | Check thread state through its broker, release the terminal lease and resume the thread using the recorded launch and review mode. |
| Shared Codex | Release the hosted TUI only. Leave the shared app-server running. |
| Claude Code | Require recorded or discoverable history. Restore with the native ID and wait for fresh inbox registration. |
| Native agy | Require a conversation ID and held presence lock. Verify release and use `--conversation` on wake. |
| ACP | Excluded. The client can fall back from a failed `session/load` to `session/new`, even for an agent advertising load support. |
| A2A | No local terminal to reclaim. |

## State, delivery and recovery

The host lock answers whether the runtime occupies a slot. The physical
session registry can close while a seat remains available. The additional
nullable fields on `hosted_paused` record the phase, native session and host
generation. A null phase remains an ordinary pause. The existing retention
and worktree cleanup checks protect these rows. Running and idle are observed
states. A separate explicit stop excludes a wake claim.

| Boundary | Recovery |
| --- | --- |
| Before the conditional write | No sleep intent exists. |
| Hibernating, original host still up | Discard the unfinished intent. |
| Hibernating, lock released | Retire the old binding and finish hibernation. |
| Hibernated | Follow the committee without startup restore. |
| Waking, no live host | Reopen the wake claim after restart. |
| Spawned, awaiting publication | Wait for the existing launch handshake to publish or the orphan to exit. Reconcile again on sweep. |
| Published, delivery pending | Reuse the live binding and resume normal routing. |
| Injected, acknowledgement outstanding | Use existing interrupted-delivery and transcript evidence handling. This does not guarantee exactly-once model execution. |

Only a persisted pending item that passes business routing and the wake
filter can request automatic restore. The daemon rechecks pending work
under the seat gate. SQLite elects a claimant and the existing launch path
checks trust, capacity and seat status. Hooks and pushes cannot claim
sleeping work. A per-agent gate coalesces interactive operations. The wake
claim is stored in the pause row, separate from new-spawn request receipts.

The daemon advertises zero physical sessions and hosted availability for
a message-wakeable seat. This preserves the existing lease without changing
chair or desk appointments. Legacy server views can show a connected seat
without a dedicated hibernation label. Local session rows expose an optional
`hibernation` phase alongside the physical host state. Remote list protocol
13 carries the phase. Older listing clients receive a paused projection.
Older daemons can interpret the extended rows as ordinary startup pauses.
Wake or explicitly stop those seats before downgrading. App-core and the macOS/iOS Swift views supply the `Hibernated` sidebar status
mark, badge and localized label.

## Validation

Run [the resource ablation](hibernation-benchmark.md) with
`scripts/perf/hosted-hibernation.sh`. The same integration target checks the
shared Codex thread, agy presence lock, Claude inbox, automatic idle sweep,
missing transcript, explicit stop and a restart followed by 100 questions,
three attaches and one resume. The protocol tests use an in-process daemon. On unsigned macOS debug builds
the dedicated fixture runs the real terminal host and backend supervisor.
An authenticated loopback fake implements the Codex RPCs and owns a stdio
MCP helper. The test verifies all five PIDs exit, then delivers a question
to the existing chair after restarting the daemon. The signed deployment
and vendor binaries remain outside this test.

The crash test reopens SQLite at all eight boundaries above. It injects
positive transcript evidence at the final boundary. A separate server test
holds a secretary online and verifies that a zero-runtime heartbeat keeps
the original chair's unanswered question out of secretary coverage. A clock
test advances four lease periods, then removes contact to verify expiry.

The public API tracks a failed wake without claiming delivery. The device
listing can show this phase even when the terminal has no socket. A read-only
viewer never wakes a seat. A paired writable attach can cold-start one when
the device has both attach and Speaker grants and verified the person.
Private secretary reminders stay on the server until accepted by a transport.
