//! RV64I register and immediate shift operations (`SLL[I]`, `SRL[I]`, `SRA[I]`).

use crate::core::CoreState;
use crate::decode::{DecodedInstruction, Funct3};
use crate::execute::ExecuteError;

/// Evaluate RV64I 64-bit shift left logical (`SLL` / `SLLI`).
#[inline(always)]
pub fn eval_sll(a: u64, shamt: u32) -> u64 {
    a.wrapping_shl(shamt & 0x3F)
}

/// Evaluate RV64I 64-bit shift right logical (`SRL` / `SRLI`).
#[inline(always)]
pub fn eval_srl(a: u64, shamt: u32) -> u64 {
    a.wrapping_shr(shamt & 0x3F)
}

/// Evaluate RV64I 64-bit shift right arithmetic (`SRA` / `SRAI`).
#[inline(always)]
pub fn eval_sra(a: u64, shamt: u32) -> u64 {
    (a as i64).wrapping_shr(shamt & 0x3F) as u64
}

/// Execute RV64I R-type shift operations (`SLL`, `SRL`, `SRA`).
#[inline]
pub fn exec_shift(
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
    let shamt = state.regs[rs2 as usize] as u32;
    let result = match (funct3, funct7) {
        (Funct3::Sll, 0) => eval_sll(a, shamt),
        (Funct3::SrlSra, 0) => eval_srl(a, shamt),
        (Funct3::SrlSra, 0x20) => eval_sra(a, shamt),
        (Funct3::Sll | Funct3::SrlSra, _) => return Err(ExecuteError::IllegalInstruction),
        _ => return Err(ExecuteError::InvalidOperation),
    };

    if rd != 0 {
        state.regs[rd as usize] = result;
    }
    Ok(())
}

