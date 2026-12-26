//! RV64M Divide instruction tests
//!
//! Tests for DIV, DIVU, REM, REMU instructions

use ruscv_sim::core::CoreState;
use ruscv_sim::decode::{DecodedInstruction, Funct3, InstructionFormat, Opcode};
use ruscv_sim::memory::SimpleMemory;

fn create_div_instr(rs1: u8, rs2: u8, rd: u8, funct7: u8) -> DecodedInstruction {
    let raw = ((funct7 as u32) << 25)
        | ((rs2 as u32) << 20)
        | ((rs1 as u32) << 15)
        | ((rd as u32) << 7)
        | 0b011_0011;
    DecodedInstruction {
        raw,
        format: InstructionFormat::RType,
        opcode: Opcode::Op,
        funct3: Some(Funct3::AddSub),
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

// DIV tests (funct7 = 0b000_0001)

#[test]
fn test_div_basic() {
    let mut state = CoreState::default();
    state.regs[1] = 100;
    state.regs[2] = 10;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_div(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], 10);
}

#[test]
fn test_div_negative_positive() {
    let mut state = CoreState::default();
    state.regs[1] = (-100i64) as u64;
    state.regs[2] = 10;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_div(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], (-10i64) as u64);
}

#[test]
fn test_div_positive_negative() {
    let mut state = CoreState::default();
    state.regs[1] = 100;
    state.regs[2] = (-10i64) as u64;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_div(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], (-10i64) as u64);
}

#[test]
fn test_div_negative_negative() {
    let mut state = CoreState::default();
    state.regs[1] = (-100i64) as u64;
    state.regs[2] = (-10i64) as u64;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_div(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], 10u64);
}

#[test]
fn test_div_by_zero() {
    let mut state = CoreState::default();
    state.regs[1] = 100;
    state.regs[2] = 0;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_div(&instr, &mut state, &mut mem).unwrap();
    // RV64: div by zero returns -1 (all 64 ones)
    assert_eq!(state.regs[3], u64::MAX);
}

#[test]
fn test_div_overflow() {
    let mut state = CoreState::default();
    // RV64: use i64::MIN
    state.regs[1] = i64::MIN as u64;
    state.regs[2] = (-1i64) as u64; // -1

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_div(&instr, &mut state, &mut mem).unwrap();
    // RV64: overflow returns dividend (INT64_MIN)
    assert_eq!(state.regs[3], i64::MIN as u64);
}

#[test]
fn test_div_one() {
    let mut state = CoreState::default();
    state.regs[1] = 12345;
    state.regs[2] = 1;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_div(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], 12345);
}

#[test]
fn test_div_self() {
    let mut state = CoreState::default();
    state.regs[1] = 42;

    let instr = create_div_instr(1, 1, 2, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_div(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[2], 1);
}

#[test]
fn test_div_remainder_truncated() {
    let mut state = CoreState::default();
    state.regs[1] = 100;
    state.regs[2] = 30;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_div(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], 3); // 100 / 30 = 3.33... truncated to 3
}

// DIVU tests (funct7 = 0b000_0001)

#[test]
fn test_divu_basic() {
    let mut state = CoreState::default();
    state.regs[1] = 100;
    state.regs[2] = 10;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_divu(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], 10);
}

#[test]
fn test_divu_large_unsigned() {
    let mut state = CoreState::default();
    state.regs[1] = u64::MAX;
    state.regs[2] = 2;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_divu(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], 0x7FFF_FFFF_FFFF_FFFF);
}

#[test]
fn test_divu_by_zero() {
    let mut state = CoreState::default();
    state.regs[1] = 100;
    state.regs[2] = 0;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_divu(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], u64::MAX); // All ones in 64-bit
}

#[test]
fn test_divu_high_bit_set() {
    let mut state = CoreState::default();
    state.regs[1] = 1u64 << 63;
    state.regs[2] = 2;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_divu(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], 1u64 << 62);
}

#[test]
fn test_divu_small_by_large() {
    let mut state = CoreState::default();
    state.regs[1] = 1;
    state.regs[2] = 1u64 << 63;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_divu(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], 0);
}

// REM tests (funct7 = 0b000_0001)

