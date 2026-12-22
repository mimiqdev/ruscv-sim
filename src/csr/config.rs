//! `CsrFile` construction, reset, capability configuration, HPM accounting, and interrupt line updates.

use super::aia::AiaState;
use super::*;

impl CsrFile {
    /// Full architectural CSR file comparison for parity tests, covering every
    /// backed CSR register (`mcountinhibit`, PMP, HPM, stateen, H/VS, timers).
    #[cfg(test)]
    pub(crate) fn assert_eq_full(&self, other: &Self, label: &str) {
        assert_eq!(
            self.csrs.mcountinhibit, other.csrs.mcountinhibit,
            "{label}: csr mcountinhibit"
        );
        assert_eq!(self.csrs, other.csrs, "{label}: full CsrStorage mismatch");
        assert_eq!(self.privilege, other.privilege, "{label}: csr privilege");
        assert_eq!(
            self.virtualized, other.virtualized,
            "{label}: csr virtualized"
        );
        assert_eq!(self.hart_id, other.hart_id, "{label}: csr hart_id");
        assert_eq!(self.time, other.time, "{label}: csr time");
        assert_eq!(
            self.seip_external, other.seip_external,
            "{label}: csr seip_external"
        );
        assert_eq!(
            self.xs_bits_non_custom, other.xs_bits_non_custom,
            "{label}: csr xs_bits_non_custom"
        );
        assert_eq!(
            self.xs_bits_custom, other.xs_bits_custom,
            "{label}: csr xs_bits_custom"
        );
        assert_eq!(
            self.epc_ialign32, other.epc_ialign32,
            "{label}: csr epc_ialign32"
        );
        assert_eq!(self.fp_enabled, other.fp_enabled, "{label}: csr fp_enabled");
        assert_eq!(
            self.rva23_scalar, other.rva23_scalar,
            "{label}: csr rva23_scalar"
        );
        assert_eq!(
            self.max_paging_mode, other.max_paging_mode,
            "{label}: csr max_paging_mode"
        );
        assert_eq!(
            self.pmp_entries, other.pmp_entries,
            "{label}: csr pmp_entries"
        );
        assert_eq!(
            self.pointer_masking, other.pointer_masking,
            "{label}: csr pointer_masking"
        );
        assert_eq!(self.svinval, other.svinval, "{label}: csr svinval");
        assert_eq!(self.svnapot, other.svnapot, "{label}: csr svnapot");
        assert_eq!(self.svade, other.svade, "{label}: csr svade");
        assert_eq!(self.svadu, other.svadu, "{label}: csr svadu");
        assert_eq!(self.ssstateen, other.ssstateen, "{label}: csr ssstateen");
        assert_eq!(self.sscofpmf, other.sscofpmf, "{label}: csr sscofpmf");
        assert_eq!(self.hypervisor, other.hypervisor, "{label}: csr hypervisor");
        assert_eq!(self.aia, other.aia, "{label}: csr aia");
    }

    /// Create a new CSR file
    pub fn new(hart_id: u64) -> Self {
        let csrs = CsrStorage::new(hart_id, MISA_VALUE);

        Self {
            csrs,
            observed_writes: None,
            observed_fp_csr_writes: None,
            privilege: PrivilegeMode::Machine,
            virtualized: false,
            hart_id,
            time: 0,
            seip_external: false,
            epc_ialign32: true,
            fp_enabled: false,
            rva23_scalar: false,
            translation_epoch: 0,
            tlb_global_epoch: 0,
            tlb_host_epoch: 0,
            tlb_vs_epoch: 0,
            tlb_vs_vmid: 0,
            tlb_hgatp_epoch: 0,
            tlb_hgatp_vmid: 0,
            composed_misa: None,
            has_vector_vs: false,
            has_custom_extension: false,
            xs_bits_non_custom: 0,
            xs_bits_custom: 0,
            installed_isa: None,
            max_paging_mode: crate::isa::MaxPagingMode::Sv39,
            pmp_entries: crate::isa::PmpEntries::Disabled,
            pointer_masking: false,
            svinval: false,
            svnapot: false,
            svade: false,
            svadu: false,
            ssstateen: false,
            sscofpmf: false,
            hypervisor: false,
            capability_overrides: CsrCapabilityOverrides::default(),
            pmp_epoch: 0,
            pending_fast_cache_invalidation: false,
            aia: None,
        }
    }

    #[inline]
    pub(super) fn effective_misa(&self) -> u64 {
        let base = self.composed_misa.unwrap_or_else(|| {
            self.installed_isa
                .map_or(MISA_VALUE, |isa| isa.misa_value())
        });
        if self.hypervisor {
            base | MISA_H_BIT
        } else {
            base & !MISA_H_BIT
        }
    }

    /// Resets architectural CSR values (including all `pmpcfg*` lock bits and `pmpaddr*`)
    /// to their power-on state while preserving installed capability metadata
    /// (`installed_isa`, `max_paging_mode`, `pmp_entries`, and extension layout).
    pub fn reset(&mut self) {
        let misa = self.effective_misa();
        self.csrs = CsrStorage::new(self.hart_id, misa);
        self.privilege = PrivilegeMode::Machine;
        self.virtualized = false;
        self.time = 0;
        self.seip_external = false;
        self.translation_epoch = self.translation_epoch.wrapping_add(1);
        self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
        self.pmp_epoch = self.pmp_epoch.wrapping_add(1);
        self.pending_fast_cache_invalidation = true;
        self.observed_writes = None;
        self.observed_fp_csr_writes = None;
        if let Some(aia) = self.aia.as_deref_mut() {
            aia.reset_state();
        }
        if self.hypervisor {
            let mut mideleg = VIRTUAL_SUPERVISOR_INTERRUPTS;
            if self.sgei_enabled() {
                mideleg |= SGEI_BIT;
            }
            self.csrs.mideleg = mideleg;
        }
        self.sync_xs_sd();
    }

    /// Installs extension CSR metadata (`composed_misa`, `has_vector_vs`,
    /// `has_custom_extension`, and cached 2-bit `xs_bits`) from the Hart without
    /// holding any extension registry or state.
    pub(crate) fn set_extension_layout(
        &mut self,
        composed_misa: Option<u64>,
        has_vector_vs: bool,
        has_custom_extension: bool,
        xs_bits: (u8, u8),
    ) {
        self.composed_misa = composed_misa;
        self.has_vector_vs = has_vector_vs;
        self.has_custom_extension = has_custom_extension;
        self.xs_bits_non_custom = xs_bits.0 & 0b11;
        self.xs_bits_custom = xs_bits.1 & 0b11;
        if composed_misa.is_some() {
            self.csrs.misa = self.effective_misa();
        }
        self.csrs.mstateen[0] &= self.mstateen0_writable_mask();
        if self.hypervisor {
            self.csrs.hstateen[0] &= self.mstateen0_writable_mask();
        } else {
            self.csrs.hstateen[0] = 0;
        }
        self.csrs.sstateen[0] &= self.sstateen0_writable_mask();
        self.pending_fast_cache_invalidation = false;
        self.sync_xs_sd();
    }

