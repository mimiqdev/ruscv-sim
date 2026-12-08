# Development Plan

**Current milestone:** Host Interrupts & Bidirectional Devices

**Status:** Current

**Authority:** Normative milestone contract, constrained by accepted ADR-0001–0004 (including the 2026-12-08 amendments to ADR-0003 and ADR-0004). Source code and passing tests establish implemented behavior; completed prior contracts (including Scalar F/D Floating-Point Fast Path, completed at commit `47a4117` / PR #267) remain in Git history.

**Approved:** 2026-12-08. Owner approved proceeding with Host Interrupts & Bidirectional Devices after merging `47a4117`.

## 1. Objective and inherited profile

Enable host-driven external interrupt injection and bidirectional console/device input across the native Platform, the Rust `Machine` API, and the append-only C ABI (`include/ruscv_sim.h`), so SystemC virtual platforms and future OS kernels (OpenSBI/Linux) can deliver external interrupts, UART RX bytes, and HTIF `fromhost` responses with exact PLIC 1.0.0 level-gateway, WFI-wake, reset-isolation, and fast-path coherence semantics.

The inherited profile is unchanged and includes the completed Scalar F/D Floating-Point Fast Path milestone (`47a4117`): RV64GC (`rv64imafdc`) default plus `rv64ima`, `rv64imac`, and `rv64imafd`; M, S, and U privilege modes; Sv39 translation with hardware A/D updates and an unobserved native Hart software TLB (`src/core/translation.rs`); Zalrsc/Zaamo atomics; Debug Specification 1.0 (`remote_bitbang`, program buffer, SBA); selectable native or TLM RAM transport (`--dmi`, `--quantum`, non-blocking AT); host-served UART and HTIF windows with device delay annotation; the append-only C ABI (`include/ruscv_sim.h`); expanded ACT4 (`348/348`) and bare-metal ELF (`107/107`) compliance suites (`scripts/a5/`, `scripts/run_elf_tests.sh`); and the 4096-slot PA-tagged basic-block cache with integer and scalar F/D/Zcd batched execution (bare-metal and Sv39 paged, `src/core/fast.rs`).

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), and [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), with bounded 2026-12-08 amendments to ADR-0003 and ADR-0004 covering multi-source PLIC level gateways, in-tree UART-to-PLIC wiring, RAM `fromhost` host input, and append-only C ABI external-IRQ / UART-RX / `fromhost` entry points.

## 2. Selected decisions

| Decision | Accepted selection |
| --- | --- |
| D1. Multi-source PLIC level gateways (`1..=31`) | Generalize `SystemBus` level-gateway tracking from source 1 alone to all valid PLIC sources `1..=31` (`SYSTEM_BUS_PLIC_NUM_SOURCES = 32`, contexts 0 and 1). Preserve the simulator-only source-1 level word at `0x4000_0000`. Follow PLIC 1.0.0 level-gateway rules for every source: assert forwards pending only when not claimed/in-service, deassert never retracts an already-pending bit, and PLIC completion re-evaluates every source's effective level. Expose `Machine::set_external_irq(source_id, level)` under `Lease::host` admission, rejecting invalid IDs (`0` or `>= 32`) with `MachineError::InvalidExternalIrq` and flat platforms with `MachineError::NoPlic`. |
| D2. In-tree UART RX FIFO and PLIC source 10 wiring | Wire in-tree `Uart16550::interrupt_pending()` to PLIC source `10` (`SYSTEM_BUS_PLIC_UART_SOURCE = 10`). Reconcile source `10` on every in-tree UART register access (native path, TLM in-tree device path, and typed write path) and on `receive_uart(byte)` (including RX FIFO overrun setting `LSR.OE` for `ELSI`). When a host target serves `RUSCV_DEVICE_UART`, in-tree UART stays inactive so source `10` is driven solely by host external-IRQ injection while `receive_uart` forwards the byte to `BlockingDeviceTarget::receive`. |
| D3. Bidirectional HTIF `fromhost` via ELF symbol and RAM slot | Extend `ElfLoader` / `LoadImage` (`src/elf.rs`) to parse `.fromhost` / `fromhost` alongside `tohost`, and `MachineConfig` / `Platform` to resolve `ram_fromhost_offset` (with optional `fromhost_override`, keeping the fixed `0x4000_8000` eight-byte HTIF MMIO window and `RUSCV_DEVICE_HTIF` contract unchanged). Expose `Machine::write_fromhost(value)` and `Machine::read_fromhost()` through the Platform's RAM slot (`HostMemory` / `RamSlot`, covering both native RAM and TLM `transport_dbg`), returning `MachineError::NoRamFromhost` when the installed image has no aligned in-RAM `fromhost`. |
| D4. Append-only C ABI host input and IRQ entries | Add four append-only functions to `include/ruscv_sim.h` and `src/capi/` with zero struct-layout changes: `ruscv_machine_set_external_irq`, `ruscv_machine_uart_receive`, `ruscv_machine_htif_fromhost`, and `ruscv_machine_htif_read_fromhost`, plus `RUSCV_PLIC_NUM_SOURCES` (`32u`) and `RUSCV_PLIC_UART_SOURCE` (`10u`). Every entry enforces creator-thread affinity, non-reentrancy (rejected inside callbacks), panic poisoning, loaded-image presence, and non-terminal `Running` session state, runs at zero quantum local offset between grants, and resets cleanly on `ruscv_machine_reset` / reload. |

