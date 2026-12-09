//! Bit-exact pure-integer IEEE 754-2008/2019 helpers for RVA23 `Zfhmin` and `Zfa`.
//!
//! Operates exclusively on integer bit patterns (no host `f32`/`f64` arithmetic),
//! matching Berkeley SoftFloat 3e and Spike semantics:
//! - `Zfhmin`: binary16 (`f16`) <-> binary32 (`f32`) / binary64 (`f64`) conversions
//!   with exact single rounding and tininess detection after rounding
//! - `Zfa`: `fli.{s,d}`, `fminm.{s,d}`, `fmaxm.{s,d}`, `fround[nx].{s,d}`,
//!   `fcvtmod.w.d`, `fleq.{s,d}`, `fltq.{s,d}`

use super::common::{shift_right_jam64, FpFlags, Rounding};
use super::double;

/// Canonical quiet NaN for IEEE 754 binary16 (half precision).
pub const CANONICAL_NAN_F16: u16 = 0x7E00;
/// Canonical quiet NaN for IEEE 754 binary32 (single precision).
pub const CANONICAL_NAN_F32: u32 = 0x7FC0_0000;
/// Canonical quiet NaN for IEEE 754 binary64 (double precision).
pub const CANONICAL_NAN_F64: u64 = 0x7FF8_0000_0000_0000;

/// NaN-boxing upper 48-bit mask for binary16 values stored in 64-bit FPRs.
pub const NAN_BOX_F16_MASK: u64 = 0xFFFF_FFFF_FFFF_0000;

/// Computational half-precision read: yields [`CANONICAL_NAN_F16`] unless upper 48 bits are all 1s.
#[inline]
pub const fn unbox_half_bits(fpr: u64) -> u16 {
    if (fpr >> 16) == 0xFFFF_FFFF_FFFF {
        fpr as u16
    } else {
        CANONICAL_NAN_F16
    }
}

/// NaN-boxes a 16-bit half-precision bit pattern into a 64-bit FPR.
#[inline]
pub const fn nan_box_f16(bits: u16) -> u64 {
    NAN_BOX_F16_MASK | (bits as u64)
}

#[inline]
const fn is_nan_f32(a: u32) -> bool {
    (a & 0x7FFF_FFFF) > 0x7F80_0000
}

#[inline]
const fn is_snan_f32(a: u32) -> bool {
    (a & 0x7FC0_0000) == 0x7F80_0000 && (a & 0x003F_FFFF) != 0
}

#[inline]
const fn is_nan_f64(a: u64) -> bool {
    (a & 0x7FFF_FFFF_FFFF_FFFF) > 0x7FF0_0000_0000_0000
}

#[inline]
const fn is_snan_f64(a: u64) -> bool {
    (a & 0x7FF8_0000_0000_0000) == 0x7FF0_0000_0000_0000 && (a & 0x0007_FFFF_FFFF_FFFF) != 0
}

// ============================================================================
// Zfhmin: binary16 <-> binary32 / binary64 conversions
// ============================================================================

/// Exact widening `FCVT.S.H`: IEEE 754 binary16 -> binary32.
pub fn f16_to_f32(a: u16) -> (u32, FpFlags) {
    let sign = u32::from((a >> 15) & 1);
    let exp = (a >> 10) & 0x1F;
    let frac = a & 0x3FF;

    if exp == 0x1F {
        if frac == 0 {
            return ((sign << 31) | 0x7F80_0000, FpFlags::empty());
        }
        let flags = if (frac & 0x200) == 0 {
            FpFlags::NV
        } else {
            FpFlags::empty()
        };
        return (CANONICAL_NAN_F32, flags);
    }

    if exp == 0 {
        if frac == 0 {
            return (sign << 31, FpFlags::empty());
        }
        // Subnormal f16 -> normal f32 (exact).
        let shift = frac.leading_zeros() - 5; // 1..=10
        let norm_frac = (u32::from(frac) << shift) & 0x3FF;
        let f32_exp = 113 - shift; // 127 - 14 - shift
        return (
            (sign << 31) | (f32_exp << 23) | (norm_frac << 13),
            FpFlags::empty(),
        );
    }

    let f32_exp = u32::from(exp) + 112; // 127 - 15
    (
        (sign << 31) | (f32_exp << 23) | (u32::from(frac) << 13),
        FpFlags::empty(),
    )
}

/// Exact widening `FCVT.D.H`: IEEE 754 binary16 -> binary64.
pub fn f16_to_f64(a: u16) -> (u64, FpFlags) {
    let (s, f1) = f16_to_f32(a);
    let (d, f2) = double::from_single(s);
    (d, f1 | f2)
}

