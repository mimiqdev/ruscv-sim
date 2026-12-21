//! `RiscvCore` CSR metadata synchronization, access checks, reads, writes, and observation.

use super::*;

impl RiscvCore {
    /// Borrows all registered extensions' per-Hart states in registry index order.
    pub fn ext_states(&self) -> &[Box<dyn crate::ext::ExtensionState>] {
        &self.ext_states
    }

    /// Borrows a registered extension's per-Hart state by index.
    pub fn ext_state(&self, index: usize) -> &dyn crate::ext::ExtensionState {
        self.ext_states[index].as_ref()
    }

    /// Synthesizes `mstatus.XS` across all stateful user-context extensions per
    /// RISC-V Privileged Spec §3.1.6.6 (`Dirty > Clean > Initial > Off`).
    pub fn synthesized_xs(&self) -> crate::ext::ExtensionStatus {
        crate::ext::ExtensionStatus::from_bits(u64::from(self.compute_xs_bits()))
    }

    pub(super) fn compute_xs_bits_split_from(
        extensions: Option<&Arc<crate::ext::ExtensionRegistry>>,
        ext_states: &[Box<dyn crate::ext::ExtensionState>],
    ) -> (u8, u8) {
        let Some(reg) = extensions else {
            return (0, 0);
        };
        if !reg.has_xs_extensions() {
            return (0, 0);
        }
        let mut non_custom = crate::ext::ExtensionStatus::Off;
        let mut custom = crate::ext::ExtensionStatus::Off;
        for (ext, state) in reg.extensions().iter().zip(ext_states.iter()) {
            let desc = ext.descriptor();
            if desc.tracks_xs() {
                if matches!(desc.class, crate::ext::ExtensionClass::Custom) {
                    custom = custom.aggregate(state.xs_status());
                } else {
                    non_custom = non_custom.aggregate(state.xs_status());
                }
            }
        }
        (non_custom as u8, custom as u8)
    }

    pub(crate) fn compute_xs_bits_split(&self) -> (u8, u8) {
        Self::compute_xs_bits_split_from(self.extensions.as_ref(), &self.ext_states)
    }

    pub(crate) fn compute_xs_bits(&self) -> u8 {
        let (non_custom, custom) = self.compute_xs_bits_split();
        non_custom.max(custom)
    }

    pub(crate) fn sync_extension_xs(&mut self) {
        let (non_custom, custom) = self.compute_xs_bits_split();
        self.state.csr.set_xs_bits_split(non_custom, custom);
    }

    pub(crate) fn sync_csr_extension_metadata(&mut self) {
        self.sync_csr_extension_metadata_inner(false);
    }

    /// Synchronizes extension layout and unconditionally sanitizes capability-gated
    /// CSR state (used on `Machine::set_hart_state` state import).
    pub(crate) fn sync_and_sanitize_csr_metadata(&mut self) {
        self.sync_csr_extension_metadata_inner(true);
    }

