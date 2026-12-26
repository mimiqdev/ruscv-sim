//! Built-in `ruscv-virt` peripheral adapters implementing [`MmioDevice`].
//!
//! Each wrapper preserves the exact ADR-0002 validation-before-commit rules,
//! access widths, alignment checks, atomic capabilities, and side-effect
//! semantics of the original `SystemBus` dispatch handlers.

use crate::memory::MemoryError;
use crate::peripherals::clint::{ClintSnapshot, CLINT_SNAPSHOT_SCHEMA_VERSION};
use crate::peripherals::plic::{PlicSnapshot, PLIC_SNAPSHOT_SCHEMA_VERSION};
use crate::peripherals::uart16550::{UartSnapshot, UART_SNAPSHOT_SCHEMA_VERSION};
use crate::peripherals::virtio_blk::{VirtioBlkSnapshot, VIRTIO_BLK_SNAPSHOT_SCHEMA_VERSION};
use crate::peripherals::{Clint, Plic, Uart16550, VirtioDma, VirtioMmioBlk};
use crate::physical::{
    AtomicAccessKind, AtomicBackendResult, AtomicRequest, AtomicResponse, PhysicalAccessKind,
    PhysicalBackendError, PhysicalResponseBytes, PhysicalTargetRejectionReason, PhysicalWidth,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::bus::{
    SYSCON_FINISHER_FAIL, SYSCON_FINISHER_PASS, SYSCON_FINISHER_RESET, SYSTEM_BUS_HTIF_SIZE,
    SYSTEM_BUS_UART_WINDOW, SYSTEM_BUS_VIRTIO_BLK_SIZE,
};
use super::device::{BusAccessContext, DmaPort, MmioDevice, ResetKind};
use super::PlatformEvent;
use crate::snapshot::{SnapshotError, SnapshotReader, SnapshotSection, SnapshotWriter};

fn check_fetch(access: PhysicalAccessKind, device: &str) -> Result<(), PhysicalBackendError> {
    if access == PhysicalAccessKind::Fetch {
        return Err(PhysicalBackendError::target(
            PhysicalTargetRejectionReason::UnsupportedCategory,
            format!("{device} does not support instruction fetches"),
        ));
    }
    Ok(())
}

fn check_mmio_access(
    offset: u64,
    width: PhysicalWidth,
    allowed_widths: &[PhysicalWidth],
    exact_zero: bool,
    width_msg: &'static str,
    offset_reason: PhysicalTargetRejectionReason,
    offset_msg: &'static str,
) -> Result<usize, PhysicalBackendError> {
    if !allowed_widths.contains(&width) {
        return Err(PhysicalBackendError::target(
            PhysicalTargetRejectionReason::UnsupportedWidth,
            width_msg,
        ));
    }
    let w = width.bytes();
    let bad_offset = if exact_zero {
        offset != 0
    } else {
        !offset.is_multiple_of(w as u64)
    };
    if bad_offset {
        return Err(PhysicalBackendError::target(offset_reason, offset_msg));
    }
    Ok(w)
}

enum VirtioAccess {
    Config(usize),
    Control,
    Beyond,
}

fn classify_virtio_access(
    offset: u64,
    width: PhysicalWidth,
) -> Result<VirtioAccess, PhysicalBackendError> {
    let config_base = crate::peripherals::virtio_blk::reg_offset::CONFIG_BASE;
    let config_end = crate::peripherals::virtio_blk::reg_offset::CONFIG_END;
    if (config_base..config_end).contains(&offset) {
        let w = width.bytes();
        if !offset.is_multiple_of(w as u64) {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::TargetError,
                "virtio-blk config access is not naturally aligned",
            ));
        }
        if offset + (w as u64) > config_end {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::Unmapped,
                "virtio-blk config access crosses config space boundary",
            ));
        }
        return Ok(VirtioAccess::Config(w));
    }
    check_mmio_access(
        offset,
        width,
        &[PhysicalWidth::Word],
        false,
        "virtio-blk control accesses are 4-byte words",
        PhysicalTargetRejectionReason::TargetError,
        "virtio-blk control access is not 4-byte aligned",
    )?;
    Ok(if offset >= config_end {
        VirtioAccess::Beyond
    } else {
        VirtioAccess::Control
    })
}

/// SiFive Test Finisher (`sifive,test1`) syscon adapter.
pub(crate) struct TestSysconDevice {
    size: u64,
}

