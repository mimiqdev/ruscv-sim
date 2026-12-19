//! Opt-in fast-path diagnostic statistics for reproducible performance analysis.
//!
//! Disabled (`None`) by default so normal execution takes the uninstrumented
//! `DIAG = false` fast-batch specialization with zero hot-loop branches or
//! counter updates. When enabled via `--fast-path-stats <PATH>`, counters are
//! accumulated on the host side (independent of guest-inhibitable `minstret`)
//! and serialized as JSON at the end of the run.

use serde::Serialize;
use std::path::Path;
use std::time::Instant;

/// Mutually exclusive terminal classification for one batch request in the
/// native runner loop, evaluated once after any one-shot FP retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BatchOutcomeKind {
    AdmissionRejected(AdmissionRejectReason),
    ZeroRetireAfterRetry,
    BoundaryShortened,
    FullLimit,
}

/// Mutually exclusive primary reason a batch request was rejected at admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmissionRejectReason {
    /// Retained for M6-A diagnostic schema compatibility (always 0 since M6-C
    /// admits `V = 1` hypervisor guests on native RAM).
    #[allow(dead_code)]
    Virtualized,
    EffectiveDataVirtualizedMprvMpv,
    /// Retained for M6-A diagnostic schema compatibility (always 0 since M6-B
    /// admits `mcountinhibit.CY`/`IR`-inhibited batches).
    #[allow(dead_code)]
    HpmMcountinhibitCyIr,
    HpmActiveEventFence,
    PendingInterrupt,
    ObservationOrDebug,
    UnresolvedOrWfiOrOther,
}

/// Reason a fast batch stopped before hitting its admitted `limit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FastBailoutReason {
    FetchAlign,
    FetchTlbMiss,
    FetchPmpDeny,
    BlockBuildNonFastOpcode,
    BlockBuildOutOfRam,
    BlockBuildStraddle4k,
    BlockBuildAlignOrOther,
    LoadTlbMiss,
    LoadAlignOrRam,
    LoadPmpDeny,
    StoreTlbMiss,
    StoreAlignOrRam,
    StorePmpDeny,
    FpNotCapable,
    FpComputeBail,
    ExtScalarBail,
    ExtCallBail,
    ExtCallEndBatch,
    JumpTargetMisaligned,
    SmcAfterStore,
    PtPageStore,
    TohostStore,
    InternalGuard,
}

/// Opcode category when `FastBlockCache::build_block` fails at `count == 0`
/// because the first instruction is outside the fast-path subset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockBuildOpcodeCategory {
    SystemCsrOrPriv,
    Amo,
    FenceIOrCbo,
    FpUnsupported,
    ExtUnclaimedOrMem,
    DecodeOrIllegal,
    Other,
}

/// Reason a block-cache invalidation occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CacheInvalidationReason {
    Full,
    PageScoped,
    CsrRequested,
    SmcAfterBatch,
    WriteGenMismatch,
    PmpEpochMismatch,
    ConfigChanged,
}

/// Mutually exclusive terminal outcomes across all batch requests.
///
/// Invariant:
/// `admission_rejected + zero_retire_after_retry + boundary_shortened + full_limit == total_batch_requests`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BatchOutcomeCounts {
    pub admission_rejected: u64,
    pub zero_retire_after_retry: u64,
    pub boundary_shortened: u64,
    pub full_limit: u64,
}

impl BatchOutcomeCounts {
    pub fn total(&self) -> u64 {
        self.admission_rejected
            + self.zero_retire_after_retry
            + self.boundary_shortened
            + self.full_limit
    }
}

/// Mutually exclusive primary reason breakdown for `admission_rejected`.
///
/// Invariant: sum of all fields equals `batch_outcomes.admission_rejected`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AdmissionRejectReasonCounts {
    pub virtualized: u64,
    pub effective_data_virtualized_mprv_mpv: u64,
    pub hpm_mcountinhibit_cy_ir: u64,
    pub hpm_active_event_fence: u64,
    pub pending_interrupt: u64,
    pub observation_or_debug: u64,
    pub unresolved_or_wfi_or_other: u64,
}

impl AdmissionRejectReasonCounts {
    pub fn total(&self) -> u64 {
        self.virtualized
            + self.effective_data_virtualized_mprv_mpv
            + self.hpm_mcountinhibit_cy_ir
            + self.hpm_active_event_fence
            + self.pending_interrupt
            + self.observation_or_debug
            + self.unresolved_or_wfi_or_other
    }
}

