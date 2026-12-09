//! Single-source architectural execution for pluggable ISA extensions (ADR-0005 §2.2, §2.4).
//!
//! Extension instructions run inside the Hart's staged transition boundary under ADR-0001 and
//! ADR-0002: GPR/FPR/CSR/extension state mutations are staged and discarded atomically on trap,
//! memory accesses traverse Sv39 translation and `PhysicalDataAccess` with runtime transaction
//! budget enforcement, implicit PTE A/D updates persist on late data faults, multi-chunk stores
//! use snapshot/rollback, unknown completions latch sticky quarantine, and Debug Mode program
//! buffers enforce `debug_forbidden`-equivalent exclusions with zero guest retirement records.

use super::observation::MemoryEffect;
use super::trap::{ExceptionCause, Trap};
use super::{
    translation, CoreState, InstructionRetired, PrivilegeMode, RiscvCore, SimulatorFailureKind,
    StepOutcome,
};
use crate::ext::oracle::{bounded_turn_transaction_limit, worst_case_fetch_transactions};
use crate::ext::{
    CompositionRoute, ExtensionExecError, ExtensionHost, ExtensionInstruction, ExtensionState,
    ExtensionStoreChunk, InstructionKind, InstructionLength, MatchedExtension,
};
use crate::machine::IsaProfile;
use crate::memory::MemoryError;
use crate::physical::{PhysicalAccessError, PhysicalRequest, PhysicalWidth};

struct HartExtensionHost<'a> {
    core: &'a mut RiscvCore,
    staged: &'a mut CoreState,
    ext_index: usize,
    pc_before: u64,
    instruction: u32,
    declared_data_budget: u64,
    bounded_turn_limit: Option<u64>,
    fetch_tx_worst_case: u64,
    data_translations_used: u64,
    data_transactions_used: u64,
    gpr_destination: Option<u8>,
    wrote_ram: bool,
    early_outcome: Option<StepOutcome>,
}

impl<'a> HartExtensionHost<'a> {
    fn check_budget(
        &self,
        add_translations: u64,
        add_transactions: u64,
    ) -> Result<(), ExtensionExecError> {
        let next_tr = self
            .data_translations_used
            .checked_add(add_translations)
            .ok_or_else(|| {
                ExtensionExecError::SimulatorFailure(
                    "extension data translation counter overflow".to_string(),
                )
            })?;
        let next_tx = self
            .data_transactions_used
            .checked_add(add_transactions)
            .ok_or_else(|| {
                ExtensionExecError::SimulatorFailure(
                    "extension data transaction counter overflow".to_string(),
                )
            })?;
        let data_used = next_tr
            .checked_mul(5)
            .and_then(|w| w.checked_add(next_tx))
            .ok_or_else(|| {
                ExtensionExecError::SimulatorFailure(
                    "extension transaction budget arithmetic overflow".to_string(),
                )
            })?;
        if data_used > self.declared_data_budget {
            return Err(ExtensionExecError::SimulatorFailure(format!(
                "extension exceeded declared data transaction budget ({data_used} > {})",
                self.declared_data_budget
            )));
        }
        if let Some(limit) = self.bounded_turn_limit {
            let total = self.fetch_tx_worst_case.saturating_add(data_used);
            if total > limit {
                return Err(ExtensionExecError::SimulatorFailure(format!(
                    "extension exceeded bounded per-turn transaction limit ({total} > {limit})"
                )));
            }
        }
        Ok(())
    }

    fn charge_translation(&mut self) -> Result<(), ExtensionExecError> {
        self.check_budget(1, 0)?;
        self.data_translations_used += 1;
        Ok(())
    }

    fn charge_transaction(&mut self) -> Result<(), ExtensionExecError> {
        self.check_budget(0, 1)?;
        self.data_transactions_used += 1;
        Ok(())
    }

    fn translate_data(
        &mut self,
        vaddr: u64,
        kind: translation::AccessKind,
    ) -> Result<u64, ExtensionExecError> {
        self.charge_translation()?;
        match self
            .core
            .translate_address(vaddr, kind, self.pc_before, Some(self.instruction))
        {
            Ok(paddr) => Ok(paddr),
            Err(outcome) => {
                self.early_outcome = Some(outcome);
                Err(ExtensionExecError::SimulatorFailure(
                    "early translation outcome captured".to_string(),
                ))
            }
        }
    }

