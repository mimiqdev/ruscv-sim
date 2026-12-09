//! Built-in ratified `Zfa` 1.0 additional FP extension module (ADR-0005 Phase 2C).
//!
//! Covers `fli.{s,d}`, `fminm.{s,d}`, `fmaxm.{s,d}`, `fround.{s,d}`, `froundnx.{s,d}`,
//! `fcvtmod.w.d`, `fleq.{s,d}`, and `fltq.{s,d}`.

use std::sync::Arc;

use crate::ext::{
    ContextStatusClass, EncodingClaim, ExtensionClass, ExtensionDescriptor, ExtensionExecError,
    ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction, IsaExtension,
    TransactionBudget,
};
use crate::fpu::arith::rva23_fp;
use crate::fpu::arith::Rounding;

const CLAIMS: &[(u32, u32)] = &[
    (0xFDF0_707F, 0xF010_0053), // 0: FLI.{S,D}
    (0xFC00_707F, 0x2800_2053), // 1: FMINM.{S,D}
    (0xFC00_707F, 0x2800_3053), // 2: FMAXM.{S,D}
    (0xFDF0_007F, 0x4040_0053), // 3: FROUND.{S,D}
    (0xFDF0_007F, 0x4050_0053), // 4: FROUNDNX.{S,D}
    (0xFFF0_707F, 0xC280_1053), // 5: FCVTMOD.W.D
    (0xFC00_707F, 0xA000_4053), // 6: FLEQ.{S,D}
    (0xFC00_707F, 0xA000_5053), // 7: FLTQ.{S,D}
];

const NAN_BOX_F32_UPPER: u64 = 0xFFFF_FFFF_0000_0000;
const CANONICAL_F32_NAN: u32 = 0x7FC0_0000;

#[inline]
fn unbox_f32(raw: u64) -> u32 {
    if (raw & NAN_BOX_F32_UPPER) == NAN_BOX_F32_UPPER {
        raw as u32
    } else {
        CANONICAL_F32_NAN
    }
}

#[inline]
fn resolve_rm(raw: u32, host: &dyn ExtensionHost) -> Result<Rounding, ExtensionExecError> {
    let rm_field = ((raw >> 12) & 0x7) as u8;
    let resolved = if rm_field == 7 {
        ((host.read_fcsr() >> 5) & 0x7) as u8
    } else {
        rm_field
    };
    Rounding::from_encoding(resolved).ok_or_else(ExtensionExecError::illegal_instruction)
}

/// Ratified RISC-V `Zfa` 1.0 extension.
#[derive(Debug)]
pub struct ZfaExtension {
    descriptor: ExtensionDescriptor,
}

impl ZfaExtension {
    /// Constructs the built-in `Zfa` 1.0 extension module.
    pub fn new() -> Self {
        Self {
            descriptor: ExtensionDescriptor {
                id: ExtensionId::new("zfa", "1.0"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: "Zfa".into(),
                    spec_version: "1.0".into(),
                    ratified: true,
                    misa_bit: None,
                },
                encodings: CLAIMS
                    .iter()
                    .map(|&(mask, match_bits)| EncodingClaim::new_32(mask, match_bits))
                    .collect(),
                csrs: Vec::new(),
                has_state: false,
                context_status: ContextStatusClass::None,
                program_buffer_eligible: true,
                budget: TransactionBudget::ZERO,
            },
        }
    }
}

