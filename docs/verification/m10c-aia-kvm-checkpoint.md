# Milestone 10-C Part 1: KVM Hardware Guest Files, AIA Replay, and Checkpoint Restore

**Status:** Current

**Authority:** Verification record for Milestone 10-C part 1 under accepted [ADR-0008](../architecture/decisions/0008-advanced-interrupt-architecture.md) (§§3, 4, 5, 7, 8, 9, 10, 12), [ADR-0007](../architecture/decisions/0007-architectural-checkpoint-and-restore.md) §8.1, and the [development plan](../dev-plan.md) M10-C row. Source code and passing tests define implemented behavior; this record reports commands that were run and results that were observed. Evidence reaches the component, public ELF path, and real-OS levels. No ACT4-level AIA conformance is claimed (ADR-0008 §10).

## 1. KVM guest on hardware guest files

[`scripts/verify_kvm_guest.sh`](../../scripts/verify_kvm_guest.sh) keeps its default (AIA off, PLIC) behavior unchanged and adds:

```text
scripts/verify_kvm_guest.sh --aia aplic-imsic --aia-guests N
```

- **Host:** `--isa rva23s64 --aia aplic-imsic --aia-guests N` with the existing pinned Linux 6.12.120 KVM `Image` and static `lkvm` (no pin changes). The single-Hart 256 MiB host DTB is derived in-script from the committed 4-Hart [`docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts`](../../docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts): secondary CPU nodes are removed, CLINT/IMSIC `interrupts-extended` lists keep only `cpu0`, IMSIC `reg` sizes shrink to one Hart, `riscv,hart-index-bits` becomes `0`, memory becomes 256 MiB, and the chosen initrd range is added. The guest is a single vCPU (`-c 1`).
- **Strict validator:** requires the exact host KVM AIA hardware-guest-file report `kvm [1]: AIA available with N guest external interrupts` matching `--aia-guests` (N >= 1), the guest Linux in-kernel IMSIC/APLIC drivers (`riscv-intc ... mapped using AIA`, `riscv-imsic: imsics@08000000` with `hart-index-bits: 0, guest-index-bits: 0` and `per-CPU IDs 255 at base address 0x0000000008000000`, `riscv-aplic 8001000.aplic: ... forwarded to MSI base 0x0000000008000000`), the host S-level IMSIC/APLIC drivers, guest `Ssaia`, no PLIC fallback, and the existing clean boot/exit checks.
- **MMIO trace proof:** with `--trace-mmio` filtered to `0x02000000..0x28020000`, requires at least one successful 4-byte `seteipnum_le` write to an implemented **guest** IMSIC page `0x2800_0000 + hart*0x8000 + g*0x1000` (`1 <= g <= GEILEN`, identity `1..=255`, Hart-origin Supervisor with PC), strictly between the UART `=== LAUNCHING-LKVM ===` and `LKVM-EXIT-RC:` markers, with at least one after `=== RUSCV-KVM-GUEST-READY ===`.
- **No optional tool skip:** [`tests/m10c1_kvm_aia.rs`](../../tests/m10c1_kvm_aia.rs) exercises the validator against synthetic logs/traces through `--aia ... --verify-log ... --validate-trace ...`; this path needs only Python and never requires `dtc`.

### 1.1 Who writes the guest-file MSIs

The real AIA trace contains 41 successful writes to `0x28001000` (Hart 0, guest file 1), width 4, offset `0x0`, value `0x2`, privilege `Supervisor`, Hart 0, all at PC `0xffffffff8001a67c`. Disassembling the pinned `vmlinux` at that PC:

```text
ffffffff8001a650 T kvm_riscv_vcpu_aia_imsic_inject
ffffffff8001a67a: 739c    ld  a5,32(a5)   # imsic->vsfile_va
ffffffff8001a67c: c394    sw  a3,0(a5)    # writel(iid, vsfile_va + SETIPNUM_LE)
```

This matches Linux `arch/riscv/kvm/aia_imsic.c`:

```c
if (imsic->vsfile_cpu >= 0) {
        writel(iid, imsic->vsfile_va + IMSIC_MMIO_SETIPNUM_LE);
        kvm_vcpu_kick(vcpu);
}
```

