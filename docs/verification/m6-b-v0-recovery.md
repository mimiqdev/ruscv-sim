# Milestone 6-B: `RVA23S64` `V = 0` Fast-Path Recovery Report

**Status:** Current

**Authority:** Milestone 6-B recovery report under [docs/dev-plan.md](../dev-plan.md), stacked on Milestone 6-A baseline (`9b1609a54189d7c87f5cad3da23e4522b69f72ea`, [m6-fast-path-baseline.md](m6-fast-path-baseline.md)). Machine-readable raw measurements live in [m6-b-v0-results.json](m6-b-v0-results.json) (`schema_version: 2`); M6-A baseline remains untouched in [m6-baseline-results.json](m6-baseline-results.json).

## 1. Summary of Changes

1. **`mcountinhibit.CY`/`IR` admission (`src/csr/mod.rs`, `src/core/fast.rs`):**
   - `RiscvCore::can_run_fast_batch()` and `classify_admission_reject_reason()` now call `CsrFile::has_active_event_fence_hpm()` instead of the removed `has_active_hpm_counter()`.
   - Base-counter inhibition (`mcountinhibit.CY` bit 0 / `IR` bit 2, already honored by `CsrFile::add_retired_counters`) is admitted to native fast batches across M/S/U modes.
   - Active uninhibited `EVENT_FENCE` HPM counters (`mhpmevent3..31` matching `EVENT_FENCE`, uninhibited by `mcountinhibit[k]` and the current `(privilege, V)` `xINH` bit) remain excluded via `HpmActiveEventFence`, preserving exact `OF` / `mip.LCOFIP` boundary semantics per the ADR-0004 M6-B amendment.
   - Masked pending `mip.LCOFIP == 1` (not accepted by `accepted_interrupt()`) does not block fast batching; any takeable `LCOFI` (or other interrupt) still rejects via `PendingInterrupt`.
2. **Safe PMP mini-TLB span widening (`src/core/pmp.rs`, `src/core/fast.rs`):**
   - Added `pmp_uniform_allowed_span(bank, win_lo, win_hi_incl, page_pa, access, privilege)` using `u128` interval math over lowest-index-priority entries `0..16` (handling `OFF`, `TOR`, degenerate `TOR`, `NA4`, `NAPOT`, `L=1` locking in M-mode, default M-mode allow, and `u64::MAX` saturation without overflow) rounded inward to 4 KiB boundaries so no width-crossing non-page-straddling access can straddle a PMP boundary.
   - Replaced unconditional 4 KiB clipping in `slow_translate_fetch`, `slow_translate_load`, `slow_translate_store`, and bare-mode PMP caches (`PhysSpan`) with the safe 4 KiB-aligned intersection of: (1) translated leaf span (or bare RAM span), (2) maximal uniform lowest-index PMP span, (3) physical RAM bounds, and (4) for stores, `SoftwareTlb::clean_store_subrange` (guaranteed free of tracked page-table pages).
   - Unaligned RAM bases, `< 4 KiB` RAM, tail pages, tracked PT-page stores, and split/partial-page PMP regions validate only the single 4 KiB page or fall back to single-step.
3. **Diagnostic compatibility (`src/core/fast_stats.rs`):**
   - Retained `AdmissionRejectReason::HpmMcountinhibitCyIr` (`#[allow(dead_code)]`) and JSON field `hpm_mcountinhibit_cy_ir` (now always `0`) for schema compatibility with M6-A reports.
   - `pmp.mini_tlb_4k_inserts` and `pmp.superpage_4k_span_clips` now count only spans that PMP actually restricts to `4096` bytes.

## 2. Before / After Benchmark Results (`--trials 5 --skip-tlm --cross-prep-cycle-check`)

Measured on `WorkOmarchy` (`Intel(R) Core(TM) i9-14900K`, `load average: 0.91, 1.49, 2.42` at start). Cross-preparation verification passed with exact **`delta = 0`** completed turns on all three native workloads and byte-identical SHA-256 digests across all 12 generated artifacts.

