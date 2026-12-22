//! RISC-V Advanced Platform-Level Interrupt Controller (APLIC), ADR-0008 §5.
//!
//! One APLIC instance owns a root M-level domain and its S-level child domain.
//! Sources are `1..=31` with the same wire numbers as the PLIC. Delivery is
//! either direct through per-Hart IDC structures or synchronous MSI forwarding
//! decoded by the Platform against the IMSIC doorbell apertures.

mod snapshot;
pub(crate) use snapshot::AplicSnapshot;

use crate::memory::MAX_SMP_HARTS;

/// Root M-level APLIC control region base (ADR-0008 §5.1).
pub const APLIC_ROOT_BASE: u64 = 0x0C00_0000;
/// Supervisor-level child APLIC control region base (ADR-0008 §5.1).
pub const APLIC_S_BASE: u64 = 0x0D00_0000;
/// Byte length of one APLIC domain control region (32 KiB).
pub const APLIC_DOMAIN_SIZE: usize = 0x8000;
/// Highest implemented APLIC source number (`1..=31`).
pub const APLIC_NUM_SOURCES: u32 = 31;
/// First invalid source number, used as the controller source bound.
pub(crate) const APLIC_SOURCE_BOUND: u32 = 32;

const SOURCE_SLOTS: usize = 32;
const DOMAINCFG_OFFSET: u64 = 0x0000;
const SOURCECFG_BASE: u64 = 0x0004;
const SOURCECFG_END: u64 = 0x0FFC;
const MMSIADDRCFG_OFFSET: u64 = 0x1BC0;
const MMSIADDRCFGH_OFFSET: u64 = 0x1BC4;
const SMSIADDRCFG_OFFSET: u64 = 0x1BC8;
const SMSIADDRCFGH_OFFSET: u64 = 0x1BCC;
const SETIP_BASE: u64 = 0x1C00;
const SETIP_END: u64 = 0x1C7C;
const SETIPNUM_OFFSET: u64 = 0x1CDC;
const IN_CLRIP_BASE: u64 = 0x1D00;
const IN_CLRIP_END: u64 = 0x1D7C;
const CLRIPNUM_OFFSET: u64 = 0x1DDC;
const SETIE_BASE: u64 = 0x1E00;
const SETIE_END: u64 = 0x1E7C;
const SETIENUM_OFFSET: u64 = 0x1EDC;
const CLRIE_BASE: u64 = 0x1F00;
const CLRIE_END: u64 = 0x1F7C;
const CLRIENUM_OFFSET: u64 = 0x1FDC;
const SETIPNUM_LE_OFFSET: u64 = 0x2000;
const SETIPNUM_BE_OFFSET: u64 = 0x2004;
const GENMSI_OFFSET: u64 = 0x3000;
const TARGET_BASE: u64 = 0x3000;
const TARGET_END: u64 = 0x3FFC;
const IDC_BASE: u64 = 0x4000;
const IDC_STRIDE: u64 = 32;

const DOMAINCFG_FIXED: u32 = 0x8000_0000;
const DOMAINCFG_IE: u32 = 1 << 8;
const DOMAINCFG_DM: u32 = 1 << 2;

const SOURCECFG_D: u32 = 1 << 10;
const SOURCECFG_SM_MASK: u32 = 0x7;

const TARGET_HART_MASK: u32 = 0xFFFC_0000;
const TARGET_GUEST_MASK: u32 = 0x0003_F000;
const TARGET_IPRIO_MASK: u32 = 0x0000_00FF;
const TARGET_EIID_MASK: u32 = 0x0000_07FF;

const MMSI_CFGH_WRITABLE: u32 = 0x9F77_FFFF;
const SMSI_CFGH_WRITABLE: u32 = 0x0070_0FFF;
const MSI_CFG_L: u32 = 0x8000_0000;
const GENMSI_WRITABLE: u32 = TARGET_HART_MASK | TARGET_EIID_MASK;

const DIRECT_DEFAULT_TARGET: u32 = 1;
const MSI_DEFAULT_TARGET: u32 = 0;

/// APLIC delivery mode, fixed for the lifetime of a constructed controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AplicDeliveryMode {
    /// Direct delivery to Harts through IDC structures.
    #[default]
    Direct,
    /// Forward wired sources as MSIs to an IMSIC.
    Msi,
}

