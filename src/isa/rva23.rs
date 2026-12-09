//! RVA23 cache-block management/zeroing (`Zicbom`/`Zicboz`) decode helpers.
//!
//! (`Zba`, `Zbb`, `Zbs`, `Zicond`, `Zimop`, and `Zawrs` are implemented as built-in
//! ratified `IsaExtension` modules under `crate::ext::*` per ADR-0005 Phase 2B.)

use crate::decode::Opcode;

/// Resolved cache-block management/zeroing operation (`MISC-MEM`, `funct3 = 0b010`, `rd = 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CboOp {
    Inval,
    Clean,
    Flush,
    Zero,
}

/// Decodes a `MISC-MEM` (`funct3 = 0b010`, `rd = 0`) cache-block operation (`Zicbom`/`Zicboz`).
pub fn decode_cbo(raw: u32) -> Option<CboOp> {
    if (raw & 0x7F) != (Opcode::MiscMem as u32) {
        return None;
    }
    let funct3 = (raw >> 12) & 0x7;
    let rd = (raw >> 7) & 0x1F;
    if funct3 != 0b010 || rd != 0 {
        return None;
    }
    match (raw >> 20) & 0xFFF {
        0x000 => Some(CboOp::Inval),
        0x001 => Some(CboOp::Clean),
        0x002 => Some(CboOp::Flush),
        0x004 => Some(CboOp::Zero),
        _ => None,
    }
}
