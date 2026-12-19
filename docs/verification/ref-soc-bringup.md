# `ruscv-ref-soc` End-to-End Software Bring-Up (Milestone 8-B)

**Status:** Current

**Authority:** Verified Milestone 8-B bring-up guide and observable evidence for `BootROM -> OpenSBI v1.9 fw_dynamic -> 4-Hart Alpine linux-lts-6.12.120-r0` SMP, out-of-tree `ruscv_ref_dma.ko` custom vendor DMA/IRQ accelerator verification (PLIC IRQ `16`), cold/warm/watchdog reset lifecycles, deterministic interactive input record/replay, and `--trace-mmio` / `--warn-mmio` bring-up diagnostics on `ruscv-ref-soc`. Hardware register definitions live in [`docs/platforms/ruscv-ref-soc-registers.md`](../platforms/ruscv-ref-soc-registers.md); milestone scope is governed by [`docs/dev-plan.md`](../dev-plan.md) and accepted [ADR-0006](../architecture/decisions/0006-multi-hart-smp-and-pluggable-soc-bus.md).

## Verification Level

- **Level reached:** Public CLI + End-to-End Reference SoC Virtual Platform (`ruscv-ref-soc`) with real `BootROM -> OpenSBI v1.9 fw_dynamic.bin -> 4-hart Alpine linux-lts-6.12.120-r0` SMP userspace and out-of-tree Linux kernel module (`ruscv_ref_dma.ko`).
- **Pending separate idle-host gate:** The formal quiet idle-host Milestone 8 Exit Gate `scripts/bench_m6_baseline.py` paired performance campaign and full `ruscv-virt` ACT4/Sail/Linux/KVM regression campaign are scheduled separately once PR #335 (M8-A) merges and the host is idle.

## Components and Pinned Artifacts

All software artifacts reuse the exact existing SHA-256 pins (zero new external artifact pins):

| Artifact | Purpose | Source Script / Location |
| --- | --- | --- |
| Bare-metal RV64 `BootROM` (`<= 64 KiB`) | Cold/warm/watchdog entry at `0x0001_0000`, `CrgSyscon` init & strap readout (`1 <= num_harts <= 32`), strict `BootFlash` bounds/alignment/disjointness validation, `struct fw_dynamic_info`, secondary hart release trampoline | [`scripts/ref_soc/bootrom.S`](../../scripts/ref_soc/bootrom.S), [`scripts/ref_soc/bootrom.ld`](../../scripts/ref_soc/bootrom.ld) |
| `BootFlash` packer (`23,603,096` bytes `<= 32 MiB`) | Deterministic 64-byte `RVSFLASH` v1 header and 64-byte-aligned payload packing | [`scripts/ref_soc/pack_bootflash.py`](../../scripts/ref_soc/pack_bootflash.py) |
| 4-hart Reference SoC Device Tree | Zero-warning `dtc` DTS (`riscv,ndev = <63>`, `/chosen/opensbi-config`, `syscon-poweroff` / `syscon-reboot`, `dma-accel@10010000` IRQ `16`, `boot-flash@20000000`, `4` `sv57` CPUs) | [`docs/platforms/ruscv-ref-soc-4cpu.dts`](../platforms/ruscv-ref-soc-4cpu.dts) |
| Out-of-tree DMA/IRQ kernel module (`ruscv_ref_dma.ko`) | Binds `ruscv,ref-dma-accel` (`0x1001_0000`, PLIC hwirq `16`), runs `COPY`, `XOR_KEY`, and `CRC32_COPY` DMA transfers with `devm_request_irq()` completion wakeup, verifies every byte & hardware IEEE 802.3 CRC32 | [`scripts/ref_soc/kmod/ruscv_ref_dma.c`](../../scripts/ref_soc/kmod/ruscv_ref_dma.c), [`scripts/ref_soc/kmod/Makefile`](../../scripts/ref_soc/kmod/Makefile) |
| Static `/dev/mem` & `rdtime` helper | Guest userspace helper for `CrgSyscon.RESET_CAUSE`, `WDT_LOAD` / `WDT_CTRL`, and `rdtime` (OpenSBI PMP restricts direct S/U-mode reads of `CLINT.mtime`) | [`scripts/ref_soc/ref_soc_mmio.c`](../../scripts/ref_soc/ref_soc_mmio.c) |
| End-to-end verification script | Reproducible build, `vermagic` check, 3-boot lifecycle run, 4-hart record/replay parity check, and strict `--validate-log` validator | [`scripts/verify_ref_soc.sh`](../../scripts/verify_ref_soc.sh) |

