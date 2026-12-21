//! Core architectural state and single-step outcome types.

use super::observation::FpCsrAlias;
use super::{
    hstatus, mstatus, translation, CsrFile, DebugCause, Fcsr, FpuRegisterFile, ReservationSet, Trap,
};

/// RISC-V privilege mode
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivilegeMode {
    User = 0,
    Supervisor = 1,
    Machine = 3,
}

/// Continuation selected for a completed synchronous trap boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrapContinuationPolicy {
    /// Consume the trap fact at the Runner boundary and execute the guest
    /// handler from the selected trap vector on the next turn.
    ContinueToGuestHandler,
}

/// Facts for one retired guest instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstructionRetired {
    /// Architectural PC before the instruction.
    pub pc: u64,
    /// Architectural PC after retirement.
    pub next_pc: u64,
    /// Instruction bits fetched by the Hart: the original 16-bit parcel for
    /// a compressed instruction, never its 32-bit expansion (contract D7).
    pub instruction: u32,
    /// Retired instruction length in bytes: 2 or 4 (contract D7).
    pub instruction_length: u8,
    /// Privilege in which the instruction started.
    pub privilege: PrivilegeMode,
    /// Privilege after retirement (different for a legal `MRET`).
    pub next_privilege: PrivilegeMode,
    /// Authoritative retirement counter after this boundary.
    pub minstret: u64,
    /// Whether this instruction explicitly wrote `minstret`.
    pub explicit_minstret_write: bool,
}

/// Facts for one non-terminal slice of a bounded resumable vector instruction
/// (ADR-0001 2026-12-10 amendment).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstructionInProgress {
    /// Architectural PC (unchanged across the slice).
    pub pc: u64,
    /// Instruction bits fetched by the Hart.
    pub instruction: u32,
    /// Instruction length in bytes (`2` or `4`).
    pub instruction_length: u8,
    /// Privilege in which the slice executed.
    pub privilege: PrivilegeMode,
    /// Authoritative `minstret` value (unincremented on this slice).
    pub minstret: u64,
}

/// Facts for one completed trap entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrapEntered {
    /// Architectural exception or interrupt cause.
    pub cause: Trap,
    /// PC of the faulting or interrupted instruction, or the faulting fetch.
    pub faulting_pc: u64,
    /// Diagnostic value committed to `mtval`.
    pub mtval: u64,
    /// Trap-vector target after entry.
    pub vector_pc: u64,
    /// Privilege before trap entry.
    pub source_privilege: PrivilegeMode,
    /// Privilege selected to handle the trap.
    pub handler_privilege: PrivilegeMode,
    /// Explicit continuation policy consumed by the Runner.
    pub continuation: TrapContinuationPolicy,
    /// Instruction bits when fetch/decode made them available: the original
    /// 16-bit parcel for a compressed instruction (contract D7).
    pub instruction: Option<u32>,
    /// Length in bytes of `instruction`, 2 or 4 when it is present.
    pub instruction_length: Option<u8>,
}

/// Typed simulator-side failure.  This is never converted into guest trap
/// state; the Runner reports it as an execution error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimulatorFailureKind {
    /// A host lock, allocation, or backend resource prevented completion.
    HostBackend,
    /// The encoding is legal for the profile but this implementation does not
    /// support that operation yet.
    UnsupportedLegalInstruction,
    /// The Hart or adapter violated an internal invariant.
    Invariant,
}

/// Facts for a step that could not complete architecturally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulatorFailure {
    /// PC at the start of the failed turn.
    pub pc: u64,
    /// Typed failure class.
    pub kind: SimulatorFailureKind,
    /// Diagnostic context for the Runner/frontend.
    pub message: String,
}