impl AplicDeliveryMode {
    pub(crate) const fn tag(self) -> u8 {
        match self {
            Self::Direct => 0,
            Self::Msi => 1,
        }
    }

    pub(crate) const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Direct),
            1 => Some(Self::Msi),
            _ => None,
        }
    }
}

/// APLIC interrupt domain selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AplicDomain {
    /// Root M-level domain.
    Root = 0,
    /// Supervisor-level child domain.
    Supervisor = 1,
}

impl AplicDomain {
    #[inline]
    const fn index(self) -> usize {
        self as usize
    }
}

/// One outgoing MSI produced by APLIC forwarding or `genmsi`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AplicMsiRequest {
    pub(crate) domain: AplicDomain,
    pub(crate) address: u64,
    pub(crate) eiid: u16,
    /// Source identity for a forwarded source, or `None` for `genmsi`.
    pub(crate) source: Option<u8>,
}

/// Stateful APLIC with one root M domain and one S child domain.
pub(crate) struct Aplic {
    mode: AplicDeliveryMode,
    num_harts: u32,
    has_hypervisor: bool,
    domain_ie: [bool; 2],
    sourcecfg: [[u32; SOURCE_SLOTS]; 2],
    pending: [u32; 2],
    enable: [u32; 2],
    target: [[u32; SOURCE_SLOTS]; 2],
    idelivery: [u32; 2],
    iforce: [u32; 2],
    ithreshold: [[u8; MAX_SMP_HARTS]; 2],
    msi_cfg: [u32; 4],
    genmsi: [u32; 2],
    wire_levels: u32,
    prev_rectified: u32,
    outbox: Vec<AplicMsiRequest>,
}

impl Aplic {
    pub(crate) fn new(mode: AplicDeliveryMode, num_harts: u32, has_hypervisor: bool) -> Self {
        assert!(
            (1..=MAX_SMP_HARTS as u32).contains(&num_harts),
            "APLIC requires 1..={MAX_SMP_HARTS} harts"
        );
        Self {
            mode,
            num_harts,
            has_hypervisor,
            domain_ie: [false; 2],
            sourcecfg: [[0; SOURCE_SLOTS]; 2],
            pending: [0; 2],
            enable: [0; 2],
            target: [[0; SOURCE_SLOTS]; 2],
            idelivery: [0; 2],
            iforce: [0; 2],
            ithreshold: [[0; MAX_SMP_HARTS]; 2],
            msi_cfg: [0; 4],
            genmsi: [0; 2],
            wire_levels: 0,
            prev_rectified: 0,
            outbox: Vec::new(),
        }
    }

    #[inline]
    pub(crate) const fn mode(&self) -> AplicDeliveryMode {
        self.mode
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::new(self.mode, self.num_harts, self.has_hypervisor);
    }

    #[inline]
    fn source_bit(source: u8) -> u32 {
        1u32 << source
    }

    #[inline]
    fn source_cfg_slot(source: u8) -> usize {
        source as usize
    }

    /// Source selected by a per-source register index. Unimplemented indices
    /// map to source 0, which is read-only zero, and never alias another source.
    #[inline]
    fn source_of_word(index: u64) -> u8 {
        if index <= u64::from(APLIC_NUM_SOURCES) {
            index as u8
        } else {
            0
        }
    }

    #[inline]
    fn legal_sm(raw: u32) -> u32 {
        match raw & SOURCECFG_SM_MASK {
            0 | 1 | 4 | 5 | 6 | 7 => raw & SOURCECFG_SM_MASK,
            _ => 0,
        }
    }

    #[inline]
    fn rectified_for(sm: u32, wire: bool) -> bool {
        match sm {
            4 | 6 => wire,
            5 | 7 => !wire,
            _ => false,
        }
    }

    /// Returns the active owner domain and its source configuration.
    fn active_owner(&self, source: u8) -> Option<(AplicDomain, u32)> {
        if !(1..=APLIC_NUM_SOURCES as u8).contains(&source) {
            return None;
        }
        let slot = Self::source_cfg_slot(source);
        let root_cfg = self.sourcecfg[0][slot];
        if root_cfg & SOURCECFG_D != 0 {
            let child = self.sourcecfg[1][slot];
            if child & SOURCECFG_SM_MASK != 0 {
                Some((AplicDomain::Supervisor, child))
            } else {
                None
            }
        } else if root_cfg & SOURCECFG_SM_MASK != 0 {
            Some((AplicDomain::Root, root_cfg))
        } else {
            None
        }
    }

