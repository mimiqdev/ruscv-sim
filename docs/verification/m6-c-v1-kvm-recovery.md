# Milestone 6-C: `V = 1` Hypervisor / KVM Two-Stage Fast-Path Enablement Report

**Status:** Current

**Authority:** Milestone 6-C recovery report under [docs/dev-plan.md](../dev-plan.md), based on `main` (`04a8c1c`, squashed PR #328 Milestone 6-B, tree-identical to `e6d4d0a7ba4fa8747ca5ba9bfdc50703f436ede3`, [m6-b-v0-recovery.md](m6-b-v0-recovery.md)) and Milestone 6-A baseline ([m6-fast-path-baseline.md](m6-fast-path-baseline.md)). Machine-readable raw measurements live in [m6-c-v1-results.json](m6-c-v1-results.json) (`schema_version: 2`, `candidate_head_sha: 184522b1b1bbd41340057a8dd9d2508b672a9cf4` — tree-identical `d6ba174373e95018d6d065f5e148885cc1b8ced7` to this branch's code commit `45153ae` after linear cherry-pick onto `04a8c1c` — `baseline_head_sha: ef55781384057bf14efd3bd9bacc9187035a4842`, `dirty_tree: false`); M6-A and M6-B baseline artifacts remain untouched.

## 1. Summary of Changes

1. **Narrowed admission predicate & restored `v1_coincident_*` diagnostics (`src/core/fast.rs`, `src/core/fast_stats.rs`):**
   - Replaced the blanket M4-A virtualization exclusions (`!self.state.virtualized && !self.state.effective_data_virtualized()`) in `RiscvCore::can_run_fast_batch()` with an exclusion of **only** `self.state.privilege == PrivilegeMode::Machine && self.state.effective_data_virtualized()` (mixed `V = 0` M-mode fetch with `V = 1` data translation via `MPRV = 1, MPP != M, MPV = 1`).
   - Kept `classify_admission_reject_reason()` in 1:1 priority lockstep with `can_run_fast_batch()`, and added defense-in-depth rejection in `run_fast_batch_on_ram()`.
   - Restored secondary non-exclusive `v1_coincident_hpm_cy_ir`, `v1_coincident_hpm_event_fence`, and `v1_coincident_pending_interrupt` recording inside `classify_admission_reject_reason()` for **any** rejected `V = 1` batch request regardless of which primary reason won.
   - Retained `AdmissionRejectReason::Virtualized` (`#[allow(dead_code)]`) for M6-A JSON schema compatibility (now always `0`).
2. **Two-stage translation context, all four `(vsatp, hgatp)` combinations, and pointer masking (`src/core/fast.rs`, `src/core/translation.rs`):**
   - Updated `translation_inactive()` to check **both** `vsatp` and `hgatp` modes when `V = 1`, ensuring `(vsatp = Bare, hgatp != Bare)` (normal guest boot) never enters the untranslated bare RAM path while `(vsatp = Bare, hgatp = Bare)` runs bare under PMP + RAM bounds.
   - Exposed `RiscvCore::tlb_key_template()` (`pub(super)`) and `SoftwareTlbKey::EMPTY` so `slow_translate_fetch`, `slow_translate_load`, and `slow_translate_store` reuse the authoritative two-stage `SoftwareTlbKey` (`virtualized`, `vmid`, `vsatp_root`, `hgatp_root` with G-stage geometry, `asid`, effective `privilege`, VS `sum`, combined host/guest `mxr`, independent `g_mxr`, `is_hlvx = false`) and call `lookup_in_mode()`.
   - Computed `data_pmlen` via `effective_data_pmlen_in_mode(data_priv, data_v)` and drove `apply_pointer_mask()` sign- vs. zero-extension from **`data_vs_paged`** (not combined `DATA_TRANSLATED`), so `vsatp = Bare` with active `hgatp != Bare` (including `Sv57x4` high GPAs with bit 56 set) zero-extends guest physical addresses identically to `src/core/translation.rs` and `src/core/mod.rs`.
   - Preserved PR #328's PMP 4 KiB clip attribution before `clean_store_subrange`, so `pmp.superpage_4k_span_clips` and `pmp.mini_tlb_4k_inserts` remain `0` on uniform allow-all PMP.
3. **Dual `FS` gating, retry, and dirty propagation (`src/core/fast.rs`):**
   - Switched both `fp_enabled` admission and the one-shot `fp_retry` latch from `mstatus.FS != Off` to `self.state.csr.fp_state_not_off()` (`mstatus.FS != Off && vsstatus.FS != Off` when `V = 1`), preserving exact pre-op fallback when entering a warmed block cache with either `FS` field `Off` without requesting `fp_retry`.
   - Verified `self.state.mark_fs_dirty()` updates both `mstatus.FS`/`SD` and `vsstatus.FS`/`SD` in `V = 1`.
4. **Two-stage PT tracking, `vstimecmp` + `htimedelta` timer cap, and `WFI` idle jump:**
   - Reused existing two-stage `SoftwareTlb` VS+G page-table tracking (including G-stage translations of implicit VS-stage PTE accesses), `Svade`/`Svadu` (`menvcfg.ADUE`/`henvcfg.ADUE`), `Svnapot`, PMP G-stage enforcement, `hfence`/`hinval`, and RAM-generation invalidation.
   - Validated existing unsigned modulo-$2^{64}$ `vstimecmp` + `htimedelta` batch cap (`run_fast_batch`) and genuine VS-mode (`V = 1`) `WFI` idle jump (`settle_wait`) in `src/machine/mod.rs`.

## 2. Clean Idle-Host Benchmark Results (`--trials 5 --overhead-trials 5 --skip-tlm --cross-prep-cycle-check`)

Measured on `WorkOmarchy` (`Intel(R) Core(TM) i9-14900K`, `rustc 1.100.1`, load average `1.13, 1.23, 1.97`, no concurrent `cargo`/`rustc`/`ruscv-sim` jobs) from clean commit `184522b1b1bbd41340057a8dd9d2508b672a9cf4` (`dirty_tree: false`) against baseline `ef55781384057bf14efd3bd9bacc9187035a4842`. Cross-preparation verification passed with exact **`delta = 0`** completed turns on all three workloads and byte-identical SHA-256 digests across all 12 generated artifacts.

| Workload | Metric | M6-A (`62cd34b`) | M6-B (`13c73c0`) | M6-C (`184522b`) | M6-C vs. M6-B | M6-C vs. M6-A |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| `rva23u64_native` | Cycles | `360,255,946` | `360,255,946` | `360,255,946` | `delta = 0` | `delta = 0` |
| `rva23u64_native` | Median wall (s) | `3.416` | `3.489` | `3.508` (`3.468–3.536`, MAD `0.20%`) | `+0.56%` | `+2.70%` |
| `rva23u64_native` | Median turns/s | `105.47M` | `103.26M` | `102.68M` (`101.88M–103.87M`) | `-0.56%` | `-2.64%` |
| `rva23s64_native` | Cycles | `361,446,017` | `361,446,017` | `361,446,017` | `delta = 0` | `delta = 0` |
| `rva23s64_native` | Median wall (s) | `34.288` | `3.894` | `3.887` (`3.867–3.930`, MAD `0.51%`) | `-0.18%` | **`8.82×` faster** |
| `rva23s64_native` | Median turns/s | `10.54M` | `92.83M` | `92.99M` (`91.96M–93.47M`) | `+0.17%` | **`8.82×`** |
| `rva23s64_kvm` (full) | Cycles | `364,652,855` | `364,652,855` | `364,652,855` | `delta = 0` | `delta = 0` |
| `rva23s64_kvm` (full) | Median wall (s) | `70.080` | `70.020` | **`4.538`** (`4.467–4.562`, MAD `0.53%`) | **`15.43×` faster** | **`15.44×` faster** |
| `rva23s64_kvm` (full) | Median turns/s | `5.20M` | `5.21M` | **`80.36M`** (`79.94M–81.63M`) | **`15.43×`** | **`15.44×`** |

### Paired Default-Build Overhead (`5 + 5` Interleaved Trials vs. `ef55781`)

| Workload | Baseline `ef55781` Median | Candidate `184522b` Median | Wall Delta | Turns/s Ratio |
| --- | ---: | ---: | ---: | ---: |
| `rva23u64_native` | `3.443s` (`104.64M` turns/s, MAD `0.31%`) | `3.505s` (`102.79M` turns/s, MAD `0.12%`) | `+1.80%` | **`0.9824×`** (`-1.76%`) |
| `rva23s64_native` | `34.950s` (`10.34M` turns/s, MAD `0.34%`) | `3.920s` (`92.20M` turns/s, MAD `0.91%`) | `-88.78%` | **`8.91×`** |

*Note:* The script's internal `overhead_gate_limit_pct` is `1.0%`, so `default_build_overhead.workloads.rva23u64_native.overhead_gate_passed` is `false` (`+1.80%` wall / `-1.76%` turns/s; run with `--allow-overhead-fail`). The Milestone 6 exit gate threshold is `≤ 3.0%` slowdown (`≥ 0.97×`), which **passes**.

### KVM `V = 0` / `V = 1` Phase Attribution (`--fast-path-stats`)

| Phase | Metric | M6-A (`62cd34b`) | M6-B (`13c73c0`) | M6-C (`184522b`) | M6-C Speedup |
| --- | --- | ---: | ---: | ---: | ---: |
| `V = 0` host | Turns (`fast` / `ss`) | `266,457,875` | `266,457,875` | `266,457,875` (`264,691,604` / `1,766,271`) | `delta = 0` |
| `V = 0` host | Wall time (s, `diag`) / turns/s | `3.458s` (`77.06M/s`) | `3.464s` (`76.92M/s`) | `3.393s` (`78.54M/s`) | — |
| `V = 1` guest | Turns (`fast` / `ss`) | `98,194,980` (`0` / `98,194,980`) | `98,194,980` (`0` / `98,194,980`) | `98,194,980` (**`97,889,094`** / **`305,886`**) | **`99.69%` fast** |
| `V = 1` guest | Wall time (s, `diag`) | `68.215s` | `67.758s` | **`0.980s`** | **`69.6×` vs. M6-A** |
| `V = 1` guest | Turns/s (`diag`, conservative) | `1.44M` | `1.45M` | **`100.24M`** | **`69.6×` vs. M6-A** |

### KVM Diagnostic Counter Comparison (`--fast-path-stats`)

| Counter | M6-B (`13c73c0`) | M6-C (`184522b`) |
| --- | ---: | ---: |
| `total_batch_requests` | `100,006,221` | **`2,131,565`** |
| `batch_outcomes.admission_rejected` | `98,199,650` | **`4,711`** |
| `admission_reject_reasons.virtualized` | `98,194,980` | **`0`** |
| `admission_reject_reasons.effective_data_virtualized_mprv_mpv` | `0` | `0` |
| `admission_reject_reasons.hpm_mcountinhibit_cy_ir` | `0` | `0` |
| `admission_reject_reasons.hpm_active_event_fence` | `0` | `0` |
| `admission_reject_reasons.pending_interrupt` | `4,669` | `4,710` |
| `v1_coincident_hpm_cy_ir` | — | `0` |
| `v1_coincident_hpm_event_fence` | — | `0` |
| `v1_coincident_pending_interrupt` | — | **`41`** |
| `execution.fast_retired_instructions_v1` | `0` | **`97,889,094`** |
| `execution.single_step_turns_v1` | `98,194,980` | **`305,886`** |
| `timer_caps.vstimecmp` | `346` (`V = 0` only) | **`379`** (`V = 0` + `V = 1`) |
| `tlb.software_tlb_hits` | `231,975,633` | **`12,407,319`** |
| `tlb.pt_tracking_overflows` (peak / 512) | `0` (`52`) | **`0` (`52`)** |
| `pmp.superpage_4k_span_clips` | `0` | **`0`** |
| `pmp.mini_tlb_4k_inserts` | `0` | **`0`** |
| `fp_retries` | `62` | `69` |
| `v1_transitions_in` / `v1_transitions_out` | `7,199` / `7,199` | `7,199` / `7,199` |
| `fast_bailout_reasons.internal_guard` | `0` | `0` |
| `diag_cycles_delta_from_median_abs` | `0` | **`0`** |

## 3. Pre-Registered Milestone 6 Target Check

1. **`rva23u64_native` non-regression (`≤ 3.0%` slowdown vs. `ef55781`):**
   - Paired 5+5 interleaved median: `102.79M / 104.64M` = **`0.9824×`** (**`-1.76%`** turns/s, `+1.80%` wall) — **PASS**.
2. **`rva23s64_native` (`V = 0`) `≥ 0.90×` same-host `rva23u64_native`:**
   - Main 5-trial median ratio: `92.99M / 102.68M` = **`0.9056×`** — **PASS**.
   - Paired 5+5 overhead block ratio: `92.20M / 102.79M` = `0.8969×` (noted candidly alongside the main 5-trial ratio).
3. **KVM `V = 1` guest-phase throughput `≥ 0.50×` same-host `rva23u64_native` (conservative diagnostic-phase protocol):**
   - `100.24M / 102.68M` = **`0.9762×`** (`0.980s` `v1_wall_s_diag`, **`69.6×` faster** than M6-A `1.44M` turns/s, **`1.95×` above** the pre-registered `0.50×` target) — **PASS**.
   - Full KVM host+guest run time: **`4.538s`** (`80.36M` turns/s, **`15.44×` faster** than M6-A `70.080s`).

**Benchmark protocol distinction:** The three Milestone 6 exit-gate criteria in [docs/dev-plan.md](../dev-plan.md) are evaluated independently from the earlier M6-A diagnostic-only overhead protocol in [m6-fast-path-baseline.md](m6-fast-path-baseline.md) (line 179). Specifically, Milestone 6 requires (1) `rva23u64_native` non-regression `≤ 3.0%` vs. `ef55781` (**PASS**: `-1.76%` turns/s / `+1.80%` wall), (2) `rva23s64_native / rva23u64_native ≥ 0.90×` (**PASS**: `0.9056×` in the main 5-trial series, while noting `0.8969×` in the paired 5+5 overhead block), and (3) KVM `V = 1 / rva23u64_native ≥ 0.50×` (**PASS**: `0.9762×`). By contrast, the M6-A `≤ 1.0%` default-build overhead check in [m6-fast-path-baseline.md](m6-fast-path-baseline.md) measured M6-A's opt-in diagnostic instrumentation against the pre-instrumentation commit `18c10c3`; this M6-C run compares against M6-A `ef55781` and records `-1.76%` turns/s / `+1.80%` wall on `rva23u64_native`, which is why the script's hardcoded `1.0%` limit reports `overhead_gate_passed: false` even though the `≤ 3.0%` Milestone 6 non-regression gate passes.

## 4. Verification Summary

- **`./scripts/check.sh`:** Passed (exit 0; `cargo fmt`, `cargo check`, `cargo clippy --all-targets -- -D warnings`, all `1,187` unit tests, all integration tests including `tests/repo_policy.rs`, doc tests, and `cargo doc`).
- **Component parity tests (`src/core/m6_c_parity_tests.rs`, 5/5 passed):**
  - Full-RAM byte-for-byte comparison across the entire 16 MiB RAM buffer, GPRs, FPRs, `fcsr`, strict CSR `Result`s (`read_as_machine` compared without `unwrap_or`), privilege, and `V`.
  - All 4 `(vsatp, hgatp)` Bare/paged combinations **plus** a discriminating `Bare + Sv57x4` high-GPA test (`GPA 0x0100_0000_8000_1000`, bit 56 set, `PMLEN = 7`, tagged pointer `0xFF00_0000_8000_1000`) proving `data_vs_paged` zero-extends rather than sign-extends GPAs with nonzero `V = 1` fast retirements and `software_tlb_hits`.
  - Reused VMID with distinct `hgatp` roots, **reused VS-stage ASID with distinct `vsatp` roots** (no `hfence.vvma`), VS → VU `sret` transition, and `MPRV + MPV` exclusion.
  - Full **16/16 `(mstatus.FS, vsstatus.FS)` matrix** with warmed block cache, direct warmed **FP-first block reuse across `V = 0 -> VS` and `V = 0 -> VU`** (asserting `executed == 0`, unchanged PC/state, and `!take_fast_fp_retry()` whenever either `FS == Off`; fast FP retirement and dual `FS`/`SD` dirtying when both `!= Off`), cold FP retry in `V = 1`, full **16/16 `(mstatus.VS, vsstatus.VS)` vector-state matrix** (`vsetvli`), `cbo.zero` full 64-byte cache-line checks (denied and permitted in VS and VU), and `mstateen0`/`hstateen0`/`sstateen0` gating (`ENVCFG`, `SE0`, and custom unprivileged CSR `0x800` for `C` in VU-mode).
  - Warmed `Svade` fault (`fast_retired_instructions_v1 >= 20`, `software_tlb_hits > 0`, `mcause = 15`), warmed `Svadu` update verifying **both `A` and `D`** bits set, implicit VS-stage PTE G-stage fault (`tinst = 0x3000`), genuine **2 MiB VS superpage** PT-alias store invalidation (warmed loop + direct `run_fast_batch_on_ram()` stopping with `executed == 1 && !preserve_tlb_write_gen` + subsequent `mcause = 13`), genuine **`Bare + Sv39x4` 2 MiB G-stage superpage** PT-alias store invalidation (warmed loop + direct `run_fast_batch_on_ram()` stopping before the next instruction + subsequent `mcause = 20`), and `Svnapot` 64 KiB G-stage leaf.
  - PMP G-stage denial (`mcause = 5`), external RAM-gen bump invalidating an actively cached `V = 1` guest loop (`write_gen_mismatch > 0`), and live TLB-invalidation parity for all four of `hfence.vvma`, `hfence.gvma`, `hinval.vvma`, and `hinval.gvma` (PTE mutated via HS-mode `sd` instruction, no external RAM write, verifying new mapping with nonzero `V = 1` fast retirements).
- **Admission-reject counter test (`src/core/fast_stats_tests.rs`):** Restored overlapping `V = 1` + inhibited `CY/IR` + active `EVENT_FENCE` + takeable IRQ assertions checking `v1_coincident_* == (1, 1, 1)` on primary reason `HpmActiveEventFence` and `(2, 2, 2)` when `physical_permission_checker` wins while still `V = 1`.
- **Hypervisor timer/interrupt tests (`src/machine/hypervisor_tests.rs`):** `m6_c_vstimecmp_htimedelta_wraparound_hvip_delegation_and_priority` passed covering forward wraparound, negative-offset underflow wraparound, masked-pending `1 -> 0 -> 1` wraparound, genuine **VS-mode (`V = 1`) `WFI` idle jump** with wrapped `vtime` and exact `mtime`/`wfi_idle_jump_ticks`, **masked-pending `VSEI`** fast-batch admission, and fast-vs-single-step parity at `VSTI`, `VSSI`, `VSEI`, and competing `M > HS > VS` interrupt delivery boundaries (matching `pc`, `privilege`, `V`, GPRs, `platform_mtime`, trap cause, and `OwnedMachine` `v1_turns`).
- **Public ELF CLI parity tests (`tests/m6_c_v1_fast_path_parity.rs`, 2/2 passed):**
  - `public_elf_v1_guest_fast_path_matches_single_step`: exercises **M → `mret` → VS (`priv=1`) → `sret` → VU (`priv=0`) → `ecall` → M** with `Sv39x4`, `PMM = 7` (plus `senvcfg.PMM` for VU), `vstimecmp` mid-batch cap, dual `FS`/`SD` dirtying, fail-closed M-mode trap handler verifying `mcause == 8`, `mepc`, `mstatus.{MPV,MPP,FS,SD}`, `vsstatus.{FS,SD}`, VS/VU loop counts, checksums, tagged loads, and RAM words, strict `(priv_level, pc, tail)` `--log-commits` parsing (verifying VS/VU entry & loop PCs retired, trapping `ecall` NOT retired, M-mode `csrr x27, mepc` matches), `fast_retired_instructions_v1 >= 150`, `software_tlb_hits > 0`, `virtualized == 0`, `timer_caps.vstimecmp > 0`, and exact cycle / retired-instruction parity.
  - `public_elf_v1_bare_sv57x4_high_gpa_pointer_mask`: discriminating `Bare + Sv57x4` high-GPA (`0x0100_0000_8000_1000`, bit 56 set, `PMLEN = 7`, tagged pointer `0xFF00_0000_8000_1000`) public ELF with fail-closed M-mode trap handler (`mcause == 10`), strict `--log-commits` checks, `fast_retired_instructions_v1 >= 50`, `software_tlb_hits > 0`, and exact cycle / retired-instruction parity.
- **Stage 6 mutation patches:** All 7 patches under `scripts/debug/stage6-mutations/` touching modified `src/` files passed `git apply --check`.
- **KVM guest verification (`scripts/verify_kvm_guest.sh`):** **PASS** on `184522b` (`370,028,731` host cycles, `4.45s` wall time, `Sv57x4` G-stage, 14-bit VMID, guest `sv57`, clean teardown).
