//! RV64I System Operations
//!
//! This module implements the system instructions for RV64I:
//! - ECALL: Environment Call
//! - EBREAK: Environment Break
//! - CSR operations: CSRRW, CSRRS, CSRRC, CSRRWI, CSRRSI, CSRRCI
//! - Trap returns: MRET, SRET, URET

use crate::core::{CoreState, PrivilegeMode};
use crate::csr::{hstatus, machine, mstatus, supervisor, CsrAccess};
use crate::decode::DecodedInstruction;
use crate::execute::ExecuteError;

/// Execute system instructions (RV64I)
///
/// # Operations
/// - ECALL: Environment call (system call)
/// - EBREAK: Environment break (debugger breakpoint)
/// - CSRRW: CSR Read-Write
/// - CSRRS: CSR Read-Set
/// - CSRRC: CSR Read-Clear
/// - CSRRWI: CSR Read-Write Immediate
/// - CSRRSI: CSR Read-Set Immediate
/// - CSRRCI: CSR Read-Clear Immediate
#[inline]
pub fn exec_system(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    mem: &mut dyn crate::memory::MemoryInterface,
) -> Result<(), ExecuteError> {
    exec_system_with_csr_access(instr, state, mem).map(|_| ())
}

/// Execute a SYSTEM instruction and expose the CSR write classification.
///
/// The existing [`exec_system`] API remains the compatibility entry point.
/// The companion result distinguishes a read-only CSRRS/CSRRC from an
/// explicit write to `minstret` without this helper doing the retirement
/// accounting.
pub fn exec_system_with_csr_access(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    mem: &mut dyn crate::memory::MemoryInterface,
) -> Result<Option<CsrAccess>, ExecuteError> {
    state.sync_csr_mode();
    // For CSR instructions, imm contains CSR address (bits[31:20]).
    // For ECALL/EBREAK, imm contains the function code (0 or 1).
    let Some(imm) = instr.imm else {
        return Err(ExecuteError::InvalidOperation);
    };

    // Check funct3 to determine instruction type.
    let funct3 = ((instr.raw >> 12) & 0b111) as u8;

    // The FP CSRs are Hart state outside `CsrFile` when the base profile has FP state,
    // so their six CSR instructions resolve through the dedicated path (contract D5/D6).
    // On non-FP profiles (`!has_fp()`), fall through to `CsrFile` so any registered
    // standard extension claiming 0x001..=0x003 is reachable (ADR-0005 §2.3).
    if state.csr.has_fp() && matches!(funct3, 0b001..=0b011 | 0b101..=0b111) {
        let csr_addr = (imm & 0xFFF) as u16;
        if crate::csr::is_fp_csr(csr_addr) {
            return exec_fp_csr(instr, state, csr_addr, funct3);
        }
    }

    match funct3 {
        0b000 => {
            let fixed = matches!(
                instr.raw,
                0x0000_0073 | 0x0010_0073 | 0x3020_0073 | 0x1020_0073 | 0x1050_0073
            );
            let sfence = instr.raw & 0xfe00_7fff == 0x1200_0073;
            let svinval_fixed =
                state.csr.svinval() && matches!(instr.raw, 0x1800_0073 | 0x1810_0073);
            let sinval_vma = state.csr.svinval() && (instr.raw & 0xfe00_7fff == 0x1600_0073);
            let hfence = state.csr.hypervisor()
                && matches!(instr.raw & 0xfe00_7fff, 0x2200_0073 | 0x6200_0073);
            let hinval = state.csr.hypervisor()
                && state.csr.svinval()
                && matches!(instr.raw & 0xfe00_7fff, 0x2600_0073 | 0x6600_0073);
            // Everything else here is reserved (e.g. SFENCE.VMA/SINVAL.VMA/HFENCE.*/HINVAL.* with rd != 0,
            // Svinval instructions when svinval=false, HFENCE.* without H).
            if !fixed && !sfence && !svinval_fixed && !sinval_vma && !hfence && !hinval {
                return Err(ExecuteError::IllegalInstruction);
            }
            match imm {
                0 => Err(ExecuteError::Ecall),
                1 => Err(ExecuteError::Ebreak),
                0x302 => {
                    let target = exec_mret(instr, state, mem)?;
                    state.pc = target;
                    state.branch_taken = true;
                    Ok(None)
                }
                0x102 => {
                    // SRET
                    let target = exec_sret(instr, state, mem)?;
                    state.pc = target;
                    state.branch_taken = true;
                    Ok(None)
                }
                0x105 => {
                    // WFI traps IllegalInstruction in U-mode and when mstatus.TW=1 (in S/VS/VU);
                    // in V=1 with TW=0 it traps VirtualInstruction in VU-mode or VS-mode when VTW=1.
                    match state.privilege {
                        PrivilegeMode::User
                            if state.virtualized && (state.csr.mstatus() & mstatus::TW != 0) =>
                        {
                            Err(ExecuteError::IllegalInstruction)
                        }
                        PrivilegeMode::User if state.virtualized => {
                            Err(ExecuteError::VirtualInstruction)
                        }
                        PrivilegeMode::User => Err(ExecuteError::IllegalInstruction),
                        PrivilegeMode::Supervisor if state.csr.mstatus() & mstatus::TW != 0 => {
                            Err(ExecuteError::IllegalInstruction)
                        }
                        PrivilegeMode::Supervisor
                            if state.virtualized && (state.csr.hstatus() & hstatus::VTW != 0) =>
                        {
                            Err(ExecuteError::VirtualInstruction)
                        }
                        _ => Ok(None),
                    }
                }
                0x180 | 0x181 => {
                    // SFENCE.W.INVAL / SFENCE.INVAL.IR (Svinval 1.0): HS-qualified under V=1.
                    match state.privilege {
                        PrivilegeMode::User if state.virtualized => {
                            Err(ExecuteError::VirtualInstruction)
                        }
                        PrivilegeMode::User => Err(ExecuteError::IllegalInstruction),
                        _ => Ok(None),
                    }
                }
                imm if imm >> 5 == 0b000_1001 || imm >> 5 == 0b000_1011 => {
                    // SFENCE.VMA / SINVAL.VMA:
                    // - V=0: illegal in U, illegal in S when mstatus.TVM=1.
                    // - V=1: VirtualInstruction in VU or in VS when hstatus.VTVM=1 (mstatus.TVM ignored).
                    match state.privilege {
                        PrivilegeMode::User if state.virtualized => {
                            Err(ExecuteError::VirtualInstruction)
                        }
                        PrivilegeMode::User => Err(ExecuteError::IllegalInstruction),
                        PrivilegeMode::Supervisor
                            if state.virtualized && (state.csr.hstatus() & hstatus::VTVM != 0) =>
                        {
                            Err(ExecuteError::VirtualInstruction)
                        }
                        PrivilegeMode::Supervisor
                            if !state.virtualized && (state.csr.mstatus() & mstatus::TVM != 0) =>
                        {
                            Err(ExecuteError::IllegalInstruction)
                        }
                        _ => Ok(None),
                    }
                }
                imm if imm >> 5 == 0b001_0001 || imm >> 5 == 0b001_0011 => {
                    // HFENCE.VVMA / HINVAL.VVMA:
                    // - V=0: legal in M and HS (ignoring mstatus.TVM); illegal in U.
                    // - V=1: VirtualInstruction in VS and VU.
                    match state.privilege {
                        _ if state.virtualized => Err(ExecuteError::VirtualInstruction),
                        PrivilegeMode::User => Err(ExecuteError::IllegalInstruction),
                        _ => Ok(None),
                    }
                }
                imm if imm >> 5 == 0b011_0001 || imm >> 5 == 0b011_0011 => {
                    // HFENCE.GVMA / HINVAL.GVMA:
                    // - V=0: legal in M and HS (when mstatus.TVM=0); illegal in HS (TVM=1) and U.
                    // - V=1: VirtualInstruction in VS and VU.
                    match state.privilege {
                        _ if state.virtualized => Err(ExecuteError::VirtualInstruction),
                        PrivilegeMode::User => Err(ExecuteError::IllegalInstruction),
                        PrivilegeMode::Supervisor if (state.csr.mstatus() & mstatus::TVM) != 0 => {
                            Err(ExecuteError::IllegalInstruction)
                        }
                        _ => Ok(None),
                    }
                }
                _ => Err(ExecuteError::InvalidOperation),
            }
        }
        0b001 => exec_csrrw(instr, state, imm).map(Some),
        0b010 => exec_csrrs(instr, state, imm).map(Some),
        0b011 => exec_csrrc(instr, state, imm).map(Some),
        0b101 => exec_csrrwi(instr, state, imm).map(Some),
        0b110 => exec_csrrsi(instr, state, imm).map(Some),
        0b111 => exec_csrrci(instr, state, imm).map(Some),
        _ => Err(ExecuteError::InvalidOperation),
    }
}

