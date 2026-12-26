//! Canonical snapshot encoding for `CsrFile` and its architectural storage.
//!
//! The snapshot type is plain data separate from the live `CsrFile`.  The
//! destructuring below is exhaustive without `..`, so adding a field requires
//! an explicit classification decision in this module.

use super::{CsrFile, CsrStorage, PmpBank, MISA_H_BIT};
use crate::core::PrivilegeMode;
use crate::snapshot::{SnapshotError, SnapshotReader, SnapshotWriter};

const CSR_SNAPSHOT_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PmpBankSnapshot {
    cfg: [u64; 2],
    addr: [u64; 16],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CsrStorageSnapshot {
    mhartid: u64,
    mstatus: u64,
    misa: u64,
    medeleg: u64,
    mideleg: u64,
    mie: u64,
    mtvec: u64,
    mcounteren: u64,
    menvcfg: u64,
    mcycle: u64,
    minstret: u64,
    mscratch: u64,
    mepc: u64,
    mcause: u64,
    mtval: u64,
    mip: u64,
    stvec: u64,
    scounteren: u64,
    senvcfg: u64,
    sscratch: u64,
    sepc: u64,
    scause: u64,
    stval: u64,
    satp: u64,
    stimecmp: u64,
    mstateen: [u64; 4],
    sstateen: [u64; 4],
    mcountinhibit: u64,
    mhpmcounter: [u64; 29],
    mhpmevent: [u64; 29],
    mtinst: u64,
    mtval2: u64,
    hstatus: u64,
    hedeleg: u64,
    hideleg: u64,
    htimedelta: u64,
    hcounteren: u64,
    henvcfg: u64,
    hstateen: [u64; 4],
    htval: u64,
    hvip: u64,
    htinst: u64,
    hgatp: u64,
    vsstatus: u64,
    vstvec: u64,
    vsscratch: u64,
    vsepc: u64,
    vscause: u64,
    vstval: u64,
    vsatp: u64,
    vstimecmp: u64,
    pmp: PmpBankSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CsrSnapshot {
    storage: CsrStorageSnapshot,
    privilege: PrivilegeMode,
    virtualized: bool,
    time: u64,
    seip_external: bool,
    xs_bits_non_custom: u8,
    xs_bits_custom: u8,
}

fn encode_u64_array(w: &mut SnapshotWriter, values: &[u64]) {
    w.write_u64(values.len() as u64);
    for &value in values {
        w.write_u64(value);
    }
}

fn decode_u64_array<const N: usize>(r: &mut SnapshotReader<'_>) -> Result<[u64; N], SnapshotError> {
    let len = usize::try_from(r.read_u64()?)
        .map_err(|_| SnapshotError::malformed("CSR array length exceeds usize"))?;
    if len != N {
        return Err(SnapshotError::malformed(format!(
            "CSR array length {len} does not match expected {N}"
        )));
    }
    let mut out = [0u64; N];
    for slot in &mut out {
        *slot = r.read_u64()?;
    }
    Ok(out)
}

fn encode_priv(w: &mut SnapshotWriter, privilege: PrivilegeMode) {
    w.write_u8(match privilege {
        PrivilegeMode::User => 0,
        PrivilegeMode::Supervisor => 1,
        PrivilegeMode::Machine => 3,
    });
}

fn decode_priv(r: &mut SnapshotReader<'_>) -> Result<PrivilegeMode, SnapshotError> {
    match r.read_u8()? {
        0 => Ok(PrivilegeMode::User),
        1 => Ok(PrivilegeMode::Supervisor),
        3 => Ok(PrivilegeMode::Machine),
        raw => Err(SnapshotError::malformed(format!(
            "invalid privilege encoding {raw}"
        ))),
    }
}

impl CsrSnapshot {
    fn encode(&self) -> Vec<u8> {
        let mut w = SnapshotWriter::new();
        w.write_u32(CSR_SNAPSHOT_VERSION);
        let s = &self.storage;
        w.write_u64(s.mhartid);
        w.write_u64(s.mstatus);
        w.write_u64(s.misa);
        w.write_u64(s.medeleg);
        w.write_u64(s.mideleg);
        w.write_u64(s.mie);
        w.write_u64(s.mtvec);
        w.write_u64(s.mcounteren);
        w.write_u64(s.menvcfg);
        w.write_u64(s.mcycle);
        w.write_u64(s.minstret);
        w.write_u64(s.mscratch);
        w.write_u64(s.mepc);
        w.write_u64(s.mcause);
        w.write_u64(s.mtval);
        w.write_u64(s.mip);
        w.write_u64(s.stvec);
        w.write_u64(s.scounteren);
        w.write_u64(s.senvcfg);
        w.write_u64(s.sscratch);
        w.write_u64(s.sepc);
        w.write_u64(s.scause);
        w.write_u64(s.stval);
        w.write_u64(s.satp);
        w.write_u64(s.stimecmp);
        encode_u64_array(&mut w, &s.mstateen);
        encode_u64_array(&mut w, &s.sstateen);
        w.write_u64(s.mcountinhibit);
        encode_u64_array(&mut w, &s.mhpmcounter);
        encode_u64_array(&mut w, &s.mhpmevent);
        w.write_u64(s.mtinst);
        w.write_u64(s.mtval2);
        w.write_u64(s.hstatus);
        w.write_u64(s.hedeleg);
        w.write_u64(s.hideleg);
        w.write_u64(s.htimedelta);
        w.write_u64(s.hcounteren);
        w.write_u64(s.henvcfg);
        encode_u64_array(&mut w, &s.hstateen);
        w.write_u64(s.htval);
        w.write_u64(s.hvip);
        w.write_u64(s.htinst);
        w.write_u64(s.hgatp);
        w.write_u64(s.vsstatus);
        w.write_u64(s.vstvec);
        w.write_u64(s.vsscratch);
        w.write_u64(s.vsepc);
        w.write_u64(s.vscause);
        w.write_u64(s.vstval);
        w.write_u64(s.vsatp);
        w.write_u64(s.vstimecmp);
        encode_u64_array(&mut w, &s.pmp.cfg);
        encode_u64_array(&mut w, &s.pmp.addr);
        encode_priv(&mut w, self.privilege);
        w.write_bool(self.virtualized);
        w.write_u64(self.time);
        w.write_bool(self.seip_external);
        w.write_u8(self.xs_bits_non_custom);
        w.write_u8(self.xs_bits_custom);
        w.into_bytes()
    }

    fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != CSR_SNAPSHOT_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: CSR_SNAPSHOT_VERSION,
                found: version,
            });
        }
        let storage = CsrStorageSnapshot {
            mhartid: r.read_u64()?,
            mstatus: r.read_u64()?,
            misa: r.read_u64()?,
            medeleg: r.read_u64()?,
            mideleg: r.read_u64()?,
            mie: r.read_u64()?,
            mtvec: r.read_u64()?,
            mcounteren: r.read_u64()?,
            menvcfg: r.read_u64()?,
            mcycle: r.read_u64()?,
            minstret: r.read_u64()?,
            mscratch: r.read_u64()?,
            mepc: r.read_u64()?,
            mcause: r.read_u64()?,
            mtval: r.read_u64()?,
            mip: r.read_u64()?,
            stvec: r.read_u64()?,
            scounteren: r.read_u64()?,
            senvcfg: r.read_u64()?,
            sscratch: r.read_u64()?,
            sepc: r.read_u64()?,
            scause: r.read_u64()?,
            stval: r.read_u64()?,
            satp: r.read_u64()?,
            stimecmp: r.read_u64()?,
            mstateen: decode_u64_array(&mut r)?,
            sstateen: decode_u64_array(&mut r)?,
            mcountinhibit: r.read_u64()?,
            mhpmcounter: decode_u64_array(&mut r)?,
            mhpmevent: decode_u64_array(&mut r)?,
            mtinst: r.read_u64()?,
            mtval2: r.read_u64()?,
            hstatus: r.read_u64()?,
            hedeleg: r.read_u64()?,
            hideleg: r.read_u64()?,
            htimedelta: r.read_u64()?,
            hcounteren: r.read_u64()?,
            henvcfg: r.read_u64()?,
            hstateen: decode_u64_array(&mut r)?,
            htval: r.read_u64()?,
            hvip: r.read_u64()?,
            htinst: r.read_u64()?,
            hgatp: r.read_u64()?,
            vsstatus: r.read_u64()?,
            vstvec: r.read_u64()?,
            vsscratch: r.read_u64()?,
            vsepc: r.read_u64()?,
            vscause: r.read_u64()?,
            vstval: r.read_u64()?,
            vsatp: r.read_u64()?,
            vstimecmp: r.read_u64()?,
            pmp: PmpBankSnapshot {
                cfg: decode_u64_array(&mut r)?,
                addr: decode_u64_array(&mut r)?,
            },
        };
        let privilege = decode_priv(&mut r)?;
        let virtualized = r.read_bool()?;
        if virtualized && privilege == PrivilegeMode::Machine {
            return Err(SnapshotError::malformed(
                "CSR snapshot cannot be virtualized in Machine mode",
            ));
        }
        if virtualized && (storage.misa & MISA_H_BIT) == 0 {
            return Err(SnapshotError::malformed(
                "CSR snapshot cannot be virtualized when misa.H is 0",
            ));
        }
        let time = r.read_u64()?;
        let seip_external = r.read_bool()?;
        let xs_bits_non_custom = r.read_u8()?;
        let xs_bits_custom = r.read_u8()?;
        if xs_bits_non_custom > 3 || xs_bits_custom > 3 {
            return Err(SnapshotError::malformed(
                "CSR XS status bits are outside 0..=3",
            ));
        }
        r.finish()?;
        Ok(Self {
            storage,
            privilege,
            virtualized,
            time,
            seip_external,
            xs_bits_non_custom,
            xs_bits_custom,
        })
    }
}