    #[inline]
    fn active_in(&self, domain: AplicDomain, source: u8) -> Option<u32> {
        let (owner, cfg) = self.active_owner(source)?;
        (owner == domain).then_some(cfg)
    }

    #[inline]
    fn set_prev_rectified(&mut self, source: u8, value: bool) {
        let bit = Self::source_bit(source);
        if value {
            self.prev_rectified |= bit;
        } else {
            self.prev_rectified &= !bit;
        }
    }

    #[inline]
    fn wire_is_high(&self, source: u8) -> bool {
        self.wire_levels & Self::source_bit(source) != 0
    }

    fn rectified_now(&self, source: u8) -> bool {
        let Some((_, cfg)) = self.active_owner(source) else {
            return false;
        };
        Self::rectified_for(cfg & SOURCECFG_SM_MASK, self.wire_is_high(source))
    }

    /// Platform input interface: source `source` now has wire level `level`.
    pub(crate) fn apply_source_level(&mut self, source: u32, level: bool) {
        if !(1..=APLIC_NUM_SOURCES).contains(&source) {
            return;
        }
        let source_u8 = source as u8;
        let bit = Self::source_bit(source_u8);
        let was_wire = self.wire_levels & bit != 0;
        if was_wire == level {
            return;
        }
        if level {
            self.wire_levels |= bit;
        } else {
            self.wire_levels &= !bit;
        }
        let prev = self.prev_rectified & bit != 0;
        let Some((domain, cfg)) = self.active_owner(source_u8) else {
            self.prev_rectified &= !bit;
            return;
        };
        let sm = cfg & SOURCECFG_SM_MASK;
        let rect = Self::rectified_for(sm, level);
        let d = domain.index();
        match sm {
            4 | 5 => {
                if !prev && rect {
                    self.pending[d] |= bit;
                }
            }
            6 | 7 => match self.mode {
                AplicDeliveryMode::Direct => {
                    if rect {
                        self.pending[d] |= bit;
                    } else {
                        self.pending[d] &= !bit;
                    }
                }
                AplicDeliveryMode::Msi => {
                    if !prev && rect {
                        self.pending[d] |= bit;
                    } else if !rect {
                        self.pending[d] &= !bit;
                    }
                }
            },
            _ => {}
        }
        self.set_prev_rectified(source_u8, rect);
    }

    fn read_domaincfg(&self, domain: AplicDomain) -> u32 {
        let dm = if self.mode == AplicDeliveryMode::Msi {
            DOMAINCFG_DM
        } else {
            0
        };
        let ie = u32::from(self.domain_ie[domain.index()]) << 8;
        DOMAINCFG_FIXED | ie | dm
    }

    fn write_domaincfg(&mut self, domain: AplicDomain, value: u32) {
        self.domain_ie[domain.index()] = value & DOMAINCFG_IE != 0;
    }

    fn read_sourcecfg(&self, domain: AplicDomain, source: u8) -> u32 {
        if !(1..=APLIC_NUM_SOURCES as u8).contains(&source) {
            return 0;
        }
        let slot = Self::source_cfg_slot(source);
        match domain {
            AplicDomain::Root => self.sourcecfg[0][slot],
            AplicDomain::Supervisor => {
                if self.sourcecfg[0][slot] & SOURCECFG_D != 0 {
                    self.sourcecfg[1][slot]
                } else {
                    0
                }
            }
        }
    }

    fn activate_or_update_sourcecfg(
        &mut self,
        domain: AplicDomain,
        source: u8,
        old_cfg: u32,
        new_cfg: u32,
    ) {
        let d = domain.index();
        let slot = Self::source_cfg_slot(source);
        let bit = Self::source_bit(source);
        let old_sm = if old_cfg & SOURCECFG_D != 0 {
            0
        } else {
            old_cfg & SOURCECFG_SM_MASK
        };
        let new_sm = new_cfg & SOURCECFG_SM_MASK;
        let new_rect = Self::rectified_for(new_sm, self.wire_is_high(source));
        if new_sm == 0 {
            self.pending[d] &= !bit;
            self.enable[d] &= !bit;
            self.target[d][slot] = 0;
            self.set_prev_rectified(source, false);
            return;
        }
        if old_sm == 0 {
            self.pending[d] &= !bit;
            self.enable[d] &= !bit;
            self.target[d][slot] = match self.mode {
                AplicDeliveryMode::Direct => DIRECT_DEFAULT_TARGET,
                AplicDeliveryMode::Msi => MSI_DEFAULT_TARGET,
            };
            if new_rect {
                self.pending[d] |= bit;
            }
            self.set_prev_rectified(source, new_rect);
            return;
        }
        match new_sm {
            6 | 7 => {
                if self.mode == AplicDeliveryMode::Direct {
                    if new_rect {
                        self.pending[d] |= bit;
                    } else {
                        self.pending[d] &= !bit;
                    }
                } else if !new_rect {
                    self.pending[d] &= !bit;
                }
            }
            _ => {}
        }
        self.set_prev_rectified(source, new_rect);
    }

