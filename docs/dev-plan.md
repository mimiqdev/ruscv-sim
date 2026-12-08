# Development Plan

**Current milestone:** VirtIO-MMIO Block Device (`virtio-blk`)

**Status:** Current

**Authority:** Normative milestone contract, constrained by accepted ADR-0001–0004 (including the 2026-12-08 OS Boot and VirtIO-MMIO block device amendments to ADR-0003 and ADR-0004). Source code and passing tests establish implemented behavior; completed prior contracts (including OS Boot (OpenSBI & Linux Shell), completed at commit `cdfc108` / PR #269) remain in Git history.

**Approved:** 2026-12-08. Owner approved implementing `virtio-mmio` block storage (`virtio-blk`) on top of the completed OS Boot milestone so Linux guests can mount persistent disk images beyond `initramfs`.

## 1. Objective and inherited profile

Add a VirtIO 1.2 modern MMIO (`version = 2`) block device (`virtio-blk`) to the native Platform so bare-metal and Linux guests can discover `/dev/vda`, perform persistent sector reads, writes, flushes, and device-ID queries via split virtqueue DMA and PLIC interrupts, while keeping full parity across native and TLM RAM routes, Sv39 software-TLB fast-path batching, Debug Mode, and the append-only C ABI.

The inherited profile includes the completed OS Boot (OpenSBI & Linux Shell) milestone (`cdfc108`): RV64GC (`rv64imafdc`) default plus `rv64ima`, `rv64imac`, and `rv64imafd`; M, S, and U privilege modes; writable `medeleg` (`0xB3FF`), `mideleg` (`0x222`), `mcounteren`/`scounteren` (`0x7`), read-only-zero `mcountinhibit` (`0x320`), and `Sstc` (`menvcfg.STCE`, `stimecmp`); Sv39 translation with hardware A/D updates and unobserved native Hart software TLB; Zalrsc/Zaamo atomics; Debug Specification 1.0 (`remote_bitbang`, program buffer, SBA); selectable native or TLM RAM transport (`--dmi`, `--quantum`, non-blocking AT); CLINT (`0x0200_0000`), PLIC 1.0.0 (`0x0C00_0000`, sources `1..=31`, contexts 0 and 1), NS16550A UART (`0x1000_0000`, PLIC source `10`, `--console` RX backpressure), SiFive Test Finisher syscon (`0x0010_0000`), HTIF (`0x4000_8000` plus RAM `fromhost`); configurable guest RAM (`--ram-size`), boot blobs (`--dtb`/`--kernel`/`--initrd`), raw binary loader (`--raw`/`--load-addr`), and `a0`/`a1` boot handoff; the append-only C ABI (`include/ruscv_sim.h`); and the 4096-slot PA-tagged basic-block cache.

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), and [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), with the bounded 2026-12-08 VirtIO-MMIO block device amendment to ADR-0003.

## 2. Selected decisions

| Decision | Accepted selection |
| --- | --- |
| D1. MMIO slot, PLIC wiring, and optional attachment | Map an optional VirtIO-MMIO v2 block device (`DeviceID = 2`, `MagicValue = 0x7472_6976`, `Version = 2`) on the native `SystemBus` at `SYSTEM_BUS_VIRTIO_BLK_BASE = 0x1000_1000` (`SYSTEM_BUS_VIRTIO_BLK_SIZE = 0x1000`), wired to PLIC external interrupt source `SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE = 8`. When no disk is configured (`MachineConfig::virtio_blk` is `None`), `0x1000_1000..0x1000_2000` remains unmapped so historical fault behavior is unchanged. |
| D2. VirtIO 1.2 modern `virtio-blk` register and request profile | Implement modern split-virtqueue registers (`0x000..0x0FF`, 32-bit aligned) and byte/halfword/word/doubleword-readable `virtio_blk_config` (`0x100..0x1FF`, `capacity` in 512-byte sectors and `blk_size = 512`). Advertise `VIRTIO_F_VERSION_1`, `VIRTIO_BLK_F_BLK_SIZE`, `VIRTIO_BLK_F_FLUSH`, and (when read-only) `VIRTIO_BLK_F_RO`. Support `VIRTIO_BLK_T_IN` (`0`), `VIRTIO_BLK_T_OUT` (`1`), `VIRTIO_BLK_T_FLUSH` (`4`), and `VIRTIO_BLK_T_GET_ID` (`8`), returning `VIRTIO_BLK_S_IOERR` on read-only/out-of-bounds/misaligned-sector requests and `VIRTIO_BLK_S_UNSUPP` on unsupported request types. |
| D3. Coherent DMA through `RamSlot` and backing storage | Execute split-virtqueue DMA synchronously on `QueueNotify` through the Platform's selected `RamSlot` (`host_read` / `host_write`), preserving Native and TLM parity, LR/SC committed-write invalidation, and software-TLB/block-cache coherence (`write_generation`). Support in-memory (`VirtioBlkBackend::Memory(Vec<u8>)`, restored cleanly on `fresh_reset`) and host-file (`VirtioBlkBackend::File(PathBuf)`, persistent across runs and flushed on `VIRTIO_BLK_T_FLUSH`) backends. Validate non-empty 512-byte-aligned backing images before any RAM allocation or target reset. |
| D4. CLI integration and compatibility boundaries | Add `--disk <PATH>` and `--disk-ro` (requiring `--disk`) on `ruscv-sim run`. Keep C ABI struct layouts unchanged, keep HTIF/syscon/UART/CLINT/PLIC source 1 and 10 untouched, and keep all 183 `stage6-mutations` patches applying cleanly. |

