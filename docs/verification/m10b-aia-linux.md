# Milestone 10-B Part 2: AIA Device Trees and 4-Hart Linux Verification

**Status:** Current

**Authority:** Verification record for Milestone 10-B part 2 under accepted [ADR-0008](../architecture/decisions/0008-advanced-interrupt-architecture.md) (§§3, 4.4, 5.1–5.3, 8, 10) and the current [development plan](../dev-plan.md). Source code and passing tests define implemented behavior; this record reports commands that were run and results that were observed. Evidence reaches the component and real-OS levels; no ACT4-level AIA conformance is claimed (ADR-0008 §10).

## 1. Device trees

Two 4-CPU AIA trees were added under `docs/platforms/`, leaving all existing trees unchanged:

- [`docs/platforms/ruscv-virt-4cpu-aplic.dts`](../platforms/ruscv-virt-4cpu-aplic.dts) — APLIC direct delivery, both domains using `interrupts-extended`.
- [`docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts`](../platforms/ruscv-virt-4cpu-aplic-imsic.dts) — APLIC MSI delivery, with M-level and S-level `riscv,imsics` nodes and both domains naming them through `msi-parent`.

Both follow the ADR-0008 §5.2 contract: both APLIC domains declare `riscv,num-sources = <31>`; the root domain has `riscv,children = <&aplic_s>` and `riscv,delegation = <&aplic_s 1 31>`; the UART (10) and VirtIO-blk (8) devices route to the S-level domain with `<10 4>` / `<8 4>` level-high specifiers; every CPU adds `smaia` and `ssaia`; there is no PLIC node. The MSI tree places the M-level IMSIC at `0x2400_0000` (4 KiB per Hart, `0x4000` total), the S-level IMSIC at `0x2800_0000` (32 KiB per Hart including guest files, `0x2_0000` total) with `riscv,num-ids = <255>` and `riscv,guest-index-bits = <3>`, and `riscv,hart-index-bits = <2>` for the four Harts.

Both trees compile with zero warnings under `dtc`; `tests/m10b2_aia_linux.rs` runs `dtc -I dts -O dtb` on both trees and asserts the properties above.

## 2. Scripted 4-Hart Linux 6.12.120 verification

[`scripts/verify_linux_smp.sh`](../../scripts/verify_linux_smp.sh) now accepts `--aia none|aplic|aplic-imsic` (default `none`) and reuses the existing pinned OpenSBI v1.9, Alpine `linux-lts-6.12.120-r0`, and BusyBox artifacts with no pin changes. No-option behavior still selects [`docs/platforms/ruscv-virt-4cpu.dts`](../platforms/ruscv-virt-4cpu.dts) and keeps the PLIC checks. `--aia aplic` and `--aia aplic-imsic` select the corresponding AIA tree, pass `--aia` to the simulator, and run the same console, VirtIO-blk ext4 payload, affinity, parallel stress, futex, RVV, CPU hotplug, and clean poweroff checks.

Runs below were executed on code commit `766a988` (`RUSCV_SIM_BIN` pointed at the release binary built from the same `src/`, which is unchanged by this PR):

| Command | Observed result |
| --- | --- |
| `scripts/verify_linux_smp.sh` | 3/3 PASS: OpenSBI `fw_dynamic.bin` handoff `15,332,362` turns; 4-Hart SMP `658,886,474` turns in `41.65s`; futex `parent=0 child=2 waited=33 woke=32`; RVV `cpus=[1,3] ctx_switches=[5,5]`; `virtio0` IRQ `[39,0,0,0] -> [39,11,0,0] -> [39,11,7,0]`; record == replay1 == replay2 byte-identical `391,959,712` turns, `53` UART RX events |
| `scripts/verify_linux_smp.sh --aia aplic` | 3/3 PASS: OpenSBI handoff `17,303,933` turns; 4-Hart SMP `661,308,499` turns in `30.67s`; futex `parent=0 child=2 waited=33 woke=32`; RVV `cpus=[1,3] ctx_switches=[5,4]`; `virtio0` IRQ `[40,0,0,0] -> [40,10,0,0] -> [40,10,7,0]`; record == replay1 == replay2 byte-identical `394,359,358` turns, `53` UART RX events |
| `scripts/verify_linux_smp.sh --aia aplic-imsic` | 3/3 PASS: OpenSBI handoff `24,136,317` turns; 4-Hart SMP `664,304,442` turns in `31.25s`; futex `parent=0 child=2 waited=33 woke=32`; RVV `cpus=[1,3] ctx_switches=[4,4]`; `virtio0` IRQ `[0,39,0,0] -> [0,50,0,0] -> [0,50,7,0]`; trace `40,922` records; record == replay1 == replay2 byte-identical `399,569,030` turns, `53` UART RX events |