    fn write_sourcecfg(&mut self, domain: AplicDomain, source: u8, value: u32) {
        if !(1..=APLIC_NUM_SOURCES as u8).contains(&source) {
            return;
        }
        let slot = Self::source_cfg_slot(source);
        let bit = Self::source_bit(source);
        match domain {
            AplicDomain::Root => {
                let old_cfg = self.sourcecfg[0][slot];
                let old_delegated = old_cfg & SOURCECFG_D != 0;
                if value & SOURCECFG_D != 0 {
                    self.sourcecfg[0][slot] = SOURCECFG_D;
                    if !old_delegated {
                        self.pending[0] &= !bit;
                        self.enable[0] &= !bit;
                        self.target[0][slot] = 0;
                        self.sourcecfg[1][slot] = 0;
                        self.pending[1] &= !bit;
                        self.enable[1] &= !bit;
                        self.target[1][slot] = 0;
                        self.set_prev_rectified(source, false);
                    }
                } else {
                    let new_cfg = Self::legal_sm(value & SOURCECFG_SM_MASK);
                    if old_delegated {
                        self.sourcecfg[1][slot] = 0;
                        self.pending[1] &= !bit;
                        self.enable[1] &= !bit;
                        self.target[1][slot] = 0;
                        self.pending[0] &= !bit;
                        self.enable[0] &= !bit;
                        self.target[0][slot] = 0;
                        self.sourcecfg[0][slot] = new_cfg;
                        self.activate_or_update_sourcecfg(AplicDomain::Root, source, 0, new_cfg);
                    } else {
                        self.sourcecfg[0][slot] = new_cfg;
                        self.activate_or_update_sourcecfg(
                            AplicDomain::Root,
                            source,
                            old_cfg,
                            new_cfg,
                        );
                    }
                }
            }
            AplicDomain::Supervisor => {
                if self.sourcecfg[0][slot] & SOURCECFG_D == 0 {
                    return;
                }
                let old_cfg = self.sourcecfg[1][slot];
                if value & SOURCECFG_D != 0 {
                    self.sourcecfg[1][slot] = 0;
                    self.pending[1] &= !bit;
                    self.enable[1] &= !bit;
                    self.target[1][slot] = 0;
                    self.set_prev_rectified(source, false);
                } else {
                    let new_cfg = Self::legal_sm(value & SOURCECFG_SM_MASK);
                    self.sourcecfg[1][slot] = new_cfg;
                    self.activate_or_update_sourcecfg(
                        AplicDomain::Supervisor,
                        source,
                        old_cfg,
                        new_cfg,
                    );
                }
            }
        }
    }

    fn read_pending_word(&self, domain: AplicDomain, word: u64) -> u32 {
        if word != 0 {
            return 0;
        }
        self.pending[domain.index()] & !1u32
    }

    fn read_enable_word(&self, domain: AplicDomain, word: u64) -> u32 {
        if word != 0 {
            return 0;
        }
        self.enable[domain.index()] & !1u32
    }

    fn read_in_clrip_word(&self, domain: AplicDomain, word: u64) -> u32 {
        if word != 0 {
            return 0;
        }
        let mut value = 0u32;
        for source in 1..=APLIC_NUM_SOURCES as u8 {
            let Some(cfg) = self.active_in(domain, source) else {
                continue;
            };
            let sm = cfg & SOURCECFG_SM_MASK;
            if Self::rectified_for(sm, self.wire_is_high(source)) {
                value |= Self::source_bit(source);
            }
        }
        value
    }

    fn write_setip_word(&mut self, domain: AplicDomain, word: u64, value: u32) {
        if word != 0 {
            return;
        }
        for source in 1..=APLIC_NUM_SOURCES as u8 {
            if value & Self::source_bit(source) != 0 {
                self.try_set_pending(domain, source);
            }
        }
    }