/// Resolve a CSR instruction that targets `fflags`, `frm` or `fcsr`.
///
/// The three FP CSRs alias one architectural `fcsr` that the Hart keeps
/// beside `CsrFile` (contract D5), so their accesses are resolved here rather
/// than inside [`crate::csr::CsrFile`].  The write classification is part of
/// the architectural rule (D6): CSRRW/CSRRWI always write, CSRRS/CSRRC write
/// iff `rs1 != x0`, and CSRRSI/CSRRCI write iff the immediate is non-zero.
fn exec_fp_csr(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    csr_addr: u16,
    funct3: u8,
) -> Result<Option<CsrAccess>, ExecuteError> {
    let rs1 = instr.rs1.ok_or(ExecuteError::InvalidOperation)? as usize;
    let rd = instr.rd.ok_or(ExecuteError::InvalidOperation)? as usize;
    // The immediate forms encode the 5-bit unsigned immediate in the `rs1`
    // field; the register forms read `x[rs1]`.
    let source = match funct3 {
        0b101..=0b111 => rs1 as u64,
        _ => state.regs[rs1],
    };

    let skip_read = matches!(funct3, 0b001 | 0b101) && rd == 0;
    let old_value = if skip_read {
        None
    } else {
        Some(
            state
                .read_fp_csr(csr_addr)
                .map_err(ExecuteError::CsrError)?,
        )
    };

    let (perform_write, candidate) = match funct3 {
        0b001 => (true, source),                              // CSRRW
        0b010 => (rs1 != 0, old_value.unwrap() | source),     // CSRRS
        0b011 => (rs1 != 0, old_value.unwrap() & !source),    // CSRRC
        0b101 => (true, source),                              // CSRRWI
        0b110 => (source != 0, old_value.unwrap() | source),  // CSRRSI
        0b111 => (source != 0, old_value.unwrap() & !source), // CSRRCI
        _ => return Err(ExecuteError::InvalidOperation),
    };

    if perform_write {
        state
            .write_fp_csr(csr_addr, candidate)
            .map_err(ExecuteError::CsrError)?;
    }
    let new_value = if perform_write {
        state
            .read_fp_csr(csr_addr)
            .map_err(ExecuteError::CsrError)?
    } else {
        old_value.unwrap()
    };

    if let Some(old) = old_value {
        if rd != 0 {
            state.regs[rd] = old;
        }
    }
    Ok(Some(CsrAccess {
        addr: csr_addr,
        old_value,
        new_value,
        wrote: perform_write,
    }))
}

