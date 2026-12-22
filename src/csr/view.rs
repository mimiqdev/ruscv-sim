//! `CsrFile` address resolution, implemented-register checks, read views, and WARL legalization.

use super::*;

impl CsrFile {
    /// Return whether `addr` is a register that always reads zero and
    /// ignores writes in this configuration.
    pub(super) fn is_read_only_zero(&self, addr: u16) -> bool {
        match addr {
            // Even pmpcfg0..pmpcfg14; odd numbers do not exist on RV64.
            0x3A0..=0x3AE if addr.is_multiple_of(2) => {
                !self.pmp_entries.is_enabled()
                    || (addr != machine::PMPCFG0 && addr != machine::PMPCFG2)
            }
            // pmpaddr0..pmpaddr63
            0x3B0..=0x3EF => !self.pmp_entries.is_enabled() || addr > machine::PMPADDR15,
            // mhpmcounter3..mhpmcounter31, mhpmevent3..mhpmevent31, mcountinhibit are
            // read-only zero unless `Sscofpmf` is enabled; machine IDs are always RO0.
            0xB03..=0xB1F | 0x323..=0x33F | machine::MCOUNTINHIBIT => !self.sscofpmf,
            hypervisor::HGEIE | hypervisor::HGEIP => self.hypervisor && self.aia_geilen() == 0,
            machine::MVENDORID | machine::MARCHID | machine::MIMPID | machine::MCONFIGPTR => true,
            _ => false,
        }
    }

    #[inline]
    pub(super) fn hs_supervisor_interrupt_mask(&self) -> u64 {
        // `sip`/`sie` expose supervisor interrupts but never SGEI (bit 12);
        // SGEI lives only in `mip`/`mie` and `hip`/`hie` (Privileged H chapter).
        let mut mask = SUPERVISOR_INTERRUPTS;
        if self.sscofpmf {
            mask |= LCOFI_BIT;
        }
        mask
    }

    #[inline]
    pub(super) fn writable_supervisor_interrupts(&self) -> u64 {
        let mut mask = self.hs_supervisor_interrupt_mask();
        if self.hypervisor {
            mask |= VIRTUAL_SUPERVISOR_INTERRUPTS;
        }
        if self.sgei_enabled() {
            mask |= SGEI_BIT;
        }
        mask
    }

    #[inline]
    pub(super) fn hypervisor_interrupt_mask(&self) -> u64 {
        let mut mask = VIRTUAL_SUPERVISOR_INTERRUPTS;
        if self.sgei_enabled() {
            mask |= SGEI_BIT;
        }
        mask
    }

    #[inline]
    pub(super) fn writable_medeleg_mask(&self) -> u64 {
        if self.hypervisor {
            MEDELEG_MASK_HYPERVISOR
        } else {
            MEDELEG_MASK
        }
    }

    #[inline]
    pub(super) fn writable_mhpmevent_mask(&self) -> u64 {
        if self.hypervisor {
            mhpmevent::WRITABLE_H
        } else {
            mhpmevent::WRITABLE
        }
    }

    #[inline]
    pub(super) fn legal_mideleg(&self, value: u64) -> u64 {
        let mask = self.writable_supervisor_interrupts();
        if self.hypervisor {
            let mut legal = (value & mask) | VIRTUAL_SUPERVISOR_INTERRUPTS;
            if self.sgei_enabled() {
                legal |= SGEI_BIT;
            }
            legal
        } else {
            value & mask
        }
    }

