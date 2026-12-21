//! VirtIO 1.2 modern MMIO (`version = 2`) block device (`virtio-blk`).
//!
//! Implements the OASIS VirtIO 1.2 §4.2 (Virtio Over MMIO) and §5.2 (Block Device)
//! specification for a single split virtqueue (queue 0):
//! - Modern MMIO control registers (`0x000..0x0FF`, 32-bit aligned)
//! - Device-specific `virtio_blk_config` (`0x100..0x1FF`, byte/half/word/dword readable)
//! - Synchronous split-virtqueue DMA on `QueueNotify` through [`VirtioDma`]
//! - Requests: `VIRTIO_BLK_T_IN` (`0`), `VIRTIO_BLK_T_OUT` (`1`),
//!   `VIRTIO_BLK_T_FLUSH` (`4`), and `VIRTIO_BLK_T_GET_ID` (`8`)
//! - In-memory and host-file backing stores with 512-byte sector granularity

use crate::memory::MemoryError;

mod snapshot;
pub(crate) use snapshot::{VirtioBlkSnapshot, VIRTIO_BLK_SNAPSHOT_SCHEMA_VERSION};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Sector size in bytes (512 B).
pub const SECTOR_SIZE: usize = 512;

/// VirtIO-MMIO magic value (`"virt"` little-endian).
pub const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976;
/// Modern VirtIO-MMIO transport version.
pub const VIRTIO_MMIO_VERSION: u32 = 2;
/// VirtIO block device ID (VirtIO 1.2 §5).
pub const VIRTIO_DEVICE_ID_BLK: u32 = 2;
/// Vendor ID (`"RSCV"`).
pub const VIRTIO_VENDOR_ID: u32 = 0x5253_4356;
/// Maximum split-virtqueue depth supported by queue 0.
pub const QUEUE_NUM_MAX: u32 = 128;
/// Default MMIO aperture size (4 KiB).
pub const VIRTIO_MMIO_SIZE: usize = 0x1000;
/// Maximum host bounce buffer size per DMA/disk streaming chunk (64 KiB, multiple of 512 B).
pub(crate) const DMA_CHUNK_BYTES: usize = 64 * 1024;

/// VirtIO-MMIO register byte offsets (VirtIO 1.2 §4.2.2).
pub mod reg_offset {
    pub const MAGIC_VALUE: u64 = 0x000;
    pub const VERSION: u64 = 0x004;
    pub const DEVICE_ID: u64 = 0x008;
    pub const VENDOR_ID: u64 = 0x00C;
    pub const DEVICE_FEATURES: u64 = 0x010;
    pub const DEVICE_FEATURES_SEL: u64 = 0x014;
    pub const DRIVER_FEATURES: u64 = 0x020;
    pub const DRIVER_FEATURES_SEL: u64 = 0x024;
    pub const QUEUE_SEL: u64 = 0x030;
    pub const QUEUE_NUM_MAX: u64 = 0x034;
    pub const QUEUE_NUM: u64 = 0x038;
    pub const QUEUE_READY: u64 = 0x044;
    pub const QUEUE_NOTIFY: u64 = 0x050;
    pub const INTERRUPT_STATUS: u64 = 0x060;
    pub const INTERRUPT_ACK: u64 = 0x064;
    pub const STATUS: u64 = 0x070;
    pub const QUEUE_DESC_LOW: u64 = 0x080;
    pub const QUEUE_DESC_HIGH: u64 = 0x084;
    pub const QUEUE_DRIVER_LOW: u64 = 0x090;
    pub const QUEUE_DRIVER_HIGH: u64 = 0x094;
    pub const QUEUE_DEVICE_LOW: u64 = 0x0A0;
    pub const QUEUE_DEVICE_HIGH: u64 = 0x0A4;
    pub const SHM_SEL: u64 = 0x0AC;
    pub const SHM_LEN_LOW: u64 = 0x0B0;
    pub const SHM_LEN_HIGH: u64 = 0x0B4;
    pub const SHM_BASE_LOW: u64 = 0x0B8;
    pub const SHM_BASE_HIGH: u64 = 0x0BC;
    pub const CONFIG_GENERATION: u64 = 0x0FC;
    pub const CONFIG_BASE: u64 = 0x100;
    pub const CONFIG_END: u64 = 0x200;
}

/// VirtIO device status bits (VirtIO 1.2 §2.1).
pub mod status_bits {
    pub const ACKNOWLEDGE: u32 = 1 << 0;
    pub const DRIVER: u32 = 1 << 1;
    pub const DRIVER_OK: u32 = 1 << 2;
    pub const FEATURES_OK: u32 = 1 << 3;
    pub const DEVICE_NEEDS_RESET: u32 = 1 << 6;
    pub const FAILED: u32 = 1 << 7;
}

