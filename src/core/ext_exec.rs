//! Single-source architectural execution for pluggable ISA extensions (ADR-0005 §2.2, §2.4).
//!
//! Extension instructions run inside the Hart's staged transition boundary under ADR-0001 and
//! ADR-0002: GPR/FPR/CSR/extension state mutations are staged and discarded atomically on trap,
//! memory accesses traverse Sv39 translation and `PhysicalDataAccess` with Hart-latched runtime
//! transaction budget enforcement, implicit PTE A/D updates persist on late data faults,
//! stores are deferred or snapshot-rolled-back across the whole instruction, unknown completions
//! latch sticky quarantine regardless of handler return values, and Debug Mode program buffers
//! enforce `debug_forbidden`-equivalent exclusions with zero guest retirement records.

use super::observation::MemoryEffect;
use super::trap::{ExceptionCause, Trap};
use super::{
    translation, InstructionInProgress, PrivilegeMode, RiscvCore, SimulatorFailureKind,
    SingleStepRetirePlan, SingleStepTlbInvalidation, StepOutcome,
};
use crate::ext::oracle::{
    bounded_turn_transaction_limit_for_composition_with_paging_and_hypervisor,
    worst_case_fetch_transactions_for_paging_and_hypervisor,
};
use crate::ext::{
    CompositionRoute, ExecutionAtomicity, ExtensionExecError, ExtensionExecOutcome, ExtensionHost,
    ExtensionInstruction, ExtensionState, ExtensionStoreChunk, InstructionKind, MatchedExtension,
};
use crate::isa::IsaProfile;
use crate::memory::MemoryError;
use crate::physical::{PhysicalAccessError, PhysicalRequest, PhysicalWidth};

struct UndoRegStack<const N: usize> {
    inline: [(u8, u64); N],
    inline_len: u8,
    overflow: Vec<(u8, u64)>,
}

impl<const N: usize> UndoRegStack<N> {
    #[inline]
    const fn new() -> Self {
        Self {
            inline: [(0, 0); N],
            inline_len: 0,
            overflow: Vec::new(),
        }
    }

    #[inline]
    fn push(&mut self, reg: u8, value: u64) {
        let len = usize::from(self.inline_len);
        if len < N {
            self.inline[len] = (reg, value);
            self.inline_len += 1;
        } else {
            self.overflow.push((reg, value));
        }
    }

    #[inline]
    fn restore_gprs(&self, regs: &mut [u64; 32]) {
        for &(reg, val) in &self.inline[..usize::from(self.inline_len)] {
            regs[usize::from(reg)] = val;
        }
        for &(reg, val) in &self.overflow {
            regs[usize::from(reg)] = val;
        }
    }

    #[inline]
    fn restore_fprs(&self, fpr: &mut crate::fpu::FpuRegisterFile) {
        for &(reg, bits) in &self.inline[..usize::from(self.inline_len)] {
            fpr.write(usize::from(reg), crate::fpu::Fpr::from_bits(bits));
        }
        for &(reg, bits) in &self.overflow {
            fpr.write(usize::from(reg), crate::fpu::Fpr::from_bits(bits));
        }
    }
}

/// Inline stack tracker for committed physical RAM write spans inside one
/// extension store commit batch (zero heap allocation on the hot path).
struct CommittedWriteTracker<const N: usize> {
    pre_gen: Option<u64>,
    spans: [(u64, usize); N],
    len: usize,
    overflowed: bool,
}

impl<const N: usize> CommittedWriteTracker<N> {
    #[inline]
    fn begin(core: &mut RiscvCore) -> Self {
        Self {
            pre_gen: core.begin_hart_ext_store_tracking(),
            spans: [(0, 0); N],
            len: 0,
            overflowed: false,
        }
    }

    #[inline]
    fn push(&mut self, paddr: u64, width: PhysicalWidth) {
        if self.len < N {
            self.spans[self.len] = (paddr, width.bytes());
            self.len += 1;
        } else {
            self.overflowed = true;
        }
    }

    #[inline]
    fn finish(self, host: &mut HartExtensionHost<'_>) {
        host.record_committed_ram_writes(self.pre_gen, &self.spans[..self.len], self.overflowed);
    }
}

/// Memory access policy for [`HartExtensionHost`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostMemory {
    /// Full single-step memory access via Sv39 translation and `data_access` / `data_mem`.
    Port,
    /// In-batch register-only mode: any memory or cache-block access latches a bail-out
    /// immediately without touching `data_access` or `data_mem` (ADR-0005 §2.4.5).
    Denied,
}

/// Reason an extension execution attempt did not retire normally.
#[derive(Debug)]
pub(crate) enum ExtNotRetiredReason {
    DelegatedOutcome(StepOutcome),
    InProgress {
        instruction_length: u8,
        invalidate_fast_cache: bool,
        invalidate_tlb: bool,
        gpr_destinations: u32,
    },
    Trap {
        cause: ExceptionCause,
        tval: u64,
        extra: super::TrapExtra,
        wrote_ram: bool,
        needs_full_flush: bool,
        vs_dirty: bool,
    },
    SimulatorFailure {
        kind: SimulatorFailureKind,
        msg: String,
        wrote_ram: bool,
        needs_full_flush: bool,
    },
    UnknownCompletion {
        msg: String,
        wrote_ram: bool,
        needs_full_flush: bool,
    },
    MemoryDenied,
}

/// Result of attempting one extension instruction through the single [`HartExtensionHost`].
#[derive(Debug)]
pub(crate) enum ExtAttempt {
    Retired {
        next_pc: u64,
        branch_taken: bool,
        instruction_length: u8,
        wrote_ram: bool,
        invalidate_fast_cache: bool,
        invalidate_tlb: bool,
        translation_epoch_changed: bool,
        gpr_destinations: u32,
    },
    NotRetired(ExtNotRetiredReason),
}

struct HartExtensionHost<'a> {
    core: &'a mut RiscvCore,
    memory: HostMemory,
    ext_index: usize,
    ext_state_in_place_undo: bool,
    ext_state_mutated: bool,
    fallback_ext_snapshot: Option<Box<dyn ExtensionState>>,
    old_pc: u64,
    old_branch_taken: bool,
    old_instruction_length: u8,
    old_mstatus: u64,
    old_vsstatus: u64,
    old_fcsr: u32,
    saved_gprs: UndoRegStack<4>,
    saved_fpr_mask: u32,
    saved_fprs: UndoRegStack<4>,
    atomicity: ExecutionAtomicity,
    pc_before: u64,
    instruction: u32,
    instruction_length: u8,
    declared_data_budget: u64,
    bounded_turn_limit: Option<u64>,
    fetch_tx_worst_case: u64,
    max_walk_transactions: u64,
    element_data_translations_used: u64,
    element_data_transactions_used: u64,
    committed_resumable_elements: u64,
    data_translations_used: u64,
    data_transactions_used: u64,
    gpr_destinations: u32,
    wrote_ram: bool,
    /// True when conservative full `fast_cache` + TLB flush is required on exit
    /// (e.g., untracked/non-native route, inline range buffer overflow, rollback,
    /// or write-path failure).
    needs_full_flush: bool,
    /// True once a `HostMemory::Denied` call attempted any memory or cache-block access.
    latched_memory_denied: bool,
    /// True once a non-reversible (MMIO/device) load has been issued; any subsequent fallible
    /// access or handler-reported trap latches `SimulatorFailure` (ADR-0005 §2.2.3).
    issued_non_reversible_read: bool,
    /// Deferred `host.store` requests committed only if the instruction retires.
    pending_stores: Vec<(u64, u64, PhysicalWidth, [u8; 8])>,
    /// Snapshots of already-written chunks (from `store_multi_chunk`) for whole-instruction rollback.
    committed_rollbacks: Vec<(u64, u64, PhysicalWidth, [u8; 8])>,
    /// Explicit memory effects buffered until the instruction retires.
    staged_memory_effects: Vec<MemoryEffect>,
    /// Sticky Hart-level latches that override any handler return value.
    latched_unknown_completion: Option<String>,
    latched_simulator_failure: Option<(SimulatorFailureKind, String)>,
    latched_trap: Option<(ExceptionCause, u64, super::TrapExtra)>,
    /// True once a Hart-mediated cache-block operation succeeded (retirement is deferred until
    /// `ext.execute` returns so pre-step `pc`/`minstret` are preserved on handler error and the
    /// caller's `instruction_length` is honored).
    executed_cbo: bool,
    /// Optional delegated Hart `StepOutcome` produced by a failed/trapping `execute_cache_block_op`.
    delegated_outcome: Option<StepOutcome>,
}

impl<'a> HartExtensionHost<'a> {
    fn latch_failure_kind(
        &mut self,
        kind: SimulatorFailureKind,
        msg: String,
    ) -> ExtensionExecError {
        if self.latched_simulator_failure.is_none() {
            self.latched_simulator_failure = Some((kind, msg.clone()));
        }
        ExtensionExecError::SimulatorFailure(msg)
    }

    fn latch_failure(&mut self, msg: String) -> ExtensionExecError {
        self.latch_failure_kind(SimulatorFailureKind::Invariant, msg)
    }

    fn latch_unknown(&mut self, msg: String) -> ExtensionExecError {
        if self.latched_unknown_completion.is_none() {
            self.latched_unknown_completion = Some(msg.clone());
        }
        ExtensionExecError::UnknownCompletion(msg)
    }

    fn latch_trap(&mut self, cause: ExceptionCause, tval: u64) -> ExtensionExecError {
        self.latch_trap_with_extra(cause, tval, super::TrapExtra::default())
    }

    fn latch_trap_with_extra(
        &mut self,
        cause: ExceptionCause,
        tval: u64,
        extra: super::TrapExtra,
    ) -> ExtensionExecError {
        if self.latched_trap.is_none() {
            self.latched_trap = Some((cause, tval, extra));
        }
        ExtensionExecError::Trap {
            cause,
            tval: Some(tval),
        }
    }

