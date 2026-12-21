# Milestone 9-B: Real-OS Checkpoint/Restore and Exit-Gate Verification

**Status:** Current

**Authority:** Milestone 9-B verification report and observed evidence for the architectural checkpoint/restore CLI, real-OS continuation equivalence (ADR-0007 §8.1 / §10 Real OS), the §11 benchmark gate, and exit-gate non-regression under [docs/dev-plan.md](../dev-plan.md) and accepted [ADR-0007](../architecture/decisions/0007-architectural-checkpoint-and-restore.md). Source code and passing tests define implemented behavior.

## Verification Level

- **Level reached:** Public CLI + Real OS (4-hart Linux 6.12 on `ruscv-virt` and `ruscv-ref-soc`; KVM guest checkpointed with `V = 1` active), plus the ADR-0007 §11 paired benchmark gate and exit-gate non-regression as listed below.
- **Harness:** [`scripts/verify_checkpoint.sh`](../../scripts/verify_checkpoint.sh) with [`scripts/checkpoint/verify_case.py`](../../scripts/checkpoint/verify_case.py).
- **Code revision:** verification ran on commit `43e222c34b925a1136f7d641a16d3bc6954b3f8d` (the final code commit; later commits in the PR are documentation/verification-record commits only).

## Method and Pinned Inputs

The harness reuses only the existing SHA-256-pinned upstream artifacts and builders (no pin changes):

- OpenSBI `v1.9` `opensbi-1.9-rv-bin.tar.xz` (`7deb9e0ca589aa365b8588cae310f615dea68ba18b63917dd059b39577a59e9b`);
- BusyBox static `1.37.0-r15` (`c64680d39584a16cb579dc79fdfd9b729ec9b0d8c9620054335420dcdee97224`);
- Alpine `linux-lts-6.12.120-r0` (`c18bd127aaa17067569026708175e37b8a03b5cfc8a94c034b6aa82ed2f32dce`);
- Linux `6.12.120` source tarball (`00cef364529fbbb19aa0b69b28292af615d60d395caff411c76c753e3292ac24`) for the existing `ruscv_ref_dma.ko` external-module builder;
- cached `kvmtool` (`lkvm`) and KVM host `Image` built by [`scripts/kvm/build_kvm_artifacts.sh`](../../scripts/kvm/build_kvm_artifacts.sh).

For each case the harness runs the same deterministic initramfs workload three times:

1. **Uninterrupted:** `ruscv-sim run` from POR through the scripted workload and clean poweroff.
2. **Checkpoint:** `ruscv-sim run` with `--checkpoint-out` and a deterministic trigger (`--checkpoint-on-uart` for the two Linux cases; `--checkpoint-at-vtime` inside the guest `V = 1` phase for KVM), stopping after the checkpoint is written.
3. **Restore:** a separate `ruscv-sim run --restore <checkpoint>` process continues the same workload.