/// Host-side execution and virtualization-phase counters (independent of guest `minstret`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ExecutionCounts {
    pub fast_retired_instructions_v0: u64,
    pub fast_retired_instructions_v1: u64,
    pub single_step_turns_v0: u64,
    pub single_step_turns_v1: u64,
    pub single_step_retired_instructions_v0: u64,
    pub single_step_retired_instructions_v1: u64,
    pub single_step_traps_v0: u64,
    pub single_step_traps_v1: u64,
    pub wfi_wait_turns: u64,
    pub wfi_idle_jumps: u64,
    pub wfi_idle_jump_ticks: u64,
    pub total_completed_turns: u64,
    pub v0_turns: u64,
    pub v1_turns: u64,
    pub total_wall_ns: u64,
    pub v0_wall_ns: u64,
    pub v1_wall_ns: u64,
    pub v1_transitions_in: u64,
    pub v1_transitions_out: u64,
}

impl ExecutionCounts {
    pub fn total_retired_instructions(&self) -> u64 {
        self.fast_retired_instructions_v0
            + self.fast_retired_instructions_v1
            + self.single_step_retired_instructions_v0
            + self.single_step_retired_instructions_v1
    }
}

/// PMP mini-TLB span clipping and bare-mode check counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PmpDiagnosticCounts {
    /// Times PMP clipped a translated superpage leaf (`page_shift > 12`) to a 4 KiB mini-TLB span.
    pub superpage_4k_span_clips: u64,
    /// Total PMP-restricted 4 KiB mini-TLB insertions (including 4 KiB leaves).
    pub mini_tlb_4k_inserts: u64,
    pub bare_fetch_checks: u64,
    pub bare_data_checks: u64,
    pub bare_denies: u64,
}

/// Mini-TLB, software-TLB, and page-table tracking counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TlbDiagnosticCounts {
    pub mini_tlb_misses_fetch: u64,
    pub mini_tlb_misses_load: u64,
    pub mini_tlb_misses_store: u64,
    pub software_tlb_hits: u64,
    pub software_tlb_misses: u64,
    pub software_tlb_admissions: u64,
    pub software_tlb_invalidations: u64,
    /// Number of times `pt_pages_overflow` transitioned `false -> true` (512-page cap).
    pub pt_tracking_overflows: u64,
    pub pt_pages_overflow_active: bool,
    pub pt_pages_tracked_peak: u64,
}

/// Fast-batch timer compare cap counts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TimerCapCounts {
    pub mtimecmp: u64,
    pub stimecmp: u64,
    pub vstimecmp: u64,
    pub u64_max: u64,
    /// Batches whose admitted `limit` was strictly tightened below `requested` by a timer cap.
    pub batches_clamped_below_requested: u64,
    /// Batches that retired all `limit` instructions when `limit < requested` due to a timer cap.
    pub batches_completed_at_timer_limit: u64,
}

/// Block-cache invalidation breakdown.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BlockCacheInvalidationCounts {
    pub full_invalidate: u64,
    pub page_scoped: u64,
    pub csr_requested: u64,
    pub smc_after_batch: u64,
    pub write_gen_mismatch: u64,
    pub pmp_epoch_mismatch: u64,
    pub config_changed: u64,
}

/// Fast-batch internal stop/bailout reasons.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FastBailoutCounts {
    pub fetch_align: u64,
    pub fetch_tlb_miss: u64,
    pub fetch_pmp_deny: u64,
    pub block_build_non_fast_opcode: u64,
    pub block_build_out_of_ram: u64,
    pub block_build_straddle_4k: u64,
    pub block_build_align_or_other: u64,
    pub load_tlb_miss: u64,
    pub load_align_or_ram: u64,
    pub load_pmp_deny: u64,
    pub store_tlb_miss: u64,
    pub store_align_or_ram: u64,
    pub store_pmp_deny: u64,
    pub fp_not_capable: u64,
    pub fp_compute_bail: u64,
    pub ext_scalar_bail: u64,
    pub ext_call_bail: u64,
    pub ext_call_end_batch: u64,
    pub jump_target_misaligned: u64,
    pub smc_after_store: u64,
    pub pt_page_store: u64,
    pub tohost_store: u64,
    pub internal_guard: u64,
}