    #[inline]
    pub(super) fn resolve_csr_addr(&self, virtualized: bool, addr: u16) -> u16 {
        if !virtualized {
            return addr;
        }
        match addr {
            supervisor::SSTATUS => virtualization::VSSTATUS,
            supervisor::SIE => virtualization::VSIE,
            supervisor::STVEC => virtualization::VSTVEC,
            supervisor::SSCRATCH => virtualization::VSSCRATCH,
            supervisor::SEPC => virtualization::VSEPC,
            supervisor::SCAUSE => virtualization::VSCAUSE,
            supervisor::STVAL => virtualization::VSTVAL,
            supervisor::SIP => virtualization::VSIP,
            supervisor::STIMECMP => virtualization::VSTIMECMP,
            supervisor::SATP => virtualization::VSATP,
            supervisor::SISELECT => virtualization::VSISELECT,
            supervisor::SIREG => virtualization::VSIREG,
            supervisor::STOPEI => virtualization::VSTOPEI,
            supervisor::STOPI => virtualization::VSTOPI,
            _ => addr,
        }
    }

    #[inline]
    pub(super) fn is_implemented_hypervisor_or_vs_csr(&self, addr: u16) -> bool {
        if !self.hypervisor {
            return false;
        }
        matches!(
            addr,
            hypervisor::HSTATUS
                | hypervisor::HEDELEG
                | hypervisor::HIDELEG
                | hypervisor::HIE
                | hypervisor::HTIMEDELTA
                | hypervisor::HCOUNTEREN
                | hypervisor::HGEIE
                | hypervisor::HENVCFG
                | hypervisor::HTVAL
                | hypervisor::HIP
                | hypervisor::HVIP
                | hypervisor::HTINST
                | hypervisor::HGATP
                | hypervisor::HGEIP
                | virtualization::VSSTATUS
                | virtualization::VSIE
                | virtualization::VSTVEC
                | virtualization::VSSCRATCH
                | virtualization::VSEPC
                | virtualization::VSCAUSE
                | virtualization::VSTVAL
                | virtualization::VSIP
                | virtualization::VSTIMECMP
                | virtualization::VSATP
        ) || (self.ssstateen && (hypervisor::HSTATEEN0..=hypervisor::HSTATEEN3).contains(&addr))
            || (self.aia.is_some()
                && self.hypervisor
                && matches!(
                    addr,
                    hypervisor::HVIEN
                        | hypervisor::HVICTL
                        | hypervisor::HVIPRIO1
                        | hypervisor::HVIPRIO2
                        | virtualization::VSISELECT
                        | virtualization::VSIREG
                        | virtualization::VSTOPI
                ))
            || (self.aia_has_imsic() && self.hypervisor && addr == virtualization::VSTOPEI)
    }

    #[inline]
    pub(super) fn is_implemented_s_csr(&self, addr: u16) -> bool {
        matches!(
            addr,
            supervisor::SSTATUS
                | supervisor::SIE
                | supervisor::STVEC
                | supervisor::SCOUNTEREN
                | supervisor::SENVCFG
                | supervisor::SSCRATCH
                | supervisor::SEPC
                | supervisor::SCAUSE
                | supervisor::STVAL
                | supervisor::SIP
                | supervisor::STIMECMP
                | supervisor::SATP
        ) || (self.ssstateen && (supervisor::SSTATEEN0..=supervisor::SSTATEEN3).contains(&addr))
            || (self.sscofpmf && addr == supervisor::SCOUNTOVF)
            || (self.aia.is_some()
                && matches!(
                    addr,
                    supervisor::SISELECT
                        | supervisor::SIREG
                        | supervisor::STOPEI
                        | supervisor::STOPI
                ))
    }

    #[inline]
    pub(super) fn mip_software_bits(&self) -> u64 {
        if let Some(aia) = self.aia.as_deref() {
            let mut value = self.csrs.mip & !(SEIP_BIT | SGEI_BIT);
            if (aia.mvien & SEIP_BIT) == 0 && aia.mvip_seip {
                value |= SEIP_BIT;
            }
            if self.hypervisor {
                value |= self.csrs.hvip & VSSI_BIT;
            }
            return value;
        }
        if self.hypervisor {
            self.csrs.mip | (self.csrs.hvip & VSSI_BIT)
        } else {
            self.csrs.mip
        }
    }

