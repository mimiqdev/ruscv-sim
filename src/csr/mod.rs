//! Control and Status Registers (CSR) module
//!
//! Implements RISC-V Control and Status Registers (CSRs) for privilege modes:
//! - Machine mode (M)
//! - Supervisor mode (S)
//! - User mode (U)

use crate::core::observation::{FpCsrAlias, FpCsrWrite};
use crate::core::PrivilegeMode;
use thiserror::Error;

/// CSR access error types
#[derive(Debug, Error, PartialEq)]
pub enum CsrError {
    #[error("CSR address {0:#x} not found")]
    InvalidAddress(u16),
    #[error("Insufficient privilege to access CSR {0:#x}")]
    PrivilegeViolation(u16),
    #[error("Virtual instruction exception accessing CSR {0:#x}")]
    VirtualInstruction(u16),
    #[error("CSR {0:#x} is read-only")]
    ReadOnly(u16),
    #[error("floating-point CSR {0:#x} is inaccessible while mstatus.FS is Off")]
    FpStateDisabled(u16),
}

mod access;
mod addrs;
mod aia;
mod aia_snapshot;
mod config;
mod snapshot;
mod storage;
mod view;

pub(crate) use addrs::SATP_ASID_IMPLEMENTED_MASK;
pub use addrs::{
    envcfg, hstatus, hvictl, hypervisor, is_fp_csr, machine, mhpmevent, mstatus, pmpcfg, stateen,
    supervisor, unprivileged, virtualization, CboInvalMode, COUNTEREN_MASK,
    COUNTEREN_MASK_SSCOFPMF, HEDELEG_MASK, HGATP_MODE_BARE, HGATP_MODE_SV39X4, HGATP_MODE_SV48X4,
    HGATP_MODE_SV57X4, HGATP_PPN_ALIGN_MASK, HGATP_PPN_MASK, HGATP_VMID_MASK, LCOFI_BIT,
    MCOUNTINHIBIT_MASK, MEDELEG_MASK, MEDELEG_MASK_HYPERVISOR, MISA_C_BIT, MISA_D_BIT, MISA_F_BIT,
    MISA_H_BIT, MISA_VALUE, MISA_V_BIT, MISA_X_BIT, PMPADDR_MASK, SATP_MODE_BARE, SATP_MODE_SV39,
    SATP_MODE_SV48, SATP_MODE_SV57, SGEI_BIT, SUPERVISOR_INTERRUPTS, VIRTUAL_SUPERVISOR_INTERRUPTS,
};
use addrs::{
    MACHINE_LINE_BITS, SATP_ASID_MASK, SEIP_BIT, SSIP_BIT, STIP_BIT, VSEI_BIT, VSSI_BIT, VSTI_BIT,
};
pub(crate) use aia::AiaFileKind;
pub use aia::{AiaMode, AIA_MAX_GEILEN};
pub(crate) use aia_snapshot::AIA_SNAPSHOT_SCHEMA_VERSION;
pub(crate) use storage::PmpBank;
pub use storage::{CsrAccess, CsrPermission, CsrSideEffects};
use storage::{CsrCapabilityOverrides, CsrStorage};

