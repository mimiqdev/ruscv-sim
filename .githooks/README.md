# Git Hooks

This directory contains git hooks for the project.

## Setup

Run once to enable hooks:

```bash
git config core.hooksPath .githooks
```

## Hooks

- `pre-commit`: Refuses commits on `main`, formats clean staged `.rs` files
  individually via stdin with `rustfmt --edition 2021` (without traversing
  child modules or re-staging files with unstaged edits), checks the staged
  blob when unstaged edits exist, and runs `cargo check --all-features`.
- `pre-push`: Runs `cargo clippy --all-features --all-targets -- -D warnings`
  and prints the first 40 lines of diagnostics on failure.

## Note

The pre-push hook uses Cargo on PATH first, with an optional `~/.cargo/env`
rustup fallback if Cargo is not on PATH and the file exists.
