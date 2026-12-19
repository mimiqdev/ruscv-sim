# `ruscv-ref-soc` End-to-End Software Bring-Up (Milestone 8-B)

**Status:** Current

**Authority:** Verified Milestone 8-B bring-up guide and observable evidence for `BootROM -> OpenSBI v1.9 fw_dynamic -> 4-Hart Alpine linux-lts-6.12.120-r0` SMP, out-of-tree `ruscv_ref_dma.ko` custom vendor DMA/IRQ accelerator verification (PLIC IRQ `16`), cold/warm/watchdog reset lifecycles, deterministic interactive input record/replay, and `--trace-mmio` / `--warn-mmio` bring-up diagnostics on `ruscv-ref-soc`. Hardware register definitions live in [`docs/platforms/ruscv-ref-soc-registers.md`](../platforms/ruscv-ref-soc-registers.md); milestone scope is governed by [`docs/dev-plan.md`](../dev-plan.md) and accepted [ADR-0006](../architecture/decisions/0006-multi-hart-smp-and-pluggable-soc-bus.md).

## Verification Level

- **Level reached:** Public CLI + End-to-End Reference SoC Virtual Platform (`ruscv-ref-soc`) with real `BootROM -> OpenSBI v1.9 fw_dynamic.bin -> 4-hart Alpine linux-lts-6.12.120-r0` SMP userspace and out-of-tree Linux kernel module (`ruscv_ref_dma.ko`).
- **Milestone 8 exit gate:** Passed on PR #336 Round 5 candidate commit `b6d4d7c7120ada3d46b43730e20c62dba4e03b3c` (`dirty_tree: false`); see [Milestone 8 Exit Gate Verification](#milestone-8-exit-gate-verification) and [`docs/verification/m8-exit-bench-results.json`](m8-exit-bench-results.json).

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

Representative pre-exit-gate output from `TMPDIR="$PWD/target/tmp" ./scripts/verify_ref_soc.sh` (`feat/m8-b-ref-soc-bringup-v2`; see the **Milestone 8 Exit Gate Verification** section below for the authoritative final `b6d4d7c` run—exact Session 2 interactive turn totals vary slightly across separate live stdin recordings due to host prompt-response timing, while `record == replay1 == replay2` is byte-identical within each recorded session):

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

## Milestone 8 Exit Gate Verification

Verified on a quiet idle host with a clean tree (`dirty_tree: false`) against PR #336 Round 5 approved candidate commit `b6d4d7c7120ada3d46b43730e20c62dba4e03b3c` (`origin/feat/m8-b-ref-soc-bringup-main`) and Milestone 6-C baseline `4bb1b8f`. Raw machine-readable provenance is checked in at [`docs/verification/m8-exit-bench-results.json`](m8-exit-bench-results.json).

- **Host:** `WorkOmarchy` (`Intel(R) Core(TM) i9-14900K`, `Linux-7.3.8-1-omarchy-x86_64-with-glibc2.44`, `rustc 1.100.1 (20ddd0171 2026-11-25)`)
- **Timestamp (UTC):** `2026-12-19T16:32:35Z`
- **Determinism:** `12/12` generated artifact SHA-256 digests identical across two independent preparations; cross-preparation cycle delta `0` on all three workloads (`rva23u64_native`: `360,255,946`, `rva23s64_native`: `361,446,017`, `rva23s64_kvm`: `364,652,855`).

### Idle-Host 5-Pair `N = 1` Performance Preservation (`ruscv-virt` vs. `4bb1b8f`)

Command:

```bash
TMPDIR="$PWD/target/tmp" python3 scripts/bench_m6_baseline.py \
  --trials 5 --overhead-trials 5 --cross-prep-cycle-check \
  --skip-tlm --pair-kvm \
  --candidate-bin "$PWD/target/tmp/ruscv-sim-candidate" \
  --baseline-bin "$PWD/target/tmp/ruscv-sim-4bb1b8f" \
  --baseline-rev 4bb1b8f \
  --output-json "$PWD/target/tmp/m8-exit-bench-results.json" \
  --allow-overhead-fail
```

**Main 5-trial candidate medians:**