/// VirtIO feature bits (VirtIO 1.2 §5.2.3 & §6).
pub mod feature_bits {
    /// Device is read-only.
    pub const VIRTIO_BLK_F_RO: u64 = 1 << 5;
    /// Block size (`blk_size`) is valid in config space.
    pub const VIRTIO_BLK_F_BLK_SIZE: u64 = 1 << 6;
    /// Cache flush command (`VIRTIO_BLK_T_FLUSH`) is supported.
    pub const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;
    /// Mandatory VirtIO 1.0+ modern device feature bit.
    pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
}

/// VirtIO-MMIO interrupt status bits (VirtIO 1.2 §4.2.2).
pub mod irq_bits {
    pub const USED_BUFFER_NOTIFICATION: u32 = 1 << 0;
    pub const CONFIG_CHANGE_NOTIFICATION: u32 = 1 << 1;
}

/// Split-virtqueue descriptor flags (VirtIO 1.2 §2.7.5).
pub mod desc_flags {
    pub const NEXT: u16 = 1 << 0;
    pub const WRITE: u16 = 1 << 1;
    pub const INDIRECT: u16 = 1 << 2;
}

/// `virtio-blk` request types (VirtIO 1.2 §5.2.6).
pub mod req_type {
    pub const IN: u32 = 0;
    pub const OUT: u32 = 1;
    pub const FLUSH: u32 = 4;
    pub const GET_ID: u32 = 8;
}

/// `virtio-blk` completion status bytes (VirtIO 1.2 §5.2.6).
pub mod req_status {
    pub const OK: u8 = 0;
    pub const IOERR: u8 = 1;
    pub const UNSUPP: u8 = 2;
}

/// Device ID string returned by `VIRTIO_BLK_T_GET_ID` (max 20 bytes, NUL-padded).
const DEVICE_SERIAL_ID: &[u8; 20] = b"ruscv-virtio-blk0\0\0\0";

/// Guest-RAM DMA callback interface used by [`VirtioMmioBlk`] during `QueueNotify`.
pub trait VirtioDma {
    /// Reads `len` bytes from guest physical address `paddr`.
    fn read_guest(&self, paddr: u64, len: usize) -> Result<Vec<u8>, MemoryError>;
    /// Writes `bytes` to guest physical address `paddr`.
    fn write_guest(&self, paddr: u64, bytes: &[u8]) -> Result<(), MemoryError>;
    /// Validates that `[paddr, paddr + len)` is readable before any disk write side effect.
    ///
    /// Implementations with O(1) guest-RAM bounds knowledge (such as native RAM) may
    /// override this to avoid probing the range in bounded chunks.
    fn check_readable(&self, paddr: u64, len: usize) -> Result<(), MemoryError> {
        let mut cur = paddr;
        let mut rem = len;
        while rem > 0 {
            let chunk = rem.min(DMA_CHUNK_BYTES);
            let bytes = self.read_guest(cur, chunk)?;
            if bytes.len() != chunk {
                return Err(MemoryError::InvalidAddress(cur));
            }
            cur = cur
                .checked_add(chunk as u64)
                .ok_or(MemoryError::InvalidAddress(cur))?;
            rem -= chunk;
        }
        Ok(())
    }

    /// Validates that `[paddr, paddr + len)` is writable before committing disk mutations
    /// whose completion status must be delivered back to the guest.
    ///
    /// Probes actual write acceptance by reading and writing back the existing bytes in
    /// bounded chunks so a readable-but-unwritable target fails before any disk mutation.
    fn check_writable(&self, paddr: u64, len: usize) -> Result<(), MemoryError> {
        let mut cur = paddr;
        let mut rem = len;
        while rem > 0 {
            let chunk = rem.min(DMA_CHUNK_BYTES);
            let orig = self.read_guest(cur, chunk)?;
            if orig.len() != chunk {
                return Err(MemoryError::InvalidAddress(cur));
            }
            self.write_guest(cur, &orig)?;
            cur = cur
                .checked_add(chunk as u64)
                .ok_or(MemoryError::InvalidAddress(cur))?;
            rem -= chunk;
        }
        Ok(())
    }
}

#[cfg(test)]
trait MockBlockBackend: std::fmt::Debug + Send + Sync {
    fn len(&self) -> u64;
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), std::io::Error>;
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), std::io::Error>;
    fn flush(&mut self) -> Result<(), std::io::Error>;
}

/// Backing storage for [`VirtioMmioBlk`].
#[derive(Debug)]
enum VirtioBlkStorage {
    Memory(Vec<u8>),
    File {
        file: File,
        len: u64,
    },
    #[cfg(test)]
    Mock(Box<dyn MockBlockBackend>),
}

impl VirtioBlkStorage {
    fn from_memory(bytes: Vec<u8>) -> Result<Self, String> {
        validate_disk_len(bytes.len() as u64)?;
        Ok(Self::Memory(bytes))
    }

