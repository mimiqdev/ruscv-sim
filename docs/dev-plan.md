# Development Plan

**Current milestone:** Pluggable ISA & CSR Extension Architecture ([ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md) Implementation)

**Status:** Current

**Authority:** Normative milestone contract for implementing the pluggable ISA decode overlay, table-driven CSR routing, and fast-path eligibility boundaries defined in [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md), constrained by accepted ADR-0001–0004. Source code and passing tests establish implemented behavior; completed milestone contracts—including Real OpenSBI + Linux 6.12 Boot Verification & Issue Cleanup (`7270a04` / PR #274), Linux Boot Fast-Path Optimization (`41dacd4` / PR #275), RVA23 Scalar Extensions (`9ff2530` / PR #271), VirtIO-MMIO Block Device (`c9b16aa` / PR #270), OS Boot (`cdfc108` / PR #269), and Post-RVA23 Housekeeping (`f182c82` / PR #272, `8b45b54` / PR #273)—remain in Git history.

**Approved:** Pending owner acceptance of [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md) (owner selected Pluggable ISA/CSR as the next milestone on 2026-12-09).

## 1. Objective

Refactor the Hart's monolithic decode (`src/decode/mod.rs`), CSR (`src/csr/mod.rs`), and instruction dispatch (`src/execute/mod.rs`, `src/core/mod.rs`) seams into the composable, conflict-checked architecture specified by [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md) so future standard extensions (RVV 1.0, RVA23S64, versioned P-extension drafts) and chip-specific `custom-0..3` extensions plug in cleanly without editing core match trees or drifting from `src/core/fast.rs`, while preserving 100% behavioral and performance parity on all existing standard profiles and Linux 6.12 LTS boot (~117–122 MIPS).

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).

## 2. Scope and acceptance

