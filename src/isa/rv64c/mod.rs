//! RV64 Zca Compressed Instruction Extension
//!
//! This module implements the RISC-V Zca compressed-instruction extension for
//! RV64: it classifies 16-bit parcels and expands each legal instruction to
//! its equivalent 32-bit form, which executes through the existing execution
//! engine (contract D6, one execution engine).
//!
//! ## Overview
//!
//! The C extension reduces code size by providing 16-bit encodings for
//! frequently used instructions. It is divided into three quadrants:
//!
//! - **C0 (00)**: Load/Store operations, stack pointer relative operations
//! - **C1 (01)**: Arithmetic, logic, branches, and jumps
//! - **C2 (10)**: Register-based operations and stack pointer memory access
//!
//! ## Instructions
//!
//! ### C0 Quadrant
//! - `C.ADDI4SPN` - Add immediate to stack pointer (x2), scaled by 4
//! - `C.LW` - Load word
//! - `C.LD` - Load doubleword (RV64)
//! - `C.SW` - Store word
//! - `C.SD` - Store doubleword (RV64)
//! - `C.FLD` - Load double to `f8`-`f15` (Zcd, `rv64imafdc` only)
//! - `C.FSD` - Store double from `f8`-`f15` (Zcd, `rv64imafdc` only)
//!
//! ### C1 Quadrant
//! - `C.ADDI` - Add immediate
//! - `C.ADDIW` - Add immediate word (RV64)
//! - `C.LI` - Load immediate
//! - `C.LUI` - Load upper immediate
//! - `C.ADDI16SP` - Add immediate to stack pointer (16-bit scaled)
//! - `C.NOP` - No operation
//! - `C.SRLI` - Shift right logical immediate
//! - `C.SRAI` - Shift right arithmetic immediate
//! - `C.ANDI` - AND immediate
//! - `C.SUB` - Subtract
//! - `C.XOR` - XOR
//! - `C.OR` - OR
//! - `C.AND` - AND
//! - `C.SUBW` - Subtract word (RV64)
//! - `C.ADDW` - Add word (RV64)
//! - `C.J` - Unconditional jump
//! - `C.JR` - Jump register
//! - `C.JALR` - Jump and link register
//! - `C.BEQZ` - Branch if equal to zero
//! - `C.BNEZ` - Branch if not equal to zero
//!
//! ### C2 Quadrant
//! - `C.SLLI` - Shift left logical immediate
//! - `C.LWSP` - Load word from stack pointer
//! - `C.LDSP` - Load doubleword from stack pointer (RV64)
//! - `C.SWSP` - Store word to stack pointer
//! - `C.SDSP` - Store doubleword to stack pointer (RV64)
//! - `C.FLDSP` - Load double from stack pointer (Zcd, `rv64imafdc` only)
//! - `C.FSDSP` - Store double to stack pointer (Zcd, `rv64imafdc` only)
//! - `C.MV` - Move register
//! - `C.ADD` - Add registers
//! - `C.EBREAK` - Environment break
//!
//! ## Usage
//!
//! ```rust
//! use ruscv_sim::isa::rv64c::CompressedDecoder;
//!
//! let decoder = CompressedDecoder::new();
//! let parcel: u16 = 0x0111; // c.addi x2, 4
//! match decoder.decode_16bit(parcel) {
//!     Ok(decoded) => println!("Decoded: {:?}", decoded),
//!     Err(e) => println!("Decode error: {:?}", e),
//! }
//! ```

pub mod decoder_16bit;

pub use decoder_16bit::{COpcode, CQuadrant, CompressedDecoder, ZcaClass, ZcaProfile};

/// Check if an instruction is compressed (16-bit)
pub fn is_compressed(instruction: u32) -> bool {
    decoder_16bit::CompressedDecoder::is_compressed(instruction)
}

/// Get the instruction length in bits
pub fn instruction_length(instruction: u32) -> u8 {
    decoder_16bit::CompressedDecoder::instruction_length(instruction)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compressed_detection() {
        // Instructions with lower 2 bits != 11 are compressed
        assert!(is_compressed(0x0000));
        assert!(is_compressed(0x0001));
        assert!(is_compressed(0x0002));
        assert!(!is_compressed(0x0003));
        assert!(!is_compressed(0xFFFFFFFF));
    }

    #[test]
    fn test_instruction_lengths() {
        assert_eq!(instruction_length(0x0000), 16);
        assert_eq!(instruction_length(0x0003), 32);
    }
}
