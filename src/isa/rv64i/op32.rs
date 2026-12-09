//! RV64I 32-bit word operations (`OpImm32` and `Op32`), sign-extending results to 64 bits.

use crate::core::CoreState;
use crate::decode::{DecodedInstruction, Funct3};
use crate::execute::ExecuteError;

/// Execute RV64I `OpImm32` (`ADDIW`, `SLLIW`, `SRLIW`, `SRAIW`).
#[inline]
pub fn exec_op_imm_32(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    _mem: &mut dyn crate::memory::MemoryInterface,
) -> Result<(), ExecuteError> {
    let (Some(rd), Some(rs1), Some(imm), Some(funct3)) =
        (instr.rd, instr.rs1, instr.imm, instr.funct3)
    else {
        return Err(ExecuteError::InvalidOperation);
    };

    let a = state.regs[rs1 as usize] as u32;
    let shamt = imm & 0x1F;
    let res = match funct3 {
        Funct3::AddSub => a.wrapping_add(((imm as i32) << 20 >> 20) as u32),
        Funct3::Sll => match instr.funct7 {
            Some(f7) if f7 != 0 => return Err(ExecuteError::IllegalInstruction),
            _ => a.wrapping_shl(shamt),
        },
        Funct3::SrlSra => match instr.funct7 {
            Some(0) => a.wrapping_shr(shamt),
            Some(0x20) => (a as i32).wrapping_shr(shamt) as u32,
            Some(_) => return Err(ExecuteError::IllegalInstruction),
            None => return Err(ExecuteError::InvalidOperation),
        },
        _ => return Err(ExecuteError::InvalidOperation),
    };

    if rd != 0 {
        state.regs[rd as usize] = (res as i32) as i64 as u64;
    }
    Ok(())
}

/// Execute RV64I `Op32` (`ADDW`, `SUBW`, `SLLW`, `SRLW`, `SRAW`).
#[inline]
pub fn exec_op_32(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    _mem: &mut dyn crate::memory::MemoryInterface,
) -> Result<(), ExecuteError> {
    let (Some(rd), Some(rs1), Some(rs2), Some(funct3), Some(funct7)) =
        (instr.rd, instr.rs1, instr.rs2, instr.funct3, instr.funct7)
    else {
        return Err(ExecuteError::InvalidOperation);
    };

    let a = state.regs[rs1 as usize] as u32;
    let b = state.regs[rs2 as usize] as u32;
    let shamt = b & 0x1F;
    let res = match (funct3, funct7) {
        (Funct3::AddSub, 0) => a.wrapping_add(b),
        (Funct3::AddSub, 0x20) => a.wrapping_sub(b),
        (Funct3::Sll, 0) => a.wrapping_shl(shamt),
        (Funct3::SrlSra, 0) => a.wrapping_shr(shamt),
        (Funct3::SrlSra, 0x20) => (a as i32).wrapping_shr(shamt) as u32,
        (Funct3::AddSub | Funct3::Sll | Funct3::SrlSra, _) => {
            return Err(ExecuteError::IllegalInstruction);
        }
        _ => return Err(ExecuteError::InvalidOperation),
    };

    if rd != 0 {
        state.regs[rd as usize] = (res as i32) as i64 as u64;
    }
    Ok(())
}

#[cfg(test)]
#[path = "op32_tests.rs"]
mod tests;