    /// True when the cached extension CSR metadata matches the Hart's current registry.
    #[inline]
    pub(crate) fn extension_layout_matches(
        &self,
        composed_misa: Option<u64>,
        has_vector_vs: bool,
        has_custom_extension: bool,
        isa: crate::isa::IsaProfile,
    ) -> bool {
        self.installed_isa == Some(isa)
            && self.composed_misa == composed_misa
            && self.has_vector_vs == has_vector_vs
            && self.has_custom_extension == has_custom_extension
    }

    /// Cached 2-bit `mstatus.XS` status (`0=Off`, `1=Initial`, `2=Clean`, `3=Dirty`).
    #[inline]
    pub(crate) fn xs_bits(&self) -> u8 {
        self.xs_bits_non_custom.max(self.xs_bits_custom)
    }

    /// Cached `(non_custom_xs, custom_xs)` 2-bit aggregates.
    #[inline]
    pub(crate) fn xs_bits_split(&self) -> (u8, u8) {
        (self.xs_bits_non_custom, self.xs_bits_custom)
    }

    /// Updates cached `(non_custom_xs, custom_xs)` aggregates and re-synthesizes `mstatus`/`vsstatus`.
    #[inline]
    pub(crate) fn set_xs_bits_split(&mut self, non_custom: u8, custom: u8) {
        self.xs_bits_non_custom = non_custom & 0b11;
        self.xs_bits_custom = custom & 0b11;
        self.sync_xs_sd();
    }

    /// True if a ratified `ContextStatusClass::VectorVs` module is installed.
    #[inline]
    pub(crate) fn has_vector_vs(&self) -> bool {
        self.has_vector_vs
    }

    /// True when a `VectorVs` module is installed and Hart-owned `mstatus.VS != Off`
    /// (and `vsstatus.VS != Off` when `virtualized == true`).
    #[inline]
    pub(crate) fn vector_state_enabled_in_mode(&self, virtualized: bool) -> bool {
        self.has_vector_vs
            && (self.csrs.mstatus & mstatus::VS) != mstatus::VS_OFF
            && (!virtualized || (self.csrs.vsstatus & mstatus::VS) != mstatus::VS_OFF)
    }

    /// True when a `VectorVs` module is installed and Hart-owned `mstatus.VS != Off`
    /// (and `vsstatus.VS != Off` when `V == 1`).
    #[inline]
    pub(crate) fn vector_state_enabled(&self) -> bool {
        self.vector_state_enabled_in_mode(self.virtualized)
    }

    /// Transitions Hart-owned `mstatus.VS` (and `vsstatus.VS` when `virtualized == true`)
    /// to `Dirty` and updates `SD` (ADR-0005 §2.2.5).
    pub(crate) fn mark_vs_dirty_in_mode(&mut self, virtualized: bool) {
        if self.has_vector_vs {
            let status = self.csrs.mstatus;
            let next_mstatus =
                self.legal_mstatus(status, (status & !mstatus::VS) | mstatus::VS_DIRTY);
            if next_mstatus != status {
                self.set_mstatus(next_mstatus);
            }
            if virtualized {
                let vsstatus = self.csrs.vsstatus;
                let next_vsstatus =
                    self.legal_vsstatus(vsstatus, (vsstatus & !mstatus::VS) | mstatus::VS_DIRTY);
                if next_vsstatus != vsstatus {
                    self.set_vsstatus(next_vsstatus);
                }
            }
        }
    }

    /// Transitions Hart-owned `mstatus.VS` (and `vsstatus.VS` when `V == 1`) to `Dirty`
    /// and updates `SD` (ADR-0005 §2.2.5).
    pub(crate) fn mark_vs_dirty(&mut self) {
        self.mark_vs_dirty_in_mode(self.virtualized);
    }

    /// True when `mstatus.FS != Off` (and `vsstatus.FS != Off` when `virtualized == true`).
    #[inline]
    pub(crate) fn fp_state_not_off_in_mode(&self, virtualized: bool) -> bool {
        (self.csrs.mstatus & mstatus::FS) != mstatus::FS_OFF
            && (!virtualized || (self.csrs.vsstatus & mstatus::FS) != mstatus::FS_OFF)
    }

    /// True when `mstatus.FS != Off` (and `vsstatus.FS != Off` when `V == 1`).
    #[inline]
    pub(crate) fn fp_state_not_off(&self) -> bool {
        (self.csrs.mstatus & mstatus::FS) != mstatus::FS_OFF && self.vs_fp_state_not_off()
    }

    /// True when `V == 0` or `vsstatus.FS != Off` (the virtual-supervisor half of
    /// the dual FP-state gate; `mstatus.FS` is checked separately in `fp_encoding_is_legal`).
    #[inline]
    pub(crate) fn vs_fp_state_not_off(&self) -> bool {
        !self.virtualized || (self.csrs.vsstatus & mstatus::FS) != mstatus::FS_OFF
    }

    /// Transitions Hart-owned `mstatus.FS` (and `vsstatus.FS` when `virtualized == true`)
    /// to `Dirty`.
    pub(crate) fn mark_fs_dirty_in_mode(&mut self, virtualized: bool) {
        let status = self.csrs.mstatus;
        if (status & mstatus::FS) != mstatus::FS_DIRTY {
            self.set_mstatus(status | mstatus::FS_DIRTY);
        }
        if virtualized && (self.csrs.vsstatus & mstatus::FS) != mstatus::FS_DIRTY {
            let vs = self.csrs.vsstatus | mstatus::FS_DIRTY;
            self.set_vsstatus(vs);
        }
    }

    /// Transitions Hart-owned `mstatus.FS` (and `vsstatus.FS` when `V == 1`) to `Dirty`.
    pub(crate) fn mark_fs_dirty(&mut self) {
        self.mark_fs_dirty_in_mode(self.virtualized);
    }

    /// True when custom extension state (`XS`) is visible to VS/VU-mode under `Smstateen`/`Ssstateen`.
    #[inline]
    pub(crate) fn guest_custom_xs_visible(&self) -> bool {
        !self.ssstateen
            || ((self.csrs.mstateen[0] & stateen::C) != 0
                && (self.csrs.hstateen[0] & stateen::C) != 0)
    }

