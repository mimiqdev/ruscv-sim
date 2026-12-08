# Development Plan

**Current milestone:** Execution Performance Optimization (Phase 1 + Phase 2)

**Status:** Current

**Authority:** Normative milestone contract, constrained by accepted ADR-0001–0004. Source code and passing tests establish implemented behavior; completed prior contracts (including Device Delay Annotation, completed at commit `0f92d0e`) remain in Git history.

**Approved:** 2026-12-08. Owner approved promoting Phase 1 (structural overhead elimination) and Phase 2 (batched fast-path execution and pre-decoded basic-block caching) into the active development plan, with Phase 3 (JIT compilation) retained as future direction.

## 1. Objective and inherited profile

Increase guest execution throughput on the native route by roughly 100× over the pre-optimization release baseline (~1.3–1.7 MIPS on tight RV64 ALU and load/store loops without `--log-commits` or an attached debugger) without breaking any architectural, trap, observation, debug, C ABI, or SystemC/TLM contract.

The inherited profile is unchanged: RV64GC (`rv64imafdc`) default plus `rv64ima`, `rv64imac`, and `rv64imafd`; M/S/U privilege modes; Sv39 translation with hardware A/D updates; Zalrsc/Zaamo atomics; Debug Specification 1.0 (`remote_bitbang`, program buffer, SBA); selectable native or TLM RAM transport; direct memory (`--dmi`); temporal decoupling (`--quantum`); non-blocking AT transport; host-served UART and HTIF windows with device delay annotation; and the append-only C ABI (`include/ruscv_sim.h`).

All optimizations preserve the semantic boundaries established by [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), and [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md). In particular, [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md) §1 explicitly permits block execution to aggregate non-terminal progress when no observation subscriber is active while preserving exact architectural state, trap boundaries, interrupt sampling, and control facts.

## 2. Selected decisions

| Decision | Accepted selection |
| --- | --- |
| D1. Phase 1 — Structural overhead elimination | Remove per-instruction heap allocations, hash lookups, redundant locks, and redundant bookkeeping across the core and platform hot paths: (a) replace `CsrFile`'s `HashMap<u16, u64>` storage (`src/csr/mod.rs`) with flat register fields while keeping every CSR view, WARL mask, privilege check, and observation record identical; (b) eliminate unconditional per-instruction `CoreState::clone()` in `RiscvCore::execute_instruction` (`src/core/mod.rs`), preserving exact no-partial-effect fault semantics; (c) skip `self.data_mem.lock()` for instructions that perform no memory access; (d) gate `SimpleMemory`'s `CommittedWriteBookkeeping` interval updates (`src/memory/mod.rs`) so ordinary stores avoid `BTreeMap` work when no reservation snapshot has been taken; (e) avoid per-instruction RAM `tohost` polling in the native Runner (`src/executor/native.rs`) when no write touched the `tohost` span; (f) enable release LTO in `Cargo.toml`. |
| D2. Phase 2 — Batched native execution and pre-decoded block cache | Add an internal fast-path execution engine (`src/core/fast.rs`) invoked only when observation is disabled (`observe == false`), no debugger or single-step is active, no test hooks are installed, translation is inactive, and execution targets native RAM. Within a fast-path batch: (a) hold locks and lease admission once per batch (capped at 4096 instructions) instead of per instruction; (b) fetch and execute from a direct native RAM byte slice using a direct-mapped pre-decoded basic-block cache (covering RV64I/M and compressed Zca instructions via the existing decoders, invalidated on writes into cached 4 KiB code pages, external RAM writes, ISA profile change, or reset); (c) bound every batch strictly by the remaining turn budget, the next CLINT `mtimecmp` timer boundary (when `MTIE` is enabled), `tohost` store overlap, and any MMIO/CSR/trap/AMO/FP/WFI/system instruction, falling back cleanly to the exact single-step engine at any non-fast-path instruction or boundary. TLM/DMI/quantum keeps the adapter-owned direct-memory boundary (direct-memory D4) and benefits from Phase 1. |
| D3. Semantic parity | Every guest-visible outcome — exit code, final PC, `regs`, `fpr`, `fcsr`, `mcycle`, `minstret`, `mtime`, trap CSRs, reservations, UART output, HTIF events, signature bytes, and commit logs when `--log-commits` is enabled — must remain identical to the single-step path. `x0`, PC updates, address translation, privilege state, and memory side effects remain explicit. |
| D4. Public surfaces and C ABI | No CLI flag changes, no C ABI struct/layout/symbol changes (`include/ruscv_sim.h`), no breaking Rust API changes, and no external JIT crate dependencies. |

