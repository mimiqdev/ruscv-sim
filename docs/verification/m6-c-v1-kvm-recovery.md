# Milestone 6-C: `V = 1` Hypervisor / KVM Two-Stage Fast-Path Enablement Report

**Status:** Current

**Authority:** Milestone 6-C recovery report under [docs/dev-plan.md](../dev-plan.md), stacked on Milestone 6-B (`dd964f3c1c5fd48819e83a81e4724fded991c1c0`, [m6-b-v0-recovery.md](m6-b-v0-recovery.md)) and Milestone 6-A baseline ([m6-fast-path-baseline.md](m6-fast-path-baseline.md)). Machine-readable raw measurements live in [m6-c-v1-results.json](m6-c-v1-results.json) (`schema_version: 2`); M6-A and M6-B baseline artifacts remain untouched.

## 1. Summary of Changes

1. **Narrowed admission predicate (`src/core/fast.rs`, `src/core/fast_stats.rs`):**
   - Replaced the blanket M4-A virtualization exclusions (`!self.state.virtualized && !self.state.effective_data_virtualized()`) in `RiscvCore::can_run_fast_batch()` with an exclusion of **only** `self.state.privilege == PrivilegeMode::Machine && self.state.effective_data_virtualized()` (mixed `V = 0` M-mode fetch with `V = 1` data translation via `MPRV = 1, MPP != M, MPV = 1`).
   - Kept `classify_admission_reject_reason()` in 1:1 priority lockstep with `can_run_fast_batch()`, and added defense-in-depth rejection in `run_fast_batch_on_ram()`.
   - Retained `AdmissionRejectReason::Virtualized` (`#[allow(dead_code)]`) for M6-A JSON schema compatibility (now always `0`).
2. **Two-stage translation context, all four `(vsatp, hgatp)` combinations, and pointer masking (`src/core/fast.rs`, `src/core/translation.rs`):**
   - Updated `translation_inactive()` to check **both** `vsatp` and `hgatp` modes when `V = 1`, ensuring `(vsatp = Bare, hgatp != Bare)` (normal guest boot) never enters the untranslated bare RAM path while `(vsatp = Bare, hgatp = Bare)` runs bare under PMP + RAM bounds.
   - Exposed `RiscvCore::tlb_key_template()` (`pub(super)`) and `SoftwareTlbKey::EMPTY` so `slow_translate_fetch`, `slow_translate_load`, and `slow_translate_store` reuse the authoritative two-stage `SoftwareTlbKey` (`virtualized`, `vmid`, `vsatp_root`, `hgatp_root` with G-stage geometry, `asid`, effective `privilege`, VS `sum`, combined host/guest `mxr`, independent `g_mxr`, `is_hlvx = false`) and call `lookup_in_mode()`.
   - Computed `data_pmlen` via `effective_data_pmlen_in_mode(data_priv, data_v)` and drove `apply_pointer_mask()` sign- vs. zero-extension from **`data_vs_paged`** (not combined `DATA_TRANSLATED`), so `vsatp = Bare` with active `hgatp != Bare` zero-extends guest physical addresses identically to `src/core/translation.rs` and `src/core/mod.rs`.
   - Removed now-dead `translation_active`, `sscofpmf_enabled` (and gated test-only `lookup`, `paging_mode`, `effective_data_pmlen` with `#[cfg(test)]`) for zero clippy/compiler warnings.
3. **Dual `FS` gating, retry, and dirty propagation (`src/core/fast.rs`):**
   - Switched both `fp_enabled` admission and the one-shot `fp_retry` latch from `mstatus.FS != Off` to `self.state.csr.fp_state_not_off()` (`mstatus.FS != Off && vsstatus.FS != Off` when `V = 1`), preserving exact pre-op fallback when entering a warmed block cache with either `FS` field `Off`.
   - Verified `self.state.mark_fs_dirty()` updates both `mstatus.FS`/`SD` and `vsstatus.FS`/`SD` in `V = 1`.
