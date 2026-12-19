# Milestone 6-A: Reproducible Performance Baseline & Fast-Path Diagnostics

**Status:** Current

**Authority:** Milestone 6-A baseline report and pre-registered exit targets under [docs/dev-plan.md](../dev-plan.md) (baseline `18c10c3e9d651605722e4586aa6c537d281fd051`). Machine-readable raw measurements live in [m6-baseline-results.json](m6-baseline-results.json); harness script is [bench_m6_baseline.py](../../scripts/bench_m6_baseline.py). Zero behavioral, ISA, or cycle-count changes relative to `18c10c3e9d651605722e4586aa6c537d281fd051`.

## 1. Host, Build, and Pinned Inputs

| Property | Value |
| --- | --- |
| Host | `WorkOmarchy` (`Linux-7.3.8-1-omarchy-x86_64-with-glibc2.44`) |
| CPU | `Intel(R) Core(TM) i9-14900K` |
| Rust toolchain | `rustc 1.100.1 (20ddd0171 2026-11-25)` |
| Baseline commit | `18c10c3e9d651605722e4586aa6c537d281fd051` |
| Timestamp (UTC) | `2026-12-19T04:09:30Z` |
| OpenSBI v1.9 SHA-256 | `7deb9e0ca589aa365b8588cae310f615dea68ba18b63917dd059b39577a59e9b` |
| BusyBox `1.37.0-r15` SHA-256 | `c64680d39584a16cb579dc79fdfd9b729ec9b0d8c9620054335420dcdee97224` |
| Linux `6.12.120-r0` APK SHA-256 | `c18bd127aaa17067569026708175e37b8a03b5cfc8a94c034b6aa82ed2f32dce` |
| KVM Linux `6.12.120` SHA-256 | `00cef364529fbbb19aa0b69b28292af615d60d395caff411c76c753e3292ac24` |
| `kvmtool` (`lkvm`) commit | `9d878d91b34fd091339ef2b3f5166ead6dd93593` (config SHA-256 `1fbdbd5bf829cfe75c0fe01c0b0850a43f3c5818522320d4e4e0dc28110bd6b9`) |
| DTS `ruscv-virt-rva23u64.dts` SHA-256 | `b30f23c7b2ebdf5ee3488d262cfb7f9b263ac55479f41d15ccfd758514370cf3` |
| DTS `ruscv-virt-rva23s64.dts` SHA-256 | `18c0d5f5d30c53f9e548245779a03be074b8b9178f7bd2900fad502026c446b7` |

Diagnostic instrumentation is opt-in via `--fast-path-stats <FILE>`. When omitted (all timed runs below), `run_fast_batch_impl` compiles to the `DIAG = false` specialization with no hot-loop diagnostic branches or counter increments.

Reproduce with:

```bash
python3 -E scripts/bench_m6_baseline.py \
  --candidate-bin target/release/ruscv-sim \
  --baseline-bin /path/to/18c10c3/target/release/ruscv-sim \
  --trials 5 \
  --overhead-trials 5 \
  --output-json docs/verification/m6-baseline-results.json
```

## 2. Default-Build Overhead vs. Uninstrumented `18c10c3`

Five interleaved pairs (`baseline` vs. `candidate`, alternating order) with `--fast-path-stats` disabled:

| Workload | Baseline median wall (s) | Candidate median wall (s) | Wall overhead | Baseline median turns/s | Candidate median turns/s | Turns/s delta |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `rva23u64_native` | `3.375` (MAD `0.49%`, range `2.33%`) | `3.387` (MAD `0.42%`, range `1.27%`) | **`+0.36%`** | `107.04M` | `106.66M` | **`-0.35%`** |
| `rva23s64_native` | `33.906` (MAD `0.06%`, range `0.66%`) | `33.695` (MAD `0.14%`, range `0.45%`) | **`-0.62%`** | `10.66M` | `10.73M` | **`+0.62%`** |

Both workloads satisfy the **≤ 1%** default release overhead requirement and preserve exact cycle-for-cycle counts relative to `18c10c3`.

## 3. Interleaved Timing Baseline (Uninstrumented Release)

