//! RISC-V Advanced Interrupt Architecture (AIA) Hart state.
//!
//! The AIA selection and `GEILEN` are Machine construction configuration; with
//! AIA off no state here is allocated and every existing observable is
//! unchanged (ADR-0008 §3). Interrupt files are Hart architectural state; the
//! Platform owns only their memory-mapped doorbell pages and transient
//! pending-deposit bitsets (ADR-0008 §4.1).

use super::addrs::{
    hstatus, hvictl as hvictl_bits, hypervisor, machine, supervisor, virtualization, SGEI_BIT,
};
use super::*;

/// Machine-level selection of the Advanced Interrupt Architecture.
///
/// `None` is the default and keeps the PLIC and the pre-AIA CSR/checkpoint
/// surface byte-for-byte. `Aplic` enables the `Smaia`/`Ssaia` CSRs and an
/// APLIC in direct mode without an IMSIC; `AplicImsic` adds the IMSIC Hart
/// interrupt files. The rule that the Hart capabilities and the Platform
/// controller derive from the same selection is enforced at construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AiaMode {
    /// AIA off: PLIC, no AIA CSRs, no IMSIC (the default).
    #[default]
    None,
    /// `Smaia`/`Ssaia` CSRs with an APLIC in direct-delivery mode, no IMSIC.
    Aplic,
    /// `Smaia`/`Ssaia` CSRs with an APLIC in MSI mode and a per-Hart IMSIC.
    AplicImsic,
}

impl AiaMode {
    /// True when the AIA CSRs exist for this selection.
    #[inline]
    pub const fn has_csrs(self) -> bool {
        !matches!(self, Self::None)
    }

    /// True when a per-Hart IMSIC is present for this selection.
    #[inline]
    pub const fn has_imsic(self) -> bool {
        matches!(self, Self::AplicImsic)
    }

    /// Canonical lowercase name used by the checkpoint configuration record.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Aplic => "aplic",
            Self::AplicImsic => "aplic-imsic",
        }
    }

    /// Parses the checkpoint configuration-record name.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "aplic" => Some(Self::Aplic),
            "aplic-imsic" => Some(Self::AplicImsic),
            _ => None,
        }
    }
}

/// `*iselect` WARL range (ADR-0008 §7).
pub(crate) const AIA_SELECT_MASK: u64 = 0x1FF;
/// Maximum number of guest interrupt files per Hart (`GEILEN`).
pub const AIA_MAX_GEILEN: u8 = 7;
/// Number of implemented interrupt identities per file (`1..=255`).
pub(crate) const AIA_NUM_IDS: u8 = 255;

const LCOFI_BIT: u64 = 1 << 13;
const SSIP_BIT: u64 = 1 << 1;
const STIP_BIT: u64 = 1 << 5;
const SEIP_BIT: u64 = 1 << 9;
const VSSI_BIT: u64 = 1 << 2;
const VSTI_BIT: u64 = 1 << 6;
const VSEI_BIT: u64 = 1 << 10;

// Identity valid masks for the indirect eip/eie words (identity 0 is reserved).
const IDENTITY_MASKS: [u64; 4] = [!1u64, !0u64, !0u64, !0u64];

/// One IMSIC interrupt file: delivery enable, threshold, pending and enable bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct AiaFile {
    pub(crate) eidelivery: bool,
    pub(crate) eithreshold: u8,
    pub(crate) eip: [u64; 4],
    pub(crate) eie: [u64; 4],
}

impl AiaFile {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Highest-priority pending-and-enabled identity above the threshold.
    pub(crate) fn top_identity(&self) -> Option<u8> {
        let limit: u16 = if self.eithreshold == 0 {
            256
        } else {
            u16::from(self.eithreshold)
        };
        for word in 0..4u16 {
            let base = word * 64;
            if base >= limit {
                break;
            }
            let mut bits =
                self.eip[word as usize] & self.eie[word as usize] & IDENTITY_MASKS[word as usize];
            if limit < base + 64 {
                let keep = limit - base;
                let mask = if keep >= 64 {
                    u64::MAX
                } else {
                    (1u64 << keep) - 1
                };
                bits &= mask;
            }
            if bits != 0 {
                let id = base as u8 + bits.trailing_zeros() as u8;
                return Some(id);
            }
        }
        None
    }

    /// `*topei` value: identity in bits 26:16 and priority (same) in bits 10:0.
    pub(crate) fn topei_value(&self) -> u64 {
        match self.top_identity() {
            Some(id) => (u64::from(id) << 16) | u64::from(id),
            None => 0,
        }
    }

    /// Interrupt signal delivered to `mip` or `hgeip`.
    pub(crate) fn signal(&self) -> bool {
        self.eidelivery && self.top_identity().is_some()
    }
    pub(crate) fn clear_pending(&mut self, id: u8) {
        if !(1..=AIA_NUM_IDS).contains(&id) {
            return;
        }
        let word = usize::from(id / 64);
        let bit = u32::from(id % 64);
        self.eip[word] &= !(1u64 << bit);
    }

    pub(crate) fn or_pending_words(&mut self, words: &[u64; 4]) {
        for word in 0..4 {
            self.eip[word] |= words[word] & IDENTITY_MASKS[word];
        }
    }
    fn read_indirect(&self, reg: AiaIndirectReg) -> u64 {
        match reg {
            AiaIndirectReg::Zero => 0,
            AiaIndirectReg::Eidelivery => u64::from(self.eidelivery),
            AiaIndirectReg::Eithreshold => u64::from(self.eithreshold),
            AiaIndirectReg::Eip(word) => self.eip[word] & IDENTITY_MASKS[word],
            AiaIndirectReg::Eie(word) => self.eie[word] & IDENTITY_MASKS[word],
        }
    }

    fn write_indirect(&mut self, reg: AiaIndirectReg, value: u64) {
        match reg {
            AiaIndirectReg::Zero => {}
            AiaIndirectReg::Eidelivery => {
                // Only 0 and 1 are supported (ADR-0008 §7: 0x40000000 unsupported).
                self.eidelivery = value == 1;
            }
            AiaIndirectReg::Eithreshold => {
                // WLRL with N = 255: every 8-bit value is legal.
                self.eithreshold = value as u8;
            }
            AiaIndirectReg::Eip(word) => {
                self.eip[word] = value & IDENTITY_MASKS[word];
            }
            AiaIndirectReg::Eie(word) => {
                self.eie[word] = value & IDENTITY_MASKS[word];
            }
        }
    }
}

