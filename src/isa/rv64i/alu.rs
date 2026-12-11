//! RV64I register and immediate ALU operations.

use crate::core::CoreState;
use crate::decode::{DecodedInstruction, Funct3};
use crate::execute::ExecuteError;

/// Evaluate RV64I `ADD` / `ADDI`.
#[inline(always)]
pub fn eval_add(a: u64, b: u64) -> u64 {
    a.wrapping_add(b)
}

/// Evaluate RV64I `SUB`.
#[inline(always)]
pub fn eval_sub(a: u64, b: u64) -> u64 {
    a.wrapping_sub(b)
}

/// Evaluate RV64I `SLT` / `SLTI` (signed less-than).
#[inline(always)]
pub fn eval_slt(a: u64, b: u64) -> u64 {
    u64::from((a as i64) < (b as i64))
}

/// Evaluate RV64I `SLTU` / `SLTIU` (unsigned less-than).
#[inline(always)]
pub fn eval_sltu(a: u64, b: u64) -> u64 {
    u64::from(a < b)
}

/// Evaluate RV64I `XOR` / `XORI`.
#[inline(always)]
pub fn eval_xor(a: u64, b: u64) -> u64 {
    a ^ b
}

/// Evaluate RV64I `OR` / `ORI`.
#[inline(always)]
pub fn eval_or(a: u64, b: u64) -> u64 {
    a | b
}

/// Evaluate RV64I `AND` / `ANDI`.
#[inline(always)]
pub fn eval_and(a: u64, b: u64) -> u64 {
    a & b
}

/// Execute RV64I R-type ALU operations (`ADD`/`SUB`/`SLT`/`SLTU`/`XOR`/`OR`/`AND`).
#[inline]
pub fn exec_op(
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
    let result = match funct3 {
        Funct3::AddSub if funct7 == 0 => eval_add(a, b),
        Funct3::AddSub if funct7 == 0x20 => eval_sub(a, b),
        Funct3::Slt if funct7 == 0 => eval_slt(a, b),
        Funct3::Sltu if funct7 == 0 => eval_sltu(a, b),
        Funct3::Xor if funct7 == 0 => eval_xor(a, b),
        Funct3::Or if funct7 == 0 => eval_or(a, b),
        Funct3::And if funct7 == 0 => eval_and(a, b),
        _ => return Err(ExecuteError::IllegalInstruction),
    };

    if rd != 0 {
        state.regs[rd as usize] = result;
    }
    Ok(())
}

