#!/usr/bin/env bash
# The full local quality gate. CI runs each of these commands; the
# `local_gate_matches_ci` test keeps the two in step.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo fmt --all -- --check
cargo check --all-features
cargo clippy --all-features --all-targets -- -D warnings
cargo test --all-features
cargo doc --all-features --no-deps