    fn from_file(path: &Path, read_only: bool) -> Result<Self, String> {
        let mut opts = OpenOptions::new();
        opts.read(true).write(!read_only);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Always open with O_NONBLOCK on Unix so opening a FIFO read-only with no
            // writer returns immediately before the opened-descriptor metadata check.
            opts.custom_flags(libc::O_NONBLOCK);
        }
        let file = opts
            .open(path)
            .map_err(|err| format!("failed to open virtio-blk disk '{}': {err}", path.display()))?;
        let meta = file
            .metadata()
            .map_err(|err| format!("failed to stat virtio-blk disk '{}': {err}", path.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "virtio-blk disk '{}' is not a regular file",
                path.display()
            ));
        }
        let len = meta.len();
        validate_disk_len(len)?;
        Ok(Self::File { file, len })
    }

    fn len(&self) -> u64 {
        match self {
            Self::Memory(buf) => buf.len() as u64,
            Self::File { len, .. } => *len,
            #[cfg(test)]
            Self::Mock(backend) => backend.len(),
        }
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), std::io::Error> {
        match self {
            Self::Memory(data) => {
                let start = offset as usize;
                let end = start + buf.len();
                buf.copy_from_slice(&data[start..end]);
                Ok(())
            }
            Self::File { file, .. } => {
                file.seek(SeekFrom::Start(offset))?;
                file.read_exact(buf)
            }
            #[cfg(test)]
            Self::Mock(backend) => backend.read_at(offset, buf),
        }
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), std::io::Error> {
        match self {
            Self::Memory(data) => {
                let start = offset as usize;
                let end = start + buf.len();
                data[start..end].copy_from_slice(buf);
                Ok(())
            }
            Self::File { file, .. } => {
                file.seek(SeekFrom::Start(offset))?;
                file.write_all(buf)
            }
            #[cfg(test)]
            Self::Mock(backend) => backend.write_at(offset, buf),
        }
    }

    fn flush(&mut self) -> Result<(), std::io::Error> {
        match self {
            Self::Memory(_) => Ok(()),
            Self::File { file, .. } => file.sync_data(),
            #[cfg(test)]
            Self::Mock(backend) => backend.flush(),
        }
    }
}

/// Validates that a backing disk image is non-empty and a multiple of 512 bytes.
pub fn validate_disk_len(len: u64) -> Result<(), String> {
    if len == 0 {
        return Err("virtio-blk disk image must not be empty".to_string());
    }
    if !len.is_multiple_of(SECTOR_SIZE as u64) {
        return Err(format!(
            "virtio-blk disk image size ({len} bytes) must be a multiple of {SECTOR_SIZE} bytes"
        ));
    }
    Ok(())
}

/// VirtIO 1.2 modern MMIO block device (`virtio-blk`).
#[derive(Debug)]
pub struct VirtioMmioBlk {
    storage: VirtioBlkStorage,
    read_only: bool,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    features_accepted: bool,
    queue_sel: u32,
    queue_num: u32,
    queue_ready: bool,
    queue_desc: u64,
    queue_driver: u64,
    queue_device: u64,
    last_avail_idx: u16,
    used_idx: u16,
    status: u32,
    interrupt_status: u32,
}

impl VirtioMmioBlk {
    /// Constructs an in-memory `virtio-blk` device from `bytes`.
    pub fn from_memory(bytes: Vec<u8>, read_only: bool) -> Result<Self, String> {
        let storage = VirtioBlkStorage::from_memory(bytes)?;
        Ok(Self::from_storage(storage, read_only))
    }

    /// Constructs a host-file-backed `virtio-blk` device from `path`.
    pub fn from_file(path: &Path, read_only: bool) -> Result<Self, String> {
        let storage = VirtioBlkStorage::from_file(path, read_only)?;
        Ok(Self::from_storage(storage, read_only))
    }

    #[cfg(test)]
    fn from_mock(backend: Box<dyn MockBlockBackend>, read_only: bool) -> Result<Self, String> {
        validate_disk_len(backend.len())?;
        Ok(Self::from_storage(
            VirtioBlkStorage::Mock(backend),
            read_only,
        ))
    }

    fn from_storage(storage: VirtioBlkStorage, read_only: bool) -> Self {
        Self {
            storage,
            read_only,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            features_accepted: false,
            queue_sel: 0,
            queue_num: 0,
            queue_ready: false,
            queue_desc: 0,
            queue_driver: 0,
            queue_device: 0,
            last_avail_idx: 0,
            used_idx: 0,
            status: 0,
            interrupt_status: 0,
        }
    }

    /// Resets MMIO transport and virtqueue state while retaining backing storage.
    pub fn reset(&mut self) {
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.features_accepted = false;
        self.queue_sel = 0;
        self.queue_num = 0;
        self.queue_ready = false;
        self.queue_desc = 0;
        self.queue_driver = 0;
        self.queue_device = 0;
        self.last_avail_idx = 0;
        self.used_idx = 0;
        self.status = 0;
        self.interrupt_status = 0;
    }

    /// Transitions the device into `DEVICE_NEEDS_RESET` per VirtIO 1.2 §2.1.2.
    ///
    /// If `DRIVER_OK` is set, asserts `CONFIG_CHANGE_NOTIFICATION` independently
    /// of `VIRTQ_AVAIL_F_NO_INTERRUPT` so the driver can observe the failure.
    fn enter_needs_reset(&mut self) {
        let driver_ok = (self.status & status_bits::DRIVER_OK) != 0;
        self.status |= status_bits::DEVICE_NEEDS_RESET;
        if driver_ok {
            self.interrupt_status |= irq_bits::CONFIG_CHANGE_NOTIFICATION;
        }
    }