    #[inline]
    pub(super) fn writable_counteren_mask(&self) -> u64 {
        if self.sscofpmf {
            COUNTEREN_MASK_SSCOFPMF
        } else {
            COUNTEREN_MASK
        }
    }

    pub(super) fn scountovf_of_mask(&self) -> u64 {
        let mut mask = 0u64;
        for (i, &ev) in self.csrs.mhpmevent.iter().enumerate() {
            if (ev & mhpmevent::OF) != 0 {
                mask |= 1u64 << (i + 3);
            }
        }
        mask
    }

    #[inline]
    pub(super) fn is_pmp_csr(&self, addr: u16) -> bool {
        self.pmp_entries.is_enabled()
            && matches!(
                addr,
                machine::PMPCFG0 | machine::PMPCFG2 | machine::PMPADDR0..=machine::PMPADDR15
            )
    }

    #[inline]
    pub(super) fn stored(&self, addr: u16) -> u64 {
        self.csrs.get(addr).unwrap_or(0)
    }

    /// Architectural value at `addr` observed from `(privilege, virtualized)`, or
    /// `None` when the address does not exist. Applies no privilege-trap check.
    pub(super) fn view_at_mode(
        &self,
        privilege: PrivilegeMode,
        virtualized: bool,
        addr: u16,
    ) -> Option<u64> {
        let v = self.hypervisor && privilege != PrivilegeMode::Machine && virtualized;
        let resolved = self.resolve_csr_addr(v, addr);
        if ((resolved >> 8) & 0b11) == 0b10 && !self.is_implemented_hypervisor_or_vs_csr(resolved) {
            return None;
        }
        if !self.hypervisor && matches!(resolved, machine::MTINST | machine::MTVAL2) {
            return None;
        }
        if self.aia.is_some() {
            if let Some(value) = self.aia_view_at_mode(privilege, v, resolved) {
                return value;
            }
        }
        match resolved {
            supervisor::SSTATUS => Some(self.csrs.mstatus & mstatus::SSTATUS_VIEW),
            virtualization::VSSTATUS => Some(self.csrs.vsstatus & mstatus::SSTATUS_VIEW),
            supervisor::SIE => {
                Some(self.csrs.mie & self.csrs.mideleg & self.hs_supervisor_interrupt_mask())
            }
            // The external SEIP line is part of `mip`.
            supervisor::SIP => {
                Some(self.mip() & self.csrs.mideleg & self.hs_supervisor_interrupt_mask())
            }
            hypervisor::HIE => Some(self.csrs.mie & VIRTUAL_SUPERVISOR_INTERRUPTS),
            hypervisor::HIP => Some(self.mip() & VIRTUAL_SUPERVISOR_INTERRUPTS),
            hypervisor::HVIP => Some(self.csrs.hvip & VIRTUAL_SUPERVISOR_INTERRUPTS),
            hypervisor::HENVCFG => {
                let mask = !envcfg::HENVCFG_GATED | self.csrs.menvcfg;
                Some(self.csrs.henvcfg & mask)
            }
            hypervisor::HSTATEEN0 => self.ssstateen.then(|| {
                self.csrs.hstateen[0] & self.csrs.mstateen[0] & self.mstateen0_writable_mask()
            }),
            hypervisor::HSTATEEN1..=hypervisor::HSTATEEN3 => self.ssstateen.then(|| {
                let idx = (resolved - hypervisor::HSTATEEN0) as usize;
                self.csrs.hstateen[idx] & self.csrs.mstateen[idx] & stateen::SE_HIGH
            }),
            virtualization::VSIE => {
                Some((self.csrs.mie & self.csrs.hideleg & VIRTUAL_SUPERVISOR_INTERRUPTS) >> 1)
            }
            virtualization::VSIP => {
                Some((self.mip() & self.csrs.hideleg & VIRTUAL_SUPERVISOR_INTERRUPTS) >> 1)
            }
            machine::MIP => Some(self.mip()),
            unprivileged::CYCLE => Some(self.csrs.mcycle),
            unprivileged::TIME => Some(if v {
                self.time.wrapping_add(self.csrs.htimedelta)
            } else {
                self.time
            }),
            unprivileged::INSTRET => Some(self.csrs.minstret),
            unprivileged::HPMCOUNTER3..=unprivileged::HPMCOUNTER31 => self
                .sscofpmf
                .then(|| self.csrs.mhpmcounter[(resolved - unprivileged::HPMCOUNTER3) as usize]),
            supervisor::SCOUNTOVF => self.sscofpmf.then(|| {
                let of = self.scountovf_of_mask();
                match (privilege, v) {
                    (PrivilegeMode::Machine, _) => of,
                    (PrivilegeMode::Supervisor, false) => of & self.csrs.mcounteren,
                    (PrivilegeMode::Supervisor, true) => {
                        of & self.csrs.mcounteren & self.csrs.hcounteren
                    }
                    (PrivilegeMode::User, _) => 0,
                }
            }),
            machine::MSTATEEN0 => self.ssstateen.then_some(self.csrs.mstateen[0]),
            machine::MSTATEEN1..=machine::MSTATEEN3 => self.ssstateen.then(|| {
                if self.hypervisor {
                    self.csrs.mstateen[(resolved - machine::MSTATEEN0) as usize]
                } else {
                    0
                }
            }),
            supervisor::SSTATEEN0 => self.ssstateen.then(|| {
                let mut val =
                    self.csrs.sstateen[0] & self.csrs.mstateen[0] & self.sstateen0_writable_mask();
                if v {
                    val &= self.csrs.hstateen[0];
                }
                val
            }),
            supervisor::SSTATEEN1..=supervisor::SSTATEEN3 => self.ssstateen.then_some(0),
            _ if self.is_read_only_zero(resolved) => Some(0),
            _ => self.csrs.get(resolved),
        }
    }