### 2.1 IRQ chip names

The Linux chips named in `/proc/interrupts` are taken from the driver sources and confirmed by the real logs:

- Direct mode: the S-level APLIC driver uses `APLIC-DIRECT` (`drivers/irqchip/irq-riscv-aplic-direct.c`). On this tree the UART action row `ttyS0` and the VirtIO-blk action row `virtio0` both print `APLIC-DIRECT 10` / `APLIC-DIRECT 8`.
- MSI mode: the APLIC MSI template starts as `APLIC-MSI` (`drivers/irqchip/irq-riscv-aplic-msi.c`), and the MSI device-domain allocator appends the device name (`kernel/irq/msi.c`), giving `APLIC-MSI-d000000.interrupt-controller` for the S-level APLIC node. Both `ttyS0` and `virtio0` rows print that chip name.
- PLIC mode retains the existing `SiFive PLIC` rows.

In both AIA modes the validator parses every `/proc/interrupts` snapshot (`IRQ-BEFORE`, `IRQ-AFTER-CPU1`, `IRQ-AFTER-CPU2`, `IRQ-FINAL`) and requires exactly one `ttyS0` and one `virtio0` row with the expected chip name and hwirq (`10` / `8`). It also requires the real Linux driver lines: `riscv-intc: 64 local interrupts mapped using AIA`, the S-level APLIC direct or MSI-forwarding message, and for MSI mode the S-level IMSIC geometry (`hart-index-bits: 2, guest-index-bits: 3`, `per-CPU IDs 255 at base address 0x0000000028000000`), `providing IPIs using interrupt 1`, and no SBI IPI fallback.

### 2.2 MSI-mode IPIs and the MMIO trace proof

In `aplic-imsic` mode the Linux SMP run adds:

```text
--trace-mmio <trace.jsonl> --trace-mmio-filter 0x02000000..0x28020000
```

The filter captures CLINT, UART, both APLIC domains, VirtIO-blk, and both IMSIC apertures. The validator requires all of the following:

- Non-zero IPI counts on all four CPUs in `/proc/interrupts` (`IPI0`/`IPI1` resched + call, existing check) and IMSIC IPI ownership in dmesg (`riscv-imsic: interrupt-controller@28000000: providing IPIs using interrupt 1`).
- Supervisor-mode doorbell writes of value `1` (`IMSIC_IPI_ID`) to each of the four S-level IMSIC pages `0x2800_0000 + hart * 0x8000`. Observed counts per Hart: `[246, 345, 288, 261]`.
- Platform-origin (`hart_id`, `pc`, and `privilege` all null) APLIC-forwarded MSI writes to S-level IMSIC pages. Observed: `879` such writes.
- **Precise "after boot" definition:** the boot boundary is the last UART THR trace write (device `uart16550`, write to offset `0x0`, width 1) of the `=== RUSCV-SMP-READY ===` marker emitted by `/init` after mounting `/proc`, `/sys`, and `/dev` and before the test script's IRQ, virtio, ext4, stress, RVV, and hotplug stages begin. On the final run that boundary was trace sequence `27408`.

