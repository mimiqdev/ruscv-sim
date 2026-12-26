//! Pure-Rust Reference SoC (`ruscv-ref-soc`) hardware blocks (ADR-0006 §6.2).
//!
//! Implements the documented `MmioDevice` blocks for Milestone 8-A:
//! - [`BootRom`] (`0x0001_0000`, `64 KiB`, executable read-only)
//! - [`CrgSyscon`] (`0x0010_0000`, `4 KiB`, clocks/PLL, last-cause-wins
//!   `reset_cause`, read-only boot straps, hardware watchdog, `syscon-poweroff`
//!   / `syscon-reboot`-compatible registers, per-hart `boot_addr[h]` /
//!   `hart_ctrl[h]`)
//! - [`RefDmaAccel`] (`0x1001_0000`, `4 KiB`, `DmaPolicy::RamOnly`, PLIC IRQ
//!   `16`, bounded `<= 64 KiB` pre-validated COPY / XOR_KEY / CRC32_COPY engine)
//! - [`BootFlash`] (`0x2000_0000`, `32 MiB`, non-executable read-only data
//!   window with deterministic [`BootFlashHeader`] layout for M8-B)

use crate::memory::MAX_SMP_HARTS;
use crate::peripherals::{CLINT_SIZE, PLIC_SIZE, VIRTIO_MMIO_SIZE};
use crate::physical::{
    PhysicalAccessKind, PhysicalBackendError, PhysicalResponseBytes, PhysicalTargetRejectionReason,
    PhysicalWidth,
};
use crate::snapshot::{SnapshotError, SnapshotReader, SnapshotSection, SnapshotWriter};
use std::sync::Arc;

use super::bus::{SYSCON_FINISHER_FAIL, SYSCON_FINISHER_PASS, SYSCON_FINISHER_RESET};
use super::device::{BusAccessContext, MmioDevice, ResetKind, MAX_DMA_CHUNK_BYTES};
use super::{HartControlAction, PlatformEvent};

/// Executable write-protected `BootRom` base address (`ruscv-ref-soc`).
pub const REF_SOC_BOOT_ROM_BASE: u64 = 0x0001_0000;
/// `BootRom` window size in bytes (`64 KiB`).
pub const REF_SOC_BOOT_ROM_SIZE: usize = 64 * 1024;

/// Clock, Reset, Watchdog, and Syscon (`CrgSyscon`) base address.
pub const REF_SOC_CRG_SYSCON_BASE: u64 = 0x0010_0000;
/// `CrgSyscon` window size in bytes (`4 KiB`).
pub const REF_SOC_CRG_SYSCON_SIZE: usize = 0x1000;

/// Multi-hart `Clint` base address (`ruscv-ref-soc`).
pub const REF_SOC_CLINT_BASE: u64 = 0x0200_0000;
/// `Clint` window size in bytes (`0xC000`).
pub const REF_SOC_CLINT_SIZE: usize = CLINT_SIZE;

/// Multi-context `Plic` base address (`ruscv-ref-soc`).
pub const REF_SOC_PLIC_BASE: u64 = 0x0C00_0000;
/// `Plic` window size in bytes (`0x400_000`).
pub const REF_SOC_PLIC_SIZE: usize = PLIC_SIZE;
/// Total PLIC source slots on `ruscv-ref-soc` (`0` reserved; `1..=63` usable).
pub const REF_SOC_PLIC_NUM_SOURCES: u32 = 64;

/// Byte-only NS16550A `Uart16550` base address (`ruscv-ref-soc`).
pub const REF_SOC_UART_BASE: u64 = 0x1000_0000;
/// `Uart16550` window size in bytes (`0x100`).
pub const REF_SOC_UART_SIZE: usize = 0x100;
/// PLIC external interrupt source ID for `Uart16550`.
pub const REF_SOC_PLIC_UART_SOURCE: u32 = 10;

/// Optional `VirtioMmioBlk` base address (`ruscv-ref-soc`).
pub const REF_SOC_VIRTIO_BLK_BASE: u64 = 0x1000_1000;
/// `VirtioMmioBlk` window size in bytes (`0x1000`).
pub const REF_SOC_VIRTIO_BLK_SIZE: usize = VIRTIO_MMIO_SIZE;
/// PLIC external interrupt source ID for `VirtioMmioBlk`.
pub const REF_SOC_PLIC_VIRTIO_BLK_SOURCE: u32 = 8;

/// Reference Custom Vendor DMA/IRQ Accelerator IP base address.
pub const REF_SOC_DMA_BASE: u64 = 0x1001_0000;
/// Reference Custom Vendor DMA/IRQ Accelerator IP window size (`4 KiB`).
pub const REF_SOC_DMA_SIZE: usize = 0x1000;
/// PLIC external interrupt source ID for `RefDmaAccel`.
pub const REF_SOC_PLIC_DMA_SOURCE: u32 = 16;

/// Read-only `BootFlash` window base address (`ruscv-ref-soc`).
pub const REF_SOC_BOOT_FLASH_BASE: u64 = 0x2000_0000;
/// `BootFlash` window size in bytes (`32 MiB`).
pub const REF_SOC_BOOT_FLASH_SIZE: usize = 32 * 1024 * 1024;

/// Fixed shared coherent DRAM base address (`ruscv-ref-soc`).
pub const REF_SOC_RAM_BASE: u64 = 0x8000_0000;

/// Magic value (`b"RVSFLASH"` little-endian) at offset `0x00` of `BootFlash`.
pub const REF_SOC_BOOT_FLASH_HEADER_MAGIC: u64 = u64::from_le_bytes(*b"RVSFLASH");
/// Current [`BootFlashHeader`] format version.
pub const REF_SOC_BOOT_FLASH_HEADER_VERSION: u32 = 1;
/// Serialized byte length of [`BootFlashHeader`].
pub const REF_SOC_BOOT_FLASH_HEADER_SIZE: usize = 64;
/// Default Linux kernel load offset relative to `REF_SOC_RAM_BASE` (`0x8020_0000`).
pub const REF_SOC_DEFAULT_KERNEL_LOAD_OFFSET: u32 = 0x0020_0000;

/// Reset cause codes reported by `CrgSyscon` `RESET_CAUSE` (`0x00C`).
pub mod reset_cause {
    pub const NONE: u32 = 0;
    pub const POR: u32 = 1;
    pub const SW_RESET: u32 = 2;
    pub const WDT_RESET: u32 = 3;
    pub const NDM_RESET: u32 = 4;
}

/// Register offsets within `CrgSyscon` (`0x0010_0000`, `4 KiB`).
pub mod crg_reg {
    pub const SYSCON_POWEROFF: u64 = 0x000;
    pub const SYSCON_REBOOT: u64 = 0x004;
    pub const CLK_PLL_STATUS: u64 = 0x008;
    pub const RESET_CAUSE: u64 = 0x00C;
    pub const BOOT_STRAPS_LO: u64 = 0x010;
    pub const BOOT_STRAPS_HI: u64 = 0x014;
    pub const WDT_CTRL: u64 = 0x020;
    pub const WDT_LOAD: u64 = 0x028;
    pub const WDT_LOAD_HI: u64 = 0x02C;
    pub const WDT_KICK: u64 = 0x030;
    pub const WDT_REMAINING: u64 = 0x038;
    pub const WDT_REMAINING_HI: u64 = 0x03C;
    pub const HART_WINDOW_BASE: u64 = 0x100;
    pub const HART_WINDOW_STRIDE: u64 = 0x10;
    pub const HART_BOOT_ADDR_OFF: u64 = 0x00;
    pub const HART_BOOT_ADDR_HI_OFF: u64 = 0x04;
    pub const HART_CTRL_OFF: u64 = 0x08;

    /// `CLK_PLL_STATUS` locked/ready bits (`PLL_LOCKED | CLK_READY`).
    pub const CLK_PLL_LOCKED_READY: u32 = 0x3;
    /// `WDT_CTRL` enable bit.
    pub const WDT_CTRL_ENABLE: u32 = 1 << 0;
    /// `HART_CTRL[h]` command/state: parked (`0`).
    pub const HART_CTRL_PARKED: u32 = 0;
    /// `HART_CTRL[h]` command/state: start / running (`1`).
    pub const HART_CTRL_START: u32 = 1;
    /// `HART_CTRL[h]` command: stop (`2`).
    pub const HART_CTRL_STOP: u32 = 2;
    /// Default watchdog load ticks when reset.
    pub const DEFAULT_WDT_LOAD: u64 = 10_000_000;
}

/// Register offsets and constants within `RefDmaAccel` (`0x1001_0000`, `4 KiB`).
pub mod ref_dma_reg {
    pub const DEV_ID: u64 = 0x00;
    pub const VERSION: u64 = 0x04;
    pub const SRC_ADDR: u64 = 0x08;
    pub const SRC_ADDR_HI: u64 = 0x0C;
    pub const DST_ADDR: u64 = 0x10;
    pub const DST_ADDR_HI: u64 = 0x14;
    pub const LEN: u64 = 0x18;
    pub const CTRL: u64 = 0x1C;
    pub const STATUS: u64 = 0x20;
    pub const XOR_KEY: u64 = 0x24;
    pub const CRC32: u64 = 0x28;
    pub const XFER_COUNT: u64 = 0x2C;

    /// Device ID magic (`"RVDM"` in big-endian human order).
    pub const DEV_ID_MAGIC: u32 = 0x5256_444D;
    /// Device version (`1.0.0`).
    pub const VERSION_VALUE: u32 = 0x0001_0000;