/// Rounds and packs a normalized positive/negative finite value into IEEE 754 binary16.
///
/// `sig` must have its implicit leading 1 at bit 62 (`0x4000_0000_0000_0000..=0x7FFF_FFFF_FFFF_FFFF`),
/// with exact remaining significand bits in `61..=0`.
/// Implements IEEE 754-2008 tininess detection *after* rounding (RISC-V mandate).
fn round_pack_f16(sign: bool, exp_unbiased: i32, sig: u64, rm: Rounding) -> (u16, FpFlags) {
    let sign_bit = if sign { 0x8000u16 } else { 0u16 };
    const HALF: u64 = 1u64 << 51;
    const REM_MASK: u64 = (1u64 << 52) - 1;

    let should_inc = |q: u64, rem: u64| -> bool {
        let inexact = rem != 0;
        match rm {
            Rounding::Rne => rem > HALF || (rem == HALF && (q & 1) != 0),
            Rounding::Rtz => false,
            Rounding::Rdn => sign && inexact,
            Rounding::Rup => !sign && inexact,
            Rounding::Rmm => rem >= HALF,
        }
    };

    if exp_unbiased < -14 {
        let sub_shift = (-14 - exp_unbiased) as u32;
        let shifted = shift_right_jam64(sig, sub_shift);
        let q = shifted >> 52;
        let rem = shifted & REM_MASK;
        let inexact = rem != 0;
        let q_rounded = q + u64::from(should_inc(q, rem));

        if q_rounded == 0x400 {
            // Rounded up to exact minimum positive normal 2^-14 (0x0400).
            // Tininess after rounding: tiny iff unbounded 11-bit normal rounding
            // stays strictly below 2^-14.
            let tiny = if exp_unbiased == -15 {
                let norm_q = sig >> 52;
                let norm_rem = sig & REM_MASK;
                let norm_rounded = norm_q + u64::from(should_inc(norm_q, norm_rem));
                norm_rounded < 0x800
            } else {
                true
            };
            let mut flags = FpFlags::empty();
            if inexact {
                flags |= FpFlags::NX;
                if tiny {
                    flags |= FpFlags::UF;
                }
            }
            return (sign_bit | 0x0400, flags);
        }

        let mut flags = FpFlags::empty();
        if inexact {
            flags |= FpFlags::UF | FpFlags::NX;
        }
        return (sign_bit | (q_rounded as u16), flags);
    }

    let q = sig >> 52; // 0x400..=0x7FF
    let rem = sig & REM_MASK;
    let inexact = rem != 0;
    let mut q_rounded = q + u64::from(should_inc(q, rem));
    let mut exp_out = exp_unbiased;
    if q_rounded == 0x800 {
        q_rounded = 0x400;
        exp_out += 1;
    }

    if exp_out > 15 {
        let overflow_inf = match rm {
            Rounding::Rne | Rounding::Rmm => true,
            Rounding::Rtz => false,
            Rounding::Rdn => sign,
            Rounding::Rup => !sign,
        };
        let mag = if overflow_inf { 0x7C00u16 } else { 0x7BFFu16 };
        return (sign_bit | mag, FpFlags::OF | FpFlags::NX);
    }

    let biased_exp = ((exp_out + 15) as u16) << 10;
    let frac = (q_rounded & 0x3FF) as u16;
    let flags = if inexact {
        FpFlags::NX
    } else {
        FpFlags::empty()
    };
    (sign_bit | biased_exp | frac, flags)
}

/// Narrowing `FCVT.H.S`: IEEE 754 binary32 -> binary16.
pub fn f32_to_f16(a: u32, rm: Rounding) -> (u16, FpFlags) {
    let sign = (a >> 31) != 0;
    let sign_bit = if sign { 0x8000u16 } else { 0u16 };
    let exp = ((a >> 23) & 0xFF) as i32;
    let frac = a & 0x007F_FFFF;

    if exp == 0xFF {
        if frac == 0 {
            return (sign_bit | 0x7C00, FpFlags::empty());
        }
        let flags = if (frac & 0x0040_0000) == 0 {
            FpFlags::NV
        } else {
            FpFlags::empty()
        };
        return (CANONICAL_NAN_F16, flags);
    }

    if exp == 0 {
        if frac == 0 {
            return (sign_bit, FpFlags::empty());
        }
        // Subnormal f32: |a| < 2^-126 << 2^-25, normalize to feed round_pack_f16.
        let shift = frac.leading_zeros() - 8; // 1..=23
        let sig = (u64::from(frac) << shift) << 39; // implicit 1 at bit 62
        return round_pack_f16(sign, -126 - (shift as i32), sig, rm);
    }

    let sig = (1u64 << 62) | (u64::from(frac) << 39);
    round_pack_f16(sign, exp - 127, sig, rm)
}

