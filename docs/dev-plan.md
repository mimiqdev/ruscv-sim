# Development Plan

**Current milestone:** Linux 6.12 + RVV 1.0 Real-OS Verification

**Status:** Current

**Authority:** Normative milestone contract for proving ratified RISC-V Vector 1.0 (`V`) end-to-end inside upstream OpenSBI v1.9 and Linux 6.12 LTS (`riscv64`) kernel and userspace on top of the completed RVV 1.0 V1–V5 milestone (`45832dd` / PR #285), constrained by accepted ADR-0001–0005. Source code and passing tests establish implemented behavior; completed milestone contracts—including RVV 1.0 Vector Extension V1–V5 (`45832dd` / PR #285), Pluggable ISA & CSR Extension Architecture Phase 1 (`23d8ba6` / PR #277) and Phase 2 RVA23 Scalar Plugin Migration (`ffda2b1` / PR #278, `10b3e0d` / PR #279, `94e35c7` / PR #280), Real OpenSBI + Linux 6.12 Boot Verification (`7270a04` / PR #274), Linux Boot Fast-Path Optimization (`41dacd4` / PR #275), RVA23 Scalar Extensions (`9ff2530` / PR #271), and VirtIO-MMIO Block Device (`c9b16aa` / PR #270)—remain in Git history.

**Approved:** 2026-12-10. Extends [`scripts/verify_linux_boot.sh`](../scripts/verify_linux_boot.sh) and [`docs/verification/linux-boot.md`](verification/linux-boot.md) to verify RVV 1.0 real-OS execution (`VLEN=128` and `VLEN=256`).

## 1. Objective

Provide a reproducible, single-command real-OS verification contract proving that `ruscv-sim --isa rva23-scalar --rvv` (both default `VLEN = 128` and `--vlen 256`) boots upstream OpenSBI v1.9 and Alpine Linux 6.12.120 LTS with a canonical RVA23 + RVV device tree (`docs/platforms/ruscv-virt-rva23v.dts`) and executes real `riscv64` RVV 1.0 userspace workloads exercising userspace RVV first-use enablement and `vlenb` width detection, vector integer/memory/FP arithmetic, preemptive multi-process vector context switching, and signal-frame vector save/restore.

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).

## 2. Scope and acceptance

| Item | Scope | Required observable proof |
| --- | --- | --- |
| R1. Canonical RVA23 + RVV device tree | Add `docs/platforms/ruscv-virt-rva23v.dts` modeled on `docs/platforms/ruscv-virt-rva23.dts` with `rv64imafdcv_...` in `riscv,isa` and `"v"` in `riscv,isa-extensions`. | `dtc -I dts -O dtb` compiles with zero warnings; OpenSBI reports `Boot HART Base ISA : rv64imafdcv` and `Boot HART ISA Extensions : sstc,zicntr,zicboz,zicbom,v,f,d`; Linux `/proc/cpuinfo` reports `rv64imafdcv` and `zve32f`/`zve32x`/`zve64d`/`zve64f`/`zve64x`/`sstc`. |
| R2. Freestanding RVV 1.0 Linux userspace verification (`[5/5]`) | Extend `scripts/verify_linux_boot.sh` (updating `[1/4]..[4/4]` to `[1/5]..[5/5]`) to assemble a minimal static `riscv64` ELF64 binary (`/bin/rvv_user_test`) from RVV 1.0 assembly and verify both `--isa rva23-scalar --rvv` (`VLEN=128`) and `--isa rva23-scalar --rvv --vlen 256`. | `./scripts/verify_linux_boot.sh --require-ext4` passes all 5 checks and proves: (1) userspace RVV first use + `vlenb` width detection (`16` / `32`); (2) RVV 1.0 integer, memory, and FP checksums (`INT=138`, `FP=42300000`); (3) `clone` + preemptive kernel vector context switch across distinct per-register/per-lane `v1..v8` and competing FP `v14` patterns, explicit `vl == VLENB / (SEW / 8)`, and distinct `vtype` configs + `wait4`; (4) `rt_sigaction` + `SIGUSR1` + vDSO `rt_sigreturn` per-register/per-lane restoration of `v2`, `v3`, `vl`, and `vtype` after handler clobber (`0xBAD`). |
| R3. Verification documentation & repository policy | Update `docs/verification/linux-boot.md` and `docs/dev-plan.md` to document `[5/5]`, `docs/platforms/ruscv-virt-rva23v.dts`, and observed baselines. | `cargo test --test repo_policy` and `cargo fmt --all -- --check` pass cleanly. |

## 3. Exclusions and future roadmap

Exclusions for this milestone:

- No kernel or initramfs binary artifacts checked into Git (`scripts/verify_linux_boot.sh` caches upstream downloads under `RUSCV_LINUX_BOOT_CACHE` and builds temporary artifacts under `TMPDIR`).
- No modification to scalar boot checks `[1/5]..[4/5]`, scalar ISA profiles, or `src/core/fast.rs`.

Retained directions for future milestones *(unscheduled, awaiting owner selection)*:

- **P-extension drafts & declarative `build.rs` opcode tables**: Versioned P-extension draft modules via ADR-0005.
- **RVA23S64 advanced privileged & paging (`PMP`, `Sv48`/`Sv57`, `H`)**.
- **DV ISSCMP / RVVI co-simulation interface**, **Multi-Hart SMP / pluggable bus topology**, and **JIT compilation**.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).
- Compliance and quality gates: `scripts/check.sh`, `scripts/test_capi_smoke.sh`, `scripts/run_elf_tests.sh`, `scripts/verify_linux_boot.sh`, `docs/verification/linux-boot.md`, `tests/repo_policy.rs`.