    /// Guest-visible `XS` summary bits for `vsstatus.XS` / `vsstatus.SD`.
    #[inline]
    pub(crate) fn guest_xs_bits(&self) -> u8 {
        if self.guest_custom_xs_visible() {
            self.xs_bits_non_custom.max(self.xs_bits_custom)
        } else {
            self.xs_bits_non_custom
        }
    }

    /// Re-synthesizes read-only `mstatus.XS`/`SD` (and `vsstatus.XS`/`SD` when `hypervisor`).
    pub(crate) fn sync_xs_sd(&mut self) {
        let status = self.csrs.mstatus;
        let next_mstatus = self.legal_mstatus(status, status);
        if next_mstatus != status {
            self.set_mstatus(next_mstatus);
        }
        if self.hypervisor {
            let vsstatus = self.csrs.vsstatus;
            let next_vsstatus = self.legal_vsstatus(vsstatus, vsstatus);
            if next_vsstatus != vsstatus {
                self.set_vsstatus(next_vsstatus);
            }
        }
    }

    /// Applies structured side-effect flags returned by a routed CSR bank or extension
    /// instruction using the specified effective virtualization mode (`virtualized = false`
    /// for M-mode Debug abstract accesses per Debug Spec §3.7.1.1).
    pub(crate) fn apply_side_effects_for_mode(
        &mut self,
        effects: CsrSideEffects,
        owner_tracks_xs: bool,
        owner_tracks_vs: bool,
        virtualized: bool,
    ) {
        if effects.translation_epoch_changed {
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
            self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
        }
        if effects.invalidate_fast_cache {
            self.pending_fast_cache_invalidation = true;
        }
        if effects.vs_status_changed
            && owner_tracks_vs
            && self.vector_state_enabled_in_mode(virtualized)
        {
            self.mark_vs_dirty_in_mode(virtualized);
        }
        if effects.xs_status_changed && owner_tracks_xs {
            self.sync_xs_sd();
        }
    }

    /// Applies structured side-effect flags returned by a routed CSR bank or extension
    /// instruction, gating `xs_status_changed` / `vs_status_changed` by the emitting module's
    /// declared context-status ownership so an unrelated module can never flip `VS` from `Off`
    /// to `Dirty` (ADR-0005 §2.2.5).
    pub(crate) fn apply_side_effects_for(
        &mut self,
        effects: CsrSideEffects,
        owner_tracks_xs: bool,
        owner_tracks_vs: bool,
    ) {
        self.apply_side_effects_for_mode(
            effects,
            owner_tracks_xs,
            owner_tracks_vs,
            self.virtualized,
        );
    }

    /// Drains any pending fast-cache invalidation signaled by a routed CSR write.
    pub(crate) fn take_fast_cache_invalidation(&mut self) -> bool {
        std::mem::replace(&mut self.pending_fast_cache_invalidation, false)
    }

    #[inline]
    pub(crate) fn menvcfg(&self) -> u64 {
        self.csrs.menvcfg
    }

    #[inline]
    pub(crate) fn senvcfg(&self) -> u64 {
        self.csrs.senvcfg
    }

    #[inline]
    pub(crate) fn mcounteren(&self) -> u64 {
        self.csrs.mcounteren
    }

    #[inline]
    pub(crate) fn scounteren(&self) -> u64 {
        self.csrs.scounteren
    }

    /// Install the Machine-selected ISA profile. `rv64imac` sets `misa.C`
    /// and relaxes `mepc`/`sepc` to the IALIGN=16 (bit-0-only) write mask. The
    /// FP profiles add `misa.F`/`misa.D` and make `mstatus.FS`/`SD` live
    /// (contract D3/D6). `misa` remains read-only; the profile never changes at
    /// run time.
    /// Convenience wrapper using `isa`'s default paging/pointer-masking capabilities
    /// (retained for unit tests and Stage 6 mutation controls; `RiscvCore` uses
    /// [`Self::set_isa_with_capabilities`]).
    #[allow(dead_code)]
    pub(crate) fn set_isa(&mut self, isa: crate::isa::IsaProfile) {
        let overrides = self.capability_overrides;
        let max_paging = overrides
            .max_paging
            .unwrap_or_else(|| isa.default_max_paging_mode());
        let pointer_masking = overrides
            .pointer_masking
            .unwrap_or_else(|| isa.default_pointer_masking());
        let pmp_entries = overrides
            .pmp_entries
            .unwrap_or_else(|| isa.default_pmp_entries());
        let svinval = overrides.svinval.unwrap_or_else(|| isa.default_svinval());
        let svnapot = overrides.svnapot.unwrap_or_else(|| isa.default_svnapot());
        let ssstateen = overrides
            .ssstateen
            .unwrap_or_else(|| isa.default_ssstateen());
        let sscofpmf = overrides.sscofpmf.unwrap_or_else(|| isa.default_sscofpmf());
        let hypervisor = overrides
            .hypervisor
            .unwrap_or_else(|| isa.default_hypervisor());
        self.set_pmp_entries(pmp_entries);
        self.set_svinval(svinval);
        self.set_svnapot(svnapot);
        self.set_svade(overrides.svade.unwrap_or_else(|| isa.default_svade()));
        self.set_svadu(overrides.svadu.unwrap_or_else(|| isa.default_svadu()));
        self.set_ssstateen(ssstateen);
        self.set_sscofpmf(sscofpmf);
        self.set_hypervisor(hypervisor);
        self.set_isa_with_capabilities(isa, max_paging, pointer_masking);
        self.capability_overrides = overrides;
    }

    /// Install the Machine-selected ISA profile together with its authoritative
    /// orthogonal capabilities (`max_paging` and `pointer_masking`), so live/imported
    /// `satp` and `PMM` fields are sanitized against the actual target capabilities
    /// without prematurely clobbering `PMM` or skipping epoch invalidation.
    pub(crate) fn set_isa_with_capabilities(
        &mut self,
        isa: crate::isa::IsaProfile,
        max_paging: crate::isa::MaxPagingMode,
        pointer_masking: bool,
    ) {
        self.installed_isa = Some(isa);
        self.epc_ialign32 = !isa.allows_compressed();
        self.fp_enabled = isa.has_fp();
        self.rva23_scalar = isa.has_rva23_scalar();
        self.csrs.misa = self.effective_misa();
        // A profile installed on live state (a fresh Hart, or a test helper
        // that rebuilds the profile) must not keep `FS`/`SD` bits the new
        // profile does not implement (contract D6).
        let status = self.csrs.mstatus;
        self.csrs.mstatus = self.legal_mstatus(status, status);
        let vsstatus = self.csrs.vsstatus;
        self.csrs.vsstatus = self.legal_vsstatus(vsstatus, vsstatus);
        if !self.rva23_scalar {
            self.csrs.menvcfg &= self.menvcfg_capability_mask() | envcfg::PMM;
            self.csrs.senvcfg &= envcfg::SENVCFG_WRITABLE | envcfg::PMM;
            self.csrs.henvcfg &= self.menvcfg_capability_mask() | envcfg::PMM;
        }
        self.set_max_paging_mode(max_paging);
        self.set_pointer_masking(pointer_masking);
        self.set_ssstateen(self.ssstateen);
        self.set_sscofpmf(self.sscofpmf);
        self.set_hypervisor(self.hypervisor);
    }

