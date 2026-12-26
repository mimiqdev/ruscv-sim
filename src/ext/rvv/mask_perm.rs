//! RVV 1.0 mask logical/manipulation (§15), integer reductions (§14), scalar-vector moves
//! (§16.1), whole-register moves (§16.6), slides (§16.3), gathers (§16.4), and compress (§16.5).

use crate::ext::{
    CsrSideEffects, EncodingClaim, ExtensionExecError, ExtensionExecOutcome, ExtensionHost,
};

use super::state::RvvState;

const OPCODE_OPV: u32 = 0x57;

const FUNCT3_OPIVV: u8 = 0b000;
const FUNCT3_OPMVV: u8 = 0b010;
const FUNCT3_OPIVI: u8 = 0b011;
const FUNCT3_OPIVX: u8 = 0b100;
const FUNCT3_OPMVX: u8 = 0b110;

const FUNCT6_VREDSUM: u8 = 0x00;
const FUNCT6_VREDAND: u8 = 0x01;
const FUNCT6_VREDOR: u8 = 0x02;
const FUNCT6_VREDXOR: u8 = 0x03;
const FUNCT6_VREDMINU: u8 = 0x04;
const FUNCT6_VREDMIN: u8 = 0x05;
const FUNCT6_VREDMAXU: u8 = 0x06;
const FUNCT6_VREDMAX: u8 = 0x07;

const FUNCT6_VRGATHER: u8 = 0x0C;
const FUNCT6_VSLIDEUP_OR_EI16: u8 = 0x0E;
const FUNCT6_VSLIDEDOWN: u8 = 0x0F;
const FUNCT6_VWXUNARY0: u8 = 0x10;
const FUNCT6_VMUNARY0: u8 = 0x14;
const FUNCT6_VCOMPRESS: u8 = 0x17;
const FUNCT6_VMANDN: u8 = 0x18;
const FUNCT6_VMAND: u8 = 0x19;
const FUNCT6_VMOR: u8 = 0x1A;
const FUNCT6_VMXOR: u8 = 0x1B;
const FUNCT6_VMORN: u8 = 0x1C;
const FUNCT6_VMNAND: u8 = 0x1D;
const FUNCT6_VMNOR: u8 = 0x1E;
const FUNCT6_VMXNOR: u8 = 0x1F;
const FUNCT6_VMVNR: u8 = 0x27;
const FUNCT6_VWREDSUMU: u8 = 0x30;
const FUNCT6_VWREDSUM: u8 = 0x31;

/// Returns all RVV 1.0 encoding claims handled by this module.
///
/// Every claim is disjoint from `vsetvl*` (`funct3 = 0b111`) and from RVV integer/fixed-point ALU.
pub(super) fn encoding_claims() -> Vec<EncodingClaim> {
    let mut claims = Vec::with_capacity(38);

    // Mask-register logical (`OPMVV`, funct6 = 0x18..=0x1F, vm = 1).
    for funct6 in FUNCT6_VMANDN..=FUNCT6_VMXNOR {
        claims.push(claim_funct6_vm1_funct3(funct6, FUNCT3_OPMVV));
    }

    // Single-width integer reductions (`OPMVV`, funct6 = 0x00..=0x07).
    for funct6 in FUNCT6_VREDSUM..=FUNCT6_VREDMAX {
        claims.push(claim_funct6_funct3(funct6, FUNCT3_OPMVV));
    }

    // Widening integer reductions (`OPIVV`, funct6 = 0x30..=0x31).
    claims.push(claim_funct6_funct3(FUNCT6_VWREDSUMU, FUNCT3_OPIVV));
    claims.push(claim_funct6_funct3(FUNCT6_VWREDSUM, FUNCT3_OPIVV));

    // `vmv.x.s` (`OPMVV`, funct6 = 0x10, vm = 1, vs1 = 0).
    claims.push(claim_funct6_vm1_vs1_funct3(
        FUNCT6_VWXUNARY0,
        0b00000,
        FUNCT3_OPMVV,
    ));
    // `vcpop.m`, `vfirst.m` (`OPMVV`, funct6 = 0x10, vs1 in {0x10, 0x11}).
    for vs1 in [0b10000u8, 0b10001] {
        claims.push(claim_funct6_vs1_funct3(FUNCT6_VWXUNARY0, vs1, FUNCT3_OPMVV));
    }

    // `vmv.s.x` (`OPMVX`, funct6 = 0x10, vm = 1, vs2 = 0).
    claims.push(EncodingClaim::new_32(
        0xFFF0_707F,
        (u32::from(FUNCT6_VWXUNARY0) << 26)
            | (1 << 25)
            | (u32::from(FUNCT3_OPMVX) << 12)
            | OPCODE_OPV,
    ));

    // `vmsbf.m`, `vmsof.m`, `vmsif.m`, `viota.m` (`OPMVV`, funct6 = 0x14, vs1 in {1,2,3,0x10}).
    for vs1 in [0b00001u8, 0b00010, 0b00011, 0b10000] {
        claims.push(claim_funct6_vs1_funct3(FUNCT6_VMUNARY0, vs1, FUNCT3_OPMVV));
    }
    // `vid.v` (`OPMVV`, funct6 = 0x14, vs2 = 0, vs1 = 0x11).
    claims.push(EncodingClaim::new_32(
        0xFDFF_F07F,
        (u32::from(FUNCT6_VMUNARY0) << 26)
            | (0b10001u32 << 15)
            | (u32::from(FUNCT3_OPMVV) << 12)
            | OPCODE_OPV,
    ));

    // Whole-register moves `vmv{1,2,4,8}r.v` (`OPIVI`, funct6 = 0x27, vm = 1, simm5 in {0,1,3,7}).
    for simm5 in [0u8, 1, 3, 7] {
        claims.push(claim_funct6_vm1_vs1_funct3(
            FUNCT6_VMVNR,
            simm5,
            FUNCT3_OPIVI,
        ));
    }

    // Slides (`vslideup`, `vslidedown`, `vslide1up`, `vslide1down`).
    claims.push(claim_funct6_funct3(FUNCT6_VSLIDEUP_OR_EI16, FUNCT3_OPIVX));
    claims.push(claim_funct6_funct3(FUNCT6_VSLIDEUP_OR_EI16, FUNCT3_OPIVI));
    claims.push(claim_funct6_funct3(FUNCT6_VSLIDEDOWN, FUNCT3_OPIVX));
    claims.push(claim_funct6_funct3(FUNCT6_VSLIDEDOWN, FUNCT3_OPIVI));
    claims.push(claim_funct6_funct3(FUNCT6_VSLIDEUP_OR_EI16, FUNCT3_OPMVX));
    claims.push(claim_funct6_funct3(FUNCT6_VSLIDEDOWN, FUNCT3_OPMVX));

    // Gathers (`vrgather.{vv,vx,vi}`, `vrgatherei16.vv`).
    claims.push(claim_funct6_funct3(FUNCT6_VRGATHER, FUNCT3_OPIVV));
    claims.push(claim_funct6_funct3(FUNCT6_VRGATHER, FUNCT3_OPIVX));
    claims.push(claim_funct6_funct3(FUNCT6_VRGATHER, FUNCT3_OPIVI));
    claims.push(claim_funct6_funct3(FUNCT6_VSLIDEUP_OR_EI16, FUNCT3_OPIVV));

    // Compress (`vcompress.vm`, vm = 1).
    claims.push(claim_funct6_vm1_funct3(FUNCT6_VCOMPRESS, FUNCT3_OPMVV));

    claims
}

