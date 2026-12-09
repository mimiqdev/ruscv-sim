//! Built-in ratified `Zbs` 1.0 single-bit manipulation extension module (ADR-0005 Phase 2B).
//!
//! Covers `bclr[i]`, `bext[i]`, `binv[i]`, and `bset[i]` with single-source Phase 2
//! fast-path lowering.

use std::sync::Arc;

use crate::ext::{
    ContextStatusClass, EncodingClaim, ExtensionClass, ExtensionDescriptor, ExtensionExecError,
    ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction, FastExecutionGuard,
    FastLoweredOp, FastScalarImmOp, FastScalarRrOp, IsaExtension, TransactionBudget,
};

const CLAIMS: &[(u32, u32)] = &[
    (0xFE00_707F, 0x4800_1033), // 0: bclr
    (0xFE00_707F, 0x4800_5033), // 1: bext
    (0xFE00_707F, 0x6800_1033), // 2: binv
    (0xFE00_707F, 0x2800_1033), // 3: bset
    (0xFC00_707F, 0x4800_1013), // 4: bclri
    (0xFC00_707F, 0x4800_5013), // 5: bexti
    (0xFC00_707F, 0x6800_1013), // 6: binvi
    (0xFC00_707F, 0x2800_1013), // 7: bseti
];

/// Ratified RISC-V `Zbs` 1.0 extension.
#[derive(Debug)]
pub struct ZbsExtension {
    descriptor: ExtensionDescriptor,
}

impl ZbsExtension {
    /// Constructs the built-in `Zbs` 1.0 extension module.
    pub fn new() -> Self {
        Self {
            descriptor: ExtensionDescriptor {
                id: ExtensionId::new("zbs", "1.0"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: "Zbs".into(),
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

    #[inline]
    fn decode_lowered(instr: ExtensionInstruction) -> Option<FastLoweredOp> {
        let raw = instr.raw;
        let rd = ((raw >> 7) & 0x1F) as u8;
        let rs1 = ((raw >> 15) & 0x1F) as u8;
        let rs2 = ((raw >> 20) & 0x1F) as u8;
        let guard = FastExecutionGuard::None;
        match instr.claim_index {
            0 => Some(FastLoweredOp::ScalarRr {
                op: FastScalarRrOp::Bclr,
                rd,
                rs1,
                rs2,
                guard,
            }),
            1 => Some(FastLoweredOp::ScalarRr {
                op: FastScalarRrOp::Bext,
                rd,
                rs1,
                rs2,
                guard,
            }),
            2 => Some(FastLoweredOp::ScalarRr {
                op: FastScalarRrOp::Binv,
                rd,
                rs1,
                rs2,
                guard,
            }),
            3 => Some(FastLoweredOp::ScalarRr {
                op: FastScalarRrOp::Bset,
                rd,
                rs1,
                rs2,
                guard,
            }),
            4..=7 => {
                let op = match instr.claim_index {
                    4 => FastScalarImmOp::Bclri,
                    5 => FastScalarImmOp::Bexti,
                    6 => FastScalarImmOp::Binvi,
                    7 => FastScalarImmOp::Bseti,
                    _ => unreachable!(),
                };
                Some(FastLoweredOp::ScalarImm {
                    op,
                    rd,
                    rs1,
                    imm: ((raw >> 20) & 0x3F) as i32,
                    guard,
                })
            }
            _ => None,
        }
    }
}

impl Default for ZbsExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl IsaExtension for ZbsExtension {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.descriptor
    }

    fn supports_fast_lowering(&self) -> bool {
        true
    }

    fn lower_fast(&self, instr: ExtensionInstruction) -> Option<FastLoweredOp> {
        Self::decode_lowered(instr)
    }

    fn execute(
        &self,
        instr: ExtensionInstruction,
        host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        let Some(lowered) = Self::decode_lowered(instr) else {
            return Err(ExtensionExecError::illegal_instruction());
        };
        match lowered {
            FastLoweredOp::ScalarRr {
                op, rd, rs1, rs2, ..
            } => {
                let val = op.eval(host.read_gpr(rs1), host.read_gpr(rs2));
                host.write_gpr(rd, val);
            }
            FastLoweredOp::ScalarImm {
                op, rd, rs1, imm, ..
            } => {
                let val = op.eval(host.read_gpr(rs1), imm);
                host.write_gpr(rd, val);
            }
        }
        Ok(ExtensionExecOutcome::default())
    }
}

/// Returns a shared handle to the built-in ratified `Zbs` 1.0 module.
pub fn zbs_extension() -> Arc<dyn IsaExtension> {
    Arc::new(ZbsExtension::new())
}