/// Execute RV64I I-type shift operations (`SLLI`, `SRLI`, `SRAI`).
#[inline]
pub fn exec_shift_imm(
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
    let result = match funct3 {
        Funct3::Sll => match instr.funct7 {
            Some(f7) if (f7 & 0x7E) != 0 => return Err(ExecuteError::IllegalInstruction),
            _ => eval_sll(a, imm),
        },
        Funct3::SrlSra => match instr.funct7 {
            Some(f7) if (f7 & 0x7E) == 0 => eval_srl(a, imm),
            Some(f7) if (f7 & 0x7E) == 0x20 => eval_sra(a, imm),
            Some(_) => return Err(ExecuteError::IllegalInstruction),
            None => return Err(ExecuteError::InvalidOperation),
        },
        _ => return Err(ExecuteError::InvalidOperation),
    };

    if rd != 0 {
        state.regs[rd as usize] = result;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::{DecodedInstruction, Funct3, InstructionFormat, Opcode};
    use crate::memory::SimpleMemory;

    fn create_test_instr_r(
        funct3: Funct3,
        funct7: u8,
        rs1: u8,
        rs2: u8,
        rd: u8,
    ) -> DecodedInstruction {
        DecodedInstruction {
            raw: 0,
            format: InstructionFormat::RType,
            opcode: Opcode::Op,
            funct3: Some(funct3),
            funct7: Some(funct7),
            rs1: Some(rs1),
            rs2: Some(rs2),
            rs3: None,
            rd: Some(rd),
            imm: None,
            branch_taken: false,
            fp: None,
        }
    }

    fn create_test_instr_i(
        funct3: Funct3,
        funct7: Option<u8>,
        rs1: u8,
        rd: u8,
        imm: u32,
    ) -> DecodedInstruction {
        DecodedInstruction {
            raw: 0,
            format: InstructionFormat::IType,
            opcode: Opcode::OpImm,
            funct3: Some(funct3),
            funct7,
            rs1: Some(rs1),
            rs2: None,
            rs3: None,
            rd: Some(rd),
            imm: Some(imm),
            branch_taken: false,
            fp: None,
        }
    }

    #[test]
    fn test_sll() {
        let mut state = CoreState::default();
        state.regs[1] = 0b0000_0001;
        state.regs[2] = 4;

        let instr = create_test_instr_r(Funct3::Sll, 0, 1, 2, 3);
        let mut mem = SimpleMemory::new(0x1000);

        exec_shift(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[3], 16);
    }

    #[test]
    fn test_srl() {
        let mut state = CoreState::default();
        state.regs[1] = 0b1_0000_0000;
        state.regs[2] = 4;

        let instr = create_test_instr_r(Funct3::SrlSra, 0, 1, 2, 3);
        let mut mem = SimpleMemory::new(0x1000);

        exec_shift(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[3], 16);
    }

    #[test]
    fn test_srl_with_negative_value() {
        let mut state = CoreState::default();
        state.regs[1] = 0xFFFFFFF0;
        state.regs[2] = 4;

        let instr = create_test_instr_r(Funct3::SrlSra, 0, 1, 2, 3);
        let mut mem = SimpleMemory::new(0x1000);

        exec_shift(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[3], 0x0FFFFFFF);
    }

    #[test]
    fn test_sra() {
        let mut state = CoreState::default();
        state.regs[1] = 0xFFFF_FFFF_FFFF_FFF0;
        state.regs[2] = 4;

        let instr = create_test_instr_r(Funct3::SrlSra, 0x20, 1, 2, 3);
        let mut mem = SimpleMemory::new(0x1000);

        exec_shift(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[3], 0xFFFF_FFFF_FFFF_FFFF);
        assert_eq!(state.regs[3] as i64, -1);
    }

    #[test]
    fn test_sra_with_positive_value() {
        let mut state = CoreState::default();
        state.regs[1] = 256;
        state.regs[2] = 4;

        let instr = create_test_instr_r(Funct3::SrlSra, 0x20, 1, 2, 3);
        let mut mem = SimpleMemory::new(0x1000);

        exec_shift(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[3], 16);
    }

    #[test]
    fn test_slli() {
        let mut state = CoreState::default();
        state.regs[1] = 0b0000_0001;

        let instr = create_test_instr_i(Funct3::Sll, None, 1, 2, 4);
        let mut mem = SimpleMemory::new(0x1000);

        exec_shift_imm(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[2], 16);
    }

    #[test]
    fn test_srli() {
        let mut state = CoreState::default();
        state.regs[1] = 0b1_0000_0000;

        let instr = create_test_instr_i(Funct3::SrlSra, Some(0x00), 1, 2, 4);
        let mut mem = SimpleMemory::new(0x1000);

        exec_shift_imm(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[2], 16);
    }

    #[test]
    fn test_srai() {
        let mut state = CoreState::default();
        state.regs[1] = 0xFFFF_FFFF_FFFF_FFF0;

        let instr = create_test_instr_i(Funct3::SrlSra, Some(0x20), 1, 2, 4);
        let mut mem = SimpleMemory::new(0x1000);

        exec_shift_imm(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[2], 0xFFFF_FFFF_FFFF_FFFF);
        assert_eq!(state.regs[2] as i64, -1);
    }

    #[test]
    fn test_srai_with_positive() {
        let mut state = CoreState::default();
        state.regs[1] = 256;

        let instr = create_test_instr_i(Funct3::SrlSra, Some(0x20), 1, 2, 4);
        let mut mem = SimpleMemory::new(0x1000);

        exec_shift_imm(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[2], 16);
    }

    #[test]
    fn test_shamt_masking() {
        let mut state = CoreState::default();
        state.regs[1] = 1;
        // RV64I uses 6-bit shamt mask (0x3F), so 0x28 = 40 means shift by 40
        state.regs[2] = 0x12345628; // lower 6 bits = 0x28 = 40

        let instr = create_test_instr_r(Funct3::Sll, 0, 1, 2, 3);
        let mut mem = SimpleMemory::new(0x1000);

        exec_shift(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[3], 1u64.wrapping_shl(40));
    }

    #[test]
    fn test_rd_zero() {
        let mut state = CoreState::default();
        state.regs[1] = 0b0000_0001;
        state.regs[2] = 4;

        let instr = create_test_instr_r(Funct3::Sll, 0, 1, 2, 0);
        let mut mem = SimpleMemory::new(0x1000);

        exec_shift(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[0], 0);
    }
}
