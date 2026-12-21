//! Canonical snapshot of CLINT architectural/platform state.

use super::Clint;
use crate::snapshot::{SnapshotError, SnapshotReader, SnapshotWriter};
use std::sync::atomic::Ordering;

pub(crate) const CLINT_SNAPSHOT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClintSnapshot {
    pub(crate) mtime: u64,
    pub(crate) mtimecmp: Vec<u64>,
    pub(crate) msip: Vec<u32>,
    pub(crate) timer_interrupt_pending: Vec<bool>,
    pub(crate) software_interrupt_pending: Vec<bool>,
}

impl ClintSnapshot {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut w = SnapshotWriter::new();
        w.write_u32(CLINT_SNAPSHOT_SCHEMA_VERSION);
        w.write_u32(self.mtimecmp.len() as u32);
        w.write_u64(self.mtime);
        for &value in &self.mtimecmp {
            w.write_u64(value);
        }
        for &value in &self.msip {
            w.write_u32(value);
        }
        for &value in &self.timer_interrupt_pending {
            w.write_bool(value);
        }
        for &value in &self.software_interrupt_pending {
            w.write_bool(value);
        }
        w.into_bytes()
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != CLINT_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: CLINT_SNAPSHOT_SCHEMA_VERSION,
                found: version,
            });
        }
        let num_harts = r.read_u32()? as usize;
        if num_harts == 0 || num_harts > crate::memory::MAX_SMP_HARTS {
            return Err(SnapshotError::malformed(format!(
                "CLINT snapshot hart count {num_harts} is outside 1..={}",
                crate::memory::MAX_SMP_HARTS
            )));
        }
        let mtime = r.read_u64()?;
        let mut mtimecmp = Vec::with_capacity(num_harts);
        for _ in 0..num_harts {
            mtimecmp.push(r.read_u64()?);
        }
        let mut msip = Vec::with_capacity(num_harts);
        for _ in 0..num_harts {
            let msip_value = r.read_u32()?;
            if msip_value & !1 != 0 {
                return Err(SnapshotError::malformed(format!(
                    "CLINT msip value {msip_value:#x} has reserved bits set"
                )));
            }
            msip.push(msip_value);
        }
        let mut timer_interrupt_pending = Vec::with_capacity(num_harts);
        for _ in 0..num_harts {
            timer_interrupt_pending.push(r.read_bool()?);
        }
        let mut software_interrupt_pending = Vec::with_capacity(num_harts);
        for _ in 0..num_harts {
            software_interrupt_pending.push(r.read_bool()?);
        }
        r.finish()?;
        Ok(Self {
            mtime,
            mtimecmp,
            msip,
            timer_interrupt_pending,
            software_interrupt_pending,
        })
    }
}

impl Clint {
    pub(crate) fn snapshot_state(&self) -> ClintSnapshot {
        // Exhaustive classification of every Clint field without `..`.
        let Clint {
            base_addr,
            num_harts,
            mtime,
            mtimecmp,
            msip,
            timer_interrupt_pending,
            software_interrupt_pending,
            timer_interrupt_cb,
            software_interrupt_cb,
            clock_freq,
        } = self;
        let _ = (
            base_addr,
            num_harts,
            timer_interrupt_cb,
            software_interrupt_cb,
            clock_freq,
        );
        ClintSnapshot {
            mtime: mtime.load(Ordering::Relaxed),
            mtimecmp: mtimecmp.clone(),
            msip: msip.clone(),
            timer_interrupt_pending: timer_interrupt_pending.clone(),
            software_interrupt_pending: software_interrupt_pending.clone(),
        }
    }

    pub(crate) fn restore_state(&mut self, snapshot: &ClintSnapshot) -> Result<(), SnapshotError> {
        let num_harts = self.num_harts as usize;
        if snapshot.mtimecmp.len() != num_harts
            || snapshot.msip.len() != num_harts
            || snapshot.timer_interrupt_pending.len() != num_harts
            || snapshot.software_interrupt_pending.len() != num_harts
        {
            return Err(SnapshotError::malformed(
                "CLINT snapshot vector length does not match configured hart count",
            ));
        }
        let Clint {
            base_addr: _,
            num_harts: _,
            mtime,
            mtimecmp,
            msip,
            timer_interrupt_pending,
            software_interrupt_pending,
            timer_interrupt_cb: _,
            software_interrupt_cb: _,
            clock_freq: _,
        } = self;
        mtime.store(snapshot.mtime, Ordering::Relaxed);
        mtimecmp.clone_from(&snapshot.mtimecmp);
        msip.clone_from(&snapshot.msip);
        timer_interrupt_pending.clone_from(&snapshot.timer_interrupt_pending);
        software_interrupt_pending.clone_from(&snapshot.software_interrupt_pending);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clint_snapshot_round_trips_mtime_compare_msip_and_pending() {
        let mut clint = Clint::new(0x0200_0000, 4, 0);
        clint.write_mtime(1234);
        clint.write_mtimecmp(1, 999);
        clint.write_msip(2, 1);
        let snapshot = clint.snapshot_state();
        let encoded = snapshot.encode();
        let decoded = ClintSnapshot::decode(&encoded).unwrap();
        assert_eq!(decoded, snapshot);

        let mut fresh = Clint::new(0x0200_0000, 4, 0);
        fresh.restore_state(&decoded).unwrap();
        assert_eq!(fresh.snapshot_state(), snapshot);
        assert_eq!(fresh.read_mtime(), 1234);
        assert_eq!(fresh.read_mtimecmp(1), Some(999));
        assert_eq!(fresh.read_msip(2), Some(1));
        assert!(fresh.is_timer_interrupt_pending(1));
        assert!(fresh.is_software_interrupt_pending(2));

        let mut bad = encoded.clone();
        bad[0] = 2;
        assert!(matches!(
            ClintSnapshot::decode(&bad),
            Err(SnapshotError::UnsupportedVersion { .. })
        ));
        let mut wrong_shape = Clint::new(0x0200_0000, 2, 0);
        assert!(wrong_shape.restore_state(&decoded).is_err());
    }
}
