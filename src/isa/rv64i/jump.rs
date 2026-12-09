//! RV64I jump instructions (`JAL`, `JALR`).

use crate::core::CoreState;
use crate::decode::DecodedInstruction;
use crate::execute::ExecuteError;

/// Execute `JAL` (21-bit signed PC-relative jump, linking `pc + instruction_length`).
#[inline]
pub fn exec_jal(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    _mem: &mut dyn crate::memory::MemoryInterface,
) -> Result<(), ExecuteError> {
    let (Some(rd), Some(imm)) = (instr.rd, instr.imm) else {
        return Err(ExecuteError::InvalidOperation);
    };
    let return_addr = state.pc.wrapping_add(u64::from(state.instruction_length));
    let target = state
        .pc
        .wrapping_add(((imm as i32) << 11 >> 11) as i64 as u64);
    if rd != 0 {
        state.regs[rd as usize] = return_addr;
    }
    state.pc = target;
    state.branch_taken = true;
    Ok(())
}

/// Execute `JALR` (indirect jump with LSB cleared, linking `pc + instruction_length`).
#[inline]
pub fn exec_jalr(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    _mem: &mut dyn crate::memory::MemoryInterface,
) -> Result<(), ExecuteError> {
    if let (Some(rd), Some(rs1), Some(imm)) = (instr.rd, instr.rs1, instr.imm) {
        let return_addr = state.pc.wrapping_add(u64::from(state.instruction_length));
        // Sign-extend the 12-bit immediate to 64 bits
        let imm_sext = ((imm as i32) << 20 >> 20) as i64 as u64;
        let target = (state.regs[rs1 as usize].wrapping_add(imm_sext)) & !1u64;

        if rd != 0 {
            state.regs[rd as usize] = return_addr;
        }
        state.pc = target;
        state.branch_taken = true;
        Ok(())
    } else {
        Err(ExecuteError::InvalidOperation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::{DecodedInstruction, InstructionFormat, Opcode};
    use crate::memory::SimpleMemory;

    fn create_test_instr_jal(rd: u8, imm: u32) -> DecodedInstruction {
        DecodedInstruction {
            raw: 0,
            format: InstructionFormat::JType,
            opcode: Opcode::Jal,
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

    fn create_test_instr_jalr(rd: u8, rs1: u8, imm: u32) -> DecodedInstruction {
        DecodedInstruction {
            raw: 0,
            format: InstructionFormat::IType,
            opcode: Opcode::Jalr,
            funct3: None,
            funct7: None,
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
    fn test_jal_basic() {
        let mut state = CoreState::default();
        let instr = create_test_instr_jal(1, 4);
        let mut mem = SimpleMemory::new(0x1000);

        exec_jal(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[1], 4);
        assert_eq!(state.pc, 4);
    }

    #[test]
    fn test_jal_with_offset() {
        let mut state = CoreState {
            pc: 0x1000,
            ..Default::default()
        };
        let instr = create_test_instr_jal(2, 0x200);
        let mut mem = SimpleMemory::new(0x1000);

        exec_jal(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[2], 0x1004);
        assert_eq!(state.pc, 0x1200);
    }

    #[test]
    fn test_jal_rd_zero() {
        let mut state = CoreState::default();
        let instr = create_test_instr_jal(0, 4);
        let mut mem = SimpleMemory::new(0x1000);

        exec_jal(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[0], 0);
        assert_eq!(state.pc, 4);
    }

    #[test]
    fn test_jalr_basic() {
        let mut state = CoreState::default();
        state.regs[1] = 0x2000;
        let instr = create_test_instr_jalr(2, 1, 0x10);
        let mut mem = SimpleMemory::new(0x1000);

        exec_jalr(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[2], 4);
        assert_eq!(state.pc, 0x2010);
    }

    #[test]
    fn test_jalr_no_link() {
        let mut state = CoreState::default();
        state.regs[1] = 0x1000;
        let instr = create_test_instr_jalr(0, 1, 0);
        let mut mem = SimpleMemory::new(0x1000);

        exec_jalr(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[0], 0);
        assert_eq!(state.pc, 0x1000);
    }

    #[test]
    fn test_jalr_alignment() {
        let mut state = CoreState::default();
        state.regs[1] = 0x2001; // Odd address
        let instr = create_test_instr_jalr(2, 1, 0);
        let mut mem = SimpleMemory::new(0x1000);

        exec_jalr(&instr, &mut state, &mut mem).unwrap();

        // LSB should be cleared
        assert_eq!(state.pc, 0x2000);
    }

    #[test]
    fn test_jalr_large_offset() {
        let mut state = CoreState {
            pc: 0x10000,
            ..Default::default()
        };
        state.regs[1] = 0x0000_FFFF_FFFF_F000;
        let instr = create_test_instr_jalr(3, 1, 0x100);
        let mut mem = SimpleMemory::new(0x1000);

        exec_jalr(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[3], 0x10004);
        assert_eq!(state.pc, 0x0000_FFFF_FFFF_F100);
    }

    #[test]
    fn test_jalr_negative_offset() {
        let mut state = CoreState {
            pc: 0x1000,
            ..Default::default()
        };
        state.regs[1] = 0x2000;
        let instr = create_test_instr_jalr(2, 1, (-256i32) as u32);
        let mut mem = SimpleMemory::new(0x1000);

        exec_jalr(&instr, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[2], 0x1004);
        assert_eq!(state.pc, 0x1F00);
    }
}
