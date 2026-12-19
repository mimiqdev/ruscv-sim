# Milestone 6-A: Reproducible Performance Baseline & Fast-Path Diagnostics

**Status:** Current

**Authority:** Milestone 6-A baseline report and pre-registered exit targets under [docs/dev-plan.md](../dev-plan.md) (baseline `18c10c3e9d651605722e4586aa6c537d281fd051`). Machine-readable raw measurements live in [m6-baseline-results.json](m6-baseline-results.json) (`schema_version: 2`); harness script is [bench_m6_baseline.py](../../scripts/bench_m6_baseline.py). Zero behavioral, ISA, or cycle-count changes relative to `18c10c3e9d651605722e4586aa6c537d281fd051`.

> **Provenance:** Timed measurements in [m6-baseline-results.json](m6-baseline-results.json) were captured at `62cd34b`; this subsequent Round 2 commit only adjusts diagnostic reset-sync (`pt_pages_overflow_active`), harness boundary validation, and report prose with zero changes to uninstrumented execution or measured workload counters.

## 1. Host, Build, and Pinned Inputs

| Property | Value |
| --- | --- |
| Host | `WorkOmarchy` (`Linux-7.3.8-1-omarchy-x86_64-with-glibc2.44`) |
| CPU | `Intel(R) Core(TM) i9-14900K` |
| Rust toolchain | `rustc 1.100.1 (20ddd0171 2026-11-25)` |
| Baseline commit (`baseline_head_sha`) | `18c10c3e9d651605722e4586aa6c537d281fd051` |
| Candidate commit (`candidate_head_sha`) | `62cd34bf2bd12389767e71220de69448729e1f06` (`dirty_tree: false`) |
| Timestamp (UTC) | `2026-12-19T05:35:40Z` |
| OpenSBI v1.9 SHA-256 | `7deb9e0ca589aa365b8588cae310f615dea68ba18b63917dd059b39577a59e9b` |
| BusyBox `1.37.0-r15` SHA-256 | `c64680d39584a16cb579dc79fdfd9b729ec9b0d8c9620054335420dcdee97224` |
| Linux `6.12.120-r0` APK SHA-256 | `c18bd127aaa17067569026708175e37b8a03b5cfc8a94c034b6aa82ed2f32dce` |
| KVM Linux `6.12.120` `Image` SHA-256 | `bf025e6d8267230a26d8c16685afa5abfc68b981dc5532c5ae8469835ff051f9` (source SHA-256 `00cef364529fbbb19aa0b69b28292af615d60d395caff411c76c753e3292ac24`) |
| `kvmtool` (`lkvm`) binary SHA-256 | `91645c5561ad3ea585ecbbf84d1ef2b5d6b870003b15eec3f0967ab40837b706` (commit `9d878d91b34fd091339ef2b3f5166ead6dd93593`, config SHA-256 `1fbdbd5bf829cfe75c0fe01c0b0850a43f3c5818522320d4e4e0dc28110bd6b9`) |
| DTS `ruscv-virt-rva23u64.dts` SHA-256 | `b30f23c7b2ebdf5ee3488d262cfb7f9b263ac55479f41d15ccfd758514370cf3` |
| DTS `ruscv-virt-rva23s64.dts` SHA-256 | `18c0d5f5d30c53f9e548245779a03be074b8b9178f7bd2900fad502026c446b7` |

### Deterministic Workload Preparation & Cycle Tolerance

`scripts/bench_m6_baseline.py` builds every initramfs using a pure-Python deterministic `newc` CPIO + gzip writer (`mtime=0`, `uid=0`, `gid=0`, normalized permissions, UTF-8 sorted depth-first paths, sequential `ino` starting at `1`, `gzip.GzipFile(filename="", mtime=0, compresslevel=9)`). Every run builds two independent fresh preparations and asserts byte-identical SHA-256 digests across all 12 generated artifacts (recorded in `pins.generated_artifacts` and `determinism` inside [m6-baseline-results.json](m6-baseline-results.json)).

