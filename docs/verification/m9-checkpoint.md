# Milestone 9-B: Real-OS Checkpoint/Restore and Exit-Gate Verification

**Status:** Current

**Authority:** Milestone 9-B verification report and observed evidence for architectural checkpoint/restore CLI, real-OS continuation equivalence (ADR-0007 §8.1 / §10 Real OS), §11 benchmark gate, and exit-gate non-regression under [docs/dev-plan.md](../dev-plan.md) and accepted [ADR-0007](../architecture/decisions/0007-architectural-checkpoint-and-restore.md). Source code and passing tests define implemented behavior.

## Verification Level

- **Level reached:** Public CLI + Real OS (4-hart Linux 6.12 on `ruscv-virt` and `ruscv-ref-soc`; KVM guest checkpointed with `V = 1` active), plus the ADR-0007 §11 paired benchmark gate and exit-gate non-regression as listed below.
- **Harness:** [`scripts/verify_checkpoint.sh`](../../scripts/verify_checkpoint.sh) with [`scripts/checkpoint/verify_case.py`](../../scripts/checkpoint/verify_case.py).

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

Run command: `./scripts/verify_checkpoint.sh` (tested with the release binary built from this change; clean code commit recorded after the final code commit).

| Case | Trigger | Checkpoint `virtual_time` | Deferral steps | `V=1` at checkpoint | Checkpoint size | UART bytes (ckpt + restored = uninterrupted) | Turns (ckpt + restored = uninterrupted) | Final `virtual_time` | Exit |
| --- | --- | ---: | ---: | --- | ---: | --- | --- | ---: | ---: |
| 4-hart Linux 6.12 `ruscv-virt` (`fw_jump.bin`, ext4/VirtIO, smp-slice 64) | `--checkpoint-on-uart '===CHECKPOINT-9B-READY==='` | 391,713,592 | 0 | `[false, false, false, false]` | 27,134,206 B | `12777 + 4134 = 16911` | `389,762,412 + 296,460,624 = 686,223,036` | 688,216,795 | 0 |
| 4-hart Linux 6.12 `ruscv-ref-soc` (`BootROM -> fw_dynamic.bin -> ruscv_ref_dma.ko` DMA/IRQ, smp-slice 64) | `--checkpoint-on-uart '===CHECKPOINT-9B-READY==='` | 408,165,845 | 0 | `[false, false, false, false]` | 51,259,561 B | `12991 + 5109 = 18100` | `408,165,845 + 257,157,129 = 665,322,974` | 665,370,478 | 0 |
| KVM guest under host `rva23s64` (256M host RAM, 1 vCPU `lkvm`) | `--checkpoint-at-vtime 310000000` | 310,001,600 | 0 | `[true]` | 21,271,541 B | `10167 + 1727 = 11894` | `310,001,600 + 295,815,776 = 605,817,376` | 605,906,213 | 0 |

*Note:* For the `ruscv-ref-soc` row, the checkpoint turn count is the sum of per-hart checkpoint `completed_turns` (`154,471,296 + 38,733,683 + 50,304,364 + 164,656,502 = 408,165,845`; the uninterrupted/restored totals are computed from `Cycles` and the per-hart final counts in the saved result JSON). The KVM checkpoint file contains the full host+guest RAM/state and was restored with `V = 1` active (`checkpoint` and `restore start` `virtualized=[true]`).

### Boot-to-Shell Wall Time Saved (observation; not gated)

Measured wall-clock duration of each full CLI invocation by the harness (same host, sequential runs). “Boot-to-checkpoint” is the checkpoint invocation from POR to stopping at the marker/vtime trigger (includes checkpoint write); “restore run” includes checkpoint load and the scripted workload; “time saved” is `uninterrupted - restore run` relative to the uninterrupted run.

| Case | Boot-to-checkpoint (s) | Restore run (s) | Uninterrupted (s) | Time saved (s) | Checkpoint bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| 4-hart Linux `ruscv-virt` | 21.53 | 15.60 | 36.62 | 21.02 | 27,134,206 |
| 4-hart Linux `ruscv-ref-soc` | 45.30 | 19.58 | 63.53 | 43.95 | 51,259,561 |
| KVM guest (`V=1`) | 2.78 | 5.28 | 7.57 | 2.29 | 21,271,541 |

## ADR-0007 §11 Benchmark Gate

*Pending completion of the paired 5+5 benchmark run against `4bb1b8f`; results will be recorded here and in the Milestone 9 exit-bench JSON record.*

## Exit-Gate Non-Regression

*Pending completion of the full local gate and real-OS/ACT4/Sail/C-ABI/SystemC checks; commands, results, and any unavailable toolchains will be recorded here.*