    /// Architectural value at `addr` observed from `privilege`, or `None` when
    /// the address does not exist. Applies no privilege-trap check.
    #[allow(dead_code)]
    pub(super) fn view_at(&self, privilege: PrivilegeMode, addr: u16) -> Option<u64> {
        self.view_at_mode(privilege, false, addr)
    }

    /// Architectural value at `addr`, or `None` when the address does not
    /// exist.  This applies no privilege check.
    pub(super) fn view(&self, addr: u16) -> Option<u64> {
        self.view_at_mode(self.privilege, self.virtualized, addr)
    }

    pub(super) fn legal_tvec(&self, old: u64, value: u64) -> u64 {
        let mode = if value & 0b11 <= 1 {
            value & 0b11
        } else {
            old & 0b11
        };
        (value & !0b11) | mode
    }

    pub(super) fn legal_satp(&self, old: u64, value: u64) -> u64 {
        use crate::isa::MaxPagingMode;
        let supported = match value >> 60 {
            SATP_MODE_BARE | SATP_MODE_SV39 => true,
            SATP_MODE_SV48 => self.max_paging_mode >= MaxPagingMode::Sv48,
            SATP_MODE_SV57 => self.max_paging_mode >= MaxPagingMode::Sv57,
            _ => false,
        };
        if supported {
            value & !SATP_ASID_MASK
        } else {
            old
        }
    }

    pub(super) fn legal_hgatp(&self, old: u64, value: u64) -> u64 {
        use crate::isa::MaxPagingMode;
        let supported = match value >> 60 {
            HGATP_MODE_BARE | HGATP_MODE_SV39X4 => true,
            HGATP_MODE_SV48X4 => self.max_paging_mode >= MaxPagingMode::Sv48,
            HGATP_MODE_SV57X4 => self.max_paging_mode >= MaxPagingMode::Sv57,
            _ => false,
        };
        let mode = if supported {
            value & (0xFu64 << 60)
        } else {
            old & (0xFu64 << 60)
        };
        let vmid = value & HGATP_VMID_MASK;
        let ppn = value & HGATP_PPN_ALIGN_MASK;
        mode | vmid | ppn
    }

