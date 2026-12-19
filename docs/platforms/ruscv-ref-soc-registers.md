# `ruscv-ref-soc` Physical Memory, Interrupt, and Register Map

**Status:** Current

**Authority:** Normative hardware register and payload layout reference for Milestone 8-A pure-Rust Reference SoC (`ruscv-ref-soc`) hardware blocks implemented in [`src/platform/ref_soc_devices.rs`](../../src/platform/ref_soc_devices.rs) and wired in [`src/platform/bus.rs`](../../src/platform/bus.rs), governed by accepted [ADR-0006](../architecture/decisions/0006-multi-hart-smp-and-pluggable-soc-bus.md) (§§3.3.1, 3.3.2, 6.1, 6.2).

## 1. Physical Memory and Interrupt Map

All MMIO/ROM apertures and DRAM are strictly disjoint (`allow_ram_first_match == false`).

| Base Address | Size | Device / Window | Fetch | Atomic RMW | DMA Policy | PLIC Source |
| --- | --- | --- | --- | --- | --- | --- |
| `0x0001_0000` | `64 KiB` (`0x1_0000`) | `BootRom` (`boot-rom`) | Yes | No | None | — |
| `0x0010_0000` | `4 KiB` (`0x1000`) | `CrgSyscon` (`crg-syscon`) | No | No | None | — |
| `0x0200_0000` | `48 KiB` (`0xC000`) | Multi-hart `Clint` (`N` harts) | No | No | None | — |
| `0x0C00_0000` | `4 MiB` (`0x40_0000`) | Multi-context `Plic` (`2 * N` contexts, `64` slots / `63` usable `1..=63`) | No | No | None | — |
| `0x1000_0000` | `256 B` (`0x100`) | NS16550A `Uart16550` (byte-only) | No | No | None | `10` |
| `0x1000_1000` | `4 KiB` (`0x1000`) | Optional `VirtioMmioBlk` (`--disk`) | No | No | `RamOnly` | `8` |
| `0x1001_0000` | `4 KiB` (`0x1000`) | `RefDmaAccel` (`ref-dma-accel`) | No | No | `RamOnly` | `16` |
| `0x2000_0000` | `32 MiB` (`0x200_0000`) | `BootFlash` (`boot-flash`) | No | No | None | — |
| `0x8000_0000` | Configurable | Shared coherent DRAM (`RamSlot`) | Yes | Yes | — | — |

Board defaults for `ruscv-ref-soc`:

- `secondary_hart_reset_policy = SecondaryParkedAtReset` (Hart `0` runs, Harts `1..N-1` parked).
- `reset_vector = Some(0x0001_0000)` across `ResetKind::{Por, Software, Watchdog, Ndm}`.
- `fixed_ram_base = Some(0x8000_0000)` regardless of optional DRAM preload image base addresses.
- `warm_reboot_on_syscon_reset = true` (coincident precedence: `SysconPoweroff > SysconReset > WatchdogReset`).
- `Transport::Tlm` and `PlatformKind::Flat` fail closed with `MachineError::UnsupportedTransport`.

## 2. `BootRom` (`0x0001_0000`, `64 KiB`)

- Supports naturally aligned 1/2/4/8-byte `Fetch` and `DataRead` from an immutable `Arc<[u8]>` image (zero-padded up to `64 KiB`; images larger than `64 KiB` fail closed).
- Rejects `DataWrite` with `PhysicalTargetRejectionReason::PermissionDenied` (`StoreAccessFault`).
- Rejects `LR` / `SC` / `AMO` pre-dispatch with `PhysicalTargetRejectionReason::UnsupportedCategory` (`LoadAccessFault` for `LR`, `StoreAccessFault` for `SC` / `AMO`).
- Rejects unaligned offsets with `PhysicalTargetRejectionReason::TargetError`.
- Executes via single-step `PhysicalAccess` fetches so `run_fast_batch_on_ram` remains unaffected.

## 3. `CrgSyscon` (`0x0010_0000`, `4 KiB`)

All registers require naturally aligned 32-bit accesses; 64-bit aligned accesses are also accepted at `BOOT_STRAPS_LO` (`0x010`), `WDT_LOAD` (`0x028`), `WDT_REMAINING` (`0x038`), and `HART_BOOT_ADDR[h]` (`0x100 + h * 0x10`). Instruction fetches reject with `UnsupportedCategory`. Unmapped offsets and `h >= num_harts` reject with `Unmapped`.