    pub(super) fn sync_csr_extension_metadata_inner(&mut self, force_sanitize: bool) {
        if force_sanitize || self.state.csr.hypervisor() != self.hypervisor {
            self.state.csr.set_hypervisor(self.hypervisor);
        }
        if !self.hypervisor || self.state.privilege == PrivilegeMode::Machine {
            self.state.virtualized = false;
        }
        if self.state.csr.get_privilege() != self.state.privilege {
            self.state.csr.set_privilege(self.state.privilege);
        }
        if self.state.csr.virtualized() != self.state.virtualized {
            self.state.csr.set_virtualized(self.state.virtualized);
        }
        let expected_misa = self.extensions.as_ref().map(|reg| {
            if self.hypervisor {
                reg.composed_misa() | crate::csr::MISA_H_BIT
            } else {
                reg.composed_misa() & !crate::csr::MISA_H_BIT
            }
        });
        let expected_vs = self
            .extensions
            .as_ref()
            .is_some_and(|reg| reg.has_vector_vs());
        let expected_custom = self
            .extensions
            .as_ref()
            .is_some_and(|reg| reg.has_custom_extensions());
        let expected_xs = self.compute_xs_bits_split();
        if !self.state.csr.extension_layout_matches(
            expected_misa,
            expected_vs,
            expected_custom,
            self.isa,
        ) {
            self.state.csr.set_extension_layout(
                expected_misa,
                expected_vs,
                expected_custom,
                expected_xs,
            );
            self.state.csr.set_isa_with_capabilities(
                self.isa,
                self.max_paging_mode,
                self.pointer_masking,
            );
        } else if self.state.csr.xs_bits_split() != expected_xs {
            self.state
                .csr
                .set_xs_bits_split(expected_xs.0, expected_xs.1);
        }
        if force_sanitize || self.state.csr.max_paging_mode() != self.max_paging_mode {
            self.state.csr.set_max_paging_mode(self.max_paging_mode);
        }
        if force_sanitize || self.state.csr.pmp_entries() != self.pmp_entries {
            self.state.csr.set_pmp_entries(self.pmp_entries);
        }
        if force_sanitize || self.state.csr.pointer_masking() != self.pointer_masking {
            self.state.csr.set_pointer_masking(self.pointer_masking);
        }
        if force_sanitize || self.state.csr.svinval() != self.svinval {
            self.state.csr.set_svinval(self.svinval);
        }
        if force_sanitize || self.state.csr.svnapot() != self.svnapot {
            self.state.csr.set_svnapot(self.svnapot);
        }
        if force_sanitize || self.state.csr.svade() != self.svade {
            self.state.csr.set_svade(self.svade);
        }
        if force_sanitize || self.state.csr.svadu() != self.svadu {
            self.state.csr.set_svadu(self.svadu);
        }
        if force_sanitize || self.state.csr.ssstateen() != self.ssstateen {
            self.state.csr.set_ssstateen(self.ssstateen);
        }
        if force_sanitize || self.state.csr.sscofpmf() != self.sscofpmf {
            self.state.csr.set_sscofpmf(self.sscofpmf);
        }
    }

    pub(crate) fn csr_access_context(
        &self,
        is_debug_abstract: bool,
    ) -> crate::ext::CsrAccessContext {
        crate::ext::CsrAccessContext {
            privilege: if is_debug_abstract {
                PrivilegeMode::Machine
            } else {
                self.state.privilege
            },
            is_debug_abstract,
            menvcfg: self.state.csr.menvcfg(),
            senvcfg: self.state.csr.senvcfg(),
            mcounteren: self.state.csr.mcounteren(),
            scounteren: self.state.csr.scounteren(),
        }
    }

    pub(super) fn check_ext_csr_access(
        csr: &crate::csr::CsrFile,
        privilege: PrivilegeMode,
        virtualized: bool,
        addr: u16,
        is_write: bool,
        is_custom: bool,
    ) -> Result<(), crate::csr::CsrError> {
        let v = csr.hypervisor() && privilege != PrivilegeMode::Machine && virtualized;
        if v && is_write
            && crate::csr::CsrPermission::from_address(addr) == crate::csr::CsrPermission::ReadOnly
        {
            return Err(crate::csr::CsrError::ReadOnly(addr));
        }
        let required = crate::csr::CsrFile::get_required_privilege(addr);
        // Machine-only CSRs (addr[9:8] == 0b11) are never HS-qualified; any non-M access
        // must raise IllegalInstruction (cause 2) before checking HS-level state-enable bits.
        if required == PrivilegeMode::Machine && privilege != PrivilegeMode::Machine {
            return Err(crate::csr::CsrError::PrivilegeViolation(addr));
        }
        // In VU-mode, an implemented supervisor-level CSR (addr[9:8] == 0b01) is HS-qualified
        // whenever M-mode allows custom state (`mstateen0.C == 1`), regardless of `sstateen0.C`
        // (which does not restrict HS-mode).
        if v && privilege == PrivilegeMode::User && required == PrivilegeMode::Supervisor {
            if is_custom {
                csr.check_custom_state_access(PrivilegeMode::Supervisor, false, addr)?;
            }
            return Err(crate::csr::CsrError::VirtualInstruction(addr));
        }
        if is_custom {
            csr.check_custom_state_access(privilege, virtualized, addr)?;
        }
        csr.check_privilege_at_mode_with_ext(privilege, virtualized, addr, is_write, true)
    }

