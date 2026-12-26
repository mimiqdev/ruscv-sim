//! Canonical snapshot of the VirtIO-MMIO block device, including full disk bytes.

use super::{validate_disk_len, VirtioBlkStorage, VirtioMmioBlk, QUEUE_NUM_MAX, SECTOR_SIZE};
use crate::snapshot::{
    decode_zero_elided_pages, encode_zero_elided_pages, SnapshotError, SnapshotReader,
    SnapshotWriter, SNAPSHOT_PAGE_SIZE,
};
#[cfg(not(unix))]
use std::io::{Read, Seek, SeekFrom};

pub(crate) const VIRTIO_BLK_SNAPSHOT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VirtioBlkSnapshot {
    pub(crate) disk: Vec<u8>,
    pub(crate) read_only: bool,
    pub(crate) device_features_sel: u32,
    pub(crate) driver_features_sel: u32,
    pub(crate) driver_features: u64,
    pub(crate) features_accepted: bool,
    pub(crate) queue_sel: u32,
    pub(crate) queue_num: u32,
    pub(crate) queue_ready: bool,
    pub(crate) queue_desc: u64,
    pub(crate) queue_driver: u64,
    pub(crate) queue_device: u64,
    pub(crate) last_avail_idx: u16,
    pub(crate) used_idx: u16,
    pub(crate) status: u32,
    pub(crate) interrupt_status: u32,
}

fn validate_queue_config(queue_num: u32, queue_ready: bool) -> Result<(), SnapshotError> {
    if queue_num != 0 && (queue_num > QUEUE_NUM_MAX || !queue_num.is_power_of_two()) {
        return Err(SnapshotError::malformed(format!(
            "VirtIO queue_num {queue_num} is invalid"
        )));
    }
    if queue_ready && queue_num == 0 {
        return Err(SnapshotError::malformed(
            "VirtIO queue_ready cannot be true when queue_num is 0",
        ));
    }
    Ok(())
}

impl VirtioBlkSnapshot {
    pub(crate) fn disk_bytes(&self) -> &[u8] {
        &self.disk
    }

    pub(crate) fn read_only(&self) -> bool {
        self.read_only
    }

    pub(crate) fn capacity_sectors(&self) -> u64 {
        self.disk.len() as u64 / SECTOR_SIZE as u64
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut w = SnapshotWriter::new();
        w.write_u32(VIRTIO_BLK_SNAPSHOT_SCHEMA_VERSION);
        w.write_u64(self.disk.len() as u64);
        let page_image = encode_zero_elided_pages(&self.disk, SNAPSHOT_PAGE_SIZE);
        w.write_len_prefixed(&page_image);
        w.write_bool(self.read_only);
        w.write_u32(self.device_features_sel);
        w.write_u32(self.driver_features_sel);
        w.write_u64(self.driver_features);
        w.write_bool(self.features_accepted);
        w.write_u32(self.queue_sel);
        w.write_u32(self.queue_num);
        w.write_bool(self.queue_ready);
        w.write_u64(self.queue_desc);
        w.write_u64(self.queue_driver);
        w.write_u64(self.queue_device);
        w.write_u16(self.last_avail_idx);
        w.write_u16(self.used_idx);
        w.write_u32(self.status);
        w.write_u32(self.interrupt_status);
        w.into_bytes()
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != VIRTIO_BLK_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: VIRTIO_BLK_SNAPSHOT_SCHEMA_VERSION,
                found: version,
            });
        }
        let disk_len = usize::try_from(r.read_u64()?)
            .map_err(|_| SnapshotError::malformed("VirtIO disk length exceeds usize"))?;
        validate_disk_len(disk_len as u64).map_err(SnapshotError::malformed)?;
        let page_image = r.read_len_prefixed()?;
        let disk = decode_zero_elided_pages(page_image, SNAPSHOT_PAGE_SIZE, disk_len)?;
        let read_only = r.read_bool()?;
        let device_features_sel = r.read_u32()?;
        let driver_features_sel = r.read_u32()?;
        let driver_features = r.read_u64()?;
        let features_accepted = r.read_bool()?;
        let queue_sel = r.read_u32()?;
        let queue_num = r.read_u32()?;
        let queue_ready = r.read_bool()?;
        validate_queue_config(queue_num, queue_ready)?;
        let queue_desc = r.read_u64()?;
        let queue_driver = r.read_u64()?;
        let queue_device = r.read_u64()?;
        let last_avail_idx = r.read_u16()?;
        let used_idx = r.read_u16()?;
        let status = r.read_u32()?;
        let interrupt_status = r.read_u32()?;
        r.finish()?;
        Ok(Self {
            disk,
            read_only,
            device_features_sel,
            driver_features_sel,
            driver_features,
            features_accepted,
            queue_sel,
            queue_num,
            queue_ready,
            queue_desc,
            queue_driver,
            queue_device,
            last_avail_idx,
            used_idx,
            status,
            interrupt_status,
        })
    }
}