| Offset | Name | Width | Access | Description |
| --- | --- | --- | --- | --- |
| `0x000` | `SYSCON_POWEROFF` | 32-bit | WO (reads `0`) | SiFive Test Finisher / `syscon-poweroff`-compatible: `0x5555` emits `SysconPoweroff(0)`; `(code << 16) \| 0x3333` emits `SysconPoweroff(if code == 0 { 1 } else { code })`; `0x7777` emits `SysconReset`. |
| `0x004` | `SYSCON_REBOOT` | 32-bit | WO (reads `0`) | `syscon-reboot`-compatible: `0x7777` emits `SysconReset` (intercepted as in-run `ResetKind::Software` warm reset when `warm_reboot_on_syscon_reset == true`). |
| `0x008` | `CLK_PLL_STATUS` | 32-bit | RO | Always returns `0x3` (`PLL_LOCKED \| CLK_READY`). Writes reject with `PermissionDenied`. |
| `0x00C` | `RESET_CAUSE` | 32-bit | RW1C | Last-cause-wins single-cause register: `0 = NONE`, `1 = POR`, `2 = SW_RESET`, `3 = WDT_RESET`, `4 = NDM_RESET`. Writing a value with `(value & reset_cause) != 0` clears `reset_cause` to `0`. |
| `0x010` | `BOOT_STRAPS_LO` | 32/64-bit | RO | Low 32 bits (or full 64 bits on 64-bit read) of `--boot-straps`. Writes reject with `PermissionDenied`. |
| `0x014` | `BOOT_STRAPS_HI` | 32-bit | RO | High 32 bits of `--boot-straps`. Writes reject with `PermissionDenied`. |
| `0x020` | `WDT_CTRL` | 32-bit | RW | Bit `0` `ENABLE`: writing `1` arms watchdog at `virtual_time + wdt_load.max(1)`; writing `0` disarms. Expiration via `on_time` disarms and emits `WatchdogReset`. |
| `0x028` | `WDT_LOAD` | 32/64-bit | RW | Watchdog timeout ticks (default `10_000_000`). Values clamped to `>= 1`. |
| `0x02C` | `WDT_LOAD_HI` | 32-bit | RW | High 32 bits of `WDT_LOAD`. |
| `0x030` | `WDT_KICK` | 32-bit | WO (reads `0`) | If armed, rearms watchdog deadline to `virtual_time + wdt_load.max(1)`. |
| `0x038` | `WDT_REMAINING` | 32/64-bit | RO | Remaining ticks until watchdog deadline (`0` when disarmed). Writes reject with `PermissionDenied`. |
| `0x03C` | `WDT_REMAINING_HI` | 32-bit | RO | High 32 bits of `WDT_REMAINING`. Writes reject with `PermissionDenied`. |
| `0x100 + h*0x10` | `HART_BOOT_ADDR[h]` | 32/64-bit | RW (`h >= 1`), RO (`h == 0`) | `h == 0` reads `0x0001_0000` and rejects writes with `PermissionDenied`. `1 <= h < num_harts` stores secondary entry PC. |
| `0x104 + h*0x10` | `HART_BOOT_ADDR_HI[h]` | 32-bit | RW (`h >= 1`), RO (`h == 0`) | High 32 bits of `HART_BOOT_ADDR[h]`. |
| `0x108 + h*0x10` | `HART_CTRL[h]` | 32-bit | RW (`h >= 1`), RO (`h == 0`) | Read: `0 = PARKED`, `1 = RUNNING`. Write `1 = START` (emits `HartControlAction::Start` only if currently `Parked`; no-op if `Running`), `2 = STOP` (emits `HartControlAction::Stop` only if currently `Running`; no-op if `Parked`). `h == 0` reads `1` and rejects writes with `PermissionDenied`. |

### `ResetKind` Time Semantics

| `ResetKind` | `CLINT.mtime` | `virtual_time` | `virtual_time_bias` | `RESET_CAUSE` | Behavior |
| --- | --- | --- | --- | --- | --- |
| `Por` | `0` | `0` | `0` | `1` (`POR`) | Full cold reconstruction (`Machine::install` / `fresh_reset`). |
| `Software` | `0` | preserved | `old_virtual_time` | `2` (`SW_RESET`) | In-run warm SoC reset; all harts reset to `reset_vector` / `SecondaryParkedAtReset`. |
| `Watchdog` | `0` | preserved | `old_virtual_time` | `3` (`WDT_RESET`) | In-run warm SoC reset triggered by `CrgSyscon` watchdog expiry. |
| `Ndm` | `0` | `0` | `0` | `4` (`NDM_RESET`) | Coordinated `fresh_reset_with_kind(ResetKind::Ndm)` reload preserving DM session state and `haltreq`. |

## 4. `RefDmaAccel` (`0x1001_0000`, `4 KiB`, PLIC IRQ `16`, `DmaPolicy::RamOnly`)

All accesses require naturally aligned 32-bit words (64-bit aligned also allowed for `SRC_ADDR` and `DST_ADDR`). Instruction fetches and `LR` / `SC` / `AMO` reject with `UnsupportedCategory`.

