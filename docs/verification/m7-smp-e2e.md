# Milestone 7-C: Multi-Hart OpenSBI v1.9 & Linux `6.12.120` SMP Verification

**Status:** Current

**Authority:** Verification report and observed record for Milestone 7-C multi-hart OpenSBI v1.9 (`fw_jump.bin` and `fw_dynamic.bin`), Alpine `linux-lts-6.12.120-r0` 4-hart SMP boot, PLIC IRQ affinity migration, parallel RVV/ext4 stress, OpenSBI HSM CPU hotplug, and fail-closed deterministic input record/replay (`--record-inputs` / `--replay-inputs`) under accepted [ADR-0006](../architecture/decisions/0006-multi-hart-smp-and-pluggable-soc-bus.md). Source code and passing tests define implemented behavior; [the development plan](../dev-plan.md) is the current milestone contract.

## 1. Multi-Hart Platform Device Trees

Two warning-free multi-hart Device Tree Sources matching [`src/platform/bus.rs`](../../src/platform/bus.rs) (`riscv,ndev = <31>`, `mmu-type = "riscv,sv57"`, `rva23s64` extensions, `1 GHz` `timebase-frequency`) live under `docs/platforms/`:

- [`docs/platforms/ruscv-virt-2cpu.dts`](../platforms/ruscv-virt-2cpu.dts) — 2 harts (`cpu@0`, `cpu@1`), 4 PLIC M/S contexts.
- [`docs/platforms/ruscv-virt-4cpu.dts`](../platforms/ruscv-virt-4cpu.dts) — 4 harts (`cpu@0..3`), 8 PLIC M/S contexts.

Both compile cleanly with zero warnings under plain `dtc`:

```bash
dtc -I dts -O dtb -o target/tmp/2cpu.dtb docs/platforms/ruscv-virt-2cpu.dts
dtc -I dts -O dtb -o target/tmp/4cpu.dtb docs/platforms/ruscv-virt-4cpu.dts
```

## 2. Reproducible 4-Hart SMP Real-OS Verification

[`scripts/verify_linux_smp.sh`](../../scripts/verify_linux_smp.sh) reuses the exact pinned upstream artifacts in `RUSCV_LINUX_BOOT_CACHE` (zero pin changes):

- OpenSBI `v1.9` (`opensbi-1.9-rv-bin.tar.xz`, SHA-256 `7deb9e0ca589aa365b8588cae310f615dea68ba18b63917dd059b39577a59e9b`): `fw_jump.bin` and `fw_dynamic.bin`
- BusyBox `1.37.0-r15` (`busybox-static-1.37.0-r15.apk`, SHA-256 `c64680d39584a16cb579dc79fdfd9b729ec9b0d8c9620054335420dcdee97224`)
- Alpine `linux-lts-6.12.120-r0.apk` (SHA-256 `c18bd127aaa17067569026708175e37b8a03b5cfc8a94c034b6aa82ed2f32dce`, `CONFIG_SMP=y`, `CONFIG_NR_CPUS=4`, `CONFIG_HOTPLUG_CPU=y`)

Observed results on the release `ruscv-sim` binary (base `93d3e090ed74add02e5610d08d1921ad1856c2c4` + M7-C v3):

