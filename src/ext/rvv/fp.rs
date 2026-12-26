//! RVV 1.0 vector floating-point operations (`OPFVV = 0b001` and `OPFVF = 0b101` under `OP-V = 0x57`, §§13–14, §16).

use crate::ext::{
    CsrSideEffects, EncodingClaim, ExtensionExecError, ExtensionExecOutcome, ExtensionHost,
};
use crate::fpu::arith::{double, single, FpFlags, Rounding};
use crate::fpu::nan_boxing::{
    unbox_single_bits, CANONICAL_NAN_F32, CANONICAL_NAN_F64, NAN_BOX_MASK,
};

use super::state::RvvState;

const OPCODE_OP_V: u32 = 0x57;
const FUNCT3_OPFVV: u8 = 0b001;
const FUNCT3_OPFVF: u8 = 0b101;

/// RVV 1.0 Appendix A 128-entry reciprocal square-root estimate lookup table.
const RSQRT7_TABLE: [u8; 128] = [
    52, 51, 50, 48, 47, 46, 44, 43, 42, 41, 40, 39, 38, 36, 35, 34, 33, 32, 31, 30, 30, 29, 28, 27,
    26, 25, 24, 23, 23, 22, 21, 20, 19, 19, 18, 17, 16, 16, 15, 14, 14, 13, 12, 12, 11, 10, 10, 9,
    9, 8, 7, 7, 6, 6, 5, 4, 4, 3, 3, 2, 2, 1, 1, 0, 127, 125, 123, 121, 119, 118, 116, 114, 113,
    111, 109, 108, 106, 105, 103, 102, 100, 99, 97, 96, 95, 93, 92, 91, 90, 88, 87, 86, 85, 84, 83,
    82, 80, 79, 78, 77, 76, 75, 74, 73, 72, 71, 70, 70, 69, 68, 67, 66, 65, 64, 63, 63, 62, 61, 60,
    59, 59, 58, 57, 56, 56, 55, 54, 53,
];

/// RVV 1.0 Appendix A 128-entry reciprocal estimate lookup table.
const REC7_TABLE: [u8; 128] = [
    127, 125, 123, 121, 119, 117, 116, 114, 112, 110, 109, 107, 105, 104, 102, 100, 99, 97, 96, 94,
    93, 91, 90, 88, 87, 85, 84, 83, 81, 80, 79, 77, 76, 75, 74, 72, 71, 70, 69, 68, 66, 65, 64, 63,
    62, 61, 60, 59, 58, 57, 56, 55, 54, 53, 52, 51, 50, 49, 48, 47, 46, 45, 44, 43, 42, 41, 40, 40,
    39, 38, 37, 36, 35, 35, 34, 33, 32, 31, 31, 30, 29, 28, 28, 27, 26, 25, 25, 24, 23, 23, 22, 21,
    21, 20, 19, 19, 18, 17, 17, 16, 15, 15, 14, 14, 13, 12, 12, 11, 11, 10, 9, 9, 8, 8, 7, 7, 6, 5,
    5, 4, 4, 3, 3, 2, 2, 1, 1, 0,
];

/// Standard `(funct6, funct3)` pairs where `vm`, `vs2`, `vs1/rs1`, and `vd` are free operand fields.
const FREE_OPERAND_TABLE: &[(u8, u8)] = &[
    // OPFVV (funct3 = 0b001)
    (0x00, FUNCT3_OPFVV), // vfadd.vv
    (0x01, FUNCT3_OPFVV), // vfredusum.vs
    (0x02, FUNCT3_OPFVV), // vfsub.vv
    (0x03, FUNCT3_OPFVV), // vfredosum.vs
    (0x04, FUNCT3_OPFVV), // vfmin.vv
    (0x05, FUNCT3_OPFVV), // vfredmin.vs
    (0x06, FUNCT3_OPFVV), // vfmax.vv
    (0x07, FUNCT3_OPFVV), // vfredmax.vs
    (0x08, FUNCT3_OPFVV), // vfsgnj.vv
    (0x09, FUNCT3_OPFVV), // vfsgnjn.vv
    (0x0A, FUNCT3_OPFVV), // vfsgnjx.vv
    (0x18, FUNCT3_OPFVV), // vmfeq.vv
    (0x19, FUNCT3_OPFVV), // vmfle.vv
    (0x1B, FUNCT3_OPFVV), // vmflt.vv
    (0x1C, FUNCT3_OPFVV), // vmfne.vv
    (0x20, FUNCT3_OPFVV), // vfdiv.vv
    (0x24, FUNCT3_OPFVV), // vfmul.vv
    (0x28, FUNCT3_OPFVV), // vfmadd.vv
    (0x29, FUNCT3_OPFVV), // vfnmadd.vv
    (0x2A, FUNCT3_OPFVV), // vfmsub.vv
    (0x2B, FUNCT3_OPFVV), // vfnmsub.vv
    (0x2C, FUNCT3_OPFVV), // vfmacc.vv
    (0x2D, FUNCT3_OPFVV), // vfnmacc.vv
    (0x2E, FUNCT3_OPFVV), // vfmsac.vv
    (0x2F, FUNCT3_OPFVV), // vfnmsac.vv
    (0x30, FUNCT3_OPFVV), // vfwadd.vv
    (0x31, FUNCT3_OPFVV), // vfwredusum.vs
    (0x32, FUNCT3_OPFVV), // vfwsub.vv
    (0x33, FUNCT3_OPFVV), // vfwredosum.vs
    (0x34, FUNCT3_OPFVV), // vfwadd.wv
    (0x36, FUNCT3_OPFVV), // vfwsub.wv
    (0x38, FUNCT3_OPFVV), // vfwmul.vv
    (0x3C, FUNCT3_OPFVV), // vfwmacc.vv
    (0x3D, FUNCT3_OPFVV), // vfwnmacc.vv
    (0x3E, FUNCT3_OPFVV), // vfwmsac.vv
    (0x3F, FUNCT3_OPFVV), // vfwnmsac.vv
    // OPFVF (funct3 = 0b101)
    (0x00, FUNCT3_OPFVF), // vfadd.vf
    (0x02, FUNCT3_OPFVF), // vfsub.vf
    (0x04, FUNCT3_OPFVF), // vfmin.vf
    (0x06, FUNCT3_OPFVF), // vfmax.vf
    (0x08, FUNCT3_OPFVF), // vfsgnj.vf
    (0x09, FUNCT3_OPFVF), // vfsgnjn.vf
    (0x0A, FUNCT3_OPFVF), // vfsgnjx.vf
    (0x0E, FUNCT3_OPFVF), // vfslide1up.vf
    (0x0F, FUNCT3_OPFVF), // vfslide1down.vf
    (0x18, FUNCT3_OPFVF), // vmfeq.vf
    (0x19, FUNCT3_OPFVF), // vmfle.vf
    (0x1B, FUNCT3_OPFVF), // vmflt.vf
    (0x1C, FUNCT3_OPFVF), // vmfne.vf
    (0x1D, FUNCT3_OPFVF), // vmfgt.vf
    (0x1F, FUNCT3_OPFVF), // vmfge.vf
    (0x20, FUNCT3_OPFVF), // vfdiv.vf
    (0x21, FUNCT3_OPFVF), // vfrdiv.vf
    (0x24, FUNCT3_OPFVF), // vfmul.vf
    (0x27, FUNCT3_OPFVF), // vfrsub.vf
    (0x28, FUNCT3_OPFVF), // vfmadd.vf
    (0x29, FUNCT3_OPFVF), // vfnmadd.vf
    (0x2A, FUNCT3_OPFVF), // vfmsub.vf
    (0x2B, FUNCT3_OPFVF), // vfnmsub.vf
    (0x2C, FUNCT3_OPFVF), // vfmacc.vf
    (0x2D, FUNCT3_OPFVF), // vfnmacc.vf
    (0x2E, FUNCT3_OPFVF), // vfmsac.vf
    (0x2F, FUNCT3_OPFVF), // vfnmsac.vf
    (0x30, FUNCT3_OPFVF), // vfwadd.vf
    (0x32, FUNCT3_OPFVF), // vfwsub.vf
    (0x34, FUNCT3_OPFVF), // vfwadd.wf
    (0x36, FUNCT3_OPFVF), // vfwsub.wf
    (0x38, FUNCT3_OPFVF), // vfwmul.vf
    (0x3C, FUNCT3_OPFVF), // vfwmacc.vf
    (0x3D, FUNCT3_OPFVF), // vfwnmacc.vf
    (0x3E, FUNCT3_OPFVF), // vfwmsac.vf
    (0x3F, FUNCT3_OPFVF), // vfwnmsac.vf
];

const VFUNARY0_VS1: &[u8] = &[
    0, 1, 2, 3, 6, 7, // vfcvt.*
    8, 9, 10, 11, 12, 14, 15, // vfwcvt.*
    16, 17, 18, 19, 20, 21, 22, 23, // vfncvt.*
];

const VFUNARY1_VS1: &[u8] = &[
    0,  // vfsqrt.v
    4,  // vfrsqrt7.v
    5,  // vfrec7.v
    16, // vfclass.v
];

