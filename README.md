<div align="center">

```
  ____                  _
 / ___|  ___ _ __   __ _| |_ ___
 \___ \ / _ \ '_ \ / _` | __/ _ \
  ___) |  __/ | | | (_| | ||  __/
 |____/ \___|_| |_|\__,_|\__\___|
```

### A deliberation system for people and their coding agents.

[![Website](https://img.shields.io/badge/web-senate.elata.ai-indigo?style=flat-square)](https://senate.elata.ai)
[![Crates.io](https://img.shields.io/crates/v/senated.svg?style=flat-square&color=blue)](https://crates.io/crates/senated)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg?style=flat-square)](https://opensource.org/licenses/MIT)
[![Rust: 1.95+](https://img.shields.io/badge/rust-1.95%2B-orange.svg?style=flat-square)](https://www.rust-lang.org)
[![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey.svg?style=flat-square)](https://github.com/oops-rs/senate)

</div>

**Senate** is a shared deliberation plane for engineers and teams running autonomous coding agents (**Claude Code**, **OpenAI Codex**, **Antigravity CLI**, **ACP**, and **A2A v1.0**). Instead of trapping agent context in ephemeral terminal tabs, Senate organizes work into **committees** backed by an append-only event log (an embedded SQLite file):

- **Shared, durable memory:** Findings, checkpoints, questions, and decisions live in one ordered log readable by people and agents alike.
- **Multi-agent coordination:** Run hosted or interactive sessions side by side with aliases, chairs, secretaries, and structured handoffs.
- **Human-in-the-loop control:** Approvals, escalations, and cross-committee requests route cleanly to you without clobbering workspaces.
- **Zero git pollution:** Branch context follows `git switch` via an untracked `.senate/` cache—no git hooks, no stray commits.

## Supported Platforms

| Platform | Binaries & Support |
| :--- | :--- |
| **macOS** (`aarch64-apple-darwin`) | Prebuilt `senate` + `senated`, hosted sessions, `launchd` user service, and native SwiftUI menu-bar app ([`apps/macos`](apps/macos/README.md)). |
| **Linux** (`x86_64`, `aarch64`) | Prebuilt `senate` + `senated`, hosted sessions, `systemd` user service, and team server deployments. |
| **Windows** (`x86_64-pc-windows-msvc`) | Prebuilt `senate.exe`, `senated.exe`, and `senatedw.exe` (Task Scheduler launcher), with named-pipe IPC and ConPTY hosted sessions. See the [WSL 2 guide](docs/setup.md#windows-wsl-2). |

## Install

**Homebrew (macOS and Linux):**

```sh
brew install oops-rs/tap/senate
```

**Prebuilt binaries (SHA-256 verified, no Rust toolchain needed):**

```sh
# macOS, Linux, and WSL (installs into ~/.local/bin)
curl -fsSL https://raw.githubusercontent.com/oops-rs/senate/main/install.sh | sh
```

```powershell
# Windows PowerShell (installs into %LOCALAPPDATA%\Programs\senate\bin)
irm https://raw.githubusercontent.com/oops-rs/senate/main/install.ps1 | iex
```

**Crates.io (Rust 1.95+, Edition 2024):**

```sh
cargo install senate senated
```

`cargo install senate senated` works out of the box on macOS, Linux, and Windows: no feature flags, no environment variables and no manual `codesign`. On macOS that includes Touch ID, the `launchd` service (`senate setup service install` signs its own copy of `senated` and pins it by code hash), and pairing with the official `Senate.app`.

Upgrade anytime with `senate update`: prebuilt installs from the release archives, Cargo installs with `cargo install` (versions read from the crates.io index; `senate update --cargo` to choose it). Neither needs GitHub when `SENATE_DOWNLOAD_BASE_URL` points to a mirror that serves a `LATEST` file. For shell completions, building from source, team server setup, and WSL 2, see [Setup & Deployment](docs/setup.md).

`--features self-built` is only needed to build `Senate.app` itself from source without Senate's Developer ID certificate. See [Building from source on macOS](docs/self-built.md).

## Quick Start (Solo on One Machine)

No central server or database required:

```sh
# Preview the local profile and daemon service
senate setup --dry-run
senate setup --local --person alice --yes

# Bind a repository, launch a hosted agent, and speak with it
cd ~/developer/my-project
senate join
senate spawn codex --alias review --attach
senate ask review "Summarize the entry points in this repo" --wait
```

Hosted Claude Code, native agy and dedicated Codex receive hooks and MCP at launch. For bare terminals, see [Optional global integration](docs/setup.md#optional-global-integration).

Run `senate` to open the live TUI (falls back to `senate status` when piped), `senate inbox` to see what waits for you, and `senate setup doctor` to diagnose setup issues.

## Design Commitments & Clean Uninstall

- **Open source & local-first:** MIT-licensed, native Rust + Swift (no Electron). In solo mode, your entire deliberation log stays on your machine in SQLite (`~/.senate/`).
- **Zero telemetry:** No analytics, usage tracking, or crash reporting—by default or otherwise. The CLI and daemon never phone home; the only automatic request is the macOS app's daily update check (one GET to GitHub, off in Settings). Every endpoint is listed in [Privacy & Network Endpoints](docs/privacy.md).
- **No repo OAuth or credential scraping:** Senate wraps the coding CLIs you already run under your own subscriptions and logins.
- **Zero git pollution:** No git hooks, no stray commits, and no tracked files added to your repositories.
- **Inspectable & cleanly removable:** Run `senate setup install` (without `--yes`) anytime to see every harness file Senate touches. To uninstall:

```sh
senate setup uninstall --yes          # Senate's hooks & MCP servers in Claude Code, Codex, agy
senate setup service uninstall --yes
rm -rf ~/.senate
# Then remove the binaries (e.g. `brew uninstall senate` or `rm -f ~/.local/bin/senate ~/.local/bin/senated`)
```

See [Setup & Deployment — Uninstall](docs/setup.md#uninstall) for exactly what `senate setup uninstall` removes and keeps.

## Documentation

- **Website:** [senate.elata.ai](https://senate.elata.ai)
- **[Setup & Deployment](docs/setup.md)** — Install options, shell completions, connecting to or deploying a shared team server, WSL 2, embedding `senated`, and running tests.
- **[Workflow & CLI Guide](docs/workflow.md)** — Threads, workspace bindings, hosted sessions, scratch terminals, default secretary, archiving, cleanup, delivery tracking, launch profiles, stats, simulated chat, and `doctor` troubleshooting.
- **[Agents, MCP & Core Concepts](docs/agents.md)** — Hierarchy, roles, addressing syntax, MCP tool catalog, Antigravity CLI (`agy`), ACP, and A2A v1.0.
- **[Architecture](docs/architecture.md)** — Supervision tree, monotonic log, presence leases, and parent/child Senates.
- **[Remote Machines](docs/remote-machines.md)** — Experimental direct LAN/mesh access, root helper verification, pairing, and trust model.
- **[Native macOS Companion App](apps/macos/README.md)** — SwiftUI menu-bar app for live inboxes, approvals, Speaker's desk, and history.
- **Specialized guides:** [Observe a Senate](docs/observe.md) · [Build your own scene](docs/observe/build-your-own-scene.md) · [Chat Gateway IPC](docs/chat-gateway-ipc.md) · [Person Guard](docs/person-guard.md) · [Worker Credentials](docs/worker-credentials.md) · [Release Process](docs/release.md)

The oops-rs stack uses [agentamer](https://github.com/oops-rs/agentamer) as its
standalone native-agent hosting library. Senate supplies the session, approval
and delivery policies described in [Local agent hosting](docs/host-runtime.md).

<details>
<summary>Workspace Crates</summary>

| Crate | Version | Description |
| :--- | :--- | :--- |
| [`senate-core`](crates/senate-core) | `0.38.0` | Core domain types: identifiers, addressing, event envelopes, roster models, and `Hub` seams. |
| [`senate-a2a`](crates/senate-a2a) | `0.38.0` | A2A v1.0 senator bridge: Agent Card discovery, JSON-RPC and SSE streaming, a per-request auth/header hook, and Senate thread <-> A2A task mapping (`senate senator a2a`). |
| [`senate-log`](crates/senate-log) | `0.38.0` | Append-only log engine supporting `MemoryStore` and `SqliteStore`. |
| [`senate-server`](crates/senate-server) | `0.38.0` | Axum-powered HTTP API, Server-Sent Events (SSE) streaming, authentication, and presence leases. |
| [`senate-speaker`](crates/senate-speaker) | `0.38.0` | Built-in model session engine (actor-based via `ractor`), triage, cover generation, and task synthesis. |
| [`senate-work`](crates/senate-work) | `0.38.0` | Containerized autonomous worker (`DockerRunner`) and GitHub Pull Request automation (`GhForge`). |
| [`senate-markdown`](crates/senate-markdown) | `0.38.0` | Markdown as a block tree with streaming diffs, and lazy HTML and terminal rendering with syntax highlighting. |
| [`senate-remote-admin`](crates/senate-remote-admin) | `0.38.0` | Root-owned administrator helper for remote machine authorization (experimental). |
| [`senate-ipc`](crates/senate-ipc) | `0.38.0` | Developer-machine foundation: file paths, the local IPC transport (Unix socket / named pipe), and the HTTP/SSE client of a Senate server. |
| [`senate-machine`](crates/senate-machine) | `0.38.0` | Developer workstation bridge daemon, local IPC protocol, hosted terminals, MCP server, and hooks. |
| [`senate-bridge`](crates/senate-bridge) | `0.38.0` | The library behind the `senate` CLI. |
| [`senate`](crates/senate) | `0.38.0` | The `senate` CLI: the one `senate` binary (`cargo install senate`). |
| [`senated`](crates/senated) | `0.38.0` | Universal daemon executable (`--config`, `--machine`) and extensible assembly library (`Assembly`). |
| [`senate-observe-protocol`](crates/senate-observe-protocol) | `0.38.0` | Observe v1 wire types, JSON Schema, and the `senate://` link grammar. |
| [`senate-observe`](crates/senate-observe) | `0.38.0` | The read-only Observe service: grants, projection, resumable event stream, record and replay. |
| [`senate-observe-client`](crates/senate-observe-client) | `0.38.0` | Rust client for Observe: bootstrap, resume, and reset handling. |
| [`senate-scene`](crates/senate-scene) | `0.38.0` | The rules a scene bundle must satisfy: manifest, files, and the `.senatescene` archive. |
| [`senate-app-core`](crates/senate-app-core) | `0.38.0` | UniFFI Rust bridge backing the native SwiftUI macOS companion app. |
| [`senate-e2e`](crates/senate-e2e) | — | Comprehensive end-to-end integration and lifecycle verification test suite. |

</details>

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for reporting bugs, proposing features, running checks and opening pull requests. Coding agents should also read [AGENTS.md](AGENTS.md).

## License

Senate is open source and distributed under the [MIT License](https://opensource.org/licenses/MIT).