    /// `CTRL` bit 0: start transfer (self-clearing).
    pub const CTRL_START: u32 = 1 << 0;
    /// `CTRL` bits `2:1`: operation select shift.
    pub const CTRL_OP_SHIFT: u32 = 1;
    /// `CTRL` bits `2:1`: operation select mask (unshifted).
    pub const CTRL_OP_MASK: u32 = 0x3;
    /// `CTRL` bit 3: assert level IRQ on `STATUS.DONE`.
    pub const CTRL_IRQ_EN: u32 = 1 << 3;

    /// Operation `0`: byte-for-byte copy (also updates `CRC32`).
    pub const OP_COPY: u32 = 0;
    /// Operation `1`: XOR each byte with `XOR_KEY` (little-endian repeating 4 bytes).
    pub const OP_XOR_KEY: u32 = 1;
    /// Operation `2`: copy and compute IEEE 802.3 CRC32.
    pub const OP_CRC32_COPY: u32 = 2;

    /// `STATUS` bit 0 (RW1C): transfer done.
    pub const STATUS_DONE: u32 = 1 << 0;
    /// `STATUS` bit 1 (RW1C): error latched.
    pub const STATUS_ERR: u32 = 1 << 1;
    /// `STATUS` bit 2 (RO): mirror of `DONE && IRQ_EN`.
    pub const STATUS_IRQ_PENDING: u32 = 1 << 2;
}

/// Schema version of an immutable BootRom/BootFlash payload section.
pub(crate) const BOOT_PAYLOAD_SNAPSHOT_SCHEMA_VERSION: u32 = 1;
/// Schema version of the CrgSyscon state section.
pub(crate) const CRG_SYSCON_SNAPSHOT_SCHEMA_VERSION: u32 = 1;
/// Schema version of the Reference DMA accelerator state section.
pub(crate) const REF_DMA_SNAPSHOT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
struct BootDeviceMarker {
    len: u64,
}

impl BootDeviceMarker {
    fn encode(&self) -> Vec<u8> {
        let mut w = SnapshotWriter::new();
        w.write_u32(BOOT_PAYLOAD_SNAPSHOT_SCHEMA_VERSION);
        w.write_u64(self.len);
        w.into_bytes()
    }

    fn decode(
        schema_version: u32,
        bytes: &[u8],
        expected_len: usize,
    ) -> Result<Self, SnapshotError> {
        if schema_version != BOOT_PAYLOAD_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: BOOT_PAYLOAD_SNAPSHOT_SCHEMA_VERSION,
                found: schema_version,
            });
        }
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != BOOT_PAYLOAD_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: BOOT_PAYLOAD_SNAPSHOT_SCHEMA_VERSION,
                found: version,
            });
        }
        let len = r.read_u64()?;
        r.finish()?;
        if len != expected_len as u64 {
            return Err(SnapshotError::malformed(format!(
                "immutable boot payload length {len} conflicts with configured length {expected_len}"
            )));
        }
        Ok(Self { len })
    }
}

/// Plain snapshot of mutable `CrgSyscon` state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CrgSysconSnapshot {
    reset_cause: u32,
    wdt_enabled: bool,
    wdt_load: u64,
    wdt_deadline: Option<u64>,
    hart_boot_addr: [u64; MAX_SMP_HARTS],
    hart_running: [bool; MAX_SMP_HARTS],
}

impl CrgSysconSnapshot {
    fn encode(&self) -> Vec<u8> {
        let mut w = SnapshotWriter::new();
        w.write_u32(CRG_SYSCON_SNAPSHOT_SCHEMA_VERSION);
        w.write_u32(self.reset_cause);
        w.write_bool(self.wdt_enabled);
        w.write_u64(self.wdt_load);
        w.write_option_u64(self.wdt_deadline);
        for &addr in &self.hart_boot_addr {
            w.write_u64(addr);
        }
        for &running in &self.hart_running {
            w.write_bool(running);
        }
        w.into_bytes()
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != CRG_SYSCON_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: CRG_SYSCON_SNAPSHOT_SCHEMA_VERSION,
                found: version,
            });
        }
        let reset_cause = r.read_u32()?;
        if reset_cause > reset_cause::NDM_RESET {
            return Err(SnapshotError::malformed(format!(
                "CrgSyscon reset_cause {reset_cause} is invalid"
            )));
        }
        let wdt_enabled = r.read_bool()?;
        let wdt_load = r.read_u64()?;
        let wdt_deadline = r.read_option_u64()?;
        if wdt_enabled != wdt_deadline.is_some() {
            return Err(SnapshotError::malformed(
                "CrgSyscon watchdog enable and deadline disagree",
            ));
        }
        let mut hart_boot_addr = [0u64; MAX_SMP_HARTS];
        for slot in &mut hart_boot_addr {
            *slot = r.read_u64()?;
        }
        let mut hart_running = [false; MAX_SMP_HARTS];
        for slot in &mut hart_running {
            *slot = r.read_bool()?;
        }
        r.finish()?;
        Ok(Self {
            reset_cause,
            wdt_enabled,
            wdt_load,
            wdt_deadline,
            hart_boot_addr,
            hart_running,
        })
    }
}

/// Plain snapshot of mutable `RefDmaAccel` state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RefDmaSnapshot {
    src_addr: u64,
    dst_addr: u64,
    len: u32,
    op: u32,
    irq_en: bool,
    status_done: bool,
    status_err: bool,
    xor_key: u32,
    crc32: u32,
    xfer_count: u32,
}

impl RefDmaSnapshot {
    fn encode(&self) -> Vec<u8> {
        let mut w = SnapshotWriter::new();
        w.write_u32(REF_DMA_SNAPSHOT_SCHEMA_VERSION);
        w.write_u64(self.src_addr);
        w.write_u64(self.dst_addr);
        w.write_u32(self.len);
        w.write_u32(self.op);
        w.write_bool(self.irq_en);
        w.write_bool(self.status_done);
        w.write_bool(self.status_err);
        w.write_u32(self.xor_key);
        w.write_u32(self.crc32);
        w.write_u32(self.xfer_count);
        w.into_bytes()
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != REF_DMA_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: REF_DMA_SNAPSHOT_SCHEMA_VERSION,
                found: version,
            });
        }
        let src_addr = r.read_u64()?;
        let dst_addr = r.read_u64()?;
        let len = r.read_u32()?;
        let op = r.read_u32()?;
        if op > ref_dma_reg::OP_CRC32_COPY {
            return Err(SnapshotError::malformed(format!(
                "ref-dma-accel snapshot OP {op} is invalid"
            )));
        }
        let irq_en = r.read_bool()?;
        let status_done = r.read_bool()?;
        let status_err = r.read_bool()?;
        let xor_key = r.read_u32()?;
        let crc32 = r.read_u32()?;
        let xfer_count = r.read_u32()?;
        r.finish()?;
        Ok(Self {
            src_addr,
            dst_addr,
            len,
            op,
            irq_en,
            status_done,
            status_err,
            xor_key,
            crc32,
            xfer_count,
        })
    }
}

/// Deterministic 64-byte little-endian `BootFlash` payload header layout
/// placed at offset `0x0000` of the `0x2000_0000` window for M8-B's `BootRom`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootFlashHeader {
    pub magic: u64,
    pub version: u32,
    pub flags: u32,
    pub opensbi_offset: u32,
    pub opensbi_size: u32,
    pub dtb_offset: u32,
    pub dtb_size: u32,
    pub kernel_offset: u32,
    pub kernel_size: u32,
    pub initrd_offset: u32,
    pub initrd_size: u32,
    pub kernel_load_offset: u32,
    pub reserved: u32,
    pub reserved2: u64,
}

impl Default for BootFlashHeader {
    fn default() -> Self {
        Self {
            magic: REF_SOC_BOOT_FLASH_HEADER_MAGIC,
            version: REF_SOC_BOOT_FLASH_HEADER_VERSION,
            flags: 0,
            opensbi_offset: 0,
            opensbi_size: 0,
            dtb_offset: 0,
            dtb_size: 0,
            kernel_offset: 0,
            kernel_size: 0,
            initrd_offset: 0,
            initrd_size: 0,
            kernel_load_offset: REF_SOC_DEFAULT_KERNEL_LOAD_OFFSET,
            reserved: 0,
            reserved2: 0,
        }
    }
}

impl BootFlashHeader {
    /// Serializes this header into its 64-byte little-endian representation.
    pub fn to_bytes(self) -> [u8; REF_SOC_BOOT_FLASH_HEADER_SIZE] {
        let mut out = [0u8; REF_SOC_BOOT_FLASH_HEADER_SIZE];
        out[0x00..0x08].copy_from_slice(&self.magic.to_le_bytes());
        out[0x08..0x0C].copy_from_slice(&self.version.to_le_bytes());
        out[0x0C..0x10].copy_from_slice(&self.flags.to_le_bytes());
        out[0x10..0x14].copy_from_slice(&self.opensbi_offset.to_le_bytes());
        out[0x14..0x18].copy_from_slice(&self.opensbi_size.to_le_bytes());
        out[0x18..0x1C].copy_from_slice(&self.dtb_offset.to_le_bytes());
        out[0x1C..0x20].copy_from_slice(&self.dtb_size.to_le_bytes());
        out[0x20..0x24].copy_from_slice(&self.kernel_offset.to_le_bytes());
        out[0x24..0x28].copy_from_slice(&self.kernel_size.to_le_bytes());
        out[0x28..0x2C].copy_from_slice(&self.initrd_offset.to_le_bytes());
        out[0x2C..0x30].copy_from_slice(&self.initrd_size.to_le_bytes());
        out[0x30..0x34].copy_from_slice(&self.kernel_load_offset.to_le_bytes());
        out[0x34..0x38].copy_from_slice(&self.reserved.to_le_bytes());
        out[0x38..0x40].copy_from_slice(&self.reserved2.to_le_bytes());
        out
    }

