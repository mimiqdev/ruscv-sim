# Development Plan

**Current milestone:** Real OpenSBI + Linux End-to-End Boot Verification & Open Issue Cleanup

**Status:** Current

**Authority:** Normative milestone contract for real upstream OpenSBI/Linux end-to-end verification and open-issue cleanup (`#207`, `#238`, `#256`), constrained by accepted ADR-0001–0004. Source code and passing tests establish implemented behavior; completed milestone contracts—including RVA23 Scalar Extensions (`9ff2530` / PR #271), VirtIO-MMIO Block Device (`c9b16aa` / PR #270), OS Boot (`cdfc108` / PR #269), and Post-RVA23 Housekeeping (`f182c82` / PR #272, `8b45b54` / PR #273)—remain in Git history.

**Approved:** 2026-12-09. Owner selected real OpenSBI + Linux end-to-end boot verification together with closing the three open maintenance issues (`#207`, `#238`, `#256`) ahead of the next major ISA/system feature milestone.

## 1. Objective

Prove that the completed OS Boot, VirtIO-MMIO block device, and RVA23 scalar baselines boot real upstream OpenSBI (`v1.9`) and Linux (`6.12 LTS`, `riscv64`) end-to-end into interactive userspace with persistent VirtIO-blk storage, ship reproducible platform DTS files and a pinned verification harness without checking large binaries into Git, and close the three open issues (`#207`, `#238`, `#256`) with focused regressions.

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), and [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md).

## 2. Scope and acceptance

| Item | Scope | Required observable proof |
| --- | --- | --- |
| O1. Canonical platform DTS & Linux boot harness | Add warning-free `docs/platforms/ruscv-virt.dts` and `docs/platforms/ruscv-virt-rva23.dts` (1 GHz timebase matching `TickPeriod::DEFAULT`), reproducible SHA-256-pinned `scripts/verify_linux_boot.sh` with per-boot wall-clock timing/MIPS reporting, and `docs/verification/linux-boot.md` (linked from `README.md` / `README-zh.md`). | `./scripts/verify_linux_boot.sh --require-ext4` passes: (a) OpenSBI v1.9 native == `--transport tlm --dmi` exact cycle parity, (b) RV64GC Linux 6.12 LTS + VirtIO-blk raw R/W persistence + `/proc/interrupts` (`riscv-timer`, PLIC 10, PLIC 8), (c) `--isa rva23-scalar` Linux 6.12 LTS OpenSBI/`/proc/cpuinfo` extension visibility + standalone interactive TTY output, and (d) ext4 mount + cold-reboot persistence. |
| O2. Fix issue `#207` (`run_grant_inner` `mtime` rewind accounting) | Separate the monotonic Platform/Machine scheduling virtual-time cursor (`virtual_time_bias` in `src/executor/bus.rs`) from guest/debug CLINT `mtime` stores so grant admission, `committed_end_fs`, `consumed_fs`, WFI idle-jump deadlines, and external host clocks never lose elapsed time or underflow when a guest rewinds `mtime`. | Regression in `src/capi/tests.rs` covers plain exit, quantum 1/1024, suspending target, 10-tick rewind loop bound, WFI deadline after rewind, and `finish_failure`. |
| O3. Fix issue `#238` (manual Coverage job `a9_cli_reporting`) | In `tests/a9_cli_reporting.rs`, ignore only `LLVM Profile Error:` lines emitted by coverage instrumentation under `ulimit -f 0` when `LLVM_PROFILE_FILE` or `CARGO_LLVM_COV` is set while still asserting zero simulator stderr. | Unit test in `tests/a9_cli_reporting.rs` proves real stderr fails and `LLVM Profile Error:` is tolerated only when coverage env is active. |
| O4. Fix issue `#256` (`finish_device` doc wording) | Correct `SystemBus::finish_device` doc comment in `src/executor/bus.rs` to state "at most one" event. | Full local gate `./scripts/check.sh`, `./scripts/test_capi_smoke.sh`, and 183/183 mutation dry-runs pass. |

## 3. Exclusions and next-milestone directions

Exclusions for this milestone:

- No large firmware, kernel, or disk binaries committed to the Git repository.
- No ISA, CSR, memory-map, or C ABI layout changes.
- No deletion of remote/local branches without explicit owner approval.

Retained directions for future milestones *(unscheduled, awaiting owner selection)*:

- **RVV 1.0 vector engine (`V`, `Zvfhmin`, `Zvbb`)**: Full RVV 1.0 architectural state (`VLEN >= 128`, 32 vector registers, `mstatus.VS`, `vtype`/`vl`/`vstart`/`vcsr`), vector arithmetic/mask/reduction/permutation, and precise-exception vector loads/stores across native and TLM routes to complete RVA23U64.
- **Additional `virtio-mmio` devices**: Optional `virtio-rng`, `virtio-console`, and `virtio-net` sharing a common VirtIO-MMIO v2 slot/PLIC framework.
- **Phase 3 — JIT compilation**: Compile hot pre-decoded basic blocks or traces to host native machine code on top of the 4096-slot block cache and software TLB while preserving exact single-step fallback.
- **RVA23S64 advanced privileged & paging (`PMP`, `Sv48`/`Sv57`, `H`)**: Real PMP enforcement, 4- and 5-level Sv48/Sv57 page-table walks and software TLB, `Svpbmt`/`Svinval`/`Svnapot`/`Sscofpmf`/`Supm`, and Hypervisor (`H`).
- **Host-served CLINT/PLIC targets, device host-time suspension, and Multi-Hart SMP**: External SystemC CLINT/PLIC service, suspending device callbacks, and multi-Hart scheduling with cross-Hart CLINT IPI (`MSIP`), shared reservation coherence, and cross-Hart `SFENCE.VMA`/SMC invalidation.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md).
- Compliance and quality gates: `scripts/check.sh`, `scripts/test_capi_smoke.sh`, `scripts/run_elf_tests.sh`, `scripts/verify_linux_boot.sh`, `docs/verification/linux-boot.md`, `tests/repo_policy.rs`.
