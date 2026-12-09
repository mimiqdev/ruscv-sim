//! RVA23 scalar integer, bit-manipulation, conditional, MOP, Zawrs, and CBO helpers.
//!
//! Covers the non-FP, non-vector scalar extensions enabled under
//! [`crate::machine::IsaProfile::Rva23Scalar`]:
//! - `Zba`: `add.uw`, `sh1add`, `sh2add`, `sh3add`, `sh1add.uw`, `sh2add.uw`, `sh3add.uw`, `slli.uw`
//! - `Zbb`: `andn`, `orn`, `xnor`, `clz[w]`, `ctz[w]`, `cpop[w]`, `max[u]`, `min[u]`,
//!   `sext.{b,h}`, `zext.h`, `rol[w]`, `ror[i][w]`, `orc.b`, `rev8`
//! - `Zbs`: `bclr[i]`, `bext[i]`, `binv[i]`, `bset[i]`
//! - `Zicond`: `czero.eqz`, `czero.nez`
//! - `Zimop`: `mop.r.0..31`, `mop.rr.0..7` (default: write 0 to `rd`)
//! - `Zawrs`: `wrs.nto`, `wrs.sto`
//! - `Zicbom` / `Zicboz`: `cbo.inval`, `cbo.clean`, `cbo.flush`, `cbo.zero`

use crate::core::CoreState;
use crate::decode::{DecodedInstruction, Opcode};
use crate::execute::ExecuteError;

/// Resolved RVA23 scalar integer/MOP/Zawrs operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rva23IntOp {
    // Zba
    AddUw,
    Sh1Add,
    Sh2Add,
    Sh3Add,
    Sh1AddUw,
    Sh2AddUw,
    Sh3AddUw,
    SlliUw(u32),
    // Zbb
    Andn,
    Orn,
    Xnor,
    Clz,
    Clzw,
    Ctz,
    Ctzw,
    Cpop,
    Cpopw,
    Max,
    Maxu,
    Min,
    Minu,
    SextB,
    SextH,
    ZextH,
    Rol,
    Rolw,
    Ror,
    Rorw,
    Rori(u32),
    Roriw(u32),
    OrcB,
    Rev8,
    // Zbs
    Bclr,
    Bclri(u32),
    Bext,
    Bexti(u32),
    Binv,
    Binvi(u32),
    Bset,
    Bseti(u32),
    // Zicond
    CzeroEqz,
    CzeroNez,
    // Zimop (writes 0 to rd)
    Mop,
    // Zawrs (bounded wait-on-reservation-set; retires without clearing reservation)
    Wrs,
}

/// Resolved cache-block management/zeroing operation (`MISC-MEM`, `funct3 = 0b010`, `rd = 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CboOp {
    Inval,
    Clean,
    Flush,
    Zero,
}