    fn write_clrip_word(&mut self, domain: AplicDomain, word: u64, value: u32) {
        if word != 0 {
            return;
        }
        for source in 1..=APLIC_NUM_SOURCES as u8 {
            if value & Self::source_bit(source) != 0 {
                self.try_clear_pending(domain, source);
            }
        }
    }

    fn write_setie_word(&mut self, domain: AplicDomain, word: u64, value: u32) {
        if word != 0 {
            return;
        }
        for source in 1..=APLIC_NUM_SOURCES as u8 {
            if value & Self::source_bit(source) != 0 && self.active_in(domain, source).is_some() {
                self.enable[domain.index()] |= Self::source_bit(source);
            }
        }
    }

    fn write_clrie_word(&mut self, domain: AplicDomain, word: u64, value: u32) {
        if word != 0 {
            return;
        }
        for source in 1..=APLIC_NUM_SOURCES as u8 {
            if value & Self::source_bit(source) != 0 && self.active_in(domain, source).is_some() {
                self.enable[domain.index()] &= !Self::source_bit(source);
            }
        }
    }

    fn source_arg_active(&self, domain: AplicDomain, value: u32) -> Option<u8> {
        if !(1..=APLIC_NUM_SOURCES).contains(&value) {
            return None;
        }
        let source = value as u8;
        self.active_in(domain, source).map(|_| source)
    }

    fn try_set_pending(&mut self, domain: AplicDomain, source: u8) {
        let Some(cfg) = self.active_in(domain, source) else {
            return;
        };
        let sm = cfg & SOURCECFG_SM_MASK;
        let bit = Self::source_bit(source);
        let d = domain.index();
        match sm {
            1 | 4 | 5 => self.pending[d] |= bit,
            6 | 7 if self.mode == AplicDeliveryMode::Msi && self.rectified_now(source) => {
                self.pending[d] |= bit;
            }
            _ => {}
        }
    }

    fn try_clear_pending(&mut self, domain: AplicDomain, source: u8) {
        let Some(cfg) = self.active_in(domain, source) else {
            return;
        };
        let sm = cfg & SOURCECFG_SM_MASK;
        let bit = Self::source_bit(source);
        let d = domain.index();
        match sm {
            6 | 7 if self.mode == AplicDeliveryMode::Direct => {}
            _ => self.pending[d] &= !bit,
        }
    }

    fn read_target(&self, domain: AplicDomain, source: u8) -> u32 {
        if self.active_in(domain, source).is_none() {
            return 0;
        }
        self.target[domain.index()][Self::source_cfg_slot(source)]
    }

    fn write_target(&mut self, domain: AplicDomain, source: u8, value: u32) {
        if self.active_in(domain, source).is_none() {
            return;
        }
        let canonical = match self.mode {
            AplicDeliveryMode::Direct => {
                let hart = value & TARGET_HART_MASK;
                let mut prio = value & TARGET_IPRIO_MASK;
                if prio == 0 {
                    prio = 1;
                }
                hart | prio
            }
            AplicDeliveryMode::Msi => {
                let hart = value & TARGET_HART_MASK;
                let guest = if domain == AplicDomain::Supervisor && self.has_hypervisor {
                    value & TARGET_GUEST_MASK
                } else {
                    0
                };
                let eiid = value & TARGET_EIID_MASK;
                hart | guest | eiid
            }
        };
        self.target[domain.index()][Self::source_cfg_slot(source)] = canonical;
    }

    fn read_msi_cfg(&self, domain: AplicDomain, offset: u64) -> u32 {
        if domain != AplicDomain::Root || self.mode != AplicDeliveryMode::Msi {
            return 0;
        }
        match offset {
            MMSIADDRCFG_OFFSET => self.msi_cfg[0],
            MMSIADDRCFGH_OFFSET => self.msi_cfg[1],
            SMSIADDRCFG_OFFSET => self.msi_cfg[2],
            SMSIADDRCFGH_OFFSET => self.msi_cfg[3],
            _ => 0,
        }
    }