    fn issued_address(
        &self,
        paddr: u64,
        fault: ExceptionCause,
        vaddr: u64,
    ) -> Result<u64, ExtensionExecError> {
        paddr
            .checked_sub(self.core.base_addr)
            .ok_or(ExtensionExecError::Trap {
                cause: fault,
                tval: Some(vaddr),
            })
    }

    fn map_physical_error(
        err: PhysicalAccessError,
        fault: ExceptionCause,
        vaddr: u64,
    ) -> ExtensionExecError {
        match err {
            PhysicalAccessError::TargetRejected(_) => ExtensionExecError::Trap {
                cause: fault,
                tval: Some(vaddr),
            },
            PhysicalAccessError::BackendFailure(failure) => {
                ExtensionExecError::SimulatorFailure(failure.context)
            }
            PhysicalAccessError::Protocol(err) => {
                ExtensionExecError::SimulatorFailure(err.to_string())
            }
            PhysicalAccessError::UnknownCompletion(unknown) => {
                ExtensionExecError::UnknownCompletion(unknown.context)
            }
        }
    }

    fn map_memory_error(err: MemoryError, fault: ExceptionCause, vaddr: u64) -> ExtensionExecError {
        match err {
            MemoryError::Backend(msg) | MemoryError::Protocol(msg) => {
                ExtensionExecError::SimulatorFailure(msg)
            }
            MemoryError::Unknown(msg) => ExtensionExecError::UnknownCompletion(msg),
            _ => ExtensionExecError::Trap {
                cause: fault,
                tval: Some(vaddr),
            },
        }
    }

