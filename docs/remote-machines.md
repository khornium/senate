# Remote Machines (Experimental)

Direct LAN or mesh access is experimental and off by default. A target needs administrator access and a controlling terminal. The listener needs both the administrator's policy and the following setting in the target's `$SENATE_HOME/senate.toml` (normally `~/.senate/senate.toml`):

```toml
[remote]
experimental = true
```

## Installing the Root Helper

Use matching builds on both machines. On the target, inspect the helper artifact from the trusted release or build:

```sh
senate setup remote install-helper ./senate-remote-admin
```

Obtain the helper's published SHA-256 from the trusted release channel before installing. The download and the CLI that prints these commands are ordinary user files. Use a native terminal and review the printed staging commands:

- The download is opened as your user and copied into a unique root-only directory under `/usr/local/libexec` (mode `0700`).
- Compare the SHA-256 calculated **as root over that staged copy** with the independent reference. For signed release builds, the CLI also prints a root-run signature check against the release's Apple signing team and helper identifier. Only after those checks pass, follow the printed activation commands. Treat self-built or unsigned installs as trust on first use. Symlink source files are refused.
- The installed helper and its parent directories must be root-owned and protected against other users writing to them (helper mode `0755`).
- The installer stages a root-owned mode-`0440` sudoers rule setting `timestamp_timeout=0` for the installed helper path, validates it with `visudo -cf` before moving it into `/etc/sudoers.d`, and checks the final `visudo -c` output.
- Never run the user-installed `senate` executable as root. `senate setup doctor` reports the installed hash and store permissions (and compares automatically when built with `SENATE_REMOTE_ADMIN_SHA256`).

For a release, run `scripts/deploy/build-remote-admin.sh <artifact-directory>` to produce the helper and `senate-remote-admin.sha256` for that platform. When publishing Rust crates, publish `senate-remote-admin` before `senate-machine` (cargo orders it).

## Enabling, Pairing, and Using Remote Sessions

With the daemon running as your own user, prepare its host key and listen address:

```sh
senate setup remote enable --listen 192.168.1.42:9443
```

Replace that address with the target's stable LAN or mesh address. Run the printed `sudo -k` command after checking the address and host key (a public or routable address must be typed back in full). Restart the target's daemon as your user to bind the new policy.

Pair a client device:

1. On the target, run `senate setup remote pair --attach` from your own terminal (`pair` grants list + watch; `pair --list-only` grants metadata only; add `--attach` only for a device that may type in terminals). A grant lasts at most 30 days (`--valid-secs` for shorter); `--expires never` makes a permanent machine grant (for a Mac you keep, such as a laptop driving a Mac Studio) that lasts until you revoke it. The helper's prompt and `senate setup remote devices` show it as `permanent`.
2. On the client, run `senate setup remote connect wyak --device laptop` and paste the offer (expires after two minutes, single-use).
3. Compare the candidate's name and key on both machines, then run the printed administrator command on the target. Read the twenty-character comparison code from **your client device** and enter it in the helper's terminal, verifying scopes and UTC expiry. Three wrong answers require a fresh offer. Trust the client's paired message only after the administrator helper prints success.

Use the paired machine:

```sh
senate session list --machine wyak
senate session list --all-machines
senate watch --machine wyak
senate attach --machine wyak main
```

`senate attach <senator>` (a name, an alias, `<committee>::chair`, `secretary`, `speaker`, or `--session <id>`) needs no `--machine`: when the session is not on this machine, Senate finds the machine that hosts it and connects there, saying `Connecting to wyak…` first. It asks you to choose with `--machine` only when two or more other machines host a session by that name, and `--local` never leaves this machine.

A client that mostly drives one machine can make it the default for `senate watch`, `senate attach <senator>` and `senate session list`; `--machine` still picks another, and `--local` this one. With a default set, a named senator is looked up there rather than found automatically:

```toml
[remote]
default_machine = "wyak"
```

The Senate app for macOS pairs on its own (the account menu's **Remote Machines…**, or the menu bar's Machine menu): paste the pairing code from `senate setup remote pair --app-read --app-control --app-speaker --attach --expires never --qr`, add the target's fixed LAN or mesh addresses as fallbacks, then switch between **This Mac** and the paired Mac. The keys stay in the login keychain; with `--app-speaker`, Touch ID on the client confirms approvals and terminal attaches. While the app shows a paired Mac, a `file://` link in a conversation copies its path instead of opening this Mac's file at that path.

A remote attach selects an already-running hosted session (one interactive viewer at a time). Reconnecting to `watch` fetches a fresh snapshot; reconnecting to `attach` replays bounded history once; input is never retried; quiet streams close after 30 minutes.

## A Control Plane and Its Compute Nodes (Mac Studio + MacBook)

One machine can be the **control plane** (a Mac Studio, say): it runs `senated --machine` with its `[local]` Senate (and the parent `uplink`, if any), as before. Other machines join it as **compute nodes** (a MacBook): `senated --node` runs their sessions, hooks, MCP tools and terminals locally, but has no Senate of its own. Their committees, threads and inbox are the control plane's.

**On the Mac Studio (control plane).** Enable remote access as above, then make a node pairing code from your own terminal:

```sh
senate setup remote pair --node --attach --expires never
```

