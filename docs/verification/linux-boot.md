# Real OpenSBI & Linux End-to-End Boot Verification

**Status:** Current

**Authority:** Verification guide and observed record for booting upstream OpenSBI v1.9 and Linux 6.12 LTS (`riscv64`) on `ruscv-sim`. Source code and passing tests define implemented behavior; [the development plan](../dev-plan.md) is the current milestone contract.

## 1. Platform Device Trees

Five warning-free Device Tree Sources matching [`src/platform/bus.rs`](../../src/platform/bus.rs) and `TickPeriod::DEFAULT` (`1 ns` per Platform tick = `1 GHz` `timebase-frequency`) live under `docs/platforms/`:

- [`docs/platforms/ruscv-virt.dts`](../platforms/ruscv-virt.dts) — default RV64GC (`--isa rv64imafdc`) + `Sstc` platform (`128 MiB` RAM at `0x8000_0000`, CLINT `0x0200_0000` at `1 GHz`, PLIC 1.0.0 `0x0C00_0000` with 31 external sources and M/S contexts, NS16550A UART `0x1000_0000` on PLIC 10, VirtIO-MMIO v2 block device `0x1000_1000` on PLIC 8, and SiFive Test Finisher syscon `0x0010_0000` for `poweroff`/`reboot`).
- [`docs/platforms/ruscv-virt-rva23.dts`](../platforms/ruscv-virt-rva23.dts) — opt-in `--isa rva23-scalar` variant advertising the 16 named RVA23 non-vector scalar ISA extensions (`Zba`, `Zbb`, `Zbs`, `Zicond`, `Zcb`, `Zfa`, `Zfhmin`, `Zicbom`, `Zicboz`, `Zicbop`, `Zimop`, `Zcmop`, `Zawrs`, `Zihintpause`, `Zihintntl`, `Zicclsm`) in `riscv,isa`/`riscv,isa-extensions` and expressing `Zic64b` via the 64-byte `riscv,cbom-block-size`, `riscv,cboz-block-size`, and `riscv,cbop-block-size` properties.
- [`docs/platforms/ruscv-virt-rva23v.dts`](../platforms/ruscv-virt-rva23v.dts) — opt-in `--isa rva23-scalar --rvv` variant modeled on `ruscv-virt-rva23.dts`, adding ratified RISC-V Vector 1.0 (`v` in `riscv,isa` as `rv64imafdcv_...` and `"v"` in `riscv,isa-extensions`).
- [`docs/platforms/ruscv-virt-rva23u64.dts`](../platforms/ruscv-virt-rva23u64.dts) — opt-in `--isa rva23u64` preset variant advertising `mmu-type = "riscv,sv57"` and all implemented RVA23U64 extensions (`rva23-scalar` + `v` + `zvbb` + `zvfhmin` + `smnpm`/`ssnpm`/`supm` + `svpbmt`).
- [`docs/platforms/ruscv-virt-rva23s64.dts`](../platforms/ruscv-virt-rva23s64.dts) — opt-in `--isa rva23s64` preset variant advertising `mmu-type = "riscv,sv57"` and all implemented RVA23S64 extensions (`rva23u64` + `h` + `zihpm` + `smnpm`/`ssnpm`/`supm` + `svpbmt` + `svinval` + `svnapot` + default `svade` + `smstateen`/`ssstateen` + `sscofpmf` + `sscounterenw` + `shcounterenw`/`shvstvala`/`shtvala`/`shvstvecd`/`shvsatpa`/`shgatpa`; opt-in `svadu` omitted).

Compile a DTB locally with:

```bash
dtc -I dts -O dtb -o ruscv-virt.dtb docs/platforms/ruscv-virt.dts
```

## 2. One-Command Automated Verification

[`scripts/verify_linux_boot.sh`](../../scripts/verify_linux_boot.sh) downloads pinned, SHA-256-verified upstream binaries (OpenSBI v1.9 `fw_jump.bin`, Alpine 3.21 `riscv64` Linux `6.12.120-0-lts`, and BusyBox `1.37.0` static) into a host cache outside the checkout (`RUSCV_LINUX_BOOT_CACHE`), prints wall-clock timing and effective MIPS for each boot, and executes eight end-to-end checks on the release `ruscv-sim` binary:

1. **OpenSBI v1.9 Native vs TLM+DMI parity**: boots `fw_jump.bin` into an S-mode SBI SRST shutdown payload over both default native RAM and `--transport tlm --dmi`, asserting `aclint-mtimer @ 1000000000Hz`, identical cycle counts (`5,152,278` cycles), and clean `syscon-poweroff` exit.
2. **RV64GC Linux 6.12 LTS + VirtIO-blk raw R/W**: boots to BusyBox `/init`, loads `virtio_ring`/`virtio`/`virtio_mmio`/`virtio_blk`, reads host-seeded sector 0 from `/dev/vda`, writes sector 1 + `sync`, verifies `/proc/interrupts` (`riscv-timer`, PLIC 10 `ttyS0`, PLIC 8 `virtio0`), powers off cleanly, and checks host `disk.img` persistence.
3. **RVA23 Scalar Linux 6.12 LTS + interactive TTY**: boots with `--isa rva23-scalar`, asserts OpenSBI prints the exact line `Boot HART ISA Extensions    : sstc,zicntr,zicboz,zicbom,f,d` and Linux `/proc/cpuinfo` reports the 14 Linux 6.12 visible RVA23 scalar extensions (`zicbom`, `zicboz`, `zicond`, `zba`, `zbb`, `zbs`, `zcb`, `zcmop`, `zfa`, `zfhmin`, `zawrs`, `zihintpause`, `zihintntl`, `zimop`, plus `sstc`; Linux 6.12 omits `zicbop` and `zicclsm` from `/proc/cpuinfo`, while `Zic64b` is represented by the 64-byte `riscv,cbo{m,z,p}-block-size` DT properties rather than an ISA name), injects a command over host stdin after the prompt appears, verifies standalone output lines (`HELLO-INTERACTIVE-RVA23` and the `6.12.*-0-lts` release string), and powers off cleanly.
4. **Ext4 mount & cold-reboot persistence**: formats a 4 MiB `ext4` image on `--disk`, mounts `/dev/vda` read-write on Boot 1, writes `/mnt/boot_marker`, unmounts and powers off, then cold-reboots on Boot 2 and verifies `/mnt/boot_marker` persists intact.
5. **RVA23 + RVV 1.0 real Linux 6.12 userspace verification**: boots [`docs/platforms/ruscv-virt-rva23v.dts`](../platforms/ruscv-virt-rva23v.dts) under both `--isa rva23-scalar --rvv` (default `VLEN=128`) and `--isa rva23-scalar --rvv --vlen 256`, asserts OpenSBI reports `Boot HART Base ISA          : rv64imafdcv` and `Boot HART ISA Extensions    : sstc,zicntr,zicboz,zicbom,v,f,d` and Linux `/proc/cpuinfo` reports `rv64imafdcv`, `zve32f`, `zve32x`, `zve64d`, `zve64f`, `zve64x`, and `sstc`, and runs a freestanding static `riscv64` ELF64 userspace binary (`/bin/rvv_user_test` assembled from RVV 1.0 assembly) proving:
   - **Userspace first use & `vlenb` detection**: executes `vsetvli` and `csrr vlenb` from userspace and verifies `VLENB=16` (`VLEN=128`) and `VLENB=32` (`VLEN=256`).
   - **Full RVV 1.0 integer, memory & FP computation (V1–V4)**: runs `vid.v`, `vmv.v.i`, `vadd.vv`, `vmul.vx`, `vse32.v`/`vle32.v`, `vredsum.vs`, `vfmv.v.f`, `vfsqrt.v`, `vfmacc.vv`, `vfredosum.vs`, and `vfmv.f.s`, asserting exact checksums (`INT=138`, `FP=42300000`).
   - **Preemptive kernel vector context switch (`clone` + `wait4`)**: forks a child process (`clone(SIGCHLD)`), keeps distinct live per-register/per-lane `v1..v8` patterns, competing FP `v14` patterns, explicit `vl == VLENB / (SEW / 8)`, and distinct `vtype` configurations (`e64, m1` vs `e32, m1`) in pure-userspace loops tracked via a shared `mmap` page across `CONFIG_PREEMPT` timer ticks (driving Linux 6.12 `__riscv_v_vstate_save` / `__riscv_v_vstate_restore` without `ecall` in the vector loop, as Linux 6.12's RISC-V vector syscall ABI discards vector state on `ecall`), verifying every register and lane via `vmseq.vv` + `vcpop.m == vl` and clean `wait4` exit.
   - **Asynchronous `SIGUSR1` vector sigframe save/restore (`rt_sigaction` + `kill` + `rt_sigreturn`)**: installs a `SIGUSR1` handler, holds live per-lane sentinel values in `v2` (`s6 + i`) and `v3` (`s7 + i`) in userspace while a child sends `SIGUSR1`, clobbers `vtype`/`vl` and `v2..v3` with `0xBAD` inside the handler, returns through vDSO `rt_sigreturn`, and verifies `vl == VLENB / 8`, `vtype`, and every element of `v2` and `v3` individually via `vmseq.vv` + `vcpop.m == vl`.
6. **`RVA23U64` preset (`--isa rva23u64`)**: boots [`docs/platforms/ruscv-virt-rva23u64.dts`](../platforms/ruscv-virt-rva23u64.dts) to the BusyBox shell and powers off cleanly with `Status:     SUCCESS`, asserting OpenSBI reports `rv64imafdcv`, `sstc,zicntr,zicboz,zicbom,svpbmt,smnpm,v,f,d`, and `PMP Count : 0`, Linux `/proc/cpuinfo` reports `mmu : sv57` and the exact expected extension token set (`rv64imafdcv` + `zicbom`, `zicboz`, `zicntr`, `zicond`, `zicsr`, `zifencei`, `zihintntl`, `zihintpause`, `zimop`, `zawrs`, `zfa`, `zfhmin`, `zca`, `zcb`, `zcd`, `zcmop`, `zba`, `zbb`, `zbs`, `zvbb`, `zve32f`, `zve32x`, `zve64d`, `zve64f`, `zve64x`, `zvfhmin`, `zvkb`, `sstc`, `svpbmt`; Linux 6.12 does not surface `zicbop`, `zicclsm`, `smnpm`, `ssnpm`, or `supm` in `/proc/cpuinfo`), and `/bin/rvv_user_test` passes.
7. **`RVA23S64` preset (`--isa rva23s64`, native, `Svade` default)**: OpenSBI's `Boot HART ISA Extensions` line reflects what the DTS advertises, not simulator enforcement, so before booting Linux this check runs a freestanding bare-metal `Sv39` `Svade` probe (`svade_probe.bin`) against the built `ruscv-sim` binary with the same `--isa rva23s64` arguments—proving `menvcfg.ADUE` stays `0`, an `A=0` load raises `mcause=13` with `A` still `0`, a `D=0` store raises `mcause=15` with memory unchanged and `D` still `0`, and `--svade=false` fails as a negative control (`Exit Code:  1`). It then boots [`docs/platforms/ruscv-virt-rva23s64.dts`](../platforms/ruscv-virt-rva23s64.dts) with preset defaults to the BusyBox shell and powers off cleanly with `Status:     SUCCESS`, asserting OpenSBI reports `rv64imafdcvh`, DTS-advertised `smstateen,sscofpmf,sstc,zicntr,zihpm,zicboz,zicbom,svpbmt,svade,smnpm,ssstateen,v,f,d`, `PMP Count : 16`, and `MHPM Info : 29 (0xfffffff8)`, Linux reports `riscv-pmu-sbi: 16 firmware and 31 hardware counters`, `/proc/cpuinfo` reports `mmu : sv57` and the exact expected extension token set (`rva23u64` Linux-visible set plus `zihpm`, `smstateen`, `sscofpmf`, `svinval`, and `svnapot`, with base `rv64imafdcvh`; Linux 6.12 does not surface `zicbop`, `zicclsm`, `smnpm`, `ssnpm`, `supm`, `svade`, `ssstateen`, or `sscounterenw`/`sh*` in `/proc/cpuinfo`), and `/bin/rvv_user_test` passes.
8. **`RVA23S64` preset (`--isa rva23s64 --transport tlm --dmi`)**: runs the same bare-metal `Svade` behavioral probe over `--transport tlm --dmi` (using the same flags as the boot), then boots [`docs/platforms/ruscv-virt-rva23s64.dts`](../platforms/ruscv-virt-rva23s64.dts) over `--transport tlm --dmi` to the BusyBox shell, asserts the same OpenSBI (DTS-advertised) and `/proc/cpuinfo` (`mmu : sv57` + exact extension token set) invariants, and exits cleanly with `Status:     SUCCESS`. Note: the `ZeroDelayRam::CommitBookkeeping::commit` range-removal fix in `src/blocking/zero_delay.rs` is an enabling fix required for this M5-C `--isa rva23s64 --transport tlm --dmi` Linux 6.12 boot to finish practically (not speculative performance tuning).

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

## 4. Observed Baseline (2026-12-10, Linux x86-64 release build, 1 GHz timebase)

| Case | Profile / Transport | Cycles | Wall Time | Effective Rate | Result |
| --- | --- | ---: | ---: | ---: | --- |
| OpenSBI v1.9 -> SBI SRST shutdown | `rv64imafdc` / native | 5,152,278 | 0.07 s | 76.05 MIPS | `Exit Code: 0` |
| OpenSBI v1.9 -> SBI SRST shutdown | `rv64imafdc` / `tlm --dmi` | 5,152,278 | 4.34 s | 1.19 MIPS | `Exit Code: 0` (exact cycle parity) |
| Linux 6.12.120 + BusyBox + VirtIO-blk raw R/W | `rv64imafdc` / native | 389,027,242 | 3.28 s | 118.78 MIPS | `Exit Code: 0`, host disk sector 1 verified |
| Linux 6.12.120 + BusyBox + interactive TTY | `rva23-scalar` / native | 353,627,262 | 2.87 s | 123.04 MIPS | `Exit Code: 0`, Linux 6.12 RVA23 subset + TTY verified |
| Linux 6.12.120 ext4 write (boot 1) | `rva23-scalar` / native | 385,832,512 | 3.12 s | 123.52 MIPS | `Exit Code: 0`, `/mnt/boot_marker` written |
| Linux 6.12.120 ext4 cold-reboot readback (boot 2) | `rva23-scalar` / native | 386,111,343 | 3.18 s | 121.38 MIPS | `Exit Code: 0`, `/mnt/boot_marker` persisted |
| Linux 6.12.120 + RVV 1.0 userspace (`VLEN=128`) | `rva23-scalar --rvv` / native | 359,050,654 | 5.78 s | 62.11 MIPS | `Exit Code: 0`, `VLENB=16`, compute + 5 context switches + `SIGUSR1` restore |
| Linux 6.12.120 + RVV 1.0 userspace (`VLEN=256`) | `rva23-scalar --rvv --vlen 256` / native | 359,946,191 | 5.70 s | 63.11 MIPS | `Exit Code: 0`, `VLENB=32`, compute + 5 context switches + `SIGUSR1` restore |

### RVA23U64 & RVA23S64 Presets (2026-12-19, Linux x86-64 release build, 1 GHz timebase)

| Case | Profile / Transport | Cycles | Wall Time | Effective Rate | Result |
| --- | --- | ---: | ---: | ---: | --- |
| Linux 6.12.120 + `Sv57` + RVV 1.0 (`VLEN=128`) | `rva23u64` / native | 361,263,386 | 3.41 s | 105.99 MIPS | `Exit Code: 0`, `mmu : sv57`, exact `/proc/cpuinfo` (incl. `svpbmt`) + `rvv_user_test` |
| Linux 6.12.120 + `Sv57` + `Svade` + RVV 1.0 (`VLEN=128`) | `rva23s64` / native | 361,445,869 | 34.36 s | 10.52 MIPS | `Exit Code: 0`, `mmu : sv57`, `Svade` probe + `PMP(16)` + `31` HW PMU counters + `rvv_user_test` |
| Linux 6.12.120 + `Sv57` + `Svade` | `rva23s64` / `tlm --dmi` | 354,273,071 | 494.85 s | 0.72 MIPS | `Exit Code: 0`, `mmu : sv57`, `Svade` probe + exact `/proc/cpuinfo` |

## 5. Linux KVM Guest Verification (Milestone 5-D)

[`scripts/verify_kvm_guest.sh`](../../scripts/verify_kvm_guest.sh) boots a custom-built, SHA-pinned Linux `6.12.120` LTS (`CONFIG_KVM=y`) host kernel under `--isa rva23s64` (default `Svade` active, `256M` host RAM via a temporary copy of `docs/platforms/ruscv-virt-rva23s64.dts` with `memory@80000000` resized to `0x10000000`; the canonical `128M` M5-C DTS is untouched) and launches a single-vCPU (`-c 1 -m 64`) guest running the same `Image` through a statically linked `kvmtool` (`lkvm`).

### Pinned Sources & Reproducible Build

[`scripts/kvm/build_kvm_artifacts.sh`](../../scripts/kvm/build_kvm_artifacts.sh) caches sources and build outputs outside the checkout under `RUSCV_LINUX_KVM_CACHE` (default `${XDG_CACHE_HOME:-$HOME/.cache}/ruscv-sim/linux-kvm`), failing closed on any checksum or commit mismatch:

- **Linux 6.12 LTS**: `linux-6.12.120.tar.xz` (`https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.12.120.tar.xz`), SHA-256 `00cef364529fbbb19aa0b69b28292af615d60d395caff411c76c753e3292ac24`.
- **Kernel config fragment**: [`scripts/kvm/linux-6.12-kvm.config`](../../scripts/kvm/linux-6.12-kvm.config) (applied on top of `ARCH=riscv allnoconfig` for a `3.1 MiB` uncompressed `Image` with `CONFIG_KVM=y`, `CONFIG_SMP=n`, `CONFIG_SERIAL_8250_CONSOLE=y`, `CONFIG_SIFIVE_PLIC=y`, `CONFIG_RISCV_TIMER=y`, `CONFIG_POWER_RESET_SYSCON_POWEROFF=y`, and `CONFIG_NET`/`CONFIG_UNIX` for `lkvm`).
- **`kvmtool` (`lkvm`)**: `https://git.kernel.org/pub/scm/linux/kernel/git/will/kvmtool.git`, commit `9d878d91b34fd091339ef2b3f5166ead6dd93593`, linked statically (`LDFLAGS="-static"`) against `libfdt.a` compiled from the pinned Linux tarball (`linux-6.12.120/scripts/dtc/libfdt/`) (no multiarch `libfdt-dev:riscv64` package required).
- **OpenSBI & BusyBox**: reuses the exact M5-C pins (`opensbi-1.9-rv-bin.tar.xz` and `busybox-static-1.37.0-r15.apk`) from `RUSCV_LINUX_BOOT_CACHE`.

Build the cached artifacts inside the development container (pass `-w /tmp` when mounting a git worktree whose `.git` file points outside the mount) and run the verification script:

```bash
./scripts/kvm/build_kvm_artifacts.sh
./scripts/verify_kvm_guest.sh
```

`scripts/verify_kvm_guest.sh` verifies that `build.stamp` matches `scripts/kvm/build_kvm_artifacts.sh --print-source-stamp` (`linux_version`, `linux_sha256`, `kvmtool_sha`, `config_sha256`) before reusing cached artifacts, and validates the console log with `python3 -E` and explicit exception checks (never `assert`, so `PYTHONOPTIMIZE=1` cannot bypass validation). Offline verifier self-tests and log checks run via:

```bash
./scripts/verify_kvm_guest.sh --self-test
./scripts/verify_kvm_guest.sh --verify-log <log>
```

> Note: `Warning: KVM_SET_ONE_REG failed (sbi_ext 11)` in the `lkvm` output comes from pinned `kvmtool` probing optional SBI System Suspend (extension 11), which Linux 6.12 does not expose to KVM guests. This warning is expected and benign.

### Observed KVM Host & Guest Run (2026-12-19, Linux x86-64 release build)

Host cycles and wall time are recorded as **observation only**, with no performance claim (single-vCPU guest, recorded under Milestone 5 with the M4-A `V = 1` fast-batch exclusion active):

- **Host OpenSBI**: `Boot HART Base ISA          : rv64imafdcvh`
- **Host KVM init**:
  - `kvm [1]: hypervisor extension available`
  - `kvm [1]: using Sv57x4 G-stage page table format`
  - `kvm [1]: VMID 14 bits available`
- **Guest boot**: `SBI implementation ID=0x3 Version=0x60c78` (KVM), `kvm [1]: hypervisor extension not available` (non-nested), console marker `=== RUSCV-KVM-GUEST-READY ===`.
- **Guest `/proc/cpuinfo`**: `processor : 0`, `hart : 0`, `mmu : sv57`, `isa : rv64imafdc_zicbom_zicboz_zicntr_zicond_zicsr_zifencei_zihintntl_zihintpause_zihpm_zimop_zawrs_zfa_zfhmin_zca_zcb_zcd_zcmop_zba_zbb_zbs_zvbb_zvfhmin_zvkb_smstateen_sstc_svinval_svnapot_svpbmt`.
- **Clean teardown**: `Info: KVM session ended normally.`, `LKVM-EXIT-RC:0`, `=== RUSCV-KVM-HOST-AFTER-GUEST ===`, `kvm: exiting hardware virtualization`, `Exit Code:  0`, `Status:     SUCCESS`.
- **Host cycles & wall time (observation only)**: `366,654,812` cycles, `74.78 s` wall time.

### Post-M6-C `V = 1` Fast-Path Run (2026-12-19, Linux x86-64 release build)

With Milestone 6-C two-stage `V = 1` fast-path enablement active on top of PR #328 (`e6d4d0a`, [m6-c-v1-kvm-recovery.md](m6-c-v1-kvm-recovery.md), [m6-c-v1-results.json](m6-c-v1-results.json)):

- **`scripts/verify_kvm_guest.sh`:** `PASS` (`370,028,731` host cycles, `4.45 s` wall time; `Sv57x4` G-stage, 14-bit VMID, guest `sv57`, clean teardown).
- **Clean idle-host 5-trial benchmark (`scripts/bench_m6_baseline.py --trials 5 --overhead-trials 5 --skip-tlm --cross-prep-cycle-check --allow-overhead-fail`, `184522b`, `dirty_tree: false`):** `364,652,855` host cycles (`delta = 0` vs. M6-A/M6-B), median `4.538 s` (`80.36M` turns/s, MAD `0.53%`, **`15.44×` faster** than M6-A `70.080 s`); `V = 1` guest phase (`--fast-path-stats`) dropped from `68.215 s` (`1.44M` turns/s, `0` fast retirements) to **`0.980 s`** (`100.24M` turns/s, `97,889,094` / `98,194,980` fast-retired turns = `99.69%`, `0` `virtualized` rejections, `v1_coincident_pending_interrupt = 41`, `0` `superpage_4k_span_clips`, `0` PT-tracking overflows at peak `52 / 512`).
- **Exit gates (clean `184522b`):** `rva23u64_native` paired 5+5 vs `ef55781` = `0.9824×` (`-1.76%` turns/s, `+1.80%` wall); `rva23s64_native / rva23u64_native` main 5-trial = `0.9056×` (paired 5+5 = `0.8969×`); KVM `V = 1 / rva23u64_native` = `0.9762×`.