    pub(super) fn legal_hstatus(&self, old: u64, value: u64) -> u64 {
        let mut writable = if self.pointer_masking {
            hstatus::WRITABLE | hstatus::HUPMM
        } else {
            hstatus::WRITABLE
        };
        if self.hypervisor && self.aia.is_some() && self.aia_geilen() > 0 {
            writable |= hstatus::VGEIN_MASK;
        }
        let mut next = (value & writable) | hstatus::RESET;
        if self.pointer_masking && ((value & hstatus::HUPMM) >> hstatus::HUPMM_SHIFT) == 0b01 {
            let retained = if ((old & hstatus::HUPMM) >> hstatus::HUPMM_SHIFT) == 0b01 {
                0
            } else {
                old & hstatus::HUPMM
            };
            next = (next & !hstatus::HUPMM) | retained;
        }
        if self.hypervisor && self.aia.is_some() && self.aia_geilen() > 0 {
            let field = (value & hstatus::VGEIN_MASK) >> hstatus::VGEIN_SHIFT;
            if field == 0 || field > u64::from(self.aia_geilen()) {
                next &= !hstatus::VGEIN_MASK;
            }
        } else {
            next &= !hstatus::VGEIN_MASK;
        }
        next
    }

    pub(super) fn menvcfg_capability_mask(&self) -> u64 {
        let mut mask = if self.rva23_scalar {
            envcfg::MENVCFG_WRITABLE | envcfg::CBO_MASK | envcfg::PBMTE
        } else {
            envcfg::MENVCFG_WRITABLE
        };
        if self.pointer_masking {
            mask |= envcfg::PMM;
        }
        if self.svadu {
            mask |= envcfg::ADUE;
        }
        mask
    }

    pub(super) fn sanitize_henvcfg(&self, value: u64) -> u64 {
        let mut next = value & self.menvcfg_capability_mask();
        if ((next & envcfg::CBIE) >> envcfg::CBIE_SHIFT) == 0b10 {
            next &= !envcfg::CBIE;
        }
        if self.pointer_masking && ((next & envcfg::PMM) >> envcfg::PMM_SHIFT) == 0b01 {
            next &= !envcfg::PMM;
        }
        next
    }

    pub(super) fn legal_henvcfg(&self, old: u64, value: u64) -> u64 {
        // These fields are read-only zero while their corresponding menvcfg bits are zero.
        let mask = self.menvcfg_capability_mask() & (!envcfg::HENVCFG_GATED | self.csrs.menvcfg);
        let mut next = value & mask;
        if ((next & envcfg::CBIE) >> envcfg::CBIE_SHIFT) == 0b10 {
            next &= !envcfg::CBIE;
        }
        if self.pointer_masking && ((value & envcfg::PMM) >> envcfg::PMM_SHIFT) == 0b01 {
            next = (next & !envcfg::PMM) | (old & envcfg::PMM);
        }
        next
    }

    pub(super) fn legal_vsstatus(&self, _old: u64, value: u64) -> u64 {
        let next = value & self.writable_sstatus();
        let guest_xs = self.guest_xs_bits();
        let xs_bits = u64::from(guest_xs & 0b11) << mstatus::XS_SHIFT;
        next | mstatus::UXL_2
            | xs_bits
            | Self::sd_field(self.fp_enabled, self.has_vector_vs(), next, guest_xs)
    }