#[test]
fn test_rem_basic() {
    let mut state = CoreState::default();
    state.regs[1] = 100;
    state.regs[2] = 30;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_rem(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], 10); // 100 % 30 = 10
}

#[test]
fn test_rem_negative_positive() {
    let mut state = CoreState::default();
    state.regs[1] = (-100i64) as u64;
    state.regs[2] = 30;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_rem(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], (-10i64) as u64);
}

#[test]
fn test_rem_positive_negative() {
    let mut state = CoreState::default();
    state.regs[1] = 100;
    state.regs[2] = (-30i64) as u64;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_rem(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], 10u64);
}

#[test]
fn test_rem_negative_negative() {
    let mut state = CoreState::default();
    state.regs[1] = (-100i64) as u64;
    state.regs[2] = (-30i64) as u64;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_rem(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], (-10i64) as u64);
}

#[test]
fn test_rem_by_zero() {
    let mut state = CoreState::default();
    state.regs[1] = 100;
    state.regs[2] = 0;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_rem(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], 100); // Dividend unchanged
}

#[test]
fn test_rem_overflow() {
    let mut state = CoreState::default();
    state.regs[1] = i64::MIN as u64;
    state.regs[2] = (-1i64) as u64;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_rem(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], 0);
}

#[test]
fn test_rem_exact_division() {
    let mut state = CoreState::default();
    state.regs[1] = 100;
    state.regs[2] = 10;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_rem(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], 0); // 100 % 10 = 0
}

// REMU tests (funct7 = 0b000_0001)

#[test]
fn test_remu_basic() {
    let mut state = CoreState::default();
    state.regs[1] = 100;
    state.regs[2] = 30;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_remu(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], 10);
}

#[test]
fn test_remu_large_unsigned() {
    let mut state = CoreState::default();
    state.regs[1] = u64::MAX;
    state.regs[2] = 1000;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_remu(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], u64::MAX % 1000);
}

#[test]
fn test_remu_by_zero() {
    let mut state = CoreState::default();
    state.regs[1] = 100;
    state.regs[2] = 0;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_remu(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], 100); // Dividend unchanged
}