/// First-instruction opcode categories that prevent building a fast block.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BlockBuildOpcodeCategoryCounts {
    pub system_csr_or_priv: u64,
    pub amo: u64,
    pub fence_i_or_cbo: u64,
    pub fp_unsupported: u64,
    pub ext_unclaimed_or_mem: u64,
    pub decode_or_illegal: u64,
    pub other: u64,
}

/// Complete opt-in diagnostic snapshot for one simulator run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FastPathStats {
    pub schema_version: u32,
    pub total_batch_requests: u64,
    pub batch_outcomes: BatchOutcomeCounts,
    pub admission_reject_reasons: AdmissionRejectReasonCounts,
    pub execution: ExecutionCounts,
    pub pmp: PmpDiagnosticCounts,
    pub tlb: TlbDiagnosticCounts,
    pub timer_caps: TimerCapCounts,
    pub fp_retries: u64,
    pub extension_calls: u64,
    pub extension_call_bailouts: u64,
    pub pending_interrupt_stops: u64,
    /// Secondary non-exclusive count of rejected batches where `mcountinhibit.CY/IR`
    /// was already the primary reason AND an active `EVENT_FENCE` counter was also present.
    pub secondary_hpm_event_fence_co_occurring: u64,
    /// Secondary non-exclusive count of `V = 1` rejected batches where
    /// `Sscofpmf` was enabled and `mcountinhibit.CY/IR` was also set.
    pub v1_coincident_hpm_cy_ir: u64,
    /// Secondary non-exclusive count of `V = 1` rejected batches where
    /// an active `EVENT_FENCE` HPM counter was also enabled in current mode.
    pub v1_coincident_hpm_event_fence: u64,
    /// Secondary non-exclusive count of `V = 1` rejected batches where
    /// a takeable pending interrupt was also present.
    pub v1_coincident_pending_interrupt: u64,
    pub block_cache_invalidations: BlockCacheInvalidationCounts,
    pub fast_bailout_reasons: FastBailoutCounts,
    pub block_build_opcode_categories: BlockBuildOpcodeCategoryCounts,
    pub fast_blocks_built: u64,
    pub fast_ops_built: u64,
    /// Final `ExecutionResult.cycles` recorded at report emission (must equal `total_completed_turns`).
    pub execution_result_cycles: u64,
    /// Derived total host-side retired instructions (`fast + single_step`).
    pub total_retired_instructions: u64,

    #[serde(skip)]
    run_start: Option<Instant>,
    #[serde(skip)]
    v1_span_start: Option<Instant>,
    #[serde(skip)]
    in_v1: bool,
    #[serde(skip)]
    pending_admission_reject: Option<AdmissionRejectReason>,
    #[serde(skip)]
    pending_timer_clamped: bool,
    #[serde(skip)]
    pub(crate) tlb_offset: TlbDiagnosticCounts,
}

impl FastPathStats {
    pub const SCHEMA_VERSION: u32 = 1;

    pub fn new() -> Self {
        Self {
            schema_version: Self::SCHEMA_VERSION,
            ..Self::default()
        }
    }

    pub fn start_run(&mut self) {
        self.run_start = Some(Instant::now());
        self.v1_span_start = None;
        self.in_v1 = false;
    }

    /// Updates coarse `V = 0` / `V = 1` wall-time attribution on virtualization transitions.
    pub fn observe_virtualization(&mut self, virtualized: bool) {
        if virtualized == self.in_v1 {
            return;
        }
        let now = Instant::now();
        if virtualized {
            self.execution.v1_transitions_in += 1;
            self.v1_span_start = Some(now);
        } else {
            self.execution.v1_transitions_out += 1;
            if let Some(start) = self.v1_span_start.take() {
                self.execution.v1_wall_ns = self
                    .execution
                    .v1_wall_ns
                    .saturating_add(now.duration_since(start).as_nanos() as u64);
            }
        }
        self.in_v1 = virtualized;
    }

    pub fn finish_run(&mut self, execution_result_cycles: u64) {
        let now = Instant::now();
        if let Some(start) = self.v1_span_start.take() {
            self.execution.v1_wall_ns = self
                .execution
                .v1_wall_ns
                .saturating_add(now.duration_since(start).as_nanos() as u64);
        }
        self.in_v1 = false;
        if let Some(start) = self.run_start.take() {
            let total = now.duration_since(start).as_nanos() as u64;
            self.execution.total_wall_ns = total.max(self.execution.v1_wall_ns);
            self.execution.v0_wall_ns = self
                .execution
                .total_wall_ns
                .saturating_sub(self.execution.v1_wall_ns);
        }
        self.execution_result_cycles = execution_result_cycles;
        self.total_retired_instructions = self.execution.total_retired_instructions();
    }