    /// Legalize a write of `value` through `addr` in `virtualized` context.
    /// Returns the backing register and the value it holds after the write.
    pub(super) fn legalize_mode(&self, virtualized: bool, addr: u16, value: u64) -> (u16, u64) {
        let resolved = self.resolve_csr_addr(virtualized, addr);
        let old = self.stored(resolved);
        let sup_int_mask = self.writable_supervisor_interrupts();
        match resolved {
            machine::MSTATUS => (machine::MSTATUS, self.legal_mstatus(old, value)),
            supervisor::SSTATUS => {
                let current = self.stored(machine::MSTATUS);
                let writable = self.writable_sstatus();
                let merged = (current & !writable) | (value & writable);
                (machine::MSTATUS, self.legal_mstatus(current, merged))
            }
            virtualization::VSSTATUS => {
                let current = self.stored(virtualization::VSSTATUS);
                let writable = self.writable_sstatus();
                let merged = (current & !writable) | (value & writable);
                (
                    virtualization::VSSTATUS,
                    self.legal_vsstatus(current, merged),
                )
            }
            // No extension can be disabled, and none can be enabled.
            machine::MISA => (resolved, old),
            // Writable trap delegation (ADR-0004 2026-12-08 OS Boot amendment).
            machine::MEDELEG => (resolved, value & self.writable_medeleg_mask()),
            machine::MIDELEG => (resolved, self.legal_mideleg(value)),
            hypervisor::HSTATUS => (hypervisor::HSTATUS, self.legal_hstatus(old, value)),
            hypervisor::HEDELEG => (hypervisor::HEDELEG, value & HEDELEG_MASK),
            hypervisor::HIDELEG => (hypervisor::HIDELEG, value & VIRTUAL_SUPERVISOR_INTERRUPTS),
            hypervisor::HIE => {
                let current = self.stored(machine::MIE);
                let mask = self.hypervisor_interrupt_mask();
                (machine::MIE, (current & !mask) | (value & mask))
            }
            hypervisor::HGEIE => (hypervisor::HGEIE, 0),
            hypervisor::HIP => {
                let current = self.stored(hypervisor::HVIP);
                (hypervisor::HVIP, (current & !VSSI_BIT) | (value & VSSI_BIT))
            }
            hypervisor::HVIP => (hypervisor::HVIP, value & VIRTUAL_SUPERVISOR_INTERRUPTS),
            hypervisor::HENVCFG => (hypervisor::HENVCFG, self.legal_henvcfg(old, value)),
            hypervisor::HGATP => (hypervisor::HGATP, self.legal_hgatp(old, value)),
            hypervisor::HSTATEEN0 => (
                hypervisor::HSTATEEN0,
                value & self.mstateen0_writable_mask() & self.csrs.mstateen[0],
            ),
            hypervisor::HSTATEEN1..=hypervisor::HSTATEEN3 => {
                let idx = (resolved - hypervisor::HSTATEEN0) as usize;
                (resolved, value & stateen::SE_HIGH & self.csrs.mstateen[idx])
            }
            virtualization::VSIE => {
                let deleg = self.csrs.hideleg & VIRTUAL_SUPERVISOR_INTERRUPTS;
                let current = self.stored(machine::MIE);
                (machine::MIE, (current & !deleg) | ((value << 1) & deleg))
            }
            virtualization::VSIP => {
                let deleg = self.csrs.hideleg & VSSI_BIT;
                let current = self.stored(hypervisor::HVIP);
                (
                    hypervisor::HVIP,
                    (current & !deleg) | ((value << 1) & deleg),
                )
            }
            // Writable counter-enable bits (`CY`, `TM`, `IR`, plus `HPM3..31` with `Sscofpmf`).
            machine::MCOUNTEREN | supervisor::SCOUNTEREN | hypervisor::HCOUNTEREN => {
                (resolved, value & self.writable_counteren_mask())
            }
            machine::MCOUNTINHIBIT => (resolved, value & MCOUNTINHIBIT_MASK),
            machine::MHPMEVENT3..=machine::MHPMEVENT31 => {
                (resolved, value & self.writable_mhpmevent_mask())
            }
            machine::MSTATEEN0 => (resolved, value & self.mstateen0_writable_mask()),
            machine::MSTATEEN1..=machine::MSTATEEN3 => (
                resolved,
                value
                    & if self.hypervisor {
                        stateen::SE_HIGH
                    } else {
                        stateen::MSTATEEN_HIGH_WRITABLE
                    },
            ),
            supervisor::SSTATEEN0 => {
                let mut mask = self.sstateen0_writable_mask() & self.csrs.mstateen[0];
                if virtualized {
                    mask &= self.csrs.hstateen[0];
                }
                (resolved, value & mask)
            }
            supervisor::SSTATEEN1..=supervisor::SSTATEEN3 => (resolved, 0),
            machine::MIE => (resolved, value & (sup_int_mask | MACHINE_LINE_BITS)),
            machine::MIP => {
                // While Sstc is active (`menvcfg.STCE == 1`), `mip.STIP` is
                // read-only and driven solely by `time >= stimecmp` (Sstc §2.1).
                // `mip.VSTIP` and `mip.VSEIP` are also read-only in `mip`.
                let mut writable = if self.sstc_enabled() {
                    sup_int_mask & !STIP_BIT
                } else {
                    sup_int_mask
                };
                if self.hypervisor {
                    writable &= !(VSTI_BIT | VSEI_BIT);
                }
                let prev = self.mip_software_bits();
                (resolved, (value & writable) | (prev & !writable))
            }
            supervisor::SIE => {
                let delegated = self.stored(machine::MIDELEG) & self.hs_supervisor_interrupt_mask();
                let current = self.stored(machine::MIE);
                (machine::MIE, (current & !delegated) | (value & delegated))
            }
            supervisor::SIP => {
                // Privileged Spec §4.1.3 & Sscofpmf: `SSIP` (bit 1) and (when Sscofpmf is
                // enabled) `LCOFIP` (bit 13) are writable via `sip` when delegated in `mideleg`.
                let sip_writable = if self.sscofpmf {
                    SSIP_BIT | LCOFI_BIT
                } else {
                    SSIP_BIT
                };
                let writable = self.stored(machine::MIDELEG) & sip_writable;
                let current = self.mip_software_bits();
                (machine::MIP, (current & !writable) | (value & writable))
            }
            // xepc clears bit 0 always, and bit 1 only under IALIGN=32
            // (contract D5).
            machine::MEPC | supervisor::SEPC | virtualization::VSEPC => {
                (resolved, value & self.epc_mask())
            }
            machine::MTVEC | supervisor::STVEC | virtualization::VSTVEC => {
                (resolved, self.legal_tvec(old, value))
            }
            supervisor::SATP | virtualization::VSATP => (resolved, self.legal_satp(old, value)),
            machine::MENVCFG => {
                let mut next = value & self.menvcfg_capability_mask();
                // CBIE = 0b10 is reserved (WARL); legalize to 0b00.
                if ((next & envcfg::CBIE) >> envcfg::CBIE_SHIFT) == 0b10 {
                    next &= !envcfg::CBIE;
                }
                // PMM = 0b01 is reserved (WARL): retain prior PMM field (matches Sail 0.17.1).
                if self.pointer_masking && ((value & envcfg::PMM) >> envcfg::PMM_SHIFT) == 0b01 {
                    next = (next & !envcfg::PMM) | (old & envcfg::PMM);
                }
                (resolved, next)
            }
            supervisor::SENVCFG => {
                let mut mask = if self.rva23_scalar {
                    envcfg::SENVCFG_WRITABLE | envcfg::CBO_MASK
                } else {
                    envcfg::SENVCFG_WRITABLE
                };
                if self.pointer_masking {
                    mask |= envcfg::PMM;
                }
                let mut next = value & mask;
                if ((next & envcfg::CBIE) >> envcfg::CBIE_SHIFT) == 0b10 {
                    next &= !envcfg::CBIE;
                }
                // PMM = 0b01 is reserved (WARL): retain prior PMM field (matches Sail 0.17.1).
                if self.pointer_masking && ((value & envcfg::PMM) >> envcfg::PMM_SHIFT) == 0b01 {
                    next = (next & !envcfg::PMM) | (old & envcfg::PMM);
                }
                (resolved, next)
            }
            machine::PMPCFG0 | machine::PMPCFG2 if self.pmp_entries.is_enabled() => {
                let mut next_cfg = 0u64;
                for lane in 0..8u32 {
                    let shift = lane * 8;
                    let old_byte = ((old >> shift) & 0xFF) as u8;
                    let new_byte = if (old_byte & pmpcfg::L) != 0 {
                        old_byte
                    } else {
                        let mut candidate = ((value >> shift) & 0xFF) as u8;
                        candidate &= !pmpcfg::RESERVED;
                        // Reserved R=0, W=1: WARL clear W to 0 (Privileged Spec §3.7.1).
                        if (candidate & (pmpcfg::R | pmpcfg::W)) == pmpcfg::W {
                            candidate &= !pmpcfg::W;
                        }
                        candidate
                    };
                    next_cfg |= u64::from(new_byte) << shift;
                }
                (resolved, next_cfg)
            }
            machine::PMPADDR0..=machine::PMPADDR15 if self.pmp_entries.is_enabled() => {
                let idx = (resolved - machine::PMPADDR0) as usize;
                let locked_self = (self.csrs.pmp.entry_cfg(idx) & pmpcfg::L) != 0;
                let locked_next_tor = idx + 1 < 16 && {
                    let next_cfg = self.csrs.pmp.entry_cfg(idx + 1);
                    (next_cfg & (pmpcfg::L | pmpcfg::A_MASK)) == (pmpcfg::L | pmpcfg::A_TOR)
                };
                if locked_self || locked_next_tor {
                    (resolved, old)
                } else {
                    (resolved, value & PMPADDR_MASK)
                }
            }
            _ => (resolved, value),
        }
    }

