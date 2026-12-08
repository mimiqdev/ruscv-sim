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
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct VecDma {
        base: u64,
        mem: RefCell<Vec<u8>>,
    }

    impl VecDma {
        fn new(base: u64, size: usize) -> Self {
            Self {
                base,
                mem: RefCell::new(vec![0u8; size]),
            }
        }

        fn write_u16(&self, addr: u64, val: u16) {
            self.write_guest(addr, &val.to_le_bytes()).unwrap();
        }

        fn write_u32(&self, addr: u64, val: u32) {
            self.write_guest(addr, &val.to_le_bytes()).unwrap();
        }

        fn write_u64(&self, addr: u64, val: u64) {
            self.write_guest(addr, &val.to_le_bytes()).unwrap();
        }

        fn read_u16(&self, addr: u64) -> u16 {
            let b = self.read_guest(addr, 2).unwrap();
            u16::from_le_bytes([b[0], b[1]])
        }

        fn read_u32(&self, addr: u64) -> u32 {
            let b = self.read_guest(addr, 4).unwrap();
            u32::from_le_bytes(b.try_into().unwrap())
        }

        fn write_desc(&self, table: u64, idx: u16, addr: u64, len: u32, flags: u16, next: u16) {
            let off = table + u64::from(idx) * 16;
            self.write_u64(off, addr);
            self.write_u32(off + 8, len);
            self.write_u16(off + 12, flags);
            self.write_u16(off + 14, next);
        }
    }

    impl VirtioDma for VecDma {
        fn read_guest(&self, paddr: u64, len: usize) -> Result<Vec<u8>, MemoryError> {
            let mem = self.mem.borrow();
            let off = usize::try_from(
                paddr
                    .checked_sub(self.base)
                    .ok_or(MemoryError::InvalidAddress(paddr))?,
            )
            .map_err(|_| MemoryError::InvalidAddress(paddr))?;
            let end = off
                .checked_add(len)
                .ok_or(MemoryError::InvalidAddress(paddr))?;
            if end > mem.len() {
                return Err(MemoryError::InvalidAddress(paddr));
            }
            Ok(mem[off..end].to_vec())
        }

        fn write_guest(&self, paddr: u64, bytes: &[u8]) -> Result<(), MemoryError> {
            let mut mem = self.mem.borrow_mut();
            let off = usize::try_from(
                paddr
                    .checked_sub(self.base)
                    .ok_or(MemoryError::InvalidAddress(paddr))?,
            )
            .map_err(|_| MemoryError::InvalidAddress(paddr))?;
            let end = off
                .checked_add(bytes.len())
                .ok_or(MemoryError::InvalidAddress(paddr))?;
            if end > mem.len() {
                return Err(MemoryError::InvalidAddress(paddr));
            }
            mem[off..end].copy_from_slice(bytes);
            Ok(())
        }
    }

    const RAM_BASE: u64 = 0x8000_0000;
    const DESC_BASE: u64 = RAM_BASE + 0x1000;
    const AVAIL_BASE: u64 = RAM_BASE + 0x2000;
    const USED_BASE: u64 = RAM_BASE + 0x3000;

    fn init_device_with_features(dev: &mut VirtioMmioBlk, dma: &dyn VirtioDma, features: u64) {
        dev.write_control_u32(reg_offset::STATUS, 0, dma).unwrap();
        dev.write_control_u32(reg_offset::STATUS, status_bits::ACKNOWLEDGE, dma)
            .unwrap();
        dev.write_control_u32(
            reg_offset::STATUS,
            status_bits::ACKNOWLEDGE | status_bits::DRIVER,
            dma,
        )
        .unwrap();
        dev.write_control_u32(reg_offset::DRIVER_FEATURES_SEL, 0, dma)
            .unwrap();
        dev.write_control_u32(reg_offset::DRIVER_FEATURES, features as u32, dma)
            .unwrap();
        dev.write_control_u32(reg_offset::DRIVER_FEATURES_SEL, 1, dma)
            .unwrap();
        dev.write_control_u32(reg_offset::DRIVER_FEATURES, (features >> 32) as u32, dma)
            .unwrap();
        dev.write_control_u32(
            reg_offset::STATUS,
            status_bits::ACKNOWLEDGE | status_bits::DRIVER | status_bits::FEATURES_OK,
            dma,
        )
        .unwrap();
        assert_ne!(
            dev.read_control_u32(reg_offset::STATUS) & status_bits::FEATURES_OK,
            0
        );
        dev.write_control_u32(reg_offset::QUEUE_SEL, 0, dma)
            .unwrap();
        dev.write_control_u32(reg_offset::QUEUE_NUM, 16, dma)
            .unwrap();
        dev.write_control_u32(reg_offset::QUEUE_DESC_LOW, DESC_BASE as u32, dma)
            .unwrap();
        dev.write_control_u32(reg_offset::QUEUE_DESC_HIGH, (DESC_BASE >> 32) as u32, dma)
            .unwrap();
        dev.write_control_u32(reg_offset::QUEUE_DRIVER_LOW, AVAIL_BASE as u32, dma)
            .unwrap();
        dev.write_control_u32(
            reg_offset::QUEUE_DRIVER_HIGH,
            (AVAIL_BASE >> 32) as u32,
            dma,
        )
        .unwrap();
        dev.write_control_u32(reg_offset::QUEUE_DEVICE_LOW, USED_BASE as u32, dma)
            .unwrap();
        dev.write_control_u32(reg_offset::QUEUE_DEVICE_HIGH, (USED_BASE >> 32) as u32, dma)
            .unwrap();
        dev.write_control_u32(reg_offset::QUEUE_READY, 1, dma)
            .unwrap();
        dev.write_control_u32(
            reg_offset::STATUS,
            status_bits::ACKNOWLEDGE
                | status_bits::DRIVER
                | status_bits::FEATURES_OK
                | status_bits::DRIVER_OK,
            dma,
        )
        .unwrap();
    }

    fn init_device(dev: &mut VirtioMmioBlk, dma: &dyn VirtioDma) {
        init_device_with_features(dev, dma, feature_bits::VIRTIO_F_VERSION_1);
    }

    #[test]
    fn validates_disk_sizes_and_modern_version_1_feature_gating() {
        assert!(VirtioMmioBlk::from_memory(vec![], false).is_err());
        assert!(VirtioMmioBlk::from_memory(vec![0u8; 511], false).is_err());
        let dma = VecDma::new(RAM_BASE, 0x10000);
        let mut dev = VirtioMmioBlk::from_memory(vec![0u8; 4096], true).unwrap();
        assert_eq!(
            dev.read_control_u32(reg_offset::MAGIC_VALUE),
            VIRTIO_MMIO_MAGIC
        );
        assert_eq!(dev.read_control_u32(reg_offset::VERSION), 2);
        assert_eq!(dev.read_control_u32(reg_offset::DEVICE_ID), 2);
        assert_eq!(dev.capacity_sectors(), 8);
        let cap_bytes = dev.read_config(reg_offset::CONFIG_BASE, 8);
        assert_eq!(u64::from_le_bytes(cap_bytes.try_into().unwrap()), 8);
        let blk_size = dev.read_config(reg_offset::CONFIG_BASE + 20, 4);
        assert_eq!(u32::from_le_bytes(blk_size.try_into().unwrap()), 512);
        // RO feature bit advertised when read_only == true
        dev.write_control_u32(reg_offset::DEVICE_FEATURES_SEL, 0, &dma)
            .unwrap();
        assert_ne!(
            dev.read_control_u32(reg_offset::DEVICE_FEATURES)
                & (feature_bits::VIRTIO_BLK_F_RO as u32),
            0
        );
        // Reject FEATURES_OK if VIRTIO_F_VERSION_1 was not negotiated, and refuse
        // QueueNotify even if DRIVER_OK was written alongside FEATURES_OK.
        let mut rw_disk = vec![0u8; SECTOR_SIZE];
        rw_disk[..4].copy_from_slice(b"SAFE");
        let mut rw_dev = VirtioMmioBlk::from_memory(rw_disk, false).unwrap();
        rw_dev
            .write_control_u32(reg_offset::QUEUE_SEL, 0, &dma)
            .unwrap();
        rw_dev
            .write_control_u32(reg_offset::QUEUE_NUM, 16, &dma)
            .unwrap();
        rw_dev
            .write_control_u32(reg_offset::QUEUE_DESC_LOW, DESC_BASE as u32, &dma)
            .unwrap();
        rw_dev
            .write_control_u32(reg_offset::QUEUE_DESC_HIGH, (DESC_BASE >> 32) as u32, &dma)
            .unwrap();
        rw_dev
            .write_control_u32(reg_offset::QUEUE_DRIVER_LOW, AVAIL_BASE as u32, &dma)
            .unwrap();
        rw_dev
            .write_control_u32(
                reg_offset::QUEUE_DRIVER_HIGH,
                (AVAIL_BASE >> 32) as u32,
                &dma,
            )
            .unwrap();
        rw_dev
            .write_control_u32(reg_offset::QUEUE_DEVICE_LOW, USED_BASE as u32, &dma)
            .unwrap();
        rw_dev
            .write_control_u32(
                reg_offset::QUEUE_DEVICE_HIGH,
                (USED_BASE >> 32) as u32,
                &dma,
            )
            .unwrap();
        rw_dev
            .write_control_u32(reg_offset::QUEUE_READY, 1, &dma)
            .unwrap();

        let hdr_addr = RAM_BASE + 0x4000;
        let payload = RAM_BASE + 0x5000;
        let st_addr = RAM_BASE + 0x6000;
        dma.write_guest(payload, b"EVIL").unwrap();
        dma.write_guest(st_addr, &[0xEE]).unwrap();
        dma.write_u32(hdr_addr, req_type::OUT);
        dma.write_u64(hdr_addr + 8, 0);
        dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
        dma.write_desc(DESC_BASE, 1, payload, 512, desc_flags::NEXT, 2);
        dma.write_desc(DESC_BASE, 2, st_addr, 1, desc_flags::WRITE, 0);
        dma.write_u16(AVAIL_BASE + 4, 0);
        dma.write_u16(AVAIL_BASE + 2, 1);

        rw_dev
            .write_control_u32(
                reg_offset::STATUS,
                status_bits::ACKNOWLEDGE
                    | status_bits::DRIVER
                    | status_bits::FEATURES_OK
                    | status_bits::DRIVER_OK,
                &dma,
            )
            .unwrap();
        assert_eq!(
            rw_dev.read_control_u32(reg_offset::STATUS) & status_bits::FEATURES_OK,
            0
        );
        rw_dev
            .write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.read_u16(USED_BASE + 2), 0);
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], 0xEE);
        assert!(!rw_dev.interrupt_pending());

        // Reset, negotiate VERSION_1 properly, verify disk stayed "SAFE" and features freeze.
        init_device(&mut rw_dev, &dma);
        // Attempt to mutate DRIVER_FEATURES after FEATURES_OK -> must be ignored.
        rw_dev
            .write_control_u32(reg_offset::DRIVER_FEATURES_SEL, 0, &dma)
            .unwrap();
        rw_dev
            .write_control_u32(
                reg_offset::DRIVER_FEATURES,
                feature_bits::VIRTIO_BLK_F_FLUSH as u32,
                &dma,
            )
            .unwrap();
        rw_dev
            .write_control_u32(reg_offset::DRIVER_FEATURES_SEL, 1, &dma)
            .unwrap();
        rw_dev
            .write_control_u32(reg_offset::DRIVER_FEATURES, 0, &dma)
            .unwrap();
        assert_eq!(rw_dev.driver_features, feature_bits::VIRTIO_F_VERSION_1);

        // Read sector 0 to confirm rejected handshake never modified the disk.
        dma.write_u32(hdr_addr, req_type::IN);
        dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
        dma.write_desc(
            DESC_BASE,
            1,
            payload,
            512,
            desc_flags::WRITE | desc_flags::NEXT,
            2,
        );
        dma.write_desc(DESC_BASE, 2, st_addr, 1, desc_flags::WRITE, 0);
        dma.write_u16(AVAIL_BASE + 4, 0);
        dma.write_u16(AVAIL_BASE + 2, 1);
        rw_dev
            .write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
        assert_eq!(&dma.read_guest(payload, 4).unwrap(), b"SAFE");
    }

    #[test]
    fn scatter_gather_read_write_flush_get_id_and_error_handling() {
        let mut disk = vec![0u8; 4 * SECTOR_SIZE];
        disk[SECTOR_SIZE..SECTOR_SIZE + 8].copy_from_slice(b"SECTOR_1");
        disk[2 * SECTOR_SIZE..2 * SECTOR_SIZE + 8].copy_from_slice(b"SECTOR_2");
        let dma = VecDma::new(RAM_BASE, 0x10000);
        let mut dev = VirtioMmioBlk::from_memory(disk, false).unwrap();
        init_device(&mut dev, &dma);

        // 1. Scatter-gather IN read of sectors 1 and 2 into two separate 512-byte buffers
        let hdr_addr = RAM_BASE + 0x4000;
        let buf1 = RAM_BASE + 0x5000;
        let buf2 = RAM_BASE + 0x6000;
        let st_addr = RAM_BASE + 0x7000;
        dma.write_u32(hdr_addr, req_type::IN);
        dma.write_u32(hdr_addr + 4, 0);
        dma.write_u64(hdr_addr + 8, 1); // start sector 1
        dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
        dma.write_desc(
            DESC_BASE,
            1,
            buf1,
            512,
            desc_flags::WRITE | desc_flags::NEXT,
            2,
        );
        dma.write_desc(
            DESC_BASE,
            2,
            buf2,
            512,
            desc_flags::WRITE | desc_flags::NEXT,
            3,
        );
        dma.write_desc(DESC_BASE, 3, st_addr, 1, desc_flags::WRITE, 0);
        dma.write_u16(AVAIL_BASE + 4, 0);
        dma.write_u16(AVAIL_BASE + 2, 1);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert!(dev.interrupt_pending());
        assert_eq!(dma.read_u16(USED_BASE + 2), 1);
        assert_eq!(dma.read_u32(USED_BASE + 8), 1025);
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
        assert_eq!(&dma.read_guest(buf1, 8).unwrap(), b"SECTOR_1");
        assert_eq!(&dma.read_guest(buf2, 8).unwrap(), b"SECTOR_2");
        dev.write_control_u32(
            reg_offset::INTERRUPT_ACK,
            irq_bits::USED_BUFFER_NOTIFICATION,
            &dma,
        )
        .unwrap();
        assert!(!dev.interrupt_pending());

        // 2. OUT write to sector 3, then FLUSH, then read back
        let write_buf = RAM_BASE + 0x8000;
        dma.write_guest(write_buf, b"WRITTEN!").unwrap();
        dma.write_u32(hdr_addr, req_type::OUT);
        dma.write_u64(hdr_addr + 8, 3);
        dma.write_desc(DESC_BASE, 4, hdr_addr, 16, desc_flags::NEXT, 5);
        dma.write_desc(DESC_BASE, 5, write_buf, 512, desc_flags::NEXT, 6);
        dma.write_desc(DESC_BASE, 6, st_addr, 1, desc_flags::WRITE, 0);
        dma.write_u16(AVAIL_BASE + 4 + 2, 4);
        dma.write_u16(AVAIL_BASE + 2, 2);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
        assert_eq!(dma.read_u32(USED_BASE + 4 + 8 + 4), 1);

        // 3. GET_ID
        let id_buf = RAM_BASE + 0x9000;
        dma.write_u32(hdr_addr, req_type::GET_ID);
        dma.write_u64(hdr_addr + 8, 0);
        dma.write_desc(DESC_BASE, 7, hdr_addr, 16, desc_flags::NEXT, 8);
        dma.write_desc(
            DESC_BASE,
            8,
            id_buf,
            20,
            desc_flags::WRITE | desc_flags::NEXT,
            9,
        );
        dma.write_desc(DESC_BASE, 9, st_addr, 1, desc_flags::WRITE, 0);
        dma.write_u16(AVAIL_BASE + 4 + 4, 7);
        dma.write_u16(AVAIL_BASE + 2, 3);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
        assert_eq!(&dma.read_guest(id_buf, 20).unwrap(), DEVICE_SERIAL_ID);

        // 4. Unsupported request type -> UNSUPP
        dma.write_u32(hdr_addr, 99);
        dma.write_desc(DESC_BASE, 10, hdr_addr, 16, desc_flags::NEXT, 11);
        dma.write_desc(DESC_BASE, 11, st_addr, 1, desc_flags::WRITE, 0);
        dma.write_u16(AVAIL_BASE + 4 + 6, 10);
        dma.write_u16(AVAIL_BASE + 2, 4);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::UNSUPP);

        // 5. Out-of-bounds sector -> IOERR, data buffer untouched, used.len == 0
        dma.write_guest(buf1, &[0xA5; 512]).unwrap();
        dma.write_guest(st_addr, &[0xFF]).unwrap();
        dma.write_u32(hdr_addr, req_type::IN);
        dma.write_u64(hdr_addr + 8, 99);
        dma.write_desc(DESC_BASE, 12, hdr_addr, 16, desc_flags::NEXT, 13);
        dma.write_desc(
            DESC_BASE,
            13,
            buf1,
            512,
            desc_flags::WRITE | desc_flags::NEXT,
            14,
        );
        dma.write_desc(DESC_BASE, 14, st_addr, 1, desc_flags::WRITE, 0);
        dma.write_u16(AVAIL_BASE + 4 + 8, 12);
        dma.write_u16(AVAIL_BASE + 2, 5);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.read_u16(USED_BASE + 2), 5);
        assert_eq!(dma.read_u32(USED_BASE + 4 + 4 * 8), 12);
        assert_eq!(dma.read_u32(USED_BASE + 4 + 4 * 8 + 4), 0);
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::IOERR);
        assert!(dma
            .read_guest(buf1, 512)
            .unwrap()
            .iter()
            .all(|&b| b == 0xA5));

        // 6. Circular descriptor chain terminates cleanly with IOERR and advances used.idx
        dma.write_guest(st_addr, &[0xFF]).unwrap();
        dma.write_desc(
            DESC_BASE,
            15,
            st_addr,
            1,
            desc_flags::WRITE | desc_flags::NEXT,
            15,
        );
        dma.write_u16(AVAIL_BASE + 4 + 10, 15);
        dma.write_u16(AVAIL_BASE + 2, 6);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.read_u16(USED_BASE + 2), 6);
        assert_eq!(dma.read_u32(USED_BASE + 4 + 5 * 8), 15);
        // The loop pushed 16 writable 1-byte entries before halting; only the trailing
        // status byte was written, so the contiguous initialized prefix length is 0.
        assert_eq!(dma.read_u32(USED_BASE + 4 + 5 * 8 + 4), 0);
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::IOERR);
    }

    #[test]
    fn read_only_device_rejects_out_writes_and_preserves_contents() {
        let mut disk = vec![0u8; SECTOR_SIZE];
        disk[..5].copy_from_slice(b"CONST");
        let dma = VecDma::new(RAM_BASE, 0x10000);
        let mut dev = VirtioMmioBlk::from_memory(disk, true).unwrap();
        init_device(&mut dev, &dma);

        let hdr_addr = RAM_BASE + 0x4000;
        let payload = RAM_BASE + 0x5000;
        let st_addr = RAM_BASE + 0x6000;
        dma.write_guest(payload, b"DIRTY").unwrap();
        dma.write_u32(hdr_addr, req_type::OUT);
        dma.write_u64(hdr_addr + 8, 0);
        dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
        dma.write_desc(DESC_BASE, 1, payload, 512, desc_flags::NEXT, 2);
        dma.write_desc(DESC_BASE, 2, st_addr, 1, desc_flags::WRITE, 0);
        dma.write_u16(AVAIL_BASE + 4, 0);
        dma.write_u16(AVAIL_BASE + 2, 1);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::IOERR);

        // Verify sector 0 is still "CONST"
        dma.write_u32(hdr_addr, req_type::IN);
        dma.write_desc(DESC_BASE, 3, hdr_addr, 16, desc_flags::NEXT, 4);
        dma.write_desc(
            DESC_BASE,
            4,
            payload,
            512,
            desc_flags::WRITE | desc_flags::NEXT,
            5,
        );
        dma.write_desc(DESC_BASE, 5, st_addr, 1, desc_flags::WRITE, 0);
        dma.write_u16(AVAIL_BASE + 4 + 2, 3);
        dma.write_u16(AVAIL_BASE + 2, 2);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
        assert_eq!(&dma.read_guest(payload, 5).unwrap(), b"CONST");
    }

    #[derive(Debug)]
    struct RecordingBackendState {
        data: Vec<u8>,
        write_calls: usize,
        flush_calls: usize,
        fail_flush: bool,
    }

    #[derive(Debug, Clone)]
    struct RecordingBackend {
        state: std::sync::Arc<std::sync::Mutex<RecordingBackendState>>,
    }

    impl RecordingBackend {
        fn new(size: usize) -> Self {
            Self {
                state: std::sync::Arc::new(std::sync::Mutex::new(RecordingBackendState {
                    data: vec![0u8; size],
                    write_calls: 0,
                    flush_calls: 0,
                    fail_flush: false,
                })),
            }
        }
    }

    impl MockBlockBackend for RecordingBackend {
        fn len(&self) -> u64 {
            self.state.lock().unwrap().data.len() as u64
        }

        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), std::io::Error> {
            let st = self.state.lock().unwrap();
            let start = offset as usize;
            buf.copy_from_slice(&st.data[start..start + buf.len()]);
            Ok(())
        }

        fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), std::io::Error> {
            let mut st = self.state.lock().unwrap();
            st.write_calls += 1;
            let start = offset as usize;
            st.data[start..start + buf.len()].copy_from_slice(buf);
            Ok(())
        }

        fn flush(&mut self) -> Result<(), std::io::Error> {
            let mut st = self.state.lock().unwrap();
            st.flush_calls += 1;
            if st.fail_flush {
                return Err(std::io::Error::other("injected sync_data error"));
            }
            Ok(())
        }
    }

    struct RecordingDma {
        inner: VecDma,
        max_read_len: RefCell<usize>,
        max_write_len: RefCell<usize>,
    }

    impl RecordingDma {
        fn new(base: u64, size: usize) -> Self {
            Self {
                inner: VecDma::new(base, size),
                max_read_len: RefCell::new(0),
                max_write_len: RefCell::new(0),
            }
        }

        fn reset_stats(&self) {
            *self.max_read_len.borrow_mut() = 0;
            *self.max_write_len.borrow_mut() = 0;
        }
    }

    impl VirtioDma for RecordingDma {
        fn read_guest(&self, paddr: u64, len: usize) -> Result<Vec<u8>, MemoryError> {
            let mut max = self.max_read_len.borrow_mut();
            if len > *max {
                *max = len;
            }
            self.inner.read_guest(paddr, len)
        }

        fn write_guest(&self, paddr: u64, bytes: &[u8]) -> Result<(), MemoryError> {
            let mut max = self.max_write_len.borrow_mut();
            if bytes.len() > *max {
                *max = bytes.len();
            }
            self.inner.write_guest(paddr, bytes)
        }
    }

    #[test]
    fn out_syncs_when_flush_not_negotiated_and_reports_sync_failure() {
        let dma = VecDma::new(RAM_BASE, 0x10000);
        let hdr_addr = RAM_BASE + 0x4000;
        let payload = RAM_BASE + 0x5000;
        let st_addr = RAM_BASE + 0x6000;

        // Mode 1: Driver declines VIRTIO_BLK_F_FLUSH -> OUT must sync before OK,
        // and sync failure must complete with IOERR.
        let backend = RecordingBackend::new(2 * SECTOR_SIZE);
        let state = backend.state.clone();
        let mut dev = VirtioMmioBlk::from_mock(Box::new(backend), false).unwrap();
        init_device_with_features(&mut dev, &dma, feature_bits::VIRTIO_F_VERSION_1);

        dma.write_guest(payload, b"SYNCED").unwrap();
        dma.write_u32(hdr_addr, req_type::OUT);
        dma.write_u64(hdr_addr + 8, 0);
        dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
        dma.write_desc(DESC_BASE, 1, payload, 512, desc_flags::NEXT, 2);
        dma.write_desc(DESC_BASE, 2, st_addr, 1, desc_flags::WRITE, 0);
        dma.write_u16(AVAIL_BASE + 4, 0);
        dma.write_u16(AVAIL_BASE + 2, 1);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
        assert_eq!(state.lock().unwrap().flush_calls, 1);

        state.lock().unwrap().fail_flush = true;
        dma.write_u16(AVAIL_BASE + 4 + 2, 0);
        dma.write_u16(AVAIL_BASE + 2, 2);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::IOERR);
        assert_eq!(state.lock().unwrap().flush_calls, 2);

        // Mode 2: Driver negotiates VIRTIO_BLK_F_FLUSH -> OUT does not sync,
        // explicit FLUSH does.
        let backend2 = RecordingBackend::new(2 * SECTOR_SIZE);
        let state2 = backend2.state.clone();
        let mut dev2 = VirtioMmioBlk::from_mock(Box::new(backend2), false).unwrap();
        init_device_with_features(
            &mut dev2,
            &dma,
            feature_bits::VIRTIO_F_VERSION_1 | feature_bits::VIRTIO_BLK_F_FLUSH,
        );
        dma.write_u16(AVAIL_BASE + 2, 0);
        dma.write_u16(USED_BASE + 2, 0);
        dma.write_u16(AVAIL_BASE + 4, 0);
        dma.write_u16(AVAIL_BASE + 2, 1);
        dev2.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
        assert_eq!(state2.lock().unwrap().write_calls, 1);
        assert_eq!(state2.lock().unwrap().flush_calls, 0);

        dma.write_u32(hdr_addr, req_type::FLUSH);
        dma.write_desc(DESC_BASE, 3, hdr_addr, 16, desc_flags::NEXT, 4);
        dma.write_desc(DESC_BASE, 4, st_addr, 1, desc_flags::WRITE, 0);
        dma.write_u16(AVAIL_BASE + 4 + 2, 3);
        dma.write_u16(AVAIL_BASE + 2, 2);
        dev2.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
        assert_eq!(state2.lock().unwrap().flush_calls, 1);
    }

    #[test]
    fn oversized_or_invalid_requests_avoid_payload_allocation_and_disk_mutation() {
        let dma = RecordingDma::new(RAM_BASE, 0x40000);
        let backend = RecordingBackend::new(4 * SECTOR_SIZE);
        let state = backend.state.clone();
        let mut dev = VirtioMmioBlk::from_mock(Box::new(backend), false).unwrap();
        init_device(&mut dev, &dma);

        let hdr_addr = RAM_BASE + 0x4000;
        let data_addr = RAM_BASE + 0x5000;
        let st_addr = RAM_BASE + 0x6000;

        // 1. Oversized OUT: 14 repeated references to a 1 MiB descriptor (> disk size).
        dma.inner.write_u32(hdr_addr, req_type::OUT);
        dma.inner.write_u64(hdr_addr + 8, 0);
        dma.inner
            .write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
        for idx in 1..15u16 {
            dma.inner.write_desc(
                DESC_BASE,
                idx,
                data_addr,
                1024 * 1024,
                desc_flags::NEXT,
                idx + 1,
            );
        }
        dma.inner
            .write_desc(DESC_BASE, 15, st_addr, 1, desc_flags::WRITE, 0);
        dma.inner.write_u16(AVAIL_BASE + 4, 0);
        dma.inner.write_u16(AVAIL_BASE + 2, 1);
        dma.reset_stats();
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(
            dma.inner.read_guest(st_addr, 1).unwrap()[0],
            req_status::IOERR
        );
        assert_eq!(state.lock().unwrap().write_calls, 0);
        assert!(
            *dma.max_read_len.borrow() <= 16,
            "oversized OUT must not read payload before validation"
        );

        // 2. Oversized IN: 1 MiB writable descriptor on a 2 KiB disk.
        dma.inner.write_u32(hdr_addr, req_type::IN);
        dma.inner.write_u64(hdr_addr + 8, 0);
        dma.inner
            .write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
        dma.inner.write_desc(
            DESC_BASE,
            1,
            data_addr,
            1024 * 1024,
            desc_flags::WRITE | desc_flags::NEXT,
            2,
        );
        dma.inner
            .write_desc(DESC_BASE, 2, st_addr, 1, desc_flags::WRITE, 0);
        dma.inner.write_u16(AVAIL_BASE + 4 + 2, 0);
        dma.inner.write_u16(AVAIL_BASE + 2, 2);
        dma.reset_stats();
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(
            dma.inner.read_guest(st_addr, 1).unwrap()[0],
            req_status::IOERR
        );
        assert_eq!(dma.inner.read_u32(USED_BASE + 4 + 8 + 4), 0);
        assert!(
            *dma.max_write_len.borrow() <= 8,
            "oversized IN must not allocate or write payload"
        );

        // 3. Valid-sized 2-sector OUT where second scatter segment is unmapped:
        //    must reject before mutating disk!
        dma.inner.write_u32(hdr_addr, req_type::OUT);
        dma.inner.write_u64(hdr_addr + 8, 0);
        dma.inner
            .write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
        dma.inner
            .write_desc(DESC_BASE, 1, data_addr, 512, desc_flags::NEXT, 2);
        dma.inner.write_desc(
            DESC_BASE,
            2,
            RAM_BASE + 0x9000_0000,
            512,
            desc_flags::NEXT,
            3,
        );
        dma.inner
            .write_desc(DESC_BASE, 3, st_addr, 1, desc_flags::WRITE, 0);
        dma.inner.write_u16(AVAIL_BASE + 4 + 4, 0);
        dma.inner.write_u16(AVAIL_BASE + 2, 3);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(
            dma.inner.read_guest(st_addr, 1).unwrap()[0],
            req_status::IOERR
        );
        assert_eq!(
            state.lock().unwrap().write_calls,
            0,
            "OUT with invalid second segment must not partially mutate disk"
        );

        // 4. Valid-sized OUT whose trailing status byte lies outside guest RAM:
        //    must reject BEFORE writing or syncing backing storage!
        dma.inner.write_u32(hdr_addr, req_type::OUT);
        dma.inner.write_u64(hdr_addr + 8, 0);
        dma.inner
            .write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
        dma.inner
            .write_desc(DESC_BASE, 1, data_addr, 512, desc_flags::NEXT, 2);
        dma.inner.write_desc(
            DESC_BASE,
            2,
            RAM_BASE + 0x9000_0000, // unmapped status destination
            1,
            desc_flags::WRITE,
            0,
        );
        dma.inner.write_u16(AVAIL_BASE + 4 + 6, 0);
        dma.inner.write_u16(AVAIL_BASE + 2, 4);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.inner.read_u16(USED_BASE + 2), 4);
        assert_eq!(dma.inner.read_u32(USED_BASE + 4 + 3 * 8 + 4), 0);
        assert_eq!(
            state.lock().unwrap().write_calls,
            0,
            "OUT with unmapped status destination must not mutate disk"
        );
        assert_eq!(
            state.lock().unwrap().flush_calls,
            0,
            "OUT with unmapped status destination must not sync disk"
        );

        // 4b. Valid-sized OUT whose status address is READABLE but rejects WRITES:
        //     must reject BEFORE mutating or syncing backing storage!
        struct ReadOnlyStatusDma<'a> {
            inner: &'a VecDma,
            ro_addr: u64,
        }
        impl VirtioDma for ReadOnlyStatusDma<'_> {
            fn read_guest(&self, paddr: u64, len: usize) -> Result<Vec<u8>, MemoryError> {
                self.inner.read_guest(paddr, len)
            }
            fn write_guest(&self, paddr: u64, bytes: &[u8]) -> Result<(), MemoryError> {
                if paddr == self.ro_addr {
                    return Err(MemoryError::InvalidAddress(paddr));
                }
                self.inner.write_guest(paddr, bytes)
            }
        }
        let ro_dma = ReadOnlyStatusDma {
            inner: &dma.inner,
            ro_addr: st_addr,
        };
        dma.inner.write_guest(st_addr, &[0xCC]).unwrap();
        dma.inner.write_u32(hdr_addr, req_type::OUT);
        dma.inner.write_u64(hdr_addr + 8, 0);
        dma.inner
            .write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
        dma.inner
            .write_desc(DESC_BASE, 1, data_addr, 512, desc_flags::NEXT, 2);
        dma.inner
            .write_desc(DESC_BASE, 2, st_addr, 1, desc_flags::WRITE, 0);
        dma.inner.write_u16(AVAIL_BASE + 4 + 8, 0);
        dma.inner.write_u16(AVAIL_BASE + 2, 5);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &ro_dma)
            .unwrap();
        assert_eq!(dma.inner.read_u16(USED_BASE + 2), 5);
        assert_eq!(dma.inner.read_u32(USED_BASE + 4 + 4 * 8 + 4), 0);
        assert_eq!(dma.inner.read_guest(st_addr, 1).unwrap()[0], 0xCC);
        assert_eq!(
            state.lock().unwrap().write_calls,
            0,
            "OUT with readable-but-unwritable status destination must not mutate disk"
        );
        assert_eq!(
            state.lock().unwrap().flush_calls,
            0,
            "OUT with readable-but-unwritable status destination must not sync disk"
        );

        // 5. Valid 128 KiB OUT and IN stream in chunks <= DMA_CHUNK_BYTES (64 KiB).
        let big_backend = RecordingBackend::new(128 * 1024);
        let mut big_dev = VirtioMmioBlk::from_mock(Box::new(big_backend), false).unwrap();
        init_device(&mut big_dev, &dma);
        dma.inner.write_u16(AVAIL_BASE + 2, 0);
        dma.inner.write_u16(USED_BASE + 2, 0);
        let big_buf = RAM_BASE + 0x10000;
        dma.inner.write_guest(big_buf, b"CHUNK_START").unwrap();
        dma.inner
            .write_guest(big_buf + 128 * 1024 - 9, b"CHUNK_END")
            .unwrap();
        dma.inner.write_u32(hdr_addr, req_type::OUT);
        dma.inner.write_u64(hdr_addr + 8, 0);
        dma.inner
            .write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
        dma.inner
            .write_desc(DESC_BASE, 1, big_buf, 128 * 1024, desc_flags::NEXT, 2);
        dma.inner
            .write_desc(DESC_BASE, 2, st_addr, 1, desc_flags::WRITE, 0);
        dma.inner.write_u16(AVAIL_BASE + 4, 0);
        dma.inner.write_u16(AVAIL_BASE + 2, 1);
        dma.reset_stats();
        big_dev
            .write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.inner.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
        assert!(*dma.max_read_len.borrow() <= DMA_CHUNK_BYTES);

        // Poison the entire 128 KiB destination buffer before IN so neither head nor tail
        // marker can pass from stale RAM.
        dma.inner
            .write_guest(big_buf, &vec![0x55u8; 128 * 1024])
            .unwrap();
        dma.inner.write_u32(hdr_addr, req_type::IN);
        dma.inner.write_desc(
            DESC_BASE,
            1,
            big_buf,
            128 * 1024,
            desc_flags::WRITE | desc_flags::NEXT,
            2,
        );
        dma.inner.write_u16(AVAIL_BASE + 4 + 2, 0);
        dma.inner.write_u16(AVAIL_BASE + 2, 2);
        dma.reset_stats();
        big_dev
            .write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.inner.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
        assert_eq!(dma.inner.read_u32(USED_BASE + 4 + 8 + 4), (128 * 1024) + 1);
        assert!(*dma.max_write_len.borrow() <= DMA_CHUNK_BYTES);
        assert_eq!(&dma.inner.read_guest(big_buf, 11).unwrap(), b"CHUNK_START");
        assert_eq!(
            &dma.inner.read_guest(big_buf + 128 * 1024 - 9, 9).unwrap(),
            b"CHUNK_END"
        );
    }

    #[test]
    fn failed_in_second_scatter_segment_reports_contiguous_prefix_len() {
        let mut disk = vec![0u8; 2 * SECTOR_SIZE];
        disk[..8].copy_from_slice(b"FIRSTSEG");
        let dma = VecDma::new(RAM_BASE, 0x10000);
        let mut dev = VirtioMmioBlk::from_memory(disk, false).unwrap();
        init_device(&mut dev, &dma);

        let hdr_addr = RAM_BASE + 0x4000;
        let seg1 = RAM_BASE + 0x5000;
        let st_addr = RAM_BASE + 0x6000;
        dma.write_guest(st_addr, &[0xFF]).unwrap();
        dma.write_u32(hdr_addr, req_type::IN);
        dma.write_u64(hdr_addr + 8, 0);
        dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
        dma.write_desc(
            DESC_BASE,
            1,
            seg1,
            512,
            desc_flags::WRITE | desc_flags::NEXT,
            2,
        );
        dma.write_desc(
            DESC_BASE,
            2,
            RAM_BASE + 0x9000_0000, // unmapped second scatter segment
            512,
            desc_flags::WRITE | desc_flags::NEXT,
            3,
        );
        dma.write_desc(DESC_BASE, 3, st_addr, 1, desc_flags::WRITE, 0);
        dma.write_u16(AVAIL_BASE + 4, 0);
        dma.write_u16(AVAIL_BASE + 2, 1);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.read_u16(USED_BASE + 2), 1);
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::IOERR);
        assert_eq!(&dma.read_guest(seg1, 8).unwrap(), b"FIRSTSEG");
        assert_eq!(
            dma.read_u32(USED_BASE + 8),
            512,
            "used.len must report only the contiguous initialized prefix (excluding unmapped gap and trailing status)"
        );
    }

    #[test]
    fn queue_error_sets_device_needs_reset_and_config_change_irq_ignoring_no_interrupt() {
        let dma = VecDma::new(RAM_BASE, 0x10000);
        let mut dev = VirtioMmioBlk::from_memory(vec![0u8; SECTOR_SIZE], false).unwrap();
        init_device(&mut dev, &dma);

        // Suppress used-buffer notifications via VIRTQ_AVAIL_F_NO_INTERRUPT (bit 0).
        dma.write_u16(AVAIL_BASE, 1);
        // Point used ring at an unmapped address so completing the request fails at ring write.
        dev.write_control_u32(reg_offset::QUEUE_SEL, 0, &dma)
            .unwrap();
        dev.write_control_u32(
            reg_offset::QUEUE_DEVICE_LOW,
            (RAM_BASE + 0x9000_0000) as u32,
            &dma,
        )
        .unwrap();
        dev.write_control_u32(
            reg_offset::QUEUE_DEVICE_HIGH,
            ((RAM_BASE + 0x9000_0000) >> 32) as u32,
            &dma,
        )
        .unwrap();

        let hdr_addr = RAM_BASE + 0x4000;
        let st_addr = RAM_BASE + 0x6000;
        dma.write_u32(hdr_addr, req_type::FLUSH);
        dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
        dma.write_desc(DESC_BASE, 1, st_addr, 1, desc_flags::WRITE, 0);
        dma.write_u16(AVAIL_BASE + 4, 0);
        dma.write_u16(AVAIL_BASE + 2, 1);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();

        assert_ne!(
            dev.read_control_u32(reg_offset::STATUS) & status_bits::DEVICE_NEEDS_RESET,
            0
        );
        assert_eq!(
            dev.read_control_u32(reg_offset::INTERRUPT_STATUS),
            irq_bits::CONFIG_CHANGE_NOTIFICATION
        );
        assert!(dev.interrupt_pending());

        // Non-zero STATUS write must not clear DEVICE_NEEDS_RESET.
        dev.write_control_u32(
            reg_offset::STATUS,
            status_bits::ACKNOWLEDGE
                | status_bits::DRIVER
                | status_bits::FEATURES_OK
                | status_bits::DRIVER_OK,
            &dma,
        )
        .unwrap();
        assert_ne!(
            dev.read_control_u32(reg_offset::STATUS) & status_bits::DEVICE_NEEDS_RESET,
            0
        );

        // Ack config-change IRQ clears interrupt line while DEVICE_NEEDS_RESET stays set.
        dev.write_control_u32(
            reg_offset::INTERRUPT_ACK,
            irq_bits::CONFIG_CHANGE_NOTIFICATION,
            &dma,
        )
        .unwrap();
        assert!(!dev.interrupt_pending());
        assert_ne!(
            dev.read_control_u32(reg_offset::STATUS) & status_bits::DEVICE_NEEDS_RESET,
            0
        );

        // STATUS = 0 resets the device and clears DEVICE_NEEDS_RESET.
        dev.write_control_u32(reg_offset::STATUS, 0, &dma).unwrap();
        assert_eq!(dev.read_control_u32(reg_offset::STATUS), 0);
    }

    #[test]
    fn avail_idx_overrun_errors_without_side_effects_and_valid_u16_wrap_succeeds() {
        let dma = VecDma::new(RAM_BASE, 0x10000);
        let backend = RecordingBackend::new(SECTOR_SIZE);
        let state = backend.state.clone();
        let mut dev = VirtioMmioBlk::from_mock(Box::new(backend), false).unwrap();
        init_device(&mut dev, &dma);

        let hdr_addr = RAM_BASE + 0x4000;
        let payload = RAM_BASE + 0x5000;
        let st_addr = RAM_BASE + 0x6000;
        dma.write_guest(payload, b"OVER").unwrap();
        dma.write_u32(hdr_addr, req_type::OUT);
        dma.write_u64(hdr_addr + 8, 0);
        dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
        dma.write_desc(DESC_BASE, 1, payload, 512, desc_flags::NEXT, 2);
        dma.write_desc(DESC_BASE, 2, st_addr, 1, desc_flags::WRITE, 0);
        dma.write_u16(AVAIL_BASE + 4, 0);
        // Queue depth is 16; advancing avail.idx by 17 must enter DEVICE_NEEDS_RESET
        // without consuming slot 0 or mutating the disk.
        dma.write_u16(AVAIL_BASE + 2, 17);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_ne!(
            dev.read_control_u32(reg_offset::STATUS) & status_bits::DEVICE_NEEDS_RESET,
            0
        );
        assert_eq!(
            dev.read_control_u32(reg_offset::INTERRUPT_STATUS),
            irq_bits::CONFIG_CHANGE_NOTIFICATION
        );
        assert_eq!(dma.read_u16(USED_BASE + 2), 0);
        assert_eq!(state.lock().unwrap().write_calls, 0);

        // Reset and test a legitimate u16 wrap across 0xFFFF -> 0x0004.
        init_device(&mut dev, &dma);
        dma.write_u16(AVAIL_BASE, 1); // suppress IRQ during bulk wrap loop
        dma.write_u32(hdr_addr, req_type::FLUSH);
        dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
        dma.write_desc(DESC_BASE, 1, st_addr, 1, desc_flags::WRITE, 0);
        for slot in 0..16u64 {
            dma.write_u16(AVAIL_BASE + 4 + slot * 2, 0);
        }
        let mut avail: u16 = 0;
        for _ in 0..4096 {
            avail = avail.wrapping_add(16);
            dma.write_u16(AVAIL_BASE + 2, avail);
            dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
                .unwrap();
        }
        // Now avail wrapped cleanly back to 0 after 65536 completions; submit 4 more.
        assert_eq!(avail, 0);
        assert_eq!(dma.read_u16(USED_BASE + 2), 0);
        assert_eq!(
            dev.read_control_u32(reg_offset::STATUS) & status_bits::DEVICE_NEEDS_RESET,
            0
        );
        dma.write_u16(AVAIL_BASE + 2, 4);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.read_u16(USED_BASE + 2), 4);
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
    }

    #[test]
    fn get_id_skips_empty_scatter_segments() {
        let dma = VecDma::new(RAM_BASE, 0x10000);
        let mut dev = VirtioMmioBlk::from_memory(vec![0u8; SECTOR_SIZE], false).unwrap();
        init_device(&mut dev, &dma);

        let hdr_addr = RAM_BASE + 0x4000;
        let part_a = RAM_BASE + 0x5000;
        let part_b = RAM_BASE + 0x5100;
        let st_addr = RAM_BASE + 0x6000;
        dma.write_u32(hdr_addr, req_type::GET_ID);
        dma.write_u64(hdr_addr + 8, 0);
        dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
        dma.write_desc(
            DESC_BASE,
            1,
            part_a,
            8,
            desc_flags::WRITE | desc_flags::NEXT,
            2,
        );
        // Empty segment in the middle must be skipped, not terminate copy.
        dma.write_desc(DESC_BASE, 2, 0, 0, desc_flags::WRITE | desc_flags::NEXT, 3);
        dma.write_desc(
            DESC_BASE,
            3,
            part_b,
            12,
            desc_flags::WRITE | desc_flags::NEXT,
            4,
        );
        dma.write_desc(DESC_BASE, 4, st_addr, 1, desc_flags::WRITE, 0);
        dma.write_u16(AVAIL_BASE + 4, 0);
        dma.write_u16(AVAIL_BASE + 2, 1);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
        assert_eq!(dma.read_u32(USED_BASE + 8), 21);
        let mut got = dma.read_guest(part_a, 8).unwrap();
        got.extend_from_slice(&dma.read_guest(part_b, 12).unwrap());
        assert_eq!(got.as_slice(), DEVICE_SERIAL_ID);
    }

    #[test]
    fn shm_registers_return_absent_sentinel_for_all_selectors() {
        let dma = VecDma::new(RAM_BASE, 0x10000);
        let mut dev = VirtioMmioBlk::from_memory(vec![0u8; SECTOR_SIZE], false).unwrap();
        for sel in [0u32, 1, 7, u32::MAX] {
            dev.write_control_u32(reg_offset::SHM_SEL, sel, &dma)
                .unwrap();
            assert_eq!(dev.read_control_u32(reg_offset::SHM_LEN_LOW), u32::MAX);
            assert_eq!(dev.read_control_u32(reg_offset::SHM_LEN_HIGH), u32::MAX);
            assert_eq!(dev.read_control_u32(reg_offset::SHM_BASE_LOW), u32::MAX);
            assert_eq!(dev.read_control_u32(reg_offset::SHM_BASE_HIGH), u32::MAX);
        }
    }
}
