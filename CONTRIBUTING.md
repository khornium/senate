# Contributing to Senate

Issues and pull requests are welcome in English or Chinese. For a change to a public protocol, permission boundary or storage format, start a discussion in an issue so others can review the trade-offs before implementation.

## Report a problem

Search [existing issues](https://github.com/oops-rs/senate/issues) first. Include the smallest reproduction, expected and observed behavior, OS, Senate version or commit, and any relevant harness version. For delivery bugs, tell us which machine sent the message, which one should have received it and where progress stopped.

Issues and pull requests are public. Remove tokens, pairing codes, personal paths and private conversation content. For a suspected vulnerability, request a private contact without posting technical details.

## Project boundaries

Can an independent application implement this integration with the existing [extension points](docs/setup.md#extensibility--custom-daemons)? For example, Senate provides a chat gateway and a way to authenticate callers. An application supplies its platform transport, identity provider, service addresses and business rules. If a public API is missing, describe the smallest capability another application could reuse.

Keep standalone workflows usable without an outside account. For changes to network access or data sharing, update [Privacy & Network Endpoints](docs/privacy.md) with the destination, trigger, data sent, default behavior and user controls. Check both the unconfigured case and an explicitly configured service using a loopback fixture.

## Make a change

1. Branch from the latest `main` in your fork or checkout. Keep the change focused and preserve unrelated edits.
2. Read the relevant part of [the architecture](docs/architecture.md). Senate owns coordination and policy. Generic native hosting lives in [Agentamer](https://github.com/oops-rs/agentamer).
3. For a bug, add a regression test that fails before the fix. For a feature, cover its expected behavior and an important failure path.
4. Update affected docs and help. Keep user-facing messages in English and Chinese. Keep protocol identifiers, addresses and tool names stable across locales.

## Verification

Use stable Rust with `rustfmt` and `clippy`. The workspace declares its minimum Rust version in [Cargo.toml](Cargo.toml). Use the committed lockfile. Start with the affected package, for example `cargo test --locked -p senate-core`.

For changes to the Rust workspace, these are the main [CI](.github/workflows/ci.yml) checks from the repository root.

```sh
cargo fmt --all --check
scripts/deploy/bump-version.sh --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo build --locked -p senate -p senated --bin senate --bin senated
cargo test --locked --workspace --no-fail-fast -- --test-threads=4
```

For tests that launch subprocesses, use temporary homes and the [test environment helpers](crates/senate-machine/src/testenv.rs). An inherited hook or socket can send test traffic to a real session. The [release guide](docs/release.md) lists additional checks that require installed harnesses. Report which ran and which skipped.

For native app changes, see the [macOS](apps/macos/README.md) and [iOS](apps/ios/README.md) guides. For documentation changes, check links and examples against the current implementation.

## Open a pull request

Use a short commit subject such as `fix(machine): preserve queued messages across wake`. Explain what users will observe, link any relevant issue and include the checks you ran. Call out compatibility or migration effects and any platforms you could not test. For a UI change, include a screenshot with example data when useful.