    /// Returns whether the level-sensitive VirtIO interrupt line is asserted.
    pub fn interrupt_pending(&self) -> bool {
        self.interrupt_status != 0
    }

    /// Returns total disk capacity in 512-byte sectors.
    pub fn capacity_sectors(&self) -> u64 {
        self.storage.len() / (SECTOR_SIZE as u64)
    }

    /// Returns advertised 64-bit device feature mask.
    pub fn device_features(&self) -> u64 {
        let mut features = feature_bits::VIRTIO_F_VERSION_1
            | feature_bits::VIRTIO_BLK_F_BLK_SIZE
            | feature_bits::VIRTIO_BLK_F_FLUSH;
        if self.read_only {
            features |= feature_bits::VIRTIO_BLK_F_RO;
        }
        features
    }

    /// Reads one 32-bit aligned MMIO control register at `offset < 0x100`.
    pub fn read_control_u32(&self, offset: u64) -> u32 {
        match offset {
            reg_offset::MAGIC_VALUE => VIRTIO_MMIO_MAGIC,
            reg_offset::VERSION => VIRTIO_MMIO_VERSION,
            reg_offset::DEVICE_ID => VIRTIO_DEVICE_ID_BLK,
            reg_offset::VENDOR_ID => VIRTIO_VENDOR_ID,
            reg_offset::DEVICE_FEATURES => match self.device_features_sel {
                0 => self.device_features() as u32,
                1 => (self.device_features() >> 32) as u32,
                _ => 0,
            },
            reg_offset::QUEUE_NUM_MAX => {
                if self.queue_sel == 0 {
                    QUEUE_NUM_MAX
                } else {
                    0
                }
            }
            reg_offset::QUEUE_READY => {
                if self.queue_sel == 0 && self.queue_ready {
                    1
                } else {
                    0
                }
            }
            reg_offset::INTERRUPT_STATUS => self.interrupt_status,
            reg_offset::STATUS => self.status,
            // VirtIO 1.2 §4.2.2: absent shared-memory regions read as all ones (~0).
            reg_offset::SHM_LEN_LOW
            | reg_offset::SHM_LEN_HIGH
            | reg_offset::SHM_BASE_LOW
            | reg_offset::SHM_BASE_HIGH => u32::MAX,
            reg_offset::CONFIG_GENERATION => 0,
            _ => 0,
        }
    }

    /// Writes one 32-bit aligned MMIO control register at `offset < 0x100`.
    ///
    /// On `QueueNotify`, processes all newly available split-virtqueue chains
    /// synchronously through `dma`.
    pub fn write_control_u32(
        &mut self,
        offset: u64,
        value: u32,
        dma: &dyn VirtioDma,
    ) -> Result<(), MemoryError> {
        match offset {
            reg_offset::DEVICE_FEATURES_SEL => self.device_features_sel = value,
            reg_offset::DRIVER_FEATURES => {
                // VirtIO 1.2 §3.1.1: freeze accepted feature bits once FEATURES_OK succeeds.
                if !self.features_accepted {
                    let supported = self.device_features();
                    match self.driver_features_sel {
                        0 => {
                            let low = u64::from(value) & (supported & 0xFFFF_FFFF);
                            self.driver_features = (self.driver_features & !0xFFFF_FFFF) | low;
                        }
                        1 => {
                            let high = (u64::from(value) << 32) & (supported & !0xFFFF_FFFF);
                            self.driver_features = (self.driver_features & 0xFFFF_FFFF) | high;
                        }
                        _ => {}
                    }
                }
            }
            reg_offset::DRIVER_FEATURES_SEL => self.driver_features_sel = value,
            reg_offset::QUEUE_SEL => self.queue_sel = value,
            reg_offset::QUEUE_NUM => {
                if self.queue_sel == 0
                    && value > 0
                    && value <= QUEUE_NUM_MAX
                    && value.is_power_of_two()
                {
                    self.queue_num = value;
                }
            }
            reg_offset::QUEUE_READY => {
                if self.queue_sel == 0 {
                    self.queue_ready = (value & 1) != 0 && self.queue_num > 0;
                }
            }
            reg_offset::QUEUE_NOTIFY => {
                if value == 0
                    && self.queue_ready
                    && self.features_accepted
                    && (self.status & status_bits::FEATURES_OK) != 0
                    && (self.status & status_bits::DRIVER_OK) != 0
                    && (self.status & status_bits::DEVICE_NEEDS_RESET) == 0
                {
                    self.process_queue(dma)?;
                }
            }
            reg_offset::INTERRUPT_ACK => {
                self.interrupt_status &= !value;
            }
            reg_offset::STATUS => {
                if value == 0 {
                    self.reset();
                } else {
                    // DEVICE_NEEDS_RESET is device-owned and persists until reset (STATUS = 0).
                    let needs_reset = self.status & status_bits::DEVICE_NEEDS_RESET;
                    let mut next = (value & !status_bits::DEVICE_NEEDS_RESET) | needs_reset;
                    // VirtIO 1.2 §3.1.1: a modern v2 device must not accept
                    // FEATURES_OK unless VIRTIO_F_VERSION_1 was negotiated.
                    if (next & status_bits::FEATURES_OK) != 0 {
                        if (self.driver_features & feature_bits::VIRTIO_F_VERSION_1) != 0 {
                            self.features_accepted = true;
                        } else {
                            next &= !status_bits::FEATURES_OK;
                        }
                    }
                    self.status = next;
                }
            }
            reg_offset::QUEUE_DESC_LOW if self.queue_sel == 0 => {
                self.queue_desc = (self.queue_desc & !0xFFFF_FFFF) | u64::from(value);
            }
            reg_offset::QUEUE_DESC_HIGH if self.queue_sel == 0 => {
                self.queue_desc = (self.queue_desc & 0xFFFF_FFFF) | (u64::from(value) << 32);
            }
            reg_offset::QUEUE_DRIVER_LOW if self.queue_sel == 0 => {
                self.queue_driver = (self.queue_driver & !0xFFFF_FFFF) | u64::from(value);
            }
            reg_offset::QUEUE_DRIVER_HIGH if self.queue_sel == 0 => {
                self.queue_driver = (self.queue_driver & 0xFFFF_FFFF) | (u64::from(value) << 32);
            }
            reg_offset::QUEUE_DEVICE_LOW if self.queue_sel == 0 => {
                self.queue_device = (self.queue_device & !0xFFFF_FFFF) | u64::from(value);
            }
            reg_offset::QUEUE_DEVICE_HIGH if self.queue_sel == 0 => {
                self.queue_device = (self.queue_device & 0xFFFF_FFFF) | (u64::from(value) << 32);
            }
            reg_offset::SHM_SEL => {}
            _ => {}
        }
        Ok(())
    }