/// Narrowing `FCVT.H.D`: IEEE 754 binary64 -> binary16 (single exact rounding).
pub fn f64_to_f16(a: u64, rm: Rounding) -> (u16, FpFlags) {
    let sign = (a >> 63) != 0;
    let sign_bit = if sign { 0x8000u16 } else { 0u16 };
    let exp = ((a >> 52) & 0x7FF) as i32;
    let frac = a & 0x000F_FFFF_FFFF_FFFF;

    if exp == 0x7FF {
        if frac == 0 {
            return (sign_bit | 0x7C00, FpFlags::empty());
        }
        let flags = if (frac & 0x0008_0000_0000_0000) == 0 {
            FpFlags::NV
        } else {
            FpFlags::empty()
        };
        return (CANONICAL_NAN_F16, flags);
    }

    if exp == 0 {
        if frac == 0 {
            return (sign_bit, FpFlags::empty());
        }
        // Subnormal f64: |a| < 2^-1022 << 2^-25.
        let shift = frac.leading_zeros() - 11; // 1..=52
        let sig = (frac << shift) << 10; // implicit 1 at bit 62
        return round_pack_f16(sign, -1022 - (shift as i32), sig, rm);
    }

    let sig = (1u64 << 62) | (frac << 10);
    round_pack_f16(sign, exp - 1023, sig, rm)
}

// ============================================================================
// Zfa: FLI, FMINM/FMAXM, FLEQ/FLTQ, FROUND/FROUNDNX, FCVTMOD.W.D
// ============================================================================

/// 32-entry `FLI.S` constant table (RISC-V Zfa 1.0 / Spike `fli_s.h`).
pub const FLI_S_TABLE: [u32; 32] = [
    0xBF80_0000,       // 0: -1.0
    0x0080_0000,       // 1: minimum positive normal (2^-126)
    0x3780_0000,       // 2: 2^-16
    0x3800_0000,       // 3: 2^-15
    0x3B80_0000,       // 4: 2^-8
    0x3C00_0000,       // 5: 2^-7
    0x3D80_0000,       // 6: 2^-4 (0.0625)
    0x3E00_0000,       // 7: 2^-3 (0.125)
    0x3E80_0000,       // 8: 0.25
    0x3EA0_0000,       // 9: 0.3125
    0x3EC0_0000,       // 10: 0.375
    0x3EE0_0000,       // 11: 0.4375
    0x3F00_0000,       // 12: 0.5
    0x3F20_0000,       // 13: 0.625
    0x3F40_0000,       // 14: 0.75
    0x3F60_0000,       // 15: 0.875
    0x3F80_0000,       // 16: 1.0
    0x3FA0_0000,       // 17: 1.25
    0x3FC0_0000,       // 18: 1.5
    0x3FE0_0000,       // 19: 1.75
    0x4000_0000,       // 20: 2.0
    0x4020_0000,       // 21: 2.5
    0x4040_0000,       // 22: 3.0
    0x4080_0000,       // 23: 4.0
    0x4100_0000,       // 24: 8.0
    0x4180_0000,       // 25: 16.0
    0x4300_0000,       // 26: 2^7
    0x4380_0000,       // 27: 2^8
    0x4700_0000,       // 28: 2^15
    0x4780_0000,       // 29: 2^16
    0x7F80_0000,       // 30: +inf
    CANONICAL_NAN_F32, // 31: canonical NaN
];

