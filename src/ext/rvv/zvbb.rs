//! Ratified RVV `Zvbb` 1.0 (Vector Basic Bit-Manipulation) instructions (`OP-V = 0x57`).
//!
//! Implements all 10 ratified `Zvbb` instruction families:
//! - `vandn.{vv,vx}`
//! - `vbrev.v`, `vbrev8.v`, `vrev8.v`, `vclz.v`, `vctz.v`, `vcpop.v`
//! - `vrol.{vv,vx}`, `vror.{vv,vx,vi}` (6-bit immediate via `bit 26 || bits[19:15]`)
//! - `vwsll.{vv,vx,vi}` (widening unsigned shift left logical `SEW -> 2*SEW`, `SEW <= 32`)

use crate::ext::{
    CsrSideEffects, EncodingClaim, ExtensionExecError, ExtensionExecOutcome, ExtensionHost,
};

use super::state::RvvState;

const OPCODE_OP_V: u32 = 0x57;

const FUNCT3_OPIVV: u8 = 0b000;
const FUNCT3_OPMVV: u8 = 0b010;
const FUNCT3_OPIVI: u8 = 0b011;
const FUNCT3_OPIVX: u8 = 0b100;

const FUNCT6_VANDN: u8 = 0b000001;
const FUNCT6_VUNARY_BIT: u8 = 0b010010;
const FUNCT6_VROR: u8 = 0b010100;
const FUNCT6_VROL: u8 = 0b010101;
const FUNCT6_VWSLL: u8 = 0b110101;

const VS1_VBREV8: u8 = 0b01000;
const VS1_VREV8: u8 = 0b01001;
const VS1_VBREV: u8 = 0b01010;
const VS1_VCLZ: u8 = 0b01100;
const VS1_VCTZ: u8 = 0b01101;
const VS1_VCPOP: u8 = 0b01110;

/// Returns all `OP-V` encoding claims owned by `Zvbb`.
pub(super) fn encoding_claims() -> Vec<EncodingClaim> {
    let mut claims = Vec::with_capacity(16);

    for (funct6, funct3) in [
        (FUNCT6_VANDN, FUNCT3_OPIVV),
        (FUNCT6_VANDN, FUNCT3_OPIVX),
        (FUNCT6_VROL, FUNCT3_OPIVV),
        (FUNCT6_VROL, FUNCT3_OPIVX),
        (FUNCT6_VROR, FUNCT3_OPIVV),
        (FUNCT6_VROR, FUNCT3_OPIVX),
        (FUNCT6_VWSLL, FUNCT3_OPIVV),
        (FUNCT6_VWSLL, FUNCT3_OPIVX),
        (FUNCT6_VWSLL, FUNCT3_OPIVI),
    ] {
        claims.push(EncodingClaim::new_32(
            0xFC00_707F,
            (u32::from(funct6) << 26) | (u32::from(funct3) << 12) | OPCODE_OP_V,
        ));
    }

    // `vror.vi`: `funct6[5:1] == 0b01010` with `bit 26 == uimm[5]` under `OPIVI`.
    claims.push(EncodingClaim::new_32(
        0xF800_707F,
        (0b01010u32 << 27) | (u32::from(FUNCT3_OPIVI) << 12) | OPCODE_OP_V,
    ));

    // Unary `OPMVV` bit-manipulation (`funct6 = 0b010010`, exact `vs1` selectors).
    for vs1 in [
        VS1_VBREV8, VS1_VREV8, VS1_VBREV, VS1_VCLZ, VS1_VCTZ, VS1_VCPOP,
    ] {
        claims.push(EncodingClaim::new_32(
            0xFC0F_F07F,
            (u32::from(FUNCT6_VUNARY_BIT) << 26)
                | (u32::from(vs1) << 15)
                | (u32::from(FUNCT3_OPMVV) << 12)
                | OPCODE_OP_V,
        ));
    }

    claims
}