| Generated artifact | SHA-256 (prep 1 == prep 2) |
| --- | --- |
| `initramfs_rva23u64.cpio.gz` | `9a013f5e856febfb253146504882d4851b8bfb64efac4860a1a11d987b434c41` |
| `rva23u64.dtb` | `efb49c01e64c0f3e6ec008693e3bfad428e6b004da689fba393570a7d3004d4a` |
| `initramfs_rva23s64.cpio.gz` | `64c09593527bd4889e113db9d32359eadfc0452456ad71f156959381a2aee304` |
| `rva23s64.dtb` | `8bf4da54d592933db6bfb7e97375b752825f5eaeb600047ffcae5850c0edece9` |
| `initramfs_rva23s64_tlm.cpio.gz` | `365c6472390d89226741b12462f2bb91505321b53542398a6f0ca55a425fb54f` |
| `rva23s64_tlm.dtb` | `43d4948fcde7d24de8586ca6d5e82c06d72840233003219a43631db7c9e92b9f` |
| `guest_initramfs.cpio.gz` | `44793aa0e5bbdffe7a66f7eb0b4ce9665b240cec1e9ca638b034297ea83a006c` |
| `host_initramfs.cpio.gz` | `4c99ffde47e66450102725151306ad93ee5452bdcbbc83697be3405041f0d492` |
| `kvm_host.dtb` | `52755a275209aa97008b118a36795e9c9721afa7f25f0e934c52121dc92b8819` |

Declared and enforced gates: `cycle_tolerance_native_abs = 0`, `cycle_tolerance_kvm_abs = 0`, `overhead_gate_max_pct = 1.0`. Cross-preparation verification (`--cross-prep-cycle-check`) confirmed exact **`delta = 0`** completed turns on all three native workloads:
- `rva23u64_native`: prep 1 `360,255,946` == prep 2 `360,255,946` (`delta = 0`)
- `rva23s64_native`: prep 1 `361,446,017` == prep 2 `361,446,017` (`delta = 0`)
- `rva23s64_kvm`: prep 1 `364,652,855` == prep 2 `364,652,855` (`delta = 0`)

Diagnostic instrumentation is opt-in via `--fast-path-stats <FILE>`. When omitted (all timed runs below), the default release hot loop runs uninstrumented (`DIAG = false` specialization, with `build_block_inner`, `build_fast_block`, and `slow_translate_*` also specialized over `const DIAG: bool` and `record_timer_caps` cold-outlined).

Reproduce with:

```bash
python3 -E scripts/bench_m6_baseline.py \
  --candidate-bin target/release/ruscv-sim \
  --baseline-bin /path/to/18c10c3/target/release/ruscv-sim \
  --baseline-rev 18c10c3e9d651605722e4586aa6c537d281fd051 \
  --trials 5 \
  --overhead-trials 5 \
  --cross-prep-cycle-check \
  --output-json docs/verification/m6-baseline-results.json
```

## 2. Default-Build Overhead vs. Uninstrumented `18c10c3`

Five interleaved pairs (`baseline` vs. `candidate`, alternating order) with `--fast-path-stats` disabled. All individual trial records (`cycles`, `wall_s`, `turns_per_s`) for both sides are retained in `default_build_overhead.workloads[*].{baseline_trials,candidate_trials}` of [m6-baseline-results.json](m6-baseline-results.json).

| Workload | Baseline median wall (s) | Candidate median wall (s) | Wall overhead | Baseline median turns/s | Candidate median turns/s | Turns/s delta | Cycle delta | Gate (`≤ 1%`) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `rva23u64_native` | `3.467` (MAD `0.65%`, range `2.17%`) | `3.478` (MAD `0.98%`, range `3.65%`) | **`+0.33%`** | `103.92M` | `103.58M` | **`-0.33%`** | `0` | **PASS** |
| `rva23s64_native` | `34.855` (MAD `0.41%`, range `2.01%`) | `34.607` (MAD `0.65%`, range `1.75%`) | **`-0.71%`** | `10.37M` | `10.44M` | **`+0.72%`** | `0` | **PASS** |

Both workloads satisfy the **≤ 1.0%** default release overhead gate and preserve exact cycle-for-cycle equivalence (`delta = 0`) relative to `18c10c3`.

## 3. Interleaved Timing Baseline (Uninstrumented Release)

Five interleaved trials per native workload (alternating run order); one observation-only trial for `rva23s64_tlm_dmi` (which uses the initramfs without `rvv_user_test`, matching `scripts/verify_linux_boot.sh` test 8).

