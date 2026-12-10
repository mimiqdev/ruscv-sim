//! Built-in ratified `Zfhmin` 1.0 minimal half-precision FP extension module (ADR-0005 Phase 2C).
//!
//! Covers `flh`, `fsh`, `fmv.x.h`, `fmv.h.x`, `fcvt.s.h`, `fcvt.d.h`, `fcvt.h.s`, and `fcvt.h.d`.

use std::sync::Arc;

use crate::ext::{
    ContextStatusClass, EncodingClaim, ExtensionClass, ExtensionDescriptor, ExtensionExecError,
    ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction, IsaExtension,
    TransactionBudget,
};
use crate::fpu::arith::rva23_fp;
use crate::fpu::arith::Rounding;
use crate::physical::PhysicalWidth;

const CLAIMS: &[(u32, u32)] = &[
    (0x0000_707F, 0x0000_1007), // 0: FLH
    (0x0000_707F, 0x0000_1027), // 1: FSH
    (0xFFF0_707F, 0xE400_0053), // 2: FMV.X.H
    (0xFFF0_707F, 0xF400_0053), // 3: FMV.H.X
    (0xFFF0_007F, 0x4020_0053), // 4: FCVT.S.H
    (0xFFF0_007F, 0x4220_0053), // 5: FCVT.D.H
    (0xFFF0_007F, 0x4400_0053), // 6: FCVT.H.S
    (0xFFF0_007F, 0x4410_0053), // 7: FCVT.H.D
];

const NAN_BOX_F16_UPPER: u64 = 0xFFFF_FFFF_FFFF_0000;
const NAN_BOX_F32_UPPER: u64 = 0xFFFF_FFFF_0000_0000;
const CANONICAL_F16_NAN: u16 = 0x7E00;
const CANONICAL_F32_NAN: u32 = 0x7FC0_0000;

#[inline]
fn unbox_f16(raw: u64) -> u16 {
    if (raw & NAN_BOX_F16_UPPER) == NAN_BOX_F16_UPPER {
        raw as u16
    } else {
        CANONICAL_F16_NAN
    }
}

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

/// Ratified RISC-V `Zfhmin` 1.0 extension.
#[derive(Debug)]
pub struct ZfhminExtension {
    descriptor: ExtensionDescriptor,
}

impl ZfhminExtension {
    /// Constructs the built-in `Zfhmin` 1.0 extension module.
    pub fn new() -> Self {
        Self {
            descriptor: ExtensionDescriptor {
                id: ExtensionId::new("zfhmin", "1.0"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: "Zfhmin".into(),
                    spec_version: "1.0".into(),
                    ratified: true,
                    misa_bit: None,
                },
                encodings: CLAIMS
                    .iter()
                    .enumerate()
                    .map(|(idx, &(mask, match_bits))| {
                        let claim = EncodingClaim::new_32(mask, match_bits);
                        if idx <= 1 {
                            claim.with_memory_access()
                        } else {
                            claim
                        }
                    })
                    .collect(),
                csrs: Vec::new(),
                has_state: false,
                context_status: ContextStatusClass::None,
                program_buffer_eligible: true,
                // Worst case: misaligned FSH split into 2 byte accesses (Zicclsm):
                // 2 Sv39 translations + 2 snapshot reads + 2 writes + up to 2 rollback writes.
                budget: TransactionBudget {
                    max_data_translations: 2,
                    max_data_transactions: 6,
                },
            },
        }
    }
}

impl Default for ZfhminExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl IsaExtension for ZfhminExtension {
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

        match instr.claim_index {
            // FLH fd, imm(rs1)
            0 => {
                let imm = (((raw as i32) >> 20) as i64) as u64;
                let addr = host.read_gpr(rs1).wrapping_add(imm);
                let val_u16 = if host.isa().has_rva23_scalar() && (addr & 1) != 0 {
                    host.load_misaligned_halfword(addr)?
                } else {
                    let bytes = host.load(addr, PhysicalWidth::Halfword)?;
                    u16::from_le_bytes([bytes[0], bytes[1]])
                };
                host.write_fpr(rd, NAN_BOX_F16_UPPER | u64::from(val_u16));
            }
            // FSH fs2, imm(rs1)
            1 => {
                let imm12 = (((raw >> 25) & 0x7F) << 5) | ((raw >> 7) & 0x1F);
                let imm = ((((imm12 as i32) << 20) >> 20) as i64) as u64;
                let addr = host.read_gpr(rs1).wrapping_add(imm);
                let bytes = (host.read_fpr(rs2) as u16).to_le_bytes();
                if host.isa().has_rva23_scalar() && (addr & 1) != 0 {
                    host.store(addr, PhysicalWidth::Byte, &[bytes[0]])?;
                    host.store(addr.wrapping_add(1), PhysicalWidth::Byte, &[bytes[1]])?;
                } else {
                    host.store(addr, PhysicalWidth::Halfword, &bytes)?;
                }
            }
            // FMV.X.H rd, fs1 (sign-extended raw low 16 bits; FS unchanged)
            2 => {
                let raw16 = host.read_fpr(rs1) as u16;
                host.write_gpr(rd, (raw16 as i16 as i64) as u64);
            }
            // FMV.H.X fd, rs1 (NaN-boxed low 16 bits; marks FS Dirty)
            3 => {
                let raw16 = host.read_gpr(rs1) as u16;
                host.write_fpr(rd, NAN_BOX_F16_UPPER | u64::from(raw16));
            }
            // FCVT.S.H fd, fs1
            4 => {
                let _rm = resolve_rm(raw, host)?;
                let (res, flags) = rva23_fp::f16_to_f32(unbox_f16(host.read_fpr(rs1)));
                host.write_fpr(rd, NAN_BOX_F32_UPPER | u64::from(res));
                host.accrue_fflags(flags.bits());
            }
            // FCVT.D.H fd, fs1
            5 => {
                let _rm = resolve_rm(raw, host)?;
                let (res, flags) = rva23_fp::f16_to_f64(unbox_f16(host.read_fpr(rs1)));
                host.write_fpr(rd, res);
                host.accrue_fflags(flags.bits());
            }
            // FCVT.H.S fd, fs1
            6 => {
                let rm = resolve_rm(raw, host)?;
                let (res, flags) = rva23_fp::f32_to_f16(unbox_f32(host.read_fpr(rs1)), rm);
                host.write_fpr(rd, NAN_BOX_F16_UPPER | u64::from(res));
                host.accrue_fflags(flags.bits());
            }
            // FCVT.H.D fd, fs1
            7 => {
                let rm = resolve_rm(raw, host)?;
                let (res, flags) = rva23_fp::f64_to_f16(host.read_fpr(rs1), rm);
                host.write_fpr(rd, NAN_BOX_F16_UPPER | u64::from(res));
                host.accrue_fflags(flags.bits());
            }
            _ => return Err(ExtensionExecError::illegal_instruction()),
        }
        Ok(ExtensionExecOutcome::default())
    }
}

/// Returns a shared handle to the built-in ratified `Zfhmin` 1.0 module.
pub fn zfhmin_extension() -> Arc<dyn IsaExtension> {
    Arc::new(ZfhminExtension::new())
}
