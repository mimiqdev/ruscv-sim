//! RVA23 scalar memory extensions (`Zicbom`/`Zicboz`, `Zicclsm`) on [`RiscvCore`].

use super::observation::MemoryEffect;
use super::trap::{ExceptionCause, Trap};
use super::{translation, InstructionRetired, RiscvCore, SimulatorFailureKind, StepOutcome};
use crate::decode::{DecodedInstruction, Opcode};
use crate::fpu::Fpr;
use crate::isa::rva23::CboOp;
use crate::memory::{contains_range, MemoryError};
use crate::physical::{PhysicalAccessError, PhysicalRequest, PhysicalWidth};

impl RiscvCore {
    fn largest_aligned_width(issued: u64, rem: usize) -> PhysicalWidth {
        if rem >= 8 && issued.is_multiple_of(8) {
            PhysicalWidth::Doubleword
        } else if rem >= 4 && issued.is_multiple_of(4) {
            PhysicalWidth::Word
        } else if rem >= 2 && issued.is_multiple_of(2) {
            PhysicalWidth::Halfword
        } else {
            PhysicalWidth::Byte
        }
    }

    fn map_physical_error(
        &mut self,
        err: PhysicalAccessError,
        fault: ExceptionCause,
        pc_before: u64,
        tval: u64,
        instruction: u32,
    ) -> StepOutcome {
        match err {
            PhysicalAccessError::TargetRejected(_) => {
                self.enter_trap(Trap::Exception(fault), pc_before, tval, Some(instruction))
            }
            PhysicalAccessError::BackendFailure(failure) => self.simulator_failure(
                pc_before,
                SimulatorFailureKind::HostBackend,
                failure.context,
            ),
            PhysicalAccessError::Protocol(err) => self.simulator_failure(
                pc_before,
                SimulatorFailureKind::HostBackend,
                err.to_string(),
            ),
            PhysicalAccessError::UnknownCompletion(unknown) => {
                self.unresolved_physical_failure(pc_before, unknown.context)
            }
        }
    }

    fn map_memory_error(
        &mut self,
        err: MemoryError,
        fault: ExceptionCause,
        pc_before: u64,
        tval: u64,
        instruction: u32,
    ) -> StepOutcome {
        match err {
            MemoryError::Backend(msg) | MemoryError::Protocol(msg) => {
                self.simulator_failure(pc_before, SimulatorFailureKind::HostBackend, msg)
            }
            MemoryError::Unknown(msg) => self.unresolved_physical_failure(pc_before, msg),
            _ => self.enter_trap(Trap::Exception(fault), pc_before, tval, Some(instruction)),
        }
    }

    fn check_ram_span(
        &mut self,
        window: (u64, usize),
        span: (u64, u64, usize),
        fault: ExceptionCause,
        pc_before: u64,
        instruction: u32,
    ) -> Result<(), StepOutcome> {
        let (ram_base, ram_size) = window;
        let (va, pa, len) = span;
        if contains_range(ram_base, ram_size, pa, len) {
            return Ok(());
        }
        let bad_off = (0..len)
            .find(|&o| !contains_range(ram_base, ram_size, pa.wrapping_add(o as u64), 1))
            .unwrap_or(0);
        Err(self.enter_trap(
            Trap::Exception(fault),
            pc_before,
            va.wrapping_add(bad_off as u64),
            Some(instruction),
        ))
    }

    fn begin_rva23_observation(&mut self) {
        if self.observation_demand {
            self.state.csr.begin_observation(true);
            self.state.csr.begin_fp_csr_observation(true);
            self.state.fpr.begin_observation(true);
        }
    }

