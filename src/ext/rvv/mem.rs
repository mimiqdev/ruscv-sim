//! RVV 1.0 §7 vector load and store instructions (`LOAD-FP = 0x07`, `STORE-FP = 0x27`).
//!
//! Covers unit-stride, strided, indexed (unordered/ordered), segment (`nf = 2..=8`),
//! mask (`vlm.v`/`vsm.v`), whole-register (`vl{1,2,4,8}re*`/`vs{1,2,4,8}r.v`), and
//! fault-only-first (`vle*ff.v`/`vlseg*ff.v`) using the ADR-0004/ADR-0005 bounded
//! resumable element host interface (`ExtensionHost`).

use crate::ext::{
    CsrSideEffects, EncodingClaim, ExecutionAtomicity, ExtensionExecError, ExtensionExecOutcome,
    ExtensionHost,
};

use super::state::RvvState;

const OPCODE_LOAD_FP: u32 = 0x07;
const OPCODE_STORE_FP: u32 = 0x27;

/// Valid RVV 1.0 `width` (`funct3`) encodings: `8b`, `16b`, `32b`, `64b`.
const RVV_WIDTHS: [u32; 4] = [0b000, 0b101, 0b110, 0b111];
/// Valid whole-register `nf` encodings (`nf_raw ∈ {0, 1, 3, 7}` -> `N ∈ {1, 2, 4, 8}`).
const WHOLE_REG_NF_RAW: [u32; 4] = [0, 1, 3, 7];

/// Extra data transactions per element for a vector load (`11` reads).
const MAX_LOAD_ELEM_DATA_TX: u64 = 11;
/// Extra data transactions per element for a vector store
/// (`11` snapshots + `11` writes + `10` rollbacks).
const MAX_STORE_ELEM_DATA_TX: u64 = 32;

/// Returns all RVV 1.0 §7 vector load and store encoding claims.
///
/// Zero overlap with `BASE_FD_32` (`width ∈ {2, 3}`), `Zfhmin` (`width == 1`), or reserved
/// `width == 4` / `mew == 1`.
pub(super) fn encoding_claims() -> Vec<EncodingClaim> {
    let mut claims = Vec::with_capacity(58);

    // 1. Unit-stride regular (vle{8,16,32,64}.v, vse{8,16,32,64}.v, vlseg*, vsseg*):
    //    mew = 0, mop = 00, lumop/sumop = 00000 -> mask 0x1DF0_707F.
    for opcode in [OPCODE_LOAD_FP, OPCODE_STORE_FP] {
        for width in RVV_WIDTHS {
            claims.push(
                EncodingClaim::new_32(0x1DF0_707F, (width << 12) | opcode)
                    .with_atomicity(ExecutionAtomicity::ElementResumable)
                    .with_memory_access(),
            );
        }
    }

    // 2. Whole-register loads (vl{1,2,4,8}re{8,16,32,64}.v):
    //    mew = 0, mop = 00, vm = 1, lumop = 01000, nf_raw in {0,1,3,7}.
    for nf_raw in WHOLE_REG_NF_RAW {
        for width in RVV_WIDTHS {
            let match_bits =
                (nf_raw << 29) | (1 << 25) | (0b01000 << 20) | (width << 12) | OPCODE_LOAD_FP;
            claims.push(
                EncodingClaim::new_32(0xFFF0_707F, match_bits)
                    .with_atomicity(ExecutionAtomicity::ElementResumable)
                    .with_memory_access(),
            );
        }
    }

    // 3. Whole-register stores (vs{1,2,4,8}r.v):
    //    mew = 0, mop = 00, vm = 1, sumop = 01000, width = 000 only, nf_raw in {0,1,3,7}.
    for nf_raw in WHOLE_REG_NF_RAW {
        let match_bits = (nf_raw << 29) | (1 << 25) | (0b01000 << 20) | OPCODE_STORE_FP;
        claims.push(
            EncodingClaim::new_32(0xFFF0_707F, match_bits)
                .with_atomicity(ExecutionAtomicity::ElementResumable)
                .with_memory_access(),
        );
    }

    // 4. Mask load/store (vlm.v, vsm.v):
    //    nf = 0, mew = 0, mop = 00, vm = 1, lumop/sumop = 01011, width = 000.
    for opcode in [OPCODE_LOAD_FP, OPCODE_STORE_FP] {
        let match_bits = (1 << 25) | (0b01011 << 20) | opcode;
        claims.push(
            EncodingClaim::new_32(0xFFF0_707F, match_bits)
                .with_atomicity(ExecutionAtomicity::ElementResumable)
                .with_memory_access(),
        );
    }

    // 5. Unit-stride fault-only-first loads (vle{8,16,32,64}ff.v, vlseg*ff.v):
    //    LOAD-FP only, mew = 0, mop = 00, lumop = 10000 -> FaultOnlyFirst.
    for width in RVV_WIDTHS {
        let match_bits = (0b10000 << 20) | (width << 12) | OPCODE_LOAD_FP;
        claims.push(
            EncodingClaim::new_32(0x1DF0_707F, match_bits)
                .with_atomicity(ExecutionAtomicity::FaultOnlyFirst)
                .with_memory_access(),
        );
    }

    // 6. Indexed-unordered (mop = 01), strided (mop = 10), indexed-ordered (mop = 11):
    //    mew = 0, width in {0, 5, 6, 7}, opcode in {0x07, 0x27}.
    for mop in [0b01u32, 0b10, 0b11] {
        for opcode in [OPCODE_LOAD_FP, OPCODE_STORE_FP] {
            for width in RVV_WIDTHS {
                let match_bits = (mop << 26) | (width << 12) | opcode;
                claims.push(
                    EncodingClaim::new_32(0x1C00_707F, match_bits)
                        .with_atomicity(ExecutionAtomicity::ElementResumable)
                        .with_memory_access(),
                );
            }
        }
    }

    claims
}

