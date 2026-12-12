# Development Plan

**Current milestone:** Architectural Hardening Wave 2 (W2-1..W2-6)

**Status:** Current

**Authority:** Normative milestone contract for Wave 2 structural hardening across docs/ADR closeout, bounded Sv39 A/D updates, precise extension RAM-store invalidation, `blocking` layering gate closure, single-step retirement unification, and decoupling extension state from `CsrFile`, constrained by accepted ADR-0001–0005. Source code and passing tests establish implemented behavior; completed milestone contracts—including Architectural Hardening (P1-1..P1-5) (P1-5 `d6cb94c` / PR #293, P1-2 `d40bc9f` / PR #294, P1-1 `92f8314` / PR #295, P1-4 `36fc77c` / PR #296, P1-3 `d1c3b5e` / PR #297), Single-Source Extension Fast-Path Refactor (`da29ef8` / PR #289, `66a9ffd` / PR #291, `78effb9` / PR #292), Platform Bus Extraction & ADR-0003 Layering Gate (P0-1) (`651c4b5` / PR #288), Extension Slow-Path Zero-Clone & Indexed Dispatch (P0-2) (`b58b418` / PR #287), Linux 6.12 + RVV 1.0 Real-OS Verification (`7573bd2` / PR #286), RVV 1.0 Vector Extension V1–V5 (`45832dd` / PR #285), Pluggable ISA & CSR Extension Architecture Phase 1 (`23d8ba6` / PR #277) and Phase 2 RVA23 Scalar Plugin Migration (`ffda2b1` / PR #278, `10b3e0d` / PR #279, `94e35c7` / PR #280), Real OpenSBI + Linux 6.12 Boot Verification (`7270a04` / PR #274), Linux Boot Fast-Path Optimization (`41dacd4` / PR #275), RVA23 Scalar Extensions (`9ff2530` / PR #271), and VirtIO-MMIO Block Device (`c9b16aa` / PR #270)—remain in Git history.

**Approved:** 2026-12-12. Closes Wave 1 ADR/plan drift and hardens bounded-turn guarantees, cache-invalidation precision, downward module layering, single-step retirement unity, and Hart extension-state ownership without changing external architectural semantics.

## 1. Objective

Close remaining architectural hardening gaps exposed after Wave 1: reconcile stale ADR-0004/0005 text, cap Sv39 leaf A/D update retries so turn-completion bounds hold unconditionally, narrow coarse extension RAM-store flushes, close the `blocking` layering gap, unify all single-step retirement paths, and decouple extension state ownership from `CsrFile`.

Specifically:

1. **W2-1 (Docs/ADR closeout):** Rotate `docs/dev-plan.md`, reconcile stale Phase-1 resumable-vector rejection wording in ADR-0005 with the 2026-12-10 bounded resumable vector amendment, and record the ADR-0004 single-attempt A/D update cap (`SimulatorFailureKind::HostBackend` on contention or SC failure).
2. **W2-2 (Bounded A/D update cap):** Cap Sv39/paging step-9 leaf A/D update in `src/core/translation.rs` to 1 walk-private LR/SC attempt (0 retries) so a failing external target or concurrent PTE mutation returns `SimulatorFailureKind::HostBackend` instead of spinning unboundedly or violating the 18/33/54 turn-completion bounds, backed by a regression test.
3. **W2-3 (Precise invalidation for extension RAM stores):** Replace coarse whole-TLB and whole-block-cache flushes on `wrote_ram` and in-progress resumable vector turns in `src/core/ext_exec.rs` with precise page/block tracking (retaining full flushes on rollback or `UnknownCompletion`), verified with SMC and page-table-write tests.
4. **W2-4 (`blocking` layering gate closure):** Point `src/blocking/mod.rs` and `src/blocking/adapter.rs` to `crate::isa::IsaProfile` (removing transitive `ext`/`platform` → `blocking` → `machine` imports) and include `src/blocking/` in `adr_0003_module_dependency_direction` in `tests/repo_policy.rs`.
5. **W2-5 (Single-step retirement unification):** Route all single-step retirement paths (`commit_retire`, `finish_rva23_retire`, and extension retirement in `src/core/ext_exec.rs`) through one shared helper so counters, invalidations, observations, and verbose logging cannot drift.
6. **W2-6 (Decouple extension state from `CsrFile`):** Move extension state ownership from `CsrFile` to the Hart (`RiscvCore` / `CoreState` boundary), breaking the `csr` ↔ `ext` cycle and eliminating RVV register-file deep copies on CSR/AMO/FP/trap paths.

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).