The workload is driven without host input timing: an initramfs `/init` prints the checkpoint marker, then runs the scripted workload (SMP `/proc/cpuinfo`, VirtIO/ext4 write-read-compare-sha256, PLIC interrupts, or the `ruscv_ref_dma` DMA/IRQ module on `ruscv-ref-soc`, or the KVM guest's deterministic workload). The checkpoint is taken exactly at the committed UART marker for the Linux cases and at a deterministic virtual-time target for the KVM case.

The comparison verifier [`scripts/checkpoint/verify_case.py`](../../scripts/checkpoint/verify_case.py) checks, per ADR-0007 §8.1:

- **UART TX continuation:** `uninterrupted UART bytes == checkpoint UART bytes + restored UART bytes` (exact bytes before the `Execution Result` block);
- **Exit code / status:** uninterrupted and restored both exit `0` with `Status: SUCCESS`;
- **Turns:** `sum(checkpoint completed_turns) + restored Cycles == uninterrupted Cycles`; restored final per-hart completed turns sum to the uninterrupted total and equal checkpoint per-hart counts plus continued turns;
- **Virtual time:** restored start `virtual_time` equals checkpoint `virtual_time`; restored final `virtual_time` equals the uninterrupted final `virtual_time`; restored start per-hart virtualization state equals the checkpoint state;
- **Container/report integrity:** checkpoint header `boundary`/`trigger` match the CLI report, checkpoint size matches, and the trailer SHA-256 is the SHA-256 of the container prefix and equals the final 32 bytes;
- **V = 1 for KVM:** checkpoint and restore-start reports record `virtualized=true`.

## Real-OS Results

Run command: `./scripts/verify_checkpoint.sh` (release binary built from commit `43e222c`). All three cases passed.

| Case | Trigger | Checkpoint `virtual_time` | Deferral steps | `V=1` at checkpoint | Checkpoint size | UART bytes (ckpt + restored = uninterrupted) | Turns (ckpt + restored = uninterrupted) | Final `virtual_time` | Exit |
| --- | --- | ---: | ---: | --- | ---: | --- | --- | ---: | ---: |
| 4-hart Linux 6.12 `ruscv-virt` (`fw_jump.bin`, ext4/VirtIO, smp-slice 64) | `--checkpoint-on-uart '===CHECKPOINT-9B-READY==='` | 392,817,208 | 0 | `[false, false, false, false]` | 26,798,334 B | `12777 + 4133 = 16910` | `390,877,599 + 296,405,722 = 687,283,321` | 689,270,519 | 0 |
| 4-hart Linux 6.12 `ruscv-ref-soc` (`BootROM -> fw_dynamic.bin -> ruscv_ref_dma.ko` DMA/IRQ, smp-slice 64) | `--checkpoint-on-uart '===CHECKPOINT-9B-READY==='` | 410,260,705 | 0 | `[false, false, false, false]` | 50,706,603 B | `12991 + 5109 = 18100` | `408,356,280 + 257,288,897 = 665,645,177` | 667,597,018 | 0 |
| KVM guest under host `rva23s64` (256M host RAM, 1 vCPU `lkvm`) | `--checkpoint-at-vtime 310000000` | 310,002,029 | 0 | `[true]` | 21,267,445 B | `10167 + 1727 = 11894` | `310,002,029 + 295,795,403 = 605,797,432` | 605,886,269 | 0 |

The `ruscv-ref-soc` checkpoint completed-turn total is the sum of the four per-hart `completed_turns` (`125,791,560 + 47,355,918 + 51,830,535 + 183,378,267 = 408,356,280`). For the KVM case, `checkpoint` and `restore start` both record `virtualized=[true]`, proving the checkpoint was taken and restored with `V = 1` active; the restored run finishes with `virtualized=[false]` after guest poweroff and host shutdown.

### Post-Merge Re-Run on `main` (`58c2def`)

The review fixes merged after `43e222c` change checkpoint behavior only when a drain returns queued events, plus `--checkpoint-out` file handling. To confirm they don't change real-OS results, `./scripts/verify_checkpoint.sh` was re-run on the merged `main` commit `58c2def` with a release build. All three cases passed:

| Case | UART bytes (exact) | Turns (ckpt + restored = uninterrupted) | Final `virtual_time` | Deferral steps | Time saved (s) |
| --- | ---: | --- | ---: | ---: | ---: |
| 4-hart Linux 6.12 `ruscv-virt` | 16,911 | `389,078,943 + 296,942,753 = 686,021,696` | 686,069,107 | 0 | 21.25 |
| 4-hart Linux 6.12 `ruscv-ref-soc` | 18,100 | `407,146,671 + 257,035,130 = 664,181,801` | 664,229,222 | 0 | 44.33 |
| KVM guest (`V = 1` at checkpoint) | 11,894 | `310,001,675 + 295,979,468 = 605,981,143` | 606,069,980 | 0 | 2.39 |

Absolute turn counts differ slightly from the `43e222c` run because the harness rebuilds the guest images on each run. Each equivalence comparison is made within a single run (uninterrupted vs. checkpoint + restore of the same images).

### Boot-to-Shell Wall Time Saved (observation; not gated)

Measured wall-clock duration of each full CLI invocation by the harness (same host, sequential runs). “Boot-to-checkpoint” is the checkpoint invocation from POR to stopping at the marker/vtime trigger (includes checkpoint write); “restore run” includes checkpoint load and the scripted workload; “time saved” is `uninterrupted - restore run` relative to the uninterrupted run.

| Case | Boot-to-checkpoint (s) | Restore run (s) | Uninterrupted (s) | Time saved (s) | Checkpoint bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| 4-hart Linux `ruscv-virt` | 21.82 | 15.62 | 36.72 | 21.11 | 26,798,334 |
| 4-hart Linux `ruscv-ref-soc` | 45.54 | 19.60 | 63.93 | 44.32 | 50,706,603 |
| KVM guest (`V=1`) | 2.81 | 5.20 | 7.52 | 2.32 | 21,267,445 |

## ADR-0007 §11 Benchmark Gate

Machine-readable raw records: [`m9-exit-bench-results.json`](m9-exit-bench-results.json). Procedure (same as the Milestone 8 exit run):

```bash
python3 -E scripts/bench_m6_baseline.py \
  --trials 5 --overhead-trials 5 --cross-prep-cycle-check \
  --skip-tlm --pair-kvm \
  --candidate-bin target/release/ruscv-sim \
  --baseline-bin /tmp/ruscv-baseline-target/release/ruscv-sim \
  --baseline-rev 4bb1b8f \
  --output-json docs/verification/m9-exit-bench-results.json \
  --allow-overhead-fail
```

The run recorded `dirty_tree: false`, candidate head `43e222c34b925a1136f7d641a16d3bc6954b3f8d`, baseline `4bb1b8f` (built from `git archive 4bb1b8f` in a separate directory), host `WorkOmarchy` / `Intel(R) Core(TM) i9-14900K`, and `rustc 1.100.1`. All `12/12` generated artifact SHA-256 digests were identical across two independent preparations, and the cross-preparation cycle delta was `0` on all three workloads.

### Candidate 5-Trial Medians (uninstrumented release)

| Workload | Cycles | Wall median (s) | Throughput median (M turns/s) | Cycle spread |
| --- | ---: | ---: | ---: | ---: |
| `rva23u64_native` | 360,255,946 | 3.586 | 100.46 | 0 |
| `rva23s64_native` | 361,446,017 | 3.936 | 91.84 | 0 |
| `rva23s64_kvm` | 364,652,855 | 4.517 | 80.73 | 0 |

### Paired 5+5 Gate vs `4bb1b8f` (ADR-0007 §11: `>= 0.97x`, `0` cycle delta)

| Workload | Baseline median (M turns/s) | Candidate median (M turns/s) | Candidate / baseline | Cycle delta | Gate |
| --- | ---: | ---: | ---: | ---: | --- |
| `rva23u64_native` | 102.39 | 100.72 | **0.9837x** | 0 | **PASS** |
| `rva23s64_native` | 93.11 | 91.71 | **0.9850x** | 0 | **PASS** |
| `rva23s64_kvm` (full run) | 81.37 | 80.01 | **0.9833x** | 0 | **PASS** |
| `rva23s64_kvm` (`--fast-path-stats` V=1 diagnostic phase) | 98.63 | 98.30 | **0.9966x** | 0 cycles, 0 `v1_turns` (`98,194,980`) | **PASS** |

The M6-A harness's own stricter default-build overhead diagnostic (`<= 1.0%`) measured `+1.66%` for `rva23u64_native` and `+1.52%` for `rva23s64_native`, so the script's `--allow-overhead-fail` flag was used as in the Milestone 8 exit run; the ADR-0007 §11 gate at `>= 0.97x` with `0` cycle delta passed on every workload.

## Exit-Gate Non-Regression

All listed exit-gate checks ran on the final code commit (or the documented container for SystemC):

| Check | Command | Result |
| --- | --- | --- |
| Full local gate | `./scripts/check.sh` | **PASS** (`fmt --check`, `check --all-features`, `clippy -D warnings`, `cargo test --all-features`, `cargo doc`) |
| Stage 6 mutation controls | `scripts/verify_stage6_mutations.py --source-ref HEAD --shard I/10` (10 shards, with pinned `riscv64-unknown-elf-*` on `PATH` for the guest-assembly controls) | **184/184 controls passed** (original passes, intended defect fails, restored source passes in all 10/10 shards) |
| ACT4 compliance | `python3 scripts/act4/run_act4.py --selection <S> --skip-provision --sim-bin target/release/ruscv-sim` for all 24 selections in `scripts/act4/selections.json` | **1,228/1,228 passed**, 0 failed, 0 excluded, **24/24 `corrupt_control` OK** (ACT4 `0c9b3c9`, pin-verified cached toolchain) |
| Sail 0.17.1 differential suites | `scripts/act4/run_priv_m3b_sail_diff.py`, `run_priv_m4a_sail_diff.py`, `run_priv_m4b_sail_diff.py`, `run_rvv_sail_diff.py --vlen all` (`--skip-provision --sim-bin target/release/ruscv-sim`) | **4/4 suites passed**: `priv-m3b-sail` 1/1, `priv-m4a-sail` exact 84 words + HUpmm 10 words with negative control, `priv-m4b-sail` exact 57 words with negative control, `rvv-sail-vlen128` 6/6, `rvv-sail-vlen256` 6/6; ACT4/Sail harness unit tests **55/55** |
| Linux boot | `scripts/verify_linux_boot.sh --require-ext4` | **8/8 PASS**, including OpenSBI native `5,152,278` == TLM+DMI `5,152,278`, ext4 cold-reboot persistence, RVV VLEN=128/256, `rva23u64` and `rva23s64` presets |
| Linux SMP | `scripts/verify_linux_smp.sh` | **3/3 PASS**: `fw_dynamic.bin` 4-hart handoff `15,332,362` turns; 4-hart Alpine Linux SMP `656,962,497` turns; record == replay1 == replay2 byte-identical `393,173,759` turns with 53 RX events |
| Reference SoC | `TMPDIR="$PWD/target/tmp" scripts/verify_ref_soc.sh` | **PASS**: BootROM `1,702` B; 3-boot `POR -> SW_RESET -> WDT_RESET -> poweroff` lifecycle; `ruscv_ref_dma` 3 transfers, 3 IRQs, `virq=14`, CRCs `0x401175e6`/`0x44f7520d`/`0x3814f010`; record == replay1 == replay2 byte-identical `413,651,021` turns with 92 RX events |
| KVM guest | `scripts/verify_kvm_guest.sh` | **PASS**: host `367,920,777` cycles (observation only, `4.53s`), guest `sv57`, 1 vCPU, clean `LKVM-EXIT-RC:0` and host shutdown |
| C ABI smoke | `scripts/test_capi_smoke.sh` | **PASS** (`C ABI smoke: PASS`) |
| SystemC 3.0.2 smoke | `./scripts/test_systemc_smoke.sh` inside the pinned `ruscv-sim-dev:local` container | **PASS**; the host lacks `riscv64-unknown-elf-as`, so the check ran in the development container carrying the pinned SystemC 3.0.2 kernel and RISC-V toolchain (all SystemC sections passed) |

No required exit-gate item was skipped; the only environment limitation was the host's missing `riscv64-unknown-elf-as`/`ld`/`nm`, resolved by running the SystemC smoke in the pinned development container and adding the pinned RISC-V toolchain to `PATH` for the three Stage 6 mutation shards that assemble guest ELFs.