    fn raw_read(
        &mut self,
        vaddr: u64,
        paddr: u64,
        width: PhysicalWidth,
        record_journal: bool,
    ) -> Result<[u8; 8], ExtensionExecError> {
        self.charge_transaction()?;
        let fault = ExceptionCause::LoadAccessFault;
        let issued = self.issued_address(paddr, fault, vaddr)?;

        let bytes = if let Some(access) = self.core.data_access.clone() {
            let mut port = access.lock().map_err(|_| {
                ExtensionExecError::SimulatorFailure(
                    "failed to lock physical data access".to_string(),
                )
            })?;
            let request = PhysicalRequest::data_read(issued, width).map_err(|err| {
                ExtensionExecError::SimulatorFailure(format!(
                    "malformed extension read request: {err}"
                ))
            })?;
            let resp = port
                .access(request)
                .map_err(|err| Self::map_physical_error(err, fault, vaddr))?;
            let raw = resp.read_bytes().ok_or_else(|| {
                ExtensionExecError::SimulatorFailure(
                    "extension read returned non-data response".to_string(),
                )
            })?;
            let mut out = [0u8; 8];
            out[..raw.len()].copy_from_slice(raw);
            out
        } else {
            let mem = self.core.data_mem.lock().map_err(|_| {
                ExtensionExecError::SimulatorFailure("failed to lock data memory".to_string())
            })?;
            let mut out = [0u8; 8];
            match width {
                PhysicalWidth::Byte => {
                    out[0] = mem
                        .read_byte(issued)
                        .map_err(|err| Self::map_memory_error(err, fault, vaddr))?;
                }
                PhysicalWidth::Halfword => {
                    let v = mem
                        .read_half(issued)
                        .map_err(|err| Self::map_memory_error(err, fault, vaddr))?;
                    out[..2].copy_from_slice(&v.to_le_bytes());
                }
                PhysicalWidth::Word => {
                    let v = mem
                        .read_word(issued)
                        .map_err(|err| Self::map_memory_error(err, fault, vaddr))?;
                    out[..4].copy_from_slice(&v.to_le_bytes());
                }
                PhysicalWidth::Doubleword => {
                    let v = mem
                        .read_dword(issued)
                        .map_err(|err| Self::map_memory_error(err, fault, vaddr))?;
                    out.copy_from_slice(&v.to_le_bytes());
                }
            }
            out
        };

        if record_journal {
            if let Some(journal) = &self.core.memory_journal {
                journal.borrow_mut().push(MemoryEffect {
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
        let issued = self.issued_address(paddr, fault, vaddr)?;
        let n = width.bytes();
        let mut padded = [0u8; 8];
        padded[..n].copy_from_slice(&bytes[..n]);

        if let Some(access) = self.core.data_access.clone() {
            let mut port = access.lock().map_err(|_| {
                ExtensionExecError::SimulatorFailure(
                    "failed to lock physical data access".to_string(),
                )
            })?;
            let request =
                PhysicalRequest::data_write(issued, width, &padded[..n]).map_err(|err| {
                    ExtensionExecError::SimulatorFailure(format!(
                        "malformed extension write request: {err}"
                    ))
                })?;
            let resp = port
                .access(request)
                .map_err(|err| Self::map_physical_error(err, fault, vaddr))?;
            if !resp.is_write_acknowledgement() {
                return Err(ExtensionExecError::SimulatorFailure(
                    "extension write returned non-acknowledgement response".to_string(),
                ));
            }
        } else {
            let mut mem = self.core.data_mem.lock().map_err(|_| {
                ExtensionExecError::SimulatorFailure("failed to lock data memory".to_string())
            })?;
            match width {
                PhysicalWidth::Byte => mem
                    .write_byte(issued, padded[0])
                    .map_err(|err| Self::map_memory_error(err, fault, vaddr))?,
                PhysicalWidth::Halfword => mem
                    .write_half(issued, u16::from_le_bytes(padded[..2].try_into().unwrap()))
                    .map_err(|err| Self::map_memory_error(err, fault, vaddr))?,
                PhysicalWidth::Word => mem
                    .write_word(issued, u32::from_le_bytes(padded[..4].try_into().unwrap()))
                    .map_err(|err| Self::map_memory_error(err, fault, vaddr))?,
                PhysicalWidth::Doubleword => mem
                    .write_dword(issued, u64::from_le_bytes(padded))
                    .map_err(|err| Self::map_memory_error(err, fault, vaddr))?,
            }
        }

        Ok((issued, padded))
    }
}

impl ExtensionHost for HartExtensionHost<'_> {
    fn pc(&self) -> u64 {
        self.pc_before
    }

    fn privilege(&self) -> PrivilegeMode {
        self.staged.privilege
    }

    fn isa(&self) -> IsaProfile {
        self.core.isa
    }

    fn in_debug_program_buffer(&self) -> bool {
        self.core.debug_word.is_some()
    }

    fn read_gpr(&self, index: u8) -> u64 {
        let idx = (index & 0x1f) as usize;
        if idx == 0 {
            0
        } else {
            self.staged.regs[idx]
        }
    }

    fn write_gpr(&mut self, index: u8, value: u64) {
        let idx = (index & 0x1f) as usize;
        if idx != 0 {
            self.staged.regs[idx] = value;
            self.gpr_destination = Some(idx as u8);
        }
    }

    fn set_next_pc(&mut self, target: u64) -> Result<(), ExtensionExecError> {
        if self.core.debug_word.is_some() {
            return Err(ExtensionExecError::illegal_instruction());
        }
        if target & (self.core.isa.ialign_bytes() - 1) != 0 {
            return Err(ExtensionExecError::Trap {
                cause: ExceptionCause::InstructionAddressMisaligned,
                tval: Some(target),
            });
        }
        self.staged.pc = target;
        self.staged.branch_taken = true;
        Ok(())
    }

    fn state(&self) -> &dyn ExtensionState {
        self.staged.csr.ext_state(self.ext_index)
    }

    fn state_mut(&mut self) -> &mut dyn ExtensionState {
        self.staged.csr.ext_state_mut(self.ext_index)
    }

    fn load(&mut self, vaddr: u64, width: PhysicalWidth) -> Result<[u8; 8], ExtensionExecError> {
        if !vaddr.is_multiple_of(width.bytes() as u64) {
            return Err(ExtensionExecError::Trap {
                cause: ExceptionCause::LoadAddressMisaligned,
                tval: Some(vaddr),
            });
        }
        let paddr = self.translate_data(vaddr, translation::AccessKind::Load)?;
        self.raw_read(vaddr, paddr, width, true)
    }

    fn store(
        &mut self,
        vaddr: u64,
        width: PhysicalWidth,
        bytes: &[u8],
    ) -> Result<(), ExtensionExecError> {
        if !vaddr.is_multiple_of(width.bytes() as u64) {
            return Err(ExtensionExecError::Trap {
                cause: ExceptionCause::StoreAddressMisaligned,
                tval: Some(vaddr),
            });
        }
        let paddr = self.translate_data(vaddr, translation::AccessKind::Store)?;
        let (issued, padded) = self.raw_write(vaddr, paddr, width, bytes)?;
        self.wrote_ram = true;
        if let Some(journal) = &self.core.memory_journal {
            journal.borrow_mut().push(MemoryEffect {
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

    fn store_multi_chunk(
        &mut self,
        chunks: &[ExtensionStoreChunk],
    ) -> Result<(), ExtensionExecError> {
        if chunks.is_empty() {
            return Ok(());
        }

        // Phase 1: alignment + translation for all chunks (preserves Sv39 PTE A/D updates on late fault).
        let mut translated = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            if !chunk.vaddr.is_multiple_of(chunk.width.bytes() as u64) {
                return Err(ExtensionExecError::Trap {
                    cause: ExceptionCause::StoreAddressMisaligned,
                    tval: Some(chunk.vaddr),
                });
            }
            let paddr = self.translate_data(chunk.vaddr, translation::AccessKind::Store)?;
            translated.push((chunk, paddr));
        }

        // Phase 2: snapshot original bytes before mutating backing storage.
        let mut snapshots = Vec::with_capacity(chunks.len());
        for &(chunk, paddr) in &translated {
            let orig = self.raw_read(chunk.vaddr, paddr, chunk.width, false)?;
            snapshots.push(orig);
        }

        // Phase 3: write chunks with atomic rollback on late TargetRejected.
        let mut staged_effects = Vec::with_capacity(chunks.len());
        for (i, &(chunk, paddr)) in translated.iter().enumerate() {
            match self.raw_write(chunk.vaddr, paddr, chunk.width, &chunk.bytes) {
                Ok((issued, padded)) => {
                    staged_effects.push(MemoryEffect {
                        guest_address: chunk.vaddr,
                        issued_address: Some(issued),
                        width: chunk.width,
                        read: None,
                        write: Some(padded),
                        atomic: None,
                        implicit: false,
                    });
                }
                Err(ExtensionExecError::UnknownCompletion(msg)) => {
                    return Err(ExtensionExecError::UnknownCompletion(msg));
                }
                Err(ExtensionExecError::Trap { cause, tval }) => {
                    // Roll back previously written chunks 0..i in reverse order.
                    for j in (0..i).rev() {
                        let (prev_chunk, prev_paddr) = translated[j];
                        match self.raw_write(
                            prev_chunk.vaddr,
                            prev_paddr,
                            prev_chunk.width,
                            &snapshots[j],
                        ) {
                            Ok(_) => {}
                            Err(ExtensionExecError::UnknownCompletion(msg)) => {
                                return Err(ExtensionExecError::UnknownCompletion(msg));
                            }
                            Err(other) => {
                                return Err(ExtensionExecError::SimulatorFailure(format!(
                                    "multi-chunk extension store rollback failed at chunk {j}: {other:?}"
                                )));
                            }
                        }
                    }
                    // Restoration succeeded: emit zero explicit staged write observations and trap.
                    return Err(ExtensionExecError::Trap { cause, tval });
                }
                Err(other) => return Err(other),
            }
        }

        // Phase 4: all chunks committed -> publish memory effects.
        self.wrote_ram = true;
        if let Some(journal) = &self.core.memory_journal {
            journal.borrow_mut().extend(staged_effects);
        }
        Ok(())
    }
}

impl RiscvCore {
    pub(super) fn execute_extension_instruction(
        &mut self,
        matched: MatchedExtension,
        pc_before: u64,
        instruction: u32,
        instruction_length: u8,
    ) -> StepOutcome {
        let Some(registry) = self.extensions.clone() else {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                self.illegal_word_tval(instruction),
                Some(instruction),
            );
        };
        let ext = registry.extensions()[matched.ext_index].clone();
        let desc = ext.descriptor();

        // Debug Mode program-buffer eligibility (ADR-0005 §2.2.4):
        // Default excludes control transfers, PC-dependent, privilege-changing, and guest-only extensions.
        if self.debug_word.is_some()
            && (!desc.program_buffer_eligible
                || matched.claim.kind != InstructionKind::RegisterCsrData)
        {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                self.illegal_word_tval(instruction),
                Some(instruction),
            );
        }

        let declared_data_budget = desc.budget.data_side_transactions().unwrap_or(u64::MAX);
        let bounded_turn_limit = (registry.route() == CompositionRoute::Bounded)
            .then(|| bounded_turn_transaction_limit(self.isa));
        let fetch_tx_worst_case = worst_case_fetch_transactions(self.isa);

        let mut staged = self.state.clone();
        staged.instruction_length = instruction_length;
        if self.observation_demand {
            staged.csr.begin_observation(true);
            staged.csr.begin_fp_csr_observation(true);
            staged.fpr.begin_observation(true);
        }

        let ext_instr = ExtensionInstruction {
            raw: instruction,
            length: if instruction_length == 2 {
                InstructionLength::Len16
            } else {
                InstructionLength::Len32
            },
            claim_index: matched.claim_index,
        };

        let (exec_result, gpr_destination, wrote_ram, early_outcome) = {
            let mut host = HartExtensionHost {
                core: self,
                staged: &mut staged,
                ext_index: matched.ext_index,
                pc_before,
                instruction,
                declared_data_budget,
                bounded_turn_limit,
                fetch_tx_worst_case,
                data_translations_used: 0,
                data_transactions_used: 0,
                gpr_destination: None,
                wrote_ram: false,
                early_outcome: None,
            };
            let res = ext.execute(ext_instr, &mut host);
            (
                res,
                host.gpr_destination,
                host.wrote_ram,
                host.early_outcome,
            )
        };

        if let Some(outcome) = early_outcome {
            // Translation already entered its trap or simulator failure; staged state is discarded.
            return outcome;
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
                return self.enter_trap(
                    Trap::Exception(cause),
                    pc_before,
                    resolved_tval,
                    Some(instruction),
                );
            }
            Err(ExtensionExecError::SimulatorFailure(msg)) => {
                return self.simulator_failure(pc_before, SimulatorFailureKind::Invariant, msg);
            }
            Err(ExtensionExecError::UnknownCompletion(msg)) => {
                return self.unresolved_physical_failure(pc_before, msg);
            }
        };

        staged.csr.apply_side_effects(exec_outcome.side_effects);
        staged.csr.sync_xs_sd();
        if !staged.branch_taken {
            staged.pc = staged.pc.wrapping_add(u64::from(instruction_length));
        }
        staged.regs[0] = 0;

        let debugging = self.debug_word.is_some();
        let minstret = if debugging {
            staged.csr.minstret_value()
        } else {
            staged.csr.increment_minstret()
        };
        if !debugging {
            staged.csr.increment_mcycle();
        }
        let invalidate_fast = staged.csr.take_fast_cache_invalidation() || wrote_ram;
        let privilege = self.state.privilege;
        let next_privilege = staged.privilege;
        let next_pc = staged.pc;
        self.gpr_destination = gpr_destination;
        self.state = staged;

        if invalidate_fast {
            self.invalidate_fast_cache();
        }
        if wrote_ram {
            self.invalidate_tlb();
        }

        StepOutcome::InstructionRetired(InstructionRetired {
            pc: pc_before,
            next_pc,
            instruction,
            instruction_length,
            privilege,
            next_privilege,
            minstret,
            explicit_minstret_write: false,
        })
    }
}