Thus the guest-file page writes are **host KVM injection** from `kvm_riscv_vcpu_aia_imsic_inject` (called for the emulated guest APLIC/device MSIs), not direct guest stores through the G-stage mapping. The guest is uniprocessor (`CONFIG_SMP` is not set in the pinned KVM kernel configuration) and the guest APLIC is emulated by KVM's in-kernel AIA device, so no guest-origin MSI source is expected.

### 1.2 KVM AIA mode selection and the real software-fallback rejection

- Linux `arch/riscv/kvm/aia_device.c:kvm_riscv_aia_init_vm()` defaults `aia->mode` to `KVM_DEV_RISCV_AIA_MODE_AUTO` when `kvm_riscv_aia_nr_hgei > 0`, otherwise `KVM_DEV_RISCV_AIA_MODE_EMUL`.
- Pinned `kvmtool` initializes `aia_mode = KVM_DEV_RISCV_AIA_MODE_EMUL` but `aia__init()` only `KVM_GET_DEVICE_ATTR`s the mode (and never sets `MODE`), so it inherits the kernel default.
- With host hardware guest files (`--aia-guests 1..=7`), `kvm_riscv_aia_init()` computes `kvm_riscv_aia_nr_hgei` from `HGEIE`/GEILEN and the DT `guest-index-bits`, making the effective mode **AUTO**; `kvm_riscv_vcpu_aia_imsic_update()` then allocates hardware guest file `hgei = 1` and maps its page into the guest G-stage. With `--aia-guests 0`, `nr_hgei == 0`, so the effective mode is **EMUL**: the kernel uses its software `swfile`, never maps a hardware guest file page, and the trace has no guest-file page writes.
- Real negative run: `scripts/verify_kvm_guest.sh --aia aplic-imsic --aia-guests 0` boots and exits the guest but is rejected by the same validator from the run's own output, not from the requested count: `ERROR: host KVM reports 0 hardware guest external interrupts: KVM is using its software (swfile) fallback`. The rest of that run also differs from a hardware run: the guest IMSIC reports 2047 IDs instead of 255, and the trace has no write to any guest-file page.

## 2. Record/replay of the 4-Hart `aplic-imsic` boot

[`scripts/verify_linux_smp.sh`](../../scripts/verify_linux_smp.sh) `--aia aplic-imsic` already selects the committed 4-Hart AIA tree and validates record == replay1 == replay2 byte-for-byte over the entire simulator stdout/console log, exit code, and `Cycles` total turn count, while recording/replaying the 53 UART RX input events. The recorded run is the uninterrupted run with live interactive input; both replays must reproduce it byte-identically (including the guest and host UART console stream and the final `Execution Result` block). The M10-C replay requirement is therefore satisfied without script changes. Per ADR-0007 §8.1, the dedicated per-Hart `completed_turns`/virtual-time checks and restored trace work are covered by the checkpoint case below; the record/replay run compares the complete observable log rather than printing a separate final state digest.

## 3. Checkpoint/restore of the 4-Hart `aplic-imsic` boot and AIA KVM guest

[`scripts/verify_checkpoint.sh`](../../scripts/verify_checkpoint.sh) keeps the existing `virt`, `ref-soc`, and `kvm` cases unchanged and adds:

- `--case aia`: 4-Hart Linux 6.12.120 on the committed `ruscv-virt-4cpu-aplic-imsic.dts` with `--aia aplic-imsic`, checkpointed at the UART marker `===CHECKPOINT-10C-AIA-READY===`. After the checkpoint the restored workload mounts ext4, writes/fsyncs/cmp-verifies the VirtIO-blk payload (APLIC source 8 MSIs), drives four concurrent CPU workers (cross-Hart S-mode IMSIC IPIs), and prints the final `/proc/interrupts`. `verify_case.py` compares uninterrupted/checkpoint/restore per ADR-0007 §8.1 (byte-identical UART continuation, exit code, per-Hart turn deltas, final virtual time), checks the header's optional AIA record (`aplic-imsic`, GEILEN 0), `platform.aplic` and per-Hart `aia.*` sections, and requires in the restored trace both APLIC-forwarded MSI writes and S-mode IMSIC IPI doorbell writes to at least two Hart pages.
- `--case kvm-aia` (optional low-cost proof): single-vCPU Linux 6.12.120 KVM guest under `--isa rva23s64 --aia aplic-imsic --aia-guests 1` on the same derived single-Hart host tree, checkpointed at virtual time inside the `V = 1` guest run while guest file 1 is in use; the restore comparison also requires the header AIA record (GEILEN 1) and successful guest-file MSI writes both before the checkpoint and after the restore, so the saved guest file is one that has been used.