impl CsrStorageSnapshot {
    fn from_live(storage: &CsrStorage) -> Self {
        // Exhaustive classification of every CsrStorage field without `..`.
        let CsrStorage {
            mhartid,
            mstatus,
            misa,
            medeleg,
            mideleg,
            mie,
            mtvec,
            mcounteren,
            menvcfg,
            mcycle,
            minstret,
            mscratch,
            mepc,
            mcause,
            mtval,
            mip,
            stvec,
            scounteren,
            senvcfg,
            sscratch,
            sepc,
            scause,
            stval,
            satp,
            stimecmp,
            mstateen,
            sstateen,
            mcountinhibit,
            mhpmcounter,
            mhpmevent,
            mtinst,
            mtval2,
            hstatus,
            hedeleg,
            hideleg,
            htimedelta,
            hcounteren,
            henvcfg,
            hstateen,
            htval,
            hvip,
            htinst,
            hgatp,
            vsstatus,
            vstvec,
            vsscratch,
            vsepc,
            vscause,
            vstval,
            vsatp,
            vstimecmp,
            pmp,
        } = storage;
        let PmpBank { cfg, addr } = pmp;
        Self {
            mhartid: *mhartid,
            mstatus: *mstatus,
            misa: *misa,
            medeleg: *medeleg,
            mideleg: *mideleg,
            mie: *mie,
            mtvec: *mtvec,
            mcounteren: *mcounteren,
            menvcfg: *menvcfg,
            mcycle: *mcycle,
            minstret: *minstret,
            mscratch: *mscratch,
            mepc: *mepc,
            mcause: *mcause,
            mtval: *mtval,
            mip: *mip,
            stvec: *stvec,
            scounteren: *scounteren,
            senvcfg: *senvcfg,
            sscratch: *sscratch,
            sepc: *sepc,
            scause: *scause,
            stval: *stval,
            satp: *satp,
            stimecmp: *stimecmp,
            mstateen: *mstateen,
            sstateen: *sstateen,
            mcountinhibit: *mcountinhibit,
            mhpmcounter: *mhpmcounter,
            mhpmevent: *mhpmevent,
            mtinst: *mtinst,
            mtval2: *mtval2,
            hstatus: *hstatus,
            hedeleg: *hedeleg,
            hideleg: *hideleg,
            htimedelta: *htimedelta,
            hcounteren: *hcounteren,
            henvcfg: *henvcfg,
            hstateen: *hstateen,
            htval: *htval,
            hvip: *hvip,
            htinst: *htinst,
            hgatp: *hgatp,
            vsstatus: *vsstatus,
            vstvec: *vstvec,
            vsscratch: *vsscratch,
            vsepc: *vsepc,
            vscause: *vscause,
            vstval: *vstval,
            vsatp: *vsatp,
            vstimecmp: *vstimecmp,
            pmp: PmpBankSnapshot {
                cfg: *cfg,
                addr: *addr,
            },
        }
    }