impl TestSysconDevice {
    pub(crate) fn new(size: u64) -> Self {
        Self { size }
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn default_size() -> Self {
        Self::new(super::bus::SYSTEM_BUS_SYSCON_SIZE as u64)
    }
}

impl MmioDevice for TestSysconDevice {
    fn name(&self) -> &'static str {
        "sifive-test-syscon"
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn reset(&mut self, _kind: ResetKind) {}

    fn read(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        access: PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
        check_fetch(access, "syscon")?;
        check_mmio_access(
            offset,
            width,
            &[PhysicalWidth::Word],
            false,
            "syscon native accesses are 4-byte words",
            PhysicalTargetRejectionReason::TargetError,
            "syscon access is not 4-byte aligned",
        )?;
        Ok(PhysicalResponseBytes::from_slice(&[0; 4]))
    }

    fn write(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        payload: &[u8],
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        check_mmio_access(
            offset,
            width,
            &[PhysicalWidth::Word],
            false,
            "syscon native accesses are 4-byte words",
            PhysicalTargetRejectionReason::TargetError,
            "syscon access is not 4-byte aligned",
        )?;
        let mut raw = [0u8; 4];
        raw.copy_from_slice(payload);
        if offset == 0 {
            let value = u32::from_le_bytes(raw);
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
            if let Some(event) = event {
                ctx.publish_event(event);
            }
        }
        Ok(())
    }

    fn snapshot_state(&self) -> Result<SnapshotSection, SnapshotError> {
        let TestSysconDevice { size } = self;
        let _ = size;
        Ok(SnapshotSection::new(1, Vec::new()))
    }

    fn restore_state(&mut self, schema_version: u32, bytes: &[u8]) -> Result<(), SnapshotError> {
        if schema_version != 1 {
            return Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                found: schema_version,
            });
        }
        if !bytes.is_empty() {
            return Err(SnapshotError::malformed(
                "stateless test syscon section must be empty",
            ));
        }
        Ok(())
    }
}

pub(crate) fn clint_mmio_reset(clint: &mut Clint) {
    let num_harts = clint.num_harts();
    clint.write_mtime(0);
    for h in 0..num_harts {
        clint.write_msip(h, 0);
        clint.write_mtimecmp(h, u64::MAX);
    }
}

pub(crate) fn clint_mmio_read(
    clint: &Clint,
    offset: u64,
    width: PhysicalWidth,
    access: PhysicalAccessKind,
) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
    check_fetch(access, "CLINT")?;
    let w = check_mmio_access(
        offset,
        width,
        &[PhysicalWidth::Word, PhysicalWidth::Doubleword],
        false,
        "CLINT native accesses are 4 or 8 bytes",
        PhysicalTargetRejectionReason::TargetError,
        "CLINT access is not naturally aligned",
    )?;
    let value = clint.read_mapped(offset, w).map_err(|error| {
        PhysicalBackendError::target(
            PhysicalTargetRejectionReason::TargetError,
            error.to_string(),
        )
    })?;
    let bytes = value.to_le_bytes();
    Ok(PhysicalResponseBytes::from_slice(&bytes[..w]))
}

pub(crate) fn clint_mmio_write(
    clint: &mut Clint,
    offset: u64,
    width: PhysicalWidth,
    payload: &[u8],
) -> Result<bool, PhysicalBackendError> {
    let w = check_mmio_access(
        offset,
        width,
        &[PhysicalWidth::Word, PhysicalWidth::Doubleword],
        false,
        "CLINT native accesses are 4 or 8 bytes",
        PhysicalTargetRejectionReason::TargetError,
        "CLINT access is not naturally aligned",
    )?;
    let mut raw = [0u8; 8];
    raw[..w].copy_from_slice(payload);
    clint
        .write_mapped(offset, u64::from_le_bytes(raw), w)
        .map_err(|error| {
            PhysicalBackendError::target(
                PhysicalTargetRejectionReason::TargetError,
                error.to_string(),
            )
        })?;
    Ok(offset == crate::peripherals::clint::reg_offset::MTIME
        || offset == crate::peripherals::clint::reg_offset::MTIME + 4)
}

