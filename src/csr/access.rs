//! `CsrFile` privilege checks, register accessors, read/write execution, observation, counters, and RMW helpers.

use super::*;

impl CsrFile {
    /// Get current privilege mode
    pub fn get_privilege(&self) -> PrivilegeMode {
        self.privilege
    }

    /// Set privilege mode (entering M-mode always clears virtualization `V`).
    pub fn set_privilege(&mut self, mode: PrivilegeMode) {
        self.privilege = mode;
        if mode == PrivilegeMode::Machine {
            self.virtualized = false;
        }
    }

    /// Get minimum required privilege for CSR access (bits [9:8])
    pub(crate) fn get_required_privilege(addr: u16) -> PrivilegeMode {
        match (addr >> 8) & 0b11 {
            0 => PrivilegeMode::User,
            1 => PrivilegeMode::Supervisor,
            3 => PrivilegeMode::Machine,
            _ => PrivilegeMode::Machine, // Reserved, default to Machine
        }
    }

    /// Check if `(privilege, virtualized)` can access CSR `addr` (centralized
    /// architectural gate, ADR-0005 §2.3.2 & Hypervisor §18.1 / §18.6).
    pub(crate) fn check_privilege_at_mode(
        &self,
        privilege: PrivilegeMode,
        virtualized: bool,
        addr: u16,
        is_write: bool,
    ) -> Result<(), CsrError> {
        self.check_privilege_at_mode_with_ext(privilege, virtualized, addr, is_write, false)
    }