/// 32-entry `FLI.D` constant table (RISC-V Zfa 1.0 / Spike `fli_d.h`).
pub const FLI_D_TABLE: [u64; 32] = [
    0xBFF0_0000_0000_0000, // 0: -1.0
    0x0010_0000_0000_0000, // 1: minimum positive normal (2^-1022)
    0x3EF0_0000_0000_0000, // 2: 2^-16
    0x3F00_0000_0000_0000, // 3: 2^-15
    0x3F70_0000_0000_0000, // 4: 2^-8
    0x3F80_0000_0000_0000, // 5: 2^-7
    0x3FB0_0000_0000_0000, // 6: 2^-4 (0.0625)
    0x3FC0_0000_0000_0000, // 7: 2^-3 (0.125)
    0x3FD0_0000_0000_0000, // 8: 0.25
    0x3FD4_0000_0000_0000, // 9: 0.3125
    0x3FD8_0000_0000_0000, // 10: 0.375
    0x3FDC_0000_0000_0000, // 11: 0.4375
    0x3FE0_0000_0000_0000, // 12: 0.5
    0x3FE4_0000_0000_0000, // 13: 0.625
    0x3FE8_0000_0000_0000, // 14: 0.75
    0x3FEC_0000_0000_0000, // 15: 0.875
    0x3FF0_0000_0000_0000, // 16: 1.0
    0x3FF4_0000_0000_0000, // 17: 1.25
    0x3FF8_0000_0000_0000, // 18: 1.5
    0x3FFC_0000_0000_0000, // 19: 1.75
    0x4000_0000_0000_0000, // 20: 2.0
    0x4004_0000_0000_0000, // 21: 2.5
    0x4008_0000_0000_0000, // 22: 3.0
    0x4010_0000_0000_0000, // 23: 4.0
    0x4020_0000_0000_0000, // 24: 8.0
    0x4030_0000_0000_0000, // 25: 16.0
    0x4060_0000_0000_0000, // 26: 2^7
    0x4070_0000_0000_0000, // 27: 2^8
    0x40E0_0000_0000_0000, // 28: 2^15
    0x40F0_0000_0000_0000, // 29: 2^16
    0x7FF0_0000_0000_0000, // 30: +inf
    CANONICAL_NAN_F64,     // 31: canonical NaN
];

#[inline]
const fn total_order_key_f32(a: u32) -> i32 {
    let s = a as i32;
    let mask = ((s >> 31) as u32) >> 1;
    (a ^ mask) as i32
}

#[inline]
const fn total_order_key_f64(a: u64) -> i64 {
    let s = a as i64;
    let mask = ((s >> 63) as u64) >> 1;
    (a ^ mask) as i64
}

/// `FMINM.S` (IEEE 754-2019 minimum): returns canonical NaN if either operand is NaN.
pub fn fminm_s(a: u32, b: u32) -> (u32, FpFlags) {
    let flags = if is_snan_f32(a) || is_snan_f32(b) {
        FpFlags::NV
    } else {
        FpFlags::empty()
    };
    if is_nan_f32(a) || is_nan_f32(b) {
        return (CANONICAL_NAN_F32, flags);
    }
    let res = if total_order_key_f32(a) <= total_order_key_f32(b) {
        a
    } else {
        b
    };
    (res, flags)
}

/// `FMAXM.S` (IEEE 754-2019 maximum): returns canonical NaN if either operand is NaN.
pub fn fmaxm_s(a: u32, b: u32) -> (u32, FpFlags) {
    let flags = if is_snan_f32(a) || is_snan_f32(b) {
        FpFlags::NV
    } else {
        FpFlags::empty()
    };
    if is_nan_f32(a) || is_nan_f32(b) {
        return (CANONICAL_NAN_F32, flags);
    }
    let res = if total_order_key_f32(a) >= total_order_key_f32(b) {
        a
    } else {
        b
    };
    (res, flags)
}

/// `FMINM.D` (IEEE 754-2019 minimum).
pub fn fminm_d(a: u64, b: u64) -> (u64, FpFlags) {
    let flags = if is_snan_f64(a) || is_snan_f64(b) {
        FpFlags::NV
    } else {
        FpFlags::empty()
    };
    if is_nan_f64(a) || is_nan_f64(b) {
        return (CANONICAL_NAN_F64, flags);
    }
    let res = if total_order_key_f64(a) <= total_order_key_f64(b) {
        a
    } else {
        b
    };
    (res, flags)
}

/// `FMAXM.D` (IEEE 754-2019 maximum).
pub fn fmaxm_d(a: u64, b: u64) -> (u64, FpFlags) {
    let flags = if is_snan_f64(a) || is_snan_f64(b) {
        FpFlags::NV
    } else {
        FpFlags::empty()
    };
    if is_nan_f64(a) || is_nan_f64(b) {
        return (CANONICAL_NAN_F64, flags);
    }
    let res = if total_order_key_f64(a) >= total_order_key_f64(b) {
        a
    } else {
        b
    };
    (res, flags)
}

/// `FLEQ.S`: quiet `<=` comparison (raises `NV` only on sNaN, never on qNaN).
pub fn fleq_s(a: u32, b: u32) -> (u32, FpFlags) {
    if is_nan_f32(a) || is_nan_f32(b) {
        let flags = if is_snan_f32(a) || is_snan_f32(b) {
            FpFlags::NV
        } else {
            FpFlags::empty()
        };
        return (0, flags);
    }
    let both_zero = ((a | b) & 0x7FFF_FFFF) == 0;
    let le = both_zero || total_order_key_f32(a) <= total_order_key_f32(b);
    (u32::from(le), FpFlags::empty())
}