DRAM load map used by `BootROM`:

| Address | Payload |
| --- | --- |
| `0x8000_0000` | OpenSBI v1.9 `fw_dynamic.bin` (`277,880` bytes) |
| `0x8020_0000` | Alpine `linux-lts-6.12.120-r0` `Image` (`22,359,552` bytes) |
| `0x8500_0000` | BusyBox `1.37.0-r15` + `ruscv_ref_dma.ko` + `ref_soc_mmio` initramfs (`959,704` bytes lifecycle / `959,302` bytes replay) |
| `0x8700_0000` | Compiled `ruscv-ref-soc-4cpu.dtb` (`5,864` bytes) |
| `0x8710_0000` | 48-byte little-endian `struct fw_dynamic_info` (`magic = 0x4942534f`, `version = 2`, `next_addr = 0x80200000`, `next_mode = 1`, `options = 0`, `boot_hart = 0`) |
| `0x8710_0100` | 16-byte shared secondary-hart handoff block `(dtb_paddr, fw_dynamic_info_paddr)` |

## Reproducing the Bring-Up

Run from the repository root (all build artifacts stay under `target/ref-soc/` and `target/tmp/`):

```bash
TMPDIR="$PWD/target/tmp" ./scripts/verify_ref_soc.sh
```

To run only the strict log (and optional simulator-side `crg-syscon` trace) validator (including negative testing):

```bash
./scripts/verify_ref_soc.sh --validate-log target/ref-soc/out/last-lifecycle.log --validate-trace target/ref-soc/out/last-crg-trace.jsonl
```

### `--boot-straps`, `--cpus`, and DTB CPU Count

On `ruscv-ref-soc`, the lower byte (`straps[7:0]`) of `--boot-straps` encodes the number of architectural harts (`num_harts`) that `BootROM` releases into OpenSBI. `BootROM` enforces `1 <= num_harts <= 32` (`MAX_SMP_HARTS`) and fails closed with `BOOTROM_FAIL: invalid_harts` and non-zero `SYSCON_POWEROFF` (`0x00013333`) for `0` or values `> 32` without touching unmapped `HART_BOOT_ADDR[h]` registers. Always keep `straps[7:0]`, `--cpus`, and the number of `/cpus/cpu@*` nodes in the DTB equal (e.g., `--boot-straps 0x4 --cpus 4` with `docs/platforms/ruscv-ref-soc-4cpu.dts`).

Cross-compilation uses host `riscv64-linux-gnu-gcc` + kernel build prerequisites when available, or falls back automatically to Docker image `ruscv-sim-kvm-builder:local` (`RUSCV_REF_SOC_DOCKER_IMAGE`).

## Verified Results

Observed output from `TMPDIR="$PWD/target/tmp" ./scripts/verify_ref_soc.sh` (`feat/m8-b-ref-soc-bringup-v2`):

