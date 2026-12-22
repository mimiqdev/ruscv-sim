//! `RiscvCore` construction, capability configuration, ISA composition, and reset.

use super::*;

impl RiscvCore {
    /// Create a core over legacy typed `MemoryInterface` handles.
    ///
    /// AMO/LR/SC use the typed read/write compatibility route here, which is a
    /// labeled non-conforming adapter: it cannot provide indivisible physical
    /// envelopes or committed-write visibility. Standard facades install
    /// validated physical ports instead.
    ///
    /// The raw compatibility constructors stay `rv64ima` by explicit
    /// selection (contract D2); the Machine-level `rv64imafdc` default does
    /// not reach this path. The selected profile's CSR state (`misa`,
    /// `epc_ialign32`, FP enablement) is installed at construction, not only
    /// after `reset()`.
    pub fn new(
        instruction_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
        data_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
    ) -> Self {
        let mut core = Self {
            hart_id: 0,
            smp_mode: false,
            state: CoreState::default(),
            instruction_mem,
            data_mem,
            decoder: InstructionDecoder::new(),
            executor: Executor::new(),
            instruction_access: None,
            data_access: None,
            physical_storage_alignment: None,
            ram_window: None,
            ram_tohost_window: None,
            unresolved_physical_access: None,
            observation_demand: false,
            memory_journal: None,
            gpr_destinations: 0,
            trap_handler: TrapHandler::new(),
            base_addr: 0,
            verbose: false,
            wfi_wait: false,
            debug: debug_mode::HartDebug::default(),
            debug_word: None,
            #[cfg(test)]
            inject_haltreq_after_fetch: false,
            // The compatibility default before set_isa_profile below runs;
            // the explicit assignment is what makes the selection explicit.
            isa: crate::isa::IsaProfile::Rv64ima,
            current_instruction_length: 4,
            fast_cache: None,
            fast_stats: None,
            native_ram_tlb: None,
            native_ram_handle: None,
            software_tlb: None,
            physical_permission_checker: None,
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
            aia_mode: crate::csr::AiaMode::None,
            aia_geilen: 0,
            capability_overrides: CapabilityOverrides::default(),
            ext_states: Vec::new(),
            observed_before_ext: None,
            observed_ext_vrf: None,
            extensions: None,
        };
        let _ = core.set_isa_profile(crate::isa::IsaProfile::Rv64ima);
        core
    }

    /// Attaches the native RAM committed-write generation handle and
    /// guest-physical RAM window `(ram_base, ram_size)` so the Hart enables
    /// its software TLB on unobserved native RAM turns (dev-plan D2).
    pub(crate) fn enable_native_ram_tlb(
        &mut self,
        ram_write_gen: Arc<std::sync::atomic::AtomicU64>,
        ram_base: u64,
        ram_size: usize,
    ) {
        let write_gen = ram_write_gen.load(std::sync::atomic::Ordering::Acquire);
        let csr_epoch = self.state.csr.translation_epoch();
        let satp = self.state.csr.satp();
        let mstatus_ctrl = self.state.csr.mstatus() & mstatus::TRANSLATION_CONTROL_MASK;
        let svpbmt_enabled = self.state.csr.svpbmt_enabled();
        let svnapot_enabled = self.state.csr.svnapot();
        self.native_ram_tlb = Some(translation::NativeRamTlbBinding {
            write_gen: ram_write_gen,
            ram_base,
            ram_size,
        });
        self.software_tlb = Some(Box::new(translation::SoftwareTlb::with_epochs(
            write_gen,
            csr_epoch,
            satp,
            mstatus_ctrl,
            svpbmt_enabled,
            svnapot_enabled,
        )));
        self.sync_software_tlb();
    }

    /// Attaches the native `SimpleMemory` backing handle so superseded or
    /// cleared reservations release their watched spans in O(1).
    pub(crate) fn attach_native_ram_handle(
        &mut self,
        ram: Arc<Mutex<crate::memory::SimpleMemory>>,
    ) {
        self.native_ram_handle = Some(ram);
    }

    pub(crate) fn release_ram_reservation_span(
        &self,
        span: crate::physical::PhysicalSpan,
        snapshot: &crate::physical::CommittedWriteSnapshot,
    ) {
        let Some(ram) = self.native_ram_handle.as_ref() else {
            return;
        };
        let ram_base = self
            .native_ram_tlb
            .as_ref()
            .map(|b| b.ram_base)
            .unwrap_or(self.base_addr);
        let guest_pa = span.paddr.wrapping_add(self.base_addr);
        let Some(offset) = guest_pa.checked_sub(ram_base) else {
            return;
        };
        if let Ok(guard) = ram.lock() {
            guard.release_reservation_snapshot_for_hart(
                self.hart_id,
                offset,
                span.width.bytes(),
                snapshot.as_bytes(),
            );
        }
    }

    /// Returns this Hart's immutable architectural `mhartid` (`u32`).
    #[inline]
    pub fn hart_id(&self) -> u32 {
        self.hart_id
    }

