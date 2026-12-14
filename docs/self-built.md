# Building Senate from source on macOS (`self-built`)

## `cargo install senate senated`: no special build

A plain release build of `senate` and `senated`, from `cargo install senate
senated` or `cargo build --release`, needs no feature flag, environment
variable or manual `codesign`. It works with the official `Senate.app`.

- **`Senate.app` (`dev.senate.app`) stays strictly verified.** Every release
  build requires the app to carry Senate's Developer ID (team
  `C9389K29F8`) and the identifier `dev.senate.app`, and pins its exact code
  hash (CDHash) at `senate setup service install`. No other program running
  as your user can sign itself `dev.senate.app` and act as the app. A fork
  that signs its own `Senate.app` sets its team at compile time with
  `SENATE_PERSON_TEAM_ID`.
- **`senated` (`dev.senate.daemon`) is known by its pinned CDHash.**
  `senate setup service install` copies `senated` into `<home>/bin`. If the
  copy is not already signed as `dev.senate.daemon`, it is signed ad hoc
  with that identifier *before* it is renamed into place. Then the exact
  CDHash of that installed copy is pinned, before `launchd` starts it. The
  CLI and `Senate.app` accept the daemon only when it matches that pin.
  An official Developer ID `senated` already has the identifier and is
  never re-signed. Your `~/.cargo/bin/senated` is never modified.
- **`senate update`** upgrades a Cargo install with
  `cargo install --locked senate senated` (the version comes from the
  crates.io sparse index). It syncs the service's copies in `<home>/bin`,
  signs the new `senated` the same way, and re-pins its CDHash. Then run
  `senate setup service restart`. Until the restarted daemon is running,
  the previous CDHash stays accepted, so the old daemon can still vouch for
  the restart. The new daemon drops it when it starts.

Release builds (official or `cargo install`) accept each other, so there
is no `daemon.build` mismatch to resolve and no `unsafe_allow_mixed_app`
setting is needed.

Debug builds (`cargo build`, `cargo test`, the `perf` profile) check no code
identity unless `SENATE_PERSON_TEAM_ID` or `self-built` is set, so test
fixtures can stand in for the daemon outside `launchd`.

## `--features self-built`: building `Senate.app` from source

The opt-in Cargo feature `self-built` is only needed when you build
**`Senate.app` itself** from source without Senate's Developer ID
certificate. An ad hoc `Senate.app` cannot pass the Developer ID check
above. In a `self-built` build:

- Senate code is recognized by its **signing identifier** alone:
  `dev.senate.app` for the app, `dev.senate.daemon` for the daemon. Any valid
  signature qualifies, ad hoc included. No CDHash is pinned or compared, so
  a rebuilt binary is accepted without re-pinning.
- **An Apple-anchored app is refused.** A self-built daemon does not trust
  the official (Developer ID) `Senate.app`, and a release build does not
  trust a self-built app. Build all three with `self-built`. The mismatch is
  reported by `senate setup doctor` (`daemon.build`) and as a notice in the
  app.
- Everything else is unchanged: Touch ID (device-owner authentication), the
  app confirmation flow, hosted-session isolation (agents in a hosted session
  can never act as the person or the app; the self-built app check also
  refuses any caller inside a hosted session), the SSH refusals and the
  person-only guards.
- `senated` logs `built with the self-built feature` at startup, and
  `senate setup doctor` reports it under `person_presence.app`.

What you give up: without a Developer ID, any program running as your user
can sign itself `dev.senate.app` and act as the app. Agents inside hosted
sessions are still refused. Native (unhosted) sessions and other programs
running as your user are not. Use the official `Senate.app` when that
matters.

The feature has no effect on Linux or Windows. It is never enabled by
default or in official releases. `apps/macos/scripts/release.sh` refuses
to run when `SENATE_SELF_BUILT` is set.

### Build

```sh
# CLI and daemon
cargo build --release -p senate -p senated --features self-built

# Senate.app: Xcode signs it ad hoc ("-") as dev.senate.app
cd apps/macos
xcodegen generate
SENATE_SELF_BUILT=1 xcodebuild -project Senate.xcodeproj -scheme Senate \
  -configuration Release -skipMacroValidation build
# (or set SENATE_SELF_BUILT=1 in the scheme's environment)
cd ../..

# Install the service with the self-built daemon (and app). The service's
# copy of senated is signed as dev.senate.daemon as it is installed.
target/release/senate setup service install --yes \
  --senated "$PWD/target/release/senated" --app /path/to/Senate.app
```

`SENATE_SELF_BUILT=1` makes `apps/macos/scripts/build-core.sh` build
`senate-app-core` with `--features self-built`, so the app pairs with the
self-built daemon.

To upgrade, rebuild and run `senate setup service install --yes` again. No
new pin is needed.

## Mixing official and self-built binaries (`unsafe_allow_mixed_app`)

To try a self-built `senated` or `senate` with the installed official
`Senate.app` (or the reverse) without rebuilding the app each time, opt in
explicitly in `senate.toml`:

```toml
[security]
unsafe_allow_mixed_app = true
```

Then restart `senated` and `Senate.app`. Each process reads the setting once
when it starts. Agents cannot change it over IPC, and the app's settings
editor neither shows it nor changes it.

With the setting on, a build that checks code identity (official or
`self-built`) recognizes Senate code by its signing identifier alone:
`dev.senate.app` or `dev.senate.daemon`, with any valid signature,
Developer ID or ad hoc. It compares no CDHash pin. The other boundaries
stay the same:

- The app must be a live process of your user (`pid > 1`) and outside every
  hosted session.
- Touch ID, the SSH refusals, the person-author check and dispatch
  authorization are unchanged.

A debug build with neither `SENATE_PERSON_TEAM_ID` nor `--features
self-built` checks no code identity, and the setting does not change that.
Build the local side with `--release` (or `--features self-built`).

The setting stays visible while it is on. `senated` logs an `[UNSAFE]`
warning at startup. `senate setup doctor` reports `daemon.build` as an
`[UNSAFE]` warning instead of failing on the official/self-built mismatch,
and the app shows the same notice. If only one side has restarted with the
setting, `daemon.build` still fails and says to restart.

What you give up: on an official install, any program running as your
user can sign itself `dev.senate.app` and act as the app, as in a
`self-built` install. Agents in hosted sessions are still refused. Turn the
setting off when you are done.
