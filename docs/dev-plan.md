# Development Plan

**Current milestone:** OS Boot (OpenSBI & Linux Shell)

**Status:** Current

**Authority:** Normative milestone contract, constrained by accepted ADR-0001–0004 (including the 2026-12-08 OS Boot amendments to ADR-0003 and ADR-0004). Source code and passing tests establish implemented behavior; completed prior contracts (including Host Interrupts & Bidirectional Devices, completed at commit `ae3600f` / PR #268) remain in Git history.

**Approved:** 2026-12-08. Owner approved proceeding with OS Boot (OpenSBI & Linux Shell) via `initramfs`, deferring `virtio-mmio` to retained direction, and aligning future ISA milestones to RVA23.

## 1. Objective and inherited profile

Enable `ruscv-sim` to boot real OpenSBI (`generic` platform) and an RV64GC Linux kernel with an `initramfs` to an interactive serial shell over UART 16550A and cleanly shut down via `sifive,test1` syscon, while keeping full architectural parity across single-step execution, Sv39 software-TLB fast-path batching, TLM transport, and the append-only C ABI.

The inherited profile includes the completed Host Interrupts & Bidirectional Devices milestone (`ae3600f`): RV64GC (`rv64imafdc`) default plus `rv64ima`, `rv64imac`, and `rv64imafd`; M, S, and U privilege modes; Sv39 translation with hardware A/D updates and an unobserved native Hart software TLB (`src/core/translation.rs`); Zalrsc/Zaamo atomics; Debug Specification 1.0 (`remote_bitbang`, program buffer, SBA); selectable native or TLM RAM transport (`--dmi`, `--quantum`, non-blocking AT); CLINT (`0x0200_0000`), multi-source PLIC 1.0.0 (`0x0C00_0000`, sources `1..=31`, contexts 0 and 1), UART 16550 (`0x1000_0000`, wired to PLIC source `10`), HTIF (`0x4000_8000` plus RAM `fromhost`); the append-only C ABI (`include/ruscv_sim.h`); expanded ACT4 (`348/348`) and bare-metal ELF (`107/107`) compliance suites (`scripts/a5/`, `scripts/run_elf_tests.sh`); and the 4096-slot PA-tagged basic-block cache with integer and scalar F/D/Zcd batched execution (`src/core/fast.rs`).

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), and [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), with bounded 2026-12-08 OS Boot amendments to ADR-0003 and ADR-0004.

## 2. Selected decisions

| Decision | Accepted selection |
| --- | --- |
| D1. Writable trap delegation (`medeleg`, `mideleg`) and S-mode delivery | Make `medeleg` writable over mask `0xB3FF` (all implemented exceptions except `EcallM` bit 11 and reserved bits) and `mideleg` writable over `SUPERVISOR_INTERRUPTS` (`0x222`). Route U/S-mode traps whose bit is set in `medeleg`/`mideleg` to S-mode (`sepc`, `scause`, `stval`, `sstatus`, `stvec`). Enforce Privileged Spec §3.1.9/§4.1.3 interrupt eligibility (`M`-mode interrupts outrank `S`-mode interrupts; delegated `S`-mode interrupts are never taken in M-mode; `sip` writes only `SSIP` bit 1 when delegated). Update the prior read-only-zero delegation tests and `scripts/a5/ruscv-rv64i-sv39.yaml` to match the evolved profile. |
| D2. Writable counter gating (`mcounteren`, `scounteren`) and Sstc (`stimecmp`) | Make `mcounteren` and `scounteren` writable over Zicntr mask `0x7` (`CY`, `TM`, `IR`) and gate S-mode (`mcounteren`) and U-mode (`mcounteren & scounteren`) reads of `cycle`, `time`, and `instret`. Implement `mcountinhibit` (`0x320`) as read-only zero (Priv v1.11+/v1.12 firmware discovery) and `Sstc`: `menvcfg.STCE` (bit 63) and `stimecmp` (CSR `0x14D`, reset `u64::MAX`), accessible in M-mode always and in S-mode iff `menvcfg.STCE == 1 && mcounteren.TM == 1`. While `STCE == 1`, `STIP` is read-only and equals `mtime >= stimecmp`; bind WFI idle jumps (`settle_wait`) and native fast-path batch limits to both `mtimecmp` and `stimecmp`. |
| D3. Configurable RAM sizing, DTB/payload handoff, and SiFive syscon | Add `MachineConfig::ram_size_override`, `boot_blobs` (DTB, raw payload, `initrd`), and `boot_regs` (`a0`, `a1` applied on install and `fresh_reset`). Add CLI flags `--ram-size`, `--dtb`, `--initrd`, `--kernel` (raw payload), and `--console` on `ruscv-sim run`. Map `SYSTEM_BUS_SYSCON_BASE = 0x0010_0000` (`0x1000` bytes, 4-byte aligned `sifive,test1`) emitting `PlatformEvent::SysconPoweroff(code)` / `PlatformEvent::SysconReset`, handled cleanly by Runner/CLI without altering `0x4000_8000` HTIF or any C ABI struct layout. |
| D4. NS16550A console compatibility for OpenSBI and Linux `8250` | Keep `FIFO_EN` (`0xC0`) in `Uart16550::interrupt_id()` whenever FIFO mode is enabled (including `NO_INT`), implement `THRE` interrupt latch/clear on `IIR` read and `MCR.LOOP` -> `MSR` loopback, and keep `LSR.THRE | LSR.TEMT` ready on the native Platform UART across arbitrary-length output streams while preserving `tx_fifo` inspection semantics for existing lifecycle tests. |