/// One and only one semantic Hart-step outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    /// One guest instruction retired exactly once.
    InstructionRetired(InstructionRetired),
    /// One non-terminal slice of a resumable vector instruction committed forward progress
    /// (`vstart` updated, `PC` unchanged, zero retirements).
    InstructionInProgress(InstructionInProgress),
    /// Architectural trap entry completed; no instruction retired.
    TrapEntered(TrapEntered),
    /// The Hart could not complete an architectural operation.
    SimulatorFailure(SimulatorFailure),
    /// A retired WFI is waiting. No instruction retired on this call.
    Waiting,
    /// The Hart is in Debug Mode.
    ///
    /// `completed_turn` is true only when this call retired an instruction or
    /// took a trap and then entered (single-step). A `haltreq` entry, an
    /// `ebreak` entry, and a call that finds the Hart already halted are not
    /// completed turns: `mtime`, `mcycle`, `minstret`, and
    /// `ExecutionResult.cycles` stay put (Debug 1.0 `dcsr.stopcount` /
    /// `stoptime`, privileged §3.1.10, contract D9).
    DebugHalted {
        cause: DebugCause,
        /// This call completed one Hart turn before the entry.
        completed_turn: bool,
    },
}

/// A debugger physical access failed without trapping.
///
/// Debug Spec 1.0 §3.7.1.3 maps an M-mode exception to `abstractcs.cmderr` 3.
/// `Misaligned` is the failure an M-mode load or store would report as an
/// address-misaligned exception (contract D15). `AccessFault` is every other
/// rejection of that M-mode access, including an unmapped address, a missing
/// data port, and a width the target refuses. `Other` is a simulator fault
/// (Debug Spec 1.0 §3.14 `cmderr` 7): a backend, protocol, or unknown
/// completion, or a poisoned data-port lock. Those are not M-mode exceptions.
/// An unknown completion may already have changed target state, which
/// `cmderr` 3 would report as not having happened.
/// Result of one program-buffer instruction. Not a guest retirement or trap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DebugExecOutcome {
    /// The instruction completed.
    Completed,
    /// EBREAK ended the buffer successfully.
    Ebreak,
    /// An exception stopped the buffer (`cmderr=3`). Guest trap state is unchanged.
    Exception,
    /// Host or backend failure, including unknown physical completion.
    Failure(SimulatorFailure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebugMemFault {
    /// `addr` is not a multiple of `size`. Checked before the data port.
    Misaligned,
    /// The physical data port is absent or the target rejected the access.
    AccessFault,
    /// The host could not complete the access, or cannot say whether it did.
    Other,
}

/// Descriptive aliases for callers that name the boundary after the Hart/core.
pub type HartStepOutcome = StepOutcome;
pub type CoreStepOutcome = StepOutcome;

/// RISC-V core state (RV64I)
#[derive(Debug, Clone)]
pub struct CoreState {
    /// 程序计数器 (64-bit for RV64)
    pub pc: u64,
    /// General purpose registers x0-x31 (64-bit for RV64)
    pub regs: [u64; 32],
    /// privilege mode
    pub privilege: PrivilegeMode,
    /// Hypervisor virtualization state (`V` bit: `false` = M/HS/U, `true` = VS/VU).
    pub virtualized: bool,
    /// CSR file
    pub csr: CsrFile,
    /// FPU register file (f0-f31)
    pub fpr: FpuRegisterFile,
    /// FCSR (Floating-Point Control and Status Register)
    pub fcsr: Fcsr,
    /// Track if last instruction was a taken branch (used to skip pc += 4)
    pub branch_taken: bool,
    /// Length in bytes of the instruction the Hart is executing (2 or 4).
    /// JAL/JALR link `pc + length` under the selected profile (contract D5).
    /// Architectural code outside a Hart step always sees 4.
    pub instruction_length: u8,
    /// The Hart's single atomic reservation record (dev-plan §5.4, C16/C23).
    ///
    /// A successful LR replaces it, an executed SC consumes it, and reset or
    /// image reload clears it because both install a fresh `CoreState`.  The
    /// record keys the exact reserved byte span by the address issued at the
    /// Hart's access route plus the LR-time committed-write snapshot.
    pub reservation: Option<ReservationSet>,
}

impl Default for CoreState {
    fn default() -> Self {
        Self {
            pc: 0x0000_0000_0000_0000,
            regs: [0; 32],
            privilege: PrivilegeMode::Machine,
            virtualized: false,
            csr: CsrFile::default(),
            fpr: FpuRegisterFile::new(),
            fcsr: Fcsr::new(),
            branch_taken: false,
            instruction_length: 4,
            reservation: None,
        }
    }
}

impl CoreState {
    /// Effective privilege for explicit data accesses (`mstatus.MPRV=1` in M-mode adopts `MPP`).
    #[inline]
    pub(crate) fn effective_data_privilege(&self) -> PrivilegeMode {
        let status = self.csr.mstatus();
        if self.privilege == PrivilegeMode::Machine && (status & mstatus::MPRV) != 0 {
            match (status >> mstatus::MPP_SHIFT) & 0b11 {
                0 => PrivilegeMode::User,
                1 => PrivilegeMode::Supervisor,
                _ => PrivilegeMode::Machine,
            }
        } else {
            self.privilege
        }
    }

    /// Synchronizes `self.csr`'s mirrored privilege and virtualization flags from
    /// `self.privilege` and `self.virtualized`. When `H` is disabled, preserves
    /// any caller-supplied `self.csr` privilege (existing non-H component tests)
    /// and clears virtualization; when `H` is enabled, updates privilege before
    /// virtualization so `PrivilegeMode::Machine` always forces `V = false`.
    pub fn sync_csr_mode(&mut self) {
        if !self.csr.hypervisor() {
            self.virtualized = false;
            self.csr.set_virtualized(false);
            return;
        }
        self.csr.set_privilege(self.privilege);
        self.csr.set_virtualized(self.virtualized);
        if self.privilege == PrivilegeMode::Machine {
            self.virtualized = false;
        }
    }

    /// True when the Hypervisor extension is enabled and explicit data accesses
    /// execute under guest virtualization (`V == 1`, or M-mode `MPRV=1 && MPP!=M && MPV=1`).
    #[inline]
    pub(crate) fn effective_data_virtualized(&self) -> bool {
        if !self.csr.hypervisor() {
            return false;
        }
        if self.privilege != PrivilegeMode::Machine {
            return self.virtualized;
        }
        let status = self.csr.mstatus();
        let mpp = (status >> mstatus::MPP_SHIFT) & 0b11;
        (status & mstatus::MPRV) != 0 && mpp != 0b11 && (status & mstatus::MPV) != 0
    }

    #[inline]
    fn is_effective_paged_in_mode(&self, priv_mode: PrivilegeMode, virtualized: bool) -> bool {
        if priv_mode == PrivilegeMode::Machine {
            return false;
        }
        // Pointer masking sign-extends only when stage-1 (`satp` / `vsatp`) translation is paged;
        // when `vsatp == Bare` (even with G-stage `hgatp` paged), addresses are guest-physical
        // and must be zero-extended (Privileged ISA Zpm §17.1).
        translation::PagingMode::from_satp_capped(
            self.csr.satp_for_virtualized(virtualized),
            self.csr.max_paging_mode(),
        )
        .is_paged()
    }

    /// Applies ratified pointer masking (`Smnpm`/`Ssnpm`/`Supm`) to an explicit data
    /// virtual address according to the effective data privilege and its active
    /// translation mode (`Bare` zero-extends; paged `Sv39`/`Sv48`/`Sv57` sign-extends).
    #[inline]
    pub(crate) fn mask_data_address(&self, addr: u64) -> u64 {
        if !self.csr.pointer_masking() {
            return addr;
        }
        let data_priv = self.effective_data_privilege();
        let data_v = self.effective_data_virtualized();
        let pmlen = self.csr.effective_data_pmlen_in_mode(data_priv, data_v);
        if pmlen == 0 {
            return addr;
        }
        let paged = self.is_effective_paged_in_mode(data_priv, data_v);
        translation::apply_pointer_mask(addr, pmlen, paged)
    }

    /// Applies pointer masking for `hlv.*`/`hlvx.*`/`hsv.*` according to
    /// `hstatus.HUPMM` (in U-mode with `HU=1`) or `henvcfg.PMM`/`senvcfg.PMM`
    /// selected by `hstatus.SPVP` (in M/HS-mode).
    #[inline]
    pub(crate) fn mask_hypervisor_data_address(&self, addr: u64) -> u64 {
        if !self.csr.pointer_masking() {
            return addr;
        }
        let pmlen = self.csr.effective_hlv_pmlen(self.privilege);
        if pmlen == 0 {
            return addr;
        }
        let spvp_priv = if (self.csr.hstatus() & hstatus::SPVP) != 0 {
            PrivilegeMode::Supervisor
        } else {
            PrivilegeMode::User
        };
        let paged = self.is_effective_paged_in_mode(spvp_priv, true);
        translation::apply_pointer_mask(addr, pmlen, paged)
    }

    /// The selected profile has architectural floating-point state.
    pub(super) fn fp_state_enabled(&self) -> bool {
        self.csr.has_fp()
    }

    /// The D6 legality rule for `fflags`/`frm`/`fcsr`.
    ///
    /// The three CSRs exist only under an FP profile.  Under an FP profile
    /// every access is illegal-instruction while `mstatus.FS` is Off.
    fn check_fp_csr(&self, addr: u16) -> Result<(), crate::csr::CsrError> {
        use crate::csr::CsrError;
        if !self.fp_state_enabled() {
            return Err(CsrError::InvalidAddress(addr));
        }
        if !self.csr.fp_state_not_off() {
            return Err(CsrError::FpStateDisabled(addr));
        }
        Ok(())
    }

    /// Read `fflags`, `frm` or `fcsr` out of the single architectural `fcsr`
    /// (contract D5).  Reserved `fcsr` bits read zero.
    pub(crate) fn read_fp_csr(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        self.check_fp_csr(addr)?;
        self.fp_csr_value(addr)
            .ok_or(crate::csr::CsrError::InvalidAddress(addr))
    }

    /// Write `fflags`, `frm` or `fcsr`, then set `mstatus.FS` to Dirty
    /// (contract D5/D6).  The caller decides whether the operation writes.
    pub(crate) fn write_fp_csr(
        &mut self,
        addr: u16,
        value: u64,
    ) -> Result<(), crate::csr::CsrError> {
        use crate::csr::unprivileged;
        self.check_fp_csr(addr)?;
        if !self.set_fp_csr_value(addr, value) {
            return Err(crate::csr::CsrError::InvalidAddress(addr));
        }
        // Contract D9: pinned Spike logs the underlying CSRs, so an `fcsr`
        // write is both an `frm` and an `fflags` write, and an equal-value
        // write is still a write.
        let (flags, frm) = (
            u64::from(self.fcsr.flags_bits()),
            u64::from(self.fcsr.frm_bits()),
        );
        match addr {
            unprivileged::FFLAGS => self.csr.observe_fp_csr_write(FpCsrAlias::Fflags, flags),
            unprivileged::FRM => self.csr.observe_fp_csr_write(FpCsrAlias::Frm, frm),
            _ => {
                self.csr.observe_fp_csr_write(FpCsrAlias::Fflags, flags);
                self.csr.observe_fp_csr_write(FpCsrAlias::Frm, frm);
            }
        }
        // D6: an instruction that writes `fflags`/`frm`/`fcsr` sets FS to
        // Dirty.  CSRRW/CSRRWI always write; CSRRS/CSRRC with rs1=x0 and
        // CSRRSI/CSRRCI with a zero immediate never reach this method.
        self.mark_fs_dirty();
        Ok(())
    }

    /// The architectural value of the three floating-point CSRs, without the
    /// profile or `mstatus.FS` legality check.  `None` for any other address.
    pub(super) fn fp_csr_value(&self, addr: u16) -> Option<u64> {
        use crate::csr::unprivileged;
        match addr {
            unprivileged::FFLAGS => Some(u64::from(self.fcsr.flags_bits())),
            unprivileged::FRM => Some(u64::from(self.fcsr.frm_bits())),
            unprivileged::FCSR => Some(u64::from(self.fcsr.read())),
            _ => None,
        }
    }

    /// Store the architectural `fflags`, `frm` or `fcsr` bits without the
    /// legality check and without the D6 FS-Dirty side effect.  Returns
    /// whether `addr` is one of the three.
    pub(super) fn set_fp_csr_value(&mut self, addr: u16, value: u64) -> bool {
        use crate::csr::unprivileged;
        match addr {
            unprivileged::FFLAGS => self.fcsr.write_flags_bits(value as u8),
            unprivileged::FRM => self.fcsr.write_frm_bits(value as u8),
            unprivileged::FCSR => self.fcsr.write(value as u32),
            _ => return false,
        }
        true
    }

    /// Set `mstatus.FS` (and `vsstatus.FS` when `V=1`) to Dirty as a Hart-owned transition (contract D6).
    pub(crate) fn mark_fs_dirty(&mut self) {
        self.csr.mark_fs_dirty();
    }
}