| Workload | Metric | M6-A Baseline | M6-B Candidate | Change / Ratio |
| --- | --- | ---: | ---: | ---: |
| `rva23u64_native` | Cycles | `360,255,946` | `360,255,946` | `delta = 0` |
| `rva23u64_native` | Median wall (s) | `3.416` | `3.545` (`3.501–3.570`, MAD `0.70%`) | `0.96×` *(see same-session below)* |
| `rva23u64_native` | Median turns/s | `105.47M` | `101.63M` (`100.93M–102.89M`) | `0.9636×` |
| `rva23s64_native` | Cycles | `361,446,017` | `361,446,017` | `delta = 0` |
| `rva23s64_native` | Median wall (s) | `34.288` | **`3.890`** (`3.871–3.912`, MAD `0.23%`) | **`8.81×` faster** |
| `rva23s64_native` | Median turns/s | `10.54M` | **`92.92M`** (`92.39M–93.37M`) | **`8.8148×`** |
| `rva23s64_kvm` | Cycles | `364,652,855` | `364,652,855` | `delta = 0` |
| `rva23s64_kvm` | Median wall (s) | `70.080` | `70.273` (`70.008–71.248`, MAD `0.36%`) | `1.00×` (`V = 1` still excluded until M6-C) |
| `rva23s64_kvm` | Median turns/s | `5.20M` | `5.19M` (`5.12M–5.21M`) | `0.9973×` |

### Same-Session Interleaved Check vs. M6-A `9b1609a` (5 Pairs)

A direct same-session interleaved comparison (`--baseline-bin` built from detached `9b1609a`, `--overhead-trials 5 --skip-tlm`) measured:

| Workload | M6-A `9b1609a` median | M6-B median | Delta / Speedup |
| --- | ---: | ---: | ---: |
| `rva23u64_native` | `3.462s` (`104.06M` turns/s) | `3.499s` (`102.96M` turns/s) | **`+1.07%` wall (`-1.06%` turns/s)** |
| `rva23s64_native` | `34.748s` (`10.40M` turns/s) | `3.880s` (`93.16M` turns/s) | **`8.96×` faster** |

*Note on the `+1.07%` `rva23u64_native` delta:* This is well within the pre-registered M6-B non-regression noise tolerance (`≤ 3.0%` slowdown vs. same-host, same-session `rva23u64_native`). It likely reflects minor stack/argument spill overhead from adding three RAM-bound parameters (`ram_base`, `effective_ram_len`, `ram_page_aligned`) to `slow_translate_fetch` (which is called `3.31M` times on `rva23u64_native` even with `pmp_bank == None`).

### Diagnostic Counter Comparison (`--fast-path-stats`)

| Counter | `rva23s64_native` M6-A → M6-B | `rva23s64_kvm` M6-A → M6-B |
| --- | ---: | ---: |
| `total_batch_requests` | `49,568,632` → `1,478,083` | `100,006,221` → `100,006,221` |
| `batch_outcomes.admission_rejected` | `48,750,849` → **`120`** | `98,199,650` → `98,199,650` |
| `admission_reject_reasons.hpm_mcountinhibit_cy_ir` | `48,750,788` → **`0`** | `0` → `0` |
| `admission_reject_reasons.hpm_active_event_fence` | `0` → `0` | `0` → `0` |
| `admission_reject_reasons.pending_interrupt` | `60` → `119` | `4,669` → `4,669` |
| `execution.fast_retired_instructions_v0` | `311,931,469` → **`360,024,855`** | `264,691,604` → `264,691,604` |
| `execution.single_step_turns_v0` | `49,514,548` → **`1,421,162`** | `1,766,271` → `1,766,271` |
| `pmp.superpage_4k_span_clips` | `7,695,931` → **`5`** | `10,930,017` → **`202`** |
| `pmp.mini_tlb_4k_inserts` | `9,067,611` → `2,220,622` | `11,725,302` → `795,435` |
| `tlb.software_tlb_hits` | `102,274,951` → **`13,793,712`** | `238,088,450` → `231,975,633` |
| `tlb.mini_tlb_misses` (F / L / S) | `3.25M / 4.14M / 1.75M` → `3.43M / 4.96M / 2.36M` | `4.39M / 6.08M / 1.37M` → **`1.99M / 2.54M / 1.19M`** |
| KVM `V = 0` host wall (`diag`) | — | `3.458s` (`77.06M/s`) → `3.428s` (`77.73M/s`) |
| KVM `V = 1` guest wall (`diag`) | — | `68.215s` (`1.44M/s`) → `67.941s` (`1.45M/s`) |