## 3. Sequenced units and acceptance

| Unit | Scope | Required observable proof |
| --- | --- | --- |
| U1. Trap delegation, counter gating, and Sstc | Implement writable `medeleg`/`mideleg`, S-mode trap and interrupt delivery, writable `mcounteren`/`scounteren` Zicntr gating, `menvcfg.STCE` + `stimecmp` (`0x14D`), and `settle_wait` / `run_fast_batch` Sstc deadline bounding. Update superseded read-only-zero tests and `scripts/a5/ruscv-rv64i-sv39.yaml`. | Unit, integration, and bare-metal ELF tests prove S-mode exception delegation (`EcallU`, page faults, illegal instruction), M-mode non-delegation (`EcallM`, M-mode traps), S-mode delegated interrupts (`SSIP`/`STIP`/`SEIP`) and `sip` write rules, `mcounteren`/`scounteren` gating, Sstc `stimecmp` firing/WFI wake/fast-path parity, and updated `scripts/run_elf_tests.sh` (`107/107` or expanded) pass. |
| U2. RAM sizing, DTB/boot handoff, syscon, and NS16550A readiness | Implement `ram_size_override`, `boot_blobs`, `boot_regs` (`a0`/`a1` across install and reset), `0x0010_0000` SiFive test finisher (`PlatformEvent::SysconPoweroff`/`SysconReset`), NS16550A `IIR`/`THRE`/`MCR.LOOP`/continuous TX readiness, and CLI `--ram-size`/`--dtb`/`--initrd`/`--kernel`/`--console`. | Integration tests prove large RAM allocation (`>= 64 MiB`), DTB/payload placement and `a0`/`a1` handoff across `fresh_reset`, syscon `0x5555`/`0x3333`/`0x7777` stop boundaries, multi-kilobyte UART TX + `8250`-style `IIR`/`THRE`/`MCR.LOOP`/RX IRQ flow, and zero C ABI struct-layout regression (`./scripts/test_capi_smoke.sh`). |
| U3. End-to-end OS boot harness and verification | Add synthetic M->S->U SBI/Linux boot lifecycle integration tests (M-mode firmware setting `medeleg`/`mideleg`/`mcounteren`/`STCE` -> `mret` to S-mode Sv39 kernel with DTB in `a1` -> Sstc timer + UART RX PLIC source 10 IRQ -> `sret` to U-mode process -> `EcallU` syscall delegated to S-mode -> `EcallS` SBI SRST -> syscon `0x5555` clean poweroff), plus real OpenSBI + Linux `initramfs` boot verification when toolchain/images are available. | `./scripts/check.sh`, `./scripts/test_capi_smoke.sh`, 183/183 stage6 mutation dry-runs, and container `./scripts/run_elf_tests.sh` pass; real OpenSBI + Linux boot log or reproducible boot script result recorded in PR verification notes. |

