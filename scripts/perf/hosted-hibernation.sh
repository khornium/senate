#!/bin/sh
# macOS only. Embedded mock server, real terminal hosts and shell TUIs.
set -eu
cd "$(dirname "$0")/../.."
test "$(uname -s)" = Darwin || { echo "Requires macOS process accounting" >&2; exit 1; }
unset SENATE_HOSTED_AGY SENATE_HOSTED_CLAUDE SENATE_HOSTED_CODEX
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
root=$(mktemp -d /tmp/hib.XXXXXX)
trap 'rm -rf -- "$root"' EXIT
export HOME="$root/home" SENATE_HOME="$root/s" TMPDIR="$root/t/"
mkdir -p "$HOME" "$SENATE_HOME" "$TMPDIR"
clang -Wall -Werror crates/senate/tests/suite/hosted/sample.c -o "$root/sample"
export SENATE_HIBERNATION_BENCH="$root/sample"
cargo test --locked -p senate --test suite hibernation_ -- --test-threads=1 --nocapture