| Workload | Cycles | Wall median (min..max) | Throughput median (min..max) | Exit Gate | Result |
| --- | --- | --- | --- | --- | --- |
| `rva23u64_native` | `360,255,946` | `3.5494s` (`3.5316s..3.6572s`) | `101.50M` turns/s (`98.51M..102.01M`) | Cross-prep delta `0` | PASS |
| `rva23s64_native` (`V = 0`) | `361,446,017` | `3.9330s` (`3.9054s..4.0651s`) | `91.90M` turns/s (`88.91M..92.55M`) | `>= 0.90x` `rva23u64_native` | PASS (`0.9055x`) |
| `rva23s64_kvm` | `364,652,855` | `4.5267s` (`4.4732s..4.7329s`) | `80.56M` turns/s (`77.05M..81.52M`) | Cross-prep delta `0` | PASS |

**Interleaved 5-pair candidate vs. same-session `4bb1b8f` baseline (all five JSON-verified thresholds):**

| Paired Metric | Baseline `4bb1b8f` Median | Candidate Median | Ratio (Delta) | Cycle / Turn Delta | Gate | Result |
| --- | --- | --- | --- | --- | --- | --- |
| `rva23u64_native` (full, 5+5) | `103.43M` turns/s (`3.4830s`) | `102.54M` turns/s (`3.5132s`) | `0.9914x` (`-0.86%` tps, `+0.87%` wall) | `0` cycles | `>= 0.97x` | PASS |
| `rva23s64_native` (`V = 0`, 5+5) | `93.31M` turns/s (`3.8734s`) | `91.64M` turns/s (`3.9444s`) | `0.9820x` (`-1.80%` tps, `+1.83%` wall) | `0` cycles | `>= 0.97x` | PASS |
| `rva23s64_native / rva23u64_native` (main 5-trial) | — | `91.90M / 101.50M` turns/s | `0.9055x` | — | `>= 0.90x` | PASS |
| `rva23s64_kvm` uninstrumented full (5+5) | `81.64M` turns/s | `81.32M` turns/s | `0.9961x` (`-0.39%` tps) | `0` cycles | `>= 0.97x` | PASS |
| `rva23s64_kvm` `--fast-path-stats` `V = 1` guest phase (`v1_turns / v1_wall_s_diag`, 5+5) | `99.24M` v1 turns/s | `99.40M` v1 turns/s | `1.0017x` (`+0.17%` tps) | `0` cycles, `0` `v1_turns` (`98,194,980`) | `>= 0.97x` | PASS |

The script's internal `1.0%` M6-A native wall-time check reported `overhead_gate_passed: true` for `rva23u64_native` (`+0.87%`) and `overhead_gate_passed: false` for `rva23s64_native` (`+1.83%`); `--allow-overhead-fail` was used per [`docs/dev-plan.md`](../dev-plan.md) §2, and all five Milestone 8 `>= 0.97x` / `>= 0.90x` thresholds were verified directly from [`docs/verification/m8-exit-bench-results.json`](m8-exit-bench-results.json).

### Full Non-Regression Suite (`ruscv-virt` `N = 1` & 4-Hart SMP + `ruscv-ref-soc`)

Executed sequentially against `b6d4d7c7120ada3d46b43730e20c62dba4e03b3c`:

| Suite | Command | Result |
| --- | --- | --- |
| Full local quality gate | `TMPDIR="$PWD/target/tmp" ./scripts/check.sh` | PASS (`1m25s`, exit `0`) |
| Stage 6 mutation controls | `git apply --check scripts/debug/stage6-mutations/*.patch` + `scripts/verify_stage6_mutations.py --plan` | PASS: `183/183` patches apply cleanly; `--plan` lists shards `1..10` (full 10-shard execution runs in CI, not rerun locally) |
| C API smoke | `TMPDIR="$PWD/target/tmp" ./scripts/test_capi_smoke.sh` | PASS (`C ABI smoke: PASS`) |
| SystemC `3.0.2` smoke | `docker run --rm ... ruscv-sim-dev:local bash -ceu './scripts/test_systemc_smoke.sh'` | PASS (all baseline, DMI, quantum, NB, UART/HTIF, delay, and fault-control checks matched native) |
| ACT4 compliance (24 selections) | `scripts/act4/run_act4.py --selection <name> --skip-provision --sim-bin "$PWD/target/release/ruscv-sim"` | PASS: `1,228/1,228` passed, `failed=0`, `excluded=0`, `24/24` `corrupt_control=OK` (`165.5s` sum elapsed) |
| Sail `0.17.1` RVV 1.0 (`VLEN=128` & `256`) | `scripts/act4/run_rvv_sail_diff.py --vlen all --skip-provision --sim-bin "$PWD/target/release/ruscv-sim"` | PASS: `6/6` (`VLEN=128`, `0.437s`) and `6/6` (`VLEN=256`, `0.465s`), negative controls OK |
| Sail `0.17.1` M3-B (`Smstateen`/`Ssstateen`/`Sscofpmf`) | `scripts/act4/run_priv_m3b_sail_diff.py --skip-provision --sim-bin "$PWD/target/release/ruscv-sim"` | PASS: `1/1` (`0.267s`), negative control OK |
| Sail `0.17.1` M4-A (`H` 1.0) | `scripts/act4/run_priv_m4a_sail_diff.py --skip-provision --sim-bin "$PWD/target/release/ruscv-sim"` | PASS: `84` signature words + `10` `hupmm` words exact match, negative controls OK |
| Sail `0.17.1` M4-B (two-stage G-stage, `hfence`/`hlv`/`hsv`) | `scripts/act4/run_priv_m4b_sail_diff.py --skip-provision --sim-bin "$PWD/target/release/ruscv-sim"` | PASS: `57` signature words exact match, negative control OK |
| Single-hart Linux `6.12` (`8/8`) | `TMPDIR="$PWD/target/tmp" ./scripts/verify_linux_boot.sh --require-ext4` | PASS: `8/8`, including `[1/8]` OpenSBI v1.9 native (`5,152,278` cycles) == TLM+DMI (`5,152,278` cycles), `[4/8]` ext4 cold-reboot persistence, `[5/8]` RVV `VLEN=128` (`360,172,817` cycles) & `VLEN=256` (`360,038,317` cycles), `[6/8]` `rva23u64` (`360,261,870` cycles), `[7/8]` `rva23s64` (`360,450,925` cycles), and `[8/8]` `rva23s64` TLM+DMI (`354,505,491` cycles, `504.40s`) |
| Single-vCPU KVM guest boot | `TMPDIR="$PWD/target/tmp" ./scripts/verify_kvm_guest.sh` | PASS: Linux `6.12.120` KVM host + `kvmtool` guest under `--isa rva23s64` (`370,003,106` cycles, `4.48s`) |
| 4-hart Linux `6.12.120` SMP (`3/3`) | `TMPDIR="$PWD/target/tmp" ./scripts/verify_linux_smp.sh` | PASS: `[1/3]` `fw_dynamic.bin` 4-hart handoff (`15,332,362` turns, `0.57s`), `[2/3]` SMP (`657,191,339` turns, `38.52s`, `futex` `waited=33 woke=32`, RVV `ctx_switches=[5, 4]`, `virtio0` IRQ affinity `0 -> 1 -> 2`), `[3/3]` byte-identical 4-hart record/replay (`392,993,986` turns, `53` UART RX events) |
| `ruscv-ref-soc` bring-up (`2/2`) | `TMPDIR="$PWD/target/tmp" ./scripts/verify_ref_soc.sh` | PASS: `[1/2]` continuous 3-boot `POR -> SW_RESET -> WDT_RESET -> POWEROFF` lifecycle (`36` `crg-syscon` records: `POR(vt=7,mt=7) -> REBOOT(vt=425227750,mt=425227750) -> SW_RESET(vt=425227758,mt=7) -> WDT_ARM(vt=839664443,mt=414436692) -> WDT_RESET(vt=849664450,mt=7) -> POWEROFF(vt=1262284790,mt=412620347)`), `ruscv_ref_dma` `3` transfers / `3` IRQs on PLIC `16` (`virq=14`, CRCs `0x401175e6`/`0x44f7520d`/`0x3814f010`), `[2/2]` byte-identical 4-hart record/replay (`413,177,091` turns, `92` UART RX events) |