Five interleaved trials per native workload (alternating run order); one observation-only trial for `rva23s64_tlm_dmi` (which uses the initramfs without `rvv_user_test`, matching `scripts/verify_linux_boot.sh` test 8).

| Workload | n | Cycles (median / min–max) | Wall time (s, median / min–max) | Wall MAD / range | Turns/s (median / min–max) | Host-retired/s (median wall) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `rva23u64_native` | 5 | `361,257,151` (`0` var.) | `3.385` (`3.363–3.399`) | `0.33%` / `1.06%` | `106.73M` (`106.27M–107.41M`) | `106.73M` (`361,249,144` retired) |
| `rva23s64_native` | 5 | `361,446,955` (`0` var.) | `33.814` (`33.666–34.018`) | `0.44%` / `1.04%` | `10.69M` (`10.63M–10.74M`) | `10.69M` (`361,445,442` retired) |
| `rva23s64_kvm` (full) | 5 | `367,151,778` (`0` var.) | `69.605` (`69.414–69.722`) | `0.17%` / `0.44%` | `5.27M` (`5.27M–5.29M`) | `5.27M` (`367,126,123` retired) |
| `rva23s64_tlm_dmi` *(obs.)* | 1 | `354,200,940` | `496.252` | — | `0.71M` | — |

Observed cycle-count variance across all 5 trials is **`0` cycles (`0.00%`)** on every native workload, and the diagnostic run matched the exact cycle count (`0.00%` delta) on all three native workloads.

### KVM `V = 0` / `V = 1` Phase Attribution (Diagnostic Run)

| Phase | Turns | % of turns | Host-retired insns | Fast retired | Single-step turns | Traps | Wall time (s) | % of wall | Turns/s | Retired/s |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `V = 0` host | `269,366,546` | `73.37%` | `269,348,590` | `267,602,975` | `1,763,571` | `17,956` | `3.472` | `4.96%` | `77.58M` | `77.57M` |
| `V = 1` guest | `97,785,232` | `26.63%` | `97,777,533` | `0` | `97,785,232` | `7,699` | `66.483` | `95.04%` | **`1.47M`** | **`1.47M`** |
| Total | `367,151,778` | `100.00%` | `367,126,123` | `267,602,975` | `99,548,803` | `25,655` | `69.955` | `100.00%` | `5.25M` | `5.25M` |

Virtualization transitions: `v1_transitions_in = 7,201`, `v1_transitions_out = 7,201` (mean `~13,580` guest turns per VM entry). Total diagnostic process wall time (`70.038s`) closely matches uninstrumented median (`69.605s`, `+0.62%`).

## 4. Fast-Path Diagnostic Breakdown (Separate `--fast-path-stats` Runs)

### 4.1 Mutually Exclusive Per-Batch-Request Outcomes

`admission_rejected + zero_retire_after_retry + boundary_shortened + full_limit == total_batch_requests` (verified by `validate_invariants` in Rust and Python):

| Counter | `rva23u64_native` | `rva23s64_native` | `rva23s64_kvm` |
| --- | ---: | ---: | ---: |
| `total_batch_requests` | `1,351,636` | `49,124,105` | `99,594,419` |
| `admission_rejected` | `125` (`0.01%`) | **`48,452,772` (`98.63%`)** | **`97,789,903` (`98.19%`)** |
| `zero_retire_after_retry` | `36,073` (`2.67%`) | `15,838` (`0.03%`) | `253,068` (`0.25%`) |
| `boundary_shortened` | `1,258,389` (`93.10%`) | `601,232` (`1.22%`) | `1,505,832` (`1.51%`) |
| `full_limit` | `57,049` (`4.22%`) | `54,263` (`0.11%`) | `45,616` (`0.05%`) |

### 4.2 Admission Rejection Primary Reasons (Mutually Exclusive)