pub(crate) fn plic_mmio_read(
    plic: &mut Plic,
    offset: u64,
    width: PhysicalWidth,
    access: PhysicalAccessKind,
) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
    check_fetch(access, "PLIC")?;
    check_mmio_access(
        offset,
        width,
        &[PhysicalWidth::Word],
        false,
        "PLIC native accesses are 4 bytes",
        PhysicalTargetRejectionReason::TargetError,
        "PLIC access is not naturally aligned",
    )?;
    let value = plic.read_guest_word(offset);
    Ok(PhysicalResponseBytes::from_slice(&value.to_le_bytes()))
}

pub(crate) fn plic_mmio_write(
    plic: &mut Plic,
    offset: u64,
    width: PhysicalWidth,
    payload: &[u8],
) -> Result<bool, PhysicalBackendError> {
    check_mmio_access(
        offset,
        width,
        &[PhysicalWidth::Word],
        false,
        "PLIC native accesses are 4 bytes",
        PhysicalTargetRejectionReason::TargetError,
        "PLIC access is not naturally aligned",
    )?;
    let mut raw = [0u8; 4];
    raw.copy_from_slice(payload);
    Ok(plic.write_guest_word(offset, u32::from_le_bytes(raw)))
}

pub(crate) fn aplic_mmio_read(
    aplic: &mut crate::peripherals::aplic::Aplic,
    domain: crate::peripherals::aplic::AplicDomain,
    offset: u64,
    width: PhysicalWidth,
    access: PhysicalAccessKind,
) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
    check_fetch(access, "APLIC")?;
    check_mmio_access(
        offset,
        width,
        &[PhysicalWidth::Word],
        false,
        "APLIC native accesses are 4 bytes",
        PhysicalTargetRejectionReason::TargetError,
        "APLIC access is not naturally aligned",
    )?;
    let value = aplic.read_guest_word(domain, offset);
    Ok(PhysicalResponseBytes::from_slice(&value.to_le_bytes()))
}

pub(crate) fn aplic_mmio_write(
    aplic: &mut crate::peripherals::aplic::Aplic,
    domain: crate::peripherals::aplic::AplicDomain,
    offset: u64,
    width: PhysicalWidth,
    payload: &[u8],
) -> Result<(), PhysicalBackendError> {
    check_mmio_access(
        offset,
        width,
        &[PhysicalWidth::Word],
        false,
        "APLIC native accesses are 4 bytes",
        PhysicalTargetRejectionReason::TargetError,
        "APLIC access is not naturally aligned",
    )?;
    let mut raw = [0u8; 4];
    raw.copy_from_slice(payload);
    aplic.write_guest_word(domain, offset, u32::from_le_bytes(raw));
    Ok(())
}

/// Simulator-only level word for PLIC source 1 at `0x4000_0000`.
pub(crate) struct PlicGatewayDevice {
    levels: Arc<AtomicU64>,
}

impl PlicGatewayDevice {
    pub(crate) fn new(levels: Arc<AtomicU64>) -> Self {
        Self { levels }
    }
}

impl MmioDevice for PlicGatewayDevice {
    fn name(&self) -> &'static str {
        "plic-gateway"
    }

    fn size(&self) -> u64 {
        4
    }

    fn reset(&mut self, _kind: ResetKind) {
        self.levels.store(0, Ordering::Relaxed);
    }

    fn irq_mask(&self) -> u32 {
        // `SystemBus::plic_source_levels` is the single authoritative state for
        // source 1 so host deassertions via `set_plic_source_level(1, false)`
        // cannot be resurrected by a stale cached `last_irq_mask`.
        0
    }

    fn read(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        access: PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
        check_fetch(access, "PLIC gateway")?;
        check_mmio_access(
            offset,
            width,
            &[PhysicalWidth::Word],
            true,
            "PLIC gateway native accesses are 4 bytes",
            PhysicalTargetRejectionReason::TargetError,
            "PLIC gateway access is not naturally aligned",
        )?;
        let value = u32::from((self.levels.load(Ordering::Relaxed) >> 1) & 1 != 0);
        Ok(PhysicalResponseBytes::from_slice(&value.to_le_bytes()))
    }

    fn write(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        payload: &[u8],
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        check_mmio_access(
            offset,
            width,
            &[PhysicalWidth::Word],
            true,
            "PLIC gateway native accesses are 4 bytes",
            PhysicalTargetRejectionReason::TargetError,
            "PLIC gateway access is not naturally aligned",
        )?;
        let mut raw = [0u8; 4];
        raw.copy_from_slice(payload);
        let high = u32::from_le_bytes(raw) & 1 != 0;
        let mut cur = self.levels.load(Ordering::Relaxed);
        if high {
            cur |= 1u64 << 1;
        } else {
            cur &= !(1u64 << 1);
        }
        self.levels.store(cur, Ordering::Relaxed);
        Ok(())
    }

    fn snapshot_state(&self) -> Result<SnapshotSection, SnapshotError> {
        let PlicGatewayDevice { levels } = self;
        let mut w = SnapshotWriter::new();
        w.write_u32(1);
        w.write_u64(levels.load(Ordering::Relaxed));
        Ok(SnapshotSection::new(1, w.into_bytes()))
    }

    fn restore_state(&mut self, schema_version: u32, bytes: &[u8]) -> Result<(), SnapshotError> {
        if schema_version != 1 {
            return Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                found: schema_version,
            });
        }
        let mut r = SnapshotReader::new(bytes);
        let inner_version = r.read_u32()?;
        if inner_version != 1 {
            return Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                found: inner_version,
            });
        }
        let levels = r.read_u64()?;
        r.finish()?;
        let PlicGatewayDevice { levels: shared } = self;
        shared.store(levels, Ordering::Relaxed);
        Ok(())
    }
}