Optionally name it among its machines, and let its agents start sessions on a node (a person always may):

```toml
[remote]
experimental = true
machine_name = "studio"
allow_agent_spawn_from = ["laptop"]   # optional
```

**On the MacBook (node).** `senate.toml` needs `person = "<you>"` (the same person as on the Mac Studio) and no `[local]`, `server_url` or `token`. Join with the code, naming the control plane and any fixed fallback addresses (a mesh address for when you are away):

```sh
senate setup node join <code> --name studio --address studio.mesh:9443
# A machine set up with `senate setup init --local` first: add --replace-local
senate setup service restart
senate setup node status
```

`join` pairs (confirm the comparison code on the Mac Studio as for any device), refuses a grant without `--node`, and writes:

```toml
[node]
hub = "studio"
addresses = ["studio.mesh:9443"]

[remote]
machine_name = "laptop"   # only when --device differs from the host name
```

`senated --machine` with `[node]` (or `senated --node`) then runs in node mode. It refuses `[local]` and `server_url`/`token` beside `[node]`, so there is never a second Senate. The MacBook's daemon reaches the Mac Studio's Senate API through the node's mutually authenticated connection (`node_api`, `/v1/…` only). The Mac Studio sends each request to its own loopback server with its own credential, which never leaves it; committee event streams pass through as they come. The node keeps one tunnel open (25 s keepalive, 60 s silence limit) and reconnects with backoff. While the Mac Studio is unreachable, local hosted sessions keep running.

On the MacBook, `senate`, the TUI and Senate.app keep using the local socket:

- `senate machines`, `senate session list` and `senate setup node status` show every machine. Each session carries its machine, and `session list` adds a MACHINE column. When the control plane cannot be reached, you get this machine's own sessions and the control plane shows as offline.
- `senate spawn claude --machine studio` (or MCP `spawn(machine=…)`) starts a session on another machine through the control plane. For an agent, list the destination in the control plane’s `[remote] allow_agent_spawn_from` and the repository in the destination’s `[worktrees] trusted_repos`. The origin resolves the live agent and the destination checks its current desk or committee chair role. Remote agents cannot appoint chairs or secretaries. Upgrade every hop to carry the agent’s identity.
- `senate attach <senator>` opens a session on another machine without `--machine`: through that machine's own pairing when this machine has one, else through the control plane, which relays a terminal to any of its nodes (`Connecting to mini via studio…`).
- A request about a session this machine has (timeline, stop, approve, find) is served here with no network hop. A session it does not have goes to the control plane, which sends it on to its machine. A request the control plane sent to the node is always served there and never sent back.
- A stop with a checkpoint (`senate session stop` without `--force`), `resume`, `restore`, `replace` and `restart` are served only on the session's own machine: asked elsewhere, they name that machine. `senate session stop --force` is relayed.
- Each machine still decides for itself: its trusted repositories, session limit, review modes, and a writable attach's confirmation.

Revoke a node like any device: `senate setup remote revoke <device-id>` on the control plane ends its tunnel and API access at once.

## Revoking and Disabling

- List grants on the target: `senate setup remote devices`
- Revoke one grant and close its active streams: `senate setup remote revoke <device-id>` and run the printed administrator command.
- Disable the listener and remove all grants: `senate setup remote disable` and run the printed administrator command.
- Optionally uninstall the helper if no other user needs it:
  ```sh
  sudo -k /bin/rm /usr/local/libexec/senate-remote-admin
  sudo -k /bin/rm /etc/sudoers.d/99-senate-remote-admin
  sudo -k /usr/sbin/visudo -c
  ```

## Trust and Storage

- **TLS 1.3 & comparison digest:** TLS 1.3 pins the offered host certificate and authenticates device public keys by SPKI hash. Client and daemon verify a TLS-exporter proof for offer and approval fields; the typed 100-bit digest binds the approved host key, device key, name, scopes, expiry (a permanent grant under its own domain tag, so no expiry time can stand for `never`), and approval deadline. Administrator authentication and terminal control remain the authorization boundary.
- **Protected policy store:** The root helper owns `/etc/senate/remote`. Editing same-user files cannot authorize the official daemon's listener, add a grant, or restore a revoked grant.
- **Sudo isolation:** Printed commands use `sudo -k` and the sudoers rule sets `timestamp_timeout=0`. Keep the helper out of passwordless sudo rules, run it in a native terminal outside tmux/editors/hosted sessions, and never authenticate an unexpected sudo or Touch ID prompt.
- **Client/host keys:** Key references live in `$SENATE_HOME/remote/host.json` and `remote/machines/<name>.json`. On macOS, TLS private keys are stored in the login Keychain under `dev.senate.remote`; other platforms use mode-`0600` files.
- **Audit logs:** Routine records go to `remote/audit.jsonl`, sampled attach records (and every attach a device confirmed with Face ID / Touch ID under its `attach` + `app_speaker` grants) to `remote/audit-attach.jsonl`, and pair/revoke records to `remote/audit-important.jsonl`. `senate status` and `senate setup doctor` show the latest protected entry.
- **Scope:** Use a private LAN or mesh network. This opt-in sends session metadata and approved terminal content only; timeline bodies, replies, approvals, lifecycle, and relay remain outside this API.