| Workload | n | Cycles (median / min–max) | Wall time (s, median / min–max) | Wall MAD / range | Turns/s (median / min–max) | Derived host-retired/s *(median / min–max, MAD)* |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `rva23u64_native` | 5 | `360,255,946` (`0` var.) | `3.416` (`3.405–3.479`) | `0.32%` / `2.17%` | `105.47M` (`103.55M–105.80M`) | `105.46M` (`103.54M–105.80M`, MAD `0.32%`) |
| `rva23s64_native` | 5 | `361,446,017` (`0` var.) | `34.288` (`34.189–34.546`) | `0.29%` / `1.04%` | `10.54M` (`10.46M–10.57M`) | `10.54M` (`10.46M–10.57M`, MAD `0.29%`) |
| `rva23s64_kvm` (full) | 5 | `364,652,855` (`0` var.) | `70.080` (`69.874–70.751`) | `0.29%` / `1.25%` | `5.20M` (`5.15M–5.22M`) | `5.20M` (`5.15M–5.22M`, MAD `0.29%`) |
| `rva23s64_tlm_dmi` *(obs.)* | 1 | `353,999,994` | `495.312` | — | `0.71M` | — |

*Methodology note on host-retired/s:* `host_retired_per_s_derived` in [m6-baseline-results.json](m6-baseline-results.json) is derived by pairing each uninstrumented trial's `wall_s` with the host-side `total_retired_instructions` (`360,247,259` / `361,444,502` / `364,627,209`) from the separate `--fast-path-stats` diagnostic run after verifying `diag_cycles_delta_from_median_abs == 0` (exact cycle equivalence within `cycle_tolerance_abs = 0`).

Observed cycle-count variance across all 5 trials and across two independent fresh preparations is **`0` cycles (`0.00%`)** on every native workload.

### KVM `V = 0` / `V = 1` Phase Attribution (Diagnostic Run)

| Phase | Turns | % of turns | Host-retired insns | Fast retired | Single-step turns | Traps | Wall time (s) | % of wall | Turns/s | Retired/s |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `V = 0` host | `266,457,875` | `73.07%` | `266,439,933` | `264,691,604` | `1,766,271` | `17,942` | `3.458` | `4.82%` | `77.06M` | `77.06M` |
| `V = 1` guest | `98,194,980` | `26.93%` | `98,187,276` | `0` | `98,194,980` | `7,704` | `68.215` | `95.18%` | **`1.44M`** | **`1.44M`** |
| Total | `364,652,855` | `100.00%` | `364,627,209` | `264,691,604` | `99,961,251` | `25,646` | `71.673` | `100.00%` | `5.09M` | `5.09M` |

Virtualization transitions: `v1_transitions_in = 7,199`, `v1_transitions_out = 7,199` (mean `~13,640` guest turns per VM entry). Diagnostic total process wall time (`71.755s`) closely tracks the uninstrumented median (`70.080s`, `+2.39%`).

## 4. Fast-Path Diagnostic Breakdown (Separate `--fast-path-stats` Runs)

### 4.1 Mutually Exclusive Per-Batch-Request Outcomes

`admission_rejected + zero_retire_after_retry + boundary_shortened + full_limit == total_batch_requests` (verified by `validate_invariants` in Rust and Python):

| Counter | `rva23u64_native` | `rva23s64_native` | `rva23s64_kvm` |
| --- | ---: | ---: | ---: |
| `total_batch_requests` | `1,352,956` | `49,568,632` | `100,006,221` |
| `admission_rejected` | `123` (`0.01%`) | **`48,750,849` (`98.35%`)** | **`98,199,650` (`98.19%`)** |
| `zero_retire_after_retry` | `37,516` (`2.77%`) | `15,837` (`0.03%`) | `253,878` (`0.25%`) |
| `boundary_shortened` | `1,258,671` (`93.03%`) | `747,862` (`1.51%`) | `1,507,723` (`1.51%`) |
| `full_limit` | `56,646` (`4.19%`) | `54,084` (`0.11%`) | `44,970` (`0.04%`) |

### 4.2 Admission Rejection Primary Reasons (Mutually Exclusive)

Priority order matches `can_run_fast_batch()` exactly (`unresolved_physical_access`/`physical_permission_checker` → `virtualized` → `effective_data_virtualized` → `observation_demand`/`debug.*` → `wfi_wait` → `verbose`/`debug_word` → `base_addr`/translation → `mcountinhibit.CY/IR` → `EVENT_FENCE` → `pending_interrupt`).