fn snapshot_disk_bytes(storage: &VirtioBlkStorage) -> Result<Vec<u8>, SnapshotError> {
    match storage {
        VirtioBlkStorage::Memory(bytes) => Ok(bytes.clone()),
        VirtioBlkStorage::File { file, len } => {
            let len = usize::try_from(*len)
                .map_err(|_| SnapshotError::malformed("VirtIO file disk length exceeds usize"))?;
            let mut out = vec![0u8; len];
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileExt;
                file.read_exact_at(&mut out, 0).map_err(|error| {
                    SnapshotError::malformed(format!(
                        "failed to read VirtIO disk file for snapshot: {error}"
                    ))
                })?;
            }
            #[cfg(not(unix))]
            {
                let mut clone = file.try_clone().map_err(|error| {
                    SnapshotError::malformed(format!(
                        "failed to clone VirtIO disk file for snapshot: {error}"
                    ))
                })?;
                clone.seek(SeekFrom::Start(0)).map_err(|error| {
                    SnapshotError::malformed(format!(
                        "failed to seek VirtIO disk file for snapshot: {error}"
                    ))
                })?;
                clone.read_exact(&mut out).map_err(|error| {
                    SnapshotError::malformed(format!(
                        "failed to read VirtIO disk file for snapshot: {error}"
                    ))
                })?;
            }
            Ok(out)
        }
        #[cfg(test)]
        VirtioBlkStorage::Mock(_) => Err(SnapshotError::malformed(
            "VirtIO mock block backend cannot be checkpointed",
        )),
    }
}

impl VirtioMmioBlk {
    pub(crate) fn snapshot_state(&self) -> Result<VirtioBlkSnapshot, SnapshotError> {
        // Exhaustive classification of every VirtioMmioBlk field without `..`.
        let VirtioMmioBlk {
            storage,
            read_only,
            device_features_sel,
            driver_features_sel,
            driver_features,
            features_accepted,
            queue_sel,
            queue_num,
            queue_ready,
            queue_desc,
            queue_driver,
            queue_device,
            last_avail_idx,
            used_idx,
            status,
            interrupt_status,
        } = self;
        let disk = snapshot_disk_bytes(storage)?;
        validate_disk_len(disk.len() as u64).map_err(SnapshotError::malformed)?;
        Ok(VirtioBlkSnapshot {
            disk,
            read_only: *read_only,
            device_features_sel: *device_features_sel,
            driver_features_sel: *driver_features_sel,
            driver_features: *driver_features,
            features_accepted: *features_accepted,
            queue_sel: *queue_sel,
            queue_num: *queue_num,
            queue_ready: *queue_ready,
            queue_desc: *queue_desc,
            queue_driver: *queue_driver,
            queue_device: *queue_device,
            last_avail_idx: *last_avail_idx,
            used_idx: *used_idx,
            status: *status,
            interrupt_status: *interrupt_status,
        })
    }