All CLINT `msip` writes anywhere in the trace must be 4-byte `Ok` writes from Machine mode with a PC inside OpenSBI firmware (`0x8000_0000 .. 0x8020_0000`; Linux is linked at `0x8020_0000`). No Supervisor/User-mode CLINT `msip` write is accepted. After the boot boundary, the only accepted CLINT `msip` writes are the OpenSBI HSM hotplug events for the three non-boot Harts: one offline clear (`msip=0` from the target Hart), one HSM start broadcast (`msip=1` to the target Hart from another Hart), and one wake clear (`msip=0` from the target Hart), in that order for each Hart; exactly 3 starts and 6 clears in total. Those are M-mode OpenSBI writes at `0x8002_7d00` / `0x8002_7d3a`, because OpenSBI's `sbi_hsm_hart_start()` uses `sbi_ipi_raw_send(hartindex, true)` (all IPI devices, including the ACLINT MSWI) while Linux itself sends S-mode IPIs directly through IMSIC identity 1 (`IMSIC_IPI_ID`). Any S-mode IPI request routed through CLINT would add non-Machine writes or extra/paired `msip` writes and fail closed.

### 2.3 Negative controls

[`tests/m10b2_aia_linux.rs`](../../tests/m10b2_aia_linux.rs) (`4/4` passing) invokes `scripts/verify_linux_smp.sh --validate-log ... [--validate-trace ...]` against synthetic logs/traces:

- Accepts valid synthetic logs in `none`, `aplic`, and `aplic-imsic` modes.
- Rejects a PLIC-tree log under both AIA modes, a direct log under `aplic-imsic`, an MSI log under `aplic`, and wrong IRQ chip names on UART or virtio rows.
- Rejects MSI logs without a trace, S-mode CLINT `msip` writes, extra post-boot CLINT `msip` starts, missing S-level IMSIC IPI pages, missing Platform-origin APLIC MSI writes, and SBI IPI fallback log lines.

## 3. Part-1 ad-hoc initramfs `EFAULT` investigation

The unmodified `scripts/verify_linux_smp.sh` on `main` (`e3d9ddb`) passed 3/3, so the `/init` `EFAULT` (`-14`) was not a simulator regression. The ad-hoc artifacts from part 1 left in `/tmp/aia-check` were inspected and reproduced:

- Both ad-hoc initramfs archives contain a `/bin/busybox` of `321,024` bytes (`sha256 b7fa4c57...`), while the pinned Alpine BusyBox static binary is `989,016` bytes (`sha256 bc48f6c0...`). The archived file is byte-for-byte the first `321,024` bytes of the pinned binary.
- That truncated ELF still declares its second writable `PT_LOAD` at file offset `975,600` with `p_filesz 12,349`, `p_memsz 19,968`, all beyond EOF. Linux `binfmt_elf.c` maps the segment and calls `padzero()` on the writable BSS tail; the fault beyond the truncated file returns `-EFAULT`, producing `Failed to execute /init (error -14)` and then `Starting init: /bin/sh exists but couldn't execute it (error -14)`. The same broken archive failed identically in PLIC, `aplic`, and `aplic-imsic` runs because the failure occurred before any interrupt-controller use.
- Repair reproduction: copying the same ad-hoc rootfs while replacing `bin/busybox` with the full pinned BusyBox, rebuilding the gzipped newc cpio, and updating only `linux,initrd-end` in the same DTB made the same kernel and hardware path boot to `=== AIA-LINUX-READY ===`, `CPUS=4`, `/proc/interrupts` with `APLIC-DIRECT` rows, and clean poweroff (`Exit Code: 0`, `395,412,621` cycles, `15.93s`).

No simulator bug was found or worked around.

## 4. Gate and level claims

- `PATH=<riscv toolchain>:$PATH RISCV_REQUIRE_RISCV_TOOLCHAIN=1 scripts/check.sh` was run on the final documentation commit (fmt, check, clippy, all tests including `tests/m10b2_aia_linux.rs`, doc, repo policy).
- No files under `src/` changed in this PR, so Stage 6 mutation controls and the paired `4bb1b8f` benchmark are not triggered; AIA-off PLIC behavior was re-verified on release with `scripts/verify_linux_smp.sh`.
- Levels reached: component (device-tree and validator tests), public ELF (existing AIA part-1 tests unchanged), and real OS (4-Hart Linux 6.12.120 in both AIA modes). Not claimed: ACT4 AIA conformance (no AIA coverage in the pinned ACT4), KVM guest/checkpoint/replay (M10-C).