| Check | Result |
| --- | --- |
| `[1/3]` OpenSBI v1.9 `fw_dynamic.bin` 4-hart handoff (`--cpus 4 --fw-dynamic-info`, 48-byte `struct fw_dynamic_info` in `a2`) | PASS (`Platform HART Count : 4`, `15,332,362` turns in `0.64s`, `23.88M` turns/s, `Status: SUCCESS`) |
| `[2/3]` 4-hart Alpine Linux `6.12.120` SMP (`--isa rva23s64 --cpus 4`, `fw_jump.bin`, `ruscv-virt-4cpu.dts`) | PASS (`655,837,198` turns in `40.15s`, `16.34M` turns/s, clean `poweroff -f` exit `0`) |
| `/proc/cpuinfo` | `processors=['0', '1', '2', '3']`, `mmu=['sv57', 'sv57', 'sv57', 'sv57']` |
| `/proc/interrupts` per-CPU timers & IPIs | `riscv-timer`: `[330, 423, 287, 454]`; `IPI resched`: `[72, 59, 56, 105]`; `IPI call`: `[183, 188, 233, 95]` |
| PLIC external IRQ `virtio0` & `/proc/irq/<irq>/smp_affinity` migration | before: `[39, 0, 0, 0]`; after `smp_affinity=2` (CPU 1): `[39, 11, 0, 0]`; after `smp_affinity=4` (CPU 2): `[39, 11, 7, 0]` |
| Verified `ext4` mount, payload checks & unmount | `/proc/mounts` confirmed `/dev/vda /mnt ext4`; byte-exact `cmp` verification passed on CPU 1, CPU 2, and concurrent stress (`EXT4_CPU1_VERIFY=PASS`, `EXT4_CPU2_VERIFY=PASS`, `CONCURRENT_EXT4=PASS`, `EXT4_UMOUNT=PASS`) |
| Concurrent userspace stress (`ext4` mounted) | 4 parallel pipe/subshell workers (`WORKER_0..3_SUM=820`), concurrent verified `ext4` R/W/fsync worker, real Linux `SYS_futex(98)` `FUTEX_WAIT_PRIVATE`/`FUTEX_WAKE_PRIVATE` ping-pong across CPU `0` and CPU `2` (`rounds=16`, `final=32`, `waited=33`, `woke=32`, strict return-value checking), and 2 concurrent pinned RVV 1.0 workers on CPU `1` (`CTX_SWITCH=PASS:4`) and CPU `3` (`CTX_SWITCH=PASS:5`) with non-overlapping delimiters (`VLENB=16`, `COMPUTE=PASS`, `SIG_RVV=PASS`), all 8 exiting `0` (`distinct CPUs: [0, 1, 2, 3]`) |
| OpenSBI HSM CPU hotplug | `cpu1`, `cpu2`, `cpu3` each offlined (`0`) and brought back online (`1`) cleanly |
| `[3/3]` Deterministic 4-hart interactive input record & replay | PASS: `record == replay1 == replay2` byte-identical (`392,709,141` turns, `53` recorded `UartRx` events) |

Strict negative probes also verified rejection of `EXT4_FAIL`, single RVV worker blocks, `CTX_SWITCH=PASS:0` (`< 4`), and substituting `SYS_futex` `98` -> `9999` in a disposable copy under `target/tmp/` (`FUTEX_FAIL: wait_errno=-38`, `PARALLEL_RC=0:0:0:0:0:1:0:0`, validator exit `1`).

## 3. Component & Integration Replay / CLI Tests

