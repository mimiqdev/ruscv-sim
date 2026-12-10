//! RVV 1.0 configuration-setting instructions (`vsetvli`, `vsetivli`, `vsetvl`, §§6.1–6.3).

use crate::ext::{
    CsrSideEffects, EncodingClaim, ExtensionExecError, ExtensionExecOutcome, ExtensionHost,
};

use super::state::{RvvState, VTYPE_VILL};

/// `vsetvli rd, rs1, vtypei` (`bit 31 == 0`, `funct3 = 0b111`, `opcode = 0x57`).
pub(super) const MASK_VSETVLI: u32 = 0x8000_707F;
pub(super) const MATCH_VSETVLI: u32 = 0x0000_7057;

/// `vsetivli rd, uimm, vtypei` (`bits[31:30] == 0b11`, `funct3 = 0b111`, `opcode = 0x57`).
pub(super) const MASK_VSETIVLI: u32 = 0xC000_707F;
pub(super) const MATCH_VSETIVLI: u32 = 0xC000_7057;

/// `vsetvl rd, rs1, rs2` (`bits[31:25] == 0b1000000`, `funct3 = 0b111`, `opcode = 0x57`).
pub(super) const MASK_VSETVL: u32 = 0xFE00_707F;
pub(super) const MATCH_VSETVL: u32 = 0x8000_7057;

/// Returns the 3 encoding claims for `vsetvli`, `vsetivli`, and `vsetvl`.
pub(super) fn encoding_claims() -> Vec<EncodingClaim> {
    vec![
        EncodingClaim::new_32(MASK_VSETVLI, MATCH_VSETVLI),
        EncodingClaim::new_32(MASK_VSETIVLI, MATCH_VSETIVLI),
        EncodingClaim::new_32(MASK_VSETVL, MATCH_VSETVL),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VsetKind {
    Vsetvli { rd: u8, rs1: u8, vtypei: u64 },
    Vsetivli { rd: u8, uimm: u8, vtypei: u64 },
    Vsetvl { rd: u8, rs1: u8, rs2: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LegalVtype {
    sew_bits: u16,
    lmul_eighths: u8,
}

#[inline]
fn decode_vset(raw: u32) -> Option<VsetKind> {
    let rd = ((raw >> 7) & 0x1F) as u8;
    let rs1_or_uimm = ((raw >> 15) & 0x1F) as u8;
    if (raw & MASK_VSETVLI) == MATCH_VSETVLI {
        let vtypei = u64::from((raw >> 20) & 0x7FF);
        Some(VsetKind::Vsetvli {
            rd,
            rs1: rs1_or_uimm,
            vtypei,
        })
    } else if (raw & MASK_VSETIVLI) == MATCH_VSETIVLI {
        let vtypei = u64::from((raw >> 20) & 0x3FF);
        Some(VsetKind::Vsetivli {
            rd,
            uimm: rs1_or_uimm,
            vtypei,
        })
    } else if (raw & MASK_VSETVL) == MATCH_VSETVL {
        let rs2 = ((raw >> 20) & 0x1F) as u8;
        Some(VsetKind::Vsetvl {
            rd,
            rs1: rs1_or_uimm,
            rs2,
        })
    } else {
        None
    }
}

#[inline]
const fn parse_legal_vtype(raw_vtype: u64) -> Option<LegalVtype> {
    // Upper bits [63:8] (reserved + vill) must all be zero.
    if (raw_vtype >> 8) != 0 {
        return None;
    }
    let sew_bits = match (raw_vtype >> 3) & 0b111 {
        0 => 8,
        1 => 16,
        2 => 32,
        3 => 64,
        _ => return None,
    };
    let lmul_eighths = match raw_vtype & 0b111 {
        0 => 8,
        1 => 16,
        2 => 32,
        3 => 64,
        5 => 1,
        6 => 2,
        7 => 4,
        _ => return None, // 4 is reserved
    };
    // Enforce SEW / LMUL <= ELEN (64): SEW <= 64 * (lmul_eighths / 8) = 8 * lmul_eighths.
    if sew_bits > 8 * (lmul_eighths as u16) {
        return None;
    }
    Some(LegalVtype {
        sew_bits,
        lmul_eighths,
    })
}

/// Executes `vsetvli`, `vsetivli`, or `vsetvl` inside the Hart's extension boundary.
pub(super) fn execute_vset(
    raw: u32,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let Some(kind) = decode_vset(raw) else {
        return Err(ExtensionExecError::illegal_instruction());
    };

    let (rd, rs1_opt, uimm_opt, raw_vtype) = match kind {
        VsetKind::Vsetvli { rd, rs1, vtypei } => (rd, Some(rs1), None, vtypei),
        VsetKind::Vsetivli { rd, uimm, vtypei } => (rd, None, Some(uimm), vtypei),
        VsetKind::Vsetvl { rd, rs1, rs2 } => (rd, Some(rs1), None, host.read_gpr(rs2)),
    };

    let avl_from_rs1 = match rs1_opt {
        Some(rs1) if rs1 != 0 => Some(host.read_gpr(rs1)),
        _ => None,
    };

    let (old_vl, old_vlmax, vlen) = {
        let Some(state) = host.state().as_any().downcast_ref::<RvvState>() else {
            return Err(ExtensionExecError::SimulatorFailure(
                "missing RvvState for RVV extension".to_string(),
            ));
        };
        (state.vl(), state.vlmax(), state.vlen())
    };

    let (new_vl, new_vtype) = match parse_legal_vtype(raw_vtype) {
        None => (0, VTYPE_VILL),
        Some(legal) => {
            let new_vlmax =
                (u64::from(vlen) * u64::from(legal.lmul_eighths)) / (8 * u64::from(legal.sew_bits));
            if let Some(uimm) = uimm_opt {
                (u64::from(uimm).min(new_vlmax), raw_vtype)
            } else if let Some(avl) = avl_from_rs1 {
                (avl.min(new_vlmax), raw_vtype)
            } else if rd != 0 {
                // rs1 == x0 && rd != x0: set vl = VLMAX.
                (new_vlmax, raw_vtype)
            } else if old_vlmax == Some(new_vlmax) {
                // rs1 == x0 && rd == x0: keep existing vl iff old vtype was legal and VLMAX matches.
                (old_vl, raw_vtype)
            } else {
                (0, VTYPE_VILL)
            }
        }
    };

    {
        let Some(state) = host.state_mut().as_any_mut().downcast_mut::<RvvState>() else {
            return Err(ExtensionExecError::SimulatorFailure(
                "missing RvvState for RVV extension".to_string(),
            ));
        };
        state.set_vl_vtype(new_vl, new_vtype);
        state.set_vstart(0);
    }

    host.write_gpr(rd, new_vl);

    Ok(ExtensionExecOutcome {
        side_effects: CsrSideEffects {
            vs_status_changed: true,
            ..Default::default()
        },
        ..Default::default()
    })
}