/// Control and Status Register File
#[derive(Debug, Clone)]
pub struct CsrFile {
    /// CSR storage (64-bit for RV64)
    pub(in crate::csr) csrs: CsrStorage,
    /// Internal subscribed transition journal; absent during ordinary execution.
    pub(in crate::csr) observed_writes: Option<Vec<CsrAccess>>,
    /// Aliased `fflags`/`frm` writes of the current instruction, collected
    /// only while observation is demanded (contract D9).
    pub(in crate::csr) observed_fp_csr_writes: Option<Vec<FpCsrWrite>>,
    /// Current privilege mode
    pub(in crate::csr) privilege: PrivilegeMode,
    /// Current virtualization mode (`V` bit: `true` in VS/VU-mode, always `false` in M-mode or when `!hypervisor`).
    pub(in crate::csr) virtualized: bool,
    /// Hart ID (hardware thread ID)
    #[allow(dead_code)]
    pub(in crate::csr) hart_id: u64,
    /// `mtime` at the start of the current instruction. Not `mcycle`.
    pub(in crate::csr) time: u64,
    /// Supervisor PLIC context line. ORed into SEIP on read. Not the software bit.
    pub(in crate::csr) seip_external: bool,
    /// IALIGN=32 mask rule for `mepc`/`sepc`. The `rv64imac` profile clears
    /// this flag so only bit 0 is masked on write (contract D5).
    pub(in crate::csr) epc_ialign32: bool,
    /// True when the selected profile has architectural floating-point state.
    /// It makes `mstatus.FS` writable and derives the read-only `SD` from it
    /// (contract D6).
    pub(in crate::csr) fp_enabled: bool,
    /// True when `IsaProfile::Rva23Scalar` is active, enabling writable
    /// `menvcfg`/`senvcfg` CBO control bits (`CBIE`, `CBCFE`, `CBZE`).
    pub(in crate::csr) rva23_scalar: bool,
    /// Monotonic counter bumped on `satp` writes, on `mstatus`/`sstatus`
    /// writes that change any translation-control bit (`SUM`, `MXR`, `MPRV`,
    /// `MPP`), and on routed CSR writes that signal `translation_epoch_changed`.
    /// Consumed by external tests and control-plane epoch checks.
    pub(in crate::csr) translation_epoch: u64,
    /// Monotonic counter bumped only on global TLB-affecting changes (PMP,
    /// `menvcfg`/`henvcfg`/`senvcfg` `ADUE`/`PBMTE`/`PMM`, `Svade`, `Svadu`,
    /// `Svnapot`, `max_paging_mode`,
    /// `hypervisor`, `reset`, and extension `translation_epoch_changed`).
    pub(in crate::csr) tlb_global_epoch: u64,
    /// Monotonic counter bumped on `satp` writes to deterministically
    /// invalidate `V=0` (`satp`) entries without flushing `V=1` guest entries.
    pub(in crate::csr) tlb_host_epoch: u64,
    /// Monotonic counter bumped on `vsatp` writes along with the active `hgatp.VMID`.
    pub(in crate::csr) tlb_vs_epoch: u64,
    pub(in crate::csr) tlb_vs_vmid: u16,
    /// Monotonic counter bumped on same-VMID `hgatp` writes along with that `VMID`.
    pub(in crate::csr) tlb_hgatp_epoch: u64,
    pub(in crate::csr) tlb_hgatp_vmid: u16,
    /// Composed `misa` value supplied by the Hart's extension registry, if any.
    pub(in crate::csr) composed_misa: Option<u64>,
    /// True when a ratified `VectorVs` extension is installed on the Hart.
    pub(in crate::csr) has_vector_vs: bool,
    /// True when at least one `ExtensionClass::Custom` extension is installed on the Hart.
    pub(in crate::csr) has_custom_extension: bool,
    /// Cached 2-bit `mstatus.XS` aggregates (`0=Off`, `1=Initial`, `2=Clean`, `3=Dirty`)
    /// split between non-custom (`StandardOrDraft`) and `Custom` extensions so guest
    /// `vsstatus.XS`/`SD` only hides `Custom` state when `mstateen0.C`/`hstateen0.C` is 0.
    pub(in crate::csr) xs_bits_non_custom: u8,
    pub(in crate::csr) xs_bits_custom: u8,
    /// Installed ISA profile mirrored from the Hart for O(1) control-plane sync checks.
    pub(in crate::csr) installed_isa: Option<crate::isa::IsaProfile>,
    /// Maximum supported virtual-memory paging mode enforced by `satp.MODE` WARL.
    pub(in crate::csr) max_paging_mode: crate::isa::MaxPagingMode,
    /// Configured PMP entry count (`Disabled` = 0 read-only-zero, `Sixteen` = 16 entries at G=0).
    pub(in crate::csr) pmp_entries: crate::isa::PmpEntries,
    /// True when Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`) is enabled on `menvcfg`/`senvcfg`.
    pub(in crate::csr) pointer_masking: bool,
    /// True when `Svinval` (`sinval.vma`, `sfence.w.inval`, `sfence.inval.ir`) is enabled.
    pub(in crate::csr) svinval: bool,
    /// True when `Svnapot` (64 KiB contiguous NAPOT leaf PTEs) is enabled.
    pub(in crate::csr) svnapot: bool,
    pub(in crate::csr) svade: bool,
    pub(in crate::csr) svadu: bool,
    /// True when `Smstateen`/`Ssstateen` 1.0 (`mstateen0..3`, `sstateen0..3`) is enabled.
    pub(in crate::csr) ssstateen: bool,
    /// True when `Sscofpmf` 1.0 (`scountovf`, `mhpmevent*` `OF`/`xINH`, `LCOFI`) is enabled.
    pub(in crate::csr) sscofpmf: bool,
    /// True when `H` Hypervisor 1.0 (`V` state, `h*`/`vs*` CSRs) is enabled.
    pub(in crate::csr) hypervisor: bool,
    /// Provenance of explicit capability overrides so `set_isa` preserves them.
    pub(in crate::csr) capability_overrides: CsrCapabilityOverrides,
    /// Monotonic counter bumped on effective PMP CSR or capability changes.
    pub(in crate::csr) pmp_epoch: u64,
    /// Latched when a routed CSR bank write signals `invalidate_fast_cache`.
    pub(in crate::csr) pending_fast_cache_invalidation: bool,
    /// Per-Hart AIA state (new CSRs and interrupt files), `None` when AIA is off.
    pub(in crate::csr) aia: Option<Box<aia::AiaState>>,
}

