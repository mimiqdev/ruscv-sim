//! `RiscvCore` Debug Mode control, register/memory access, and program buffer execution.

use super::*;

impl RiscvCore {
    /// Level-sensitive halt request sampled at the next instruction boundary.
    ///
    /// Debug 1.0 `dmcontrol.haltreq`. The Hart resumes only through
    /// [`Self::debug_resume`]. A later boundary halts again while the bit
    /// remains set.
    pub fn set_haltreq(&mut self, haltreq: bool) {
        self.debug.haltreq = haltreq;
    }

    pub fn haltreq(&self) -> bool {
        self.debug.haltreq
    }

    pub fn in_debug_mode(&self) -> bool {
        self.debug.halted
    }

    /// Read `dcsr` (`0x7b0`).
    pub fn dcsr(&self) -> u64 {
        self.debug.read_dcsr()
    }

    /// Debugger write of `dcsr`. Returns the value a later read observes.
    pub fn write_dcsr(&mut self, value: u64) -> u64 {
        self.debug.write_dcsr(value);
        self.debug.read_dcsr()
    }

    /// Read `dpc` (`0x7b1`).
    pub fn dpc(&self) -> u64 {
        self.debug.dpc
    }

    /// Debugger write of `dpc`. Bits 1:0 are read-only zero.
    pub fn write_dpc(&mut self, value: u64) -> u64 {
        self.debug.write_dpc(value)
    }

    /// Read `dscratch0` (`0x7b2`).
    pub fn dscratch0(&self) -> u64 {
        self.debug.dscratch0
    }

    pub fn write_dscratch0(&mut self, value: u64) {
        self.debug.dscratch0 = value;
    }

    /// Read `dscratch1` (`0x7b3`).
    pub fn dscratch1(&self) -> u64 {
        self.debug.dscratch1
    }

    pub fn write_dscratch1(&mut self, value: u64) {
        self.debug.dscratch1 = value;
    }

    /// Leave Debug Mode. Returns false when the Hart is not halted.
    ///
    /// PC becomes `dpc`. Privilege becomes `dcsr.prv`. `mstatus.MPRV` is
    /// cleared when the new privilege is below M. `haltreq` is not cleared.
    pub fn debug_resume(&mut self) -> bool {
        if !self.debug.halted {
            return false;
        }
        self.state.pc = self.debug.dpc;
        let privilege = self.debug.prv;
        if privilege != PrivilegeMode::Machine {
            let mstatus = self.state.csr.mstatus() & !crate::csr::mstatus::MPRV;
            self.state.csr.set_mstatus(mstatus);
            self.state.virtualized = self.hypervisor && self.debug.v;
        } else {
            self.state.virtualized = false;
            self.debug.v = false;
        }
        self.state.privilege = privilege;
        self.state.csr.set_privilege(privilege);
        self.state.csr.set_virtualized(self.state.virtualized);
        self.debug.halted = false;
        true
    }

    /// Debugger abstract 64-bit read of `f0`–`f31` (`aarsize` 3).
    ///
    /// `None` when the selected profile has no FP state: the register does
    /// not exist, which the DM reports as `cmderr` 3 (contract D10, Debug
    /// Spec 1.0 §3.7.1.1).
    pub fn debug_read_fpr64(&self, index: u8) -> Option<u64> {
        self.state
            .csr
            .has_fp()
            .then(|| self.state.fpr.read(usize::from(index)).bits())
    }

    /// Debugger abstract 32-bit read of `f0`–`f31` (`aarsize` 2).
    ///
    /// The raw low 32 bits are returned unchanged, as the ISA Manual
    /// specifies for a narrow transfer out of the register (contract D5,
    /// D10).  `None` when the selected profile has no FP state.
    pub fn debug_read_fpr32(&self, index: u8) -> Option<u32> {
        self.state
            .csr
            .has_fp()
            .then(|| self.state.fpr.read_raw_u32(usize::from(index)))
    }

    /// Debugger abstract 64-bit write of `f0`–`f31` (`aarsize` 3).
    ///
    /// Returns whether the register exists. `f0` is an ordinary register
    /// (contract D5).
    pub fn debug_write_fpr64(&mut self, index: u8, value: u64) -> bool {
        if !self.state.csr.has_fp() {
            return false;
        }
        self.state
            .fpr
            .write(usize::from(index), Fpr::from_bits(value));
        true
    }

    /// Debugger abstract 32-bit write of `f0`–`f31` (`aarsize` 2).
    ///
    /// The value is stored NaN-boxed: the upper 32 bits become ones (contract
    /// D5, D10).  Returns whether the register exists.
    pub fn debug_write_fpr32(&mut self, index: u8, value: u32) -> bool {
        if !self.state.csr.has_fp() {
            return false;
        }
        self.state.fpr.write_u32(usize::from(index), value);
        true
    }

    /// Debugger abstract read of a CSR (contract D10).
    ///
    /// Under an FP profile `fflags`, `frm` and `fcsr` are readable whether
    /// `mstatus.FS` is Off or not. Every other address keeps the ordinary
    /// M-mode abstract CSR semantics.
    pub fn debug_read_csr(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        self.read_csr_as_machine(addr)
    }