## 2. Scope and acceptance

| Item | Scope | Required observable proof |
| --- | --- | --- |
| W2-1. Docs/ADR closeout | Rotate `docs/dev-plan.md` from P1-1..P1-5 to Wave 2; reconcile stale Phase-1 `ElementResumable`/`FaultOnlyFirst` rejection wording in [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md) with the 2026-12-10 amendment; add the 2026-12-12 single-attempt A/D update amendment to [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md). | `cargo test --test repo_policy` passes and only the 3 doc files are modified. |
| W2-2. Bounded A/D update cap | Cap step-9 leaf A/D update in `src/core/translation.rs` to 1 walk-private LR/SC attempt (0 retries), returning `SimulatorFailureKind::HostBackend` immediately on SC failure or PTE mismatch between walk read and LR, preserving the 18/33/54 turn-completion bounds. | `scripts/check.sh` passes including a new regression test proving immediate `HostBackend` failure and bounded transaction count on SC failure / PTE contention. |
| W2-3. Precise invalidation for extension RAM stores | Replace whole-TLB and whole-block-cache flushes on `wrote_ram` and `InstructionInProgress` turns in `src/core/ext_exec.rs` with precise page/block tracking while preserving full flushes on rollback or `UnknownCompletion`. | `scripts/check.sh` passes including SMC and page-table-write tests verifying precise invalidation across extension stores and resumable vector slices. |
| W2-4. `blocking` layering gate closure | Update `src/blocking/mod.rs` and `src/blocking/adapter.rs` to import `crate::isa::IsaProfile` (eliminating `blocking` → `machine` imports) and add `src/blocking/` to `adr_0003_module_dependency_direction` in `tests/repo_policy.rs`. | `scripts/check.sh` passes with `adr_0003_module_dependency_direction` enforcing downward layering on `src/blocking/`. |
| W2-5. Single-step retirement unification | Unify `commit_retire` (`src/core/mod.rs`), `finish_rva23_retire` (`src/core/rva23_mem.rs`), and extension retirement (`src/core/ext_exec.rs`) behind one shared retirement helper for counters, invalidations, observations, and verbose logging. | `scripts/check.sh` and stage-6 mutation tests pass with exact instruction, cycle, invalidation, and observation parity across scalar, RVA23-mem, and extension single-step paths. |
| W2-6. Decouple extension state from `CsrFile` | Move extension state ownership out of `CsrFile` (`src/csr/mod.rs`) to the Hart (`RiscvCore` / `CoreState` boundary), breaking the `csr` ↔ `ext` dependency cycle and removing RVV register-file deep copies on CSR/AMO/FP/trap paths. | `scripts/check.sh` and Linux RVV verification pass with zero `csr` → `ext` state ownership and zero `CsrFile::clone` RVV register-file deep copies on scalar/trap paths. |

## 3. Exclusions and future roadmap

Exclusions for this milestone:

- **Full `Sv48`/`Sv57` CSR/`satp.MODE` enablement and full `PMP` CSR implementation**: Remains outside this milestone.
- **Multi-Hart SMP, P-extension drafts, DV ISSCMP/RVVI, and JIT compilation**: Remain outside this milestone.

Retained directions for future milestones *(unscheduled, awaiting owner selection)*:

- **P-extension drafts & declarative `build.rs` opcode tables**: Versioned P-extension draft modules via ADR-0005.
- **RVA23S64 advanced privileged & paging (`PMP`, `Sv48`/`Sv57`, `H`)**.
- **DV ISSCMP / RVVI co-simulation interface**, **Multi-Hart SMP / pluggable bus topology**, and **JIT compilation**.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).
- Compliance and quality gates: `scripts/check.sh`, `scripts/test_capi_smoke.sh`, `scripts/run_elf_tests.sh`, `scripts/verify_linux_boot.sh`, `docs/verification/linux-boot.md`, `tests/repo_policy.rs`.