    /// Returns `true` when the selected profile has architectural floating-point state.
    pub(crate) fn has_fp(&self) -> bool {
        self.fp_enabled
    }

    /// Maximum virtual-memory paging mode enforced by `satp.MODE` WARL.
    #[inline]
    pub fn max_paging_mode(&self) -> crate::isa::MaxPagingMode {
        self.max_paging_mode
    }

    #[inline]
    pub(super) fn satp_mode_supported(&self, mode: u64) -> bool {
        matches!(
            (mode, self.max_paging_mode),
            (SATP_MODE_BARE | SATP_MODE_SV39, _)
                | (
                    SATP_MODE_SV48,
                    crate::isa::MaxPagingMode::Sv48 | crate::isa::MaxPagingMode::Sv57
                )
                | (SATP_MODE_SV57, crate::isa::MaxPagingMode::Sv57)
        )
    }

    /// Clears `satp`, `vsatp`, and `hgatp` to `Bare` (`0`) if their active `MODE` is
    /// no longer supported under `self.max_paging_mode` (e.g., after a capability
    /// downgrade or state import).
    pub(super) fn sanitize_satp_for_max_paging(&mut self) {
        if !self.satp_mode_supported(self.csrs.satp >> 60) {
            self.csrs.satp = 0;
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
            self.tlb_host_epoch = self.tlb_host_epoch.wrapping_add(1);
        }
        if !self.satp_mode_supported(self.csrs.vsatp >> 60) {
            self.csrs.vsatp = 0;
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
            self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
        }
        if !self.satp_mode_supported(self.csrs.hgatp >> 60) {
            self.csrs.hgatp = 0;
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
            self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
        }
    }

    /// Configures the maximum `satp.MODE` accepted by this CSR file, sanitizing
    /// `satp` back to `Bare` if its current `MODE` exceeds `mode`.
    pub fn set_max_paging_mode(&mut self, mode: crate::isa::MaxPagingMode) {
        self.capability_overrides.max_paging = Some(mode);
        if self.max_paging_mode != mode {
            self.max_paging_mode = mode;
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
            self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
        }
        self.sanitize_satp_for_max_paging();
    }

    /// Configured PMP entry count (`0` = disabled/read-only-zero, `16` = 16 entries at `G=0`).
    #[inline]
    pub const fn pmp_entries(&self) -> crate::isa::PmpEntries {
        self.pmp_entries
    }

    /// Configures the number of hardware PMP entries (`Disabled` or `Sixteen`).
    ///
    /// Disabling PMP clears any stored `pmpcfg*`/`pmpaddr*` entries; changing the
    /// capability bumps `translation_epoch`/`pmp_epoch` and flags fast-cache invalidation.
    pub fn set_pmp_entries(&mut self, entries: crate::isa::PmpEntries) {
        self.capability_overrides.pmp_entries = Some(entries);
        if self.pmp_entries != entries {
            self.pmp_entries = entries;
            if !entries.is_enabled() {
                self.csrs.pmp = PmpBank::default();
            }
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
            self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
            self.pmp_epoch = self.pmp_epoch.wrapping_add(1);
            self.pending_fast_cache_invalidation = true;
        } else if !entries.is_enabled() {
            self.csrs.pmp = PmpBank::default();
        }
    }

    /// Returns a read-only view of the architectural 16-entry PMP CSR bank.
    #[inline]
    pub(crate) const fn pmp_bank(&self) -> &PmpBank {
        &self.csrs.pmp
    }

    /// Monotonic epoch incremented whenever `pmp_entries` or an active PMP CSR changes.
    #[inline]
    pub(crate) const fn pmp_epoch(&self) -> u64 {
        self.pmp_epoch
    }

    /// True when Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`) is enabled.
    #[inline]
    pub const fn pointer_masking(&self) -> bool {
        self.pointer_masking
    }

    /// Configures the Pointer Masking capability (`Smnpm`/`Ssnpm`/`Supm`).
    ///
    /// Disabling clears `menvcfg.PMM` and `senvcfg.PMM` to `0` and bumps
    /// `translation_epoch`; any capability change bumps `translation_epoch`
    /// and latches fast-cache invalidation.
    pub fn set_pointer_masking(&mut self, enabled: bool) {
        self.capability_overrides.pointer_masking = Some(enabled);
        let pmm_nonzero = !enabled
            && ((self.csrs.menvcfg & envcfg::PMM) != 0
                || (self.csrs.senvcfg & envcfg::PMM) != 0
                || (self.csrs.henvcfg & envcfg::PMM) != 0
                || (self.csrs.hstatus & hstatus::HUPMM) != 0);
        if !enabled {
            self.csrs.menvcfg &= !envcfg::PMM;
            self.csrs.senvcfg &= !envcfg::PMM;
            self.csrs.henvcfg &= !envcfg::PMM;
            self.csrs.hstatus &= !hstatus::HUPMM;
        }
        if self.pointer_masking != enabled || pmm_nonzero {
            self.pointer_masking = enabled;
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
            self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
            self.pending_fast_cache_invalidation = true;
        }
    }

    /// True when `Svinval` (`sinval.vma`, `sfence.w.inval`, `sfence.inval.ir`) is enabled.
    #[inline]
    pub const fn svinval(&self) -> bool {
        self.svinval
    }

    /// Configures `Svinval` capability (`sinval.vma`, `sfence.w.inval`, `sfence.inval.ir`).
    pub fn set_svinval(&mut self, enabled: bool) {
        self.capability_overrides.svinval = Some(enabled);
        if self.svinval != enabled {
            self.svinval = enabled;
            self.pending_fast_cache_invalidation = true;
        }
    }

    /// True when `Svnapot` (64 KiB contiguous NAPOT leaf PTEs) is enabled.
    #[inline]
    pub const fn svnapot(&self) -> bool {
        self.svnapot
    }

    /// Configures `Svnapot` capability, bumping `translation_epoch` and latching
    /// fast-cache invalidation when the capability changes.
    pub fn set_svnapot(&mut self, enabled: bool) {
        self.capability_overrides.svnapot = Some(enabled);
        if self.svnapot != enabled {
            self.svnapot = enabled;
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
            self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
            self.pending_fast_cache_invalidation = true;
        }
    }