| Offset | Name | Width | Access | Description |
| --- | --- | --- | --- | --- |
| `0x00` | `DEV_ID` | 32-bit | RO | Magic identifier `0x5256_444D` (`"RVDM"`). |
| `0x04` | `VERSION` | 32-bit | RO | Hardware version `0x0001_0000`. |
| `0x08` | `SRC_ADDR` | 32/64-bit | RW | Source RAM physical address. |
| `0x0C` | `SRC_ADDR_HI` | 32-bit | RW | High 32 bits of `SRC_ADDR`. |
| `0x10` | `DST_ADDR` | 32/64-bit | RW | Destination RAM physical address. |
| `0x14` | `DST_ADDR_HI` | 32-bit | RW | High 32 bits of `DST_ADDR`. |
| `0x18` | `LEN` | 32-bit | RW | Transfer byte count (`1..=65536` validated on `CTRL.START`). |
| `0x1C` | `CTRL` | 32-bit | RW | Bit `0`: `START` (self-clearing). Bits `2:1`: `OP` (`0 = COPY`, `1 = XOR_KEY`, `2 = CRC32_COPY`; `3` rejected with `TargetError`). Bit `3`: `IRQ_EN`. |
| `0x20` | `STATUS` | 32-bit | RW1C | Bit `0`: `DONE` (W1C; clears level IRQ when cleared). Bit `1`: `ERR` (W1C). Bit `2`: `IRQ_PENDING` (RO mirror of `DONE && IRQ_EN`). |
| `0x24` | `XOR_KEY` | 32-bit | RW | Repeating 4-byte little-endian XOR mask used when `OP == 1`. |
| `0x28` | `CRC32` | 32-bit | RO | IEEE 802.3 CRC32 (reflected polynomial `0xEDB8_8320`) over the transferred output bytes. |
| `0x2C` | `XFER_COUNT` | 32-bit | RO | Total completed transfers since reset. |

On `CTRL.START = 1`, `RefDmaAccel` validates `OP`, `1 <= LEN <= 65536`, `dma.validate_ram_span(SRC_ADDR, LEN)`, and `dma.validate_ram_span(DST_ADDR, LEN)` **before** mutating any register, RAM byte, `STATUS`, `CRC32`, `XFER_COUNT`, or `irq_mask()`. Valid transfers read the full source buffer before writing destination bytes (overlap-safe), write through `DmaPort::write_ram` (atomically bumping `write_generation`, updating `DirtyPageLog`, and invalidating overlapping `LR` reservations), latch `STATUS.DONE = 1`, and assert level-triggered PLIC IRQ `16` whenever `IRQ_EN == 1`.

## 5. `BootFlash` (`0x2000_0000`, `32 MiB`) and Payload Header Layout

- Supports naturally aligned 1/2/4/8-byte `DataRead` from an immutable `Arc<[u8]>` image (zero-padded up to `32 MiB`; images larger than `32 MiB` fail closed).
- Rejects `Fetch` and `LR` / `SC` / `AMO` with `UnsupportedCategory`.
- Rejects `DataWrite` with `PermissionDenied`.

Deterministic 64-byte little-endian `BootFlashHeader` at offset `0x0000` (consumed by M8-B's `BootRom` loader):

| Offset | Field | Type | Description |
| --- | --- | --- | --- |
| `0x00` | `magic` | `u64` | `b"RVSFLASH"` little-endian (`0x4853_414C_4653_5652`). |
| `0x08` | `version` | `u32` | Format version (`1`). |
| `0x0C` | `flags` | `u32` | Reserved flags (`0`). |
| `0x10` | `opensbi_offset` | `u32` | Byte offset of OpenSBI `fw_dynamic.bin` from `0x2000_0000` (`0` if absent). |
| `0x14` | `opensbi_size` | `u32` | Byte size of OpenSBI `fw_dynamic.bin`. |
| `0x18` | `dtb_offset` | `u32` | Byte offset of DTB payload from `0x2000_0000`. |
| `0x1C` | `dtb_size` | `u32` | Byte size of DTB payload. |
| `0x20` | `kernel_offset` | `u32` | Byte offset of Linux kernel `Image` from `0x2000_0000`. |
| `0x24` | `kernel_size` | `u32` | Byte size of Linux kernel `Image`. |
| `0x28` | `initrd_offset` | `u32` | Byte offset of initrd/initramfs payload from `0x2000_0000`. |
| `0x2C` | `initrd_size` | `u32` | Byte size of initrd/initramfs payload. |
| `0x30` | `kernel_load_offset` | `u32` | Kernel load offset relative to `0x8000_0000` (default `0x0020_0000`, i.e. `0x8020_0000`). |
| `0x34` | `reserved` | `u32` | Zero (`0`). |
| `0x38` | `reserved2` | `u64` | Zero (`0`). |