    /// Reads `len` bytes from `virtio_blk_config` (`offset >= 0x100`).
    pub fn read_config(&self, offset: u64, len: usize) -> Vec<u8> {
        let mut config = [0u8; 64];
        // offset 0x00..0x08: capacity (512-byte sectors)
        config[0..8].copy_from_slice(&self.capacity_sectors().to_le_bytes());
        // offset 0x14..0x18: blk_size (512)
        config[20..24].copy_from_slice(&(SECTOR_SIZE as u32).to_le_bytes());

        let base = offset.saturating_sub(reg_offset::CONFIG_BASE) as usize;
        let mut out = vec![0u8; len];
        for (i, slot) in out.iter_mut().enumerate() {
            if let Some(&b) = config.get(base.saturating_add(i)) {
                *slot = b;
            }
        }
        out
    }

    fn process_queue(&mut self, dma: &dyn VirtioDma) -> Result<(), MemoryError> {
        let qnum = self.queue_num as usize;
        if qnum == 0 {
            return Ok(());
        }
        // Read virtq_avail header: flags (u16), idx (u16)
        let avail_hdr = match dma.read_guest(self.queue_driver, 4) {
            Ok(bytes) if bytes.len() == 4 => bytes,
            Ok(_) | Err(MemoryError::InvalidAddress(_)) => {
                self.enter_needs_reset();
                return Ok(());
            }
            Err(other) => return Err(other),
        };
        let avail_flags = u16::from_le_bytes([avail_hdr[0], avail_hdr[1]]);
        let avail_idx = u16::from_le_bytes([avail_hdr[2], avail_hdr[3]]);

        // Guard against an invalid available-index overrun (> queue depth)
        // before consuming any ring entries so stale slots can never be replayed.
        let pending = avail_idx.wrapping_sub(self.last_avail_idx) as usize;
        if pending > qnum {
            self.enter_needs_reset();
            return Ok(());
        }

        let mut any_used = false;
        for _ in 0..pending {
            let ring_slot = (self.last_avail_idx as usize) % qnum;
            let Some(avail_entry_addr) = self.queue_driver.checked_add(4 + (ring_slot as u64) * 2)
            else {
                self.enter_needs_reset();
                return Ok(());
            };
            let entry_bytes = match dma.read_guest(avail_entry_addr, 2) {
                Ok(bytes) if bytes.len() == 2 => bytes,
                Ok(_) | Err(MemoryError::InvalidAddress(_)) => {
                    self.enter_needs_reset();
                    return Ok(());
                }
                Err(other) => return Err(other),
            };
            let head_idx = u16::from_le_bytes([entry_bytes[0], entry_bytes[1]]);
            self.last_avail_idx = self.last_avail_idx.wrapping_add(1);

            let written_len = self.execute_request_chain(head_idx, dma)?;

            // Write virtq_used_elem { id: u32, len: u32 }
            let used_slot = (self.used_idx as usize) % qnum;
            let Some(used_elem_addr) = self.queue_device.checked_add(4 + (used_slot as u64) * 8)
            else {
                self.enter_needs_reset();
                return Ok(());
            };
            let mut elem = [0u8; 8];
            elem[0..4].copy_from_slice(&u32::from(head_idx).to_le_bytes());
            elem[4..8].copy_from_slice(&written_len.to_le_bytes());
            match dma.write_guest(used_elem_addr, &elem) {
                Ok(()) => {}
                Err(MemoryError::InvalidAddress(_)) => {
                    self.enter_needs_reset();
                    return Ok(());
                }
                Err(other) => return Err(other),
            }
            self.used_idx = self.used_idx.wrapping_add(1);
            any_used = true;
        }

        if any_used {
            let Some(used_idx_addr) = self.queue_device.checked_add(2) else {
                self.enter_needs_reset();
                return Ok(());
            };
            match dma.write_guest(used_idx_addr, &self.used_idx.to_le_bytes()) {
                Ok(()) => {}
                Err(MemoryError::InvalidAddress(_)) => {
                    self.enter_needs_reset();
                    return Ok(());
                }
                Err(other) => return Err(other),
            }
            // Honor VIRTQ_AVAIL_F_NO_INTERRUPT (bit 0).
            if (avail_flags & 1) == 0 {
                self.interrupt_status |= irq_bits::USED_BUFFER_NOTIFICATION;
            }
        }
        Ok(())
    }

