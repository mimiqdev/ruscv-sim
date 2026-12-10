//! Built-in ratified RVV 1.0 (`V`) extension module (ADR-0005 Phase 3).
//!
//! Implements [`RvvState`], the 7 routed RVV CSRs (`vstart`, `vxsat`, `vxrm`, `vcsr`,
//! `vl`, `vtype`, `vlenb`), configuration instructions (`vsetvli`, `vsetivli`, `vsetvl`),
//! and §7 vector loads and stores (`LOAD-FP` / `STORE-FP`), plus §11-§16 vector
//! integer/fixed-point ALU, mask, reduction, move, slide, gather, compress, and
//! floating-point (`OPFVV` / `OPFVF`) operations.

mod fp;
mod int_alu;
mod mask_perm;
mod mem;
pub mod state;
mod vsetvl;

use std::sync::Arc;

use crate::csr::CsrError;
use crate::ext::{
    ContextStatusClass, CsrAccessContext, CsrRange, CsrSideEffects, CsrWriteOutcome,
    ExtensionClass, ExtensionConfigError, ExtensionDescriptor, ExtensionExecError,
    ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction, ExtensionState,
    IsaExtension, TransactionBudget,
};

pub use state::{
    is_valid_vlen, RvvState, RVV_DEFAULT_VLEN, RVV_ELEN, RVV_MAX_VLEN, RVV_MIN_VLEN, VTYPE_VILL,
};

/// `vstart` CSR address (Vector Start Position, unprivileged R/W).
pub const CSR_VSTART: u16 = 0x008;
/// `vxsat` CSR address (Vector Fixed-Point Saturation Flag, unprivileged R/W).
pub const CSR_VXSAT: u16 = 0x009;
/// `vxrm` CSR address (Vector Fixed-Point Rounding Mode, unprivileged R/W).
pub const CSR_VXRM: u16 = 0x00A;
/// `vcsr` CSR address (Vector Control and Status Register, unprivileged R/W).
pub const CSR_VCSR: u16 = 0x00F;
/// `vl` CSR address (Vector Length, unprivileged RO).
pub const CSR_VL: u16 = 0xC20;
/// `vtype` CSR address (Vector Data Type Register, unprivileged RO).
pub const CSR_VTYPE: u16 = 0xC21;
/// `vlenb` CSR address (Vector Register Length in Bytes, unprivileged RO).
pub const CSR_VLENB: u16 = 0xC22;

const RVV_MISA_V_BIT: u8 = b'V' - b'A'; // 21

/// Ratified RISC-V Vector 1.0 (`V`, `ELEN = 64`) extension module.
#[derive(Debug)]
pub struct RvvExtension {
    vlen: u32,
    descriptor: ExtensionDescriptor,
}

impl RvvExtension {
    /// Constructs a ratified RVV 1.0 extension module with the given `vlen` (power of two in `128..=65536`).
    pub fn new(vlen: u32) -> Result<Self, ExtensionConfigError> {
        let id = ExtensionId::new("rvv", "1.0");
        if !is_valid_vlen(vlen) {
            return Err(ExtensionConfigError::InvalidVlen {
                ext: id.to_string(),
                vlen,
            });
        }
        let mut encodings = vsetvl::encoding_claims();
        encodings.extend(mem::encoding_claims());
        encodings.extend(int_alu::encoding_claims());
        encodings.extend(mask_perm::encoding_claims());
        encodings.extend(fp::encoding_claims());
        Ok(Self {
            vlen,
            descriptor: ExtensionDescriptor {
                id,
                class: ExtensionClass::StandardOrDraft {
                    spec_name: "RVV".into(),
                    spec_version: "1.0".into(),
                    ratified: true,
                    misa_bit: Some(RVV_MISA_V_BIT),
                },
                encodings,
                csrs: vec![
                    CsrRange::single(CSR_VSTART),
                    CsrRange::single(CSR_VXSAT),
                    CsrRange::single(CSR_VXRM),
                    CsrRange::single(CSR_VCSR),
                    CsrRange::single(CSR_VL),
                    CsrRange::single(CSR_VTYPE),
                    CsrRange::single(CSR_VLENB),
                ],
                has_state: true,
                context_status: ContextStatusClass::VectorVs,
                program_buffer_eligible: false,
                // Worst-case per-element bounded footprint (ADR-0004 2026-12-10 amendment):
                // 2 Sv39 walks (10) + 11 snapshots + 11 writes + 10 rollbacks (32) = 42,
                // plus 12 worst-case fetch = 54 <= RVV_BOUNDED_MAX_GUEST_TRANSACTIONS_PER_TURN.
                budget: TransactionBudget {
                    max_data_translations: 2,
                    max_data_transactions: 32,
                },
            },
        })
    }

