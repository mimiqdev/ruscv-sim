//! Built-in ratified `Zawrs` 1.0 wait-on-reservation-set extension module (ADR-0005 Phase 2B).
//!
//! Covers `wrs.nto` (`0x00D0_0073`) and `wrs.sto` (`0x01D0_0073`), retiring cleanly on the
//! exact single-step path without clearing an active LR reservation.

use std::sync::Arc;

use crate::ext::{
    ContextStatusClass, EncodingClaim, ExtensionClass, ExtensionDescriptor, ExtensionExecError,
    ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction, IsaExtension,
    TransactionBudget,
};

const CLAIMS: &[(u32, u32)] = &[
    (0xFFFF_FFFF, 0x00D0_0073), // wrs.nto
    (0xFFFF_FFFF, 0x01D0_0073), // wrs.sto
];

/// Ratified RISC-V `Zawrs` 1.0 extension.
#[derive(Debug)]
pub struct ZawrsExtension {
    descriptor: ExtensionDescriptor,
}

impl ZawrsExtension {
    /// Constructs the built-in `Zawrs` 1.0 extension module.
    pub fn new() -> Self {
        Self {
            descriptor: ExtensionDescriptor {
                id: ExtensionId::new("zawrs", "1.0"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: "Zawrs".into(),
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

impl Default for ZawrsExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl IsaExtension for ZawrsExtension {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.descriptor
    }

    fn yields_smp_slice(&self, _instr: ExtensionInstruction) -> bool {
        true
    }

    fn execute(
        &self,
        _instr: ExtensionInstruction,
        _host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        Ok(ExtensionExecOutcome::default())
    }
}

/// Returns a shared handle to the built-in ratified `Zawrs` 1.0 module.
pub fn zawrs_extension() -> Arc<dyn IsaExtension> {
    Arc::new(ZawrsExtension::new())
}