/// Selectable interrupt-file register decoded from an `*iselect` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AiaIndirectReg {
    /// Reads zero and ignores writes.
    Zero,
    Eidelivery,
    Eithreshold,
    Eip(usize),
    Eie(usize),
}

/// Which interrupt file an operation names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AiaFileKind {
    Machine,
    Supervisor,
    Guest(u8),
}

/// Decode an `*iselect` value per ADR-0008 §7 / AIA §IMSIC.
///
/// `has_imsic` controls whether the external-interrupt region `0x70..=0xFF`
/// exists. `Err(())` is an illegal instruction from M/HS and an inaccessible
/// virtual instruction from VS.
pub(crate) fn decode_select(select: u64, has_imsic: bool) -> Result<AiaIndirectReg, ()> {
    if (0x30..=0x3F).contains(&select) {
        return if select & 1 == 0 {
            Ok(AiaIndirectReg::Zero)
        } else {
            Err(())
        };
    }
    if !(0x70..=0xFF).contains(&select) {
        return Err(());
    }
    if !has_imsic {
        return Err(());
    }
    match select {
        0x70 => Ok(AiaIndirectReg::Eidelivery),
        0x72 => Ok(AiaIndirectReg::Eithreshold),
        0x71 | 0x73..=0x7F => Ok(AiaIndirectReg::Zero),
        0x80..=0xBF if select & 1 == 0 => {
            let group = ((select - 0x80) / 2) as usize;
            if group < 4 {
                Ok(AiaIndirectReg::Eip(group))
            } else {
                Ok(AiaIndirectReg::Zero)
            }
        }
        0xC0..=0xFF if select & 1 == 0 => {
            let group = ((select - 0xC0) / 2) as usize;
            if group < 4 {
                Ok(AiaIndirectReg::Eie(group))
            } else {
                Ok(AiaIndirectReg::Zero)
            }
        }
        _ => Err(()),
    }
}

/// Decode a guest-file selection: `VGEIN` must name an implemented guest file.
pub(crate) fn decode_guest_select(
    select: u64,
    has_imsic: bool,
    geilen: u8,
    vgein: u64,
) -> Result<AiaIndirectReg, ()> {
    if !(0x70..=0xFF).contains(&select) {
        return Err(());
    }
    if !has_imsic || vgein == 0 || vgein > u64::from(geilen) {
        return Err(());
    }
    decode_select(select, true)
}

/// Decode `vsireg` selection as seen from M or HS (requires valid `VGEIN`).
pub(crate) fn decode_vsireg_mhs(
    select: u64,
    has_imsic: bool,
    geilen: u8,
    vgein: u64,
) -> Result<AiaIndirectReg, ()> {
    decode_guest_select(select, has_imsic, geilen, vgein)
}

/// All per-Hart AIA architectural state captured in the per-Hart AIA section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AiaState {
    pub(crate) mode: AiaMode,
    pub(crate) geilen: u8,
    pub(crate) miselect: u64,
    pub(crate) siselect: u64,
    pub(crate) vsiselect: u64,
    pub(crate) mvien: u64,
    pub(crate) mvip_bit1: bool,
    pub(crate) mvip_seip: bool,
    pub(crate) mvip_lcofi: bool,
    pub(crate) sie_extra: u64,
    pub(crate) hvien: u64,
    pub(crate) hvip13: bool,
    pub(crate) hvictl: u64,
    pub(crate) vsie_extra: u64,
    pub(crate) hgeie: u64,
    pub(crate) m_file: AiaFile,
    pub(crate) s_file: AiaFile,
    pub(crate) guest_files: [AiaFile; AIA_MAX_GEILEN as usize],
}

impl AiaState {
    pub(crate) fn new(mode: AiaMode, geilen: u8) -> Self {
        let mut state = Self {
            mode,
            geilen,
            miselect: 0,
            siselect: 0,
            vsiselect: 0,
            mvien: 0,
            mvip_bit1: false,
            mvip_seip: false,
            mvip_lcofi: false,
            sie_extra: 0,
            hvien: 0,
            hvip13: false,
            hvictl: 0,
            vsie_extra: 0,
            hgeie: 0,
            m_file: AiaFile::default(),
            s_file: AiaFile::default(),
            guest_files: [AiaFile::default(); AIA_MAX_GEILEN as usize],
        };
        state.reset_state();
        state
    }

    #[inline]
    pub(crate) fn has_imsic(&self) -> bool {
        self.mode.has_imsic()
    }

    pub(crate) fn reset_state(&mut self) {
        self.miselect = 0;
        self.siselect = 0;
        self.vsiselect = 0;
        self.mvien = 0;
        self.mvip_bit1 = false;
        self.mvip_seip = false;
        self.mvip_lcofi = false;
        self.sie_extra = 0;
        self.hvien = 0;
        self.hvip13 = false;
        self.hvictl = 0;
        self.vsie_extra = 0;
        self.hgeie = 0;
        self.m_file.reset();
        self.s_file.reset();
        for file in &mut self.guest_files {
            file.reset();
        }
    }

    pub(crate) fn reset_hypervisor_state(&mut self) {
        self.vsiselect = 0;
        self.hvien = 0;
        self.hvip13 = false;
        self.hvictl = 0;
        self.vsie_extra = 0;
        self.hgeie = 0;
        for file in &mut self.guest_files {
            file.reset();
        }
    }

    pub(crate) fn clear_lcofi_bits(&mut self) {
        self.mvien &= !LCOFI_BIT;
        self.mvip_lcofi = false;
        self.sie_extra &= !LCOFI_BIT;
        self.hvien &= !LCOFI_BIT;
        self.hvip13 = false;
        self.vsie_extra &= !LCOFI_BIT;
    }

    pub(crate) fn has_lcofi_state(&self) -> bool {
        (self.mvien & LCOFI_BIT) != 0
            || self.mvip_lcofi
            || (self.sie_extra & LCOFI_BIT) != 0
            || (self.hvien & LCOFI_BIT) != 0
            || self.hvip13
            || (self.vsie_extra & LCOFI_BIT) != 0
    }