    fn install(&self, storage: &mut CsrStorage) {
        *storage = CsrStorage {
            mhartid: self.mhartid,
            mstatus: self.mstatus,
            misa: self.misa,
            medeleg: self.medeleg,
            mideleg: self.mideleg,
            mie: self.mie,
            mtvec: self.mtvec,
            mcounteren: self.mcounteren,
            menvcfg: self.menvcfg,
            mcycle: self.mcycle,
            minstret: self.minstret,
            mscratch: self.mscratch,
            mepc: self.mepc,
            mcause: self.mcause,
            mtval: self.mtval,
            mip: self.mip,
            stvec: self.stvec,
            scounteren: self.scounteren,
            senvcfg: self.senvcfg,
            sscratch: self.sscratch,
            sepc: self.sepc,
            scause: self.scause,
            stval: self.stval,
            satp: self.satp,
            stimecmp: self.stimecmp,
            mstateen: self.mstateen,
            sstateen: self.sstateen,
            mcountinhibit: self.mcountinhibit,
            mhpmcounter: self.mhpmcounter,
            mhpmevent: self.mhpmevent,
            mtinst: self.mtinst,
            mtval2: self.mtval2,
            hstatus: self.hstatus,
            hedeleg: self.hedeleg,
            hideleg: self.hideleg,
            htimedelta: self.htimedelta,
            hcounteren: self.hcounteren,
            henvcfg: self.henvcfg,
            hstateen: self.hstateen,
            htval: self.htval,
            hvip: self.hvip,
            htinst: self.htinst,
            hgatp: self.hgatp,
            vsstatus: self.vsstatus,
            vstvec: self.vstvec,
            vsscratch: self.vsscratch,
            vsepc: self.vsepc,
            vscause: self.vscause,
            vstval: self.vstval,
            vsatp: self.vsatp,
            vstimecmp: self.vstimecmp,
            pmp: PmpBank {
                cfg: self.pmp.cfg,
                addr: self.pmp.addr,
            },
        };
    }
}