/// CSRRW - CSR Read-Write
fn exec_csrrw(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    imm: u32,
) -> Result<CsrAccess, ExecuteError> {
    let csr_addr = (imm & 0xFFF) as u16;
    let rs1 = instr.rs1.ok_or(ExecuteError::InvalidOperation)? as usize;
    let rd = instr.rd.ok_or(ExecuteError::InvalidOperation)? as usize;

    let rs1_value = state.regs[rs1];

    // CSRRW always performs an explicit write, including rs1=x0 and a
    // zero-valued source. When rd == x0, Zicsr performs zero architectural
    // reads (ADR-0005 §2.3.3).
    let access = if rd == 0 {
        state
            .csr
            .write_without_read(csr_addr, rs1_value)
            .map_err(ExecuteError::CsrError)?
    } else {
        let access = state
            .csr
            .write_with_access(csr_addr, rs1_value)
            .map_err(ExecuteError::CsrError)?;
        state.regs[rd] = access.old_value.unwrap_or(0);
        access
    };
    Ok(access)
}

/// CSRRS - CSR Read-Set
fn exec_csrrs(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    imm: u32,
) -> Result<CsrAccess, ExecuteError> {
    let csr_addr = (imm & 0xFFF) as u16;
    let rs1 = instr.rs1.ok_or(ExecuteError::InvalidOperation)? as usize;
    let rd = instr.rd.ok_or(ExecuteError::InvalidOperation)? as usize;

    let rs1_value = state.regs[rs1];

    // CSRRS classifies writes by source-register identity, not source value.
    // A non-x0 register containing zero is still an explicit write.
    let access = state
        .csr
        .read_set_classified(csr_addr, rs1_value, rs1 != 0)
        .map_err(ExecuteError::CsrError)?;

    // Write old value to rd (unless rd=x0).
    if rd != 0 {
        state.regs[rd] = access.old_value.unwrap_or(0);
    }
    Ok(access)
}