impl Default for CsrFile {
    fn default() -> Self {
        Self::new(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sip_includes_external_seip_only_under_the_delegation_mask() {
        let mut csr = CsrFile::new(0);
        csr.set_privilege(PrivilegeMode::Machine);
        csr.set_seip_external(true);
        assert_eq!(csr.read(supervisor::SIP).unwrap(), 0);
        csr.csrs.mideleg = 1 << 9;
        assert_eq!(csr.read(supervisor::SIP).unwrap(), 1 << 9);
        csr.set_seip_external(false);
        assert_eq!(csr.read(supervisor::SIP).unwrap(), 0);
        csr.csrs.mip = 1 << 9;
        assert_eq!(csr.read(supervisor::SIP).unwrap(), 1 << 9);
    }

    #[test]
    fn test_csr_file_creation() {
        let csr = CsrFile::new(0);
        assert_eq!(csr.get_privilege(), PrivilegeMode::Machine);
        assert_eq!(csr.hart_id, 0);
    }

    #[test]
    fn test_csr_read_mhartid() {
        let csr = CsrFile::new(42);
        let value = csr.read(machine::MHARTID).unwrap();
        assert_eq!(value, 42);
    }

    #[test]
    fn test_csr_write_mstatus() {
        let mut csr = CsrFile::new(0);
        csr.write(machine::MSTATUS, 0x1234_5678).unwrap();
        let value = csr.read(machine::MSTATUS).unwrap();
        // 0x1234_5678 sets MIE, SPIE, MPP = 2 (reserved, so MPP stays 0),
        // SUM, TVM, TW, and bits outside the writable set.  SXL and UXL
        // read 2.
        assert_eq!(value, 0x0000_000A_0034_0028);
    }

    #[test]
    fn test_csr_read_only() {
        let mut csr = CsrFile::new(0);
        let result = csr.write(machine::MHARTID, 100);
        assert!(matches!(result, Err(CsrError::ReadOnly(_))));
    }

    #[test]
    fn test_csr_privilege_violation() {
        let mut csr = CsrFile::new(0);
        csr.set_privilege(PrivilegeMode::User);

        // Try to read machine mode CSR from user mode
        let result = csr.read(machine::MSTATUS);
        assert!(matches!(result, Err(CsrError::PrivilegeViolation(_))));
    }

    #[test]
    fn test_csr_read_set() {
        let mut csr = CsrFile::new(0);
        // Use MEPC instead of MSTATUS to avoid masking issues
        csr.write(machine::MEPC, 0x1000).unwrap();

        let old = csr.read_set(machine::MEPC, 0x0100).unwrap();
        assert_eq!(old, 0x1000);

        let new = csr.read(machine::MEPC).unwrap();
        assert_eq!(new, 0x1100);
    }

    #[test]
    fn test_csr_read_clear() {
        let mut csr = CsrFile::new(0);
        // Use MEPC instead of MSTATUS to avoid masking issues
        csr.write(machine::MEPC, 0x1111).unwrap();

        let old = csr.read_clear(machine::MEPC, 0x0101).unwrap();
        assert_eq!(old, 0x1110);

        let new = csr.read(machine::MEPC).unwrap();
        assert_eq!(new, 0x1010);
    }

    #[test]
    fn test_csr_read_write() {
        let mut csr = CsrFile::new(0);
        csr.write(machine::MEPC, 0x1234).unwrap();

        let old = csr.read_write(machine::MEPC, 0x5678).unwrap();
        assert_eq!(old, 0x1234);

        let new = csr.read(machine::MEPC).unwrap();
        assert_eq!(new, 0x5678);
    }

    #[test]
    fn test_supervisor_csr_access() {
        let mut csr = CsrFile::new(0);
        csr.set_privilege(PrivilegeMode::Supervisor);

        // Supervisor can access supervisor CSRs
        // Bits 2, 4, 12 are not sstatus fields and VS is read-only 0; SPIE
        // sticks and UXL reads 2.
        csr.write(supervisor::SSTATUS, 0x1234).unwrap();
        let value = csr.read(supervisor::SSTATUS).unwrap();
        assert_eq!(value, 0x0000_0002_0000_0020);

        // But not machine CSRs
        let result = csr.read(machine::MSTATUS);
        assert!(matches!(result, Err(CsrError::PrivilegeViolation(_))));
    }

    #[test]
    fn test_csr_permission_from_address() {
        // Machine mode read-write CSRs (0x300-0x3FF with bits [11:10] != 11)
        assert_eq!(
            CsrPermission::from_address(machine::MSTATUS),
            CsrPermission::ReadWrite
        );

        // Machine mode read-only CSRs (0xF00-0xFFF with bits [11:10] == 11)
        assert_eq!(
            CsrPermission::from_address(machine::MHARTID),
            CsrPermission::ReadOnly
        );
    }

    #[test]
    fn adue_warl_and_translation_epochs_follow_stage_controls() {
        use envcfg::ADUE;
        let mut csr = CsrFile::new(0);
        csr.set_isa(crate::isa::IsaProfile::Rva23S64);
        csr.write(machine::MENVCFG, ADUE).unwrap();
        assert_eq!(csr.read(machine::MENVCFG).unwrap(), 0);
        assert!(!csr.hardware_ad_update(false));

        let mut csr = csr.with_svadu(true);
        assert_eq!(csr.read(machine::MENVCFG).unwrap(), 0);
        csr.write(hypervisor::HENVCFG, ADUE).unwrap();
        assert_eq!(csr.read(hypervisor::HENVCFG).unwrap(), 0);
        let epoch = csr.translation_epoch();
        csr.write(machine::MENVCFG, ADUE).unwrap();
        assert_eq!(csr.translation_epoch(), epoch + 1);
        assert!(csr.hardware_ad_update(false));
        assert!(!csr.hardware_ad_update(true));

        csr.write(hypervisor::HENVCFG, ADUE).unwrap();
        assert_eq!(csr.translation_epoch(), epoch + 2);
        assert!(csr.hardware_ad_update(true));
        csr.write(machine::MENVCFG, 0).unwrap();
        assert_eq!(csr.translation_epoch(), epoch + 3);
        assert_eq!(csr.read(hypervisor::HENVCFG).unwrap(), 0);
        assert!(!csr.hardware_ad_update(true));

        csr.write(machine::MENVCFG, ADUE).unwrap();
        csr.write(hypervisor::HENVCFG, ADUE).unwrap();
        csr.reset();
        assert_eq!(csr.read(machine::MENVCFG).unwrap(), 0);
        assert_eq!(csr.read(hypervisor::HENVCFG).unwrap(), 0);
        csr.write(machine::MENVCFG, ADUE).unwrap();
        assert_eq!(csr.read(hypervisor::HENVCFG).unwrap(), 0);
    }

    #[test]
    fn menvcfg_pbmte_is_writable_only_under_rva23_scalar_and_bumps_translation_epoch() {
        let mut base = CsrFile::new(0);
        base.set_isa(crate::isa::IsaProfile::Rv64ima);
        base.write(machine::MENVCFG, envcfg::PBMTE).unwrap();
        assert_eq!(base.read(machine::MENVCFG).unwrap() & envcfg::PBMTE, 0);
        assert!(!base.svpbmt_enabled());

        let mut rva23 = CsrFile::new(0);
        rva23.set_isa(crate::isa::IsaProfile::Rva23Scalar);
        let epoch0 = rva23.translation_epoch();
        rva23.write(machine::MENVCFG, envcfg::PBMTE).unwrap();
        assert_eq!(
            rva23.read(machine::MENVCFG).unwrap() & envcfg::PBMTE,
            envcfg::PBMTE
        );
        assert!(rva23.svpbmt_enabled());
        let epoch1 = rva23.translation_epoch();
        assert!(epoch1 > epoch0);

        rva23.read_clear(machine::MENVCFG, envcfg::PBMTE).unwrap();
        assert!(!rva23.svpbmt_enabled());
        assert!(rva23.translation_epoch() > epoch1);
    }
}

#[cfg(test)]
#[path = "stateen_sscofpmf_tests.rs"]
mod stateen_sscofpmf_tests;

#[cfg(test)]
#[path = "hypervisor_tests.rs"]
mod hypervisor_tests;