/// Returns all `OPFVV` / `OPFVF` encoding claims owned by `fp`.
pub(super) fn encoding_claims() -> Vec<EncodingClaim> {
    let mut claims: Vec<EncodingClaim> = FREE_OPERAND_TABLE
        .iter()
        .map(|&(funct6, funct3)| {
            EncodingClaim::new_32(
                0xFC00_707F,
                (u32::from(funct6) << 26) | (u32::from(funct3) << 12) | OPCODE_OP_V,
            )
        })
        .collect();

    // `VFUNARY0` (`funct6 = 0x12`, `OPFVV`, exact `vs1` selectors).
    for &vs1 in VFUNARY0_VS1 {
        claims.push(EncodingClaim::new_32(
            0xFC0F_F07F,
            (0x12u32 << 26)
                | (u32::from(vs1) << 15)
                | (u32::from(FUNCT3_OPFVV) << 12)
                | OPCODE_OP_V,
        ));
    }

    // `VFUNARY1` (`funct6 = 0x13`, `OPFVV`, exact `vs1` selectors).
    for &vs1 in VFUNARY1_VS1 {
        claims.push(EncodingClaim::new_32(
            0xFC0F_F07F,
            (0x13u32 << 26)
                | (u32::from(vs1) << 15)
                | (u32::from(FUNCT3_OPFVV) << 12)
                | OPCODE_OP_V,
        ));
    }

    // `vfmv.f.s` (`funct6 = 0x10`, `OPFVV`, `vm = 1`, `vs1 = 0`).
    claims.push(EncodingClaim::new_32(
        0xFE0F_F07F,
        (0x10u32 << 26) | (1 << 25) | (u32::from(FUNCT3_OPFVV) << 12) | OPCODE_OP_V,
    ));

    // `vfmv.s.f` (`funct6 = 0x10`, `OPFVF`, `vm = 1`, `vs2 = 0`).
    claims.push(EncodingClaim::new_32(
        0xFFF0_707F,
        (0x10u32 << 26) | (1 << 25) | (u32::from(FUNCT3_OPFVF) << 12) | OPCODE_OP_V,
    ));

    // `vfmerge.vfm` (`funct6 = 0x17`, `OPFVF`, `vm = 0`).
    claims.push(EncodingClaim::new_32(
        0xFE00_707F,
        (0x17u32 << 26) | (u32::from(FUNCT3_OPFVF) << 12) | OPCODE_OP_V,
    ));

    // `vfmv.v.f` (`funct6 = 0x17`, `OPFVF`, `vm = 1`, `vs2 = 0`).
    claims.push(EncodingClaim::new_32(
        0xFFF0_707F,
        (0x17u32 << 26) | (1 << 25) | (u32::from(FUNCT3_OPFVF) << 12) | OPCODE_OP_V,
    ));

    claims
}

