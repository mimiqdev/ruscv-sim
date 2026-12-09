# Development Plan

**Current milestone:** Post-RVA23 Scalar Housekeeping & Next-Milestone Selection

**Status:** Current

**Authority:** Normative baseline record between feature milestones, constrained by accepted ADR-0001–0004 (including the 2026-12-08 OS Boot / VirtIO-blk and 2026-12-09 RVA23 scalar amendments). Source code and passing tests establish implemented behavior; completed milestone contracts—including RVA23 Scalar Extensions (`9ff2530` / PR #271), VirtIO-MMIO Block Device (`c9b16aa` / PR #270), and OS Boot (`cdfc108` / PR #269)—remain in Git history.

**Approved:** 2026-12-09. Owner merged RVA23 Scalar Extensions (`9ff2530`) and approved a behavior-preserving housekeeping pass (docs refresh, warning cleanup, core/peripheral modularization, and redundant code/comment reduction) before selecting the next feature milestone.

## 1. Objective and completed baseline

Maintain the completed RVA23 Scalar baseline (`9ff2530`) in a clean, modular, warning-free state ahead of the next scheduled milestone:

- **ISA profiles**: RV64GC (`rv64imafdc`, default) plus `rv64ima`, `rv64imac`, `rv64imafd`, and opt-in `rva23-scalar` (`Zba`, `Zbb`, `Zbs`, `Zicond`, `Zcb`, `Zfa`, `Zfhmin`, `Zicbom`, `Zicboz`, `Zicbop`/`Zic64b`, `Zimop`, `Zcmop`, `Zawrs`, `Zihintpause`, `Zihintntl`, `Zicclsm`).
- **Privileged & execution**: M/S/U modes, writable `medeleg` (`0xB3FF`) / `mideleg` (`0x222`), `mcounteren`/`scounteren` (`0x7`), read-only-zero `mcountinhibit`, `Sstc` (`menvcfg.STCE`, `stimecmp`), Sv39 translation with hardware A/D updates and unobserved native Hart software TLB, Zalrsc/Zaamo atomics, and the 4096-slot PA-tagged fast-path basic-block cache (`src/core/fast.rs`, `src/core/fast_fp.rs`).
- **Platform, devices, debug, and co-simulation**: CLINT (`0x0200_0000`), PLIC 1.0.0 (`0x0C00_0000`, sources `1..=31`), NS16550A UART (`0x1000_0000`, PLIC 10, `--console`), VirtIO-MMIO v2 `virtio-blk` (`0x1000_1000`, PLIC 8, `--disk`/`--disk-ro`), SiFive Test Finisher syscon (`0x0010_0000`), HTIF (`0x4000_8000` + `fromhost`), configurable RAM / boot blobs / raw loader / `a0`/`a1` handoff, Debug Spec 1.0 (`--rbb-port`, program buffer, SBA), selectable native or TLM RAM/device transport (`--dmi`, `--quantum`, non-blocking AT, per-profile `TurnCompletionBound` `18` vs `33`), and the append-only C ABI (`include/ruscv_sim.h`).

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), and [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md).

## 2. Housekeeping scope and acceptance

| Item | Scope | Required observable proof |
| --- | --- | --- |
| H1. Documentation sync | Refresh `README.md` overview/tree and close out RVA23 Scalar in `docs/dev-plan.md`. | `tests/repo_policy.rs` passes with zero broken links or missing paths. |
| H2. Zero compiler warnings | Gate `capi`-only `MachineTurn::wake_blocked` and `OwnedMachine` time helpers behind `#[cfg(feature = "capi")]` / `#[cfg(any(test, feature = "capi"))]`. | `cargo check --all-targets` and `cargo check --features capi --all-targets` emit zero warnings. |
| H3. Core/peripheral modularization & code/comment reduction | Extract `src/core/rva23_mem.rs`, `src/core/fast_fp.rs`, and `src/peripherals/virtio_blk_tests.rs`; deduplicate error-mapping, retirement, FP, RV64M/A/I, and fast-path ALU boilerplate; remove decorative banners and narrating comments without changing observable behavior. | `./scripts/check.sh`, `./scripts/test_capi_smoke.sh`, and all 183 `scripts/debug/stage6-mutations/*.patch` dry-runs (`git apply --check` and GNU `patch --batch --fuzz=0 -p1 --dry-run`) pass with zero regressions. |

## 3. Exclusions and next-milestone directions

Exclusions for this housekeeping pass:

- No ISA, CSR, memory-map, CLI, or C ABI behavioral changes.
- No deletion of remote/local branches without explicit owner approval.
- No new feature milestones started until selected by the owner.

Retained directions for future milestones *(unscheduled, awaiting owner selection)*:

- **RVV 1.0 vector engine (`V`, `Zvfhmin`, `Zvbb`)**: Full RVV 1.0 architectural state (`VLEN >= 128`, 32 vector registers, `mstatus.VS`, `vtype`/`vl`/`vstart`/`vcsr`), vector arithmetic/mask/reduction/permutation, and precise-exception vector loads/stores across native and TLM routes to complete RVA23U64.
- **Additional `virtio-mmio` devices**: Optional `virtio-rng`, `virtio-console`, and `virtio-net` sharing a common VirtIO-MMIO v2 slot/PLIC framework.
- **Phase 3 — JIT compilation**: Compile hot pre-decoded basic blocks or traces to host native machine code on top of the 4096-slot block cache and software TLB while preserving exact single-step fallback.
- **RVA23S64 advanced privileged & paging (`PMP`, `Sv48`/`Sv57`, `H`)**: Real PMP enforcement, 4- and 5-level Sv48/Sv57 page-table walks and software TLB, `Svpbmt`/`Svinval`/`Svnapot`/`Sscofpmf`/`Supm`, and Hypervisor (`H`).
- **Host-served CLINT/PLIC targets, device host-time suspension, and Multi-Hart SMP**: External SystemC CLINT/PLIC service, suspending device callbacks, and multi-Hart scheduling with cross-Hart CLINT IPI (`MSIP`), shared reservation coherence, and cross-Hart `SFENCE.VMA`/SMC invalidation.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md).
- Compliance and quality gates: `scripts/check.sh`, `scripts/test_capi_smoke.sh`, `scripts/run_elf_tests.sh`, `tests/repo_policy.rs`.
