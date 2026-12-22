//! Canonical snapshot of all APLIC state, including previous rectified inputs.

use super::*;
use crate::snapshot::{SnapshotError, SnapshotReader, SnapshotWriter};

pub(crate) const APLIC_SNAPSHOT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AplicSnapshot {
    pub(crate) mode: AplicDeliveryMode,
    pub(crate) num_harts: u32,
    pub(crate) has_hypervisor: bool,
    pub(crate) domain_ie: [bool; 2],
    pub(crate) sourcecfg: [[u32; SOURCE_SLOTS]; 2],
    pub(crate) pending: [u32; 2],
    pub(crate) enable: [u32; 2],
    pub(crate) target: [[u32; SOURCE_SLOTS]; 2],
    pub(crate) idelivery: [u32; 2],
    pub(crate) iforce: [u32; 2],
    pub(crate) ithreshold: [[u8; MAX_SMP_HARTS]; 2],
    pub(crate) msi_cfg: [u32; 4],
    pub(crate) genmsi: [u32; 2],
    pub(crate) wire_levels: u32,
    pub(crate) prev_rectified: u32,
}

impl AplicSnapshot {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut w = SnapshotWriter::new();
        w.write_u32(APLIC_SNAPSHOT_SCHEMA_VERSION);
        w.write_u8(self.mode.tag());
        w.write_u32(self.num_harts);
        w.write_bool(self.has_hypervisor);
        for domain in 0..2 {
            w.write_bool(self.domain_ie[domain]);
            for &cfg in &self.sourcecfg[domain] {
                w.write_u32(cfg);
            }
            w.write_u32(self.pending[domain]);
            w.write_u32(self.enable[domain]);
            for &target in &self.target[domain] {
                w.write_u32(target);
            }
            w.write_u32(self.idelivery[domain]);
            w.write_u32(self.iforce[domain]);
            for &threshold in &self.ithreshold[domain] {
                w.write_u8(threshold);
            }
        }
        for &word in &self.msi_cfg {
            w.write_u32(word);
        }
        for &word in &self.genmsi {
            w.write_u32(word);
        }
        w.write_u32(self.wire_levels);
        w.write_u32(self.prev_rectified);
        w.into_bytes()
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != APLIC_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: APLIC_SNAPSHOT_SCHEMA_VERSION,
                found: version,
            });
        }
        let mode = AplicDeliveryMode::from_tag(r.read_u8()?).ok_or_else(|| {
            SnapshotError::malformed("APLIC snapshot has invalid delivery mode tag")
        })?;
        let num_harts = r.read_u32()?;
        if num_harts == 0 || num_harts as usize > MAX_SMP_HARTS {
            return Err(SnapshotError::malformed(format!(
                "APLIC snapshot hart count {num_harts} is invalid"
            )));
        }
        let has_hypervisor = r.read_bool()?;
        let mut domain_ie = [false; 2];
        let mut sourcecfg = [[0u32; SOURCE_SLOTS]; 2];
        let mut pending = [0u32; 2];
        let mut enable = [0u32; 2];
        let mut target = [[0u32; SOURCE_SLOTS]; 2];
        let mut idelivery = [0u32; 2];
        let mut iforce = [0u32; 2];
        let mut ithreshold = [[0u8; MAX_SMP_HARTS]; 2];
        for domain in 0..2 {
            domain_ie[domain] = r.read_bool()?;
            for slot in &mut sourcecfg[domain] {
                *slot = r.read_u32()?;
            }
            pending[domain] = r.read_u32()?;
            enable[domain] = r.read_u32()?;
            for slot in &mut target[domain] {
                *slot = r.read_u32()?;
            }
            idelivery[domain] = r.read_u32()?;
            iforce[domain] = r.read_u32()?;
            for threshold in &mut ithreshold[domain] {
                *threshold = r.read_u8()?;
            }
        }
        let mut msi_cfg = [0u32; 4];
        for word in &mut msi_cfg {
            *word = r.read_u32()?;
        }
        let mut genmsi = [0u32; 2];
        for word in &mut genmsi {
            *word = r.read_u32()?;
        }
        let wire_levels = r.read_u32()?;
        let prev_rectified = r.read_u32()?;
        r.finish()?;
        let snapshot = Self {
            mode,
            num_harts,
            has_hypervisor,
            domain_ie,
            sourcecfg,
            pending,
            enable,
            target,
            idelivery,
            iforce,
            ithreshold,
            msi_cfg,
            genmsi,
            wire_levels,
            prev_rectified,
        };
        snapshot.validate_canonical()?;
        Ok(snapshot)
    }

    fn validate_canonical(&self) -> Result<(), SnapshotError> {
        let valid_sm = |sm: u32| matches!(sm, 0 | 1 | 4 | 5 | 6 | 7);
        let hart_mask = if self.num_harts == 32 {
            u32::MAX
        } else {
            (1u32 << self.num_harts) - 1
        };
        if self.wire_levels & 1 != 0 || self.prev_rectified & 1 != 0 {
            return Err(SnapshotError::malformed(
                "APLIC snapshot sets reserved source 0 input state",
            ));
        }
        for slot in 1..SOURCE_SLOTS {
            if self.sourcecfg[0][slot] & SOURCECFG_D != 0 {
                if self.sourcecfg[0][slot] != SOURCECFG_D
                    || self.sourcecfg[1][slot] & SOURCECFG_D != 0
                    || !valid_sm(self.sourcecfg[1][slot])
                {
                    return Err(SnapshotError::malformed(
                        "APLIC snapshot has malformed delegated sourcecfg",
                    ));
                }
            } else if !valid_sm(self.sourcecfg[0][slot]) || self.sourcecfg[1][slot] != 0 {
                return Err(SnapshotError::malformed(
                    "APLIC snapshot has malformed root/sourcecfg state",
                ));
            }
            if self.sourcecfg[0][slot] & SOURCECFG_D == 0
                && self.sourcecfg[0][slot] & SOURCECFG_SM_MASK == 0
                && (self.pending[0] & (1u32 << slot) != 0
                    || self.enable[0] & (1u32 << slot) != 0
                    || self.target[0][slot] != 0)
            {
                return Err(SnapshotError::malformed(
                    "APLIC snapshot has state on an inactive root source",
                ));
            }
            if self.sourcecfg[0][slot] & SOURCECFG_D != 0
                && (self.sourcecfg[1][slot] & SOURCECFG_SM_MASK == 0)
                && (self.pending[1] & (1u32 << slot) != 0
                    || self.enable[1] & (1u32 << slot) != 0
                    || self.target[1][slot] != 0)
            {
                return Err(SnapshotError::malformed(
                    "APLIC snapshot has state on an inactive child source",
                ));
            }
        }
        if self.sourcecfg[0][0] != 0
            || self.sourcecfg[1][0] != 0
            || self.target[0][0] != 0
            || self.target[1][0] != 0
        {
            return Err(SnapshotError::malformed(
                "APLIC snapshot sets reserved source 0 registers",
            ));
        }
        if self.pending.iter().any(|&w| w & 1 != 0)
            || self.enable.iter().any(|&w| w & 1 != 0)
            || self.idelivery.iter().any(|&w| w & !hart_mask != 0)
            || self.iforce.iter().any(|&w| w & !hart_mask != 0)
        {
            return Err(SnapshotError::malformed(
                "APLIC snapshot has out-of-range pending/enable/IDC bits",
            ));
        }
        for domain in 0..2 {
            for threshold in self.ithreshold[domain].iter().skip(self.num_harts as usize) {
                if *threshold != 0 {
                    return Err(SnapshotError::malformed(
                        "APLIC snapshot has threshold for an absent Hart",
                    ));
                }
            }
        }
        if self.mode == AplicDeliveryMode::Direct {
            if self.msi_cfg != [0; 4] || self.genmsi != [0; 2] {
                return Err(SnapshotError::malformed(
                    "APLIC snapshot has MSI state in direct delivery mode",
                ));
            }
        } else if self.idelivery != [0; 2]
            || self.iforce != [0; 2]
            || self.ithreshold != [[0; MAX_SMP_HARTS]; 2]
            || self.msi_cfg[1] & !MMSI_CFGH_WRITABLE != 0
            || self.msi_cfg[3] & !SMSI_CFGH_WRITABLE != 0
            || self.genmsi.iter().any(|&w| w & !GENMSI_WRITABLE != 0)
        {
            return Err(SnapshotError::malformed(
                "APLIC snapshot has IDC state in MSI mode or reserved MSI configuration bits",
            ));
        }
        let mut expected_prev = 0u32;
        for source in 1..=APLIC_NUM_SOURCES as u8 {
            let slot = source as usize;
            let bit = 1u32 << source;
            let (cfg, _delegated) = if self.sourcecfg[0][slot] & SOURCECFG_D != 0 {
                (self.sourcecfg[1][slot], true)
            } else {
                (self.sourcecfg[0][slot], false)
            };
            let sm = cfg & SOURCECFG_SM_MASK;
            let rect = Aplic::rectified_for(sm, self.wire_levels & bit != 0);
            if rect {
                expected_prev |= bit;
            }
            let active_domain = if self.sourcecfg[0][slot] & SOURCECFG_D != 0 {
                (sm != 0).then_some(1usize)
            } else {
                (sm != 0).then_some(0usize)
            };
            for domain in 0..2 {
                let active_here = active_domain == Some(domain);
                if !active_here
                    && (self.pending[domain] & bit != 0
                        || self.enable[domain] & bit != 0
                        || self.target[domain][slot] != 0)
                {
                    return Err(SnapshotError::malformed(
                        "APLIC snapshot has state in a domain that does not own the source",
                    ));
                }
            }
            let _ = _delegated;
            if let Some(d) = active_domain {
                // A level source is never pending while its input is low, and in
                // direct mode its pending bit is a copy of the rectified input.
                let pending = self.pending[d] & bit != 0;
                if matches!(sm, 6 | 7)
                    && (pending && !rect
                        || self.mode == AplicDeliveryMode::Direct && pending != rect)
                {
                    return Err(SnapshotError::malformed(
                        "APLIC snapshot level-source pending bit disagrees with its input",
                    ));
                }
                let target = self.target[d][slot];
                let canonical = match self.mode {
                    AplicDeliveryMode::Direct => {
                        target & !(TARGET_HART_MASK | TARGET_IPRIO_MASK) == 0
                            && target & TARGET_IPRIO_MASK != 0
                    }
                    AplicDeliveryMode::Msi => {
                        let guest_ok =
                            (d == 1 && self.has_hypervisor) || target & TARGET_GUEST_MASK == 0;
                        target & !(TARGET_HART_MASK | TARGET_GUEST_MASK | TARGET_EIID_MASK) == 0
                            && guest_ok
                    }
                };
                if !canonical {
                    return Err(SnapshotError::malformed(
                        "APLIC snapshot target register is not canonical WARL state",
                    ));
                }
                if self.mode == AplicDeliveryMode::Msi && d == 0 && target & TARGET_GUEST_MASK != 0
                {
                    return Err(SnapshotError::malformed(
                        "APLIC snapshot root MSI target sets Guest Index",
                    ));
                }
            }
        }
        if expected_prev != self.prev_rectified {
            return Err(SnapshotError::malformed(
                "APLIC snapshot previous rectified inputs disagree with source modes and wires",
            ));
        }
        Ok(())
    }
}

