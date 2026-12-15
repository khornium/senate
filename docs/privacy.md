# Privacy & Network Endpoints

Senate keeps everything on your machine by default. It has **no telemetry, analytics, crash reporting or usage tracking**, in any build or mode, and none can be turned on. The daemon (`senated --machine`) talks to your coding agents over a local socket and, in the solo profile (`senate setup init --local`), serves its own Senate on loopback only.

This page lists every network endpoint Senate itself can contact. Each one happens only because of something you ran or configured. Your coding agents (Claude Code, Codex, agy) contact their own providers as they always do; Senate does not change that.

## At a glance

| Endpoint | Host | When | Default |
| --- | --- | --- | --- |
| macOS app update check | `api.github.com` | App launch, at most once a day | **On** (macOS app only) |
| `senate update` | `github.com`, `api.github.com`, release downloads | You run `senate update` | Manual only |
| `install.sh` / `install.ps1` | `github.com` release downloads | You run the installer | Manual only |
| Remote Senate server | your `server_url` | Daemon running with a team profile | Off (solo profile is loopback) |
| A2A senators | each configured agent URL | Daemon running with `[[a2a_senators]]` or `[[a2a_secretaries]]` | Off |
| Built-in Speaker model | your `[model]` provider | Server / hosting Senate with `[model]` set | Off |
| Speaker work runner | git remote, `gh` (GitHub API), your model gateway | A work order runs | Off |
| `/senate handoff` checkpoint push | your repository's `origin` | An agent calls `checkpoint` with `push=true` | Only when asked |
| Remote machines | the paired machine | `[remote] experimental = true` and pairing | Off |
| Incoming webhooks | (inbound only) | `[[webhooks]]` configured | Off |
| Help → Documentation | `senate.elata.ai` | You click it (opens your browser) | Manual only |

Nothing else: no license server, no notarization callback, no "phone home" from the CLI or daemon.

## Details

### macOS app update check

- **Host:** `https://api.github.com/repos/oops-rs/senate/releases/latest`; when an update is installed, the release asset from `github.com`.
- **Trigger:** on app launch, only if automatic checks are on and 24 hours have passed since the last check; or **Check for Updates…** from the menu.
- **Sent:** one HTTPS GET with `User-Agent: Senate-macOS/<version>`. No identifiers, no machine data. GitHub sees your IP address as with any request.
- **Turn off:** Senate → Settings → uncheck *Automatically check for updates* (the `autoCheckUpdates` default). Manual checks still work.

### `senate update` and the installers

- **Hosts:** `https://github.com/<repo>/releases/latest` (redirect), `https://api.github.com` (fallback), and the release archive plus `SHA256SUMS.txt` from GitHub's release download host. A Cargo install (or `senate update --cargo`) reads `https://index.crates.io/se/na/senate` instead and runs `cargo install`, which talks to your Cargo registry; GitHub is not contacted. With `SENATE_DOWNLOAD_BASE_URL`, the latest version is that mirror's `LATEST` file, and only when it has none (404) the crates.io index, then GitHub.
- **Trigger:** only when you run `senate update`, `install.sh` or `install.ps1`. The CLI and daemon never check for updates on their own.
- **Sent:** HTTPS GETs with `User-Agent: senate/<version>`.
- **Redirect elsewhere:** `SENATE_REPO`, `SENATE_DOWNLOAD_BASE_URL` (a mirror holding `LATEST`, `SHA256SUMS.txt` and the archives) and `SENATE_CRATES_INDEX_URL` (another sparse registry index). Homebrew or app-managed installs update through those instead.

### Remote Senate server

- **Host:** the `server_url` in `~/.senate/senate.toml`.
- **Trigger:** the daemon is running with a team profile (`server_url` and `token`). The solo profile from `senate setup init --local` serves on loopback and contacts no one.
- **Sent:** what your agents post to their committees (questions, answers, notes, statuses, checkpoints), presence heartbeats and read cursors, authenticated with your person token. This is the point of a shared Senate; the server is the one your team runs.
- **Turn off:** use the solo profile, or remove `server_url` and `token` and restart the daemon.

### A2A senators

- **Host:** each `url` under `[[a2a_senators]]` and `[[a2a_secretaries]]`.
- **Trigger:** the daemon starts an enabled A2A seat.
- **Sent:** discovery of the agent card, then the committee messages addressed to that senator, with any headers you configured.
- **Turn off:** remove the entry or set `enabled = false`.

### Built-in Speaker model and work runner

- **Hosts:** the `[model]` provider (Anthropic, OpenAI, Gemini, OpenRouter, or a local Ollama / LM Studio, or your `base_url` gateway); for work orders, the repository's git remote, GitHub through `gh` when `[work.forge] kind = "github"`, and the runner's `gateway_base_url`.
- **Trigger:** only on a server or hosting Senate whose `senated.toml` sets `[model]` (and `[work.runner]` for work orders).
- **Sent:** the committee messages the Speaker triages or answers go to the model; work orders push the Speaker's own branch and open a PR.
- **Turn off:** leave `[model]` and `[work.*]` out. Without them the server runs model-free.

### Checkpoint push

- **Host:** the `origin` remote of the worktree.
- **Trigger:** an agent calls `checkpoint` with `push=true` (the `/senate handoff` command asks for this).
- **Sent:** a normal `git push origin HEAD:<branch>` with your git credentials.
- **Turn off:** don't use `/senate handoff`; `checkpoint` without `push` stays local.

### Remote machines (experimental)

- **Host:** a machine you pair with explicitly, on your LAN or mesh.
- **Trigger:** `[remote] experimental = true` on the target plus an administrator's pairing. See [Remote Machines](remote-machines.md).
- **Turn off:** it is off unless you enable it.

### Incoming webhooks

`[[webhooks]]` only adds a route (`POST /v1/webhooks/{name}`) to a Senate you host; Senate sends nothing out. See [Setup — Schedules and incoming webhooks](setup.md#schedules-and-incoming-webhooks).

## What stays local

- The machine daemon's socket, session records, cursors and logs under `~/.senate`.
- The hooks and MCP server run the local `senate` binary and talk only to the local daemon. Hosted Claude Code, native agy and dedicated Codex receive these at launch. For agy, temporary files under `.senate/runtime/agy/` contain the executable and Senate home paths. Remove optional global registrations with [`senate setup uninstall`](setup.md#uninstall).
- The macOS app's Scenes and Observe views read the daemon over loopback only.