    /// Check if `(privilege, virtualized)` can access CSR `addr`, optionally treating
    /// `addr` as an implemented extension CSR owned by `ExtensionRegistry`.
    pub(crate) fn check_privilege_at_mode_with_ext(
        &self,
        privilege: PrivilegeMode,
        virtualized: bool,
        addr: u16,
        is_write: bool,
        is_implemented_ext_csr: bool,
    ) -> Result<(), CsrError> {
        let v = self.hypervisor && privilege != PrivilegeMode::Machine && virtualized;
        if self.aia.is_some() && Self::is_aia_new_csr(addr) && !self.aia_csr_exists(addr) {
            if v && addr == supervisor::STOPEI {
                return Err(CsrError::VirtualInstruction(addr));
            }
            return Err(CsrError::InvalidAddress(addr));
        }
        // Hypervisor/VS CSR space (addr[9:8] == 0b10) exists only for implemented CSRs when H is enabled.
        if self.hypervisor
            && ((addr >> 8) & 0b11) == 0b10
            && !self.is_implemented_hypervisor_or_vs_csr(addr)
        {
            return Err(CsrError::InvalidAddress(addr));
        }
        // In V=1, writing a read-only CSR is never HS-qualified -> IllegalInstruction (ReadOnly).
        if v && is_write && CsrPermission::from_address(addr) == CsrPermission::ReadOnly {
            return Err(CsrError::ReadOnly(addr));
        }

        if ((addr >> 8) & 0b11) == 0b10 {
            if self.hypervisor
                && addr == virtualization::VSTIMECMP
                && privilege != PrivilegeMode::Machine
            {
                const TM_BIT: u64 = 1 << 1;
                if !self.sstc_enabled() || (self.csrs.mcounteren & TM_BIT) == 0 {
                    return Err(CsrError::PrivilegeViolation(addr));
                }
            }
            if !v {
                if privilege == PrivilegeMode::User {
                    return Err(CsrError::PrivilegeViolation(addr));
                }
                if privilege == PrivilegeMode::Supervisor {
                    if self.ssstateen {
                        if addr == hypervisor::HENVCFG
                            && (self.csrs.mstateen[0] & stateen::ENVCFG) == 0
                        {
                            return Err(CsrError::PrivilegeViolation(addr));
                        }
                        if (hypervisor::HSTATEEN0..=hypervisor::HSTATEEN3).contains(&addr) {
                            let idx = (addr - hypervisor::HSTATEEN0) as usize;
                            if (self.csrs.mstateen[idx] & stateen::SE0) == 0 {
                                return Err(CsrError::PrivilegeViolation(addr));
                            }
                        }
                    }
                    self.check_aia_stateen(privilege, v, addr)?;
                    if addr == hypervisor::HGATP && (self.mstatus() & mstatus::TVM) != 0 {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                }
                self.check_aia_stage56(privilege, v, addr, is_write)?;
                return Ok(());
            } else {
                // V=1 (VS or VU): M-mode stateen blocks raise IllegalInstruction (2);
                // all other H/VS CSR accesses are HS-qualified and raise VirtualInstruction (22).
                if self.ssstateen {
                    if addr == hypervisor::HENVCFG && (self.csrs.mstateen[0] & stateen::ENVCFG) == 0
                    {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                    if (hypervisor::HSTATEEN0..=hypervisor::HSTATEEN3).contains(&addr) {
                        let idx = (addr - hypervisor::HSTATEEN0) as usize;
                        if (self.csrs.mstateen[idx] & stateen::SE0) == 0 {
                            return Err(CsrError::PrivilegeViolation(addr));
                        }
                    }
                }
                self.check_aia_stateen(privilege, v, addr)?;
                return Err(CsrError::VirtualInstruction(addr));
            }
        }

        let required = Self::get_required_privilege(addr);
        if (privilege as u8) < (required as u8) {
            if v && required == PrivilegeMode::Supervisor {
                if !self.is_implemented_s_csr(addr) && !is_implemented_ext_csr {
                    return Err(CsrError::InvalidAddress(addr));
                }
                if self.ssstateen {
                    if addr == supervisor::SENVCFG && (self.csrs.mstateen[0] & stateen::ENVCFG) == 0
                    {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                    if (supervisor::SSTATEEN0..=supervisor::SSTATEEN3).contains(&addr) {
                        let idx = (addr - supervisor::SSTATEEN0) as usize;
                        if (self.csrs.mstateen[idx] & stateen::SE0) == 0 {
                            return Err(CsrError::PrivilegeViolation(addr));
                        }
                    }
                }
                self.check_aia_stateen(privilege, v, addr)?;
                if addr == supervisor::STIMECMP {
                    const TM_BIT: u64 = 1 << 1;
                    if !self.sstc_enabled() || (self.csrs.mcounteren & TM_BIT) == 0 {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                }
                return Err(CsrError::VirtualInstruction(addr));
            }
            return Err(CsrError::PrivilegeViolation(addr));
        }

        // Zicntr / HPM counter gating (Privileged §3.1.11, §4.1.7, §18.2.8):
        if matches!(
            addr,
            unprivileged::CYCLE | unprivileged::TIME | unprivileged::INSTRET
        ) || (self.sscofpmf
            && (unprivileged::HPMCOUNTER3..=unprivileged::HPMCOUNTER31).contains(&addr))
        {
            let bit = 1u64 << (addr - unprivileged::CYCLE);
            match (privilege, v) {
                (PrivilegeMode::Machine, _) => {}
                (PrivilegeMode::Supervisor, false) => {
                    if (self.csrs.mcounteren & bit) == 0 {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                }
                (PrivilegeMode::User, false) => {
                    if (self.csrs.mcounteren & self.csrs.scounteren & bit) == 0 {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                }
                (PrivilegeMode::Supervisor, true) => {
                    if (self.csrs.mcounteren & bit) == 0 {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                    if (self.csrs.hcounteren & bit) == 0 {
                        return Err(CsrError::VirtualInstruction(addr));
                    }
                }
                (PrivilegeMode::User, true) => {
                    if (self.csrs.mcounteren & bit) == 0 {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                    if (self.csrs.hcounteren & self.csrs.scounteren & bit) == 0 {
                        return Err(CsrError::VirtualInstruction(addr));
                    }
                }
            }
        }

        // Smstateen/Ssstateen gating when enabled:
        if self.ssstateen && privilege == PrivilegeMode::Supervisor {
            if addr == supervisor::SENVCFG {
                if (self.csrs.mstateen[0] & stateen::ENVCFG) == 0 {
                    return Err(CsrError::PrivilegeViolation(addr));
                }
                if v && (self.csrs.hstateen[0] & stateen::ENVCFG) == 0 {
                    return Err(CsrError::VirtualInstruction(addr));
                }
            }
            if (supervisor::SSTATEEN0..=supervisor::SSTATEEN3).contains(&addr) {
                let idx = (addr - supervisor::SSTATEEN0) as usize;
                if (self.csrs.mstateen[idx] & stateen::SE0) == 0 {
                    return Err(CsrError::PrivilegeViolation(addr));
                }
                if v && (self.csrs.hstateen[idx] & stateen::SE0) == 0 {
                    return Err(CsrError::VirtualInstruction(addr));
                }
            }
        }

        // Sstc §2.1 & Hypervisor §18.2.9:
        if addr == supervisor::STIMECMP && privilege == PrivilegeMode::Supervisor {
            const TM_BIT: u64 = 1 << 1;
            if !self.sstc_enabled() || (self.csrs.mcounteren & TM_BIT) == 0 {
                return Err(CsrError::PrivilegeViolation(addr));
            }
            if v && ((self.csrs.henvcfg & envcfg::STCE) == 0
                || (self.csrs.hcounteren & TM_BIT) == 0)
            {
                return Err(CsrError::VirtualInstruction(addr));
            }
        }

        // TVM / VTVM gating on satp / vsatp:
        if addr == supervisor::SATP && privilege == PrivilegeMode::Supervisor {
            if v {
                if (self.csrs.hstatus & hstatus::VTVM) != 0 {
                    return Err(CsrError::VirtualInstruction(addr));
                }
            } else if (self.mstatus() & mstatus::TVM) != 0 {
                return Err(CsrError::PrivilegeViolation(addr));
            }
        }
        if self.aia.is_some() {
            self.check_aia_stateen(privilege, v, addr)?;
            self.check_aia_stage56(privilege, v, addr, is_write)?;
        }
        Ok(())
    }

    /// Check if `privilege` can access CSR (centralized architectural gate, ADR-0005 §2.3.2).
    #[allow(dead_code)]
    pub(crate) fn check_privilege_at(
        &self,
        privilege: PrivilegeMode,
        addr: u16,
    ) -> Result<(), CsrError> {
        self.check_privilege_at_mode(privilege, false, addr, false)
    }

    /// Check if current `(privilege, virtualized)` can access CSR.
    pub(crate) fn check_privilege(&self, addr: u16) -> Result<(), CsrError> {
        self.check_privilege_at_mode(self.privilege, self.virtualized, addr, false)
    }

    /// Check if current `(privilege, virtualized)` can read/write CSR.
    pub(crate) fn check_privilege_with_write(
        &self,
        addr: u16,
        is_write: bool,
    ) -> Result<(), CsrError> {
        self.check_privilege_at_mode(self.privilege, self.virtualized, addr, is_write)
    }

    /// The whole `mstatus` register, independent of the current privilege.
    ///
    /// The Hart reads TVM, TSR, TW, and the trap-return fields through this
    /// path because those checks apply in modes that cannot read `mstatus`.
    #[inline]
    pub(crate) fn mstatus(&self) -> u64 {
        self.csrs.mstatus
    }

    /// The whole `mip` register, independent of the current privilege.
    ///
    /// Interrupt sampling runs in S and U, which cannot read `mip`.
    #[inline]
    pub(crate) fn mip(&self) -> u64 {
        self.mip_value()
    }

    /// True when Sstc is enabled (`menvcfg.STCE == 1`).
    #[inline]
    pub(crate) fn sstc_enabled(&self) -> bool {
        (self.csrs.menvcfg & envcfg::STCE) != 0
    }

    /// True when the selected ISA profile enables RVA23 scalar extensions.
    #[inline]
    pub(crate) const fn is_rva23_scalar(&self) -> bool {
        self.rva23_scalar
    }

    /// True when `Svpbmt` is active (`menvcfg.PBMTE == 1`, and `henvcfg.PBMTE == 1` under `V=1`).
    #[inline]
    pub(crate) fn svpbmt_enabled(&self) -> bool {
        self.svpbmt_enabled_for_virtualized(self.virtualized)
    }

    /// True when host/G-stage `Svpbmt` is active (`rva23_scalar && menvcfg.PBMTE == 1`),
    /// independent of `henvcfg.PBMTE`.
    #[inline]
    pub(crate) fn svpbmt_host_enabled(&self) -> bool {
        self.rva23_scalar && (self.csrs.menvcfg & envcfg::PBMTE) != 0
    }

    /// True when `Svpbmt` is active for the supplied effective virtualization state
    /// (`VS`-stage checks `menvcfg.PBMTE && henvcfg.PBMTE`).
    #[inline]
    pub(crate) fn svpbmt_enabled_for_virtualized(&self, virtualized: bool) -> bool {
        self.svpbmt_host_enabled() && (!virtualized || (self.csrs.henvcfg & envcfg::PBMTE) != 0)
    }

    /// True when VS-stage Sstc is enabled (`hypervisor && menvcfg.STCE == 1 && henvcfg.STCE == 1`).
    #[inline]
    pub(crate) fn vsstc_enabled(&self) -> bool {
        self.hypervisor && self.sstc_enabled() && (self.csrs.henvcfg & envcfg::STCE) != 0
    }

    /// The `hstatus` register value.
    #[inline]
    pub(crate) fn hstatus(&self) -> u64 {
        self.csrs.hstatus
    }

    /// The `hedeleg` register value.
    #[inline]
    pub(crate) fn hedeleg(&self) -> u64 {
        self.csrs.hedeleg
    }

    /// The `hideleg` register value.
    #[inline]
    pub(crate) fn hideleg(&self) -> u64 {
        self.csrs.hideleg
    }

    /// The `htimedelta` register value.
    #[inline]
    pub(crate) fn htimedelta(&self) -> u64 {
        self.csrs.htimedelta
    }

    /// The `vstimecmp` register value.
    #[inline]
    pub(crate) fn vstimecmp(&self) -> u64 {
        self.csrs.vstimecmp
    }

    /// The `vsstatus` register value.
    #[inline]
    pub(crate) fn vsstatus(&self) -> u64 {
        self.csrs.vsstatus
    }

    /// Checks whether `cbo.zero` (`Zicboz`) is permitted in the current `(privilege, virtualized)` mode.
    #[inline]
    pub(crate) fn check_cbo_zero(&self, addr_tval: u16) -> Result<(), CsrError> {
        match (self.privilege, self.virtualized) {
            (PrivilegeMode::Machine, _) => Ok(()),
            (PrivilegeMode::Supervisor, false) => {
                if (self.csrs.menvcfg & envcfg::CBZE) != 0 {
                    Ok(())
                } else {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                }
            }
            (PrivilegeMode::User, false) => {
                if (self.csrs.menvcfg & self.csrs.senvcfg & envcfg::CBZE) != 0 {
                    Ok(())
                } else {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                }
            }
            (PrivilegeMode::Supervisor, true) => {
                if (self.csrs.menvcfg & envcfg::CBZE) == 0 {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                } else if (self.csrs.henvcfg & envcfg::CBZE) == 0 {
                    Err(CsrError::VirtualInstruction(addr_tval))
                } else {
                    Ok(())
                }
            }
            (PrivilegeMode::User, true) => {
                if (self.csrs.menvcfg & envcfg::CBZE) == 0 {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                } else if (self.csrs.henvcfg & self.csrs.senvcfg & envcfg::CBZE) == 0 {
                    Err(CsrError::VirtualInstruction(addr_tval))
                } else {
                    Ok(())
                }
            }
        }
    }

    /// Checks whether `cbo.clean`/`cbo.flush` (`Zicbom`) is permitted in the current `(privilege, virtualized)` mode.
    #[inline]
    pub(crate) fn check_cbo_clean_flush(&self, addr_tval: u16) -> Result<(), CsrError> {
        match (self.privilege, self.virtualized) {
            (PrivilegeMode::Machine, _) => Ok(()),
            (PrivilegeMode::Supervisor, false) => {
                if (self.csrs.menvcfg & envcfg::CBCFE) != 0 {
                    Ok(())
                } else {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                }
            }
            (PrivilegeMode::User, false) => {
                if (self.csrs.menvcfg & self.csrs.senvcfg & envcfg::CBCFE) != 0 {
                    Ok(())
                } else {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                }
            }
            (PrivilegeMode::Supervisor, true) => {
                if (self.csrs.menvcfg & envcfg::CBCFE) == 0 {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                } else if (self.csrs.henvcfg & envcfg::CBCFE) == 0 {
                    Err(CsrError::VirtualInstruction(addr_tval))
                } else {
                    Ok(())
                }
            }
            (PrivilegeMode::User, true) => {
                if (self.csrs.menvcfg & envcfg::CBCFE) == 0 {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                } else if (self.csrs.henvcfg & self.csrs.senvcfg & envcfg::CBCFE) == 0 {
                    Err(CsrError::VirtualInstruction(addr_tval))
                } else {
                    Ok(())
                }
            }
        }
    }

    /// Resolves `cbo.inval` (`Zicbom`) permission and flush-vs-invalidate mode for the
    /// current `(privilege, virtualized)` mode.
    #[inline]
    pub(crate) fn check_cbo_inval(&self, addr_tval: u16) -> Result<CboInvalMode, CsrError> {
        let m_cbie = (self.csrs.menvcfg & envcfg::CBIE) >> envcfg::CBIE_SHIFT;
        let h_cbie = (self.csrs.henvcfg & envcfg::CBIE) >> envcfg::CBIE_SHIFT;
        let s_cbie = (self.csrs.senvcfg & envcfg::CBIE) >> envcfg::CBIE_SHIFT;
        match (self.privilege, self.virtualized) {
            (PrivilegeMode::Machine, _) => Ok(CboInvalMode::Inval),
            (PrivilegeMode::Supervisor, false) => match m_cbie {
                0b01 => Ok(CboInvalMode::Flush),
                0b11 => Ok(CboInvalMode::Inval),
                _ => Err(CsrError::PrivilegeViolation(addr_tval)),
            },
            (PrivilegeMode::User, false) => match (m_cbie, s_cbie) {
                (0b00, _) | (_, 0b00) | (0b10, _) | (_, 0b10) => {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                }
                (0b01, _) | (_, 0b01) => Ok(CboInvalMode::Flush),
                _ => Ok(CboInvalMode::Inval),
            },
            (PrivilegeMode::Supervisor, true) => match (m_cbie, h_cbie) {
                (0b00, _) | (0b10, _) => Err(CsrError::PrivilegeViolation(addr_tval)),
                (_, 0b00) | (_, 0b10) => Err(CsrError::VirtualInstruction(addr_tval)),
                (0b01, _) | (_, 0b01) => Ok(CboInvalMode::Flush),
                _ => Ok(CboInvalMode::Inval),
            },
            (PrivilegeMode::User, true) => match (m_cbie, h_cbie, s_cbie) {
                (0b00, _, _) | (0b10, _, _) => Err(CsrError::PrivilegeViolation(addr_tval)),
                (_, 0b00, _) | (_, 0b10, _) | (_, _, 0b00) | (_, _, 0b10) => {
                    Err(CsrError::VirtualInstruction(addr_tval))
                }
                (0b01, _, _) | (_, 0b01, _) | (_, _, 0b01) => Ok(CboInvalMode::Flush),
                _ => Ok(CboInvalMode::Inval),
            },
        }
    }

    /// The `stimecmp` register value (Sstc).
    #[inline]
    pub(crate) fn stimecmp(&self) -> u64 {
        self.csrs.stimecmp
    }

    /// The `medeleg` register value.
    #[inline]
    pub(crate) fn medeleg(&self) -> u64 {
        self.csrs.medeleg
    }

    /// The `mideleg` register value.
    #[inline]
    pub(crate) fn mideleg(&self) -> u64 {
        self.csrs.mideleg
    }

    /// Value a CSRRS or CSRRC merges. `mip` merges the stored software bit,
    /// not the SEIP value a read returns (privileged §3.1.9).
    pub(super) fn rmw_base(&self, addr: u16, observed: u64) -> u64 {
        if addr == machine::MIP {
            self.mip_software_bits()
        } else {
            observed
        }
    }

    /// The whole `mie` register, independent of the current privilege.
    #[inline]
    pub(crate) fn mie(&self) -> u64 {
        self.csrs.mie
    }

    /// The active `satp` (when `V == false`) or `vsatp` (when `V == true`).
    #[inline]
    pub(crate) fn satp(&self) -> u64 {
        self.satp_for_virtualized(self.virtualized)
    }

    /// Returns `vsatp` when `hypervisor && virtualized`, otherwise `satp`.
    #[inline]
    pub(crate) fn satp_for_virtualized(&self, virtualized: bool) -> u64 {
        if self.hypervisor && virtualized {
            self.csrs.vsatp
        } else {
            self.csrs.satp
        }
    }

    /// The `hgatp` register value.
    #[inline]
    pub(crate) fn hgatp(&self) -> u64 {
        self.csrs.hgatp
    }

    /// The `vsatp` register value.
    #[inline]
    pub(crate) fn vsatp(&self) -> u64 {
        self.csrs.vsatp
    }

    /// Active 14-bit `hgatp.VMID` (`0` when `H` is disabled).
    #[inline]
    pub(crate) fn hgatp_vmid(&self) -> u16 {
        if self.hypervisor {
            ((self.csrs.hgatp & HGATP_VMID_MASK) >> 44) as u16
        } else {
            0
        }
    }

    /// Monotonic translation-control CSR epoch, incremented on `satp` writes
    /// and on `mstatus`/`sstatus` changes to `SUM`, `MXR`, `MPRV`, or `MPP`.
    #[inline]
    pub(crate) fn translation_epoch(&self) -> u64 {
        self.translation_epoch
    }

    /// Per-scope software-TLB epochs `(global, host, vs, vs_vmid, hgatp, hgatp_vmid)`.
    #[inline]
    pub(crate) fn tlb_epochs(&self) -> (u64, u64, u64, u16, u64, u16) {
        (
            self.tlb_global_epoch,
            self.tlb_host_epoch,
            self.tlb_vs_epoch,
            self.tlb_vs_vmid,
            self.tlb_hgatp_epoch,
            self.tlb_hgatp_vmid,
        )
    }

    /// Write `mstatus` as a Hart-owned transition (trap entry or return),
    /// applying the field rules but not the current privilege view.
    pub(crate) fn set_mstatus(&mut self, value: u64) {
        let old_value = self.csrs.mstatus;
        let new_value = self.legal_mstatus(old_value, value);
        if (old_value ^ new_value) & (mstatus::TRANSLATION_CONTROL_MASK | mstatus::MPV) != 0 {
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
        }
        self.csrs.mstatus = new_value;
        if let Some(writes) = &mut self.observed_writes {
            writes.push(CsrAccess {
                addr: machine::MSTATUS,
                old_value: Some(old_value),
                new_value,
                wrote: true,
            });
        }
    }

    /// Write `vsstatus` as a Hart-owned transition (VS trap entry or `V=1` `sret`).
    pub(crate) fn set_vsstatus(&mut self, value: u64) {
        let old_value = self.csrs.vsstatus;
        let new_value = self.legal_vsstatus(old_value, value);
        if (old_value ^ new_value) & (mstatus::SUM | mstatus::MXR) != 0 {
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
        }
        self.csrs.vsstatus = new_value;
        if let Some(writes) = &mut self.observed_writes {
            writes.push(CsrAccess {
                addr: virtualization::VSSTATUS,
                old_value: Some(old_value),
                new_value,
                wrote: true,
            });
        }
    }

    /// Write `hstatus` as a Hart-owned transition (HS trap entry or `sret`).
    pub(crate) fn set_hstatus(&mut self, value: u64) {
        let old_value = self.csrs.hstatus;
        let new_value = self.legal_hstatus(old_value, value);
        self.csrs.hstatus = new_value;
        if let Some(writes) = &mut self.observed_writes {
            writes.push(CsrAccess {
                addr: hypervisor::HSTATUS,
                old_value: Some(old_value),
                new_value,
                wrote: true,
            });
        }
    }

    /// Restores `mstatus` directly during in-place extension rollback without
    /// recording an observed CSR write or altering `translation_epoch`.
    #[inline]
    pub(crate) fn restore_mstatus_raw(&mut self, value: u64) {
        self.csrs.mstatus = value;
    }

    /// Restores `vsstatus` directly during in-place extension rollback without
    /// recording an observed CSR write or altering `translation_epoch`.
    #[inline]
    pub(crate) fn restore_vsstatus_raw(&mut self, value: u64) {
        self.csrs.vsstatus = value;
    }

    /// Read base architectural CSR value (non-mutating inspection for standard CSRs).
    pub fn read(&self, addr: u16) -> Result<u64, CsrError> {
        self.check_privilege(addr)?;
        self.view(addr).ok_or(CsrError::InvalidAddress(addr))
    }

    /// Read a base CSR as an M-mode abstract access.
    ///
    /// Debug Spec 1.0 §3.7.1.1: the transfer has the side effects of an
    /// M-mode CSR read. The halted hart's privilege is not consulted, and
    /// this path does not trap.
    pub fn read_as_machine(&self, addr: u16) -> Result<u64, CsrError> {
        self.view_at_mode(PrivilegeMode::Machine, false, addr)
            .ok_or(CsrError::InvalidAddress(addr))
    }

    /// Read a base CSR at `(privilege, virtualized)` after privilege checking (internal helper).
    pub(crate) fn read_at_unchecked_mode(
        &self,
        privilege: PrivilegeMode,
        virtualized: bool,
        addr: u16,
    ) -> Result<u64, CsrError> {
        self.view_at_mode(privilege, virtualized, addr)
            .ok_or(CsrError::InvalidAddress(addr))
    }

    /// Read a base CSR at `privilege` after privilege checking.
    #[allow(dead_code)]
    pub(crate) fn read_at_unchecked(
        &self,
        privilege: PrivilegeMode,
        addr: u16,
    ) -> Result<u64, CsrError> {
        self.read_at_unchecked_mode(privilege, false, addr)
    }

    /// Architectural CSR read for base CSRs (for Zicsr instructions).
    pub(super) fn read_arch(&mut self, addr: u16) -> Result<u64, CsrError> {
        self.check_privilege_with_write(addr, false)?;
        self.view(addr).ok_or(CsrError::InvalidAddress(addr))
    }

    /// Write CSR value
    pub fn write(&mut self, addr: u16, value: u64) -> Result<(), CsrError> {
        self.check_privilege_with_write(addr, true)?;
        self.write_inner_mode(self.virtualized, addr, value, true)
            .map(|_| ())
    }

    /// Write a CSR as an M-mode abstract access.
    ///
    /// Debug Spec 1.0 §3.7.1.1. Skips the privilege check, keeps the
    /// read-only and unimplemented-address failures, and legalizes a write
    /// that M-mode could retire. Does not trap and does not change privilege.
    pub fn write_as_machine(&mut self, addr: u16, value: u64) -> Result<(), CsrError> {
        self.write_inner_mode(false, addr, value, true).map(|_| ())
    }

    /// Records translation/fast-cache invalidation epochs triggered by a standard CSR write.
    pub(super) fn record_csr_write_side_effects(&mut self, target: u16, legal: u64) {
        let pmp_changed = self.is_pmp_csr(target) && self.csrs.get(target) != Some(legal);
        let pmm_changed = (target == machine::MENVCFG
            && (self.csrs.menvcfg ^ legal) & envcfg::PMM != 0)
            || (target == supervisor::SENVCFG && (self.csrs.senvcfg ^ legal) & envcfg::PMM != 0)
            || (target == hypervisor::HENVCFG && (self.csrs.henvcfg ^ legal) & envcfg::PMM != 0);
        let adue_changed = (target == machine::MENVCFG
            && (self.csrs.menvcfg ^ legal) & envcfg::ADUE != 0)
            || (target == hypervisor::HENVCFG && (self.csrs.henvcfg ^ legal) & envcfg::ADUE != 0);
        if target == supervisor::SATP {
            self.tlb_host_epoch = self.tlb_host_epoch.wrapping_add(1);
        } else if target == virtualization::VSATP {
            self.tlb_vs_epoch = self.tlb_vs_epoch.wrapping_add(1);
            self.tlb_vs_vmid = self.hgatp_vmid();
        } else if target == hypervisor::HGATP {
            let old_vmid = ((self.csrs.hgatp & HGATP_VMID_MASK) >> 44) as u16;
            let new_vmid = ((legal & HGATP_VMID_MASK) >> 44) as u16;
            if old_vmid == new_vmid {
                self.tlb_hgatp_epoch = self.tlb_hgatp_epoch.wrapping_add(1);
                self.tlb_hgatp_vmid = new_vmid;
            }
        }
        let global_changed = pmp_changed
            || pmm_changed
            || adue_changed
            || (target == machine::MENVCFG && (self.csrs.menvcfg ^ legal) & envcfg::PBMTE != 0)
            || (target == hypervisor::HENVCFG && (self.csrs.henvcfg ^ legal) & envcfg::PBMTE != 0);
        if global_changed {
            self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
        }
        if target == supervisor::SATP
            || target == virtualization::VSATP
            || target == hypervisor::HGATP
            || (target == machine::MSTATUS
                && (self.csrs.mstatus ^ legal) & (mstatus::TRANSLATION_CONTROL_MASK | mstatus::MPV)
                    != 0)
            || (target == virtualization::VSSTATUS
                && (self.csrs.vsstatus ^ legal) & (mstatus::SUM | mstatus::MXR) != 0)
            || global_changed
        {
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
        }
        if pmp_changed {
            self.pmp_epoch = self.pmp_epoch.wrapping_add(1);
        }
        if pmp_changed || pmm_changed || adue_changed {
            self.pending_fast_cache_invalidation = true;
        }
    }

    pub(super) fn commit_standard_csr_write(
        &mut self,
        virtualized: bool,
        addr: u16,
        value: u64,
        observed_old: Option<u64>,
    ) -> u64 {
        let resolved = self.resolve_csr_addr(virtualized, addr);
        let mut resync_vsstatus_xs = false;
        let handled_aia = self.aia.is_some() && self.aia_write_special(virtualized, addr, value);
        if !handled_aia && !self.is_read_only_zero(resolved) {
            let (target, legal) = self.legalize_mode(virtualized, addr, value);
            self.record_csr_write_side_effects(target, legal);
            self.csrs.set(target, legal);
            resync_vsstatus_xs =
                self.hypervisor && matches!(target, machine::MSTATEEN0 | hypervisor::HSTATEEN0);
        }
        let new_value = self
            .view_at_mode(self.privilege, virtualized, addr)
            .unwrap_or(0);
        if let Some(writes) = &mut self.observed_writes {
            writes.push(CsrAccess {
                addr,
                old_value: observed_old,
                new_value,
                wrote: true,
            });
        }
        if resync_vsstatus_xs {
            self.sync_xs_sd();
        }
        new_value
    }

    /// Internal write path returning the WARL-legalized `new_value` directly without a post-write
    /// re-read (ADR-0005 §2.3.3).
    pub(super) fn write_inner_mode(
        &mut self,
        virtualized: bool,
        addr: u16,
        value: u64,
        record_old: bool,
    ) -> Result<u64, CsrError> {
        // Check if CSR is read-only before looking up its storage.
        if CsrPermission::from_address(addr) == CsrPermission::ReadOnly {
            return Err(CsrError::ReadOnly(addr));
        }

        let v = self.hypervisor && self.privilege != PrivilegeMode::Machine && virtualized;
        let old_val = self
            .view_at_mode(self.privilege, v, addr)
            .ok_or(CsrError::InvalidAddress(addr))?;
        Ok(self.commit_standard_csr_write(v, addr, value, record_old.then_some(old_val)))
    }

    pub(crate) fn begin_observation(&mut self, enabled: bool) {
        self.observed_writes = enabled.then(Vec::new);
    }

    pub(crate) fn ensure_observation(&mut self, enabled: bool) {
        if enabled {
            if self.observed_writes.is_none() {
                self.observed_writes = Some(Vec::new());
            }
        } else {
            self.observed_writes = None;
        }
    }

    pub(crate) fn record_observed_write(&mut self, access: CsrAccess) {
        if let Some(writes) = &mut self.observed_writes {
            writes.push(access);
        }
    }

    pub(crate) fn take_observed_writes(&mut self) -> Vec<CsrAccess> {
        self.observed_writes.take().unwrap_or_default()
    }

    /// Start or stop collecting the aliased FP-CSR writes of the current
    /// instruction (contract D9).
    pub(crate) fn begin_fp_csr_observation(&mut self, enabled: bool) {
        self.observed_fp_csr_writes = enabled.then(Vec::new);
    }

    /// Take this instruction's aliased FP-CSR writes.
    pub(crate) fn take_observed_fp_csr_writes(&mut self) -> Vec<FpCsrWrite> {
        self.observed_fp_csr_writes.take().unwrap_or_default()
    }

    /// Record one alias write with its resulting CSR value.
    pub(crate) fn observe_fp_csr_write(&mut self, alias: FpCsrAlias, value: u64) {
        if let Some(writes) = &mut self.observed_fp_csr_writes {
            writes.push(FpCsrWrite { alias, value });
        }
    }

    pub(crate) fn hart_id(&self) -> u64 {
        self.hart_id
    }

    /// Re-applies the owning Hart's immutable `mhartid` outside `CoreState`
    /// (used when replacing `CoreState` via host APIs).
    pub(crate) fn enforce_hart_id(&mut self, hart_id: u64) {
        self.hart_id = hart_id;
        self.csrs.mhartid = hart_id;
    }

    pub(crate) fn architectural_value(&self, addr: u16) -> u64 {
        self.view(addr).unwrap_or(0)
    }

    /// Return the authoritative Machine-mode retirement counter without
    /// applying the current privilege view.
    ///
    /// Retirement is a Hart-owned architectural transition.  A User or
    /// Supervisor instruction may retire and increment `minstret` even though
    /// it cannot read or write the Machine CSR through a CSR instruction, so
    /// the core uses this narrow internal inspection path rather than changing
    /// the CSR privilege view around a retirement update.
    #[inline]
    pub(crate) fn minstret_value(&self) -> u64 {
        self.csrs.minstret
    }

    /// Increment `mcycle` for one completed Hart turn using the supplied
    /// pre-instruction `mcountinhibit` mask (writes to `mcountinhibit` take
    /// effect starting with the following instruction).
    #[inline]
    pub(crate) fn increment_mcycle_with_inhibit(&mut self, inhibit_mask: u64) -> u64 {
        if self.sscofpmf && (inhibit_mask & 1) != 0 {
            return self.csrs.mcycle;
        }
        let old_value = self.csrs.mcycle;
        let new_value = old_value.wrapping_add(1);
        self.csrs.mcycle = new_value;
        if let Some(writes) = &mut self.observed_writes {
            writes.push(CsrAccess {
                addr: machine::MCYCLE,
                old_value: Some(old_value),
                new_value,
                wrote: true,
            });
        }
        new_value
    }

    /// Increment `mcycle` for one completed Hart turn (trap entry or non-terminal slice).
    #[inline]
    pub(crate) fn increment_mcycle(&mut self) -> u64 {
        let inhibit = self.csrs.mcountinhibit;
        self.increment_mcycle_with_inhibit(inhibit)
    }

    /// Increment the single authoritative `minstret` storage for one retired
    /// instruction using the supplied pre-instruction `mcountinhibit` mask.
    #[inline]
    pub(crate) fn increment_minstret_with_inhibit(&mut self, inhibit_mask: u64) -> u64 {
        if self.sscofpmf && (inhibit_mask & (1 << 2)) != 0 {
            return self.csrs.minstret;
        }
        let old_value = self.csrs.minstret;
        let new_value = old_value.wrapping_add(1);
        self.csrs.minstret = new_value;
        if let Some(writes) = &mut self.observed_writes {
            writes.push(CsrAccess {
                addr: machine::MINSTRET,
                old_value: Some(old_value),
                new_value,
                wrote: true,
            });
        }
        new_value
    }

    /// Increment the single authoritative `minstret` storage for one retired
    /// instruction using the current `mcountinhibit` mask (retained for Stage 6
    /// mutation patch compatibility).
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn increment_minstret(&mut self) -> u64 {
        let inhibit = self.csrs.mcountinhibit;
        self.increment_minstret_with_inhibit(inhibit)
    }

    /// Advance `mcycle` and `minstret` by `delta` retired instructions in a
    /// fast-path batch (no observation subscriber active).
    #[inline]
    pub(crate) fn add_retired_counters(&mut self, delta: u64) {
        if !self.sscofpmf || (self.csrs.mcountinhibit & 1) == 0 {
            self.csrs.mcycle = self.csrs.mcycle.wrapping_add(delta);
        }
        if !self.sscofpmf || (self.csrs.mcountinhibit & (1 << 2)) == 0 {
            self.csrs.minstret = self.csrs.minstret.wrapping_add(delta);
        }
    }

    /// Write a CSR without performing an architectural read (`CSRRW[I] rd == x0`,
    /// ADR-0005 §2.3.3). Performs zero bank reads and one bank write, returning
    /// `CsrAccess { addr, old_value: None, new_value, wrote: true }`.
    pub fn write_without_read(&mut self, addr: u16, value: u64) -> Result<CsrAccess, CsrError> {
        self.check_privilege_with_write(addr, true)?;
        let new_value = self.write_inner_mode(self.virtualized, addr, value, false)?;
        Ok(CsrAccess {
            addr,
            old_value: None,
            new_value,
            wrote: true,
        })
    }

    /// Write a CSR after reading its old value (`CSRRW[I] rd != x0`, ADR-0005 §2.3.3).
    /// Checks privilege and read-only permission BEFORE invoking any bank read or write,
    /// performs exactly one read followed by one write, and returns the WARL-legalized
    /// `new_value` directly without a post-write re-read.
    pub fn write_with_access(&mut self, addr: u16, value: u64) -> Result<CsrAccess, CsrError> {
        self.check_privilege_with_write(addr, true)?;
        if CsrPermission::from_address(addr) == CsrPermission::ReadOnly {
            return Err(CsrError::ReadOnly(addr));
        }
        let old_value = self.read_arch(addr)?;
        let new_value = self.write_after_read(addr, value, old_value)?;
        Ok(CsrAccess {
            addr,
            old_value: Some(old_value),
            new_value,
            wrote: true,
        })
    }

    /// Performs the write half of a read-modify-write CSR operation after `old_value` was
    /// already read, recording `old_value: Some(old_value)` in `observed_writes` without
    /// issuing any extra read.
    pub(super) fn write_after_read(
        &mut self,
        addr: u16,
        value: u64,
        old_value: u64,
    ) -> Result<u64, CsrError> {
        let _standard = self.view(addr).ok_or(CsrError::InvalidAddress(addr))?;
        let v = self.hypervisor && self.privilege != PrivilegeMode::Machine && self.virtualized;
        Ok(self.commit_standard_csr_write(v, addr, value, Some(old_value)))
    }

    /// CSR read and set bits with an explicit write classification.
    ///
    /// `perform_write` is intentionally separate from `mask != 0`: CSRRS
    /// determines write intent from the source-register identity, so a
    /// non-zero `rs1` whose value is zero still performs an explicit write.
    pub fn read_set_classified(
        &mut self,
        addr: u16,
        mask: u64,
        perform_write: bool,
    ) -> Result<CsrAccess, CsrError> {
        self.check_privilege_with_write(addr, perform_write)?;
        if perform_write && CsrPermission::from_address(addr) == CsrPermission::ReadOnly {
            return Err(CsrError::ReadOnly(addr));
        }
        let old_value = self.read_arch(addr)?;
        let new_value = if perform_write {
            let next = self.rmw_base(addr, old_value) | mask;
            self.write_after_read(addr, next, old_value)?
        } else {
            old_value
        };
        Ok(CsrAccess {
            addr,
            old_value: Some(old_value),
            new_value,
            wrote: perform_write,
        })
    }

    /// CSR read and clear bits with an explicit write classification.
    pub fn read_clear_classified(
        &mut self,
        addr: u16,
        mask: u64,
        perform_write: bool,
    ) -> Result<CsrAccess, CsrError> {
        self.check_privilege_with_write(addr, perform_write)?;
        if perform_write && CsrPermission::from_address(addr) == CsrPermission::ReadOnly {
            return Err(CsrError::ReadOnly(addr));
        }
        let old_value = self.read_arch(addr)?;
        let new_value = if perform_write {
            let next = self.rmw_base(addr, old_value) & !mask;
            self.write_after_read(addr, next, old_value)?
        } else {
            old_value
        };
        Ok(CsrAccess {
            addr,
            old_value: Some(old_value),
            new_value,
            wrote: perform_write,
        })
    }

    /// CSR read and set bits (atomic).
    pub fn read_set(&mut self, addr: u16, mask: u64) -> Result<u64, CsrError> {
        Ok(self
            .read_set_classified(addr, mask, mask != 0)?
            .old_value
            .unwrap_or(0))
    }

    /// CSR read and clear bits (atomic).
    pub fn read_clear(&mut self, addr: u16, mask: u64) -> Result<u64, CsrError> {
        Ok(self
            .read_clear_classified(addr, mask, mask != 0)?
            .old_value
            .unwrap_or(0))
    }

    /// CSR read and write (atomic swap).
    pub fn read_write(&mut self, addr: u16, value: u64) -> Result<u64, CsrError> {
        Ok(self.write_with_access(addr, value)?.old_value.unwrap_or(0))
    }

    /// CSR read and set bits, returning the write classification.
    pub fn read_set_with_access(&mut self, addr: u16, mask: u64) -> Result<CsrAccess, CsrError> {
        self.read_set_classified(addr, mask, mask != 0)
    }

    /// CSR read and clear bits, returning the write classification.
    pub fn read_clear_with_access(&mut self, addr: u16, mask: u64) -> Result<CsrAccess, CsrError> {
        self.read_clear_classified(addr, mask, mask != 0)
    }

    /// CSR read and write, returning the write classification.
    pub fn read_write_with_access(&mut self, addr: u16, value: u64) -> Result<CsrAccess, CsrError> {
        self.write_with_access(addr, value)
    }
}
