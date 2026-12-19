# Milestone 6-B: `RVA23S64` `V = 0` Fast-Path Recovery Report

**Status:** Current

**Authority:** Milestone 6-B recovery report under [docs/dev-plan.md](../dev-plan.md), stacked on Milestone 6-A baseline ([m6-fast-path-baseline.md](m6-fast-path-baseline.md); archived M6-A run in [m6-baseline-results.json](m6-baseline-results.json) at `62cd34bf2bd12389767e71220de69448729e1f06`). Machine-readable raw measurements for candidate `13c73c0108a30ff15507903cf949208907c079e0` (`dirty_tree: false`) and same-session interleaved M6-A baseline `ef55781384057bf14efd3bd9bacc9187035a4842` live in [m6-b-v0-results.json](m6-b-v0-results.json) (`schema_version: 2`).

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
3. **Diagnostic compatibility (`src/core/fast_stats.rs`, `src/core/fast.rs`):**
   - Retained `AdmissionRejectReason::HpmMcountinhibitCyIr` (`#[allow(dead_code)]`) and JSON field `hpm_mcountinhibit_cy_ir` (now always `0`) for schema compatibility with M6-A reports.
   - `pmp.mini_tlb_4k_inserts` and `pmp.superpage_4k_span_clips` are recorded strictly when PMP itself narrows a wider span (`pmp_lo > clip_lo || pmp_hi_incl < clip_hi_incl`) to `4096` bytes, evaluated before `SoftwareTlb::clean_store_subrange()` runs so PT-page tracking and 4 KiB leaves are never attributed to PMP.

## 2. Before / After Benchmark Results (`--trials 5 --overhead-trials 5 --skip-tlm --cross-prep-cycle-check`)

Measured on an idle `WorkOmarchy` (`Intel(R) Core(TM) i9-14900K`, `rustc 1.100.1 (20ddd0171 2026-11-25)`) from clean committed candidate `13c73c0108a30ff15507903cf949208907c079e0` (`dirty_tree: false`) against M6-A baseline `ef55781384057bf14efd3bd9bacc9187035a4842`. Cross-preparation verification passed with exact **`delta = 0`** completed turns on all three native workloads and byte-identical SHA-256 digests across all 12 generated artifacts.

### Same-Session Interleaved Check vs. M6-A `ef55781` (5 Pairs, Raw Arrays in `default_build_overhead`)

The 5-pair same-session interleaved comparison (`--baseline-bin` built from detached `ef55781384057bf14efd3bd9bacc9187035a4842`, `--overhead-trials 5 --skip-tlm`) measured:

| Workload | M6-A `ef55781` median | M6-B `13c73c0` median | Delta / Speedup |
| --- | ---: | ---: | ---: |
| `rva23u64_native` | `3.461s` (`3.410–3.502`, MAD `1.10%`, `104.10M` turns/s) | `3.496s` (`3.451–3.524`, MAD `0.79%`, `103.03M` turns/s) | **`+1.04%` wall (`-1.03%` turns/s)** |
| `rva23s64_native` | `34.207s` (`34.158–34.677`, MAD `0.14%`, `10.57M` turns/s) | **`3.884s`** (`3.865–3.894`, MAD `0.09%`, **`93.06M`** turns/s) | **`8.81×` faster (`-88.65%` wall, `+780.75%` turns/s)** |

*Note on the `+1.04%` `rva23u64_native` delta:* Well within the pre-registered M6-B non-regression tolerance (`≤ 3.0%` slowdown vs. same-host, same-session `rva23u64_native`); `bench_m6_baseline.py` marks `default_build_overhead.all_gates_passed: false` only because its script-level M6-A diagnostic overhead threshold is `1.0%` (`--allow-overhead-fail`).

### Standalone 5-Trial Candidate Loop (`workloads.*` vs. Archived M6-A `m6-baseline-results.json`)

The idle-host 5-trial candidate loop recorded verbatim in [m6-b-v0-results.json](m6-b-v0-results.json) measured:

