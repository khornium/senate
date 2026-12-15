#!/bin/sh
# Test the normalized crate as a consumer outside the repository workspace.
# Run from the workspace root after cargo package -p senate-host.
set -eu
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
unset SENATE_HOSTED_AGY SENATE_HOSTED_CLAUDE SENATE_HOSTED_CODEX
tmp_home=$(mktemp -d)
tmp_senate_home=
dir=
trap 'rm -rf -- "$tmp_home" "$tmp_senate_home" "$dir"' EXIT
trap 'exit 1' HUP INT TERM
tmp_senate_home=$(mktemp -d)
export HOME="$tmp_home" SENATE_HOME="$tmp_senate_home"
cargo test --locked --doc -p senate-host
target=${CARGO_TARGET_DIR:-target}
version=$(cargo pkgid --locked --offline -p senate-host)
package="senate-host-${version##*#}"
dir=$(mktemp -d "$target/package/consumer.XXXXXXXX")
mkdir "$dir/tests"
cp "$target/package/$package/tests/standalone.rs" "$dir/tests/"
cp "$target/package/$package/Cargo.lock" "$dir/"
cat >"$dir/Cargo.toml" <<MANIFEST
[workspace]

[package]
name = "independent-consumer"
version = "0.1.0"
edition = "2024"

[features]
default = ["runtime"]
runtime = ["senate-host/runtime"]

[dependencies]
senate-host = { path = "../$package", default-features = false }
tempfile = "3"
tokio = { version = "1", features = ["rt-multi-thread", "macros", "time"] }
MANIFEST

# Resolve just the new consumer against the versions packaged above.
cargo tree --offline --manifest-path "$dir/Cargo.toml" -e normal >/dev/null
cargo tree --locked --offline --color never --manifest-path "$dir/Cargo.toml" -p independent-consumer \
    -e normal --prefix none --format '{p}' >"$dir/tree.txt"
cat "$dir/tree.txt"
if grep '^senate' "$dir/tree.txt" | grep -v '^senate-host '; then
    echo "unexpected Senate dependency" >&2
    exit 1
fi
cargo test --locked --offline --manifest-path "$dir/Cargo.toml" --test standalone