    /// Configured `VLEN` in bits (`128..=65536`).
    #[inline]
    pub const fn vlen(&self) -> u32 {
        self.vlen
    }
}

impl Default for RvvExtension {
    fn default() -> Self {
        Self::new(RVV_DEFAULT_VLEN).expect("default VLEN=128 is valid")
    }
}

impl IsaExtension for RvvExtension {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.descriptor
    }

    fn init_state(&self) -> Box<dyn ExtensionState> {
        Box::new(RvvState::new_validated(self.vlen))
    }

    fn execute(
        &self,
        instr: ExtensionInstruction,
        host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        match instr.raw & 0x7F {
            0x57 => {
                if ((instr.raw >> 12) & 0x7) == 0b111 {
                    vsetvl::execute_vset(instr.raw, host)
                } else if int_alu::handles(instr.raw) {
                    int_alu::execute_int_alu(instr.raw, host)
                } else if mask_perm::handles(instr.raw) {
                    mask_perm::execute_mask_perm(instr.raw, host)
                } else if fp::handles(instr.raw) {
                    fp::execute_fp(instr.raw, host)
                } else {
                    Err(ExtensionExecError::illegal_instruction())
                }
            }
            0x07 | 0x27 => mem::execute_mem(instr.raw, host),
            _ => Err(ExtensionExecError::illegal_instruction()),
        }
    }

    fn inspect_csr(
        &self,
        state: &dyn ExtensionState,
        addr: u16,
        _ctx: CsrAccessContext,
    ) -> Result<u64, CsrError> {
        let Some(st) = state.as_any().downcast_ref::<RvvState>() else {
            return Err(CsrError::InvalidAddress(addr));
        };
        match addr {
            CSR_VSTART => Ok(st.vstart()),
            CSR_VXSAT => Ok(u64::from(st.vxsat())),
            CSR_VXRM => Ok(u64::from(st.vxrm())),
            CSR_VCSR => Ok(st.vcsr()),
            CSR_VL => Ok(st.vl()),
            CSR_VTYPE => Ok(st.vtype()),
            CSR_VLENB => Ok(st.vlenb()),
            _ => Err(CsrError::InvalidAddress(addr)),
        }
    }

    fn read_csr(
        &self,
        state: &mut dyn ExtensionState,
        addr: u16,
        ctx: CsrAccessContext,
    ) -> Result<u64, CsrError> {
        self.inspect_csr(state, addr, ctx)
    }

    fn write_csr(
        &self,
        state: &mut dyn ExtensionState,
        addr: u16,
        value: u64,
        _ctx: CsrAccessContext,
    ) -> Result<CsrWriteOutcome, CsrError> {
        if matches!(addr, CSR_VL | CSR_VTYPE | CSR_VLENB) {
            return Err(CsrError::ReadOnly(addr));
        }
        let Some(st) = state.as_any_mut().downcast_mut::<RvvState>() else {
            return Err(CsrError::InvalidAddress(addr));
        };
        let new_value = match addr {
            CSR_VSTART => {
                st.set_vstart(value);
                st.vstart()
            }
            CSR_VXSAT => {
                st.set_vxsat((value & 1) != 0);
                u64::from(st.vxsat())
            }
            CSR_VXRM => {
                st.set_vxrm((value & 0x3) as u8);
                u64::from(st.vxrm())
            }
            CSR_VCSR => {
                st.set_vcsr(value);
                st.vcsr()
            }
            _ => return Err(CsrError::InvalidAddress(addr)),
        };
        Ok(CsrWriteOutcome {
            new_value,
            side_effects: CsrSideEffects {
                vs_status_changed: true,
                ..Default::default()
            },
        })
    }
}

/// Returns a shared handle to a ratified RVV 1.0 module with the requested `vlen` (`128..=65536`).
pub fn rvv_extension(vlen: u32) -> Result<Arc<dyn IsaExtension>, ExtensionConfigError> {
    Ok(Arc::new(RvvExtension::new(vlen)?))
}

/// Returns a shared handle to the default ratified RVV 1.0 module (`VLEN = 128`, `ELEN = 64`).
pub fn rvv_extension_128() -> Arc<dyn IsaExtension> {
    Arc::new(RvvExtension::default())
}
