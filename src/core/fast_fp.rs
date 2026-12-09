//! Out-of-line scalar floating-point compute dispatch for the native fast-path cache.

use super::fast::FastOp;
use crate::fpu::arith::{self, FpFlags, Rounding};
use crate::fpu::{Fcsr, Fpr, FpuRegisterFile};
use num_enum::TryFromPrimitive;

/// Sub-operation tag for `FastOpKind::FpCompute`, stored in `FastOp.imm`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, TryFromPrimitive)]
#[repr(u8)]
pub(super) enum FpSubOp {
    FaddS = 0,
    FsubS = 1,
    FmulS = 2,
    FdivS = 3,
    FsqrtS = 4,
    FaddD = 5,
    FsubD = 6,
    FmulD = 7,
    FdivD = 8,
    FsqrtD = 9,
    FmaddS = 10,
    FmsubS = 11,
    FnmsubS = 12,
    FnmaddS = 13,
    FmaddD = 14,
    FmsubD = 15,
    FnmsubD = 16,
    FnmaddD = 17,
    FsgnjS = 18,
    FsgnjnS = 19,
    FsgnjxS = 20,
    FsgnjD = 21,
    FsgnjnD = 22,
    FsgnjxD = 23,
    FminS = 24,
    FmaxS = 25,
    FminD = 26,
    FmaxD = 27,
    FeqS = 28,
    FltS = 29,
    FleS = 30,
    FeqD = 31,
    FltD = 32,
    FleD = 33,
    FclassS = 34,
    FclassD = 35,
    FcvtWS = 36,
    FcvtWuS = 37,
    FcvtLS = 38,
    FcvtLuS = 39,
    FcvtWD = 40,
    FcvtWuD = 41,
    FcvtLD = 42,
    FcvtLuD = 43,
    FcvtSW = 44,
    FcvtSWu = 45,
    FcvtSL = 46,
    FcvtSLu = 47,
    FcvtDW = 48,
    FcvtDWu = 49,
    FcvtDL = 50,
    FcvtDLu = 51,
    FcvtSD = 52,
    FcvtDS = 53,
    FmvXW = 54,
    FmvXD = 55,
    FmvWX = 56,
    FmvDX = 57,
    FliS = 58,
    FliD = 59,
    FminmS = 60,
    FmaxmS = 61,
    FminmD = 62,
    FmaxmD = 63,
    FroundS = 64,
    FroundNxS = 65,
    FroundD = 66,
    FroundNxD = 67,
    FcvtModWD = 68,
    FleqS = 69,
    FltqS = 70,
    FleqD = 71,
    FltqD = 72,
    FcvtSH = 73,
    FcvtDH = 74,
    FcvtHS = 75,
    FcvtHD = 76,
    FmvXH = 77,
    FmvHX = 78,
}

#[inline(always)]
fn resolve_rm(raw_rm: u8, fcsr: &Fcsr) -> Option<Rounding> {
    Rounding::from_encoding(if raw_rm == 7 { fcsr.frm_bits() } else { raw_rm })
}

#[inline(always)]
fn accrue(fcsr: &mut Fcsr, fs_dirty: &mut bool, flags: FpFlags) {
    if !flags.is_empty() {
        fcsr.write_flags_bits(fcsr.flags_bits() | flags.bits());
        *fs_dirty = true;
    }
}