    #[inline]
    fn deny_memory_if_blocked(&mut self) -> Result<(), ExtensionExecError> {
        if matches!(self.memory, HostMemory::Denied) {
            self.latched_memory_denied = true;
            return Err(ExtensionExecError::SimulatorFailure(
                "memory access denied during in-batch extension execution".to_string(),
            ));
        }
        Ok(())
    }

    fn check_not_latched(&self) -> Result<(), ExtensionExecError> {
        if self.latched_memory_denied {
            return Err(ExtensionExecError::SimulatorFailure(
                "memory access denied during in-batch extension execution".to_string(),
            ));
        }
        if let Some(msg) = &self.latched_unknown_completion {
            return Err(ExtensionExecError::UnknownCompletion(msg.clone()));
        }
        if let Some((_, msg)) = &self.latched_simulator_failure {
            return Err(ExtensionExecError::SimulatorFailure(msg.clone()));
        }
        Ok(())
    }

    fn check_can_issue_access(&mut self) -> Result<(), ExtensionExecError> {
        self.check_not_latched()?;
        if let Some((cause, tval, _)) = self.latched_trap {
            return Err(ExtensionExecError::Trap {
                cause,
                tval: Some(tval),
            });
        }
        if self.issued_non_reversible_read {
            return Err(self.latch_failure(
                "extension issued a fallible access after a non-reversible device read".to_string(),
            ));
        }
        if self.executed_cbo || self.delegated_outcome.is_some() {
            return Err(self.latch_failure(
                "extension issued a host access after a cache-block operation".to_string(),
            ));
        }
        Ok(())
    }

    fn is_resumable_atomicity(&self) -> bool {
        matches!(
            self.atomicity,
            ExecutionAtomicity::ElementResumable | ExecutionAtomicity::FaultOnlyFirst
        )
    }

    fn check_budget(
        &mut self,
        add_translations: u64,
        add_transactions: u64,
    ) -> Result<(), ExtensionExecError> {
        self.check_not_latched()?;
        let Some(next_elem_tr) = self
            .element_data_translations_used
            .checked_add(add_translations)
        else {
            return Err(
                self.latch_failure("extension data translation counter overflow".to_string())
            );
        };
        let Some(next_elem_tx) = self
            .element_data_transactions_used
            .checked_add(add_transactions)
        else {
            return Err(
                self.latch_failure("extension data transaction counter overflow".to_string())
            );
        };
        let Some(elem_data_used) = next_elem_tr
            .checked_mul(self.max_walk_transactions)
            .and_then(|w| w.checked_add(next_elem_tx))
        else {
            return Err(
                self.latch_failure("extension transaction budget arithmetic overflow".to_string())
            );
        };
        if elem_data_used > self.declared_data_budget {
            return Err(self.latch_failure(format!(
                "extension exceeded declared data transaction budget ({elem_data_used} > {})",
                self.declared_data_budget
            )));
        }

        let Some(next_tr) = self.data_translations_used.checked_add(add_translations) else {
            return Err(
                self.latch_failure("extension turn data translation counter overflow".to_string())
            );
        };
        let Some(next_tx) = self.data_transactions_used.checked_add(add_transactions) else {
            return Err(
                self.latch_failure("extension turn data transaction counter overflow".to_string())
            );
        };
        let Some(turn_data_used) = next_tr
            .checked_mul(self.max_walk_transactions)
            .and_then(|w| w.checked_add(next_tx))
        else {
            return Err(self.latch_failure(
                "extension turn transaction budget arithmetic overflow".to_string(),
            ));
        };
        if let Some(limit) = self.bounded_turn_limit {
            let total = self.fetch_tx_worst_case.saturating_add(turn_data_used);
            if total > limit {
                return Err(self.latch_failure(format!(
                    "extension exceeded bounded per-turn transaction limit ({total} > {limit})"
                )));
            }
        }
        Ok(())
    }

    fn charge_translation(&mut self) -> Result<(), ExtensionExecError> {
        self.check_budget(1, 0)?;
        self.element_data_translations_used += 1;
        self.data_translations_used += 1;
        Ok(())
    }

    fn charge_transaction(&mut self) -> Result<(), ExtensionExecError> {
        self.check_budget(0, 1)?;
        self.element_data_transactions_used += 1;
        self.data_transactions_used += 1;
        Ok(())
    }

    fn translate_data(
        &mut self,
        vaddr: u64,
        len: usize,
        kind: translation::AccessKind,
    ) -> Result<u64, ExtensionExecError> {
        self.charge_translation()?;
        match self.core.translate_address_deferred(vaddr, len, kind) {
            Ok(paddr) => Ok(paddr),
            Err(translation::DeferredTranslationError::Trap(cause, tval, extra)) => {
                Err(self.latch_trap_with_extra(cause, tval, extra))
            }
            Err(translation::DeferredTranslationError::Failure(kind, msg)) => {
                Err(self.latch_failure_kind(kind, msg))
            }
            Err(translation::DeferredTranslationError::Unresolved(msg)) => {
                Err(self.latch_unknown(msg))
            }
        }
    }

    fn issued_address(
        &mut self,
        paddr: u64,
        width: PhysicalWidth,
        fault: ExceptionCause,
        vaddr: u64,
    ) -> Result<u64, ExtensionExecError> {
        match super::adapters::hart_issued_paddr(
            paddr,
            self.core.base_addr,
            self.core.physical_storage_alignment,
            width,
        ) {
            Ok(issued) => Ok(issued),
            Err(_) => Err(self.latch_trap(fault, vaddr)),
        }
    }

    fn map_physical_error(
        &mut self,
        err: PhysicalAccessError,
        fault: ExceptionCause,
        vaddr: u64,
    ) -> ExtensionExecError {
        match err {
            PhysicalAccessError::TargetRejected(_) => self.latch_trap(fault, vaddr),
            PhysicalAccessError::BackendFailure(failure) => self.latch_failure(failure.context),
            PhysicalAccessError::Protocol(err) => self.latch_failure(err.to_string()),
            PhysicalAccessError::UnknownCompletion(unknown) => self.latch_unknown(unknown.context),
        }
    }

    fn map_memory_error(
        &mut self,
        err: MemoryError,
        fault: ExceptionCause,
        vaddr: u64,
    ) -> ExtensionExecError {
        match err {
            MemoryError::Backend(msg) | MemoryError::Protocol(msg) => self.latch_failure(msg),
            MemoryError::Unknown(msg) => self.latch_unknown(msg),
            _ => self.latch_trap(fault, vaddr),
        }
    }

    fn first_non_reversible_byte_vaddr_len(
        &self,
        vaddr: u64,
        paddr: u64,
        len: usize,
    ) -> Option<u64> {
        if let Some((ram_base, ram_size)) = self.core.ram_window {
            if crate::memory::contains_range(ram_base, ram_size, paddr, len) {
                return None;
            }
            let ram_end = ram_base.saturating_add(ram_size as u64);
            if paddr < ram_base || paddr >= ram_end || ram_size == 0 {
                return Some(vaddr);
            }
            return Some(vaddr.wrapping_add(ram_end - paddr));
        }
        if let Some((storage_base, storage_size)) = self.core.physical_storage_alignment {
            let Some(issued) = paddr.checked_sub(self.core.base_addr) else {
                return Some(vaddr);
            };
            if crate::memory::contains_range(storage_base, storage_size, issued, len) {
                return None;
            }
            let storage_end = storage_base.saturating_add(storage_size as u64);
            if issued < storage_base || issued >= storage_end || storage_size == 0 {
                return Some(vaddr);
            }
            return Some(vaddr.wrapping_add(storage_end - issued));
        }
        Some(vaddr)
    }

    fn is_reversible_target(&self, paddr: u64, width: PhysicalWidth) -> bool {
        if let Some((ram_base, ram_size)) = self.core.ram_window {
            return crate::memory::contains_range(ram_base, ram_size, paddr, width.bytes());
        }
        if let Some((storage_base, storage_size)) = self.core.physical_storage_alignment {
            let Some(issued) = paddr.checked_sub(self.core.base_addr) else {
                return false;
            };
            return crate::memory::contains_range(
                storage_base,
                storage_size,
                issued,
                width.bytes(),
            );
        }
        false
    }

    fn require_reversible_target_len(
        &mut self,
        vaddr: u64,
        paddr: u64,
        len: usize,
        fault: ExceptionCause,
    ) -> Result<(), ExtensionExecError> {
        if let Some(offending_vaddr) = self.first_non_reversible_byte_vaddr_len(vaddr, paddr, len) {
            return Err(self.latch_trap(fault, offending_vaddr));
        }
        Ok(())
    }

    fn require_reversible_target(
        &mut self,
        vaddr: u64,
        paddr: u64,
        width: PhysicalWidth,
        fault: ExceptionCause,
    ) -> Result<(), ExtensionExecError> {
        self.require_reversible_target_len(vaddr, paddr, width.bytes(), fault)
    }

    fn first_ram_tohost_overlap_byte_vaddr_len(
        &self,
        vaddr: u64,
        paddr: u64,
        len: usize,
    ) -> Option<u64> {
        let tohost_start = self.core.ram_tohost_window?;
        if len == 0 {
            return None;
        }
        let tohost_last = tohost_start.saturating_add(7);
        let access_last = paddr.saturating_add(len as u64 - 1);
        let overlap_start = paddr.max(tohost_start);
        let overlap_last = access_last.min(tohost_last);
        if overlap_start <= overlap_last {
            Some(vaddr.wrapping_add(overlap_start - paddr))
        } else {
            None
        }
    }

    fn require_no_ram_tohost_overlap_len(
        &mut self,
        vaddr: u64,
        paddr: u64,
        len: usize,
    ) -> Result<(), ExtensionExecError> {
        if let Some(offending_vaddr) =
            self.first_ram_tohost_overlap_byte_vaddr_len(vaddr, paddr, len)
        {
            return Err(self.latch_trap(ExceptionCause::StoreAccessFault, offending_vaddr));
        }
        Ok(())
    }

