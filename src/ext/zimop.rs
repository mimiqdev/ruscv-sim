//! Built-in ratified `Zimop` 1.0 may-be-operations extension module (ADR-0005 Phase 2B).
//!
//! Covers `mop.r.0..31` and `mop.rr.0..7` (default semantics: write `0` to `rd`) with
//! single-source Phase 2 fast-path lowering.

use std::sync::Arc;

use crate::ext::{
    ContextStatusClass, EncodingClaim, ExtensionClass, ExtensionDescriptor, ExtensionExecError,
    ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction, FastExecutionGuard,
    FastLoweredOp, FastScalarRrOp, IsaExtension, TransactionBudget,
};

const CLAIMS: &[(u32, u32)] = &[
    (0xB3C0_707F, 0x81C0_4073), // 0: mop.r.0..31
    (0xB200_707F, 0x8200_4073), // 1: mop.rr.0..7
];

/// Ratified RISC-V `Zimop` 1.0 extension.
#[derive(Debug)]
pub struct ZimopExtension {
    descriptor: ExtensionDescriptor,
}

impl ZimopExtension {
    /// Constructs the built-in `Zimop` 1.0 extension module.
    pub fn new() -> Self {
        Self {
            descriptor: ExtensionDescriptor {
                id: ExtensionId::new("zimop", "1.0"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: "Zimop".into(),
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

impl Default for ZimopExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl IsaExtension for ZimopExtension {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.descriptor
    }

    fn supports_fast_lowering(&self) -> bool {
        true
    }

    fn lower_fast(&self, instr: ExtensionInstruction) -> Option<FastLoweredOp> {
        let rd = ((instr.raw >> 7) & 0x1F) as u8;
        Some(FastLoweredOp::ScalarRr {
            op: FastScalarRrOp::Zero,
            rd,
            rs1: 0,
            rs2: 0,
            guard: FastExecutionGuard::None,
        })
    }

    fn execute(
        &self,
        instr: ExtensionInstruction,
        host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        let rd = ((instr.raw >> 7) & 0x1F) as u8;
        host.write_gpr(rd, FastScalarRrOp::Zero.eval(0, 0));
        Ok(ExtensionExecOutcome::default())
    }
}

/// Returns a shared handle to the built-in ratified `Zimop` 1.0 module.
pub fn zimop_extension() -> Arc<dyn IsaExtension> {
    Arc::new(ZimopExtension::new())
}