    /// Parses and validates a 64-byte little-endian header.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < REF_SOC_BOOT_FLASH_HEADER_SIZE {
            return Err(format!(
                "BootFlash header too short: {} bytes (need {})",
                bytes.len(),
                REF_SOC_BOOT_FLASH_HEADER_SIZE
            ));
        }
        let u32_at = |off: usize| u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
        let u64_at = |off: usize| u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
        let magic = u64_at(0x00);
        if magic != REF_SOC_BOOT_FLASH_HEADER_MAGIC {
            return Err(format!(
                "invalid BootFlash header magic {magic:#018x} (expected {REF_SOC_BOOT_FLASH_HEADER_MAGIC:#018x})"
            ));
        }
        let version = u32_at(0x08);
        if version != REF_SOC_BOOT_FLASH_HEADER_VERSION {
            return Err(format!(
                "unsupported BootFlash header version {version} (expected {REF_SOC_BOOT_FLASH_HEADER_VERSION})"
            ));
        }
        Ok(Self {
            magic,
            version,
            flags: u32_at(0x0C),
            opensbi_offset: u32_at(0x10),
            opensbi_size: u32_at(0x14),
            dtb_offset: u32_at(0x18),
            dtb_size: u32_at(0x1C),
            kernel_offset: u32_at(0x20),
            kernel_size: u32_at(0x24),
            initrd_offset: u32_at(0x28),
            initrd_size: u32_at(0x2C),
            kernel_load_offset: u32_at(0x30),
            reserved: u32_at(0x34),
            reserved2: u64_at(0x38),
        })
    }
}

fn read_rom_bytes(
    name: &'static str,
    bytes: &[u8],
    window_size: u64,
    offset: u64,
    width: PhysicalWidth,
) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
    let w = width.bytes();
    if !offset.is_multiple_of(w as u64) {
        return Err(PhysicalBackendError::target(
            PhysicalTargetRejectionReason::TargetError,
            format!("{name} access at offset {offset:#x} is not {w}-byte aligned"),
        ));
    }
    let Some(end) = offset.checked_add(w as u64) else {
        return Err(PhysicalBackendError::target(
            PhysicalTargetRejectionReason::RangeOverflow,
            format!("{name} access overflows address space"),
        ));
    };
    if end > window_size {
        return Err(PhysicalBackendError::target(
            PhysicalTargetRejectionReason::Unmapped,
            format!("{name} access [{offset:#x}, {end:#x}) exceeds window size {window_size:#x}"),
        ));
    }
    let mut out = [0u8; 8];
    let start = offset as usize;
    if start < bytes.len() {
        let avail = (bytes.len() - start).min(w);
        out[..avail].copy_from_slice(&bytes[start..start + avail]);
    }
    Ok(PhysicalResponseBytes::from_slice(&out[..w]))
}

struct RomBacking {
    bytes: Arc<[u8]>,
    size: u64,
}

impl RomBacking {
    fn new(type_name: &'static str, bytes: Arc<[u8]>, max_size: usize) -> Result<Self, String> {
        if bytes.len() > max_size {
            return Err(format!(
                "{type_name} image size {} bytes exceeds {max_size}-byte window",
                bytes.len()
            ));
        }
        Ok(Self {
            bytes,
            size: max_size as u64,
        })
    }

    fn bytes(&self) -> &Arc<[u8]> {
        &self.bytes
    }

    fn snapshot_state(&self) -> Result<SnapshotSection, SnapshotError> {
        let RomBacking { bytes, size } = self;
        let _ = size;
        Ok(SnapshotSection::new(
            BOOT_PAYLOAD_SNAPSHOT_SCHEMA_VERSION,
            BootDeviceMarker {
                len: bytes.len() as u64,
            }
            .encode(),
        ))
    }

    fn restore_state(&mut self, schema_version: u32, bytes: &[u8]) -> Result<(), SnapshotError> {
        BootDeviceMarker::decode(schema_version, bytes, self.bytes.len())?;
        Ok(())
    }
}

/// Executable, write-protected `BootRom` (`0x0001_0000`, `64 KiB`).
pub struct BootRom(RomBacking);

impl BootRom {
    /// Constructs a `BootRom` backed by immutable `bytes` (zero-padded to
    /// [`REF_SOC_BOOT_ROM_SIZE`]; fails closed if `bytes.len() > 64 KiB`).
    pub fn new(bytes: Arc<[u8]>) -> Result<Self, String> {
        RomBacking::new("BootRom", bytes, REF_SOC_BOOT_ROM_SIZE).map(Self)
    }

    /// Raw payload bytes loaded into this ROM.
    pub fn bytes(&self) -> &Arc<[u8]> {
        self.0.bytes()
    }
}

impl MmioDevice for BootRom {
    fn name(&self) -> &'static str {
        "boot-rom"
    }

    fn size(&self) -> u64 {
        self.0.size
    }

    fn supports_fetch(&self) -> bool {
        true
    }

    fn reset(&mut self, _kind: ResetKind) {}

    fn read(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        _access: PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
        read_rom_bytes("boot-rom", &self.0.bytes, self.0.size, offset, width)
    }

    fn write(
        &mut self,
        _offset: u64,
        _width: PhysicalWidth,
        _payload: &[u8],
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        Err(PhysicalBackendError::target(
            PhysicalTargetRejectionReason::PermissionDenied,
            "boot-rom is read-only",
        ))
    }

    fn snapshot_state(&self) -> Result<SnapshotSection, SnapshotError> {
        self.0.snapshot_state()
    }

    fn restore_state(&mut self, schema_version: u32, bytes: &[u8]) -> Result<(), SnapshotError> {
        self.0.restore_state(schema_version, bytes)
    }
}

/// Non-executable, read-only `BootFlash` data window (`0x2000_0000`, `32 MiB`).
pub struct BootFlash(RomBacking);

impl BootFlash {
    /// Constructs a `BootFlash` backed by immutable `bytes` (zero-padded to
    /// [`REF_SOC_BOOT_FLASH_SIZE`]; fails closed if `bytes.len() > 32 MiB`).
    pub fn new(bytes: Arc<[u8]>) -> Result<Self, String> {
        RomBacking::new("BootFlash", bytes, REF_SOC_BOOT_FLASH_SIZE).map(Self)
    }

    /// Raw payload bytes stored in this flash window.
    pub fn bytes(&self) -> &Arc<[u8]> {
        self.0.bytes()
    }
}

impl MmioDevice for BootFlash {
    fn name(&self) -> &'static str {
        "boot-flash"
    }

    fn size(&self) -> u64 {
        self.0.size
    }

    fn reset(&mut self, _kind: ResetKind) {}

    fn read(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        access: PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
        if access == PhysicalAccessKind::Fetch {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                "boot-flash does not support instruction fetches",
            ));
        }
        read_rom_bytes("boot-flash", &self.0.bytes, self.0.size, offset, width)
    }

    fn write(
        &mut self,
        _offset: u64,
        _width: PhysicalWidth,
        _payload: &[u8],
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        Err(PhysicalBackendError::target(
            PhysicalTargetRejectionReason::PermissionDenied,
            "boot-flash is read-only",
        ))
    }

    fn snapshot_state(&self) -> Result<SnapshotSection, SnapshotError> {
        self.0.snapshot_state()
    }

    fn restore_state(&mut self, schema_version: u32, bytes: &[u8]) -> Result<(), SnapshotError> {
        self.0.restore_state(schema_version, bytes)
    }
}

/// Clock, Reset, Watchdog, Straps, and Secondary-Hart Control (`0x0010_0000`, `4 KiB`).
pub struct CrgSyscon {
    num_harts: u32,
    reset_vector: u64,
    boot_straps: u64,
    secondary_running_at_reset: bool,
    reset_cause: u32,
    wdt_enabled: bool,
    wdt_load: u64,
    wdt_deadline: Option<u64>,
    hart_boot_addr: [u64; MAX_SMP_HARTS],
    hart_running: [bool; MAX_SMP_HARTS],
}

impl CrgSyscon {
    /// Creates a new `CrgSyscon` for `num_harts` harts initialized for `reset_kind`.
    pub fn new(
        num_harts: u32,
        reset_vector: u64,
        boot_straps: u64,
        secondary_running_at_reset: bool,
        reset_kind: ResetKind,
    ) -> Result<Self, String> {
        if num_harts == 0 || num_harts as usize > MAX_SMP_HARTS {
            return Err(format!(
                "CrgSyscon invalid num_harts {num_harts}; expected 1..={MAX_SMP_HARTS}"
            ));
        }
        let mut dev = Self {
            num_harts,
            reset_vector,
            boot_straps,
            secondary_running_at_reset,
            reset_cause: reset_cause::POR,
            wdt_enabled: false,
            wdt_load: crg_reg::DEFAULT_WDT_LOAD,
            wdt_deadline: None,
            hart_boot_addr: [reset_vector; MAX_SMP_HARTS],
            hart_running: [false; MAX_SMP_HARTS],
        };
        dev.reset(reset_kind);
        Ok(dev)
    }

