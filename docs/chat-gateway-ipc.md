# Local chat gateway protocol (v1)

This protocol connects a chat platform adapter to `senated` on the same host. It is the two-process form of a chat gateway. In the one-process form, a layer hands `Assembly` its `ChatSurface` directly. Over the socket the adapter can serve every `ChatSurface` operation, so the two forms can do the same things.

Senate owns identity, group bindings, the committee log and addressing. The adapter owns its platform credentials. It turns platform events into `inbound` frames and carries out the operations Senate calls. An external senator uses Senate's authenticated HTTP and SSE APIs separately. It does not use this socket.

You can write an adapter from this document alone. `crates/senated/src/gateway_ipc/conformance.rs` is an example adapter and the test that holds `senated` to this document.

## Platform neutrality

Every frame and operation here is platform-neutral. None is shaped after any one chat platform, and none couples Senate to a particular adapter or downstream project. Senate speaks only in:

- opaque handles: `group_id`, `message_ref` and `thread_ref`, which are whatever strings the adapter chooses and are never parsed,
- platform user ids, as the roster records people's accounts,
- markdown, a `card` and an announcement `section` (`title` and `markdown`),
- `operation_id`, for idempotency,
- the error kinds `rejected`, `unavailable` and `unsupported`.

Platform document models, block structures, revision numbers, platform id formats and platform error classes stay inside the adapter. Mapping onto the platform is the adapter's job. Where a platform can't do something, the adapter answers `unsupported`, and the Speaker falls back. A proposed new operation must be expressible in these terms. The ids in this document's examples (`g-refund`, `m-card`, `u-alice`) are placeholders, not any platform's format.

## Configuration

```toml
[chat_gateway]
platform = "chat"                                # the platform slug, [a-z0-9-]
socket = "/path/to/private-directory/chat.sock"  # absolute
token_env = "SENATE_CHAT_GATEWAY_TOKEN"          # names the variable holding the gateway credential
```

`senated` creates the socket with mode `0600` and refuses to start if a live endpoint or an ordinary file is already at that path. The adapter needs both the socket path and the gateway credential. It keeps its own platform credential separately.

## Framing

Each frame is one UTF-8 JSON object followed by LF (`\n`). A frame is at most 1 MiB, not counting the LF. A larger frame, a frame that isn't valid JSON or a frame of unknown shape closes the connection. Frames are objects tagged by `type`.

| Direction | `type` | Purpose |
|---|---|---|
| adapter → senated | `hello` | authenticate, choose the version and advertise capabilities (first frame) |
| senated → adapter | `ready` | the handshake succeeded |
| senated → adapter | `error` | the handshake was refused for a reason the adapter should see; the socket then closes |
| adapter → senated | `inbound` | a platform message for Senate |
| senated → adapter | `ack` | the outcome of one `inbound` |
| senated → adapter | `call` | a platform operation for the adapter to carry out |
| adapter → senated | `result` | the outcome of one `call` |