    /// True when the `Svade` capability is enabled.
    pub const fn svade(&self) -> bool {
        self.svade
    }

    /// Builder helper enabling or disabling `Svade`.
    pub fn with_svade(mut self, enabled: bool) -> Self {
        self.set_svade(enabled);
        self
    }

    /// Enables or disables the `Svade` capability.
    pub fn set_svade(&mut self, enabled: bool) {
        self.capability_overrides.svade = Some(enabled);
        if self.svade != enabled {
            self.svade = enabled;
            self.invalidate_ad_translation();
        }
    }

    /// True when writable `ADUE` fields are implemented by `Svadu`.
    pub const fn svadu(&self) -> bool {
        self.svadu
    }

    /// Builder helper enabling or disabling `Svadu`.
    pub fn with_svadu(mut self, enabled: bool) -> Self {
        self.set_svadu(enabled);
        self
    }

    /// Enables or disables the `Svadu` capability and clears unsupported ADUE state.
    pub fn set_svadu(&mut self, enabled: bool) {
        self.capability_overrides.svadu = Some(enabled);
        let changed = self.svadu != enabled;
        self.svadu = enabled;
        if !enabled {
            self.csrs.menvcfg &= !envcfg::ADUE;
            self.csrs.henvcfg &= !envcfg::ADUE;
        }
        if changed {
            self.invalidate_ad_translation();
        }
    }

    pub(super) fn invalidate_ad_translation(&mut self) {
        self.translation_epoch = self.translation_epoch.wrapping_add(1);
        self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
        self.pending_fast_cache_invalidation = true;
    }

    /// `vs_stage` selects VS-stage; S-stage and G-stage use the machine control.
    pub(crate) fn hardware_ad_update(&self, vs_stage: bool) -> bool {
        if !self.svadu {
            return !self.svade;
        }
        self.csrs.menvcfg & envcfg::ADUE != 0
            && (!vs_stage || self.csrs.henvcfg & envcfg::ADUE != 0)
    }

    /// True when `Smstateen`/`Ssstateen` 1.0 (`mstateen0..3`, `sstateen0..3`) is enabled.
    #[inline]
    pub const fn ssstateen(&self) -> bool {
        self.ssstateen
    }

    #[inline]
    pub(super) fn mstateen0_writable_mask(&self) -> u64 {
        let mut mask = if self.has_custom_extension {
            stateen::MSTATEEN0_WRITABLE | stateen::C
        } else {
            stateen::MSTATEEN0_WRITABLE
        };
        mask |= self.aia_stateen_mask();
        mask
    }

    #[inline]
    pub(super) const fn sstateen0_writable_mask(&self) -> u64 {
        if self.has_custom_extension {
            stateen::SSTATEEN0_WRITABLE | stateen::C
        } else {
            stateen::SSTATEEN0_WRITABLE
        }
    }

    /// Checks whether `ExtensionClass::Custom` state is accessible at `(privilege, virtualized)`
    /// under `Smstateen`/`Ssstateen` 1.0 (`mstateen0.C` / `hstateen0.C` / `sstateen0.C`).
    #[inline]
    pub(crate) fn check_custom_state_access(
        &self,
        privilege: PrivilegeMode,
        virtualized: bool,
        addr: u16,
    ) -> Result<(), CsrError> {
        if !self.ssstateen {
            return Ok(());
        }
        let v = self.hypervisor && privilege != PrivilegeMode::Machine && virtualized;
        match (privilege, v) {
            (PrivilegeMode::Machine, _) => Ok(()),
            (PrivilegeMode::Supervisor, false) => {
                if (self.csrs.mstateen[0] & stateen::C) != 0 {
                    Ok(())
                } else {
                    Err(CsrError::PrivilegeViolation(addr))
                }
            }
            (PrivilegeMode::User, false) => {
                if (self.csrs.mstateen[0] & self.csrs.sstateen[0] & stateen::C) != 0 {
                    Ok(())
                } else {
                    Err(CsrError::PrivilegeViolation(addr))
                }
            }
            (PrivilegeMode::Supervisor, true) => {
                if (self.csrs.mstateen[0] & stateen::C) == 0 {
                    Err(CsrError::PrivilegeViolation(addr))
                } else if (self.csrs.hstateen[0] & stateen::C) == 0 {
                    Err(CsrError::VirtualInstruction(addr))
                } else {
                    Ok(())
                }
            }
            (PrivilegeMode::User, true) => {
                if (self.csrs.mstateen[0] & stateen::C) == 0 {
                    Err(CsrError::PrivilegeViolation(addr))
                } else if (self.csrs.hstateen[0] & stateen::C) == 0 {
                    Err(CsrError::VirtualInstruction(addr))
                } else if (self.csrs.sstateen[0] & stateen::C) == 0 {
                    Err(CsrError::PrivilegeViolation(addr))
                } else {
                    Ok(())
                }
            }
        }
    }

    /// True when `ExtensionClass::Custom` state is accessible at `privilege` (`V=0`)
    /// under `Smstateen`/`Ssstateen` 1.0 (`mstateen0.C` / `sstateen0.C`).
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn custom_state_enabled_at(&self, privilege: PrivilegeMode) -> bool {
        self.check_custom_state_access(privilege, false, 0).is_ok()
    }

    /// Configures `Smstateen`/`Ssstateen` 1.0, sanitizing stateen CSRs against
    /// the target capability (clearing all stateen state when disabled, or
    /// re-legalizing imported values when enabled).
    pub fn set_ssstateen(&mut self, enabled: bool) {
        self.capability_overrides.ssstateen = Some(enabled);
        if enabled {
            let high_mask = if self.hypervisor { stateen::SE_HIGH } else { 0 };
            self.csrs.mstateen[0] &= self.mstateen0_writable_mask();
            self.csrs.mstateen[1] &= high_mask;
            self.csrs.mstateen[2] &= high_mask;
            self.csrs.mstateen[3] &= high_mask;
            if self.hypervisor {
                self.csrs.hstateen[0] &= self.mstateen0_writable_mask();
                for reg in self.csrs.hstateen.iter_mut().skip(1) {
                    *reg &= stateen::SE_HIGH;
                }
            } else {
                self.csrs.hstateen = [0; 4];
            }
            self.csrs.sstateen[0] &= self.sstateen0_writable_mask();
            self.csrs.sstateen[1] = 0;
            self.csrs.sstateen[2] = 0;
            self.csrs.sstateen[3] = 0;
            if !self.ssstateen {
                self.ssstateen = true;
                self.pending_fast_cache_invalidation = true;
            }
        } else {
            let had_state = self.csrs.mstateen != [0; 4]
                || self.csrs.hstateen != [0; 4]
                || self.csrs.sstateen != [0; 4];
            self.csrs.mstateen = [0; 4];
            self.csrs.hstateen = [0; 4];
            self.csrs.sstateen = [0; 4];
            if self.ssstateen || had_state {
                self.ssstateen = false;
                self.pending_fast_cache_invalidation = true;
            }
        }
        if self.hypervisor {
            self.sync_xs_sd();
        }
    }