    /// Current latched `RESET_CAUSE` register value.
    pub fn reset_cause(&self) -> u32 {
        self.reset_cause
    }

    fn check_width_align(
        offset: u64,
        width: PhysicalWidth,
        allow_64: bool,
    ) -> Result<usize, PhysicalBackendError> {
        let w = width.bytes();
        if !(w == 4 || (allow_64 && w == 8)) {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedWidth,
                format!("crg-syscon offset {offset:#x} does not support {w}-byte access"),
            ));
        }
        if !offset.is_multiple_of(w as u64) {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::TargetError,
                format!("crg-syscon access at offset {offset:#x} is not {w}-byte aligned"),
            ));
        }
        Ok(w)
    }

    fn decode_hart_slot(&self, offset: u64) -> Result<(usize, u64), PhysicalBackendError> {
        let rel = offset - crg_reg::HART_WINDOW_BASE;
        let hart = rel / crg_reg::HART_WINDOW_STRIDE;
        let reg = rel % crg_reg::HART_WINDOW_STRIDE;
        if hart >= u64::from(self.num_harts) {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::Unmapped,
                format!(
                    "crg-syscon hart index {hart} out of range (num_harts={})",
                    self.num_harts
                ),
            ));
        }
        Ok((hart as usize, reg))
    }

    fn encode_response(value: u64, w: usize) -> PhysicalResponseBytes {
        let bytes = value.to_le_bytes();
        PhysicalResponseBytes::from_slice(&bytes[..w])
    }
}

impl MmioDevice for CrgSyscon {
    fn name(&self) -> &'static str {
        "crg-syscon"
    }

    fn size(&self) -> u64 {
        REF_SOC_CRG_SYSCON_SIZE as u64
    }

    fn reset(&mut self, kind: ResetKind) {
        self.reset_cause = match kind {
            ResetKind::Por => reset_cause::POR,
            ResetKind::Software => reset_cause::SW_RESET,
            ResetKind::Watchdog => reset_cause::WDT_RESET,
            ResetKind::Ndm => reset_cause::NDM_RESET,
        };
        self.wdt_enabled = false;
        self.wdt_load = crg_reg::DEFAULT_WDT_LOAD;
        self.wdt_deadline = None;
        for h in 0..MAX_SMP_HARTS {
            self.hart_boot_addr[h] = self.reset_vector;
            self.hart_running[h] = if h == 0 {
                true
            } else if h < self.num_harts as usize {
                self.secondary_running_at_reset
            } else {
                false
            };
        }
    }

    fn next_deadline(&self) -> Option<u64> {
        self.wdt_deadline
    }

    fn on_time(
        &mut self,
        now_tick: u64,
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        if self.wdt_deadline.is_some_and(|d| d <= now_tick) {
            self.wdt_enabled = false;
            self.wdt_deadline = None;
            ctx.publish_event(PlatformEvent::WatchdogReset);
        }
        Ok(())
    }

    fn read(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        access: PhysicalAccessKind,
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
        if access == PhysicalAccessKind::Fetch {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                "crg-syscon does not support instruction fetches",
            ));
        }
        if offset >= crg_reg::HART_WINDOW_BASE {
            let (h, reg) = self.decode_hart_slot(offset)?;
            return match reg {
                crg_reg::HART_BOOT_ADDR_OFF => {
                    let w = Self::check_width_align(offset, width, true)?;
                    let val = self.hart_boot_addr[h];
                    Ok(Self::encode_response(val, w))
                }
                crg_reg::HART_BOOT_ADDR_HI_OFF => {
                    let w = Self::check_width_align(offset, width, false)?;
                    let val = self.hart_boot_addr[h] >> 32;
                    Ok(Self::encode_response(val, w))
                }
                crg_reg::HART_CTRL_OFF => {
                    let w = Self::check_width_align(offset, width, false)?;
                    let val = u64::from(self.hart_running[h]);
                    Ok(Self::encode_response(val, w))
                }
                _ => Err(PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::Unmapped,
                    format!("unmapped crg-syscon offset {offset:#x}"),
                )),
            };
        }
        match offset {
            crg_reg::SYSCON_POWEROFF | crg_reg::SYSCON_REBOOT | crg_reg::WDT_KICK => {
                let w = Self::check_width_align(offset, width, false)?;
                Ok(Self::encode_response(0, w))
            }
            crg_reg::CLK_PLL_STATUS => {
                let w = Self::check_width_align(offset, width, false)?;
                Ok(Self::encode_response(
                    u64::from(crg_reg::CLK_PLL_LOCKED_READY),
                    w,
                ))
            }
            crg_reg::RESET_CAUSE => {
                let w = Self::check_width_align(offset, width, false)?;
                Ok(Self::encode_response(u64::from(self.reset_cause), w))
            }
            crg_reg::BOOT_STRAPS_LO => {
                let w = Self::check_width_align(offset, width, true)?;
                Ok(Self::encode_response(self.boot_straps, w))
            }
            crg_reg::BOOT_STRAPS_HI => {
                let w = Self::check_width_align(offset, width, false)?;
                Ok(Self::encode_response(self.boot_straps >> 32, w))
            }
            crg_reg::WDT_CTRL => {
                let w = Self::check_width_align(offset, width, false)?;
                Ok(Self::encode_response(u64::from(self.wdt_enabled), w))
            }
            crg_reg::WDT_LOAD => {
                let w = Self::check_width_align(offset, width, true)?;
                Ok(Self::encode_response(self.wdt_load.max(1), w))
            }
            crg_reg::WDT_LOAD_HI => {
                let w = Self::check_width_align(offset, width, false)?;
                Ok(Self::encode_response(self.wdt_load.max(1) >> 32, w))
            }
            crg_reg::WDT_REMAINING => {
                let w = Self::check_width_align(offset, width, true)?;
                let rem = self
                    .wdt_deadline
                    .map_or(0, |d| d.saturating_sub(ctx.virtual_time()));
                Ok(Self::encode_response(rem, w))
            }
            crg_reg::WDT_REMAINING_HI => {
                let w = Self::check_width_align(offset, width, false)?;
                let rem = self
                    .wdt_deadline
                    .map_or(0, |d| d.saturating_sub(ctx.virtual_time()));
                Ok(Self::encode_response(rem >> 32, w))
            }
            _ => Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::Unmapped,
                format!("unmapped crg-syscon offset {offset:#x}"),
            )),
        }
    }

    fn write(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        payload: &[u8],
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        let decode_u64 = |p: &[u8]| {
            let mut raw = [0u8; 8];
            let n = p.len().min(8);
            raw[..n].copy_from_slice(&p[..n]);
            u64::from_le_bytes(raw)
        };
        if offset >= crg_reg::HART_WINDOW_BASE {
            let (h, reg) = self.decode_hart_slot(offset)?;
            return match reg {
                crg_reg::HART_BOOT_ADDR_OFF => {
                    let w = Self::check_width_align(offset, width, true)?;
                    if h == 0 {
                        return Err(PhysicalBackendError::target(
                            PhysicalTargetRejectionReason::PermissionDenied,
                            "crg-syscon hart 0 boot_addr is read-only",
                        ));
                    }
                    let val = decode_u64(payload);
                    if w == 8 {
                        self.hart_boot_addr[h] = val;
                    } else {
                        self.hart_boot_addr[h] =
                            (self.hart_boot_addr[h] & 0xFFFF_FFFF_0000_0000) | (val & 0xFFFF_FFFF);
                    }
                    Ok(())
                }
                crg_reg::HART_BOOT_ADDR_HI_OFF => {
                    let _ = Self::check_width_align(offset, width, false)?;
                    if h == 0 {
                        return Err(PhysicalBackendError::target(
                            PhysicalTargetRejectionReason::PermissionDenied,
                            "crg-syscon hart 0 boot_addr is read-only",
                        ));
                    }
                    let hi = decode_u64(payload) & 0xFFFF_FFFF;
                    self.hart_boot_addr[h] = (self.hart_boot_addr[h] & 0xFFFF_FFFF) | (hi << 32);
                    Ok(())
                }
                crg_reg::HART_CTRL_OFF => {
                    let _ = Self::check_width_align(offset, width, false)?;
                    if h == 0 {
                        return Err(PhysicalBackendError::target(
                            PhysicalTargetRejectionReason::PermissionDenied,
                            "crg-syscon hart 0 hart_ctrl is read-only",
                        ));
                    }
                    let cmd = decode_u64(payload) as u32;
                    match cmd {
                        crg_reg::HART_CTRL_START => {
                            if !self.hart_running[h] {
                                self.hart_running[h] = true;
                                ctx.publish_event(PlatformEvent::HartControl(
                                    HartControlAction::Start {
                                        hart_id: h as u32,
                                        start_pc: self.hart_boot_addr[h],
                                    },
                                ));
                            }
                            Ok(())
                        }
                        crg_reg::HART_CTRL_STOP => {
                            if self.hart_running[h] {
                                self.hart_running[h] = false;
                                ctx.publish_event(PlatformEvent::HartControl(
                                    HartControlAction::Stop { hart_id: h as u32 },
                                ));
                            }
                            Ok(())
                        }
                        _ => Err(PhysicalBackendError::target(
                            PhysicalTargetRejectionReason::TargetError,
                            format!("invalid crg-syscon hart_ctrl command {cmd:#x}"),
                        )),
                    }
                }
                _ => Err(PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::Unmapped,
                    format!("unmapped crg-syscon offset {offset:#x}"),
                )),
            };
        }
        match offset {
            crg_reg::SYSCON_POWEROFF => {
                let _ = Self::check_width_align(offset, width, false)?;
                let value = decode_u64(payload) as u32;
                let event = match value & 0xFFFF {
                    SYSCON_FINISHER_PASS => Some(PlatformEvent::SysconPoweroff(0)),
                    SYSCON_FINISHER_FAIL => {
                        let code = value >> 16;
                        Some(PlatformEvent::SysconPoweroff(if code == 0 {
                            1
                        } else {
                            code
                        }))
                    }
                    SYSCON_FINISHER_RESET => Some(PlatformEvent::SysconReset),
                    _ => None,
                };
                if let Some(ev) = event {
                    ctx.publish_event(ev);
                }
                Ok(())
            }
            crg_reg::SYSCON_REBOOT => {
                let _ = Self::check_width_align(offset, width, false)?;
                let value = decode_u64(payload) as u32;
                if value & 0xFFFF == SYSCON_FINISHER_RESET {
                    ctx.publish_event(PlatformEvent::SysconReset);
                }
                Ok(())
            }
            crg_reg::CLK_PLL_STATUS
            | crg_reg::BOOT_STRAPS_LO
            | crg_reg::BOOT_STRAPS_HI
            | crg_reg::WDT_REMAINING
            | crg_reg::WDT_REMAINING_HI => {
                let allow_64 = matches!(offset, crg_reg::BOOT_STRAPS_LO | crg_reg::WDT_REMAINING);
                let _ = Self::check_width_align(offset, width, allow_64)?;
                Err(PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::PermissionDenied,
                    format!("crg-syscon register at offset {offset:#x} is read-only"),
                ))
            }
            crg_reg::RESET_CAUSE => {
                let _ = Self::check_width_align(offset, width, false)?;
                let value = decode_u64(payload) as u32;
                if (value & self.reset_cause) != 0 {
                    self.reset_cause = reset_cause::NONE;
                }
                Ok(())
            }
            crg_reg::WDT_CTRL => {
                let _ = Self::check_width_align(offset, width, false)?;
                let value = decode_u64(payload) as u32;
                if (value & crg_reg::WDT_CTRL_ENABLE) != 0 {
                    let load = self.wdt_load.max(1);
                    let deadline = ctx.virtual_time().checked_add(load).ok_or_else(|| {
                        PhysicalBackendError::target(
                            PhysicalTargetRejectionReason::TargetError,
                            "watchdog deadline overflows virtual_time",
                        )
                    })?;
                    self.wdt_enabled = true;
                    self.wdt_deadline = Some(deadline);
                } else {
                    self.wdt_enabled = false;
                    self.wdt_deadline = None;
                }
                Ok(())
            }
            crg_reg::WDT_LOAD => {
                let w = Self::check_width_align(offset, width, true)?;
                let val = decode_u64(payload);
                // Clamp full 64-bit writes immediately. Store raw low 32 bits
                // on 32-bit writes so a split 64-bit write with low word 0
                // (e.g. 0x1_0000_0000) is not corrupted before WDT_LOAD_HI;
                // reads, WDT_CTRL enable, and WDT_KICK clamp to >= 1.
                self.wdt_load = if w == 8 {
                    val.max(1)
                } else {
                    (self.wdt_load & 0xFFFF_FFFF_0000_0000) | (val & 0xFFFF_FFFF)
                };
                Ok(())
            }
            crg_reg::WDT_LOAD_HI => {
                let _ = Self::check_width_align(offset, width, false)?;
                let hi = decode_u64(payload) & 0xFFFF_FFFF;
                self.wdt_load = (self.wdt_load & 0xFFFF_FFFF) | (hi << 32);
                Ok(())
            }
            crg_reg::WDT_KICK => {
                let _ = Self::check_width_align(offset, width, false)?;
                if self.wdt_enabled {
                    let load = self.wdt_load.max(1);
                    let deadline = ctx.virtual_time().checked_add(load).ok_or_else(|| {
                        PhysicalBackendError::target(
                            PhysicalTargetRejectionReason::TargetError,
                            "watchdog deadline overflows virtual_time",
                        )
                    })?;
                    self.wdt_deadline = Some(deadline);
                }
                Ok(())
            }
            _ => Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::Unmapped,
                format!("unmapped crg-syscon offset {offset:#x}"),
            )),
        }
    }

    fn snapshot_state(&self) -> Result<SnapshotSection, SnapshotError> {
        // Exhaustive classification of every CrgSyscon field without `..`.
        let CrgSyscon {
            num_harts,
            reset_vector,
            boot_straps,
            secondary_running_at_reset,
            reset_cause,
            wdt_enabled,
            wdt_load,
            wdt_deadline,
            hart_boot_addr,
            hart_running,
        } = self;
        let _ = (
            num_harts,
            reset_vector,
            boot_straps,
            secondary_running_at_reset,
        );
        if wdt_enabled != &wdt_deadline.is_some() {
            return Err(SnapshotError::malformed(
                "CrgSyscon live watchdog state is inconsistent",
            ));
        }
        Ok(SnapshotSection::new(
            CRG_SYSCON_SNAPSHOT_SCHEMA_VERSION,
            CrgSysconSnapshot {
                reset_cause: *reset_cause,
                wdt_enabled: *wdt_enabled,
                wdt_load: *wdt_load,
                wdt_deadline: *wdt_deadline,
                hart_boot_addr: *hart_boot_addr,
                hart_running: *hart_running,
            }
            .encode(),
        ))
    }

    fn restore_state(&mut self, schema_version: u32, bytes: &[u8]) -> Result<(), SnapshotError> {
        if schema_version != CRG_SYSCON_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: CRG_SYSCON_SNAPSHOT_SCHEMA_VERSION,
                found: schema_version,
            });
        }
        let snapshot = CrgSysconSnapshot::decode(bytes)?;
        let CrgSyscon {
            num_harts,
            reset_vector,
            boot_straps: _,
            secondary_running_at_reset: _,
            reset_cause,
            wdt_enabled,
            wdt_load,
            wdt_deadline,
            hart_boot_addr,
            hart_running,
        } = self;
        validate_crg_syscon_snapshot(&snapshot, *num_harts, *reset_vector)?;
        *reset_cause = snapshot.reset_cause;
        *wdt_enabled = snapshot.wdt_enabled;
        *wdt_load = snapshot.wdt_load;
        *wdt_deadline = snapshot.wdt_deadline;
        *hart_boot_addr = snapshot.hart_boot_addr;
        *hart_running = snapshot.hart_running;
        Ok(())
    }
}