/// Returns `true` iff `raw` matches one of `fp`'s exact encoding claims.
#[cfg(test)]
#[inline]
pub(super) fn handles(raw: u32) -> bool {
    if (raw & 0x7F) != OPCODE_OP_V {
        return false;
    }
    let funct6 = ((raw >> 26) & 0x3F) as u8;
    let vm = ((raw >> 25) & 1) != 0;
    let vs2 = ((raw >> 20) & 0x1F) as u8;
    let vs1 = ((raw >> 15) & 0x1F) as u8;
    let funct3 = ((raw >> 12) & 0x7) as u8;
    decode_op(funct6, vm, vs2, vs1, funct3).is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SingleAluOp {
    Vfadd,
    Vfsub,
    Vfrsub,
    Vfmul,
    Vfdiv,
    Vfrdiv,
    Vfmin,
    Vfmax,
    Vfsgnj,
    Vfsgnjn,
    Vfsgnjx,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FmaOp {
    Vfmadd,
    Vfnmadd,
    Vfmsub,
    Vfnmsub,
    Vfmacc,
    Vfnmacc,
    Vfmsac,
    Vfnmsac,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WidenAluOp {
    VfwaddVv,
    VfwsubVv,
    VfwaddWv,
    VfwsubWv,
    VfwmulVv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WidenFmaOp {
    Vfwmacc,
    Vfwnmacc,
    Vfwmsac,
    Vfwnmsac,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unary1Op {
    Vfsqrt,
    Vfrsqrt7,
    Vfrec7,
    Vfclass,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmpOp {
    Vmfeq,
    Vmfle,
    Vmflt,
    Vmfne,
    Vmfgt,
    Vmfge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CvtKind {
    // Single-width (`SEW -> SEW`)
    XuF,
    XF,
    FXu,
    FX,
    RtzXuF,
    RtzXF,
    // Widening (`SEW -> 2*SEW`)
    WidenXuF,
    WidenXF,
    WidenFXu,
    WidenFX,
    WidenFF,
    WidenRtzXuF,
    WidenRtzXF,
    // Narrowing (`2*SEW -> SEW`)
    NarrowXuF,
    NarrowXF,
    NarrowFXu,
    NarrowFX,
    NarrowFF,
    NarrowRodFF,
    NarrowRtzXuF,
    NarrowRtzXF,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RedSingleOp {
    Sum,
    Min,
    Max,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FpOp {
    SingleAlu(SingleAluOp),
    SingleFma(FmaOp),
    WidenAlu(WidenAluOp),
    WidenFma(WidenFmaOp),
    Unary1(Unary1Op),
    Compare(CmpOp),
    MergeOrMv,
    MvFS,
    MvSF,
    Slide1Up,
    Slide1Down,
    Convert(CvtKind),
    RedSingle(RedSingleOp),
    RedWidenSum,
}

impl FpOp {
    const fn uses_frm(self) -> bool {
        match self {
            Self::SingleAlu(op) => matches!(
                op,
                SingleAluOp::Vfadd
                    | SingleAluOp::Vfsub
                    | SingleAluOp::Vfrsub
                    | SingleAluOp::Vfmul
                    | SingleAluOp::Vfdiv
                    | SingleAluOp::Vfrdiv
            ),
            Self::SingleFma(_) | Self::WidenAlu(_) | Self::WidenFma(_) | Self::RedWidenSum => true,
            Self::Unary1(op) => matches!(op, Unary1Op::Vfsqrt | Unary1Op::Vfrec7),
            Self::RedSingle(op) => matches!(op, RedSingleOp::Sum),
            Self::Convert(kind) => matches!(
                kind,
                CvtKind::XuF
                    | CvtKind::XF
                    | CvtKind::FXu
                    | CvtKind::FX
                    | CvtKind::WidenXuF
                    | CvtKind::WidenXF
                    | CvtKind::NarrowXuF
                    | CvtKind::NarrowXF
                    | CvtKind::NarrowFXu
                    | CvtKind::NarrowFX
                    | CvtKind::NarrowFF
            ),
            Self::Compare(_)
            | Self::MergeOrMv
            | Self::MvFS
            | Self::MvSF
            | Self::Slide1Up
            | Self::Slide1Down => false,
        }
    }
}

#[inline]
const fn decode_op(funct6: u8, vm: bool, vs2: u8, vs1: u8, funct3: u8) -> Option<FpOp> {
    match funct3 {
        FUNCT3_OPFVV => match funct6 {
            0x00 => Some(FpOp::SingleAlu(SingleAluOp::Vfadd)),
            0x01 | 0x03 => Some(FpOp::RedSingle(RedSingleOp::Sum)),
            0x02 => Some(FpOp::SingleAlu(SingleAluOp::Vfsub)),
            0x04 => Some(FpOp::SingleAlu(SingleAluOp::Vfmin)),
            0x05 => Some(FpOp::RedSingle(RedSingleOp::Min)),
            0x06 => Some(FpOp::SingleAlu(SingleAluOp::Vfmax)),
            0x07 => Some(FpOp::RedSingle(RedSingleOp::Max)),
            0x08 => Some(FpOp::SingleAlu(SingleAluOp::Vfsgnj)),
            0x09 => Some(FpOp::SingleAlu(SingleAluOp::Vfsgnjn)),
            0x0A => Some(FpOp::SingleAlu(SingleAluOp::Vfsgnjx)),
            0x10 if vm && vs1 == 0 => Some(FpOp::MvFS),
            0x12 => match vs1 {
                0 => Some(FpOp::Convert(CvtKind::XuF)),
                1 => Some(FpOp::Convert(CvtKind::XF)),
                2 => Some(FpOp::Convert(CvtKind::FXu)),
                3 => Some(FpOp::Convert(CvtKind::FX)),
                6 => Some(FpOp::Convert(CvtKind::RtzXuF)),
                7 => Some(FpOp::Convert(CvtKind::RtzXF)),
                8 => Some(FpOp::Convert(CvtKind::WidenXuF)),
                9 => Some(FpOp::Convert(CvtKind::WidenXF)),
                10 => Some(FpOp::Convert(CvtKind::WidenFXu)),
                11 => Some(FpOp::Convert(CvtKind::WidenFX)),
                12 => Some(FpOp::Convert(CvtKind::WidenFF)),
                14 => Some(FpOp::Convert(CvtKind::WidenRtzXuF)),
                15 => Some(FpOp::Convert(CvtKind::WidenRtzXF)),
                16 => Some(FpOp::Convert(CvtKind::NarrowXuF)),
                17 => Some(FpOp::Convert(CvtKind::NarrowXF)),
                18 => Some(FpOp::Convert(CvtKind::NarrowFXu)),
                19 => Some(FpOp::Convert(CvtKind::NarrowFX)),
                20 => Some(FpOp::Convert(CvtKind::NarrowFF)),
                21 => Some(FpOp::Convert(CvtKind::NarrowRodFF)),
                22 => Some(FpOp::Convert(CvtKind::NarrowRtzXuF)),
                23 => Some(FpOp::Convert(CvtKind::NarrowRtzXF)),
                _ => None,
            },
            0x13 => match vs1 {
                0 => Some(FpOp::Unary1(Unary1Op::Vfsqrt)),
                4 => Some(FpOp::Unary1(Unary1Op::Vfrsqrt7)),
                5 => Some(FpOp::Unary1(Unary1Op::Vfrec7)),
                16 => Some(FpOp::Unary1(Unary1Op::Vfclass)),
                _ => None,
            },
            0x18 => Some(FpOp::Compare(CmpOp::Vmfeq)),
            0x19 => Some(FpOp::Compare(CmpOp::Vmfle)),
            0x1B => Some(FpOp::Compare(CmpOp::Vmflt)),
            0x1C => Some(FpOp::Compare(CmpOp::Vmfne)),
            0x20 => Some(FpOp::SingleAlu(SingleAluOp::Vfdiv)),
            0x24 => Some(FpOp::SingleAlu(SingleAluOp::Vfmul)),
            0x28 => Some(FpOp::SingleFma(FmaOp::Vfmadd)),
            0x29 => Some(FpOp::SingleFma(FmaOp::Vfnmadd)),
            0x2A => Some(FpOp::SingleFma(FmaOp::Vfmsub)),
            0x2B => Some(FpOp::SingleFma(FmaOp::Vfnmsub)),
            0x2C => Some(FpOp::SingleFma(FmaOp::Vfmacc)),
            0x2D => Some(FpOp::SingleFma(FmaOp::Vfnmacc)),
            0x2E => Some(FpOp::SingleFma(FmaOp::Vfmsac)),
            0x2F => Some(FpOp::SingleFma(FmaOp::Vfnmsac)),
            0x30 => Some(FpOp::WidenAlu(WidenAluOp::VfwaddVv)),
            0x31 | 0x33 => Some(FpOp::RedWidenSum),
            0x32 => Some(FpOp::WidenAlu(WidenAluOp::VfwsubVv)),
            0x34 => Some(FpOp::WidenAlu(WidenAluOp::VfwaddWv)),
            0x36 => Some(FpOp::WidenAlu(WidenAluOp::VfwsubWv)),
            0x38 => Some(FpOp::WidenAlu(WidenAluOp::VfwmulVv)),
            0x3C => Some(FpOp::WidenFma(WidenFmaOp::Vfwmacc)),
            0x3D => Some(FpOp::WidenFma(WidenFmaOp::Vfwnmacc)),
            0x3E => Some(FpOp::WidenFma(WidenFmaOp::Vfwmsac)),
            0x3F => Some(FpOp::WidenFma(WidenFmaOp::Vfwnmsac)),
            _ => None,
        },
        FUNCT3_OPFVF => match funct6 {
            0x00 => Some(FpOp::SingleAlu(SingleAluOp::Vfadd)),
            0x02 => Some(FpOp::SingleAlu(SingleAluOp::Vfsub)),
            0x04 => Some(FpOp::SingleAlu(SingleAluOp::Vfmin)),
            0x06 => Some(FpOp::SingleAlu(SingleAluOp::Vfmax)),
            0x08 => Some(FpOp::SingleAlu(SingleAluOp::Vfsgnj)),
            0x09 => Some(FpOp::SingleAlu(SingleAluOp::Vfsgnjn)),
            0x0A => Some(FpOp::SingleAlu(SingleAluOp::Vfsgnjx)),
            0x0E => Some(FpOp::Slide1Up),
            0x0F => Some(FpOp::Slide1Down),
            0x10 if vm && vs2 == 0 => Some(FpOp::MvSF),
            0x17 if !vm || vs2 == 0 => Some(FpOp::MergeOrMv),
            0x18 => Some(FpOp::Compare(CmpOp::Vmfeq)),
            0x19 => Some(FpOp::Compare(CmpOp::Vmfle)),
            0x1B => Some(FpOp::Compare(CmpOp::Vmflt)),
            0x1C => Some(FpOp::Compare(CmpOp::Vmfne)),
            0x1D => Some(FpOp::Compare(CmpOp::Vmfgt)),
            0x1F => Some(FpOp::Compare(CmpOp::Vmfge)),
            0x20 => Some(FpOp::SingleAlu(SingleAluOp::Vfdiv)),
            0x21 => Some(FpOp::SingleAlu(SingleAluOp::Vfrdiv)),
            0x24 => Some(FpOp::SingleAlu(SingleAluOp::Vfmul)),
            0x27 => Some(FpOp::SingleAlu(SingleAluOp::Vfrsub)),
            0x28 => Some(FpOp::SingleFma(FmaOp::Vfmadd)),
            0x29 => Some(FpOp::SingleFma(FmaOp::Vfnmadd)),
            0x2A => Some(FpOp::SingleFma(FmaOp::Vfmsub)),
            0x2B => Some(FpOp::SingleFma(FmaOp::Vfnmsub)),
            0x2C => Some(FpOp::SingleFma(FmaOp::Vfmacc)),
            0x2D => Some(FpOp::SingleFma(FmaOp::Vfnmacc)),
            0x2E => Some(FpOp::SingleFma(FmaOp::Vfmsac)),
            0x2F => Some(FpOp::SingleFma(FmaOp::Vfnmsac)),
            0x30 => Some(FpOp::WidenAlu(WidenAluOp::VfwaddVv)),
            0x32 => Some(FpOp::WidenAlu(WidenAluOp::VfwsubVv)),
            0x34 => Some(FpOp::WidenAlu(WidenAluOp::VfwaddWv)),
            0x36 => Some(FpOp::WidenAlu(WidenAluOp::VfwsubWv)),
            0x38 => Some(FpOp::WidenAlu(WidenAluOp::VfwmulVv)),
            0x3C => Some(FpOp::WidenFma(WidenFmaOp::Vfwmacc)),
            0x3D => Some(FpOp::WidenFma(WidenFmaOp::Vfwnmacc)),
            0x3E => Some(FpOp::WidenFma(WidenFmaOp::Vfwmsac)),
            0x3F => Some(FpOp::WidenFma(WidenFmaOp::Vfwnmsac)),
            _ => None,
        },
        _ => None,
    }
}

#[derive(Debug, Clone, Copy)]
struct DecodedFp {
    op: FpOp,
    is_scalar_src1: bool,
    vm: bool,
    vd: u8,
    vs1: u8,
    vs2: u8,
    sew_bits: u16,
    base_span: u8,
    wide_span: u8,
    rm: Rounding,
}

#[inline]
const fn span_from_lmul8(lmul_8: u8) -> u8 {
    let s = lmul_8 / 8;
    if s == 0 {
        1
    } else {
        s
    }
}

#[inline]
const fn ranges_overlap(a_start: u8, a_len: u8, b_start: u8, b_len: u8) -> bool {
    a_start < b_start + b_len && b_start < a_start + a_len
}

#[inline]
fn mask_bit(bytes: &[u8], idx: usize) -> bool {
    ((bytes[idx / 8] >> (idx % 8)) & 1) != 0
}

#[inline]
fn set_mask_bit(bytes: &mut [u8], idx: usize, val: bool) {
    if val {
        bytes[idx / 8] |= 1u8 << (idx % 8);
    } else {
        bytes[idx / 8] &= !(1u8 << (idx % 8));
    }
}

fn snapshot_reg_group(state: &RvvState, base_reg: u8, span: u8) -> Vec<u8> {
    let vlenb = state.vlenb() as usize;
    let mut out = Vec::with_capacity(usize::from(span) * vlenb);
    for r in 0..span {
        out.extend_from_slice(state.vreg(base_reg + r));
    }
    out
}

#[inline]
fn read_elem_from_slice(buf: &[u8], elem: usize, sew_bits: u16) -> u64 {
    let width = usize::from(sew_bits / 8);
    let off = elem * width;
    match width {
        2 => u64::from(u16::from_le_bytes(buf[off..off + 2].try_into().unwrap())),
        4 => u64::from(u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())),
        8 => u64::from_le_bytes(buf[off..off + 8].try_into().unwrap()),
        _ => unreachable!("validated FP SEW"),
    }
}

#[inline]
fn write_elem_sew(state: &mut RvvState, base_reg: u8, elem: usize, sew_bits: u16, val: u64) {
    match sew_bits {
        16 => state.write_elem_u16(base_reg, elem, val as u16),
        32 => state.write_elem_u32(base_reg, elem, val as u32),
        64 => state.write_elem_u64(base_reg, elem, val),
        _ => unreachable!("validated FP dest SEW"),
    }
}

#[inline]
fn ok_outcome(vs_status_changed: bool) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    Ok(ExtensionExecOutcome {
        side_effects: CsrSideEffects {
            vs_status_changed,
            ..Default::default()
        },
        in_progress: false,
    })
}

#[inline]
fn validate_source_eew_overlaps(sources: &[(u8, u8, u16)]) -> Result<(), ExtensionExecError> {
    for i in 0..sources.len() {
        let (reg_a, span_a, eew_a) = sources[i];
        for &(reg_b, span_b, eew_b) in &sources[i + 1..] {
            if eew_a != eew_b && ranges_overlap(reg_a, span_a, reg_b, span_b) {
                return Err(ExtensionExecError::illegal_instruction());
            }
        }
    }
    Ok(())
}

fn validate_and_decode(
    raw: u32,
    host: &dyn ExtensionHost,
    state: &RvvState,
    zvfhmin: bool,
) -> Result<DecodedFp, ExtensionExecError> {
    if (raw & 0x7F) != OPCODE_OP_V {
        return Err(ExtensionExecError::illegal_instruction());
    }
    let funct6 = ((raw >> 26) & 0x3F) as u8;
    let vm = ((raw >> 25) & 1) != 0;
    let vs2 = ((raw >> 20) & 0x1F) as u8;
    let vs1 = ((raw >> 15) & 0x1F) as u8;
    let funct3 = ((raw >> 12) & 0x7) as u8;
    let vd = ((raw >> 7) & 0x1F) as u8;

    let Some(op) = decode_op(funct6, vm, vs2, vs1, funct3) else {
        return Err(ExtensionExecError::illegal_instruction());
    };
    let is_scalar_src1 = funct3 == FUNCT3_OPFVF;

    // Dual mstatus.FS + mstatus.VS gate: VS != Off was checked by Hart, now require FS != Off.
    if !host.fp_state_enabled() {
        return Err(ExtensionExecError::illegal_instruction());
    }

    // Dynamic `frm` validation BEFORE any state mutation when the instruction uses rounding.
    let rm = if op.uses_frm() {
        let frm = ((host.read_fcsr() >> 5) & 0x7) as u8;
        Rounding::from_encoding(frm).ok_or_else(ExtensionExecError::illegal_instruction)?
    } else {
        Rounding::Rne
    };

    let (Some(sew_bits), Some(lmul_8), Some(_)) =
        (state.sew_bits(), state.lmul_eighths(), state.vlmax())
    else {
        return Err(ExtensionExecError::illegal_instruction());
    };

    let base_span = span_from_lmul8(lmul_8);
    let mut wide_span = base_span;
    let mut sources: [(u8, u8, u16); 4] = [(0, 0, 0); 4];
    let mut num_sources = 0usize;
    let mut push_src = |reg: u8, span: u8, eew: u16| {
        sources[num_sources] = (reg, span, eew);
        num_sources += 1;
    };
    if !vm {
        push_src(0, 1, 1);
    }

    match op {
        FpOp::SingleAlu(_) | FpOp::SingleFma(_) | FpOp::MergeOrMv => {
            if !matches!(sew_bits, 32 | 64) || (!vm && vd == 0) {
                return Err(ExtensionExecError::illegal_instruction());
            }
            let has_vs2 = !(matches!(op, FpOp::MergeOrMv) && vm);
            if !vd.is_multiple_of(base_span)
                || (has_vs2 && !vs2.is_multiple_of(base_span))
                || (!is_scalar_src1 && !vs1.is_multiple_of(base_span))
            {
                return Err(ExtensionExecError::illegal_instruction());
            }
            if has_vs2 {
                push_src(vs2, base_span, sew_bits);
            }
            if !is_scalar_src1 {
                push_src(vs1, base_span, sew_bits);
            }
            if matches!(op, FpOp::SingleFma(_)) {
                push_src(vd, base_span, sew_bits);
            }
        }
        FpOp::Unary1(_) => {
            if !matches!(sew_bits, 32 | 64)
                || (!vm && vd == 0)
                || !vd.is_multiple_of(base_span)
                || !vs2.is_multiple_of(base_span)
            {
                return Err(ExtensionExecError::illegal_instruction());
            }
            push_src(vs2, base_span, sew_bits);
        }
        FpOp::Slide1Up => {
            if !matches!(sew_bits, 32 | 64)
                || (!vm && vd == 0)
                || !vd.is_multiple_of(base_span)
                || !vs2.is_multiple_of(base_span)
                || vd == vs2
            {
                return Err(ExtensionExecError::illegal_instruction());
            }
            push_src(vs2, base_span, sew_bits);
        }
        FpOp::Slide1Down => {
            if !matches!(sew_bits, 32 | 64)
                || (!vm && vd == 0)
                || !vd.is_multiple_of(base_span)
                || !vs2.is_multiple_of(base_span)
            {
                return Err(ExtensionExecError::illegal_instruction());
            }
            push_src(vs2, base_span, sew_bits);
        }
        FpOp::MvFS | FpOp::MvSF => {
            if !matches!(sew_bits, 32 | 64) {
                return Err(ExtensionExecError::illegal_instruction());
            }
            if matches!(op, FpOp::MvFS) {
                push_src(vs2, 1, sew_bits);
            }
        }
        FpOp::Compare(_) => {
            if !matches!(sew_bits, 32 | 64)
                || !vs2.is_multiple_of(base_span)
                || (!is_scalar_src1 && !vs1.is_multiple_of(base_span))
            {
                return Err(ExtensionExecError::illegal_instruction());
            }
            // RVV 1.0 §5.2: mask destination `vd` (EEW=1) may overlap source only at its lowest register.
            if (ranges_overlap(vd, 1, vs2, base_span) && vd != vs2)
                || (!is_scalar_src1 && ranges_overlap(vd, 1, vs1, base_span) && vd != vs1)
            {
                return Err(ExtensionExecError::illegal_instruction());
            }
            push_src(vs2, base_span, sew_bits);
            if !is_scalar_src1 {
                push_src(vs1, base_span, sew_bits);
            }
        }
        FpOp::WidenAlu(wop) => {
            if sew_bits != 32 || lmul_8 > 32 || (!vm && vd == 0) {
                return Err(ExtensionExecError::illegal_instruction());
            }
            wide_span = span_from_lmul8(lmul_8 * 2);
            let is_wv = matches!(wop, WidenAluOp::VfwaddWv | WidenAluOp::VfwsubWv);
            let vs2_span = if is_wv { wide_span } else { base_span };
            if !vd.is_multiple_of(wide_span)
                || !vs2.is_multiple_of(vs2_span)
                || (!is_scalar_src1 && !vs1.is_multiple_of(base_span))
            {
                return Err(ExtensionExecError::illegal_instruction());
            }
            if !is_wv
                && ranges_overlap(vd, wide_span, vs2, base_span)
                && !(lmul_8 >= 8 && (vd + wide_span) == (vs2 + base_span))
            {
                return Err(ExtensionExecError::illegal_instruction());
            }
            if !is_scalar_src1
                && ranges_overlap(vd, wide_span, vs1, base_span)
                && !(lmul_8 >= 8 && (vd + wide_span) == (vs1 + base_span))
            {
                return Err(ExtensionExecError::illegal_instruction());
            }
            push_src(vs2, vs2_span, if is_wv { 64 } else { 32 });
            if !is_scalar_src1 {
                push_src(vs1, base_span, 32);
            }
        }
        FpOp::WidenFma(_) => {
            if sew_bits != 32 || lmul_8 > 32 || (!vm && vd == 0) {
                return Err(ExtensionExecError::illegal_instruction());
            }
            wide_span = span_from_lmul8(lmul_8 * 2);
            if !vd.is_multiple_of(wide_span)
                || !vs2.is_multiple_of(base_span)
                || (!is_scalar_src1 && !vs1.is_multiple_of(base_span))
            {
                return Err(ExtensionExecError::illegal_instruction());
            }
            // In widening FMA, `vd` is also a source operand with EEW=2*SEW (64),
            // while `vs2`/`vs1` have EEW=SEW (32), so `vd` cannot overlap `vs2`/`vs1`.
            push_src(vd, wide_span, 64);
            push_src(vs2, base_span, 32);
            if !is_scalar_src1 {
                push_src(vs1, base_span, 32);
            }
        }
        FpOp::Convert(kind) => {
            if !vm && vd == 0 {
                return Err(ExtensionExecError::illegal_instruction());
            }
            match kind {
                CvtKind::XuF
                | CvtKind::XF
                | CvtKind::FXu
                | CvtKind::FX
                | CvtKind::RtzXuF
                | CvtKind::RtzXF => {
                    if !matches!(sew_bits, 32 | 64)
                        || !vd.is_multiple_of(base_span)
                        || !vs2.is_multiple_of(base_span)
                    {
                        return Err(ExtensionExecError::illegal_instruction());
                    }
                    push_src(vs2, base_span, sew_bits);
                }
                CvtKind::WidenXuF
                | CvtKind::WidenXF
                | CvtKind::WidenFXu
                | CvtKind::WidenFX
                | CvtKind::WidenFF
                | CvtKind::WidenRtzXuF
                | CvtKind::WidenRtzXF => {
                    let sew_ok = match kind {
                        CvtKind::WidenFXu | CvtKind::WidenFX => matches!(sew_bits, 16 | 32),
                        CvtKind::WidenFF if zvfhmin => matches!(sew_bits, 16 | 32),
                        _ => sew_bits == 32,
                    };
                    if !sew_ok || lmul_8 > 32 {
                        return Err(ExtensionExecError::illegal_instruction());
                    }
                    wide_span = span_from_lmul8(lmul_8 * 2);
                    if !vd.is_multiple_of(wide_span) || !vs2.is_multiple_of(base_span) {
                        return Err(ExtensionExecError::illegal_instruction());
                    }
                    if ranges_overlap(vd, wide_span, vs2, base_span)
                        && !(lmul_8 >= 8 && (vd + wide_span) == (vs2 + base_span))
                    {
                        return Err(ExtensionExecError::illegal_instruction());
                    }
                    push_src(vs2, base_span, sew_bits);
                }
                CvtKind::NarrowXuF
                | CvtKind::NarrowXF
                | CvtKind::NarrowFXu
                | CvtKind::NarrowFX
                | CvtKind::NarrowFF
                | CvtKind::NarrowRodFF
                | CvtKind::NarrowRtzXuF
                | CvtKind::NarrowRtzXF => {
                    let sew_ok = match kind {
                        CvtKind::NarrowXuF
                        | CvtKind::NarrowXF
                        | CvtKind::NarrowRtzXuF
                        | CvtKind::NarrowRtzXF => {
                            matches!(sew_bits, 16 | 32)
                        }
                        CvtKind::NarrowFF if zvfhmin => matches!(sew_bits, 16 | 32),
                        _ => sew_bits == 32,
                    };
                    if !sew_ok || lmul_8 > 32 {
                        return Err(ExtensionExecError::illegal_instruction());
                    }
                    wide_span = span_from_lmul8(lmul_8 * 2);
                    if !vd.is_multiple_of(base_span) || !vs2.is_multiple_of(wide_span) {
                        return Err(ExtensionExecError::illegal_instruction());
                    }
                    if ranges_overlap(vd, base_span, vs2, wide_span) && vd != vs2 {
                        return Err(ExtensionExecError::illegal_instruction());
                    }
                    push_src(vs2, wide_span, sew_bits * 2);
                }
            }
        }
        FpOp::RedSingle(_) => {
            if !matches!(sew_bits, 32 | 64) || state.vstart() != 0 || !vs2.is_multiple_of(base_span)
            {
                return Err(ExtensionExecError::illegal_instruction());
            }
            push_src(vs2, base_span, sew_bits);
            push_src(vs1, 1, sew_bits);
        }
        FpOp::RedWidenSum => {
            if sew_bits != 32 || state.vstart() != 0 || !vs2.is_multiple_of(base_span) {
                return Err(ExtensionExecError::illegal_instruction());
            }
            push_src(vs2, base_span, 32);
            push_src(vs1, 1, 64);
        }
    }

    // RVV 1.0 §5.2: no vector register may be read as source operands at two distinct EEWs
    // (including the implicit EEW=1 mask source `v0` when `vm == 0`).
    validate_source_eew_overlaps(&sources[..num_sources])?;

    Ok(DecodedFp {
        op,
        is_scalar_src1,
        vm,
        vd,
        vs1,
        vs2,
        sew_bits,
        base_span,
        wide_span,
        rm,
    })
}

/// Executes one RVV 1.0 vector floating-point instruction (`OPFVV` or `OPFVF`).
pub(super) fn execute_fp(
    raw: u32,
    host: &mut dyn ExtensionHost,
    zvfhmin: bool,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let dec = {
        let state = host
            .state()
            .as_any()
            .downcast_ref::<RvvState>()
            .ok_or_else(|| {
                ExtensionExecError::SimulatorFailure("missing RvvState for RVV".into())
            })?;
        validate_and_decode(raw, host, state, zvfhmin)?
    };

    let scalar_raw = if dec.is_scalar_src1 {
        let raw_fpr = host.read_fpr(dec.vs1);
        if dec.sew_bits == 32 {
            u64::from(unbox_single_bits(raw_fpr))
        } else {
            raw_fpr
        }
    } else {
        0
    };

    // `vfmv.f.s` writes scalar FPR and reads vs2[0] regardless of vl/vstart.
    if matches!(dec.op, FpOp::MvFS) {
        let (val64, vstart_nonzero) = {
            let state = host
                .state_mut()
                .as_any_mut()
                .downcast_mut::<RvvState>()
                .ok_or_else(|| {
                    ExtensionExecError::SimulatorFailure("missing RvvState for RVV".into())
                })?;
            let val64 = if dec.sew_bits == 32 {
                NAN_BOX_MASK | u64::from(state.read_elem_u32(dec.vs2, 0))
            } else {
                state.read_elem_u64(dec.vs2, 0)
            };
            let vstart_nonzero = state.vstart() != 0;
            state.set_vstart(0);
            (val64, vstart_nonzero)
        };
        host.write_fpr(dec.vd, val64);
        return ok_outcome(vstart_nonzero);
    }

    let mut accrued = FpFlags::empty();
    let outcome = {
        let state = host
            .state_mut()
            .as_any_mut()
            .downcast_mut::<RvvState>()
            .ok_or_else(|| {
                ExtensionExecError::SimulatorFailure("missing RvvState for RVV".into())
            })?;

        if matches!(dec.op, FpOp::MvSF) {
            let vstart_in = state.vstart();
            let wrote_elem = vstart_in == 0 && state.vl() > 0;
            if wrote_elem {
                write_elem_sew(state, dec.vd, 0, dec.sew_bits, scalar_raw);
            }
            state.set_vstart(0);
            return ok_outcome(wrote_elem || vstart_in != 0);
        }

        let vl = state.vl() as usize;
        let vstart = state.vstart() as usize;

        match dec.op {
            FpOp::RedSingle(rop) => {
                if vl == 0 {
                    return ok_outcome(false);
                }
                let mut acc = read_elem_sew(state, dec.vs1, 0, dec.sew_bits);
                let vs2_snap = snapshot_reg_group(state, dec.vs2, dec.base_span);
                let v0_snap = (!dec.vm).then(|| state.vreg(0).to_vec());
                for i in 0..vl {
                    if v0_snap.as_ref().is_some_and(|m| !mask_bit(m, i)) {
                        continue;
                    }
                    let elem = read_elem_from_slice(&vs2_snap, i, dec.sew_bits);
                    let (next, f) = eval_red_single(rop, acc, elem, dec.sew_bits, dec.rm);
                    acc = next;
                    accrued |= f;
                }
                write_elem_sew(state, dec.vd, 0, dec.sew_bits, acc);
            }
            FpOp::RedWidenSum => {
                if vl == 0 {
                    return ok_outcome(false);
                }
                let mut acc = state.read_elem_u64(dec.vs1, 0);
                let vs2_snap = snapshot_reg_group(state, dec.vs2, dec.base_span);
                let v0_snap = (!dec.vm).then(|| state.vreg(0).to_vec());
                for i in 0..vl {
                    if v0_snap.as_ref().is_some_and(|m| !mask_bit(m, i)) {
                        continue;
                    }
                    let elem32 = read_elem_from_slice(&vs2_snap, i, 32) as u32;
                    let (elem64, f1) = double::from_single(elem32);
                    let (next, f2) = double::add(acc, elem64, dec.rm);
                    acc = next;
                    accrued |= f1 | f2;
                }
                state.write_elem_u64(dec.vd, 0, acc);
            }
            _ => {
                if vstart < vl {
                    accrued = execute_vector_loop(state, dec, scalar_raw, vstart, vl);
                }
                state.set_vstart(0);
            }
        }
        ok_outcome(true)
    };

    if !accrued.is_empty() {
        host.accrue_fflags(accrued.bits());
    }
    outcome
}

#[inline]
fn read_elem_sew(state: &RvvState, base_reg: u8, elem: usize, sew_bits: u16) -> u64 {
    match sew_bits {
        32 => u64::from(state.read_elem_u32(base_reg, elem)),
        64 => state.read_elem_u64(base_reg, elem),
        _ => unreachable!("validated FP SEW"),
    }
}

fn execute_vector_loop(
    state: &mut RvvState,
    dec: DecodedFp,
    scalar_raw: u64,
    vstart: usize,
    vl: usize,
) -> FpFlags {
    let mut accrued = FpFlags::empty();
    let v0_snap = (!dec.vm).then(|| state.vreg(0).to_vec());

    // Snapshot sources before writing `vd` so every legal overlap (widening highest-part,
    // narrowing lowest-part, mask-dest lowest-part, `vfslide1down` `vd == vs2`, etc.) is exact.
    let vs2_span = match dec.op {
        FpOp::WidenAlu(WidenAluOp::VfwaddWv | WidenAluOp::VfwsubWv) => dec.wide_span,
        FpOp::Convert(
            CvtKind::NarrowXuF
            | CvtKind::NarrowXF
            | CvtKind::NarrowFXu
            | CvtKind::NarrowFX
            | CvtKind::NarrowFF
            | CvtKind::NarrowRodFF
            | CvtKind::NarrowRtzXuF
            | CvtKind::NarrowRtzXF,
        ) => dec.wide_span,
        _ => dec.base_span,
    };
    let need_vs2 = !(matches!(dec.op, FpOp::MergeOrMv) && dec.vm);
    let vs2_snap = need_vs2.then(|| snapshot_reg_group(state, dec.vs2, vs2_span));
    let vs1_snap = (!dec.is_scalar_src1
        && matches!(
            dec.op,
            FpOp::SingleAlu(_)
                | FpOp::SingleFma(_)
                | FpOp::WidenAlu(_)
                | FpOp::WidenFma(_)
                | FpOp::Compare(_)
        ))
    .then(|| snapshot_reg_group(state, dec.vs1, dec.base_span));

    for i in vstart..vl {
        let mask_val = v0_snap.as_ref().is_none_or(|m| mask_bit(m, i));
        let is_merge = matches!(dec.op, FpOp::MergeOrMv);
        if !is_merge && !mask_val {
            continue;
        }

        let src1 = if dec.is_scalar_src1 {
            scalar_raw
        } else if let Some(s1) = &vs1_snap {
            read_elem_from_slice(s1, i, dec.sew_bits)
        } else {
            0
        };

        match dec.op {
            FpOp::SingleAlu(aop) => {
                let a = read_elem_from_slice(vs2_snap.as_ref().unwrap(), i, dec.sew_bits);
                let (res, f) = eval_single_alu(aop, a, src1, dec.sew_bits, dec.rm);
                accrued |= f;
                write_elem_sew(state, dec.vd, i, dec.sew_bits, res);
            }
            FpOp::SingleFma(fop) => {
                let a = read_elem_from_slice(vs2_snap.as_ref().unwrap(), i, dec.sew_bits);
                let vd_cur = read_elem_sew(state, dec.vd, i, dec.sew_bits);
                let (res, f) = eval_single_fma(fop, src1, a, vd_cur, dec.sew_bits, dec.rm);
                accrued |= f;
                write_elem_sew(state, dec.vd, i, dec.sew_bits, res);
            }
            FpOp::WidenAlu(wop) => {
                let is_wv = matches!(wop, WidenAluOp::VfwaddWv | WidenAluOp::VfwsubWv);
                let (a64, f_a) = if is_wv {
                    (
                        read_elem_from_slice(vs2_snap.as_ref().unwrap(), i, 64),
                        FpFlags::empty(),
                    )
                } else {
                    double::from_single(
                        read_elem_from_slice(vs2_snap.as_ref().unwrap(), i, 32) as u32
                    )
                };
                let (b64, f_b) = double::from_single(src1 as u32);
                let (res, f_op) = match wop {
                    WidenAluOp::VfwaddVv | WidenAluOp::VfwaddWv => double::add(a64, b64, dec.rm),
                    WidenAluOp::VfwsubVv | WidenAluOp::VfwsubWv => double::sub(a64, b64, dec.rm),
                    WidenAluOp::VfwmulVv => double::mul(a64, b64, dec.rm),
                };
                accrued |= f_a | f_b | f_op;
                state.write_elem_u64(dec.vd, i, res);
            }
            FpOp::WidenFma(wfop) => {
                let (a64, f_a) =
                    double::from_single(
                        read_elem_from_slice(vs2_snap.as_ref().unwrap(), i, 32) as u32
                    );
                let (b64, f_b) = double::from_single(src1 as u32);
                let vd64 = state.read_elem_u64(dec.vd, i);
                let (res, f_op) = match wfop {
                    WidenFmaOp::Vfwmacc => double::fmadd(b64, a64, vd64, dec.rm),
                    WidenFmaOp::Vfwnmacc => double::fnmadd(b64, a64, vd64, dec.rm),
                    WidenFmaOp::Vfwmsac => double::fmsub(b64, a64, vd64, dec.rm),
                    WidenFmaOp::Vfwnmsac => double::fnmsub(b64, a64, vd64, dec.rm),
                };
                accrued |= f_a | f_b | f_op;
                state.write_elem_u64(dec.vd, i, res);
            }
            FpOp::Unary1(uop) => {
                let a = read_elem_from_slice(vs2_snap.as_ref().unwrap(), i, dec.sew_bits);
                let (res, f) = eval_unary1(uop, a, dec.sew_bits, dec.rm);
                accrued |= f;
                write_elem_sew(state, dec.vd, i, dec.sew_bits, res);
            }
            FpOp::Compare(cop) => {
                let a = read_elem_from_slice(vs2_snap.as_ref().unwrap(), i, dec.sew_bits);
                let (bit, f) = eval_cmp(cop, a, src1, dec.sew_bits);
                accrued |= f;
                set_mask_bit(state.vreg_mut(dec.vd), i, bit);
            }
            FpOp::MergeOrMv => {
                let val = if dec.vm || mask_val {
                    scalar_raw
                } else {
                    read_elem_from_slice(vs2_snap.as_ref().unwrap(), i, dec.sew_bits)
                };
                write_elem_sew(state, dec.vd, i, dec.sew_bits, val);
            }
            FpOp::Slide1Up => {
                let val = if i == 0 {
                    scalar_raw
                } else {
                    read_elem_from_slice(vs2_snap.as_ref().unwrap(), i - 1, dec.sew_bits)
                };
                write_elem_sew(state, dec.vd, i, dec.sew_bits, val);
            }
            FpOp::Slide1Down => {
                let val = if i + 1 == vl {
                    scalar_raw
                } else {
                    read_elem_from_slice(vs2_snap.as_ref().unwrap(), i + 1, dec.sew_bits)
                };
                write_elem_sew(state, dec.vd, i, dec.sew_bits, val);
            }
            FpOp::Convert(kind) => {
                let src_sew = match kind {
                    CvtKind::NarrowXuF
                    | CvtKind::NarrowXF
                    | CvtKind::NarrowFXu
                    | CvtKind::NarrowFX
                    | CvtKind::NarrowFF
                    | CvtKind::NarrowRodFF
                    | CvtKind::NarrowRtzXuF
                    | CvtKind::NarrowRtzXF => dec.sew_bits * 2,
                    _ => dec.sew_bits,
                };
                let dst_sew = match kind {
                    CvtKind::WidenXuF
                    | CvtKind::WidenXF
                    | CvtKind::WidenFXu
                    | CvtKind::WidenFX
                    | CvtKind::WidenFF
                    | CvtKind::WidenRtzXuF
                    | CvtKind::WidenRtzXF => dec.sew_bits * 2,
                    _ => dec.sew_bits,
                };
                let a = read_elem_from_slice(vs2_snap.as_ref().unwrap(), i, src_sew);
                let (res, f) = eval_cvt(kind, a, dec.sew_bits, dec.rm);
                accrued |= f;
                write_elem_sew(state, dec.vd, i, dst_sew, res);
            }
            FpOp::MvFS | FpOp::MvSF | FpOp::RedSingle(_) | FpOp::RedWidenSum => {
                unreachable!("handled outside vector loop");
            }
        }
    }

    accrued
}

fn eval_single_alu(op: SingleAluOp, a: u64, b: u64, sew: u16, rm: Rounding) -> (u64, FpFlags) {
    if sew == 32 {
        let (a, b) = (a as u32, b as u32);
        let (res, flags) = match op {
            SingleAluOp::Vfadd => single::add(a, b, rm),
            SingleAluOp::Vfsub => single::sub(a, b, rm),
            SingleAluOp::Vfrsub => single::sub(b, a, rm),
            SingleAluOp::Vfmul => single::mul(a, b, rm),
            SingleAluOp::Vfdiv => single::div(a, b, rm),
            SingleAluOp::Vfrdiv => single::div(b, a, rm),
            SingleAluOp::Vfmin => single::min(a, b),
            SingleAluOp::Vfmax => single::max(a, b),
            SingleAluOp::Vfsgnj => (single::fsgnj(a, b), FpFlags::empty()),
            SingleAluOp::Vfsgnjn => (single::fsgnjn(a, b), FpFlags::empty()),
            SingleAluOp::Vfsgnjx => (single::fsgnjx(a, b), FpFlags::empty()),
        };
        (u64::from(res), flags)
    } else {
        match op {
            SingleAluOp::Vfadd => double::add(a, b, rm),
            SingleAluOp::Vfsub => double::sub(a, b, rm),
            SingleAluOp::Vfrsub => double::sub(b, a, rm),
            SingleAluOp::Vfmul => double::mul(a, b, rm),
            SingleAluOp::Vfdiv => double::div(a, b, rm),
            SingleAluOp::Vfrdiv => double::div(b, a, rm),
            SingleAluOp::Vfmin => double::min(a, b),
            SingleAluOp::Vfmax => double::max(a, b),
            SingleAluOp::Vfsgnj => (double::fsgnj(a, b), FpFlags::empty()),
            SingleAluOp::Vfsgnjn => (double::fsgnjn(a, b), FpFlags::empty()),
            SingleAluOp::Vfsgnjx => (double::fsgnjx(a, b), FpFlags::empty()),
        }
    }
}

fn eval_single_fma(
    op: FmaOp,
    src1: u64,
    vs2: u64,
    vd: u64,
    sew: u16,
    rm: Rounding,
) -> (u64, FpFlags) {
    if sew == 32 {
        let (s1, s2, d) = (src1 as u32, vs2 as u32, vd as u32);
        let (res, flags) = match op {
            FmaOp::Vfmadd => single::fmadd(s1, d, s2, rm),
            FmaOp::Vfnmadd => single::fnmadd(s1, d, s2, rm),
            FmaOp::Vfmsub => single::fmsub(s1, d, s2, rm),
            FmaOp::Vfnmsub => single::fnmsub(s1, d, s2, rm),
            FmaOp::Vfmacc => single::fmadd(s1, s2, d, rm),
            FmaOp::Vfnmacc => single::fnmadd(s1, s2, d, rm),
            FmaOp::Vfmsac => single::fmsub(s1, s2, d, rm),
            FmaOp::Vfnmsac => single::fnmsub(s1, s2, d, rm),
        };
        (u64::from(res), flags)
    } else {
        match op {
            FmaOp::Vfmadd => double::fmadd(src1, vd, vs2, rm),
            FmaOp::Vfnmadd => double::fnmadd(src1, vd, vs2, rm),
            FmaOp::Vfmsub => double::fmsub(src1, vd, vs2, rm),
            FmaOp::Vfnmsub => double::fnmsub(src1, vd, vs2, rm),
            FmaOp::Vfmacc => double::fmadd(src1, vs2, vd, rm),
            FmaOp::Vfnmacc => double::fnmadd(src1, vs2, vd, rm),
            FmaOp::Vfmsac => double::fmsub(src1, vs2, vd, rm),
            FmaOp::Vfnmsac => double::fnmsub(src1, vs2, vd, rm),
        }
    }
}

fn eval_unary1(op: Unary1Op, a: u64, sew: u16, rm: Rounding) -> (u64, FpFlags) {
    if sew == 32 {
        let a32 = a as u32;
        let (res, flags) = match op {
            Unary1Op::Vfsqrt => {
                let (r, f) = single::sqrt(a32, rm);
                (u64::from(r), f)
            }
            Unary1Op::Vfrsqrt7 => eval_rsqrt7(a, 8, 23, u64::from(CANONICAL_NAN_F32)),
            Unary1Op::Vfrec7 => eval_rec7(a, 8, 23, u64::from(CANONICAL_NAN_F32), rm),
            Unary1Op::Vfclass => (u64::from(single::classify(a32)), FpFlags::empty()),
        };
        (res, flags)
    } else {
        match op {
            Unary1Op::Vfsqrt => double::sqrt(a, rm),
            Unary1Op::Vfrsqrt7 => eval_rsqrt7(a, 11, 52, CANONICAL_NAN_F64),
            Unary1Op::Vfrec7 => eval_rec7(a, 11, 52, CANONICAL_NAN_F64, rm),
            Unary1Op::Vfclass => (double::classify(a), FpFlags::empty()),
        }
    }
}

fn eval_cmp(op: CmpOp, a: u64, b: u64, sew: u16) -> (bool, FpFlags) {
    if sew == 32 {
        let (a, b) = (a as u32, b as u32);
        match op {
            CmpOp::Vmfeq => single::eq(a, b),
            CmpOp::Vmfle => single::le(a, b),
            CmpOp::Vmflt => single::lt(a, b),
            CmpOp::Vmfne => {
                let (eq, f) = single::eq(a, b);
                (!eq, f)
            }
            CmpOp::Vmfgt => single::lt(b, a),
            CmpOp::Vmfge => single::le(b, a),
        }
    } else {
        match op {
            CmpOp::Vmfeq => double::eq(a, b),
            CmpOp::Vmfle => double::le(a, b),
            CmpOp::Vmflt => double::lt(a, b),
            CmpOp::Vmfne => {
                let (eq, f) = double::eq(a, b);
                (!eq, f)
            }
            CmpOp::Vmfgt => double::lt(b, a),
            CmpOp::Vmfge => double::le(b, a),
        }
    }
}

fn eval_red_single(op: RedSingleOp, acc: u64, elem: u64, sew: u16, rm: Rounding) -> (u64, FpFlags) {
    if sew == 32 {
        let (a, b) = (acc as u32, elem as u32);
        let (res, f) = match op {
            RedSingleOp::Sum => single::add(a, b, rm),
            RedSingleOp::Min => single::min(a, b),
            RedSingleOp::Max => single::max(a, b),
        };
        (u64::from(res), f)
    } else {
        match op {
            RedSingleOp::Sum => double::add(acc, elem, rm),
            RedSingleOp::Min => double::min(acc, elem),
            RedSingleOp::Max => double::max(acc, elem),
        }
    }
}

fn eval_cvt(kind: CvtKind, a: u64, sew: u16, rm: Rounding) -> (u64, FpFlags) {
    match kind {
        CvtKind::XuF => {
            if sew == 32 {
                let (r, f) = single::to_ui32(a as u32, rm);
                (u64::from(r as u32), f)
            } else {
                double::to_ui64(a, rm)
            }
        }
        CvtKind::XF => {
            if sew == 32 {
                let (r, f) = single::to_i32(a as u32, rm);
                (u64::from(r as u32), f)
            } else {
                double::to_i64(a, rm)
            }
        }
        CvtKind::FXu => {
            if sew == 32 {
                let (r, f) = single::from_ui32(a as u32, rm);
                (u64::from(r), f)
            } else {
                double::from_ui64(a, rm)
            }
        }
        CvtKind::FX => {
            if sew == 32 {
                let (r, f) = single::from_i32(a as i32, rm);
                (u64::from(r), f)
            } else {
                double::from_i64(a as i64, rm)
            }
        }
        CvtKind::RtzXuF => {
            if sew == 32 {
                let (r, f) = single::to_ui32(a as u32, Rounding::Rtz);
                (u64::from(r as u32), f)
            } else {
                double::to_ui64(a, Rounding::Rtz)
            }
        }
        CvtKind::RtzXF => {
            if sew == 32 {
                let (r, f) = single::to_i32(a as u32, Rounding::Rtz);
                (u64::from(r as u32), f)
            } else {
                double::to_i64(a, Rounding::Rtz)
            }
        }
        CvtKind::WidenXuF => single::to_ui64(a as u32, rm),
        CvtKind::WidenXF => single::to_i64(a as u32, rm),
        CvtKind::WidenFXu => {
            if sew == 16 {
                let (r, f) = single::from_ui32(u32::from(a as u16), Rounding::Rne);
                (u64::from(r), f)
            } else {
                double::from_ui32(a as u32, Rounding::Rne)
            }
        }
        CvtKind::WidenFX => {
            if sew == 16 {
                let (r, f) = single::from_i32(i32::from(a as i16), Rounding::Rne);
                (u64::from(r), f)
            } else {
                double::from_i32(a as i32, Rounding::Rne)
            }
        }
        CvtKind::WidenFF => {
            if sew == 16 {
                let (r, f) = crate::fpu::arith::rva23_fp::f16_to_f32(a as u16);
                (u64::from(r), f)
            } else {
                double::from_single(a as u32)
            }
        }
        CvtKind::WidenRtzXuF => single::to_ui64(a as u32, Rounding::Rtz),
        CvtKind::WidenRtzXF => single::to_i64(a as u32, Rounding::Rtz),
        CvtKind::NarrowXuF => {
            if sew == 16 {
                let (r, f) = f32_to_u16(a as u32, rm);
                (u64::from(r), f)
            } else {
                let (r, f) = double::to_ui32(a, rm);
                (u64::from(r as u32), f)
            }
        }
        CvtKind::NarrowXF => {
            if sew == 16 {
                let (r, f) = f32_to_i16(a as u32, rm);
                (u64::from(r), f)
            } else {
                let (r, f) = double::to_i32(a, rm);
                (u64::from(r as u32), f)
            }
        }
        CvtKind::NarrowFXu => {
            let (r, f) = single::from_ui64(a, rm);
            (u64::from(r), f)
        }
        CvtKind::NarrowFX => {
            let (r, f) = single::from_i64(a as i64, rm);
            (u64::from(r), f)
        }
        CvtKind::NarrowFF => {
            if sew == 16 {
                let (r, f) = crate::fpu::arith::rva23_fp::f32_to_f16(a as u32, rm);
                (u64::from(r), f)
            } else {
                let (r, f) = single::from_double(a, rm);
                (u64::from(r), f)
            }
        }
        CvtKind::NarrowRodFF => {
            let (r, f) = f64_to_f32_rod(a);
            (u64::from(r), f)
        }
        CvtKind::NarrowRtzXuF => {
            if sew == 16 {
                let (r, f) = f32_to_u16(a as u32, Rounding::Rtz);
                (u64::from(r), f)
            } else {
                let (r, f) = double::to_ui32(a, Rounding::Rtz);
                (u64::from(r as u32), f)
            }
        }
        CvtKind::NarrowRtzXF => {
            if sew == 16 {
                let (r, f) = f32_to_i16(a as u32, Rounding::Rtz);
                (u64::from(r), f)
            } else {
                let (r, f) = double::to_i32(a, Rounding::Rtz);
                (u64::from(r as u32), f)
            }
        }
    }
}

#[inline]
fn normalize_subnormal(frac: u64, frac_bits: u32, frac_mask: u64) -> (i32, u64) {
    let shift_dist = frac.leading_zeros() - (64 - frac_bits) + 1;
    let norm_frac = (frac << shift_dist) & frac_mask;
    (1 - (shift_dist as i32), norm_frac)
}

fn eval_rsqrt7(bits: u64, exp_bits: u32, frac_bits: u32, canonical_nan: u64) -> (u64, FpFlags) {
    let sign = (bits >> (exp_bits + frac_bits)) != 0;
    let all_ones_exp = (1i32 << exp_bits) - 1;
    let bias = all_ones_exp >> 1;
    let frac_mask = (1u64 << frac_bits) - 1;
    let exp_field = ((bits >> frac_bits) as i32) & all_ones_exp;
    let frac = bits & frac_mask;
    let qnan_bit = 1u64 << (frac_bits - 1);
    let sign_bit = (sign as u64) << (exp_bits + frac_bits);

    if exp_field == all_ones_exp {
        if frac != 0 {
            let flags = if (frac & qnan_bit) == 0 {
                FpFlags::NV
            } else {
                FpFlags::empty()
            };
            return (canonical_nan, flags);
        }
        return if sign {
            (canonical_nan, FpFlags::NV)
        } else {
            (0, FpFlags::empty())
        };
    }

    if exp_field == 0 && frac == 0 {
        return (sign_bit | ((all_ones_exp as u64) << frac_bits), FpFlags::DZ);
    }

    if sign {
        return (canonical_nan, FpFlags::NV);
    }

    let (in_exp, norm_frac) = if exp_field == 0 {
        normalize_subnormal(frac, frac_bits, frac_mask)
    } else {
        (exp_field, frac)
    };
    let idx = (((in_exp & 1) as usize) << 6) | ((norm_frac >> (frac_bits - 6)) as usize);
    let out_exp = ((3 * bias - 1 - in_exp) >> 1) as u64;
    let out_frac = u64::from(RSQRT7_TABLE[idx]) << (frac_bits - 7);
    ((out_exp << frac_bits) | out_frac, FpFlags::empty())
}

fn eval_rec7(
    bits: u64,
    exp_bits: u32,
    frac_bits: u32,
    canonical_nan: u64,
    rm: Rounding,
) -> (u64, FpFlags) {
    let sign = (bits >> (exp_bits + frac_bits)) != 0;
    let all_ones_exp = (1i32 << exp_bits) - 1;
    let bias = all_ones_exp >> 1;
    let frac_mask = (1u64 << frac_bits) - 1;
    let exp_field = ((bits >> frac_bits) as i32) & all_ones_exp;
    let frac = bits & frac_mask;
    let qnan_bit = 1u64 << (frac_bits - 1);
    let sign_bit = (sign as u64) << (exp_bits + frac_bits);

    if exp_field == all_ones_exp {
        if frac != 0 {
            let flags = if (frac & qnan_bit) == 0 {
                FpFlags::NV
            } else {
                FpFlags::empty()
            };
            return (canonical_nan, flags);
        }
        return (sign_bit, FpFlags::empty());
    }

    if exp_field == 0 && frac == 0 {
        return (sign_bit | ((all_ones_exp as u64) << frac_bits), FpFlags::DZ);
    }

    let (in_exp, norm_frac) = if exp_field == 0 {
        normalize_subnormal(frac, frac_bits, frac_mask)
    } else {
        (exp_field, frac)
    };
    let idx = (norm_frac >> (frac_bits - 7)) as usize;
    let out_sig7 = u64::from(REC7_TABLE[idx]);
    let out_exp = 2 * bias - 1 - in_exp;

    if out_exp >= all_ones_exp {
        let overflow_inf = match rm {
            Rounding::Rne | Rounding::Rmm => true,
            Rounding::Rtz => false,
            Rounding::Rdn => sign,
            Rounding::Rup => !sign,
        };
        let mag = if overflow_inf {
            (all_ones_exp as u64) << frac_bits
        } else {
            (((all_ones_exp - 1) as u64) << frac_bits) | frac_mask
        };
        return (sign_bit | mag, FpFlags::OF | FpFlags::NX);
    }

    if out_exp <= 0 {
        let shift = (1 - out_exp) as u32;
        let out_frac = ((0x80 | out_sig7) << (frac_bits - 7)) >> shift;
        return (sign_bit | out_frac, FpFlags::empty());
    }

    let out_frac = out_sig7 << (frac_bits - 7);
    (
        sign_bit | ((out_exp as u64) << frac_bits) | out_frac,
        FpFlags::empty(),
    )
}

fn f32_to_i16(a: u32, rm: Rounding) -> (u16, FpFlags) {
    let (val64, flags) = single::to_i32(a, rm);
    let val = val64 as i32;
    if val > i32::from(i16::MAX) {
        (i16::MAX as u16, FpFlags::NV)
    } else if val < i32::from(i16::MIN) {
        (i16::MIN as u16, FpFlags::NV)
    } else {
        (val as i16 as u16, flags)
    }
}

fn f32_to_u16(a: u32, rm: Rounding) -> (u16, FpFlags) {
    let (val64, flags) = single::to_i32(a, rm);
    let val = val64 as i32;
    if val > i32::from(u16::MAX) {
        (u16::MAX, FpFlags::NV)
    } else if val < 0 {
        (0, FpFlags::NV)
    } else {
        (val as u16, flags)
    }
}

fn f64_to_f32_rod(a: u64) -> (u32, FpFlags) {
    let sign = (a >> 63) != 0;
    let sign_bit = (sign as u32) << 31;
    let exp_a = ((a >> 52) & 0x7FF) as i32;
    let frac_a = a & 0x000F_FFFF_FFFF_FFFF;

    if exp_a == 0x7FF {
        if frac_a != 0 {
            let flags = if double::is_signaling_nan(a) {
                FpFlags::NV
            } else {
                FpFlags::empty()
            };
            return (CANONICAL_NAN_F32, flags);
        }
        return (sign_bit | 0x7F80_0000, FpFlags::empty());
    }
    if exp_a == 0 && frac_a == 0 {
        return (sign_bit, FpFlags::empty());
    }

    let frac32 = ((frac_a >> 22) as u32) | u32::from((frac_a & ((1u64 << 22) - 1)) != 0);
    let mut exp = exp_a - 0x381;
    let mut sig = frac32 | 0x4000_0000;
    let mut flags = FpFlags::empty();

    if exp < 0 {
        let shift = (-exp) as u32;
        sig = if shift < 31 {
            (sig >> shift) | u32::from((sig << ((-(shift as i32)) & 31)) != 0)
        } else {
            1
        };
        exp = 0;
        let round_bits = sig & 0x7F;
        sig >>= 7;
        if round_bits != 0 {
            flags |= FpFlags::UF | FpFlags::NX;
            sig |= 1;
        }
    } else if exp >= 0xFE {
        return (sign_bit | 0x7F7F_FFFF, FpFlags::OF | FpFlags::NX);
    } else {
        let round_bits = sig & 0x7F;
        sig >>= 7;
        if round_bits != 0 {
            flags |= FpFlags::NX;
            sig |= 1;
        }
    }

    (sign_bit + ((exp as u32) << 23) + sig, flags)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_matches_encoding_claims_exhaustively_and_is_disjoint() {
        let claims = encoding_claims();
        let other_claims: Vec<EncodingClaim> = super::super::vsetvl::encoding_claims()
            .into_iter()
            .chain(super::super::int_alu::encoding_claims())
            .chain(super::super::mask_perm::encoding_claims())
            .collect();

        for funct3 in 0u32..8 {
            for funct6 in 0u32..64 {
                for vm in 0u32..2 {
                    for vs2 in 0u32..32 {
                        for vs1 in 0u32..32 {
                            let raw = (funct6 << 26)
                                | (vm << 25)
                                | (vs2 << 20)
                                | (vs1 << 15)
                                | (funct3 << 12)
                                | (3 << 7)
                                | OPCODE_OP_V;
                            let claimed = claims.iter().any(|c| c.matches(raw));
                            assert_eq!(
                                handles(raw),
                                claimed,
                                "handles vs encoding_claims mismatch for raw={raw:#010x}"
                            );
                            if claimed {
                                assert!(
                                    !other_claims.iter().any(|c| c.matches(raw)),
                                    "fp claim overlaps non-FP RVV claim for raw={raw:#010x}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