## 4. Exclusions and retained direction

Exclusions for this milestone:

- No `virtio-mmio` block/network/entropy devices (rootfs uses `initramfs`).
- No host-served CLINT or PLIC TLM device targets and no device host-time suspension (`may_suspend` stays false).
- No C ABI struct-layout changes (`ruscv_target`, `ruscv_device`, `ruscv_payload`, `ruscv_boundary`, `ruscv_grant`, `ruscv_result` keep identical offsets and sizes).
- No RVA23 unprivileged scalar/vector extensions (`Zba`/`Zbb`/`Zbs`, `Zicond`, `Zcb`, `Zfa`, `Zfhmin`, `Zicclsm`, `V`) or `Sv48`/`Sv57`/`PMP`/`H` in this milestone.

Retained direction for future milestones:

- **RVA23 scalar extensions (non-vector mandatory subset)** *(unscheduled)*: `Zba`, `Zbb`, `Zbs`, `Zicond`, `Zcb`, `Zfa`, `Zfhmin`, `Zicbom`/`Zicboz`/`Zicbop` (`Zic64b`), `Zimop`/`Zcmop`, `Zawrs`, `Zihintpause`/`Zihintntl`, and misaligned scalar load/store (`Zicclsm`), wired into fast-path batching and ACT4/ELF compliance.
- **RVV 1.0 vector engine (`V`, `Zvfhmin`, `Zvbb`)** *(unscheduled)*: Full RVV 1.0 architectural state (`VLEN >= 128`, 32 vector registers, `mstatus.VS`, `vtype`/`vl`/`vstart`/`vcsr`), vector arithmetic/mask/reduction/permutation, and precise-exception vector loads/stores across native and TLM routes to complete RVA23U64.
- **`virtio-mmio` devices** *(unscheduled)*: Minimal `virtio-mmio` (e.g. `virtio-blk` and optional `virtio-rng`/`virtio-net`) on the native Platform + PLIC so Linux can mount persistent disk images beyond `initramfs`.
- **RVA23S64 advanced privileged & paging (`PMP`, `Sv48`/`Sv57`, `H`)** *(unscheduled)*: Real PMP enforcement, 4- and 5-level Sv48/Sv57 page-table walks and software TLB (reconciling `MAX_GUEST_TRANSACTIONS_PER_TURN` across TLM `TurnCompletionBound`, C ABI `bound_ticks`, and ADR-0004), `Svpbmt`/`Svinval`/`Svnapot`/`Sscofpmf`/`Supm`, and Hypervisor (`H`).
- **Phase 3 — JIT compilation** *(unscheduled)*: Compile hot pre-decoded basic blocks or traces to host native machine code on top of the scaled block cache and software TLB while preserving exact single-step fallback for traps, devices, debug mode, and observation.
- **Host-served CLINT/PLIC targets, device host-time suspension, and Multi-Hart SMP** *(unscheduled)*: External SystemC CLINT/PLIC service, suspending device callbacks, and multi-Hart scheduling with cross-Hart CLINT IPI (`MSIP`), shared reservation coherence, and cross-Hart `SFENCE.VMA`/SMC invalidation.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md).
- Core, CSR, trap, platform, and CLI surfaces: `src/csr/mod.rs`, `src/core/trap.rs`, `src/core/mod.rs`, `src/core/fast.rs`, `src/executor/bus.rs`, `src/peripherals/uart16550.rs`, `src/machine/platform.rs`, `src/machine/mod.rs`, `src/main.rs`.
- Compliance and quality gates: `scripts/check.sh`, `scripts/test_capi_smoke.sh`, `scripts/run_elf_tests.sh`, `scripts/a5/ruscv-rv64i-sv39.yaml`, `tests/repo_policy.rs`.
