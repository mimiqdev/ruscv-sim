//! Built-in ratified `Zbb` 1.0 basic bit-manipulation extension module (ADR-0005 Phase 2B).
//!
//! Covers `andn`, `orn`, `xnor`, `clz[w]`, `ctz[w]`, `cpop[w]`, `max[u]`, `min[u]`,
//! `sext.{b,h}`, `zext.h`, `rol[w]`, `ror[i][w]`, `orc.b`, and `rev8` with single-source
//! Phase 2 fast-path lowering.

use std::sync::Arc;

use crate::ext::{
    ContextStatusClass, EncodingClaim, ExtensionClass, ExtensionDescriptor, ExtensionExecError,
    ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction, FastExecutionGuard,
    FastLoweredOp, FastScalarImmOp, FastScalarRrOp, IsaExtension, TransactionBudget,
};

const CLAIMS: &[(u32, u32)] = &[
    (0xFE00_707F, 0x4000_7033), //  0: andn
    (0xFE00_707F, 0x4000_6033), //  1: orn
    (0xFE00_707F, 0x4000_4033), //  2: xnor
    (0xFE00_707F, 0x0A00_4033), //  3: min
    (0xFE00_707F, 0x0A00_5033), //  4: minu
    (0xFE00_707F, 0x0A00_6033), //  5: max
    (0xFE00_707F, 0x0A00_7033), //  6: maxu
    (0xFE00_707F, 0x6000_1033), //  7: rol
    (0xFE00_707F, 0x6000_5033), //  8: ror
    (0xFFF0_707F, 0x0800_403B), //  9: zext.h (rs2 == 0)
    (0xFE00_707F, 0x6000_103B), // 10: rolw
    (0xFE00_707F, 0x6000_503B), // 11: rorw
    (0xFFF0_707F, 0x6000_1013), // 12: clz
    (0xFFF0_707F, 0x6010_1013), // 13: ctz
    (0xFFF0_707F, 0x6020_1013), // 14: cpop
    (0xFFF0_707F, 0x6040_1013), // 15: sext.b
    (0xFFF0_707F, 0x6050_1013), // 16: sext.h
    (0xFFF0_707F, 0x2870_5013), // 17: orc.b
    (0xFFF0_707F, 0x6B80_5013), // 18: rev8
    (0xFC00_707F, 0x6000_5013), // 19: rori
    (0xFFF0_707F, 0x6000_101B), // 20: clzw
    (0xFFF0_707F, 0x6010_101B), // 21: ctzw
    (0xFFF0_707F, 0x6020_101B), // 22: cpopw
    (0xFE00_707F, 0x6000_501B), // 23: roriw
];

/// Ratified RISC-V `Zbb` 1.0 extension.
#[derive(Debug)]
pub struct ZbbExtension {
    descriptor: ExtensionDescriptor,
}

impl ZbbExtension {
    /// Constructs the built-in `Zbb` 1.0 extension module.
    pub fn new() -> Self {
        Self {
            descriptor: ExtensionDescriptor {
                id: ExtensionId::new("zbb", "1.0"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: "Zbb".into(),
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
            0 => FastScalarRrOp::Andn,
            1 => FastScalarRrOp::Orn,
            2 => FastScalarRrOp::Xnor,
            3 => FastScalarRrOp::Min,
            4 => FastScalarRrOp::Minu,
            5 => FastScalarRrOp::Max,
            6 => FastScalarRrOp::Maxu,
            7 => FastScalarRrOp::Rol,
            8 => FastScalarRrOp::Ror,
            9 => FastScalarRrOp::ZextH,
            10 => FastScalarRrOp::Rolw,
            11 => FastScalarRrOp::Rorw,
            12 => FastScalarRrOp::Clz,
            13 => FastScalarRrOp::Ctz,
            14 => FastScalarRrOp::Cpop,
            15 => FastScalarRrOp::SextB,
            16 => FastScalarRrOp::SextH,
            17 => FastScalarRrOp::OrcB,
            18 => FastScalarRrOp::Rev8,
            19 => {
                let shamt = ((raw >> 20) & 0x3F) as i32;
                return Some(FastLoweredOp::ScalarImm {
                    op: FastScalarImmOp::Rori,
                    rd,
                    rs1,
                    imm: shamt,
                    guard,
                });
            }
            20 => FastScalarRrOp::Clzw,
            21 => FastScalarRrOp::Ctzw,
            22 => FastScalarRrOp::Cpopw,
            23 => {
                let shamt = ((raw >> 20) & 0x1F) as i32;
                return Some(FastLoweredOp::ScalarImm {
                    op: FastScalarImmOp::Roriw,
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

impl Default for ZbbExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl IsaExtension for ZbbExtension {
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

/// Returns a shared handle to the built-in ratified `Zbb` 1.0 module.
pub fn zbb_extension() -> Arc<dyn IsaExtension> {
    Arc::new(ZbbExtension::new())
}