/// Decodes a 32-bit instruction as an RVA23 scalar `Zba`/`Zbb`/`Zbs`/`Zicond`/`Zimop`/`Zawrs`
/// operation, or returns `None` if it does not belong to that set.
pub fn decode_rva23_int(instr: &DecodedInstruction) -> Option<Rva23IntOp> {
    let raw = instr.raw;
    let funct3 = ((raw >> 12) & 0x7) as u8;
    let funct7 = ((raw >> 25) & 0x7F) as u8;
    let rs2 = ((raw >> 20) & 0x1F) as u8;
    let imm12 = (raw >> 20) & 0xFFF;

    match instr.opcode {
        Opcode::Op => match (funct7, funct3) {
            // Zba
            (0x10, 0b010) => Some(Rva23IntOp::Sh1Add),
            (0x10, 0b100) => Some(Rva23IntOp::Sh2Add),
            (0x10, 0b110) => Some(Rva23IntOp::Sh3Add),
            // Zbb
            (0x20, 0b111) => Some(Rva23IntOp::Andn),
            (0x20, 0b110) => Some(Rva23IntOp::Orn),
            (0x20, 0b100) => Some(Rva23IntOp::Xnor),
            (0x05, 0b100) => Some(Rva23IntOp::Min),
            (0x05, 0b101) => Some(Rva23IntOp::Minu),
            (0x05, 0b110) => Some(Rva23IntOp::Max),
            (0x05, 0b111) => Some(Rva23IntOp::Maxu),
            (0x30, 0b001) => Some(Rva23IntOp::Rol),
            (0x30, 0b101) => Some(Rva23IntOp::Ror),
            // Zbs
            (0x24, 0b001) => Some(Rva23IntOp::Bclr),
            (0x24, 0b101) => Some(Rva23IntOp::Bext),
            (0x34, 0b001) => Some(Rva23IntOp::Binv),
            (0x14, 0b001) => Some(Rva23IntOp::Bset),
            // Zicond
            (0x07, 0b101) => Some(Rva23IntOp::CzeroEqz),
            (0x07, 0b111) => Some(Rva23IntOp::CzeroNez),
            _ => None,
        },
        Opcode::Op32 => match (funct7, funct3, rs2) {
            // Zba
            (0x04, 0b000, _) => Some(Rva23IntOp::AddUw),
            (0x10, 0b010, _) => Some(Rva23IntOp::Sh1AddUw),
            (0x10, 0b100, _) => Some(Rva23IntOp::Sh2AddUw),
            (0x10, 0b110, _) => Some(Rva23IntOp::Sh3AddUw),
            // Zbb (RV64 zext.h uses OP-32 with rs2=0, funct7=0x04, funct3=0b100)
            (0x04, 0b100, 0) => Some(Rva23IntOp::ZextH),
            (0x30, 0b001, _) => Some(Rva23IntOp::Rolw),
            (0x30, 0b101, _) => Some(Rva23IntOp::Rorw),
            _ => None,
        },
        Opcode::OpImm => {
            let shamt6 = (raw >> 20) & 0x3F;
            let top6 = funct7 >> 1;
            match funct3 {
                0b001 => match imm12 {
                    // Zbb unary
                    0x600 => Some(Rva23IntOp::Clz),
                    0x601 => Some(Rva23IntOp::Ctz),
                    0x602 => Some(Rva23IntOp::Cpop),
                    0x604 => Some(Rva23IntOp::SextB),
                    0x605 => Some(Rva23IntOp::SextH),
                    _ => match top6 {
                        // Zbs immediate
                        0x12 => Some(Rva23IntOp::Bclri(shamt6)),
                        0x1A => Some(Rva23IntOp::Binvi(shamt6)),
                        0x0A => Some(Rva23IntOp::Bseti(shamt6)),
                        _ => None,
                    },
                },
                0b101 => match imm12 {
                    // Zbb unary (RV64 rev8 is 0x6B8)
                    0x287 => Some(Rva23IntOp::OrcB),
                    0x6B8 => Some(Rva23IntOp::Rev8),
                    _ => match top6 {
                        // Zbb rori, Zbs bexti
                        0x18 => Some(Rva23IntOp::Rori(shamt6)),
                        0x12 => Some(Rva23IntOp::Bexti(shamt6)),
                        _ => None,
                    },
                },
                _ => None,
            }
        }
        Opcode::OpImm32 => {
            let shamt6 = (raw >> 20) & 0x3F;
            let shamt5 = (raw >> 20) & 0x1F;
            let top6 = funct7 >> 1;
            match funct3 {
                0b001 => match imm12 {
                    0x600 => Some(Rva23IntOp::Clzw),
                    0x601 => Some(Rva23IntOp::Ctzw),
                    0x602 => Some(Rva23IntOp::Cpopw),
                    _ if top6 == 0x02 => Some(Rva23IntOp::SlliUw(shamt6)),
                    _ => None,
                },
                0b101 if funct7 == 0x30 => Some(Rva23IntOp::Roriw(shamt5)),
                _ => None,
            }
        }
        Opcode::System => {
            // Zawrs: wrs.nto (0x00D0_0073), wrs.sto (0x01D0_0073)
            if raw == 0x00D0_0073 || raw == 0x01D0_0073 {
                return Some(Rva23IntOp::Wrs);
            }
            // Zimop: funct3 == 0b100
            //   mop.r.N:  31=1, 29..28=0, 25..22=7  -> (raw & 0xB3C0_0000) == 0x81C0_0000
            //   mop.rr.N: 31=1, 29..28=0, 25=1      -> (raw & 0xB200_0000) == 0x8200_0000
            if funct3 == 0b100
                && ((raw & 0xB3C0_0000) == 0x81C0_0000 || (raw & 0xB200_0000) == 0x8200_0000)
            {
                return Some(Rva23IntOp::Mop);
            }
            None
        }
        _ => None,
    }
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

/// Pure arithmetic evaluation of an [`Rva23IntOp`] given `rs1_val` and `rs2_val`.
#[inline]
pub fn eval_rva23_int(op: Rva23IntOp, a: u64, b: u64) -> Option<u64> {
    let val = match op {
        // Zba
        Rva23IntOp::AddUw => (a & 0xFFFF_FFFF).wrapping_add(b),
        Rva23IntOp::Sh1Add => (a << 1).wrapping_add(b),
        Rva23IntOp::Sh2Add => (a << 2).wrapping_add(b),
        Rva23IntOp::Sh3Add => (a << 3).wrapping_add(b),
        Rva23IntOp::Sh1AddUw => ((a & 0xFFFF_FFFF) << 1).wrapping_add(b),
        Rva23IntOp::Sh2AddUw => ((a & 0xFFFF_FFFF) << 2).wrapping_add(b),
        Rva23IntOp::Sh3AddUw => ((a & 0xFFFF_FFFF) << 3).wrapping_add(b),
        Rva23IntOp::SlliUw(shamt) => (a & 0xFFFF_FFFF) << (shamt & 63),
        // Zbb
        Rva23IntOp::Andn => a & !b,
        Rva23IntOp::Orn => a | !b,
        Rva23IntOp::Xnor => !(a ^ b),
        Rva23IntOp::Clz => u64::from(a.leading_zeros()),
        Rva23IntOp::Clzw => u64::from((a as u32).leading_zeros()),
        Rva23IntOp::Ctz => u64::from(a.trailing_zeros()),
        Rva23IntOp::Ctzw => u64::from((a as u32).trailing_zeros()),
        Rva23IntOp::Cpop => u64::from(a.count_ones()),
        Rva23IntOp::Cpopw => u64::from((a as u32).count_ones()),
        Rva23IntOp::Max => (a as i64).max(b as i64) as u64,
        Rva23IntOp::Maxu => a.max(b),
        Rva23IntOp::Min => (a as i64).min(b as i64) as u64,
        Rva23IntOp::Minu => a.min(b),
        Rva23IntOp::SextB => (a as i8) as i64 as u64,
        Rva23IntOp::SextH => (a as i16) as i64 as u64,
        Rva23IntOp::ZextH => a & 0xFFFF,
        Rva23IntOp::Rol => a.rotate_left((b & 63) as u32),
        Rva23IntOp::Rolw => (a as u32).rotate_left((b & 31) as u32) as i32 as i64 as u64,
        Rva23IntOp::Ror => a.rotate_right((b & 63) as u32),
        Rva23IntOp::Rorw => (a as u32).rotate_right((b & 31) as u32) as i32 as i64 as u64,
        Rva23IntOp::Rori(shamt) => a.rotate_right(shamt & 63),
        Rva23IntOp::Roriw(shamt) => (a as u32).rotate_right(shamt & 31) as i32 as i64 as u64,
        Rva23IntOp::OrcB => {
            let mut bytes = a.to_le_bytes();
            for byte in &mut bytes {
                *byte = if *byte != 0 { 0xFF } else { 0x00 };
            }
            u64::from_le_bytes(bytes)
        }
        Rva23IntOp::Rev8 => a.swap_bytes(),
        // Zbs
        Rva23IntOp::Bclr => a & !(1u64 << (b & 63)),
        Rva23IntOp::Bclri(shamt) => a & !(1u64 << (shamt & 63)),
        Rva23IntOp::Bext => (a >> (b & 63)) & 1,
        Rva23IntOp::Bexti(shamt) => (a >> (shamt & 63)) & 1,
        Rva23IntOp::Binv => a ^ (1u64 << (b & 63)),
        Rva23IntOp::Binvi(shamt) => a ^ (1u64 << (shamt & 63)),
        Rva23IntOp::Bset => a | (1u64 << (b & 63)),
        Rva23IntOp::Bseti(shamt) => a | (1u64 << (shamt & 63)),
        // Zicond
        Rva23IntOp::CzeroEqz => {
            if b == 0 {
                0
            } else {
                a
            }
        }
        Rva23IntOp::CzeroNez => {
            if b != 0 {
                0
            } else {
                a
            }
        }
        // Zimop: writes 0 to rd
        Rva23IntOp::Mop => 0,
        // Zawrs: no register destination
        Rva23IntOp::Wrs => return None,
    };
    Some(val)
}

impl Rva23IntOp {
    /// Encodes a pure-register RVA23 integer op for `FastOp` (`(tag, imm)`).
    /// Returns `None` for `Wrs`, which stays on the exact single-step path.
    pub const fn encode_fast(self) -> Option<(u8, i32)> {
        let (tag, imm) = match self {
            Self::AddUw => (0, 0),
            Self::Sh1Add => (1, 0),
            Self::Sh2Add => (2, 0),
            Self::Sh3Add => (3, 0),
            Self::Sh1AddUw => (4, 0),
            Self::Sh2AddUw => (5, 0),
            Self::Sh3AddUw => (6, 0),
            Self::SlliUw(s) => (7, s as i32),
            Self::Andn => (8, 0),
            Self::Orn => (9, 0),
            Self::Xnor => (10, 0),
            Self::Clz => (11, 0),
            Self::Clzw => (12, 0),
            Self::Ctz => (13, 0),
            Self::Ctzw => (14, 0),
            Self::Cpop => (15, 0),
            Self::Cpopw => (16, 0),
            Self::Max => (17, 0),
            Self::Maxu => (18, 0),
            Self::Min => (19, 0),
            Self::Minu => (20, 0),
            Self::SextB => (21, 0),
            Self::SextH => (22, 0),
            Self::ZextH => (23, 0),
            Self::Rol => (24, 0),
            Self::Rolw => (25, 0),
            Self::Ror => (26, 0),
            Self::Rorw => (27, 0),
            Self::Rori(s) => (28, s as i32),
            Self::Roriw(s) => (29, s as i32),
            Self::OrcB => (30, 0),
            Self::Rev8 => (31, 0),
            Self::Bclr => (32, 0),
            Self::Bclri(s) => (33, s as i32),
            Self::Bext => (34, 0),
            Self::Bexti(s) => (35, s as i32),
            Self::Binv => (36, 0),
            Self::Binvi(s) => (37, s as i32),
            Self::Bset => (38, 0),
            Self::Bseti(s) => (39, s as i32),
            Self::CzeroEqz => (40, 0),
            Self::CzeroNez => (41, 0),
            Self::Mop => (42, 0),
            Self::Wrs => return None,
        };
        Some((tag, imm))
    }

    /// Reconstructs a pure-register [`Rva23IntOp`] from `(tag, imm)`.
    #[inline]
    pub const fn decode_fast(tag: u8, imm: i32) -> Option<Self> {
        let s = imm as u32;
        Some(match tag {
            0 => Self::AddUw,
            1 => Self::Sh1Add,
            2 => Self::Sh2Add,
            3 => Self::Sh3Add,
            4 => Self::Sh1AddUw,
            5 => Self::Sh2AddUw,
            6 => Self::Sh3AddUw,
            7 => Self::SlliUw(s),
            8 => Self::Andn,
            9 => Self::Orn,
            10 => Self::Xnor,
            11 => Self::Clz,
            12 => Self::Clzw,
            13 => Self::Ctz,
            14 => Self::Ctzw,
            15 => Self::Cpop,
            16 => Self::Cpopw,
            17 => Self::Max,
            18 => Self::Maxu,
            19 => Self::Min,
            20 => Self::Minu,
            21 => Self::SextB,
            22 => Self::SextH,
            23 => Self::ZextH,
            24 => Self::Rol,
            25 => Self::Rolw,
            26 => Self::Ror,
            27 => Self::Rorw,
            28 => Self::Rori(s),
            29 => Self::Roriw(s),
            30 => Self::OrcB,
            31 => Self::Rev8,
            32 => Self::Bclr,
            33 => Self::Bclri(s),
            34 => Self::Bext,
            35 => Self::Bexti(s),
            36 => Self::Binv,
            37 => Self::Binvi(s),
            38 => Self::Bset,
            39 => Self::Bseti(s),
            40 => Self::CzeroEqz,
            41 => Self::CzeroNez,
            42 => Self::Mop,
            _ => return None,
        })
    }
}

/// Executes an [`Rva23IntOp`] on `state`, updating `rd` (except `x0` and `Wrs`).
/// Fall-through PC advancement is owned by the Hart (`!branch_taken`).
pub fn exec_rva23_int(
    instr: &DecodedInstruction,
    op: Rva23IntOp,
    state: &mut CoreState,
) -> Result<Option<u8>, ExecuteError> {
    let rs1 = instr.rs1.unwrap_or(0) as usize;
    let rs2 = instr.rs2.unwrap_or(0) as usize;
    let a = if rs1 == 0 { 0 } else { state.regs[rs1] };
    let b = if rs2 == 0 { 0 } else { state.regs[rs2] };

    let written_rd = if let Some(val) = eval_rva23_int(op, a, b) {
        let rd = instr.rd.ok_or(ExecuteError::InvalidOperation)?;
        if rd != 0 {
            state.regs[rd as usize] = val;
        }
        Some(rd)
    } else {
        None
    };

    Ok(written_rd)
}