    fn write_msi_cfg(&mut self, domain: AplicDomain, offset: u64, value: u32) {
        if domain != AplicDomain::Root || self.mode != AplicDeliveryMode::Msi {
            return;
        }
        if self.msi_cfg[1] & MSI_CFG_L != 0 {
            return;
        }
        match offset {
            MMSIADDRCFG_OFFSET => self.msi_cfg[0] = value,
            MMSIADDRCFGH_OFFSET => self.msi_cfg[1] = value & MMSI_CFGH_WRITABLE,
            SMSIADDRCFG_OFFSET => self.msi_cfg[2] = value,
            SMSIADDRCFGH_OFFSET => self.msi_cfg[3] = value & SMSI_CFGH_WRITABLE,
            _ => {}
        }
    }

    fn read_genmsi(&self, domain: AplicDomain) -> u32 {
        if self.mode != AplicDeliveryMode::Msi {
            return 0;
        }
        self.genmsi[domain.index()]
    }

    fn write_genmsi(&mut self, domain: AplicDomain, value: u32) {
        if self.mode != AplicDeliveryMode::Msi {
            return;
        }
        let masked = value & GENMSI_WRITABLE;
        self.genmsi[domain.index()] = masked;
        let hart = ((masked >> 18) & 0x3FFF) as u16;
        let eiid = (masked & TARGET_EIID_MASK) as u16;
        let address = self.msi_address(domain, hart, 0);
        self.outbox.push(AplicMsiRequest {
            domain,
            address,
            eiid,
            source: None,
        });
    }

    /// Computes the exact AIA §APLIC-MSIAddrs address from the four root config words.
    pub(crate) fn msi_address(&self, domain: AplicDomain, hart_index: u16, guest_index: u8) -> u64 {
        let m_low = u64::from(self.msi_cfg[0]);
        let m_high = u64::from(self.msi_cfg[1]);
        let s_low = u64::from(self.msi_cfg[2]);
        let s_high = u64::from(self.msi_cfg[3]);
        let hhxs = (m_high >> 24) & 0x1F;
        let lhxs_m = (m_high >> 20) & 0x7;
        let hhxw = (m_high >> 16) & 0x7;
        let lhxw = (m_high >> 12) & 0xF;
        let hi = u64::from(hart_index & 0x3FFF);
        let g = if hhxw == 0 {
            0
        } else {
            (hi >> lhxw) & ((1u64 << hhxw) - 1)
        };
        let h = if lhxw == 0 {
            0
        } else {
            hi & ((1u64 << lhxw) - 1)
        };
        let (base_ppn, lhxs, guest) = match domain {
            AplicDomain::Root => (m_low | ((m_high & 0xFFF) << 32), lhxs_m, 0u64),
            AplicDomain::Supervisor => (
                s_low | ((s_high & 0xFFF) << 32),
                (s_high >> 20) & 0x7,
                u64::from(guest_index & 0x3F),
            ),
        };
        let ppn = base_ppn | (g << (hhxs + 12)) | (h << lhxs) | guest;
        (ppn << 12) & 0x00FF_FFFF_FFFF_FFFF
    }

    /// Collects synchronous outgoing MSIs: eligible pending+enabled sources in
    /// ascending source order, then any extempore `genmsi` requests.
    pub(crate) fn take_msi_requests(&mut self) -> Vec<AplicMsiRequest> {
        if self.mode != AplicDeliveryMode::Msi {
            return Vec::new();
        }
        let mut requests = Vec::new();
        for source in 1..=APLIC_NUM_SOURCES as u8 {
            let Some((domain, _)) = self.active_owner(source) else {
                continue;
            };
            let d = domain.index();
            let bit = Self::source_bit(source);
            if !self.domain_ie[d] || self.pending[d] & bit == 0 || self.enable[d] & bit == 0 {
                continue;
            }
            let slot = Self::source_cfg_slot(source);
            let target = self.target[d][slot];
            let hart = ((target >> 18) & 0x3FFF) as u16;
            let guest = if domain == AplicDomain::Supervisor && self.has_hypervisor {
                ((target >> 12) & 0x3F) as u8
            } else {
                0
            };
            let eiid = (target & TARGET_EIID_MASK) as u16;
            let address = self.msi_address(domain, hart, guest);
            self.pending[d] &= !bit;
            requests.push(AplicMsiRequest {
                domain,
                address,
                eiid,
                source: Some(source),
            });
        }
        requests.append(&mut self.outbox);
        requests
    }

