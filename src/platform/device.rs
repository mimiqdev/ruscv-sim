//! Pluggable MMIO device trait, access context, and bounded DMA port.
//!
//! Defines the synchronous SoC bus extension contract from ADR-0006 §6.1,
//! preserving ADR-0002 §§4–6 validation-before-commit ordering and bounded
//! inbound-master RAM validation without referencing `crate::machine`.

use crate::memory::{contains_range, MemoryError};
use crate::physical::{
    AtomicBackendResult, AtomicRequest, PhysicalAccessKind, PhysicalBackendError,
    PhysicalResponseBytes, PhysicalTargetRejectionReason, PhysicalWidth,
};
use crate::ram::RamSlot;

use super::PlatformEvent;

/// Maximum chunk size for bounded [`DmaPort`] RAM validation and streaming (64 KiB).
pub const MAX_DMA_CHUNK_BYTES: usize = 64 * 1024;

/// Reset semantics delivered to [`MmioDevice::reset`] (ADR-0006 §3.3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResetKind {
    /// Full power-on / cold host reset (`Machine::install`, `Machine::fresh_reset`).
    Por,
    /// In-run software warm reset (`PlatformEvent::SysconReset` when warm reboot is enabled).
    Software,
    /// In-run hardware watchdog reset (`PlatformEvent::WatchdogReset`).
    Watchdog,
    /// Debug Module `dmcontrol.ndmreset` coordinated reset.
    Ndm,
}

/// Inbound DMA capability granted to a board-registered [`MmioDevice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DmaPolicy {
    /// Device receives no [`DmaPort`] in [`BusAccessContext`].
    #[default]
    None,
    /// Device receives a bounded [`DmaPort`] restricted to `[ram_base, ram_base + ram_size)`.
    RamOnly,
}

/// Bounded inbound RAM master port supplied to [`DmaPolicy::RamOnly`] devices.
///
/// Every access is validated to lie wholly inside `(ram_base, ram_size)` in
/// chunks of at most [`MAX_DMA_CHUNK_BYTES`] (64 KiB), forbidding peer-to-peer
/// MMIO recursion. On native RAM, writes update `SimpleMemory::write_generation`
/// and invalidate overlapping `LR` reservations through `SimpleMemory::write_bytes`.
pub struct DmaPort<'a> {
    ram: &'a RamSlot,
    ram_base: u64,
    ram_size: usize,
}

impl<'a> DmaPort<'a> {
    pub(crate) fn new(ram: &'a RamSlot, ram_base: u64, ram_size: usize) -> Self {
        Self {
            ram,
            ram_base,
            ram_size,
        }
    }