/// Computes the standard IEEE 802.3 CRC32 (reflected polynomial `0xEDB8_8320`).
pub fn ieee_crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Reference Custom Vendor DMA/IRQ Accelerator IP (`0x1001_0000`, `4 KiB`,
/// `DmaPolicy::RamOnly`, PLIC IRQ `16`).
#[derive(Default)]
pub struct RefDmaAccel {
    src_addr: u64,
    dst_addr: u64,
    len: u32,
    op: u32,
    irq_en: bool,
    status_done: bool,
    status_err: bool,
    xor_key: u32,
    crc32: u32,
    xfer_count: u32,
}

impl RefDmaAccel {
    /// Creates a new reset `RefDmaAccel` peripheral.
    pub fn new() -> Self {
        Self::default()
    }

    fn check_width_align(
        offset: u64,
        width: PhysicalWidth,
        allow_64: bool,
    ) -> Result<usize, PhysicalBackendError> {
        let w = width.bytes();
        if !(w == 4 || (allow_64 && w == 8)) {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedWidth,
                format!("ref-dma-accel offset {offset:#x} does not support {w}-byte access"),
            ));
        }
        if !offset.is_multiple_of(w as u64) {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::TargetError,
                format!("ref-dma-accel access at offset {offset:#x} is not {w}-byte aligned"),
            ));
        }
        Ok(w)
    }

    fn encode_response(value: u64, w: usize) -> PhysicalResponseBytes {
        let bytes = value.to_le_bytes();
        PhysicalResponseBytes::from_slice(&bytes[..w])
    }
}