#[derive(Debug, Clone, Copy)]
enum AddrMode {
    UnitStride,
    Strided { stride_bytes: u64 },
    Indexed { vs2: u8, index_bytes: usize },
}

#[derive(Debug, Clone, Copy)]
struct DecodedMemOp {
    is_load: bool,
    is_fof: bool,
    vm: bool,
    vreg: u8,
    rs1: u8,
    field_count: u8,
    reg_span: u8,
    data_eew_bytes: usize,
    evl: u64,
    addr_mode: AddrMode,
}

#[inline]
const fn decode_eew_bits(width: u8) -> Option<u16> {
    match width {
        0b000 => Some(8),
        0b101 => Some(16),
        0b110 => Some(32),
        0b111 => Some(64),
        _ => None,
    }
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
const fn ranges_overlap(a_start: u8, a_len: u8, b_start: u8, b_len: u8) -> bool {
    a_start < b_start + b_len && b_start < a_start + a_len
}

fn decode_and_validate(
    raw: u32,
    state: &RvvState,
    host: &dyn ExtensionHost,
) -> Result<DecodedMemOp, ExtensionExecError> {
    let nf_raw = ((raw >> 29) & 0x7) as u8;
    let nf = nf_raw + 1;
    let mew = (raw >> 28) & 1;
    let mop = ((raw >> 26) & 0x3) as u8;
    let vm = ((raw >> 25) & 1) != 0;
    let rs2_or_lumop = ((raw >> 20) & 0x1F) as u8;
    let rs1 = ((raw >> 15) & 0x1F) as u8;
    let width = ((raw >> 12) & 0x7) as u8;
    let vreg = ((raw >> 7) & 0x1F) as u8;
    let opcode = raw & 0x7F;

    if mew != 0 {
        return Err(ExtensionExecError::illegal_instruction());
    }
    let Some(enc_eew_bits) = decode_eew_bits(width) else {
        return Err(ExtensionExecError::illegal_instruction());
    };
    let is_load = match opcode {
        OPCODE_LOAD_FP => true,
        OPCODE_STORE_FP => false,
        _ => return Err(ExtensionExecError::illegal_instruction()),
    };

    // Whole-register load/store (`mop == 0b00`, `lumop/sumop == 0b01000`) ignores `vtype`, `vill`,
    // and `vl` (RVV 1.0 §7.9).
    if mop == 0b00 && rs2_or_lumop == 0b01000 {
        if !vm || !matches!(nf_raw, 0 | 1 | 3 | 7) || !vreg.is_multiple_of(nf) {
            return Err(ExtensionExecError::illegal_instruction());
        }
        if !is_load && width != 0b000 {
            return Err(ExtensionExecError::illegal_instruction());
        }
        let data_eew_bytes = if is_load {
            (enc_eew_bits / 8) as usize
        } else {
            1
        };
        let evl = u64::from(nf) * (u64::from(state.vlen()) / ((data_eew_bytes as u64) * 8));
        return Ok(DecodedMemOp {
            is_load,
            is_fof: false,
            vm: true,
            vreg,
            rs1,
            field_count: 1,
            reg_span: nf,
            data_eew_bytes,
            evl,
            addr_mode: AddrMode::UnitStride,
        });
    }

    // All other vector memory instructions require a valid `vtype` (`vill == 0`).
    let (Some(sew_bits), Some(lmul_eighths)) = (state.sew_bits(), state.lmul_eighths()) else {
        return Err(ExtensionExecError::illegal_instruction());
    };

    // Mask load/store (`vlm.v`, `vsm.v`).
    if mop == 0b00 && rs2_or_lumop == 0b01011 {
        if !vm || nf != 1 || width != 0b000 {
            return Err(ExtensionExecError::illegal_instruction());
        }
        return Ok(DecodedMemOp {
            is_load,
            is_fof: false,
            vm: true,
            vreg,
            rs1,
            field_count: 1,
            reg_span: 1,
            data_eew_bytes: 1,
            evl: state.vl().div_ceil(8),
            addr_mode: AddrMode::UnitStride,
        });
    }

    let (is_fof, addr_mode, data_eew_bits, data_emul_eighths, idx_info) = match mop {
        0b00 => {
            let fof = match rs2_or_lumop {
                0b00000 => false,
                0b10000 if is_load => true,
                _ => return Err(ExtensionExecError::illegal_instruction()),
            };
            let Some(emul_8) = compute_emul_eighths(enc_eew_bits, sew_bits, lmul_eighths) else {
                return Err(ExtensionExecError::illegal_instruction());
            };
            (fof, AddrMode::UnitStride, enc_eew_bits, emul_8, None)
        }
        0b10 => {
            let Some(emul_8) = compute_emul_eighths(enc_eew_bits, sew_bits, lmul_eighths) else {
                return Err(ExtensionExecError::illegal_instruction());
            };
            let stride_bytes = host.read_gpr(rs2_or_lumop);
            (
                false,
                AddrMode::Strided { stride_bytes },
                enc_eew_bits,
                emul_8,
                None,
            )
        }
        0b01 | 0b11 => {
            let Some(idx_emul_8) = compute_emul_eighths(enc_eew_bits, sew_bits, lmul_eighths)
            else {
                return Err(ExtensionExecError::illegal_instruction());
            };
            (
                false,
                AddrMode::Indexed {
                    vs2: rs2_or_lumop,
                    index_bytes: (enc_eew_bits / 8) as usize,
                },
                sew_bits,
                lmul_eighths,
                Some((rs2_or_lumop, enc_eew_bits, idx_emul_8)),
            )
        }
        _ => return Err(ExtensionExecError::illegal_instruction()),
    };

    let reg_span = (data_emul_eighths / 8).max(1);
    if nf * reg_span > 8 || !vreg.is_multiple_of(reg_span) || vreg + nf * reg_span > 32 {
        return Err(ExtensionExecError::illegal_instruction());
    }

    // Masked overlap rules (RVV 1.0 §§5.2–5.3, 7.4–7.8):
    // - A masked load cannot overwrite its own mask register `v0` at any `EMUL`/`nf`.
    // - A masked store cannot read `v0` as both 1-bit mask (`EEW=1`) and store data (`EEW>=8`).
    if !vm && vreg == 0 {
        return Err(ExtensionExecError::illegal_instruction());
    }

    // Indexed source-vs-destination and source-vs-source overlap rules (RVV 1.0 §§5.2, 7.6, 7.8).
    if let Some((vs2, idx_eew_bits, idx_emul_8)) = idx_info {
        let idx_span = (idx_emul_8 / 8).max(1);
        if !vs2.is_multiple_of(idx_span) {
            return Err(ExtensionExecError::illegal_instruction());
        }
        // A masked indexed load or store cannot read `v0` as both 1-bit mask and index (`EEW>=8`).
        if !vm && vs2 == 0 {
            return Err(ExtensionExecError::illegal_instruction());
        }
        if is_load && ranges_overlap(vreg, nf * reg_span, vs2, idx_span) {
            if nf > 1 {
                return Err(ExtensionExecError::illegal_instruction());
            }
            let legal_overlap = if data_eew_bits <= idx_eew_bits {
                vreg == vs2
            } else {
                // data_EEW > index_EEW: idx_EMUL >= 1 and vs2 overlaps only highest part of vd.
                idx_emul_8 >= 8 && (vreg + reg_span) == (vs2 + idx_span)
            };
            if !legal_overlap {
                return Err(ExtensionExecError::illegal_instruction());
            }
        }
        // Source operands (`vs3` data group, including segment fields, and `vs2` index group)
        // cannot overlap when read at different EEWs; equal-EEW source overlap remains legal.
        if !is_load
            && data_eew_bits != idx_eew_bits
            && ranges_overlap(vreg, nf * reg_span, vs2, idx_span)
        {
            return Err(ExtensionExecError::illegal_instruction());
        }
    }

    Ok(DecodedMemOp {
        is_load,
        is_fof,
        vm,
        vreg,
        rs1,
        field_count: nf,
        reg_span,
        data_eew_bytes: (data_eew_bits / 8) as usize,
        evl: state.vl(),
        addr_mode,
    })
}

/// Executes an RVV 1.0 §7 vector load or store inside the Hart's extension boundary.
pub(super) fn execute_mem(
    raw: u32,
    host: &mut dyn ExtensionHost,
) -> Result<ExtensionExecOutcome, ExtensionExecError> {
    let op = {
        let Some(state) = host.state().as_any().downcast_ref::<RvvState>() else {
            return Err(ExtensionExecError::SimulatorFailure(
                "missing RvvState for RVV extension".to_string(),
            ));
        };
        decode_and_validate(raw, state, host)?
    };

    let base_addr = host.read_gpr(op.rs1);
    let elem_bytes = usize::from(op.field_count) * op.data_eew_bytes;

    let (vstart_in, mask_snapshot) = {
        let Some(state) = host.state().as_any().downcast_ref::<RvvState>() else {
            return Err(ExtensionExecError::SimulatorFailure(
                "missing RvvState for RVV extension".to_string(),
            ));
        };
        let vstart_in = state.vstart();
        let mask_snapshot = if !op.vm && vstart_in < op.evl {
            Some(state.vreg(0).to_vec())
        } else {
            None
        };
        (vstart_in, mask_snapshot)
    };

    if vstart_in >= op.evl {
        let Some(state) = host.state_mut().as_any_mut().downcast_mut::<RvvState>() else {
            return Err(ExtensionExecError::SimulatorFailure(
                "missing RvvState for RVV extension".to_string(),
            ));
        };
        state.set_vstart(0);
        return Ok(ExtensionExecOutcome {
            side_effects: CsrSideEffects {
                vs_status_changed: op.is_load || vstart_in != 0,
                ..Default::default()
            },
            in_progress: false,
        });
    }

    let w = host.max_walk_transactions();
    let worst_case_elem_tx = 2 * w
        + if op.is_load {
            MAX_LOAD_ELEM_DATA_TX
        } else {
            MAX_STORE_ELEM_DATA_TX
        };
    let start_idx = vstart_in as usize;
    let evl_usize = op.evl as usize;
    let mut committed_any_in_turn = false;
    let mut buf = [0u8; 64];

    for i in start_idx..evl_usize {
        if let Some(mask) = &mask_snapshot {
            if ((mask[i / 8] >> (i % 8)) & 1) == 0 {
                continue;
            }
        }

        if committed_any_in_turn {
            if let Some(rem) = host.remaining_turn_transactions() {
                if rem < worst_case_elem_tx {
                    let Some(state) = host.state_mut().as_any_mut().downcast_mut::<RvvState>()
                    else {
                        return Err(ExtensionExecError::SimulatorFailure(
                            "missing RvvState for RVV extension".to_string(),
                        ));
                    };
                    state.set_vstart(i as u64);
                    return Ok(ExtensionExecOutcome {
                        side_effects: CsrSideEffects {
                            vs_status_changed: true,
                            ..Default::default()
                        },
                        in_progress: true,
                    });
                }
            }
        }

        let elem_addr = match op.addr_mode {
            AddrMode::UnitStride => base_addr.wrapping_add((i as u64) * (elem_bytes as u64)),
            AddrMode::Strided { stride_bytes } => {
                base_addr.wrapping_add((i as u64).wrapping_mul(stride_bytes))
            }
            AddrMode::Indexed { vs2, index_bytes } => {
                let Some(state) = host.state().as_any().downcast_ref::<RvvState>() else {
                    return Err(ExtensionExecError::SimulatorFailure(
                        "missing RvvState for RVV extension".to_string(),
                    ));
                };
                let idx_offset = state.read_index_u64(vs2, i, index_bytes);
                base_addr.wrapping_add(idx_offset)
            }
        };

        let elem_res = if op.is_load {
            host.load_resumable_element(elem_addr, &mut buf[..elem_bytes])
                .and_then(|()| {
                    let Some(state) = host.state_mut().as_any_mut().downcast_mut::<RvvState>()
                    else {
                        return Err(ExtensionExecError::SimulatorFailure(
                            "missing RvvState for RVV extension".to_string(),
                        ));
                    };
                    for f in 0..op.field_count {
                        let reg = op.vreg + f * op.reg_span;
                        let off = usize::from(f) * op.data_eew_bytes;
                        state.write_elem_bytes(
                            reg,
                            i,
                            op.data_eew_bytes,
                            &buf[off..off + op.data_eew_bytes],
                        );
                    }
                    host.commit_resumable_element()
                })
        } else {
            {
                let Some(state) = host.state().as_any().downcast_ref::<RvvState>() else {
                    return Err(ExtensionExecError::SimulatorFailure(
                        "missing RvvState for RVV extension".to_string(),
                    ));
                };
                for f in 0..op.field_count {
                    let reg = op.vreg + f * op.reg_span;
                    let off = usize::from(f) * op.data_eew_bytes;
                    state.read_elem_bytes(
                        reg,
                        i,
                        op.data_eew_bytes,
                        &mut buf[off..off + op.data_eew_bytes],
                    );
                }
            }
            host.store_resumable_element(elem_addr, &buf[..elem_bytes])
                .and_then(|()| host.commit_resumable_element())
        };

        match elem_res {
            Ok(()) => {
                committed_any_in_turn = true;
            }
            Err(ExtensionExecError::Trap { cause, tval }) => {
                if op.is_fof {
                    if i > 0 && host.take_latched_trap_for_fault_only_first().is_some() {
                        let Some(state) = host.state_mut().as_any_mut().downcast_mut::<RvvState>()
                        else {
                            return Err(ExtensionExecError::SimulatorFailure(
                                "missing RvvState for RVV extension".to_string(),
                            ));
                        };
                        state.set_vl(i as u64);
                        state.set_vstart(0);
                        return Ok(ExtensionExecOutcome {
                            side_effects: CsrSideEffects {
                                vs_status_changed: true,
                                ..Default::default()
                            },
                            in_progress: false,
                        });
                    }
                    return Err(ExtensionExecError::Trap { cause, tval });
                }
                let vs_dirty = committed_any_in_turn || (i as u64) != vstart_in;
                let Some(state) = host.state_mut().as_any_mut().downcast_mut::<RvvState>() else {
                    return Err(ExtensionExecError::SimulatorFailure(
                        "missing RvvState for RVV extension".to_string(),
                    ));
                };
                state.set_vstart(i as u64);
                return Err(ExtensionExecError::ResumableTrap {
                    cause,
                    tval,
                    vs_dirty,
                });
            }
            Err(other) => return Err(other),
        }
    }

    let Some(state) = host.state_mut().as_any_mut().downcast_mut::<RvvState>() else {
        return Err(ExtensionExecError::SimulatorFailure(
            "missing RvvState for RVV extension".to_string(),
        ));
    };
    state.set_vstart(0);
    Ok(ExtensionExecOutcome {
        side_effects: CsrSideEffects {
            vs_status_changed: op.is_load || vstart_in != 0,
            ..Default::default()
        },
        in_progress: false,
    })
}