`scripts/checkpoint/verify_case.py` adds only opt-in flags (`--trace-filter`, `--require-aia`, `--aia-guests`, `--require-aia-restore-work`, `--require-guest-file-trace`); existing cases keep their original trace filter and comparisons.

## 4. Commands, observed results, and levels

Final verification commands were run on code commit `70b281c` (and the local check gate was re-run on the final documentation commit):

```text
PATH=<pinned riscv toolchain>:$PATH RISCV_REQUIRE_RISCV_TOOLCHAIN=1 scripts/check.sh
scripts/verify_kvm_guest.sh
scripts/verify_kvm_guest.sh --aia aplic-imsic --aia-guests 1
scripts/verify_kvm_guest.sh --aia aplic-imsic --aia-guests 0   # must fail
scripts/verify_linux_smp.sh --aia aplic-imsic
scripts/verify_checkpoint.sh
```

Observed results:

- KVM default: `PASS` with host `Cycles: 368027958` (`4.56s` wall time); [`scripts/verify_kvm_guest.sh --self-test`](../../scripts/verify_kvm_guest.sh) accepts the baseline and rejects `44/44` negative controls.
- KVM AIA `--aia-guests 1`: `PASS`, host `kvm [1]: AIA available with 1 guest external interrupts`, guest in-kernel IMSIC/APLIC lines present, trace `75333` records with `41` successful guest-file writes (`37` after guest-ready), launch seq `15385`, host `Cycles: 371721494` (`4.49s` wall time).
- KVM AIA `--aia-guests 0`: non-zero exit (`rc=1`) with the validator error above (real software-emulation fallback rejection).
- 4-Hart `verify_linux_smp.sh --aia aplic-imsic`: `3/3 PASS`: OpenSBI handoff `24,136,317` turns in `0.64s`; 4-Hart SMP `663,935,308` turns in `30.47s` with trace `42065` records, boot marker seq `27409`, IMSIC-S IPI doorbells per Hart `[202, 334, 273, 312]`, `1052` APLIC S MSIs; `record == replay1 == replay2` byte-identical `401,076,664` turns with `53` UART RX events.
- Checkpoint `--case aia`: `PASS`, UART concatenation exact `17788` bytes, turns `397726338 + 492165737 = 889892075`, final virtual time `889939663`, checkpoint `26438744` bytes, `0` deferral steps; restored trace `487` APLIC-forwarded MSIs and `473` S-mode IMSIC IPIs on `4` Hart pages.
- Checkpoint `--case kvm-aia` (checkpoint at virtual time `480000000`, re-run after `70b281c` with the check on both sides): `PASS`, UART concatenation exact `12769` bytes, turns `480000628 + 129745217 = 609745845`, final virtual time `609789166`, checkpoint `22922858` bytes, `0` deferral steps, `V = 1` active at checkpoint, `37` guest-file MSIs before the checkpoint and `4` after the restore.
- All five checkpoint cases including the unchanged `virt` (`687414026` turns), `ref-soc` (`665731197` turns), and `kvm` (`605738323` turns) cases passed (`==> ALL MILESTONE 9-B CHECKPOINT CASES PASSED`).
- `scripts/check.sh` passed with `PATH` prepended by the pinned RISC-V toolchain and `RISCV_REQUIRE_RISCV_TOOLCHAIN=1` (including `tests/m10c1_kvm_aia.rs` and repository policy).
- No simulator bug was found in these paths; no `src/` file changed, so the Stage 6 mutation suite and paired `4bb1b8f` benchmark were not triggered.
- Levels: component (`tests/m10c1_kvm_aia.rs` validator controls), public ELF path (existing AIA tests unchanged), and real OS (4-Hart Linux `aplic-imsic` boot/replay/checkpoint and KVM guest on hardware guest files). No ACT4-level AIA conformance is claimed; KVM guest evidence is single-vCPU only per ADR-0008 §12.