| Workload | Metric | Archived M6-A (`62cd34b`) | M6-B Candidate (`13c73c0`) | Change / Ratio |
| --- | --- | ---: | ---: | ---: |
| `rva23u64_native` | Cycles | `360,255,946` | `360,255,946` | `delta = 0` |
| `rva23u64_native` | Median wall (s) | `3.416` | `3.489` (`3.445–3.579`, MAD `0.58%`) | `0.9791×` |
| `rva23u64_native` | Median turns/s | `105.47M` | `103.26M` (`100.66M–104.57M`) | `0.9791×` |
| `rva23s64_native` | Cycles | `361,446,017` | `361,446,017` | `delta = 0` |
| `rva23s64_native` | Median wall (s) | `34.288` | **`3.894`** (`3.826–3.942`, MAD `0.37%`) | **`8.81×` faster** |
| `rva23s64_native` | Median turns/s | `10.54M` | **`92.83M`** (`91.69M–94.46M`) | **`8.8058×`** |
| `rva23s64_kvm` | Cycles | `364,652,855` | `364,652,855` | `delta = 0` |
| `rva23s64_kvm` | Median wall (s) | `70.080` | `70.020` (`69.843–70.372`, MAD `0.25%`) | `1.0009×` (`V = 1` still excluded until M6-C) |
| `rva23s64_kvm` | Median turns/s | `5.20M` | `5.21M` (`5.18M–5.22M`) | `1.0009×` |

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
| `pmp.superpage_4k_span_clips` | `7,695,931` → **`0`** | `10,930,017` → **`0`** |
| `pmp.mini_tlb_4k_inserts` | `9,067,611` → **`0`** | `11,725,302` → **`0`** |
| `tlb.software_tlb_hits` | `102,274,951` → **`13,793,712`** | `238,088,450` → `231,975,633` |
| `tlb.mini_tlb_misses` (F / L / S) | `3.25M / 4.14M / 1.75M` → `3.43M / 4.96M / 2.36M` | `4.39M / 6.08M / 1.37M` → **`1.99M / 2.54M / 1.19M`** |
| KVM `V = 0` host wall (`diag`) | — | `3.458s` (`77.06M/s`) → `3.464s` (`76.91M/s`) |
| KVM `V = 1` guest wall (`diag`) | — | `68.215s` (`1.44M/s`) → `67.758s` (`1.45M/s`) |

## 3. Pre-Registered M6-B Target Check

1. **`rva23s64_native` (`V = 0`) ≥ `0.90×` same-host `rva23u64_native`:**
   - 5-pair same-session interleaved check (`default_build_overhead`, MAD `0.09%` / `0.79%`): `93.06M / 103.03M` = **`0.9032×`** — **PASS**.
   - Standalone 5-trial candidate loop (`workloads.*`, MAD `0.37%` / `0.58%`): `92.83M / 103.26M` = `0.8990×` (`0.898960`, `0.10` percentage points below `0.9000`, within the `0.37%` / `0.58%` MAD).
   - Pooled across all 10 idle-host candidate runs in this invocation (`workloads.*` + `default_build_overhead`): `93.04M / 103.17M` = **`0.9019×`**.
2. **`rva23u64_native` non-regression (`≤ 3.0%` slowdown vs. same-session M6-A baseline):**
   - Measured **`+1.04%` wall / `-1.03%` turns/s** (`0.9897× ≥ 0.97×`) — **PASS**.

## 4. Verification Summary