    fn finish_rva23_retire(
        &mut self,
        pc_before: u64,
        instruction: u32,
        instruction_length: u8,
        gpr_destination: Option<u8>,
    ) -> StepOutcome {
        let debugging = self.debug_word.is_some();
        self.state.instruction_length = instruction_length;
        self.state.pc = self.state.pc.wrapping_add(u64::from(instruction_length));
        self.state.regs[0] = 0;
        let minstret = if debugging {
            self.state.csr.minstret_value()
        } else {
            self.state.csr.increment_minstret()
        };
        if !debugging {
            self.state.csr.increment_mcycle();
        }
        self.gpr_destinations = gpr_destination.filter(|&d| d != 0).map_or(0, |d| 1u32 << d);
        let privilege = self.state.privilege;
        StepOutcome::InstructionRetired(InstructionRetired {
            pc: pc_before,
            next_pc: self.state.pc,
            instruction,
            instruction_length,
            privilege,
            next_privilege: privilege,
            minstret,
            explicit_minstret_write: false,
        })
    }

    /// Executes a cache-block management/zeroing instruction (`cbo.{inval,clean,flush,zero}`)
    /// dispatched by the built-in `ZicbomExtension` module.
    ///
    /// Returns `Ok(())` when the operation succeeds without advancing `pc` or `minstret`
    /// (leaving retirement to `execute_extension_instruction` so the caller's exact
    /// `instruction_length` and post-call error precedence are preserved), or `Err(outcome)`
    /// on a trap or simulator failure.
    pub(super) fn execute_cbo_op_raw(
        &mut self,
        cbo_op: CboOp,
        va: u64,
        pc_before: u64,
        instruction: u32,
    ) -> Result<(), StepOutcome> {
        let illegal = |core: &mut Self| {
            Err(core.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                core.illegal_word_tval(instruction),
                Some(instruction),
            ))
        };

        // CMO 1.0 §2.5.1: only `cbo.zero` requires write permission and sets PTE D;
        // `cbo.{clean,flush,inval}` require read or write permission and leave PTE D unchanged.
        let (allowed, require_write) = match cbo_op {
            CboOp::Zero => (self.state.csr.cbo_zero_allowed(), true),
            CboOp::Clean | CboOp::Flush => (self.state.csr.cbo_clean_flush_allowed(), false),
            CboOp::Inval => (self.state.csr.cbo_inval_mode().is_some(), false),
        };
        if !allowed {
            return illegal(self);
        }

        let block_va = va & !63u64;
        let block_pa =
            self.translate_cbo_address(va, block_va, require_write, pc_before, Some(instruction))?;

        let ram_window = self.ram_window.or(self.physical_storage_alignment);
        if let Some((ram_base, ram_size)) = ram_window {
            if !contains_range(ram_base, ram_size, block_pa, 64) {
                return Err(self.enter_trap(
                    Trap::Exception(ExceptionCause::StoreAccessFault),
                    pc_before,
                    va,
                    Some(instruction),
                ));
            }
        }

