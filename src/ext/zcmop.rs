//! Built-in ratified `Zcmop` 1.0 compressed may-be-operations extension module (ADR-0005 Phase 2C).
//!
//! Covers `c.mop.1`, `c.mop.3`, `c.mop.5`, `c.mop.7`, `c.mop.9`, `c.mop.11`, `c.mop.13`, and
//! `c.mop.15` (default semantics: architectural NOP) with single-source Phase 2 fast-path lowering.

use std::sync::Arc;

use crate::ext::{
    ContextStatusClass, EncodingClaim, ExtensionClass, ExtensionDescriptor, ExtensionExecError,
    ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction, FastLoweredOp,
    FastScalarRrOp, IsaExtension, TransactionBudget,
};

/// 16-bit `(mask, match)` for `c.mop.N` (`op = 01`, `funct3 = 011`, `imm = 0`, odd `N < 16`).
const ZCMOP_MASK: u16 = 0xF8FF;
const ZCMOP_MATCH: u16 = 0x6081;

/// Ratified RISC-V `Zcmop` 1.0 extension.
#[derive(Debug)]
pub struct ZcmopExtension {
    descriptor: ExtensionDescriptor,
}

impl ZcmopExtension {
    /// Constructs the built-in `Zcmop` 1.0 extension module.
    pub fn new() -> Self {
        Self {
            descriptor: ExtensionDescriptor {
                id: ExtensionId::new("zcmop", "1.0"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: "Zcmop".into(),
                    spec_version: "1.0".into(),
                    ratified: true,
                    misa_bit: None,
                },
                encodings: vec![EncodingClaim::new_16(ZCMOP_MASK, ZCMOP_MATCH)],
                csrs: Vec::new(),
                has_state: false,
                context_status: ContextStatusClass::None,
                program_buffer_eligible: true,
                budget: TransactionBudget::ZERO,
            },
        }
    }
}

impl Default for ZcmopExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl IsaExtension for ZcmopExtension {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.descriptor
    }

    fn supports_fast_lowering(&self) -> bool {
        true
    }

    fn lower_fast(&self, _instr: ExtensionInstruction) -> Option<FastLoweredOp> {
        Some(FastLoweredOp::ScalarRr {
            op: FastScalarRrOp::Zero,
            rd: 0,
            rs1: 0,
            rs2: 0,
        })
    }

    fn execute(
        &self,
        instr: ExtensionInstruction,
        host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        let Some(lowered) = self.lower_fast(instr) else {
            return Err(ExtensionExecError::illegal_instruction());
        };
        lowered.apply(host);
        Ok(ExtensionExecOutcome::default())
    }
}

/// Returns a shared handle to the built-in ratified `Zcmop` 1.0 module.
pub fn zcmop_extension() -> Arc<dyn IsaExtension> {
    Arc::new(ZcmopExtension::new())
}