    /// Enables or disables SMP mode (`num_harts > 1`) on this Hart.
    #[inline]
    pub(crate) fn set_smp_mode(&mut self, enabled: bool) {
        self.smp_mode = enabled;
        if let Some(cache) = self.fast_cache.as_deref_mut() {
            cache.smp_mode = enabled;
        }
    }

    /// Returns `true` when executing `(raw, length_bytes)` yields the
    /// remainder of this Hart's SMP slice under `num_harts > 1` (ADR-0006 §3.1.4).
    #[inline]
    pub(crate) fn instruction_yields_smp_slice(&self, raw: u32, length_bytes: u8) -> bool {
        (length_bytes == 4 && raw == 0x0100_000F)
            || self
                .extensions
                .as_ref()
                .is_some_and(|reg| reg.yields_smp_slice(raw, length_bytes))
    }

    /// Synchronizes this Hart's `FastBlockCache` and `SoftwareTlb` against an
    /// already-locked native `SimpleMemory`'s [`crate::memory::DirtyPageLog`].
    pub(crate) fn sync_caches_with_locked_ram(&mut self, ram: &crate::memory::SimpleMemory) {
        if !self.smp_mode {
            return;
        }
        let Some(binding) = self.native_ram_tlb.as_ref() else {
            return;
        };
        let ram_base = binding.ram_base;
        let ram_size = binding.ram_size;
        if let Some(cache) = self.fast_cache.as_deref_mut() {
            let cursor = cache.dirty_cursor();
            let reason = ram.sync_dirty_log(cursor, |sync| cache.sync_with_dirty_log(sync));
            if let Some(reason) = reason {
                if let Some(stats) = self.fast_stats.as_deref_mut() {
                    stats.record_cache_invalidation(reason);
                }
            }
        }
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            let cursor = tlb.dirty_cursor();
            let _ = ram.sync_dirty_log(cursor, |sync| {
                tlb.sync_with_dirty_log(ram_base, ram_size, sync)
            });
        }
    }

    /// Synchronizes this Hart's `FastBlockCache` and `SoftwareTlb` against the
    /// attached native RAM's [`crate::memory::DirtyPageLog`] (lock-free fast
    /// skip when `write_generation` already matches both cursors).
    pub(crate) fn sync_caches_with_dirty_log(&mut self) {
        if !self.smp_mode {
            return;
        }
        let Some(binding) = self.native_ram_tlb.as_ref() else {
            return;
        };
        let current_gen = binding.write_gen.load(std::sync::atomic::Ordering::Acquire);
        let cache_stale = self
            .fast_cache
            .as_deref()
            .is_some_and(|c| c.dirty_cursor().write_gen != current_gen);
        let tlb_stale = self
            .software_tlb
            .as_deref()
            .is_some_and(|t| t.dirty_cursor().write_gen != current_gen);
        if !cache_stale && !tlb_stale {
            return;
        }
        let Some(ram_arc) = self.native_ram_handle.clone() else {
            return;
        };
        let guard = ram_arc.lock();
        if let Ok(ram) = guard {
            self.sync_caches_with_locked_ram(&ram);
        }
    }

    /// Updates `FastBlockCache` (and optionally `SoftwareTlb`) dirty-log cursor
    /// after an SMP fast-path batch that wrote RAM without hitting cached code
    /// or tracked page-table pages.
    pub(crate) fn set_caches_dirty_cursor(
        &mut self,
        cursor: crate::memory::DirtyLogCursor,
        update_tlb: bool,
    ) {
        if let Some(cache) = self.fast_cache.as_deref_mut() {
            cache.set_dirty_cursor(cursor);
        }
        if update_tlb {
            if let Some(tlb) = self.software_tlb.as_deref_mut() {
                tlb.set_dirty_cursor(cursor);
            }
        }
    }

    pub(crate) fn release_ram_reservation(
        &self,
        reservation: &crate::isa::rv64a::lr_sc::ReservationSet,
    ) {
        if let Some(snapshot) = reservation.snapshot.as_ref() {
            self.release_ram_reservation_span(reservation.reserved, snapshot);
        }
    }

    /// Clears the Hart's reservation and releases its backing native-RAM watch.
    pub(crate) fn clear_reservation(&mut self) {
        if let Some(discarded) = self.state.reservation.take() {
            self.release_ram_reservation(&discarded);
        }
    }

    #[cfg(test)]
    pub(crate) fn software_tlb_stats(&self) -> Option<translation::SoftwareTlbStats> {
        self.software_tlb.as_deref().map(|tlb| tlb.stats())
    }

    #[cfg(test)]
    pub(crate) fn fast_cache_has_block(&self, pa: u64) -> bool {
        self.fast_cache
            .as_deref()
            .is_some_and(|cache| cache.has_cached_block(pa))
    }

    /// Active [`crate::isa::IsaProfile`] of this Hart.
    pub const fn isa_profile(&self) -> crate::isa::IsaProfile {
        self.isa
    }

    /// Maximum virtual-memory paging mode capability supported by this Hart.
    pub const fn max_paging_mode(&self) -> crate::isa::MaxPagingMode {
        self.max_paging_mode
    }

    /// Builder helper configuring the maximum paging mode capability (`Sv39` / `Sv48` / `Sv57`).
    ///
    /// Re-validates any installed extension registry transactionally (ADR-0005 §2.1.2).
    pub fn with_max_paging_mode(
        mut self,
        mode: crate::isa::MaxPagingMode,
    ) -> Result<Self, crate::ext::ExtensionConfigError> {
        self.set_max_paging_mode(mode)?;
        Ok(self)
    }

    /// Configures the maximum paging mode capability (`Sv39` / `Sv48` / `Sv57`),
    /// transactionally re-validating any installed extension registry against the
    /// ADR-0004/ADR-0005 turn budget, sanitizing `satp` if downgraded, and flushing
    /// translation/fast-path caches if the capability changed.
    pub fn set_max_paging_mode(
        &mut self,
        mode: crate::isa::MaxPagingMode,
    ) -> Result<(), crate::ext::ExtensionConfigError> {
        if self.max_paging_mode == mode {
            self.capability_overrides.max_paging = Some(mode);
            self.state.csr.set_max_paging_mode(mode);
            return Ok(());
        }
        if let Some(reg) = &self.extensions {
            let caller_exts = reg.caller_extensions().to_vec();
            let route = reg.route();
            self.compose_isa_with_paging(self.isa, mode, caller_exts, route)?;
            self.capability_overrides.max_paging = Some(mode);
            return Ok(());
        }
        self.set_max_paging_mode_unchecked(mode);
        self.capability_overrides.max_paging = Some(mode);
        Ok(())
    }

    /// Configured PMP entry count (`Disabled` = 0, `Sixteen` = 16 entries at `G = 0`).
    pub const fn pmp_entries(&self) -> crate::isa::PmpEntries {
        self.pmp_entries
    }

    /// Builder helper configuring the hardware PMP entry count (`Disabled` or `Sixteen`).
    pub fn with_pmp_entries(mut self, entries: crate::isa::PmpEntries) -> Self {
        self.set_pmp_entries(entries);
        self
    }

    /// Configures the hardware PMP entry count (`Disabled` or `Sixteen`), synchronizing
    /// `CsrFile` and flushing translation/fast-path caches when the capability changes.
    pub fn set_pmp_entries(&mut self, entries: crate::isa::PmpEntries) {
        self.capability_overrides.pmp_entries = Some(entries);
        if self.pmp_entries != entries {
            self.pmp_entries = entries;
            self.state.csr.set_pmp_entries(entries);
            self.invalidate_fast_cache();
            self.invalidate_tlb();
        } else {
            self.state.csr.set_pmp_entries(entries);
        }
    }

    /// True when Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`) is enabled on this Hart.
    pub const fn pointer_masking(&self) -> bool {
        self.pointer_masking
    }

    /// Builder helper enabling or disabling Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`).
    pub fn with_pointer_masking(mut self, enabled: bool) -> Self {
        self.set_pointer_masking(enabled);
        self
    }

    /// Configures Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`), synchronizing `CsrFile`
    /// and flushing translation/fast-path caches when the capability changes.
    pub fn set_pointer_masking(&mut self, enabled: bool) {
        self.capability_overrides.pointer_masking = Some(enabled);
        if self.pointer_masking != enabled {
            self.pointer_masking = enabled;
            self.state.csr.set_pointer_masking(enabled);
            self.invalidate_fast_cache();
            self.invalidate_tlb();
        } else {
            self.state.csr.set_pointer_masking(enabled);
        }
    }

    /// True when `Svinval` (`sinval.vma`, `sfence.w.inval`, `sfence.inval.ir`) is enabled.
    pub const fn svinval(&self) -> bool {
        self.svinval
    }

    /// Builder helper enabling or disabling `Svinval` 1.0, transactionally
    /// re-validating any installed extension registry against Svinval's
    /// primary-decoder encodings (ADR-0005 §2.1.4).
    pub fn with_svinval(mut self, enabled: bool) -> Result<Self, crate::ext::ExtensionConfigError> {
        self.set_svinval(enabled)?;
        Ok(self)
    }

    /// Configures `Svinval` 1.0, transactionally re-validating any installed
    /// extension registry against Svinval's primary-decoder encodings before
    /// mutating state, and flushing translation/fast-path caches on change.
    pub fn set_svinval(&mut self, enabled: bool) -> Result<(), crate::ext::ExtensionConfigError> {
        if self.svinval == enabled {
            self.capability_overrides.svinval = Some(enabled);
            self.state.csr.set_svinval(enabled);
            return Ok(());
        }
        if enabled {
            if let Some(reg) = &self.extensions {
                crate::ext::oracle::validate_extensions_with_all_capabilities(
                    self.isa,
                    self.max_paging_mode,
                    true,
                    self.ssstateen,
                    self.sscofpmf,
                    self.hypervisor,
                    reg.route(),
                    reg.extensions(),
                )?;
            }
        }
        self.set_svinval_unchecked(enabled);
        self.capability_overrides.svinval = Some(enabled);
        Ok(())
    }

    /// Pre-validated internal setter used during `Machine` construction where
    /// `ExtensionRegistry::build_with_capabilities` has already validated `enabled`.
    pub(crate) fn set_svinval_unchecked(&mut self, enabled: bool) {
        if self.svinval != enabled {
            self.svinval = enabled;
            self.state.csr.set_svinval(enabled);
            self.invalidate_fast_cache();
            self.invalidate_tlb();
        } else {
            self.state.csr.set_svinval(enabled);
        }
    }

    /// True when `Svnapot` (64 KiB contiguous NAPOT leaf PTEs) is enabled.
    pub const fn svnapot(&self) -> bool {
        self.svnapot
    }

    /// Builder helper enabling or disabling `Svnapot` 1.0.
    pub fn with_svnapot(mut self, enabled: bool) -> Self {
        self.set_svnapot(enabled);
        self
    }

    /// Configures `Svnapot` 1.0, synchronizing `CsrFile` and flushing translation
    /// and fast-path caches when the capability changes.
    pub fn set_svnapot(&mut self, enabled: bool) {
        self.capability_overrides.svnapot = Some(enabled);
        if self.svnapot != enabled {
            self.svnapot = enabled;
            self.state.csr.set_svnapot(enabled);
            self.invalidate_fast_cache();
            self.invalidate_tlb();
        } else {
            self.state.csr.set_svnapot(enabled);
        }
    }

    /// True when `Svade` is enabled.
    pub const fn svade(&self) -> bool {
        self.svade
    }

    /// Builder helper enabling or disabling `Svade`.
    pub fn with_svade(mut self, enabled: bool) -> Self {
        self.set_svade(enabled);
        self
    }

    /// Configures `Svade` and synchronizes the CSR file.
    pub fn set_svade(&mut self, enabled: bool) {
        self.capability_overrides.svade = Some(enabled);
        self.svade = enabled;
        self.state.csr.set_svade(enabled);
    }

    /// True when `Svadu` is enabled.
    pub const fn svadu(&self) -> bool {
        self.svadu
    }

    /// Builder helper enabling or disabling `Svadu`.
    pub fn with_svadu(mut self, enabled: bool) -> Self {
        self.set_svadu(enabled);
        self
    }

    /// Configures `Svadu` and synchronizes the CSR file.
    pub fn set_svadu(&mut self, enabled: bool) {
        self.capability_overrides.svadu = Some(enabled);
        self.svadu = enabled;
        self.state.csr.set_svadu(enabled);
    }

    /// True when `Smstateen`/`Ssstateen` 1.0 (`mstateen0..3`, `sstateen0..3`) is enabled.
    pub const fn ssstateen(&self) -> bool {
        self.ssstateen
    }

    /// Builder helper enabling or disabling `Smstateen`/`Ssstateen` 1.0,
    /// transactionally re-validating any installed extension registry against
    /// `mstateen0..3`/`sstateen0..3` CSR ownership (ADR-0005 §2.1.4).
    pub fn with_ssstateen(
        mut self,
        enabled: bool,
    ) -> Result<Self, crate::ext::ExtensionConfigError> {
        self.set_ssstateen(enabled)?;
        Ok(self)
    }

    /// Configures `Smstateen`/`Ssstateen` 1.0, validating any installed extension
    /// registry in-place without resetting live `ext_states`.
    pub fn set_ssstateen(&mut self, enabled: bool) -> Result<(), crate::ext::ExtensionConfigError> {
        if self.ssstateen == enabled {
            self.capability_overrides.ssstateen = Some(enabled);
            self.state.csr.set_ssstateen(enabled);
            return Ok(());
        }
        if enabled {
            if let Some(reg) = &self.extensions {
                crate::ext::oracle::validate_extensions_with_all_capabilities(
                    self.isa,
                    self.max_paging_mode,
                    self.svinval,
                    true,
                    self.sscofpmf,
                    self.hypervisor,
                    reg.route(),
                    reg.extensions(),
                )?;
            }
        }
        self.set_ssstateen_unchecked(enabled);
        self.capability_overrides.ssstateen = Some(enabled);
        Ok(())
    }

    /// Pre-validated internal setter used during `Machine` construction.
    pub(crate) fn set_ssstateen_unchecked(&mut self, enabled: bool) {
        if self.ssstateen != enabled {
            self.ssstateen = enabled;
            self.state.csr.set_ssstateen(enabled);
            self.invalidate_fast_cache();
        } else {
            self.state.csr.set_ssstateen(enabled);
        }
    }

    /// True when `Sscofpmf` 1.0 (`scountovf`, `mhpmevent*`, `LCOFI`) is enabled.
    pub const fn sscofpmf(&self) -> bool {
        self.sscofpmf
    }

    /// Builder helper enabling or disabling `Sscofpmf` 1.0, transactionally
    /// re-validating any installed extension registry against
    /// `scountovf`/`hpmcounter3..31` CSR ownership (ADR-0005 §2.1.4).
    pub fn with_sscofpmf(
        mut self,
        enabled: bool,
    ) -> Result<Self, crate::ext::ExtensionConfigError> {
        self.set_sscofpmf(enabled)?;
        Ok(self)
    }

    /// Configures `Sscofpmf` 1.0, validating any installed extension registry
    /// in-place without resetting live `ext_states`.
    pub fn set_sscofpmf(&mut self, enabled: bool) -> Result<(), crate::ext::ExtensionConfigError> {
        if self.sscofpmf == enabled {
            self.capability_overrides.sscofpmf = Some(enabled);
            self.state.csr.set_sscofpmf(enabled);
            return Ok(());
        }
        if enabled {
            if let Some(reg) = &self.extensions {
                crate::ext::oracle::validate_extensions_with_all_capabilities(
                    self.isa,
                    self.max_paging_mode,
                    self.svinval,
                    self.ssstateen,
                    true,
                    self.hypervisor,
                    reg.route(),
                    reg.extensions(),
                )?;
            }
        }
        self.set_sscofpmf_unchecked(enabled);
        self.capability_overrides.sscofpmf = Some(enabled);
        Ok(())
    }

    /// Pre-validated internal setter used during `Machine` construction.
    pub(crate) fn set_sscofpmf_unchecked(&mut self, enabled: bool) {
        if self.sscofpmf != enabled {
            self.sscofpmf = enabled;
            self.state.csr.set_sscofpmf(enabled);
            self.invalidate_fast_cache();
        } else {
            self.state.csr.set_sscofpmf(enabled);
        }
    }

    /// Installs the Machine-selected AIA mode and `GEILEN` on this Hart.
    pub(crate) fn configure_aia(&mut self, mode: crate::csr::AiaMode, geilen: u8) {
        self.aia_mode = mode;
        self.aia_geilen = geilen;
        self.state.csr.configure_aia(mode, geilen);
    }

    /// True when `H` (Hypervisor 1.0) is enabled.
    pub const fn hypervisor(&self) -> bool {
        self.hypervisor
    }

    /// Builder helper enabling or disabling `H` (Hypervisor 1.0), transactionally
    /// re-validating any installed extension registry against H/VS CSR ownership.
    pub fn with_hypervisor(
        mut self,
        enabled: bool,
    ) -> Result<Self, crate::ext::ExtensionConfigError> {
        self.set_hypervisor(enabled)?;
        Ok(self)
    }

    /// Configures `H` (Hypervisor 1.0), validating any installed extension
    /// registry in-place without resetting live `ext_states`.
    pub fn set_hypervisor(
        &mut self,
        enabled: bool,
    ) -> Result<(), crate::ext::ExtensionConfigError> {
        if self.hypervisor == enabled {
            self.capability_overrides.hypervisor = Some(enabled);
            self.set_hypervisor_unchecked(enabled);
            return Ok(());
        }
        if let Some(reg) = &self.extensions {
            crate::ext::oracle::validate_extensions_with_all_capabilities(
                self.isa,
                self.max_paging_mode,
                self.svinval,
                self.ssstateen,
                self.sscofpmf,
                enabled,
                reg.route(),
                reg.extensions(),
            )?;
        }
        self.set_hypervisor_unchecked(enabled);
        self.capability_overrides.hypervisor = Some(enabled);
        Ok(())
    }

    /// Pre-validated internal setter used during `Machine` construction.
    pub(crate) fn set_hypervisor_unchecked(&mut self, enabled: bool) {
        let changed = self.hypervisor != enabled;
        self.hypervisor = enabled;
        self.debug.hypervisor = enabled;
        if !enabled {
            self.state.virtualized = false;
            self.debug.ebreakvs = false;
            self.debug.ebreakvu = false;
            self.debug.v = false;
        }
        if let Some(reg) = self.extensions.as_ref() {
            if reg.hypervisor() != enabled {
                let updated = Arc::new(reg.with_hypervisor_enabled(enabled));
                self.state.csr.set_extension_layout(
                    Some(updated.composed_misa()),
                    updated.has_vector_vs(),
                    updated.has_custom_extensions(),
                    self.compute_xs_bits_split(),
                );
                self.extensions = Some(updated);
            }
        }
        self.state.csr.set_hypervisor(enabled);
        if changed {
            self.invalidate_fast_cache();
            self.invalidate_tlb();
        }
    }

    /// Pre-validated internal setter used during `Machine` construction where
    /// `ExtensionRegistry::build_with_paging` has already validated `mode`.
    pub(crate) fn set_max_paging_mode_unchecked(&mut self, mode: crate::isa::MaxPagingMode) {
        if self.max_paging_mode != mode {
            self.max_paging_mode = mode;
            self.state.csr.set_max_paging_mode(mode);
            self.invalidate_fast_cache();
            self.invalidate_tlb();
        } else {
            self.state.csr.set_max_paging_mode(mode);
        }
    }

    /// Installed validated [`crate::ext::ExtensionRegistry`], if any extensions are active.
    pub fn extensions(&self) -> Option<&Arc<crate::ext::ExtensionRegistry>> {
        self.extensions.as_ref()
    }

    /// Atomically composes `(isa recipe + caller_extensions + route)` on this Hart (ADR-0005 §2.1.2).
    ///
    /// Validates the full candidate set before mutating any live state. On error, the previous
    /// profile, extension registry, per-Hart extension states, `misa`, and caches remain intact.
    /// An empty `caller_extensions` list retains all built-in recipe modules for `isa`.
    pub fn compose_isa(
        &mut self,
        isa: crate::isa::IsaProfile,
        caller_extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
        route: crate::ext::CompositionRoute,
    ) -> Result<(), crate::ext::ExtensionConfigError> {
        let max_paging = self
            .capability_overrides
            .max_paging
            .unwrap_or_else(|| isa.default_max_paging_mode());
        self.compose_isa_with_resolved_paging(isa, max_paging, caller_extensions, route)
    }

    /// Atomically composes `(isa recipe + max_paging + caller_extensions + route)` on this Hart,
    /// recording `max_paging` as an explicit paging override upon successful validation.
    pub fn compose_isa_with_paging(
        &mut self,
        isa: crate::isa::IsaProfile,
        max_paging: crate::isa::MaxPagingMode,
        caller_extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
        route: crate::ext::CompositionRoute,
    ) -> Result<(), crate::ext::ExtensionConfigError> {
        self.compose_isa_with_resolved_paging(isa, max_paging, caller_extensions, route)?;
        self.capability_overrides.max_paging = Some(max_paging);
        Ok(())
    }

    pub(super) fn compose_isa_with_resolved_paging(
        &mut self,
        isa: crate::isa::IsaProfile,
        max_paging: crate::isa::MaxPagingMode,
        caller_extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
        route: crate::ext::CompositionRoute,
    ) -> Result<(), crate::ext::ExtensionConfigError> {
        let pmp_entries = self
            .capability_overrides
            .pmp_entries
            .unwrap_or_else(|| isa.default_pmp_entries());
        let pointer_masking = self
            .capability_overrides
            .pointer_masking
            .unwrap_or_else(|| isa.default_pointer_masking());
        let svinval = self
            .capability_overrides
            .svinval
            .unwrap_or_else(|| isa.default_svinval());
        let svnapot = self
            .capability_overrides
            .svnapot
            .unwrap_or_else(|| isa.default_svnapot());
        let ssstateen = self
            .capability_overrides
            .ssstateen
            .unwrap_or_else(|| isa.default_ssstateen());
        let sscofpmf = self
            .capability_overrides
            .sscofpmf
            .unwrap_or_else(|| isa.default_sscofpmf());
        let hypervisor = self
            .capability_overrides
            .hypervisor
            .unwrap_or_else(|| isa.default_hypervisor());
        let built = crate::ext::ExtensionRegistry::build_with_all_capabilities(
            isa,
            max_paging,
            svinval,
            ssstateen,
            sscofpmf,
            hypervisor,
            route,
            caller_extensions,
        )?;
        let installed = if built.is_empty() {
            None
        } else {
            Some(Arc::new(built))
        };
        self.max_paging_mode = max_paging;
        self.pmp_entries = pmp_entries;
        self.pointer_masking = pointer_masking;
        self.svinval = svinval;
        self.svnapot = svnapot;
        self.svade = self
            .capability_overrides
            .svade
            .unwrap_or_else(|| isa.default_svade());
        self.svadu = self
            .capability_overrides
            .svadu
            .unwrap_or_else(|| isa.default_svadu());
        self.ssstateen = ssstateen;
        self.sscofpmf = sscofpmf;
        self.hypervisor = hypervisor;
        self.install_composed_registry(isa, installed);
        Ok(())
    }

    /// Installs a pre-validated extension registry for `isa`.
    pub(crate) fn install_composed_registry(
        &mut self,
        isa: crate::isa::IsaProfile,
        installed: Option<Arc<crate::ext::ExtensionRegistry>>,
    ) {
        self.isa = isa;
        self.debug.compressed = isa.allows_compressed();
        self.debug.hypervisor = self.hypervisor;
        if !self.hypervisor {
            self.state.virtualized = false;
            self.debug.ebreakvs = false;
            self.debug.ebreakvu = false;
            self.debug.v = false;
        }
        self.extensions = installed.clone();
        self.ext_states = installed
            .as_ref()
            .map_or_else(Vec::new, |reg| reg.init_states());
        let (composed_misa, has_vector_vs, has_custom, xs_bits) = match &self.extensions {
            Some(reg) => (
                Some(if self.hypervisor {
                    reg.composed_misa() | crate::csr::MISA_H_BIT
                } else {
                    reg.composed_misa() & !crate::csr::MISA_H_BIT
                }),
                reg.has_vector_vs(),
                reg.has_custom_extensions(),
                self.compute_xs_bits_split(),
            ),
            None => (None, false, false, (0, 0)),
        };
        self.state
            .csr
            .set_extension_layout(composed_misa, has_vector_vs, has_custom, xs_bits);
        self.state
            .csr
            .set_isa_with_capabilities(isa, self.max_paging_mode, self.pointer_masking);
        self.state.csr.set_pmp_entries(self.pmp_entries);
        self.state.csr.set_svinval(self.svinval);
        self.state.csr.set_svnapot(self.svnapot);
        self.state.csr.set_svade(self.svade);
        self.state.csr.set_svadu(self.svadu);
        self.state.csr.set_ssstateen(self.ssstateen);
        self.state.csr.set_sscofpmf(self.sscofpmf);
        self.state.csr.set_hypervisor(self.hypervisor);
        self.invalidate_fast_cache();
        self.invalidate_tlb();
    }

    /// Atomically switches the Hart's ISA profile while re-validating any installed caller
    /// extensions transactionally (ADR-0005 §2.1.2). On error, returns `Err(...)` and leaves the
    /// previous profile, registry, extension state, `misa`, and caches completely intact.
    pub fn set_isa_profile(
        &mut self,
        isa: crate::isa::IsaProfile,
    ) -> Result<(), crate::ext::ExtensionConfigError> {
        let (caller_exts, route) = match &self.extensions {
            Some(reg) => {
                if reg.isa() == isa {
                    self.isa = isa;
                    self.debug.compressed = isa.allows_compressed();
                    self.state.csr.set_isa_with_capabilities(
                        isa,
                        self.max_paging_mode,
                        self.pointer_masking,
                    );
                    self.invalidate_fast_cache();
                    return Ok(());
                }
                (reg.caller_extensions().to_vec(), reg.route())
            }
            None => (Vec::new(), crate::ext::CompositionRoute::Bounded),
        };
        let max_paging = self
            .capability_overrides
            .max_paging
            .unwrap_or_else(|| isa.default_max_paging_mode());
        self.compose_isa_with_resolved_paging(isa, max_paging, caller_exts, route)
    }

    /// Composes and installs pluggable ISA/CSR extensions on this Hart (ADR-0005 §2.1).
    ///
    /// Delegates to [`Self::compose_isa`] with the active [`crate::isa::IsaProfile`];
    /// an empty list retains built-in recipe modules, and validation failure leaves the
    /// previous composition intact.
    pub fn set_extensions(
        &mut self,
        extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
        route: crate::ext::CompositionRoute,
    ) -> Result<(), crate::ext::ExtensionConfigError> {
        self.compose_isa(self.isa, extensions, route)
    }

    pub(crate) fn verbose(&self) -> bool {
        self.verbose
    }

    /// 使用相同存储器创建core（指令+数据共用）
    pub fn new_with_memory(mem_size: usize) -> Self {
        let mem = Arc::new(Mutex::new(SimpleMemory::new(mem_size)));
        Self::new(mem.clone(), mem)
    }

    /// Creates a core with separate validated raw fetch and data ports.
    ///
    /// The legacy instruction/data handles remain independently supplied and
    /// serve operations outside the port set (System, MiscMem); AMO/LR/SC
    /// issue one atomic envelope per instruction through the same data port
    /// the ordinary loads and stores use (dev-plan §7.2).  The two raw ports
    /// are not merged; callers may connect them to distinct targets.
    pub fn new_with_physical_access(
        instruction_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
        data_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
        instruction_access: SharedPhysicalAccess,
        data_access: SharedDataAccess,
    ) -> Self {
        Self::new_with_physical_access_and_hart_id(
            instruction_mem,
            data_mem,
            instruction_access,
            data_access,
            0,
        )
    }

    /// Creates a core with separate validated raw fetch and data ports and an
    /// immutable hardware thread ID (`mhartid`) preserved across all resets.
    pub fn new_with_physical_access_and_hart_id(
        instruction_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
        data_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
        instruction_access: SharedPhysicalAccess,
        data_access: SharedDataAccess,
        hart_id: u32,
    ) -> Self {
        let mut core = Self::new(instruction_mem, data_mem);
        core.hart_id = hart_id;
        core.state.csr.enforce_hart_id(u64::from(hart_id));
        core.instruction_access = Some(instruction_access);
        core.data_access = Some(data_access);
        core
    }

    /// Generic convenience constructor for concrete validated-port handles.
    ///
    /// The data port must satisfy [`PhysicalDataAccess`] — ordinary accesses
    /// and atomic envelopes through one port object.
    pub fn new_with_physical_ports<I, D>(
        instruction_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
        data_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
        instruction_access: Arc<Mutex<I>>,
        data_access: Arc<Mutex<D>>,
    ) -> Self
    where
        I: PhysicalAccess + Send + 'static,
        D: PhysicalDataAccess + Send + 'static,
    {
        let instruction_access: SharedPhysicalAccess = instruction_access;
        let data_access: SharedDataAccess = data_access;
        Self::new_with_physical_access(instruction_mem, data_mem, instruction_access, data_access)
    }

    /// Installs separate raw fetch/data ports without changing the supplied
    /// legacy typed handles.  This is the minimal migration seam used by the
    /// standard native and flat facades; the data port must also carry the
    /// atomic envelope surface ([`PhysicalDataAccess`]).
    pub fn set_physical_access(
        &mut self,
        instruction_access: SharedPhysicalAccess,
        data_access: SharedDataAccess,
    ) {
        self.instruction_access = Some(instruction_access);
        self.data_access = Some(data_access);
        self.native_ram_tlb = None;
        self.native_ram_handle = None;
        self.software_tlb = None;
    }

    /// Preserve the legacy typed alignment rule for one native RAM mapping.
    ///
    /// The guest continues to submit its physical address unchanged; only
    /// requests wholly inside this configured RAM range are checked against
    /// their storage offset.  This is intentionally separate from the raw
    /// backend contract, which remains free to accept unaligned transfers.
    pub fn set_physical_storage_alignment(&mut self, storage_base: u64, storage_size: usize) {
        self.physical_storage_alignment = Some((storage_base, storage_size));
    }

    /// Records the platform's complete guest-physical RAM window `(ram_base, ram_size)`
    /// for both Native and Flat platforms so `Zicbo*` and `Zicclsm` validate the full
    /// span before issuing any physical write.
    pub fn set_ram_window(&mut self, ram_base: u64, ram_size: usize) {
        self.ram_window = Some((ram_base, ram_size));
    }

    /// Configures the guest-physical base address of the RAM-backed `tohost` 8-byte word
    /// (`[tohost_paddr .. tohost_paddr + 8)`). Resumable vector stores preflight-reject any
    /// overlap with this window before issuing explicit element data accesses.
    pub fn set_ram_tohost_window(&mut self, tohost_paddr: Option<u64>) {
        self.ram_tohost_window = tohost_paddr;
    }

    /// Returns the unresolved physical completion, if this Hart is terminal.
    pub fn unresolved_physical_access(&self) -> Option<&SimulatorFailure> {
        self.unresolved_physical_access.as_ref()
    }

    /// Clears a previously retained unresolved completion after the host has
    /// resolved or reconstructed the affected physical domain.
    pub fn clear_unresolved_physical_access(&mut self) {
        self.unresolved_physical_access = None;
    }

    /// Set verbosity
    pub fn set_verbose(&mut self, verbose: bool) {
        self.verbose = verbose;
    }

    pub(crate) fn is_wfi_waiting(&self) -> bool {
        self.wfi_wait
    }

    /// The selected profile admits Zca (IALIGN=16). The DM reads this to
    /// walk the program buffer as a parcel stream (contract D8).
    pub fn allows_compressed(&self) -> bool {
        self.isa.allows_compressed()
    }

    /// Get core state (read-only)
    pub fn state(&self) -> &CoreState {
        &self.state
    }

    /// Get mutable core state
    pub fn state_mut(&mut self) -> &mut CoreState {
        &mut self.state
    }

    /// Reset core. Clears the `haltreq` latch.
    /// entry_point: virtual address of entry point
    /// base_addr: base address of loaded ELF (used for VA -> PA translation)
    pub fn reset(&mut self, entry_point: u64, base_addr: u64) {
        self.clear_reservation();
        self.state = CoreState::default();
        self.state.csr.enforce_hart_id(u64::from(self.hart_id));
        self.state.csr.configure_aia(self.aia_mode, self.aia_geilen);
        self.state.pc = entry_point;
        // The selected ISA profile and composed extensions are fixed for the
        // Hart's lifetime, so a fresh architectural state reinstates `misa`,
        // IALIGN, and fresh per-Hart extension state atomically (ADR-0005 §2.2.3).
        self.ext_states = self
            .extensions
            .as_ref()
            .map_or_else(Vec::new, |reg| reg.init_states());
        let (composed_misa, has_vector_vs, has_custom, xs_bits) = match &self.extensions {
            Some(reg) => (
                Some(if self.hypervisor {
                    reg.composed_misa() | crate::csr::MISA_H_BIT
                } else {
                    reg.composed_misa() & !crate::csr::MISA_H_BIT
                }),
                reg.has_vector_vs(),
                reg.has_custom_extensions(),
                self.compute_xs_bits_split(),
            ),
            None => (None, false, false, (0, 0)),
        };
        self.state
            .csr
            .set_extension_layout(composed_misa, has_vector_vs, has_custom, xs_bits);
        self.state.csr.set_isa_with_capabilities(
            self.isa,
            self.max_paging_mode,
            self.pointer_masking,
        );
        self.state.csr.set_pmp_entries(self.pmp_entries);
        self.state.csr.set_svinval(self.svinval);
        self.state.csr.set_svnapot(self.svnapot);
        self.state.csr.set_ssstateen(self.ssstateen);
        self.state.csr.set_sscofpmf(self.sscofpmf);
        self.state.csr.set_hypervisor(self.hypervisor);
        self.state.csr.set_svade(self.svade);
        self.state.csr.set_svadu(self.svadu);
        self.observed_before_ext = None;
        self.observed_ext_vrf = None;
        self.base_addr = base_addr;
        self.wfi_wait = false;
        self.debug = debug_mode::HartDebug {
            compressed: self.isa.allows_compressed(),
            hypervisor: self.hypervisor,
            ..debug_mode::HartDebug::default()
        };
        self.trap_handler = TrapHandler::new();
        self.invalidate_fast_cache();
        self.invalidate_tlb();
    }
}