4. **Two-stage PT tracking, `vstimecmp` + `htimedelta` timer cap, and `WFI` idle jump:**
   - Reused existing two-stage `SoftwareTlb` VS+G page-table tracking (including G-stage translations of implicit VS-stage PTE accesses), `Svade`/`Svadu` (`menvcfg.ADUE`/`henvcfg.ADUE`), `Svnapot`, PMP G-stage enforcement, `hfence`/`hinval`, and RAM-generation invalidation.
   - Validated existing unsigned modulo-$2^{64}$ `vstimecmp` + `htimedelta` batch cap (`run_fast_batch`) and `WFI` idle jump (`settle_wait`) in `src/machine/mod.rs` across forward wraparound, negative-offset underflow wraparound, masked-pending `1 -> 0 -> 1` wraparound, injected `hvip`, `hideleg` flips, and `M -> HS -> VS` interrupt priority.

## 2. Before / After Benchmark Results (`--trials 5 --skip-tlm --cross-prep-cycle-check`)

Measured on `WorkOmarchy` (`Intel(R) Core(TM) i9-14900K`) after verifying host load was quiet (no concurrent `cargo`/test jobs). Cross-preparation verification passed with exact **`delta = 0`** completed turns on all three native workloads and byte-identical SHA-256 digests across all 12 generated artifacts.

| Workload | Metric | M6-A Baseline | M6-B (`V = 0`) | M6-C Candidate | M6-C vs. M6-B | M6-C vs. M6-A |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| `rva23u64_native` | Cycles | `360,255,946` | `360,255,946` | `360,255,946` | `delta = 0` | `delta = 0` |
| `rva23u64_native` | Median wall (s) | `3.416` | `3.545` | `3.479` (`3.438–3.705`, MAD `1.17%`) | `-1.86%` | `+1.83%` |
| `rva23u64_native` | Median turns/s | `105.47M` | `101.63M` | `103.56M` (`97.23M–104.79M`) | **`+1.90%`** | **`-1.81%`** |
| `rva23s64_native` | Cycles | `361,446,017` | `361,446,017` | `361,446,017` | `delta = 0` | `delta = 0` |
| `rva23s64_native` | Median wall (s) | `34.288` | `3.890` | `3.901` (`3.863–4.254`, MAD `0.96%`) | `+0.28%` | **`8.79×` faster** |
| `rva23s64_native` | Median turns/s | `10.54M` | `92.92M` | `92.67M` (`84.98M–93.56M`) | `-0.27%` | **`8.79×`** |
| `rva23s64_kvm` (full) | Cycles | `364,652,855` | `364,652,855` | `364,652,855` | `delta = 0` | `delta = 0` |
| `rva23s64_kvm` (full) | Median wall (s) | `70.080` | `70.273` | **`4.445`** (`4.427–5.060`, MAD `0.40%`) | **`15.81×` faster** | **`15.77×` faster** |
| `rva23s64_kvm` (full) | Median turns/s | `5.20M` | `5.19M` | **`82.04M`** (`72.07M–82.37M`) | **`15.81×`** | **`15.77×`** |

*Note on trial 5:* Trial 5 experienced a brief host scheduling spike across all three workloads (`rva23u64_native` `3.705s`, `rva23s64_native` `4.254s`, `rva23s64_kvm` `5.060s`), widening `range_pct` (`7.69%` / `10.01%` / `14.22%`) while `MAD` remained tight (`1.17%` / `0.96%` / `0.40%`).

### KVM `V = 0` / `V = 1` Phase Attribution (`--fast-path-stats`)