/// `FLTQ.S`: quiet `<` comparison (raises `NV` only on sNaN, never on qNaN).
pub fn fltq_s(a: u32, b: u32) -> (u32, FpFlags) {
    if is_nan_f32(a) || is_nan_f32(b) {
        let flags = if is_snan_f32(a) || is_snan_f32(b) {
            FpFlags::NV
        } else {
            FpFlags::empty()
        };
        return (0, flags);
    }
    let both_zero = ((a | b) & 0x7FFF_FFFF) == 0;
    let lt = !both_zero && total_order_key_f32(a) < total_order_key_f32(b);
    (u32::from(lt), FpFlags::empty())
}

/// `FLEQ.D`: quiet `<=` comparison.
pub fn fleq_d(a: u64, b: u64) -> (u32, FpFlags) {
    if is_nan_f64(a) || is_nan_f64(b) {
        let flags = if is_snan_f64(a) || is_snan_f64(b) {
            FpFlags::NV
        } else {
            FpFlags::empty()
        };
        return (0, flags);
    }
    let both_zero = ((a | b) & 0x7FFF_FFFF_FFFF_FFFF) == 0;
    let le = both_zero || total_order_key_f64(a) <= total_order_key_f64(b);
    (u32::from(le), FpFlags::empty())
}

/// `FLTQ.D`: quiet `<` comparison.
pub fn fltq_d(a: u64, b: u64) -> (u32, FpFlags) {
    if is_nan_f64(a) || is_nan_f64(b) {
        let flags = if is_snan_f64(a) || is_snan_f64(b) {
            FpFlags::NV
        } else {
            FpFlags::empty()
        };
        return (0, flags);
    }
    let both_zero = ((a | b) & 0x7FFF_FFFF_FFFF_FFFF) == 0;
    let lt = !both_zero && total_order_key_f64(a) < total_order_key_f64(b);
    (u32::from(lt), FpFlags::empty())
}

/// `FROUND.S` (`exact = false`) and `FROUNDNX.S` (`exact = true`).
pub fn fround_s(a: u32, rm: Rounding, exact: bool) -> (u32, FpFlags) {
    if is_nan_f32(a) {
        let flags = if is_snan_f32(a) {
            FpFlags::NV
        } else {
            FpFlags::empty()
        };
        return (CANONICAL_NAN_F32, flags);
    }
    let sign = (a >> 31) != 0;
    let sign_bit = a & 0x8000_0000;
    let exp = ((a >> 23) & 0xFF) as i32;
    let frac = a & 0x007F_FFFF;

    if exp == 0xFF || (a & 0x7FFF_FFFF) == 0 {
        return (a, FpFlags::empty());
    }

    let true_exp = exp - 127;
    if true_exp >= 23 {
        return (a, FpFlags::empty());
    }

    let nx = if exact { FpFlags::NX } else { FpFlags::empty() };
    if true_exp < 0 {
        let round_to_one = match rm {
            Rounding::Rtz => false,
            Rounding::Rdn => sign,
            Rounding::Rup => !sign,
            Rounding::Rmm => true_exp == -1,
            Rounding::Rne => true_exp == -1 && frac != 0,
        };
        let mag = if round_to_one { 0x3F80_0000 } else { 0 };
        return (sign_bit | mag, nx);
    }

    let frac_shift = (23 - true_exp) as u32;
    let frac_mask = (1u32 << frac_shift) - 1;
    let half_bit = 1u32 << (frac_shift - 1);
    let rem = a & frac_mask;
    if rem == 0 {
        return (a, FpFlags::empty());
    }
    let trunc = a & !frac_mask;
    let inc = match rm {
        Rounding::Rtz => false,
        Rounding::Rdn => sign,
        Rounding::Rup => !sign,
        Rounding::Rmm => rem >= half_bit,
        Rounding::Rne => rem > half_bit || (rem == half_bit && ((trunc >> frac_shift) & 1) != 0),
    };
    let res = if inc {
        trunc.wrapping_add(1u32 << frac_shift)
    } else {
        trunc
    };
    (res, nx)
}