/// Byte-only NS16550A UART adapter sharing the bus's [`Uart16550`] register file.
pub(crate) struct Uart16550Device {
    uart: Arc<Mutex<Uart16550>>,
    base: u64,
    size: u64,
}

impl Uart16550Device {
    pub(crate) fn new(uart: Arc<Mutex<Uart16550>>, base: u64, size: usize) -> Self {
        Self {
            uart,
            base,
            size: size as u64,
        }
    }
}

impl MmioDevice for Uart16550Device {
    fn name(&self) -> &'static str {
        "uart16550"
    }

    fn size(&self) -> u64 {
        if self.size == 0 {
            SYSTEM_BUS_UART_WINDOW as u64
        } else {
            self.size
        }
    }

    fn reset(&mut self, _kind: ResetKind) {
        if let Ok(mut uart) = self.uart.lock() {
            let mut fresh = Uart16550::new(self.base);
            fresh.set_instant_tx_ready(true);
            *uart = fresh;
        }
    }

    fn irq_mask(&self) -> u32 {
        self.uart
            .lock()
            .map_or(0, |uart| u32::from(uart.interrupt_pending()))
    }

    fn read(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        access: PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
        check_fetch(access, "UART")?;
        check_mmio_access(
            offset,
            width,
            &[PhysicalWidth::Byte],
            false,
            "UART native accesses are byte-only",
            PhysicalTargetRejectionReason::TargetError,
            "",
        )?;
        let mut uart = self
            .uart
            .lock()
            .map_err(|_| PhysicalBackendError::host("UART lock poisoned"))?;
        let byte = uart.read_reg(offset);
        Ok(PhysicalResponseBytes::from_slice(&[byte]))
    }

    fn write(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        payload: &[u8],
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        check_mmio_access(
            offset,
            width,
            &[PhysicalWidth::Byte],
            false,
            "UART native accesses are byte-only",
            PhysicalTargetRejectionReason::TargetError,
            "",
        )?;
        let mut uart = self
            .uart
            .lock()
            .map_err(|_| PhysicalBackendError::host("UART lock poisoned"))?;
        let transmitted = uart.write_reg_reporting(offset, payload[0]);
        drop(uart);
        if let Some(byte) = transmitted {
            ctx.publish_event(PlatformEvent::UartTransmit(byte));
        }
        Ok(())
    }

    fn snapshot_state(&self) -> Result<SnapshotSection, SnapshotError> {
        let Uart16550Device { uart, base, size } = self;
        let _ = (base, size);
        let uart = uart
            .lock()
            .map_err(|_| SnapshotError::malformed("UART lock poisoned"))?;
        Ok(SnapshotSection::new(
            UART_SNAPSHOT_SCHEMA_VERSION,
            uart.snapshot_state().encode(),
        ))
    }

    fn restore_state(&mut self, schema_version: u32, bytes: &[u8]) -> Result<(), SnapshotError> {
        if schema_version != UART_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: UART_SNAPSHOT_SCHEMA_VERSION,
                found: schema_version,
            });
        }
        let snapshot = UartSnapshot::decode(bytes)?;
        let Uart16550Device {
            uart,
            base: _,
            size: _,
        } = self;
        let mut uart = uart
            .lock()
            .map_err(|_| SnapshotError::malformed("UART lock poisoned"))?;
        uart.restore_state(&snapshot)
    }
}