    pub(crate) fn ram_slot_ref(&self) -> &'a RamSlot {
        self.ram
    }

    /// Configured guest-RAM base address.
    pub fn ram_base(&self) -> u64 {
        self.ram_base
    }

    /// Configured guest-RAM byte size.
    pub fn ram_size(&self) -> usize {
        self.ram_size
    }

    /// Validates that `[paddr, paddr + len)` lies completely within guest RAM
    /// without wrapping the 64-bit address space.
    pub fn validate_ram_span(&self, paddr: u64, len: usize) -> Result<(), PhysicalBackendError> {
        if len == 0 {
            return Ok(());
        }
        if !contains_range(self.ram_base, self.ram_size, paddr, len) {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::Unmapped,
                format!(
                    "DMA span [{paddr:#018x}, len={len}) lies outside RAM window [{:#018x}, {:#018x})",
                    self.ram_base,
                    self.ram_base.saturating_add(self.ram_size as u64)
                ),
            ));
        }
        Ok(())
    }

    /// Verifies that `[paddr, paddr + len)` is readable in bounded chunks
    /// (`<= 64 KiB`) before committing device state.
    pub fn check_readable(&self, paddr: u64, len: usize) -> Result<(), MemoryError> {
        if len == 0 {
            return Ok(());
        }
        if !contains_range(self.ram_base, self.ram_size, paddr, len) {
            return Err(MemoryError::InvalidAddress(paddr));
        }
        if self.ram.native_memory().is_some() {
            return Ok(());
        }
        let mut cur = paddr;
        let mut rem = len;
        while rem > 0 {
            let chunk = rem.min(MAX_DMA_CHUNK_BYTES);
            let bytes = self.ram.host_read(cur - self.ram_base, chunk)?;
            if bytes.len() != chunk {
                return Err(MemoryError::Backend(format!(
                    "TLM target returned short debug read ({} of {chunk} bytes) at {cur:#018x}",
                    bytes.len()
                )));
            }
            cur = cur
                .checked_add(chunk as u64)
                .ok_or(MemoryError::InvalidAddress(cur))?;
            rem -= chunk;
        }
        Ok(())
    }

    /// Verifies that `[paddr, paddr + len)` is writable in bounded chunks
    /// (`<= 64 KiB`) before committing device state.
    pub fn check_writable(&self, paddr: u64, len: usize) -> Result<(), MemoryError> {
        if len == 0 {
            return Ok(());
        }
        if !contains_range(self.ram_base, self.ram_size, paddr, len) {
            return Err(MemoryError::InvalidAddress(paddr));
        }
        if self.ram.native_memory().is_some() {
            return Ok(());
        }
        let mut cur = paddr;
        let mut rem = len;
        while rem > 0 {
            let chunk = rem.min(MAX_DMA_CHUNK_BYTES);
            let orig = self.ram.host_read(cur - self.ram_base, chunk)?;
            if orig.len() != chunk {
                return Err(MemoryError::Backend(format!(
                    "TLM target returned short debug read ({} of {chunk} bytes) at {cur:#018x}",
                    orig.len()
                )));
            }
            self.ram.host_write(cur - self.ram_base, &orig)?;
            cur = cur
                .checked_add(chunk as u64)
                .ok_or(MemoryError::InvalidAddress(cur))?;
            rem -= chunk;
        }
        Ok(())
    }

    /// Reads guest RAM into `buf` in bounded chunks of at most [`MAX_DMA_CHUNK_BYTES`].
    pub fn read_ram(&self, paddr: u64, buf: &mut [u8]) -> Result<(), PhysicalBackendError> {
        self.validate_ram_span(paddr, buf.len())?;
        let mut offset = 0usize;
        while offset < buf.len() {
            let chunk = (buf.len() - offset).min(MAX_DMA_CHUNK_BYTES);
            let cur_paddr = paddr + offset as u64;
            let bytes = self
                .ram
                .host_read(cur_paddr - self.ram_base, chunk)
                .map_err(map_dma_memory_error)?;
            if bytes.len() != chunk {
                return Err(PhysicalBackendError::host(format!(
                    "DMA read returned short buffer ({} of {chunk} bytes) at {cur_paddr:#018x}",
                    bytes.len()
                )));
            }
            buf[offset..offset + chunk].copy_from_slice(&bytes);
            offset += chunk;
        }
        Ok(())
    }

    /// Writes `bytes` to guest RAM in bounded chunks of at most [`MAX_DMA_CHUNK_BYTES`].
    ///
    /// On native RAM, every chunk updates `SimpleMemory::write_generation` and
    /// invalidates overlapping `LR` reservations.
    pub fn write_ram(&mut self, paddr: u64, bytes: &[u8]) -> Result<(), PhysicalBackendError> {
        self.validate_ram_span(paddr, bytes.len())?;
        let mut offset = 0usize;
        while offset < bytes.len() {
            let chunk = (bytes.len() - offset).min(MAX_DMA_CHUNK_BYTES);
            let cur_paddr = paddr + offset as u64;
            self.ram
                .host_write(cur_paddr - self.ram_base, &bytes[offset..offset + chunk])
                .map_err(map_dma_memory_error)?;
            offset += chunk;
        }
        Ok(())
    }

    /// Allocates and reads `len` bytes from guest RAM (used by `VirtioDma` adapters).
    pub(crate) fn read_ram_vec(&self, paddr: u64, len: usize) -> Result<Vec<u8>, MemoryError> {
        if len == 0 {
            return Ok(Vec::new());
        }
        if !contains_range(self.ram_base, self.ram_size, paddr, len) {
            return Err(MemoryError::InvalidAddress(paddr));
        }
        let mut out = vec![0u8; len];
        let mut offset = 0usize;
        while offset < len {
            let chunk = (len - offset).min(MAX_DMA_CHUNK_BYTES);
            let bytes = self
                .ram
                .host_read(paddr + offset as u64 - self.ram_base, chunk)?;
            if bytes.len() != chunk {
                return Err(MemoryError::Backend(format!(
                    "short DMA read ({} of {chunk} bytes)",
                    bytes.len()
                )));
            }
            out[offset..offset + chunk].copy_from_slice(&bytes);
            offset += chunk;
        }
        Ok(out)
    }

    /// Writes `bytes` to guest RAM returning [`MemoryError`] (used by `VirtioDma` adapters).
    pub(crate) fn write_ram_mem(&mut self, paddr: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        if bytes.is_empty() {
            return Ok(());
        }
        if !contains_range(self.ram_base, self.ram_size, paddr, bytes.len()) {
            return Err(MemoryError::InvalidAddress(paddr));
        }
        let mut offset = 0usize;
        while offset < bytes.len() {
            let chunk = (bytes.len() - offset).min(MAX_DMA_CHUNK_BYTES);
            self.ram.host_write(
                paddr + offset as u64 - self.ram_base,
                &bytes[offset..offset + chunk],
            )?;
            offset += chunk;
        }
        Ok(())
    }
}

fn map_dma_memory_error(err: MemoryError) -> PhysicalBackendError {
    match err {
        MemoryError::Backend(ctx) => PhysicalBackendError::host(format!("DMA failed: {ctx}")),
        MemoryError::Protocol(ctx) => PhysicalBackendError::protocol(format!("DMA failed: {ctx}")),
        MemoryError::Unknown(ctx) => PhysicalBackendError::unknown(format!("DMA failed: {ctx}")),
        other => crate::physical::map_native_memory_error(other),
    }
}