/// `FROUND.D` (`exact = false`) and `FROUNDNX.D` (`exact = true`).
pub fn fround_d(a: u64, rm: Rounding, exact: bool) -> (u64, FpFlags) {
    if is_nan_f64(a) {
        let flags = if is_snan_f64(a) {
            FpFlags::NV
        } else {
            FpFlags::empty()
        };
        return (CANONICAL_NAN_F64, flags);
    }
    let sign = (a >> 63) != 0;
    let sign_bit = a & 0x8000_0000_0000_0000;
    let exp = ((a >> 52) & 0x7FF) as i32;
    let frac = a & 0x000F_FFFF_FFFF_FFFF;

    if exp == 0x7FF || (a & 0x7FFF_FFFF_FFFF_FFFF) == 0 {
        return (a, FpFlags::empty());
    }

    let true_exp = exp - 1023;
    if true_exp >= 52 {
        return (a, FpFlags::empty());
    }

    let nx = if exact { FpFlags::NX } else { FpFlags::empty() };
    if true_exp < 0 {
        let round_to_one = match rm {
            Rounding::Rtz => false,
            Rounding::Rdn => sign,
            Rounding::Rup => !sign,
            Rounding::Rmm => true_exp == -1,
            Rounding::Rne => true_exp == -1 && frac != 0,
        };
        let mag = if round_to_one {
            0x3FF0_0000_0000_0000
        } else {
            0
        };
        return (sign_bit | mag, nx);
    }

    let frac_shift = (52 - true_exp) as u32;
    let frac_mask = (1u64 << frac_shift) - 1;
    let half_bit = 1u64 << (frac_shift - 1);
    let rem = a & frac_mask;
    if rem == 0 {
        return (a, FpFlags::empty());
    }
    let trunc = a & !frac_mask;
    let inc = match rm {
        Rounding::Rtz => false,
        Rounding::Rdn => sign,
        Rounding::Rup => !sign,
        Rounding::Rmm => rem >= half_bit,
        Rounding::Rne => rem > half_bit || (rem == half_bit && ((trunc >> frac_shift) & 1) != 0),
    };
    let res = if inc {
        trunc.wrapping_add(1u64 << frac_shift)
    } else {
        trunc
    };
    (res, nx)
}