    pub(crate) fn read_csr_parts(
        state: &CoreState,
        extensions: Option<&Arc<crate::ext::ExtensionRegistry>>,
        ext_states: &[Box<dyn crate::ext::ExtensionState>],
        addr: u16,
        is_debug_abstract: bool,
    ) -> Result<u64, crate::csr::CsrError> {
        let csr = &state.csr;
        let ext_owner = if !(state.fp_state_enabled() && crate::csr::is_fp_csr(addr)) {
            extensions.and_then(|reg| reg.lookup_csr_owner(addr).map(|owner| (reg, owner)))
        } else {
            None
        };
        if !is_debug_abstract {
            if let Some((reg, owner)) = ext_owner {
                let is_custom = matches!(
                    reg.extensions()[owner].descriptor().class,
                    crate::ext::ExtensionClass::Custom
                );
                Self::check_ext_csr_access(
                    csr,
                    state.privilege,
                    state.virtualized,
                    addr,
                    false,
                    is_custom,
                )?;
            } else {
                csr.check_privilege_at_mode(state.privilege, state.virtualized, addr, false)?;
            }
        }
        let effective_v = !is_debug_abstract
            && csr.hypervisor()
            && state.privilege != PrivilegeMode::Machine
            && state.virtualized;
        if state.fp_state_enabled() && crate::csr::is_fp_csr(addr) {
            if !is_debug_abstract && !csr.fp_state_not_off_in_mode(effective_v) {
                return Err(crate::csr::CsrError::FpStateDisabled(addr));
            }
            return state
                .fp_csr_value(addr)
                .ok_or(crate::csr::CsrError::InvalidAddress(addr));
        }
        let raw_csr = if is_debug_abstract {
            csr.read_as_machine(addr)
        } else {
            csr.read_at_unchecked_mode(state.privilege, state.virtualized, addr)
        };
        match raw_csr {
            Ok(mut val) => {
                if addr == machine::MSTATUS
                    || addr == crate::csr::supervisor::SSTATUS
                    || (csr.hypervisor() && addr == crate::csr::virtualization::VSSTATUS)
                {
                    let is_vsstatus = csr.hypervisor()
                        && (addr == crate::csr::virtualization::VSSTATUS
                            || (effective_v && addr == crate::csr::supervisor::SSTATUS));
                    let (live_non_custom, live_custom) =
                        Self::compute_xs_bits_split_from(extensions, ext_states);
                    let live_xs = if is_vsstatus {
                        if csr.guest_custom_xs_visible() {
                            live_non_custom.max(live_custom)
                        } else {
                            live_non_custom
                        }
                    } else {
                        live_non_custom.max(live_custom)
                    };
                    let stored_xs = if is_vsstatus {
                        csr.guest_xs_bits()
                    } else {
                        csr.xs_bits()
                    };
                    if live_xs != stored_xs {
                        val = (val & !crate::csr::mstatus::XS)
                            | (u64::from(live_xs) << crate::csr::mstatus::XS_SHIFT);
                        let fs_dirty =
                            (val & crate::csr::mstatus::FS) == crate::csr::mstatus::FS_DIRTY;
                        let vs_dirty =
                            (val & crate::csr::mstatus::VS) == crate::csr::mstatus::VS_DIRTY;
                        let xs_dirty = live_xs == 0b11;
                        if fs_dirty || vs_dirty || xs_dirty {
                            val |= crate::csr::mstatus::SD;
                        } else {
                            val &= !crate::csr::mstatus::SD;
                        }
                    }
                }
                Ok(val)
            }
            Err(crate::csr::CsrError::InvalidAddress(_)) => {
                if let Some(reg) = extensions {
                    if let Some(owner) = reg.lookup_csr_owner(addr) {
                        let owner_desc = reg.extensions()[owner].descriptor();
                        if !is_debug_abstract
                            && matches!(owner_desc.class, crate::ext::ExtensionClass::Custom)
                        {
                            csr.check_custom_state_access(
                                state.privilege,
                                state.virtualized,
                                addr,
                            )?;
                        }
                        if effective_v
                            && owner_desc.tracks_vs()
                            && !csr.vector_state_enabled_in_mode(true)
                        {
                            return Err(crate::csr::CsrError::PrivilegeViolation(addr));
                        }
                        let ctx = crate::ext::CsrAccessContext {
                            privilege: if is_debug_abstract {
                                PrivilegeMode::Machine
                            } else {
                                state.privilege
                            },
                            is_debug_abstract,
                            menvcfg: csr.menvcfg(),
                            senvcfg: csr.senvcfg(),
                            mcounteren: csr.mcounteren(),
                            scounteren: csr.scounteren(),
                        };
                        return reg.extensions()[owner].inspect_csr(
                            ext_states[owner].as_ref(),
                            addr,
                            ctx,
                        );
                    }
                }
                Err(crate::csr::CsrError::InvalidAddress(addr))
            }
            Err(err) => Err(err),
        }
    }