/// VirtIO-MMIO v2 block device adapter backed by [`DmaPort`].
pub(crate) struct VirtioBlkDevice {
    inner: VirtioMmioBlk,
    size: u64,
}

impl VirtioBlkDevice {
    pub(crate) fn new(inner: VirtioMmioBlk, size: usize) -> Self {
        Self {
            inner,
            size: size as u64,
        }
    }
}

struct DmaPortVirtioAdapter<'a, 'b>(&'a mut DmaPort<'b>);

impl VirtioDma for DmaPortVirtioAdapter<'_, '_> {
    fn read_guest(&self, paddr: u64, len: usize) -> Result<Vec<u8>, MemoryError> {
        self.0.read_ram_vec(paddr, len)
    }

    fn write_guest(&self, paddr: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        // `VirtioDma::write_guest` takes `&self`; `RamSlot::host_write` uses
        // interior mutability (`Arc<Mutex<SimpleMemory>>`) safely.
        let mut port = DmaPort::new(self.0.ram_slot_ref(), self.0.ram_base(), self.0.ram_size());
        port.write_ram_mem(paddr, bytes)
    }

    fn check_readable(&self, paddr: u64, len: usize) -> Result<(), MemoryError> {
        self.0.check_readable(paddr, len)
    }

    fn check_writable(&self, paddr: u64, len: usize) -> Result<(), MemoryError> {
        self.0.check_writable(paddr, len)
    }
}

impl MmioDevice for VirtioBlkDevice {
    fn name(&self) -> &'static str {
        "virtio-blk"
    }

    fn size(&self) -> u64 {
        if self.size == 0 {
            SYSTEM_BUS_VIRTIO_BLK_SIZE as u64
        } else {
            self.size
        }
    }

    fn reset(&mut self, _kind: ResetKind) {
        self.inner.reset();
    }

    fn irq_mask(&self) -> u32 {
        u32::from(self.inner.interrupt_pending())
    }

    fn read(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        access: PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
        check_fetch(access, "virtio-blk")?;
        match classify_virtio_access(offset, width)? {
            VirtioAccess::Config(w) => {
                let bytes = self.inner.read_config(offset, w);
                Ok(PhysicalResponseBytes::from_slice(&bytes))
            }
            VirtioAccess::Beyond => Ok(PhysicalResponseBytes::from_slice(&[0; 4])),
            VirtioAccess::Control => {
                let bytes = self.inner.read_control_u32(offset).to_le_bytes();
                Ok(PhysicalResponseBytes::from_slice(&bytes))
            }
        }
    }

    fn write(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        payload: &[u8],
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        match classify_virtio_access(offset, width)? {
            VirtioAccess::Config(_) | VirtioAccess::Beyond => return Ok(()),
            VirtioAccess::Control => {}
        }
        let mut raw = [0u8; 4];
        raw.copy_from_slice(payload);
        let value = u32::from_le_bytes(raw);
        let dma = ctx
            .dma()
            .ok_or_else(|| PhysicalBackendError::protocol("virtio-blk missing RamOnly DmaPort"))?;
        let adapter = DmaPortVirtioAdapter(dma);
        self.inner
            .write_control_u32(offset, value, &adapter)
            .map_err(|err| match err {
                MemoryError::Backend(ctx) => {
                    PhysicalBackendError::host(format!("virtio-blk DMA failed: {ctx}"))
                }
                MemoryError::Protocol(ctx) => {
                    PhysicalBackendError::protocol(format!("virtio-blk DMA failed: {ctx}"))
                }
                MemoryError::Unknown(ctx) => {
                    PhysicalBackendError::unknown(format!("virtio-blk DMA failed: {ctx}"))
                }
                other => crate::physical::map_native_memory_error(other),
            })?;
        Ok(())
    }

    fn snapshot_state(&self) -> Result<SnapshotSection, SnapshotError> {
        let VirtioBlkDevice { inner, size } = self;
        let _ = size;
        Ok(SnapshotSection::new(
            VIRTIO_BLK_SNAPSHOT_SCHEMA_VERSION,
            inner.snapshot_state()?.encode(),
        ))
    }

    fn restore_state(&mut self, schema_version: u32, bytes: &[u8]) -> Result<(), SnapshotError> {
        if schema_version != VIRTIO_BLK_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: VIRTIO_BLK_SNAPSHOT_SCHEMA_VERSION,
                found: schema_version,
            });
        }
        let snapshot = VirtioBlkSnapshot::decode(bytes)?;
        let VirtioBlkDevice { inner, size: _ } = self;
        inner.restore_state(&snapshot)
    }
}