/// `FCVTMOD.W.D`: modular RTZ conversion of binary64 to sign-extended 32-bit integer
/// (exact port of RISC-V Zfa 1.0 / Spike `fcvtmod_w_d.h`).
pub fn fcvtmod_w_d(a: u64) -> (u64, FpFlags) {
    let sign = (a >> 63) != 0;
    let exp = ((a >> 52) & 0x7FF) as i32;
    let mut frac = a & 0x000F_FFFF_FFFF_FFFF;

    let mut inexact = false;
    let mut invalid = false;

    if exp == 0 {
        inexact = frac != 0;
        frac = 0;
    } else if exp == 0x7FF {
        invalid = true;
        frac = 0;
    } else {
        let true_exp = exp - 1023;
        let shift = true_exp - 52;
        frac |= 1u64 << 52;

        if shift >= 64 {
            frac = 0;
        } else if shift >= 0 {
            frac <<= shift as u32;
        } else if shift > -64 {
            inexact = (frac << (64 + shift) as u32) != 0;
            frac >>= (-shift) as u32;
        } else {
            frac = 0;
            inexact = true;
        }

        let limit = if sign { 0x8000_0000u64 } else { 0x7FFF_FFFFu64 };
        if true_exp > 31 || frac > limit {
            invalid = true;
            inexact = false; // NV takes precedence over NX
        }

        if sign {
            frac = frac.wrapping_neg();
        }
    }

    let result = (frac as i32 as i64) as u64;
    let mut flags = FpFlags::empty();
    if inexact {
        flags |= FpFlags::NX;
    }
    if invalid {
        flags |= FpFlags::NV;
    }
    (result, flags)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhaustive_f16_round_trip_f32_and_f64() {
        for raw in 0u16..=u16::MAX {
            let exp = (raw >> 10) & 0x1F;
            let frac = raw & 0x3FF;
            let is_nan = exp == 0x1F && frac != 0;
            let is_snan = is_nan && (frac & 0x200) == 0;

            let (s, f1) = f16_to_f32(raw);
            let (h_from_s, f2) = f32_to_f16(s, Rounding::Rne);
            let (d, f3) = f16_to_f64(raw);
            let (h_from_d, f4) = f64_to_f16(d, Rounding::Rne);

            if is_nan {
                assert_eq!(s, CANONICAL_NAN_F32);
                assert_eq!(d, CANONICAL_NAN_F64);
                assert_eq!(h_from_s, CANONICAL_NAN_F16);
                assert_eq!(h_from_d, CANONICAL_NAN_F16);
                let expected = if is_snan {
                    FpFlags::NV
                } else {
                    FpFlags::empty()
                };
                assert_eq!(f1, expected, "f16_to_f32 flags for {raw:#06x}");
                assert_eq!(f3, expected, "f16_to_f64 flags for {raw:#06x}");
                assert_eq!(f2, FpFlags::empty());
                assert_eq!(f4, FpFlags::empty());
            } else {
                assert_eq!(h_from_s, raw, "f16->f32->f16 mismatch for {raw:#06x}");
                assert_eq!(h_from_d, raw, "f16->f64->f16 mismatch for {raw:#06x}");
                assert_eq!(f1, FpFlags::empty());
                assert_eq!(f2, FpFlags::empty());
                assert_eq!(f3, FpFlags::empty());
                assert_eq!(f4, FpFlags::empty());
            }
        }
    }

    #[test]
    fn f32_and_f64_to_f16_tininess_after_rounding_and_no_double_rounding() {
        // IEEE 754-2008 §7.5 post-rounding tininess boundary for binary16 (min normal = 2^-14):
        // - 0x387F_C000 = 2^-14 - 2^-24: exact largest subnormal 0x03FF -> no flags.
        // - 0x387F_E000 = 2^-14 - 2^-25: exact 11-bit unbounded value (strictly < 2^-14),
        //   so it IS tiny after rounding even though subnormal RNE rounds it up to 0x0400 -> UF | NX!
        // - 0x387F_F000 = 2^-14 - 2^-26: unbounded 11-bit RNE rounds up to 2^-14 (NOT < 2^-14),
        //   so it is NOT tiny after rounding -> NX only (no UF)!
        let (h_exact, fl_exact) = f32_to_f16(0x387F_C000, Rounding::Rne);
        assert_eq!(h_exact, 0x03FF);
        assert_eq!(fl_exact, FpFlags::empty());

        let (h_tiny_norm, fl_tiny_norm) = f32_to_f16(0x387F_E000, Rounding::Rne);
        assert_eq!(h_tiny_norm, 0x0400);
        assert_eq!(fl_tiny_norm, FpFlags::UF | FpFlags::NX);

        let (h_not_tiny, fl_not_tiny) = f32_to_f16(0x387F_F000, Rounding::Rne);
        assert_eq!(h_not_tiny, 0x0400);
        assert_eq!(fl_not_tiny, FpFlags::NX);

        let (h_rtz, fl_rtz) = f32_to_f16(0x387F_F000, Rounding::Rtz);
        assert_eq!(h_rtz, 0x03FF);
        assert_eq!(fl_rtz, FpFlags::UF | FpFlags::NX);

        // Double-rounding immunity for f64_to_f16:
        // Value = 1.0 + 2^-11 + 2^-52 = exact halfway between 0x3C00 (1.0) and 0x3C01 (1.0+2^-10)
        // PLUS 1 f64 ULP. Single-rounded f64->f16 MUST round up to 0x3C01; a buggy f64->f32->f16
        // would round to 1.0 + 2^-11 in f32 and then tie-to-even back down to 0x3C00!
        let midpoint_plus_ulp = 0x3FF0_0200_0000_0001u64;
        let (h_single, fl_single) = f64_to_f16(midpoint_plus_ulp, Rounding::Rne);
        assert_eq!(h_single, 0x3C01);
        assert_eq!(fl_single, FpFlags::NX);

        // Overflow behavior across rounding modes: 65536.0 = 0x4780_0000
        assert_eq!(
            f32_to_f16(0x4780_0000, Rounding::Rne),
            (0x7C00, FpFlags::OF | FpFlags::NX)
        );
        assert_eq!(
            f32_to_f16(0x4780_0000, Rounding::Rtz),
            (0x7BFF, FpFlags::OF | FpFlags::NX)
        );
        assert_eq!(
            f32_to_f16(0x4780_0000, Rounding::Rdn),
            (0x7BFF, FpFlags::OF | FpFlags::NX)
        );
        assert_eq!(
            f32_to_f16(0xC780_0000, Rounding::Rup),
            (0xFBFF, FpFlags::OF | FpFlags::NX)
        );
        assert_eq!(
            f32_to_f16(0xC780_0000, Rounding::Rdn),
            (0xFC00, FpFlags::OF | FpFlags::NX)
        );
    }

    #[test]
    fn zfa_minm_maxm_leq_ltq_round_and_cvtmod() {
        let neg_zero_s = 0x8000_0000u32;
        let pos_zero_s = 0x0000_0000u32;
        let qnan_s = 0x7FC0_0001u32;
        let snan_s = 0x7F80_0001u32;
        let one_s = 0x3F80_0000u32;

        // fminm/fmaxm: -0.0 < +0.0, NaN propagates as canonical NaN
        assert_eq!(
            fminm_s(pos_zero_s, neg_zero_s),
            (neg_zero_s, FpFlags::empty())
        );
        assert_eq!(
            fmaxm_s(neg_zero_s, pos_zero_s),
            (pos_zero_s, FpFlags::empty())
        );
        assert_eq!(
            fminm_s(one_s, qnan_s),
            (CANONICAL_NAN_F32, FpFlags::empty())
        );
        assert_eq!(
            fmaxm_s(qnan_s, one_s),
            (CANONICAL_NAN_F32, FpFlags::empty())
        );
        assert_eq!(fminm_s(one_s, snan_s), (CANONICAL_NAN_F32, FpFlags::NV));

        // fleq/fltq: quiet on qNaN, NV only on sNaN, -0.0 == +0.0
        assert_eq!(fleq_s(neg_zero_s, pos_zero_s), (1, FpFlags::empty()));
        assert_eq!(fltq_s(neg_zero_s, pos_zero_s), (0, FpFlags::empty()));
        assert_eq!(fleq_s(one_s, qnan_s), (0, FpFlags::empty()));
        assert_eq!(fltq_s(qnan_s, one_s), (0, FpFlags::empty()));
        assert_eq!(fleq_s(one_s, snan_s), (0, FpFlags::NV));
        assert_eq!(fltq_s(snan_s, one_s), (0, FpFlags::NV));

        // fround vs froundnx: -0.5 under RNE -> -0.0; under RMM -> -1.0
        let neg_half_s = 0xBF00_0000u32;
        let neg_one_s = 0xBF80_0000u32;
        assert_eq!(
            fround_s(neg_half_s, Rounding::Rne, false),
            (neg_zero_s, FpFlags::empty())
        );
        assert_eq!(
            fround_s(neg_half_s, Rounding::Rne, true),
            (neg_zero_s, FpFlags::NX)
        );
        assert_eq!(
            fround_s(neg_half_s, Rounding::Rmm, true),
            (neg_one_s, FpFlags::NX)
        );
        // Exact integer raises no NX even for froundnx
        assert_eq!(
            fround_s(0x4040_0000, Rounding::Rne, true),
            (0x4040_0000, FpFlags::empty())
        );
        // Carry into exponent: 1.75 -> 2.0
        assert_eq!(
            fround_s(0x3FE0_0000, Rounding::Rne, true),
            (0x4000_0000, FpFlags::NX)
        );

        // fcvtmod.w.d edge cases
        assert_eq!(
            fcvtmod_w_d(0xC1E0_0000_0000_0000),
            (0xFFFF_FFFF_8000_0000, FpFlags::empty())
        ); // -2^31
        assert_eq!(
            fcvtmod_w_d(0xC1E0_0000_0010_0000),
            (0xFFFF_FFFF_8000_0000, FpFlags::NX)
        ); // -2^31 - 0.5
        assert_eq!(
            fcvtmod_w_d(0x41E0_0000_0000_0000),
            (0xFFFF_FFFF_8000_0000, FpFlags::NV)
        ); // +2^31
        assert_eq!(fcvtmod_w_d(0x41F0_0000_0050_0000), (5, FpFlags::NV)); // 2^32 + 5
        assert_eq!(fcvtmod_w_d(0x43F0_0000_0000_0000), (0, FpFlags::NV)); // 2^64
        assert_eq!(fcvtmod_w_d(0x7FF0_0000_0000_0000), (0, FpFlags::NV)); // +inf
        assert_eq!(fcvtmod_w_d(CANONICAL_NAN_F64), (0, FpFlags::NV)); // qNaN
        assert_eq!(fcvtmod_w_d(0x0000_0000_0000_0001), (0, FpFlags::NX)); // tiny subnormal
        assert_eq!(fcvtmod_w_d(0x8000_0000_0000_0000), (0, FpFlags::empty())); // -0.0

        // Spot-check FLI tables
        assert_eq!(FLI_S_TABLE[0], 0xBF80_0000); // -1.0
        assert_eq!(FLI_S_TABLE[1], 0x0080_0000); // min normal f32 (2^-126)
        assert_eq!(FLI_S_TABLE[16], 0x3F80_0000); // 1.0
        assert_eq!(FLI_S_TABLE[30], 0x7F80_0000); // +inf
        assert_eq!(FLI_S_TABLE[31], CANONICAL_NAN_F32);
        assert_eq!(FLI_D_TABLE[0], 0xBFF0_0000_0000_0000); // -1.0
        assert_eq!(FLI_D_TABLE[1], 0x0010_0000_0000_0000); // min normal f64 (2^-1022)
        assert_eq!(FLI_D_TABLE[30], 0x7FF0_0000_0000_0000); // +inf
        assert_eq!(FLI_D_TABLE[31], CANONICAL_NAN_F64);
    }
}