impl MmioDevice for RefDmaAccel {
    fn name(&self) -> &'static str {
        "ref-dma-accel"
    }

    fn size(&self) -> u64 {
        REF_SOC_DMA_SIZE as u64
    }

    fn reset(&mut self, _kind: ResetKind) {
        *self = Self::default();
    }

    fn irq_mask(&self) -> u32 {
        u32::from(self.status_done && self.irq_en)
    }

    fn read(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        access: PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
        if access == PhysicalAccessKind::Fetch {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                "ref-dma-accel does not support instruction fetches",
            ));
        }
        match offset {
            ref_dma_reg::DEV_ID => {
                let w = Self::check_width_align(offset, width, false)?;
                Ok(Self::encode_response(
                    u64::from(ref_dma_reg::DEV_ID_MAGIC),
                    w,
                ))
            }
            ref_dma_reg::VERSION => {
                let w = Self::check_width_align(offset, width, false)?;
                Ok(Self::encode_response(
                    u64::from(ref_dma_reg::VERSION_VALUE),
                    w,
                ))
            }
            ref_dma_reg::SRC_ADDR => {
                let w = Self::check_width_align(offset, width, true)?;
                Ok(Self::encode_response(self.src_addr, w))
            }
            ref_dma_reg::SRC_ADDR_HI => {
                let w = Self::check_width_align(offset, width, false)?;
                Ok(Self::encode_response(self.src_addr >> 32, w))
            }
            ref_dma_reg::DST_ADDR => {
                let w = Self::check_width_align(offset, width, true)?;
                Ok(Self::encode_response(self.dst_addr, w))
            }
            ref_dma_reg::DST_ADDR_HI => {
                let w = Self::check_width_align(offset, width, false)?;
                Ok(Self::encode_response(self.dst_addr >> 32, w))
            }
            ref_dma_reg::LEN => {
                let w = Self::check_width_align(offset, width, false)?;
                Ok(Self::encode_response(u64::from(self.len), w))
            }
            ref_dma_reg::CTRL => {
                let w = Self::check_width_align(offset, width, false)?;
                let ctrl = ((self.op & ref_dma_reg::CTRL_OP_MASK) << ref_dma_reg::CTRL_OP_SHIFT)
                    | if self.irq_en {
                        ref_dma_reg::CTRL_IRQ_EN
                    } else {
                        0
                    };
                Ok(Self::encode_response(u64::from(ctrl), w))
            }
            ref_dma_reg::STATUS => {
                let w = Self::check_width_align(offset, width, false)?;
                let mut status = 0u32;
                if self.status_done {
                    status |= ref_dma_reg::STATUS_DONE;
                }
                if self.status_err {
                    status |= ref_dma_reg::STATUS_ERR;
                }
                if self.status_done && self.irq_en {
                    status |= ref_dma_reg::STATUS_IRQ_PENDING;
                }
                Ok(Self::encode_response(u64::from(status), w))
            }
            ref_dma_reg::XOR_KEY => {
                let w = Self::check_width_align(offset, width, false)?;
                Ok(Self::encode_response(u64::from(self.xor_key), w))
            }
            ref_dma_reg::CRC32 => {
                let w = Self::check_width_align(offset, width, false)?;
                Ok(Self::encode_response(u64::from(self.crc32), w))
            }
            ref_dma_reg::XFER_COUNT => {
                let w = Self::check_width_align(offset, width, false)?;
                Ok(Self::encode_response(u64::from(self.xfer_count), w))
            }
            _ => Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::Unmapped,
                format!("unmapped ref-dma-accel offset {offset:#x}"),
            )),
        }
    }

    fn write(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        payload: &[u8],
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        let decode_u64 = |p: &[u8]| {
            let mut raw = [0u8; 8];
            let n = p.len().min(8);
            raw[..n].copy_from_slice(&p[..n]);
            u64::from_le_bytes(raw)
        };
        match offset {
            ref_dma_reg::DEV_ID
            | ref_dma_reg::VERSION
            | ref_dma_reg::CRC32
            | ref_dma_reg::XFER_COUNT => {
                let _ = Self::check_width_align(offset, width, false)?;
                Err(PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::PermissionDenied,
                    format!("ref-dma-accel register at offset {offset:#x} is read-only"),
                ))
            }
            ref_dma_reg::SRC_ADDR => {
                let w = Self::check_width_align(offset, width, true)?;
                let val = decode_u64(payload);
                self.src_addr = if w == 8 {
                    val
                } else {
                    (self.src_addr & 0xFFFF_FFFF_0000_0000) | (val & 0xFFFF_FFFF)
                };
                Ok(())
            }
            ref_dma_reg::SRC_ADDR_HI => {
                let _ = Self::check_width_align(offset, width, false)?;
                let hi = decode_u64(payload) & 0xFFFF_FFFF;
                self.src_addr = (self.src_addr & 0xFFFF_FFFF) | (hi << 32);
                Ok(())
            }
            ref_dma_reg::DST_ADDR => {
                let w = Self::check_width_align(offset, width, true)?;
                let val = decode_u64(payload);
                self.dst_addr = if w == 8 {
                    val
                } else {
                    (self.dst_addr & 0xFFFF_FFFF_0000_0000) | (val & 0xFFFF_FFFF)
                };
                Ok(())
            }
            ref_dma_reg::DST_ADDR_HI => {
                let _ = Self::check_width_align(offset, width, false)?;
                let hi = decode_u64(payload) & 0xFFFF_FFFF;
                self.dst_addr = (self.dst_addr & 0xFFFF_FFFF) | (hi << 32);
                Ok(())
            }
            ref_dma_reg::LEN => {
                let _ = Self::check_width_align(offset, width, false)?;
                self.len = decode_u64(payload) as u32;
                Ok(())
            }
            ref_dma_reg::XOR_KEY => {
                let _ = Self::check_width_align(offset, width, false)?;
                self.xor_key = decode_u64(payload) as u32;
                Ok(())
            }
            ref_dma_reg::STATUS => {
                let _ = Self::check_width_align(offset, width, false)?;
                let val = decode_u64(payload) as u32;
                if (val & ref_dma_reg::STATUS_DONE) != 0 {
                    self.status_done = false;
                }
                if (val & ref_dma_reg::STATUS_ERR) != 0 {
                    self.status_err = false;
                }
                Ok(())
            }
            ref_dma_reg::CTRL => {
                let _ = Self::check_width_align(offset, width, false)?;
                let val = decode_u64(payload) as u32;
                let op = (val >> ref_dma_reg::CTRL_OP_SHIFT) & ref_dma_reg::CTRL_OP_MASK;
                if op > ref_dma_reg::OP_CRC32_COPY {
                    return Err(PhysicalBackendError::target(
                        PhysicalTargetRejectionReason::TargetError,
                        format!("invalid ref-dma-accel OP {op}"),
                    ));
                }
                let irq_en = (val & ref_dma_reg::CTRL_IRQ_EN) != 0;
                let start = (val & ref_dma_reg::CTRL_START) != 0;
                if !start {
                    self.op = op;
                    self.irq_en = irq_en;
                    return Ok(());
                }

                // ADR-0002 §§4–6 validation-before-commit: validate length and
                // BOTH RAM spans before mutating any register, RAM byte, or IRQ.
                let len = self.len as usize;
                if len == 0 || len > MAX_DMA_CHUNK_BYTES {
                    return Err(PhysicalBackendError::target(
                        PhysicalTargetRejectionReason::TargetError,
                        format!(
                            "invalid ref-dma-accel LEN {len}; expected 1..={MAX_DMA_CHUNK_BYTES}"
                        ),
                    ));
                }
                let dma = ctx.dma().ok_or_else(|| {
                    PhysicalBackendError::protocol("ref-dma-accel missing RamOnly DmaPort")
                })?;
                dma.validate_ram_span(self.src_addr, len)?;
                dma.validate_ram_span(self.dst_addr, len)?;

                let mut buf = vec![0u8; len];
                dma.read_ram(self.src_addr, &mut buf)?;
                if op == ref_dma_reg::OP_XOR_KEY {
                    let key = self.xor_key.to_le_bytes();
                    for (i, b) in buf.iter_mut().enumerate() {
                        *b ^= key[i & 3];
                    }
                }
                let crc = ieee_crc32(&buf);
                dma.write_ram(self.dst_addr, &buf)?;

                self.op = op;
                self.irq_en = irq_en;
                self.crc32 = crc;
                self.xfer_count = self.xfer_count.wrapping_add(1);
                self.status_done = true;
                self.status_err = false;
                Ok(())
            }
            _ => Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::Unmapped,
                format!("unmapped ref-dma-accel offset {offset:#x}"),
            )),
        }
    }

    fn snapshot_state(&self) -> Result<SnapshotSection, SnapshotError> {
        // Exhaustive classification of every RefDmaAccel field without `..`.
        let RefDmaAccel {
            src_addr,
            dst_addr,
            len,
            op,
            irq_en,
            status_done,
            status_err,
            xor_key,
            crc32,
            xfer_count,
        } = self;
        Ok(SnapshotSection::new(
            REF_DMA_SNAPSHOT_SCHEMA_VERSION,
            RefDmaSnapshot {
                src_addr: *src_addr,
                dst_addr: *dst_addr,
                len: *len,
                op: *op,
                irq_en: *irq_en,
                status_done: *status_done,
                status_err: *status_err,
                xor_key: *xor_key,
                crc32: *crc32,
                xfer_count: *xfer_count,
            }
            .encode(),
        ))
    }

    fn restore_state(&mut self, schema_version: u32, bytes: &[u8]) -> Result<(), SnapshotError> {
        if schema_version != REF_DMA_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: REF_DMA_SNAPSHOT_SCHEMA_VERSION,
                found: schema_version,
            });
        }
        let snapshot = RefDmaSnapshot::decode(bytes)?;
        let RefDmaAccel {
            src_addr,
            dst_addr,
            len,
            op,
            irq_en,
            status_done,
            status_err,
            xor_key,
            crc32,
            xfer_count,
        } = self;
        *src_addr = snapshot.src_addr;
        *dst_addr = snapshot.dst_addr;
        *len = snapshot.len;
        *op = snapshot.op;
        *irq_en = snapshot.irq_en;
        *status_done = snapshot.status_done;
        *status_err = snapshot.status_err;
        *xor_key = snapshot.xor_key;
        *crc32 = snapshot.crc32;
        *xfer_count = snapshot.xfer_count;
        Ok(())
    }
}