impl Aplic {
    pub(crate) fn snapshot_state(&self) -> Result<AplicSnapshot, SnapshotError> {
        if !self.outbox.is_empty() {
            return Err(SnapshotError::malformed(
                "APLIC MSI outbox is non-empty at checkpoint boundary",
            ));
        }
        // Exhaustive classification of every Aplic field without `..`.
        let Aplic {
            mode,
            num_harts,
            has_hypervisor,
            domain_ie,
            sourcecfg,
            pending,
            enable,
            target,
            idelivery,
            iforce,
            ithreshold,
            msi_cfg,
            genmsi,
            wire_levels,
            prev_rectified,
            outbox: _,
        } = self;
        Ok(AplicSnapshot {
            mode: *mode,
            num_harts: *num_harts,
            has_hypervisor: *has_hypervisor,
            domain_ie: *domain_ie,
            sourcecfg: *sourcecfg,
            pending: *pending,
            enable: *enable,
            target: *target,
            idelivery: *idelivery,
            iforce: *iforce,
            ithreshold: *ithreshold,
            msi_cfg: *msi_cfg,
            genmsi: *genmsi,
            wire_levels: *wire_levels,
            prev_rectified: *prev_rectified,
        })
    }

    pub(crate) fn restore_state(&mut self, snapshot: &AplicSnapshot) -> Result<(), SnapshotError> {
        if snapshot.mode != self.mode
            || snapshot.num_harts != self.num_harts
            || snapshot.has_hypervisor != self.has_hypervisor
        {
            return Err(SnapshotError::malformed(
                "APLIC snapshot shape does not match configured APLIC",
            ));
        }
        snapshot.validate_canonical()?;
        let Aplic {
            mode: _,
            num_harts: _,
            has_hypervisor: _,
            domain_ie,
            sourcecfg,
            pending,
            enable,
            target,
            idelivery,
            iforce,
            ithreshold,
            msi_cfg,
            genmsi,
            wire_levels,
            prev_rectified,
            outbox,
        } = self;
        *domain_ie = snapshot.domain_ie;
        *sourcecfg = snapshot.sourcecfg;
        *pending = snapshot.pending;
        *enable = snapshot.enable;
        *target = snapshot.target;
        *idelivery = snapshot.idelivery;
        *iforce = snapshot.iforce;
        *ithreshold = snapshot.ithreshold;
        *msi_cfg = snapshot.msi_cfg;
        *genmsi = snapshot.genmsi;
        *wire_levels = snapshot.wire_levels;
        *prev_rectified = snapshot.prev_rectified;
        outbox.clear();
        Ok(())
    }
}
