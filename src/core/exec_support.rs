//! `RiscvCore` trap entry, error classification, physical adapters, hypervisor memory ops, and TLB tracking.

use super::*;

impl RiscvCore {
    pub(super) fn simulator_failure(
        &self,
        pc: u64,
        kind: SimulatorFailureKind,
        message: impl Into<String>,
    ) -> StepOutcome {
        StepOutcome::SimulatorFailure(SimulatorFailure {
            pc,
            kind,
            message: message.into(),
        })
    }

    pub(super) fn unresolved_physical_failure(
        &mut self,
        pc: u64,
        message: impl Into<String>,
    ) -> StepOutcome {
        let failure = SimulatorFailure {
            pc,
            kind: SimulatorFailureKind::HostBackend,
            message: format!("unresolved physical completion: {}", message.into()),
        };
        self.unresolved_physical_access = Some(failure.clone());
        StepOutcome::SimulatorFailure(failure)
    }

    pub(super) fn enter_trap(
        &mut self,
        trap: Trap,
        faulting_pc: u64,
        tval: u64,
        instruction: Option<u32>,
    ) -> StepOutcome {
        if self.debug_word.is_some() {
            // Program-buffer exception: no guest trap CSRs, PC or counters change.
            return StepOutcome::TrapEntered(TrapEntered {
                cause: trap,
                faulting_pc,
                mtval: 0,
                vector_pc: faulting_pc,
                source_privilege: self.state.privilege,
                handler_privilege: self.state.privilege,
                continuation: TrapContinuationPolicy::ContinueToGuestHandler,
                instruction,
                instruction_length: instruction.map(|_| self.current_instruction_length),
            });
        }
        self.enter_trap_commit(trap, faulting_pc, tval, TrapExtra::default(), instruction)
    }

    pub(super) fn enter_trap_with_extra(
        &mut self,
        trap: Trap,
        faulting_pc: u64,
        tval: u64,
        extra: TrapExtra,
        instruction: Option<u32>,
    ) -> StepOutcome {
        if self.debug_word.is_some() {
            return self.enter_trap(trap, faulting_pc, tval, instruction);
        }
        self.enter_trap_commit(trap, faulting_pc, tval, extra, instruction)
    }

    pub(super) fn enter_trap_commit(
        &mut self,
        trap: Trap,
        faulting_pc: u64,
        tval: u64,
        extra: TrapExtra,
        instruction: Option<u32>,
    ) -> StepOutcome {
        self.enter_trap_commit_with_target(trap, faulting_pc, tval, extra, instruction, None)
    }

    pub(super) fn enter_trap_commit_with_target(
        &mut self,
        trap: Trap,
        faulting_pc: u64,
        tval: u64,
        extra: TrapExtra,
        instruction: Option<u32>,
        interrupt_target: Option<crate::core::trap::InterruptTarget>,
    ) -> StepOutcome {
        let source_privilege = self.state.privilege;
        let mut staged = self.state.clone();
        staged.csr.ensure_observation(self.observation_demand);
        staged.csr.begin_fp_csr_observation(self.observation_demand);
        staged.fpr.begin_observation(self.observation_demand);
        staged.branch_taken = false;
        let mtval = match trap {
            Trap::Exception(cause) => cause.mtval(tval),
            Trap::Interrupt(_) | Trap::InterruptCode(_) => 0,
        };
        let vector_pc = match self.trap_handler.handle_trap_checked_with_extra_and_target(
            trap,
            faulting_pc,
            mtval,
            extra,
            interrupt_target,
            &mut staged,
        ) {
            Ok(vector_pc) => vector_pc,
            Err(error) => {
                return self.simulator_failure(
                    faulting_pc,
                    SimulatorFailureKind::Invariant,
                    error.to_string(),
                )
            }
        };
        staged.csr.increment_mcycle();
        let handler_privilege = staged.privilege;
        let invalidate_fast_from_csr = staged.csr.take_fast_cache_invalidation();
        self.state = staged;
        if invalidate_fast_from_csr {
            self.invalidate_fast_cache();
        }
        StepOutcome::TrapEntered(TrapEntered {
            cause: trap,
            faulting_pc,
            mtval,
            vector_pc,
            source_privilege,
            handler_privilege,
            continuation: TrapContinuationPolicy::ContinueToGuestHandler,
            instruction,
            instruction_length: instruction.map(|_| self.current_instruction_length),
        })
    }