| Item | Scope | Required observable proof |
| --- | --- | --- |
| E1. Composable extension registry & decode overlay | Split `src/decode/mod.rs` into a zero-overhead standard primary decoder plus a registered extension decode overlay with composition-time `(mask, match)` and CSR disjointness validation (rejecting base-profile shadowing and pairwise collisions deterministically). | Component and Machine tests prove disjoint registration succeeds and all four conflict classes (base opcode, base CSR, pairwise opcode overlap, pairwise CSR collision) fail deterministically at composition time. |
| E2. Table-driven CSR routing & custom CSR banks | Split `src/csr/mod.rs` into the ratified standard CSR core and a routed 12-bit CSR registry with centralized architectural privilege (`addr[9:8]`) and read-only (`addr[11:10] == 0b11`) enforcement prior to bank dispatch, structured side-effect flags, and uniform `CsrAccess` observation. | Component and public ELF tests prove centralized privilege/RO rejection fires before bank invocation, custom WARL/enable rules work, and side-effect flags coherently invalidate `SoftwareTlb` / `FastBlockCache`. |
| E3. Single-source extension execution & per-Hart state lifecycle | Wire extension execution through the Hart's ADR-0001 staged transition boundary and ADR-0002 physical access boundary, with per-Hart extension state (reset, trap/failure rollback, optional `mstatus.XS`/`SD` tracking) and complete commit/trap observation records. | Public ELF tests with a test-only reference extension (custom instruction + custom CSR bank + per-Hart state) prove exact fast-vs-single-step parity, complete `CommitRecord`/`TrapRecord`/`CsrAccess` facts, zero partial state leak on trap, and atomic reset. |
| E4. Fast-path eligibility boundary & throughput parity | Enforce [ADR-0005 §2.4](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md#24-strict-fast-path-fastrs-and-future-jit-eligibility-boundary): all custom/draft extensions, CSRs, traps, and privileged/atomic ops bail cleanly to single-step while standard basic blocks retain full fast-path speed and coherent invalidation. | `./scripts/check.sh`, `./scripts/test_capi_smoke.sh`, all 183 stage6 mutation dry-runs, and `./scripts/verify_linux_boot.sh --require-ext4` pass with exact cycle counts and no regression on interleaved RV64GC / RVA23 Linux 6.12 boot timing. |
| E5. Retire legacy `ruscv-macros` prototype & document authoring seam | Remove unused legacy `ruscv-macros` code/re-exports per [ADR-0005 §2.5](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md#25-data-driven-code-generation-and-retirement-of-ruscv-macros) and document the extension/CSR registration contract and declarative `build.rs` policy for contributors. | Clean workspace build (`cargo check --all-targets`, `--features capi`), `tests/repo_policy.rs` passing, and up-to-date user/developer docs. |

## 3. Exclusions and future roadmap

Exclusions for this milestone:

- No concrete RVV 1.0, RVA23S64 (`PMP`/`Sv48`/`Sv57`/`H`), P-extension draft, or vendor-proprietary ISA implementations (only a test-only reference extension for verification).
- No C ABI / RVVI surface changes, SystemC transport changes, or bus/interconnect topology changes.
- No custom or draft extension execution inside `src/core/fast.rs` (all custom/draft instructions bail to single-step).
- No modification to existing standard `IsaProfile` defaults, memory maps, or CLI flags for standard profiles.

Retained directions for future milestones *(unscheduled, awaiting owner selection)*:

- **DV ISSCMP / RVVI co-simulation interface**: Wrap existing `src/capi/` and `src/core/observation.rs` into a standard RVVI-style lockstep verification surface (per-commit state snapshot export, exact retirement-point async interrupt/event injection, and volatile MMIO/CSR read-value override from RTL).
- **Pluggable multi-view bus topology, per-Hart/domain reset state machine, and Multi-Hart SMP**: Upgrade `src/machine/` and `src/executor/bus.rs` from a fixed single-cluster bus to pluggable Initiator/Target address maps (distinct AP / MCU / NPU DMA views), per-Hart/per-domain reset and power-on sequencing ("MCU brings up AP, AP brings up NPU"), external host-served CLINT/PLIC targets, suspending device callbacks, and Multi-Hart SMP (cross-Hart CLINT IPI `MSIP`, shared reservation coherence, and cross-Hart `SFENCE.VMA`/SMC invalidation).
- **Heterogeneous multi-ISA / multi-XLEN co-simulation**: Factor Hart instantiation into a multi-ISA/multi-XLEN factory supporting RV64 AP + RV32/custom MCU in one process, composed with third-party SystemC NPU/Tensix models over the existing SystemC/TLM-2.0 bridge.
- **RVV 1.0 vector engine (`V`, `Zvfhmin`, `Zvbb`)**: Full RVV 1.0 architectural state (`VLEN >= 128`, 32 vector registers, `mstatus.VS`, `vtype`/`vl`/`vstart`/`vcsr`), vector arithmetic/mask/reduction/permutation, and precise-exception vector loads/stores mounted through the ADR-0005 extension architecture to complete RVA23U64.
- **RVA23S64 advanced privileged & paging (`PMP`, `Sv48`/`Sv57`, `H`)**: Real PMP enforcement, 4- and 5-level `Sv48`/`Sv57` page-table walks and software TLB, `Svpbmt`/`Svinval`/`Svnapot`/`Sscofpmf`/`Supm`, and Hypervisor (`H`).
- **Draft & vendor extensions via declarative tables + `build.rs`**: Versioned P-extension draft variants and chip-specific `custom-0..3` extensions generated from declarative opcode/CSR tables into pluggable ADR-0005 modules.
- **Additional `virtio-mmio` devices**: Optional `virtio-rng`, `virtio-console`, and `virtio-net` sharing the existing VirtIO-MMIO v2 slot/PLIC framework.
- **Phase 3 — JIT compilation**: Compile hot frozen standard basic blocks or traces to host native machine code on top of the 4096-slot block cache and software TLB while preserving exact single-step fallback under [ADR-0005 §2.4](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md#24-strict-fast-path-fastrs-and-future-jit-eligibility-boundary).
- **ACT4 compliance suite CI integration (optional)**: Add a scheduled/manual GitHub Actions workflow running pinned ACT4 4.0.0 suites against RV64GC and RVA23 profiles.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).
- Compliance and quality gates: `scripts/check.sh`, `scripts/test_capi_smoke.sh`, `scripts/run_elf_tests.sh`, `scripts/verify_linux_boot.sh`, `docs/verification/linux-boot.md`, `tests/repo_policy.rs`.
