# Development Plan

**Current milestone:** Single-Source Extension Fast-Path Refactor

**Status:** Current

**Authority:** Normative milestone contract for unifying scalar extension fast-path execution under single-source `FastLoweredOp` semantics and executing non-memory ratified register extension ops directly in `run_fast_batch` through the single authoritative `HartExtensionHost`, constrained by accepted ADR-0001–0005 (including the 2026-12-10 ADR-0005 §2.4 clarification). Source code and passing tests establish implemented behavior; completed milestone contracts—including Platform Bus Extraction & ADR-0003 Layering Gate (P0-1) (`651c4b5` / PR #288), Extension Slow-Path Zero-Clone & Indexed Dispatch (P0-2) (`b58b418` / PR #287), Linux 6.12 + RVV 1.0 Real-OS Verification (`7573bd2` / PR #286), RVV 1.0 Vector Extension V1–V5 (`45832dd` / PR #285), Pluggable ISA & CSR Extension Architecture Phase 1 (`23d8ba6` / PR #277) and Phase 2 RVA23 Scalar Plugin Migration (`ffda2b1` / PR #278, `10b3e0d` / PR #279, `94e35c7` / PR #280), Real OpenSBI + Linux 6.12 Boot Verification (`7270a04` / PR #274), Linux Boot Fast-Path Optimization (`41dacd4` / PR #275), RVA23 Scalar Extensions (`9ff2530` / PR #271), and VirtIO-MMIO Block Device (`c9b16aa` / PR #270)—remain in Git history.

**Approved:** 2026-12-10. Opens `src/core/fast.rs` and amends [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md) §2.4 across F1 (PR 1: scalar single-source cleanup and structural anti-drift gates) and F2 (PR 2: in-batch register `ExtCall` execution).

## 1. Objective

Eliminate duplicate extension fast-path semantics and remove the slow-path exit penalty on ratified non-memory register extension instructions (such as RVV ALU/config ops during Linux 6.12 + RVV 1.0 execution) without duplicating execution semantics or slowing down scalar workloads.

Specifically:

1. Ensure every fast-lowered scalar extension instruction executes from one authoritative `FastLoweredOp` descriptor across both `run_fast_batch` and single-step (`src/core/ext_exec.rs`), removing dead unreachable Zfa/Zfhmin fast-path lowering arms and unused guard scaffolding from `src/core/fast.rs` while preserving the 12-byte `FastOp` layout.
2. Enforce structural anti-drift rules in `tests/repo_policy.rs` guaranteeing a single `ExtensionHost` implementation under `src/core/` and keeping `src/core/fast.rs` agnostic of concrete extension submodules.
3. Accelerate non-memory ratified register extension instructions inside `run_fast_batch` via in-batch `ExtCall` using the single `HartExtensionHost` with `HostMemory::Denied`, in-place undo, and exact pre-instruction bail-out to single-step.

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).

## 2. Scope and acceptance

| Item | Scope | Required observable proof |
| --- | --- | --- |
| F1. ADR-0005 §2.4 amendment, scalar single-source cleanup, and anti-drift policy gates (PR 1) | Clarify optional scalar lowering vs in-batch authoritative extension execution in ADR-0005 §2.4; unify `FastLoweredOp::apply` / `eval_compact` across `src/ext/mod.rs`, `src/core/ext_exec.rs`, `src/core/fast.rs`, and the fast-lowered scalar modules (`zicond`, `zba`, `zbb`, `zbs`, `zcb`, `zimop`, `zcmop`); remove unreachable Zfa/Zfhmin lowering arms in `src/core/fast.rs` and unused `FastExecutionGuard` scaffolding; add `tests/repo_policy.rs` gates for a single `ExtensionHost` impl in non-test `src/core/` and zero concrete extension submodule references in non-test `src/core/fast.rs`. | `std::mem::size_of::<FastOp>() == 12`; `scripts/check.sh` passes (`cargo fmt`, `cargo check`, `cargo clippy`, `cargo test` including `repo_policy` and all Zfa/Zfhmin/RVA23 parity tests); all 183 stage-6 mutation patches dry-run cleanly. |
| F2. In-batch register `ExtCall` via `HartExtensionHost` (`HostMemory::Denied`) (PR 2) | Admit non-memory ratified register extension ops in `run_fast_batch` through an `ExtCall` slot invoking the single authoritative `HartExtensionHost` + `ext.execute()` with `HostMemory::Denied`, in-place undo on rollback, and exact pre-instruction bail-out on any trap, `FS`/`VS` Off, memory access, or failure. | Exhaustive fast-vs-single-step A/B differential and bail-out tests pass; RVV Linux 6.12 boot (`scripts/verify_linux_boot.sh` `[5/5]`) completes in `<= 3.5 s` wall time with exact cycle parity and zero scalar boot regression. |

## 3. Exclusions and future roadmap

Exclusions for this milestone:

- **PR 3 (`HostMemory::BatchRam` for vector memory)**: Deferred; vector load/store instructions continue to bail to single-step during this milestone.
- **ADR-0004 vector store elements-per-turn (`vs8r.v` 128 turns)**: Kept as a separate architectural topic outside this milestone.

Retained directions for future milestones *(unscheduled, awaiting owner selection)*:

- **P-extension drafts & declarative `build.rs` opcode tables**: Versioned P-extension draft modules via ADR-0005.
- **RVA23S64 advanced privileged & paging (`PMP`, `Sv48`/`Sv57`, `H`)**.
- **DV ISSCMP / RVVI co-simulation interface**, **Multi-Hart SMP / pluggable bus topology**, and **JIT compilation**.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).
- Compliance and quality gates: `scripts/check.sh`, `scripts/test_capi_smoke.sh`, `scripts/run_elf_tests.sh`, `scripts/verify_linux_boot.sh`, `docs/verification/linux-boot.md`, `tests/repo_policy.rs`.