/// Returns `true` iff `raw` matches one of `Zvbb`'s exact encoding claims.
#[cfg(test)]
#[inline]
pub(super) fn handles(raw: u32) -> bool {
    if (raw & 0x7F) != OPCODE_OP_V {
        return false;
    }
    let funct6 = ((raw >> 26) & 0x3F) as u8;
    let vs1 = ((raw >> 15) & 0x1F) as u8;
    let funct3 = ((raw >> 12) & 0x7) as u8;
    decode_op(funct6, funct3, vs1).is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZvbbOp {
    Vandn,
    Vbrev8,
    Vrev8,
    Vbrev,
    Vclz,
    Vctz,
    Vcpop,
    Vrol,
    Vror,
    Vwsll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Src1Kind {
    None,
    Vec,
    Scalar,
    Imm(u8),
}

#[inline]
const fn decode_op(funct6: u8, funct3: u8, vs1: u8) -> Option<(ZvbbOp, Src1Kind)> {
    match funct3 {
        FUNCT3_OPIVV => match funct6 {
            FUNCT6_VANDN => Some((ZvbbOp::Vandn, Src1Kind::Vec)),
            FUNCT6_VROR => Some((ZvbbOp::Vror, Src1Kind::Vec)),
            FUNCT6_VROL => Some((ZvbbOp::Vrol, Src1Kind::Vec)),
            FUNCT6_VWSLL => Some((ZvbbOp::Vwsll, Src1Kind::Vec)),
            _ => None,
        },
        FUNCT3_OPIVX => match funct6 {
            FUNCT6_VANDN => Some((ZvbbOp::Vandn, Src1Kind::Scalar)),
            FUNCT6_VROR => Some((ZvbbOp::Vror, Src1Kind::Scalar)),
            FUNCT6_VROL => Some((ZvbbOp::Vrol, Src1Kind::Scalar)),
            FUNCT6_VWSLL => Some((ZvbbOp::Vwsll, Src1Kind::Scalar)),
            _ => None,
        },
        FUNCT3_OPIVI => {
            if (funct6 >> 1) == 0b01010 {
                let uimm6 = ((funct6 & 1) << 5) | vs1;
                Some((ZvbbOp::Vror, Src1Kind::Imm(uimm6)))
            } else if funct6 == FUNCT6_VWSLL {
                Some((ZvbbOp::Vwsll, Src1Kind::Imm(vs1)))
            } else {
                None
            }
        }
        FUNCT3_OPMVV if funct6 == FUNCT6_VUNARY_BIT => {
            let op = match vs1 {
                VS1_VBREV8 => ZvbbOp::Vbrev8,
                VS1_VREV8 => ZvbbOp::Vrev8,
                VS1_VBREV => ZvbbOp::Vbrev,
                VS1_VCLZ => ZvbbOp::Vclz,
                VS1_VCTZ => ZvbbOp::Vctz,
                VS1_VCPOP => ZvbbOp::Vcpop,
                _ => return None,
            };
            Some((op, Src1Kind::None))
        }
        _ => None,
    }
}

#[derive(Debug, Clone, Copy)]
struct DecodedZvbb {
    op: ZvbbOp,
    src1: Src1Kind,
    vm: bool,
    vd: u8,
    vs1: u8,
    vs2: u8,
    sew_bits: u16,
    base_span: u8,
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

fn decode_and_validate(raw: u32, state: &RvvState) -> Result<DecodedZvbb, ExtensionExecError> {
    let funct6 = ((raw >> 26) & 0x3F) as u8;
    let vm = ((raw >> 25) & 1) != 0;
    let vs2 = ((raw >> 20) & 0x1F) as u8;
    let vs1 = ((raw >> 15) & 0x1F) as u8;
    let funct3 = ((raw >> 12) & 0x7) as u8;
    let vd = ((raw >> 7) & 0x1F) as u8;

    let Some((op, src1)) = decode_op(funct6, funct3, vs1) else {
        return Err(ExtensionExecError::illegal_instruction());
    };

    let (Some(sew_bits), Some(lmul_8)) = (state.sew_bits(), state.lmul_eighths()) else {
        return Err(ExtensionExecError::illegal_instruction());
    };

    if !vm && vd == 0 {
        return Err(ExtensionExecError::illegal_instruction());
    }

    let base_span = span_from_emul8(lmul_8);
    let is_vec_src1 = src1 == Src1Kind::Vec;

    let mut sources: [(u8, u8, u16); 3] = [(0, 0, 0); 3];
    let mut num_sources = 0usize;
    if !vm {
        sources[num_sources] = (0, 1, 1);
        num_sources += 1;
    }

    if op == ZvbbOp::Vwsll {
        if sew_bits > 32 || lmul_8 > 32 {
            return Err(ExtensionExecError::illegal_instruction());
        }
        let wide_span = span_from_emul8(lmul_8 * 2);
        if !vd.is_multiple_of(wide_span)
            || !vs2.is_multiple_of(base_span)
            || (is_vec_src1 && !vs1.is_multiple_of(base_span))
        {
            return Err(ExtensionExecError::illegal_instruction());
        }
        // RVV 1.0 §5.2: widening `vd` cannot overlap narrow source unless `EMUL_src >= 1`
        // and the narrow source occupies the highest-numbered part of `vd`.
        if ranges_overlap(vd, wide_span, vs2, base_span)
            && !(lmul_8 >= 8 && (vd + wide_span) == (vs2 + base_span))
        {
            return Err(ExtensionExecError::illegal_instruction());
        }
        if is_vec_src1
            && ranges_overlap(vd, wide_span, vs1, base_span)
            && !(lmul_8 >= 8 && (vd + wide_span) == (vs1 + base_span))
        {
            return Err(ExtensionExecError::illegal_instruction());
        }
    } else {
        if !vd.is_multiple_of(base_span)
            || !vs2.is_multiple_of(base_span)
            || (is_vec_src1 && !vs1.is_multiple_of(base_span))
        {
            return Err(ExtensionExecError::illegal_instruction());
        }
    }

    sources[num_sources] = (vs2, base_span, sew_bits);
    num_sources += 1;
    if is_vec_src1 {
        sources[num_sources] = (vs1, base_span, sew_bits);
        num_sources += 1;
    }
    validate_source_eew_overlaps(&sources[..num_sources])?;

    Ok(DecodedZvbb {
        op,
        src1,
        vm,
        vd,
        vs1,
        vs2,
        sew_bits,
        base_span,
    })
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
fn mask_bit(bytes: &[u8], idx: usize) -> bool {
    ((bytes[idx / 8] >> (idx % 8)) & 1) != 0
}

#[inline]
fn read_elem_from_slice(buf: &[u8], elem: usize, sew_bits: u16) -> u64 {
    let width = usize::from(sew_bits / 8);
    let off = elem * width;
    match width {
        1 => u64::from(buf[off]),
        2 => u64::from(u16::from_le_bytes(buf[off..off + 2].try_into().unwrap())),
        4 => u64::from(u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())),
        8 => u64::from_le_bytes(buf[off..off + 8].try_into().unwrap()),
        _ => unreachable!("validated SEW"),
    }
}

#[inline]
fn write_elem_u(state: &mut RvvState, reg: u8, elem: usize, sew_bits: u16, val: u64) {
    match sew_bits {
        8 => state.write_elem_u8(reg, elem, val as u8),
        16 => state.write_elem_u16(reg, elem, val as u16),
        32 => state.write_elem_u32(reg, elem, val as u32),
        64 => state.write_elem_u64(reg, elem, val),
        _ => unreachable!("validated SEW"),
    }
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
const fn eval_bit_rev_bytes(val: u64, sew: u16) -> u64 {
    let nbytes = sew / 8;
    let mut out = 0u64;
    let mut b = 0u16;
    while b < nbytes {
        let shift = (b as u32) * 8;
        let rev = ((val >> shift) as u8).reverse_bits();
        out |= (rev as u64) << shift;
        b += 1;
    }
    out
}

#[inline]
const fn eval_zvbb_elem(op: ZvbbOp, a: u64, b: u64, sew: u16) -> u64 {
    match op {
        ZvbbOp::Vandn => (a & !b) & sew_mask(sew),
        ZvbbOp::Vbrev8 => eval_bit_rev_bytes(a, sew),
        ZvbbOp::Vrev8 => match sew {
            8 => a & 0xFF,
            16 => (a as u16).swap_bytes() as u64,
            32 => (a as u32).swap_bytes() as u64,
            64 => a.swap_bytes(),
            _ => unreachable!(),
        },
        ZvbbOp::Vbrev => match sew {
            8 => (a as u8).reverse_bits() as u64,
            16 => (a as u16).reverse_bits() as u64,
            32 => (a as u32).reverse_bits() as u64,
            64 => a.reverse_bits(),
            _ => unreachable!(),
        },
        ZvbbOp::Vclz => match sew {
            8 => (a as u8).leading_zeros() as u64,
            16 => (a as u16).leading_zeros() as u64,
            32 => (a as u32).leading_zeros() as u64,
            64 => a.leading_zeros() as u64,
            _ => unreachable!(),
        },
        ZvbbOp::Vctz => match sew {
            8 => (a as u8).trailing_zeros() as u64,
            16 => (a as u16).trailing_zeros() as u64,
            32 => (a as u32).trailing_zeros() as u64,
            64 => a.trailing_zeros() as u64,
            _ => unreachable!(),
        },
        ZvbbOp::Vcpop => (a & sew_mask(sew)).count_ones() as u64,
        ZvbbOp::Vrol => {
            let shamt = (b & ((sew as u64) - 1)) as u32;
            match sew {
                8 => (a as u8).rotate_left(shamt) as u64,
                16 => (a as u16).rotate_left(shamt) as u64,
                32 => (a as u32).rotate_left(shamt) as u64,
                64 => a.rotate_left(shamt),
                _ => unreachable!(),
            }
        }
        ZvbbOp::Vror => {
            let shamt = (b & ((sew as u64) - 1)) as u32;
            match sew {
                8 => (a as u8).rotate_right(shamt) as u64,
                16 => (a as u16).rotate_right(shamt) as u64,
                32 => (a as u32).rotate_right(shamt) as u64,
                64 => a.rotate_right(shamt),
                _ => unreachable!(),
            }
        }
        ZvbbOp::Vwsll => {
            let wsew = sew * 2;
            let shamt = (b & ((wsew as u64) - 1)) as u32;
            a.wrapping_shl(shamt) & sew_mask(wsew)
        }
    }
}

/// Executes one ratified `Zvbb` instruction inside the Hart's extension boundary.
pub(super) fn execute_zvbb(
    raw: u32,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let dec = {
        let state = host
            .state()
            .as_any()
            .downcast_ref::<RvvState>()
            .ok_or_else(|| {
                ExtensionExecError::SimulatorFailure("missing RvvState for RVV extension".into())
            })?;
        decode_and_validate(raw, state)?
    };

    let scalar_raw = if dec.src1 == Src1Kind::Scalar {
        host.read_gpr(dec.vs1)
    } else {
        0
    };

    let state = host
        .state_mut()
        .as_any_mut()
        .downcast_mut::<RvvState>()
        .ok_or_else(|| {
            ExtensionExecError::SimulatorFailure("missing RvvState for RVV extension".into())
        })?;

    let vl = state.vl() as usize;
    let vstart = state.vstart() as usize;

    if vstart < vl {
        let v0_snap = (!dec.vm).then(|| state.vreg(0).to_vec());
        let vs2_snap = snapshot_reg_group(state, dec.vs2, dec.base_span);
        let vs1_snap =
            (dec.src1 == Src1Kind::Vec).then(|| snapshot_reg_group(state, dec.vs1, dec.base_span));
        let dst_sew = if dec.op == ZvbbOp::Vwsll {
            dec.sew_bits * 2
        } else {
            dec.sew_bits
        };

        for i in vstart..vl {
            if v0_snap.as_ref().is_some_and(|m| !mask_bit(m, i)) {
                continue;
            }
            let a = read_elem_from_slice(&vs2_snap, i, dec.sew_bits);
            let b = match dec.src1 {
                Src1Kind::None => 0,
                Src1Kind::Vec => read_elem_from_slice(vs1_snap.as_ref().unwrap(), i, dec.sew_bits),
                Src1Kind::Scalar => scalar_raw,
                Src1Kind::Imm(imm) => u64::from(imm),
            };
            let res = eval_zvbb_elem(dec.op, a, b, dec.sew_bits);
            write_elem_u(state, dec.vd, i, dst_sew, res);
        }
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
            .chain(super::super::fp::encoding_claims())
            .collect();

        for funct3 in 0u32..8 {
            for funct6 in 0u32..64 {
                for vm in 0u32..2 {
                    for vs1 in 0u32..32 {
                        let raw = (funct6 << 26)
                            | (vm << 25)
                            | (4 << 20)
                            | (vs1 << 15)
                            | (funct3 << 12)
                            | (2 << 7)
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
                                "zvbb claim overlaps existing RVV claim for raw={raw:#010x}"
                            );
                        }
                    }
                }
            }
        }
    }
}