/// HTIF 8-byte endpoint (`0x4000_8000`) supporting 64-bit plain R/W and
/// indivisible 64-bit `AMO` RMW (while rejecting `LR`/`SC` pre-dispatch).
pub(crate) struct HtifDevice;

impl HtifDevice {
    pub(crate) fn new() -> Self {
        Self
    }
}

impl MmioDevice for HtifDevice {
    fn name(&self) -> &'static str {
        "htif"
    }

    fn size(&self) -> u64 {
        SYSTEM_BUS_HTIF_SIZE as u64
    }

    fn supports_atomic_rmw(&self) -> bool {
        true
    }

    fn reset(&mut self, _kind: ResetKind) {}

    fn read(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        access: PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
        check_fetch(access, "HTIF")?;
        check_mmio_access(
            offset,
            width,
            &[PhysicalWidth::Doubleword],
            true,
            "HTIF native endpoint requires one complete eight-byte transfer",
            PhysicalTargetRejectionReason::Unmapped,
            "HTIF request does not start at its complete endpoint",
        )?;
        Ok(PhysicalResponseBytes::from_slice(&[0; 8]))
    }

    fn write(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        payload: &[u8],
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        check_mmio_access(
            offset,
            width,
            &[PhysicalWidth::Doubleword],
            true,
            "HTIF native endpoint requires one complete eight-byte transfer",
            PhysicalTargetRejectionReason::Unmapped,
            "HTIF request does not start at its complete endpoint",
        )?;
        let value = match <[u8; 8]>::try_from(payload) {
            Ok(bytes) => u64::from_le_bytes(bytes),
            Err(_) => {
                return Err(PhysicalBackendError::protocol(
                    "validated HTIF write payload was not eight bytes",
                ));
            }
        };
        ctx.publish_event(PlatformEvent::HtifWrite(value));
        Ok(())
    }

    fn atomic_rmw(
        &mut self,
        request: &AtomicRequest<'_>,
        offset: u64,
        ctx: &mut BusAccessContext<'_>,
    ) -> AtomicBackendResult {
        let descriptor = request.descriptor();
        check_mmio_access(
            offset,
            descriptor.width,
            &[PhysicalWidth::Doubleword],
            true,
            "HTIF native endpoint requires one complete eight-byte transfer",
            PhysicalTargetRejectionReason::Unmapped,
            "HTIF request does not start at its complete endpoint",
        )?;
        match descriptor.kind {
            AtomicAccessKind::LoadReserved | AtomicAccessKind::StoreConditional => {
                Err(PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::UnsupportedCategory,
                    "HTIF endpoint does not support load-reserved or store-conditional",
                ))
            }
            AtomicAccessKind::Rmw => {
                let transform = request.transform().ok_or_else(|| {
                    PhysicalBackendError::protocol(
                        "validated RMW envelope was missing its Hart transform",
                    )
                })?;
                let operand = request.operand_bytes().ok_or_else(|| {
                    PhysicalBackendError::protocol("validated RMW envelope was missing its operand")
                })?;
                let old = [0u8; 8];
                let new = transform.apply(&old, operand);
                ctx.publish_event(PlatformEvent::HtifWrite(u64::from_le_bytes(new)));
                Ok(AtomicResponse::rmw_for(request, &old))
            }
        }
    }

    fn snapshot_state(&self) -> Result<SnapshotSection, SnapshotError> {
        let HtifDevice = self;
        Ok(SnapshotSection::new(1, Vec::new()))
    }

    fn restore_state(&mut self, schema_version: u32, bytes: &[u8]) -> Result<(), SnapshotError> {
        if schema_version != 1 {
            return Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                found: schema_version,
            });
        }
        if !bytes.is_empty() {
            return Err(SnapshotError::malformed(
                "stateless HTIF device section must be empty",
            ));
        }
        Ok(())
    }
}

