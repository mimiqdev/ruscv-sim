//! RV64I upper-immediate instructions (`LUI`, `AUIPC`).

use crate::core::CoreState;
use crate::decode::DecodedInstruction;
use crate::execute::ExecuteError;

/// Evaluate `LUI` (sign-extended 32-bit upper immediate).
#[inline(always)]
pub fn eval_lui(imm: i32) -> u64 {
    imm as i64 as u64
}

/// Evaluate `AUIPC` (`pc + sign-extended 32-bit upper immediate`).
#[inline(always)]
pub fn eval_auipc(pc: u64, imm: i32) -> u64 {
    pc.wrapping_add(imm as i64 as u64)
}

/// Execute `LUI` (sign-extended 32-bit upper immediate into `rd`).
#[inline]
pub fn exec_lui(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    _mem: &mut dyn crate::memory::MemoryInterface,
) -> Result<(), ExecuteError> {
    let (Some(rd), Some(imm)) = (instr.rd, instr.imm) else {
        return Err(ExecuteError::InvalidOperation);
    };
    if rd != 0 {
        state.regs[rd as usize] = eval_lui(imm as i32);
    }
    Ok(())
}

/// Execute `AUIPC` (`pc + sign-extended upper immediate` into `rd`).
#[inline]
pub fn exec_auipc(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    _mem: &mut dyn crate::memory::MemoryInterface,
) -> Result<(), ExecuteError> {
    let (Some(rd), Some(imm)) = (instr.rd, instr.imm) else {
        return Err(ExecuteError::InvalidOperation);
    };
    if rd != 0 {
        state.regs[rd as usize] = eval_auipc(state.pc, imm as i32);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::{DecodedInstruction, InstructionFormat, Opcode};
    use crate::memory::SimpleMemory;

    fn create_test_instr(opcode: Opcode, rd: u8, imm: u32) -> DecodedInstruction {
        DecodedInstruction {
            raw: 0,
            format: InstructionFormat::UType,
            opcode,
            funct3: None,
            funct7: None,
            rs1: None,
            rs2: None,
            rs3: None,
            rd: Some(rd),
            imm: Some(imm),
            branch_taken: false,
            fp: None,
        }
    }

    #[test]
    fn test_lui_basic() {
        let mut state = CoreState::default();
        let instr = create_test_instr(Opcode::Lui, 1, 0x12345000);
        let mut mem = SimpleMemory::new(0x1000);

        exec_lui(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[1], 0x12345000);
    }

    #[test]
    fn test_lui_rd_zero() {
        let mut state = CoreState::default();
        let instr = create_test_instr(Opcode::Lui, 0, 0x12345000);
        let mut mem = SimpleMemory::new(0x1000);

        exec_lui(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[0], 0);
    }

    #[test]
    fn test_lui_negative() {
        let mut state = CoreState::default();
        // 0xFFF00000 as i32 is negative (-0x100000)
        let instr = create_test_instr(Opcode::Lui, 1, 0xFFF00000);
        let mut mem = SimpleMemory::new(0x1000);

        exec_lui(&instr, &mut state, &mut mem).unwrap();

        // Sign-extended to 64 bits
        assert_eq!(state.regs[1], 0xFFFFFFFFFFF00000);
    }

    #[test]
    fn test_auipc_basic() {
        let mut state = CoreState {
            pc: 0x1000,
            ..Default::default()
        };
        let instr = create_test_instr(Opcode::Auipc, 1, 0x00001000);
        let mut mem = SimpleMemory::new(0x1000);

        exec_auipc(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[1], 0x2000);
    }

    #[test]
    fn test_auipc_rd_zero() {
        let mut state = CoreState {
            pc: 0x1000,
            ..Default::default()
        };
        let instr = create_test_instr(Opcode::Auipc, 0, 0x12345000);
        let mut mem = SimpleMemory::new(0x1000);

        exec_auipc(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[0], 0);
    }

    #[test]
    fn test_auipc_large_offset() {
        let mut state = CoreState {
            pc: 0x1000,
            ..Default::default()
        };
        let instr = create_test_instr(Opcode::Auipc, 1, 0x12345000);
        let mut mem = SimpleMemory::new(0x1000);

        exec_auipc(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[1], 0x1000 + 0x12345000);
    }

    #[test]
    fn test_auipc_negative_offset() {
        let mut state = CoreState {
            pc: 0x100000,
            ..Default::default()
        };
        // 0xFFF00000 sign-extended is -0x100000
        let instr = create_test_instr(Opcode::Auipc, 1, 0xFFF00000);
        let mut mem = SimpleMemory::new(0x1000);

        exec_auipc(&instr, &mut state, &mut mem).unwrap();

        // 0x100000 + (-0x100000) = 0
        assert_eq!(state.regs[1], 0);
    }
}
