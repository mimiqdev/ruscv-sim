//! RVV 1.0 vector integer, widening/narrowing, carry/borrow, compare, merge/move,
//! multiply/divide/MACC, and fixed-point saturating/averaging/scaling/clip instructions
//! (`OP-V = 0x57`, §§11–12).

use crate::ext::{
    CsrSideEffects, EncodingClaim, ExtensionExecError, ExtensionExecOutcome, ExtensionHost,
};

use super::state::RvvState;

const OPCODE_OP_V: u32 = 0x57;

const FUNCT3_OPIVV: u8 = 0b000;
const FUNCT3_OPMVV: u8 = 0b010;
const FUNCT3_OPIVI: u8 = 0b011;
const FUNCT3_OPIVX: u8 = 0b100;
const FUNCT3_OPMVX: u8 = 0b110;

/// Declarative `(funct6, funct3)` table for every Slice A `OP-V` instruction family.
const ENCODING_TABLE: &[(u8, u8)] = &[
    // Single-width integer ALU (OPIVV / OPIVX / OPIVI)
    (0x00, FUNCT3_OPIVV), // vadd.vv
    (0x00, FUNCT3_OPIVX), // vadd.vx
    (0x00, FUNCT3_OPIVI), // vadd.vi
    (0x02, FUNCT3_OPIVV), // vsub.vv
    (0x02, FUNCT3_OPIVX), // vsub.vx
    (0x03, FUNCT3_OPIVX), // vrsub.vx
    (0x03, FUNCT3_OPIVI), // vrsub.vi
    (0x04, FUNCT3_OPIVV), // vminu.vv
    (0x04, FUNCT3_OPIVX), // vminu.vx
    (0x05, FUNCT3_OPIVV), // vmin.vv
    (0x05, FUNCT3_OPIVX), // vmin.vx
    (0x06, FUNCT3_OPIVV), // vmaxu.vv
    (0x06, FUNCT3_OPIVX), // vmaxu.vx
    (0x07, FUNCT3_OPIVV), // vmax.vv
    (0x07, FUNCT3_OPIVX), // vmax.vx
    (0x09, FUNCT3_OPIVV), // vand.vv
    (0x09, FUNCT3_OPIVX), // vand.vx
    (0x09, FUNCT3_OPIVI), // vand.vi
    (0x0A, FUNCT3_OPIVV), // vor.vv
    (0x0A, FUNCT3_OPIVX), // vor.vx
    (0x0A, FUNCT3_OPIVI), // vor.vi
    (0x0B, FUNCT3_OPIVV), // vxor.vv
    (0x0B, FUNCT3_OPIVX), // vxor.vx
    (0x0B, FUNCT3_OPIVI), // vxor.vi
    (0x25, FUNCT3_OPIVV), // vsll.vv
    (0x25, FUNCT3_OPIVX), // vsll.vx
    (0x25, FUNCT3_OPIVI), // vsll.vi
    (0x28, FUNCT3_OPIVV), // vsrl.vv
    (0x28, FUNCT3_OPIVX), // vsrl.vx
    (0x28, FUNCT3_OPIVI), // vsrl.vi
    (0x29, FUNCT3_OPIVV), // vsra.vv
    (0x29, FUNCT3_OPIVX), // vsra.vx
    (0x29, FUNCT3_OPIVI), // vsra.vi
    // vmerge (vm = 0) / vmv.v.* (vm = 1, vs2 = 0) and vadc/vsbc (vm = 0) are emitted with
    // exact fixed-bit masks in `encoding_claims()` below.
    // Carry / borrow with mask destination (both vm = 0 and vm = 1 are legal)
    (0x11, FUNCT3_OPIVV), // vmadc.vvm / vmadc.vv
    (0x11, FUNCT3_OPIVX), // vmadc.vxm / vmadc.vx
    (0x11, FUNCT3_OPIVI), // vmadc.vim / vmadc.vi
    (0x13, FUNCT3_OPIVV), // vmsbc.vvm / vmsbc.vv
    (0x13, FUNCT3_OPIVX), // vmsbc.vxm / vmsbc.vx
    // Integer compare
    (0x18, FUNCT3_OPIVV), // vmseq.vv
    (0x18, FUNCT3_OPIVX), // vmseq.vx
    (0x18, FUNCT3_OPIVI), // vmseq.vi
    (0x19, FUNCT3_OPIVV), // vmsne.vv
    (0x19, FUNCT3_OPIVX), // vmsne.vx
    (0x19, FUNCT3_OPIVI), // vmsne.vi
    (0x1A, FUNCT3_OPIVV), // vmsltu.vv
    (0x1A, FUNCT3_OPIVX), // vmsltu.vx
    (0x1B, FUNCT3_OPIVV), // vmslt.vv
    (0x1B, FUNCT3_OPIVX), // vmslt.vx
    (0x1C, FUNCT3_OPIVV), // vmsleu.vv
    (0x1C, FUNCT3_OPIVX), // vmsleu.vx
    (0x1C, FUNCT3_OPIVI), // vmsleu.vi
    (0x1D, FUNCT3_OPIVV), // vmsle.vv
    (0x1D, FUNCT3_OPIVX), // vmsle.vx
    (0x1D, FUNCT3_OPIVI), // vmsle.vi
    (0x1E, FUNCT3_OPIVX), // vmsgtu.vx
    (0x1E, FUNCT3_OPIVI), // vmsgtu.vi
    (0x1F, FUNCT3_OPIVX), // vmsgt.vx
    (0x1F, FUNCT3_OPIVI), // vmsgt.vi
    // Fixed-point saturating, averaging, scaling shift, narrowing
    (0x20, FUNCT3_OPIVV), // vsaddu.vv
    (0x20, FUNCT3_OPIVX), // vsaddu.vx
    (0x20, FUNCT3_OPIVI), // vsaddu.vi
    (0x21, FUNCT3_OPIVV), // vsadd.vv
    (0x21, FUNCT3_OPIVX), // vsadd.vx
    (0x21, FUNCT3_OPIVI), // vsadd.vi
    (0x22, FUNCT3_OPIVV), // vssubu.vv
    (0x22, FUNCT3_OPIVX), // vssubu.vx
    (0x23, FUNCT3_OPIVV), // vssub.vv
    (0x23, FUNCT3_OPIVX), // vssub.vx
    (0x08, FUNCT3_OPMVV), // vaaddu.vv
    (0x08, FUNCT3_OPMVX), // vaaddu.vx
    (0x09, FUNCT3_OPMVV), // vaadd.vv
    (0x09, FUNCT3_OPMVX), // vaadd.vx
    (0x0A, FUNCT3_OPMVV), // vasubu.vv
    (0x0A, FUNCT3_OPMVX), // vasubu.vx
    (0x0B, FUNCT3_OPMVV), // vasub.vv
    (0x0B, FUNCT3_OPMVX), // vasub.vx
    (0x27, FUNCT3_OPIVV), // vsmul.vv
    (0x27, FUNCT3_OPIVX), // vsmul.vx
    (0x2A, FUNCT3_OPIVV), // vssrl.vv
    (0x2A, FUNCT3_OPIVX), // vssrl.vx
    (0x2A, FUNCT3_OPIVI), // vssrl.vi
    (0x2B, FUNCT3_OPIVV), // vssra.vv
    (0x2B, FUNCT3_OPIVX), // vssra.vx
    (0x2B, FUNCT3_OPIVI), // vssra.vi
    (0x2C, FUNCT3_OPIVV), // vnsrl.wv
    (0x2C, FUNCT3_OPIVX), // vnsrl.wx
    (0x2C, FUNCT3_OPIVI), // vnsrl.wi
    (0x2D, FUNCT3_OPIVV), // vnsra.wv
    (0x2D, FUNCT3_OPIVX), // vnsra.wx
    (0x2D, FUNCT3_OPIVI), // vnsra.wi
    (0x2E, FUNCT3_OPIVV), // vnclipu.wv
    (0x2E, FUNCT3_OPIVX), // vnclipu.wx
    (0x2E, FUNCT3_OPIVI), // vnclipu.wi
    (0x2F, FUNCT3_OPIVV), // vnclip.wv
    (0x2F, FUNCT3_OPIVX), // vnclip.wx
    (0x2F, FUNCT3_OPIVI), // vnclip.wi
    // Integer extensions (VXUNARY0, funct6 = 0x12, vs1 in 2..=7) are emitted in `encoding_claims()`.
    // Integer multiply, divide, MACC (OPMVV / OPMVX)
    (0x20, FUNCT3_OPMVV), // vdivu.vv
    (0x20, FUNCT3_OPMVX), // vdivu.vx
    (0x21, FUNCT3_OPMVV), // vdiv.vv
    (0x21, FUNCT3_OPMVX), // vdiv.vx
    (0x22, FUNCT3_OPMVV), // vremu.vv
    (0x22, FUNCT3_OPMVX), // vremu.vx
    (0x23, FUNCT3_OPMVV), // vrem.vv
    (0x23, FUNCT3_OPMVX), // vrem.vx
    (0x24, FUNCT3_OPMVV), // vmulhu.vv
    (0x24, FUNCT3_OPMVX), // vmulhu.vx
    (0x25, FUNCT3_OPMVV), // vmul.vv
    (0x25, FUNCT3_OPMVX), // vmul.vx
    (0x26, FUNCT3_OPMVV), // vmulhsu.vv
    (0x26, FUNCT3_OPMVX), // vmulhsu.vx
    (0x27, FUNCT3_OPMVV), // vmulh.vv
    (0x27, FUNCT3_OPMVX), // vmulh.vx
    (0x29, FUNCT3_OPMVV), // vmadd.vv
    (0x29, FUNCT3_OPMVX), // vmadd.vx
    (0x2B, FUNCT3_OPMVV), // vnmsub.vv
    (0x2B, FUNCT3_OPMVX), // vnmsub.vx
    (0x2D, FUNCT3_OPMVV), // vmacc.vv
    (0x2D, FUNCT3_OPMVX), // vmacc.vx
    (0x2F, FUNCT3_OPMVV), // vnmsac.vv
    (0x2F, FUNCT3_OPMVX), // vnmsac.vx
    // Widening integer add/sub/mul/macc (OPMVV / OPMVX)
    (0x30, FUNCT3_OPMVV), // vwaddu.vv
    (0x30, FUNCT3_OPMVX), // vwaddu.vx
    (0x31, FUNCT3_OPMVV), // vwadd.vv
    (0x31, FUNCT3_OPMVX), // vwadd.vx
    (0x32, FUNCT3_OPMVV), // vwsubu.vv
    (0x32, FUNCT3_OPMVX), // vwsubu.vx
    (0x33, FUNCT3_OPMVV), // vwsub.vv
    (0x33, FUNCT3_OPMVX), // vwsub.vx
    (0x34, FUNCT3_OPMVV), // vwaddu.wv
    (0x34, FUNCT3_OPMVX), // vwaddu.wx
    (0x35, FUNCT3_OPMVV), // vwadd.wv
    (0x35, FUNCT3_OPMVX), // vwadd.wx
    (0x36, FUNCT3_OPMVV), // vwsubu.wv
    (0x36, FUNCT3_OPMVX), // vwsubu.wx
    (0x37, FUNCT3_OPMVV), // vwsub.wv
    (0x37, FUNCT3_OPMVX), // vwsub.wx
    (0x38, FUNCT3_OPMVV), // vwmulu.vv
    (0x38, FUNCT3_OPMVX), // vwmulu.vx
    (0x3A, FUNCT3_OPMVV), // vwmulsu.vv
    (0x3A, FUNCT3_OPMVX), // vwmulsu.vx
    (0x3B, FUNCT3_OPMVV), // vwmul.vv
    (0x3B, FUNCT3_OPMVX), // vwmul.vx
    (0x3C, FUNCT3_OPMVV), // vwmaccu.vv
    (0x3C, FUNCT3_OPMVX), // vwmaccu.vx
    (0x3D, FUNCT3_OPMVV), // vwmacc.vv
    (0x3D, FUNCT3_OPMVX), // vwmacc.vx
    (0x3E, FUNCT3_OPMVX), // vwmaccus.vx
    (0x3F, FUNCT3_OPMVV), // vwmaccsu.vv
    (0x3F, FUNCT3_OPMVX), // vwmaccsu.vx
];