    pub(crate) fn has_h_state(&self) -> bool {
        self.vsiselect != 0
            || self.hvien != 0
            || self.hvip13
            || self.hvictl != 0
            || self.vsie_extra != 0
            || self.hgeie != 0
            || self.guest_files.iter().any(|f| *f != AiaFile::default())
    }

    #[inline]
    pub(crate) fn file(&self, kind: AiaFileKind) -> Option<&AiaFile> {
        match kind {
            AiaFileKind::Machine => Some(&self.m_file),
            AiaFileKind::Supervisor => Some(&self.s_file),
            AiaFileKind::Guest(index) => {
                if index == 0 || index > self.geilen {
                    return None;
                }
                self.guest_files.get(usize::from(index - 1))
            }
        }
    }

    #[inline]
    pub(crate) fn file_mut(&mut self, kind: AiaFileKind) -> Option<&mut AiaFile> {
        match kind {
            AiaFileKind::Machine => Some(&mut self.m_file),
            AiaFileKind::Supervisor => Some(&mut self.s_file),
            AiaFileKind::Guest(index) => {
                if index == 0 || index > self.geilen {
                    return None;
                }
                self.guest_files.get_mut(usize::from(index - 1))
            }
        }
    }

    pub(crate) fn guest_signal(&self, index: u8) -> bool {
        self.file(AiaFileKind::Guest(index))
            .is_some_and(AiaFile::signal)
    }

    pub(crate) fn hgeip_value(&self) -> u64 {
        let mut value = 0u64;
        if !self.has_imsic() {
            return 0;
        }
        for index in 1..=self.geilen {
            if self.guest_signal(index) {
                value |= 1u64 << index;
            }
        }
        value
    }

    pub(crate) fn hgeie_mask(&self) -> u64 {
        if !self.has_imsic() || self.geilen == 0 {
            0
        } else {
            (1u64 << (self.geilen + 1)) - 2
        }
    }

    pub(crate) fn hgeie_value(&self) -> u64 {
        self.hgeie & self.hgeie_mask()
    }

    pub(crate) fn sgeip(&self) -> bool {
        (self.hgeip_value() & self.hgeie_value()) != 0
    }

    pub(crate) fn mvien_mask(&self, sscofpmf: bool) -> u64 {
        SSIP_BIT | SEIP_BIT | if sscofpmf { LCOFI_BIT } else { 0 }
    }

    pub(crate) fn mvip_value(&self, mip: u64, stce: bool) -> u64 {
        let mut value = 0u64;
        let bit1 = if self.mvien & SSIP_BIT != 0 {
            self.mvip_bit1
        } else {
            mip & SSIP_BIT != 0
        };
        if bit1 {
            value |= SSIP_BIT;
        }
        if !stce && mip & STIP_BIT != 0 {
            value |= STIP_BIT;
        }
        if self.mvip_seip {
            value |= SEIP_BIT;
        }
        if self.mvip_lcofi {
            value |= LCOFI_BIT;
        }
        value
    }
}

impl CsrFile {
    #[inline]
    pub(crate) fn aia(&self) -> Option<&AiaState> {
        self.aia.as_deref()
    }

    #[inline]
    pub(crate) fn aia_mut(&mut self) -> Option<&mut AiaState> {
        self.aia.as_deref_mut()
    }

    #[inline]
    pub(crate) fn aia_has_imsic(&self) -> bool {
        self.aia().is_some_and(AiaState::has_imsic)
    }

    #[inline]
    pub(crate) fn aia_geilen(&self) -> u8 {
        self.aia().map_or(0, |aia| aia.geilen)
    }

    /// SGEI exists only with the H extension and `GEILEN > 0` (ADR-0008 §6.2).
    #[inline]
    pub(crate) fn sgei_enabled(&self) -> bool {
        self.hypervisor && self.aia_geilen() > 0
    }

    /// Configure the AIA selection and `GEILEN` on a freshly constructed CSR file.
    pub(crate) fn configure_aia(&mut self, mode: AiaMode, geilen: u8) {
        self.aia = if mode == AiaMode::None {
            None
        } else {
            Some(Box::new(AiaState::new(mode, geilen)))
        };
        if self.hypervisor {
            self.csrs.mideleg = self.legal_mideleg(self.csrs.mideleg);
        }
        self.csrs.mstateen[0] &= self.mstateen0_writable_mask();
        if self.hypervisor {
            self.csrs.hstateen[0] &= self.mstateen0_writable_mask();
            self.csrs.hstatus = self.legal_hstatus(self.csrs.hstatus, self.csrs.hstatus);
        } else {
            self.csrs.hstateen[0] = 0;
        }
        self.csrs.sstateen[0] &= self.sstateen0_writable_mask();
        self.sync_xs_sd();
    }

    /// True when `addr` is one of the CSRs added by the AIA.
    pub(crate) fn is_aia_new_csr(addr: u16) -> bool {
        matches!(
            addr,
            machine::MISELECT
                | machine::MIREG
                | machine::MTOPEI
                | machine::MTOPI
                | machine::MVIEN
                | machine::MVIP
                | supervisor::SISELECT
                | supervisor::SIREG
                | supervisor::STOPEI
                | supervisor::STOPI
                | hypervisor::HVIEN
                | hypervisor::HVICTL
                | hypervisor::HVIPRIO1
                | hypervisor::HVIPRIO2
                | virtualization::VSISELECT
                | virtualization::VSIREG
                | virtualization::VSTOPEI
                | virtualization::VSTOPI
        )
    }

    /// Whether a CSR added by the AIA exists in this Hart configuration.
    pub(crate) fn aia_csr_exists(&self, addr: u16) -> bool {
        let Some(aia) = self.aia() else {
            return false;
        };
        match addr {
            machine::MISELECT
            | machine::MIREG
            | machine::MTOPI
            | machine::MVIEN
            | machine::MVIP
            | supervisor::SISELECT
            | supervisor::SIREG
            | supervisor::STOPI => true,
            machine::MTOPEI | supervisor::STOPEI => aia.has_imsic(),
            hypervisor::HVIEN
            | hypervisor::HVICTL
            | hypervisor::HVIPRIO1
            | hypervisor::HVIPRIO2
            | virtualization::VSISELECT
            | virtualization::VSIREG
            | virtualization::VSTOPI => self.hypervisor,
            virtualization::VSTOPEI => self.hypervisor && aia.has_imsic(),
            _ => false,
        }
    }

