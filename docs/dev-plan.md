# Development Plan

**Current milestone:** RVV 1.0 Vector Extension ([ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md) Phase 3)

**Status:** Current

**Authority:** Normative milestone contract for implementing the ratified RISC-V Vector 1.0 (`V`) extension as a built-in `IsaExtension` module under accepted [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md), constrained by accepted ADR-0001–0004. Source code and passing tests establish implemented behavior; completed milestone contracts—including Pluggable ISA & CSR Extension Architecture Phase 1 (`23d8ba6` / PR #277) and Phase 2 RVA23 Scalar Plugin Migration (`ffda2b1` / PR #278, `10b3e0d` / PR #279, PR #280), Real OpenSBI + Linux 6.12 Boot Verification (`7270a04` / PR #274), Linux Boot Fast-Path Optimization (`41dacd4` / PR #275), RVA23 Scalar Extensions (`9ff2530` / PR #271), and VirtIO-MMIO Block Device (`c9b16aa` / PR #270)—remain in Git history.

**Approved:** 2026-12-10. Owner selected RVV 1.0 (`V`) as the next milestone under accepted [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md) Phase 3 (deferring P-extension drafts).

## 1. Objective

Implement the ratified RISC-V Vector 1.0 (`V`, `ELEN = 64`, default `VLEN = 128`, configurable power-of-two `VLEN` in `128..=65536`) extension entirely as a self-contained built-in `IsaExtension` plugin (under `src/ext/`) mounted through the ADR-0005 composition seam on **both** `CompositionRoute::UnboundedNative` and `CompositionRoute::Bounded` (via the 2026-12-10 [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md#2026-12-10-amendment-bounded-resumable-vector-turns) bounded resumable vector turns amendment, `RVV_BOUNDED_MAX_GUEST_TRANSACTIONS_PER_TURN = 54`), while preserving 100% behavioral and performance parity on all existing scalar profiles (`rv64ima`, `rv64imac`, `rv64imafd`, `rv64imafdc`, `rva23-scalar`) and Linux 6.12 LTS boot.

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).

## 2. Scope and acceptance

| Item | Scope | Required observable proof |
| --- | --- | --- |
| V1. Bounded resumable host seam, `InstructionInProgress`, RVV state, 7 CSRs & `vsetvl*` | Implement the 2026-12-10 ADR-0004/ADR-0001/ADR-0005 bounded resumable vector turns contract: single composition-derived `TurnCompletionBound` (`18`/`33`/`54`), `StepOutcome::InstructionInProgress` + `Observation::Progress` (`ProgressRecord`), `ExtensionHost` element-commit / fault-only-first trap-capture / reversible-RAM & RAM-backed-`tohost` preflight, and `dcsr.step` / `DrainComplete` / Machine handling; implement `RvvExtension` (`misa.V = 1`, `ContextStatusClass::VectorVs`), `RvvState` (`v0..v31`, `vstart`, `vxsat`, `vxrm`, `vl`, `vtype`, `vlenb`), 7 routed CSRs (`0x008`, `0x009`, `0x00A`, `0x00F`, `0xC20`, `0xC21`, `0xC22`), and `vsetvli`/`vsetivli`/`vsetvl`. | Component and Machine tests prove: single composition-derived `TurnCompletionBound` (`18`/`33`/`54`) across oracle, TLM adapter, and C ABI; `ElementResumable` preserves completed active elements `[vstart..i)` across `InstructionInProgress` slices and traps (updating `vstart`, `mstatus.VS = Dirty`, disjoint `ProgressRecord`/`TrapRecord`/`CommitRecord`, zero duplicate effects, rolling back partial fields of segment `i`, excluding MMIO and RAM-backed `tohost`); `FaultOnlyFirst` traps at element `0`, shortens `vl` and retires at `i > 0` across slices, and quarantines on `UnknownCompletion`; all 7 CSRs obey `mstatus.VS == Off` gating, RO protection, WARL masking, and `vcsr` aliasing; `vsetvl*` obeys RVV 1.0 §6.1–6.3 including `vill`, `x0/x0` keep-vl, and atomic reset across `reset`/`fresh_reset`/`ndmreset`. |
| V2. Vector loads and stores | Unit-stride (including whole-register, mask, and fault-only-first `vle*ff`), strided, indexed (unordered/ordered), and segment (`nf = 2..8`) vector loads/stores using `ElementResumable` / `FaultOnlyFirst`. | Component and public ELF tests cover all addressing modes, Sv39 cross-page precise faults with `vstart = i` retry, segment field-`f > 0` rollback, MMIO non-reversible segment rejection, and `vle*ff` `vl` shortening. |
| V3. Vector integer, fixed-point, mask & permutation ops | Full RVV 1.0 integer ALU (`OPIVV/VI/VX`, `OPMVV/VX`), widening/narrowing, saturating/averaging fixed-point (`vxsat`/`vxrm`), mask logical/population/find-first/iota/vid, integer reductions, slides, gathers, compress, and whole-register moves. | Component and public ELF tests verify `vta`/`vma` policies, LMUL (`1/8..8`) legality and overlap traps, `vstart` handling, and cross-compiled RVV guest programs. |
| V4. Vector floating-point ops (`OPFVV/VF`) | Single- and double-precision (SEW=32/64) vector FP arithmetic, FMA, sqrt/rec7/rsqrt7, min/max, sign-injection, comparisons, conversions, reductions, and classify, reusing the existing IEEE-754 FP engine. | Component and public ELF tests verify dual `mstatus.FS` + `mstatus.VS` gating, sticky `fflags` accrual and `FS = Dirty` updates, dynamic `frm` validation, and NaN-boxing. |
| V5. Profile composition & full-stack regression | Optional CLI / `MachineConfig` RVV enablement, cross-compiled RVV 1.0 ELF suite, and Linux 6.12 RV64GC + RVA23-scalar parity verification. | `./scripts/check.sh`, public ELF RVV programs, and 5-run Linux 6.12 parity benchmark confirm zero scalar regression. |

## 3. Exclusions and future roadmap

Exclusions for this milestone:

- No P-extension drafts or vendor `custom-0..3` ISA implementations.
- No vector fast-path lowering in `src/core/fast.rs` in V1–V4 (vector instructions bail cleanly to single-step; scalar nucleus fast path remains untouched).
- No modification to existing scalar `IsaProfile` defaults or memory maps.

Retained directions for future milestones *(unscheduled, awaiting owner selection)*:

- **P-extension drafts & declarative `build.rs` opcode tables**: Versioned P-extension draft modules via ADR-0005.
- **RVA23S64 advanced privileged & paging (`PMP`, `Sv48`/`Sv57`, `H`)**.
- **DV ISSCMP / RVVI co-simulation interface**, **Multi-Hart SMP / pluggable bus topology**, and **JIT compilation**.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).
- Compliance and quality gates: `scripts/check.sh`, `scripts/test_capi_smoke.sh`, `scripts/run_elf_tests.sh`, `scripts/verify_linux_boot.sh`, `docs/verification/linux-boot.md`, `tests/repo_policy.rs`.
