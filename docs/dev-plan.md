# Development Plan

**Current milestone:** Architectural Hardening (P1-1..P1-5)

**Status:** Current

**Authority:** Normative milestone contract for structural hardening across module layering, dead-code removal, instruction-retirement unification, scalar fast-path single-sourcing, and page-walk/physical-permission parameterization, constrained by accepted ADR-0001–0005. Source code and passing tests establish implemented behavior; completed milestone contracts—including Single-Source Extension Fast-Path Refactor (`da29ef8` / PR #289, `66a9ffd` / PR #291, `78effb9` / PR #292), Platform Bus Extraction & ADR-0003 Layering Gate (P0-1) (`651c4b5` / PR #288), Extension Slow-Path Zero-Clone & Indexed Dispatch (P0-2) (`b58b418` / PR #287), Linux 6.12 + RVV 1.0 Real-OS Verification (`7573bd2` / PR #286), RVV 1.0 Vector Extension V1–V5 (`45832dd` / PR #285), Pluggable ISA & CSR Extension Architecture Phase 1 (`23d8ba6` / PR #277) and Phase 2 RVA23 Scalar Plugin Migration (`ffda2b1` / PR #278, `10b3e0d` / PR #279, `94e35c7` / PR #280), Real OpenSBI + Linux 6.12 Boot Verification (`7270a04` / PR #274), Linux Boot Fast-Path Optimization (`41dacd4` / PR #275), RVA23 Scalar Extensions (`9ff2530` / PR #271), and VirtIO-MMIO Block Device (`c9b16aa` / PR #270)—remain in Git history.

**Approved:** 2026-12-11. Hardens internal boundaries and eliminates duplication without changing external architectural semantics or regressing scalar throughput.

## 1. Objective

Eliminate upward module-layering inversions, dead legacy public surfaces, duplicated scalar/retirement logic, and hardcoded Sv39-only walk assumptions so future privileged extensions (`Sv48`/`Sv57`, `PMP`) and maintenance land on a clean, single-source foundation.

Specifically:

1. Move `IsaProfile` into `src/isa/profile.rs` and enforce downward-only layering in `tests/repo_policy.rs` so `isa`, `decode`, `csr`, `ext`, `execute`, and `core` never depend on `machine` or `executor`.
2. Remove dead/legacy public compatibility code (`RiscvCore.tlm_interface`, deprecated `CoreState` CSR mirrors, unused legacy `src/tlm/` and legacy `src/mmu/` translator/tlb/physical modules).
3. Consolidate instruction-retirement side effects in `RiscvCore::execute_instruction` (`src/core/mod.rs`) into a shared `commit_retire()` helper.
4. Unify base RV64I/M scalar semantics between `src/isa/rv64i/`, `src/isa/rv64m/`, and `src/core/fast.rs` via shared `#[inline(always)]` pure `eval` helpers with randomized A/B differential tests and zero scalar MIPS regression.
5. Parameterize page-table walk levels (`PagingMode`) and introduce a `check_physical(pa, access, priv)` physical-permission hook in `src/core/translation.rs`.

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).

## 2. Scope and acceptance

| Item | Scope | Required observable proof |
| --- | --- | --- |
| P1-5. `IsaProfile` extraction & layering policy gate | Move `IsaProfile` and its methods from `src/machine/mod.rs` to `src/isa/profile.rs` (re-exporting in `src/isa/mod.rs`, `src/machine/mod.rs`, and `src/lib.rs`); update internal `isa`/`decode`/`csr`/`ext`/`execute`/`core` imports; extend `adr_0003_module_dependency_direction` in `tests/repo_policy.rs` to forbid `crate::machine` and `crate::executor` in non-test `src/isa/`, `src/decode/`, `src/csr/`, `src/ext/`, `src/execute/`, and `src/core/`. | `scripts/check.sh` passes (`cargo fmt`, `cargo check`, `cargo clippy`, `cargo test` including `repo_policy`, `cargo doc`); all stage-6 mutation patches dry-run cleanly. |
| P1-4. Dead/legacy public code removal | Remove `RiscvCore.tlm_interface`, deprecated `CoreState` CSR mirror fields, unused legacy `src/tlm/` module, and legacy `src/mmu/translator.rs`, `src/mmu/tlb.rs`, and `src/mmu/physical.rs` (retaining only actively used `mmu` types/exports or migrating callers cleanly). | Workspace, C API, tests, benches, and examples build and pass `scripts/check.sh` with zero references to removed legacy modules/mirrors. |
| P1-3. `commit_retire()` extraction in `src/core/mod.rs` | Refactor `RiscvCore::execute_instruction` in `src/core/mod.rs` to extract a shared `commit_retire()` helper covering common PC/CSR/counter/observation retirement updates without changing architectural or observation semantics. | `scripts/check.sh` and stage-6 mutation tests pass with exact instruction/cycle/observation parity. |
| P1-1. Base RV64I/M single-source scalar helpers | Unify base RV64I and RV64M scalar arithmetic/shift/comparison/branch/mul/div semantics between `src/isa/rv64i/`, `src/isa/rv64m/`, and `src/core/fast.rs` via shared `#[inline(always)]` pure `eval` helpers, backed by randomized A/B differential tests. | `scripts/check.sh` passes; randomized A/B differential tests prove exact fast-vs-single-step parity; zero scalar MIPS regression. |
| P1-2. Parameterized `PagingMode` & `check_physical` hook | Parameterize page-table walk levels (`PagingMode`) and add a `check_physical(pa, access, priv)` physical-permission hook in `src/core/translation.rs`, preserving existing Sv39/Bare semantics and fault precedence. | `scripts/check.sh` passes including Sv39 translation and physical-fault tests; Linux boot verification passes cleanly. |

## 3. Exclusions and future roadmap

Exclusions for this milestone:

- **Full `Sv48`/`Sv57` CSR/`satp.MODE` enablement and full `PMP` CSR implementation**: P1-2 introduces the structural `PagingMode` and `check_physical` seams only; enabling `Sv48`/`Sv57` modes and `pmpcfg*`/`pmpaddr*` architectural enforcement remain separate future work.
- **RVV vector store elements-per-turn (`vs8r.v` 128 turns)** and **`HostMemory::BatchRam` for vector memory**: Kept outside this milestone.

Retained directions for future milestones *(unscheduled, awaiting owner selection)*:

- **P-extension drafts & declarative `build.rs` opcode tables**: Versioned P-extension draft modules via ADR-0005.
- **RVA23S64 advanced privileged & paging (`PMP`, `Sv48`/`Sv57`, `H`)**.
- **DV ISSCMP / RVVI co-simulation interface**, **Multi-Hart SMP / pluggable bus topology**, and **JIT compilation**.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).
- Compliance and quality gates: `scripts/check.sh`, `scripts/test_capi_smoke.sh`, `scripts/run_elf_tests.sh`, `scripts/verify_linux_boot.sh`, `docs/verification/linux-boot.md`, `tests/repo_policy.rs`.