#[inline]
const fn claim_funct6_funct3(funct6: u8, funct3: u8) -> EncodingClaim {
    EncodingClaim::new_32(
        0xFC00_707F,
        ((funct6 as u32) << 26) | ((funct3 as u32) << 12) | OPCODE_OPV,
    )
}

#[inline]
const fn claim_funct6_vm1_funct3(funct6: u8, funct3: u8) -> EncodingClaim {
    EncodingClaim::new_32(
        0xFE00_707F,
        ((funct6 as u32) << 26) | (1 << 25) | ((funct3 as u32) << 12) | OPCODE_OPV,
    )
}

#[inline]
const fn claim_funct6_vs1_funct3(funct6: u8, vs1: u8, funct3: u8) -> EncodingClaim {
    EncodingClaim::new_32(
        0xFC0F_F07F,
        ((funct6 as u32) << 26) | ((vs1 as u32) << 15) | ((funct3 as u32) << 12) | OPCODE_OPV,
    )
}

#[inline]
const fn claim_funct6_vm1_vs1_funct3(funct6: u8, vs1: u8, funct3: u8) -> EncodingClaim {
    EncodingClaim::new_32(
        0xFE0F_F07F,
        ((funct6 as u32) << 26)
            | (1 << 25)
            | ((vs1 as u32) << 15)
            | ((funct3 as u32) << 12)
            | OPCODE_OPV,
    )
}

#[derive(Debug, Clone, Copy)]
struct DecodedOpv {
    funct6: u8,
    vm: bool,
    vs2: u8,
    vs1: u8,
    funct3: u8,
    vd: u8,
}