/// CSRRC - CSR Read-Clear
fn exec_csrrc(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    imm: u32,
) -> Result<CsrAccess, ExecuteError> {
    let csr_addr = (imm & 0xFFF) as u16;
    let rs1 = instr.rs1.ok_or(ExecuteError::InvalidOperation)? as usize;
    let rd = instr.rd.ok_or(ExecuteError::InvalidOperation)? as usize;

    let rs1_value = state.regs[rs1];

    // CSRRC has the same identity-based write rule as CSRRS.
    let access = state
        .csr
        .read_clear_classified(csr_addr, rs1_value, rs1 != 0)
        .map_err(ExecuteError::CsrError)?;

    // Write old value to rd (unless rd=x0).
    if rd != 0 {
        state.regs[rd] = access.old_value.unwrap_or(0);
    }
    Ok(access)
}

/// CSRRWI - CSR Read-Write Immediate
fn exec_csrrwi(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    imm: u32,
) -> Result<CsrAccess, ExecuteError> {
    let csr_addr = (imm & 0xFFF) as u16;
    let zimm = instr.rs1.ok_or(ExecuteError::InvalidOperation)? as u64;
    let rd = instr.rd.ok_or(ExecuteError::InvalidOperation)? as usize;

    // CSRRWI always performs an explicit write, including zimm=0. When rd == x0,
    // Zicsr performs zero architectural reads (ADR-0005 §2.3.3).
    let access = if rd == 0 {
        state
            .csr
            .write_without_read(csr_addr, zimm)
            .map_err(ExecuteError::CsrError)?
    } else {
        let access = state
            .csr
            .write_with_access(csr_addr, zimm)
            .map_err(ExecuteError::CsrError)?;
        state.regs[rd] = access.old_value.unwrap_or(0);
        access
    };
    Ok(access)
}

/// CSRRSI - CSR Read-Set Immediate
fn exec_csrrsi(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    imm: u32,
) -> Result<CsrAccess, ExecuteError> {
    let csr_addr = (imm & 0xFFF) as u16;
    let zimm = instr.rs1.ok_or(ExecuteError::InvalidOperation)? as u64;
    let rd = instr.rd.ok_or(ExecuteError::InvalidOperation)? as usize;

    // CSRRSI writes iff zimm is non-zero.
    let access = state
        .csr
        .read_set_classified(csr_addr, zimm, zimm != 0)
        .map_err(ExecuteError::CsrError)?;

    // Write old value to rd (unless rd=x0).
    if rd != 0 {
        state.regs[rd] = access.old_value.unwrap_or(0);
    }
    Ok(access)
}

/// CSRRCI - CSR Read-Clear Immediate
fn exec_csrrci(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    imm: u32,
) -> Result<CsrAccess, ExecuteError> {
    let csr_addr = (imm & 0xFFF) as u16;
    let zimm = instr.rs1.ok_or(ExecuteError::InvalidOperation)? as u64;
    let rd = instr.rd.ok_or(ExecuteError::InvalidOperation)? as usize;

    // CSRRCI writes iff zimm is non-zero.
    let access = state
        .csr
        .read_clear_classified(csr_addr, zimm, zimm != 0)
        .map_err(ExecuteError::CsrError)?;

    // Write old value to rd (unless rd=x0).
    if rd != 0 {
        state.regs[rd] = access.old_value.unwrap_or(0);
    }
    Ok(access)
}