`senated` rejects unknown fields in the frames the adapter sends. The `id` of a `call`/`result` or `inbound`/`ack` pair is a string that correlates one exchange on one connection only. A new connection starts new ids. A persistent `operation_id` is a different thing and survives reconnects (see [Retry and idempotency](#retry-and-idempotency)).

## Handshake

```json
{"type":"hello","version":1,"platform":"chat","token":"<gateway credential>","capabilities":["post","post_direct","post_mentioning","post_bot_mention","post_card","update_card","pin","create_group","invite","rename_group","set_announcement","adopt_group","release_group","start_reply_progress","update_reply_progress","finish_reply_progress"]}
{"type":"ready","version":1}
```

The adapter sends `hello` within 5 seconds of connecting. `senated` checks that:

- `version` is 1,
- `platform` matches the configured platform,
- `token` matches the gateway credential (compared in constant time),
- `capabilities` contains `post`.

If any check fails, the connection closes without a reply. One adapter serves a platform at a time, so a second connection is closed while the first is attached. `senated` accepts at most 8 connections at once.

### Capabilities

A capability is an op name from [Operations](#operations). The adapter advertises the ops it implements. `post` is required and the rest are optional. `senated` ignores names it doesn't know, so an adapter may advertise ops from a later revision of this document.

`senated` never sends a `call` for an op the adapter didn't advertise. Senate answers it locally as `unsupported` and falls back: a plain post instead of a card, the person's name as text instead of a native mention, adopting a group instead of creating one, no progress shown while the Speaker works on a message. An adapter written before the full set existed (`post`, `adopt_group`, `release_group`) therefore keeps working unchanged.

The first authenticated connection fixes the capability set for the daemon's lifetime. A reconnect that advertises a different set gets a terminal error before `ready`, and then the socket closes:

```json
{"type":"error","error":{"kind":"rejected","detail":"gateway capabilities changed; restart senated to change adapter capabilities"}}
```

To change the advertised ops, stop the old adapter, restart `senated`, then start the new adapter.

## Platform messages (`inbound` / `ack`)

```json
{"type":"inbound","id":"i1","message":{"group_id":"g-refund","group_name":"Refund","sender":"u-alice","message_ref":"m-bind","thread_ref":null,"thread_root":null,"reply_to":null,"addressing":"mention","mentions":[],"text":"/bind refund-v2"}}
{"type":"ack","id":"i1"}
```

`message` is `senated::Inbound`:

| Field | Type | Meaning |
|---|---|---|
| `group_id` | string | the platform's stable id of the group (not empty) |
| `group_name` | string or null | its display name |
| `sender` | string | the platform's id of the sender (not empty) |
| `sender_is_bot` | bool (optional, default `false`) | `true` when the platform authenticated the sender as a bot account rather than a person |
| `sender_bot_id` | string or null (optional) | the bot's stable platform id when it differs from `sender` (defaults to `sender` when `sender_is_bot` is `true`) |
| `message_ref` | string | the platform's id of the message (not empty) |
| `thread_ref`, `thread_root` | string or null | the thread holding the message, and that thread's root |
| `reply_to` | string or null | the message this one replies to |
| `addressing` | `mention`, `reply` or `ambient` | why the platform delivered it: the bot was mentioned, a reply attributed to the bot, or chat that mentions nobody in particular |
| `mentions` | array of `{"user":string,"name":string,"is_bot"?:bool}` | who the message mentions, by platform id (`name` may be empty; `is_bot` defaults to `false` and marks an external bot account) |
| `text` | string | the text |
| `is_direct` | bool (optional, default `false`) | sent in the sender's one-to-one chat with the bot, not in a group (see [Direct messages](#direct-messages)) |

The nullable fields may be left out, and so may `sender_is_bot`, `sender_bot_id`, `mentions[].is_bot` and `is_direct`. Senate turns platform ids into addresses itself (external bots always become `guest::<platform>/<bot_id>`).

The adapter sends one `inbound` at a time, in platform order, and waits for its `ack` before sending the next. Calls keep flowing in both directions while an inbound waits, because handling a message can itself call the adapter (a `/bind` adopts the group and posts a confirmation).

- `{"type":"ack","id":"i1"}`: handled. Drop it from the adapter's pending store.
- `{"type":"ack","id":"i1","error":{"kind":"rejected","detail":"conflicting replay"}}`: terminal. Examples are an empty identity field, or a replay of a first `/bind` whose receipt conflicts with the one already journaled. Record the rejection in the adapter's log and move on to the next input.
- No ack, because the connection closed: transient. Keep the input and send it again after reconnecting.

Redelivery is safe. Ordinary bound messages are deduplicated by platform, committee and `message_ref`, so a second delivery is acknowledged and the first event is kept. An explicit first `/bind` journals its receipt, the original response and its completion in the log store. A replay, even after the binding changed or after a server restart, finishes the original action. It doesn't become another chat or post a second confirmation. Pending work resumes when the authenticated adapter reconnects.

## Operations (`call` / `result`)

```json
{"type":"call","id":"s1","op":"post","args":{"target":{"kind":"reply","message_ref":"m-bind","in_thread":true},"markdown":"Bound.","operation_id":"0b6c…"}}
{"type":"result","id":"s1","value":{"message_ref":"m-post","thread_ref":"t-1","duplicate":false}}
{"type":"result","id":"s2","error":{"kind":"unavailable","detail":"platform unavailable"}}
```

A `result` carries its call's `id` and exactly one of `value` or `error`. An op that returns nothing answers `"value":null`. A `result` with an id `senated` isn't waiting for closes the connection.

Up to 32 calls may be outstanding at once, and the adapter may answer them in any order. A call with no result after 45 seconds closes the connection. Every outstanding call then fails as `unavailable`, and Senate retries it later (see below).

### Shared shapes

**target**: where a post goes.

```json
{"kind":"new_root","group_id":"g-refund"}
{"kind":"reply","message_ref":"m-123","in_thread":true}
```

`new_root` is a new root message in a group. `reply` replies to a message. With `in_thread: true` the reply goes inside the message's thread, and the adapter opens a thread if the message has none.

**posted**: what a post returns.

```json
{"message_ref":"m-post","thread_ref":"t-1","duplicate":false}
```

`thread_ref` is the thread the post is in, or null. `duplicate` is true when the platform or adapter had already carried out this `operation_id`. In that case `message_ref` and `thread_ref` are the original post's. `thread_ref` may be left out.

**card**: a task card, independent of the platform. It is the serde form of `senate_core::Card`. Its texts are already in the committee's language, and the adapter renders the card however its platform shows cards.

```json
{
  "title": "Refund retries",
  "state": "processing",
  "markdown": "asked by **alice** · triage: backend",
  "steps": [{"id": "read", "label": "read the log", "done": true}],
  "links": [{"label": "branch", "url": "https://example.test/b"}]
}
```

`state` is one of `processing`, `active`, `suspended` or `archived`. A step's `id` is stable across updates of the same card.

### Op reference

Platform user ids (`user`, `users`, `invite`, `not_added`) are the people's account ids on this platform, as the roster records them.

| op | args | `value` |
|---|---|---|
| `post` (required) | `target`, `markdown`, `operation_id` | posted |
| `post_direct` | `user`, `markdown`, `operation_id` | posted |
| `post_mentioning` | `target`, `markdown`, `user`, `operation_id` | posted |
| `post_bot_mention` | `target`, `markdown`, `user`, `operation_id` | posted |
| `post_card` | `target`, `card`, `operation_id` | posted |
| `update_card` | `message_ref`, `card`, `operation_id` | null |
| `pin` | `message_ref`, `operation_id` | null |
| `create_group` | `group: {"name", "invite": [user ids]}`, `operation_id` | `{"group_id", "not_added": [user ids]}` |
| `invite` | `group_id`, `users: [user ids]`, `operation_id` | null |
| `rename_group` | `group_id`, `name`, `operation_id` | null |
| `set_announcement` | `group_id`, `section: {"title", "markdown"}`, `operation_id` | null |
| `adopt_group` | `message_ref` | `{"group_id", "already_granted": bool}` |
| `release_group` | `group_id` | bool |
| `group_members` | `group_id` | `[user ids]` |
| `start_reply_progress` | `message_ref`, `label`, `operation_id` | null |
| `update_reply_progress` | `message_ref`, `label`, `step_id` (optional), `operation_id` | null |
| `finish_reply_progress` | `message_ref`, `text`, `completed: bool`, `operation_id` | null |

- **post**: post `markdown` to `target`.
- **post_direct**: post `markdown` privately to `user`, in the one-to-one chat between the bot and that person (opening it if the platform needs to). Never into a group. See [Direct messages](#direct-messages).
- **post_mentioning**: the same as `post`, with a native mention of `user` at the start of the message.
- **post_bot_mention**: post a sub-question to an external bot `user` at `target` as a fresh message with a native mention of `user` (using a message format that triggers bot mention events on the platform, rather than editing an in-flight progress card). It does **not** close any open `reply_progress` on `target`. When the adapter does not advertise `post_bot_mention`, `senated` falls back to `post_mentioning`.
- **post_card**: post `card` as a message that `update_card` can change in place. The returned `message_ref` is the one later updates receive.
- **update_card**: replace the whole content of the card posted as `message_ref`. Apply the updates of one card in the order their calls arrive, and handle any revision number the platform needs.
- **pin**: pin `message_ref` in its group.
- **create_group**: create a group named `name`, with the bot as owner, and invite `invite`. `group_id` is the new group's stable id, the same id its messages will carry in `inbound`. Invitees the platform didn't add go in `not_added` (for example, the app lacks permission to add members or doesn't know the id). That isn't an error, because the group exists anyway. `not_added` may be left out when it's empty.
- **invite**: add `users` to `group_id`. Users who are already members are not an error.
- **rename_group**: rename `group_id` to `name`. Senate does this to mark a group archived, for example.
- **set_announcement**: replace the Speaker's own section of `group_id`'s announcement (its standing notice) with `section`, adding the section if the announcement has none. Leave the rest of the announcement exactly as it is. How the adapter marks off the Speaker's section, and how the platform stores an announcement, is up to the adapter. If the platform has no announcements, or the bot may not edit this group's, answer `unsupported`. The Speaker then says so once in the group and stops trying until the group is bound again or `senated` restarts. The Speaker sets announcements only in groups bound for people, never in the Agent group, and only when the content changed. Seat membership, availability and recent decisions refresh after the normal debounce. Other changes wait up to an hour.
- **adopt_group**: join an existing group because a person bound it: ask the platform to let the bot see and post in this group (unmentioned chat as well as mentions, posts of its own). The group is identified by `message_ref`, a message the adapter delivered from it. Return the group's unchanged `group_id`, and set `already_granted` if the bot was already in the group. Joining twice is not an error.
- **release_group**: leave a group joined by `adopt_group` or created by `create_group`, once it is bound to nothing. Return whether the bot left anything. Leaving a group the bot is not in returns `false` and is not an error.
- **group_members**: return the platform user ids of people currently in `group_id`. Used to scope the human roster shown by default in group chats so people outside the group are not listed there. Read-only; carries no `operation_id`.

- **start_reply_progress**, **update_reply_progress**, **finish_reply_progress**: see [Reply progress](#reply-progress).

`adopt_group`, `release_group` and `already_granted` are historical names, kept on the wire. They mean joining a group, leaving it, and already being in it.

```json
{"type":"call","id":"s3","op":"post_card","args":{"target":{"kind":"new_root","group_id":"g-agents"},"card":{"title":"Refund retries","state":"processing","markdown":"asked by **alice**","steps":[],"links":[]},"operation_id":"7f1e…"}}
{"type":"result","id":"s3","value":{"message_ref":"m-card","thread_ref":null,"duplicate":false}}
{"type":"call","id":"s4","op":"create_group","args":{"group":{"name":"refund · agents","invite":["u-alice","u-bob"]},"operation_id":"c2d9…"}}
{"type":"result","id":"s4","value":{"group_id":"g-agents","not_added":["u-bob"]}}
{"type":"call","id":"s5","op":"pin","args":{"message_ref":"m-card","operation_id":"9a40…"}}
{"type":"result","id":"s5","value":null}
{"type":"call","id":"s6","op":"set_announcement","args":{"group_id":"g-refund","section":{"title":"Committee refund","markdown":"**Seats**\n- refund-dev (alice-desk) online · duty: refund backend"},"operation_id":"5e21…"}}
{"type":"result","id":"s6","value":null}
```

### Reply progress

While the Speaker works on a platform message addressed to it (understanding it, waiting for a model, routing it to a seat), it can show that it is busy under that message. The three progress ops are optional; an adapter advertises all three or none. An adapter that advertises none of them shows nothing, and the Speaker's reply arrives as before.

```json
{"type":"call","id":"s8","op":"start_reply_progress","args":{"message_ref":"m-ask","label":"Understanding and triaging…","operation_id":"3c7d…"}}
{"type":"result","id":"s8","value":null}
{"type":"call","id":"s9","op":"update_reply_progress","args":{"message_ref":"m-ask","label":"Routed to refund-dev, waiting for reply…","step_id":"routed","operation_id":"a1f0…"}}
{"type":"result","id":"s9","value":null}
{"type":"call","id":"s10","op":"post","args":{"target":{"kind":"reply","message_ref":"m-ask","in_thread":true},"markdown":"Relayed to refund-dev.","operation_id":"0b6c…"}}
{"type":"result","id":"s10","value":{"message_ref":"m-ack","thread_ref":"t-ask","duplicate":false}}
```

- **start_reply_progress**: open progress on `message_ref`, a message the adapter delivered, showing `label`. How it looks (a card in the message's thread, a reaction, a typing indicator) is the adapter's choice. Starting progress that is already open on `message_ref` is not an error.
- **update_reply_progress**: replace the label of the progress open on `message_ref`. `step_id`, when present, names one step of the work and stays the same across retries of it (`routed`, say); it is left out when there is none. An update for progress that is not open (never started, or already closed) is dropped and answered `null`.
- **finish_reply_progress**: close the progress on `message_ref` without a reply, showing `text`. `completed` is `false` when the Speaker could not finish (its model is unavailable, the attempt failed and will be retried, the Speaker stopped) and `true` when it finished with nothing to say. Finishing progress that is not open is dropped and answered `null`.

Labels and texts are already in the committee's language.

**A reply closes the progress.** A `post`, `post_mentioning` or `post_card` whose `target` is a `reply` to `message_ref` closes the progress open on it in place, as completed (`post_bot_mention` does **not** close progress: it posts a fresh sub-question to an external bot while the Speaker keeps working on the person's turn). The Speaker sends no `finish_reply_progress` after a closing reply: a normal reply is the end of the progress. The adapter closes it whether the reply is the Speaker's answer, its acknowledgement that it routed the message to a seat, or a request for confirmation. `finish_reply_progress` is only for a turn that ends without a reply.

Senate sends the ops of one `message_ref` in order, one at a time, and waits for the result of every progress op sent so far before it posts a reply to that message. An update or finish can still arrive after a reply closed the progress (a retry, or a step that was in flight), which is why those are dropped quietly rather than refused. Progress is best effort. Senate does not retry a progress op that failed, sends no more progress for the daemon's lifetime once one is answered `unsupported`, and makes a reply wait at most 30 seconds for progress calls still in flight. A failed progress op never fails the reply.

Senate shows progress only for messages people sent on the platform, never for a message a simulated conversation made up, and only while it handles a message in natural language (not for fixed commands).

## Direct messages

The Speaker asks a person privately for an approval that waits on that person alone: a task thread parked on them, or an action they asked for and must confirm. It posts with `post_direct` and reads the person's reply to that post. Group decisions (an agent's proposal, an agreement in discussion) stay in their group and never use it.

```json
{"type":"call","id":"s11","op":"post_direct","args":{"user":"u-alice","markdown":"Task #12 … needs you in person. Reply \"yes\" to this message …","operation_id":"d41c…"}}
{"type":"result","id":"s11","value":{"message_ref":"dm-7","thread_ref":null,"duplicate":false}}
{"type":"inbound","id":"i9","message":{"group_id":"p2p-u-alice","sender":"u-alice","message_ref":"dm-8","reply_to":"dm-7","addressing":"reply","mentions":[],"text":"yes","is_direct":true}}
{"type":"ack","id":"i9"}
```

- `post_direct` is optional. An adapter that doesn't advertise it is never sent one: Senate answers it locally as `unsupported` without a frame. Senate does **not** fall back to a group for a private prompt; the item keeps waiting in Senate.app and its thread, where it was already shown.
- Forward a message from a one-to-one chat with `is_direct: true` and `reply_to` set to the `message_ref` of the bot's direct post it answers. `group_id` is then the adapter's id of that chat; Senate never looks it up among bound groups and never records the message in a committee's log. A direct message that replies to nothing is dropped, so the adapter may leave such messages out.
- Only forward direct messages that reply to a `post_direct` post. An older `senated` never calls `post_direct`, so an adapter following this rule never sends it an `is_direct` inbound it would misread as group chat.
- `unavailable` and `rejected` from `post_direct` are not retried and fall back to nothing; the person answers in Senate.app or the thread instead.

## Errors

```json
{"type":"result","id":"s7","error":{"kind":"rejected","detail":"bot is not in the group"}}
```

`kind` maps one-to-one onto `senate_core::SurfaceError`. `detail` is free text for logs.

| `kind` | Meaning | What Senate does |
|---|---|---|
| `rejected` | The platform refused, and retrying the same request won't help. | Gives up on that operation. A post rejected because the bot is not in the group may first be healed (the group joined again) and then tried once more. A rejected `adopt_group` or `release_group` is not retried until a new message arrives from the group, it is bound again, or `senated` restarts; `senated doctor` lists it. |
| `unavailable` | Transient: the platform or adapter can't be reached right now. | Retries later with the same `operation_id`. |
| `unsupported` | This adapter, or what the platform lets the bot do, can't do this kind of thing at all. | Treats it as permanent, does not retry, and falls back. For `adopt_group` and `release_group`, it stops asking for the daemon's lifetime. |

Use `unavailable`, not `unsupported`, for a temporary loss (for example, a bot permission that is being re-authorized), because an `unsupported` answer is not retried.

## Retry and idempotency

Every op except `adopt_group`, `release_group` and `group_members` carries an `operation_id`. These three are idempotent by definition. An `operation_id` names one logical operation. Senate derives it from the log, so it is the same across retries, reconnects and `senated` restarts.

A lost reply, a timeout or a dropped connection leaves the outcome unknown. Senate then sends the same op again with the same `operation_id` and the same args. **The same `operation_id` is always safe to retry**, because the adapter must make a repeat of it the same operation:

- `post`, `post_direct`, `post_mentioning`, `post_card`: don't post again. Return the original `message_ref` and `thread_ref` with `duplicate: true`.
- `create_group`: don't create a second group. Return the original `group_id` and `not_added`.
- `start_reply_progress`: don't open a second progress. A start that a reply or a finish already closed stays closed.
- `update_card`, `pin`, `invite`, `rename_group`, `set_announcement`, `update_reply_progress`, `finish_reply_progress`: succeed without repeating a visible side effect, or repeat one that is harmless and already idempotent. Re-applying the same card content, pinning a pinned message, inviting members, setting the same name, or setting the same announcement section all count.

Keep the `operation_id` table durable, because a retry can arrive after the adapter or `senated` restarts. Pass the `operation_id` through as the platform's own idempotency key where the platform has one. Otherwise record it in the adapter's store.

## Versioning

The `version` in `hello` and `ready` changes only when a frame changes. A new op is not a new version. Ops are added by name and negotiated through capabilities, so adapters and daemons of different revisions within one version work together: the daemon sends only what the adapter advertised, and the adapter ignores nothing because it receives only those ops. A frame change (a new frame type, or a changed field of an existing frame) bumps the version, and a daemon refuses a `hello` with a version it doesn't speak.

| Revision | Version | Change |
|---|---|---|
| initial | 1 | frames; ops `post`, `adopt_group`, `release_group` |
| full surface | 1 | ops `post_mentioning`, `post_card`, `update_card`, `pin`, `create_group`, `invite`, `rename_group` |
| announcements | 1 | op `set_announcement` |
| reply progress | 1 | ops `start_reply_progress`, `update_reply_progress`, `finish_reply_progress` |
| direct messages | 1 | op `post_direct`; optional `is_direct` on `inbound` |

## Acceptance

The first model-free acceptance case covers three things: an authorized user's explicit `/bind <committee>`, a guest attempting the same command, and later bound chat. Explicit first binds journal the receipt, the original response details and completion in the log store, including when a built-in Speaker is enabled. Other unbound messages handled by the built-in Speaker are acknowledged when queued.