    /// True when `Sscofpmf` 1.0 (`scountovf`, `mhpmevent*`, `LCOFI`) is enabled.
    #[inline]
    pub const fn sscofpmf(&self) -> bool {
        self.sscofpmf
    }

    /// Configures `Sscofpmf` 1.0, sanitizing HPM/counteren/interrupt state against
    /// the target capability (clearing `mcountinhibit`, `mhpmcounter3..31`,
    /// `mhpmevent3..31`, bits `[31:3]` of `*counteren`, and bit 13 `LCOFI` in
    /// `mideleg`/`mie`/`mip` when disabled).
    pub fn set_sscofpmf(&mut self, enabled: bool) {
        self.capability_overrides.sscofpmf = Some(enabled);
        if enabled {
            self.csrs.mcountinhibit &= MCOUNTINHIBIT_MASK;
            self.csrs.mcounteren &= COUNTEREN_MASK_SSCOFPMF;
            self.csrs.scounteren &= COUNTEREN_MASK_SSCOFPMF;
            self.csrs.hcounteren &= COUNTEREN_MASK_SSCOFPMF;
            let ev_mask = self.writable_mhpmevent_mask();
            for ev in &mut self.csrs.mhpmevent {
                *ev &= ev_mask;
            }
            if !self.sscofpmf {
                self.sscofpmf = true;
                self.pending_fast_cache_invalidation = true;
            }
        } else {
            let had_state = self.csrs.mcountinhibit != 0
                || self.csrs.mhpmcounter.iter().any(|&v| v != 0)
                || self.csrs.mhpmevent.iter().any(|&v| v != 0)
                || (self.csrs.mcounteren & !COUNTEREN_MASK) != 0
                || (self.csrs.scounteren & !COUNTEREN_MASK) != 0
                || (self.csrs.hcounteren & !COUNTEREN_MASK) != 0
                || (self.csrs.mideleg & LCOFI_BIT) != 0
                || (self.csrs.mie & LCOFI_BIT) != 0
                || (self.csrs.mip & LCOFI_BIT) != 0
                || self.aia.as_deref().is_some_and(AiaState::has_lcofi_state);
            self.csrs.mcountinhibit = 0;
            self.csrs.mhpmcounter = [0; 29];
            self.csrs.mhpmevent = [0; 29];
            self.csrs.mcounteren &= COUNTEREN_MASK;
            self.csrs.scounteren &= COUNTEREN_MASK;
            self.csrs.hcounteren &= COUNTEREN_MASK;
            self.csrs.mideleg &= !LCOFI_BIT;
            self.csrs.mie &= !LCOFI_BIT;
            self.csrs.mip &= !LCOFI_BIT;
            if let Some(aia) = self.aia.as_deref_mut() {
                aia.clear_lcofi_bits();
            }
            if self.sscofpmf || had_state {
                self.sscofpmf = false;
                self.pending_fast_cache_invalidation = true;
            }
        }
    }

    /// True when `H` Hypervisor 1.0 (`V` state, `h*`/`vs*` CSRs) is enabled.
    #[inline]
    pub const fn hypervisor(&self) -> bool {
        self.hypervisor
    }

    /// True when virtualization mode `V = 1` (VS/VU-mode) is currently active.
    #[inline]
    pub const fn virtualized(&self) -> bool {
        self.virtualized
    }

    /// Sets virtualization mode `V` (forced `false` when `!hypervisor` or `privilege == Machine`).
    #[inline]
    pub(crate) fn set_virtualized(&mut self, virtualized: bool) {
        self.virtualized =
            self.hypervisor && self.privilege != PrivilegeMode::Machine && virtualized;
    }

