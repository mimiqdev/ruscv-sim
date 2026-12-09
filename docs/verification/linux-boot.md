# Real OpenSBI & Linux End-to-End Boot Verification

**Status:** Current

**Authority:** Verification guide and observed record for booting upstream OpenSBI v1.9 and Linux 6.12 LTS (`riscv64`) on `ruscv-sim`. Source code and passing tests define implemented behavior; [the development plan](../dev-plan.md) is the current milestone contract.

## 1. Platform Device Trees

Two warning-free Device Tree Sources matching [`src/executor/bus.rs`](../../src/executor/bus.rs) and `TickPeriod::DEFAULT` (`1 ns` per Platform tick = `1 GHz` `timebase-frequency`) live under `docs/platforms/`:

- [`docs/platforms/ruscv-virt.dts`](../platforms/ruscv-virt.dts) — default RV64GC (`--isa rv64imafdc`) + `Sstc` platform (`128 MiB` RAM at `0x8000_0000`, CLINT `0x0200_0000` at `1 GHz`, PLIC 1.0.0 `0x0C00_0000` with 31 external sources and M/S contexts, NS16550A UART `0x1000_0000` on PLIC 10, VirtIO-MMIO v2 block device `0x1000_1000` on PLIC 8, and SiFive Test Finisher syscon `0x0010_0000` for `poweroff`/`reboot`).
- [`docs/platforms/ruscv-virt-rva23.dts`](../platforms/ruscv-virt-rva23.dts) — opt-in `--isa rva23-scalar` variant advertising the 16 named RVA23 non-vector scalar ISA extensions (`Zba`, `Zbb`, `Zbs`, `Zicond`, `Zcb`, `Zfa`, `Zfhmin`, `Zicbom`, `Zicboz`, `Zicbop`, `Zimop`, `Zcmop`, `Zawrs`, `Zihintpause`, `Zihintntl`, `Zicclsm`) in `riscv,isa`/`riscv,isa-extensions` and expressing `Zic64b` via the 64-byte `riscv,cbom-block-size`, `riscv,cboz-block-size`, and `riscv,cbop-block-size` properties.

Compile a DTB locally with:

```bash
dtc -I dts -O dtb -o ruscv-virt.dtb docs/platforms/ruscv-virt.dts
```

## 2. One-Command Automated Verification

[`scripts/verify_linux_boot.sh`](../../scripts/verify_linux_boot.sh) downloads pinned, SHA-256-verified upstream binaries (OpenSBI v1.9 `fw_jump.bin`, Alpine 3.21 `riscv64` Linux `6.12.120-0-lts`, and BusyBox `1.37.0` static) into a host cache outside the checkout (`RUSCV_LINUX_BOOT_CACHE`), prints wall-clock timing and effective MIPS for each boot, and executes four end-to-end checks on the release `ruscv-sim` binary:

1. **OpenSBI v1.9 Native vs TLM+DMI parity**: boots `fw_jump.bin` into an S-mode SBI SRST shutdown payload over both default native RAM and `--transport tlm --dmi`, asserting `aclint-mtimer @ 1000000000Hz`, identical cycle counts (`5,152,278` cycles), and clean `syscon-poweroff` exit.
2. **RV64GC Linux 6.12 LTS + VirtIO-blk raw R/W**: boots to BusyBox `/init`, loads `virtio_ring`/`virtio`/`virtio_mmio`/`virtio_blk`, reads host-seeded sector 0 from `/dev/vda`, writes sector 1 + `sync`, verifies `/proc/interrupts` (`riscv-timer`, PLIC 10 `ttyS0`, PLIC 8 `virtio0`), powers off cleanly, and checks host `disk.img` persistence.
3. **RVA23 Scalar Linux 6.12 LTS + interactive TTY**: boots with `--isa rva23-scalar`, asserts OpenSBI prints the exact line `Boot HART ISA Extensions    : sstc,zicntr,zicboz,zicbom,f,d` and Linux `/proc/cpuinfo` reports the 14 Linux 6.12 visible RVA23 scalar extensions (`zicbom`, `zicboz`, `zicond`, `zba`, `zbb`, `zbs`, `zcb`, `zcmop`, `zfa`, `zfhmin`, `zawrs`, `zihintpause`, `zihintntl`, `zimop`, plus `sstc`; Linux 6.12 omits `zicbop` and `zicclsm` from `/proc/cpuinfo`, while `Zic64b` is represented by the 64-byte `riscv,cbo{m,z,p}-block-size` DT properties rather than an ISA name), injects a command over host stdin after the prompt appears, verifies standalone output lines (`HELLO-INTERACTIVE-RVA23` and the `6.12.*-0-lts` release string), and powers off cleanly.
4. **Ext4 mount & cold-reboot persistence**: formats a 4 MiB `ext4` image on `--disk`, mounts `/dev/vda` read-write on Boot 1, writes `/mnt/boot_marker`, unmounts and powers off, then cold-reboots on Boot 2 and verifies `/mnt/boot_marker` persists intact.

```bash
./scripts/verify_linux_boot.sh --require-ext4
```

## 3. Running an Interactive Linux Shell Manually

Once you have `fw_jump.bin`, uncompressed `Image`, `initramfs.cpio.gz`, and a compiled `ruscv-virt.dtb` (with `/chosen/linux,initrd-start` and `/chosen/linux,initrd-end` set to match `--initrd-addr` and the initramfs length):

```bash
cargo run --release -- run \
  --raw fw_jump.bin \
  --isa rva23-scalar \
  --ram-size 128M \
  --dtb ruscv-virt-rva23.dtb --dtb-addr 0x87000000 \
  --kernel Image \
  --initrd initramfs.cpio.gz --initrd-addr 0x85000000 \
  --disk disk.img \
  --console
```

Note on OpenSBI `fw_jump.bin` FDT relocation: upstream `fw_jump.bin` copies the input DTB from `a1` (`--dtb-addr`) to `0x8220_0000` before jumping to S-mode at `0x8020_0000`. Keep the uncompressed kernel `Image` end below `0x8220_0000` and place `--initrd-addr` / `--dtb-addr` above `0x8220_0000` (e.g., `0x8500_0000` and `0x8700_0000` inside a `128M` RAM window).

## 4. Observed Baseline (2026-12-09, Linux x86-64 release build, 1 GHz timebase)

| Case | Profile / Transport | Cycles | Wall Time | Effective Rate | Result |
| --- | --- | ---: | ---: | ---: | --- |
| OpenSBI v1.9 -> SBI SRST shutdown | `rv64imafdc` / native | 5,152,278 | 0.08 s | 67.17 MIPS | `Exit Code: 0` |
| OpenSBI v1.9 -> SBI SRST shutdown | `rv64imafdc` / `tlm --dmi` | 5,152,278 | 4.30 s | 1.20 MIPS | `Exit Code: 0` (exact cycle parity) |
| Linux 6.12.120 + BusyBox + VirtIO-blk raw R/W | `rv64imafdc` / native | 388,108,485 | 13.96 s | 27.79 MIPS | `Exit Code: 0`, host disk sector 1 verified |
| Linux 6.12.120 + BusyBox + interactive TTY | `rva23-scalar` / native | 353,415,455 | 18.49 s | 19.11 MIPS | `Exit Code: 0`, Linux 6.12 RVA23 subset + TTY verified |
| Linux 6.12.120 ext4 write (boot 1) | `rva23-scalar` / native | 385,876,376 | 19.22 s | 20.08 MIPS | `Exit Code: 0`, `/mnt/boot_marker` written |
| Linux 6.12.120 ext4 cold-reboot readback (boot 2) | `rva23-scalar` / native | 386,149,105 | 19.24 s | 20.06 MIPS | `Exit Code: 0`, `/mnt/boot_marker` persisted |