| Primary reason | `rva23u64_native` | `rva23s64_native` | `rva23s64_kvm` |
| --- | ---: | ---: | ---: |
| `virtualized` (`V = 1`) | `0` | `0` | **`98,194,980`** |
| `effective_data_virtualized_mprv_mpv` | `0` | `0` | `0` |
| `hpm_mcountinhibit_cy_ir` | `0` | **`48,750,788`** | `0` |
| `hpm_active_event_fence` | `0` | **`0`** | **`0`** |
| `pending_interrupt` | `122` | `60` | `4,669` |
| `observation_or_debug` | `0` | `0` | `0` |
| `unresolved_or_wfi_or_other` | `1` | `1` | `1` |
| *Secondary (non-exclusive):* `hpm_event_fence` co-occurring with `CY`/`IR` | `0` | `0` | `0` |
| *Secondary (`V = 1` coincident):* `v1_coincident_hpm_cy_ir` | `0` | `0` | **`0`** |
| *Secondary (`V = 1` coincident):* `v1_coincident_hpm_event_fence` | `0` | `0` | **`0`** |
| *Secondary (`V = 1` coincident):* `v1_coincident_pending_interrupt` | `0` | `0` | **`61`** |

### 4.3 Separate Host-Side Execution & Secondary Counters

| Counter | `rva23u64_native` | `rva23s64_native` | `rva23s64_kvm` |
| --- | ---: | ---: | ---: |
| `fast_retired_instructions_v0` | `358,959,636` (`99.64%`) | `311,931,469` (`86.30%`) | `264,691,604` (`72.59%`) |
| `single_step_turns_v0` | `1,296,310` (`0.36%`) | **`49,514,548` (`13.70%`)** | `1,766,271` (`0.48%`) |
| `single_step_turns_v1` | `0` | `0` | **`98,194,980` (`26.93%`)** |
| `wfi_idle_jumps` (ticks) | `1` (`46,571`) | `1` (`46,571`) | `1` (`43,342`) |
| `pmp.superpage_4k_span_clips` | `0` | **`7,695,931`** | **`10,930,017`** |
| `pmp.mini_tlb_4k_inserts` | `0` | `9,067,611` | `11,725,302` |
| `tlb.mini_tlb_misses` (F / L / S) | `3.31M / 4.97M / 2.36M` | `3.25M / 4.14M / 1.75M` | `4.39M / 6.08M / 1.37M` |
| `tlb.software_tlb_hits` | `13,447,357` | **`102,274,951`** | **`238,088,450`** |
| `tlb.software_tlb_misses` | `341,155` | `249,618` | `264,429` |
| `tlb.software_tlb_admissions` | `179,514` | `181,076` | `198,217` |
| `tlb.software_tlb_invalidations` | `29,328` | `29,492` | `43,906` |
| `tlb.pt_tracking_overflows` (peak / 512) | `0` (`30`) | `0` (`30`) | **`0` (`52`)** |
| `timer_caps` (`mtimecmp` / `stimecmp` / `vstimecmp`, *`V = 0` admitted batches only*) | `0 / 5,356 / 0` | `0 / 2,887 / 0` | `0 / 896 / 346` |
| `fp_retries` | `12` | `0` | `62` |
| `extension_calls` (bailouts) | `2,461,905` (`2`) | `0` (`0`) | `0` (`0`) |
| `block_cache_invalidations.full_invalidate` | `3,444` | `3,603` | `3,850` |
| `block_cache_invalidations.pmp_epoch_mismatch` | `0` | `48` | `48` |
| `fast_bailout_reasons.block_build_non_fast_opcode` | `1,099,452` | `663,604` | `1,613,939` |
| `fast_bailout_reasons.pt_page_store` | `3,938` | `3,732` | `5,505` |

*Note on `tlb.software_tlb_hits`:* This counter aggregates **both** fast-path mini-TLB miss lookups (`tlb.mini_tlb_misses` F+L+S: `10,639,464` on `rva23u64_native`, `9,140,520` on `rva23s64_native`, and `11,840,192` on `rva23s64_kvm`, each issuing at most one software-TLB lookup) and single-step translation lookups (`src/core/translation.rs`). It therefore must not be attributed solely to fast-path PMP mini-TLB clipping.