    /// State-enable mask bits contributed by AIA when Smstateen is implemented.
    pub(crate) fn aia_stateen_mask(&self) -> u64 {
        match self.aia() {
            None => 0,
            Some(aia) => {
                stateen::AIA | stateen::CSRIND | if aia.has_imsic() { stateen::IMSIC } else { 0 }
            }
        }
    }

    pub(crate) fn hvictl_vti(&self) -> bool {
        self.aia()
            .is_some_and(|aia| (aia.hvictl & hvictl_bits::VTI) != 0)
    }

    pub(crate) fn hvictl_iid(&self) -> u8 {
        self.aia().map_or(0, |aia| {
            ((aia.hvictl & hvictl_bits::IID_MASK) >> hvictl_bits::IID_SHIFT) as u8
        })
    }

    pub(crate) fn hvictl_dpr(&self) -> bool {
        self.aia()
            .is_some_and(|aia| (aia.hvictl & hvictl_bits::DPR) != 0)
    }

    pub(crate) fn hvictl_ipriom(&self) -> bool {
        self.aia()
            .is_some_and(|aia| (aia.hvictl & hvictl_bits::IPRIOM) != 0)
    }

    pub(crate) fn hvictl_iprio(&self) -> u8 {
        self.aia()
            .map_or(0, |aia| (aia.hvictl & hvictl_bits::IPRIO_MASK) as u8)
    }

    pub(crate) fn vgein(&self) -> u64 {
        if !self.hypervisor {
            return 0;
        }
        ((self.csrs.hstatus & hstatus::VGEIN_MASK) >> hstatus::VGEIN_SHIFT) & 0x3F
    }

    /// True when `VGEIN` names an implemented guest interrupt file.
    pub(crate) fn vgein_file(&self) -> Option<AiaFileKind> {
        let vgein = self.vgein();
        if !self.aia_has_imsic() || vgein == 0 || vgein > u64::from(self.aia_geilen()) {
            None
        } else {
            Some(AiaFileKind::Guest(vgein as u8))
        }
    }

    /// True when `vsstc` can actually produce a `top` candidate (broadcast).
    pub(crate) fn vs_timer_can_wake(&self) -> bool {
        if !self.vsstc_enabled() || (self.csrs.mie & VSTI_BIT) == 0 {
            return false;
        }
        let hide_vsti = (self.csrs.hideleg & VSTI_BIT) != 0;
        !(hide_vsti && self.hvictl_vti())
    }

    // ----- CSR views -----

    pub(crate) fn hvip_value(&self) -> u64 {
        let mut value = self.csrs.hvip & VIRTUAL_SUPERVISOR_INTERRUPTS;
        if self.sscofpmf {
            if let Some(aia) = self.aia() {
                if aia.hvip13 {
                    value |= LCOFI_BIT;
                }
            }
        }
        value
    }

    pub(crate) fn hie_value(&self) -> u64 {
        let mut mask = VIRTUAL_SUPERVISOR_INTERRUPTS;
        if self.sgei_enabled() {
            mask |= SGEI_BIT;
        }
        self.csrs.mie & mask
    }

    pub(crate) fn hip_value(&self) -> u64 {
        let mut mask = VIRTUAL_SUPERVISOR_INTERRUPTS;
        if self.sgei_enabled() {
            mask |= SGEI_BIT;
        }
        self.mip() & mask
    }

    pub(crate) fn hgeip_value(&self) -> u64 {
        self.aia().map_or(0, AiaState::hgeip_value)
    }

    pub(crate) fn hgeie_value(&self) -> u64 {
        self.aia().map_or(0, AiaState::hgeie_value)
    }

    pub(crate) fn mvien_value(&self) -> u64 {
        let Some(aia) = self.aia() else {
            return 0;
        };
        aia.mvien & aia.mvien_mask(self.sscofpmf)
    }

    pub(crate) fn mvip_value(&self) -> u64 {
        let Some(aia) = self.aia() else {
            return 0;
        };
        aia.mvip_value(self.mip(), self.sstc_enabled())
    }

    pub(crate) fn sie_value(&self) -> u64 {
        let mask = self.hs_supervisor_interrupt_mask();
        let mut value = self.csrs.mie & self.csrs.mideleg & mask;
        if let Some(aia) = self.aia() {
            let extra_mask = aia.mvien & !self.csrs.mideleg & mask;
            value |= aia.sie_extra & extra_mask;
        }
        value
    }

    pub(crate) fn sip_value(&self) -> u64 {
        let mask = self.hs_supervisor_interrupt_mask();
        let mut value = self.mip() & self.csrs.mideleg & mask;
        if let Some(aia) = self.aia() {
            let extra_mask = aia.mvien & !self.csrs.mideleg & mask;
            let mvip = aia.mvip_value(self.mip(), self.sstc_enabled());
            value |= mvip & extra_mask;
        }
        value
    }

    pub(crate) fn vsie_value(&self) -> u64 {
        let mut value = (self.csrs.mie & self.csrs.hideleg & VIRTUAL_SUPERVISOR_INTERRUPTS) >> 1;
        if let Some(aia) = self.aia() {
            let bit13 = LCOFI_BIT;
            let extra = if (self.csrs.hideleg & bit13) != 0 {
                self.sie_value() & bit13
            } else if self.sscofpmf && (aia.hvien & bit13) != 0 {
                aia.vsie_extra & bit13
            } else {
                0
            };
            value |= extra;
        }
        value
    }

    pub(crate) fn vsip_value(&self) -> u64 {
        let mut value = (self.mip() & self.csrs.hideleg & VIRTUAL_SUPERVISOR_INTERRUPTS) >> 1;
        if let Some(aia) = self.aia() {
            let bit13 = LCOFI_BIT;
            let extra = if (self.csrs.hideleg & bit13) != 0 {
                self.sip_value() & bit13
            } else if self.sscofpmf && (aia.hvien & bit13) != 0 {
                if aia.hvip13 {
                    bit13
                } else {
                    0
                }
            } else {
                0
            };
            value |= extra;
        }
        value
    }

