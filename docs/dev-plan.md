# Development Plan

**Current milestone:** Scalar F/D Floating-Point Fast Path

**Status:** Current

**Authority:** Normative milestone contract, constrained by accepted ADR-0001–0004. Source code and passing tests establish implemented behavior; completed prior contracts (including Compliance Expansion & Paged Fast Path, completed at commit `14899c3` / PRs #264–#266) remain in Git history.

**Approved:** 2026-12-08. Owner approved promoting scalar RV64F and RV64D (plus compressed Zcd) fast-path execution as the current milestone before Host Interrupts & Bidirectional Devices.

## 1. Objective and inherited profile

Extend the unobserved native batched fast path (`src/core/fast.rs`) to execute the complete scalar RV64F, RV64D, and compressed Zcd instruction set (both bare-metal and Sv39 paged) while preserving bit-exact IEEE 754-2008 arithmetic (`src/fpu/arith/`), NaN-boxing, `fcsr` rounding and exception-flag accrual, `mstatus.FS` legality and Dirty transitions, and zero regression on bare-metal integer throughput.

The inherited profile is unchanged and includes the completed Compliance Expansion & Paged Fast Path milestone (`14899c3`): RV64GC (`rv64imafdc`) default plus `rv64ima`, `rv64imac`, and `rv64imafd`; M, S, and U privilege modes; Sv39 translation with hardware A/D updates and an unobserved native Hart software TLB (`src/core/translation.rs`); Zalrsc/Zaamo atomics; Debug Specification 1.0 (`remote_bitbang`, program buffer, SBA); selectable native or TLM RAM transport (`--dmi`, `--quantum`, non-blocking AT); host-served UART and HTIF windows with device delay annotation; the append-only C ABI (`include/ruscv_sim.h`); expanded ACT4 (`348/348`) and bare-metal ELF (`107/107`) compliance suites (`scripts/a5/`, `scripts/run_elf_tests.sh`); and the 4096-slot PA-tagged basic-block cache with bare-metal and Sv39 paged batched execution (`src/core/fast.rs`).

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), and [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md). No ADR amendment or C ABI change is required.

## 2. Selected decisions

| Decision | Accepted selection |
| --- | --- |
| D1. Complete scalar F/D and Zcd fast-path lowering | Extend `FastOp` (using its existing 2-byte struct padding for `rs3` and `rm` so `size_of::<FastOp>()` remains 12 bytes) and `FastOpKind` with `Flw`, `Fld`, `Fsw`, `Fsd`, and `FpCompute` (covering all 58 scalar RV64F and RV64D computational, FMA, sign-injection, min/max, compare, classify, conversion, and GPR-transfer instructions plus compressed Zcd loads/stores via the existing `ZcaProfile::Zcd` decoder). Static reserved rounding modes (`rm` 5 or 6) are never lowered so single-step raises `IllegalInstruction`. |
| D2. Architectural legality, rounding, and `mstatus.FS` semantics | Check `fp_enabled = csr.has_fp() && (mstatus.FS != FS_OFF)` once per batch and guard every FP op before touching RAM, TLB, FPR, or `fcsr`, so a cached block bails cleanly to single-step if `mstatus.FS` is later cleared to Off (preserving illegal-instruction priority over address misalignment or page faults). Reuse the bit-exact `crate::fpu::arith::{single, double}` core via an out-of-line `#[inline(never)]` compute helper so bare-metal integer loop codegen stays compact. Validate dynamic `fcsr.frm` before writing state (bailing cleanly to single-step on illegal dynamic `frm`), NaN-box every 32-bit FPR write, enforce NaN-box checks on computational single-precision reads while keeping `FSW`/`FMV.X.W` raw transfers, clamp `x0` on GPR-writing FP ops, OR nonzero `FpFlags` into `fcsr.fflags`, and set `mstatus.FS = Dirty` if and only if at least one retired FP op wrote an FPR or accrued nonzero exception flags (`FCLASS`, `FSW`, `FSD`, `FMV.X.*`, and zero-flag integer-destination compares/converts leave `FS` unchanged). |
| D3. Memory, Sv39, and coherency parity for FP loads and stores | `Flw`, `Fld`, `Fsw`, and `Fsd` (including `C.FLD`, `C.FSD`, `C.FLDSP`, `C.FSDSP`) reuse the exact bare-metal and Sv39 TLB load/store paths (`load_ram_off!`, `store_ram_off!`, `finish_store!`): alignment is checked before translation, TLB misses/faults/non-RAM addresses bail cleanly before the op, and FP stores honor `track_writes` (LR/SC reservation invalidation), cached code-page SMC invalidation (including across virtual aliases), tracked page-table page invalidation, and physical `tohost` overlap detection. |
| D4. Public surfaces and C ABI | No CLI flag changes, no breaking Rust API changes, no C ABI changes (`include/ruscv_sim.h`), and no external dependencies. |