    pub(crate) fn clear_pending_batch(&mut self) {
        self.pending_admission_reject = None;
        self.pending_timer_clamped = false;
    }

    /// Rebase TLB snapshots, close any active `V = 1` wall-time span, and
    /// clear pending per-batch flags before replacing the core on reset.
    pub(crate) fn prepare_for_reset(&mut self) {
        self.tlb_offset = self.tlb.clone();
        self.tlb.pt_pages_overflow_active = false;
        self.tlb_offset.pt_pages_overflow_active = false;
        self.observe_virtualization(false);
        self.clear_pending_batch();
    }

    #[cfg(test)]
    pub(crate) fn is_in_v1_for_test(&self) -> bool {
        self.in_v1
    }

    #[cfg(test)]
    pub(crate) fn has_open_v1_span_for_test(&self) -> bool {
        self.v1_span_start.is_some()
    }

    pub(crate) fn record_admission_reject(&mut self, reason: AdmissionRejectReason) {
        self.pending_admission_reject = Some(reason);
        if reason == AdmissionRejectReason::PendingInterrupt {
            self.pending_interrupt_stops += 1;
        }
    }

    pub(crate) fn take_pending_admission_reject(&mut self) -> Option<AdmissionRejectReason> {
        self.pending_admission_reject.take()
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn record_timer_caps(
        &mut self,
        mtimecmp: bool,
        stimecmp: bool,
        vstimecmp: bool,
        u64_max: bool,
        clamped: bool,
    ) {
        if mtimecmp {
            self.timer_caps.mtimecmp += 1;
        }
        if stimecmp {
            self.timer_caps.stimecmp += 1;
        }
        if vstimecmp {
            self.timer_caps.vstimecmp += 1;
        }
        if u64_max {
            self.timer_caps.u64_max += 1;
        }
        if clamped {
            self.mark_timer_clamped();
        }
    }

    pub(crate) fn mark_timer_clamped(&mut self) {
        self.pending_timer_clamped = true;
        self.timer_caps.batches_clamped_below_requested += 1;
    }

    pub(crate) fn record_batch_outcome(&mut self, outcome: BatchOutcomeKind) {
        self.total_batch_requests += 1;
        match outcome {
            BatchOutcomeKind::AdmissionRejected(reason) => {
                self.batch_outcomes.admission_rejected += 1;
                match reason {
                    AdmissionRejectReason::Virtualized => {
                        self.admission_reject_reasons.virtualized += 1;
                    }
                    AdmissionRejectReason::EffectiveDataVirtualizedMprvMpv => {
                        self.admission_reject_reasons
                            .effective_data_virtualized_mprv_mpv += 1;
                    }
                    AdmissionRejectReason::HpmMcountinhibitCyIr => {
                        self.admission_reject_reasons.hpm_mcountinhibit_cy_ir += 1;
                    }
                    AdmissionRejectReason::HpmActiveEventFence => {
                        self.admission_reject_reasons.hpm_active_event_fence += 1;
                    }
                    AdmissionRejectReason::PendingInterrupt => {
                        self.admission_reject_reasons.pending_interrupt += 1;
                    }
                    AdmissionRejectReason::ObservationOrDebug => {
                        self.admission_reject_reasons.observation_or_debug += 1;
                    }
                    AdmissionRejectReason::UnresolvedOrWfiOrOther => {
                        self.admission_reject_reasons.unresolved_or_wfi_or_other += 1;
                    }
                }
            }
            BatchOutcomeKind::ZeroRetireAfterRetry => {
                self.batch_outcomes.zero_retire_after_retry += 1;
            }
            BatchOutcomeKind::BoundaryShortened => {
                self.batch_outcomes.boundary_shortened += 1;
            }
            BatchOutcomeKind::FullLimit => {
                self.batch_outcomes.full_limit += 1;
            }
        }
        self.pending_admission_reject = None;
        self.pending_timer_clamped = false;
    }

    pub(crate) fn record_fast_retired(&mut self, executed: u64, virtualized: bool, limit: u64) {
        if executed == 0 {
            return;
        }
        if virtualized {
            self.execution.fast_retired_instructions_v1 += executed;
            self.execution.v1_turns += executed;
        } else {
            self.execution.fast_retired_instructions_v0 += executed;
            self.execution.v0_turns += executed;
        }
        self.execution.total_completed_turns += executed;
        if self.pending_timer_clamped && executed == limit {
            self.timer_caps.batches_completed_at_timer_limit += 1;
        }
    }

    pub(crate) fn record_single_step_turn(
        &mut self,
        virtualized: bool,
        retired: bool,
        trapped: bool,
        completed: bool,
    ) {
        if !completed {
            return;
        }
        self.execution.total_completed_turns += 1;
        if virtualized {
            self.execution.single_step_turns_v1 += 1;
            self.execution.v1_turns += 1;
            if retired {
                self.execution.single_step_retired_instructions_v1 += 1;
            }
            if trapped {
                self.execution.single_step_traps_v1 += 1;
            }
        } else {
            self.execution.single_step_turns_v0 += 1;
            self.execution.v0_turns += 1;
            if retired {
                self.execution.single_step_retired_instructions_v0 += 1;
            }
            if trapped {
                self.execution.single_step_traps_v0 += 1;
            }
        }
    }

    pub(crate) fn record_wfi_wait(&mut self) {
        self.execution.wfi_wait_turns += 1;
    }

    pub(crate) fn record_wfi_idle_jump(&mut self, ticks: u64) {
        self.execution.wfi_idle_jumps += 1;
        self.execution.wfi_idle_jump_ticks =
            self.execution.wfi_idle_jump_ticks.saturating_add(ticks);
    }

    pub(crate) fn record_bailout(&mut self, reason: FastBailoutReason) {
        match reason {
            FastBailoutReason::FetchAlign => self.fast_bailout_reasons.fetch_align += 1,
            FastBailoutReason::FetchTlbMiss => self.fast_bailout_reasons.fetch_tlb_miss += 1,
            FastBailoutReason::FetchPmpDeny => self.fast_bailout_reasons.fetch_pmp_deny += 1,
            FastBailoutReason::BlockBuildNonFastOpcode => {
                self.fast_bailout_reasons.block_build_non_fast_opcode += 1;
            }
            FastBailoutReason::BlockBuildOutOfRam => {
                self.fast_bailout_reasons.block_build_out_of_ram += 1;
            }
            FastBailoutReason::BlockBuildStraddle4k => {
                self.fast_bailout_reasons.block_build_straddle_4k += 1;
            }
            FastBailoutReason::BlockBuildAlignOrOther => {
                self.fast_bailout_reasons.block_build_align_or_other += 1;
            }
            FastBailoutReason::LoadTlbMiss => self.fast_bailout_reasons.load_tlb_miss += 1,
            FastBailoutReason::LoadAlignOrRam => self.fast_bailout_reasons.load_align_or_ram += 1,
            FastBailoutReason::LoadPmpDeny => self.fast_bailout_reasons.load_pmp_deny += 1,
            FastBailoutReason::StoreTlbMiss => self.fast_bailout_reasons.store_tlb_miss += 1,
            FastBailoutReason::StoreAlignOrRam => self.fast_bailout_reasons.store_align_or_ram += 1,
            FastBailoutReason::StorePmpDeny => self.fast_bailout_reasons.store_pmp_deny += 1,
            FastBailoutReason::FpNotCapable => self.fast_bailout_reasons.fp_not_capable += 1,
            FastBailoutReason::FpComputeBail => self.fast_bailout_reasons.fp_compute_bail += 1,
            FastBailoutReason::ExtScalarBail => self.fast_bailout_reasons.ext_scalar_bail += 1,
            FastBailoutReason::ExtCallBail => self.fast_bailout_reasons.ext_call_bail += 1,
            FastBailoutReason::ExtCallEndBatch => self.fast_bailout_reasons.ext_call_end_batch += 1,
            FastBailoutReason::JumpTargetMisaligned => {
                self.fast_bailout_reasons.jump_target_misaligned += 1;
            }
            FastBailoutReason::SmcAfterStore => self.fast_bailout_reasons.smc_after_store += 1,
            FastBailoutReason::PtPageStore => self.fast_bailout_reasons.pt_page_store += 1,
            FastBailoutReason::TohostStore => self.fast_bailout_reasons.tohost_store += 1,
            FastBailoutReason::InternalGuard => self.fast_bailout_reasons.internal_guard += 1,
        }
    }

    pub(crate) fn record_block_build_opcode_category(&mut self, cat: BlockBuildOpcodeCategory) {
        match cat {
            BlockBuildOpcodeCategory::SystemCsrOrPriv => {
                self.block_build_opcode_categories.system_csr_or_priv += 1;
            }
            BlockBuildOpcodeCategory::Amo => self.block_build_opcode_categories.amo += 1,
            BlockBuildOpcodeCategory::FenceIOrCbo => {
                self.block_build_opcode_categories.fence_i_or_cbo += 1;
            }
            BlockBuildOpcodeCategory::FpUnsupported => {
                self.block_build_opcode_categories.fp_unsupported += 1;
            }
            BlockBuildOpcodeCategory::ExtUnclaimedOrMem => {
                self.block_build_opcode_categories.ext_unclaimed_or_mem += 1;
            }
            BlockBuildOpcodeCategory::DecodeOrIllegal => {
                self.block_build_opcode_categories.decode_or_illegal += 1;
            }
            BlockBuildOpcodeCategory::Other => self.block_build_opcode_categories.other += 1,
        }
    }

    pub(crate) fn record_cache_invalidation(&mut self, reason: CacheInvalidationReason) {
        match reason {
            CacheInvalidationReason::Full => self.block_cache_invalidations.full_invalidate += 1,
            CacheInvalidationReason::PageScoped => self.block_cache_invalidations.page_scoped += 1,
            CacheInvalidationReason::CsrRequested => {
                self.block_cache_invalidations.csr_requested += 1;
            }
            CacheInvalidationReason::SmcAfterBatch => {
                self.block_cache_invalidations.smc_after_batch += 1;
            }
            CacheInvalidationReason::WriteGenMismatch => {
                self.block_cache_invalidations.write_gen_mismatch += 1;
            }
            CacheInvalidationReason::PmpEpochMismatch => {
                self.block_cache_invalidations.pmp_epoch_mismatch += 1;
            }
            CacheInvalidationReason::ConfigChanged => {
                self.block_cache_invalidations.config_changed += 1;
            }
        }
    }

    /// Validates all accounting conservation invariants on this snapshot.
    pub fn validate_invariants(&self) -> Result<(), String> {
        let outcome_sum = self.batch_outcomes.total();
        if outcome_sum != self.total_batch_requests {
            return Err(format!(
                "batch_outcomes sum ({outcome_sum}) != total_batch_requests ({})",
                self.total_batch_requests
            ));
        }
        let reject_sum = self.admission_reject_reasons.total();
        if reject_sum != self.batch_outcomes.admission_rejected {
            return Err(format!(
                "admission_reject_reasons sum ({reject_sum}) != admission_rejected ({})",
                self.batch_outcomes.admission_rejected
            ));
        }
        let v_sum = self.execution.v0_turns + self.execution.v1_turns;
        if v_sum != self.execution.total_completed_turns {
            return Err(format!(
                "v0_turns + v1_turns ({v_sum}) != total_completed_turns ({})",
                self.execution.total_completed_turns
            ));
        }
        let turns_from_parts = self.execution.fast_retired_instructions_v0
            + self.execution.fast_retired_instructions_v1
            + self.execution.single_step_turns_v0
            + self.execution.single_step_turns_v1;
        if turns_from_parts != self.execution.total_completed_turns {
            return Err(format!(
                "fast_retired + single_step_turns ({turns_from_parts}) != total_completed_turns ({})",
                self.execution.total_completed_turns
            ));
        }
        if self.execution.single_step_retired_instructions_v0 > self.execution.single_step_turns_v0
            || self.execution.single_step_retired_instructions_v1
                > self.execution.single_step_turns_v1
        {
            return Err("single_step_retired_instructions exceeds single_step_turns".to_string());
        }
        Ok(())
    }

    /// Writes this diagnostic snapshot as formatted JSON to `path`.
    pub fn write_json(&self, path: &Path) -> Result<(), String> {
        self.validate_invariants()?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "Failed to create fast-path stats parent dir '{}': {e}",
                    parent.display()
                )
            })?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("Failed to serialize fast-path stats: {e}"))?;
        std::fs::write(path, json).map_err(|e| {
            format!(
                "Failed to write fast-path stats file '{}': {e}",
                path.display()
            )
        })
    }
}

#[cfg(test)]
#[path = "fast_stats_tests.rs"]
mod tests;