    /// Reads any architectural or extension CSR with current-privilege checks.
    ///
    /// Enforces privilege/delegation rules, `Smstateen`/`Ssstateen` custom gates,
    /// `FS` gates on FP CSRs, and guest (`V=1`) `VS` gates on vector CSRs.
    /// Non-virtualized (`V=0`) vector CSR inspection remains permitted for host/test
    /// introspection (use `read_csr_as_machine` for unrestricted M-mode abstract reads).
    pub fn read_csr(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        self.read_csr_synced(addr, false)
    }

    /// Reads any architectural or extension CSR as an M-mode abstract access.
    pub fn read_csr_as_machine(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        self.read_csr_synced(addr, true)
    }

    pub(super) fn csr_capabilities_match(&self, csr: &crate::csr::CsrFile) -> bool {
        let expected_misa = self.extensions.as_ref().map(|reg| {
            if self.hypervisor {
                reg.composed_misa() | crate::csr::MISA_H_BIT
            } else {
                reg.composed_misa() & !crate::csr::MISA_H_BIT
            }
        });
        let expected_vs = self
            .extensions
            .as_ref()
            .is_some_and(|reg| reg.has_vector_vs());
        let expected_custom = self
            .extensions
            .as_ref()
            .is_some_and(|reg| reg.has_custom_extensions());
        csr.hypervisor() == self.hypervisor
            && csr.extension_layout_matches(expected_misa, expected_vs, expected_custom, self.isa)
            && csr.xs_bits_split() == self.compute_xs_bits_split()
            && csr.max_paging_mode() == self.max_paging_mode
            && csr.pmp_entries() == self.pmp_entries
            && csr.pointer_masking() == self.pointer_masking
            && csr.svinval() == self.svinval
            && csr.svnapot() == self.svnapot
            && csr.svade() == self.svade
            && csr.svadu() == self.svadu
            && csr.ssstateen() == self.ssstateen
            && csr.sscofpmf() == self.sscofpmf
    }

    pub(super) fn read_csr_synced(
        &self,
        addr: u16,
        is_debug_abstract: bool,
    ) -> Result<u64, crate::csr::CsrError> {
        if !self.csr_capabilities_match(&self.state.csr) {
            let mut synced = self.state.clone();
            if synced.csr.hypervisor() != self.hypervisor {
                synced.csr.set_hypervisor(self.hypervisor);
            }
            if !self.hypervisor || synced.privilege == PrivilegeMode::Machine {
                synced.virtualized = false;
                synced.csr.set_virtualized(false);
            }
            let expected_misa = self.extensions.as_ref().map(|reg| {
                if self.hypervisor {
                    reg.composed_misa() | crate::csr::MISA_H_BIT
                } else {
                    reg.composed_misa() & !crate::csr::MISA_H_BIT
                }
            });
            let expected_vs = self
                .extensions
                .as_ref()
                .is_some_and(|reg| reg.has_vector_vs());
            let expected_custom = self
                .extensions
                .as_ref()
                .is_some_and(|reg| reg.has_custom_extensions());
            let expected_xs = self.compute_xs_bits_split();
            if !synced.csr.extension_layout_matches(
                expected_misa,
                expected_vs,
                expected_custom,
                self.isa,
            ) {
                synced.csr.set_extension_layout(
                    expected_misa,
                    expected_vs,
                    expected_custom,
                    expected_xs,
                );
                synced.csr.set_isa_with_capabilities(
                    self.isa,
                    self.max_paging_mode,
                    self.pointer_masking,
                );
            } else if synced.csr.xs_bits_split() != expected_xs {
                synced.csr.set_xs_bits_split(expected_xs.0, expected_xs.1);
            }
            if synced.csr.max_paging_mode() != self.max_paging_mode {
                synced.csr.set_max_paging_mode(self.max_paging_mode);
            }
            if synced.csr.pmp_entries() != self.pmp_entries {
                synced.csr.set_pmp_entries(self.pmp_entries);
            }
            if synced.csr.pointer_masking() != self.pointer_masking {
                synced.csr.set_pointer_masking(self.pointer_masking);
            }
            if synced.csr.svinval() != self.svinval {
                synced.csr.set_svinval(self.svinval);
            }
            if synced.csr.svnapot() != self.svnapot {
                synced.csr.set_svnapot(self.svnapot);
            }
            if synced.csr.svade() != self.svade {
                synced.csr.set_svade(self.svade);
            }
            if synced.csr.svadu() != self.svadu {
                synced.csr.set_svadu(self.svadu);
            }
            if synced.csr.ssstateen() != self.ssstateen {
                synced.csr.set_ssstateen(self.ssstateen);
            }
            if synced.csr.sscofpmf() != self.sscofpmf {
                synced.csr.set_sscofpmf(self.sscofpmf);
            }
            return Self::read_csr_parts(
                &synced,
                self.extensions.as_ref(),
                &self.ext_states,
                addr,
                is_debug_abstract,
            );
        }
        Self::read_csr_parts(
            &self.state,
            self.extensions.as_ref(),
            &self.ext_states,
            addr,
            is_debug_abstract,
        )
    }

