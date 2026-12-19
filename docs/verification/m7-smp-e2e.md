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

## 4. Milestone 7 Exit Gate: Idle-Host Benchmarks and `N = 1` Non-Regression

Verified on a clean tree (`dirty_tree: false`) against PR #333 candidate HEAD `01ceb6589523222cab083f9495da2e10701e4aba` (`feat/m7-c-smp-opensbi-linux-replay-main`) and Milestone 6-C baseline `4bb1b8f`. Raw machine-readable provenance is checked in at [`docs/verification/m7-exit-bench-results.json`](m7-exit-bench-results.json).

- **Host:** `WorkOmarchy` (`Intel(R) Core(TM) i9-14900K`, `Linux-7.3.8-1-omarchy-x86_64-with-glibc2.44`, `rustc 1.100.1 (20ddd0171 2026-11-25)`)
- **Timestamp (UTC):** `2026-12-19T12:55:51Z`
- **Determinism:** `12/12` generated artifact SHA-256 digests identical across two independent preparations; cross-preparation cycle delta `0` on all three workloads.

### 4.1 5-Pair Performance Preservation Campaign (Anchored to `4bb1b8f`)

Command:

```bash
TMPDIR="$PWD/target/tmp" python3 scripts/bench_m6_baseline.py \
  --trials 5 --overhead-trials 5 --cross-prep-cycle-check --skip-tlm --pair-kvm \
  --candidate-bin "$PWD/target/release/ruscv-sim" \
  --baseline-bin "$PWD/target/m7-exit/baseline-4bb1b8f/target/release/ruscv-sim" \
  --baseline-rev 4bb1b8f \
  --output-json "$PWD/target/m7-exit/m7-exit-bench-results.json" \
  --allow-overhead-fail
```

**Main 5-trial candidate medians:**

| Workload | Cycles | Wall median (min..max) | Throughput median (min..max) | Exit Gate | Result |
| --- | --- | --- | --- | --- | --- |
| `rva23u64_native` | `360,255,946` | `3.5469s` (`3.4945s..3.5691s`) | `101.57M` turns/s (`100.94M..103.09M`) | Cross-prep delta `0` | PASS |
| `rva23s64_native` (`V = 0`) | `361,446,017` | `3.9302s` (`3.8861s..3.9733s`) | `91.97M` turns/s (`90.97M..93.01M`) | `>= 0.90x` `rva23u64_native` | PASS (`0.9055x`) |
| `rva23s64_kvm` | `364,652,855` | `4.5697s` (`4.4872s..4.5951s`) | `79.80M` turns/s (`79.36M..81.27M`) | Cross-prep delta `0` | PASS |

**Interleaved 5-pair candidate vs. same-session `4bb1b8f` baseline:**

| Paired Metric | Baseline `4bb1b8f` Median | Candidate Median | Ratio (Delta) | Cycle / Turn Delta | Gate | Result |
| --- | --- | --- | --- | --- | --- | --- |
| `rva23u64_native` (full, 5+5) | `101.90M` turns/s (`3.5355s`) | `101.94M` turns/s (`3.5340s`) | `1.0004x` (`+0.04%` tps, `-0.04%` wall) | `0` cycles | `>= 0.97x` | PASS |
| `rva23s64_native` (`V = 0`, 5+5) | `92.62M` turns/s (`3.9026s`) | `92.38M` turns/s (`3.9126s`) | `0.9974x` (`-0.26%` tps, `+0.26%` wall) | `0` cycles | `>= 0.97x` | PASS |
| `rva23s64_kvm` uninstrumented full (5+5) | `81.92M` turns/s | `79.69M` turns/s | `0.9727x` (`-2.73%` tps) | `0` cycles | `>= 0.97x` | PASS |
| `rva23s64_kvm` `--fast-path-stats` `V = 1` guest phase (`v1_turns / v1_wall_s_diag`, 5+5) | `98.96M` v1 turns/s | `97.92M` v1 turns/s | `0.9895x` (`-1.05%` tps) | `0` cycles, `0` `v1_turns` (`98,194,980`) | `>= 0.97x` | PASS |

Both native workloads also passed the script's internal `1.0%` M6-A wall-time overhead gate (`overhead_gate_passed: true`).

### 4.2 Single-Hart (`N = 1`) Architectural & Real-OS Non-Regression Suites

Executed sequentially against the same release binary built from `01ceb6589523222cab083f9495da2e10701e4aba`:

| Suite | Command | Result |
| --- | --- | --- |
| ACT4 compliance (24 selections) | `scripts/act4/run_act4.py --selection <name> --skip-provision` | PASS: `1,228/1,228` passed, `failed=0`, `excluded=0` (`176.8s`) |
| Sail `0.17.1` RVV 1.0 (`VLEN=128` & `256`) | `scripts/act4/run_rvv_sail_diff.py --vlen all --skip-provision` | PASS: `6/6` (`VLEN=128`) and `6/6` (`VLEN=256`), negative controls OK |
| Sail `0.17.1` M3-B (`Smstateen`/`Ssstateen`/`Sscofpmf`) | `scripts/act4/run_priv_m3b_sail_diff.py --skip-provision` | PASS: `1/1`, negative control OK |
| Sail `0.17.1` M4-A (`H` 1.0) | `scripts/act4/run_priv_m4a_sail_diff.py --skip-provision` | PASS: `84` signature words + `10` `hupmm` words exact match, negative controls OK |
| Sail `0.17.1` M4-B (two-stage G-stage, `hfence`/`hlv`/`hsv`) | `scripts/act4/run_priv_m4b_sail_diff.py --skip-provision` | PASS: `57` signature words exact match, negative control OK |
| Single-hart Linux `6.12` (`8/8`) | `scripts/verify_linux_boot.sh --require-ext4` | PASS: `8/8`, including `[1/8]` OpenSBI v1.9 native (`5,152,278` cycles) == TLM+DMI (`5,152,278` cycles) exact parity, `[4/8]` ext4 cold-reboot persistence, `[5/8]` RVV `VLEN=128` (`359,273,152` cycles) & `VLEN=256` (`360,039,553` cycles), `[6/8]` `rva23u64` (`361,260,040` cycles), `[7/8]` `rva23s64` (`360,444,453` cycles), and `[8/8]` `rva23s64` TLM+DMI (`354,440,532` cycles) |
| KVM guest boot | `scripts/verify_kvm_guest.sh` | PASS: single-vCPU Linux `6.12.120` KVM host + `kvmtool` guest under `--isa rva23s64` (`370,053,069` cycles, `4.52s`) |