    fn execute_request_chain(
        &mut self,
        head_idx: u16,
        dma: &dyn VirtioDma,
    ) -> Result<u32, MemoryError> {
        let qnum = self.queue_num as usize;
        let mut readable: Vec<(u64, u32)> = Vec::new();
        let mut writable: Vec<(u64, u32)> = Vec::new();

        let mut curr = head_idx;
        let mut steps = 0usize;
        let mut chain_malformed = false;
        loop {
            if (curr as usize) >= qnum || steps >= qnum {
                chain_malformed = true;
                break;
            }
            steps += 1;
            let Some(desc_addr) = self.queue_desc.checked_add((curr as u64) * 16) else {
                chain_malformed = true;
                break;
            };
            let desc = match dma.read_guest(desc_addr, 16) {
                Ok(bytes) if bytes.len() == 16 => bytes,
                Ok(_) | Err(MemoryError::InvalidAddress(_)) => {
                    chain_malformed = true;
                    break;
                }
                Err(other) => return Err(other),
            };
            let addr = u64::from_le_bytes(desc[0..8].try_into().unwrap());
            let len = u32::from_le_bytes(desc[8..12].try_into().unwrap());
            let flags = u16::from_le_bytes(desc[12..14].try_into().unwrap());
            let next = u16::from_le_bytes(desc[14..16].try_into().unwrap());

            if (flags & desc_flags::INDIRECT) != 0 {
                chain_malformed = true;
                break;
            }
            if len > 0 && addr.checked_add(u64::from(len)).is_none() {
                chain_malformed = true;
                break;
            }
            if (flags & desc_flags::WRITE) != 0 {
                writable.push((addr, len));
            } else {
                readable.push((addr, len));
            }

            if (flags & desc_flags::NEXT) != 0 {
                curr = next;
            } else {
                break;
            }
        }

        // Locate the trailing 1-byte writable status slot (last byte of the last
        // non-empty writable descriptor).
        let Some(status_addr) = find_trailing_status_addr(&mut writable) else {
            return Ok(0);
        };
        let Some(writable_data_len) = writable
            .iter()
            .try_fold(0u64, |acc, &(_, l)| acc.checked_add(u64::from(l)))
        else {
            return write_status_and_return(dma, status_addr, req_status::IOERR, 0, u64::MAX);
        };

        if chain_malformed {
            return write_status_and_return(
                dma,
                status_addr,
                req_status::IOERR,
                0,
                writable_data_len,
            );
        }

        // Validate total readable length with checked arithmetic, then read ONLY the
        // fixed 16-byte request header before validating or allocating any payload.
        let Some(total_readable) = readable
            .iter()
            .try_fold(0u64, |acc, &(_, l)| acc.checked_add(u64::from(l)))
        else {
            return write_status_and_return(
                dma,
                status_addr,
                req_status::IOERR,
                0,
                writable_data_len,
            );
        };
        if total_readable < 16 {
            return write_status_and_return(
                dma,
                status_addr,
                req_status::IOERR,
                0,
                writable_data_len,
            );
        }

        let mut hdr = [0u8; 16];
        let mut filled = 0usize;
        for &(addr, len) in &readable {
            if filled == hdr.len() {
                break;
            }
            if len == 0 {
                continue;
            }
            let take = (u64::from(len)).min((hdr.len() - filled) as u64) as usize;
            match dma.read_guest(addr, take) {
                Ok(chunk) if chunk.len() == take => {
                    hdr[filled..filled + take].copy_from_slice(&chunk);
                    filled += take;
                }
                Ok(_) | Err(MemoryError::InvalidAddress(_)) => {
                    return write_status_and_return(
                        dma,
                        status_addr,
                        req_status::IOERR,
                        0,
                        writable_data_len,
                    );
                }
                Err(other) => return Err(other),
            }
        }

        let rtype = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let sector = u64::from_le_bytes(hdr[8..16].try_into().unwrap());

        match rtype {
            req_type::IN => {
                if writable_data_len == 0 || !writable_data_len.is_multiple_of(SECTOR_SIZE as u64) {
                    return write_status_and_return(
                        dma,
                        status_addr,
                        req_status::IOERR,
                        0,
                        writable_data_len,
                    );
                }
                let Some(byte_offset) = sector.checked_mul(SECTOR_SIZE as u64) else {
                    return write_status_and_return(
                        dma,
                        status_addr,
                        req_status::IOERR,
                        0,
                        writable_data_len,
                    );
                };
                let Some(byte_end) = byte_offset.checked_add(writable_data_len) else {
                    return write_status_and_return(
                        dma,
                        status_addr,
                        req_status::IOERR,
                        0,
                        writable_data_len,
                    );
                };
                if byte_end > self.storage.len() {
                    return write_status_and_return(
                        dma,
                        status_addr,
                        req_status::IOERR,
                        0,
                        writable_data_len,
                    );
                }

                // Stream disk -> guest RAM in bounded chunks so guest descriptors
                // never trigger an unbounded host allocation.
                let buf_cap = writable_data_len.min(DMA_CHUNK_BYTES as u64) as usize;
                let mut chunk_buf = vec![0u8; buf_cap];
                let mut disk_pos = byte_offset;
                let mut written_prefix = 0u64;
                for &(addr, len) in &writable {
                    let mut seg_addr = addr;
                    let mut seg_rem = u64::from(len);
                    while seg_rem > 0 {
                        let take = seg_rem.min(chunk_buf.len() as u64) as usize;
                        if self
                            .storage
                            .read_at(disk_pos, &mut chunk_buf[..take])
                            .is_err()
                        {
                            return write_status_and_return(
                                dma,
                                status_addr,
                                req_status::IOERR,
                                written_prefix,
                                writable_data_len,
                            );
                        }
                        match dma.write_guest(seg_addr, &chunk_buf[..take]) {
                            Ok(()) => {
                                disk_pos += take as u64;
                                seg_addr += take as u64;
                                seg_rem -= take as u64;
                                written_prefix += take as u64;
                            }
                            Err(MemoryError::InvalidAddress(_)) => {
                                return write_status_and_return(
                                    dma,
                                    status_addr,
                                    req_status::IOERR,
                                    written_prefix,
                                    writable_data_len,
                                );
                            }
                            Err(other) => return Err(other),
                        }
                    }
                }
                write_status_and_return(
                    dma,
                    status_addr,
                    req_status::OK,
                    written_prefix,
                    writable_data_len,
                )
            }
            req_type::OUT => {
                if self.read_only {
                    return write_status_and_return(
                        dma,
                        status_addr,
                        req_status::IOERR,
                        0,
                        writable_data_len,
                    );
                }
                let data_len = total_readable - 16;
                if data_len == 0 || !data_len.is_multiple_of(SECTOR_SIZE as u64) {
                    return write_status_and_return(
                        dma,
                        status_addr,
                        req_status::IOERR,
                        0,
                        writable_data_len,
                    );
                }
                let Some(byte_offset) = sector.checked_mul(SECTOR_SIZE as u64) else {
                    return write_status_and_return(
                        dma,
                        status_addr,
                        req_status::IOERR,
                        0,
                        writable_data_len,
                    );
                };
                let Some(byte_end) = byte_offset.checked_add(data_len) else {
                    return write_status_and_return(
                        dma,
                        status_addr,
                        req_status::IOERR,
                        0,
                        writable_data_len,
                    );
                };
                if byte_end > self.storage.len() {
                    return write_status_and_return(
                        dma,
                        status_addr,
                        req_status::IOERR,
                        0,
                        writable_data_len,
                    );
                }

                // Validate status destination and all payload DMA spans before mutating
                // or syncing backing storage.
                match dma.check_writable(status_addr, 1) {
                    Ok(()) => {}
                    Err(MemoryError::InvalidAddress(_)) => return Ok(0),
                    Err(other) => return Err(other),
                }
                let mut skip = 16u64;
                for &(addr, len) in &readable {
                    let seg_len = u64::from(len);
                    if skip >= seg_len {
                        skip -= seg_len;
                        continue;
                    }
                    let mut seg_addr = addr + skip;
                    let mut seg_rem = seg_len - skip;
                    skip = 0;
                    while seg_rem > 0 {
                        let check_len = seg_rem.min(usize::MAX as u64) as usize;
                        match dma.check_readable(seg_addr, check_len) {
                            Ok(()) => {
                                seg_addr += check_len as u64;
                                seg_rem -= check_len as u64;
                            }
                            Err(MemoryError::InvalidAddress(_)) => {
                                return write_status_and_return(
                                    dma,
                                    status_addr,
                                    req_status::IOERR,
                                    0,
                                    writable_data_len,
                                );
                            }
                            Err(other) => return Err(other),
                        }
                    }
                }

                // Stream guest RAM -> disk in bounded chunks.
                let mut disk_pos = byte_offset;
                let mut skip = 16u64;
                for &(addr, len) in &readable {
                    let seg_len = u64::from(len);
                    if skip >= seg_len {
                        skip -= seg_len;
                        continue;
                    }
                    let mut seg_addr = addr + skip;
                    let mut seg_rem = seg_len - skip;
                    skip = 0;
                    while seg_rem > 0 {
                        let take = seg_rem.min(DMA_CHUNK_BYTES as u64) as usize;
                        let chunk = match dma.read_guest(seg_addr, take) {
                            Ok(bytes) if bytes.len() == take => bytes,
                            Ok(_) | Err(MemoryError::InvalidAddress(_)) => {
                                return write_status_and_return(
                                    dma,
                                    status_addr,
                                    req_status::IOERR,
                                    0,
                                    writable_data_len,
                                );
                            }
                            Err(other) => return Err(other),
                        };
                        if self.storage.write_at(disk_pos, &chunk).is_err() {
                            return write_status_and_return(
                                dma,
                                status_addr,
                                req_status::IOERR,
                                0,
                                writable_data_len,
                            );
                        }
                        disk_pos += take as u64;
                        seg_addr += take as u64;
                        seg_rem -= take as u64;
                    }
                }

                // VirtIO 1.2 §5.2.6.2: when VIRTIO_BLK_F_FLUSH is not negotiated
                // (and CONFIG_WCE is not offered), completed writes must be durable.
                if (self.driver_features & feature_bits::VIRTIO_BLK_F_FLUSH) == 0
                    && self.storage.flush().is_err()
                {
                    return write_status_and_return(
                        dma,
                        status_addr,
                        req_status::IOERR,
                        0,
                        writable_data_len,
                    );
                }

                write_status_and_return(dma, status_addr, req_status::OK, 0, writable_data_len)
            }
            req_type::FLUSH => {
                if self.storage.flush().is_err() {
                    return write_status_and_return(
                        dma,
                        status_addr,
                        req_status::IOERR,
                        0,
                        writable_data_len,
                    );
                }
                write_status_and_return(dma, status_addr, req_status::OK, 0, writable_data_len)
            }
            req_type::GET_ID => {
                let mut cursor = 0usize;
                for &(addr, len) in &writable {
                    if cursor >= DEVICE_SERIAL_ID.len() {
                        break;
                    }
                    if len == 0 {
                        continue;
                    }
                    let take =
                        (u64::from(len)).min((DEVICE_SERIAL_ID.len() - cursor) as u64) as usize;
                    match dma.write_guest(addr, &DEVICE_SERIAL_ID[cursor..cursor + take]) {
                        Ok(()) => cursor += take,
                        Err(MemoryError::InvalidAddress(_)) => {
                            return write_status_and_return(
                                dma,
                                status_addr,
                                req_status::IOERR,
                                cursor as u64,
                                writable_data_len,
                            );
                        }
                        Err(other) => return Err(other),
                    }
                }
                write_status_and_return(
                    dma,
                    status_addr,
                    req_status::OK,
                    cursor as u64,
                    writable_data_len,
                )
            }
            _ => {
                write_status_and_return(dma, status_addr, req_status::UNSUPP, 0, writable_data_len)
            }
        }
    }
}