        if cbo_op == CboOp::Zero {
            let pre_store_gen = self.begin_hart_store_tlb_tracking(Some((true, block_va, 64)));
            let mut writes_issued: u64 = 0;
            if let Some(access) = self.data_access.clone() {
                let Ok(mut port) = access.lock() else {
                    return Err(self.simulator_failure(
                        pc_before,
                        SimulatorFailureKind::HostBackend,
                        "failed to lock physical data access",
                    ));
                };
                // ADR-0002/0004: always emit 8 naturally aligned 8-byte writes regardless of `ram_base`.
                let zeros = [0u8; 8];
                for off in (0..64usize).step_by(8) {
                    let Some(issued) = block_pa
                        .wrapping_add(off as u64)
                        .checked_sub(self.base_addr)
                    else {
                        return Err(self.enter_trap(
                            Trap::Exception(ExceptionCause::StoreAccessFault),
                            pc_before,
                            va,
                            Some(instruction),
                        ));
                    };
                    let request = match PhysicalRequest::data_write(
                        issued,
                        PhysicalWidth::Doubleword,
                        &zeros,
                    ) {
                        Ok(req) => req,
                        Err(err) => {
                            return Err(self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::Invariant,
                                format!("malformed cbo.zero write request: {err}"),
                            ));
                        }
                    };
                    match port.access(request) {
                        Ok(resp) if resp.is_write_acknowledgement() => {
                            writes_issued += 1;
                            if let Some(journal) = &self.memory_journal {
                                journal.borrow_mut().push(MemoryEffect {
                                    guest_address: block_va.wrapping_add(off as u64),
                                    issued_address: Some(issued),
                                    width: PhysicalWidth::Doubleword,
                                    read: None,
                                    write: Some([0u8; 8]),
                                    atomic: None,
                                    implicit: false,
                                });
                            }
                        }
                        Ok(_) => {
                            return Err(self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                "cbo.zero write returned non-acknowledgement response",
                            ));
                        }
                        Err(err) => {
                            return Err(self.map_physical_error(
                                err,
                                ExceptionCause::StoreAccessFault,
                                pc_before,
                                va,
                                instruction,
                            ));
                        }
                    }
                }
            } else {
                let data_mem = self.data_mem.clone();
                let Ok(mut mem) = data_mem.lock() else {
                    return Err(self.simulator_failure(
                        pc_before,
                        SimulatorFailureKind::HostBackend,
                        "failed to lock data memory",
                    ));
                };
                for off in (0..64u64).step_by(8) {
                    let Some(issued) = block_pa.wrapping_add(off).checked_sub(self.base_addr)
                    else {
                        drop(mem);
                        return Err(self.enter_trap(
                            Trap::Exception(ExceptionCause::StoreAccessFault),
                            pc_before,
                            va,
                            Some(instruction),
                        ));
                    };
                    if let Err(err) = mem.write_dword(issued, 0) {
                        drop(mem);
                        return Err(self.map_memory_error(
                            err,
                            ExceptionCause::StoreAccessFault,
                            pc_before,
                            va,
                            instruction,
                        ));
                    }
                }
            }
            self.finish_hart_multi_store_tlb_tracking(
                pre_store_gen,
                block_pa,
                64,
                None,
                writes_issued,
            );
            // On the native RAM route, `finish_hart_multi_store_tlb_tracking`
            // already checked `block_pa..block_pa + 64` against cached code
            // pages (invalidating on SMC and advancing `ram_write_gen` on
            // non-code pages). Only legacy/non-TLB routes need an unconditional
            // invalidation here.
            if pre_store_gen.is_none() {
                self.invalidate_fast_cache();
            }
        } else if ram_window.is_none() {
            if let Some(access) = self.data_access.clone() {
                let Ok(mut port) = access.lock() else {
                    return Err(self.simulator_failure(
                        pc_before,
                        SimulatorFailureKind::HostBackend,
                        "failed to lock physical data access",
                    ));
                };
                for probe_off in [0u64, 63u64] {
                    let Some(issued) = block_pa.wrapping_add(probe_off).checked_sub(self.base_addr)
                    else {
                        return Err(self.enter_trap(
                            Trap::Exception(ExceptionCause::StoreAccessFault),
                            pc_before,
                            va,
                            Some(instruction),
                        ));
                    };
                    let request = match PhysicalRequest::data_read(issued, PhysicalWidth::Byte) {
                        Ok(req) => req,
                        Err(err) => {
                            return Err(self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::Invariant,
                                format!("malformed cbo probe request: {err}"),
                            ));
                        }
                    };
                    if let Err(err) = port.access(request) {
                        return Err(self.map_physical_error(
                            err,
                            ExceptionCause::StoreAccessFault,
                            pc_before,
                            va,
                            instruction,
                        ));
                    }
                }
            }
        }

        Ok(())
    }

    /// Executes one `Zicclsm` misaligned scalar integer or FP load/store.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_misaligned_scalar(
        &mut self,
        decoded: &DecodedInstruction,
        is_store: bool,
        va: u64,
        width: usize,
        pc_before: u64,
        instruction: u32,
        instruction_length: u8,
    ) -> StepOutcome {
        let (access_fault, kind) = if is_store {
            (
                ExceptionCause::StoreAccessFault,
                translation::AccessKind::Store,
            )
        } else {
            (
                ExceptionCause::LoadAccessFault,
                translation::AccessKind::Load,
            )
        };

        let first_len = width.min(4096 - (va & 0xFFF) as usize);
        let second_len = width - first_len;
        let va1 = va.wrapping_add(first_len as u64);

        let pa0 = match self.translate_address(va, first_len, kind, pc_before, Some(instruction)) {
            Ok(pa) => pa,
            Err(outcome) => return outcome,
        };
        let pa1 = if second_len > 0 {
            match self.translate_address(va1, second_len, kind, pc_before, Some(instruction)) {
                Ok(pa) => Some(pa),
                Err(outcome) => return outcome,
            }
        } else {
            None
        };

        if let Some(window) = self.ram_window.or(self.physical_storage_alignment) {
            if let Err(outcome) = self.check_ram_span(
                window,
                (va, pa0, first_len),
                access_fault,
                pc_before,
                instruction,
            ) {
                return outcome;
            }
            if let Some(pa1) = pa1 {
                if let Err(outcome) = self.check_ram_span(
                    window,
                    (va1, pa1, second_len),
                    access_fault,
                    pc_before,
                    instruction,
                ) {
                    return outcome;
                }
            }
        }

        let spans: [(u64, u64, usize); 2] =
            [(va, pa0, first_len), (va1, pa1.unwrap_or(0), second_len)];
        let mut buf = [0u8; 8];

        if is_store {
            let rs2 = decoded.rs2.unwrap_or(0) as usize;
            let funct3 = decoded.funct3.map(|f| f as u8).unwrap_or(0);
            match decoded.opcode {
                Opcode::Store => buf.copy_from_slice(&self.state.regs[rs2].to_le_bytes()),
                Opcode::StoreFp => match funct3 {
                    1 => buf[..2].copy_from_slice(&self.state.fpr.read_raw_u16(rs2).to_le_bytes()),
                    2 => buf[..4].copy_from_slice(&self.state.fpr.read_raw_u32(rs2).to_le_bytes()),
                    3 => buf.copy_from_slice(&self.state.fpr.read(rs2).bits().to_le_bytes()),
                    _ => {
                        return self.enter_trap(
                            Trap::Exception(ExceptionCause::IllegalInstruction),
                            pc_before,
                            self.illegal_word_tval(instruction),
                            Some(instruction),
                        );
                    }
                },
                _ => unreachable!("misaligned scalar checked above"),
            }

            let pre_store_gen = self.begin_hart_store_tlb_tracking(Some((true, va, width as u64)));
            let mut writes_issued: u64 = 0;

            if let Some(access) = self.data_access.clone() {
                let mut chunks: [(u64, u64, PhysicalWidth, usize); 8] =
                    [(0, 0, PhysicalWidth::Byte, 0); 8];
                let mut chunk_count = 0usize;
                let mut buf_pos = 0usize;
                for &(span_va, span_pa, span_len) in &spans {
                    let mut off = 0usize;
                    while off < span_len {
                        let chunk_va = span_va.wrapping_add(off as u64);
                        let Some(issued) =
                            span_pa.wrapping_add(off as u64).checked_sub(self.base_addr)
                        else {
                            return self.enter_trap(
                                Trap::Exception(access_fault),
                                pc_before,
                                chunk_va,
                                Some(instruction),
                            );
                        };
                        let chunk_w = Self::largest_aligned_width(issued, span_len - off);
                        let wbytes = chunk_w.bytes();
                        chunks[chunk_count] = (chunk_va, issued, chunk_w, buf_pos);
                        chunk_count += 1;
                        off += wbytes;
                        buf_pos += wbytes;
                    }
                }

                let Ok(mut port) = access.lock() else {
                    return self.simulator_failure(
                        pc_before,
                        SimulatorFailureKind::HostBackend,
                        "failed to lock physical data access",
                    );
                };

                // On TLM/custom ports, snapshot original bytes via pure reads before mutating
                // chunk 0, stage journal effects until all chunks succeed, and roll back on
                // late target rejection (failing the simulator if restoration fails, ADR-0002 §5).
                let mut orig = [[0u8; 8]; 8];
                let tlm_multi_chunk = self.native_ram_tlb.is_none() && chunk_count > 1;
                if tlm_multi_chunk {
                    for (idx, &(chunk_va, issued, chunk_w, _)) in
                        chunks[..chunk_count].iter().enumerate()
                    {
                        let wbytes = chunk_w.bytes();
                        let read_req = match PhysicalRequest::data_read(issued, chunk_w) {
                            Ok(req) => req,
                            Err(err) => {
                                return self.simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::Invariant,
                                    format!("malformed misaligned store snapshot request: {err}"),
                                );
                            }
                        };
                        match port.access(read_req) {
                            Ok(resp) => {
                                let Some(bytes) = resp.read_bytes() else {
                                    return self.simulator_failure(
                                        pc_before,
                                        SimulatorFailureKind::HostBackend,
                                        "misaligned store snapshot returned no read completion",
                                    );
                                };
                                if bytes.len() != wbytes {
                                    return self.simulator_failure(
                                        pc_before,
                                        SimulatorFailureKind::HostBackend,
                                        format!(
                                            "misaligned store snapshot returned {} bytes, expected {wbytes}",
                                            bytes.len()
                                        ),
                                    );
                                }
                                orig[idx][..wbytes].copy_from_slice(bytes);
                            }
                            Err(err) => {
                                return self.map_physical_error(
                                    err,
                                    access_fault,
                                    pc_before,
                                    chunk_va,
                                    instruction,
                                );
                            }
                        }
                    }
                }

                const NO_EFFECT: Option<MemoryEffect> = None;
                let mut staged_effects = [NO_EFFECT; 8];
                let observe_journal = self.memory_journal.is_some();

                for idx in 0..chunk_count {
                    let (chunk_va, issued, chunk_w, bpos) = chunks[idx];
                    let wbytes = chunk_w.bytes();
                    let slice = &buf[bpos..bpos + wbytes];
                    let request = match PhysicalRequest::data_write(issued, chunk_w, slice) {
                        Ok(req) => req,
                        Err(err) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::Invariant,
                                format!("malformed misaligned store request: {err}"),
                            );
                        }
                    };
                    match port.access(request) {
                        Ok(resp) if resp.is_write_acknowledgement() => {
                            writes_issued += 1;
                            if observe_journal {
                                let mut wbuf = [0u8; 8];
                                wbuf[..wbytes].copy_from_slice(slice);
                                staged_effects[idx] = Some(MemoryEffect {
                                    guest_address: chunk_va,
                                    issued_address: Some(issued),
                                    width: chunk_w,
                                    read: None,
                                    write: Some(wbuf),
                                    atomic: None,
                                    implicit: false,
                                });
                            }
                        }
                        Ok(_) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                "misaligned store returned non-acknowledgement response",
                            );
                        }
                        Err(PhysicalAccessError::TargetRejected(_)) => {
                            if tlm_multi_chunk {
                                for prev in (0..idx).rev() {
                                    let (_, prev_issued, prev_w, _) = chunks[prev];
                                    let prev_bytes = prev_w.bytes();
                                    let rb_req = match PhysicalRequest::data_write(
                                        prev_issued,
                                        prev_w,
                                        &orig[prev][..prev_bytes],
                                    ) {
                                        Ok(req) => req,
                                        Err(err) => {
                                            return self.simulator_failure(
                                                pc_before,
                                                SimulatorFailureKind::Invariant,
                                                format!(
                                                    "malformed misaligned store rollback request: {err}"
                                                ),
                                            );
                                        }
                                    };
                                    match port.access(rb_req) {
                                        Ok(resp) if resp.is_write_acknowledgement() => {}
                                        Ok(_) => {
                                            return self.simulator_failure(
                                                pc_before,
                                                SimulatorFailureKind::HostBackend,
                                                "misaligned store rollback returned non-acknowledgement response",
                                            );
                                        }
                                        Err(PhysicalAccessError::TargetRejected(rejected)) => {
                                            return self.simulator_failure(
                                                pc_before,
                                                SimulatorFailureKind::HostBackend,
                                                format!(
                                                    "misaligned store rollback rejected by target at {prev_issued:#018x}: {}",
                                                    rejected.context
                                                ),
                                            );
                                        }
                                        Err(err) => {
                                            return self.map_physical_error(
                                                err,
                                                access_fault,
                                                pc_before,
                                                chunk_va,
                                                instruction,
                                            );
                                        }
                                    }
                                }
                            }
                            return self.enter_trap(
                                Trap::Exception(access_fault),
                                pc_before,
                                chunk_va,
                                Some(instruction),
                            );
                        }
                        Err(err) => {
                            return self.map_physical_error(
                                err,
                                access_fault,
                                pc_before,
                                chunk_va,
                                instruction,
                            );
                        }
                    }
                }

                if let Some(journal) = &self.memory_journal {
                    let mut entries = journal.borrow_mut();
                    for effect in staged_effects.into_iter().take(chunk_count).flatten() {
                        entries.push(effect);
                    }
                }
            } else {
                let data_mem = self.data_mem.clone();
                let Ok(mut mem) = data_mem.lock() else {
                    return self.simulator_failure(
                        pc_before,
                        SimulatorFailureKind::HostBackend,
                        "failed to lock data memory",
                    );
                };
                let mut buf_pos = 0usize;
                for &(span_va, span_pa, span_len) in &spans {
                    for off in 0..span_len {
                        let chunk_va = span_va.wrapping_add(off as u64);
                        let Some(issued) =
                            span_pa.wrapping_add(off as u64).checked_sub(self.base_addr)
                        else {
                            drop(mem);
                            return self.enter_trap(
                                Trap::Exception(access_fault),
                                pc_before,
                                chunk_va,
                                Some(instruction),
                            );
                        };
                        if let Err(err) = mem.write_byte(issued, buf[buf_pos]) {
                            drop(mem);
                            return self.map_memory_error(
                                err,
                                access_fault,
                                pc_before,
                                chunk_va,
                                instruction,
                            );
                        }
                        buf_pos += 1;
                    }
                }
            }

            self.finish_hart_multi_store_tlb_tracking(
                pre_store_gen,
                pa0,
                first_len,
                pa1.map(|p| (p, second_len)),
                writes_issued,
            );
            self.begin_rva23_observation();
            return self.finish_rva23_retire(pc_before, instruction, instruction_length, None);
        }

        // Misaligned scalar load path.
        if let Some(access) = self.data_access.clone() {
            let Ok(mut port) = access.lock() else {
                return self.simulator_failure(
                    pc_before,
                    SimulatorFailureKind::HostBackend,
                    "failed to lock physical data access",
                );
            };
            let mut buf_pos = 0usize;
            for &(span_va, span_pa, span_len) in &spans {
                let mut off = 0usize;
                while off < span_len {
                    let chunk_va = span_va.wrapping_add(off as u64);
                    let Some(issued) = span_pa.wrapping_add(off as u64).checked_sub(self.base_addr)
                    else {
                        return self.enter_trap(
                            Trap::Exception(access_fault),
                            pc_before,
                            chunk_va,
                            Some(instruction),
                        );
                    };
                    let chunk_w = Self::largest_aligned_width(issued, span_len - off);
                    let wbytes = chunk_w.bytes();
                    let request = match PhysicalRequest::data_read(issued, chunk_w) {
                        Ok(req) => req,
                        Err(err) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::Invariant,
                                format!("malformed misaligned load request: {err}"),
                            );
                        }
                    };
                    match port.access(request) {
                        Ok(resp) => {
                            let Some(bytes) = resp.read_bytes() else {
                                return self.simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::HostBackend,
                                    "misaligned load returned no read completion",
                                );
                            };
                            if bytes.len() != wbytes {
                                return self.simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::HostBackend,
                                    format!(
                                        "misaligned load returned {} bytes, expected {wbytes}",
                                        bytes.len()
                                    ),
                                );
                            }
                            buf[buf_pos..buf_pos + wbytes].copy_from_slice(bytes);
                            if let Some(journal) = &self.memory_journal {
                                let mut rbuf = [0u8; 8];
                                rbuf[..wbytes].copy_from_slice(bytes);
                                journal.borrow_mut().push(MemoryEffect {
                                    guest_address: chunk_va,
                                    issued_address: Some(issued),
                                    width: chunk_w,
                                    read: Some(rbuf),
                                    write: None,
                                    atomic: None,
                                    implicit: false,
                                });
                            }
                        }
                        Err(err) => {
                            return self.map_physical_error(
                                err,
                                access_fault,
                                pc_before,
                                chunk_va,
                                instruction,
                            );
                        }
                    }
                    off += wbytes;
                    buf_pos += wbytes;
                }
            }
        } else {
            let data_mem = self.data_mem.clone();
            let Ok(mem) = data_mem.lock() else {
                return self.simulator_failure(
                    pc_before,
                    SimulatorFailureKind::HostBackend,
                    "failed to lock data memory",
                );
            };
            let mut buf_pos = 0usize;
            for &(span_va, span_pa, span_len) in &spans {
                for off in 0..span_len {
                    let chunk_va = span_va.wrapping_add(off as u64);
                    let Some(issued) = span_pa.wrapping_add(off as u64).checked_sub(self.base_addr)
                    else {
                        drop(mem);
                        return self.enter_trap(
                            Trap::Exception(access_fault),
                            pc_before,
                            chunk_va,
                            Some(instruction),
                        );
                    };
                    match mem.read_byte(issued) {
                        Ok(byte) => buf[buf_pos] = byte,
                        Err(err) => {
                            drop(mem);
                            return self.map_memory_error(
                                err,
                                access_fault,
                                pc_before,
                                chunk_va,
                                instruction,
                            );
                        }
                    }
                    buf_pos += 1;
                }
            }
        }

        let rd = decoded.rd.unwrap_or(0);
        let funct3 = decoded.funct3.map(|f| f as u8).unwrap_or(0);
        let destination = match decoded.opcode {
            Opcode::Load => {
                let value = match funct3 {
                    1 => i16::from_le_bytes([buf[0], buf[1]]) as i64 as u64,
                    5 => u16::from_le_bytes([buf[0], buf[1]]) as u64,
                    2 => i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as i64 as u64,
                    6 => u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as u64,
                    3 => u64::from_le_bytes(buf),
                    _ => {
                        return self.enter_trap(
                            Trap::Exception(ExceptionCause::IllegalInstruction),
                            pc_before,
                            self.illegal_word_tval(instruction),
                            Some(instruction),
                        );
                    }
                };
                self.begin_rva23_observation();
                self.state.regs[rd as usize] = value;
                Some(rd)
            }
            Opcode::LoadFp => {
                if !matches!(funct3, 1..=3) {
                    return self.enter_trap(
                        Trap::Exception(ExceptionCause::IllegalInstruction),
                        pc_before,
                        self.illegal_word_tval(instruction),
                        Some(instruction),
                    );
                }
                self.begin_rva23_observation();
                match funct3 {
                    1 => self
                        .state
                        .fpr
                        .write_u16(rd as usize, u16::from_le_bytes([buf[0], buf[1]])),
                    2 => self.state.fpr.write_u32(
                        rd as usize,
                        u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
                    ),
                    3 => self
                        .state
                        .fpr
                        .write(rd as usize, Fpr::from_bits(u64::from_le_bytes(buf))),
                    _ => unreachable!(),
                }
                self.state.mark_fs_dirty();
                None
            }
            _ => unreachable!("misaligned scalar checked above"),
        };

        self.finish_rva23_retire(pc_before, instruction, instruction_length, destination)
    }
}