    /// Architectural `mip` value including IMSIC/APLIC signals and AIA virtual bits.
    pub(crate) fn mip_value(&self) -> u64 {
        let mut value = self.csrs.mip;
        if let Some(aia) = self.aia() {
            // Controller signals override the software lines at their bits.
            let s_signal = if aia.has_imsic() {
                aia.s_file.signal()
            } else {
                self.seip_external
            };
            if aia.has_imsic() {
                value = (value & !(1 << 11)) | (u64::from(aia.m_file.signal()) << 11);
            }
            let sw_seip = (aia.mvien & SEIP_BIT) == 0 && aia.mvip_seip;
            value = (value & !SEIP_BIT) | (u64::from(s_signal || sw_seip) << 9);
            // SGEIP is read-only and synthesized from hgeip & hgeie.
            value = (value & !SGEI_BIT)
                | if self.sgei_enabled() && aia.sgeip() {
                    SGEI_BIT
                } else {
                    0
                };
        } else {
            value |= u64::from(self.seip_external) * SEIP_BIT;
        }
        // Sstc STIP is driven by stimecmp in every AIA mode.
        if self.sstc_enabled() {
            value = (value & !STIP_BIT) | (u64::from(self.time >= self.csrs.stimecmp) * STIP_BIT);
        }
        // Virtual supervisor interrupt bits overlay hvip, guest-file signals,
        // and the Sstc vstimecmp comparison in both AIA and non-AIA modes.
        if self.hypervisor {
            let mut virt = self.csrs.hvip & VIRTUAL_SUPERVISOR_INTERRUPTS;
            if let Some(AiaFileKind::Guest(index)) = self.vgein_file() {
                if self.aia().is_some_and(|aia| aia.guest_signal(index)) {
                    virt |= VSEI_BIT;
                }
            }
            if self.vsstc_enabled() {
                let vtime = self.time.wrapping_add(self.csrs.htimedelta);
                if vtime >= self.csrs.vstimecmp {
                    virt |= VSTI_BIT;
                }
            }
            value = (value & !VIRTUAL_SUPERVISOR_INTERRUPTS) | virt;
        }
        value
    }

    fn select_value(&self, addr: u16) -> Option<u64> {
        let aia = self.aia()?;
        Some(match addr {
            machine::MISELECT => aia.miselect,
            supervisor::SISELECT => aia.siselect,
            virtualization::VSISELECT => aia.vsiselect,
            _ => return None,
        })
    }

    fn indirect_read_value(&self, kind: AiaFileKind, reg: AiaIndirectReg) -> Option<u64> {
        self.aia()?.file(kind).map(|file| file.read_indirect(reg))
    }

    /// `Option<Option<u64>>`: outer none means "not an AIA-handled view".
    pub(crate) fn aia_view_at_mode(
        &self,
        _privilege: PrivilegeMode,
        v: bool,
        resolved: u16,
    ) -> Option<Option<u64>> {
        let aia = self.aia()?;
        let value = match resolved {
            machine::MIP => Some(self.mip_value()),
            supervisor::SIE => Some(self.sie_value()),
            supervisor::SIP => Some(self.sip_value()),
            hypervisor::HIE => Some(self.hie_value()),
            hypervisor::HIP => Some(self.hip_value()),
            hypervisor::HVIP => Some(self.hvip_value()),
            virtualization::VSIE => Some(self.vsie_value()),
            virtualization::VSIP => Some(self.vsip_value()),
            hypervisor::HGEIE => Some(self.hgeie_value()),
            hypervisor::HGEIP => Some(self.hgeip_value()),
            machine::MVIEN => Some(self.mvien_value()),
            machine::MVIP => Some(self.mvip_value()),
            machine::MISELECT | supervisor::SISELECT | virtualization::VSISELECT => {
                self.select_value(resolved)
            }
            machine::MIREG => decode_select(aia.miselect, aia.has_imsic())
                .ok()
                .and_then(|reg| self.indirect_read_value(AiaFileKind::Machine, reg)),
            supervisor::SIREG => {
                let select = aia.siselect;
                decode_select(select, aia.has_imsic())
                    .ok()
                    .and_then(|reg| self.indirect_read_value(AiaFileKind::Supervisor, reg))
            }
            virtualization::VSIREG => {
                let reg =
                    decode_vsireg_mhs(aia.vsiselect, aia.has_imsic(), aia.geilen, self.vgein())
                        .ok()?;
                let kind = self.vgein_file()?;
                self.indirect_read_value(kind, reg)
            }
            machine::MTOPEI => aia.has_imsic().then(|| aia.m_file.topei_value()),
            supervisor::STOPEI => {
                if v {
                    let kind = self.vgein_file()?;
                    aia.file(kind).map(AiaFile::topei_value)
                } else {
                    aia.has_imsic().then(|| aia.s_file.topei_value())
                }
            }
            virtualization::VSTOPEI => {
                let kind = self.vgein_file()?;
                aia.file(kind).map(AiaFile::topei_value)
            }
            machine::MTOPI => Some(crate::core::topi_value_for_csr(
                self,
                crate::core::TopLevel::M,
            )),
            supervisor::STOPI => Some(crate::core::topi_value_for_csr(
                self,
                crate::core::TopLevel::S,
            )),
            virtualization::VSTOPI => Some(crate::core::topi_value_for_csr(
                self,
                crate::core::TopLevel::VS,
            )),
            hypervisor::HVIEN => Some(aia.hvien & if self.sscofpmf { LCOFI_BIT } else { 0 }),
            hypervisor::HVICTL => Some(aia.hvictl & hvictl_bits::WRITABLE),
            hypervisor::HVIPRIO1 | hypervisor::HVIPRIO2 => Some(0),
            _ => return None,
        };
        Some(value)
    }

    // ----- CSR writes -----