/// MRET - Return from Machine mode trap.
///
/// MRET is a Machine-mode-only instruction.  This helper validates privilege and
/// returns a typed [`ExecuteError::IllegalInstruction`] for lower-privilege
/// callers; trap entry is deliberately left to the core/Runner boundary.
///
/// On a legal invocation it restores MIE from MPIE, sets MPIE, restores the
/// privilege encoded by MPP, clears MPP to User mode, applies the MPRV rule, and
/// returns the WARL-aligned MEPC value.  The caller owns the instruction PC
/// update and retirement accounting.
#[inline]
pub fn exec_mret(
    _instr: &DecodedInstruction,
    state: &mut CoreState,
    _mem: &mut dyn crate::memory::MemoryInterface,
) -> Result<u64, ExecuteError> {
    state.sync_csr_mode();
    // Privilege validation must precede all CSR reads and state changes.  In
    // particular, a lower-privilege MRET must not accidentally become a CSR
    // access failure or apply any return-side effects.
    if state.privilege != PrivilegeMode::Machine {
        return Err(ExecuteError::IllegalInstruction);
    }

    // Read all source state before staging the restoration.  The CSR file is
    // expected to carry the same current privilege as CoreState; no privilege
    // transition is committed until the MSTATUS write succeeds.
    let mstatus = state
        .csr
        .read(machine::MSTATUS)
        .map_err(ExecuteError::CsrError)?;
    let mepc = state
        .csr
        .read(machine::MEPC)
        .map_err(ExecuteError::CsrError)?;

    // Extract MPIE (bit 7) and MPP (bits 12:11).  The supported profile has
    // User, Supervisor, and Machine modes.
    let mpie = (mstatus >> 7) & 1;
    let mpp = (mstatus >> 11) & 0b11;
    let return_privilege = match mpp {
        0b00 => PrivilegeMode::User,
        0b01 => PrivilegeMode::Supervisor,
        0b11 => PrivilegeMode::Machine,
        // MPP is WARL state.  Preserve the historical compatibility fallback
        // for a reserved value rather than inventing a fourth CoreState mode.
        _ => PrivilegeMode::Machine,
    };

    let return_virtualized = state.csr.hypervisor()
        && return_privilege != PrivilegeMode::Machine
        && ((mstatus & mstatus::MPV) != 0);

    const MIE_BIT: u64 = 1 << 3;
    const MPIE_BIT: u64 = 1 << 7;
    const MPP_MASK: u64 = 0b11 << 11;
    const MPRV_BIT: u64 = 1 << 17;

    // Stage the complete MSTATUS transition.  MPIE is set to one regardless of
    // its prior value; MPRV is cleared only for returns below Machine mode.
    let mut new_mstatus = (mstatus & !MIE_BIT) | (mpie << 3);
    new_mstatus = (new_mstatus | MPIE_BIT) & !MPP_MASK;
    if state.csr.hypervisor() {
        new_mstatus &= !mstatus::MPV;
    }
    if return_privilege != PrivilegeMode::Machine {
        new_mstatus &= !MPRV_BIT;
    }

    // CsrFile::write is the only fallible commit in this helper.  Do not update
    // either privilege view until it has accepted the complete status value.
    state
        .csr
        .write(machine::MSTATUS, new_mstatus)
        .map_err(ExecuteError::CsrError)?;

    state.privilege = return_privilege;
    state.csr.set_privilege(return_privilege);
    state.virtualized = return_virtualized;
    state.csr.set_virtualized(return_virtualized);

    // MEPC is WARL-masked by CsrFile on every write: bit 0 always, bit 1
    // only under IALIGN=32 (contract D5). Mask defensively at the
    // architectural boundary with the same profile rule so this helper
    // remains aligned if the CSR backing implementation changes.
    Ok(mepc & !ialign_mask(state))
}