    fn preflight_resumable_span(
        &mut self,
        vaddr: u64,
        paddr: u64,
        len: usize,
        is_store: bool,
        fault: ExceptionCause,
    ) -> Result<(), ExtensionExecError> {
        let ram_bad = self.first_non_reversible_byte_vaddr_len(vaddr, paddr, len);
        let tohost_bad = if is_store {
            self.first_ram_tohost_overlap_byte_vaddr_len(vaddr, paddr, len)
        } else {
            None
        };
        let earliest = match (ram_bad, tohost_bad) {
            (Some(a), Some(b)) => {
                if a.wrapping_sub(vaddr) <= b.wrapping_sub(vaddr) {
                    Some(a)
                } else {
                    Some(b)
                }
            }
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Some(offending_vaddr) = earliest {
            return Err(self.latch_trap(fault, offending_vaddr));
        }
        Ok(())
    }

    fn require_no_ram_tohost_overlap(
        &mut self,
        vaddr: u64,
        paddr: u64,
        width: PhysicalWidth,
    ) -> Result<(), ExtensionExecError> {
        self.require_no_ram_tohost_overlap_len(vaddr, paddr, width.bytes())
    }

    fn largest_aligned_width(paddr: u64, remaining: usize) -> PhysicalWidth {
        if remaining >= 8 && paddr.is_multiple_of(8) {
            PhysicalWidth::Doubleword
        } else if remaining >= 4 && paddr.is_multiple_of(4) {
            PhysicalWidth::Word
        } else if remaining >= 2 && paddr.is_multiple_of(2) {
            PhysicalWidth::Halfword
        } else {
            PhysicalWidth::Byte
        }
    }

    fn decompose_span_chunks(
        span_va: u64,
        span_pa: u64,
        span_len: usize,
        base_off: usize,
        chunks: &mut [(u64, u64, PhysicalWidth, usize); 12],
        chunk_count: &mut usize,
    ) {
        let mut off = 0usize;
        while off < span_len {
            let chunk_va = span_va.wrapping_add(off as u64);
            let chunk_pa = span_pa.wrapping_add(off as u64);
            let width = Self::largest_aligned_width(chunk_pa, span_len - off);
            let w = width.bytes();
            chunks[*chunk_count] = (chunk_va, chunk_pa, width, base_off + off);
            *chunk_count += 1;
            off += w;
        }
    }

    #[allow(clippy::type_complexity)]
    fn prepare_resumable_element(
        &mut self,
        vaddr: u64,
        len: usize,
        is_store: bool,
    ) -> Result<Option<([(u64, u64, PhysicalWidth, usize); 12], usize)>, ExtensionExecError> {
        self.deny_memory_if_blocked()?;
        self.check_can_issue_access()?;
        if !self.is_resumable_atomicity() || self.core.debug_word.is_some() {
            return Err(self.latch_failure(
                "resumable element access is only valid for ElementResumable/FaultOnlyFirst in guest mode"
                    .to_string(),
            ));
        }
        if len == 0 {
            return Ok(None);
        }
        if len > 64 {
            return Err(self.latch_failure(format!(
                "resumable element length {len} exceeds 64-byte maximum"
            )));
        }

        let (kind, fault) = if is_store {
            (
                translation::AccessKind::Store,
                ExceptionCause::StoreAccessFault,
            )
        } else {
            (
                translation::AccessKind::Load,
                ExceptionCause::LoadAccessFault,
            )
        };

        let vaddr = self.core.state.mask_data_address(vaddr);
        let n0 = len.min(4096 - (vaddr & 0xFFF) as usize);
        let n1 = len - n0;
        let va1 = self
            .core
            .state
            .mask_data_address(vaddr.wrapping_add(n0 as u64));

        let pa0 = self.translate_data(vaddr, n0, kind)?;
        let pa1 = if n1 > 0 {
            Some(self.translate_data(va1, n1, kind)?)
        } else {
            None
        };

        self.preflight_resumable_span(vaddr, pa0, n0, is_store, fault)?;
        if let Some(pa1) = pa1 {
            self.preflight_resumable_span(va1, pa1, n1, is_store, fault)?;
        }

        let mut chunks = [(0u64, 0u64, PhysicalWidth::Byte, 0usize); 12];
        let mut chunk_count = 0usize;
        Self::decompose_span_chunks(vaddr, pa0, n0, 0, &mut chunks, &mut chunk_count);
        if let Some(pa1) = pa1 {
            Self::decompose_span_chunks(va1, pa1, n1, n0, &mut chunks, &mut chunk_count);
        }

        for &(chunk_va, chunk_pa, chunk_width, _) in &chunks[..chunk_count] {
            let _ = self.issued_address(chunk_pa, chunk_width, fault, chunk_va)?;
        }

        Ok(Some((chunks, chunk_count)))
    }

    fn has_overlapping_pending_store(&self, paddr: u64, width: PhysicalWidth) -> bool {
        let load_last = paddr.saturating_add(width.bytes() as u64 - 1);
        self.pending_stores
            .iter()
            .any(|&(_, st_paddr, st_width, _)| {
                let st_last = st_paddr.saturating_add(st_width.bytes() as u64 - 1);
                paddr.max(st_paddr) <= load_last.min(st_last)
            })
    }

    fn overlay_pending_stores(&self, paddr: u64, width: PhysicalWidth, buf: &mut [u8; 8]) {
        let load_last = paddr.saturating_add(width.bytes() as u64 - 1);
        for &(_, st_paddr, st_width, st_bytes) in &self.pending_stores {
            let st_last = st_paddr.saturating_add(st_width.bytes() as u64 - 1);
            let overlap_start = paddr.max(st_paddr);
            let overlap_last = load_last.min(st_last);
            if overlap_start <= overlap_last {
                for addr in overlap_start..=overlap_last {
                    buf[(addr - paddr) as usize] = st_bytes[(addr - st_paddr) as usize];
                }
            }
        }
    }

    fn raw_read(
        &mut self,
        vaddr: u64,
        paddr: u64,
        width: PhysicalWidth,
        record_journal: bool,
        fault: ExceptionCause,
    ) -> Result<[u8; 8], ExtensionExecError> {
        self.charge_transaction()?;
        let issued = self.issued_address(paddr, width, fault, vaddr)?;

        let mut bytes = if let Some(access) = self.core.data_access.clone() {
            let mut port = match access.lock() {
                Ok(port) => port,
                Err(_) => {
                    return Err(
                        self.latch_failure("failed to lock physical data access".to_string())
                    );
                }
            };
            let request = match PhysicalRequest::data_read(issued, width) {
                Ok(req) => req,
                Err(err) => {
                    return Err(
                        self.latch_failure(format!("malformed extension read request: {err}"))
                    );
                }
            };
            let resp = match port.access(request) {
                Ok(resp) => resp,
                Err(err) => return Err(self.map_physical_error(err, fault, vaddr)),
            };
            let Some(raw) = resp.read_bytes() else {
                return Err(
                    self.latch_failure("extension read returned non-data response".to_string())
                );
            };
            let mut out = [0u8; 8];
            out[..raw.len()].copy_from_slice(raw);
            out
        } else {
            let data_mem = self.core.data_mem.clone();
            let read_res = match data_mem.lock() {
                Ok(mem) => {
                    let mut out = [0u8; 8];
                    let res = match width {
                        PhysicalWidth::Byte => mem.read_byte(issued).map(|v| {
                            out[0] = v;
                        }),
                        PhysicalWidth::Halfword => mem.read_half(issued).map(|v| {
                            out[..2].copy_from_slice(&v.to_le_bytes());
                        }),
                        PhysicalWidth::Word => mem.read_word(issued).map(|v| {
                            out[..4].copy_from_slice(&v.to_le_bytes());
                        }),
                        PhysicalWidth::Doubleword => mem.read_dword(issued).map(|v| {
                            out.copy_from_slice(&v.to_le_bytes());
                        }),
                    };
                    res.map(|()| out)
                }
                Err(_) => {
                    return Err(self.latch_failure("failed to lock data memory".to_string()));
                }
            };
            match read_res {
                Ok(out) => out,
                Err(err) => return Err(self.map_memory_error(err, fault, vaddr)),
            }
        };

        if record_journal {
            if self.is_reversible_target(paddr, width) {
                self.overlay_pending_stores(paddr, width, &mut bytes);
            }
            if self.core.memory_journal.is_some() {
                self.staged_memory_effects.push(MemoryEffect {
                    guest_address: vaddr,
                    issued_address: Some(issued),
                    width,
                    read: Some(bytes),
                    write: None,
                    atomic: None,
                    implicit: false,
                });
            }
        }
        Ok(bytes)
    }

    fn raw_write(
        &mut self,
        vaddr: u64,
        paddr: u64,
        width: PhysicalWidth,
        bytes: &[u8],
    ) -> Result<(u64, [u8; 8]), ExtensionExecError> {
        self.charge_transaction()?;
        let fault = ExceptionCause::StoreAccessFault;
        let issued = self.issued_address(paddr, width, fault, vaddr)?;
        let n = width.bytes();
        let mut padded = [0u8; 8];
        padded[..n].copy_from_slice(&bytes[..n]);

        if let Some(access) = self.core.data_access.clone() {
            let mut port = match access.lock() {
                Ok(port) => port,
                Err(_) => {
                    return Err(
                        self.latch_failure("failed to lock physical data access".to_string())
                    );
                }
            };
            let request = match PhysicalRequest::data_write(issued, width, &padded[..n]) {
                Ok(req) => req,
                Err(err) => {
                    return Err(
                        self.latch_failure(format!("malformed extension write request: {err}"))
                    );
                }
            };
            let resp = match port.access(request) {
                Ok(resp) => resp,
                Err(err) => return Err(self.map_physical_error(err, fault, vaddr)),
            };
            if !resp.is_write_acknowledgement() {
                return Err(self.latch_failure(
                    "extension write returned non-acknowledgement response".to_string(),
                ));
            }
        } else {
            let data_mem = self.core.data_mem.clone();
            let write_res = match data_mem.lock() {
                Ok(mut mem) => match width {
                    PhysicalWidth::Byte => mem.write_byte(issued, padded[0]),
                    PhysicalWidth::Halfword => {
                        mem.write_half(issued, u16::from_le_bytes(padded[..2].try_into().unwrap()))
                    }
                    PhysicalWidth::Word => {
                        mem.write_word(issued, u32::from_le_bytes(padded[..4].try_into().unwrap()))
                    }
                    PhysicalWidth::Doubleword => {
                        mem.write_dword(issued, u64::from_le_bytes(padded))
                    }
                },
                Err(_) => {
                    return Err(self.latch_failure("failed to lock data memory".to_string()));
                }
            };
            if let Err(err) = write_res {
                return Err(self.map_memory_error(err, fault, vaddr));
            }
        }

        Ok((issued, padded))
    }

    fn record_committed_ram_writes(
        &mut self,
        pre_gen: Option<u64>,
        spans: &[(u64, usize)],
        overflowed: bool,
    ) {
        if overflowed {
            self.wrote_ram = true;
            self.needs_full_flush = true;
            self.core.invalidate_fast_cache();
            self.core.invalidate_tlb();
            if self.core.software_tlb_enabled() {
                self.core.sync_software_tlb();
            }
            return;
        }
        match self.core.finish_hart_ext_store_tracking(pre_gen, spans) {
            super::ExtStoreTracking::TrackedNativeRam => {
                self.wrote_ram = true;
            }
            super::ExtStoreTracking::NonRam => {}
            super::ExtStoreTracking::Untracked => {
                self.wrote_ram = true;
                self.needs_full_flush = true;
            }
        }
    }

    fn commit_single_pending_store(&mut self) -> Result<(), ExtensionExecError> {
        let (vaddr, paddr, width, bytes) = self.pending_stores.pop().unwrap();
        let mut tracker = CommittedWriteTracker::<16>::begin(self.core);
        match self.raw_write(vaddr, paddr, width, &bytes) {
            Ok((issued, padded)) => {
                tracker.push(paddr, width);
                tracker.finish(self);
                if self.core.memory_journal.is_some() {
                    self.staged_memory_effects.push(MemoryEffect {
                        guest_address: vaddr,
                        issued_address: Some(issued),
                        width,
                        read: None,
                        write: Some(padded),
                        atomic: None,
                        implicit: false,
                    });
                }
                Ok(())
            }
            Err(err) => {
                if matches!(
                    err,
                    ExtensionExecError::UnknownCompletion(_)
                        | ExtensionExecError::SimulatorFailure(_)
                ) {
                    self.needs_full_flush = true;
                }
                Err(err)
            }
        }
    }

    /// Restores all already-committed chunks in reverse order. Returns `Err` (and latches
    /// `SimulatorFailure` / `UnknownCompletion`) if any restoration write fails.
    fn rollback_committed(&mut self) -> Result<(), ExtensionExecError> {
        let rollbacks = std::mem::take(&mut self.committed_rollbacks);
        if !rollbacks.is_empty() {
            self.wrote_ram = true;
            self.needs_full_flush = true;
        }
        for (j, (vaddr, paddr, width, orig)) in rollbacks.into_iter().enumerate().rev() {
            match self.raw_write(vaddr, paddr, width, &orig) {
                Ok(_) => {}
                Err(ExtensionExecError::UnknownCompletion(msg)) => {
                    return Err(self.latch_unknown(msg));
                }
                Err(other) => {
                    return Err(self.latch_failure(format!(
                        "extension store rollback failed at chunk {j}: {other:?}"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Flushes all pending deferred `host.store` requests in program order, snapshotting
    /// backing bytes first so any subsequent failure (including a snapshot fault or later
    /// handler trap) rolls back every committed write cleanly and reports `StoreAccessFault`.
    fn flush_pending_stores_with_snapshots(&mut self) -> Result<(), ExtensionExecError> {
        let stores = std::mem::take(&mut self.pending_stores);
        if stores.is_empty() {
            return Ok(());
        }
        for &(vaddr, paddr, width, _) in &stores {
            self.require_reversible_target(vaddr, paddr, width, ExceptionCause::StoreAccessFault)?;
            if self.is_resumable_atomicity() {
                self.require_no_ram_tohost_overlap(vaddr, paddr, width)?;
            }
        }
        let mut snapshots = Vec::with_capacity(stores.len());
        for &(vaddr, paddr, width, _) in &stores {
            match self.raw_read(vaddr, paddr, width, false, ExceptionCause::StoreAccessFault) {
                Ok(orig) => snapshots.push(orig),
                Err(ExtensionExecError::Trap { cause, tval }) => {
                    self.rollback_committed()?;
                    return Err(ExtensionExecError::Trap { cause, tval });
                }
                Err(other) => return Err(other),
            }
        }

        let effects_checkpoint = self.staged_memory_effects.len();
        let mut tracker = CommittedWriteTracker::<16>::begin(self.core);
        for (i, &(vaddr, paddr, width, bytes)) in stores.iter().enumerate() {
            match self.raw_write(vaddr, paddr, width, &bytes) {
                Ok((issued, padded)) => {
                    self.wrote_ram = true;
                    tracker.push(paddr, width);
                    self.committed_rollbacks
                        .push((vaddr, paddr, width, snapshots[i]));
                    if self.core.memory_journal.is_some() {
                        self.staged_memory_effects.push(MemoryEffect {
                            guest_address: vaddr,
                            issued_address: Some(issued),
                            width,
                            read: None,
                            write: Some(padded),
                            atomic: None,
                            implicit: false,
                        });
                    }
                }
                Err(ExtensionExecError::UnknownCompletion(msg)) => {
                    self.wrote_ram = true;
                    self.needs_full_flush = true;
                    return Err(self.latch_unknown(msg));
                }
                Err(ExtensionExecError::Trap { cause, tval }) => {
                    self.needs_full_flush = true;
                    self.staged_memory_effects.truncate(effects_checkpoint);
                    self.rollback_committed()?;
                    return Err(ExtensionExecError::Trap { cause, tval });
                }
                Err(other) => {
                    self.needs_full_flush = true;
                    self.staged_memory_effects.truncate(effects_checkpoint);
                    return Err(other);
                }
            }
        }
        tracker.finish(self);
        Ok(())
    }

    fn rollback_non_ext_state(&mut self) {
        self.core.state.pc = self.old_pc;
        self.core.state.branch_taken = self.old_branch_taken;
        self.core.state.instruction_length = self.old_instruction_length;
        self.saved_gprs.restore_gprs(&mut self.core.state.regs);
        if self.saved_fpr_mask != 0 {
            self.saved_fprs.restore_fprs(&mut self.core.state.fpr);
        }
        if self.core.state.fcsr.read() != self.old_fcsr {
            self.core.state.fcsr.write(self.old_fcsr);
        }
        if self.core.state.csr.mstatus() != self.old_mstatus {
            self.core.state.csr.restore_mstatus_raw(self.old_mstatus);
        }
        if self.core.state.csr.vsstatus() != self.old_vsstatus {
            self.core.state.csr.restore_vsstatus_raw(self.old_vsstatus);
        }
        if self.core.observation_demand {
            self.core.state.csr.begin_observation(false);
            self.core.state.csr.begin_fp_csr_observation(false);
            self.core.state.fpr.begin_observation(false);
            self.core.observed_ext_vrf = None;
        }
    }

    fn rollback_ext_state(&mut self) {
        if let Some(snap) = self.fallback_ext_snapshot.take() {
            self.core.ext_states[self.ext_index] = snap;
        } else if self.ext_state_in_place_undo {
            self.core.ext_states[self.ext_index].rollback_undo();
        }
        self.core.observed_before_ext = None;
        self.core.observed_ext_vrf = None;
    }

    fn commit_ext_state(&mut self) {
        if self.ext_state_in_place_undo {
            self.core.ext_states[self.ext_index].commit_undo();
        }
        self.fallback_ext_snapshot = None;
    }

    /// Commits pending deferred `host.store` requests upon instruction retirement.
    ///
    /// - A single deferred store with no prior committed chunks issues one physical write
    ///   directly (preserving the 18-tx legacy bounded turn budget without an extra snapshot).
    /// - Multiple deferred stores (or stores combined with earlier `store_multi_chunk`)
    ///   snapshot original backing bytes first and roll back in reverse order on any fault.
    fn commit_pending_stores(&mut self) -> Result<(), ExtensionExecError> {
        if self.pending_stores.len() == 1 && self.committed_rollbacks.is_empty() {
            return self.commit_single_pending_store();
        }
        self.flush_pending_stores_with_snapshots()
    }
}

impl ExtensionHost for HartExtensionHost<'_> {
    fn pc(&self) -> u64 {
        self.pc_before
    }

    fn privilege(&self) -> PrivilegeMode {
        self.core.state.privilege
    }

    fn isa(&self) -> IsaProfile {
        self.core.isa
    }

    fn in_debug_program_buffer(&self) -> bool {
        self.core.debug_word.is_some()
    }

    fn fp_state_enabled(&self) -> bool {
        self.core.state.csr.fp_state_not_off()
    }

    fn read_gpr(&self, index: u8) -> u64 {
        let idx = (index & 0x1f) as usize;
        if idx == 0 {
            0
        } else {
            self.core.state.regs[idx]
        }
    }

    fn write_gpr(&mut self, index: u8, value: u64) {
        if self.delegated_outcome.is_some() {
            return;
        }
        let idx = (index & 0x1f) as usize;
        if idx != 0 {
            let bit = 1u32 << idx;
            if (self.gpr_destinations & bit) == 0 {
                self.saved_gprs.push(idx as u8, self.core.state.regs[idx]);
                self.gpr_destinations |= bit;
            }
            self.core.state.regs[idx] = value;
        }
    }

    fn read_fpr(&self, index: u8) -> u64 {
        self.core.state.fpr.read((index & 0x1f) as usize).bits()
    }

    fn write_fpr(&mut self, index: u8, bits: u64) {
        if self.delegated_outcome.is_some() {
            return;
        }
        let idx = (index & 0x1f) as usize;
        let bit = 1u32 << idx;
        if (self.saved_fpr_mask & bit) == 0 {
            self.saved_fprs
                .push(idx as u8, self.core.state.fpr.read(idx).bits());
            self.saved_fpr_mask |= bit;
        }
        self.core
            .state
            .fpr
            .write(idx, crate::fpu::Fpr::from_bits(bits));
        self.core.checkpoint_observed_ext_csr_deltas();
        self.core.state.mark_fs_dirty();
    }

    fn read_fcsr(&self) -> u32 {
        self.core.state.fcsr.read()
    }

    fn accrue_fflags(&mut self, flags: u8) {
        if self.delegated_outcome.is_some() {
            return;
        }
        let masked = flags & 0x1f;
        if masked == 0 {
            return;
        }
        let next = self.core.state.fcsr.flags_bits() | masked;
        self.core.state.fcsr.write_flags_bits(next);
        self.core
            .state
            .csr
            .observe_fp_csr_write(super::FpCsrAlias::Fflags, u64::from(next));
        self.core.checkpoint_observed_ext_csr_deltas();
        self.core.state.mark_fs_dirty();
    }

    fn execute_cache_block_op(
        &mut self,
        op: crate::ext::CacheBlockOp,
        vaddr: u64,
    ) -> Result<(), ExtensionExecError> {
        self.deny_memory_if_blocked()?;
        self.check_can_issue_access()?;
        if self.is_resumable_atomicity() {
            return Err(self.latch_failure(
                "execute_cache_block_op is not valid on resumable vector instructions".to_string(),
            ));
        }
        if self.core.debug_word.is_some() {
            let illegal_tval = if self.instruction_length == 2 {
                u64::from(self.instruction)
            } else {
                self.core.illegal_word_tval(self.instruction)
            };
            return Err(self.latch_trap(ExceptionCause::IllegalInstruction, illegal_tval));
        }
        if !self.pending_stores.is_empty()
            || !self.committed_rollbacks.is_empty()
            || self.gpr_destinations != 0
            || self.saved_fpr_mask != 0
            || self.core.state.fcsr.read() != self.old_fcsr
            || self.core.state.csr.mstatus() != self.old_mstatus
            || self.core.state.csr.vsstatus() != self.old_vsstatus
            || self.core.state.pc != self.old_pc
            || self.core.state.branch_taken != self.old_branch_taken
            || self.ext_state_mutated
            || self.delegated_outcome.is_some()
        {
            return Err(self.latch_failure(
                "execute_cache_block_op must be the sole operation in an instruction".to_string(),
            ));
        }
        // Charge the caller's declared transaction budget before issuing any physical access:
        // 1 Sv39 translation + 8 doubleword writes for `cbo.zero`, or up to 2 boundary probes
        // for `cbo.{inval,clean,flush}` (ADR-0005 §2.1.6).
        let data_tx = if matches!(op, crate::ext::CacheBlockOp::Zero) {
            8
        } else {
            2
        };
        self.check_budget(1, data_tx)?;
        let cbo_op = match op {
            crate::ext::CacheBlockOp::Inval => crate::isa::rva23::CboOp::Inval,
            crate::ext::CacheBlockOp::Clean => crate::isa::rva23::CboOp::Clean,
            crate::ext::CacheBlockOp::Flush => crate::isa::rva23::CboOp::Flush,
            crate::ext::CacheBlockOp::Zero => crate::isa::rva23::CboOp::Zero,
        };
        self.core.state.instruction_length = self.old_instruction_length;
        match self
            .core
            .execute_cbo_op_raw(cbo_op, vaddr, self.pc_before, self.instruction)
        {
            Ok(()) => {
                self.core.state.instruction_length = self.instruction_length;
                self.executed_cbo = true;
                Ok(())
            }
            Err(outcome) => {
                self.delegated_outcome = Some(outcome);
                Ok(())
            }
        }
    }

    fn set_next_pc(&mut self, target: u64) -> Result<(), ExtensionExecError> {
        self.check_can_issue_access()?;
        if self.core.debug_word.is_some() {
            let illegal_tval = if self.instruction_length == 2 {
                u64::from(self.instruction)
            } else {
                self.core.illegal_word_tval(self.instruction)
            };
            return Err(self.latch_trap(ExceptionCause::IllegalInstruction, illegal_tval));
        }
        if target & (self.core.isa.ialign_bytes() - 1) != 0 {
            return Err(self.latch_trap(ExceptionCause::InstructionAddressMisaligned, target));
        }
        self.core.state.pc = target;
        self.core.state.branch_taken = true;
        Ok(())
    }

    fn state(&self) -> &dyn ExtensionState {
        self.core.ext_states[self.ext_index].as_ref()
    }

    fn state_mut(&mut self) -> &mut dyn ExtensionState {
        self.ext_state_mutated = true;
        if (!self.ext_state_in_place_undo || self.delegated_outcome.is_some())
            && self.fallback_ext_snapshot.is_none()
        {
            self.fallback_ext_snapshot = Some(self.core.ext_states[self.ext_index].clone_box());
        }
        self.core.ext_states[self.ext_index].as_mut()
    }

    fn load(&mut self, vaddr: u64, width: PhysicalWidth) -> Result<[u8; 8], ExtensionExecError> {
        self.deny_memory_if_blocked()?;
        self.check_can_issue_access()?;
        let vaddr = self.core.state.mask_data_address(vaddr);
        if !vaddr.is_multiple_of(width.bytes() as u64) {
            return Err(self.latch_trap(ExceptionCause::LoadAddressMisaligned, vaddr));
        }
        let paddr = self.translate_data(vaddr, width.bytes(), translation::AccessKind::Load)?;
        let reversible = self.is_reversible_target(paddr, width);
        if self.is_resumable_atomicity() && !reversible {
            self.require_reversible_target(vaddr, paddr, width, ExceptionCause::LoadAccessFault)?;
        }
        // Non-reversible device reads (e.g., UART RBR) are inadmissible while ANY deferred
        // store is pending (including reversible RAM stores that could fail at retirement, or
        // MMIO stores at another register offset such as UART LCR -> RBR), and overlapping
        // load-after-store is only defined on reversible RAM (ADR-0005 §2.2.3).
        if !reversible && !self.pending_stores.is_empty() {
            return Err(self.latch_trap(ExceptionCause::LoadAccessFault, vaddr));
        }
        if self.has_overlapping_pending_store(paddr, width) {
            self.require_reversible_target(vaddr, paddr, width, ExceptionCause::LoadAccessFault)?;
        }
        // Forward overlapping deferred stores in-memory instead of flushing to the backend,
        // so non-reversible targets (such as MMIO/UART) never emit side effects before retirement.
        let bytes = self.raw_read(vaddr, paddr, width, true, ExceptionCause::LoadAccessFault)?;
        if !reversible {
            self.issued_non_reversible_read = true;
        }
        Ok(bytes)
    }

    fn load_misaligned_halfword(&mut self, vaddr: u64) -> Result<u16, ExtensionExecError> {
        self.deny_memory_if_blocked()?;
        self.check_can_issue_access()?;
        let vaddr = self.core.state.mask_data_address(vaddr);
        let va1 = self.core.state.mask_data_address(vaddr.wrapping_add(1));
        let pa0 = self.translate_data(vaddr, 1, translation::AccessKind::Load)?;
        let pa1 = self.translate_data(va1, 1, translation::AccessKind::Load)?;
        // Zicclsm misaligned scalar loads are defined only over regular reversible RAM
        // (never MMIO devices); validate both bytes before issuing either physical read.
        self.require_reversible_target(
            vaddr,
            pa0,
            PhysicalWidth::Byte,
            ExceptionCause::LoadAccessFault,
        )?;
        self.require_reversible_target(
            va1,
            pa1,
            PhysicalWidth::Byte,
            ExceptionCause::LoadAccessFault,
        )?;
        let b0 = self.raw_read(
            vaddr,
            pa0,
            PhysicalWidth::Byte,
            true,
            ExceptionCause::LoadAccessFault,
        )?[0];
        let b1 = self.raw_read(
            va1,
            pa1,
            PhysicalWidth::Byte,
            true,
            ExceptionCause::LoadAccessFault,
        )?[0];
        Ok(u16::from_le_bytes([b0, b1]))
    }

    fn load_resumable_element(
        &mut self,
        vaddr: u64,
        out: &mut [u8],
    ) -> Result<(), ExtensionExecError> {
        let Some((chunks, chunk_count)) =
            self.prepare_resumable_element(vaddr, out.len(), false)?
        else {
            return Ok(());
        };
        for &(chunk_va, chunk_pa, chunk_width, out_off) in &chunks[..chunk_count] {
            let bytes = self.raw_read(
                chunk_va,
                chunk_pa,
                chunk_width,
                true,
                ExceptionCause::LoadAccessFault,
            )?;
            let w = chunk_width.bytes();
            out[out_off..out_off + w].copy_from_slice(&bytes[..w]);
        }
        Ok(())
    }

    fn store(
        &mut self,
        vaddr: u64,
        width: PhysicalWidth,
        bytes: &[u8],
    ) -> Result<(), ExtensionExecError> {
        self.deny_memory_if_blocked()?;
        self.check_can_issue_access()?;
        let vaddr = self.core.state.mask_data_address(vaddr);
        let n = width.bytes();
        if bytes.len() < n {
            return Err(self.latch_failure(format!(
                "extension store payload too short for {width:?}: got {} bytes, need {n}",
                bytes.len()
            )));
        }
        if !vaddr.is_multiple_of(n as u64) {
            return Err(self.latch_trap(ExceptionCause::StoreAddressMisaligned, vaddr));
        }
        let paddr = self.translate_data(vaddr, width.bytes(), translation::AccessKind::Store)?;
        let _ = self.issued_address(paddr, width, ExceptionCause::StoreAccessFault, vaddr)?;
        if self.is_resumable_atomicity() {
            self.require_reversible_target(vaddr, paddr, width, ExceptionCause::StoreAccessFault)?;
            self.require_no_ram_tohost_overlap(vaddr, paddr, width)?;
        }
        let mut padded = [0u8; 8];
        padded[..n].copy_from_slice(&bytes[..n]);
        // Defer physical write until instruction retirement (or a reversible RAM
        // store_multi_chunk) so a subsequent fault or handler rejection leaves zero
        // partial backing-memory or MMIO side effects (ADR-0005 §2.2.2).
        self.pending_stores.push((vaddr, paddr, width, padded));
        Ok(())
    }

    fn store_resumable_element(
        &mut self,
        vaddr: u64,
        bytes: &[u8],
    ) -> Result<(), ExtensionExecError> {
        let Some((chunks, chunk_count)) =
            self.prepare_resumable_element(vaddr, bytes.len(), true)?
        else {
            return Ok(());
        };
        for &(chunk_va, chunk_pa, chunk_width, byte_off) in &chunks[..chunk_count] {
            let w = chunk_width.bytes();
            let mut padded = [0u8; 8];
            padded[..w].copy_from_slice(&bytes[byte_off..byte_off + w]);
            self.pending_stores
                .push((chunk_va, chunk_pa, chunk_width, padded));
        }
        Ok(())
    }

    fn store_multi_chunk(
        &mut self,
        chunks: &[ExtensionStoreChunk],
    ) -> Result<(), ExtensionExecError> {
        self.deny_memory_if_blocked()?;
        self.check_can_issue_access()?;
        if chunks.is_empty() {
            return Ok(());
        }
        // Snapshot-and-restore is only valid on reversible RAM targets (never MMIO devices).
        let pending_check: Vec<(u64, u64, PhysicalWidth)> = self
            .pending_stores
            .iter()
            .map(|&(v, p, w, _)| (v, p, w))
            .collect();
        for (vaddr, paddr, width) in pending_check {
            self.require_reversible_target(vaddr, paddr, width, ExceptionCause::StoreAccessFault)?;
        }

        // Phase 1: alignment + translation + reversibility check for all chunks before any write
        // (preserves Sv39 PTE A/D updates on late fault while guaranteeing zero MMIO side effects).
        let mut translated = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            let chunk_vaddr = self.core.state.mask_data_address(chunk.vaddr);
            if !chunk_vaddr.is_multiple_of(chunk.width.bytes() as u64) {
                return Err(self.latch_trap(ExceptionCause::StoreAddressMisaligned, chunk_vaddr));
            }
            let paddr = self.translate_data(
                chunk_vaddr,
                chunk.width.bytes(),
                translation::AccessKind::Store,
            )?;
            let _ = self.issued_address(
                paddr,
                chunk.width,
                ExceptionCause::StoreAccessFault,
                chunk_vaddr,
            )?;
            self.require_reversible_target(
                chunk_vaddr,
                paddr,
                chunk.width,
                ExceptionCause::StoreAccessFault,
            )?;
            if self.is_resumable_atomicity() {
                self.require_no_ram_tohost_overlap(chunk_vaddr, paddr, chunk.width)?;
            }
            translated.push((chunk, chunk_vaddr, paddr));
        }

        // Preserve program order: flush any earlier deferred RAM `host.store` calls first.
        if !self.pending_stores.is_empty() {
            self.flush_pending_stores_with_snapshots()?;
        }

        // Phase 2: snapshot original bytes before mutating backing storage.
        let mut snapshots = Vec::with_capacity(chunks.len());
        for &(chunk, chunk_vaddr, paddr) in &translated {
            match self.raw_read(
                chunk_vaddr,
                paddr,
                chunk.width,
                false,
                ExceptionCause::StoreAccessFault,
            ) {
                Ok(orig) => snapshots.push(orig),
                Err(ExtensionExecError::Trap { cause, tval }) => {
                    self.rollback_committed()?;
                    return Err(ExtensionExecError::Trap { cause, tval });
                }
                Err(other) => return Err(other),
            }
        }

        // Phase 3: write chunks with atomic rollback on late TargetRejected.
        let mut local_effects = Vec::with_capacity(chunks.len());
        let mut tracker = CommittedWriteTracker::<16>::begin(self.core);
        for (i, &(chunk, chunk_vaddr, paddr)) in translated.iter().enumerate() {
            match self.raw_write(chunk_vaddr, paddr, chunk.width, &chunk.bytes) {
                Ok((issued, padded)) => {
                    self.wrote_ram = true;
                    tracker.push(paddr, chunk.width);
                    self.committed_rollbacks
                        .push((chunk_vaddr, paddr, chunk.width, snapshots[i]));
                    local_effects.push(MemoryEffect {
                        guest_address: chunk_vaddr,
                        issued_address: Some(issued),
                        width: chunk.width,
                        read: None,
                        write: Some(padded),
                        atomic: None,
                        implicit: false,
                    });
                }
                Err(ExtensionExecError::UnknownCompletion(msg)) => {
                    self.wrote_ram = true;
                    self.needs_full_flush = true;
                    return Err(self.latch_unknown(msg));
                }
                Err(ExtensionExecError::Trap { cause, tval }) => {
                    self.needs_full_flush = true;
                    self.rollback_committed()?;
                    return Err(ExtensionExecError::Trap { cause, tval });
                }
                Err(other) => {
                    self.needs_full_flush = true;
                    return Err(other);
                }
            }
        }

        // Phase 4: buffer effects until element commit or whole-instruction retirement.
        tracker.finish(self);
        if self.core.memory_journal.is_some() {
            self.staged_memory_effects.extend(local_effects);
        }
        Ok(())
    }

    fn commit_resumable_element(&mut self) -> Result<(), ExtensionExecError> {
        self.deny_memory_if_blocked()?;
        self.check_not_latched()?;
        if !self.is_resumable_atomicity() || self.core.debug_word.is_some() {
            return Err(self.latch_failure(
                "commit_resumable_element is only valid for ElementResumable/FaultOnlyFirst in guest mode"
                    .to_string(),
            ));
        }
        if let Some((cause, tval, _)) = self.latched_trap {
            return Err(ExtensionExecError::Trap {
                cause,
                tval: Some(tval),
            });
        }
        if self.issued_non_reversible_read || self.executed_cbo || self.delegated_outcome.is_some()
        {
            return Err(self.latch_failure(
                "commit_resumable_element called in invalid host state".to_string(),
            ));
        }
        if !self.pending_stores.is_empty() {
            let flush_res = if self.pending_stores.len() == 1 && self.committed_rollbacks.is_empty()
            {
                self.commit_single_pending_store()
            } else {
                self.flush_pending_stores_with_snapshots()
            };
            if let Err(err) = flush_res {
                self.pending_stores.clear();
                self.staged_memory_effects.clear();
                return Err(err);
            }
        }
        if let Some(journal) = &self.core.memory_journal {
            journal
                .borrow_mut()
                .extend(self.staged_memory_effects.drain(..));
        } else {
            self.staged_memory_effects.clear();
        }
        self.committed_rollbacks.clear();
        self.element_data_translations_used = 0;
        self.element_data_transactions_used = 0;
        self.committed_resumable_elements += 1;
        Ok(())
    }

    fn take_latched_trap_for_fault_only_first(&mut self) -> Option<(ExceptionCause, u64)> {
        if self.latched_memory_denied
            || self.atomicity != ExecutionAtomicity::FaultOnlyFirst
            || self.core.debug_word.is_some()
            || self.latched_unknown_completion.is_some()
            || self.latched_simulator_failure.is_some()
        {
            return None;
        }
        self.latched_trap?;
        self.pending_stores.clear();
        self.staged_memory_effects.clear();
        if !self.committed_rollbacks.is_empty() && self.rollback_committed().is_err() {
            return None;
        }
        self.element_data_translations_used = 0;
        self.element_data_transactions_used = 0;
        self.latched_trap.take().map(|(c, t, _)| (c, t))
    }

    fn remaining_turn_transactions(&self) -> Option<u64> {
        let limit = self.bounded_turn_limit?;
        let data_used = self
            .data_translations_used
            .saturating_mul(self.max_walk_transactions)
            .saturating_add(self.data_transactions_used);
        let used = self.fetch_tx_worst_case.saturating_add(data_used);
        Some(limit.saturating_sub(used))
    }

    fn max_walk_transactions(&self) -> u64 {
        self.max_walk_transactions
    }
}

impl RiscvCore {
    pub(crate) fn attempt_extension(
        &mut self,
        matched: MatchedExtension,
        pc_before: u64,
        instruction: u32,
        instruction_length: u8,
        memory: HostMemory,
    ) -> ExtAttempt {
        let Some(registry) = self.extensions.clone() else {
            return ExtAttempt::NotRetired(ExtNotRetiredReason::Trap {
                cause: ExceptionCause::IllegalInstruction,
                tval: self.illegal_word_tval(instruction),
                extra: super::TrapExtra::default(),
                wrote_ram: false,
                needs_full_flush: false,
                vs_dirty: false,
            });
        };
        let Some(ext) = registry.extensions().get(matched.ext_index).cloned() else {
            return ExtAttempt::NotRetired(ExtNotRetiredReason::Trap {
                cause: ExceptionCause::IllegalInstruction,
                tval: self.illegal_word_tval(instruction),
                extra: super::TrapExtra::default(),
                wrote_ram: false,
                needs_full_flush: false,
                vs_dirty: false,
            });
        };
        let desc = ext.descriptor();

        // Centralized `mstatus.VS == Off` gate for VectorVs modules and `mstateen0.C`/`hstateen0.C`/`sstateen0.C`
        // gate for Custom extensions before any callback or side effect (ADR-0005 §2.2.5, Smstateen 1.0, H 1.0).
        let trap_cause = if desc.tracks_vs() && !self.state.csr.vector_state_enabled() {
            Some(ExceptionCause::IllegalInstruction)
        } else if self.debug_word.is_none()
            && matches!(desc.class, crate::ext::ExtensionClass::Custom)
        {
            match self.state.csr.check_custom_state_access(
                self.state.privilege,
                self.state.virtualized,
                0,
            ) {
                Ok(()) => None,
                Err(crate::csr::CsrError::VirtualInstruction(_)) => {
                    Some(ExceptionCause::VirtualInstruction)
                }
                Err(_) => Some(ExceptionCause::IllegalInstruction),
            }
        } else {
            None
        };
        if let Some(cause) = trap_cause {
            let illegal_tval = if instruction_length == 2 {
                u64::from(instruction)
            } else {
                self.illegal_word_tval(instruction)
            };
            return ExtAttempt::NotRetired(ExtNotRetiredReason::Trap {
                cause,
                tval: illegal_tval,
                extra: super::TrapExtra::default(),
                wrote_ram: false,
                needs_full_flush: false,
                vs_dirty: false,
            });
        }

        // Debug Mode program-buffer eligibility (ADR-0005 §2.2.6):
        // Default excludes control transfers, PC-dependent, privilege-changing, guest-only
        // extensions, and ElementResumable/FaultOnlyFirst ops.
        if self.debug_word.is_some()
            && (!desc.program_buffer_eligible
                || matched.claim.kind != InstructionKind::RegisterCsrData
                || matched.claim.atomicity != ExecutionAtomicity::AtomicInstruction)
        {
            return ExtAttempt::NotRetired(ExtNotRetiredReason::Trap {
                cause: ExceptionCause::IllegalInstruction,
                tval: self.illegal_word_tval(instruction),
                extra: super::TrapExtra::default(),
                wrote_ram: false,
                needs_full_flush: false,
                vs_dirty: false,
            });
        }

        let max_paging = self.max_paging_mode;
        let configured_hypervisor = self.state.csr.hypervisor();
        let walk_hypervisor = configured_hypervisor
            && (self.state.csr.hgatp() >> 60) != 0
            && (self.state.virtualized || self.state.effective_data_virtualized());
        let max_walk_transactions =
            max_paging.max_walk_transactions_for_hypervisor(walk_hypervisor);
        let declared_data_budget = desc
            .budget
            .data_side_transactions_for_paging_and_hypervisor(max_paging, walk_hypervisor)
            .unwrap_or(u64::MAX);
        let bounded_turn_limit = (registry.route() == CompositionRoute::Bounded).then(|| {
            bounded_turn_transaction_limit_for_composition_with_paging_and_hypervisor(
                self.isa,
                max_paging,
                configured_hypervisor,
                Some(registry.as_ref()),
            )
        });
        let fetch_tx_worst_case = worst_case_fetch_transactions_for_paging_and_hypervisor(
            self.isa,
            max_paging,
            walk_hypervisor,
        );

        let old_pc = self.state.pc;
        let old_branch_taken = self.state.branch_taken;
        let old_instruction_length = self.state.instruction_length;
        let old_mstatus = self.state.csr.mstatus();
        let old_vsstatus = self.state.csr.vsstatus();
        let old_fcsr = self.state.fcsr.read();
        let ext_state_in_place_undo = self.ext_states[matched.ext_index].supports_in_place_undo();

        self.state.pc = pc_before;
        self.state.branch_taken = false;
        self.state.instruction_length = instruction_length;
        if self.observation_demand {
            self.observed_before_ext = Some((
                matched.ext_index,
                self.ext_states[matched.ext_index].clone_box(),
            ));
            self.state.csr.begin_observation(true);
            self.state.csr.begin_fp_csr_observation(true);
            self.state.fpr.begin_observation(true);
        }
        if ext_state_in_place_undo {
            self.ext_states[matched.ext_index].begin_undo();
        }

        let ext_instr = ExtensionInstruction {
            raw: instruction,
            length: matched.claim.length,
            claim_index: matched.claim_index,
        };

        let (
            exec_result,
            gpr_destinations,
            wrote_ram,
            needs_full_flush,
            memory_denied,
            latched_unknown,
            latched_failure,
            latched_trap,
            staged_effects,
            delegated_outcome,
        ) = {
            let mut host = HartExtensionHost {
                core: self,
                memory,
                ext_index: matched.ext_index,
                ext_state_in_place_undo,
                ext_state_mutated: false,
                fallback_ext_snapshot: None,
                old_pc,
                old_branch_taken,
                old_instruction_length,
                old_mstatus,
                old_vsstatus,
                old_fcsr,
                saved_gprs: UndoRegStack::new(),
                saved_fpr_mask: 0,
                saved_fprs: UndoRegStack::new(),
                atomicity: matched.claim.atomicity,
                pc_before,
                instruction,
                instruction_length,
                declared_data_budget,
                bounded_turn_limit,
                fetch_tx_worst_case,
                max_walk_transactions,
                element_data_translations_used: 0,
                element_data_transactions_used: 0,
                committed_resumable_elements: 0,
                data_translations_used: 0,
                data_transactions_used: 0,
                gpr_destinations: 0,
                wrote_ram: false,
                needs_full_flush: false,
                latched_memory_denied: false,
                issued_non_reversible_read: false,
                pending_stores: Vec::new(),
                committed_rollbacks: Vec::new(),
                staged_memory_effects: Vec::new(),
                latched_unknown_completion: None,
                latched_simulator_failure: None,
                latched_trap: None,
                executed_cbo: false,
                delegated_outcome: None,
            };
            let mut res = if let Some(lowered) = registry.lower_fast_matched(matched, instruction) {
                lowered.apply(&mut host);
                Ok(ExtensionExecOutcome::default())
            } else {
                ext.execute(ext_instr, &mut host)
            };

            if host.latched_memory_denied {
                host.pending_stores.clear();
                host.staged_memory_effects.clear();
                host.rollback_non_ext_state();
                host.rollback_ext_state();
                host.core.observed_before_ext = None;
                (
                    res,
                    0,
                    false,
                    false,
                    true,
                    None,
                    None,
                    None,
                    Vec::new(),
                    None,
                )
            } else if let Some(delegated) = host.delegated_outcome.take() {
                // CBO already trapped or failed; preserve latched/handler-returned
                // UnknownCompletion / SimulatorFailure precedence over the delegated trap.
                if host.latched_unknown_completion.is_none()
                    && host.latched_simulator_failure.is_none()
                {
                    match &res {
                        Err(ExtensionExecError::UnknownCompletion(msg)) => {
                            let _ = host.latch_unknown(msg.clone());
                        }
                        Err(ExtensionExecError::SimulatorFailure(msg)) => {
                            let _ = host.latch_failure(msg.clone());
                        }
                        _ => {}
                    }
                }
                host.rollback_ext_state();
                let final_delegated = if host.latched_unknown_completion.is_some()
                    || host.latched_simulator_failure.is_some()
                {
                    host.needs_full_flush = true;
                    host.rollback_non_ext_state();
                    None
                } else {
                    if host.gpr_destinations != 0 {
                        host.saved_gprs.restore_gprs(&mut host.core.state.regs);
                    }
                    Some(delegated)
                };
                (
                    res,
                    0,
                    false,
                    host.needs_full_flush,
                    false,
                    host.latched_unknown_completion.take(),
                    host.latched_simulator_failure.take(),
                    None,
                    Vec::new(),
                    final_delegated,
                )
            } else {
                // Hart-latched unknown completion, simulator failure, and architectural host faults
                // take strict precedence over whatever the extension handler returned (ADR-0005 §2.1.6, §2.2.2).
                if host.latched_unknown_completion.is_none()
                    && host.latched_simulator_failure.is_none()
                {
                    if host.executed_cbo {
                        match &res {
                            Err(ExtensionExecError::UnknownCompletion(msg)) => {
                                let _ = host.latch_unknown(msg.clone());
                            }
                            Err(ExtensionExecError::SimulatorFailure(msg)) => {
                                let _ = host.latch_failure(msg.clone());
                            }
                            Err(ExtensionExecError::Trap { .. })
                            | Err(ExtensionExecError::ResumableTrap { .. }) => {
                                let _ = host.latch_failure(
                                    "extension trapped after committed cache-block operation"
                                        .to_string(),
                                );
                            }
                            Ok(_) if host.latched_trap.is_some() => {
                                let _ = host.latch_failure(
                                    "extension trapped after committed cache-block operation"
                                        .to_string(),
                                );
                            }
                            Ok(_) => {}
                        }
                    }
                    if host.issued_non_reversible_read {
                        if let Err(ExtensionExecError::UnknownCompletion(ref msg)) = res {
                            let _ = host.latch_unknown(msg.clone());
                        } else if matches!(res, Err(ExtensionExecError::Trap { .. }))
                            || host.latched_trap.is_some()
                        {
                            let _ = host.latch_failure(
                                "extension trapped after issuing a non-reversible device read"
                                    .to_string(),
                            );
                        }
                    }
                    if host.latched_unknown_completion.is_none()
                        && host.latched_simulator_failure.is_none()
                    {
                        if let Ok(ref outcome) = res {
                            if outcome.in_progress {
                                if !host.is_resumable_atomicity() || host.core.debug_word.is_some()
                                {
                                    let _ = host.latch_failure(
                                        "InstructionInProgress is only valid for ElementResumable/FaultOnlyFirst in guest mode"
                                            .to_string(),
                                    );
                                } else if host.bounded_turn_limit.is_none() {
                                    let _ = host.latch_failure(
                                        "InstructionInProgress is forbidden on UnboundedNative composition route"
                                            .to_string(),
                                    );
                                } else if host.committed_resumable_elements == 0 {
                                    let _ = host.latch_failure(
                                        "InstructionInProgress requires at least one committed resumable element"
                                            .to_string(),
                                    );
                                } else if host.core.state.branch_taken
                                    || host.core.state.pc != pc_before
                                {
                                    let _ = host.latch_failure(
                                        "InstructionInProgress must leave PC unchanged".to_string(),
                                    );
                                }
                            }
                        } else if matches!(res, Err(ExtensionExecError::ResumableTrap { .. }))
                            && (host.atomicity != ExecutionAtomicity::ElementResumable
                                || host.core.debug_word.is_some())
                        {
                            let _ = host.latch_failure(
                                "ResumableTrap is only valid for ElementResumable in guest mode"
                                    .to_string(),
                            );
                        }
                    }
                    if host.latched_unknown_completion.is_none()
                        && host.latched_simulator_failure.is_none()
                    {
                        if host.latched_trap.is_none() && res.is_ok() {
                            if let Err(commit_err) = host.commit_pending_stores() {
                                res = Err(commit_err);
                                host.staged_memory_effects.clear();
                                if !host.committed_rollbacks.is_empty()
                                    && host.latched_unknown_completion.is_none()
                                    && host.latched_simulator_failure.is_none()
                                {
                                    if let Err(rb_err) = host.rollback_committed() {
                                        res = Err(rb_err);
                                    }
                                }
                            }
                        } else {
                            host.pending_stores.clear();
                            host.staged_memory_effects.clear();
                            if !host.committed_rollbacks.is_empty() {
                                // Handler failed or a host architectural fault was latched after an
                                // earlier committed store: roll back the uncommitted element before
                                // entering any guest trap.
                                if let Err(rb_err) = host.rollback_committed() {
                                    res = Err(rb_err);
                                }
                            }
                        }
                    }
                }

                if host.latched_unknown_completion.is_some()
                    || host.latched_simulator_failure.is_some()
                {
                    if host.executed_cbo {
                        host.needs_full_flush = true;
                    }
                    host.rollback_non_ext_state();
                    host.rollback_ext_state();
                } else if matches!(res, Err(ExtensionExecError::ResumableTrap { .. })) {
                    host.rollback_non_ext_state();
                    host.commit_ext_state();
                } else if host.latched_trap.is_some() || res.is_err() {
                    host.rollback_non_ext_state();
                    host.rollback_ext_state();
                } else {
                    host.commit_ext_state();
                }

                (
                    res,
                    host.gpr_destinations,
                    host.wrote_ram,
                    host.needs_full_flush,
                    false,
                    host.latched_unknown_completion,
                    host.latched_simulator_failure,
                    host.latched_trap,
                    host.staged_memory_effects,
                    None,
                )
            }
        };

        if memory_denied {
            return ExtAttempt::NotRetired(ExtNotRetiredReason::MemoryDenied);
        }

        if let Some(outcome) = delegated_outcome {
            return ExtAttempt::NotRetired(ExtNotRetiredReason::DelegatedOutcome(outcome));
        }

        if let Some(msg) = latched_unknown {
            return ExtAttempt::NotRetired(ExtNotRetiredReason::UnknownCompletion {
                msg,
                wrote_ram,
                needs_full_flush,
            });
        }
        if let Some((kind, msg)) = latched_failure {
            return ExtAttempt::NotRetired(ExtNotRetiredReason::SimulatorFailure {
                kind,
                msg,
                wrote_ram,
                needs_full_flush,
            });
        }
        if let Err(ExtensionExecError::ResumableTrap {
            cause,
            tval,
            vs_dirty,
        }) = exec_result
        {
            let (final_cause, final_tval, final_extra) = if let Some((lc, lt, le)) = latched_trap {
                (lc, lt, le)
            } else {
                let resolved_tval = match (cause, tval) {
                    (ExceptionCause::IllegalInstruction, None) => {
                        if instruction_length == 2 {
                            u64::from(instruction)
                        } else {
                            self.illegal_word_tval(instruction)
                        }
                    }
                    (_, Some(v)) => v,
                    (_, None) => 0,
                };
                (cause, resolved_tval, super::TrapExtra::default())
            };
            return ExtAttempt::NotRetired(ExtNotRetiredReason::Trap {
                cause: final_cause,
                tval: final_tval,
                extra: final_extra,
                wrote_ram,
                needs_full_flush,
                vs_dirty: desc.tracks_vs() && vs_dirty,
            });
        }
        if let Some((cause, tval, extra)) = latched_trap {
            // Rollback has already succeeded; caller enters the guest trap cleanly so
            // `self.state` is never mutated into a trap handler on rollback failure.
            return ExtAttempt::NotRetired(ExtNotRetiredReason::Trap {
                cause,
                tval,
                extra,
                wrote_ram,
                needs_full_flush,
                vs_dirty: false,
            });
        }

        let exec_outcome = match exec_result {
            Ok(outcome) => outcome,
            Err(ExtensionExecError::Trap { cause, tval }) => {
                let resolved_tval = match (cause, tval) {
                    (ExceptionCause::IllegalInstruction, None) => {
                        if instruction_length == 2 {
                            u64::from(instruction)
                        } else {
                            self.illegal_word_tval(instruction)
                        }
                    }
                    (_, Some(v)) => v,
                    (_, None) => 0,
                };
                return ExtAttempt::NotRetired(ExtNotRetiredReason::Trap {
                    cause,
                    tval: resolved_tval,
                    extra: super::TrapExtra::default(),
                    wrote_ram,
                    needs_full_flush,
                    vs_dirty: false,
                });
            }
            Err(ExtensionExecError::ResumableTrap { .. }) => {
                unreachable!("ResumableTrap handled above")
            }
            Err(ExtensionExecError::SimulatorFailure(msg)) => {
                return ExtAttempt::NotRetired(ExtNotRetiredReason::SimulatorFailure {
                    kind: SimulatorFailureKind::Invariant,
                    msg,
                    wrote_ram,
                    needs_full_flush,
                });
            }
            Err(ExtensionExecError::UnknownCompletion(msg)) => {
                return ExtAttempt::NotRetired(ExtNotRetiredReason::UnknownCompletion {
                    msg,
                    wrote_ram,
                    needs_full_flush,
                });
            }
        };

        if let Some(journal) = &self.memory_journal {
            journal.borrow_mut().extend(staged_effects);
        }

        self.record_observed_ext_csr_deltas();
        self.state.csr.apply_side_effects_for(
            exec_outcome.side_effects,
            desc.tracks_xs(),
            desc.tracks_vs(),
        );
        if desc.tracks_xs() {
            self.sync_extension_xs();
        }
        self.state.regs[0] = 0;

        if exec_outcome.in_progress {
            let invalidate_fast_cache =
                self.state.csr.take_fast_cache_invalidation() || needs_full_flush;
            let invalidate_tlb = needs_full_flush;
            return ExtAttempt::NotRetired(ExtNotRetiredReason::InProgress {
                instruction_length,
                invalidate_fast_cache,
                invalidate_tlb,
                gpr_destinations,
            });
        }

        let next_pc = if self.state.branch_taken {
            self.state.pc
        } else {
            self.state.pc.wrapping_add(u64::from(instruction_length))
        };

        let invalidate_fast_cache =
            self.state.csr.take_fast_cache_invalidation() || needs_full_flush;
        let invalidate_tlb = needs_full_flush;
        ExtAttempt::Retired {
            next_pc,
            branch_taken: self.state.branch_taken,
            instruction_length,
            wrote_ram,
            invalidate_fast_cache,
            invalidate_tlb,
            translation_epoch_changed: exec_outcome.side_effects.translation_epoch_changed,
            gpr_destinations,
        }
    }

    pub(super) fn execute_extension_instruction(
        &mut self,
        matched: MatchedExtension,
        pc_before: u64,
        instruction: u32,
        instruction_length: u8,
    ) -> StepOutcome {
        match self.attempt_extension(
            matched,
            pc_before,
            instruction,
            instruction_length,
            HostMemory::Port,
        ) {
            ExtAttempt::Retired {
                next_pc,
                instruction_length,
                invalidate_fast_cache,
                invalidate_tlb,
                gpr_destinations,
                ..
            } => {
                let outcome = self.finalize_single_step_retirement(SingleStepRetirePlan {
                    pc_before,
                    instruction,
                    instruction_length,
                    gpr_destinations,
                    explicit_minstret_write: false,
                    explicit_mcycle_write: false,
                    pre_mcountinhibit: self.state.csr.mcountinhibit(),
                    invalidate_fast_cache,
                    tlb_invalidation: if invalidate_tlb {
                        SingleStepTlbInvalidation::All
                    } else {
                        SingleStepTlbInvalidation::None
                    },
                    is_lr: false,
                    allow_wfi_wait: false,
                    staged: None,
                });
                if let StepOutcome::InstructionRetired(ref retired) = outcome {
                    debug_assert_eq!(retired.next_pc, next_pc);
                }
                outcome
            }
            ExtAttempt::NotRetired(reason) => match reason {
                ExtNotRetiredReason::DelegatedOutcome(outcome) => outcome,
                ExtNotRetiredReason::InProgress {
                    instruction_length,
                    invalidate_fast_cache,
                    invalidate_tlb,
                    gpr_destinations,
                } => {
                    let minstret = self.state.csr.minstret_value();
                    self.state.csr.increment_mcycle();
                    let privilege = self.state.privilege;
                    self.gpr_destinations = gpr_destinations;

                    if invalidate_fast_cache {
                        self.invalidate_fast_cache();
                    }
                    if invalidate_tlb {
                        self.invalidate_tlb();
                    }

                    StepOutcome::InstructionInProgress(InstructionInProgress {
                        pc: pc_before,
                        instruction,
                        instruction_length,
                        privilege,
                        minstret,
                    })
                }
                ExtNotRetiredReason::Trap {
                    cause,
                    tval,
                    extra,
                    wrote_ram,
                    needs_full_flush,
                    vs_dirty,
                } => {
                    self.record_observed_ext_csr_deltas();
                    if vs_dirty && self.state.csr.vector_state_enabled() {
                        if self.observation_demand {
                            self.state.csr.ensure_observation(true);
                        }
                        self.state.csr.mark_vs_dirty();
                        self.state.csr.sync_xs_sd();
                    }
                    self.sync_extension_xs();
                    if wrote_ram || needs_full_flush {
                        self.invalidate_fast_cache();
                        self.invalidate_tlb();
                    }
                    self.enter_trap_with_extra(
                        Trap::Exception(cause),
                        pc_before,
                        tval,
                        extra,
                        Some(instruction),
                    )
                }
                ExtNotRetiredReason::SimulatorFailure {
                    kind,
                    msg,
                    wrote_ram,
                    needs_full_flush,
                } => {
                    if wrote_ram || needs_full_flush {
                        self.invalidate_fast_cache();
                        self.invalidate_tlb();
                    }
                    self.simulator_failure(pc_before, kind, msg)
                }
                ExtNotRetiredReason::UnknownCompletion {
                    msg,
                    wrote_ram,
                    needs_full_flush,
                } => {
                    if wrote_ram || needs_full_flush {
                        self.invalidate_fast_cache();
                        self.invalidate_tlb();
                    }
                    self.unresolved_physical_failure(pc_before, msg)
                }
                ExtNotRetiredReason::MemoryDenied => {
                    unreachable!("HostMemory::Port never latches MemoryDenied")
                }
            },
        }
    }
}

#[cfg(test)]
#[path = "ext_exec_tests.rs"]
mod tests;