    /// Configures `H` Hypervisor 1.0 capability, updating `misa.H` and sanitizing
    /// all `h*`, `vs*`, and M-mode hypervisor CSRs (`mstatus.MPV`/`GVA`, `mtval2`,
    /// `mtinst`, `mideleg[2,6,10]`, `mstateen1..3`, `mhpmevent` `VSINH`/`VUINH`).
    pub fn set_hypervisor(&mut self, enabled: bool) {
        self.capability_overrides.hypervisor = Some(enabled);
        let was_hypervisor = self.hypervisor;
        if enabled {
            self.hypervisor = true;
            if self.privilege == PrivilegeMode::Machine {
                self.virtualized = false;
            }
            self.csrs.misa = self.effective_misa();
            self.csrs.mstatus = self.legal_mstatus(self.csrs.mstatus, self.csrs.mstatus);
            self.csrs.medeleg &= self.writable_medeleg_mask();
            self.csrs.mideleg = self.legal_mideleg(self.csrs.mideleg);
            if self.sgei_enabled() {
                self.csrs.mideleg |= SGEI_BIT;
            }
            self.csrs.hstatus = self.legal_hstatus(0, self.csrs.hstatus);
            self.csrs.hedeleg &= HEDELEG_MASK;
            self.csrs.hideleg &= VIRTUAL_SUPERVISOR_INTERRUPTS;
            self.csrs.hcounteren &= self.writable_counteren_mask();
            self.csrs.hvip &= VIRTUAL_SUPERVISOR_INTERRUPTS;
            self.csrs.henvcfg = self.sanitize_henvcfg(self.csrs.henvcfg);
            self.csrs.hgatp = self.legal_hgatp(self.csrs.hgatp, self.csrs.hgatp);
            self.csrs.vsstatus = self.legal_vsstatus(self.csrs.vsstatus, self.csrs.vsstatus);
            self.csrs.vstvec = self.legal_tvec(self.csrs.vstvec, self.csrs.vstvec);
            self.csrs.vsepc &= self.epc_mask();
            self.csrs.vsatp = self.legal_satp(self.csrs.vsatp, self.csrs.vsatp);
            let saved_ssstateen = self.capability_overrides.ssstateen;
            let saved_sscofpmf = self.capability_overrides.sscofpmf;
            self.set_ssstateen(self.ssstateen);
            self.set_sscofpmf(self.sscofpmf);
            self.capability_overrides.ssstateen = saved_ssstateen;
            self.capability_overrides.sscofpmf = saved_sscofpmf;
            if !was_hypervisor {
                self.translation_epoch = self.translation_epoch.wrapping_add(1);
                self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
                self.pending_fast_cache_invalidation = true;
            }
        } else {
            let had_state = self.virtualized
                || (self.csrs.mstatus & (mstatus::MPV | mstatus::GVA)) != 0
                || self.csrs.mtinst != 0
                || self.csrs.mtval2 != 0
                || (self.csrs.medeleg & !MEDELEG_MASK) != 0
                || (self.csrs.mideleg & VIRTUAL_SUPERVISOR_INTERRUPTS) != 0
                || (self.csrs.mie & VIRTUAL_SUPERVISOR_INTERRUPTS) != 0
                || (self.csrs.mip & VIRTUAL_SUPERVISOR_INTERRUPTS) != 0
                || self.csrs.hstatus != hstatus::RESET
                || self.csrs.hedeleg != 0
                || self.csrs.hideleg != 0
                || self.csrs.htimedelta != 0
                || self.csrs.hcounteren != 0
                || self.csrs.henvcfg != 0
                || self.csrs.hstateen != [0; 4]
                || self.csrs.htval != 0
                || self.csrs.hvip != 0
                || self.csrs.htinst != 0
                || self.csrs.hgatp != 0
                || self.csrs.vsstatus != mstatus::UXL_2
                || self.csrs.vstvec != 0
                || self.csrs.vsscratch != 0
                || self.csrs.vsepc != 0
                || self.csrs.vscause != 0
                || self.csrs.vstval != 0
                || self.csrs.vsatp != 0
                || self.csrs.vstimecmp != u64::MAX
                || self.csrs.mstateen[1..4].iter().any(|&v| v != 0)
                || self
                    .csrs
                    .mhpmevent
                    .iter()
                    .any(|&v| (v & (mhpmevent::VSINH | mhpmevent::VUINH)) != 0)
                || self.aia.as_deref().is_some_and(AiaState::has_h_state);
            self.hypervisor = false;
            self.virtualized = false;
            self.csrs.misa = self.effective_misa();
            self.csrs.mstatus = self.legal_mstatus(self.csrs.mstatus, self.csrs.mstatus);
            self.csrs.mtinst = 0;
            self.csrs.mtval2 = 0;
            self.csrs.medeleg &= MEDELEG_MASK;
            let sup_int_mask = self.writable_supervisor_interrupts();
            self.csrs.mideleg &= sup_int_mask;
            self.csrs.mie &= sup_int_mask | MACHINE_LINE_BITS;
            self.csrs.mip &= sup_int_mask | MACHINE_LINE_BITS;
            self.csrs.hstatus = hstatus::RESET;
            self.csrs.hedeleg = 0;
            self.csrs.hideleg = 0;
            self.csrs.htimedelta = 0;
            self.csrs.hcounteren = 0;
            self.csrs.henvcfg = 0;
            self.csrs.hstateen = [0; 4];
            self.csrs.htval = 0;
            self.csrs.hvip = 0;
            self.csrs.htinst = 0;
            self.csrs.hgatp = 0;
            self.csrs.vsstatus = mstatus::UXL_2;
            self.csrs.vstvec = 0;
            self.csrs.vsscratch = 0;
            self.csrs.vsepc = 0;
            self.csrs.vscause = 0;
            self.csrs.vstval = 0;
            self.csrs.vsatp = 0;
            self.csrs.vstimecmp = u64::MAX;
            if let Some(aia) = self.aia.as_deref_mut() {
                aia.reset_hypervisor_state();
            }
            let saved_ssstateen = self.capability_overrides.ssstateen;
            let saved_sscofpmf = self.capability_overrides.sscofpmf;
            self.set_ssstateen(self.ssstateen);
            self.set_sscofpmf(self.sscofpmf);
            self.capability_overrides.ssstateen = saved_ssstateen;
            self.capability_overrides.sscofpmf = saved_sscofpmf;
            if was_hypervisor || had_state {
                self.translation_epoch = self.translation_epoch.wrapping_add(1);
                self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
                self.pending_fast_cache_invalidation = true;
            }
        }
    }

    #[inline]
    pub(crate) const fn mcountinhibit(&self) -> u64 {
        self.csrs.mcountinhibit
    }

    /// True when `Sscofpmf` is enabled and an uninhibited HPM counter (`3..=31`)
    /// is actively counting `EVENT_FENCE` in the current `(privilege, virtualized)` mode.
    #[inline]
    pub(crate) fn has_active_event_fence_hpm(&self) -> bool {
        if !self.sscofpmf {
            return false;
        }
        let v = self.hypervisor && self.privilege != PrivilegeMode::Machine && self.virtualized;
        let inhibit_bit = match (self.privilege, v) {
            (PrivilegeMode::Machine, _) => mhpmevent::MINH,
            (PrivilegeMode::Supervisor, false) => mhpmevent::SINH,
            (PrivilegeMode::User, false) => mhpmevent::UINH,
            (PrivilegeMode::Supervisor, true) => mhpmevent::VSINH,
            (PrivilegeMode::User, true) => mhpmevent::VUINH,
        };
        for i in 0..29 {
            let counter_num = 3 + i;
            if ((self.csrs.mcountinhibit >> counter_num) & 1) != 0 {
                continue;
            }
            let ev = self.csrs.mhpmevent[i];
            if (ev & mhpmevent::EVENT_MASK) == mhpmevent::EVENT_FENCE && (ev & inhibit_bit) == 0 {
                return true;
            }
        }
        false
    }