impl Default for ZfaExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl IsaExtension for ZfaExtension {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.descriptor
    }

    fn execute(
        &self,
        instr: ExtensionInstruction,
        host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        if !host.fp_state_enabled() {
            return Err(ExtensionExecError::illegal_instruction());
        }
        let raw = instr.raw;
        let rd = ((raw >> 7) & 0x1F) as u8;
        let rs1 = ((raw >> 15) & 0x1F) as u8;
        let rs2 = ((raw >> 20) & 0x1F) as u8;
        let fmt = (raw >> 25) & 0b11; // 0 = Single, 1 = Double

        match instr.claim_index {
            // FLI.{S,D}
            0 => match fmt {
                0 => host.write_fpr(
                    rd,
                    NAN_BOX_F32_UPPER | u64::from(rva23_fp::FLI_S_TABLE[rs1 as usize]),
                ),
                1 => host.write_fpr(rd, rva23_fp::FLI_D_TABLE[rs1 as usize]),
                _ => return Err(ExtensionExecError::illegal_instruction()),
            },
            // FMINM / FMAXM.{S,D}
            1 | 2 => {
                let is_min = instr.claim_index == 1;
                match fmt {
                    0 => {
                        let a = unbox_f32(host.read_fpr(rs1));
                        let b = unbox_f32(host.read_fpr(rs2));
                        let (res, flags) = if is_min {
                            rva23_fp::fminm_s(a, b)
                        } else {
                            rva23_fp::fmaxm_s(a, b)
                        };
                        host.write_fpr(rd, NAN_BOX_F32_UPPER | u64::from(res));
                        host.accrue_fflags(flags.bits());
                    }
                    1 => {
                        let a = host.read_fpr(rs1);
                        let b = host.read_fpr(rs2);
                        let (res, flags) = if is_min {
                            rva23_fp::fminm_d(a, b)
                        } else {
                            rva23_fp::fmaxm_d(a, b)
                        };
                        host.write_fpr(rd, res);
                        host.accrue_fflags(flags.bits());
                    }
                    _ => return Err(ExtensionExecError::illegal_instruction()),
                }
            }
            // FROUND / FROUNDNX.{S,D}
            3 | 4 => {
                let rm = resolve_rm(raw, host)?;
                let exact = instr.claim_index == 4;
                match fmt {
                    0 => {
                        let (res, flags) =
                            rva23_fp::fround_s(unbox_f32(host.read_fpr(rs1)), rm, exact);
                        host.write_fpr(rd, NAN_BOX_F32_UPPER | u64::from(res));
                        host.accrue_fflags(flags.bits());
                    }
                    1 => {
                        let (res, flags) = rva23_fp::fround_d(host.read_fpr(rs1), rm, exact);
                        host.write_fpr(rd, res);
                        host.accrue_fflags(flags.bits());
                    }
                    _ => return Err(ExtensionExecError::illegal_instruction()),
                }
            }
            // FCVTMOD.W.D
            5 => {
                let (val, flags) = rva23_fp::fcvtmod_w_d(host.read_fpr(rs1));
                host.write_gpr(rd, val);
                host.accrue_fflags(flags.bits());
            }
            // FLEQ / FLTQ.{S,D}
            6 | 7 => {
                let is_leq = instr.claim_index == 6;
                let (val, flags) = match fmt {
                    0 => {
                        let a = unbox_f32(host.read_fpr(rs1));
                        let b = unbox_f32(host.read_fpr(rs2));
                        if is_leq {
                            rva23_fp::fleq_s(a, b)
                        } else {
                            rva23_fp::fltq_s(a, b)
                        }
                    }
                    1 => {
                        let a = host.read_fpr(rs1);
                        let b = host.read_fpr(rs2);
                        if is_leq {
                            rva23_fp::fleq_d(a, b)
                        } else {
                            rva23_fp::fltq_d(a, b)
                        }
                    }
                    _ => return Err(ExtensionExecError::illegal_instruction()),
                };
                host.write_gpr(rd, u64::from(val));
                host.accrue_fflags(flags.bits());
            }
            _ => return Err(ExtensionExecError::illegal_instruction()),
        }
        Ok(ExtensionExecOutcome::default())
    }
}

/// Returns a shared handle to the built-in ratified `Zfa` 1.0 module.
pub fn zfa_extension() -> Arc<dyn IsaExtension> {
    Arc::new(ZfaExtension::new())
}
