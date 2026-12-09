//! RV64C C0 Quadrant Instructions - Load/Store Operations

use crate::core::CoreState;

use crate::execute::ExecuteError;
use crate::memory::MemoryInterface;

/// Execute C.ADDI4SPN - Add immediate to stack pointer (scaled by 4)
pub fn exec_c_addi4spn(rd: u8, imm: u32, state: &mut CoreState) -> Result<(), ExecuteError> {
    if imm == 0 {
        return Err(ExecuteError::InvalidOperation);
    }

    let sp_val = state.regs[2];
    let result = sp_val.wrapping_add(imm as u64);
    state.regs[rd as usize] = result;

    Ok(())
}

/// Execute C.LW - Load word (compressed)
pub fn exec_c_lw(
    rd: u8,
    rs1: u8,
    offset: u32,
    state: &mut CoreState,
    mem: &mut dyn MemoryInterface,
) -> Result<(), ExecuteError> {
    let base_addr = state.regs[rs1 as usize];
    let effective_addr = base_addr.wrapping_add(offset as u64);

    if !effective_addr.is_multiple_of(4) {
        return Err(ExecuteError::MisalignedAccess(effective_addr, 4));
    }

    let value = mem.read_word(effective_addr)?;
    let sign_extended = value as i32 as i64 as u64;
    state.regs[rd as usize] = sign_extended;

    Ok(())
}

/// Execute C.LD - Load doubleword (RV64)
pub fn exec_c_ld(
    rd: u8,
    rs1: u8,
    offset: u32,
    state: &mut CoreState,
    mem: &mut dyn MemoryInterface,
) -> Result<(), ExecuteError> {
    let base_addr = state.regs[rs1 as usize];
    let effective_addr = base_addr.wrapping_add(offset as u64);

    if !effective_addr.is_multiple_of(8) {
        return Err(ExecuteError::MisalignedAccess(effective_addr, 8));
    }

    let value = mem.read_dword(effective_addr)?;
    state.regs[rd as usize] = value;

    Ok(())
}

/// Execute C.SW - Store word (compressed)
pub fn exec_c_sw(
    rs1: u8,
    rs2: u8,
    offset: u32,
    state: &mut CoreState,
    mem: &mut dyn MemoryInterface,
) -> Result<(), ExecuteError> {
    let base_addr = state.regs[rs1 as usize];
    let effective_addr = base_addr.wrapping_add(offset as u64);

    if !effective_addr.is_multiple_of(4) {
        return Err(ExecuteError::MisalignedAccess(effective_addr, 4));
    }

    let value = state.regs[rs2 as usize] as u32;
    mem.write_word(effective_addr, value)?;

    Ok(())
}

/// Execute C.SD - Store doubleword (RV64)
pub fn exec_c_sd(
    rs1: u8,
    rs2: u8,
    offset: u32,
    state: &mut CoreState,
    mem: &mut dyn MemoryInterface,
) -> Result<(), ExecuteError> {
    let base_addr = state.regs[rs1 as usize];
    let effective_addr = base_addr.wrapping_add(offset as u64);

    if !effective_addr.is_multiple_of(8) {
        return Err(ExecuteError::MisalignedAccess(effective_addr, 8));
    }

    let value = state.regs[rs2 as usize];
    mem.write_dword(effective_addr, value)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::CoreState;
    use crate::memory::SimpleMemory;

    fn setup_test() -> (CoreState, SimpleMemory) {
        (CoreState::default(), SimpleMemory::new(0x20000)) // 128KB
    }

    #[test]
    fn test_c_addi4spn() {
        let (mut state, _mem) = setup_test();

        // Set SP to some value
        state.regs[2] = 0x1000;

        // Execute C.ADDI4SPN x8, 64
        exec_c_addi4spn(8, 64, &mut state).unwrap();

        assert_eq!(state.regs[8], 0x1040);
    }

    #[test]
    fn test_c_addi4spn_zero_imm_fails() {
        let (mut state, _mem) = setup_test();
        state.regs[2] = 0x1000;

        // C.ADDI4SPN with imm=0 should fail
        let result = exec_c_addi4spn(8, 0, &mut state);
        assert!(result.is_err());
    }

    #[test]
    fn test_c_lw() {
        let (mut state, mut mem) = setup_test();

        // Set up base address
        state.regs[8] = 0x100;

        // Write test value to memory
        mem.write_word(0x104, 0xDEADBEEF).unwrap();

        // Execute C.LW x9, 4(x8) - offset is 4 bytes
        exec_c_lw(9, 8, 4, &mut state, &mut mem).unwrap();

        // Should be sign-extended
        assert_eq!(state.regs[9], 0xFFFFFFFF_DEADBEEF);
    }

    #[test]
    fn test_c_ld() {
        let (mut state, mut mem) = setup_test();

        // Set up base address
        state.regs[8] = 0x100;

        // Write test value to memory
        mem.write_dword(0x108, 0x123456789ABCDEF0).unwrap();

        // Execute C.LD x9, 8(x8) - offset is 8 bytes
        exec_c_ld(9, 8, 8, &mut state, &mut mem).unwrap();

        assert_eq!(state.regs[9], 0x123456789ABCDEF0);
    }

    #[test]
    fn test_c_sw() {
        let (mut state, mut mem) = setup_test();

        // Set up registers
        state.regs[8] = 0x100; // base
        state.regs[9] = 0xDEADBEEF; // value to store (lower 32 bits)

        // Execute C.SW x9, 4(x8)
        exec_c_sw(8, 9, 4, &mut state, &mut mem).unwrap();

        // Verify memory
        assert_eq!(mem.read_word(0x104).unwrap(), 0xDEADBEEF);
    }

    #[test]
    fn test_c_sd() {
        let (mut state, mut mem) = setup_test();

        // Set up registers
        state.regs[8] = 0x100; // base
        state.regs[9] = 0x123456789ABCDEF0; // value to store

        // Execute C.SD x9, 8(x8)
        exec_c_sd(8, 9, 8, &mut state, &mut mem).unwrap();

        // Verify memory
        assert_eq!(mem.read_dword(0x108).unwrap(), 0x123456789ABCDEF0);
    }

    #[test]
    fn test_c_lw_misaligned() {
        let (mut state, mut mem) = setup_test();

        state.regs[8] = 0x101; // misaligned base

        // Should fail due to misalignment
        let result = exec_c_lw(9, 8, 0, &mut state, &mut mem);
        assert!(result.is_err());
    }
}