## 3. Sequenced units and acceptance

| Unit | Scope | Required observable proof |
| --- | --- | --- |
| U1. `VirtioMmioBlk` peripheral and split-virtqueue DMA | Implement `src/peripherals/virtio_blk.rs` covering VirtIO-MMIO v2 registers, feature negotiation, reset, `virtio_blk_config`, multi-descriptor scatter-gather chains, `IN`/`OUT`/`FLUSH`/`GET_ID`, read-only and error status handling, circular-chain protection, and `InterruptStatus`/`InterruptACK`. | Unit tests prove register reads/writes, `VIRTIO_F_VERSION_1` gating, scatter-gather reads/writes, `FLUSH`, `GET_ID`, `RO` rejection, out-of-bounds DMA/sector error handling, circular-descriptor termination, and reset state restoration. |
| U2. `SystemBus`, `Platform`, `MachineConfig`, and CLI wiring | Add `VirtioBlkConfig` / `VirtioBlkBackend` to `MachineConfig`, pre-reset placement validation in `Platform::build`, `0x1000_1000` MMIO routing + PLIC source `8` level reconciliation in `SystemBus`, and `--disk` / `--disk-ro` CLI options in `src/main.rs` + `README.md`. | Integration tests prove MMIO width/fetch/atomic fault rules, PLIC source `8` interrupt delivery and ack, Native and TLM `RamSlot` DMA parity, LR/SC and fast-path cache coherence after DMA writes, rejected invalid disk config preserving live TLM generations, `fresh_reset` isolation for memory disks, file-backed persistence across runs, and CLI `--disk`/`--disk-ro` validation. |
| U3. End-to-end Linux `virtio-blk` persistence and gate verification | Verify full local gates, container ELF suite, `a10_p0_oracles`, C ABI smoke, 183 mutation dry-runs, and real upstream OpenSBI v1.9 + Linux 7.3.8-0-lts mounting `/dev/vda` (`ext4`), writing a file, shutting down via `poweroff -f`, rebooting, and reading the persisted file back. | `./scripts/check.sh`, `./scripts/test_capi_smoke.sh`, 183/183 stage6 mutation dry-runs, container `./scripts/run_elf_tests.sh`, container `a10_p0_oracles`, real Linux two-boot `ext4` persistence transcript, and PR CI pass. |

## 4. Exclusions and retained direction

Exclusions for this milestone:

- No `virtio-net`, `virtio-rng`, `virtio-console`, or VirtIO-PCI transport.
- No multi-queue `virtio-blk` or packed virtqueues (split virtqueue 0 only).
- No C ABI struct-layout or new C ABI entry changes in this milestone.
- No host-served CLINT/PLIC targets, device host-time suspension, or RVA23 unprivileged/vector/PMP/Sv48/Sv57/H extensions.

Retained direction for future milestones:

- **RVA23 scalar extensions (non-vector mandatory subset)** *(unscheduled)*: `Zba`, `Zbb`, `Zbs`, `Zicond`, `Zcb`, `Zfa`, `Zfhmin`, `Zicbom`/`Zicboz`/`Zicbop` (`Zic64b`), `Zimop`/`Zcmop`, `Zawrs`, `Zihintpause`/`Zihintntl`, and misaligned scalar load/store (`Zicclsm`), wired into fast-path batching and ACT4/ELF compliance.
- **RVV 1.0 vector engine (`V`, `Zvfhmin`, `Zvbb`)** *(unscheduled)*: Full RVV 1.0 architectural state (`VLEN >= 128`, 32 vector registers, `mstatus.VS`, `vtype`/`vl`/`vstart`/`vcsr`), vector arithmetic/mask/reduction/permutation, and precise-exception vector loads/stores across native and TLM routes to complete RVA23U64.
- **Additional `virtio-mmio` devices** *(unscheduled)*: Optional `virtio-rng`, `virtio-console`, or `virtio-net` sharing the same VirtIO-MMIO v2 slot/PLIC framework.
- **RVA23S64 advanced privileged & paging (`PMP`, `Sv48`/`Sv57`, `H`)** *(unscheduled)*: Real PMP enforcement, 4- and 5-level Sv48/Sv57 page-table walks and software TLB (reconciling `MAX_GUEST_TRANSACTIONS_PER_TURN` across TLM `TurnCompletionBound`, C ABI `bound_ticks`, and ADR-0004), `Svpbmt`/`Svinval`/`Svnapot`/`Sscofpmf`/`Supm`, and Hypervisor (`H`).
- **Phase 3 — JIT compilation** *(unscheduled)*: Compile hot pre-decoded basic blocks or traces to host native machine code on top of the scaled block cache and software TLB while preserving exact single-step fallback for traps, devices, debug mode, and observation.
- **Host-served CLINT/PLIC targets, device host-time suspension, and Multi-Hart SMP** *(unscheduled)*: External SystemC CLINT/PLIC service, suspending device callbacks, and multi-Hart scheduling with cross-Hart CLINT IPI (`MSIP`), shared reservation coherence, and cross-Hart `SFENCE.VMA`/SMC invalidation.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md).
- VirtIO, Platform, Bus, and CLI surfaces: `src/peripherals/virtio_blk.rs`, `src/executor/bus.rs`, `src/machine/platform.rs`, `src/machine/mod.rs`, `src/ram.rs`, `src/main.rs`.
- Compliance and quality gates: `scripts/check.sh`, `scripts/test_capi_smoke.sh`, `scripts/run_elf_tests.sh`, `tests/repo_policy.rs`.