    /// Debugger abstract write of a CSR (contract D10).
    ///
    /// A write to `fflags`, `frm` or `fcsr` takes effect under an FP profile
    /// regardless of `mstatus.FS` and leaves FS unchanged.
    pub fn debug_write_csr(&mut self, addr: u16, value: u64) -> Result<(), crate::csr::CsrError> {
        self.write_csr_as_machine(addr, value)
    }

    /// Physical load for Abstract Access Memory.
    ///
    /// Debug Spec 1.0 §3.7.1.3. The access uses this hart's data port with
    /// no translation delta, so `mstatus.MPRV` and `satp` do not apply.
    /// A misaligned address returns [`DebugMemFault::Misaligned`] before the
    /// port is locked. A hart with no data port uses its legacy data memory,
    /// which is the M-mode load and store path on that hart (Debug Spec 1.0
    /// §3.7.1.3). Nothing here enters a trap or changes PC, privilege,
    /// or the counters. [`MemoryError::Unknown`] sets the same sticky
    /// [`Self::unresolved_physical_access`] latch as the instruction path.
    /// A later access returns [`DebugMemFault::Other`] without locking the
    /// port, and the next [`Self::step_outcome`] fails before retirement.
    pub fn debug_physical_load(&mut self, addr: u64, size: u32) -> Result<u64, DebugMemFault> {
        self.debug_physical(addr, size, None)
    }

    /// Physical store for Abstract Access Memory. See [`Self::debug_physical_load`].
    pub fn debug_physical_store(
        &mut self,
        addr: u64,
        size: u32,
        value: u64,
    ) -> Result<(), DebugMemFault> {
        self.debug_physical(addr, size, Some(value)).map(|_| ())
    }

    pub(super) fn debug_physical(
        &mut self,
        addr: u64,
        size: u32,
        store: Option<u64>,
    ) -> Result<u64, DebugMemFault> {
        // The instruction path refuses another turn after Unknown. Do the
        // same here, before the data port is locked.
        if self.unresolved_physical_access.is_some() {
            return Err(DebugMemFault::Other);
        }
        if !matches!(size, 1 | 2 | 4 | 8) {
            return Err(DebugMemFault::AccessFault);
        }
        // The hart rejects a misaligned data access before translation and
        // before the port (this file's execute path). Do the same here.
        if !addr.is_multiple_of(u64::from(size)) {
            return Err(DebugMemFault::Misaligned);
        }
        // The same choice `execute_instruction` makes. A port is the M-mode
        // path, including a PLIC claim. A core with no port uses the legacy
        // data memory, which is the path an M-mode load or store takes.
        // Debug Spec 1.0 §3.7.1.3: the access may fail only if that M-mode
        // access might fail.
        let result = if let Some(port) = self.data_access.clone() {
            let mut guard = port.lock().map_err(|_| DebugMemFault::Other)?;
            let mut adapter = self.physical_adapter(&mut *guard, None);
            Self::debug_sized_access(&mut adapter, addr, size, store)
        } else {
            let mut guard = self.data_mem.lock().map_err(|_| DebugMemFault::Other)?;
            let mut adapter = LegacyTypedMemoryAdapter::new(&mut *guard, self.base_addr);
            Self::debug_sized_access(&mut adapter, addr, size, store)
        };
        match result {
            Ok(value) => {
                if store.is_some() {
                    self.invalidate_tlb();
                }
                Ok(value)
            }
            Err(error) => Err(self.debug_mem_fault(error)),
        }
    }

    /// One aligned load or store through the hart's typed data view.
    pub(super) fn debug_sized_access(
        adapter: &mut dyn MemoryInterface,
        addr: u64,
        size: u32,
        store: Option<u64>,
    ) -> Result<u64, MemoryError> {
        if let Some(value) = store {
            match size {
                1 => adapter.write_byte(addr, value as u8),
                2 => adapter.write_half(addr, value as u16),
                4 => adapter.write_word(addr, value as u32),
                _ => adapter.write_dword(addr, value),
            }
            .map(|()| 0)
        } else {
            match size {
                1 => adapter.read_byte_zext(addr),
                2 => adapter.read_half_zext(addr),
                4 => adapter.read_word_zext(addr),
                _ => adapter.read_dword(addr),
            }
        }
    }

    /// Map a data-port error onto an abstract-command fault.
    ///
    /// Misaligned and target rejection stay the M-mode exception of Debug
    /// Spec 1.0 §3.7.1.3. Backend, protocol, and a poisoned lock are §3.14
    /// `cmderr` 7 and do not latch. `Unknown` may already have side effects,
    /// so it uses the instruction path's sticky terminal latch and is also
    /// `cmderr` 7.
    pub(super) fn debug_mem_fault(&mut self, error: MemoryError) -> DebugMemFault {
        match error {
            MemoryError::Misaligned(_, _) => DebugMemFault::Misaligned,
            MemoryError::Unknown(message) => {
                let _ = self.unresolved_physical_failure(self.state.pc, message);
                DebugMemFault::Other
            }
            MemoryError::Backend(_) | MemoryError::Protocol(_) => DebugMemFault::Other,
            _ => DebugMemFault::AccessFault,
        }
    }