    fn topi(&self, domain: AplicDomain, hart_index: u32) -> u32 {
        if hart_index >= self.num_harts {
            return 0;
        }
        let d = domain.index();
        let threshold = u32::from(self.ithreshold[d][hart_index as usize]);
        let mut best: Option<(u8, u8)> = None;
        for source in 1..=APLIC_NUM_SOURCES as u8 {
            let Some(cfg) = self.active_in(domain, source) else {
                continue;
            };
            if cfg & SOURCECFG_SM_MASK == 0 {
                continue;
            }
            let bit = Self::source_bit(source);
            if self.pending[d] & bit == 0 || self.enable[d] & bit == 0 {
                continue;
            }
            let target = self.target[d][Self::source_cfg_slot(source)];
            if ((target >> 18) & 0x3FFF) != hart_index {
                continue;
            }
            let priority = (target & TARGET_IPRIO_MASK) as u8;
            if priority == 0 || (threshold != 0 && u32::from(priority) >= threshold) {
                continue;
            }
            let better = match best {
                None => true,
                Some((best_prio, _)) => priority < best_prio,
            };
            if better {
                best = Some((priority, source));
            }
        }
        match best {
            Some((priority, source)) => (u32::from(source) << 16) | u32::from(priority),
            None => 0,
        }
    }

    fn read_idc(&mut self, domain: AplicDomain, offset: u64) -> u32 {
        if self.mode != AplicDeliveryMode::Direct {
            return 0;
        }
        let rel = offset - IDC_BASE;
        let hart = (rel / IDC_STRIDE) as u32;
        if hart >= self.num_harts {
            return 0;
        }
        let reg = rel % IDC_STRIDE;
        let bit = 1u32 << hart;
        let d = domain.index();
        match reg {
            0x00 => u32::from(self.idelivery[d] & bit != 0),
            0x04 => u32::from(self.iforce[d] & bit != 0),
            0x08 => u32::from(self.ithreshold[d][hart as usize]),
            0x18 => self.topi(domain, hart),
            0x1C => {
                let value = self.topi(domain, hart);
                if value != 0 {
                    let source = ((value >> 16) & 0x3FF) as u8;
                    self.try_clear_pending(domain, source);
                } else {
                    self.iforce[d] &= !bit;
                }
                value
            }
            _ => 0,
        }
    }

    fn write_idc(&mut self, domain: AplicDomain, offset: u64, value: u32) {
        if self.mode != AplicDeliveryMode::Direct {
            return;
        }
        let rel = offset - IDC_BASE;
        let hart = (rel / IDC_STRIDE) as u32;
        if hart >= self.num_harts {
            return;
        }
        let reg = rel % IDC_STRIDE;
        let bit = 1u32 << hart;
        let d = domain.index();
        match reg {
            0x00 => {
                if value == 1 {
                    self.idelivery[d] |= bit;
                } else {
                    self.idelivery[d] &= !bit;
                }
            }
            0x04 => {
                if value == 1 {
                    self.iforce[d] |= bit;
                } else {
                    self.iforce[d] &= !bit;
                }
            }
            0x08 => self.ithreshold[d][hart as usize] = value as u8,
            _ => {}
        }
    }

    /// Four-byte aligned APLIC register read.
    pub(crate) fn read_guest_word(&mut self, domain: AplicDomain, offset: u64) -> u32 {
        if (IDC_BASE..IDC_BASE + 0x4000).contains(&offset) {
            return self.read_idc(domain, offset);
        }
        match offset {
            DOMAINCFG_OFFSET => self.read_domaincfg(domain),
            offset
                if (SOURCECFG_BASE..=SOURCECFG_END).contains(&offset)
                    && offset.is_multiple_of(4) =>
            {
                self.read_sourcecfg(domain, Self::source_of_word(offset / 4))
            }
            MMSIADDRCFG_OFFSET | MMSIADDRCFGH_OFFSET | SMSIADDRCFG_OFFSET | SMSIADDRCFGH_OFFSET => {
                self.read_msi_cfg(domain, offset)
            }
            offset if (SETIP_BASE..=SETIP_END).contains(&offset) && offset.is_multiple_of(4) => {
                self.read_pending_word(domain, (offset - SETIP_BASE) / 4)
            }
            SETIPNUM_OFFSET | SETIPNUM_LE_OFFSET | SETIPNUM_BE_OFFSET => 0,
            offset
                if (IN_CLRIP_BASE..=IN_CLRIP_END).contains(&offset) && offset.is_multiple_of(4) =>
            {
                self.read_in_clrip_word(domain, (offset - IN_CLRIP_BASE) / 4)
            }
            CLRIPNUM_OFFSET => 0,
            offset if (SETIE_BASE..=SETIE_END).contains(&offset) && offset.is_multiple_of(4) => {
                self.read_enable_word(domain, (offset - SETIE_BASE) / 4)
            }
            SETIENUM_OFFSET => 0,
            offset if (CLRIE_BASE..=CLRIE_END).contains(&offset) && offset.is_multiple_of(4) => 0,
            CLRIENUM_OFFSET => 0,
            GENMSI_OFFSET => self.read_genmsi(domain),
            offset
                if (TARGET_BASE + 4..=TARGET_END).contains(&offset) && offset.is_multiple_of(4) =>
            {
                self.read_target(domain, Self::source_of_word((offset - TARGET_BASE) / 4))
            }
            _ => 0,
        }
    }