```text
reference vermagic (bfq.ko.gz): vermagic=6.12.120-0-lts SMP preempt mod_unload riscv
bootrom.bin: 1702 bytes
built vermagic (ruscv_ref_dma.ko): vermagic=6.12.120-0-lts SMP preempt mod_unload riscv
packed .../bootflash_lifecycle.bin: 23603094 bytes (opensbi=277880@0x40, dtb=5864@0x43dc0, kernel=22359552@0x454c0, initrd=959702@0x15982c0)
    BootROM banners:  ['POR', 'SW_RESET', 'WDT_RESET'] (codes=['0x1', '0x2', '0x3'], straps=['0x4', '0x4', '0x4'], rom_mtimes=['0xb', '0xb', '0xb'])
    Linux mtimes:     boot1=0x188c8e70 boot2=0x188cb1bd boot3=0x187e2342
    crg-syscon trace: POR(vt=7,mt=7) -> REBOOT(vt=424879135,mt=424879135) -> SW_RESET(vt=424879143,mt=7) -> WDT_ARM(vt=839471008,mt=414591872) -> WDT_RESET(vt=849471015,mt=7) -> POWEROFF(vt=1262436208,mt=412965200) (36 crg-syscon records)
    /proc/cpuinfo:    processors=['0', '1', '2', '3'] mmu=['sv57', 'sv57', 'sv57', 'sv57']
    riscv-timer:      [170, 184, 217, 296]
    IPI resched/call: [108, 53, 38, 58] / [80, 155, 138, 65]
    ruscv_ref_dma:    xfers=3 irqs=3 virq=14 crcs=(0x401175e6, 0x44f7520d, 0x3814f010)
    /proc/interrupts: 14:          3          0          0          0  SiFive PLIC  16 Edge      ruscv-ref-dma
    PASS: continuous 3-boot POR -> SW_RESET -> WDT_RESET -> poweroff lifecycle verified (with crg-syscon virtual_time trace)
    PASS: record == replay1 == replay2 (byte-identical, 413530676 turns, 92 recorded UART RX events)
==> ALL RUSCV-REF-SOC M8-B CHECKS PASSED
```

Key kernel module and lifecycle log lines from Session 1 (`target/ref-soc/out/last-lifecycle.log`):

```text
[BootROM] ruscv-ref-soc reset_cause=POR (0x1) straps=0x4 mtime=0xb
[BootROM] loaded opensbi=0x43d78 dtb=0x16e8 kernel=0x1552e00 initrd=0xea4d6
[BootROM] jumping to OpenSBI fw_dynamic @ 0x80000000 (harts=0x4)
...
BOOT1_RESET_CAUSE=0x00000001
BOOT1_MTIME=0x00000000188c8e70
[    0.328832] ruscv_ref_dma 10010000.dma-accel: COPY: OK len=4096 src_dma=0x00000000828e4000 dst_dma=0x00000000828e3000 crc32=0x401175e6
[    0.329281] ruscv_ref_dma 10010000.dma-accel: XOR_KEY: OK len=4096 src_dma=0x00000000828e4000 dst_dma=0x00000000828e3000 crc32=0x44f7520d
[    0.329711] ruscv_ref_dma 10010000.dma-accel: CRC32_COPY: OK len=4096 src_dma=0x00000000828e4000 dst_dma=0x00000000828e3000 crc32=0x3814f010
[    0.329732] ruscv_ref_dma: SELFTEST PASS dev_id=0x5256444d version=0x00010000 transfers=3 xfer_count=3 irqs=3 virq=14 crc_copy=0x401175e6 crc_xor=0x44f7520d crc32=0x3814f010
 14:          3          0          0          0  SiFive PLIC  16 Edge      ruscv-ref-dma
...
[BootROM] ruscv-ref-soc reset_cause=SW_RESET (0x2) straps=0x4 mtime=0xb
BOOT2_RESET_CAUSE=0x00000002
BOOT2_MTIME=0x00000000188cb1bd
BOOT2_WDT_ARMED=1
...
[BootROM] ruscv-ref-soc reset_cause=WDT_RESET (0x3) straps=0x4 mtime=0xb
BOOT3_RESET_CAUSE=0x00000003
BOOT3_MTIME=0x00000000187e2342
=== REF-SOC-POWEROFF ===
Exit Code:  0
Cycles:     1256970962
Status:     SUCCESS
```