    pub(crate) fn aia_write_special(&mut self, virtualized: bool, addr: u16, value: u64) -> bool {
        let aia_present = self.aia.is_some();
        if !aia_present {
            return false;
        }
        let v = self.hypervisor && self.privilege != PrivilegeMode::Machine && virtualized;
        let resolved = self.resolve_csr_addr(v, addr);
        match resolved {
            machine::MIP => {
                self.write_mip_aia(value);
                true
            }
            hypervisor::HVIP => {
                let sscofpmf = self.sscofpmf;
                let next_hvip = value & VIRTUAL_SUPERVISOR_INTERRUPTS;
                self.csrs.hvip = next_hvip;
                if let Some(aia) = self.aia_mut() {
                    aia.hvip13 = sscofpmf && (value & LCOFI_BIT) != 0;
                }
                true
            }
            hypervisor::HVIEN => {
                let sscofpmf = self.sscofpmf;
                if let Some(aia) = self.aia_mut() {
                    aia.hvien = if sscofpmf { value & LCOFI_BIT } else { 0 };
                }
                true
            }
            hypervisor::HVICTL => {
                if let Some(aia) = self.aia_mut() {
                    aia.hvictl = value & hvictl_bits::WRITABLE;
                }
                true
            }
            hypervisor::HVIPRIO1 | hypervisor::HVIPRIO2 => true,
            hypervisor::HGEIE => {
                if let Some(aia) = self.aia_mut() {
                    let mask = aia.hgeie_mask();
                    aia.hgeie = value & mask;
                }
                true
            }
            machine::MVIP => {
                self.write_mvip_aia(value);
                true
            }
            machine::MVIEN => {
                let mask = self.aia().map_or(0, |aia| aia.mvien_mask(self.sscofpmf));
                if let Some(aia) = self.aia_mut() {
                    aia.mvien = value & mask;
                }
                true
            }
            machine::MISELECT => {
                if let Some(aia) = self.aia_mut() {
                    aia.miselect = value & AIA_SELECT_MASK;
                }
                true
            }
            supervisor::SISELECT => {
                if let Some(aia) = self.aia_mut() {
                    aia.siselect = value & AIA_SELECT_MASK;
                }
                true
            }
            virtualization::VSISELECT => {
                if let Some(aia) = self.aia_mut() {
                    aia.vsiselect = value & AIA_SELECT_MASK;
                }
                true
            }
            supervisor::SIE => {
                self.write_sie_aia(value);
                true
            }
            supervisor::SIP => {
                self.write_sip_aia(value);
                true
            }
            virtualization::VSIE => {
                self.write_vsie_aia(value);
                true
            }
            virtualization::VSIP => {
                self.write_vsip_aia(value);
                true
            }
            machine::MIREG => {
                let select = self.aia().map_or(0, |aia| aia.miselect);
                let has_imsic = self.aia_has_imsic();
                if let Ok(reg) = decode_select(select, has_imsic) {
                    if let Some(aia) = self.aia_mut() {
                        aia.m_file.write_indirect(reg, value);
                    }
                }
                true
            }
            supervisor::SIREG => {
                let select = self.aia().map_or(0, |aia| aia.siselect);
                let has_imsic = self.aia_has_imsic();
                if let Ok(reg) = decode_select(select, has_imsic) {
                    if let Some(aia) = self.aia_mut() {
                        aia.s_file.write_indirect(reg, value);
                    }
                }
                true
            }
            virtualization::VSIREG => {
                let (select, has_imsic, geilen) = match self.aia() {
                    Some(aia) => (aia.vsiselect, aia.has_imsic(), aia.geilen),
                    None => (0, false, 0),
                };
                let vgein = self.vgein();
                if let Ok(reg) = decode_vsireg_mhs(select, has_imsic, geilen, vgein) {
                    if let Some(kind) = self.vgein_file() {
                        if let Some(aia) = self.aia_mut() {
                            if let Some(file) = aia.file_mut(kind) {
                                file.write_indirect(reg, value);
                            }
                        }
                    }
                }
                true
            }
            machine::MTOPEI => {
                if let Some(aia) = self.aia_mut() {
                    if let Some(id) = aia.m_file.top_identity() {
                        aia.m_file.clear_pending(id);
                    }
                }
                true
            }
            supervisor::STOPEI => {
                let v_target = v;
                if v_target {
                    let kind = self.vgein_file();
                    if let (Some(kind), Some(aia)) = (kind, self.aia_mut()) {
                        if let Some(file) = aia.file_mut(kind) {
                            if let Some(id) = file.top_identity() {
                                file.clear_pending(id);
                            }
                        }
                    }
                } else if let Some(aia) = self.aia_mut() {
                    if let Some(id) = aia.s_file.top_identity() {
                        aia.s_file.clear_pending(id);
                    }
                }
                true
            }
            virtualization::VSTOPEI => {
                let kind = self.vgein_file();
                if let (Some(kind), Some(aia)) = (kind, self.aia_mut()) {
                    if let Some(file) = aia.file_mut(kind) {
                        if let Some(id) = file.top_identity() {
                            file.clear_pending(id);
                        }
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn write_mip_aia(&mut self, value: u64) {
        let mvien9 = self.aia().is_some_and(|aia| (aia.mvien & SEIP_BIT) != 0);
        let mut writable = self.writable_supervisor_interrupts() & !SGEI_BIT;
        if self.sstc_enabled() {
            writable &= !STIP_BIT;
        }
        if self.hypervisor {
            writable &= !(VSTI_BIT | VSEI_BIT);
        }
        if mvien9 {
            writable &= !SEIP_BIT;
        }
        let prev = self.mip_software_bits();
        let next = (value & writable) | (prev & !writable);
        let sw_seip = next & SEIP_BIT != 0;
        if !mvien9 {
            if let Some(aia) = self.aia_mut() {
                aia.mvip_seip = sw_seip;
            }
        }
        let stored = next & !(SEIP_BIT | SGEI_BIT);
        self.csrs.set(machine::MIP, stored);
        // `csrs.set` masks virtual bits and mirrors VSSI into hvip.
    }

    fn write_mvip_aia(&mut self, value: u64) {
        let sscofpmf = self.sscofpmf;
        let mvien = self.aia().map_or(0, |aia| aia.mvien);
        let bit1 = value & SSIP_BIT != 0;
        if mvien & SSIP_BIT != 0 {
            if let Some(aia) = self.aia_mut() {
                aia.mvip_bit1 = bit1;
            }
        } else if bit1 {
            self.csrs.mip |= SSIP_BIT;
        } else {
            self.csrs.mip &= !SSIP_BIT;
        }
        if !self.sstc_enabled() {
            if value & STIP_BIT != 0 {
                self.csrs.mip |= STIP_BIT;
            } else {
                self.csrs.mip &= !STIP_BIT;
            }
        }
        if let Some(aia) = self.aia_mut() {
            aia.mvip_seip = value & SEIP_BIT != 0;
            if sscofpmf {
                aia.mvip_lcofi = value & LCOFI_BIT != 0;
            }
        }
    }

    fn write_sie_aia(&mut self, value: u64) {
        let mask = self.hs_supervisor_interrupt_mask();
        let mideleg = self.csrs.mideleg;
        let delegated = mideleg & mask;
        self.csrs.mie = (self.csrs.mie & !delegated) | (value & delegated);
        if let Some(aia) = self.aia() {
            let extra = aia.mvien & !mideleg & mask;
            let next_extra = (aia.sie_extra & !extra) | (value & extra);
            if let Some(aia) = self.aia_mut() {
                aia.sie_extra = next_extra;
            }
        }
    }

    fn write_sip_aia(&mut self, value: u64) {
        let mideleg = self.csrs.mideleg;
        let mvien = self.aia().map_or(0, |aia| aia.mvien);
        let bit1 = value & SSIP_BIT != 0;
        if mideleg & SSIP_BIT != 0 {
            if bit1 {
                self.csrs.mip |= SSIP_BIT;
            } else {
                self.csrs.mip &= !SSIP_BIT;
            }
        } else if mvien & SSIP_BIT != 0 {
            if let Some(aia) = self.aia_mut() {
                aia.mvip_bit1 = bit1;
            }
        }
        if self.sscofpmf {
            let bit13 = value & LCOFI_BIT != 0;
            if mideleg & LCOFI_BIT != 0 {
                if bit13 {
                    self.csrs.mip |= LCOFI_BIT;
                } else {
                    self.csrs.mip &= !LCOFI_BIT;
                }
            } else if mvien & LCOFI_BIT != 0 {
                if let Some(aia) = self.aia_mut() {
                    aia.mvip_lcofi = bit13;
                }
            }
        }
    }

    fn write_vsie_aia(&mut self, value: u64) {
        let hideleg = self.csrs.hideleg;
        let deleg = hideleg & VIRTUAL_SUPERVISOR_INTERRUPTS;
        let current = self.csrs.mie;
        self.csrs.mie = (current & !deleg) | ((value << 1) & deleg);
        if self.sscofpmf {
            let bit13 = LCOFI_BIT;
            let hvien13 = self.aia().is_some_and(|aia| (aia.hvien & bit13) != 0);
            if (hideleg & bit13 != 0) || hvien13 {
                if let Some(aia) = self.aia_mut() {
                    aia.vsie_extra = (aia.vsie_extra & !bit13) | (value & bit13);
                }
            }
        }
    }

    fn write_vsip_aia(&mut self, value: u64) {
        let hideleg = self.csrs.hideleg;
        let deleg = hideleg & VSSI_BIT;
        self.csrs.hvip = (self.csrs.hvip & !deleg) | ((value << 1) & deleg);
        if self.sscofpmf {
            let bit13 = LCOFI_BIT;
            let hvien13 = self.aia().is_some_and(|aia| (aia.hvien & bit13) != 0);
            if hideleg & bit13 == 0 && hvien13 {
                if let Some(aia) = self.aia_mut() {
                    aia.hvip13 = value & bit13 != 0;
                }
            }
        }
    }

    /// Current guest-file `*topei` value selected by `hstatus.VGEIN`, or zero.
    pub(crate) fn guest_topei_value(&self) -> u64 {
        self.vgein_file()
            .and_then(|kind| self.aia()?.file(kind))
            .map_or(0, AiaFile::topei_value)
    }

    /// Pending-and-enabled supervisor candidates created through `mvien`/`mvip`.
    pub(crate) fn mvien_s_candidates(&self) -> u64 {
        let Some(aia) = self.aia() else {
            return 0;
        };
        let mask = self.hs_supervisor_interrupt_mask();
        let visible = aia.mvien & !self.csrs.mideleg & !self.csrs.hideleg & mask;
        let mvip = aia.mvip_value(self.mip(), self.sstc_enabled());
        mvip & aia.sie_extra & visible
    }

    /// Apply one deposit bitset word into this Hart's selected interrupt file.
    pub(crate) fn apply_imsic_deposit(&mut self, kind: AiaFileKind, words: &[u64; 4]) {
        if let Some(aia) = self.aia.as_deref_mut() {
            if let Some(file) = aia.file_mut(kind) {
                file.or_pending_words(words);
            }
        }
    }
}

impl CsrFile {
    /// State-enable denials for AIA-added state (ADR-0008 §6.2 precedence 2 and 3).
    pub(crate) fn check_aia_stateen(
        &self,
        privilege: PrivilegeMode,
        v: bool,
        addr: u16,
    ) -> Result<(), CsrError> {
        let Some(aia) = self.aia() else {
            return Ok(());
        };
        if privilege == PrivilegeMode::Machine || !self.ssstateen {
            return Ok(());
        }
        let mstate = self.csrs.mstateen[0];
        let hstate = if v && self.hypervisor {
            self.csrs.hstateen[0]
        } else {
            u64::MAX
        };
        let has_imsic = aia.has_imsic();
        let deny_m = |bit: u64| -> Result<(), CsrError> {
            if mstate & bit == 0 {
                Err(CsrError::PrivilegeViolation(addr))
            } else {
                Ok(())
            }
        };
        let deny_h = |bit: u64| -> Result<(), CsrError> {
            if v && hstate & bit == 0 {
                Err(CsrError::VirtualInstruction(addr))
            } else {
                Ok(())
            }
        };

        // CSRs.adoc §1.1.5 CSRIND precedence rules. When mstateen0.CSRIND is
        // one, hstateen0.CSRIND=0 makes every VS/VU siselect/sireg access
        // virtual regardless of vsiselect or other mstateen bits; VU sireg and
        // direct VS/VU vsireg are always virtual regardless of AIA/IMSIC bits.
        let is_sindirect = matches!(
            addr,
            supervisor::SISELECT
                | supervisor::SIREG
                | virtualization::VSISELECT
                | virtualization::VSIREG
        );
        let mut need_m = 0u64;
        let mut need_h = 0u64;
        if is_sindirect {
            deny_m(stateen::CSRIND)?;
            if v && self.hypervisor {
                match addr {
                    virtualization::VSIREG => {
                        return Err(CsrError::VirtualInstruction(addr));
                    }
                    supervisor::SISELECT | virtualization::VSISELECT => {
                        if hstate & stateen::CSRIND == 0 {
                            return Err(CsrError::VirtualInstruction(addr));
                        }
                        return Ok(());
                    }
                    supervisor::SIREG => {
                        if hstate & stateen::CSRIND == 0 {
                            return Err(CsrError::VirtualInstruction(addr));
                        }
                        if privilege == PrivilegeMode::User {
                            // VU-mode access to sireg (really vsireg) is always
                            // a virtual instruction exception when CSRIND=1.
                            return Err(CsrError::VirtualInstruction(addr));
                        }
                        // VS-mode sireg selects the guest file only for
                        // vsiselect 0x70..=0xFF with an IMSIC; iprio selects
                        // (0x30..=0x3F) are inaccessible and do not depend on
                        // the AIA or IMSIC state-enable bits.
                        let select = aia.vsiselect;
                        if (0x70..=0xFF).contains(&select) && has_imsic {
                            deny_m(stateen::IMSIC)?;
                            deny_h(stateen::IMSIC)?;
                        }
                        return Ok(());
                    }
                    _ => unreachable!(),
                }
            }
            // HS/M-mode indirect access: only the indirect window and the
            // selected supervisor iprio or IMSIC state are gated below.
            match addr {
                supervisor::SISELECT | virtualization::VSISELECT => return Ok(()),
                supervisor::SIREG => {
                    let select = aia.siselect;
                    if (0x30..=0x3F).contains(&select) {
                        need_m |= stateen::AIA;
                    }
                    if (0x70..=0xFF).contains(&select) && has_imsic {
                        need_m |= stateen::IMSIC;
                    }
                }
                virtualization::VSIREG => {
                    // VS level has no iprio array (0x30..=0x3F inaccessible),
                    // so only guest-file IMSIC state can be gated here.
                    if (0x70..=0xFF).contains(&aia.vsiselect) && has_imsic {
                        need_m |= stateen::IMSIC;
                    }
                }
                _ => unreachable!(),
            }
        } else {
            match addr {
                hypervisor::HVIEN
                | hypervisor::HVICTL
                | hypervisor::HVIPRIO1
                | hypervisor::HVIPRIO2
                | virtualization::VSTOPI
                | supervisor::STOPI => {
                    need_m |= stateen::AIA;
                    need_h |= stateen::AIA;
                }
                virtualization::VSTOPEI | supervisor::STOPEI => {
                    if has_imsic {
                        need_m |= stateen::IMSIC;
                        need_h |= stateen::IMSIC;
                    }
                }
                _ => return Ok(()),
            }
        }
        let mut bits = need_m;
        while bits != 0 {
            let bit = 1u64 << bits.trailing_zeros();
            deny_m(bit)?;
            bits &= bits - 1;
        }
        let mut bits = need_h;
        while bits != 0 {
            let bit = 1u64 << bits.trailing_zeros();
            deny_h(bit)?;
            bits &= bits - 1;
        }
        Ok(())
    }

    /// File, select, `mvien[9]`, and `hvictl.VTI` access rules (precedence 4, 5, 6).
    pub(crate) fn check_aia_stage56(
        &self,
        privilege: PrivilegeMode,
        v: bool,
        addr: u16,
        is_write: bool,
    ) -> Result<(), CsrError> {
        let Some(aia) = self.aia() else {
            return Ok(());
        };
        if v && privilege == PrivilegeMode::Supervisor
            && self.hvictl_vti()
            && ((is_write && addr == supervisor::STIMECMP)
                || matches!(addr, supervisor::SIP | supervisor::SIE))
        {
            return Err(CsrError::VirtualInstruction(addr));
        }
        match addr {
            machine::MIREG => match decode_select(aia.miselect, aia.has_imsic()) {
                Ok(_) => Ok(()),
                Err(()) => Err(CsrError::InvalidAddress(addr)),
            },
            machine::MTOPEI => {
                if aia.has_imsic() {
                    Ok(())
                } else {
                    Err(CsrError::InvalidAddress(addr))
                }
            }
            supervisor::SIREG => {
                if v {
                    match decode_guest_select(
                        aia.vsiselect,
                        aia.has_imsic(),
                        aia.geilen,
                        self.vgein(),
                    ) {
                        Ok(_) => Ok(()),
                        Err(()) => Err(CsrError::VirtualInstruction(addr)),
                    }
                } else {
                    // mvien[9] = 1 denies S-mode access to the S-level file.
                    if privilege == PrivilegeMode::Supervisor
                        && aia.has_imsic()
                        && (aia.mvien & SEIP_BIT) != 0
                        && (0x70..=0xFF).contains(&aia.siselect)
                    {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                    match decode_select(aia.siselect, aia.has_imsic()) {
                        Ok(_) => Ok(()),
                        Err(()) => Err(CsrError::InvalidAddress(addr)),
                    }
                }
            }
            virtualization::VSIREG => {
                if v {
                    Ok(())
                } else {
                    match decode_vsireg_mhs(
                        aia.vsiselect,
                        aia.has_imsic(),
                        aia.geilen,
                        self.vgein(),
                    ) {
                        Ok(_) => Ok(()),
                        Err(()) => Err(CsrError::InvalidAddress(addr)),
                    }
                }
            }
            supervisor::STOPEI => {
                if v {
                    if self.vgein_file().is_some() {
                        Ok(())
                    } else {
                        Err(CsrError::VirtualInstruction(addr))
                    }
                } else {
                    if privilege == PrivilegeMode::Supervisor
                        && aia.has_imsic()
                        && (aia.mvien & SEIP_BIT) != 0
                    {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                    if aia.has_imsic() {
                        Ok(())
                    } else {
                        Err(CsrError::InvalidAddress(addr))
                    }
                }
            }
            virtualization::VSTOPEI => {
                if v || self.vgein_file().is_some() {
                    Ok(())
                } else {
                    Err(CsrError::InvalidAddress(addr))
                }
            }
            _ => Ok(()),
        }
    }
}