impl DecodedOpv {
    #[inline]
    const fn parse(raw: u32) -> Self {
        Self {
            funct6: ((raw >> 26) & 0x3F) as u8,
            vm: ((raw >> 25) & 1) != 0,
            vs2: ((raw >> 20) & 0x1F) as u8,
            vs1: ((raw >> 15) & 0x1F) as u8,
            funct3: ((raw >> 12) & 0x07) as u8,
            vd: ((raw >> 7) & 0x1F) as u8,
        }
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

/// Computes `EMUL * 8 = (eew_bits / sew_bits) * lmul_eighths` when `1/8 <= EMUL <= 8`.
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

#[inline]
fn rvv_state(host: &dyn ExtensionHost) -> Result<&RvvState, ExtensionExecError> {
    host.state()
        .as_any()
        .downcast_ref::<RvvState>()
        .ok_or_else(|| ExtensionExecError::SimulatorFailure("missing RvvState for RVV".into()))
}

#[inline]
fn rvv_state_mut(host: &mut dyn ExtensionHost) -> Result<&mut RvvState, ExtensionExecError> {
    host.state_mut()
        .as_any_mut()
        .downcast_mut::<RvvState>()
        .ok_or_else(|| ExtensionExecError::SimulatorFailure("missing RvvState for RVV".into()))
}

#[inline]
fn require_valid_vtype(state: &RvvState) -> Result<(u16, u8, u64), ExtensionExecError> {
    match (state.sew_bits(), state.lmul_eighths(), state.vlmax()) {
        (Some(sew), Some(lmul_8), Some(vlmax)) => Ok((sew, lmul_8, vlmax)),
        _ => Err(ExtensionExecError::illegal_instruction()),
    }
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

#[inline]
fn read_elem_sew(state: &RvvState, base_reg: u8, elem: usize, sew_bits: u16) -> u64 {
    match sew_bits {
        8 => u64::from(state.read_elem_u8(base_reg, elem)),
        16 => u64::from(state.read_elem_u16(base_reg, elem)),
        32 => u64::from(state.read_elem_u32(base_reg, elem)),
        64 => state.read_elem_u64(base_reg, elem),
        _ => unreachable!("validated SEW"),
    }
}

#[inline]
fn write_elem_sew(state: &mut RvvState, base_reg: u8, elem: usize, sew_bits: u16, val: u64) {
    match sew_bits {
        8 => state.write_elem_u8(base_reg, elem, val as u8),
        16 => state.write_elem_u16(base_reg, elem, val as u16),
        32 => state.write_elem_u32(base_reg, elem, val as u32),
        64 => state.write_elem_u64(base_reg, elem, val),
        _ => unreachable!("validated SEW"),
    }
}

#[inline]
fn sign_extend_sew(val: u64, sew_bits: u16) -> i64 {
    match sew_bits {
        8 => (val as u8 as i8) as i64,
        16 => (val as u16 as i16) as i64,
        32 => (val as u32 as i32) as i64,
        64 => val as i64,
        _ => unreachable!("validated SEW"),
    }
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

fn snapshot_reg_group(state: &RvvState, base_reg: u8, span: u8) -> Vec<u8> {
    let vlenb = state.vlenb() as usize;
    let mut out = Vec::with_capacity(usize::from(span) * vlenb);
    for r in 0..span {
        out.extend_from_slice(state.vreg(base_reg + r));
    }
    out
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

/// Executes one RVV 1.0 mask, reduction, scalar-vector/whole-reg move, slide, gather, or compress instruction.
pub(super) fn execute_mask_perm(
    raw: u32,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    if (raw & 0x7F) != OPCODE_OPV {
        return Err(ExtensionExecError::illegal_instruction());
    }
    let op = DecodedOpv::parse(raw);

    match op.funct3 {
        FUNCT3_OPIVV => match op.funct6 {
            FUNCT6_VWREDSUMU | FUNCT6_VWREDSUM => exec_widening_reduction(op, host),
            FUNCT6_VRGATHER => exec_gather_vv(op, host),
            FUNCT6_VSLIDEUP_OR_EI16 => exec_gather_ei16(op, host),
            _ => Err(ExtensionExecError::illegal_instruction()),
        },
        FUNCT3_OPMVV => match op.funct6 {
            FUNCT6_VMANDN..=FUNCT6_VMXNOR => exec_mask_logical(op, host),
            FUNCT6_VREDSUM..=FUNCT6_VREDMAX => exec_single_reduction(op, host),
            FUNCT6_VWXUNARY0 => match op.vs1 {
                0b00000 => exec_vmv_x_s(op, host),
                0b10000 | 0b10001 => exec_mask_pop_first(op, host),
                _ => Err(ExtensionExecError::illegal_instruction()),
            },
            FUNCT6_VMUNARY0 => match op.vs1 {
                0b00001..=0b00011 => exec_mask_first_set(op, host),
                0b10000 => exec_viota(op, host),
                0b10001 => exec_vid(op, host),
                _ => Err(ExtensionExecError::illegal_instruction()),
            },
            FUNCT6_VCOMPRESS => exec_vcompress(op, host),
            _ => Err(ExtensionExecError::illegal_instruction()),
        },
        FUNCT3_OPIVI => match op.funct6 {
            FUNCT6_VMVNR => exec_whole_reg_move(op, host),
            FUNCT6_VSLIDEUP_OR_EI16 => exec_slideup(op, u64::from(op.vs1), host),
            FUNCT6_VSLIDEDOWN => exec_slidedown(op, u64::from(op.vs1), host),
            FUNCT6_VRGATHER => exec_gather_scalar(op, u64::from(op.vs1), host),
            _ => Err(ExtensionExecError::illegal_instruction()),
        },
        FUNCT3_OPIVX => {
            let scalar = host.read_gpr(op.vs1);
            match op.funct6 {
                FUNCT6_VSLIDEUP_OR_EI16 => exec_slideup(op, scalar, host),
                FUNCT6_VSLIDEDOWN => exec_slidedown(op, scalar, host),
                FUNCT6_VRGATHER => exec_gather_scalar(op, scalar, host),
                _ => Err(ExtensionExecError::illegal_instruction()),
            }
        }
        FUNCT3_OPMVX => {
            let scalar = host.read_gpr(op.vs1);
            match op.funct6 {
                FUNCT6_VWXUNARY0 => exec_vmv_s_x(op, scalar, host),
                FUNCT6_VSLIDEUP_OR_EI16 => exec_slide1up(op, scalar, host),
                FUNCT6_VSLIDEDOWN => exec_slide1down(op, scalar, host),
                _ => Err(ExtensionExecError::illegal_instruction()),
            }
        }
        _ => Err(ExtensionExecError::illegal_instruction()),
    }
}

fn exec_mask_logical(
    op: DecodedOpv,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    if !op.vm {
        return Err(ExtensionExecError::illegal_instruction());
    }
    let state = rvv_state_mut(host)?;
    let _ = require_valid_vtype(state)?;
    let vl = state.vl() as usize;
    let vstart = state.vstart() as usize;

    if vstart < vl {
        let vs2_snap = state.vreg(op.vs2).to_vec();
        let vs1_snap = state.vreg(op.vs1).to_vec();
        let vd_bytes = state.vreg_mut(op.vd);
        for i in vstart..vl {
            let a = mask_bit(&vs2_snap, i);
            let b = mask_bit(&vs1_snap, i);
            let res = match op.funct6 {
                FUNCT6_VMANDN => a && !b,
                FUNCT6_VMAND => a && b,
                FUNCT6_VMOR => a || b,
                FUNCT6_VMXOR => a ^ b,
                FUNCT6_VMORN => a || !b,
                FUNCT6_VMNAND => !(a && b),
                FUNCT6_VMNOR => !(a || b),
                FUNCT6_VMXNOR => !(a ^ b),
                _ => unreachable!("mask logical funct6"),
            };
            set_mask_bit(vd_bytes, i, res);
        }
    }
    state.set_vstart(0);
    ok_outcome(true)
}

fn exec_mask_pop_first(
    op: DecodedOpv,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let result = {
        let state = rvv_state(host)?;
        let _ = require_valid_vtype(state)?;
        if state.vstart() != 0 {
            return Err(ExtensionExecError::illegal_instruction());
        }
        let vl = state.vl() as usize;
        let vs2 = state.vreg(op.vs2);
        let v0 = (!op.vm).then(|| state.vreg(0));

        if op.vs1 == 0b10000 {
            let mut count = 0u64;
            for i in 0..vl {
                if v0.is_none_or(|m| mask_bit(m, i)) && mask_bit(vs2, i) {
                    count += 1;
                }
            }
            count
        } else {
            let mut found = u64::MAX;
            for i in 0..vl {
                if v0.is_none_or(|m| mask_bit(m, i)) && mask_bit(vs2, i) {
                    found = i as u64;
                    break;
                }
            }
            found
        }
    };
    host.write_gpr(op.vd, result);
    ok_outcome(false)
}

fn exec_mask_first_set(
    op: DecodedOpv,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let state = rvv_state_mut(host)?;
    let _ = require_valid_vtype(state)?;
    if state.vstart() != 0 || op.vd == op.vs2 || (!op.vm && op.vd == 0) {
        return Err(ExtensionExecError::illegal_instruction());
    }
    let vl = state.vl() as usize;
    let vs2_snap = state.vreg(op.vs2).to_vec();
    let v0_snap = (!op.vm).then(|| state.vreg(0).to_vec());
    let vd_bytes = state.vreg_mut(op.vd);

    let mut seen_first = false;
    for i in 0..vl {
        if let Some(m) = &v0_snap {
            if !mask_bit(m, i) {
                continue;
            }
        }
        let bit_in = mask_bit(&vs2_snap, i);
        let bit_out = match op.vs1 {
            0b00001 => {
                // vmsbf.m: 1 strictly before first active set bit
                if !seen_first {
                    if bit_in {
                        seen_first = true;
                        false
                    } else {
                        true
                    }
                } else {
                    false
                }
            }
            0b00010 => {
                // vmsof.m: 1 only at first active set bit
                if !seen_first && bit_in {
                    seen_first = true;
                    true
                } else {
                    false
                }
            }
            0b00011 => {
                // vmsif.m: 1 up to and including first active set bit
                if !seen_first {
                    if bit_in {
                        seen_first = true;
                    }
                    true
                } else {
                    false
                }
            }
            _ => unreachable!("vmunary0 first-set vs1"),
        };
        set_mask_bit(vd_bytes, i, bit_out);
    }
    ok_outcome(true)
}

fn exec_viota(
    op: DecodedOpv,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let state = rvv_state_mut(host)?;
    let (sew_bits, lmul_8, _) = require_valid_vtype(state)?;
    let reg_span = (lmul_8 / 8).max(1);
    if state.vstart() != 0
        || !op.vd.is_multiple_of(reg_span)
        || ranges_overlap(op.vd, reg_span, op.vs2, 1)
        || (!op.vm && op.vd == 0)
    {
        return Err(ExtensionExecError::illegal_instruction());
    }

    let vl = state.vl() as usize;
    let vs2_snap = state.vreg(op.vs2).to_vec();
    let v0_snap = (!op.vm).then(|| state.vreg(0).to_vec());

    let mut prefix_sum = 0u64;
    for i in 0..vl {
        if let Some(m) = &v0_snap {
            if !mask_bit(m, i) {
                continue;
            }
        }
        write_elem_sew(state, op.vd, i, sew_bits, prefix_sum);
        if mask_bit(&vs2_snap, i) {
            prefix_sum += 1;
        }
    }
    ok_outcome(true)
}

fn exec_vid(
    op: DecodedOpv,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    if op.vs2 != 0 {
        return Err(ExtensionExecError::illegal_instruction());
    }
    let state = rvv_state_mut(host)?;
    let (sew_bits, lmul_8, _) = require_valid_vtype(state)?;
    let reg_span = (lmul_8 / 8).max(1);
    if !op.vd.is_multiple_of(reg_span) || (!op.vm && op.vd == 0) {
        return Err(ExtensionExecError::illegal_instruction());
    }

    let vl = state.vl() as usize;
    let vstart = state.vstart() as usize;
    if vstart < vl {
        let v0_snap = (!op.vm).then(|| state.vreg(0).to_vec());
        for i in vstart..vl {
            if let Some(m) = &v0_snap {
                if !mask_bit(m, i) {
                    continue;
                }
            }
            write_elem_sew(state, op.vd, i, sew_bits, i as u64);
        }
    }
    state.set_vstart(0);
    ok_outcome(true)
}

fn exec_single_reduction(
    op: DecodedOpv,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let state = rvv_state_mut(host)?;
    let (sew_bits, lmul_8, _) = require_valid_vtype(state)?;
    let src_span = (lmul_8 / 8).max(1);
    // Reductions require vstart == 0 and aligned vs2; vd/vs1 hold scalar element 0 (EMUL=1),
    // and RVV 1.0 §5.3 explicitly permits vd == 0 even when masked.
    if state.vstart() != 0 || !op.vs2.is_multiple_of(src_span) {
        return Err(ExtensionExecError::illegal_instruction());
    }
    let mut sources = [(0u8, 0u8, 0u16); 3];
    let mut n = 0usize;
    if !op.vm {
        sources[n] = (0, 1, 1);
        n += 1;
    }
    sources[n] = (op.vs2, src_span, sew_bits);
    n += 1;
    sources[n] = (op.vs1, 1, sew_bits);
    n += 1;
    validate_source_eew_overlaps(&sources[..n])?;

    let vl = state.vl() as usize;
    if vl == 0 {
        return ok_outcome(false);
    }

    let mut acc = read_elem_sew(state, op.vs1, 0, sew_bits);
    let v0 = (!op.vm).then(|| state.vreg(0));
    for i in 0..vl {
        if v0.is_some_and(|m| !mask_bit(m, i)) {
            continue;
        }
        let elem = read_elem_sew(state, op.vs2, i, sew_bits);
        acc = match op.funct6 {
            FUNCT6_VREDSUM => acc.wrapping_add(elem),
            FUNCT6_VREDAND => acc & elem,
            FUNCT6_VREDOR => acc | elem,
            FUNCT6_VREDXOR => acc ^ elem,
            FUNCT6_VREDMINU => acc.min(elem),
            FUNCT6_VREDMIN => {
                let a = sign_extend_sew(acc, sew_bits);
                let b = sign_extend_sew(elem, sew_bits);
                a.min(b) as u64
            }
            FUNCT6_VREDMAXU => acc.max(elem),
            FUNCT6_VREDMAX => {
                let a = sign_extend_sew(acc, sew_bits);
                let b = sign_extend_sew(elem, sew_bits);
                a.max(b) as u64
            }
            _ => unreachable!("single-width reduction funct6"),
        };
    }

    write_elem_sew(state, op.vd, 0, sew_bits, acc);
    ok_outcome(true)
}

fn exec_widening_reduction(
    op: DecodedOpv,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let state = rvv_state_mut(host)?;
    let (sew_bits, lmul_8, _) = require_valid_vtype(state)?;
    let src_span = (lmul_8 / 8).max(1);
    if state.vstart() != 0 || sew_bits > 32 || !op.vs2.is_multiple_of(src_span) {
        return Err(ExtensionExecError::illegal_instruction());
    }
    let wide_sew = sew_bits * 2;
    let mut sources = [(0u8, 0u8, 0u16); 3];
    let mut n = 0usize;
    if !op.vm {
        sources[n] = (0, 1, 1);
        n += 1;
    }
    sources[n] = (op.vs2, src_span, sew_bits);
    n += 1;
    sources[n] = (op.vs1, 1, wide_sew);
    n += 1;
    validate_source_eew_overlaps(&sources[..n])?;

    let vl = state.vl() as usize;
    if vl == 0 {
        return ok_outcome(false);
    }

    let is_signed = op.funct6 == FUNCT6_VWREDSUM;
    let mut acc = read_elem_sew(state, op.vs1, 0, wide_sew);
    let v0 = (!op.vm).then(|| state.vreg(0));

    for i in 0..vl {
        if v0.is_some_and(|m| !mask_bit(m, i)) {
            continue;
        }
        let raw_elem = read_elem_sew(state, op.vs2, i, sew_bits);
        let wide_elem = if is_signed {
            sign_extend_sew(raw_elem, sew_bits) as u64
        } else {
            raw_elem
        };
        acc = acc.wrapping_add(wide_elem);
    }

    write_elem_sew(state, op.vd, 0, wide_sew, acc);
    ok_outcome(true)
}

fn exec_vmv_x_s(
    op: DecodedOpv,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    if !op.vm {
        return Err(ExtensionExecError::illegal_instruction());
    }
    let (sext_val, vstart_nonzero) = {
        let state = rvv_state_mut(host)?;
        let (sew_bits, _, _) = require_valid_vtype(state)?;
        let raw_elem = read_elem_sew(state, op.vs2, 0, sew_bits);
        let sext = sign_extend_sew(raw_elem, sew_bits) as u64;
        let vstart_nonzero = state.vstart() != 0;
        state.set_vstart(0);
        (sext, vstart_nonzero)
    };
    host.write_gpr(op.vd, sext_val);
    ok_outcome(vstart_nonzero)
}

fn exec_vmv_s_x(
    op: DecodedOpv,
    scalar: u64,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    if !op.vm || op.vs2 != 0 {
        return Err(ExtensionExecError::illegal_instruction());
    }
    let state = rvv_state_mut(host)?;
    let (sew_bits, _, _) = require_valid_vtype(state)?;
    let vstart_in = state.vstart();
    let wrote_elem = vstart_in == 0 && state.vl() > 0;
    if wrote_elem {
        write_elem_sew(state, op.vd, 0, sew_bits, scalar);
    }
    state.set_vstart(0);
    ok_outcome(wrote_elem || vstart_in != 0)
}

fn exec_whole_reg_move(
    op: DecodedOpv,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let n = match op.vs1 {
        0 => 1u8,
        1 => 2,
        3 => 4,
        7 => 8,
        _ => return Err(ExtensionExecError::illegal_instruction()),
    };
    if !op.vm || !op.vd.is_multiple_of(n) || !op.vs2.is_multiple_of(n) {
        return Err(ExtensionExecError::illegal_instruction());
    }

    let state = rvv_state_mut(host)?;
    // RVV 1.0 §16.6 (spec clarification 856fe5bd): whole-register moves depend on `vtype`
    // because they operate as if `EEW = SEW`, `EMUL = NREG`, and `evl = NREG * VLEN / SEW`;
    // they ignore `vl`, but MUST trap with IllegalInstruction when `vill` is set.
    let (sew_bits, _, _) = require_valid_vtype(state)?;
    let vlenb = state.vlenb() as usize;
    let total_bytes = usize::from(n) * vlenb;
    let eew_bytes = usize::from(sew_bits / 8);
    let evl = (total_bytes / eew_bytes) as u64;
    let vstart = state.vstart();

    if vstart < evl && op.vd != op.vs2 {
        let byte_start = (vstart as usize) * eew_bytes;
        let src_snap = snapshot_reg_group(state, op.vs2, n);
        let first_reg = byte_start / vlenb;
        let first_off = byte_start % vlenb;
        for r in first_reg..usize::from(n) {
            let start_in_reg = if r == first_reg { first_off } else { 0 };
            let src_start = r * vlenb + start_in_reg;
            let src_end = (r + 1) * vlenb;
            let dst = state.vreg_mut(op.vd + r as u8);
            dst[start_in_reg..].copy_from_slice(&src_snap[src_start..src_end]);
        }
    }
    state.set_vstart(0);
    ok_outcome(true)
}

fn exec_slideup(
    op: DecodedOpv,
    offset: u64,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let state = rvv_state_mut(host)?;
    let (sew_bits, lmul_8, _) = require_valid_vtype(state)?;
    let reg_span = (lmul_8 / 8).max(1);
    if !op.vd.is_multiple_of(reg_span)
        || !op.vs2.is_multiple_of(reg_span)
        || op.vd == op.vs2
        || (!op.vm && op.vd == 0)
    {
        return Err(ExtensionExecError::illegal_instruction());
    }
    if !op.vm {
        validate_source_eew_overlaps(&[(0, 1, 1), (op.vs2, reg_span, sew_bits)])?;
    }

    let vl = state.vl();
    let vstart = state.vstart();
    if offset < vl && vstart < vl {
        let off = offset as usize;
        let start = vstart.max(offset) as usize;
        let vl_usize = vl as usize;
        let v0_snap = (!op.vm).then(|| state.vreg(0).to_vec());
        for i in start..vl_usize {
            if let Some(m) = &v0_snap {
                if !mask_bit(m, i) {
                    continue;
                }
            }
            let val = read_elem_sew(state, op.vs2, i - off, sew_bits);
            write_elem_sew(state, op.vd, i, sew_bits, val);
        }
    }
    state.set_vstart(0);
    ok_outcome(true)
}

fn exec_slidedown(
    op: DecodedOpv,
    offset: u64,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let state = rvv_state_mut(host)?;
    let (sew_bits, lmul_8, vlmax) = require_valid_vtype(state)?;
    let reg_span = (lmul_8 / 8).max(1);
    if !op.vd.is_multiple_of(reg_span) || !op.vs2.is_multiple_of(reg_span) || (!op.vm && op.vd == 0)
    {
        return Err(ExtensionExecError::illegal_instruction());
    }
    if !op.vm {
        validate_source_eew_overlaps(&[(0, 1, 1), (op.vs2, reg_span, sew_bits)])?;
    }

    let vl = state.vl() as usize;
    let vstart = state.vstart() as usize;
    if vstart < vl {
        let vs2_snap = snapshot_reg_group(state, op.vs2, reg_span);
        let v0_snap = (!op.vm).then(|| state.vreg(0).to_vec());
        for i in vstart..vl {
            if let Some(m) = &v0_snap {
                if !mask_bit(m, i) {
                    continue;
                }
            }
            let val = match (i as u64).checked_add(offset) {
                Some(src_idx) if src_idx < vlmax => {
                    read_elem_from_slice(&vs2_snap, src_idx as usize, sew_bits)
                }
                _ => 0,
            };
            write_elem_sew(state, op.vd, i, sew_bits, val);
        }
    }
    state.set_vstart(0);
    ok_outcome(true)
}

fn exec_slide1up(
    op: DecodedOpv,
    scalar: u64,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let state = rvv_state_mut(host)?;
    let (sew_bits, lmul_8, _) = require_valid_vtype(state)?;
    let reg_span = (lmul_8 / 8).max(1);
    if !op.vd.is_multiple_of(reg_span)
        || !op.vs2.is_multiple_of(reg_span)
        || op.vd == op.vs2
        || (!op.vm && op.vd == 0)
    {
        return Err(ExtensionExecError::illegal_instruction());
    }
    if !op.vm {
        validate_source_eew_overlaps(&[(0, 1, 1), (op.vs2, reg_span, sew_bits)])?;
    }

    let vl = state.vl() as usize;
    let vstart = state.vstart() as usize;
    if vstart < vl {
        let v0_snap = (!op.vm).then(|| state.vreg(0).to_vec());
        for i in vstart..vl {
            if let Some(m) = &v0_snap {
                if !mask_bit(m, i) {
                    continue;
                }
            }
            let val = if i == 0 {
                scalar
            } else {
                read_elem_sew(state, op.vs2, i - 1, sew_bits)
            };
            write_elem_sew(state, op.vd, i, sew_bits, val);
        }
    }
    state.set_vstart(0);
    ok_outcome(true)
}

fn exec_slide1down(
    op: DecodedOpv,
    scalar: u64,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let state = rvv_state_mut(host)?;
    let (sew_bits, lmul_8, _) = require_valid_vtype(state)?;
    let reg_span = (lmul_8 / 8).max(1);
    if !op.vd.is_multiple_of(reg_span) || !op.vs2.is_multiple_of(reg_span) || (!op.vm && op.vd == 0)
    {
        return Err(ExtensionExecError::illegal_instruction());
    }
    if !op.vm {
        validate_source_eew_overlaps(&[(0, 1, 1), (op.vs2, reg_span, sew_bits)])?;
    }

    let vl = state.vl() as usize;
    let vstart = state.vstart() as usize;
    if vstart < vl {
        let vs2_snap = snapshot_reg_group(state, op.vs2, reg_span);
        let v0_snap = (!op.vm).then(|| state.vreg(0).to_vec());
        for i in vstart..vl {
            if let Some(m) = &v0_snap {
                if !mask_bit(m, i) {
                    continue;
                }
            }
            let val = if i + 1 == vl {
                scalar
            } else {
                read_elem_from_slice(&vs2_snap, i + 1, sew_bits)
            };
            write_elem_sew(state, op.vd, i, sew_bits, val);
        }
    }
    state.set_vstart(0);
    ok_outcome(true)
}

fn exec_gather_vv(
    op: DecodedOpv,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let state = rvv_state_mut(host)?;
    let (sew_bits, lmul_8, vlmax) = require_valid_vtype(state)?;
    let reg_span = (lmul_8 / 8).max(1);
    if !op.vd.is_multiple_of(reg_span)
        || !op.vs2.is_multiple_of(reg_span)
        || !op.vs1.is_multiple_of(reg_span)
        || op.vd == op.vs2
        || op.vd == op.vs1
        || (!op.vm && op.vd == 0)
    {
        return Err(ExtensionExecError::illegal_instruction());
    }
    if !op.vm {
        validate_source_eew_overlaps(&[
            (0, 1, 1),
            (op.vs2, reg_span, sew_bits),
            (op.vs1, reg_span, sew_bits),
        ])?;
    }

    let vl = state.vl() as usize;
    let vstart = state.vstart() as usize;
    if vstart < vl {
        let v0_snap = (!op.vm).then(|| state.vreg(0).to_vec());
        for i in vstart..vl {
            if let Some(m) = &v0_snap {
                if !mask_bit(m, i) {
                    continue;
                }
            }
            let idx = read_elem_sew(state, op.vs1, i, sew_bits);
            let val = if idx < vlmax {
                read_elem_sew(state, op.vs2, idx as usize, sew_bits)
            } else {
                0
            };
            write_elem_sew(state, op.vd, i, sew_bits, val);
        }
    }
    state.set_vstart(0);
    ok_outcome(true)
}

fn exec_gather_scalar(
    op: DecodedOpv,
    idx: u64,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let state = rvv_state_mut(host)?;
    let (sew_bits, lmul_8, vlmax) = require_valid_vtype(state)?;
    let reg_span = (lmul_8 / 8).max(1);
    if !op.vd.is_multiple_of(reg_span)
        || !op.vs2.is_multiple_of(reg_span)
        || op.vd == op.vs2
        || (!op.vm && op.vd == 0)
    {
        return Err(ExtensionExecError::illegal_instruction());
    }
    if !op.vm {
        validate_source_eew_overlaps(&[(0, 1, 1), (op.vs2, reg_span, sew_bits)])?;
    }

    let vl = state.vl() as usize;
    let vstart = state.vstart() as usize;
    if vstart < vl {
        let val = if idx < vlmax {
            read_elem_sew(state, op.vs2, idx as usize, sew_bits)
        } else {
            0
        };
        let v0_snap = (!op.vm).then(|| state.vreg(0).to_vec());
        for i in vstart..vl {
            if let Some(m) = &v0_snap {
                if !mask_bit(m, i) {
                    continue;
                }
            }
            write_elem_sew(state, op.vd, i, sew_bits, val);
        }
    }
    state.set_vstart(0);
    ok_outcome(true)
}

fn exec_gather_ei16(
    op: DecodedOpv,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let state = rvv_state_mut(host)?;
    let (sew_bits, lmul_8, vlmax) = require_valid_vtype(state)?;
    let Some(idx_emul_8) = compute_emul_eighths(16, sew_bits, lmul_8) else {
        return Err(ExtensionExecError::illegal_instruction());
    };
    let reg_span = (lmul_8 / 8).max(1);
    let idx_span = (idx_emul_8 / 8).max(1);
    if !op.vd.is_multiple_of(reg_span)
        || !op.vs2.is_multiple_of(reg_span)
        || !op.vs1.is_multiple_of(idx_span)
        || ranges_overlap(op.vd, reg_span, op.vs2, reg_span)
        || ranges_overlap(op.vd, reg_span, op.vs1, idx_span)
        || (!op.vm && op.vd == 0)
    {
        return Err(ExtensionExecError::illegal_instruction());
    }
    let mut sources = [(0u8, 0u8, 0u16); 3];
    let mut n = 0usize;
    if !op.vm {
        sources[n] = (0, 1, 1);
        n += 1;
    }
    sources[n] = (op.vs2, reg_span, sew_bits);
    n += 1;
    sources[n] = (op.vs1, idx_span, 16);
    n += 1;
    validate_source_eew_overlaps(&sources[..n])?;

    let vl = state.vl() as usize;
    let vstart = state.vstart() as usize;
    if vstart < vl {
        let v0_snap = (!op.vm).then(|| state.vreg(0).to_vec());
        for i in vstart..vl {
            if let Some(m) = &v0_snap {
                if !mask_bit(m, i) {
                    continue;
                }
            }
            let idx = u64::from(state.read_elem_u16(op.vs1, i));
            let val = if idx < vlmax {
                read_elem_sew(state, op.vs2, idx as usize, sew_bits)
            } else {
                0
            };
            write_elem_sew(state, op.vd, i, sew_bits, val);
        }
    }
    state.set_vstart(0);
    ok_outcome(true)
}

fn exec_vcompress(
    op: DecodedOpv,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    if !op.vm {
        return Err(ExtensionExecError::illegal_instruction());
    }
    let state = rvv_state_mut(host)?;
    let (sew_bits, lmul_8, _) = require_valid_vtype(state)?;
    let reg_span = (lmul_8 / 8).max(1);
    if state.vstart() != 0
        || !op.vd.is_multiple_of(reg_span)
        || !op.vs2.is_multiple_of(reg_span)
        || ranges_overlap(op.vd, reg_span, op.vs2, reg_span)
        || ranges_overlap(op.vd, reg_span, op.vs1, 1)
    {
        return Err(ExtensionExecError::illegal_instruction());
    }
    validate_source_eew_overlaps(&[(op.vs2, reg_span, sew_bits), (op.vs1, 1, 1)])?;

    let vl = state.vl() as usize;
    let vs1_snap = state.vreg(op.vs1).to_vec();
    let mut out_idx = 0usize;
    for i in 0..vl {
        if mask_bit(&vs1_snap, i) {
            let val = read_elem_sew(state, op.vs2, i, sew_bits);
            write_elem_sew(state, op.vd, out_idx, sew_bits, val);
            out_idx += 1;
        }
    }
    ok_outcome(true)
}
