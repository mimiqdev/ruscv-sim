# AGENTS.md

`scripts/check.sh` is the full local gate; CI runs the same commands and `tests/repo_policy.rs` enforces the documentation and hygiene rules. Report any check you could not run.

- Source code and passing tests define implemented behavior. `docs/dev-plan.md` is the single current milestone contract; accepted ADRs live in `docs/architecture/decisions/`. When a request or document conflicts with them, stop and name the conflict instead of changing scope.
- Stay within the requested scope: no drive-by cleanup, backlog items or speculative features.
- A bug fix includes a regression test that fails without the fix.
- Passing component tests is not end-to-end support. State which level a change reaches: component, public ELF path, or ACT4.
- Keep `x0`, PC updates, address translation, privilege state and memory side effects explicit in instruction execution.
- Update user-facing documentation when CLI, configuration or observable behavior changes.
- Put isolated Cargo targets and review scratch on disk. RAM-backed temporary directories can fill during parallel builds. Reuse a worktree's build output for repeat checks.
- Work on a branch. Implementing a task authorizes commit, push, PR, independent read-only review and same-scope fixes. Merging, pushing to `main`, tags, releases, force-pushes, history rewrites and destructive cleanup need explicit approval. Questions and proposals do not authorize implementation.