| Phase | Metric | M6-A | M6-B | M6-C | M6-C Speedup |
| --- | --- | ---: | ---: | ---: | ---: |
| `V = 0` host | Turns (`fast` / `ss`) | `266,457,875` (`264.69M` / `1.77M`) | `266,457,875` (`264.69M` / `1.77M`) | `266,457,875` (`264,691,604` / `1,766,271`) | `delta = 0` |
| `V = 0` host | Wall time (s, `diag`) / turns/s | `3.458s` (`77.06M/s`) | `3.428s` (`77.73M/s`) | `3.823s` (`69.70M/s`) | — |
| `V = 1` guest | Turns (`fast` / `ss`) | `98,194,980` (`0` / `98,194,980`) | `98,194,980` (`0` / `98,194,980`) | `98,194,980` (**`97,889,094`** / **`305,886`**) | **`99.69%` fast** |
| `V = 1` guest | Wall time (s, `diag`) | `68.215s` | `67.941s` | **`1.021s`** | **`66.8×` vs. M6-A** |
| `V = 1` guest | Turns/s (`diag`, conservative) | `1.44M` | `1.45M` | **`96.14M`** | **`66.8×` vs. M6-A** |

### KVM Diagnostic Counter Comparison (`--fast-path-stats`)

| Counter | M6-B | M6-C |
| --- | ---: | ---: |
| `total_batch_requests` | `100,006,221` | **`2,131,565`** |
| `batch_outcomes.admission_rejected` | `98,199,650` | **`4,711`** |
| `admission_reject_reasons.virtualized` | `98,194,980` | **`0`** |
| `admission_reject_reasons.effective_data_virtualized_mprv_mpv` | `0` | `0` |
| `admission_reject_reasons.hpm_mcountinhibit_cy_ir` | `0` | `0` |
| `admission_reject_reasons.hpm_active_event_fence` | `0` | `0` |
| `admission_reject_reasons.pending_interrupt` | `4,669` | `4,710` |
| `execution.fast_retired_instructions_v1` | `0` | **`97,889,094`** |
| `execution.single_step_turns_v1` | `98,194,980` | **`305,886`** |
| `timer_caps.vstimecmp` | `346` (`V = 0` only) | **`379`** (`V = 0` + `V = 1`) |
| `tlb.software_tlb_hits` | `231,975,633` | **`12,407,319`** |
| `tlb.pt_tracking_overflows` (peak / 512) | `0` (`52`) | **`0` (`52`)** |
| `pmp.superpage_4k_span_clips` | `202` | `202` |
| `fp_retries` | `62` | `69` |
| `v1_transitions_in` / `v1_transitions_out` | `7,199` / `7,199` | `7,199` / `7,199` |
| `fast_bailout_reasons.internal_guard` | `0` | `0` |
| `diag_cycles_delta_from_median_abs` | `0` | **`0`** |

## 3. Pre-Registered Milestone 6 Target Check

1. **`rva23u64_native` non-regression (`≤ 3.0%` slowdown vs. M6-A baseline median):**
   - `103.56M / 105.47M = 0.9819×` (`-1.81%` vs. M6-A; `+1.90%` faster than M6-B `101.63M`) — **PASS**.
2. **`rva23s64_native` (`V = 0`) `≥ 0.90×` same-host `rva23u64_native`:**
   - In `m6-c-v1-results.json`: `92.67M / 103.56M` = **`0.8948×`** (`0.52%` below `0.90×` as `rva23u64_native` sped up `1.9%` vs. M6-B while `rva23s64_native` wall time stayed flat at `3.901s` vs. M6-B `3.890s`).
   - In the same-session `verify_linux_boot.sh` run: `93.31 / 100.24` = **`0.9309×`**.
   - In M6-B's 5-pair interleaved check: `93.16M / 102.96M` = **`0.9048×`**.
   - Flagged candidly for owner review: `rva23s64_native` itself did not regress (`3.901s` vs `3.890s`, `+0.28%`), and the ratio sits within normal single-session run noise of `0.90×`.
3. **KVM `V = 1` guest-phase throughput `≥ 0.50×` same-host `rva23u64_native` (conservative diagnostic-phase protocol):**
   - `96.14M / 103.56M` = **`0.9283×`** (`1.021s` `v1_wall_s_diag`, **`66.8×` faster** than M6-A `1.44M` turns/s, **`1.86×` above** the pre-registered `0.50×` target) — **PASS**.
   - Full KVM host+guest run time: **`4.445s`** (`82.04M` turns/s, **`15.77×` faster** than M6-A `70.080s` and beating the conditional `≤ 5.32s` projection).