| Primary reason | `rva23u64_native` | `rva23s64_native` | `rva23s64_kvm` |
| --- | ---: | ---: | ---: |
| `virtualized` (`V = 1`) | `0` | `0` | **`97,785,232`** |
| `effective_data_virtualized_mprv_mpv` | `0` | `0` | `0` |
| `hpm_mcountinhibit_cy_ir` | `0` | **`48,452,710`** | `0` |
| `hpm_active_event_fence` | `0` | **`0`** | **`0`** |
| `pending_interrupt` | `124` | `62` | `4,670` |
| `observation_or_debug` | `0` | `0` | `0` |
| `unresolved_or_wfi_or_other` | `1` | `0` | `1` |
| *Secondary:* `hpm_event_fence` co-occurring with `CY`/`IR` | `0` | `0` | `0` |

### 4.3 Separate Host-Side Execution & Secondary Counters

| Counter | `rva23u64_native` | `rva23s64_native` | `rva23s64_kvm` |
| --- | ---: | ---: | ---: |
| `fast_retired_instructions_v0` | `359,962,564` (`99.64%`) | `312,377,113` (`86.42%`) | `267,602,975` (`72.89%`) |
| `single_step_turns_v0` | `1,294,587` (`0.36%`) | **`49,069,842` (`13.58%`)** | `1,763,571` (`0.48%`) |
| `single_step_turns_v1` | `0` | `0` | **`97,785,232` (`26.63%`)** |
| `wfi_idle_jumps` (ticks) | `1` (`43,740`) | `1` (`46,571`) | `1` (`43,342`) |
| `pmp.superpage_4k_span_clips` | `0` | **`7,581,722`** | **`11,029,267`** |
| `pmp.mini_tlb_4k_inserts` | `0` | `8,960,402` | `11,825,510` |
| `tlb.mini_tlb_misses` (F / L / S) | `3.31M / 4.92M / 2.36M` | `3.11M / 4.17M / 1.76M` | `4.39M / 6.18M / 1.37M` |
| `tlb.software_tlb_hits` | `13,384,565` | **`100,834,258`** | **`237,464,486`** |
| `tlb.software_tlb_misses` | `316,357` | `242,918` | `260,084` |
| `tlb.software_tlb_admissions` | `166,757` | `173,208` | `196,009` |
| `tlb.software_tlb_invalidations` | `29,354` | `29,498` | `43,950` |
| `tlb.pt_tracking_overflows` (peak / 512) | `0` (`30`) | `0` (`30`) | **`0` (`52`)** |
| `timer_caps` (`mtimecmp` / `stimecmp` / `vstimecmp`) | `0 / 5,409 / 0` | `0 / 3,010 / 0` | `0 / 977 / 257` |
| `fp_retries` | `13` | `0` | `61` |
| `extension_calls` (bailouts) | `1,889,927` (`2`) | `0` (`0`) | `0` (`0`) |
| `block_cache_invalidations.full_invalidate` | `3,444` | `3,603` | `3,850` |
| `block_cache_invalidations.pmp_epoch_mismatch` | `0` | `48` | `48` |
| `fast_bailout_reasons.block_build_non_fast_opcode` | `1,109,734` | `515,792` | `1,613,371` |
| `fast_bailout_reasons.pt_page_store` | `4,003` | `3,741` | `5,517` |

## 5. Root-Cause Attribution

1. **`rva23u64_native` (`106.73M` turns/s, `3.385s`) → `rva23s64_native` (`10.69M` turns/s, `33.814s`, `10.0×` slower):**
   - **Dominant cause (`mcountinhibit.CY`/`IR` admission rejection):** `48,452,710` batch requests (`98.63%` of all requests) were rejected solely because `has_active_hpm_counter()` rejects `(mcountinhibit & 0b101) != 0`. Active `EVENT_FENCE` counting occurred **`0` times** (and `0` times co-occurring with `CY`/`IR` inhibit). This drove `single_step_turns_v0` up **`37.9×`** (`1.29M` → `49.07M`, adding `~30.4s`).
   - **Secondary cause (PMP 4 KiB mini-TLB clipping):** With `PMP(16)` active, `pmp.superpage_4k_span_clips` hit **`7,581,722`** (`8,960,402` PMP 4 KiB mini-TLB inserts), inflating `software_tlb_hits` by **`7.5×`** (`13.38M` → `100.83M`) despite fewer total turns on fast path.
   - **Confirmed non-causes:** `Sv57` already runs on the fast path; `pt_tracking_overflows` is **`0`** (peak `30 / 512`); `effective_data_virtualized_mprv_mpv` is **`0`**.