## 5. Root-Cause Attribution

1. **`rva23u64_native` (`105.47M` turns/s, `3.416s`) → `rva23s64_native` (`10.54M` turns/s, `34.288s`, `10.0×` slower):**
   - **Dominant cause (`mcountinhibit.CY`/`IR` admission rejection):** `48,750,788` batch requests (`98.35%` of all requests) were rejected because `has_active_hpm_counter()` rejects `(mcountinhibit & 0b101) != 0`. Active `EVENT_FENCE` counting occurred **`0` times** (and `0` times co-occurring with `CY`/`IR` inhibit). This drove `single_step_turns_v0` up **`38.2×`** (`1.30M` → `49.51M`).
   - **Secondary observation (PMP 4 KiB mini-TLB clipping vs. `software_tlb_hits`):** With `PMP(16)` active, `pmp.superpage_4k_span_clips` hit **`7,695,931`** (`9,067,611` PMP 4 KiB mini-TLB inserts). However, combined fast-path mini-TLB misses actually **decreased** from `10,639,464` (`rva23u64_native`) to `9,140,520` (`rva23s64_native`), and each fast-path mini-TLB miss issues at most one software-TLB lookup (`slow_translate_*` in `src/core/fast.rs`). Thus at least **`93,134,431`** of `rva23s64_native`'s `102,274,951` aggregate `tlb.software_tlb_hits` (vs. `13,447,357` on `rva23u64_native`) came from single-step translation lookups (`lookup_software_tlb_synced_at` in `src/core/translation.rs`) across the `49,514,548` single-step turns driven by `mcountinhibit.CY`/`IR` rejections, not from PMP clipping.
   - **Confirmed non-causes:** `Sv57` already runs on the fast path; `pt_tracking_overflows` is **`0`** (peak `30 / 512`); `effective_data_virtualized_mprv_mpv` is **`0`**.
2. **`rva23s64_native` → `rva23s64_kvm` (`5.20M` host turns/s, `70.080s`):**
   - **Dominant cause (`V = 1` fast-batch exclusion):** **`98,194,980` of `98,194,980` `V = 1` turns (`100%`)** were rejected with `admission_reject_reasons.virtualized`. That single-step `V = 1` phase consumed **`68.215s` (`95.18%` of total wall time)** at **`1.44M` turns/s**, even though it represents only `26.93%` of total turns.
   - **Measured `V = 1` coincident conditions (independent of primary `Virtualized` rejection):** Out of `98,194,980` `V = 1` turns, `v1_coincident_hpm_cy_ir` is **`0`**, `v1_coincident_hpm_event_fence` is **`0`**, and `v1_coincident_pending_interrupt` is **`61`** (`0.000062%`). Thus HPM inhibition/event-fence never competes with `V = 1` KVM guest execution on this workload, while pending interrupts occur rarely and must continue to preempt batch admission.
   - **Distinct `V = 0` host-phase timer caps:** The `timer_caps.vstimecmp = 346` count is measured strictly on admitted **`V = 0` host** fast batches (when the host armed `vstimecmp` before entering `V = 1`); it does **not** measure `V = 1` guest batch timer caps, which are zero today because `V = 1` never enters the fast batch loop.
   - **`V = 0` host phase on KVM (`77.06M` turns/s, `3.458s`):** The KVM host workload triggered **`0` `hpm_mcountinhibit_cy_ir` rejections** (`99.34%` of `V = 0` turns retired on the fast path). The gap versus `rva23u64_native` (`77.06M` vs. `105.47M`, `0.73×`) aligns with PMP 4 KiB superpage clipping (**`10,930,017` clips** on the `V = 0` fast path), higher single-step density (`1.77M` vs. `1.30M` turns; `1.61M` vs. `1.10M` non-fast opcode block-build stops), and `4,669` pending interrupt stops. Aggregate KVM `tlb.software_tlb_hits` (`238,088,450`) is dominated by single-step translation lookups (at least `226,248,258` hits beyond the `11,840,192` combined fast-path mini-TLB misses across the combined `1,766,271` `V = 0` host and `98,194,980` `V = 1` guest single-step turns, with the `V = 1` guest phase dominating), not by the `10,930,017` `V = 0` PMP 4 KiB clips.
   - **Confirmed non-causes:** `pt_tracking_overflows` is **`0`** even under KVM (peak **`52 / 512`**, nearly `10×` headroom); `effective_data_virtualized_mprv_mpv` is **`0`**.