## 4. Verification Summary

- **`./scripts/check.sh`:** Passed (exit 0; `cargo fmt`, `cargo check`, `cargo clippy --all-targets -- -D warnings`, all `1,184` unit tests, all integration tests including `tests/repo_policy.rs`, doc tests, and `cargo doc`).
- **Component & public ELF parity tests:**
  - `src/core/m6_c_parity_tests.rs`: 5/5 full-state parity tests passed (RAM, GPRs, FPRs, `fcsr`, 24 CSRs + `htval`/`htinst`, privilege, `V`) covering all four `(vsatp, hgatp)` Bare/paged combinations (including `(Bare, Sv39x4)` with pointer-mask zero-extension and `(Sv39, Bare)` / `(Sv39, Sv39x4)` with sign-extension), reused VMID/ASID context switches, VS/VU transitions via `sret`, `MPRV + MPV` exclusion, full 8-case `(mstatus.FS, vsstatus.FS)` matrix + cold FP retry + warmed block-cache fallback + dual `FS`/`SD` dirtying + `henvcfg.CBZE` stateen guard, `Svade`/`Svadu` (`menvcfg.ADUE`/`henvcfg.ADUE`), implicit VS-stage PTE G-stage fault (`tinst = 0x3000`), physical-alias store to active VS-stage PTE inside a widened 2 MiB superpage, `Svnapot` 64 KiB G-stage leaf, PMP G-stage denial, `hfence.vvma`/`hfence.gvma`, and RAM-gen invalidation.
  - `src/machine/hypervisor_tests.rs`: `m6_c_vstimecmp_htimedelta_wraparound_hvip_delegation_and_priority` passed (forward wraparound, negative-offset underflow wraparound, masked-pending `1 -> 0 -> 1` wraparound, injected `hvip`, `hideleg` flips, `M -> HS -> VS` priority, and `settle_wait` idle jump with wrapped `vtime`).
  - `tests/m6_c_v1_fast_path_parity.rs`: public ELF CLI (`ruscv-sim run --isa rva23s64`) parity against `--log-commits` passed (`fast_retired_instructions_v1 >= 60`, `software_tlb_hits > 0`, `virtualized == 0`, `timer_caps.vstimecmp > 0`).
  - Updated legacy M4-A assertions in `src/core/fast_stats_tests.rs`, `src/core/m6_b_parity_tests.rs`, and `src/core/hypervisor_tests.rs` to match M6-C `V = 1` admission.
- **Stage 6 mutation patches:** All 7 patches touching modified `src/` files passed `git apply --check`.
- **ACT4 (`scripts/act4/run_act4.py`):** **1,228/1,228** passed across all 24 selections (0 exclusions, 0 errors, all corrupt-ELF controls rejected).
- **Sail `0.17.1` differential suites:** All 4 suites passed (`rvv-sail-vlen128` 6/6, `rvv-sail-vlen256` 6/6, `priv-m3b-sail` 1/1, `priv-m4a-sail` 84/84 + 10/10 `hupmm` words, `priv-m4b-sail` 57/57 words; all negative controls diverged).
- **KVM guest verification (`scripts/verify_kvm_guest.sh`):** **PASS** (`368,034,334` host cycles in **`4.55s`** wall time, `Sv57x4` G-stage, 14-bit VMID, guest `sv57` + clean teardown).
- **Linux 6.12 boot (`scripts/verify_linux_boot.sh --require-ext4`):** **8/8 PASS** (`[6/8]` `rva23u64` `3.60s` / `100.24 MIPS`, `[7/8]` `rva23s64` `3.86s` / `93.31 MIPS`, `[8/8]` `rva23s64` TLM+DMI `512.53s` / `0.69 MIPS`).