/// Returns all `OP-V` encoding claims owned by `int_alu`.
pub(super) fn encoding_claims() -> Vec<EncodingClaim> {
    let mut claims: Vec<EncodingClaim> = ENCODING_TABLE
        .iter()
        .map(|&(funct6, funct3)| {
            EncodingClaim::new_32(
                0xFC00_707F,
                (u32::from(funct6) << 26) | (u32::from(funct3) << 12) | OPCODE_OP_V,
            )
        })
        .collect();

    // `vmerge.{vvm,vxm,vim}` (`funct6 = 0x17`, `vm = 0`) and `vmv.v.{v,x,i}` (`funct6 = 0x17`, `vm = 1`, `vs2 = 0`).
    for funct3 in [FUNCT3_OPIVV, FUNCT3_OPIVX, FUNCT3_OPIVI] {
        claims.push(EncodingClaim::new_32(
            0xFE00_707F,
            (0x17u32 << 26) | (u32::from(funct3) << 12) | OPCODE_OP_V,
        ));
        claims.push(EncodingClaim::new_32(
            0xFFF0_707F,
            (0x17u32 << 26) | (1 << 25) | (u32::from(funct3) << 12) | OPCODE_OP_V,
        ));
    }

    // `vadc.{vvm,vxm,vim}` (`funct6 = 0x10`, `vm = 0`) and `vsbc.{vvm,vxm}` (`funct6 = 0x12`, `vm = 0`).
    for (funct6, funct3) in [
        (0x10u8, FUNCT3_OPIVV),
        (0x10, FUNCT3_OPIVX),
        (0x10, FUNCT3_OPIVI),
        (0x12, FUNCT3_OPIVV),
        (0x12, FUNCT3_OPIVX),
    ] {
        claims.push(EncodingClaim::new_32(
            0xFE00_707F,
            (u32::from(funct6) << 26) | (u32::from(funct3) << 12) | OPCODE_OP_V,
        ));
    }

    // Integer extensions `vzext.vf{2,4,8}` / `vsext.vf{2,4,8}` (`OPMVV`, `funct6 = 0x12`, `vs1 in 2..=7`).
    for vs1 in 2u32..=7 {
        claims.push(EncodingClaim::new_32(
            0xFC0F_F07F,
            (0x12u32 << 26) | (vs1 << 15) | (u32::from(FUNCT3_OPMVV) << 12) | OPCODE_OP_V,
        ));
    }

    claims
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Src1Kind {
    Vec,
    Scalar,
    ImmSigned,
    ImmShift,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SingleOp {
    Vadd,
    Vsub,
    Vrsub,
    Vminu,
    Vmin,
    Vmaxu,
    Vmax,
    Vand,
    Vor,
    Vxor,
    Vsll,
    Vsrl,
    Vsra,
    VmergeOrVmv,
    Vsaddu,
    Vsadd,
    Vssubu,
    Vssub,
    Vaaddu,
    Vaadd,
    Vasubu,
    Vasub,
    Vsmul,
    Vssrl,
    Vssra,
    Vdivu,
    Vdiv,
    Vremu,
    Vrem,
    Vmulhu,
    Vmul,
    Vmulhsu,
    Vmulh,
    Vmadd,
    Vnmsub,
    Vmacc,
    Vnmsac,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CarryOp {
    Vadc,
    Vmadc,
    Vsbc,
    Vmsbc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmpOp {
    Vmseq,
    Vmsne,
    Vmsltu,
    Vmslt,
    Vmsleu,
    Vmsle,
    Vmsgtu,
    Vmsgt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NarrowOp {
    Vnsrl,
    Vnsra,
    Vnclipu,
    Vnclip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WidenOp {
    VwadduVv,
    VwaddVv,
    VwsubuVv,
    VwsubVv,
    VwadduWv,
    VwaddWv,
    VwsubuWv,
    VwsubWv,
    Vwmulu,
    Vwmulsu,
    Vwmul,
    Vwmaccu,
    Vwmacc,
    Vwmaccus,
    Vwmaccsu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IntAluOp {
    Single(SingleOp),
    Carry(CarryOp),
    Cmp(CmpOp),
    Narrow(NarrowOp),
    Ext { factor: u8, signed: bool },
    Widen(WidenOp),
}

#[inline]
const fn decode_op(funct6: u8, funct3: u8, vs1: u8) -> Option<(IntAluOp, Src1Kind)> {
    let src1 = match funct3 {
        FUNCT3_OPIVV | FUNCT3_OPMVV => Src1Kind::Vec,
        FUNCT3_OPIVX | FUNCT3_OPMVX => Src1Kind::Scalar,
        FUNCT3_OPIVI => match funct6 {
            0x25 | 0x28 | 0x29 | 0x2A | 0x2B | 0x2C | 0x2D | 0x2E | 0x2F => Src1Kind::ImmShift,
            _ => Src1Kind::ImmSigned,
        },
        _ => return None,
    };

    let op = match funct3 {
        FUNCT3_OPIVV | FUNCT3_OPIVX | FUNCT3_OPIVI => match funct6 {
            0x00 => IntAluOp::Single(SingleOp::Vadd),
            0x02 if funct3 != FUNCT3_OPIVI => IntAluOp::Single(SingleOp::Vsub),
            0x03 if funct3 != FUNCT3_OPIVV => IntAluOp::Single(SingleOp::Vrsub),
            0x04 if funct3 != FUNCT3_OPIVI => IntAluOp::Single(SingleOp::Vminu),
            0x05 if funct3 != FUNCT3_OPIVI => IntAluOp::Single(SingleOp::Vmin),
            0x06 if funct3 != FUNCT3_OPIVI => IntAluOp::Single(SingleOp::Vmaxu),
            0x07 if funct3 != FUNCT3_OPIVI => IntAluOp::Single(SingleOp::Vmax),
            0x09 => IntAluOp::Single(SingleOp::Vand),
            0x0A => IntAluOp::Single(SingleOp::Vor),
            0x0B => IntAluOp::Single(SingleOp::Vxor),
            0x10 => IntAluOp::Carry(CarryOp::Vadc),
            0x11 => IntAluOp::Carry(CarryOp::Vmadc),
            0x12 if funct3 != FUNCT3_OPIVI => IntAluOp::Carry(CarryOp::Vsbc),
            0x13 if funct3 != FUNCT3_OPIVI => IntAluOp::Carry(CarryOp::Vmsbc),
            0x17 => IntAluOp::Single(SingleOp::VmergeOrVmv),
            0x18 => IntAluOp::Cmp(CmpOp::Vmseq),
            0x19 => IntAluOp::Cmp(CmpOp::Vmsne),
            0x1A if funct3 != FUNCT3_OPIVI => IntAluOp::Cmp(CmpOp::Vmsltu),
            0x1B if funct3 != FUNCT3_OPIVI => IntAluOp::Cmp(CmpOp::Vmslt),
            0x1C => IntAluOp::Cmp(CmpOp::Vmsleu),
            0x1D => IntAluOp::Cmp(CmpOp::Vmsle),
            0x1E if funct3 != FUNCT3_OPIVV => IntAluOp::Cmp(CmpOp::Vmsgtu),
            0x1F if funct3 != FUNCT3_OPIVV => IntAluOp::Cmp(CmpOp::Vmsgt),
            0x20 => IntAluOp::Single(SingleOp::Vsaddu),
            0x21 => IntAluOp::Single(SingleOp::Vsadd),
            0x22 if funct3 != FUNCT3_OPIVI => IntAluOp::Single(SingleOp::Vssubu),
            0x23 if funct3 != FUNCT3_OPIVI => IntAluOp::Single(SingleOp::Vssub),
            0x25 => IntAluOp::Single(SingleOp::Vsll),
            0x27 if funct3 != FUNCT3_OPIVI => IntAluOp::Single(SingleOp::Vsmul),
            0x28 => IntAluOp::Single(SingleOp::Vsrl),
            0x29 => IntAluOp::Single(SingleOp::Vsra),
            0x2A => IntAluOp::Single(SingleOp::Vssrl),
            0x2B => IntAluOp::Single(SingleOp::Vssra),
            0x2C => IntAluOp::Narrow(NarrowOp::Vnsrl),
            0x2D => IntAluOp::Narrow(NarrowOp::Vnsra),
            0x2E => IntAluOp::Narrow(NarrowOp::Vnclipu),
            0x2F => IntAluOp::Narrow(NarrowOp::Vnclip),
            _ => return None,
        },
        FUNCT3_OPMVV | FUNCT3_OPMVX => match funct6 {
            0x08 => IntAluOp::Single(SingleOp::Vaaddu),
            0x09 => IntAluOp::Single(SingleOp::Vaadd),
            0x0A => IntAluOp::Single(SingleOp::Vasubu),
            0x0B => IntAluOp::Single(SingleOp::Vasub),
            0x12 if funct3 == FUNCT3_OPMVV => match vs1 {
                2 => IntAluOp::Ext {
                    factor: 8,
                    signed: false,
                },
                3 => IntAluOp::Ext {
                    factor: 8,
                    signed: true,
                },
                4 => IntAluOp::Ext {
                    factor: 4,
                    signed: false,
                },
                5 => IntAluOp::Ext {
                    factor: 4,
                    signed: true,
                },
                6 => IntAluOp::Ext {
                    factor: 2,
                    signed: false,
                },
                7 => IntAluOp::Ext {
                    factor: 2,
                    signed: true,
                },
                _ => return None,
            },
            0x20 => IntAluOp::Single(SingleOp::Vdivu),
            0x21 => IntAluOp::Single(SingleOp::Vdiv),
            0x22 => IntAluOp::Single(SingleOp::Vremu),
            0x23 => IntAluOp::Single(SingleOp::Vrem),
            0x24 => IntAluOp::Single(SingleOp::Vmulhu),
            0x25 => IntAluOp::Single(SingleOp::Vmul),
            0x26 => IntAluOp::Single(SingleOp::Vmulhsu),
            0x27 => IntAluOp::Single(SingleOp::Vmulh),
            0x29 => IntAluOp::Single(SingleOp::Vmadd),
            0x2B => IntAluOp::Single(SingleOp::Vnmsub),
            0x2D => IntAluOp::Single(SingleOp::Vmacc),
            0x2F => IntAluOp::Single(SingleOp::Vnmsac),
            0x30 => IntAluOp::Widen(WidenOp::VwadduVv),
            0x31 => IntAluOp::Widen(WidenOp::VwaddVv),
            0x32 => IntAluOp::Widen(WidenOp::VwsubuVv),
            0x33 => IntAluOp::Widen(WidenOp::VwsubVv),
            0x34 => IntAluOp::Widen(WidenOp::VwadduWv),
            0x35 => IntAluOp::Widen(WidenOp::VwaddWv),
            0x36 => IntAluOp::Widen(WidenOp::VwsubuWv),
            0x37 => IntAluOp::Widen(WidenOp::VwsubWv),
            0x38 => IntAluOp::Widen(WidenOp::Vwmulu),
            0x3A => IntAluOp::Widen(WidenOp::Vwmulsu),
            0x3B => IntAluOp::Widen(WidenOp::Vwmul),
            0x3C => IntAluOp::Widen(WidenOp::Vwmaccu),
            0x3D => IntAluOp::Widen(WidenOp::Vwmacc),
            0x3E if funct3 == FUNCT3_OPMVX => IntAluOp::Widen(WidenOp::Vwmaccus),
            0x3F => IntAluOp::Widen(WidenOp::Vwmaccsu),
            _ => return None,
        },
        _ => return None,
    };

    Some((op, src1))
}

#[inline]
const fn ranges_overlap(a_start: u8, a_len: u8, b_start: u8, b_len: u8) -> bool {
    a_start < b_start + b_len && b_start < a_start + a_len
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

#[inline]
const fn span_from_emul8(emul_8: u8) -> u8 {
    let s = emul_8 / 8;
    if s == 0 {
        1
    } else {
        s
    }
}

#[inline]
const fn compute_emul_eighths(eew_bits: u16, sew_bits: u16, lmul_eighths: u8) -> Option<u8> {
    let num = (eew_bits as u32) * (lmul_eighths as u32);
    let den = sew_bits as u32;
    if !num.is_multiple_of(den) {
        return None;
    }
    let q = num / den;
    if q >= 1 && q <= 64 {
        Some(q as u8)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy)]
struct DecodedInstr {
    op: IntAluOp,
    src1: Src1Kind,
    vm: bool,
    vd: u8,
    vs1_or_imm: u8,
    vs2: u8,
    sew_bits: u16,
    ext_src_sew: u16,
}

fn decode_and_validate(raw: u32, state: &RvvState) -> Result<DecodedInstr, ExtensionExecError> {
    let funct6 = ((raw >> 26) & 0x3F) as u8;
    let vm = ((raw >> 25) & 1) != 0;
    let vs2 = ((raw >> 20) & 0x1F) as u8;
    let vs1_or_imm = ((raw >> 15) & 0x1F) as u8;
    let funct3 = ((raw >> 12) & 0x7) as u8;
    let vd = ((raw >> 7) & 0x1F) as u8;

    let Some((op, src1)) = decode_op(funct6, funct3, vs1_or_imm) else {
        return Err(ExtensionExecError::illegal_instruction());
    };

    // Valid `vtype` (`vill == 0`) is required for all arithmetic instructions.
    let (Some(sew_bits), Some(lmul_8)) = (state.sew_bits(), state.lmul_eighths()) else {
        return Err(ExtensionExecError::illegal_instruction());
    };

    let base_span = span_from_emul8(lmul_8);
    let is_vec_src1 = src1 == Src1Kind::Vec;
    let mut ext_src_sew = 0u16;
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
        IntAluOp::Single(single) => {
            let has_vs2 = !(matches!(single, SingleOp::VmergeOrVmv) && vm);
            if !has_vs2 && vs2 != 0 {
                return Err(ExtensionExecError::illegal_instruction());
            }
            if !vm && vd == 0 {
                return Err(ExtensionExecError::illegal_instruction());
            }
            if !vd.is_multiple_of(base_span) || !vs2.is_multiple_of(base_span) {
                return Err(ExtensionExecError::illegal_instruction());
            }
            if is_vec_src1 && !vs1_or_imm.is_multiple_of(base_span) {
                return Err(ExtensionExecError::illegal_instruction());
            }
            if has_vs2 {
                push_src(vs2, base_span, sew_bits);
            }
            if is_vec_src1 {
                push_src(vs1_or_imm, base_span, sew_bits);
            }
            if matches!(
                single,
                SingleOp::Vmadd | SingleOp::Vnmsub | SingleOp::Vmacc | SingleOp::Vnmsac
            ) {
                push_src(vd, base_span, sew_bits);
            }
        }
        IntAluOp::Carry(carry) => {
            if matches!(carry, CarryOp::Vadc | CarryOp::Vsbc) {
                if vm || vd == 0 {
                    return Err(ExtensionExecError::illegal_instruction());
                }
                if !vd.is_multiple_of(base_span) || !vs2.is_multiple_of(base_span) {
                    return Err(ExtensionExecError::illegal_instruction());
                }
                if is_vec_src1 && !vs1_or_imm.is_multiple_of(base_span) {
                    return Err(ExtensionExecError::illegal_instruction());
                }
            } else {
                // `vmadc` / `vmsbc`: writes 1-bit mask destination (`vd == 0` IS legal).
                if !vs2.is_multiple_of(base_span)
                    || (is_vec_src1 && !vs1_or_imm.is_multiple_of(base_span))
                {
                    return Err(ExtensionExecError::illegal_instruction());
                }
                if (ranges_overlap(vd, 1, vs2, base_span) && vd != vs2)
                    || (is_vec_src1
                        && ranges_overlap(vd, 1, vs1_or_imm, base_span)
                        && vd != vs1_or_imm)
                {
                    return Err(ExtensionExecError::illegal_instruction());
                }
            }
            push_src(vs2, base_span, sew_bits);
            if is_vec_src1 {
                push_src(vs1_or_imm, base_span, sew_bits);
            }
        }
        IntAluOp::Cmp(_) => {
            // Compares write 1-bit mask destination (`vd == 0` is legal even when `vm == 0`).
            if !vs2.is_multiple_of(base_span)
                || (is_vec_src1 && !vs1_or_imm.is_multiple_of(base_span))
            {
                return Err(ExtensionExecError::illegal_instruction());
            }
            if (ranges_overlap(vd, 1, vs2, base_span) && vd != vs2)
                || (is_vec_src1 && ranges_overlap(vd, 1, vs1_or_imm, base_span) && vd != vs1_or_imm)
            {
                return Err(ExtensionExecError::illegal_instruction());
            }
            push_src(vs2, base_span, sew_bits);
            if is_vec_src1 {
                push_src(vs1_or_imm, base_span, sew_bits);
            }
        }
        IntAluOp::Narrow(_) => {
            if sew_bits > 32 || lmul_8 > 32 {
                return Err(ExtensionExecError::illegal_instruction());
            }
            if !vm && vd == 0 {
                return Err(ExtensionExecError::illegal_instruction());
            }
            let wide_span = span_from_emul8(lmul_8 * 2);
            if !vd.is_multiple_of(base_span)
                || !vs2.is_multiple_of(wide_span)
                || (is_vec_src1 && !vs1_or_imm.is_multiple_of(base_span))
            {
                return Err(ExtensionExecError::illegal_instruction());
            }
            // RVV 1.0 §5.2: `EEW_dest < EEW_vs2` overlap allowed only at lowest-numbered part (`vd == vs2`).
            if ranges_overlap(vd, base_span, vs2, wide_span) && vd != vs2 {
                return Err(ExtensionExecError::illegal_instruction());
            }
            push_src(vs2, wide_span, sew_bits * 2);
            if is_vec_src1 {
                push_src(vs1_or_imm, base_span, sew_bits);
            }
        }
        IntAluOp::Ext { factor, .. } => {
            let factor_u16 = u16::from(factor);
            if !sew_bits.is_multiple_of(factor_u16) || (sew_bits / factor_u16) < 8 {
                return Err(ExtensionExecError::illegal_instruction());
            }
            ext_src_sew = sew_bits / factor_u16;
            let Some(src_emul_8) = compute_emul_eighths(ext_src_sew, sew_bits, lmul_8) else {
                return Err(ExtensionExecError::illegal_instruction());
            };
            let src_span = span_from_emul8(src_emul_8);
            if !vm && vd == 0 {
                return Err(ExtensionExecError::illegal_instruction());
            }
            if !vd.is_multiple_of(base_span) || !vs2.is_multiple_of(src_span) {
                return Err(ExtensionExecError::illegal_instruction());
            }
            // RVV 1.0 §5.2: `EEW_dest > EEW_src` overlap is legal iff `EMUL_src >= 1`
            // and `vs2` occupies the highest-numbered part of `vd`.
            if ranges_overlap(vd, base_span, vs2, src_span)
                && !(src_emul_8 >= 8 && (vd + base_span) == (vs2 + src_span))
            {
                return Err(ExtensionExecError::illegal_instruction());
            }
            push_src(vs2, src_span, ext_src_sew);
        }
        IntAluOp::Widen(wop) => {
            if sew_bits > 32 || lmul_8 > 32 {
                return Err(ExtensionExecError::illegal_instruction());
            }
            if !vm && vd == 0 {
                return Err(ExtensionExecError::illegal_instruction());
            }
            let wide_span = span_from_emul8(lmul_8 * 2);
            let is_wv_vs2 = matches!(
                wop,
                WidenOp::VwadduWv | WidenOp::VwaddWv | WidenOp::VwsubuWv | WidenOp::VwsubWv
            );
            let is_widen_mac = matches!(
                wop,
                WidenOp::Vwmaccu | WidenOp::Vwmacc | WidenOp::Vwmaccus | WidenOp::Vwmaccsu
            );
            let vs2_span = if is_wv_vs2 { wide_span } else { base_span };
            if !vd.is_multiple_of(wide_span)
                || !vs2.is_multiple_of(vs2_span)
                || (is_vec_src1 && !vs1_or_imm.is_multiple_of(base_span))
            {
                return Err(ExtensionExecError::illegal_instruction());
            }
            if is_widen_mac {
                // In widening MACs, `vd` is also a source operand at `EEW = 2*SEW`,
                // while `vs2`/`vs1` have `EEW = SEW`, so `vd` cannot overlap them.
                push_src(vd, wide_span, sew_bits * 2);
            } else {
                // RVV 1.0 §5.2: widening `vd` cannot overlap narrow source unless `EMUL_src >= 1`
                // and the overlap is in the highest-numbered part of `vd`.
                if !is_wv_vs2
                    && ranges_overlap(vd, wide_span, vs2, base_span)
                    && !(lmul_8 >= 8 && (vd + wide_span) == (vs2 + base_span))
                {
                    return Err(ExtensionExecError::illegal_instruction());
                }
                if is_vec_src1
                    && ranges_overlap(vd, wide_span, vs1_or_imm, base_span)
                    && !(lmul_8 >= 8 && (vd + wide_span) == (vs1_or_imm + base_span))
                {
                    return Err(ExtensionExecError::illegal_instruction());
                }
            }
            push_src(
                vs2,
                vs2_span,
                if is_wv_vs2 { sew_bits * 2 } else { sew_bits },
            );
            if is_vec_src1 {
                push_src(vs1_or_imm, base_span, sew_bits);
            }
        }
    }

    // RVV 1.0 §5.2: no vector register may be read as source operands at two distinct EEWs
    // (including the implicit EEW=1 mask source `v0` when `vm == 0`).
    validate_source_eew_overlaps(&sources[..num_sources])?;

    Ok(DecodedInstr {
        op,
        src1,
        vm,
        vd,
        vs1_or_imm,
        vs2,
        sew_bits,
        ext_src_sew,
    })
}

#[inline]
const fn sew_mask(sew: u16) -> u64 {
    match sew {
        8 => 0xFF,
        16 => 0xFFFF,
        32 => 0xFFFF_FFFF,
        64 => u64::MAX,
        _ => 0,
    }
}

#[inline]
const fn sign_extend_u64(val: u64, sew: u16) -> i64 {
    match sew {
        8 => (val as u8 as i8) as i64,
        16 => (val as u16 as i16) as i64,
        32 => (val as u32 as i32) as i64,
        64 => val as i64,
        _ => 0,
    }
}

#[inline]
const fn min_s_i128(sew: u16) -> i128 {
    match sew {
        8 => i8::MIN as i128,
        16 => i16::MIN as i128,
        32 => i32::MIN as i128,
        64 => i64::MIN as i128,
        _ => 0,
    }
}

#[inline]
const fn max_s_i128(sew: u16) -> i128 {
    match sew {
        8 => i8::MAX as i128,
        16 => i16::MAX as i128,
        32 => i32::MAX as i128,
        64 => i64::MAX as i128,
        _ => 0,
    }
}

#[inline]
fn read_elem_u(state: &RvvState, reg: u8, elem: usize, sew: u16) -> u64 {
    match sew {
        8 => u64::from(state.read_elem_u8(reg, elem)),
        16 => u64::from(state.read_elem_u16(reg, elem)),
        32 => u64::from(state.read_elem_u32(reg, elem)),
        64 => state.read_elem_u64(reg, elem),
        _ => unreachable!("invalid SEW {sew}"),
    }
}

#[inline]
fn read_elem_s(state: &RvvState, reg: u8, elem: usize, sew: u16) -> i64 {
    match sew {
        8 => i64::from(state.read_elem_u8(reg, elem) as i8),
        16 => i64::from(state.read_elem_u16(reg, elem) as i16),
        32 => i64::from(state.read_elem_u32(reg, elem) as i32),
        64 => state.read_elem_u64(reg, elem) as i64,
        _ => unreachable!("invalid SEW {sew}"),
    }
}

#[inline]
fn write_elem_u(state: &mut RvvState, reg: u8, elem: usize, sew: u16, val: u64) {
    match sew {
        8 => state.write_elem_u8(reg, elem, val as u8),
        16 => state.write_elem_u16(reg, elem, val as u16),
        32 => state.write_elem_u32(reg, elem, val as u32),
        64 => state.write_elem_u64(reg, elem, val),
        _ => unreachable!("invalid SEW {sew}"),
    }
}

#[inline]
fn mask_bit(state: &RvvState, reg: u8, elem: usize) -> bool {
    ((state.vreg(reg)[elem / 8] >> (elem % 8)) & 1) != 0
}

#[inline]
fn write_mask_bit(state: &mut RvvState, reg: u8, elem: usize, bit: bool) {
    let byte = &mut state.vreg_mut(reg)[elem / 8];
    let shift = elem % 8;
    if bit {
        *byte |= 1u8 << shift;
    } else {
        *byte &= !(1u8 << shift);
    }
}

/// Computes the RVV 1.0 §12.2 rounding increment `r` for right-shift `d` under `vxrm`.
#[inline]
const fn round_increment(low_bits: u128, d: u32, vxrm: u8) -> u128 {
    if d == 0 {
        return 0;
    }
    let bit_d = (low_bits >> d) & 1;
    let bit_d_m1 = (low_bits >> (d - 1)) & 1;
    let low_d_m1_nz = if d >= 2 && (low_bits & ((1u128 << (d - 1)) - 1)) != 0 {
        1
    } else {
        0
    };
    let low_d_nz = if (low_bits & ((1u128 << d) - 1)) != 0 {
        1
    } else {
        0
    };
    match vxrm & 0x3 {
        0 => bit_d_m1,                         // RNU
        1 => bit_d_m1 & (low_d_m1_nz | bit_d), // RNE
        2 => 0,                                // RDN
        _ => (bit_d ^ 1) & low_d_nz,           // ROD
    }
}

#[inline]
const fn roundoff_u(val: u128, d: u32, vxrm: u8) -> u128 {
    (val >> d) + round_increment(val, d, vxrm)
}

#[inline]
const fn roundoff_s(val: i128, d: u32, vxrm: u8) -> i128 {
    (val >> d) + (round_increment(val as u128, d, vxrm) as i128)
}

#[inline]
const fn sat_u(val: u128, sew: u16) -> (u64, bool) {
    let max = sew_mask(sew) as u128;
    if val > max {
        (max as u64, true)
    } else {
        (val as u64, false)
    }
}

#[inline]
const fn sat_s(val: i128, sew: u16) -> (u64, bool) {
    let min = min_s_i128(sew);
    let max = max_s_i128(sew);
    if val > max {
        (max as u64, true)
    } else if val < min {
        (min as u64, true)
    } else {
        (val as u64, false)
    }
}

#[inline]
fn resolve_src1_u(
    state: &RvvState,
    kind: Src1Kind,
    vs1_or_imm: u8,
    scalar_raw: u64,
    elem: usize,
    sew: u16,
) -> u64 {
    match kind {
        Src1Kind::Vec => read_elem_u(state, vs1_or_imm, elem, sew),
        Src1Kind::Scalar => scalar_raw & sew_mask(sew),
        Src1Kind::ImmSigned => {
            let sext = i64::from((vs1_or_imm as i8) << 3 >> 3);
            (sext as u64) & sew_mask(sew)
        }
        Src1Kind::ImmShift => u64::from(vs1_or_imm),
    }
}

#[inline]
fn resolve_src1_s(
    state: &RvvState,
    kind: Src1Kind,
    vs1_or_imm: u8,
    scalar_raw: u64,
    elem: usize,
    sew: u16,
) -> i64 {
    match kind {
        Src1Kind::Vec => read_elem_s(state, vs1_or_imm, elem, sew),
        Src1Kind::Scalar => sign_extend_u64(scalar_raw, sew),
        Src1Kind::ImmSigned => i64::from((vs1_or_imm as i8) << 3 >> 3),
        Src1Kind::ImmShift => i64::from(vs1_or_imm),
    }
}

fn eval_single(
    op: SingleOp,
    a_u: u64,
    b_u: u64,
    vd_u: u64,
    sew: u16,
    vxrm: u8,
    v0_mask: bool,
) -> (u64, bool) {
    let a_s = sign_extend_u64(a_u, sew);
    let b_s = sign_extend_u64(b_u, sew);
    let shamt = (b_u & u64::from(sew - 1)) as u32;
    let mut sat = false;

    let res = match op {
        SingleOp::Vadd => a_u.wrapping_add(b_u),
        SingleOp::Vsub => a_u.wrapping_sub(b_u),
        SingleOp::Vrsub => b_u.wrapping_sub(a_u),
        SingleOp::Vminu => a_u.min(b_u),
        SingleOp::Vmin => a_s.min(b_s) as u64,
        SingleOp::Vmaxu => a_u.max(b_u),
        SingleOp::Vmax => a_s.max(b_s) as u64,
        SingleOp::Vand => a_u & b_u,
        SingleOp::Vor => a_u | b_u,
        SingleOp::Vxor => a_u ^ b_u,
        SingleOp::Vsll => a_u.wrapping_shl(shamt),
        SingleOp::Vsrl => a_u >> shamt,
        SingleOp::Vsra => (a_s >> shamt) as u64,
        SingleOp::VmergeOrVmv => {
            if v0_mask {
                b_u
            } else {
                a_u
            }
        }
        SingleOp::Vsaddu => {
            let (v, s) = sat_u(u128::from(a_u) + u128::from(b_u), sew);
            sat = s;
            v
        }
        SingleOp::Vsadd => {
            let (v, s) = sat_s(i128::from(a_s) + i128::from(b_s), sew);
            sat = s;
            v
        }
        SingleOp::Vssubu => {
            if a_u < b_u {
                sat = true;
                0
            } else {
                a_u - b_u
            }
        }
        SingleOp::Vssub => {
            let (v, s) = sat_s(i128::from(a_s) - i128::from(b_s), sew);
            sat = s;
            v
        }
        SingleOp::Vaaddu => roundoff_u(u128::from(a_u) + u128::from(b_u), 1, vxrm) as u64,
        SingleOp::Vaadd => roundoff_s(i128::from(a_s) + i128::from(b_s), 1, vxrm) as u64,
        SingleOp::Vasubu => roundoff_s(i128::from(a_u) - i128::from(b_u), 1, vxrm) as u64,
        SingleOp::Vasub => roundoff_s(i128::from(a_s) - i128::from(b_s), 1, vxrm) as u64,
        SingleOp::Vsmul => {
            let prod = i128::from(a_s) * i128::from(b_s);
            let rounded = roundoff_s(prod, u32::from(sew - 1), vxrm);
            let (v, s) = sat_s(rounded, sew);
            sat = s;
            v
        }
        SingleOp::Vssrl => roundoff_u(u128::from(a_u), shamt, vxrm) as u64,
        SingleOp::Vssra => roundoff_s(i128::from(a_s), shamt, vxrm) as u64,
        SingleOp::Vdivu => a_u.checked_div(b_u).unwrap_or_else(|| sew_mask(sew)),
        SingleOp::Vdiv => {
            if i128::from(a_s) == min_s_i128(sew) && b_s == -1 {
                min_s_i128(sew) as u64
            } else {
                a_s.checked_div(b_s).map_or(!0u64, |q| q as u64)
            }
        }
        SingleOp::Vremu => a_u.checked_rem(b_u).unwrap_or(a_u),
        SingleOp::Vrem => {
            if i128::from(a_s) == min_s_i128(sew) && b_s == -1 {
                0
            } else {
                a_s.checked_rem(b_s).map_or(a_u, |r| r as u64)
            }
        }
        SingleOp::Vmulhu => ((u128::from(a_u) * u128::from(b_u)) >> u32::from(sew)) as u64,
        SingleOp::Vmul => a_u.wrapping_mul(b_u),
        // RVV 1.0 §11.10: `vmulhsu` treats `vs2` (`a`) as signed and `vs1/rs1` (`b`) as unsigned.
        SingleOp::Vmulhsu => ((i128::from(a_s) * i128::from(b_u)) >> u32::from(sew)) as u64,
        SingleOp::Vmulh => ((i128::from(a_s) * i128::from(b_s)) >> u32::from(sew)) as u64,
        SingleOp::Vmadd => b_u.wrapping_mul(vd_u).wrapping_add(a_u),
        SingleOp::Vnmsub => a_u.wrapping_sub(b_u.wrapping_mul(vd_u)),
        SingleOp::Vmacc => b_u.wrapping_mul(a_u).wrapping_add(vd_u),
        SingleOp::Vnmsac => vd_u.wrapping_sub(b_u.wrapping_mul(a_u)),
    };

    (res & sew_mask(sew), sat)
}

fn eval_cmp(op: CmpOp, a_u: u64, b_u: u64, sew: u16) -> bool {
    let a_s = sign_extend_u64(a_u, sew);
    let b_s = sign_extend_u64(b_u, sew);
    match op {
        CmpOp::Vmseq => a_u == b_u,
        CmpOp::Vmsne => a_u != b_u,
        CmpOp::Vmsltu => a_u < b_u,
        CmpOp::Vmslt => a_s < b_s,
        CmpOp::Vmsleu => a_u <= b_u,
        CmpOp::Vmsle => a_s <= b_s,
        CmpOp::Vmsgtu => a_u > b_u,
        CmpOp::Vmsgt => a_s > b_s,
    }
}

/// Executes an RVV 1.0 §§11–12 vector integer or fixed-point ALU instruction.
pub(super) fn execute_int_alu(
    raw: u32,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let decoded = {
        let Some(state) = host.state().as_any().downcast_ref::<RvvState>() else {
            return Err(ExtensionExecError::SimulatorFailure(
                "missing RvvState for RVV extension".to_string(),
            ));
        };
        decode_and_validate(raw, state)?
    };

    let scalar_raw = if decoded.src1 == Src1Kind::Scalar {
        host.read_gpr(decoded.vs1_or_imm)
    } else {
        0
    };

    let Some(state) = host.state_mut().as_any_mut().downcast_mut::<RvvState>() else {
        return Err(ExtensionExecError::SimulatorFailure(
            "missing RvvState for RVV extension".to_string(),
        ));
    };

    let vl = state.vl() as usize;
    let vstart = state.vstart() as usize;
    let vxrm = state.vxrm();
    let sew = decoded.sew_bits;
    let mut sat_acc = false;

    if vstart < vl {
        for i in vstart..vl {
            match decoded.op {
                IntAluOp::Single(single) => {
                    let is_unmasked_op = matches!(single, SingleOp::VmergeOrVmv);
                    let v0_m = if decoded.vm {
                        true
                    } else {
                        mask_bit(state, 0, i)
                    };
                    if !is_unmasked_op && !v0_m {
                        continue;
                    }
                    let a_u = if is_unmasked_op && decoded.vm {
                        0
                    } else {
                        read_elem_u(state, decoded.vs2, i, sew)
                    };
                    let b_u =
                        resolve_src1_u(state, decoded.src1, decoded.vs1_or_imm, scalar_raw, i, sew);
                    let vd_u = if matches!(
                        single,
                        SingleOp::Vmadd | SingleOp::Vnmsub | SingleOp::Vmacc | SingleOp::Vnmsac
                    ) {
                        read_elem_u(state, decoded.vd, i, sew)
                    } else {
                        0
                    };
                    let (res, sat) = eval_single(single, a_u, b_u, vd_u, sew, vxrm, v0_m);
                    sat_acc |= sat;
                    write_elem_u(state, decoded.vd, i, sew, res);
                }
                IntAluOp::Carry(carry) => {
                    let c_in = if decoded.vm {
                        0u128
                    } else {
                        u128::from(mask_bit(state, 0, i))
                    };
                    let a_u = read_elem_u(state, decoded.vs2, i, sew);
                    let b_u =
                        resolve_src1_u(state, decoded.src1, decoded.vs1_or_imm, scalar_raw, i, sew);
                    match carry {
                        CarryOp::Vadc => {
                            let res = a_u.wrapping_add(b_u).wrapping_add(c_in as u64);
                            write_elem_u(state, decoded.vd, i, sew, res & sew_mask(sew));
                        }
                        CarryOp::Vmadc => {
                            let sum = u128::from(a_u) + u128::from(b_u) + c_in;
                            let bit = (sum >> u32::from(sew)) != 0;
                            write_mask_bit(state, decoded.vd, i, bit);
                        }
                        CarryOp::Vsbc => {
                            let res = a_u.wrapping_sub(b_u).wrapping_sub(c_in as u64);
                            write_elem_u(state, decoded.vd, i, sew, res & sew_mask(sew));
                        }
                        CarryOp::Vmsbc => {
                            let bit = u128::from(a_u) < (u128::from(b_u) + c_in);
                            write_mask_bit(state, decoded.vd, i, bit);
                        }
                    }
                }
                IntAluOp::Cmp(cmp) => {
                    if !decoded.vm && !mask_bit(state, 0, i) {
                        continue;
                    }
                    let a_u = read_elem_u(state, decoded.vs2, i, sew);
                    let b_u =
                        resolve_src1_u(state, decoded.src1, decoded.vs1_or_imm, scalar_raw, i, sew);
                    let res = eval_cmp(cmp, a_u, b_u, sew);
                    write_mask_bit(state, decoded.vd, i, res);
                }
                IntAluOp::Narrow(nop) => {
                    if !decoded.vm && !mask_bit(state, 0, i) {
                        continue;
                    }
                    let wsew = sew * 2;
                    let b_u =
                        resolve_src1_u(state, decoded.src1, decoded.vs1_or_imm, scalar_raw, i, sew);
                    let shamt = (b_u & u64::from(wsew - 1)) as u32;
                    let (res, sat) = match nop {
                        NarrowOp::Vnsrl => {
                            (read_elem_u(state, decoded.vs2, i, wsew) >> shamt, false)
                        }
                        NarrowOp::Vnsra => (
                            (read_elem_s(state, decoded.vs2, i, wsew) >> shamt) as u64,
                            false,
                        ),
                        NarrowOp::Vnclipu => {
                            let src = u128::from(read_elem_u(state, decoded.vs2, i, wsew));
                            sat_u(roundoff_u(src, shamt, vxrm), sew)
                        }
                        NarrowOp::Vnclip => {
                            let src = i128::from(read_elem_s(state, decoded.vs2, i, wsew));
                            sat_s(roundoff_s(src, shamt, vxrm), sew)
                        }
                    };
                    sat_acc |= sat;
                    write_elem_u(state, decoded.vd, i, sew, res & sew_mask(sew));
                }
                IntAluOp::Ext { signed, .. } => {
                    if !decoded.vm && !mask_bit(state, 0, i) {
                        continue;
                    }
                    let val = if signed {
                        read_elem_s(state, decoded.vs2, i, decoded.ext_src_sew) as u64
                    } else {
                        read_elem_u(state, decoded.vs2, i, decoded.ext_src_sew)
                    };
                    write_elem_u(state, decoded.vd, i, sew, val & sew_mask(sew));
                }
                IntAluOp::Widen(wop) => {
                    if !decoded.vm && !mask_bit(state, 0, i) {
                        continue;
                    }
                    let wsew = sew * 2;
                    let res = match wop {
                        WidenOp::VwadduVv => {
                            let a = read_elem_u(state, decoded.vs2, i, sew);
                            let b = resolve_src1_u(
                                state,
                                decoded.src1,
                                decoded.vs1_or_imm,
                                scalar_raw,
                                i,
                                sew,
                            );
                            a.wrapping_add(b)
                        }
                        WidenOp::VwaddVv => {
                            let a = read_elem_s(state, decoded.vs2, i, sew);
                            let b = resolve_src1_s(
                                state,
                                decoded.src1,
                                decoded.vs1_or_imm,
                                scalar_raw,
                                i,
                                sew,
                            );
                            a.wrapping_add(b) as u64
                        }
                        WidenOp::VwsubuVv => {
                            let a = read_elem_u(state, decoded.vs2, i, sew);
                            let b = resolve_src1_u(
                                state,
                                decoded.src1,
                                decoded.vs1_or_imm,
                                scalar_raw,
                                i,
                                sew,
                            );
                            a.wrapping_sub(b)
                        }
                        WidenOp::VwsubVv => {
                            let a = read_elem_s(state, decoded.vs2, i, sew);
                            let b = resolve_src1_s(
                                state,
                                decoded.src1,
                                decoded.vs1_or_imm,
                                scalar_raw,
                                i,
                                sew,
                            );
                            a.wrapping_sub(b) as u64
                        }
                        WidenOp::VwadduWv => {
                            let a = read_elem_u(state, decoded.vs2, i, wsew);
                            let b = resolve_src1_u(
                                state,
                                decoded.src1,
                                decoded.vs1_or_imm,
                                scalar_raw,
                                i,
                                sew,
                            );
                            a.wrapping_add(b)
                        }
                        WidenOp::VwaddWv => {
                            let a = read_elem_s(state, decoded.vs2, i, wsew);
                            let b = resolve_src1_s(
                                state,
                                decoded.src1,
                                decoded.vs1_or_imm,
                                scalar_raw,
                                i,
                                sew,
                            );
                            a.wrapping_add(b) as u64
                        }
                        WidenOp::VwsubuWv => {
                            let a = read_elem_u(state, decoded.vs2, i, wsew);
                            let b = resolve_src1_u(
                                state,
                                decoded.src1,
                                decoded.vs1_or_imm,
                                scalar_raw,
                                i,
                                sew,
                            );
                            a.wrapping_sub(b)
                        }
                        WidenOp::VwsubWv => {
                            let a = read_elem_s(state, decoded.vs2, i, wsew);
                            let b = resolve_src1_s(
                                state,
                                decoded.src1,
                                decoded.vs1_or_imm,
                                scalar_raw,
                                i,
                                sew,
                            );
                            a.wrapping_sub(b) as u64
                        }
                        WidenOp::Vwmulu => {
                            let a = read_elem_u(state, decoded.vs2, i, sew);
                            let b = resolve_src1_u(
                                state,
                                decoded.src1,
                                decoded.vs1_or_imm,
                                scalar_raw,
                                i,
                                sew,
                            );
                            a.wrapping_mul(b)
                        }
                        WidenOp::Vwmulsu => {
                            // RVV 1.0 §11.12: `vs2` is signed, `vs1/rs1` is unsigned.
                            let a = read_elem_s(state, decoded.vs2, i, sew);
                            let b = resolve_src1_u(
                                state,
                                decoded.src1,
                                decoded.vs1_or_imm,
                                scalar_raw,
                                i,
                                sew,
                            );
                            (a as i128).wrapping_mul(i128::from(b)) as u64
                        }
                        WidenOp::Vwmul => {
                            let a = read_elem_s(state, decoded.vs2, i, sew);
                            let b = resolve_src1_s(
                                state,
                                decoded.src1,
                                decoded.vs1_or_imm,
                                scalar_raw,
                                i,
                                sew,
                            );
                            a.wrapping_mul(b) as u64
                        }
                        WidenOp::Vwmaccu => {
                            let a = read_elem_u(state, decoded.vs2, i, sew);
                            let b = resolve_src1_u(
                                state,
                                decoded.src1,
                                decoded.vs1_or_imm,
                                scalar_raw,
                                i,
                                sew,
                            );
                            let vd_w = read_elem_u(state, decoded.vd, i, wsew);
                            b.wrapping_mul(a).wrapping_add(vd_w)
                        }
                        WidenOp::Vwmacc => {
                            let a = read_elem_s(state, decoded.vs2, i, sew);
                            let b = resolve_src1_s(
                                state,
                                decoded.src1,
                                decoded.vs1_or_imm,
                                scalar_raw,
                                i,
                                sew,
                            );
                            let vd_w = read_elem_s(state, decoded.vd, i, wsew);
                            b.wrapping_mul(a).wrapping_add(vd_w) as u64
                        }
                        WidenOp::Vwmaccus => {
                            // RVV 1.0 §11.14: `rs1` is unsigned, `vs2` is signed.
                            let a = read_elem_s(state, decoded.vs2, i, sew);
                            let b = resolve_src1_u(
                                state,
                                decoded.src1,
                                decoded.vs1_or_imm,
                                scalar_raw,
                                i,
                                sew,
                            );
                            let vd_w = read_elem_s(state, decoded.vd, i, wsew);
                            (i128::from(b).wrapping_mul(i128::from(a)) + i128::from(vd_w)) as u64
                        }
                        WidenOp::Vwmaccsu => {
                            // RVV 1.0 §11.14: `vs1/rs1` is signed, `vs2` is unsigned.
                            let a = read_elem_u(state, decoded.vs2, i, sew);
                            let b = resolve_src1_s(
                                state,
                                decoded.src1,
                                decoded.vs1_or_imm,
                                scalar_raw,
                                i,
                                sew,
                            );
                            let vd_w = read_elem_s(state, decoded.vd, i, wsew);
                            (i128::from(b).wrapping_mul(i128::from(a)) + i128::from(vd_w)) as u64
                        }
                    };
                    write_elem_u(state, decoded.vd, i, wsew, res & sew_mask(wsew));
                }
            }
        }
    }

    if sat_acc {
        state.set_vxsat(true);
    }
    state.set_vstart(0);

    Ok(ExtensionExecOutcome {
        side_effects: CsrSideEffects {
            vs_status_changed: true,
            ..Default::default()
        },
        in_progress: false,
    })
}