## 3. Sequenced units and acceptance

| Unit | Scope | Required observable proof |
| --- | --- | --- |
| U1. PLIC multi-source gateways, UART-to-PLIC wiring, and ELF `fromhost` | Generalize `SystemBus` gateways (`1..=31`), wire in-tree `Uart16550` RX/register accesses to PLIC source `10`, parse ELF `fromhost` in `src/elf.rs`, and expose `Machine` / `OwnedMachine` `set_external_irq`, `receive_uart` reconciliation, and `write_fromhost`/`read_fromhost`. | Component and Machine integration tests prove PLIC level-gateway semantics on arbitrary sources `1..=31` (M-mode `MEIP` and S-mode `SEIP`), UART RX FIFO -> PLIC source 10 interrupt delivery and re-pend/clear on RBR drain, WFI wake on host IRQ and UART RX, `fromhost` write/read across native and TLM RAM, fast-path parity, and reset isolation. |
| U2. Append-only C ABI, plain-C smoke, and docs | Export `ruscv_machine_set_external_irq`, `ruscv_machine_uart_receive`, `ruscv_machine_htif_fromhost`, and `ruscv_machine_htif_read_fromhost` in `include/ruscv_sim.h` and `src/capi/`; update `docs/integration/systemc-tlm.md`; extend `src/capi/tests.rs` and `tests/capi/smoke.c`. | `./scripts/check.sh`, `./scripts/test_capi_smoke.sh`, 183/183 stage6 mutation dry-runs, and container `./scripts/run_elf_tests.sh` (`107/107`) pass; plain-C smoke covers external IRQ injection (with WFI wake and reset isolation), UART RX (in-tree PLIC source 10 and host-served `receive` callback), `fromhost` round-trip, and all refusal paths (null, wrong thread, re-entry, poisoned, invalid source, missing `fromhost`, terminal run). |

## 4. Exclusions and retained direction

Exclusions for this milestone:

- No host-served CLINT or PLIC TLM device targets (CLINT and PLIC remain native Platform devices).
- No device host-time suspension (`may_suspend` stays false on device transactions).
- No changes to the fixed `0x4000_8000` eight-byte HTIF MMIO window or `RUSCV_DEVICE_HTIF` contract.
- No C ABI struct-layout changes (`ruscv_target`, `ruscv_device`, `ruscv_payload`, `ruscv_boundary`, `ruscv_grant`, `ruscv_result` keep identical offsets and sizes) and no new CLI flags.

Retained direction for future milestones:

- **Host-served CLINT/PLIC targets and device host-time suspension** *(unscheduled)*: Allow external SystemC kernels to serve CLINT/PLIC windows and support suspending device callbacks where required by full-chip VP models.
- **OS boot (OpenSBI and Linux shell)** *(unscheduled)*: Add DTB loading and boot register handoff (`a0` and `a1`), `Sstc`, and minimal storage (`virtio-mmio` or initramfs) to boot OpenSBI and Linux to an interactive shell.
- **Sv48 and Sv57 paging modes & RVA22 extensions** *(unscheduled)*: Generalize `satp.MODE` (`9` and `10`) and page-table walks from 3-level Sv39 to 4- and 5-level Sv48 and Sv57 (including 512 GiB and 256 TiB superpages), reconcile `MAX_GUEST_TRANSACTIONS_PER_TURN` across TLM `TurnCompletionBound`, C ABI `bound_ticks`, and ADR-0004, plus PMP and Bitmanip (`Zba`, `Zbb`, `Zbc`, `Zbs`) and `Zicond`.
- **Phase 3 — JIT compilation** *(unscheduled)*: Compile hot pre-decoded basic blocks or traces to host native machine code on top of the scaled block cache and software TLB to push throughput beyond pure-Rust interpretation while preserving exact single-step fallback for traps, devices, debug mode, and observation.
- **Multi-Hart SMP** *(unscheduled)*: Multi-Hart scheduling, cross-Hart CLINT IPI (`MSIP`), shared reservation coherence, and cross-Hart `SFENCE.VMA` and SMC invalidation (with bounded ADR-0002, ADR-0003, and ADR-0004 amendments).

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md).
- Interrupt, device, Machine, and C ABI surfaces: `src/executor/bus.rs`, `src/peripherals/plic.rs`, `src/peripherals/uart16550.rs`, `src/elf.rs`, `src/machine/platform.rs`, `src/machine/mod.rs`, `src/machine/owned.rs`, `include/ruscv_sim.h`, `src/capi/mod.rs`, `src/capi/host.rs`, `tests/capi/smoke.c`.
- SystemC/TLM boundary: [systemc-tlm.md](integration/systemc-tlm.md).
- Quality gate and policy: `scripts/check.sh`, `tests/repo_policy.rs`.