/// SRET - Return from Supervisor mode trap
///
/// Legal in M and in S; illegal in U, and illegal in S when `mstatus.TSR`
/// is 1.  Restores SIE from SPIE, sets SPIE to 1, returns to the privilege
/// in SPP, clears SPP, and clears MPRV because SPP always names a mode below
/// M.  The returned SEPC has bits 1:0 clear (IALIGN is 32).
///
/// # Returns
/// The new PC value (SEPC)
#[inline]
pub fn exec_sret(
    _instr: &DecodedInstruction,
    state: &mut CoreState,
    _mem: &mut dyn crate::memory::MemoryInterface,
) -> Result<u64, ExecuteError> {
    state.sync_csr_mode();
    let status = state.csr.mstatus();
    match state.privilege {
        PrivilegeMode::User if state.virtualized => {
            return Err(ExecuteError::VirtualInstruction);
        }
        PrivilegeMode::User => return Err(ExecuteError::IllegalInstruction),
        PrivilegeMode::Supervisor if !state.virtualized && (status & mstatus::TSR != 0) => {
            return Err(ExecuteError::IllegalInstruction);
        }
        PrivilegeMode::Supervisor
            if state.virtualized && (state.csr.hstatus() & hstatus::VTSR != 0) =>
        {
            return Err(ExecuteError::VirtualInstruction);
        }
        _ => {}
    }

    if state.virtualized {
        let vsepc = state
            .csr
            .read(supervisor::SEPC)
            .map_err(ExecuteError::CsrError)?;
        let vsstatus = state
            .csr
            .read(supervisor::SSTATUS)
            .map_err(ExecuteError::CsrError)?;

        let spie = (vsstatus & mstatus::SPIE) != 0;
        let return_privilege = if vsstatus & mstatus::SPP != 0 {
            PrivilegeMode::Supervisor
        } else {
            PrivilegeMode::User
        };

        let mut next = vsstatus & !(mstatus::SIE | mstatus::SPP);
        if spie {
            next |= mstatus::SIE;
        }
        next |= mstatus::SPIE;
        state.csr.set_vsstatus(next);
        if (status & mstatus::MPRV) != 0 {
            state.csr.set_mstatus(status & !mstatus::MPRV);
        }

        state.privilege = return_privilege;
        state.csr.set_privilege(return_privilege);
        return Ok(vsepc & !ialign_mask(state));
    }

    let sepc = state
        .csr
        .read(supervisor::SEPC)
        .map_err(ExecuteError::CsrError)?;

    let spie = (status & mstatus::SPIE) != 0;
    let return_privilege = if status & mstatus::SPP != 0 {
        PrivilegeMode::Supervisor
    } else {
        PrivilegeMode::User
    };
    let next_virtualized = if state.csr.hypervisor() {
        let hs = state.csr.hstatus();
        let spv = (hs & hstatus::SPV) != 0;
        state.csr.set_hstatus(hs & !hstatus::SPV);
        spv
    } else {
        false
    };

    let mut next = status & !(mstatus::SIE | mstatus::SPP | mstatus::MPRV);
    if spie {
        next |= mstatus::SIE;
    }
    next |= mstatus::SPIE;
    state.csr.set_mstatus(next);

    state.privilege = return_privilege;
    state.csr.set_privilege(return_privilege);
    state.virtualized = next_virtualized;
    state.csr.set_virtualized(next_virtualized);
    Ok(sepc & !ialign_mask(state))
}

/// The `xepc` return mask: bit 0 always, bit 1 only under IALIGN=32
/// (`misa.C` clear). Under IALIGN=16 the mask clears only bit 0
/// (contract D5).
fn ialign_mask(state: &CoreState) -> u64 {
    if state.csr.architectural_value(crate::csr::machine::MISA) & crate::csr::MISA_C_BIT != 0 {
        0b1
    } else {
        0b11
    }
}