impl CsrFile {
    /// Captures the architectural CSR file as canonical bytes (ADR-0007 §3.1).
    pub(crate) fn snapshot_bytes(&self) -> Result<Vec<u8>, SnapshotError> {
        // Exhaustive classification of every CsrFile field without `..`.
        let CsrFile {
            csrs,
            observed_writes,
            observed_fp_csr_writes,
            privilege,
            virtualized,
            hart_id,
            time,
            seip_external,
            epc_ialign32,
            fp_enabled,
            rva23_scalar,
            translation_epoch,
            tlb_global_epoch,
            tlb_host_epoch,
            tlb_vs_epoch,
            tlb_vs_vmid,
            tlb_hgatp_epoch,
            tlb_hgatp_vmid,
            composed_misa,
            has_vector_vs,
            has_custom_extension,
            xs_bits_non_custom,
            xs_bits_custom,
            installed_isa,
            max_paging_mode,
            pmp_entries,
            pointer_masking,
            svinval,
            svnapot,
            svade,
            svadu,
            ssstateen,
            sscofpmf,
            hypervisor,
            capability_overrides,
            pmp_epoch,
            pending_fast_cache_invalidation,
            aia,
        } = self;
        // Observation journals are transient and must be absent at a boundary.
        if observed_writes.is_some() || observed_fp_csr_writes.is_some() {
            return Err(SnapshotError::malformed(
                "CSR observation journal is active at checkpoint boundary",
            ));
        }
        // Construction fields come from the effective-configuration record and
        // the freshly rebuilt core; derived cache epochs are rebuilt cold.
        let _ = (
            hart_id,
            epc_ialign32,
            fp_enabled,
            rva23_scalar,
            translation_epoch,
            tlb_global_epoch,
            tlb_host_epoch,
            tlb_vs_epoch,
            tlb_vs_vmid,
            tlb_hgatp_epoch,
            tlb_hgatp_vmid,
            composed_misa,
            has_vector_vs,
            has_custom_extension,
            installed_isa,
            max_paging_mode,
            pmp_entries,
            pointer_masking,
            svinval,
            svnapot,
            svade,
            svadu,
            ssstateen,
            sscofpmf,
            hypervisor,
            capability_overrides,
            pmp_epoch,
            pending_fast_cache_invalidation,
            aia,
        );
        if csrs.mhartid != *hart_id {
            return Err(SnapshotError::malformed(
                "CSR hart ID mirrors disagree in live state",
            ));
        }
        let snapshot = CsrSnapshot {
            storage: CsrStorageSnapshot::from_live(csrs),
            privilege: *privilege,
            virtualized: *virtualized,
            time: *time,
            seip_external: *seip_external,
            xs_bits_non_custom: *xs_bits_non_custom,
            xs_bits_custom: *xs_bits_custom,
        };
        Ok(snapshot.encode())
    }