    /// Apply the `mstatus` WARL rules to a candidate value.
    ///
    /// Without floating-point state `FS` is not writable and stays 0.
    /// Under an FP profile `FS` is a writable two-bit field. `XS` is a
    /// read-only aggregate synthesized from registered stateful extensions,
    /// and `SD` is recomputed as `(fp_enabled && FS == Dirty) || XS == Dirty`;
    /// neither `XS` nor `SD` is directly writable by software (ADR-0005 §2.2.3).
    pub(super) fn legal_mstatus(&self, old: u64, value: u64) -> u64 {
        let mut next = value & self.writable_mstatus();
        // MPP holds U (0), S (1), or M (3); 2 is reserved and keeps the
        // previous legal value.
        if (value & mstatus::MPP) >> mstatus::MPP_SHIFT == 2 {
            next = (next & !mstatus::MPP) | (old & mstatus::MPP);
        }
        let host_xs = self.xs_bits();
        let xs_bits = u64::from(host_xs & 0b11) << mstatus::XS_SHIFT;
        next | mstatus::XLEN_FIELDS
            | xs_bits
            | Self::sd_field(self.fp_enabled, self.has_vector_vs(), next, host_xs)
    }

    /// The read-only `SD` bit implied by `FS`, Hart-owned `VS`, and synthesized `XS`.
    pub(super) fn sd_field(fp_enabled: bool, vs_enabled: bool, value: u64, xs_bits: u8) -> u64 {
        let fs_dirty = fp_enabled && value & mstatus::FS == mstatus::FS_DIRTY;
        let vs_dirty = vs_enabled && value & mstatus::VS == mstatus::VS_DIRTY;
        let xs_dirty = (xs_bits & 0b11) == 0b11;
        if fs_dirty || vs_dirty || xs_dirty {
            mstatus::SD
        } else {
            0
        }
    }
}
