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
mod zvbb;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RvvSubmodule {
    Vsetvl,
    Mem,
    IntAlu,
    MaskPerm,
    Fp,
    Zvbb,
}

/// Optional ratified RVV sub-extension capabilities layered on top of RVV 1.0 (`V`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RvvFeatures {
    /// Ratified `Zvbb` 1.0 (Vector Basic Bit-Manipulation).
    pub zvbb: bool,
    /// Ratified `Zvfhmin` 1.0 (Vector Minimal Half-Precision Floating-Point).
    pub zvfhmin: bool,
}

impl RvvFeatures {
    /// Base RVV 1.0 (`V`) without optional vector sub-extensions.
    pub const NONE: Self = Self {
        zvbb: false,
        zvfhmin: false,
    };

    /// RVA23U64 ratified vector sub-extensions (`Zvbb` + `Zvfhmin`).
    pub const RVA23: Self = Self {
        zvbb: true,
        zvfhmin: true,
    };
}

/// Ratified RISC-V Vector 1.0 (`V`, `ELEN = 64`) extension module with optional `Zvbb`/`Zvfhmin`.
#[derive(Debug)]
pub struct RvvExtension {
    vlen: u32,
    features: RvvFeatures,
    descriptor: ExtensionDescriptor,
    dispatch: Vec<RvvSubmodule>,
}

impl RvvExtension {
    /// Constructs a ratified RVV 1.0 extension module with the given `vlen` (power of two in `128..=65536`).
    pub fn new(vlen: u32) -> Result<Self, ExtensionConfigError> {
        Self::new_with_features(vlen, RvvFeatures::NONE)
    }

    /// Constructs a ratified RVV 1.0 extension module with the given `vlen` and optional sub-extensions.
    pub fn new_with_features(
        vlen: u32,
        features: RvvFeatures,
    ) -> Result<Self, ExtensionConfigError> {
        let id = ExtensionId::new("rvv", "1.0");
        if !is_valid_vlen(vlen) {
            return Err(ExtensionConfigError::InvalidVlen {
                ext: id.to_string(),
                vlen,
            });
        }
        let vsetvl_claims = vsetvl::encoding_claims();
        let mem_claims = mem::encoding_claims();
        let int_alu_claims = int_alu::encoding_claims();
        let mask_perm_claims = mask_perm::encoding_claims();
        let fp_claims = fp::encoding_claims();
        let zvbb_claims = if features.zvbb {
            zvbb::encoding_claims()
        } else {
            Vec::new()
        };

        let total = vsetvl_claims.len()
            + mem_claims.len()
            + int_alu_claims.len()
            + mask_perm_claims.len()
            + fp_claims.len()
            + zvbb_claims.len();
        let mut encodings = Vec::with_capacity(total);
        let mut dispatch = Vec::with_capacity(total);
        for (submod, claims) in [
            (RvvSubmodule::Vsetvl, vsetvl_claims),
            (RvvSubmodule::Mem, mem_claims),
            (RvvSubmodule::IntAlu, int_alu_claims),
            (RvvSubmodule::MaskPerm, mask_perm_claims),
            (RvvSubmodule::Fp, fp_claims),
            (RvvSubmodule::Zvbb, zvbb_claims),
        ] {
            dispatch.resize(dispatch.len() + claims.len(), submod);
            encodings.extend(claims);
        }
        Ok(Self {
            vlen,
            features,
            dispatch,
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

    /// Enabled RVV sub-extension features (`Zvbb`, `Zvfhmin`).
    #[inline]
    pub const fn features(&self) -> RvvFeatures {
        self.features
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

    fn replay_capability_fingerprint(&self) -> String {
        format!(
            "vlen={},zvbb={},zvfhmin={}",
            self.vlen, self.features.zvbb, self.features.zvfhmin
        )
    }

    fn init_state(&self) -> Box<dyn ExtensionState> {
        Box::new(RvvState::new_validated(self.vlen))
    }

    fn execute(
        &self,
        instr: ExtensionInstruction,
        host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        match self.dispatch.get(instr.claim_index) {
            Some(RvvSubmodule::Vsetvl) => vsetvl::execute_vset(instr.raw, host),
            Some(RvvSubmodule::Mem) => mem::execute_mem(instr.raw, host),
            Some(RvvSubmodule::IntAlu) => int_alu::execute_int_alu(instr.raw, host),
            Some(RvvSubmodule::MaskPerm) => mask_perm::execute_mask_perm(instr.raw, host),
            Some(RvvSubmodule::Fp) => fp::execute_fp(instr.raw, host, self.features.zvfhmin),
            Some(RvvSubmodule::Zvbb) => zvbb::execute_zvbb(instr.raw, host),
            None => Err(ExtensionExecError::illegal_instruction()),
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

/// Returns a shared handle to a ratified RVV 1.0 module with the requested `vlen` and sub-extensions.
pub fn rvv_extension_with_features(
    vlen: u32,
    features: RvvFeatures,
) -> Result<Arc<dyn IsaExtension>, ExtensionConfigError> {
    Ok(Arc::new(RvvExtension::new_with_features(vlen, features)?))
}

/// Returns a shared handle to an RVA23 RVV 1.0 module (`V` + `Zvbb` + `Zvfhmin`) with `vlen`.
pub fn rvv_rva23_extension(vlen: u32) -> Result<Arc<dyn IsaExtension>, ExtensionConfigError> {
    rvv_extension_with_features(vlen, RvvFeatures::RVA23)
}

/// Returns a shared handle to the default ratified RVV 1.0 module (`VLEN = 128`, `ELEN = 64`).
pub fn rvv_extension_128() -> Arc<dyn IsaExtension> {
    Arc::new(RvvExtension::default())
}