#[test]
fn test_remu_high_bit_set() {
    let mut state = CoreState::default();
    state.regs[1] = 1u64 << 63;
    state.regs[2] = 1000;

    let instr = create_div_instr(1, 2, 3, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_remu(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[3], (1u64 << 63) % 1000);
}

// Property tests

#[test]
fn test_div_mul_property() {
    let test_cases: [(i64, i64); 11] = [
        (100, 30),
        (100, -30),
        (-100, 30),
        (-100, -30),
        (100, 7),
        (0, 5),
        (1, 1),
        (1, -1),
        (7, 1),
        (i64::MIN, 3),
        (i64::MAX, -7),
    ];

    for (a, b) in test_cases {
        let mut state = CoreState::default();
        state.regs[1] = a as u64;
        state.regs[2] = b as u64;

        let instr = create_div_instr(1, 2, 3, 0b000_0001);
        let mut mem = SimpleMemory::new(0x1000);
        ruscv_sim::isa::rv64m::div::exec_div(&instr, &mut state, &mut mem).unwrap();
        let div_result = state.regs[3] as i64;

        let instr = create_div_instr(1, 2, 4, 0b000_0001);
        let mut mem = SimpleMemory::new(0x1000);
        ruscv_sim::isa::rv64m::div::exec_rem(&instr, &mut state, &mut mem).unwrap();
        let rem_result = state.regs[4] as i64;

        let computed = div_result.wrapping_mul(b).wrapping_add(rem_result);
        assert_eq!(
            computed, a,
            "Property failed: ({} / {}) * {} + ({} % {}) = {}",
            a, b, b, a, b, computed
        );
    }
}

#[test]
fn test_divu_remu_property() {
    let test_cases: [(u64, u64); 6] = [
        (100, 30),
        (u64::MAX, 1000),
        (1u64 << 63, 2),
        (1u64 << 63, 7),
        (1, 1),
        (1, 2),
    ];

    for (a, b) in test_cases {
        let mut state = CoreState::default();
        state.regs[1] = a;
        state.regs[2] = b;

        let instr = create_div_instr(1, 2, 3, 0b000_0001);
        let mut mem = SimpleMemory::new(0x1000);
        ruscv_sim::isa::rv64m::div::exec_divu(&instr, &mut state, &mut mem).unwrap();
        let div_result = state.regs[3];

        let instr = create_div_instr(1, 2, 4, 0b000_0001);
        let mut mem = SimpleMemory::new(0x1000);
        ruscv_sim::isa::rv64m::div::exec_remu(&instr, &mut state, &mut mem).unwrap();
        let rem_result = state.regs[4];

        let computed = div_result.wrapping_mul(b).wrapping_add(rem_result);
        assert_eq!(
            computed, a,
            "Property failed: ({} / {}) * {} + ({} % {}) = {}",
            a, b, b, a, b, computed
        );
    }
}

#[test]
fn test_div_edge_cases() {
    // Test various edge cases
    let test_cases: Vec<(i64, i64)> = vec![
        (i64::MAX, 1),
        (i64::MIN, -1), // True overflow case for RV64
        (i64::MIN, 1),
        (1, i64::MAX),
        (-1, 1),
        (10, -1),
        (0, 1),
        (0, -1),
        (i64::MAX, i64::MAX),
        (i64::MIN, i64::MIN),
    ];

    for (a, b) in test_cases {
        let mut state = CoreState::default();
        state.regs[1] = a as u64;
        state.regs[2] = b as u64;

        let instr = create_div_instr(1, 2, 3, 0b000_0001);
        let mut mem = SimpleMemory::new(0x1000);
        let result = ruscv_sim::isa::rv64m::div::exec_div(&instr, &mut state, &mut mem);

        if b == 0 || (a == i64::MIN && b == -1) {
            // Division by zero or overflow
            assert!(result.is_ok());
            // Division by zero: returns -1 (all ones = u64::MAX)
            // Overflow (i64::MIN / -1): returns i64::MIN per RISC-V spec
            let expected = if b == 0 { u64::MAX } else { i64::MIN as u64 };
            assert_eq!(state.regs[3], expected);
        } else {
            assert!(result.is_ok());
            let expected = a / b;
            assert_eq!(
                state.regs[3] as i64, expected,
                "Division failed: {} / {}",
                a, b
            );
        }
    }
}

#[test]
fn test_rem_edge_cases() {
    let test_cases: Vec<(i64, i64)> = vec![
        (i64::MAX, 1),
        (i64::MIN, -1),
        (i64::MIN, 1),
        (1, i64::MAX),
        (-1, 1),
        (10, -1),
        (0, 1),
        (0, -1),
        (i64::MAX, i64::MAX),
        (i64::MIN, i64::MIN),
    ];

    for (a, b) in test_cases {
        let mut state = CoreState::default();
        state.regs[1] = a as u64;
        state.regs[2] = b as u64;

        let instr = create_div_instr(1, 2, 3, 0b000_0001);
        let mut mem = SimpleMemory::new(0x1000);
        let result = ruscv_sim::isa::rv64m::div::exec_rem(&instr, &mut state, &mut mem);

        if b == 0 {
            assert!(result.is_ok());
            assert_eq!(state.regs[3], a as u64);
        } else if a == i64::MIN && b == -1 {
            assert!(result.is_ok());
            assert_eq!(state.regs[3], 0);
        } else {
            assert!(result.is_ok());
            let expected = a % b;
            assert_eq!(
                state.regs[3] as i64, expected,
                "Remainder failed: {} % {}",
                a, b
            );
        }
    }
}

#[test]
fn test_div_x0_dest() {
    let mut state = CoreState::default();
    state.regs[1] = 100;
    state.regs[2] = 10;

    let instr = create_div_instr(1, 2, 0, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_div(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[0], 0);
}

#[test]
fn test_rem_x0_dest() {
    let mut state = CoreState::default();
    state.regs[1] = 100;
    state.regs[2] = 30;

    let instr = create_div_instr(1, 2, 0, 0b000_0001);
    let mut mem = SimpleMemory::new(0x1000);

    ruscv_sim::isa::rv64m::div::exec_rem(&instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[0], 0);
}
