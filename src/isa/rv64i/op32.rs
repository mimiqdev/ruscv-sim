//! RV64I 32-bit word operations (`OpImm32` and `Op32`), sign-extending results to 64 bits.

use crate::core::CoreState;
use crate::decode::{DecodedInstruction, Funct3};
use crate::execute::ExecuteError;

/// Evaluate RV64I `ADDW` / `ADDIW` (32-bit add sign-extended to 64 bits).
#[inline(always)]
pub fn eval_addw(a: u64, b: u64) -> u64 {
    (a as u32).wrapping_add(b as u32) as i32 as i64 as u64
}

/// Evaluate RV64I `SUBW` (32-bit subtract sign-extended to 64 bits).
#[inline(always)]
pub fn eval_subw(a: u64, b: u64) -> u64 {
    (a as u32).wrapping_sub(b as u32) as i32 as i64 as u64
}

/// Evaluate RV64I `SLLW` / `SLLIW` (32-bit shift left logical sign-extended to 64 bits).
#[inline(always)]
pub fn eval_sllw(a: u64, shamt: u32) -> u64 {
    (a as u32).wrapping_shl(shamt & 0x1F) as i32 as i64 as u64
}

/// Evaluate RV64I `SRLW` / `SRLIW` (32-bit shift right logical sign-extended to 64 bits).
#[inline(always)]
pub fn eval_srlw(a: u64, shamt: u32) -> u64 {
    (a as u32).wrapping_shr(shamt & 0x1F) as i32 as i64 as u64
}

/// Evaluate RV64I `SRAW` / `SRAIW` (32-bit shift right arithmetic sign-extended to 64 bits).
#[inline(always)]
pub fn eval_sraw(a: u64, shamt: u32) -> u64 {
    (a as i32).wrapping_shr(shamt & 0x1F) as i64 as u64
}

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

    let a = state.regs[rs1 as usize];
    let res = match funct3 {
        Funct3::AddSub => eval_addw(a, ((imm as i32) << 20 >> 20) as i64 as u64),
        Funct3::Sll => match instr.funct7 {
            Some(f7) if f7 != 0 => return Err(ExecuteError::IllegalInstruction),
            _ => eval_sllw(a, imm),
        },
        Funct3::SrlSra => match instr.funct7 {
            Some(0) => eval_srlw(a, imm),
            Some(0x20) => eval_sraw(a, imm),
            Some(_) => return Err(ExecuteError::IllegalInstruction),
            None => return Err(ExecuteError::InvalidOperation),
        },
        _ => return Err(ExecuteError::InvalidOperation),
    };

    if rd != 0 {
        state.regs[rd as usize] = res;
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

    let a = state.regs[rs1 as usize];
    let b = state.regs[rs2 as usize];
    let res = match (funct3, funct7) {
        (Funct3::AddSub, 0) => eval_addw(a, b),
        (Funct3::AddSub, 0x20) => eval_subw(a, b),
        (Funct3::Sll, 0) => eval_sllw(a, b as u32),
        (Funct3::SrlSra, 0) => eval_srlw(a, b as u32),
        (Funct3::SrlSra, 0x20) => eval_sraw(a, b as u32),
        (Funct3::AddSub | Funct3::Sll | Funct3::SrlSra, _) => {
            return Err(ExecuteError::IllegalInstruction);
        }
        _ => return Err(ExecuteError::InvalidOperation),
    };

    if rd != 0 {
        state.regs[rd as usize] = res;
    }
    Ok(())
}

#[cfg(test)]
#[path = "op32_tests.rs"]
mod tests;
