# Releasing Senate

A release is the Rust crates on crates.io, a `vX.Y.Z` tag, and the macOS app
built from the same commit. One script does the part that is only editing:
`scripts/deploy/bump-version.sh`. Everything that leaves the machine (push, tag,
publish) is done by hand, on the owner's word, and the script does none of it.

## Native host dependency

[Agentamer](https://github.com/oops-rs/agentamer) is released independently.
While 0.1.0 is unpublished, Stage A development uses a command-line patch
from the Senate workspace with a sibling `agentamer` checkout.

```sh
cargo --config 'patch.crates-io.agentamer.path="../agentamer"' check --locked --workspace --all-targets
```

Keep the patch out of the manifests and committed Cargo configuration.
The local lock entry has no source or checksum. An offline registry rehearsal
in a disposable copy can test the packaged crate, but its lockfile stays there.

1. Publish `agentamer` 0.1.0 to crates.io from `oops-rs/agentamer`.
2. In Senate, run `cargo update -p agentamer` without the patch.
3. Verify the 0.1.0 entry in `Cargo.lock` has Cargo's crates.io registry source
   and a checksum matching the published archive. Commit the updated lockfile.
4. Run the Senate regression gates below without a patch, then release Senate.

## 1. Before

On `main`, with everything for the release merged and the tree clean, one
clean run of the gate:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --no-fail-fast -- --test-threads=4
```

Install agy 1.x (at least 1.5.30) and the other supported harnesses on the
release runner and require the native PTY tests to run. The agy tests use
a temporary profile and a loopback model gateway. Without this flag, a
missing agy executable skips those tests on unprovisioned runners.

```sh
SENATE_REQUIRE_REAL_HARNESSES=1 cargo test --locked -p senate --test real_harnesses --test multi_instance_and_upgrades --test agy_zero_global --test agy_review_regressions
```

### Retiring a PostgreSQL log

Senate refuses `postgres://` and `postgresql://` URLs with an invalid
database scheme error. The error omits credentials and no local SQLite
file is created. There is no automated PostgreSQL-to-SQLite migration.

Before upgrading, stop writes and archive or retain the old PostgreSQL
database separately for historical access. Set `database_url` to
`sqlite:<path>` with a fresh path in a private directory. Starting the
server initializes an empty log with a new epoch. The old events and
cursors remain in PostgreSQL.

## 2. Version

```sh
scripts/deploy/bump-version.sh 0.14.0
```

It writes the version in every place that states it and refreshes the lock
file:

| File | What |
| :--- | :--- |
| `Cargo.toml` | the workspace version, and the version of each workspace crate in `[workspace.dependencies]` |
| `apps/macos/project.yml` | `MARKETING_VERSION` |
| `apps/ios/Senate.xcodeproj/project.xcproj` | `"MARKETING_VERSION"` (generated from `Cargo.toml` by `apps/ios/scripts/make-project.sh`, and checked in) |
| `README.md` | the Version column of the crate table |
| `Cargo.lock` | `cargo update -w` |

`scripts/deploy/bump-version.sh --check` says the version and fails when a place
states another one; the test `release_version` runs it with the workspace
tests, so a place left behind fails the gate. `--no-lock` leaves the lock
files alone. A place that is not in the table above is not known to the
script: add it there and to the script together.

## 3. Commit

Review the diff: it is the version in those files and the workspace crates'
entries in the lock file, nothing else. Then:

```sh
git commit -am "Release 0.14.0"
```

## 4. Dry run

```sh
cargo publish --workspace --exclude senate-e2e --exclude senate-app-core --exclude senate-uniffi-bindgen --dry-run
```

`senate-e2e`, `senate-app-core` and `senate-uniffi-bindgen` are `publish = false`. The dry run
packages and builds every crate as crates.io will see it; fix what it finds
and amend the release commit before going on.

## 5. Tag, push, publish

Each of these is done by hand, on the owner's word:

```sh
git tag v0.14.0
git push origin main v0.14.0
cargo publish --workspace --exclude senate-e2e --exclude senate-app-core --exclude senate-uniffi-bindgen
```

Cargo orders the crates by their dependencies. Both `senate-ipc` and
`senate-remote-admin` come before `senate-machine`. Publish `senate-bridge` before `senate`,
the package that builds the `senate` command.

A published version cannot be replaced. If something is wrong after this
step, the fix is the next patch version.

## 6. The macOS app

From the release commit, in `apps/macos`:

```sh
scripts/release.sh
```

It builds, signs with the Developer ID, notarizes and staples the app and
its DMG, and builds the remote administrator helper with its checksum, into
`apps/macos/build/release/`. It reads the version from `project.yml`.

- `SENATE_SIGN_IDENTITY`: the codesign identity (default `Developer ID
  Application`).
- `SENATE_NOTARY_PROFILE`: the notarytool keychain profile (default
  `senate-notary`).
- `SENATE_BUNDLED_SCENES`: the folder of built-in scenes shipped in the app
  (default `apps/macos/BundledScenes`; its README says what goes there).

For a build that stays on this machine, sign with a local identity and skip
notarizing:

```sh
SENATE_SIGN_IDENTITY="Apple Development" scripts/release.sh --no-notarize
```

Gatekeeper refuses such a build on another Mac. `scripts/release.sh --help`
lists the same.

Attach the DMG to the release for the tag. The remote administrator helper
(`senate-remote-admin` and its `.sha256`) is experimental and is attached
only when the owner says so; when it is, put its checksum in the release
notes (the README's "Remote machines" says why).

### GitHub Actions release secrets (`.github/workflows/release.yml`)

Pushing a `v*` tag triggers `Release Binaries` for macOS (`aarch64`),
Linux (`x86_64`/`aarch64`), and Windows (`x86_64`). Configure these repository
secrets so macOS releases ship Developer ID signed binaries, a signed/notarized
`Senate-<version>.dmg`, and an updated Homebrew tap:

| Secret | Required for | Notes |
| :--- | :--- | :--- |
| `MACOS_CERT_P12_BASE64` | Every official release (signed macOS CLI/daemon with `SENATE_PERSON_TEAM_ID`, and `Senate-<version>.dmg`) | Base64-encoded `.p12` holding the `Developer ID Application` cert + key (`base64 -i cert.p12 \| tr -d '\n'`). Team ID is extracted automatically from `subject.OU`. |
| `MACOS_CERT_PASSWORD` | Every official release | Password protecting `MACOS_CERT_P12_BASE64`. |
| `APPLE_ID` | Apple notarization (optional) | Apple ID for `xcrun notarytool`. |
| `APPLE_APP_SPECIFIC_PASSWORD` | Apple notarization (optional) | App-specific password from `appleid.apple.com`. |
| `HOMEBREW_TAP_TOKEN` | Automatic `oops-rs/homebrew-tap` update (optional) | Fine-grained PAT with `contents: write` on `oops-rs/homebrew-tap`. |

**Official releases fail closed without the certificate.** A pushed `v*`
tag, or a dispatch without `dry_run`, publishes to the GitHub Release, and
macOS auto-update and the CDHash pins accept only Developer ID code from team
`C9389K29F8`. If `MACOS_CERT_P12_BASE64` or `MACOS_CERT_PASSWORD` is missing,
both the `aarch64-apple-darwin` build and the `Senate.app` DMG job stop with
an error, and nothing is published. The same happens when the certificate's
team (its `subject.OU`) is another team. A fork that signs with its own
Developer ID sets the repository variable `SENATE_RELEASE_TEAM_ID`.

Before anything is packaged or uploaded, CI checks each artifact against the
Designated Requirement the updater enforces:
`anchor apple generic and identifier "<id>" and certificate leaf[subject.OU] = "C9389K29F8"`.

| Artifact | Identifier |
| :--- | :--- |
| `senate` (tarball, and `Senate.app/Contents/Helpers/senate`) | `dev.senate.cli` |
| `senated` (tarball, and `Senate.app/Contents/Helpers/senated`) | `dev.senate.daemon` |
| `Senate.app`, as built and as mounted from the DMG, with its bundle id and version | `ai.elata.senate.macos` |
| `Senate-<version>.dmg` | (team only) |

`Run workflow` with `dry_run` checked builds without publishing. The
certificate is then optional: without it, the macOS binaries are ad hoc
signed and the DMG is skipped. Nothing from a dry run reaches the release or
the Homebrew tap.

Publishing checks that both macOS assets are present, that every asset is
non-empty and matches the checksum its build job wrote, and that no asset is
stray. It then hashes exactly the files it uploads into `SHA256SUMS.txt`. On
an existing release, a rerun of a failed job re-uploads with `--clobber` and
sends `SHA256SUMS.txt` last. Afterwards, the job downloads what was published
and verifies it against `SHA256SUMS.txt`. `SHA256SUMS.txt` comes from the same
place as the files it lists, so it catches corruption but proves nothing about
who made them. The Developer ID signatures do that.

## 7. Installing

Installing the new version on a machine that is in use is its own step, and
is not part of releasing. Before it, the person runs the staged check from
their own terminal, against the signed binaries and Senate.app
`scripts/release.sh` left in `apps/macos/build/release/`:

```sh
scripts/deploy/stage-check.sh apps/macos/build/release ~/.senate/bin/senate
```

It starts the signed daemon as a disposable service with its own home beside
the live one, touches nothing live, and ends with `READY TO INSTALL` or
`NOT READY` and the failing step. Install only after `READY TO INSTALL`.

On a Mac, install the signed binaries the check ran against, not ones built
by `cargo install`: an unsigned build cannot prove a person's terminal, so
person-only commands would be refused.

1. Back up `~/.senate/state.db` and the log database, and keep the current
   app and binaries where they can be put back.
2. Replace `/Applications/Senate.app` and `~/.cargo/bin/senate` with the new
   ones. Remove the old file first, then copy: macOS kills a signed binary
   that was overwritten in place.
3. `senate setup service install --yes --senated apps/macos/build/release/senated --app /Applications/Senate.app`
   replaces the running service.
4. `senate setup doctor` says whether the service runs the version
   installed; `senate session restart --all-outdated --dry-run` lists the
   hosted sessions still on the old host.

Elsewhere: `cargo install senate senated`, then
`senate setup service install --yes`.