/// URET - Return from User mode trap
///
/// This instruction is not part of the standard RISC-V privilege spec.
#[inline]
pub fn exec_uret(
    _instr: &DecodedInstruction,
    _state: &mut CoreState,
    _mem: &mut dyn crate::memory::MemoryInterface,
) -> Result<u64, ExecuteError> {
    // URET is not defined in standard RISC-V
    Err(ExecuteError::InvalidOperation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::{DecodedInstruction, InstructionFormat, Opcode};
    use crate::memory::SimpleMemory;

    fn create_test_instr(imm: u32) -> DecodedInstruction {
        DecodedInstruction {
            raw: (imm << 20) | 0x73,
            format: InstructionFormat::IType,
            opcode: Opcode::System,
            funct3: None,
            funct7: None,
            rs1: None,
            rs2: None,
            rs3: None,
            rd: None,
            imm: Some(imm),
            branch_taken: false,
            fp: None,
        }
    }

    fn create_csr_instr(funct3: u8, rd: u8, rs1: u8, csr: u16) -> DecodedInstruction {
        let raw = ((csr as u32) << 20)
            | ((rs1 as u32) << 15)
            | ((funct3 as u32) << 12)
            | ((rd as u32) << 7)
            | 0b111_0011;
        DecodedInstruction {
            raw,
            format: InstructionFormat::IType,
            opcode: Opcode::System,
            funct3: None,
            funct7: None,
            rs1: Some(rs1),
            rs2: None,
            rs3: None,
            rd: Some(rd),
            imm: Some(csr as u32),
            branch_taken: false,
            fp: None,
        }
    }

    #[test]
    fn test_ecall() {
        let mut state = CoreState::default();
        let instr = create_test_instr(0);
        let mut mem = SimpleMemory::new(0x1000);

        let result = exec_system(&instr, &mut state, &mut mem);

        assert!(matches!(result, Err(ExecuteError::Ecall)));
    }

    #[test]
    fn test_ebreak() {
        let mut state = CoreState::default();
        let instr = create_test_instr(1);
        let mut mem = SimpleMemory::new(0x1000);

        let result = exec_system(&instr, &mut state, &mut mem);

        assert!(matches!(result, Err(ExecuteError::Ebreak)));
    }

    #[test]
    fn test_csrrw() {
        let mut state = CoreState::default();
        state.regs[5] = 0x1234_5678;

        let instr = create_csr_instr(0b001, 10, 5, machine::MEPC);
        let mut mem = SimpleMemory::new(0x1000);

        let result = exec_system(&instr, &mut state, &mut mem);
        assert!(result.is_ok());

        // Check that MEPC was written with value from x5
        assert_eq!(state.csr.read(machine::MEPC).unwrap(), 0x1234_5678);

        // Check that x10 received the old value (0)
        assert_eq!(state.regs[10], 0);
    }

    #[test]
    fn test_csrrs() {
        let mut state = CoreState::default();
        state.csr.write(machine::MSTATUS, 0x0080).unwrap();
        state.regs[5] = 0x0008;

        let instr = create_csr_instr(0b010, 10, 5, machine::MSTATUS);
        let mut mem = SimpleMemory::new(0x1000);

        let result = exec_system(&instr, &mut state, &mut mem);
        assert!(result.is_ok());

        // SXL and UXL read 2 (0x0000_000A_0000_0000).
        assert_eq!(
            state.csr.read(machine::MSTATUS).unwrap(),
            0x0000_000A_0000_0088
        );
        assert_eq!(state.regs[10], 0x0000_000A_0000_0080);
    }

    #[test]
    fn test_csrrc() {
        let mut state = CoreState::default();
        state.csr.write(machine::MSTATUS, 0x0088).unwrap();
        state.regs[5] = 0x0008;

        let instr = create_csr_instr(0b011, 10, 5, machine::MSTATUS);
        let mut mem = SimpleMemory::new(0x1000);

        let result = exec_system(&instr, &mut state, &mut mem);
        assert!(result.is_ok());

        assert_eq!(
            state.csr.read(machine::MSTATUS).unwrap(),
            0x0000_000A_0000_0080
        );
        assert_eq!(state.regs[10], 0x0000_000A_0000_0088);
    }

    #[test]
    fn test_mret() {
        let mut state = CoreState::default();
        state.csr.write(machine::MEPC, 0x1000).unwrap();
        state.csr.write(machine::MSTATUS, 0x0000_0080).unwrap();

        let instr = DecodedInstruction {
            raw: 0x30200073,
            format: InstructionFormat::RType,
            opcode: Opcode::System,
            funct3: None,
            funct7: Some(0b001_1000),
            rs1: None,
            rs2: Some(0b00010),
            rs3: None,
            rd: None,
            imm: None,
            branch_taken: false,
            fp: None,
        };
        let mut mem = SimpleMemory::new(0x1000);

        let result = exec_mret(&instr, &mut state, &mut mem);

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 0x1000);

        assert_eq!(state.privilege, PrivilegeMode::User);
        assert_eq!(state.csr.get_privilege(), PrivilegeMode::User);
        state.csr.set_privilege(PrivilegeMode::Machine);
        let mstatus = state.csr.read(machine::MSTATUS).unwrap();
        assert_eq!((mstatus >> 3) & 1, 1);
        assert_eq!((mstatus >> 7) & 1, 1);
        state.csr.set_privilege(PrivilegeMode::User);
    }

    #[test]
    fn test_sret() {
        let mut state = CoreState {
            privilege: PrivilegeMode::Supervisor,
            ..Default::default()
        };
        state.csr.write(supervisor::SEPC, 0x1000).unwrap();
        state.csr.write(supervisor::SSTATUS, 0x0000_0020).unwrap();

        let instr = DecodedInstruction {
            raw: 0x10200073,
            format: InstructionFormat::RType,
            opcode: Opcode::System,
            funct3: None,
            funct7: Some(0b000_1000),
            rs1: None,
            rs2: Some(0b00010),
            rs3: None,
            rd: None,
            imm: None,
            branch_taken: false,
            fp: None,
        };
        let mut mem = SimpleMemory::new(0x1000);

        let result = exec_sret(&instr, &mut state, &mut mem);

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 0x1000);

        // SPP = 0 returns to U; SIE receives SPIE.
        assert_eq!(state.privilege, PrivilegeMode::User);
        assert_eq!((state.csr.mstatus() >> 1) & 1, 1);
    }

    #[test]
    fn test_sret_from_user_fails() {
        let mut state = CoreState {
            privilege: PrivilegeMode::User,
            ..Default::default()
        };

        let instr = DecodedInstruction {
            raw: 0x10200073,
            format: InstructionFormat::RType,
            opcode: Opcode::System,
            funct3: None,
            funct7: Some(0b000_1000),
            rs1: None,
            rs2: Some(0b00010),
            rs3: None,
            rd: None,
            imm: None,
            branch_taken: false,
            fp: None,
        };
        let mut mem = SimpleMemory::new(0x1000);

        let result = exec_sret(&instr, &mut state, &mut mem);

        assert!(matches!(result, Err(ExecuteError::IllegalInstruction)));
    }

    #[test]
    fn test_sret_sets_spie_clears_mprv_masks_sepc_and_honors_tsr() {
        let mut state = CoreState::default();
        // SPP = S, SPIE = 0, MPRV = 1; SEPC with low bits set.
        state
            .csr
            .write(machine::MSTATUS, mstatus::SPP | mstatus::MPRV)
            .unwrap();
        state.csr.write(supervisor::SEPC, 0x2000).unwrap();
        state.privilege = PrivilegeMode::Supervisor;
        state.csr.set_privilege(PrivilegeMode::Supervisor);
        let mut mem = SimpleMemory::new(0x10);
        let instr = DecodedInstruction::new(0x1020_0073);

        let target = exec_sret(&instr, &mut state, &mut mem).unwrap();
        assert_eq!(target, 0x2000);
        assert_eq!(state.privilege, PrivilegeMode::Supervisor);
        assert_eq!(state.csr.get_privilege(), PrivilegeMode::Supervisor);
        let status = state.csr.mstatus();
        assert_eq!(status & mstatus::SPIE, mstatus::SPIE);
        assert_eq!(status & (mstatus::SIE | mstatus::SPP | mstatus::MPRV), 0);

        // TSR = 1 makes S-mode SRET illegal without side effects.
        state.csr.set_mstatus(status | mstatus::TSR);
        let before = state.csr.mstatus();
        assert!(matches!(
            exec_sret(&instr, &mut state, &mut mem),
            Err(ExecuteError::IllegalInstruction)
        ));
        assert_eq!(state.csr.mstatus(), before);

        // TSR does not affect M-mode; SPP = 0 returns to U.
        state.privilege = PrivilegeMode::Machine;
        state.csr.set_privilege(PrivilegeMode::Machine);
        exec_sret(&instr, &mut state, &mut mem).unwrap();
        assert_eq!(state.privilege, PrivilegeMode::User);
    }
}