    pub(super) fn classify_execute_error(
        &mut self,
        error: ExecuteError,
        instruction: &DecodedInstruction,
        pc: u64,
        raw: u32,
    ) -> StepOutcome {
        match error {
            ExecuteError::Ecall => self.enter_trap(
                Trap::Exception(match self.state.privilege {
                    PrivilegeMode::User => ExceptionCause::EcallU,
                    PrivilegeMode::Supervisor if self.state.virtualized => ExceptionCause::EcallVs,
                    PrivilegeMode::Supervisor => ExceptionCause::EcallS,
                    PrivilegeMode::Machine => ExceptionCause::EcallM,
                }),
                pc,
                0,
                Some(raw),
            ),
            ExecuteError::Ebreak if self.debug_word.is_some() => StepOutcome::DebugHalted {
                cause: DebugCause::Ebreak,
                completed_turn: false,
            },
            ExecuteError::Ebreak => {
                if self
                    .debug
                    .ebreak_redirects(self.state.privilege, self.state.virtualized)
                {
                    self.enter_debug(DebugCause::Ebreak, pc, false)
                } else {
                    self.enter_trap(
                        Trap::Exception(ExceptionCause::Breakpoint),
                        pc,
                        0,
                        Some(raw),
                    )
                }
            }
            ExecuteError::VirtualInstruction
            | ExecuteError::CsrError(crate::csr::CsrError::VirtualInstruction(_)) => self
                .enter_trap(
                    Trap::Exception(ExceptionCause::VirtualInstruction),
                    pc,
                    raw as u64,
                    Some(raw),
                ),
            ExecuteError::IllegalInstruction | ExecuteError::CsrError(_) => self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc,
                raw as u64,
                Some(raw),
            ),
            ExecuteError::MisalignedAccess(address, _) => {
                let cause = if matches!(
                    instruction.opcode,
                    Opcode::Jal | Opcode::Jalr | Opcode::Branch
                ) {
                    ExceptionCause::InstructionAddressMisaligned
                } else if Self::data_access(instruction, &self.state)
                    .is_some_and(|(is_store, _, _)| is_store)
                {
                    ExceptionCause::StoreAddressMisaligned
                } else {
                    ExceptionCause::LoadAddressMisaligned
                };
                self.enter_trap(Trap::Exception(cause), pc, address, Some(raw))
            }
            ExecuteError::MemoryError(error) => {
                match error {
                    MemoryError::Backend(message) | MemoryError::Protocol(message) => {
                        self.simulator_failure(pc, SimulatorFailureKind::HostBackend, message)
                    }
                    MemoryError::Unknown(message) => self.unresolved_physical_failure(pc, message),
                    MemoryError::InvalidAddress(_)
                    | MemoryError::OutOfBounds
                    | MemoryError::Misaligned(_, _) => {
                        let Some((is_store, effective_address, _)) =
                            Self::data_access(instruction, &self.state)
                        else {
                            return self.simulator_failure(
                                pc,
                                SimulatorFailureKind::Invariant,
                                "memory error without a data-access instruction",
                            );
                        };
                        // Use the Hart's original address for mtval; the
                        // backend address remains diagnostic-only.
                        self.enter_trap(
                            Trap::Exception(if is_store {
                                ExceptionCause::StoreAccessFault
                            } else {
                                ExceptionCause::LoadAccessFault
                            }),
                            pc,
                            effective_address,
                            Some(raw),
                        )
                    }
                }
            }
            // Every encoding the Hart admits is implemented, so an executor
            // rejection is an internal invariant failure, never a guest
            // result.
            ExecuteError::InvalidOperation => self.simulator_failure(
                pc,
                SimulatorFailureKind::Invariant,
                "executor rejected an encoding validated by the Hart",
            ),
            ExecuteError::InvalidRegister(register) => self.simulator_failure(
                pc,
                SimulatorFailureKind::Invariant,
                format!("invalid register x{register}"),
            ),
        }
    }

    pub(super) fn sign_extend_12(imm: u32) -> u64 {
        ((imm as i32) << 20 >> 20) as i64 as u64
    }

    pub(super) fn is_load_reserved(instruction: &DecodedInstruction) -> bool {
        instruction.opcode == Opcode::Amo
            && ((instruction.raw >> 27) & 0x1f) == 0b00010
            && instruction.rs2 == Some(0)
    }

    pub(super) fn physical_adapter<'a>(
        &self,
        port: &'a mut dyn PhysicalAccess,
        translation_delta: Option<u64>,
    ) -> PhysicalMemoryAdapter<'a> {
        Self::build_physical_adapter(
            port,
            self.base_addr,
            self.physical_storage_alignment,
            translation_delta,
        )
    }

    pub(super) fn build_physical_adapter<'a>(
        port: &'a mut dyn PhysicalAccess,
        base_addr: u64,
        physical_storage_alignment: Option<(u64, usize)>,
        translation_delta: Option<u64>,
    ) -> PhysicalMemoryAdapter<'a> {
        match (physical_storage_alignment, translation_delta) {
            (Some((base, size)), Some(delta)) => {
                PhysicalMemoryAdapter::new_translated(port, base_addr, Some((base, size)), delta)
            }
            (Some((base, size)), None) => {
                PhysicalMemoryAdapter::new_with_storage_alignment(port, base_addr, base, size)
            }
            (None, Some(delta)) => {
                PhysicalMemoryAdapter::new_translated(port, base_addr, None, delta)
            }
            (None, None) => PhysicalMemoryAdapter::new(port, base_addr),
        }
    }

    /// Builds the Hart atomic view over the already-locked data port.
    ///
    /// The view shares the same base conversion, storage-offset rejection,
    /// and translation delta as [`Self::physical_adapter`]; it exists only
    /// inside the data port's mutex lifetime, so the complete AMO/LR/SC
    /// operation runs inside the backend's single critical section.
    pub(super) fn build_physical_atomic_adapter<'a>(
        port: &'a mut (dyn PhysicalDataAccess + Send),
        base_addr: u64,
        physical_storage_alignment: Option<(u64, usize)>,
        translation_delta: Option<u64>,
        memory_journal: Option<&'a MemoryJournal>,
    ) -> PhysicalAtomicAdapter<'a> {
        let mut adapter = match translation_delta {
            Some(delta) => PhysicalAtomicAdapter::new_translated(
                port,
                base_addr,
                physical_storage_alignment,
                delta,
            ),
            None => PhysicalAtomicAdapter::new(port, base_addr, physical_storage_alignment),
        };
        adapter.journal = memory_journal;
        adapter
    }

    /// Ordinary integer/FP memory operations use the raw physical port.
    /// AMO/LR/SC use the atomic envelope route above whenever a physical data
    /// port is installed; the typed branch below is only for the explicitly
    /// non-conforming `RiscvCore::new` compatibility adapter. Other
    /// non-memory instructions stay on their existing execution path.
    pub(super) fn uses_non_atomic_access(instruction: &DecodedInstruction) -> bool {
        matches!(
            instruction.opcode,
            Opcode::Load | Opcode::Store | Opcode::LoadFp | Opcode::StoreFp
        )
    }

    pub(super) fn data_access(
        instruction: &DecodedInstruction,
        state: &CoreState,
    ) -> Option<(bool, u64, u64)> {
        let rs1 = instruction.rs1? as usize;
        let address = if instruction.opcode == Opcode::Amo {
            // AMOs use an R-type encoding: rs1 is the complete effective
            // address and the immediate field is intentionally absent.
            state.regs[rs1]
        } else {
            let imm = Self::sign_extend_12(instruction.imm?);
            state.regs[rs1].wrapping_add(imm)
        };
        let address = state.mask_data_address(address);
        let width = match instruction.opcode {
            Opcode::Load => match instruction.funct3? as u8 {
                0 | 4 => 1,
                1 | 5 => 2,
                2 | 6 => 4,
                3 => 8,
                _ => return None,
            },
            Opcode::Store => match instruction.funct3? as u8 {
                0 => 1,
                1 => 2,
                2 => 4,
                3 => 8,
                _ => return None,
            },
            Opcode::LoadFp => match instruction.funct3? as u8 {
                1 => 2,
                2 => 4,
                3 => 8,
                _ => return None,
            },
            Opcode::StoreFp => match instruction.funct3? as u8 {
                1 => 2,
                2 => 4,
                3 => 8,
                _ => return None,
            },
            Opcode::Amo => match instruction.funct3? as u8 {
                2 => 4,
                3 => 8,
                _ => return None,
            },
            _ => return None,
        };
        let is_store = match instruction.opcode {
            Opcode::Store | Opcode::StoreFp => true,
            // LR.W/LR.D are load-class accesses even though they share the
            // AMO major opcode. SC and read-modify-write AMOs are store-class
            // accesses for architectural cause selection.
            Opcode::Amo => !Self::is_load_reserved(instruction),
            _ => false,
        };
        Some((is_store, address, width))
    }

    pub(super) fn control_target(
        instruction: &DecodedInstruction,
        state: &CoreState,
    ) -> Option<u64> {
        match instruction.opcode {
            Opcode::Jal => {
                let imm = instruction.imm?;
                let offset = ((imm as i32) << 11 >> 11) as i64 as u64;
                Some(state.pc.wrapping_add(offset))
            }
            Opcode::Jalr => {
                let rs1 = instruction.rs1? as usize;
                let imm = Self::sign_extend_12(instruction.imm?);
                Some(state.regs[rs1].wrapping_add(imm) & !1)
            }
            Opcode::Branch => {
                let rs1 = instruction.rs1? as usize;
                let rs2 = instruction.rs2? as usize;
                let taken = match instruction.funct3? as u8 {
                    0 => state.regs[rs1] == state.regs[rs2],
                    1 => state.regs[rs1] != state.regs[rs2],
                    4 => (state.regs[rs1] as i64) < (state.regs[rs2] as i64),
                    5 => (state.regs[rs1] as i64) >= (state.regs[rs2] as i64),
                    6 => state.regs[rs1] < state.regs[rs2],
                    7 => state.regs[rs1] >= state.regs[rs2],
                    _ => return None,
                };
                if taken {
                    let imm = instruction.imm?;
                    let offset = ((imm as i32) << 19 >> 19) as i64 as u64;
                    Some(state.pc.wrapping_add(offset))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// SFENCE.VMA: SYSTEM, funct3 = 0, funct7 = 0b0001001, rd = 0.  Every
    /// rs1 and rs2 value is legal.  SFENCE.VMA with rd != 0 and HFENCE.*
    /// without H are reserved encodings, whose behavior the specification
    /// leaves unspecified; they fall through to the illegal-instruction trap
    /// for consistency with Spike and Sail, not because the spec requires it.
    pub(super) fn is_sfence_vma(raw: u32) -> bool {
        raw & 0xFE00_7FFF == 0x1200_0073
    }

    /// SINVAL.VMA (`Svinval` 1.0): SYSTEM, funct3 = 0, funct7 = 0b0001011, rd = 0.
    pub(super) fn is_sinval_vma(raw: u32) -> bool {
        raw & 0xFE00_7FFF == 0x1600_0073
    }

    /// SFENCE.W.INVAL (`0x1800_0073`) and SFENCE.INVAL.IR (`0x1810_0073`) (`Svinval` 1.0).
    pub(super) fn is_svinval_fence(raw: u32) -> bool {
        matches!(raw, 0x1800_0073 | 0x1810_0073)
    }

    /// HFENCE.VVMA (`0x2200_0073`, mask `0xFE00_7FFF`, H extension).
    pub(super) fn is_hfence_vvma(raw: u32) -> bool {
        raw & 0xFE00_7FFF == 0x2200_0073
    }

    /// HFENCE.GVMA (`0x6200_0073`, mask `0xFE00_7FFF`, H extension).
    pub(super) fn is_hfence_gvma(raw: u32) -> bool {
        raw & 0xFE00_7FFF == 0x6200_0073
    }

    /// HINVAL.VVMA (`0x2600_0073`, mask `0xFE00_7FFF`, H + Svinval).
    pub(super) fn is_hinval_vvma(raw: u32) -> bool {
        raw & 0xFE00_7FFF == 0x2600_0073
    }

    /// HINVAL.GVMA (`0x6600_0073`, mask `0xFE00_7FFF`, H + Svinval).
    pub(super) fn is_hinval_gvma(raw: u32) -> bool {
        raw & 0xFE00_7FFF == 0x6600_0073
    }

    /// Decodes one of the 13 RV64 hypervisor virtual-machine load/store encodings.
    pub(super) fn decode_hypervisor_mem(raw: u32) -> Option<HypervisorMemOp> {
        if raw & 0x0000_707F != 0x0000_4073 {
            return None;
        }
        let funct7 = (raw >> 25) & 0x7F;
        let rs2 = ((raw >> 20) & 0x1F) as u8;
        let rs1 = ((raw >> 15) & 0x1F) as u8;
        let rd = ((raw >> 7) & 0x1F) as u8;
        match funct7 {
            0x30 => match rs2 {
                0 => Some(HypervisorMemOp::Load {
                    rs1,
                    rd,
                    width: 1,
                    signed: true,
                    is_hlvx: false,
                }),
                1 => Some(HypervisorMemOp::Load {
                    rs1,
                    rd,
                    width: 1,
                    signed: false,
                    is_hlvx: false,
                }),
                _ => None,
            },
            0x32 => match rs2 {
                0 => Some(HypervisorMemOp::Load {
                    rs1,
                    rd,
                    width: 2,
                    signed: true,
                    is_hlvx: false,
                }),
                1 => Some(HypervisorMemOp::Load {
                    rs1,
                    rd,
                    width: 2,
                    signed: false,
                    is_hlvx: false,
                }),
                3 => Some(HypervisorMemOp::Load {
                    rs1,
                    rd,
                    width: 2,
                    signed: false,
                    is_hlvx: true,
                }),
                _ => None,
            },
            0x34 => match rs2 {
                0 => Some(HypervisorMemOp::Load {
                    rs1,
                    rd,
                    width: 4,
                    signed: true,
                    is_hlvx: false,
                }),
                1 => Some(HypervisorMemOp::Load {
                    rs1,
                    rd,
                    width: 4,
                    signed: false,
                    is_hlvx: false,
                }),
                3 => Some(HypervisorMemOp::Load {
                    rs1,
                    rd,
                    width: 4,
                    signed: false,
                    is_hlvx: true,
                }),
                _ => None,
            },
            0x36 if rs2 == 0 => Some(HypervisorMemOp::Load {
                rs1,
                rd,
                width: 8,
                signed: false,
                is_hlvx: false,
            }),
            0x31 if rd == 0 => Some(HypervisorMemOp::Store { rs1, rs2, width: 1 }),
            0x33 if rd == 0 => Some(HypervisorMemOp::Store { rs1, rs2, width: 2 }),
            0x35 if rd == 0 => Some(HypervisorMemOp::Store { rs1, rs2, width: 4 }),
            0x37 if rd == 0 => Some(HypervisorMemOp::Store { rs1, rs2, width: 8 }),
            _ => None,
        }
    }

    pub(super) fn execute_hypervisor_mem(
        &mut self,
        pc_before: u64,
        instruction: u32,
        instruction_length: u8,
    ) -> StepOutcome {
        let Some(op) = Self::decode_hypervisor_mem(instruction) else {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                self.illegal_word_tval(instruction),
                Some(instruction),
            );
        };
        if self.state.privilege != PrivilegeMode::Machine && self.state.virtualized {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::VirtualInstruction),
                pc_before,
                self.illegal_word_tval(instruction),
                Some(instruction),
            );
        }
        if self.state.privilege == PrivilegeMode::User
            && (self.state.csr.hstatus() & hstatus::HU) == 0
        {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                self.illegal_word_tval(instruction),
                Some(instruction),
            );
        }

        let (rs1, is_store, width, is_hlvx) = match op {
            HypervisorMemOp::Load {
                rs1,
                width,
                is_hlvx,
                ..
            } => (rs1, false, width, is_hlvx),
            HypervisorMemOp::Store { rs1, width, .. } => (rs1, true, width, false),
        };
        let raw_va = self.state.regs[rs1 as usize];
        // HLVX is explicitly exempt from pointer masking (Privileged ISA Zpm / H §18.4.2).
        let va = if is_hlvx {
            raw_va
        } else {
            self.state.mask_hypervisor_data_address(raw_va)
        };
        let spvp_priv = if (self.state.csr.hstatus() & hstatus::SPVP) != 0 {
            PrivilegeMode::Supervisor
        } else {
            PrivilegeMode::User
        };
        let ctx = translation::TranslationContext {
            effective_v: true,
            privilege: spvp_priv,
            is_hlvx,
            force_gva: true,
        };
        let extra = TrapExtra {
            tval2: 0,
            tinst: 0,
            force_gva: true,
        };
        let access_fault = if is_store {
            ExceptionCause::StoreAccessFault
        } else {
            ExceptionCause::LoadAccessFault
        };

        if !va.is_multiple_of(width as u64) {
            if self.isa.has_rva23_scalar() {
                let target = match op {
                    HypervisorMemOp::Load {
                        rd, width, signed, ..
                    } => rva23_mem::MisalignedTarget::IntLoad { rd, width, signed },
                    HypervisorMemOp::Store { rs2, .. } => {
                        rva23_mem::MisalignedTarget::IntStore { rs2 }
                    }
                };
                return self.execute_misaligned_with_context(
                    ctx,
                    true,
                    target,
                    va,
                    width,
                    pc_before,
                    instruction,
                    instruction_length,
                );
            }
            return self.enter_trap_with_extra(
                Trap::Exception(if is_store {
                    ExceptionCause::StoreAddressMisaligned
                } else {
                    ExceptionCause::LoadAddressMisaligned
                }),
                pc_before,
                va,
                extra,
                Some(instruction),
            );
        }

        let access_kind = if is_store {
            translation::AccessKind::Store
        } else {
            translation::AccessKind::Load
        };
        let phys_check = if is_hlvx {
            translation::PhysicalCheckMode::ReadAndExecute
        } else {
            translation::PhysicalCheckMode::Standard
        };
        let pa = match self.translate_address_with_context(
            ctx,
            va,
            width,
            access_kind,
            phys_check,
            pc_before,
            Some(instruction),
        ) {
            Ok(pa) => pa,
            Err(outcome) => return outcome,
        };

        if is_hlvx {
            if let Some(window) = self.ram_window {
                if let Err(outcome) = self.check_ram_span_with_extra(
                    window,
                    (va, pa, width),
                    access_fault,
                    pc_before,
                    extra,
                    instruction,
                ) {
                    return outcome;
                }
            }
        }

        let phys_w = match width {
            1 => PhysicalWidth::Byte,
            2 => PhysicalWidth::Halfword,
            4 => PhysicalWidth::Word,
            8 => PhysicalWidth::Doubleword,
            _ => unreachable!(),
        };
        let issued = match adapters::hart_issued_paddr(
            pa,
            self.base_addr,
            self.physical_storage_alignment,
            phys_w,
        ) {
            Ok(issued) => issued,
            Err(_) => {
                return self.enter_trap_with_extra(
                    Trap::Exception(access_fault),
                    pc_before,
                    va,
                    extra,
                    Some(instruction),
                );
            }
        };

        match op {
            HypervisorMemOp::Store { rs2, width, .. } => {
                let val_bytes = self.state.regs[rs2 as usize].to_le_bytes();
                let slice = &val_bytes[..width];
                let pre_store_gen =
                    self.begin_hart_store_tlb_tracking(Some((true, va, width as u64)));
                let mut committed_port_store = false;

                if let Some(access) = self.data_access.clone() {
                    let Ok(mut port) = access.lock() else {
                        return self.simulator_failure(
                            pc_before,
                            SimulatorFailureKind::HostBackend,
                            "failed to lock physical data access",
                        );
                    };
                    let request = match PhysicalRequest::data_write(issued, phys_w, slice) {
                        Ok(req) => req,
                        Err(err) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::Invariant,
                                format!("malformed hsv write request: {err}"),
                            );
                        }
                    };
                    match port.access(request) {
                        Ok(resp) if resp.is_write_acknowledgement() => {
                            committed_port_store = true;
                        }
                        Ok(_) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                "hsv store returned non-acknowledgement response",
                            );
                        }
                        Err(err) => {
                            return self.map_physical_error_with_extra(
                                err,
                                access_fault,
                                pc_before,
                                va,
                                extra,
                                instruction,
                            );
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
                    let res = match width {
                        1 => mem.write_byte(issued, slice[0]),
                        2 => mem.write_half(issued, u16::from_le_bytes([slice[0], slice[1]])),
                        4 => mem.write_word(
                            issued,
                            u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]),
                        ),
                        8 => mem.write_dword(issued, u64::from_le_bytes(val_bytes)),
                        _ => unreachable!(),
                    };
                    if let Err(err) = res {
                        drop(mem);
                        return self.map_memory_error_with_extra(
                            err,
                            access_fault,
                            pc_before,
                            va,
                            extra,
                            instruction,
                        );
                    }
                }

                if let Some(journal) = &self.memory_journal {
                    let mut wbuf = [0u8; 8];
                    wbuf[..width].copy_from_slice(slice);
                    journal.borrow_mut().push(MemoryEffect {
                        guest_address: va,
                        issued_address: Some(issued),
                        width: phys_w,
                        read: None,
                        write: Some(wbuf),
                        atomic: None,
                        implicit: false,
                    });
                }

                self.finish_hart_store_tlb_tracking(
                    pre_store_gen,
                    Some(pa),
                    Some((true, va, width as u64)),
                    committed_port_store,
                );
                self.begin_rva23_observation();
                self.finish_rva23_retire(pc_before, instruction, instruction_length, None)
            }
            HypervisorMemOp::Load {
                rd, width, signed, ..
            } => {
                let mut buf = [0u8; 8];
                if let Some(access) = self.data_access.clone() {
                    let Ok(mut port) = access.lock() else {
                        return self.simulator_failure(
                            pc_before,
                            SimulatorFailureKind::HostBackend,
                            "failed to lock physical data access",
                        );
                    };
                    let request = match PhysicalRequest::data_read(issued, phys_w) {
                        Ok(req) => req,
                        Err(err) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::Invariant,
                                format!("malformed hlv read request: {err}"),
                            );
                        }
                    };
                    match port.access(request) {
                        Ok(resp) => {
                            let Some(bytes) = resp.read_bytes() else {
                                return self.simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::HostBackend,
                                    "hlv read returned no read completion",
                                );
                            };
                            if bytes.len() != width {
                                return self.simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::HostBackend,
                                    format!(
                                        "hlv read returned {} bytes, expected {width}",
                                        bytes.len()
                                    ),
                                );
                            }
                            buf[..width].copy_from_slice(bytes);
                        }
                        Err(err) => {
                            return self.map_physical_error_with_extra(
                                err,
                                access_fault,
                                pc_before,
                                va,
                                extra,
                                instruction,
                            );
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
                    let res: Result<(), MemoryError> = match width {
                        1 => mem.read_byte(issued).map(|v| buf[0] = v),
                        2 => mem
                            .read_half(issued)
                            .map(|v| buf[..2].copy_from_slice(&v.to_le_bytes())),
                        4 => mem
                            .read_word(issued)
                            .map(|v| buf[..4].copy_from_slice(&v.to_le_bytes())),
                        8 => mem
                            .read_dword(issued)
                            .map(|v| buf.copy_from_slice(&v.to_le_bytes())),
                        _ => unreachable!(),
                    };
                    if let Err(err) = res {
                        drop(mem);
                        return self.map_memory_error_with_extra(
                            err,
                            access_fault,
                            pc_before,
                            va,
                            extra,
                            instruction,
                        );
                    }
                }

                if let Some(journal) = &self.memory_journal {
                    let mut rbuf = [0u8; 8];
                    rbuf[..width].copy_from_slice(&buf[..width]);
                    journal.borrow_mut().push(MemoryEffect {
                        guest_address: va,
                        issued_address: Some(issued),
                        width: phys_w,
                        read: Some(rbuf),
                        write: None,
                        atomic: None,
                        implicit: false,
                    });
                }

                let value = match (width, signed) {
                    (1, true) => buf[0] as i8 as i64 as u64,
                    (1, false) => buf[0] as u64,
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
                self.finish_rva23_retire(pc_before, instruction, instruction_length, Some(rd))
            }
        }
    }

    pub(super) fn is_illegal_encoding(&self, instruction: &DecodedInstruction) -> bool {
        let funct3 = instruction.funct3.map(|value| value as u8);
        let funct7 = instruction.funct7;
        match instruction.opcode {
            Opcode::Load => !matches!(funct3, Some(0..=6)),
            Opcode::Store => !matches!(funct3, Some(0..=3)),
            Opcode::Branch => !matches!(funct3, Some(0 | 1 | 4 | 5 | 6 | 7)),
            Opcode::Jalr => funct3 != Some(0),
            Opcode::OpImm => match funct3 {
                // RV64I SLLI/SRLI/SRAI use a six-bit shamt.  Decoder
                // funct7 bit 0 is shamt[5]; only the remaining funct7 bits
                // carry the operation's fixed encoding.
                Some(1) => !funct7.is_some_and(|value| value & 0x7e == 0),
                Some(5) => !funct7.is_some_and(|value| matches!(value & 0x7e, 0 | 0x20)),
                Some(0 | 2 | 3 | 4 | 6 | 7) => false,
                _ => true,
            },
            Opcode::OpImm32 => match funct3 {
                Some(1) => funct7 != Some(0),
                Some(5) => !matches!(funct7, Some(0) | Some(0x20)),
                Some(0) => false,
                _ => true,
            },
            Opcode::Op => {
                let Some(funct3) = funct3 else { return true };
                let Some(funct7) = funct7 else { return true };
                if funct7 == 1 {
                    return false;
                }
                match funct3 {
                    0 => !matches!(funct7, 0 | 0x20),
                    1 | 2 | 3 | 4 | 6 | 7 => funct7 != 0,
                    5 => !matches!(funct7, 0 | 0x20),
                    _ => true,
                }
            }
            Opcode::Op32 => {
                let Some(funct3) = funct3 else { return true };
                let Some(funct7) = funct7 else { return true };
                match (funct3, funct7) {
                    // RV64I ADDW/SUBW: funct7 selects add/sub.
                    (0, 0 | 0x20) => false,
                    // RV64I SLLW only permits funct7 = 0.
                    (1, 0) => false,
                    // RV64I SRLW/SRAW: funct7 selects logical/arithmetic.
                    (5, 0 | 0x20) => false,
                    // RV64M MULW/DIVW/DIVUW/REMW/REMUW.
                    (0 | 4 | 5 | 6 | 7, 1) => false,
                    _ => true,
                }
            }
            Opcode::System => match funct3 {
                Some(0) => {
                    !(matches!(
                        instruction.raw,
                        0x0000_0073 // ECALL
                        | 0x0010_0073 // EBREAK
                        | 0x1020_0073 // SRET
                        | 0x3020_0073 // MRET
                        | 0x1050_0073 // WFI
                    ) || Self::is_sfence_vma(instruction.raw)
                        || (self.svinval
                            && (Self::is_sinval_vma(instruction.raw)
                                || Self::is_svinval_fence(instruction.raw)))
                        || (self.state.csr.hypervisor()
                            && (Self::is_hfence_vvma(instruction.raw)
                                || Self::is_hfence_gvma(instruction.raw)
                                || (self.svinval
                                    && (Self::is_hinval_vvma(instruction.raw)
                                        || Self::is_hinval_gvma(instruction.raw))))))
                }
                Some(4) => {
                    !(self.state.csr.hypervisor()
                        && Self::decode_hypervisor_mem(instruction.raw).is_some())
                }
                Some(1 | 2 | 3 | 5 | 6 | 7) => false,
                _ => true,
            },
            // F and D instruction execution is on the public path under an
            // FP profile (contract U3a). The profile, `mstatus.FS` and the
            // format are checked here, before alignment, translation and
            // staging. The FP engine validates the rounding mode before it
            // writes any state, so a trapping FP instruction leaves no FPR,
            // `fcsr`, FS or memory effect.
            Opcode::LoadFp
            | Opcode::StoreFp
            | Opcode::OpFp
            | Opcode::Madd
            | Opcode::Msub
            | Opcode::Nmsub
            | Opcode::Nmadd => !self.fp_encoding_is_legal(instruction),
            // Base FENCE and Zifencei FENCE.I (funct3 0 and 1).
            // Zicbom/Zicboz (`funct3 == 2`) is routed to the built-in `ZicbomExtension` module.
            Opcode::MiscMem => !matches!(funct3, Some(0 | 1)),
            // AMO/LR/SC legality is the approved §2 table: `funct5` selects
            // the operation (AMOSWAP included), `funct3` selects W or D, and
            // every reserved `funct5` value plus LR with `rs2 != 0` is an
            // illegal-instruction trap — checked here, before any alignment
            // or access precheck issues a request (dev-plan §5.3, C6).
            Opcode::Amo => !crate::isa::rv64a::amo_encoding_is_legal(instruction),
            _ => false,
        }
    }

    /// The U3a legality rule for one F/D encoding (contract D3, D6).
    ///
    /// An FP instruction exists only under an FP profile, only while
    /// `mstatus.FS` is not Off, and only in an implemented format. The
    /// rounding-mode rule (D5) is enforced by the FP engine before it writes
    /// any architectural state, so a reserved `rm` still traps without an
    /// FPR, `fcsr` or FS effect.
    pub(super) fn fp_encoding_is_legal(&self, instruction: &DecodedInstruction) -> bool {
        let Some(fp) = instruction.fp.as_ref() else {
            return false;
        };
        if !self.state.csr.has_fp() || self.state.csr.mstatus() & mstatus::FS == mstatus::FS_OFF {
            return false;
        }
        match fp.fmt {
            crate::decode::FpFormat::Single if self.isa.has_f() => {}
            crate::decode::FpFormat::Double if self.isa.has_d() => {}
            _ => return false,
        }
        !fp.op.requires_rva23_scalar() && self.state.csr.vs_fp_state_not_off()
    }

    /// True when `instruction` is an FP encoding owned by the active base profile,
    /// independent of dynamic `mstatus.FS == Off` gating (ADR-0005 §2.2.1).
    pub(super) fn is_base_profile_fp_encoding(&self, instruction: &DecodedInstruction) -> bool {
        if !matches!(
            instruction.opcode,
            Opcode::LoadFp
                | Opcode::StoreFp
                | Opcode::OpFp
                | Opcode::Madd
                | Opcode::Msub
                | Opcode::Nmsub
                | Opcode::Nmadd
        ) {
            return false;
        }
        let Some(fp) = instruction.fp.as_ref() else {
            return false;
        };
        if !self.state.csr.has_fp() {
            return false;
        }
        let fmt_ok = match fp.fmt {
            crate::decode::FpFormat::Half => false,
            crate::decode::FpFormat::Single => self.isa.has_f(),
            crate::decode::FpFormat::Double => self.isa.has_d(),
        };
        fmt_ok && !fp.op.requires_rva23_scalar()
    }

    /// Snapshots `SimpleMemory::write_generation` before a Hart-originated
    /// store on the unobserved native RAM route so non-page-table data stores
    /// preserve cached TLB entries while page-table stores invalidate them.
    #[inline]
    pub(super) fn begin_hart_store_tlb_tracking(
        &mut self,
        data_access: Option<(bool, u64, u64)>,
    ) -> Option<u64> {
        if !self.software_tlb_enabled() {
            return None;
        }
        if !matches!(data_access, Some((true, _, _))) {
            return None;
        }
        self.sync_software_tlb();
        self.native_ram_tlb
            .as_ref()
            .map(|binding| binding.write_gen.load(std::sync::atomic::Ordering::Acquire))
    }

    #[inline]
    pub(super) fn finish_hart_store_tlb_tracking(
        &mut self,
        pre_gen: Option<u64>,
        translated_pa: Option<u64>,
        data_access: Option<(bool, u64, u64)>,
        committed_port_store: bool,
    ) {
        if !committed_port_store {
            return;
        }
        let (Some(pre_gen), Some(paddr), Some((true, _, width))) =
            (pre_gen, translated_pa, data_access)
        else {
            return;
        };
        let Some(binding) = self.native_ram_tlb.as_ref() else {
            return;
        };
        // Only a store whose span lies wholly inside native RAM actually
        // committed a native-RAM write; MMIO/device stores never bump
        // `SimpleMemory::write_generation` and must never mask a concurrent
        // host PTE write.
        if !binding.contains_span(paddr, width as usize) {
            return;
        }
        if self.smp_mode {
            self.sync_caches_with_dirty_log();
            return;
        }
        let post_gen = binding.write_gen.load(std::sync::atomic::Ordering::Acquire);
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.note_hart_ram_write(paddr, width, pre_gen, post_gen);
        }
        if let Some(cache) = self.fast_cache.as_deref_mut() {
            if let Some(reason) = cache.note_hart_ram_write(paddr, width, pre_gen, post_gen) {
                if let Some(stats) = self.fast_stats.as_deref_mut() {
                    stats.record_cache_invalidation(reason);
                }
            }
        }
    }

    pub(super) fn finish_hart_multi_store_tlb_tracking(
        &mut self,
        pre_gen: Option<u64>,
        first_pa: u64,
        first_len: usize,
        second_span: Option<(u64, usize)>,
        writes: u64,
    ) {
        let Some(pre_gen) = pre_gen else {
            return;
        };
        let Some(binding) = self.native_ram_tlb.as_ref() else {
            return;
        };
        if !binding.contains_span(first_pa, first_len) {
            return;
        }
        if let Some((pa1, len1)) = second_span {
            if !binding.contains_span(pa1, len1) {
                return;
            }
        }
        if self.smp_mode {
            self.sync_caches_with_dirty_log();
            return;
        }
        let post_gen = binding.write_gen.load(std::sync::atomic::Ordering::Acquire);
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.note_hart_multi_ram_write(
                first_pa >> 12,
                second_span.map(|(pa1, _)| pa1 >> 12),
                writes,
                pre_gen,
                post_gen,
            );
        }
        if let Some(cache) = self.fast_cache.as_deref_mut() {
            if let Some(reason) = cache.note_hart_multi_ram_write(
                first_pa,
                first_len,
                second_span,
                writes,
                pre_gen,
                post_gen,
            ) {
                if let Some(stats) = self.fast_stats.as_deref_mut() {
                    stats.record_cache_invalidation(reason);
                }
            }
        }
    }

    /// Snapshots `SimpleMemory::write_generation` after synchronizing the
    /// software TLB on the unobserved native RAM route before committing
    /// extension RAM writes.
    #[inline]
    pub(super) fn begin_hart_ext_store_tracking(&mut self) -> Option<u64> {
        if !self.software_tlb_enabled() {
            return None;
        }
        let ram_gen = self
            .native_ram_tlb
            .as_ref()?
            .write_gen
            .load(std::sync::atomic::Ordering::Acquire);
        self.sync_software_tlb_with_ram_gen(ram_gen);
        Some(ram_gen)
    }

    /// Completes precise TLB and `FastBlockCache` tracking for a committed
    /// extension write batch `(paddr, len)` spans.
    #[inline]
    pub(super) fn finish_hart_ext_store_tracking(
        &mut self,
        pre_gen: Option<u64>,
        spans: &[(u64, usize)],
    ) -> ExtStoreTracking {
        let Some(binding) = self.native_ram_tlb.as_ref() else {
            return ExtStoreTracking::Untracked;
        };
        if spans.is_empty()
            || !spans
                .iter()
                .all(|&(paddr, len)| binding.contains_span(paddr, len))
        {
            if spans
                .iter()
                .any(|&(paddr, len)| binding.contains_span(paddr, len))
            {
                return ExtStoreTracking::Untracked;
            }
            return ExtStoreTracking::NonRam;
        }
        let Some(pre_gen) = pre_gen else {
            return ExtStoreTracking::Untracked;
        };
        if self.smp_mode {
            self.sync_caches_with_dirty_log();
            return ExtStoreTracking::TrackedNativeRam;
        }
        let post_gen = binding.write_gen.load(std::sync::atomic::Ordering::Acquire);
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            if spans.len() == 1 {
                let (paddr, len) = spans[0];
                tlb.note_hart_ram_write(paddr, len as u64, pre_gen, post_gen);
            } else {
                tlb.note_hart_ram_write_spans(spans, pre_gen, post_gen);
            }
        }
        if let Some(cache) = self.fast_cache.as_deref_mut() {
            let reason = if spans.len() == 1 {
                let (paddr, len) = spans[0];
                cache.note_hart_ram_write(paddr, len as u64, pre_gen, post_gen)
            } else {
                cache.note_hart_ram_write_spans(spans, pre_gen, post_gen)
            };
            if let Some(reason) = reason {
                if let Some(stats) = self.fast_stats.as_deref_mut() {
                    stats.record_cache_invalidation(reason);
                }
            }
        }
        ExtStoreTracking::TrackedNativeRam
    }
}