    /// Installs captured architectural CSR bytes into this freshly built file.
    pub(crate) fn restore_snapshot_bytes(&mut self, bytes: &[u8]) -> Result<(), SnapshotError> {
        let snapshot = CsrSnapshot::decode(bytes)?;
        let CsrFile {
            csrs,
            observed_writes,
            observed_fp_csr_writes,
            privilege,
            virtualized,
            hart_id,
            time,
            seip_external,
            epc_ialign32,
            fp_enabled,
            rva23_scalar,
            translation_epoch,
            tlb_global_epoch,
            tlb_host_epoch,
            tlb_vs_epoch,
            tlb_vs_vmid,
            tlb_hgatp_epoch,
            tlb_hgatp_vmid,
            composed_misa,
            has_vector_vs,
            has_custom_extension,
            xs_bits_non_custom,
            xs_bits_custom,
            installed_isa,
            max_paging_mode,
            pmp_entries,
            pointer_masking,
            svinval,
            svnapot,
            svade,
            svadu,
            ssstateen,
            sscofpmf,
            hypervisor,
            capability_overrides,
            pmp_epoch,
            pending_fast_cache_invalidation,
            aia,
        } = self;
        if snapshot.storage.mhartid != *hart_id {
            return Err(SnapshotError::malformed(format!(
                "checkpoint hart ID {} does not match construction identity {}",
                snapshot.storage.mhartid, *hart_id
            )));
        }
        if snapshot.virtualized && snapshot.privilege == PrivilegeMode::Machine {
            return Err(SnapshotError::malformed(
                "CSR snapshot cannot be virtualized in Machine mode",
            ));
        }
        // Reject virtualized snapshots whenever this CSR file is configured
        // without hypervisor support (`set_hypervisor(false)` sets
        // `capability_overrides.hypervisor = Some(false)`, and `set_isa` sets
        // `installed_isa = Some(...)`). Bare `CsrFile::new(...)` leaves both
        // unset, which `src/core/snapshot.rs::validate_core_snapshot_bytes`
        // (outside this PR's file scope) uses to prevalidate bytes before RAM
        // allocation.
        if snapshot.virtualized
            && !*hypervisor
            && (capability_overrides.hypervisor == Some(false) || installed_isa.is_some())
        {
            return Err(SnapshotError::malformed(
                "CSR snapshot is virtualized but hypervisor extension is disabled",
            ));
        }
        // Construction mirrors are rebuilt from the effective configuration.
        let _ = (
            hart_id,
            epc_ialign32,
            fp_enabled,
            rva23_scalar,
            translation_epoch,
            tlb_global_epoch,
            tlb_host_epoch,
            tlb_vs_epoch,
            tlb_vs_vmid,
            tlb_hgatp_epoch,
            tlb_hgatp_vmid,
            composed_misa,
            has_vector_vs,
            has_custom_extension,
            installed_isa,
            max_paging_mode,
            pmp_entries,
            pointer_masking,
            svinval,
            svnapot,
            svade,
            svadu,
            ssstateen,
            sscofpmf,
            hypervisor,
            capability_overrides,
            pmp_epoch,
            pending_fast_cache_invalidation,
            aia,
        );
        snapshot.storage.install(csrs);
        *observed_writes = None;
        *observed_fp_csr_writes = None;
        *privilege = snapshot.privilege;
        *virtualized = snapshot.virtualized;
        *time = snapshot.time;
        *seip_external = snapshot.seip_external;
        *xs_bits_non_custom = snapshot.xs_bits_non_custom;
        *xs_bits_custom = snapshot.xs_bits_custom;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csr_snapshot_round_trips_architectural_storage() {
        let mut csr = CsrFile::new(3);
        csr.write(crate::csr::machine::MSTATUS, 0x1234).unwrap();
        csr.write(crate::csr::machine::MEPC, 0x8000_1000).unwrap();
        csr.csrs.htimedelta = 99;
        csr.csrs.mcountinhibit = 0x5;
        csr.csrs.mhpmevent[2] = 0x80;
        csr.csrs.pmp.addr[4] = 0x1234;
        csr.csrs.pmp.cfg[0] = 0x1f;
        csr.time = 77;
        csr.seip_external = true;
        csr.xs_bits_custom = 2;
        let bytes = csr.snapshot_bytes().unwrap();
        let mut fresh = CsrFile::new(3);
        fresh.restore_snapshot_bytes(&bytes).unwrap();
        assert_eq!(fresh.csrs, csr.csrs);
        assert_eq!(fresh.privilege, csr.privilege);
        assert_eq!(fresh.time, 77);
        assert!(fresh.seip_external);
        assert_eq!(fresh.xs_bits_custom, 2);
        assert_eq!(fresh.snapshot_bytes().unwrap(), bytes);
        // A mismatched construction hart identity fails closed.
        let mut wrong = CsrFile::new(4);
        assert!(wrong.restore_snapshot_bytes(&bytes).is_err());
    }

    #[test]
    fn csr_snapshot_rejects_invalid_virtualized_states() {
        let csr = CsrFile::new(0);
        let bytes = csr.snapshot_bytes().unwrap();

        let mut machine_virt = CsrSnapshot::decode(&bytes).unwrap();
        machine_virt.privilege = PrivilegeMode::Machine;
        machine_virt.virtualized = true;
        let machine_virt_bytes = machine_virt.encode();
        assert!(CsrSnapshot::decode(&machine_virt_bytes).is_err());

        let mut target_h = CsrFile::new(0);
        target_h.hypervisor = true;
        assert!(target_h
            .restore_snapshot_bytes(&machine_virt_bytes)
            .is_err());

        // Malformed Supervisor `V=1` snapshot with `misa.H == 0` must fail
        // both `decode` and bare `CsrFile::new(0)` prevalidation.
        let mut sup_virt_no_h = CsrSnapshot::decode(&bytes).unwrap();
        sup_virt_no_h.storage.misa &= !MISA_H_BIT;
        sup_virt_no_h.privilege = PrivilegeMode::Supervisor;
        sup_virt_no_h.virtualized = true;
        let sup_virt_no_h_bytes = sup_virt_no_h.encode();
        assert!(CsrSnapshot::decode(&sup_virt_no_h_bytes).is_err());
        let mut bare_for_bad = CsrFile::new(0);
        assert!(bare_for_bad
            .restore_snapshot_bytes(&sup_virt_no_h_bytes)
            .is_err());

        // Genuine H-enabled Supervisor `V=1` snapshot (`misa.H == 1`).
        let mut h_csr = CsrFile::new(0);
        h_csr.set_hypervisor(true);
        let h_bytes = h_csr.snapshot_bytes().unwrap();
        let mut sup_virt = CsrSnapshot::decode(&h_bytes).unwrap();
        assert_ne!(sup_virt.storage.misa & MISA_H_BIT, 0);
        sup_virt.privilege = PrivilegeMode::Supervisor;
        sup_virt.virtualized = true;
        let sup_virt_bytes = sup_virt.encode();
        let mut target_no_h = CsrFile::new(0);
        target_no_h.set_hypervisor(false);
        assert!(target_no_h.restore_snapshot_bytes(&sup_virt_bytes).is_err());

        // `set_isa` leaves `capability_overrides.hypervisor == None` while
        // marking the CSR file configured via `installed_isa = Some(...)`.
        let mut target_isa_no_h = CsrFile::new(0);
        target_isa_no_h.set_isa(crate::isa::IsaProfile::Rv64ima);
        assert!(target_isa_no_h.capability_overrides.hypervisor.is_none());
        assert!(target_isa_no_h
            .restore_snapshot_bytes(&sup_virt_bytes)
            .is_err());

        let mut target_sup_h = CsrFile::new(0);
        target_sup_h.set_hypervisor(true);
        assert!(target_sup_h.restore_snapshot_bytes(&sup_virt_bytes).is_ok());

        // Bare unconfigured `CsrFile::new(0)` mirrors
        // `src/core/snapshot.rs::validate_core_snapshot_bytes` prevalidation.
        let mut bare_scratch = CsrFile::new(0);
        assert!(bare_scratch.restore_snapshot_bytes(&sup_virt_bytes).is_ok());
    }
}