    /// Writes any architectural or extension CSR with current-privilege checks.
    pub fn write_csr(&mut self, addr: u16, value: u64) -> Result<(), crate::csr::CsrError> {
        self.write_csr_inner(addr, value, false)
    }

    pub(super) fn begin_ext_state_tx(
        &mut self,
        owner: usize,
    ) -> (bool, Option<Box<dyn crate::ext::ExtensionState>>) {
        let in_place_undo = self.ext_states[owner].supports_in_place_undo();
        let snap = if in_place_undo {
            self.ext_states[owner].begin_undo();
            None
        } else {
            Some(self.ext_states[owner].clone_box())
        };
        (in_place_undo, snap)
    }

    pub(super) fn finish_ext_state_tx(
        &mut self,
        owner: usize,
        in_place_undo: bool,
        snap: Option<Box<dyn crate::ext::ExtensionState>>,
        commit: bool,
    ) {
        if commit {
            if in_place_undo {
                self.ext_states[owner].commit_undo();
            }
        } else if let Some(prev) = snap {
            self.ext_states[owner] = prev;
        } else if in_place_undo {
            self.ext_states[owner].rollback_undo();
        }
    }

    /// Flushes any extension CSR deltas that occurred so far in the current step
    /// before a host-side CSR mutation (such as `mark_fs_dirty` from `write_fpr` or
    /// `accrue_fflags`) so observation order matches execution order.
    pub(crate) fn checkpoint_observed_ext_csr_deltas(&mut self) {
        if !self.observation_demand {
            return;
        }
        let Some((ext_index, ref before_state)) = self.observed_before_ext else {
            return;
        };
        let Some(after_state) = self.ext_states.get(ext_index) else {
            return;
        };
        let mut ext_csrs = Vec::new();
        let mut ext_vrf = Vec::new();
        after_state.observe_delta(before_state.as_ref(), &mut ext_csrs, &mut ext_vrf);
        if ext_csrs.is_empty() && ext_vrf.is_empty() {
            return;
        }
        if !ext_csrs.is_empty() {
            self.state.csr.ensure_observation(true);
            for access in ext_csrs {
                self.state.csr.record_observed_write(access);
            }
        }
        if !ext_vrf.is_empty() {
            self.observed_ext_vrf
                .get_or_insert_with(Vec::new)
                .extend(ext_vrf);
        }
        self.observed_before_ext = Some((ext_index, self.ext_states[ext_index].clone_box()));
    }

    pub(crate) fn record_observed_ext_csr_deltas(&mut self) {
        self.record_observed_ext_csr_deltas_skipping(None);
    }

    pub(crate) fn record_observed_ext_csr_deltas_skipping(&mut self, skip_addr: Option<u16>) {
        if !self.observation_demand {
            return;
        }
        let Some((ext_index, before_state)) = self.observed_before_ext.take() else {
            return;
        };
        let Some(after_state) = self.ext_states.get(ext_index) else {
            return;
        };
        let mut ext_csrs = Vec::new();
        let mut ext_vrf = Vec::new();
        after_state.observe_delta(before_state.as_ref(), &mut ext_csrs, &mut ext_vrf);
        if !ext_csrs.is_empty() {
            self.state.csr.ensure_observation(true);
            for access in ext_csrs {
                if Some(access.addr) != skip_addr {
                    self.state.csr.record_observed_write(access);
                }
            }
        }
        if let Some(existing) = &mut self.observed_ext_vrf {
            existing.extend(ext_vrf);
        } else {
            self.observed_ext_vrf = Some(ext_vrf);
        }
    }

    /// Writes any architectural or extension CSR as an M-mode abstract access.
    pub fn write_csr_as_machine(
        &mut self,
        addr: u16,
        value: u64,
    ) -> Result<(), crate::csr::CsrError> {
        self.write_csr_inner(addr, value, true)
    }