/// Per-access context passed to [`MmioDevice`] callbacks.
pub struct BusAccessContext<'a> {
    initiator_hart: Option<u32>,
    mtime: u64,
    virtual_time: u64,
    event_sink: &'a mut dyn FnMut(PlatformEvent),
    dma: Option<DmaPort<'a>>,
}

impl<'a> BusAccessContext<'a> {
    pub(crate) fn new(
        initiator_hart: Option<u32>,
        mtime: u64,
        virtual_time: u64,
        event_sink: &'a mut dyn FnMut(PlatformEvent),
        dma: Option<DmaPort<'a>>,
    ) -> Self {
        Self {
            initiator_hart,
            mtime,
            virtual_time,
            event_sink,
            dma,
        }
    }

    /// Initiating hart ID (`Some(0)` for Hart 0, `None` for Debug SBA or `on_time`).
    pub fn initiator_hart(&self) -> Option<u32> {
        self.initiator_hart
    }

    /// Current shared CLINT `mtime`.
    pub fn mtime(&self) -> u64 {
        self.mtime
    }

    /// Current monotonic scheduling `virtual_time`.
    pub fn virtual_time(&self) -> u64 {
        self.virtual_time
    }

    /// Publishes one [`PlatformEvent`] after the device validates its transaction.
    pub fn publish_event(&mut self, event: PlatformEvent) {
        (self.event_sink)(event);
    }

    /// Returns the bounded [`DmaPort`] if this device is registered with [`DmaPolicy::RamOnly`].
    pub fn dma(&mut self) -> Option<&mut DmaPort<'a>> {
        self.dma.as_mut()
    }
}

/// Synchronous pluggable memory-mapped peripheral or ROM behind ADR-0002's
/// physical transaction boundary (ADR-0006 §6.1).
///
/// Every method must validate offset, alignment, width, access category, and
/// any [`DmaPort`] spans before mutating registers, RAM, IRQ state, or events.
pub trait MmioDevice: Send {
    /// Human-readable device name used in diagnostics and traces.
    fn name(&self) -> &'static str;

    /// Aperture size in bytes (must be non-zero and match board registration).
    fn size(&self) -> u64;

    /// Whether instruction fetches are permitted from this aperture.
    fn supports_fetch(&self) -> bool {
        false
    }

    /// Whether atomic read-modify-write (`AMO`) envelopes are accepted.
    ///
    /// `LR` and `SC` are always rejected pre-dispatch on non-RAM apertures
    /// regardless of this flag.
    fn supports_atomic_rmw(&self) -> bool {
        false
    }

    /// Resets device state according to `kind`.
    fn reset(&mut self, kind: ResetKind);

    /// Current local interrupt output bitmask (bits `0..32`), reconciled into
    /// the PLIC through the device's declared `IrqBinding` entries.
    fn irq_mask(&self) -> u32 {
        0
    }

    /// Earliest future monotonic `virtual_time` tick at which this device
    /// requires [`Self::on_time`] to be called, or `None` when disarmed.
    fn next_deadline(&self) -> Option<u64> {
        None
    }

    /// Invoked when `self.next_deadline().is_some_and(|d| d <= now_tick)`.
    ///
    /// An `Ok(())` return must leave `self.next_deadline()` as `None` or
    /// `Some(next)` with `next > now_tick`. Returning `Err` or leaving a
    /// non-advancing deadline aborts due-event admission as `SimulatorFailure`.
    fn on_time(
        &mut self,
        _now_tick: u64,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        Ok(())
    }

    /// Services a validated read or fetch at `offset` relative to aperture base.
    fn read(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        access: PhysicalAccessKind,
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError>;

    /// Services a validated write at `offset` relative to aperture base.
    fn write(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        payload: &[u8],
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError>;

    /// Services an atomic read-modify-write envelope at `offset` when
    /// [`Self::supports_atomic_rmw`] returns `true`.
    fn atomic_rmw(
        &mut self,
        _request: &AtomicRequest<'_>,
        _offset: u64,
        _ctx: &mut BusAccessContext<'_>,
    ) -> AtomicBackendResult {
        Err(PhysicalBackendError::target(
            PhysicalTargetRejectionReason::UnsupportedCategory,
            "target window accepts plain loads and stores only",
        ))
    }

    /// Encodes this device's mutable state as a versioned canonical section
    /// (ADR-0007 §5.3).  The default reports that the device is not
    /// checkpointable, so a device that keeps it fails checkpointing closed.
    fn snapshot_state(
        &self,
    ) -> Result<crate::snapshot::SnapshotSection, crate::snapshot::SnapshotError> {
        Err(crate::snapshot::SnapshotError::NotCheckpointable)
    }

    /// Installs a canonical section into this freshly constructed device
    /// (ADR-0007 §5.3).  The default reports that the device is not
    /// checkpointable.
    fn restore_state(
        &mut self,
        _schema_version: u32,
        _bytes: &[u8],
    ) -> Result<(), crate::snapshot::SnapshotError> {
        Err(crate::snapshot::SnapshotError::NotCheckpointable)
    }
}