    /// Record one architectural HPM event occurrence in `(privilege, virtualized)` for all
    /// matching uninhibited `mhpmcounter3..31` registers, latching `mhpmevent.OF`
    /// and `mip.LCOFIP` on a `0xFFFF_FFFF_FFFF_FFFF -> 0` wrap when `OF` was 0.
    pub(crate) fn record_hpm_event_in_mode(
        &mut self,
        event: u64,
        privilege: PrivilegeMode,
        virtualized: bool,
    ) {
        if !self.sscofpmf || event == mhpmevent::EVENT_NONE {
            return;
        }
        let v = self.hypervisor && privilege != PrivilegeMode::Machine && virtualized;
        let inhibit_bit = match (privilege, v) {
            (PrivilegeMode::Machine, _) => mhpmevent::MINH,
            (PrivilegeMode::Supervisor, false) => mhpmevent::SINH,
            (PrivilegeMode::User, false) => mhpmevent::UINH,
            (PrivilegeMode::Supervisor, true) => mhpmevent::VSINH,
            (PrivilegeMode::User, true) => mhpmevent::VUINH,
        };
        for i in 0..29 {
            let counter_num = 3 + i;
            if ((self.csrs.mcountinhibit >> counter_num) & 1) != 0 {
                continue;
            }
            let ev = self.csrs.mhpmevent[i];
            if (ev & mhpmevent::EVENT_MASK) != event || (ev & inhibit_bit) != 0 {
                continue;
            }
            let old_val = self.csrs.mhpmcounter[i];
            let (new_val, overflowed) = old_val.overflowing_add(1);
            self.csrs.mhpmcounter[i] = new_val;
            if let Some(writes) = &mut self.observed_writes {
                writes.push(CsrAccess {
                    addr: machine::MHPMCOUNTER3 + i as u16,
                    old_value: Some(old_val),
                    new_value: new_val,
                    wrote: true,
                });
            }
            if overflowed && (ev & mhpmevent::OF) == 0 {
                let new_ev = ev | mhpmevent::OF;
                self.csrs.mhpmevent[i] = new_ev;
                let old_mip = self.mip();
                self.csrs.mip |= LCOFI_BIT;
                let new_mip = self.mip();
                if let Some(writes) = &mut self.observed_writes {
                    writes.push(CsrAccess {
                        addr: machine::MHPMEVENT3 + i as u16,
                        old_value: Some(ev),
                        new_value: new_ev,
                        wrote: true,
                    });
                    writes.push(CsrAccess {
                        addr: machine::MIP,
                        old_value: Some(old_mip),
                        new_value: new_mip,
                        wrote: true,
                    });
                }
            }
        }
    }

    /// Compatibility wrapper recording an HPM event in `(privilege, false)`.
    #[allow(dead_code)]
    pub(crate) fn record_hpm_event(&mut self, event: u64, privilege: PrivilegeMode) {
        self.record_hpm_event_in_mode(event, privilege, false);
    }

    /// Effective pointer-masking `PMLEN` (`0`, `7`, or `16`) for explicit data
    /// accesses at `data_priv` (Pointer Masking Spec §17.1.2.6 disables pointer
    /// masking whenever `mstatus.MXR = 1`, including in Bare mode).
    #[cfg(test)]
    #[inline]
    pub(crate) fn effective_data_pmlen(&self, data_priv: PrivilegeMode) -> u8 {
        self.effective_data_pmlen_in_mode(data_priv, self.virtualized)
    }

    /// Effective pointer-masking `PMLEN` (`0`, `7`, or `16`) for `hlv.*`/`hlvx.*`/`hsv.*`
    /// executing at `current_priv` (Pointer Masking Spec §17.1.3 / Sail `0.17.1`:
    /// `SPVP=1` accesses as VS and always uses `henvcfg.PMM`; `SPVP=0` accesses as VU and
    /// uses `hstatus.HUPMM` in U-mode or `senvcfg.PMM` in M/HS-mode; disabled when
    /// `mstatus.MXR == 1 || vsstatus.MXR == 1`).
    #[inline]
    pub(crate) fn effective_hlv_pmlen(&self, current_priv: PrivilegeMode) -> u8 {
        if !self.pointer_masking
            || (self.csrs.mstatus & mstatus::MXR) != 0
            || (self.csrs.vsstatus & mstatus::MXR) != 0
        {
            return 0;
        }
        let spvp_priv = if (self.csrs.hstatus & hstatus::SPVP) != 0 {
            PrivilegeMode::Supervisor
        } else {
            PrivilegeMode::User
        };
        if current_priv == PrivilegeMode::User && spvp_priv == PrivilegeMode::User {
            let pmm = (self.csrs.hstatus & hstatus::HUPMM) >> hstatus::HUPMM_SHIFT;
            return envcfg::pmm_to_pmlen(pmm);
        }
        self.effective_data_pmlen_in_mode(spvp_priv, true)
    }

    /// Effective pointer-masking `PMLEN` (`0`, `7`, or `16`) for explicit data
    /// accesses at `(data_priv, effective_v)`.
    #[inline]
    pub(crate) fn effective_data_pmlen_in_mode(
        &self,
        data_priv: PrivilegeMode,
        effective_v: bool,
    ) -> u8 {
        let v = self.hypervisor && effective_v;
        if !self.pointer_masking
            || (self.csrs.mstatus & mstatus::MXR) != 0
            || (v && (self.csrs.vsstatus & mstatus::MXR) != 0)
        {
            return 0;
        }
        let pmm = match (data_priv, v) {
            (PrivilegeMode::Machine, _) => return 0,
            (PrivilegeMode::Supervisor, false) => {
                (self.csrs.menvcfg & envcfg::PMM) >> envcfg::PMM_SHIFT
            }
            (PrivilegeMode::Supervisor, true) => {
                (self.csrs.henvcfg & envcfg::PMM) >> envcfg::PMM_SHIFT
            }
            (PrivilegeMode::User, _) => (self.csrs.senvcfg & envcfg::PMM) >> envcfg::PMM_SHIFT,
        };
        envcfg::pmm_to_pmlen(pmm)
    }

    /// `mstatus` fields software can change in the selected profile.
    pub(super) fn writable_mstatus(&self) -> u64 {
        let mut mask = match (self.hypervisor, self.fp_enabled) {
            (true, true) => mstatus::WRITABLE_H_FP,
            (true, false) => mstatus::WRITABLE_H,
            (false, true) => mstatus::WRITABLE_FP,
            (false, false) => mstatus::WRITABLE,
        };
        if self.has_vector_vs() {
            mask |= mstatus::VS;
        }
        mask
    }

    /// `sstatus` fields software can change in the selected profile.
    pub(super) fn writable_sstatus(&self) -> u64 {
        let mut mask = if self.fp_enabled {
            mstatus::SSTATUS_WRITABLE_FP
        } else {
            mstatus::SSTATUS_WRITABLE
        };
        if self.has_vector_vs() {
            mask |= mstatus::VS;
        }
        mask
    }

    /// The mask `mepc` and `sepc` apply to a written value (contract D5).
    pub(super) fn epc_mask(&self) -> u64 {
        if self.epc_ialign32 {
            !0b11
        } else {
            !0b1
        }
    }

    /// Publish the platform `mtime` for this instruction's `time` read.
    pub(crate) fn set_time(&mut self, mtime: u64) {
        self.time = mtime;
    }

    #[inline]
    pub(crate) fn set_machine_interrupt_lines(&mut self, msip: bool, mtip: bool, meip: bool) {
        let lines = (u64::from(msip) << 3) | (u64::from(mtip) << 7) | (u64::from(meip) << 11);
        self.csrs.mip = (self.csrs.mip & !MACHINE_LINE_BITS) | lines;
    }

    /// Publish the supervisor context's presented line. A later `mip` read ORs
    /// this into SEIP without changing the software-writable bit.
    pub(crate) fn set_seip_external(&mut self, level: bool) {
        self.seip_external = level;
    }
}
