//! Built-in ratified `Zicbom` / `Zicboz` 1.0 cache-block operations module (ADR-0005 Phase 2C).
//!
//! Covers `cbo.inval`, `cbo.clean`, `cbo.flush`, and `cbo.zero` via
//! [`ExtensionHost::execute_cache_block_op`].

use std::sync::Arc;

use crate::ext::{
    CacheBlockOp, ContextStatusClass, EncodingClaim, ExtensionClass, ExtensionDescriptor,
    ExtensionExecError, ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction,
    IsaExtension, TransactionBudget,
};

const CLAIMS: &[(u32, u32)] = &[
    (0xFFF0_7FFF, 0x0000_200F), // 0: cbo.inval
    (0xFFF0_7FFF, 0x0010_200F), // 1: cbo.clean
    (0xFFF0_7FFF, 0x0020_200F), // 2: cbo.flush
    (0xFFF0_7FFF, 0x0040_200F), // 3: cbo.zero
];

/// Ratified RISC-V `Zicbom` / `Zicboz` 1.0 extension.
#[derive(Debug)]
pub struct ZicbomExtension {
    descriptor: ExtensionDescriptor,
}

impl ZicbomExtension {
    /// Constructs the built-in `Zicbom`/`Zicboz` 1.0 extension module.
    pub fn new() -> Self {
        Self {
            descriptor: ExtensionDescriptor {
                id: ExtensionId::new("zicbom-zicboz", "1.0"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: "Zicbom/Zicboz".into(),
                    spec_version: "1.0".into(),
                    ratified: true,
                    misa_bit: None,
                },
                encodings: CLAIMS
                    .iter()
                    .map(|&(mask, match_bits)| {
                        EncodingClaim::new_32(mask, match_bits).with_memory_access()
                    })
                    .collect(),
                csrs: Vec::new(),
                has_state: false,
                context_status: ContextStatusClass::None,
                program_buffer_eligible: false,
                // Worst case: cbo.zero emits 8 aligned doubleword writes + 1 Sv39 translation.
                budget: TransactionBudget {
                    max_data_translations: 1,
                    max_data_transactions: 8,
                },
            },
        }
    }
}

impl Default for ZicbomExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl IsaExtension for ZicbomExtension {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.descriptor
    }

    fn execute(
        &self,
        instr: ExtensionInstruction,
        host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        let op = match instr.claim_index {
            0 => CacheBlockOp::Inval,
            1 => CacheBlockOp::Clean,
            2 => CacheBlockOp::Flush,
            3 => CacheBlockOp::Zero,
            _ => return Err(ExtensionExecError::illegal_instruction()),
        };
        let rs1 = ((instr.raw >> 15) & 0x1F) as u8;
        let vaddr = host.read_gpr(rs1);
        host.execute_cache_block_op(op, vaddr)?;
        Ok(ExtensionExecOutcome::default())
    }
}

/// Returns a shared handle to the built-in ratified `Zicbom`/`Zicboz` 1.0 module.
pub fn zicbom_extension() -> Arc<dyn IsaExtension> {
    Arc::new(ZicbomExtension::new())
}