    pub(super) fn write_csr_inner(
        &mut self,
        addr: u16,
        value: u64,
        is_debug_abstract: bool,
    ) -> Result<(), crate::csr::CsrError> {
        self.sync_csr_extension_metadata();
        let ext_owner = if !(self.state.fp_state_enabled() && crate::csr::is_fp_csr(addr)) {
            self.extensions
                .as_ref()
                .and_then(|reg| reg.lookup_csr_owner(addr).map(|owner| (reg, owner)))
        } else {
            None
        };
        if !is_debug_abstract {
            if let Some((reg, owner)) = ext_owner {
                let is_custom = matches!(
                    reg.extensions()[owner].descriptor().class,
                    crate::ext::ExtensionClass::Custom
                );
                Self::check_ext_csr_access(
                    &self.state.csr,
                    self.state.privilege,
                    self.state.virtualized,
                    addr,
                    true,
                    is_custom,
                )?;
            } else {
                self.state.csr.check_privilege_at_mode(
                    self.state.privilege,
                    self.state.virtualized,
                    addr,
                    true,
                )?;
            }
        }
        if crate::csr::CsrPermission::from_address(addr) == crate::csr::CsrPermission::ReadOnly {
            return Err(crate::csr::CsrError::ReadOnly(addr));
        }
        let effective_v = !is_debug_abstract
            && self.state.csr.hypervisor()
            && self.state.privilege != PrivilegeMode::Machine
            && self.state.virtualized;
        if self.state.fp_state_enabled() && crate::csr::is_fp_csr(addr) {
            if !is_debug_abstract {
                if !self.state.csr.fp_state_not_off_in_mode(effective_v) {
                    return Err(crate::csr::CsrError::FpStateDisabled(addr));
                }
                self.state.set_fp_csr_value(addr, value);
                self.state.csr.mark_fs_dirty_in_mode(effective_v);
            } else {
                self.state.set_fp_csr_value(addr, value);
            }
            return Ok(());
        }
        let write_result = if is_debug_abstract {
            self.state.csr.write_as_machine(addr, value)
        } else {
            self.state.csr.write(addr, value)
        };
        match write_result {
            Ok(()) => {
                if self.state.csr.take_fast_cache_invalidation() {
                    self.invalidate_fast_cache();
                }
                Ok(())
            }
            Err(crate::csr::CsrError::InvalidAddress(_)) => {
                let Some(reg) = self.extensions.as_ref().cloned() else {
                    return Err(crate::csr::CsrError::InvalidAddress(addr));
                };
                let Some(owner) = reg.lookup_csr_owner(addr) else {
                    return Err(crate::csr::CsrError::InvalidAddress(addr));
                };
                let owner_desc = reg.extensions()[owner].descriptor();
                if !is_debug_abstract {
                    if matches!(owner_desc.class, crate::ext::ExtensionClass::Custom) {
                        self.state.csr.check_custom_state_access(
                            self.state.privilege,
                            self.state.virtualized,
                            addr,
                        )?;
                    }
                    if owner_desc.tracks_vs()
                        && !self.state.csr.vector_state_enabled_in_mode(effective_v)
                    {
                        return Err(crate::csr::CsrError::PrivilegeViolation(addr));
                    }
                }
                let ctx = self.csr_access_context(is_debug_abstract);
                let (in_place_undo, snap) = self.begin_ext_state_tx(owner);
                let outcome = match reg.extensions()[owner].write_csr(
                    self.ext_states[owner].as_mut(),
                    addr,
                    value,
                    ctx,
                ) {
                    Ok(outcome) => {
                        self.finish_ext_state_tx(owner, in_place_undo, snap, true);
                        outcome
                    }
                    Err(err) => {
                        self.finish_ext_state_tx(owner, in_place_undo, snap, false);
                        return Err(err);
                    }
                };
                if !is_debug_abstract && owner_desc.tracks_vs() {
                    self.state.csr.mark_vs_dirty_in_mode(effective_v);
                }
                self.state.csr.apply_side_effects_for_mode(
                    outcome.side_effects,
                    owner_desc.tracks_xs(),
                    owner_desc.tracks_vs(),
                    effective_v,
                );
                if owner_desc.tracks_xs() {
                    self.sync_extension_xs();
                }
                if self.state.csr.take_fast_cache_invalidation() {
                    self.invalidate_fast_cache();
                }
                Ok(())
            }
            Err(err) => Err(err),
        }
    }
}