    pub(crate) fn restore_state(
        &mut self,
        snapshot: &VirtioBlkSnapshot,
    ) -> Result<(), SnapshotError> {
        validate_disk_len(snapshot.disk.len() as u64).map_err(SnapshotError::malformed)?;
        if snapshot.read_only != self.read_only {
            return Err(SnapshotError::malformed(format!(
                "VirtIO read_only policy {} conflicts with configured policy {}",
                snapshot.read_only, self.read_only
            )));
        }
        if snapshot.disk.len() as u64 != self.storage.len() {
            return Err(SnapshotError::malformed(format!(
                "VirtIO disk length {} conflicts with configured capacity {}",
                snapshot.disk.len(),
                self.storage.len()
            )));
        }
        validate_queue_config(snapshot.queue_num, snapshot.queue_ready)?;
        let VirtioMmioBlk {
            storage,
            read_only: _,
            device_features_sel,
            driver_features_sel,
            driver_features,
            features_accepted,
            queue_sel,
            queue_num,
            queue_ready,
            queue_desc,
            queue_driver,
            queue_device,
            last_avail_idx,
            used_idx,
            status,
            interrupt_status,
        } = self;
        *storage = VirtioBlkStorage::from_memory(snapshot.disk.clone())
            .map_err(SnapshotError::malformed)?;
        *device_features_sel = snapshot.device_features_sel;
        *driver_features_sel = snapshot.driver_features_sel;
        *driver_features = snapshot.driver_features;
        *features_accepted = snapshot.features_accepted;
        *queue_sel = snapshot.queue_sel;
        *queue_num = snapshot.queue_num;
        *queue_ready = snapshot.queue_ready;
        *queue_desc = snapshot.queue_desc;
        *queue_driver = snapshot.queue_driver;
        *queue_device = snapshot.queue_device;
        *last_avail_idx = snapshot.last_avail_idx;
        *used_idx = snapshot.used_idx;
        *status = snapshot.status;
        *interrupt_status = snapshot.interrupt_status;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peripherals::virtio_blk::{feature_bits, irq_bits, reg_offset, status_bits};

    #[test]
    fn virtio_snapshot_round_trips_disk_policy_registers_and_cursors() {
        let disk = vec![0u8; 4096 * 2];
        let mut dev = VirtioMmioBlk::from_memory(disk.clone(), true).unwrap();
        dev.device_features_sel = 1;
        dev.driver_features_sel = 1;
        dev.driver_features = feature_bits::VIRTIO_F_VERSION_1;
        dev.features_accepted = true;
        dev.queue_sel = 0;
        dev.queue_num = 16;
        dev.queue_ready = true;
        dev.queue_desc = 0x8000_1000;
        dev.queue_driver = 0x8000_2000;
        dev.queue_device = 0x8000_3000;
        dev.last_avail_idx = 3;
        dev.used_idx = 2;
        dev.status = status_bits::DRIVER_OK;
        dev.interrupt_status = irq_bits::USED_BUFFER_NOTIFICATION;
        let snapshot = dev.snapshot_state().unwrap();
        let encoded = snapshot.encode();
        let decoded = VirtioBlkSnapshot::decode(&encoded).unwrap();
        assert_eq!(decoded, snapshot);
        assert_eq!(decoded.disk_bytes(), &disk[..]);
        assert!(decoded.read_only());

        let mut fresh = VirtioMmioBlk::from_memory(disk, true).unwrap();
        fresh.restore_state(&snapshot).unwrap();
        assert_eq!(fresh.snapshot_state().unwrap(), snapshot);
        assert_eq!(
            fresh.read_control_u32(reg_offset::STATUS),
            status_bits::DRIVER_OK
        );
        assert_eq!(fresh.read_control_u32(reg_offset::QUEUE_READY), 1);
        assert_eq!(fresh.read_control_u32(reg_offset::INTERRUPT_STATUS), 1);

        let mut wrong_policy = VirtioMmioBlk::from_memory(vec![0u8; 4096], false).unwrap();
        assert!(wrong_policy.restore_state(&snapshot).is_err());
    }
}