fn validate_crg_syscon_snapshot(
    snapshot: &CrgSysconSnapshot,
    num_harts: u32,
    reset_vector: u64,
) -> Result<(), SnapshotError> {
    if snapshot.hart_boot_addr[0] != reset_vector {
        return Err(SnapshotError::malformed(format!(
            "CrgSyscon snapshot hart 0 boot_addr {:#x} does not match reset_vector {reset_vector:#x}",
            snapshot.hart_boot_addr[0]
        )));
    }
    if !snapshot.hart_running[0] {
        return Err(SnapshotError::malformed(
            "CrgSyscon snapshot hart 0 must be running",
        ));
    }
    for (h, running) in snapshot
        .hart_running
        .iter()
        .enumerate()
        .skip(num_harts as usize)
    {
        if *running {
            return Err(SnapshotError::malformed(format!(
                "CrgSyscon snapshot has a running nonexistent hart {h}"
            )));
        }
        if snapshot.hart_boot_addr[h] != reset_vector {
            return Err(SnapshotError::malformed(format!(
                "CrgSyscon snapshot has a boot address for nonexistent hart {h}"
            )));
        }
    }
    Ok(())
}

/// Validates one built-in `ruscv-ref-soc` device section before guest RAM is
/// allocated on restore.
pub(crate) fn validate_ref_soc_device_snapshot(
    name: &str,
    schema_version: u32,
    bytes: &[u8],
    num_harts: u32,
    reset_vector: u64,
    boot_rom_len: usize,
    boot_flash_len: usize,
) -> Result<(), SnapshotError> {
    match name {
        "boot-rom" => BootDeviceMarker::decode(schema_version, bytes, boot_rom_len).map(|_| ()),
        "boot-flash" => BootDeviceMarker::decode(schema_version, bytes, boot_flash_len).map(|_| ()),
        "crg-syscon" => {
            if schema_version != CRG_SYSCON_SNAPSHOT_SCHEMA_VERSION {
                return Err(SnapshotError::UnsupportedVersion {
                    expected: CRG_SYSCON_SNAPSHOT_SCHEMA_VERSION,
                    found: schema_version,
                });
            }
            let snapshot = CrgSysconSnapshot::decode(bytes)?;
            validate_crg_syscon_snapshot(&snapshot, num_harts, reset_vector)
        }
        "ref-dma-accel" => {
            if schema_version != REF_DMA_SNAPSHOT_SCHEMA_VERSION {
                return Err(SnapshotError::UnsupportedVersion {
                    expected: REF_DMA_SNAPSHOT_SCHEMA_VERSION,
                    found: schema_version,
                });
            }
            RefDmaSnapshot::decode(bytes).map(|_| ())
        }
        other => Err(SnapshotError::malformed(format!(
            "unknown ruscv-ref-soc device '{other}'"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_flash_header_round_trip_and_rejects_bad_magic() {
        let hdr = BootFlashHeader {
            opensbi_offset: 0x100,
            opensbi_size: 0x1234,
            dtb_offset: 0x2000,
            dtb_size: 0x400,
            kernel_offset: 0x3000,
            kernel_size: 0x5000,
            initrd_offset: 0x9000,
            initrd_size: 0x800,
            ..BootFlashHeader::default()
        };
        let bytes = hdr.to_bytes();
        assert_eq!(bytes.len(), REF_SOC_BOOT_FLASH_HEADER_SIZE);
        assert_eq!(BootFlashHeader::from_bytes(&bytes).unwrap(), hdr);

        let mut bad = bytes;
        bad[0] ^= 0xff;
        assert!(BootFlashHeader::from_bytes(&bad).is_err());
        assert!(BootFlashHeader::from_bytes(&bytes[..16]).is_err());
    }

    #[test]
    fn ieee_crc32_matches_standard_check_value() {
        assert_eq!(ieee_crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(ieee_crc32(b""), 0x0000_0000);
    }

    #[test]
    fn boot_rom_and_flash_enforce_size_bounds_and_permissions() {
        assert!(BootRom::new(Arc::from(vec![0u8; REF_SOC_BOOT_ROM_SIZE + 1])).is_err());
        assert!(BootFlash::new(Arc::from(vec![0u8; REF_SOC_BOOT_FLASH_SIZE + 1])).is_err());
        let mut rom = BootRom::new(Arc::from([0x13u8, 0x00, 0x00, 0x00])).unwrap();
        assert!(rom.supports_fetch());
        assert!(!rom.supports_atomic_rmw());

        let mut sink = |_| {};
        let mut ctx = BusAccessContext::new(Some(0), 0, 0, &mut sink, None);
        let word = rom
            .read(0, PhysicalWidth::Word, PhysicalAccessKind::Fetch, &mut ctx)
            .unwrap();
        assert_eq!(word.as_slice(), Some(&[0x13, 0x00, 0x00, 0x00][..]));
        let pad = rom
            .read(
                0x100,
                PhysicalWidth::Doubleword,
                PhysicalAccessKind::DataRead,
                &mut ctx,
            )
            .unwrap();
        assert_eq!(pad.as_slice(), Some(&[0u8; 8][..]));
        assert!(matches!(
            rom.write(0, PhysicalWidth::Word, &[0; 4], &mut ctx),
            Err(PhysicalBackendError::Target {
                reason: PhysicalTargetRejectionReason::PermissionDenied,
                ..
            })
        ));
        assert!(matches!(
            rom.read(
                2,
                PhysicalWidth::Word,
                PhysicalAccessKind::DataRead,
                &mut ctx
            ),
            Err(PhysicalBackendError::Target {
                reason: PhysicalTargetRejectionReason::TargetError,
                ..
            })
        ));

        let mut flash = BootFlash::new(Arc::from([0xAAu8, 0xBB, 0xCC, 0xDD])).unwrap();
        assert!(!flash.supports_fetch());
        assert!(!flash.supports_atomic_rmw());
        assert!(matches!(
            flash.read(0, PhysicalWidth::Word, PhysicalAccessKind::Fetch, &mut ctx),
            Err(PhysicalBackendError::Target {
                reason: PhysicalTargetRejectionReason::UnsupportedCategory,
                ..
            })
        ));
        assert!(matches!(
            flash.write(0, PhysicalWidth::Word, &[0; 4], &mut ctx),
            Err(PhysicalBackendError::Target {
                reason: PhysicalTargetRejectionReason::PermissionDenied,
                ..
            })
        ));
    }

    #[test]
    fn crg_syscon_reset_cause_w1c_straps_and_hart_ctrl_edges() {
        let mut crg = CrgSyscon::new(
            2,
            REF_SOC_BOOT_ROM_BASE,
            0x0123_4567_89AB_CDEF,
            false,
            ResetKind::Por,
        )
        .unwrap();
        let mut events = Vec::new();
        {
            let mut sink = |e| events.push(e);
            let mut ctx = BusAccessContext::new(Some(0), 0, 100, &mut sink, None);
            assert_eq!(
                crg.read(
                    crg_reg::CLK_PLL_STATUS,
                    PhysicalWidth::Word,
                    PhysicalAccessKind::DataRead,
                    &mut ctx
                )
                .unwrap()
                .as_slice(),
                Some(&crg_reg::CLK_PLL_LOCKED_READY.to_le_bytes()[..])
            );
            assert_eq!(
                crg.read(
                    crg_reg::BOOT_STRAPS_LO,
                    PhysicalWidth::Doubleword,
                    PhysicalAccessKind::DataRead,
                    &mut ctx
                )
                .unwrap()
                .as_slice(),
                Some(&0x0123_4567_89AB_CDEFu64.to_le_bytes()[..])
            );
            assert_eq!(crg.reset_cause(), reset_cause::POR);
            // W1C clears POR
            crg.write(
                crg_reg::RESET_CAUSE,
                PhysicalWidth::Word,
                &reset_cause::POR.to_le_bytes(),
                &mut ctx,
            )
            .unwrap();
            assert_eq!(crg.reset_cause(), reset_cause::NONE);
            // Hart 0 is read-only
            assert!(matches!(
                crg.write(
                    crg_reg::HART_WINDOW_BASE + crg_reg::HART_CTRL_OFF,
                    PhysicalWidth::Word,
                    &crg_reg::HART_CTRL_STOP.to_le_bytes(),
                    &mut ctx,
                ),
                Err(PhysicalBackendError::Target {
                    reason: PhysicalTargetRejectionReason::PermissionDenied,
                    ..
                })
            ));
            // Hart 2 is unmapped when num_harts == 2
            assert!(matches!(
                crg.read(
                    crg_reg::HART_WINDOW_BASE + 2 * crg_reg::HART_WINDOW_STRIDE,
                    PhysicalWidth::Doubleword,
                    PhysicalAccessKind::DataRead,
                    &mut ctx,
                ),
                Err(PhysicalBackendError::Target {
                    reason: PhysicalTargetRejectionReason::Unmapped,
                    ..
                })
            ));
            // Stop while parked is a no-op
            crg.write(
                crg_reg::HART_WINDOW_BASE + crg_reg::HART_WINDOW_STRIDE + crg_reg::HART_CTRL_OFF,
                PhysicalWidth::Word,
                &crg_reg::HART_CTRL_STOP.to_le_bytes(),
                &mut ctx,
            )
            .unwrap();
        }
        assert!(events.is_empty());
        {
            let mut sink = |e| events.push(e);
            let mut ctx = BusAccessContext::new(Some(0), 0, 100, &mut sink, None);
            // Start hart 1 emits Start; second Start is idempotent no-op
            crg.write(
                crg_reg::HART_WINDOW_BASE + crg_reg::HART_WINDOW_STRIDE,
                PhysicalWidth::Doubleword,
                &0x8000_0400u64.to_le_bytes(),
                &mut ctx,
            )
            .unwrap();
            crg.write(
                crg_reg::HART_WINDOW_BASE + crg_reg::HART_WINDOW_STRIDE + crg_reg::HART_CTRL_OFF,
                PhysicalWidth::Word,
                &crg_reg::HART_CTRL_START.to_le_bytes(),
                &mut ctx,
            )
            .unwrap();
            crg.write(
                crg_reg::HART_WINDOW_BASE + crg_reg::HART_WINDOW_STRIDE + crg_reg::HART_CTRL_OFF,
                PhysicalWidth::Word,
                &crg_reg::HART_CTRL_START.to_le_bytes(),
                &mut ctx,
            )
            .unwrap();
        }
        assert_eq!(
            events,
            vec![PlatformEvent::HartControl(HartControlAction::Start {
                hart_id: 1,
                start_pc: 0x8000_0400
            })]
        );
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn crg_syscon_and_ref_dma_snapshots_round_trip() {
        let mut crg =
            CrgSyscon::new(2, REF_SOC_BOOT_ROM_BASE, 0x55, false, ResetKind::Por).unwrap();
        crg.write(
            crg_reg::WDT_LOAD,
            PhysicalWidth::Doubleword,
            &1234u64.to_le_bytes(),
            &mut BusAccessContext::new(None, 0, 10, &mut |_| {}, None),
        )
        .unwrap();
        crg.write(
            crg_reg::WDT_CTRL,
            PhysicalWidth::Word,
            &crg_reg::WDT_CTRL_ENABLE.to_le_bytes(),
            &mut BusAccessContext::new(None, 0, 10, &mut |_| {}, None),
        )
        .unwrap();
        crg.write(
            crg_reg::HART_WINDOW_BASE + crg_reg::HART_WINDOW_STRIDE,
            PhysicalWidth::Doubleword,
            &0x8000_0400u64.to_le_bytes(),
            &mut BusAccessContext::new(None, 0, 10, &mut |_| {}, None),
        )
        .unwrap();
        let snapshot = crg.snapshot_state().unwrap();
        let mut fresh =
            CrgSyscon::new(2, REF_SOC_BOOT_ROM_BASE, 0x55, false, ResetKind::Por).unwrap();
        fresh
            .restore_state(snapshot.schema_version, &snapshot.bytes)
            .unwrap();
        assert_eq!(fresh.snapshot_state().unwrap(), snapshot);

        let mut dma = RefDmaAccel::new();
        dma.src_addr = 0x1000;
        dma.dst_addr = 0x2000;
        dma.len = 64;
        dma.op = ref_dma_reg::OP_XOR_KEY;
        dma.irq_en = true;
        dma.status_done = true;
        dma.xor_key = 0xAA;
        dma.crc32 = 0x1234;
        dma.xfer_count = 7;
        let snapshot = dma.snapshot_state().unwrap();
        let mut fresh_dma = RefDmaAccel::new();
        fresh_dma
            .restore_state(snapshot.schema_version, &snapshot.bytes)
            .unwrap();
        assert_eq!(fresh_dma.snapshot_state().unwrap(), snapshot);
        assert_eq!(fresh_dma.irq_mask(), 1);
    }

    #[test]
    fn boot_rom_and_flash_hooks_round_trip_and_materialize_memory() {
        let rom = BootRom::new(Arc::from([1u8, 2, 3])).unwrap();
        let snapshot = rom.snapshot_state().unwrap();
        let mut fresh_rom = BootRom::new(Arc::from([1u8, 2, 3])).unwrap();
        fresh_rom
            .restore_state(snapshot.schema_version, &snapshot.bytes)
            .unwrap();
        let mut wrong = BootFlash::new(Arc::from([9u8; 4])).unwrap();
        assert!(wrong
            .restore_state(snapshot.schema_version, &snapshot.bytes)
            .is_err());

        let flash = BootFlash::new(Arc::from([4u8, 5, 6])).unwrap();
        let snapshot = flash.snapshot_state().unwrap();
        let mut fresh_flash = BootFlash::new(Arc::from([4u8, 5, 6])).unwrap();
        fresh_flash
            .restore_state(snapshot.schema_version, &snapshot.bytes)
            .unwrap();
        assert_eq!(fresh_flash.bytes().as_ref(), &[4, 5, 6]);
    }

    #[test]
    fn crg_syscon_split_64bit_wdt_load_with_zero_low_word_preserves_value() {
        let mut crg =
            CrgSyscon::new(2, REF_SOC_BOOT_ROM_BASE, 0x55, false, ResetKind::Por).unwrap();
        crg.write(
            crg_reg::WDT_LOAD,
            PhysicalWidth::Word,
            &0u32.to_le_bytes(),
            &mut BusAccessContext::new(None, 0, 10, &mut |_| {}, None),
        )
        .unwrap();
        // Checkpointing mid-split must succeed and preserve the zero low word.
        let mid_snap = crg.snapshot_state().unwrap();
        let mut restored =
            CrgSyscon::new(2, REF_SOC_BOOT_ROM_BASE, 0x55, false, ResetKind::Por).unwrap();
        restored
            .restore_state(mid_snap.schema_version, &mid_snap.bytes)
            .unwrap();
        restored
            .write(
                crg_reg::WDT_LOAD_HI,
                PhysicalWidth::Word,
                &1u32.to_le_bytes(),
                &mut BusAccessContext::new(None, 0, 10, &mut |_| {}, None),
            )
            .unwrap();
        let val = restored
            .read(
                crg_reg::WDT_LOAD,
                PhysicalWidth::Doubleword,
                PhysicalAccessKind::DataRead,
                &mut BusAccessContext::new(None, 0, 10, &mut |_| {}, None),
            )
            .unwrap();
        assert_eq!(
            u64::from_le_bytes(val.as_slice().unwrap().try_into().unwrap()),
            0x0000_0001_0000_0000
        );
        // Full value 0 still reads back clamped to 1 and arms at +1.
        crg.write(
            crg_reg::WDT_LOAD,
            PhysicalWidth::Doubleword,
            &0u64.to_le_bytes(),
            &mut BusAccessContext::new(None, 0, 10, &mut |_| {}, None),
        )
        .unwrap();
        let clamped = crg
            .read(
                crg_reg::WDT_LOAD,
                PhysicalWidth::Doubleword,
                PhysicalAccessKind::DataRead,
                &mut BusAccessContext::new(None, 0, 10, &mut |_| {}, None),
            )
            .unwrap();
        assert_eq!(
            u64::from_le_bytes(clamped.as_slice().unwrap().try_into().unwrap()),
            1
        );
        crg.write(
            crg_reg::WDT_CTRL,
            PhysicalWidth::Word,
            &crg_reg::WDT_CTRL_ENABLE.to_le_bytes(),
            &mut BusAccessContext::new(None, 0, 10, &mut |_| {}, None),
        )
        .unwrap();
        assert_eq!(crg.next_deadline(), Some(11));

        // Full 64-bit write of 0 clamps immediately to 1, so a subsequent
        // WDT_LOAD_HI = 1 yields 0x0000_0001_0000_0001.
        crg.write(
            crg_reg::WDT_LOAD_HI,
            PhysicalWidth::Word,
            &1u32.to_le_bytes(),
            &mut BusAccessContext::new(None, 0, 10, &mut |_| {}, None),
        )
        .unwrap();
        let after_hi = crg
            .read(
                crg_reg::WDT_LOAD,
                PhysicalWidth::Doubleword,
                PhysicalAccessKind::DataRead,
                &mut BusAccessContext::new(None, 0, 10, &mut |_| {}, None),
            )
            .unwrap();
        assert_eq!(
            u64::from_le_bytes(after_hi.as_slice().unwrap().try_into().unwrap()),
            0x0000_0001_0000_0001
        );
    }

    #[test]
    fn crg_syscon_snapshot_rejects_mutated_hart0_invariants() {
        let crg = CrgSyscon::new(2, REF_SOC_BOOT_ROM_BASE, 0x55, false, ResetKind::Por).unwrap();
        let base_snap = crg.snapshot_state().unwrap();
        let mut bad_addr = CrgSysconSnapshot::decode(&base_snap.bytes).unwrap();
        bad_addr.hart_boot_addr[0] = REF_SOC_BOOT_ROM_BASE + 0x100;
        let bad_addr_bytes = bad_addr.encode();

        let mut bad_running = CrgSysconSnapshot::decode(&base_snap.bytes).unwrap();
        bad_running.hart_running[0] = false;
        let bad_running_bytes = bad_running.encode();

        let mut fresh =
            CrgSyscon::new(2, REF_SOC_BOOT_ROM_BASE, 0x55, false, ResetKind::Por).unwrap();
        assert!(fresh
            .restore_state(base_snap.schema_version, &bad_addr_bytes)
            .is_err());
        assert!(fresh
            .restore_state(base_snap.schema_version, &bad_running_bytes)
            .is_err());
        assert!(validate_ref_soc_device_snapshot(
            "crg-syscon",
            base_snap.schema_version,
            &bad_addr_bytes,
            2,
            REF_SOC_BOOT_ROM_BASE,
            0,
            0,
        )
        .is_err());
        assert!(validate_ref_soc_device_snapshot(
            "crg-syscon",
            base_snap.schema_version,
            &bad_running_bytes,
            2,
            REF_SOC_BOOT_ROM_BASE,
            0,
            0,
        )
        .is_err());
    }
}