## 3. Sequenced units and acceptance

| Unit | Scope | Required observable proof |
| --- | --- | --- |
| U1. Scalar F/D and Zcd fast-path engine | Lower and execute all scalar RV64F, RV64D, and Zcd instructions inside `src/core/fast.rs` (bare-metal and Sv39 paged), keeping `FastOp` at 12 bytes and bare-metal integer hot loops unregressed. | `./scripts/check.sh` and `./scripts/test_capi_smoke.sh` pass; all 183 stage6 mutation patches dry-run cleanly. |
| U2. Semantic parity, white-box batch proofs, and benchmarks | Add fast-path vs single-step (`--log-commits`) parity tests (`tests/fast_path_parity.rs`) and `OwnedMachine::run_fast_batch` white-box tests (`src/machine/tests.rs`) covering F/D arithmetic, FMA, sqrt, min/max, sgnj, compare, classify, all conversions, moves, `FLW`/`FLD`/`FSW`/`FSD`/`C.FLD`/`C.FSD`, NaN-boxing, `mstatus.FS` Off traps on cached blocks, `mstatus.FS` Clean-to-Dirty vs unchanged rules, dynamic `frm` (valid and illegal), Sv39 paged FP loops, `FSD` `tohost` exit, and FP SMC; verify container `scripts/run_elf_tests.sh` (`107/107`) and interleaved release benchmarks. | All parity and white-box tests pass; release benchmarks demonstrate large speedups (multi-tens to 100+ MIPS) on FP-heavy loops (bare-metal and Sv39) with no bare-metal integer throughput regression vs `14899c3`. |

## 4. Exclusions and retained direction

Exclusions for this milestone:

- No host `f32`/`f64` hardware shortcuts that diverge from bit-exact `crate::fpu::arith` rounding, canonical NaN, or tininess-after-rounding semantics.
- No F/D CSR (`fflags`/`frm`/`fcsr`) instructions inside fast batches (CSR accesses continue stopping the batch cleanly for single-step).
- No changes to the C ABI layout (`include/ruscv_sim.h`), CLI flags, or ADR-0001–0004.

Retained direction for future milestones:

- **Host interrupts and bidirectional devices (SystemC VP and OS prerequisite)** *(unscheduled; planned next)*: Wire `Uart16550` RX FIFO / interrupts to PLIC and Machine console input (UART RX + HTIF `fromhost`), expose append-only C ABI external IRQ / PLIC source injection for SystemC peripherals (with bounded ADR-0003 and ADR-0004 amendments), and later add host-served CLINT/PLIC targets and device host-time suspension.
- **OS boot (OpenSBI and Linux shell)** *(unscheduled)*: Add DTB loading and boot register handoff (`a0` and `a1`), `Sstc`, and minimal storage (`virtio-mmio` or initramfs) to boot OpenSBI and Linux to an interactive shell.
- **Sv48 and Sv57 paging modes & RVA22 extensions** *(unscheduled)*: Generalize `satp.MODE` (`9` and `10`) and page-table walks from 3-level Sv39 to 4- and 5-level Sv48 and Sv57 (including 512 GiB and 256 TiB superpages), reconcile `MAX_GUEST_TRANSACTIONS_PER_TURN` (18 for Sv39 vs 21 for Sv48 and 24 for Sv57, or a configurable maximum paging mode) across TLM `TurnCompletionBound`, C ABI `bound_ticks`, and ADR-0004, plus PMP and Bitmanip (`Zba`, `Zbb`, `Zbc`, `Zbs`) and `Zicond`.
- **Phase 3 — JIT compilation** *(unscheduled)*: Compile hot pre-decoded basic blocks or traces to host native machine code on top of the scaled block cache and software TLB to push throughput beyond pure-Rust interpretation while preserving exact single-step fallback for traps, devices, debug mode, and observation.
- **Multi-Hart SMP** *(unscheduled)*: Multi-Hart scheduling, cross-Hart CLINT IPI (`MSIP`), shared reservation coherence, and cross-Hart `SFENCE.VMA` and SMC invalidation (with bounded ADR-0002, ADR-0003, and ADR-0004 amendments).

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md).
- FP and fast-path surfaces: `src/core/fast.rs`, `src/isa/fd/mod.rs`, `src/fpu/arith/mod.rs`, `src/core/mod.rs`, `tests/fast_path_parity.rs`, `src/machine/tests.rs`.
- Quality gate and policy: `scripts/check.sh`, `tests/repo_policy.rs`.