## 3. Sequenced units and acceptance

| Unit | Scope | Required observable proof |
| --- | --- | --- |
| U1. Phase 1 structural optimization | Flat `CsrFile`, clone-free fast instruction execution, lock-free non-memory instruction path, lazy `SimpleMemory` reservation bookkeeping, dirty-tracked `tohost` polling, release profile LTO. | Full `scripts/check.sh` passes with zero regressions across all unit, integration, C ABI, and repo-policy tests; measurable release speedup over the ~1.3–1.7 MIPS baseline. |
| U2. Phase 2 fast-path batching and block cache | Batched native execution loop (`src/machine/owned.rs`, `src/machine/mod.rs`, `src/executor/native.rs`), direct-slice fetch/load/store, direct-mapped pre-decoded basic-block cache with code-write and `FENCE.I` invalidation, timer/interrupt/budget boundary precision, and parity tests comparing fast-path vs single-step execution (including self-modifying code, timer interrupts, compressed instructions, traps, `tohost` exit, and Sv39). | Full `scripts/check.sh` passes; dedicated fast-path vs single-step parity and regression tests pass; release benchmark demonstrates ~100× throughput improvement (≥ 100 MIPS on tight ALU and LD/SD loops) on the native route without breaking functionality. |

## 4. Exclusions and retained direction

Exclusions for this milestone:

- No JIT compiler or host machine-code generation (no Cranelift, LLVM, or asmjit dependencies).
- No wall-clock speedup claims for non-DMI external SystemC/TLM `b_transport` callbacks (bounded by external target calls), `--log-commits` text I/O, or tiny CLI startup overhead.
- No changes to the C ABI layout (`include/ruscv_sim.h`), CLI flags, ISA profile definitions, or A10 oracle fixtures (`tools/a10/public-v1.json`).
- No relaxed architectural semantics: no skipped `x0` clamping, no stale self-modifying code, no delayed synchronous traps, and no missed timer interrupts.

Retained direction for future milestones:

- **Sv48 / Sv57 paging modes** *(unscheduled)*: Generalize `satp.MODE` (`9`/`10`) and page-table walks from 3-level Sv39 to 4/5-level Sv48/Sv57 (including 512 GiB / 256 TiB superpages), and reconcile the per-turn worst-case transaction bound (`MAX_GUEST_TRANSACTIONS_PER_TURN`: 18 for Sv39 vs 21 for Sv48 / 24 for Sv57, or a configurable maximum paging mode) across TLM `TurnCompletionBound`, C ABI `bound_ticks`, and ADR-0004.
- **Sv39 software TLB and paged fast-path execution** *(unscheduled; not necessarily the immediate next milestone)*: Add a Hart-owned software TLB for unobserved native execution (caching verified A/D-updated leaf PTEs with invalidation on `SFENCE.VMA`, `satp`, and `mstatus` translation-bit updates under ADR-0002, structured by `(vpn, ppn, page_shift, perm)` so future Sv48/Sv57 modes fit cleanly) and extend the Phase 2 batched fast path to S/U-mode paged workloads.
- **Scalar F/D floating-point fast-path coverage** *(unscheduled)*: Extend `FastOpKind` (and compressed FP loads/stores) to execute scalar RV64F/D instructions inside fast batches while preserving exact `fcsr` rounding/exception flags, NaN-boxing, and `mstatus.FS` dirty-state semantics.
- **Large-code-footprint block cache scaling** *(unscheduled)*: Tune or expand the `FastBlockCache` geometry (slot count, associativity, or block length beyond the current 1024-slot / 16-op direct-mapped table) when OS kernels or large code footprints exhibit measurable conflict misses.
- **Phase 3 — JIT compilation**: Compile hot pre-decoded basic blocks or traces to host native machine code (e.g., via a lightweight backend or Cranelift) on top of the Phase 2 block cache and invalidation boundaries to push throughput beyond pure-Rust interpretation (300×–1000×+) while preserving the exact single-step fallback for traps, devices, debug mode, and observation.
- Prior retained platform directions (device host-time suspension, SystemC-modeled interrupt lines, CLINT/PLIC host targets, host UART snapshot, HTIF `fromhost`/console input) remain deferred for their own contracts.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md).
- Core and platform hot paths: `src/core/mod.rs`, `src/csr/mod.rs`, `src/execute/mod.rs`, `src/memory/mod.rs`, `src/machine/mod.rs`, `src/machine/owned.rs`, `src/executor/native.rs`, `src/executor/bus.rs`.
- Quality gate and policy: `scripts/check.sh`, `tests/repo_policy.rs`.