/// Executes one pre-decoded scalar FP compute/convert/compare/move instruction.
///
/// Returns `false` without mutating architectural state when dynamic `rm == 7`
/// resolves to a reserved `fcsr.frm` (`5..=7`), so the caller bails to single-step.
#[cold]
#[inline(never)]
pub(super) fn exec_fp_compute(
    op: FastOp,
    regs: &mut [u64; 32],
    fpr: &mut FpuRegisterFile,
    fcsr: &mut Fcsr,
    fs_dirty: &mut bool,
) -> bool {
    let Ok(sub) = FpSubOp::try_from(op.imm as u8) else {
        return false;
    };
    let (rd, rs1, rs2, rs3) = (
        op.rd as usize,
        op.rs1 as usize,
        op.rs2 as usize,
        op.rs3 as usize,
    );

    macro_rules! rm {
        () => {
            match resolve_rm(op.rm, fcsr) {
                Some(rm) => rm,
                None => return false,
            }
        };
    }
    macro_rules! out_s {
        ($res:expr, $flags:expr) => {{
            fpr.write_u32(rd, $res);
            *fs_dirty = true;
            accrue(fcsr, fs_dirty, $flags);
        }};
    }
    macro_rules! out_d {
        ($res:expr, $flags:expr) => {{
            fpr.write(rd, Fpr::from_bits($res));
            *fs_dirty = true;
            accrue(fcsr, fs_dirty, $flags);
        }};
    }
    macro_rules! out_h {
        ($res:expr, $flags:expr) => {{
            fpr.write_u16(rd, $res);
            *fs_dirty = true;
            accrue(fcsr, fs_dirty, $flags);
        }};
    }
    macro_rules! out_gpr {
        ($val:expr, $flags:expr) => {{
            regs[rd] = $val;
            regs[0] = 0;
            accrue(fcsr, fs_dirty, $flags);
        }};
    }

    match sub {
        FpSubOp::FaddS | FpSubOp::FsubS | FpSubOp::FmulS | FpSubOp::FdivS | FpSubOp::FsqrtS => {
            let rm = rm!();
            let a = fpr.read_single_bits(rs1);
            let (r, f) = match sub {
                FpSubOp::FaddS => arith::single::add(a, fpr.read_single_bits(rs2), rm),
                FpSubOp::FsubS => arith::single::sub(a, fpr.read_single_bits(rs2), rm),
                FpSubOp::FmulS => arith::single::mul(a, fpr.read_single_bits(rs2), rm),
                FpSubOp::FdivS => arith::single::div(a, fpr.read_single_bits(rs2), rm),
                _ => arith::single::sqrt(a, rm),
            };
            out_s!(r, f);
        }
        FpSubOp::FaddD | FpSubOp::FsubD | FpSubOp::FmulD | FpSubOp::FdivD | FpSubOp::FsqrtD => {
            let rm = rm!();
            let a = fpr.read(rs1).bits();
            let (r, f) = match sub {
                FpSubOp::FaddD => arith::double::add(a, fpr.read(rs2).bits(), rm),
                FpSubOp::FsubD => arith::double::sub(a, fpr.read(rs2).bits(), rm),
                FpSubOp::FmulD => arith::double::mul(a, fpr.read(rs2).bits(), rm),
                FpSubOp::FdivD => arith::double::div(a, fpr.read(rs2).bits(), rm),
                _ => arith::double::sqrt(a, rm),
            };
            out_d!(r, f);
        }
        FpSubOp::FmaddS | FpSubOp::FmsubS | FpSubOp::FnmsubS | FpSubOp::FnmaddS => {
            let rm = rm!();
            let (a, b, c) = (
                fpr.read_single_bits(rs1),
                fpr.read_single_bits(rs2),
                fpr.read_single_bits(rs3),
            );
            let (r, f) = match sub {
                FpSubOp::FmaddS => arith::single::fmadd(a, b, c, rm),
                FpSubOp::FmsubS => arith::single::fmsub(a, b, c, rm),
                FpSubOp::FnmsubS => arith::single::fnmsub(a, b, c, rm),
                _ => arith::single::fnmadd(a, b, c, rm),
            };
            out_s!(r, f);
        }
        FpSubOp::FmaddD | FpSubOp::FmsubD | FpSubOp::FnmsubD | FpSubOp::FnmaddD => {
            let rm = rm!();
            let (a, b, c) = (
                fpr.read(rs1).bits(),
                fpr.read(rs2).bits(),
                fpr.read(rs3).bits(),
            );
            let (r, f) = match sub {
                FpSubOp::FmaddD => arith::double::fmadd(a, b, c, rm),
                FpSubOp::FmsubD => arith::double::fmsub(a, b, c, rm),
                FpSubOp::FnmsubD => arith::double::fnmsub(a, b, c, rm),
                _ => arith::double::fnmadd(a, b, c, rm),
            };
            out_d!(r, f);
        }
        FpSubOp::FsgnjS | FpSubOp::FsgnjnS | FpSubOp::FsgnjxS => {
            let (a, b) = (fpr.read_single_bits(rs1), fpr.read_single_bits(rs2));
            let r = match sub {
                FpSubOp::FsgnjS => arith::single::fsgnj(a, b),
                FpSubOp::FsgnjnS => arith::single::fsgnjn(a, b),
                _ => arith::single::fsgnjx(a, b),
            };
            out_s!(r, FpFlags::empty());
        }
        FpSubOp::FsgnjD | FpSubOp::FsgnjnD | FpSubOp::FsgnjxD => {
            let (a, b) = (fpr.read(rs1).bits(), fpr.read(rs2).bits());
            let r = match sub {
                FpSubOp::FsgnjD => arith::double::fsgnj(a, b),
                FpSubOp::FsgnjnD => arith::double::fsgnjn(a, b),
                _ => arith::double::fsgnjx(a, b),
            };
            out_d!(r, FpFlags::empty());
        }
        FpSubOp::FminS | FpSubOp::FmaxS => {
            let (a, b) = (fpr.read_single_bits(rs1), fpr.read_single_bits(rs2));
            let (r, f) = if sub == FpSubOp::FminS {
                arith::single::min(a, b)
            } else {
                arith::single::max(a, b)
            };
            out_s!(r, f);
        }
        FpSubOp::FminD | FpSubOp::FmaxD => {
            let (a, b) = (fpr.read(rs1).bits(), fpr.read(rs2).bits());
            let (r, f) = if sub == FpSubOp::FminD {
                arith::double::min(a, b)
            } else {
                arith::double::max(a, b)
            };
            out_d!(r, f);
        }
        FpSubOp::FeqS | FpSubOp::FltS | FpSubOp::FleS => {
            let (a, b) = (fpr.read_single_bits(rs1), fpr.read_single_bits(rs2));
            let (v, f) = match sub {
                FpSubOp::FeqS => arith::single::eq(a, b),
                FpSubOp::FltS => arith::single::lt(a, b),
                _ => arith::single::le(a, b),
            };
            out_gpr!(u64::from(v), f);
        }
        FpSubOp::FeqD | FpSubOp::FltD | FpSubOp::FleD => {
            let (a, b) = (fpr.read(rs1).bits(), fpr.read(rs2).bits());
            let (v, f) = match sub {
                FpSubOp::FeqD => arith::double::eq(a, b),
                FpSubOp::FltD => arith::double::lt(a, b),
                _ => arith::double::le(a, b),
            };
            out_gpr!(u64::from(v), f);
        }
        FpSubOp::FclassS => out_gpr!(
            u64::from(arith::single::classify(fpr.read_single_bits(rs1))),
            FpFlags::empty()
        ),
        FpSubOp::FclassD => out_gpr!(
            arith::double::classify(fpr.read(rs1).bits()),
            FpFlags::empty()
        ),
        FpSubOp::FcvtWS | FpSubOp::FcvtWuS | FpSubOp::FcvtLS | FpSubOp::FcvtLuS => {
            let rm = rm!();
            let a = fpr.read_single_bits(rs1);
            let (v, f) = match sub {
                FpSubOp::FcvtWS => arith::single::to_i32(a, rm),
                FpSubOp::FcvtWuS => arith::single::to_ui32(a, rm),
                FpSubOp::FcvtLS => arith::single::to_i64(a, rm),
                _ => arith::single::to_ui64(a, rm),
            };
            out_gpr!(v, f);
        }
        FpSubOp::FcvtWD | FpSubOp::FcvtWuD | FpSubOp::FcvtLD | FpSubOp::FcvtLuD => {
            let rm = rm!();
            let a = fpr.read(rs1).bits();
            let (v, f) = match sub {
                FpSubOp::FcvtWD => arith::double::to_i32(a, rm),
                FpSubOp::FcvtWuD => arith::double::to_ui32(a, rm),
                FpSubOp::FcvtLD => arith::double::to_i64(a, rm),
                _ => arith::double::to_ui64(a, rm),
            };
            out_gpr!(v, f);
        }
        FpSubOp::FcvtSW | FpSubOp::FcvtSWu | FpSubOp::FcvtSL | FpSubOp::FcvtSLu => {
            let rm = rm!();
            let src = regs[rs1];
            let (r, f) = match sub {
                FpSubOp::FcvtSW => arith::single::from_i32(src as i32, rm),
                FpSubOp::FcvtSWu => arith::single::from_ui32(src as u32, rm),
                FpSubOp::FcvtSL => arith::single::from_i64(src as i64, rm),
                _ => arith::single::from_ui64(src, rm),
            };
            out_s!(r, f);
        }
        FpSubOp::FcvtDW | FpSubOp::FcvtDWu | FpSubOp::FcvtDL | FpSubOp::FcvtDLu => {
            let rm = rm!();
            let src = regs[rs1];
            let (r, f) = match sub {
                FpSubOp::FcvtDW => arith::double::from_i32(src as i32, rm),
                FpSubOp::FcvtDWu => arith::double::from_ui32(src as u32, rm),
                FpSubOp::FcvtDL => arith::double::from_i64(src as i64, rm),
                _ => arith::double::from_ui64(src, rm),
            };
            out_d!(r, f);
        }
        FpSubOp::FcvtSD => {
            let (r, f) = arith::single::from_double(fpr.read(rs1).bits(), rm!());
            out_s!(r, f);
        }
        FpSubOp::FcvtDS => {
            let _ = rm!();
            let (r, f) = arith::double::from_single(fpr.read_single_bits(rs1));
            out_d!(r, f);
        }
        FpSubOp::FmvXW => out_gpr!(
            (fpr.read_raw_u32(rs1) as i32 as i64) as u64,
            FpFlags::empty()
        ),
        FpSubOp::FmvXD => out_gpr!(fpr.read(rs1).bits(), FpFlags::empty()),
        FpSubOp::FmvWX => out_s!(regs[rs1] as u32, FpFlags::empty()),
        FpSubOp::FmvDX => out_d!(regs[rs1], FpFlags::empty()),
        FpSubOp::FliS => out_s!(arith::rva23_fp::FLI_S_TABLE[rs1], FpFlags::empty()),
        FpSubOp::FliD => out_d!(arith::rva23_fp::FLI_D_TABLE[rs1], FpFlags::empty()),
        FpSubOp::FminmS | FpSubOp::FmaxmS => {
            let (a, b) = (fpr.read_single_bits(rs1), fpr.read_single_bits(rs2));
            let (r, f) = if sub == FpSubOp::FminmS {
                arith::rva23_fp::fminm_s(a, b)
            } else {
                arith::rva23_fp::fmaxm_s(a, b)
            };
            out_s!(r, f);
        }
        FpSubOp::FminmD | FpSubOp::FmaxmD => {
            let (a, b) = (fpr.read(rs1).bits(), fpr.read(rs2).bits());
            let (r, f) = if sub == FpSubOp::FminmD {
                arith::rva23_fp::fminm_d(a, b)
            } else {
                arith::rva23_fp::fmaxm_d(a, b)
            };
            out_d!(r, f);
        }
        FpSubOp::FroundS | FpSubOp::FroundNxS => {
            let (r, f) = arith::rva23_fp::fround_s(
                fpr.read_single_bits(rs1),
                rm!(),
                sub == FpSubOp::FroundNxS,
            );
            out_s!(r, f);
        }
        FpSubOp::FroundD | FpSubOp::FroundNxD => {
            let (r, f) =
                arith::rva23_fp::fround_d(fpr.read(rs1).bits(), rm!(), sub == FpSubOp::FroundNxD);
            out_d!(r, f);
        }
        FpSubOp::FcvtModWD => {
            let (v, f) = arith::rva23_fp::fcvtmod_w_d(fpr.read(rs1).bits());
            out_gpr!(v, f);
        }
        FpSubOp::FleqS | FpSubOp::FltqS => {
            let (a, b) = (fpr.read_single_bits(rs1), fpr.read_single_bits(rs2));
            let (v, f) = if sub == FpSubOp::FleqS {
                arith::rva23_fp::fleq_s(a, b)
            } else {
                arith::rva23_fp::fltq_s(a, b)
            };
            out_gpr!(u64::from(v), f);
        }
        FpSubOp::FleqD | FpSubOp::FltqD => {
            let (a, b) = (fpr.read(rs1).bits(), fpr.read(rs2).bits());
            let (v, f) = if sub == FpSubOp::FleqD {
                arith::rva23_fp::fleq_d(a, b)
            } else {
                arith::rva23_fp::fltq_d(a, b)
            };
            out_gpr!(u64::from(v), f);
        }
        FpSubOp::FcvtSH => {
            let _ = rm!();
            let (r, f) = arith::rva23_fp::f16_to_f32(fpr.read_half_bits(rs1));
            out_s!(r, f);
        }
        FpSubOp::FcvtDH => {
            let _ = rm!();
            let (r, f) = arith::rva23_fp::f16_to_f64(fpr.read_half_bits(rs1));
            out_d!(r, f);
        }
        FpSubOp::FcvtHS => {
            let (r, f) = arith::rva23_fp::f32_to_f16(fpr.read_single_bits(rs1), rm!());
            out_h!(r, f);
        }
        FpSubOp::FcvtHD => {
            let (r, f) = arith::rva23_fp::f64_to_f16(fpr.read(rs1).bits(), rm!());
            out_h!(r, f);
        }
        FpSubOp::FmvXH => out_gpr!(
            (fpr.read_raw_u16(rs1) as i16 as i64) as u64,
            FpFlags::empty()
        ),
        FpSubOp::FmvHX => out_h!(regs[rs1] as u16, FpFlags::empty()),
    }

    true
}
