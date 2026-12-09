//! Built-in ratified `Zcb` 1.0 compressed basic extension module (ADR-0005 Phase 2C).
//!
//! Covers 16-bit compressed loads/stores (`c.lbu`, `c.lhu`, `c.lh`, `c.sb`, `c.sh`) and
//! compressed ALU/extension ops (`c.mul`, `c.zext.b`, `c.sext.b`, `c.zext.h`, `c.sext.h`,
//! `c.zext.w`, `c.not`). The 7 ALU ops opt into Phase 2 fast-path lowering.

use std::sync::Arc;

use crate::ext::{
    ContextStatusClass, EncodingClaim, ExtensionClass, ExtensionDescriptor, ExtensionExecError,
    ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction, FastExecutionGuard,
    FastLoweredOp, FastScalarRrOp, IsaExtension, TransactionBudget,
};
use crate::physical::PhysicalWidth;

const CLAIMS_16: &[(u16, u16)] = &[
    // C0 loads/stores (funct3 = 100, op = 00)
    (0xFC03, 0x8000), //  0: c.lbu rd', uimm2(rs1')
    (0xFC43, 0x8400), //  1: c.lhu rd', uimm1(rs1')
    (0xFC43, 0x8440), //  2: c.lh  rd', uimm1(rs1')
    (0xFC03, 0x8800), //  3: c.sb  rs2', uimm2(rs1')
    (0xFC43, 0x8C00), //  4: c.sh  rs2', uimm1(rs1')
    // C1 ALU (funct3 = 100, bits[12:10] = 111, op = 01)
    (0xFC63, 0x9C41), //  5: c.mul    rd', rs2'
    (0xFC7F, 0x9C61), //  6: c.zext.b rd'
    (0xFC7F, 0x9C65), //  7: c.sext.b rd'
    (0xFC7F, 0x9C69), //  8: c.zext.h rd'
    (0xFC7F, 0x9C6D), //  9: c.sext.h rd'
    (0xFC7F, 0x9C71), // 10: c.zext.w rd'
    (0xFC7F, 0x9C75), // 11: c.not    rd'
];

/// Ratified RISC-V `Zcb` 1.0 extension.
#[derive(Debug)]
pub struct ZcbExtension {
    descriptor: ExtensionDescriptor,
}

impl ZcbExtension {
    /// Constructs the built-in `Zcb` 1.0 extension module.
    pub fn new() -> Self {
        Self {
            descriptor: ExtensionDescriptor {
                id: ExtensionId::new("zcb", "1.0"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: "Zcb".into(),
                    spec_version: "1.0".into(),
                    ratified: true,
                    misa_bit: None,
                },
                encodings: CLAIMS_16
                    .iter()
                    .map(|&(mask, match_bits)| EncodingClaim::new_16(mask, match_bits))
                    .collect(),
                csrs: Vec::new(),
                has_state: false,
                context_status: ContextStatusClass::None,
                program_buffer_eligible: true,
                // Worst case: misaligned halfword store split into 2 byte accesses (Zicclsm):
                // 2 Sv39 translations + 2 snapshot reads + 2 writes + up to 2 rollback writes.
                budget: TransactionBudget {
                    max_data_translations: 2,
                    max_data_transactions: 6,
                },
            },
        }
    }

    #[inline]
    fn decode_alu_lowered(instr: ExtensionInstruction) -> Option<FastLoweredOp> {
        let p = instr.raw;
        let rd = (8 + ((p >> 7) & 0b111)) as u8;
        let rs2 = (8 + ((p >> 2) & 0b111)) as u8;
        let guard = FastExecutionGuard::None;
        let (op, r2) = match instr.claim_index {
            5 => (FastScalarRrOp::Mul, rs2),
            6 => (FastScalarRrOp::ZextB, 0),
            7 => (FastScalarRrOp::SextB, 0),
            8 => (FastScalarRrOp::ZextH, 0),
            9 => (FastScalarRrOp::SextH, 0),
            10 => (FastScalarRrOp::AddUw, 0),
            11 => (FastScalarRrOp::Not, 0),
            _ => return None,
        };
        Some(FastLoweredOp::ScalarRr {
            op,
            rd,
            rs1: rd,
            rs2: r2,
            guard,
        })
    }
}

impl Default for ZcbExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl IsaExtension for ZcbExtension {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.descriptor
    }

    fn supports_fast_lowering(&self) -> bool {
        true
    }

    fn lower_fast(&self, instr: ExtensionInstruction) -> Option<FastLoweredOp> {
        Self::decode_alu_lowered(instr)
    }

    fn execute(
        &self,
        instr: ExtensionInstruction,
        host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        if let Some(FastLoweredOp::ScalarRr {
            op, rd, rs1, rs2, ..
        }) = Self::decode_alu_lowered(instr)
        {
            let val = op.eval(host.read_gpr(rs1), host.read_gpr(rs2));
            host.write_gpr(rd, val);
            return Ok(ExtensionExecOutcome::default());
        }

        let p = instr.raw;
        let rs1 = (8 + ((p >> 7) & 0b111)) as u8;
        let reg2 = (8 + ((p >> 2) & 0b111)) as u8;
        let uimm2 = u64::from((((p >> 5) & 1) << 1) | ((p >> 6) & 1));
        let uimm1 = u64::from(((p >> 5) & 1) << 1);
        let base = host.read_gpr(rs1);

        match instr.claim_index {
            // c.lbu rd', uimm2(rs1')
            0 => {
                let raw = host.load(base.wrapping_add(uimm2), PhysicalWidth::Byte)?;
                host.write_gpr(reg2, u64::from(raw[0]));
            }
            // c.lhu / c.lh rd', uimm1(rs1')
            1 | 2 => {
                let addr = base.wrapping_add(uimm1);
                let val_u16 = if host.isa().has_rva23_scalar() && (addr & 1) != 0 {
                    let b0 = host.load(addr, PhysicalWidth::Byte)?[0];
                    let b1 = host.load(addr.wrapping_add(1), PhysicalWidth::Byte)?[0];
                    u16::from_le_bytes([b0, b1])
                } else {
                    let raw = host.load(addr, PhysicalWidth::Halfword)?;
                    u16::from_le_bytes([raw[0], raw[1]])
                };
                let val = if instr.claim_index == 1 {
                    u64::from(val_u16)
                } else {
                    (val_u16 as i16) as i64 as u64
                };
                host.write_gpr(reg2, val);
            }
            // c.sb rs2', uimm2(rs1')
            3 => {
                let byte = (host.read_gpr(reg2) & 0xFF) as u8;
                host.store(base.wrapping_add(uimm2), PhysicalWidth::Byte, &[byte])?;
            }
            // c.sh rs2', uimm1(rs1')
            4 => {
                let addr = base.wrapping_add(uimm1);
                let bytes = (host.read_gpr(reg2) as u16).to_le_bytes();
                if host.isa().has_rva23_scalar() && (addr & 1) != 0 {
                    host.store(addr, PhysicalWidth::Byte, &[bytes[0]])?;
                    host.store(addr.wrapping_add(1), PhysicalWidth::Byte, &[bytes[1]])?;
                } else {
                    host.store(addr, PhysicalWidth::Halfword, &bytes)?;
                }
            }
            _ => return Err(ExtensionExecError::illegal_instruction()),
        }
        Ok(ExtensionExecOutcome::default())
    }
}

/// Returns a shared handle to the built-in ratified `Zcb` 1.0 module.
pub fn zcb_extension() -> Arc<dyn IsaExtension> {
    Arc::new(ZcbExtension::new())
}