Twenty-eight synthetic negative controls against `--validate-log` / `--validate-trace` / `--validate-replay-log` (`sw_reset_rom_mtime_0x10000000`, `boot3_linux_mtime_0x0`, `bad_crc_deadbeef`, `sw_reset_cause_code_0x1`, `dma_virq_mismatch_21`, `insmod_cant_insert`, `bootrom_fail_marker`, `boot2_after_exit`, `bad_cause_order`, `zero_dma_irq`, `wrong_hwirq`, `missing_dma_pass`, `sw_reset_vt_reset_to_0`, `wdt_reset_vt_reset_to_0`, `wdt_minus_9999999`, `delete_wdt_load`, `boot2_user_cause_0x1`, `user_crg_mtime_zero`, `boot2_strap_0x0`, `boot1_linux_mtime_max`, `crc32_trailing_bad` lifecycle/replay, `echoed_selftest_pass` lifecycle/replay, `ruscv_ref_dma_other` lifecycle/replay, `extra_replay_verified_rc1`, `replay_missing_verified_line`, `replay_nonzero_rc`, `replay_bad_crc`, `replay_bad_irq_row`) all failed closed with non-zero exit status.

## Debugging Bring-Up with `--trace-mmio`, `--trace-mmio-filter`, and `--warn-mmio`

Enable structured JSONL tracing and stderr warnings when bringing up firmware or custom MMIO peripherals on `ruscv-ref-soc`. Add `--trace-mmio-filter <all|device|start..end>` (for example `crg-syscon`; an empty string `""` selects `all`, matching `MmioTraceFilter::parse`) to keep long multi-boot Linux traces compact while recording exact `(virtual_time, mtime)` pairs at every reset boundary:

```bash
./target/release/ruscv-sim run \
    --board ruscv-ref-soc \
    --bootrom target/ref-soc/out/bootrom.bin \
    --boot-straps 0x4 \
    --cpus 4 --isa rva23s64 --ram-size 128M \
    --trace-mmio target/tmp/ref-soc-trace.jsonl \
    --trace-mmio-filter crg-syscon \
    --warn-mmio --max-cycles 40
```

Sample records emitted during the first `BootROM` cycles (Hart `0` fetching `boot-rom` at `0x10000` and polling `crg-syscon.CLK_PLL_STATUS` at `0x100008`):

```json
{"access":"Fetch","device":"boot-rom","hart_id":0,"mtime":0,"offset":"0x0","old_value":null,"paddr":"0x0000000000010000","pc":"0x0000000000010000","privilege":"Machine","seq":0,"status":"Ok","value":"0x22f3","virtual_time":0,"width":2}
{"access":"Read","device":"crg-syscon","hart_id":0,"mtime":3,"offset":"0x8","old_value":null,"paddr":"0x0000000000100008","pc":"0x000000000001000c","privilege":"Machine","seq":8,"status":"Ok","value":"0x3","virtual_time":3,"width":4}
```

Practical notes for `BootROM` and Linux driver bring-up:

- Link bare-metal `BootROM` images with `-fno-pie -no-pie -mcmodel=medany -Wl,--build-id=none` so `la` emits PC-relative `auipc + addi` rather than GOT-indirect loads.
- On OpenSBI-booted systems, `CLINT.mtime` (`0x0200_BFF8`) is PMP-protected from S/U-mode; read time from Linux userspace via the `rdtime` CSR (`ref_soc_mmio rdtime`).
- `ruscv_ref_dma.ko` requires `KERNELRELEASE=6.12.120-0-lts` and Alpine's `config-6.12.120-0-lts` (with `CONFIG_MODULE_SIG_ALL` cleared for out-of-tree unsigned builds since `CONFIG_MODULE_SIG_FORCE` and `CONFIG_MODVERSIONS` are both off).