- [`tests/m7c_smp_cli_and_replay.rs`](../../tests/m7c_smp_cli_and_replay.rs) (`13/13` passing):
  - CLI validation for `--cpus` (`1..=32`, rejecting `0`, `33`, `--cpus > 1 --transport tlm`), `--smp-slice` (rejecting `0`), `--record-inputs` / `--replay-inputs` (rejecting simultaneous use, `--transport tlm` with and without `--dmi`, `--rbb-port`, `--halted`, and verifying CLI replay parity & mismatch rejection).
  - OpenSBI `fw_jump` and `fw_dynamic` (`FwDynamicInfo` 48-byte encoding + `a0 = mhartid`, `a1 = dtb_paddr`, `a2 = fw_dynamic_info_paddr`) across `install` and `fresh_reset`.
  - Automatic `fw_dynamic_info` placement avoiding all occupied physical RAM spans (including `--kernel` at `0x803ff000` in 4 MiB RAM) while explicit colliding `--boot-a2 0x803ff000` still fails closed.
  - Bit-identical multi-hart record & replay across `UartRx`, `ExternalIrqLevel`, and `FromhostWrite` events in canonical `(virtual_time, source_id, admission_seq)` order (including shuffled JSONL event lines at matching timestamps).
  - Strict replay JSON header, duplicate-key & admission-sequence validation: rejecting duplicate JSON keys at header (`"num_harts":4,"num_harts":1`), event (`"admission_seq":2,"admission_seq":0`), and nested `payload` levels plus trailing tokens before deserializing `serde_json::Value`, rejecting omission of any of the 17 required header keys (including `Option` fields `boot_regs_a0_a1`, `boot_a2`, `virtio_blk_initial_sha256`), duplicate admission keys, `admission_seq` gaps, and non-monotonic `virtual_time` across `admission_seq`, while still accepting valid shuffled records.
  - Complete effective ISA & RVV capability binding in `ReplayHeader.isa_profile_and_caps` (including `misa`, `IsaExtension::replay_capability_fingerprint()`, and encoding/CSR claim digests): bidirectional rejection for `--rvv` vs `--rvv --zvfhmin`, plus `--zvbb` and `--vlen 256` rejection.
  - Fail-closed open-verify-then-truncate alias/truncation guard (`check_record_path_no_alias` + `OpenOptions::truncate(false)` + fd inode check before `set_len(0)`) refusing to create intermediate directories or truncate an attached disk image, primary image, DTB, initrd, kernel, symlink alias, hard-link alias, or nonexistent-parent alias (`absent/../<artifact>`, `absent/nested/../../disk`, `libabsent/../disk`) at both CLI and library (`Machine::install` with file-backed `VirtioBlk`) levels.
  - `N = 1` final non-waking replay input at `t = 100` followed by a later watchdog at `t = 1000` (with `max_consecutive_idle_jumps = 1`) verifying pre-admission replay jumps do not spend the device-only zero-wake budget (both via `settle_wait` and full `load_and_run_image_with_config_and_stats` loop), plus the later finite timer (`mtimecmp = 1000`) variant.
  - Fail-closed rejection on replay header mismatches (`boot_a2` with identical firmware/blob bytes, `max_consecutive_idle_jumps`, `smp_slice_turns`, `num_harts`, `virtio_blk_initial_sha256`, `image_and_blob_manifest_sha256`, `secondary_hart_reset_policy`), `PlatformKind::Flat`, `Transport::Tlm` (with and without `dmi`), live external inputs during replay, and `Machine::{set_haltreq, set_haltreq_at, write_dcsr, write_dcsr_at, debug_resume, debug_resume_at}`.
  - Warning-free `dtc` validation for `ruscv-virt-2cpu.dts` and `ruscv-virt-4cpu.dts`.
- [`scripts/test_bench_m6_baseline.py`](../../scripts/test_bench_m6_baseline.py) (`8/8` passing):
  - Unit & mocked `main()` tests confirming `--pair-kvm` enforces diagnostic `completed_turns` parity, positive exact `v1_turns` parity, and explicit M7 `>= 0.97x` throughput gates on both full and `V = 1` ratios independently of `--allow-overhead-fail`.
- [`src/machine/m7c_tests.rs`](../../src/machine/m7c_tests.rs) and `src/machine/replay.rs` unit tests (`2/2` passing):
  - FIPS 180-4 SHA-256 NIST vectors.
  - White-box `OwnedMachine::{dmi_read, dmi_write, request_halt, write_dcsr, attach_debugger}`, `DebugPort::{dmi_read, dmi_write}`, and pre-attached debugger `Machine::install` rejection under active record/replay.

## 4. Idle-Host M7 Exit Benchmark (Pending Dedicated Quiet-Host Run)

`scripts/bench_m6_baseline.py` has been extended with `--pair-kvm` so a single same-session invocation against Milestone 6-C baseline `4bb1b8f` can run 5 interleaved uninstrumented `rva23s64_kvm` full-run pairs plus 5 paired `--fast-path-stats` `V = 1` diagnostic guest-phase pairs alongside `rva23u64_native` and `rva23s64_native`.

> **Status:** Pending dedicated idle-host run (not executed during this M7-C implementation pass while concurrent review work runs on the host).