/// Carves the trailing 1-byte status address off the end of `writable`.
fn find_trailing_status_addr(writable: &mut Vec<(u64, u32)>) -> Option<u64> {
    while let Some((addr, len)) = writable.pop() {
        if len == 0 {
            continue;
        }
        let status_addr = addr.checked_add(u64::from(len - 1))?;
        if len > 1 {
            writable.push((addr, len - 1));
        }
        return Some(status_addr);
    }
    None
}

/// Writes the trailing request status byte and returns the contiguous initialized
/// prefix length for `virtq_used_elem.len` per VirtIO 1.2 §2.7.8.2.
///
/// The trailing status byte is included in `used.len` only when it succeeded and
/// immediately follows `written_prefix` (i.e. `written_prefix == writable_data_len`).
fn write_status_and_return(
    dma: &dyn VirtioDma,
    status_addr: u64,
    status: u8,
    written_prefix: u64,
    writable_data_len: u64,
) -> Result<u32, MemoryError> {
    let prefix_u32 = u32::try_from(written_prefix).unwrap_or(u32::MAX);
    match dma.write_guest(status_addr, &[status]) {
        Ok(()) => {
            if written_prefix == writable_data_len {
                Ok(prefix_u32.saturating_add(1))
            } else {
                Ok(prefix_u32)
            }
        }
        Err(MemoryError::InvalidAddress(_)) => Ok(prefix_u32),
        Err(other) => Err(other),
    }
}

#[cfg(test)]
#[path = "virtio_blk_tests.rs"]
mod tests;
