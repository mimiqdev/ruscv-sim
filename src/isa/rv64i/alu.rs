//! RV64I register and immediate ALU operations.

use crate::core::CoreState;
use crate::decode::{DecodedInstruction, Funct3};
use crate::execute::ExecuteError;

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
        Funct3::AddSub if funct7 == 0 => a.wrapping_add(b),
        Funct3::AddSub if funct7 == 0x20 => a.wrapping_sub(b),
        Funct3::Slt if funct7 == 0 => u64::from((a as i64) < (b as i64)),
        Funct3::Sltu if funct7 == 0 => u64::from(a < b),
        Funct3::Xor if funct7 == 0 => a ^ b,
        Funct3::Or if funct7 == 0 => a | b,
        Funct3::And if funct7 == 0 => a & b,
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
        Funct3::AddSub => state.regs[rs1 as usize].wrapping_add(imm_u),
        Funct3::Slt => u64::from((state.regs[rs1 as usize] as i64) < imm_i),
        Funct3::Sltu => u64::from(state.regs[rs1 as usize] < imm_u),
        Funct3::Xor => state.regs[rs1 as usize] ^ imm_u,
        Funct3::Or => state.regs[rs1 as usize] | imm_u,
        Funct3::And => state.regs[rs1 as usize] & imm_u,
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