/// Validates one built-in `ruscv-virt`/`ruscv-ref-soc` device section without
/// allocating guest RAM; used by restore pre-validation.
pub(crate) fn validate_virt_device_snapshot(
    name: &str,
    schema_version: u32,
    bytes: &[u8],
) -> Result<(), SnapshotError> {
    match name {
        "sifive-test-syscon" | "htif" => {
            if schema_version != 1 {
                return Err(SnapshotError::UnsupportedVersion {
                    expected: 1,
                    found: schema_version,
                });
            }
            if !bytes.is_empty() {
                return Err(SnapshotError::malformed(format!(
                    "stateless device '{name}' section must be empty"
                )));
            }
            Ok(())
        }
        "uart16550" => {
            if schema_version != UART_SNAPSHOT_SCHEMA_VERSION {
                return Err(SnapshotError::UnsupportedVersion {
                    expected: UART_SNAPSHOT_SCHEMA_VERSION,
                    found: schema_version,
                });
            }
            UartSnapshot::decode(bytes).map(|_| ())
        }
        "virtio-blk" => {
            if schema_version != VIRTIO_BLK_SNAPSHOT_SCHEMA_VERSION {
                return Err(SnapshotError::UnsupportedVersion {
                    expected: VIRTIO_BLK_SNAPSHOT_SCHEMA_VERSION,
                    found: schema_version,
                });
            }
            VirtioBlkSnapshot::decode(bytes).map(|_| ())
        }
        "plic-gateway" => {
            if schema_version != 1 {
                return Err(SnapshotError::UnsupportedVersion {
                    expected: 1,
                    found: schema_version,
                });
            }
            let mut r = SnapshotReader::new(bytes);
            let version = r.read_u32()?;
            if version != 1 {
                return Err(SnapshotError::UnsupportedVersion {
                    expected: 1,
                    found: version,
                });
            }
            let _levels = r.read_u64()?;
            r.finish()
        }
        "clint" => {
            if schema_version != CLINT_SNAPSHOT_SCHEMA_VERSION {
                return Err(SnapshotError::UnsupportedVersion {
                    expected: CLINT_SNAPSHOT_SCHEMA_VERSION,
                    found: schema_version,
                });
            }
            ClintSnapshot::decode(bytes).map(|_| ())
        }
        "plic" => {
            if schema_version != PLIC_SNAPSHOT_SCHEMA_VERSION {
                return Err(SnapshotError::UnsupportedVersion {
                    expected: PLIC_SNAPSHOT_SCHEMA_VERSION,
                    found: schema_version,
                });
            }
            PlicSnapshot::decode(bytes).map(|_| ())
        }
        other => Err(SnapshotError::malformed(format!(
            "unknown built-in device '{other}'"
        ))),
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn builtin_virt_device_hooks_round_trip() {
        let mut syscon = TestSysconDevice::default_size();
        let saved = syscon.snapshot_state().unwrap();
        assert_eq!(saved.schema_version, 1);
        syscon
            .restore_state(saved.schema_version, &saved.bytes)
            .unwrap();

        let mut htif = HtifDevice::new();
        let saved = htif.snapshot_state().unwrap();
        assert_eq!(saved.schema_version, 1);
        htif.restore_state(saved.schema_version, &saved.bytes)
            .unwrap();

        let levels = Arc::new(AtomicU64::new(1 << 1));
        let mut gateway = PlicGatewayDevice::new(levels.clone());
        let saved = gateway.snapshot_state().unwrap();
        levels.store(0, Ordering::Relaxed);
        gateway
            .restore_state(saved.schema_version, &saved.bytes)
            .unwrap();
        assert_eq!(levels.load(Ordering::Relaxed), 1 << 1);

        let uart = Arc::new(Mutex::new(Uart16550::new(0x1000_0000)));
        uart.lock().unwrap().receive_byte(b'Z');
        let mut uart_device =
            Uart16550Device::new(uart.clone(), 0x1000_0000, SYSTEM_BUS_UART_WINDOW);
        let saved = uart_device.snapshot_state().unwrap();
        *uart.lock().unwrap() = Uart16550::new(0x1000_0000);
        uart_device
            .restore_state(saved.schema_version, &saved.bytes)
            .unwrap();
        assert_eq!(uart.lock().unwrap().rx_fifo_data(), b"Z");

        let inner = VirtioMmioBlk::from_memory(vec![0x5a; 1024], true).unwrap();
        let mut virtio = VirtioBlkDevice::new(inner, 0);
        let saved = virtio.snapshot_state().unwrap();
        virtio
            .restore_state(saved.schema_version, &saved.bytes)
            .unwrap();
        assert_eq!(virtio.snapshot_state().unwrap(), saved);
    }
}
