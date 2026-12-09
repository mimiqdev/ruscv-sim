//! Built-in ratified `Zicond` (`czero.eqz`, `czero.nez`) extension module (ADR-0005 Phase 2).
//!
//! Shares major opcode `OP` (`0x33`, `funct7 = 0x07`, `funct3 = 0b101 / 0b111`) with the
//! frozen scalar nucleus and supplies optional Phase 2 fast-path lowering backed by the
//! single-source [`FastScalarRrOp::eval`] function.

use std::sync::Arc;

use crate::ext::{
    ContextStatusClass, EncodingClaim, ExtensionClass, ExtensionDescriptor, ExtensionExecError,
    ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction, FastExecutionGuard,
    FastLoweredOp, FastScalarRrOp, IsaExtension, TransactionBudget,
};

const MASK_OP_FUNCT7_FUNCT3: u32 = 0xFE00_707F;
const MATCH_CZERO_EQZ: u32 = 0x0E00_5033;
const MATCH_CZERO_NEZ: u32 = 0x0E00_7033;

/// Ratified RISC-V `Zicond` 1.0 extension (`czero.eqz`, `czero.nez`).
#[derive(Debug)]
pub struct ZicondExtension {
    descriptor: ExtensionDescriptor,
}

impl ZicondExtension {
    /// Constructs the built-in `Zicond` 1.0 extension module.
    pub fn new() -> Self {
        Self {
            descriptor: ExtensionDescriptor {
                id: ExtensionId::new("zicond", "1.0"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: "Zicond".into(),
                    spec_version: "1.0".into(),
                    ratified: true,
                    misa_bit: None,
                },
                encodings: vec![
                    EncodingClaim::new_32(MASK_OP_FUNCT7_FUNCT3, MATCH_CZERO_EQZ),
                    EncodingClaim::new_32(MASK_OP_FUNCT7_FUNCT3, MATCH_CZERO_NEZ),
                ],
                csrs: Vec::new(),
                has_state: false,
                context_status: ContextStatusClass::None,
                program_buffer_eligible: true,
                budget: TransactionBudget::ZERO,
            },
        }
    }

    #[inline]
    fn decode_op(raw: u32) -> Option<(FastScalarRrOp, u8, u8, u8)> {
        let op = match raw & MASK_OP_FUNCT7_FUNCT3 {
            MATCH_CZERO_EQZ => FastScalarRrOp::CzeroEqz,
            MATCH_CZERO_NEZ => FastScalarRrOp::CzeroNez,
            _ => return None,
        };
        let rd = ((raw >> 7) & 0x1F) as u8;
        let rs1 = ((raw >> 15) & 0x1F) as u8;
        let rs2 = ((raw >> 20) & 0x1F) as u8;
        Some((op, rd, rs1, rs2))
    }
}

impl Default for ZicondExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl IsaExtension for ZicondExtension {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.descriptor
    }

    fn supports_fast_lowering(&self) -> bool {
        true
    }

    fn lower_fast(&self, instr: ExtensionInstruction) -> Option<FastLoweredOp> {
        let (op, rd, rs1, rs2) = Self::decode_op(instr.raw)?;
        Some(FastLoweredOp::ScalarRr {
            op,
            rd,
            rs1,
            rs2,
            guard: FastExecutionGuard::None,
        })
    }

    fn execute(
        &self,
        instr: ExtensionInstruction,
        host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        let Some((op, rd, rs1, rs2)) = Self::decode_op(instr.raw) else {
            return Err(ExtensionExecError::illegal_instruction());
        };
        let r1 = host.read_gpr(rs1);
        let r2 = host.read_gpr(rs2);
        host.write_gpr(rd, op.eval(r1, r2));
        Ok(ExtensionExecOutcome::default())
    }
}

/// Returns a shared handle to the built-in ratified `Zicond` 1.0 module.
pub fn zicond_extension() -> Arc<dyn IsaExtension> {
    Arc::new(ZicondExtension::new())
}
