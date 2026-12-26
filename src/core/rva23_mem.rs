//! RVA23 scalar memory extensions (`Zicbom`/`Zicboz`, `Zicclsm`) on [`RiscvCore`].

use super::observation::MemoryEffect;
use super::translation::TranslationContext;
use super::trap::{ExceptionCause, Trap, TrapExtra};
use super::{
    translation, RiscvCore, SimulatorFailureKind, SingleStepRetirePlan, SingleStepTlbInvalidation,
    StepOutcome,
};
use crate::decode::{DecodedInstruction, Opcode};
use crate::fpu::Fpr;
use crate::isa::rva23::CboOp;
use crate::memory::{contains_range, MemoryError};
use crate::physical::{PhysicalAccessError, PhysicalRequest, PhysicalWidth};

#[derive(Clone, Copy)]
pub(super) enum MisalignedTarget {
    IntLoad { rd: u8, width: usize, signed: bool },
    IntStore { rs2: u8 },
    FpLoad { rd: u8, funct3: u8 },
    FpStore { rs2: u8, funct3: u8 },
}

impl MisalignedTarget {
    fn is_store(self) -> bool {
        matches!(self, Self::IntStore { .. } | Self::FpStore { .. })
    }
}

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

    pub(super) fn map_physical_error_with_extra(
        &mut self,
        err: PhysicalAccessError,
        fault: ExceptionCause,
        pc_before: u64,
        tval: u64,
        extra: TrapExtra,
        instruction: u32,
    ) -> StepOutcome {
        match err {
            PhysicalAccessError::TargetRejected(_) => self.enter_trap_with_extra(
                Trap::Exception(fault),
                pc_before,
                tval,
                extra,
                Some(instruction),
            ),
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

    fn map_physical_error(
        &mut self,
        err: PhysicalAccessError,
        fault: ExceptionCause,
        pc_before: u64,
        tval: u64,
        instruction: u32,
    ) -> StepOutcome {
        self.map_physical_error_with_extra(
            err,
            fault,
            pc_before,
            tval,
            TrapExtra::default(),
            instruction,
        )
    }

    pub(super) fn map_memory_error_with_extra(
        &mut self,
        err: MemoryError,
        fault: ExceptionCause,
        pc_before: u64,
        tval: u64,
        extra: TrapExtra,
        instruction: u32,
    ) -> StepOutcome {
        match err {
            MemoryError::Backend(msg) | MemoryError::Protocol(msg) => {
                self.simulator_failure(pc_before, SimulatorFailureKind::HostBackend, msg)
            }
            MemoryError::Unknown(msg) => self.unresolved_physical_failure(pc_before, msg),
            _ => self.enter_trap_with_extra(
                Trap::Exception(fault),
                pc_before,
                tval,
                extra,
                Some(instruction),
            ),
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
        self.map_memory_error_with_extra(
            err,
            fault,
            pc_before,
            tval,
            TrapExtra::default(),
            instruction,
        )
    }

    pub(super) fn check_ram_span_with_extra(
        &mut self,
        window: (u64, usize),
        span: (u64, u64, usize),
        fault: ExceptionCause,
        pc_before: u64,
        extra: TrapExtra,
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
        Err(self.enter_trap_with_extra(
            Trap::Exception(fault),
            pc_before,
            va.wrapping_add(bad_off as u64),
            extra,
            Some(instruction),
        ))
    }

    pub(super) fn begin_rva23_observation(&mut self) {
        if self.observation_demand {
            self.state.csr.begin_observation(true);
            self.state.csr.begin_fp_csr_observation(true);
            self.state.fpr.begin_observation(true);
        }
    }

    pub(super) fn finish_rva23_retire(
        &mut self,
        pc_before: u64,
        instruction: u32,
        instruction_length: u8,
        gpr_destination: Option<u8>,
    ) -> StepOutcome {
        self.finalize_single_step_retirement(SingleStepRetirePlan {
            pc_before,
            instruction,
            instruction_length,
            gpr_destinations: Self::gpr_destination_mask(gpr_destination),
            explicit_minstret_write: false,
            explicit_mcycle_write: false,
            pre_mcountinhibit: self.state.csr.mcountinhibit(),
            invalidate_fast_cache: false,
            tlb_invalidation: SingleStepTlbInvalidation::None,
            is_lr: false,
            allow_wfi_wait: false,
            staged: None,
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
        // CMO 1.0 §2.5.1 & Hypervisor §18.6: only `cbo.zero` requires write permission and sets
        // PTE D; `cbo.{clean,flush,inval}` require read or write permission and leave PTE D unchanged.
        let check = match cbo_op {
            CboOp::Zero => self.state.csr.check_cbo_zero(0),
            CboOp::Clean | CboOp::Flush => self.state.csr.check_cbo_clean_flush(0),
            CboOp::Inval => self.state.csr.check_cbo_inval(0).map(|_| ()),
        };
        if let Err(err) = check {
            let cause = match err {
                crate::csr::CsrError::VirtualInstruction(_) => ExceptionCause::VirtualInstruction,
                _ => ExceptionCause::IllegalInstruction,
            };
            return Err(self.enter_trap(
                Trap::Exception(cause),
                pc_before,
                self.illegal_word_tval(instruction),
                Some(instruction),
            ));
        }
        let require_write = cbo_op == CboOp::Zero;

        let va = self.state.mask_data_address(va);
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
        let funct3 = decoded.funct3.map(|f| f as u8).unwrap_or(0);
        let target = if is_store {
            let rs2 = decoded.rs2.unwrap_or(0);
            match decoded.opcode {
                Opcode::Store => MisalignedTarget::IntStore { rs2 },
                Opcode::StoreFp => {
                    if !matches!(funct3, 1..=3) {
                        return self.enter_trap(
                            Trap::Exception(ExceptionCause::IllegalInstruction),
                            pc_before,
                            self.illegal_word_tval(instruction),
                            Some(instruction),
                        );
                    }
                    MisalignedTarget::FpStore { rs2, funct3 }
                }
                _ => unreachable!("misaligned scalar checked above"),
            }
        } else {
            let rd = decoded.rd.unwrap_or(0);
            match decoded.opcode {
                Opcode::Load => {
                    let signed = matches!(funct3, 1 | 2);
                    if !matches!(funct3, 1 | 2 | 3 | 5 | 6) {
                        return self.enter_trap(
                            Trap::Exception(ExceptionCause::IllegalInstruction),
                            pc_before,
                            self.illegal_word_tval(instruction),
                            Some(instruction),
                        );
                    }
                    MisalignedTarget::IntLoad { rd, width, signed }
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
                    MisalignedTarget::FpLoad { rd, funct3 }
                }
                _ => unreachable!("misaligned scalar checked above"),
            }
        };
        let kind = if is_store {
            translation::AccessKind::Store
        } else {
            translation::AccessKind::Load
        };
        let ctx = self.standard_translation_context(kind);
        self.execute_misaligned_with_context(
            ctx,
            false,
            target,
            va,
            width,
            pc_before,
            instruction,
            instruction_length,
        )
    }

    /// Executes one `Zicclsm` misaligned load/store (scalar or hypervisor
    /// `hlv.*`/`hlvx.*`/`hsv.*`) under explicit `TranslationContext`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_misaligned_with_context(
        &mut self,
        ctx: TranslationContext,
        mask_as_hlv: bool,
        target: MisalignedTarget,
        va: u64,
        width: usize,
        pc_before: u64,
        instruction: u32,
        instruction_length: u8,
    ) -> StepOutcome {
        let is_store = target.is_store();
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
        let extra = TrapExtra {
            tval2: 0,
            tinst: 0,
            force_gva: ctx.force_gva,
        };

        let first_len = width.min(4096 - (va & 0xFFF) as usize);
        let second_len = width - first_len;
        let va1_raw = va.wrapping_add(first_len as u64);
        let va1 = if ctx.is_hlvx {
            va1_raw
        } else if mask_as_hlv {
            self.state.mask_hypervisor_data_address(va1_raw)
        } else {
            self.state.mask_data_address(va1_raw)
        };
        let phys_check = if ctx.is_hlvx {
            translation::PhysicalCheckMode::ReadAndExecute
        } else {
            translation::PhysicalCheckMode::Standard
        };

        let pa0 = match self.translate_address_with_context(
            ctx,
            va,
            first_len,
            kind,
            phys_check,
            pc_before,
            Some(instruction),
        ) {
            Ok(pa) => pa,
            Err(outcome) => return outcome,
        };
        let pa1 = if second_len > 0 {
            match self.translate_address_with_context(
                ctx,
                va1,
                second_len,
                kind,
                phys_check,
                pc_before,
                Some(instruction),
            ) {
                Ok(pa) => Some(pa),
                Err(outcome) => return outcome,
            }
        } else {
            None
        };

        if let Some(window) = self.ram_window.or(self.physical_storage_alignment) {
            if let Err(outcome) = self.check_ram_span_with_extra(
                window,
                (va, pa0, first_len),
                access_fault,
                pc_before,
                extra,
                instruction,
            ) {
                return outcome;
            }
            if let Some(pa1) = pa1 {
                if let Err(outcome) = self.check_ram_span_with_extra(
                    window,
                    (va1, pa1, second_len),
                    access_fault,
                    pc_before,
                    extra,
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
            match target {
                MisalignedTarget::IntStore { rs2, .. } => {
                    buf.copy_from_slice(&self.state.regs[rs2 as usize].to_le_bytes());
                }
                MisalignedTarget::FpStore { rs2, funct3 } => match funct3 {
                    1 => buf[..2]
                        .copy_from_slice(&self.state.fpr.read_raw_u16(rs2 as usize).to_le_bytes()),
                    2 => buf[..4]
                        .copy_from_slice(&self.state.fpr.read_raw_u32(rs2 as usize).to_le_bytes()),
                    3 => {
                        buf.copy_from_slice(&self.state.fpr.read(rs2 as usize).bits().to_le_bytes())
                    }
                    _ => unreachable!(),
                },
                MisalignedTarget::IntLoad { .. } | MisalignedTarget::FpLoad { .. } => {
                    unreachable!()
                }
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
                            return self.enter_trap_with_extra(
                                Trap::Exception(access_fault),
                                pc_before,
                                chunk_va,
                                extra,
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
                                return self.map_physical_error_with_extra(
                                    err,
                                    access_fault,
                                    pc_before,
                                    chunk_va,
                                    extra,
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
                                            return self.map_physical_error_with_extra(
                                                err,
                                                access_fault,
                                                pc_before,
                                                chunk_va,
                                                extra,
                                                instruction,
                                            );
                                        }
                                    }
                                }
                            }
                            return self.enter_trap_with_extra(
                                Trap::Exception(access_fault),
                                pc_before,
                                chunk_va,
                                extra,
                                Some(instruction),
                            );
                        }
                        Err(err) => {
                            return self.map_physical_error_with_extra(
                                err,
                                access_fault,
                                pc_before,
                                chunk_va,
                                extra,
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
                let mut resolved = [(0u64, 0u64, 0u8); 8];
                let mut count = 0usize;
                for &(span_va, span_pa, span_len) in &spans {
                    for off in 0..span_len {
                        let chunk_va = span_va.wrapping_add(off as u64);
                        let Some(issued) =
                            span_pa.wrapping_add(off as u64).checked_sub(self.base_addr)
                        else {
                            drop(mem);
                            return self.enter_trap_with_extra(
                                Trap::Exception(access_fault),
                                pc_before,
                                chunk_va,
                                extra,
                                Some(instruction),
                            );
                        };
                        let orig = match mem.read_byte(issued) {
                            Ok(byte) => byte,
                            Err(err) => {
                                drop(mem);
                                return self.map_memory_error_with_extra(
                                    err,
                                    access_fault,
                                    pc_before,
                                    chunk_va,
                                    extra,
                                    instruction,
                                );
                            }
                        };
                        resolved[count] = (chunk_va, issued, orig);
                        count += 1;
                    }
                }
                for idx in 0..count {
                    let (chunk_va, issued, _) = resolved[idx];
                    if let Err(err) = mem.write_byte(issued, buf[idx]) {
                        if matches!(err, MemoryError::Unknown(_)) {
                            drop(mem);
                            return self.map_memory_error_with_extra(
                                err,
                                access_fault,
                                pc_before,
                                chunk_va,
                                extra,
                                instruction,
                            );
                        }
                        for prev in (0..idx).rev() {
                            let (_, prev_issued, prev_orig) = resolved[prev];
                            if let Err(rb_err) = mem.write_byte(prev_issued, prev_orig) {
                                drop(mem);
                                return match rb_err {
                                    MemoryError::Unknown(msg) => {
                                        self.unresolved_physical_failure(pc_before, msg)
                                    }
                                    other => self.simulator_failure(
                                        pc_before,
                                        SimulatorFailureKind::HostBackend,
                                        format!(
                                            "misaligned store rollback failed at {prev_issued:#018x}: {other}"
                                        ),
                                    ),
                                };
                            }
                        }
                        drop(mem);
                        return self.map_memory_error_with_extra(
                            err,
                            access_fault,
                            pc_before,
                            chunk_va,
                            extra,
                            instruction,
                        );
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
                        return self.enter_trap_with_extra(
                            Trap::Exception(access_fault),
                            pc_before,
                            chunk_va,
                            extra,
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
                            return self.map_physical_error_with_extra(
                                err,
                                access_fault,
                                pc_before,
                                chunk_va,
                                extra,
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
                        return self.enter_trap_with_extra(
                            Trap::Exception(access_fault),
                            pc_before,
                            chunk_va,
                            extra,
                            Some(instruction),
                        );
                    };
                    match mem.read_byte(issued) {
                        Ok(byte) => buf[buf_pos] = byte,
                        Err(err) => {
                            drop(mem);
                            return self.map_memory_error_with_extra(
                                err,
                                access_fault,
                                pc_before,
                                chunk_va,
                                extra,
                                instruction,
                            );
                        }
                    }
                    buf_pos += 1;
                }
            }
        }

        let destination = match target {
            MisalignedTarget::IntLoad { rd, width, signed } => {
                let value = match (width, signed) {
                    (2, true) => i16::from_le_bytes([buf[0], buf[1]]) as i64 as u64,
                    (2, false) => u16::from_le_bytes([buf[0], buf[1]]) as u64,
                    (4, true) => i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as i64 as u64,
                    (4, false) => u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as u64,
                    (8, _) => u64::from_le_bytes(buf),
                    _ => unreachable!(),
                };
                self.begin_rva23_observation();
                if rd != 0 {
                    self.state.regs[rd as usize] = value;
                }
                Some(rd)
            }
            MisalignedTarget::FpLoad { rd, funct3 } => {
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
            MisalignedTarget::IntStore { .. } | MisalignedTarget::FpStore { .. } => unreachable!(),
        };

        self.finish_rva23_retire(pc_before, instruction, instruction_length, destination)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{MemoryInterface, SimpleMemory};
    use std::sync::{Arc, Mutex};

    #[test]
    fn misaligned_store_data_mem_fallback_does_not_partially_mutate_page0_on_page1_fault() {
        let mem = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
        mem.lock().unwrap().write_byte(0x0fff, 0xA5).unwrap();
        let mut core = RiscvCore::new(mem.clone(), mem.clone());
        core.reset(0, 0);
        core.base_addr = 0;
        core.ram_window = None;
        core.physical_storage_alignment = None;
        core.data_access = None;
        core.state_mut().regs[2] = 0x1122_3344;

        let ctx = core.standard_translation_context(translation::AccessKind::Store);
        let outcome = core.execute_misaligned_with_context(
            ctx,
            false,
            MisalignedTarget::IntStore { rs2: 2 },
            0x0fff,
            4,
            0,
            0x0020_2023, // sw x2, 0(x0) placeholder
            4,
        );
        match outcome {
            StepOutcome::TrapEntered(trap) => {
                assert_eq!(
                    trap.cause,
                    Trap::Exception(ExceptionCause::StoreAccessFault)
                );
                assert_eq!(trap.mtval, 0x1000);
            }
            other => panic!("expected StoreAccessFault, got {other:?}"),
        }
        assert_eq!(
            mem.lock().unwrap().read_byte(0x0fff).unwrap(),
            0xA5,
            "page 0 must remain untouched when page 1 faults"
        );
    }

    struct SplitFaultMemory {
        page0_byte: u8,
        fail_page0_rollback: bool,
        page0_writes: usize,
    }

    impl MemoryInterface for SplitFaultMemory {
        fn read_dword(&self, addr: u64) -> Result<u64, MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn read_word(&self, addr: u64) -> Result<u32, MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn read_half(&self, addr: u64) -> Result<u16, MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn read_byte(&self, addr: u64) -> Result<u8, MemoryError> {
            match addr {
                0x0fff => Ok(self.page0_byte),
                0x1000..=0x1002 => Ok(0),
                _ => Err(MemoryError::InvalidAddress(addr)),
            }
        }
        fn read_word_zext(&self, addr: u64) -> Result<u64, MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn read_half_zext(&self, addr: u64) -> Result<u64, MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn read_byte_zext(&self, addr: u64) -> Result<u64, MemoryError> {
            self.read_byte(addr).map(u64::from)
        }
        fn read_word_sext(&self, addr: u64) -> Result<u64, MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn read_half_sext(&self, addr: u64) -> Result<u64, MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn read_byte_sext(&self, addr: u64) -> Result<u64, MemoryError> {
            self.read_byte(addr).map(|b| i64::from(b as i8) as u64)
        }
        fn write_dword(&mut self, addr: u64, _value: u64) -> Result<(), MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn write_word(&mut self, addr: u64, _value: u32) -> Result<(), MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn write_half(&mut self, addr: u64, _value: u16) -> Result<(), MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn write_byte(&mut self, addr: u64, value: u8) -> Result<(), MemoryError> {
            match addr {
                0x0fff => {
                    self.page0_writes += 1;
                    if self.fail_page0_rollback && self.page0_writes > 1 {
                        return Err(MemoryError::InvalidAddress(addr));
                    }
                    self.page0_byte = value;
                    Ok(())
                }
                0x1000 => Err(MemoryError::InvalidAddress(addr)),
                _ => Err(MemoryError::InvalidAddress(addr)),
            }
        }
        fn size(&self) -> usize {
            0x2000
        }
    }

    #[test]
    fn misaligned_store_data_mem_rollback_restores_or_surfaces_host_failure() {
        let run_case = |fail_page0_rollback: bool| {
            let mem = Arc::new(Mutex::new(SplitFaultMemory {
                page0_byte: 0xA5,
                fail_page0_rollback,
                page0_writes: 0,
            }));
            let mut core = RiscvCore::new(mem.clone(), mem.clone());
            core.reset(0, 0);
            core.base_addr = 0;
            core.ram_window = None;
            core.physical_storage_alignment = None;
            core.data_access = None;
            core.state_mut().regs[2] = 0x1122_3344;

            let ctx = core.standard_translation_context(translation::AccessKind::Store);
            let outcome = core.execute_misaligned_with_context(
                ctx,
                false,
                MisalignedTarget::IntStore { rs2: 2 },
                0x0fff,
                4,
                0,
                0x0020_2023,
                4,
            );
            let byte = mem.lock().unwrap().page0_byte;
            (outcome, byte)
        };

        let (ok_rb_outcome, ok_rb_byte) = run_case(false);
        assert_eq!(ok_rb_byte, 0xA5, "page 0 must be restored on rollback");
        match ok_rb_outcome {
            StepOutcome::TrapEntered(trap) => {
                assert_eq!(
                    trap.cause,
                    Trap::Exception(ExceptionCause::StoreAccessFault)
                );
                assert_eq!(trap.mtval, 0x1000);
            }
            other => panic!("expected StoreAccessFault when rollback succeeds, got {other:?}"),
        }

        let (fail_rb_outcome, _fail_rb_byte) = run_case(true);
        match fail_rb_outcome {
            StepOutcome::SimulatorFailure(failure) => {
                assert_eq!(failure.kind, SimulatorFailureKind::HostBackend);
                assert!(failure.message.contains("rollback"));
            }
            other => panic!("expected SimulatorFailure when rollback fails, got {other:?}"),
        }
    }

    #[test]
    fn misaligned_store_data_mem_unknown_skips_rollback_and_latches_unresolved() {
        let mem = Arc::new(Mutex::new(UnknownWriteMemory {
            page0_writes: 0,
            page1_writes: 0,
        }));
        let mut core = RiscvCore::new(mem.clone(), mem.clone());
        core.reset(0, 0);
        core.base_addr = 0;
        core.ram_window = None;
        core.physical_storage_alignment = None;
        core.data_access = None;
        core.state_mut().regs[2] = 0x1122_3344;

        let ctx = core.standard_translation_context(translation::AccessKind::Store);
        let outcome = core.execute_misaligned_with_context(
            ctx,
            false,
            MisalignedTarget::IntStore { rs2: 2 },
            0x0fff,
            4,
            0,
            0x0020_2023,
            4,
        );
        let guard = mem.lock().unwrap();
        assert_eq!(
            guard.page0_writes, 1,
            "no rollback write must reach backend after MemoryError::Unknown"
        );
        assert_eq!(guard.page1_writes, 1);
        drop(guard);

        match outcome {
            StepOutcome::SimulatorFailure(failure) => {
                assert_eq!(failure.kind, SimulatorFailureKind::HostBackend);
                assert!(
                    failure.message.contains("unresolved physical completion"),
                    "expected unresolved completion failure, got: {}",
                    failure.message
                );
                assert_eq!(core.unresolved_physical_access.as_ref(), Some(&failure));
            }
            other => panic!("expected SimulatorFailure for Unknown write, got {other:?}"),
        }
    }

    struct UnknownWriteMemory {
        page0_writes: usize,
        page1_writes: usize,
    }

    impl MemoryInterface for UnknownWriteMemory {
        fn read_dword(&self, addr: u64) -> Result<u64, MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn read_word(&self, addr: u64) -> Result<u32, MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn read_half(&self, addr: u64) -> Result<u16, MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn read_byte(&self, addr: u64) -> Result<u8, MemoryError> {
            match addr {
                0x0fff..=0x1002 => Ok(0xA5),
                _ => Err(MemoryError::InvalidAddress(addr)),
            }
        }
        fn read_word_zext(&self, addr: u64) -> Result<u64, MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn read_half_zext(&self, addr: u64) -> Result<u64, MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn read_byte_zext(&self, addr: u64) -> Result<u64, MemoryError> {
            self.read_byte(addr).map(u64::from)
        }
        fn read_word_sext(&self, addr: u64) -> Result<u64, MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn read_half_sext(&self, addr: u64) -> Result<u64, MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn read_byte_sext(&self, addr: u64) -> Result<u64, MemoryError> {
            self.read_byte(addr).map(|b| i64::from(b as i8) as u64)
        }
        fn write_dword(&mut self, addr: u64, _value: u64) -> Result<(), MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn write_word(&mut self, addr: u64, _value: u32) -> Result<(), MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn write_half(&mut self, addr: u64, _value: u16) -> Result<(), MemoryError> {
            Err(MemoryError::InvalidAddress(addr))
        }
        fn write_byte(&mut self, addr: u64, _value: u8) -> Result<(), MemoryError> {
            match addr {
                0x0fff => {
                    self.page0_writes += 1;
                    if self.page0_writes > 1 {
                        return Err(MemoryError::InvalidAddress(addr));
                    }
                    Ok(())
                }
                0x1000 => {
                    self.page1_writes += 1;
                    Err(MemoryError::Unknown("indeterminate write".into()))
                }
                _ => Err(MemoryError::InvalidAddress(addr)),
            }
        }
        fn size(&self) -> usize {
            0x2000
        }
    }
}