    /// Four-byte aligned APLIC register write.
    pub(crate) fn write_guest_word(&mut self, domain: AplicDomain, offset: u64, value: u32) {
        if (IDC_BASE..IDC_BASE + 0x4000).contains(&offset) {
            self.write_idc(domain, offset, value);
            return;
        }
        match offset {
            DOMAINCFG_OFFSET => self.write_domaincfg(domain, value),
            offset
                if (SOURCECFG_BASE..=SOURCECFG_END).contains(&offset)
                    && offset.is_multiple_of(4) =>
            {
                self.write_sourcecfg(domain, Self::source_of_word(offset / 4), value);
            }
            MMSIADDRCFG_OFFSET | MMSIADDRCFGH_OFFSET | SMSIADDRCFG_OFFSET | SMSIADDRCFGH_OFFSET => {
                self.write_msi_cfg(domain, offset, value);
            }
            offset if (SETIP_BASE..=SETIP_END).contains(&offset) && offset.is_multiple_of(4) => {
                self.write_setip_word(domain, (offset - SETIP_BASE) / 4, value);
            }
            SETIPNUM_OFFSET | SETIPNUM_LE_OFFSET => {
                if let Some(source) = self.source_arg_active(domain, value) {
                    self.try_set_pending(domain, source);
                }
            }
            SETIPNUM_BE_OFFSET => {}
            offset
                if (IN_CLRIP_BASE..=IN_CLRIP_END).contains(&offset) && offset.is_multiple_of(4) =>
            {
                self.write_clrip_word(domain, (offset - IN_CLRIP_BASE) / 4, value);
            }
            CLRIPNUM_OFFSET => {
                if let Some(source) = self.source_arg_active(domain, value) {
                    self.try_clear_pending(domain, source);
                }
            }
            offset if (SETIE_BASE..=SETIE_END).contains(&offset) && offset.is_multiple_of(4) => {
                self.write_setie_word(domain, (offset - SETIE_BASE) / 4, value);
            }
            SETIENUM_OFFSET => {
                if let Some(source) = self.source_arg_active(domain, value) {
                    self.enable[domain.index()] |= Self::source_bit(source);
                }
            }
            offset if (CLRIE_BASE..=CLRIE_END).contains(&offset) && offset.is_multiple_of(4) => {
                self.write_clrie_word(domain, (offset - CLRIE_BASE) / 4, value);
            }
            CLRIENUM_OFFSET => {
                if let Some(source) = self.source_arg_active(domain, value) {
                    self.enable[domain.index()] &= !Self::source_bit(source);
                }
            }
            GENMSI_OFFSET => self.write_genmsi(domain, value),
            offset
                if (TARGET_BASE + 4..=TARGET_END).contains(&offset) && offset.is_multiple_of(4) =>
            {
                self.write_target(
                    domain,
                    Self::source_of_word((offset - TARGET_BASE) / 4),
                    value,
                );
            }
            _ => {}
        }
    }

    /// Direct-mode external interrupt line for one Hart in one domain.
    pub(crate) fn presented_line(&self, domain: AplicDomain, hart: u32) -> bool {
        if self.mode != AplicDeliveryMode::Direct || hart >= self.num_harts {
            return false;
        }
        let d = domain.index();
        let bit = 1u32 << hart;
        let enabled = self.domain_ie[d] && self.idelivery[d] & bit != 0;
        enabled && (self.iforce[d] & bit != 0 || self.topi(domain, hart) != 0)
    }
}

#[cfg(test)]
#[path = "aplic_tests.rs"]
mod tests;
