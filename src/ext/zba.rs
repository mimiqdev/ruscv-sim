//! Built-in ratified `Zba` 1.0 address-generation extension module (ADR-0005 Phase 2B).
//!
//! Covers `add.uw`, `sh1add`, `sh2add`, `sh3add`, `sh1add.uw`, `sh2add.uw`, `sh3add.uw`,
//! and `slli.uw` with single-source Phase 2 fast-path lowering.

use std::sync::Arc;

use crate::ext::{
    ContextStatusClass, EncodingClaim, ExtensionClass, ExtensionDescriptor, ExtensionExecError,
    ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction, FastExecutionGuard,
    FastLoweredOp, FastScalarImmOp, FastScalarRrOp, IsaExtension, TransactionBudget,
};

const CLAIMS: &[(u32, u32)] = &[
    (0xFE00_707F, 0x2000_2033), // 0: sh1add
    (0xFE00_707F, 0x2000_4033), // 1: sh2add
    (0xFE00_707F, 0x2000_6033), // 2: sh3add
    (0xFE00_707F, 0x0800_003B), // 3: add.uw
    (0xFE00_707F, 0x2000_203B), // 4: sh1add.uw
    (0xFE00_707F, 0x2000_403B), // 5: sh2add.uw
    (0xFE00_707F, 0x2000_603B), // 6: sh3add.uw
    (0xFC00_707F, 0x0800_101B), // 7: slli.uw
];

/// Ratified RISC-V `Zba` 1.0 extension.
#[derive(Debug)]
pub struct ZbaExtension {
    descriptor: ExtensionDescriptor,
}

impl ZbaExtension {
    /// Constructs the built-in `Zba` 1.0 extension module.
    pub fn new() -> Self {
        Self {
            descriptor: ExtensionDescriptor {
                id: ExtensionId::new("zba", "1.0"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: "Zba".into(),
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
        let op = match instr.claim_index {
            0 => FastScalarRrOp::Sh1Add,
            1 => FastScalarRrOp::Sh2Add,
            2 => FastScalarRrOp::Sh3Add,
            3 => FastScalarRrOp::AddUw,
            4 => FastScalarRrOp::Sh1AddUw,
            5 => FastScalarRrOp::Sh2AddUw,
            6 => FastScalarRrOp::Sh3AddUw,
            7 => {
                let shamt = ((raw >> 20) & 0x3F) as i32;
                return Some(FastLoweredOp::ScalarImm {
                    op: FastScalarImmOp::SlliUw,
                    rd,
                    rs1,
                    imm: shamt,
                    guard,
                });
            }
            _ => return None,
        };
        Some(FastLoweredOp::ScalarRr {
            op,
            rd,
            rs1,
            rs2,
            guard,
        })
    }
}

impl Default for ZbaExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl IsaExtension for ZbaExtension {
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

/// Returns a shared handle to the built-in ratified `Zba` 1.0 module.
pub fn zba_extension() -> Arc<dyn IsaExtension> {
    Arc::new(ZbaExtension::new())
}