## 3. Pre-Registered M6-B Target Check

1. **`rva23s64_native` (`V = 0`) ≥ `0.90×` same-host `rva23u64_native`:**
   - 5-trial benchmark (`m6-b-v0-results.json`): `92.92M / 101.63M` = **`0.9143×`** — **PASS**.
   - 5-pair same-session interleaved check: `93.16M / 102.96M` = **`0.9048×`** — **PASS**.
2. **`rva23u64_native` non-regression (`≤ 3.0%` slowdown vs. same-session M6-A baseline):**
   - Measured **`+1.07%` wall / `-1.06%` turns/s** (`0.9894× ≥ 0.97×`) — **PASS**.

## 4. Verification Summary

- **`./scripts/check.sh`:** Passed (exit 0; formatting, clippy `-D warnings`, all `1,177` unit tests, all integration tests including `tests/repo_policy.rs`, doc tests, and `cargo doc`).
- **Component & public ELF parity tests:**
  - `src/core/pmp_tests.rs`: `pmp_uniform_allowed_span_widens_clips_and_handles_edge_cases` passed.
  - `src/core/m6_b_parity_tests.rs`: 6/6 full-state parity tests passed (RAM, GPRs, FPRs, `fcsr`, 27 CSRs, privilege, virtualized, turns/`mtime`) covering `EVENT_FENCE` + `OF` clear/set + `LCOFI` across M/S/U/VS/VU, overlapping prioritized PMP (`OFF`/`TOR`/`NA4`/`NAPOT`), locked `L=1` in M-mode, width-crossing accesses, dynamic `pmp_epoch` bumps, tracked PT-page stores inside widened superpage with PMP, `Svade`/`Svadu`, `Svnapot`, `Svpbmt`, and `Supm`.
  - `tests/m6_b_v0_fast_path_parity.rs`: public ELF CLI (`ruscv-sim run --isa rva23s64`) parity against `--log-commits` passed (positive `mcountinhibit.CY|IR` admitted fast batching with zero `superpage_4k_span_clips` and exact retired-instruction parity; negative active `EVENT_FENCE` fallback control).
- **Stage 6 mutation patches:** All 5 patches touching modified `src/` files passed `git apply --check`.
- **ACT4 (`scripts/act4/run_act4.py`):** **1,228/1,228** passed across all 24 selections (0 exclusions).
- **Sail `0.17.1` differential suites:** All 4 suites passed (`rvv-sail-vlen128` 6/6, `rvv-sail-vlen256` 6/6, `priv-m3b-sail` 1/1, `priv-m4a-sail` 84/84 + 10/10 `hupmm` words, `priv-m4b-sail` 57/57 words; all negative controls diverged as expected).
- **Linux 6.12 boot (`scripts/verify_linux_boot.sh --require-ext4`):** **8/8** passed (`[6/8]` `rva23u64` `3.54s` / `101.95 MIPS`, `[7/8]` `rva23s64` `3.94s` / `91.78 MIPS`, `[8/8]` `rva23s64` TLM+DMI `503.88s` / `0.70 MIPS`).