    /// Execute one program-buffer opcode through the shared instruction engine.
    ///
    /// The Hart must be in Debug Mode. Execution uses M privilege, masked
    /// interrupts and no automatic counter charge. `pc` and privilege are
    /// restored so `dpc` sequencing is untouched. Explicit CSR, GPR and
    /// memory writes keep their effects.
    pub fn debug_execute(&mut self, word: u32) -> DebugExecOutcome {
        if !self.debug.halted {
            return DebugExecOutcome::Failure(SimulatorFailure {
                pc: self.state.pc,
                kind: SimulatorFailureKind::Invariant,
                message: "debug_execute requires Debug Mode".to_string(),
            });
        }
        if let Some(failure) = &self.unresolved_physical_access {
            return DebugExecOutcome::Failure(failure.clone());
        }
        if let Some(done) = self.debug_csr_instruction(word) {
            return done;
        }
        let saved_pc = self.state.pc;
        let saved_privilege = self.state.privilege;
        let saved_virtualized = self.state.virtualized;
        let saved_wfi = self.wfi_wait;
        let saved_observation = self.observation_demand;
        self.sync_csr_extension_metadata();
        self.observation_demand = false;
        self.memory_journal = None;
        self.state.privilege = PrivilegeMode::Machine;
        self.state.csr.set_privilege(PrivilegeMode::Machine);
        self.state.virtualized = false;
        self.state.csr.set_virtualized(false);
        self.debug_word = Some(word);
        let outcome = self.execute_instruction();
        self.debug_word = None;
        self.state.pc = saved_pc;
        self.state.privilege = saved_privilege;
        self.state.csr.set_privilege(saved_privilege);
        self.state.virtualized = saved_virtualized;
        self.state.csr.set_virtualized(saved_virtualized);
        self.wfi_wait = saved_wfi;
        self.observation_demand = saved_observation;
        self.state.regs[0] = 0;
        match outcome {
            StepOutcome::InstructionRetired(_) => DebugExecOutcome::Completed,
            StepOutcome::InstructionInProgress(_) => DebugExecOutcome::Failure(SimulatorFailure {
                pc: saved_pc,
                kind: SimulatorFailureKind::Invariant,
                message:
                    "InstructionInProgress is forbidden in Debug Mode program-buffer execution"
                        .to_string(),
            }),
            StepOutcome::DebugHalted { .. } => DebugExecOutcome::Ebreak,
            StepOutcome::TrapEntered(_) => DebugExecOutcome::Exception,
            StepOutcome::SimulatorFailure(failure) => DebugExecOutcome::Failure(failure),
            StepOutcome::Waiting => DebugExecOutcome::Completed,
        }
    }

    /// Zicsr access to the Hart-owned Sdext CSRs (`0x7b0`-`0x7b3`). Returns
    /// `None` for any other instruction so the shared engine handles it.
    pub(super) fn debug_csr_instruction(&mut self, word: u32) -> Option<DebugExecOutcome> {
        if word & 0x7f != 0x73 {
            return None;
        }
        let funct3 = (word >> 12) & 7;
        let csr = (word >> 20) as u16;
        if funct3 == 0 || funct3 == 4 || !(0x7b0..=0x7b3).contains(&csr) {
            return None;
        }
        let rd = ((word >> 7) & 0x1f) as usize;
        let field = ((word >> 15) & 0x1f) as usize;
        let operand = if funct3 >= 5 {
            field as u64
        } else {
            self.state.regs[field]
        };
        let old = match csr {
            0x7b0 => self.debug.read_dcsr(),
            0x7b1 => self.debug.dpc,
            0x7b2 => self.debug.dscratch0,
            _ => self.debug.dscratch1,
        };
        // CSRRW/CSRRWI always write. CSRRS/CSRRC (and immediates) write only
        // when the source field is nonzero.
        let new = match funct3 & 3 {
            1 => Some(operand),
            2 => (field != 0).then_some(old | operand),
            _ => (field != 0).then_some(old & !operand),
        };
        if let Some(value) = new {
            match csr {
                0x7b0 => self.debug.write_dcsr(value),
                0x7b1 => {
                    self.debug.write_dpc(value);
                }
                0x7b2 => self.debug.dscratch0 = value,
                _ => self.debug.dscratch1 = value,
            }
        }
        if rd != 0 {
            self.state.regs[rd] = old;
        }
        Some(DebugExecOutcome::Completed)
    }

    /// D6: control transfers, PC-dependent and privilege-changing opcodes
    /// are rejected in the program buffer.
    pub(super) fn debug_forbidden(instruction: &DecodedInstruction) -> bool {
        matches!(
            instruction.opcode,
            Opcode::Jal | Opcode::Jalr | Opcode::Branch | Opcode::Auipc
        ) || matches!(
            instruction.raw,
            0x0000_0073 | 0x3020_0073 | 0x1020_0073 | 0x7b20_0073
        )
    }
}