3. **Note on `extension_calls`:** `rva23u64_native` retired `2,461,905` in-batch `ExtCall` instructions while `rva23s64_native` and `rva23s64_kvm` recorded `0` (`rva23s64_native` also had `15,837` `zero_retire_after_retry` and `663,604` non-fast block-build stops; `rva23s64_kvm` had no `rvv_user_test` binary).

## 6. Pre-Registered Milestone 6 Targets (Fixed Before M6-B / M6-C)

1. **`rva23u64_native` non-regression noise tolerance:** **`≤ 3.0%`** throughput slowdown relative to same-host, same-session `rva23u64_native` baseline median (`completed_turns_per_s ≥ 0.97×`, `wall_s ≤ 1.031×`) over `≥ 5` interleaved trials.
   - *Basis:* Same-host observed dispersion across 5 interleaved trials was `0.32%` MAD / `2.17%` full range in the main benchmark (and `0.65%`–`0.98%` MAD in the overhead comparison).
2. **M6-B `rva23s64_native` (`V = 0`) target (from [dev-plan.md](../dev-plan.md)):** Median `completed_turns_per_s ≥ 0.90×` same-host `rva23u64_native` (≈ **`≥ 94.9M` turns/s**, `≤ 3.81s` on this host — a **`≥ 9.0×` speedup** over `10.54M` turns/s).
   - *Feasibility:* Removing `mcountinhibit.CY`/`IR` rejection recovers `48.75M` single-step turns; widening PMP mini-TLB spans removes `7.70M` 4 KiB superpage clips.
3. **M6-C KVM guest-phase (`V = 1`) target ratio:** **`≥ 0.50×`** same-host `rva23u64_native` median throughput (≈ **`≥ 52.7M` turns/s** on this host, a **`≥ 36.6×` speedup** over the M6-A `V = 1` baseline of `1.44M` turns/s, cutting `V = 1` wall time from `68.22s` to **`≤ 1.86s`**). Under the **conditional projection** that the `V = 0` host phase remains near `3.458s` while `V = 1` reaches `≤ 1.86s`, full KVM run time would drop from `70.08s` to **`≤ 5.32s`**; M6-C evaluates the registered `V = 1` throughput ratio target (`≥ 0.50× rva23u64_native`) alongside independently measured full-run wall time rather than treating `5.32s` as implied by the guest ratio alone.
   - *Basis:* With `V = 1` guest runs averaging `~13,640` turns per VM entry (`7,199` transitions), trap density (`1 / 12,746` turns) matching the KVM `V = 0` host phase (`1 / 14,851` turns), empirically measured `v1_coincident_hpm_cy_ir = 0`, `v1_coincident_hpm_event_fence = 0`, only `61` `v1_coincident_pending_interrupt` events, `0` `effective_data_virtualized_mprv_mpv` rejections, and `0` PT-tracking overflows (peak `52 / 512`), `0.50×` `rva23u64_native` leaves headroom below the unoptimized KVM `V = 0` rate (`77.06M` turns/s, `0.73×`) to absorb two-stage translation walks and VM-entry/exit overhead.
   - *Repeatable evaluation protocol:* Run `scripts/bench_m6_baseline.py` on the same host and session with `--trials 5 --cross-prep-cycle-check` against the candidate release binary (with `--fast-path-stats` disabled for timed trials), plus the separate `--fast-path-stats` diagnostic run on `rva23s64_kvm`. Confirm (a) `determinism.two_independent_preparations_identical == true` and `cross_preparation_cycles.*.delta_abs == 0`, (b) `diag_cycles_within_tolerance == true` (`delta_abs == 0`), (c) diagnostic-phase `v1_turns / v1_wall_s_diag >= 0.50 * rva23u64_native.completed_turns_per_s.median` (note: because `v1_wall_s_diag` includes `--fast-path-stats` overhead, passing this gate is conservative with respect to uninstrumented `V = 1` speed), and (d) default uninstrumented overhead vs. `18c10c3` stays `≤ 1.0%` on `rva23u64_native` and `rva23s64_native` with `cycle_equivalent == true`.
