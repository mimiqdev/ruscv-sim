# Milestone 10-C Part 2: Milestone 10 Exit-Gate Verification

**Status:** Current

**Authority:** Milestone 10 exit-gate verification report under [docs/dev-plan.md](../dev-plan.md) and accepted [ADR-0008](../architecture/decisions/0008-advanced-interrupt-architecture.md) (§§3–12), with ADR-0007 §8.1 where checkpoint/replay is invoked. Source code and passing tests define implemented behavior; this record reports commands that were run and the results that were observed.

## Verification Level and Code Revision

- **Level reached:** Component, public ELF path, real OS (4-Hart Linux 6.12.120, KVM guest on hardware guest files, checkpoint/restore), and ACT4 non-regression with AIA on and off.
- **Evidence limit:** neither the pinned ACT4 (`0c9b3c9`) nor Sail `0.17.1` models AIA. No ACT4-level AIA conformance is claimed. AIA correctness rests on the spec-based component tests, bare-metal public ELF tests, and real-OS proofs below.
- **Code revision:** `237212467b3d0772dd5205e5a9462807ee8583ce` (M10-C part 1, PR #349; the final code commit). No simulator bug was found and no `src/` file changed during this exit-gate run.
- **Host:** `WorkOmarchy`, `Intel(R) Core(TM) i9-14900K`, `rustc 1.100.1`, 32 threads. Pinned inputs were unchanged: ACT4 `0c9b3c90f4b0e0bd4c9c86bfb86422cdb3779fa2`, Sail `0.17.1`, GCC `2025.07.16`, OpenSBI `v1.9`, SystemC `3.0.2`, BusyBox `1.37.0-r15`, Alpine `linux-lts-6.12.120-r0`, Linux `6.12.120`, and the cached `kvmtool`/KVM `Image`.

## ADR-0008 Section 10 Proof Audit (Row by Row)

### Component

| Required proof | Test(s) / proof location | Result |
| --- | --- | --- |
| CSR existence, WARL masks, and exception type for every new CSR and `*iselect` range across M, HS, U, VS, VU, valid/invalid `VGEIN`, and `stateen` on/off; every §7 `*ireg` row, with read-zero and ignored-write checks for `0x71` and `0x73..=0x7F` | `src/core/aia_tests.rs::aia_ireg_table_covers_every_row_for_mireg_sireg_and_vsireg`, `aia_select_warl_mask_and_existence_by_mode`, `aia_war_l_masks_for_new_csrs`, `aia_csr_trap_matrix_across_modes_and_stateen`, `aia_stateen_and_mvien9_precedence_matrix`, `aia_csrind_stateen_precedence_rules` | **TEST PASS; PROOF GAP:** the `*ireg` test sweeps all selects `0..=0x1FF` and checks read-zero for `0x71`/`0x73..=0x7F`, and checks that writes return `Ok`; it does not read back after the write for `mireg`/`sireg`, and the `vsireg` loop does not write at all. Thus the explicit ignored-write assertion required by §10 is absent (behavior in `src/csr/aia.rs` ignores those writes; this is an evidence gap, not a failing test). |
| `top(level)` compared with a separately written brute-force model of the AIA rules over randomized state | `src/core/aia_tests.rs::aia_top_matches_bruteforce_model_over_randomized_state` (5,000 randomized states, independent `RefState` model) | **PASS** |
| With AIA off, `top`-based acceptance and WFI wake equal the previous logic over randomized state | `src/core/interrupt_selection_tests.rs::randomized_top_matches_reference_for_acceptance_and_wfi_wake` (H and Sscofpmf each on/off, 10,000 iterations per case) | **PASS** |
| APLIC pending-bit table for every source mode and delivery mode | `src/peripherals/aplic_tests.rs::source_mode_pending_table_direct`, `source_mode_pending_table_msi`, `aplic_matches_independent_shadow_model_randomized` (all six modes in both delivery modes) | **PASS** |
| Source delegation and its removal from both domains, and leaf-domain `D = 1` writes | `src/peripherals/aplic_tests.rs::sourcecfg_activation_and_delegation_from_both_domains` (and the randomized shadow model) | **PASS** |
| MSI address computation with nonzero values in every field, lock behavior, and dropped MSIs | `src/peripherals/aplic_tests.rs::msi_address_formula_nonzero_fields_and_lock`; dropped MSIs in `src/machine/m10b_tests.rs::aplic_msi_delivery_trace_ordering_uart_and_dropped` and `tests/m10b1_cli.rs::cli_trace_and_warn_mmio_report_aplic_forwarded_and_dropped_msi` | **PASS** |
| Committed Milestone 9 (`58c2def`) checkpoint and replay-header fixtures reproduced byte for byte and restored with AIA off | `tests/m10a2_golden.rs::aia_off_build_reproduces_m9_checkpoint_and_replay_header_byte_for_byte`, `aia_off_build_restores_the_m9_checkpoint_fixture`; fixture SHA-256 matches `tests/fixtures/m9_golden/README.md` | **PASS** |
| Every §9 fail-closed rule | `src/core/aia_tests.rs::aia_config_fails_closed_before_ram_for_every_rule`; `tests/m10b1_cli.rs::aia_cli_fail_closed_rules_section9`; restore flag rejection in `tests/m10b1_cli.rs::aia_cli_modes_succeed_and_restore_rejects_configuration_flags` | **PASS** (`Machine::restore` accepts no configuration override; the CLI rejects `--aia`/`--aia-guests` with `--restore`, so recorded AIA selection is authoritative) |

### Public ELF path

| Required proof | Test(s) / proof location | Result |
| --- | --- | --- |
| IMSIC claim, threshold, and `eidelivery` at M, S, and VS level | `tests/m10a2_aia_elf.rs::m_level_imsic_claim_threshold_eidelivery_and_self_ipi_elf`, `s_level_imsic_claim_threshold_eidelivery_and_trap_elf`, `vs_level_imsic_claim_threshold_eidelivery_and_trap_elf` | **PASS** |
| Self-IPI and cross-Hart IPI with `N = 4`, including a target in WFI | `tests/m10a2_aia_elf.rs::smp_four_hart_ipi_self_and_cross_hart_wfi_elf`; `src/machine/aia_tests.rs::cross_hart_ipi_reaches_a_wfi_waiting_target` | **PASS** |
| UART and VirtIO interrupts through APLIC in both delivery modes, including a held level source | `tests/m10b1_aplic_elf.rs::uart_and_virtio_interrupts_through_aplic_direct_elf`, `uart_and_virtio_interrupts_through_aplic_imsic_elf`, `held_level_source_msi_waits_for_setipnum_elf`, `source_to_nonzero_hart_with_n4_includes_wfi_both_modes` | **PASS** |
| Guest file interrupting a running VS guest directly, and SGEI for a non-running guest | `tests/m10a2_aia_elf.rs::guest_file_interrupts_running_vs_guest_directly_elf`, `sgei_for_non_running_guest_file_interrupts_s_mode_elf` | **PASS** |
| `mvien`, `hvien`, and `hvictl` injection | `tests/m10a2_aia_elf.rs::mvien_injected_supervisor_external_interrupt_elf`, `hvien_injected_vs_counter_overflow_interrupt_elf`, `hvictl_injected_vs_interrupt_with_arbitrary_iid_elf` | **PASS** |
| Fast-batch and single-step parity for all of the above | `run_runner_parity` in `tests/m10a2_aia_elf.rs` and `run_runner_parity_rx` in `tests/m10b1_aplic_elf.rs` compare exit code, cycles, final PC, timeout, error, and console/input state across the listed interrupt tests | **PASS** |
| Checkpoint and restore with pending identities in every file and a level source awaiting `setipnum` | `tests/m10a2_aia_elf.rs::checkpoint_restore_preserves_pending_identities_in_every_file_elf`; `tests/m10b1_aplic_elf.rs::checkpoint_restore_with_level_source_awaiting_setipnum_elf`; `src/machine/aia_tests.rs::checkpoint_asserts_empty_deposits_and_restores_aia_state`; `src/machine/m10b_tests.rs::aplic_checkpoint_restores_level_awaiting_setipnum_and_rejects_bad_section`, `direct_mode_checkpoint_restores_enabled_idc_and_pending_source` | **PASS** |

### Real OS, ACT4, and Performance

| Required proof | Proof location | Result |
| --- | --- | --- |
| 4-Hart Linux 6.12 in `aplic` and `aplic-imsic` modes: named IRQ chips, disk/console, affinity migration | `scripts/verify_linux_smp.sh` and `scripts/verify_linux_smp.sh --aia aplic` / `--aia aplic-imsic`; validator negative controls in `tests/m10b2_aia_linux.rs` | **PASS** (3/3 modes) |
| `aplic-imsic` IPIs through IMSIC and no S-mode CLINT `msip` writes after boot | Same `verify_linux_smp.sh --aia aplic-imsic` MMIO trace validator: 40,974 records, boot marker seq 27,397, IMSIC-S doorbell writes per Hart `[211, 373, 272, 271]`, 886 Platform-origin APLIC MSIs, 3 M-mode OpenSBI HSM starts + 6 clears, no S-mode `msip` writes | **PASS** |
| KVM guest under `kvmtool` with `--aia-guests >= 1`; trace shows guest-file page writes; software fallback fails | `scripts/verify_kvm_guest.sh --aia aplic-imsic --aia-guests 1` (75,333 trace records, 41 successful guest-file MSIs, 37 after guest-ready) and negative `--aia-guests 0` (rejected); validator controls `tests/m10c1_kvm_aia.rs` | **PASS** |
| Record/replay and checkpoint/restore of 4-Hart `aplic-imsic` boot | `scripts/verify_linux_smp.sh --aia aplic-imsic` (record == replay1 == replay2, 402,004,478 turns, 53 RX events); `scripts/verify_checkpoint.sh` case `aia` (and all five cases) | **PASS** |
| ACT4 non-regression with AIA off and with `--aia aplic-imsic` for eligible selections | All 24 selections, 1,228 tests in each mode; see below | **PASS** (no exclusions) |
| AIA-off paired 5+5 benchmark vs `4bb1b8f` (`>= 0.97x`, 0 cycle delta) | `scripts/bench_m6_baseline.py`; see Benchmarks below | **FAIL** on native workloads |
| AIA-on benchmark recorded, not gated | 4-Hart Linux boot-to-poweroff comparison; see Benchmarks below | **RECORDED** |

## ACT4 AIA-Off and AIA-On Results

The ACT4 toolchain, Sail, and upstream checkout were reused from `/data/Workspace/t3ws/worktrees/ruscv-sim/t3-6c851e78-97b6a8d057fd623a/target/act4` by a read-only reflink copy into this worktree's `target/act4`, then verified offline with `--skip-provision` (ACT4 commit, dependency SHA-256 pins, Sail/GCC markers). Nothing in the source cache directory was written. Evidence directories are separate:

- AIA off: `target/act4-evidence/aia-off/`
- AIA on: `target/act4-evidence/aia-on/` (including `_wrapper/` proof)

The AIA-on runs used a small wrapper passed as `--sim-bin` that appends `--aia aplic-imsic` after `run` and logs every invocation. A probe ELF reading `miselect` (CSR `0x350`) proved the flag reached and changed the simulator: direct AIA off → `Exit Code: 7 / FAILED` (trap), direct `--aia aplic-imsic` → `Exit Code: 0 / SUCCESS`, wrapper without an explicit flag → `Exit Code: 0 / SUCCESS` with the invocation recorded. Each AIA-on report command names the wrapper; all wrapper logs contain every ELF plus corrupt-control invocation (1,252 calls total).

| Mode | Selections | Discovered | Generated | Executed | Passed | Failed | Excluded | `corrupt_control` OK |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| AIA off (default) | 24/24 | 1,228 | 1,228 | 1,228 | 1,228 | 0 | 0 | 24/24 |
| AIA on (`--aia aplic-imsic`) | 24/24 | 1,228 | 1,228 | 1,228 | 1,228 | 0 | 0 | 24/24 |

**ACT4 AIA-on exclusions: none.** All 24 selections passed with `--aia aplic-imsic`; no ACT4 test in the pinned selection set required AIA CSRs to be absent.

## Exit-Gate Commands and Observed Results

All commands ran on code revision `2372124` with a release build (`cargo build --locked --release --bin ruscv-sim`). The pinned RISC-V toolchain was prepended to `PATH` with `RISCV_REQUIRE_RISCV_TOOLCHAIN=1` for `check.sh` and mutation controls.

| Gate item | Command | Real result |
| --- | --- | --- |
| Full local gate | `PATH=<pinned gcc>:$PATH RISCV_REQUIRE_RISCV_TOOLCHAIN=1 scripts/check.sh` | **PASS** (`fmt --check`, `check --all-features`, `clippy --all-targets -D warnings`, `test --all-features`, `doc --no-deps`, including `tests/repo_policy.rs` and all M10 tests) |
| Stage 6 mutation controls | `python3 scripts/verify_stage6_mutations.py --source-ref HEAD --shard I/10` for `I = 1..10` (with pinned RISC-V toolchain) | **184/184 controls PASS across 10/10 shards** (original passes, intended defect fails, restored source passes) |
| ACT4 AIA off | `python3 scripts/act4/run_act4.py --selection <S> --workdir target/act4 --sim-bin target/release/ruscv-sim --skip-provision` for all 24 selections | **1,228/1,228 passed**, 0 failed, 0 excluded, **24/24 `corrupt_control` OK** |
| ACT4 AIA on | Same runner with the AIA wrapper injecting `--aia aplic-imsic`, for all 24 selections | **1,228/1,228 passed**, 0 failed, 0 excluded, **24/24 `corrupt_control` OK**; wrapper path proven by probe |
| ACT4 harness unit tests | `python3 -m unittest discover -s scripts/act4 -v` | **55/55 OK** |
| Sail 0.17.1 differential suites | `scripts/act4/run_priv_m3b_sail_diff.py`, `run_priv_m4a_sail_diff.py`, `run_priv_m4b_sail_diff.py`, `run_rvv_sail_diff.py --vlen all` (all `--skip-provision --sim-bin target/release/ruscv-sim`) | **4/4 PASS**: `priv-m3b-sail` 1/1 with negative control; `priv-m4a-sail` 84 signature + 10 HUpmm words exact with negative controls; `priv-m4b-sail` 57 words exact with negative control; `rvv-sail-vlen128` 6/6 and `rvv-sail-vlen256` 6/6 with negative controls |
| Linux boot | `scripts/verify_linux_boot.sh --require-ext4` | **8/8 PASS**; OpenSBI v1.9 native `5,152,278` == TLM+DMI `5,152,278`; ext4 cold-reboot persistence pass; RVA23U64/RVA23S64/RVV VLEN=128/256 pass; TLM+DMI Linux `353,961,246` cycles in `719.02s` |
| Linux SMP (AIA off) | `scripts/verify_linux_smp.sh` | **3/3 PASS**; fw_dynamic `15,332,362` turns; 4-Hart SMP `658,069,947` turns; record == replay1 == replay2 `393,479,938` turns with 53 RX events |
| Linux SMP (`aplic`) | `scripts/verify_linux_smp.sh --aia aplic` | **3/3 PASS**; fw_dynamic `17,303,933` turns; 4-Hart SMP `659,117,722` turns; `APLIC-DIRECT` UART/virtio rows; affinity CPU0→CPU1→CPU2; record == replay1 == replay2 `394,888,878` turns with 53 RX events |
| Linux SMP (`aplic-imsic`) | `scripts/verify_linux_smp.sh --aia aplic-imsic` | **3/3 PASS**; fw_dynamic `24,136,317` turns; 4-Hart SMP `665,723,412` turns; `APLIC-MSI-d000000.interrupt-controller`; trace proof as above; record == replay1 == replay2 `402,004,478` turns with 53 RX events |
| Reference SoC | `TMPDIR="$PWD/target/tmp" scripts/verify_ref_soc.sh` | **PASS**; BootROM `1,702` B; 3-boot `POR -> SW_RESET -> WDT_RESET -> poweroff` lifecycle with 36 `crg-syscon` trace records; `ruscv_ref_dma` 3 transfers/3 IRQs, `virq=14`, CRCs `0x401175e6`/`0x44f7520d`/`0x3814f010`; record == replay1 == replay2 `413,933,962` turns with 92 RX events |
| KVM guest default | `scripts/verify_kvm_guest.sh` | **PASS**; host `367,899,802` cycles; guest `sv57`; clean `LKVM-EXIT-RC:0` and host shutdown |
| KVM guest AIA | `scripts/verify_kvm_guest.sh --aia aplic-imsic --aia-guests 1` | **PASS**; `kvm [1]: AIA available with 1 guest external interrupts`; guest in-kernel IMSIC/APLIC; trace 75,333 records with 41 guest-file MSIs; host `370,895,930` cycles |
| KVM guest AIA negative | `scripts/verify_kvm_guest.sh --aia aplic-imsic --aia-guests 0` | **REJECTED as required (`rc=1`)**: `ERROR: host KVM reports 0 hardware guest external interrupts: KVM is using its software (swfile) fallback` |
| Checkpoint/restore | `scripts/verify_checkpoint.sh` (all cases) | **5/5 PASS**; see case table below |
| C ABI smoke | `scripts/test_capi_smoke.sh` | **PASS** (`C ABI smoke: PASS`) |
| SystemC 3.0.2 smoke | `./scripts/test_systemc_smoke.sh` inside the `ruscv-sim-dev:local` container | **PASS**; pinned SystemC `3.0.2` matched native for every smoke guest (all SystemC smoke sections passed) |

### Checkpoint/Restore Cases (ADR-0007 §8.1)

| Case | Trigger | UART bytes (exact) | Turns (checkpoint + restored = uninterrupted) | Final virtual time | Checkpoint bytes | Deferral steps | Extra proof |
| --- | --- | ---: | --- | ---: | ---: | ---: | --- |
| 4-Hart Linux `ruscv-virt` | `--checkpoint-on-uart` | 16,910 | `388,250,006 + 297,639,402 = 685,889,408` | 685,936,828 | 26,462,462 | 0 | baseline case unchanged |
| 4-Hart Linux `aplic-imsic` | `--checkpoint-on-uart` | 17,789 | `398,506,811 + 492,407,088 = 890,913,899` | 892,922,861 | 27,065,560 | 0 | 492 APLIC→IMSIC MSIs, 485 S-mode IMSIC IPIs on 4 Hart pages after restore |
| 3-boot `ruscv-ref-soc` | `--checkpoint-on-uart` | 18,100 | `406,488,407 + 257,353,046 = 663,841,453` | 663,889,064 | 50,886,822 | 0 | unchanged case |
| KVM guest `V = 1` | `--checkpoint-at-vtime` | 11,894 | `310,000,755 + 295,779,196 = 605,779,951` | 605,868,788 | 21,271,541 | 0 | `V = 1` at checkpoint |
| KVM guest AIA `V = 1` | `--checkpoint-at-vtime` | 12,769 | `480,000,869 + 129,738,382 = 609,739,251` | 609,782,572 | 22,926,954 | 0 | `V = 1` at checkpoint; 37 guest-file MSIs before checkpoint, 4 after restore |

All five cases reported `Status: SUCCESS`, exit 0, and `0` deferral steps; both KVM cases reported `V=1 at checkpoint: [True]`.

## Benchmarks

### 1. AIA-off paired 5+5 vs `4bb1b8f` (ADR-0008 §10; **FAILED**)

Command (same as Milestone 9, with the local baseline binary built from `git archive 4bb1b8f` and the Milestone 10 output path):

```bash
python3 -E scripts/bench_m6_baseline.py \
  --trials 5 --overhead-trials 5 --cross-prep-cycle-check \
  --skip-tlm --pair-kvm \
  --candidate-bin target/release/ruscv-sim \
  --baseline-bin target/tmp/baseline-4bb1b8f/target/release/ruscv-sim \
  --baseline-rev 4bb1b8f \
  --output-json docs/verification/m10-exit-bench-results.json \
  --allow-overhead-fail
```

Host `WorkOmarchy` / `Intel(R) Core(TM) i9-14900K`, `rustc 1.100.1`, candidate head `2372124`, baseline `4bb1b8f`. Both preparations produced identical SHA-256 digests for all 12 generated artifacts, and cross-preparation cycle deltas were `0` on all three workloads.

**Run 1** (`dirty_tree: false`, committed as [`m10-exit-bench-results.json`](m10-exit-bench-results.json)):

| Workload | Baseline median (M turns/s) | Candidate median (M turns/s) | Candidate / baseline | Cycle delta | Gate |
| --- | ---: | ---: | ---: | ---: | --- |
| `rva23u64_native` | 102.011 | 99.299 | **0.9734x** | 0 | **PASS** (`>= 0.97x`) |
| `rva23s64_native` | 92.694 | 88.536 | **0.9551x** | 0 | **FAIL** (`< 0.97x`) |
| `rva23s64_kvm` full | 80.969 | 79.064 | **0.9765x** | 0 | **PASS** |
| `rva23s64_kvm` V=1 diagnostic | 98.046 | 95.316 | **0.9722x** | 0 cycles; `v1_turns` delta 0 (`98,194,980`) | **PASS** |

The script's stricter default-build overhead diagnostic failed at `+2.73%` (`rva23u64_native`) and `+4.70%` (`rva23s64_native`) against its `<= 1.0%` default gate; `--allow-overhead-fail` was used as in the Milestone 8 and 9 exit runs, while the ADR-0008 §10 performance gate requires `>= 0.97x` with 0 cycle delta. Run 1 fails that ADR gate on `rva23s64_native`.

**Run 2 (one permitted rerun):** because run 1 was below `0.97x` on `rva23s64_native`, the same command was run once more on the otherwise idle host to check for run-to-run variation; no source changed. The rerun was launched while the untracked run-1 result file existed, so its recorded `dirty_tree` is `true`; its raw ratios are reported here for honesty and are not the committed artifact.

| Workload | Baseline median (M turns/s) | Candidate median (M turns/s) | Candidate / baseline | Cycle delta | Gate |
| --- | ---: | ---: | ---: | ---: | --- |
| `rva23u64_native` | 102.437 | 98.239 | **0.9590x** | 0 | **FAIL** |
| `rva23s64_native` | 91.498 | 88.101 | **0.9629x** | 0 | **FAIL** |
| `rva23s64_kvm` full | 81.077 | 79.313 | **0.9782x** | 0 | **PASS** |
| `rva23s64_kvm` V=1 diagnostic | 98.351 | 96.443 | **0.9806x** | 0 cycles; `v1_turns` delta 0 | **PASS** |

No third run was made. The committed `docs/verification/m10-exit-bench-results.json` is run 1 (`dirty_tree: false`, head `2372124`). **Exit-gate item 4 fails:** both runs are below `0.97x` on `rva23s64_native` (and run 2 is also below on `rva23u64_native`).

### 2. AIA-on vs AIA-off benchmark (recorded, not gated)

Raw record: [`m10-aia-bench-results.json`](m10-aia-bench-results.json). This compares the same release binary and the same 4-Hart Linux 6.12.120 boot-to-poweroff workload (OpenSBI v1.9 `fw_jump.bin`, Alpine `linux-lts` `Image`, identical BusyBox initramfs printing `=== RUSCV-AIA-BENCH-READY ===` and evaluating `/proc/cpuinfo`, `--cpus 4 --smp-slice 64 --isa rva23s64 --ram-size 128M --console --max-cycles 2000000000`). The only differences are the committed device tree and the AIA selection:

- **AIA off:** `docs/platforms/ruscv-virt-4cpu.dts` (PLIC 1.0.0), no `--aia`.
- **AIA on:** `docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts` (APLIC MSI to per-Hart IMSIC), `--aia aplic-imsic`.

The two modes therefore run the same kernel/initramfs/boot-to-poweroff script but not the same interrupt controller or device tree; this is a comparable boot workload observation, not a same-DTB microbenchmark. Five interleaved paired trials per mode were run alone after all other gate work finished; the only other active host process was the normal desktop `magpie tray` process (~18% of one core); no other simulator, build, mutation, or ACT4 job was running. `dirty_tree: false`.

| Mode | Cycles (all 5 identical) | Wall median (s) | Turns/s median (M turns/s) | Ratio AIA-on / AIA-off |
| --- | ---: | ---: | ---: | ---: |
| AIA off (PLIC) | 390,674,219 | 22.718 | 17.197 | — |
| AIA on (`aplic-imsic`) | 397,720,049 | 16.093 | 24.714 | **1.437x** turns/s (`0.708x` wall time) |

The AIA-on boot ran ~1.8% more cycles and took less host time in this simulator (its interrupt path is faster on this workload). This result is recorded only and is not a gate.

## Limits, Gaps, and Milestone Status

- **Exit-gate item 4 failed** (`>= 0.97x` with 0 cycle delta on all three standard workloads): see both paired runs above; the committed run-1 JSON has `0` cycle deltas but `rva23s64_native` at `0.9551x`, and the permitted rerun (run 2, `dirty_tree: true` because the run-1 JSON was untracked) measured `0.9590x` and `0.9629x` on the two native workloads.
- **ADR-0008 §10 Component proof gap:** the explicit ignored-write assertion for `*ireg` selects `0x71` and `0x73..=0x7F` is missing in `aia_ireg_table_covers_every_row_for_mireg_sireg_and_vsireg` (writes return `Ok` but are not read back; `vsireg` writes are not exercised). Read-zero checks are present. No behavior failure was observed; this is an evidence gap against the ADR wording.
- **No ACT4/Sail AIA oracle:** pinned ACT4 `0c9b3c9` and Sail `0.17.1` do not cover AIA; the ACT4 AIA-on run is a non-regression run with the AIA CSRs present, not an AIA conformance claim.
- **KVM scope:** the KVM guest proof is single-vCPU per ADR-0008 §12; multi-vCPU KVM guests remain excluded.
- **Environment:** SystemC smoke ran in the pinned `ruscv-sim-dev:local` container because the host lacks the pinned SystemC installation; ACT4 tools/upstream were read-only reflink copies under `target/act4` (pins verified with `--skip-provision`). The Linux TLM+DMI boot took `719.02s` host wall time but passed its cycle check.
- **Not run/skipped:** none of the listed exit-gate commands were skipped. No simulator bug required a source fix; no `src/` file changed.

**Milestone 10 status:** **not marked complete.** All other gate commands passed, including ACT4 in both modes with no exclusions, all M10-A/B/C tests, and all real-OS scripts, but exit-gate item 4 failed and the ADR-0008 §10 proof audit found the ignored-write evidence gap above. Milestone 10 remains active in [`docs/dev-plan.md`](../dev-plan.md).
