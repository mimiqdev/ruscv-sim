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
}

/// Backing storage for [`VirtioMmioBlk`].
#[derive(Debug)]
enum VirtioBlkStorage {
    Memory(Vec<u8>),
    File { file: File, len: u64 },
}

impl VirtioBlkStorage {
    fn from_memory(bytes: Vec<u8>) -> Result<Self, String> {
        validate_disk_len(bytes.len() as u64)?;
        Ok(Self::Memory(bytes))
    }

    fn from_file(path: &Path, read_only: bool) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(!read_only)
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
        }
    }

    fn flush(&mut self) -> Result<(), std::io::Error> {
        match self {
            Self::Memory(_) => Ok(()),
            Self::File { file, .. } => file.sync_data(),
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

    fn from_storage(storage: VirtioBlkStorage, read_only: bool) -> Self {
        Self {
            storage,
            read_only,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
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
                    let mut next = value;
                    // VirtIO 1.2 §3.1.1: a modern v2 device must not accept
                    // FEATURES_OK unless VIRTIO_F_VERSION_1 was negotiated.
                    if (next & status_bits::FEATURES_OK) != 0
                        && (self.driver_features & feature_bits::VIRTIO_F_VERSION_1) == 0
                    {
                        next &= !status_bits::FEATURES_OK;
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
            Ok(bytes) => bytes,
            Err(MemoryError::InvalidAddress(_)) => {
                self.status |= status_bits::DEVICE_NEEDS_RESET;
                return Ok(());
            }
            Err(other) => return Err(other),
        };
        let avail_flags = u16::from_le_bytes([avail_hdr[0], avail_hdr[1]]);
        let avail_idx = u16::from_le_bytes([avail_hdr[2], avail_hdr[3]]);

        let mut processed = 0usize;
        let mut any_used = false;
        while self.last_avail_idx != avail_idx && processed < qnum {
            let ring_slot = (self.last_avail_idx as usize) % qnum;
            let Some(avail_entry_addr) = self.queue_driver.checked_add(4 + (ring_slot as u64) * 2)
            else {
                self.status |= status_bits::DEVICE_NEEDS_RESET;
                return Ok(());
            };
            let entry_bytes = match dma.read_guest(avail_entry_addr, 2) {
                Ok(bytes) => bytes,
                Err(MemoryError::InvalidAddress(_)) => {
                    self.status |= status_bits::DEVICE_NEEDS_RESET;
                    return Ok(());
                }
                Err(other) => return Err(other),
            };
            let head_idx = u16::from_le_bytes([entry_bytes[0], entry_bytes[1]]);
            self.last_avail_idx = self.last_avail_idx.wrapping_add(1);
            processed += 1;

            let written_len = self.execute_request_chain(head_idx, dma)?;

            // Write virtq_used_elem { id: u32, len: u32 }
            let used_slot = (self.used_idx as usize) % qnum;
            let Some(used_elem_addr) = self.queue_device.checked_add(4 + (used_slot as u64) * 8)
            else {
                self.status |= status_bits::DEVICE_NEEDS_RESET;
                return Ok(());
            };
            let mut elem = [0u8; 8];
            elem[0..4].copy_from_slice(&u32::from(head_idx).to_le_bytes());
            elem[4..8].copy_from_slice(&written_len.to_le_bytes());
            match dma.write_guest(used_elem_addr, &elem) {
                Ok(()) => {}
                Err(MemoryError::InvalidAddress(_)) => {
                    self.status |= status_bits::DEVICE_NEEDS_RESET;
                    return Ok(());
                }
                Err(other) => return Err(other),
            }
            self.used_idx = self.used_idx.wrapping_add(1);
            any_used = true;
        }

        if any_used {
            let Some(used_idx_addr) = self.queue_device.checked_add(2) else {
                self.status |= status_bits::DEVICE_NEEDS_RESET;
                return Ok(());
            };
            match dma.write_guest(used_idx_addr, &self.used_idx.to_le_bytes()) {
                Ok(()) => {}
                Err(MemoryError::InvalidAddress(_)) => {
                    self.status |= status_bits::DEVICE_NEEDS_RESET;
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
        let mut readable: Vec<(u64, usize)> = Vec::new();
        let mut writable: Vec<(u64, usize)> = Vec::new();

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
                Ok(bytes) => bytes,
                Err(MemoryError::InvalidAddress(_)) => {
                    chain_malformed = true;
                    break;
                }
                Err(other) => return Err(other),
            };
            let addr = u64::from_le_bytes(desc[0..8].try_into().unwrap());
            let len = u32::from_le_bytes(desc[8..12].try_into().unwrap()) as usize;
            let flags = u16::from_le_bytes(desc[12..14].try_into().unwrap());
            let next = u16::from_le_bytes(desc[14..16].try_into().unwrap());

            if (flags & desc_flags::INDIRECT) != 0 {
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

        if chain_malformed {
            return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
        }

        // Gather all device-readable bytes (16-byte header + optional OUT payload).
        let total_readable: usize = readable.iter().map(|&(_, l)| l).sum();
        if total_readable < 16 {
            return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
        }
        let mut read_buf = Vec::with_capacity(total_readable);
        for &(addr, len) in &readable {
            if len == 0 {
                continue;
            }
            match dma.read_guest(addr, len) {
                Ok(chunk) => read_buf.extend_from_slice(&chunk),
                Err(MemoryError::InvalidAddress(_)) => {
                    return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
                }
                Err(other) => return Err(other),
            }
        }

        let rtype = u32::from_le_bytes(read_buf[0..4].try_into().unwrap());
        let sector = u64::from_le_bytes(read_buf[8..16].try_into().unwrap());
        let out_payload = &read_buf[16..];

        match rtype {
            req_type::IN => {
                let data_len: usize = writable.iter().map(|&(_, l)| l).sum();
                if data_len == 0 || !data_len.is_multiple_of(SECTOR_SIZE) {
                    return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
                }
                let Some(byte_offset) = sector.checked_mul(SECTOR_SIZE as u64) else {
                    return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
                };
                let Some(byte_end) = byte_offset.checked_add(data_len as u64) else {
                    return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
                };
                if byte_end > self.storage.len() {
                    return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
                }
                let mut disk_buf = vec![0u8; data_len];
                if self.storage.read_at(byte_offset, &mut disk_buf).is_err() {
                    return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
                }
                let mut cursor = 0usize;
                for &(addr, len) in &writable {
                    if len == 0 {
                        continue;
                    }
                    match dma.write_guest(addr, &disk_buf[cursor..cursor + len]) {
                        Ok(()) => cursor += len,
                        Err(MemoryError::InvalidAddress(_)) => {
                            return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
                        }
                        Err(other) => return Err(other),
                    }
                }
                write_status_and_return(dma, status_addr, req_status::OK, data_len as u32)
            }
            req_type::OUT => {
                if self.read_only {
                    return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
                }
                let data_len = out_payload.len();
                if data_len == 0 || !data_len.is_multiple_of(SECTOR_SIZE) {
                    return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
                }
                let Some(byte_offset) = sector.checked_mul(SECTOR_SIZE as u64) else {
                    return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
                };
                let Some(byte_end) = byte_offset.checked_add(data_len as u64) else {
                    return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
                };
                if byte_end > self.storage.len() {
                    return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
                }
                if self.storage.write_at(byte_offset, out_payload).is_err() {
                    return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
                }
                write_status_and_return(dma, status_addr, req_status::OK, 0)
            }
            req_type::FLUSH => {
                if self.storage.flush().is_err() {
                    return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
                }
                write_status_and_return(dma, status_addr, req_status::OK, 0)
            }
            req_type::GET_ID => {
                let mut cursor = 0usize;
                for &(addr, len) in &writable {
                    if cursor >= DEVICE_SERIAL_ID.len() || len == 0 {
                        break;
                    }
                    let take = len.min(DEVICE_SERIAL_ID.len() - cursor);
                    match dma.write_guest(addr, &DEVICE_SERIAL_ID[cursor..cursor + take]) {
                        Ok(()) => cursor += take,
                        Err(MemoryError::InvalidAddress(_)) => {
                            return write_status_and_return(dma, status_addr, req_status::IOERR, 0);
                        }
                        Err(other) => return Err(other),
                    }
                }
                write_status_and_return(dma, status_addr, req_status::OK, cursor as u32)
            }
            _ => write_status_and_return(dma, status_addr, req_status::UNSUPP, 0),
        }
    }
}

/// Carves the trailing 1-byte status address off the end of `writable`.
fn find_trailing_status_addr(writable: &mut Vec<(u64, usize)>) -> Option<u64> {
    while let Some((addr, len)) = writable.pop() {
        if len == 0 {
            continue;
        }
        let status_addr = addr.checked_add((len - 1) as u64)?;
        if len > 1 {
            writable.push((addr, len - 1));
        }
        return Some(status_addr);
    }
    None
}

fn write_status_and_return(
    dma: &dyn VirtioDma,
    status_addr: u64,
    status: u8,
    data_written: u32,
) -> Result<u32, MemoryError> {
    match dma.write_guest(status_addr, &[status]) {
        Ok(()) => Ok(data_written.saturating_add(1)),
        Err(MemoryError::InvalidAddress(_)) => Ok(0),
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

    fn init_device(dev: &mut VirtioMmioBlk, dma: &VecDma) {
        dev.write_control_u32(reg_offset::STATUS, 0, dma).unwrap();
        dev.write_control_u32(reg_offset::STATUS, status_bits::ACKNOWLEDGE, dma)
            .unwrap();
        dev.write_control_u32(
            reg_offset::STATUS,
            status_bits::ACKNOWLEDGE | status_bits::DRIVER,
            dma,
        )
        .unwrap();
        // Negotiate VIRTIO_F_VERSION_1 (bit 32)
        dev.write_control_u32(reg_offset::DRIVER_FEATURES_SEL, 1, dma)
            .unwrap();
        dev.write_control_u32(reg_offset::DRIVER_FEATURES, 1, dma)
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
        // Reject FEATURES_OK if VIRTIO_F_VERSION_1 was not negotiated
        dev.write_control_u32(
            reg_offset::STATUS,
            status_bits::ACKNOWLEDGE | status_bits::DRIVER | status_bits::FEATURES_OK,
            &dma,
        )
        .unwrap();
        assert_eq!(
            dev.read_control_u32(reg_offset::STATUS) & status_bits::FEATURES_OK,
            0
        );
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

        // 5. Out-of-bounds sector -> IOERR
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
        assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::IOERR);

        // 6. Circular descriptor chain terminates cleanly with IOERR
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
}