/// Execute RV64I I-type ALU operations (`ADDI`/`SLTI`/`SLTIU`/`XORI`/`ORI`/`ANDI`).
#[inline]
pub fn exec_op_imm(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    _mem: &mut dyn crate::memory::MemoryInterface,
) -> Result<(), ExecuteError> {
    let (Some(rd), Some(rs1), Some(imm), Some(funct3)) =
        (instr.rd, instr.rs1, instr.imm, instr.funct3)
    else {
        return Err(ExecuteError::InvalidOperation);
    };

    let imm_i = ((imm as i32) << 20 >> 20) as i64;
    let imm_u = imm_i as u64;
    let result = match funct3 {
        Funct3::AddSub => eval_add(state.regs[rs1 as usize], imm_u),
        Funct3::Slt => eval_slt(state.regs[rs1 as usize], imm_u),
        Funct3::Sltu => eval_sltu(state.regs[rs1 as usize], imm_u),
        Funct3::Xor => eval_xor(state.regs[rs1 as usize], imm_u),
        Funct3::Or => eval_or(state.regs[rs1 as usize], imm_u),
        Funct3::And => eval_and(state.regs[rs1 as usize], imm_u),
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
        opcode: Opcode,
        funct3: Option<Funct3>,
        funct7: Option<u8>,
        rs1: Option<u8>,
        rs2: Option<u8>,
        rd: Option<u8>,
    ) -> DecodedInstruction {
        DecodedInstruction {
            raw: 0,
            format: InstructionFormat::RType,
            opcode,
            funct3,
            funct7,
            rs1,
            rs2,
            rs3: None,
            rd,
            imm: None,
            branch_taken: false,
            fp: None,
        }
    }

    fn create_test_instr_i(
        opcode: Opcode,
        funct3: Option<Funct3>,
        rs1: Option<u8>,
        rd: Option<u8>,
        imm: Option<u32>,
    ) -> DecodedInstruction {
        DecodedInstruction {
            raw: 0,
            format: InstructionFormat::IType,
            opcode,
            funct3,
            funct7: None,
            rs1,
            rs2: None,
            rs3: None,
            rd,
            imm,
            branch_taken: false,
            fp: None,
        }
    }

    #[test]
    fn test_add() {
        let mut state = CoreState::default();
        state.regs[1] = 10;
        state.regs[2] = 20;

        let instr = create_test_instr_r(
            Opcode::Op,
            Some(Funct3::AddSub),
            Some(0),
            Some(1),
            Some(2),
            Some(3),
        );
        let mut mem = SimpleMemory::new(0x1000);

        exec_op(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[3], 30);
    }

    #[test]
    fn test_sub() {
        let mut state = CoreState::default();
        state.regs[1] = 20;
        state.regs[2] = 10;

        let instr = create_test_instr_r(
            Opcode::Op,
            Some(Funct3::AddSub),
            Some(0x20),
            Some(1),
            Some(2),
            Some(3),
        );
        let mut mem = SimpleMemory::new(0x1000);

        exec_op(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[3], 10);
    }

    #[test]
    fn test_slt() {
        let mut state = CoreState::default();
        state.regs[1] = 3;
        state.regs[2] = 5;

        let instr = create_test_instr_r(
            Opcode::Op,
            Some(Funct3::Slt),
            Some(0),
            Some(1),
            Some(2),
            Some(3),
        );
        let mut mem = SimpleMemory::new(0x1000);

        exec_op(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[3], 1);
    }

    #[test]
    fn test_sltu() {
        let mut state = CoreState::default();
        state.regs[1] = 3;
        state.regs[2] = 5;

        let instr = create_test_instr_r(
            Opcode::Op,
            Some(Funct3::Sltu),
            Some(0),
            Some(1),
            Some(2),
            Some(3),
        );
        let mut mem = SimpleMemory::new(0x1000);

        exec_op(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[3], 1);
    }

    #[test]
    fn test_xor() {
        let mut state = CoreState::default();
        state.regs[1] = 0b1100_0000;
        state.regs[2] = 0b1010_1010;

        let instr = create_test_instr_r(
            Opcode::Op,
            Some(Funct3::Xor),
            Some(0),
            Some(1),
            Some(2),
            Some(3),
        );
        let mut mem = SimpleMemory::new(0x1000);

        exec_op(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[3], 0b0110_1010);
    }

    #[test]
    fn test_or() {
        let mut state = CoreState::default();
        state.regs[1] = 0b1100_0000;
        state.regs[2] = 0b1010_1010;

        let instr = create_test_instr_r(
            Opcode::Op,
            Some(Funct3::Or),
            Some(0),
            Some(1),
            Some(2),
            Some(3),
        );
        let mut mem = SimpleMemory::new(0x1000);

        exec_op(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[3], 0b1110_1010);
    }

    #[test]
    fn test_and() {
        let mut state = CoreState::default();
        state.regs[1] = 0b1111_1111_0000_0000;
        state.regs[2] = 0b1010_1010_1010_1010;

        let instr = create_test_instr_r(
            Opcode::Op,
            Some(Funct3::And),
            Some(0),
            Some(1),
            Some(2),
            Some(3),
        );
        let mut mem = SimpleMemory::new(0x1000);

        exec_op(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[3], 0xAA00);
    }

    #[test]
    fn test_addi() {
        let mut state = CoreState::default();
        state.regs[1] = 10;

        let instr = create_test_instr_i(
            Opcode::OpImm,
            Some(Funct3::AddSub),
            Some(1),
            Some(2),
            Some(5),
        );
        let mut mem = SimpleMemory::new(0x1000);

        exec_op_imm(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[2], 15);
    }

    #[test]
    fn test_addi_negative() {
        let mut state = CoreState::default();
        state.regs[1] = 10;

        let instr = create_test_instr_i(
            Opcode::OpImm,
            Some(Funct3::AddSub),
            Some(1),
            Some(2),
            Some((-3i32) as u32),
        );
        let mut mem = SimpleMemory::new(0x1000);

        exec_op_imm(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[2] as i32, 7);
    }

    #[test]
    fn test_slti() {
        let mut state = CoreState::default();
        state.regs[1] = 3;

        let instr =
            create_test_instr_i(Opcode::OpImm, Some(Funct3::Slt), Some(1), Some(2), Some(5));
        let mut mem = SimpleMemory::new(0x1000);

        exec_op_imm(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[2], 1);
    }

    #[test]
    fn test_sltiu() {
        let mut state = CoreState::default();
        state.regs[1] = 3;

        let instr =
            create_test_instr_i(Opcode::OpImm, Some(Funct3::Sltu), Some(1), Some(2), Some(5));
        let mut mem = SimpleMemory::new(0x1000);

        exec_op_imm(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[2], 1);
    }

    #[test]
    fn test_xori() {
        let mut state = CoreState::default();
        state.regs[1] = 0b1100_0000;

        let instr = create_test_instr_i(
            Opcode::OpImm,
            Some(Funct3::Xor),
            Some(1),
            Some(2),
            Some(0b1010_1010),
        );
        let mut mem = SimpleMemory::new(0x1000);

        exec_op_imm(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[2], 0b0110_1010);
    }

    #[test]
    fn test_ori() {
        let mut state = CoreState::default();
        state.regs[1] = 0b1100_0000;

        let instr = create_test_instr_i(
            Opcode::OpImm,
            Some(Funct3::Or),
            Some(1),
            Some(2),
            Some(0b1010_1010),
        );
        let mut mem = SimpleMemory::new(0x1000);

        exec_op_imm(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[2], 0b1110_1010);
    }

    #[test]
    fn test_andi() {
        let mut state = CoreState::default();
        state.regs[1] = 0x0000_00FF;

        let instr = create_test_instr_i(
            Opcode::OpImm,
            Some(Funct3::And),
            Some(1),
            Some(2),
            Some(0x0AA),
        );
        let mut mem = SimpleMemory::new(0x1000);

        exec_op_imm(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[2], 0xAA);
    }

    #[test]
    fn test_rd_zero() {
        let mut state = CoreState::default();
        state.regs[1] = 10;
        state.regs[2] = 20;

        let instr = create_test_instr_r(
            Opcode::Op,
            Some(Funct3::AddSub),
            Some(0),
            Some(1),
            Some(2),
            Some(0),
        );
        let mut mem = SimpleMemory::new(0x1000);

        exec_op(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[0], 0);
    }

    #[test]
    fn test_op_imm_rejects_unhandled_funct3_before_indexing_rs1() {
        let mut state = CoreState::default();
        let instr =
            create_test_instr_i(Opcode::OpImm, Some(Funct3::Sll), Some(32), Some(1), Some(0));
        let mut mem = SimpleMemory::new(0x1000);
        assert!(matches!(
            exec_op_imm(&instr, &mut state, &mut mem),
            Err(ExecuteError::InvalidOperation)
        ));
    }
}