2. **`rva23s64_native` → `rva23s64_kvm` (`5.27M` host turns/s, `69.605s`):**
   - **Dominant cause (`V = 1` fast-batch exclusion):** **`97,785,232` of `97,785,232` `V = 1` turns (`100%`)** were rejected with `admission_reject_reasons.virtualized`. That single-step `V = 1` phase consumed **`66.483s` (`95.04%` of total wall time)** at **`1.47M` turns/s**, even though it represents only `26.63%` of total turns.
   - **`V = 0` host phase on KVM (`77.58M` turns/s, `3.472s`):** Unlike `rva23s64_native`, the KVM host workload triggered **`0` `hpm_mcountinhibit_cy_ir` rejections** (so `99.35%` of `V = 0` turns retired on the fast path). The residual gap versus `rva23u64_native` (`77.58M` vs. `106.73M`, `0.73×`) is consistent with PMP 4 KiB superpage clipping (**`11,029,267` clips**), higher single-step density (`1.76M` vs. `1.29M` turns; `1.61M` vs. `1.11M` non-fast opcode block-build stops), and `4,670` pending interrupt stops.
   - **Confirmed non-causes:** `pt_tracking_overflows` is **`0`** even under KVM (peak **`52 / 512`**, nearly `10×` headroom); `effective_data_virtualized_mprv_mpv` is **`0`**.
3. **Note on `extension_calls`:** `rva23u64_native` retired `1,889,927` in-batch `ExtCall` instructions while `rva23s64_native` and `rva23s64_kvm` recorded `0` (`rva23s64_native` also had `15,838` `zero_retire_after_retry` and `515,792` non-fast block-build stops; `rva23s64_kvm` had no `rvv_user_test` binary).

## 6. Pre-Registered Milestone 6 Targets (Fixed Before M6-B / M6-C)

1. **`rva23u64_native` non-regression noise tolerance:** **`≤ 3.0%`** throughput slowdown relative to same-host, same-session `rva23u64_native` baseline median (`completed_turns_per_s ≥ 0.97×`, `wall_s ≤ 1.031×`) over `≥ 5` interleaved trials.
   - *Basis:* Same-host observed dispersion across 5 interleaved trials was `0.33%` MAD / `1.06%` full range in the main benchmark and `0.49%` MAD / `2.33%` max full range in the overhead comparison. A `3.0%` band sits above the observed worst-case range while still flagging real hot-path regressions.
2. **M6-B `rva23s64_native` (`V = 0`) target (from [dev-plan.md](../dev-plan.md)):** Median `completed_turns_per_s ≥ 0.90×` same-host `rva23u64_native` (≈ **`≥ 96.1M` turns/s**, `≤ 3.76s` on this host — a **`≥ 9.0×` speedup** over `10.69M` turns/s).
   - *Feasibility:* Removing `mcountinhibit.CY`/`IR` rejection recovers `48.45M` single-step turns; widening PMP mini-TLB spans removes `7.58M` 4 KiB superpage clips.
3. **M6-C KVM guest-phase (`V = 1`) target ratio:** **`≥ 0.50×`** same-host `rva23u64_native` median throughput (≈ **`≥ 53.4M` turns/s** on this host, a **`≥ 36×` speedup** over the M6-A `V = 1` baseline of `1.47M` turns/s, cutting `V = 1` wall time from `66.48s` to **`≤ 1.83s`** and full KVM run time from `69.6s` to **`≤ 5.3s`**).
   - *Basis:* With `V = 1` guest runs averaging `~13,580` turns per VM entry (`7,201` transitions), trap density (`1 / 12,701` turns) matching the KVM `V = 0` host phase (`1 / 15,001` turns), `0` `mcountinhibit` rejections, `0` `effective_data_virtualized_mprv_mpv` rejections, `0` PT-tracking overflows (peak `52 / 512`), and only `257` `vstimecmp` caps, `0.50×` `rva23u64_native` leaves comfortable headroom below the unoptimized KVM `V = 0` rate (`77.58M` turns/s, `0.73×`) to absorb two-stage translation walks and VM-entry/exit overhead.
