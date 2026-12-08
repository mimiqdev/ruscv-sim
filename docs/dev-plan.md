# Development Plan

**Current milestone:** Compliance Expansion & Paged Fast Path

**Status:** Current

**Authority:** Normative milestone contract, constrained by accepted ADR-0001–0004. Source code and passing tests establish implemented behavior; completed prior contracts (including Execution Performance Optimization Phase 1 + Phase 2, completed at commit `698da02` / PR #262) remain in Git history.

**Approved:** 2026-12-08. Owner approved rotating to a combined parallel-track milestone covering ACT4 compliance expansion (`U1`), a Hart-owned software TLB (`U2`), and Sv39 paged batched fast-path execution with block cache scaling (`U3`).

## 1. Objective and inherited profile

Expand architectural compliance verification beyond the frozen 51 RV64I non-trap ACT4 cases while extending the native batched fast path to Sv39 paged workloads via a Hart-owned software TLB and scaled basic-block cache, without relaxing any architectural, trap, observation, debug, C ABI, or SystemC/TLM contract.

The inherited profile is unchanged and includes the completed Phase 1 + Phase 2 native optimizations (`698da02`): RV64GC (`rv64imafdc`) default plus `rv64ima`, `rv64imac`, and `rv64imafd`; M, S, and U privilege modes; Sv39 translation with hardware A/D updates; Zalrsc/Zaamo atomics; Debug Specification 1.0 (`remote_bitbang`, program buffer, SBA); selectable native or TLM RAM transport; direct memory (`--dmi`); temporal decoupling (`--quantum`); non-blocking AT transport; host-served UART and HTIF windows with device delay annotation; the append-only C ABI (`include/ruscv_sim.h`); and unobserved bare-metal / M-mode batched native execution with pre-decoded basic-block caching (`src/core/fast.rs`).

All work preserves the semantic boundaries established by [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), and [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md). No ADR amendment is required for this milestone because software TLB caching and paged batching apply exclusively on the unobserved native path (`observe == false`), leaving observed and TLM physical walk transactions unchanged.

## 2. Selected decisions

| Decision | Accepted selection |
| --- | --- |
| D1. ACT4 compliance expansion (`U1`) | Expand the ACT4 and ELF compliance harness (`scripts/a5/`, `scripts/run_elf_tests.sh`) beyond the frozen 51 RV64I non-trap selection to cover RV64M, RV64A (Zalrsc and Zaamo), RV64F and RV64D, RV64C (Zca and Zcd), and trap / privilege / Sv39 cases under fail-closed accounting. Any single-step semantic defect exposed by the expanded corpus is fixed with a regression test before `U3` parity sign-off. |
| D2. Hart-owned software TLB (`U2`) | Add a Hart-owned software TLB (`src/core/translation.rs`, `src/core/mod.rs`, `src/csr/mod.rs`) used only when observation is disabled (`observe == false`) on the native RAM route; observed and TLM routes continue issuing explicit physical page-table walk transactions per ADR-0002. Entries are keyed by `(vpn, asid, priv, sum, mxr, access_kind)` and store `(ppn, page_shift, perm)` so future Sv48 and Sv57 modes reuse the same representation. Only verified leaf PTEs whose architectural A/D bits are already satisfied (`A=1` for fetch or load; `A=1` and `D=1` for store) are admitted after a standard walk. Invalidate deterministically on `SFENCE.VMA`, `satp` writes, `mstatus` translation-control writes (`SUM`, `MXR`, `MPRV`, `MPP`), reset, and competing RAM writes (tracked via RAM write generation or page-table page tracking). |
| D3. Sv39 paged fast path and block cache scaling (`U3`) | Extend `src/core/fast.rs` and `src/machine/mod.rs` so unobserved native Sv39 workloads (S-mode, U-mode, and M-mode `MPRV`) execute inside batched direct-RAM slices on software-TLB hits: translate instruction fetch once per 4 KiB page boundary and data loads/stores via the D-TLB, stopping cleanly at the exact pre-instruction boundary for the single-step walker on any TLB miss, A/D update needed, non-RAM target, misaligned access, page or access fault, or unsupported opcode. Scale `FastBlockCache` geometry (expanding beyond the current 1024-slot direct-mapped table and tuning physical-address block tagging/capacity) to reduce conflict misses on larger code footprints while keeping exact `FENCE.I` and 4 KiB code-page self-modifying-code invalidation (including across virtual aliases). |
| D4. Parallel track coordination and semantic parity | `U1` and `U2` touch disjoint surfaces and may proceed concurrently on separate branches or worktrees; `U3` integrates `U2` into `src/core/fast.rs` and proves full fast-path vs single-step (`--log-commits`) parity across synthetic Sv39/TLB/SMC/alias/superpage/fault regressions (`tests/fast_path_parity.rs`) and the expanded `U1` corpus. `x0`, PC updates, address translation, privilege state, and memory side effects remain explicit. |
| D5. Public surfaces and C ABI | No breaking CLI, Rust API, or C ABI (`include/ruscv_sim.h`) changes, no changes to `MAX_GUEST_TRANSACTIONS_PER_TURN`, and no external JIT crate dependencies. |

## 3. Sequenced units and acceptance

| Unit | Scope | Required observable proof |
| --- | --- | --- |
| U1. ACT4 compliance expansion | Expand ACT4 inventory, runner configuration, and ELF compliance checks (`scripts/a5/`, `scripts/run_elf_tests.sh`) across RV64IMAFDC and trap/privilege/Sv39 suites; fix any exposed single-step bugs with regression tests. | `scripts/check.sh` passes; expanded ACT4/ELF compliance runs pass with fail-closed accounting and zero regressions on existing suites. |
| U2. Hart-owned software TLB | Implement the unobserved native software TLB (`src/core/translation.rs`, `src/core/mod.rs`, `src/csr/mod.rs`) supporting 4 KiB, 2 MiB, and 1 GiB Sv39 pages, ASIDs, `SUM`/`MXR`/`MPRV`, A/D-bit admission rules, and exact invalidation on `SFENCE.VMA`, `satp`, `mstatus`, reset, and RAM writes. | `scripts/check.sh` passes; dedicated unit and integration tests verify TLB hit/miss equivalence, every invalidation trigger, and zero bypass when observation or TLM transport is active. |
| U3. Sv39 paged fast path and block cache scaling | Wire the software TLB into batched native execution (`src/core/fast.rs`, `src/machine/mod.rs`), scale `FastBlockCache` for larger code footprints, and verify paged SMC/alias/fault/interrupt parity (`tests/fast_path_parity.rs`). | `scripts/check.sh` and `scripts/test_capi_smoke.sh` pass; fast-path vs single-step parity holds across Sv39 regressions and the `U1` corpus; release benchmarks show multi-hundred-MIPS throughput on Sv39 paged loops without regressing bare-metal throughput. |

## 4. Exclusions and retained direction

Exclusions for this milestone:

- No Sv48 or Sv57 `satp.MODE` enablement or changes to `MAX_GUEST_TRANSACTIONS_PER_TURN`.
- No scalar F/D opcodes in `FastOpKind` (tracked separately below).
- No JIT compiler or host machine-code generation (no Cranelift, LLVM, or asmjit dependencies).
- No relaxation of TLM/DMI adapter boundaries (direct-memory D4) or C ABI layout (`include/ruscv_sim.h`).
- No relaxed architectural semantics: no stale TLB entries after `SFENCE.VMA`/`satp`/`mstatus`, no skipped A/D updates, no stale aliased SMC, and no delayed synchronous page or access faults.

Retained direction for future milestones:

- **Scalar F/D floating-point fast-path coverage** *(unscheduled)*: Extend `FastOpKind` (and compressed FP loads/stores) to execute scalar RV64F and RV64D instructions inside fast batches while preserving exact `fcsr` rounding and exception flags, NaN-boxing, and `mstatus.FS` dirty-state semantics.
- **Host interrupts and bidirectional devices (SystemC VP and OS prerequisite)** *(unscheduled)*: Expose SystemC/host IRQ lines, host-served CLINT and PLIC targets, UART RX interrupts, HTIF `fromhost` console input, and device host-time suspension via append-only C ABI extensions and bounded ADR-0003 and ADR-0004 amendments.
- **OS boot (OpenSBI and Linux shell)** *(unscheduled)*: Add DTB loading and boot register handoff (`a0` and `a1`), `Sstc`, and minimal storage (`virtio-mmio` or initramfs) to boot OpenSBI and Linux to an interactive shell.
- **Sv48 and Sv57 paging modes & RVA22 extensions** *(unscheduled)*: Generalize `satp.MODE` (`9` and `10`) and page-table walks from 3-level Sv39 to 4- and 5-level Sv48 and Sv57 (including 512 GiB and 256 TiB superpages), reconcile `MAX_GUEST_TRANSACTIONS_PER_TURN` (18 for Sv39 vs 21 for Sv48 and 24 for Sv57, or a configurable maximum paging mode) across TLM `TurnCompletionBound`, C ABI `bound_ticks`, and ADR-0004, plus PMP and Bitmanip (`Zba`, `Zbb`, `Zbc`, `Zbs`) and `Zicond`.
- **Phase 3 — JIT compilation** *(unscheduled)*: Compile hot pre-decoded basic blocks or traces to host native machine code on top of the scaled block cache and software TLB to push throughput beyond pure-Rust interpretation while preserving exact single-step fallback for traps, devices, debug mode, and observation.
- **Multi-Hart SMP** *(unscheduled)*: Multi-Hart scheduling, cross-Hart CLINT IPI (`MSIP`), shared reservation coherence, and cross-Hart `SFENCE.VMA` and SMC invalidation (with bounded ADR-0002, ADR-0003, and ADR-0004 amendments).

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md).
- Compliance and fast-path surfaces: `scripts/a5/`, `scripts/run_elf_tests.sh`, `src/core/translation.rs`, `src/core/fast.rs`, `src/core/mod.rs`, `src/csr/mod.rs`, `src/machine/mod.rs`, `tests/fast_path_parity.rs`.
- Quality gate and policy: `scripts/check.sh`, `tests/repo_policy.rs`.