- **`./scripts/check.sh`:** Passed on `13c73c0` (exit 0; formatting, clippy `-D warnings`, all `1,181` unit tests, all integration tests including `tests/repo_policy.rs`, doc tests, and `cargo doc`).
- **Component & public ELF parity tests (re-run on `13c73c0`):**
  - `src/core/pmp_tests.rs`: `pmp_uniform_allowed_span_widens_clips_and_handles_edge_cases` passed.
  - `src/core/stateen_sscofpmf_tests.rs`: `fast_batch_admits_base_inhibit_bails_on_active_event_fence_and_matches_single_step` passed.
  - `src/core/m6_b_parity_tests.rs`: 9/9 full-state parity tests passed (whole-RAM byte-for-byte comparison, GPRs, FPRs, `fcsr`, 36 CSRs including hypervisor/VS CSRs, privilege, virtualized, turns, plus `OwnedMachine::platform_mtime()` parity) covering:
    - `EVENT_FENCE` execution in all 5 modes (`M`, `S`, `U`, `VS`, `VU`) for active vs. `xINH` vs. `mcountinhibit[3]`, `OF=0 -> 1` (sets `scountovf[3]` and `mip.LCOFIP`), `OF=1` repeat wrap (does not reassert cleared `LCOFIP`), and immediate `LCOFI` delivery (masked vs. enabled, non-delegated to M-mode vs. delegated `mideleg.LCOFI=1` to HS-mode). Confirmed mutating `record_hpm_event_in_mode()` to return early when `virtualized == true` fails `VS/active_of0`.
    - Overlapping prioritized PMP (`OFF`/`TOR`/`NA4`/`NAPOT`), locked `L=1` in M-mode, width-crossing accesses, and dynamic `pmp_epoch` bump invalidation verified by re-executing a previously warmed load (`mcause = 5`, `pmp_epoch_mismatch >= 1`).
    - Tracked PT-page stores inside a widened superpage with PMP, the end-of-RAM PT-page tail-store regression probe (`RAM_BASE + 0x3fe000` root PT, stores at `RAM_BASE + 0x3ff000`/`0x3ff008` under allow-all PMP) asserting `superpage_4k_span_clips == 0` and `mini_tlb_4k_inserts == 0`, and the positive 4 KiB `NAPOT` PMP clipping control (`m6b_pmp_4k_napot_clips_superpage_and_records_diagnostics`) asserting `superpage_4k_span_clips == 3` and `mini_tlb_4k_inserts == 3` across store, load, and fetch inside a 2 MiB Sv39 superpage.
    - `Svade`/`Svadu`, `Svnapot`, `Svpbmt`, and `Supm`.
  - `tests/m6_b_v0_fast_path_parity.rs`: public ELF CLI (`ruscv-sim run --isa rva23s64`) parity against `--log-commits` passed using separate `U=0` (S-mode) and `U=1` (U-mode) 2 MiB superpages, a fail-closed M-mode trap handler verifying `mcause == 8`, `mepc`, and M/S/U register & RAM checksums, nonzero `software_tlb_admissions`/`software_tlb_hits`/`mini_tlb_misses_fetch`/`mini_tlb_misses_store`, `fast_retired_instructions_v0 >= 200`, `superpage_4k_span_clips == 0`, exact cycle and retired-instruction parity, strict `core   0: <priv> 0x<pc>` commit-log parsing verifying S-mode (`priv=1`) and U-mode (`priv=0`) entry and loop retirements, confirming the trapping U-mode `ecall` does not appear as a retired instruction, verifying `mepc` via the M-mode (`priv=3`) trap handler's `csrr x27, mepc` writeback as trap metadata, and running the negative active `EVENT_FENCE` fallback control.
- **Stage 6 mutation patches:** All 6 patches touching modified `src/` files passed `git apply --check` on `c21fc12`.
- **Prior full-suite checks on `cb4d1d5` (not re-run after `c21fc12`/`13c73c0`'s 3-line counter-accounting & test-only follow-ups):**
  - ACT4 (`scripts/act4/run_act4.py`): **1,228/1,228** passed across all 24 selections (0 exclusions).
  - Sail `0.17.1` differential suites: all 4 suites passed (`rvv-sail-vlen128` 6/6, `rvv-sail-vlen256` 6/6, `priv-m3b-sail` 1/1, `priv-m4a-sail` 84/84 + 10/10 `hupmm` words, `priv-m4b-sail` 57/57 words; negative controls diverged as expected).
  - Linux 6.12 boot (`scripts/verify_linux_boot.sh --require-ext4`): **8/8** passed (`[6/8]` `rva23u64` `3.54s` / `101.95 MIPS`, `[7/8]` `rva23s64` `3.94s` / `91.78 MIPS`, `[8/8]` `rva23s64` TLM+DMI `503.88s` / `0.70 MIPS`).
