//! The native `SystemBus`: RAM, CLINT, PLIC, UART and HTIF windows.

use crate::blocking::{BlockingDeviceEvent, BlockingInitiator, DeviceOutcome, DevicePath};
use crate::memory::{contains_range, MemoryError, MemoryInterface, SimpleMemory};
use crate::peripherals::{
    Clint, Plic, Uart16550, VirtioDma, VirtioMmioBlk, CLINT_SIZE, PLIC_SIZE, VIRTIO_MMIO_SIZE,
};
use crate::physical::{
    AtomicAccessKind, AtomicBackend, AtomicBackendResult, AtomicRequest, AtomicResponse,
    NativeAtomicTarget, NativePhysicalTarget, PhysicalAccessKind, PhysicalBackend,
    PhysicalBackendError, PhysicalBackendResult, PhysicalRequest, PhysicalResponse,
    PhysicalResponseBytes, PhysicalResponseCompletion, PhysicalTargetRejectionReason,
    PhysicalWidth,
};
use crate::ram::RamSlot;
use std::sync::{Arc, Mutex};

use super::*;

/// Fixed native UART base address.
pub const SYSTEM_BUS_UART_BASE: u64 = 0x1000_0000;
/// Native SystemBus UART window.  This intentionally remains wider than the
/// UART target's eight-byte register range: the Platform keeps the historical
/// `0x100` window, and the in-tree device target answers the same eight
/// register offsets the native branch always has.
pub const SYSTEM_BUS_UART_WINDOW: usize = 0x100;
/// Fixed native HTIF/tohost endpoint base address.
pub const SYSTEM_BUS_HTIF_BASE: u64 = 0x4000_8000;
/// Native HTIF endpoint span.
pub const SYSTEM_BUS_HTIF_SIZE: usize = 8;
/// SiFive CLINT window. ACLINT 1.0-rc4 packs one MSWI and one MTIMER here.
pub const SYSTEM_BUS_CLINT_BASE: u64 = 0x0200_0000;
/// Byte length of [`SYSTEM_BUS_CLINT_BASE`]. The window ends at `0x0200_C000`.
pub const SYSTEM_BUS_CLINT_SIZE: usize = CLINT_SIZE;
/// PLIC 1.0.0 window. One hart, context 0 machine and context 1 supervisor.
pub const SYSTEM_BUS_PLIC_BASE: u64 = 0x0C00_0000;
/// Byte length of the implemented [`SYSTEM_BUS_PLIC_BASE`] window.
/// That window ends at `0x0C40_0000`. PLIC specification 1.0.0's full map
/// is 64 MiB, `0x0C00_0000` through `0x0FFF_FFFF`.
pub const SYSTEM_BUS_PLIC_SIZE: usize = PLIC_SIZE;
/// Simulator-only level word for PLIC source 1. Bit 0. Not a PLIC register.
/// Offset `0x400000` in the architectural map is context 512's threshold.
pub const SYSTEM_BUS_PLIC_GATEWAY: u64 = 0x4000_0000;
/// Total number of PLIC interrupt source IDs in the native Platform (`1..32` valid; `0` reserved).
pub const SYSTEM_BUS_PLIC_NUM_SOURCES: u32 = 32;
/// PLIC interrupt source ID wired to the in-tree native UART16550 (`QEMU virt` convention).
pub const SYSTEM_BUS_PLIC_UART_SOURCE: u32 = 10;
/// VirtIO-MMIO v2 block device (`virtio-blk`) base address (`QEMU virt` slot 0).
pub const SYSTEM_BUS_VIRTIO_BLK_BASE: u64 = 0x1000_1000;
/// Byte length of [`SYSTEM_BUS_VIRTIO_BLK_BASE`].
pub const SYSTEM_BUS_VIRTIO_BLK_SIZE: usize = VIRTIO_MMIO_SIZE;
/// PLIC interrupt source ID wired to the optional in-tree VirtIO-MMIO block device.
pub const SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE: u32 = 8;
/// SiFive Test Finisher (`sifive,test1`) syscon window base address (`QEMU virt` convention).
pub const SYSTEM_BUS_SYSCON_BASE: u64 = 0x0010_0000;
/// Byte length of [`SYSTEM_BUS_SYSCON_BASE`].
pub const SYSTEM_BUS_SYSCON_SIZE: usize = 0x1000;
/// SiFive Test Finisher command: failure (`(code << 16) | 0x3333`).
pub const SYSCON_FINISHER_FAIL: u32 = 0x3333;
/// SiFive Test Finisher command: clean poweroff (`0x5555`).
pub const SYSCON_FINISHER_PASS: u32 = 0x5555;
/// SiFive Test Finisher command: reboot/reset (`0x7777`).
pub const SYSCON_FINISHER_RESET: u32 = 0x7777;

/// Decoded action emitted by a guest write to the SiFive Test Finisher window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SysconAction {
    /// Clean poweroff or failure exit with code (`0` for `FINISHER_PASS`).
    Poweroff(u32),
    /// System reset (`FINISHER_RESET`).
    Reset,
}

/// Lines the platform presents to hart 0 at an instruction boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentedInterruptLines {
    pub msip: bool,
    pub mtip: bool,
    pub meip: bool,
    pub seip: bool,
}

impl PresentedInterruptLines {
    pub(crate) const fn clear() -> Self {
        Self {
            msip: false,
            mtip: false,
            meip: false,
            seip: false,
        }
    }
}

/// System Bus connecting CPU, RAM, and Peripherals
///
/// # Memory Map
/// - RAM: Configurable base address and size
/// - CLINT: Fixed at 0x02000000, size 0xC000
/// - PLIC: Fixed at 0x0C000000, size 0x400000
/// - Source-1 level: simulator-only word at 0x40000000, not a PLIC register
/// - UART: Fixed at 0x10000000, size 0x100
/// - HTIF: Fixed at 0x40008000, size 8 (tohost register)
///
/// # UART Access Restrictions
/// The UART 16550 only supports byte-wide (8-bit) register access.
/// Multi-byte accesses (halfword, word, dword) to UART addresses will fail
/// with `MemoryError::InvalidAddress`. This is intentional as real UART
/// hardware typically does not support multi-byte accesses.
///
/// # HTIF (Host-Target Interface)
/// The HTIF device at 0x40008000 provides exit signal support:
/// - Write to tohost triggers exit check
/// - Read returns 0 (no signal)
/// - After processing exit, value is cleared
pub struct SystemBus {
    ram: RamSlot,
    uart: Arc<Mutex<Uart16550>>,
    ram_base: u64,
    ram_size: usize,
    uart_base: u64,
    uart_size: usize,
    htif_base: u64,
    htif_size: usize,
    /// Callback for HTIF write events (exit signal detection)
    htif_write_callback: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    /// Callback for SiFive Test Finisher syscon poweroff/reset writes
    syscon_callback: Option<Arc<dyn Fn(SysconAction) + Send + Sync>>,
    /// Optional in-tree VirtIO-MMIO v2 block device mapped at `0x1000_1000`
    virtio_blk: Option<VirtioMmioBlk>,
    /// device D4: the UART window's one publication sink, installed once by
    /// [`crate::machine::Platform::build`].  A transmitted byte reaches the
    /// window's `PlatformEvent` queue and the host output callback only
    /// through this site, on the native route and through a device target
    /// alike.
    uart_sink: Option<Arc<dyn Fn(u8) + Send + Sync>>,
    /// device D1/D3: the selected device targets, present only on the TLM
    /// route.  `None` keeps the native UART and HTIF branches exactly as they
    /// were.
    devices: Option<DevicePath>,
    clint: Clint,
    clint_base: u64,
    clint_size: usize,
    plic: Plic,
    plic_base: u64,
    plic_size: usize,
    gateway_base: u64,
    /// Host/gateway level bitmask for PLIC sources `1..32` (bit `id` = source
    /// `id`). Pending is set only while a source's effective level is high and
    /// the source is not in service (PLIC specification 1.0.0, level gateway).
    /// Bit 1 also backs the simulator-only level word at `0x4000_0000`.
    plic_source_levels: u32,
    /// Wrapping delta `virtual_time.wrapping_sub(clint.mtime)` separating the
    /// monotonic Platform scheduling virtual-time cursor (ADR-0004 §4.1/§4.4)
    /// from guest/debug MMIO writes to CLINT `mtime` (`0x0200_BFF8`). Every
    /// modeled-time advance moves both together; only direct `mtime` stores
    /// change this bias so guest rewinds never erase elapsed grant time.
    virtual_time_bias: u64,
    /// Committed-write bookkeeping for the HTIF endpoint (dev-plan §5.6 D-c).
    ///
    /// The endpoint is one eight-byte block, so its exact committed-write
    /// bookkeeping is a single per-block version: every write that commits
    /// through it (typed dword, raw native write, or the write side of one
    /// AMO envelope) bumps it.  Rejected writes bump nothing.  No LR/SC can
    /// ever consult it — the D-c policy rejects both kinds before any check —
    /// so the counter exists to keep the endpoint's commit bookkeeping exact
    /// and uniform with the RAM domain rather than to feed a live snapshot.
    htif_committed_writes: u64,
    /// quantum D3: the Hart's local offset `O` in Platform ticks and the
    /// cumulative boundary-sync count, beside the CLINT under the bus lock, so
    /// a device access can flush the offset (quantum F1) and a fresh Platform
    /// cannot inherit any of them.
    local_offset: u64,
    quantum_syncs: u64,
    /// quantum D3: the anchor `E`, committed time at the last sync, idle jump,
    /// `mtime` store or direct `Q` = 0 advance. A flush moves `C` without
    /// moving it, so `L - E` is the whole accumulated offset (quantum D11).
    anchor: u64,
    /// quantum F1: a Hart device access flushed the offset during the current
    /// turn, so that turn's boundary syncs even when the flush found `O` zero.
    device_marked: bool,
    /// quantum D3: a flush moved committed time during the current turn, so the
    /// boundary counts its sync even when its own commit is a no-op.
    flush_moved: bool,
    /// quantum D3/D9: the value of the last guest or debug store to `mtime`.
    /// A store re-anchors `E` and rebases the contract's in-crate ledger.
    #[cfg(test)]
    mtime_store: Option<u64>,
    /// delay D5: the time facts around each device charge. A device target runs
    /// under the bus lock, so a test cannot read them from outside.
    #[cfg(test)]
    device_times: Vec<DeviceTimes>,
}

/// delay D5: the Platform's time at one point of a device completion.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeviceTimes {
    /// Committed `mtime`.
    pub(crate) committed: u64,
    /// The quantum's uncommitted local offset.
    pub(crate) local_offset: u64,
    /// The open turn's pending transport ticks.
    pub(crate) pending_ticks: u64,
}

impl SystemBus {
    pub fn new(
        ram: Arc<Mutex<SimpleMemory>>,
        uart: Arc<Mutex<Uart16550>>,
        ram_base: u64,
        ram_size: usize,
    ) -> Self {
        Self::with_ram_slot(
            RamSlot::native(ram, ram_base, ram_size),
            uart,
            ram_base,
            ram_size,
            None,
        )
    }

    /// Adds the selectable guest-RAM slot without changing [`Self::new`].
    ///
    /// `devices` is the TLM route's selected device path; the native route
    /// passes `None` and keeps the UART and HTIF branches (device D1/D3).
    pub(crate) fn with_ram_slot(
        ram: RamSlot,
        uart: Arc<Mutex<Uart16550>>,
        ram_base: u64,
        ram_size: usize,
        devices: Option<DevicePath>,
    ) -> Self {
        Self {
            ram,
            uart,
            ram_base,
            ram_size,
            uart_base: SYSTEM_BUS_UART_BASE,
            uart_size: SYSTEM_BUS_UART_WINDOW,
            htif_base: HTIF_BASE,
            htif_size: HTIF_SIZE,
            htif_write_callback: None,
            syscon_callback: None,
            virtio_blk: None,
            uart_sink: None,
            devices,
            htif_committed_writes: 0,
            // quantum D3/F9: a fresh Platform starts with no local offset, no
            // counted syncs and `E` = `C` = 0, so no prior generation can
            // inherit an offset or an anchor.
            local_offset: 0,
            quantum_syncs: 0,
            anchor: 0,
            device_marked: false,
            flush_moved: false,
            #[cfg(test)]
            mtime_store: None,
            #[cfg(test)]
            device_times: Vec::new(),
            // clock_freq is the unused TLM crystal. The public clock is
            // advance_mtime, one tick per completed Hart turn.
            clint: Clint::new(SYSTEM_BUS_CLINT_BASE, 1, 0),
            clint_base: SYSTEM_BUS_CLINT_BASE,
            clint_size: SYSTEM_BUS_CLINT_SIZE,
            plic: Plic::with_default_config(SYSTEM_BUS_PLIC_BASE),
            plic_base: SYSTEM_BUS_PLIC_BASE,
            plic_size: SYSTEM_BUS_PLIC_SIZE,
            gateway_base: SYSTEM_BUS_PLIC_GATEWAY,
            plic_source_levels: 0,
            virtual_time_bias: 0,
        }
    }

    /// `mtime` in the native CLINT. Reset is 0 (ACLINT 1.0-rc4 line 198).
    pub fn mtime(&self) -> u64 {
        self.clint.read_mtime()
    }

    /// Monotonic committed scheduling virtual time in Platform ticks
    /// (ADR-0004 §4.1/§4.4). Advances with every turn, charged delay, and WFI
    /// idle jump, and is unaffected by guest or debug MMIO stores to `mtime`.
    pub fn virtual_time(&self) -> u64 {
        self.clint.read_mtime().wrapping_add(self.virtual_time_bias)
    }

    /// Monotonic local scheduling virtual time (`virtual_time + local_offset`).
    #[cfg(feature = "capi")]
    pub(crate) fn local_virtual_time(&self) -> u64 {
        self.virtual_time().wrapping_add(self.local_offset)
    }

    pub fn machine_interrupt_lines(&self) -> PresentedInterruptLines {
        let msip = self.clint.read_msip(0).is_some_and(|value| value & 1 != 0);
        let mtime = self.clint.read_mtime();
        let mtip = self
            .clint
            .read_mtimecmp(0)
            .is_some_and(|compare| mtime >= compare);
        // A presented line is the context output, not the pending bit alone.
        // Priority 0 and a threshold at or above the priority keep the line low.
        PresentedInterruptLines {
            msip,
            mtip,
            meip: self.plic.find_highest_priority_interrupt(0) != 0,
            seip: self.plic.find_highest_priority_interrupt(1) != 0,
        }
    }

    /// Add one tick. Does not touch `mcycle` or `minstret`.
    pub fn advance_mtime(&mut self) {
        self.clint.advance_one_tick();
        // quantum D3: a direct advance of committed time re-anchors `E`. This
        // is the `Q` = 0 path, where `E` therefore always equals `C`.
        self.anchor = self.clint.read_mtime();
    }

    /// quantum D3: the Hart's local offset `O` in Platform ticks.
    pub(crate) fn local_offset(&self) -> u64 {
        self.local_offset
    }

    /// quantum D3: the Hart's local time `L` = `C + O`, wrapping.
    fn local_time(&self) -> u64 {
        self.clint.read_mtime().wrapping_add(self.local_offset)
    }

    /// quantum D11: this turn's local time measured from the anchor `E`.
    ///
    /// `L - E` with wrapping subtraction.  A flush moves `C` and `O` without
    /// moving `E`, so measuring from the anchor keeps the whole accumulated
    /// offset after one; the RAM adapter adds this turn's already-charged
    /// ticks to publish the transaction's local time.
    pub(crate) fn turn_local_base(&self) -> u64 {
        self.local_time().wrapping_sub(self.anchor)
    }

    /// quantum D3: the anchor `E` in Platform ticks, `C` at the last sync,
    /// idle jump, `mtime` store or direct `Q` = 0 advance.
    #[cfg(test)]
    pub(crate) fn anchor(&self) -> u64 {
        self.anchor
    }

    /// quantum F1: open a guest turn. A Hart device access by debug work marks
    /// with no turn in progress, so no mark and no flush crosses into the next
    /// guest turn.
    pub(crate) fn begin_transport_turn(&mut self) {
        self.device_marked = false;
        self.flush_moved = false;
    }

    /// quantum F1: whether this turn's Hart device access marked it for a
    /// boundary sync.
    pub(crate) fn device_marked(&self) -> bool {
        self.device_marked
    }

    /// quantum F1: flush `O` into `C` under this same bus lock, before a Hart
    /// device access sees it, and mark the turn.
    ///
    /// The current turn's delay is still pending, so the device observes the
    /// parity `mtime`. A flush is not a boundary: it makes no target call,
    /// charges no delay, changes no counter, republishes nothing, is not
    /// counted and leaves `E` unchanged (quantum D3). It marks the turn even
    /// when it found `O` zero, because that turn ends in a sync either way.
    fn flush_local_time(&mut self) {
        if self.local_offset != 0 {
            let committed = self.clint.read_mtime().wrapping_add(self.local_offset);
            self.clint.write_mtime(committed);
            self.local_offset = 0;
            self.flush_moved = true;
        }
        self.device_marked = true;
    }

    /// quantum D3/D9: one guest or debug store to `mtime` re-anchors `E` and
    /// records the rebase the contract's ledger checks.
    fn store_anchors_mtime(&mut self) {
        let committed = self.clint.read_mtime();
        self.anchor = committed;
        #[cfg(test)]
        {
            self.mtime_store = Some(committed);
        }
    }

    /// quantum D3/D9: the last guest or debug store to `mtime`, for the
    /// in-crate rebase of the conservation ledger.
    #[cfg(test)]
    pub(crate) fn take_mtime_store(&mut self) -> Option<u64> {
        self.mtime_store.take()
    }

    /// Sead a local offset without moving committed time or the anchor. Only a
    /// test seeds a boundary with `O` non-zero, because every production
    /// boundary syncs (quantum D6/F7).
    #[cfg(test)]
    pub(crate) fn seed_local_offset(&mut self, offset: u64) {
        self.local_offset = offset;
    }

    /// Sead an F1 turn mark with no device access behind it, so a test can
    /// check that a turn start clears it (quantum F1).
    #[cfg(test)]
    pub(crate) fn seed_turn_mark(&mut self) {
        self.device_marked = true;
    }

    /// quantum F1: flush the pending offset exactly as a Hart device access
    /// does. A test uses it to reach a flush-only failing turn, whose real path
    /// needs an unknown completion behind a translation walk.
    #[cfg(test)]
    pub(crate) fn flush_local_time_for_test(&mut self) {
        self.flush_local_time();
    }

    /// quantum D3/D10: the cumulative count of counted boundary syncs in this
    /// Platform generation.
    pub(crate) fn quantum_syncs(&self) -> u64 {
        self.quantum_syncs
    }

    /// quantum D4: one turn's `advance` enters the local offset `O` in place of
    /// committed time.  A turn with delay ticks checks that local time
    /// `L = C + O + advance` stays representable and a refused advance enters
    /// neither `C` nor `O`; a turn with no delay ticks wraps, like the native
    /// one-tick path (quantum F10).
    pub(crate) fn accumulate_local_offset(
        &mut self,
        advance: u64,
        checked: bool,
    ) -> Result<(), String> {
        if checked {
            let fits = self
                .clint
                .read_mtime()
                .checked_add(self.local_offset)
                .and_then(|local| local.checked_add(advance));
            let vfits = self
                .virtual_time()
                .checked_add(self.local_offset)
                .and_then(|local| local.checked_add(advance));
            if (self.virtual_time_bias == 0 && fits.is_none()) || vfits.is_none() {
                return Err(format!(
                    "Platform local time overflow advancing by {advance} ticks"
                ));
            }
        }
        self.local_offset = self.local_offset.wrapping_add(advance);
        Ok(())
    }

    /// quantum D3: one boundary sync.  Committed time takes the local offset
    /// (wrapping, quantum F10) and the offset returns to zero.  Every sync
    /// re-anchors `E` and clears the F1 turn mark.
    ///
    /// A boundary counts its sync once when it moved committed time or an F1
    /// flush moved it during that turn, so `count` is true only for the
    /// exchange's first moving sync; a second moving sync in the same boundary
    /// commits time without counting again, and a boundary whose sync and flush
    /// both found `O` zero is a no-op and is not counted.  It makes no target
    /// call and charges no delay.
    ///
    /// The result is whether committed time moved during this boundary at all,
    /// by this commit or by an earlier flush in the same turn, so a flush-only
    /// failing turn still republishes `time` and the machine lines from the new
    /// committed time (quantum D3, F1, F6).
    pub(crate) fn commit_local_time(&mut self, count: bool) -> bool {
        let moved = self.local_offset != 0;
        if moved {
            let committed = self.clint.read_mtime().wrapping_add(self.local_offset);
            self.clint.write_mtime(committed);
            self.local_offset = 0;
        }
        self.anchor = self.clint.read_mtime();
        let flushed = self.flush_moved;
        if count && (moved || flushed) {
            self.quantum_syncs += 1;
        }
        self.device_marked = false;
        self.flush_moved = false;
        moved || flushed
    }

    /// Hart 0 compare. Reset is all-ones.
    pub fn mtimecmp(&self) -> Option<u64> {
        self.clint.read_mtimecmp(0)
    }

    /// Idle-jump `mtime`. Does not tick `mcycle` or `minstret`.
    ///
    /// quantum D3: every write to committed time except a flush re-anchors `E`,
    /// so an idle jump and the in-crate `set_platform_mtime` keep `E` = `C`.
    pub fn set_mtime(&mut self, value: u64) {
        self.clint.write_mtime(value);
        self.anchor = self.clint.read_mtime();
    }

    /// Advance committed `mtime` by `ticks` (wrapping) for a native zero-delay
    /// fast-path batch, keeping `anchor` synchronized.
    pub(crate) fn advance_mtime_by_wrapping(&mut self, ticks: u64) {
        let next = self.clint.read_mtime().wrapping_add(ticks);
        self.clint.write_mtime(next);
        self.anchor = next;
    }

    /// Configured guest-RAM physical base address and byte size.
    pub(crate) fn ram_window(&self) -> (u64, usize) {
        (self.ram_base, self.ram_size)
    }

    /// Set callback for HTIF write events
    pub fn set_htif_write_callback<F>(&mut self, callback: F)
    where
        F: Fn(u64) + Send + Sync + 'static,
    {
        self.htif_write_callback = Some(Arc::new(callback));
    }

    /// Installs the single Platform sink for SiFive Test Finisher writes.
    pub fn set_syscon_callback<F>(&mut self, callback: F)
    where
        F: Fn(SysconAction) + Send + Sync + 'static,
    {
        self.syscon_callback = Some(Arc::new(callback));
    }

    /// Attaches an in-tree VirtIO-MMIO block device at [`SYSTEM_BUS_VIRTIO_BLK_BASE`]
    /// wired to PLIC source [`SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE`].
    pub fn set_virtio_blk(&mut self, device: VirtioMmioBlk) {
        self.virtio_blk = Some(device);
        self.reconcile_plic_source(SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE);
    }

    /// Installs the UART window's one publication sink (device D4).
    ///
    /// Every path that transmits a byte calls it: the native branch's raw
    /// write, the in-tree device target's reported event and the typed byte
    /// write.  [`crate::machine::Platform::build`] installs it once, so a
    /// transmitted byte reaches the window's `PlatformEvent` queue and the
    /// host output callback at one site and before the store retires.
    pub(crate) fn set_uart_sink<F>(&mut self, sink: F)
    where
        F: Fn(u8) + Send + Sync + 'static,
    {
        self.uart_sink = Some(Arc::new(sink));
    }

    /// Publishes one transmitted UART byte through the window's sink.
    fn publish_uart(&self, byte: u8) {
        if let Some(sink) = &self.uart_sink {
            sink(byte);
        }
    }

    /// Publishes one HTIF write value through the window's sink and bumps the
    /// endpoint's committed-write bookkeeping.
    ///
    /// The typed dword write, the raw native write, the write side of one AMO
    /// envelope and an accepted device transaction all reach the endpoint's
    /// single sink and version through this method.
    fn publish_htif_write(&mut self, value: u64) {
        if let Some(callback) = &self.htif_write_callback {
            callback(value);
        }
        self.htif_committed_writes += 1;
    }

    /// Publishes one device access's at-most-one event through its window's
    /// sink (device D4, htif D4) and charges its annotated delay.
    ///
    /// The device adapter has already rejected an event on a read, a second
    /// event, another window's event and, on the HTIF window, a value other than
    /// the request's eight data bytes (htif D10), so a failure never reaches
    /// this site and an accepted access publishes at most one.
    ///
    /// delay D4/D5: the charge is taken first, through the guest-RAM slot's one
    /// ledger, so a charge that fails returns the host failure and publishes
    /// nothing.  Only a Hart access is counted: debug-inbound work is validated
    /// and uncharged, exactly as the guest-RAM adapter's debug rule keeps it.
    fn finish_device(
        &mut self,
        outcome: DeviceOutcome,
        initiator: BlockingInitiator,
        address: u64,
    ) -> PhysicalBackendResult {
        let DeviceOutcome {
            response,
            event,
            delay,
        } = outcome;
        #[cfg(test)]
        self.record_device_times();
        self.ram
            .charge_device_delay(address, delay, initiator == BlockingInitiator::Hart)?;
        #[cfg(test)]
        self.record_device_times();
        match event {
            Some(BlockingDeviceEvent::UartTransmit(byte)) => self.publish_uart(byte),
            Some(BlockingDeviceEvent::HtifWrite(value)) => self.publish_htif_write(value),
            None => {}
        }
        if response.is_ok() && self.is_uart(address) && !self.uart_typed_access_refused() {
            self.reconcile_in_tree_uart_irq();
        }
        response
    }

    #[cfg(test)]
    fn record_device_times(&mut self) {
        self.device_times.push(DeviceTimes {
            committed: self.clint.read_mtime(),
            local_offset: self.local_offset,
            pending_ticks: self.ram.pending_transport_ticks(),
        });
    }

    #[cfg(test)]
    pub(crate) fn take_device_times(&mut self) -> Vec<DeviceTimes> {
        std::mem::take(&mut self.device_times)
    }

    /// Returns the HTIF endpoint's committed-write version.
    ///
    /// The counter bumps once per write committed through the endpoint
    /// (typed dword, raw native write, or the write side of one AMO
    /// envelope) and never on a rejected request.  Under the D-c policy no
    /// LR/SC reaches the endpoint, so the value is bookkeeping evidence
    /// only; it is not consulted by any conditional check.
    pub fn htif_committed_write_version(&self) -> u64 {
        self.htif_committed_writes
    }

    /// Check if address is HTIF MMIO
    fn is_htif(&self, addr: u64) -> bool {
        contains_range(self.htif_base, self.htif_size, addr, 1)
    }

    fn is_ram(&self, addr: u64) -> bool {
        contains_range(self.ram_base, self.ram_size, addr, 1)
    }

    fn is_uart(&self, addr: u64) -> bool {
        contains_range(self.uart_base, self.uart_size, addr, 1)
    }

    fn in_uart(&self, addr: u64, width: usize) -> bool {
        contains_range(self.uart_base, self.uart_size, addr, width)
    }

    fn in_htif(&self, addr: u64, width: usize) -> bool {
        contains_range(self.htif_base, self.htif_size, addr, width)
    }

    /// device D5: whether the typed `MemoryInterface` view must refuse the UART
    /// window because a host target serves it.
    ///
    /// A host-served window has no Rust register file, so the typed read and
    /// write return [`MemoryError::InvalidAddress`] instead of reading or
    /// mutating a stale object.  An in-tree window keeps today's answers.
    fn uart_typed_access_refused(&self) -> bool {
        self.devices
            .as_ref()
            .is_some_and(DevicePath::uart_window_is_host_served)
    }

    /// quantum F1: whether a request is routed to a device window. An unmapped
    /// address is not a device and does not flush.
    fn in_device(&self, addr: u64, width: usize) -> bool {
        self.in_clint(addr, width)
            || self.in_plic(addr, width)
            || self.in_gateway(addr, width)
            || self.in_syscon(addr, width)
            || self.in_virtio_blk(addr, width)
            || self.in_uart(addr, width)
            || self.in_htif(addr, width)
    }

    fn in_virtio_blk(&self, addr: u64, width: usize) -> bool {
        self.virtio_blk.is_some()
            && contains_range(
                SYSTEM_BUS_VIRTIO_BLK_BASE,
                SYSTEM_BUS_VIRTIO_BLK_SIZE,
                addr,
                width,
            )
    }

    fn in_syscon(&self, addr: u64, width: usize) -> bool {
        contains_range(SYSTEM_BUS_SYSCON_BASE, SYSTEM_BUS_SYSCON_SIZE, addr, width)
    }

    fn in_clint(&self, addr: u64, width: usize) -> bool {
        contains_range(self.clint_base, self.clint_size, addr, width)
    }

    fn in_plic(&self, addr: u64, width: usize) -> bool {
        contains_range(self.plic_base, self.plic_size, addr, width)
    }

    fn in_gateway(&self, addr: u64, width: usize) -> bool {
        contains_range(self.gateway_base, 4, addr, width)
    }

    fn plic_source_in_service(&self, source_id: u32) -> bool {
        self.plic.is_in_service(source_id)
    }

    fn plic_source_effective_level(&self, source_id: u32) -> bool {
        if source_id == 0 || source_id >= self.plic.num_sources() {
            return false;
        }
        let host_or_gw = (self.plic_source_levels >> source_id) & 1 != 0;
        if source_id == SYSTEM_BUS_PLIC_UART_SOURCE && !self.uart_typed_access_refused() {
            let uart_irq = self.uart.lock().is_ok_and(|uart| uart.interrupt_pending());
            host_or_gw || uart_irq
        } else if source_id == SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE {
            let virtio_irq = self
                .virtio_blk
                .as_ref()
                .is_some_and(VirtioMmioBlk::interrupt_pending);
            host_or_gw || virtio_irq
        } else {
            host_or_gw
        }
    }

    /// Forward `source_id` once while its effective level is high and it is not
    /// in service. A forwarded request stays pending until claim. The gateway
    /// cannot retract it (PLIC specification 1.0.0, Interrupt Gateways).
    fn reconcile_plic_source(&mut self, source_id: u32) {
        if source_id == 0 || source_id >= self.plic.num_sources() {
            return;
        }
        if self.plic_source_in_service(source_id)
            || !self.plic_source_effective_level(source_id)
            || self.plic.is_pending(source_id)
        {
            return;
        }
        self.plic.trigger_interrupt(source_id);
    }

    fn reconcile_all_plic_sources(&mut self) {
        for source_id in 1..self.plic.num_sources() {
            self.reconcile_plic_source(source_id);
        }
    }

    /// Sets the host/gateway level for PLIC external interrupt `source_id`
    /// (`1..SYSTEM_BUS_PLIC_NUM_SOURCES`) and reconciles its level gateway.
    /// Returns `false` when `source_id` is out of range (`0` or `>= 32`).
    pub fn set_plic_source_level(&mut self, source_id: u32, level: bool) -> bool {
        if source_id == 0 || source_id >= self.plic.num_sources() {
            return false;
        }
        if level {
            self.plic_source_levels |= 1u32 << source_id;
        } else {
            self.plic_source_levels &= !(1u32 << source_id);
        }
        self.reconcile_plic_source(source_id);
        true
    }

    /// Effective level currently seen by the PLIC gateway for `source_id`.
    pub fn plic_source_level(&self, source_id: u32) -> bool {
        self.plic_source_effective_level(source_id)
    }

    fn reconcile_in_tree_uart_irq(&mut self) {
        self.reconcile_plic_source(SYSTEM_BUS_PLIC_UART_SOURCE);
    }

    /// Delivers one host-to-guest byte to the in-tree UART RX FIFO and
    /// reconciles PLIC source [`SYSTEM_BUS_PLIC_UART_SOURCE`].
    pub(crate) fn receive_in_tree_uart(&mut self, byte: u8) -> Result<(), MemoryError> {
        {
            let mut uart = self
                .uart
                .lock()
                .map_err(|_| MemoryError::Backend("UART lock poisoned".into()))?;
            uart.receive_byte(byte);
        }
        self.reconcile_in_tree_uart_irq();
        Ok(())
    }

    /// Plain 4-byte and 8-byte CLINT accesses. `mtime` is the dword at
    /// `0xBFF8`, hart 0 `mtimecmp` the dword at `0x4000`, and `msip` the
    /// word at offset 0 (ACLINT 1.0-rc4 SiFive compatibility table).
    fn transact_clint(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        let descriptor = request.descriptor();
        if descriptor.category == PhysicalAccessKind::Fetch {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                "CLINT does not support instruction fetches",
            ));
        }
        let width = descriptor.width.bytes();
        if width != 4 && width != 8 {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedWidth,
                "CLINT native accesses are 4 or 8 bytes",
            ));
        }
        if !descriptor.paddr.is_multiple_of(width as u64) {
            // The span is inside the window, so this is not an unmapped
            // address. The unprivileged load/store rule allows either an
            // address-misaligned exception or an access fault when the
            // region does not support the alignment. This profile's hart
            // raises address-misaligned before any transaction. A raw
            // request that still arrives is a target error, the same class
            // `map_native_memory_error` uses for a misaligned native access.
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::TargetError,
                "CLINT access is not naturally aligned",
            ));
        }
        let offset = descriptor.paddr - self.clint_base;
        match descriptor.category {
            PhysicalAccessKind::DataRead => {
                let value = self.clint.read_mapped(offset, width).map_err(|error| {
                    PhysicalBackendError::target(
                        PhysicalTargetRejectionReason::TargetError,
                        error.to_string(),
                    )
                })?;
                let bytes = value.to_le_bytes();
                Ok(PhysicalResponse::new(
                    descriptor,
                    PhysicalResponseCompletion::Read(PhysicalResponseBytes::from_slice(
                        &bytes[..width],
                    )),
                ))
            }
            PhysicalAccessKind::DataWrite => {
                let payload = request.write_payload().ok_or_else(|| {
                    PhysicalBackendError::protocol(
                        "validated native CLINT write was missing its payload",
                    )
                })?;
                let mut raw = [0u8; 8];
                raw[..width].copy_from_slice(payload);
                let old_vtime = self.virtual_time();
                self.clint
                    .write_mapped(offset, u64::from_le_bytes(raw), width)
                    .map_err(|error| {
                        PhysicalBackendError::target(
                            PhysicalTargetRejectionReason::TargetError,
                            error.to_string(),
                        )
                    })?;
                // quantum D3/D9: a guest or debug store to `mtime` re-anchors
                // the anchor, because it is a write to committed time that is
                // not a flush. Preserve the monotonic scheduling cursor.
                if offset == crate::peripherals::clint::reg_offset::MTIME
                    || offset == crate::peripherals::clint::reg_offset::MTIME + 4
                {
                    self.virtual_time_bias = old_vtime.wrapping_sub(self.clint.read_mtime());
                    self.store_anchors_mtime();
                }
                Ok(PhysicalResponse::new(
                    descriptor,
                    PhysicalResponseCompletion::WriteAcknowledgement,
                ))
            }
            PhysicalAccessKind::Fetch => {
                unreachable!("native CLINT fetch category was rejected before device access")
            }
        }
    }

    /// Four-byte PLIC accesses. A claim read claims. A complete write ends
    /// service and, when source 1's level is still high, sets pending again.
    fn transact_plic(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        let descriptor = request.descriptor();
        if descriptor.category == PhysicalAccessKind::Fetch {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                "PLIC does not support instruction fetches",
            ));
        }
        if descriptor.width.bytes() != 4 {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedWidth,
                "PLIC native accesses are 4 bytes",
            ));
        }
        if !descriptor.paddr.is_multiple_of(4) {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::TargetError,
                "PLIC access is not naturally aligned",
            ));
        }
        let offset = descriptor.paddr - self.plic_base;
        match descriptor.category {
            PhysicalAccessKind::DataRead => {
                let value = self.plic.read_guest_word(offset);
                let bytes = value.to_le_bytes();
                Ok(PhysicalResponse::new(
                    descriptor,
                    PhysicalResponseCompletion::Read(PhysicalResponseBytes::from_slice(&bytes)),
                ))
            }
            PhysicalAccessKind::DataWrite => {
                let payload = request.write_payload().ok_or_else(|| {
                    PhysicalBackendError::protocol(
                        "validated native PLIC write was missing its payload",
                    )
                })?;
                let mut raw = [0u8; 4];
                raw.copy_from_slice(payload);
                if self.plic.write_guest_word(offset, u32::from_le_bytes(raw)) {
                    self.reconcile_all_plic_sources();
                }
                Ok(PhysicalResponse::new(
                    descriptor,
                    PhysicalResponseCompletion::WriteAcknowledgement,
                ))
            }
            PhysicalAccessKind::Fetch => {
                unreachable!("native PLIC fetch category was rejected before device access")
            }
        }
    }

    /// Bit 0 at `0x4000_0000` is the simulator-only level for PLIC source 1.
    fn transact_gateway(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        let descriptor = request.descriptor();
        if descriptor.category == PhysicalAccessKind::Fetch {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                "PLIC gateway does not support instruction fetches",
            ));
        }
        if descriptor.width.bytes() != 4 {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedWidth,
                "PLIC gateway native accesses are 4 bytes",
            ));
        }
        if descriptor.paddr != self.gateway_base {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::TargetError,
                "PLIC gateway access is not naturally aligned",
            ));
        }
        match descriptor.category {
            PhysicalAccessKind::DataRead => {
                let value = u32::from((self.plic_source_levels >> 1) & 1 != 0);
                let bytes = value.to_le_bytes();
                Ok(PhysicalResponse::new(
                    descriptor,
                    PhysicalResponseCompletion::Read(PhysicalResponseBytes::from_slice(&bytes)),
                ))
            }
            PhysicalAccessKind::DataWrite => {
                let payload = request.write_payload().ok_or_else(|| {
                    PhysicalBackendError::protocol(
                        "validated native PLIC gateway write was missing its payload",
                    )
                })?;
                let mut raw = [0u8; 4];
                raw.copy_from_slice(payload);
                self.set_plic_source_level(1, u32::from_le_bytes(raw) & 1 != 0);
                Ok(PhysicalResponse::new(
                    descriptor,
                    PhysicalResponseCompletion::WriteAcknowledgement,
                ))
            }
            PhysicalAccessKind::Fetch => {
                unreachable!("native PLIC gateway fetch category was rejected before device access")
            }
        }
    }

    /// SiFive Test Finisher (`sifive,test1`) at `0x0010_0000` (4-byte word).
    fn transact_syscon(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        let descriptor = request.descriptor();
        if descriptor.category == PhysicalAccessKind::Fetch {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                "syscon does not support instruction fetches",
            ));
        }
        if descriptor.width != PhysicalWidth::Word {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedWidth,
                "syscon native accesses are 4-byte words",
            ));
        }
        let offset = descriptor.paddr - SYSTEM_BUS_SYSCON_BASE;
        if !offset.is_multiple_of(4) {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::TargetError,
                "syscon access is not 4-byte aligned",
            ));
        }
        match descriptor.category {
            PhysicalAccessKind::DataRead => Ok(PhysicalResponse::new(
                descriptor,
                PhysicalResponseCompletion::Read(PhysicalResponseBytes::from_slice(&[0; 4])),
            )),
            PhysicalAccessKind::DataWrite => {
                let payload = request.write_payload().ok_or_else(|| {
                    PhysicalBackendError::protocol(
                        "validated native syscon write was missing its payload",
                    )
                })?;
                let mut raw = [0u8; 4];
                raw.copy_from_slice(payload);
                if offset == 0 {
                    self.handle_syscon_write(u32::from_le_bytes(raw));
                }
                Ok(PhysicalResponse::new(
                    descriptor,
                    PhysicalResponseCompletion::WriteAcknowledgement,
                ))
            }
            PhysicalAccessKind::Fetch => {
                unreachable!("native syscon fetch category was rejected before device access")
            }
        }
    }

    fn handle_syscon_write(&self, value: u32) {
        let action = match value & 0xFFFF {
            SYSCON_FINISHER_PASS => Some(SysconAction::Poweroff(0)),
            SYSCON_FINISHER_FAIL => {
                let code = value >> 16;
                Some(SysconAction::Poweroff(if code == 0 { 1 } else { code }))
            }
            SYSCON_FINISHER_RESET => Some(SysconAction::Reset),
            _ => None,
        };
        if let (Some(action), Some(callback)) = (action, self.syscon_callback.as_ref()) {
            callback(action);
        }
    }

    /// Optional VirtIO-MMIO v2 block device (`virtio-blk`) at `0x1000_1000`.
    ///
    /// Control registers (`0x000..0x100`) require 4-byte aligned word accesses;
    /// device configuration space (`0x100..0x200`) supports naturally aligned
    /// 1-, 2-, 4-, and 8-byte accesses per VirtIO 1.2 §4.2.2.
    fn transact_virtio_blk(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        struct RamSlotDma<'a> {
            ram: &'a RamSlot,
            ram_base: u64,
            ram_size: usize,
        }
        impl VirtioDma for RamSlotDma<'_> {
            fn read_guest(&self, paddr: u64, len: usize) -> Result<Vec<u8>, MemoryError> {
                if len == 0 {
                    return Ok(Vec::new());
                }
                if !contains_range(self.ram_base, self.ram_size, paddr, len) {
                    return Err(MemoryError::InvalidAddress(paddr));
                }
                self.ram.host_read(paddr - self.ram_base, len)
            }
            fn write_guest(&self, paddr: u64, bytes: &[u8]) -> Result<(), MemoryError> {
                if bytes.is_empty() {
                    return Ok(());
                }
                if !contains_range(self.ram_base, self.ram_size, paddr, bytes.len()) {
                    return Err(MemoryError::InvalidAddress(paddr));
                }
                self.ram.host_write(paddr - self.ram_base, bytes)
            }
            fn check_readable(&self, paddr: u64, len: usize) -> Result<(), MemoryError> {
                if len == 0 {
                    return Ok(());
                }
                if !contains_range(self.ram_base, self.ram_size, paddr, len) {
                    return Err(MemoryError::InvalidAddress(paddr));
                }
                if self.ram.native_memory().is_some() {
                    return Ok(());
                }
                // On TLM targets, verify the selected RAM target actually serves the
                // complete span before any disk mutation occurs.
                let mut cur = paddr;
                let mut rem = len;
                while rem > 0 {
                    let chunk = rem.min(crate::peripherals::virtio_blk::DMA_CHUNK_BYTES);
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
            fn check_writable(&self, paddr: u64, len: usize) -> Result<(), MemoryError> {
                if len == 0 {
                    return Ok(());
                }
                if !contains_range(self.ram_base, self.ram_size, paddr, len) {
                    return Err(MemoryError::InvalidAddress(paddr));
                }
                if self.ram.native_memory().is_some() {
                    return Ok(());
                }
                // On TLM targets, probe actual debug-write acceptance in bounded chunks
                // (preserving existing contents) before any disk mutation occurs.
                let mut cur = paddr;
                let mut rem = len;
                while rem > 0 {
                    let chunk = rem.min(crate::peripherals::virtio_blk::DMA_CHUNK_BYTES);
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
        }

        let descriptor = request.descriptor();
        if descriptor.category == PhysicalAccessKind::Fetch {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                "virtio-blk does not support instruction fetches",
            ));
        }
        let offset = descriptor.paddr - SYSTEM_BUS_VIRTIO_BLK_BASE;
        let width = descriptor.width.bytes();
        let config_base = crate::peripherals::virtio_blk::reg_offset::CONFIG_BASE;
        let config_end = crate::peripherals::virtio_blk::reg_offset::CONFIG_END;

        if (config_base..config_end).contains(&offset) {
            if !offset.is_multiple_of(width as u64) {
                return Err(PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::TargetError,
                    "virtio-blk config access is not naturally aligned",
                ));
            }
            if offset + (width as u64) > config_end {
                return Err(PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::Unmapped,
                    "virtio-blk config access crosses config space boundary",
                ));
            }
            return match descriptor.category {
                PhysicalAccessKind::DataRead => {
                    let dev = self
                        .virtio_blk
                        .as_ref()
                        .expect("virtio-blk presence checked by in_virtio_blk");
                    let bytes = dev.read_config(offset, width);
                    Ok(PhysicalResponse::new(
                        descriptor,
                        PhysicalResponseCompletion::Read(PhysicalResponseBytes::from_slice(&bytes)),
                    ))
                }
                PhysicalAccessKind::DataWrite => Ok(PhysicalResponse::new(
                    descriptor,
                    PhysicalResponseCompletion::WriteAcknowledgement,
                )),
                PhysicalAccessKind::Fetch => unreachable!(),
            };
        }

        if descriptor.width != PhysicalWidth::Word {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedWidth,
                "virtio-blk control accesses are 4-byte words",
            ));
        }
        if !offset.is_multiple_of(4) {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::TargetError,
                "virtio-blk control access is not 4-byte aligned",
            ));
        }
        if offset >= config_end {
            return match descriptor.category {
                PhysicalAccessKind::DataRead => Ok(PhysicalResponse::new(
                    descriptor,
                    PhysicalResponseCompletion::Read(PhysicalResponseBytes::from_slice(&[0; 4])),
                )),
                PhysicalAccessKind::DataWrite => Ok(PhysicalResponse::new(
                    descriptor,
                    PhysicalResponseCompletion::WriteAcknowledgement,
                )),
                PhysicalAccessKind::Fetch => unreachable!(),
            };
        }

        match descriptor.category {
            PhysicalAccessKind::DataRead => {
                let dev = self
                    .virtio_blk
                    .as_ref()
                    .expect("virtio-blk presence checked by in_virtio_blk");
                let bytes = dev.read_control_u32(offset).to_le_bytes();
                Ok(PhysicalResponse::new(
                    descriptor,
                    PhysicalResponseCompletion::Read(PhysicalResponseBytes::from_slice(&bytes)),
                ))
            }
            PhysicalAccessKind::DataWrite => {
                let payload = request.write_payload().ok_or_else(|| {
                    PhysicalBackendError::protocol(
                        "validated native virtio-blk write was missing its payload",
                    )
                })?;
                let mut raw = [0u8; 4];
                raw.copy_from_slice(payload);
                let value = u32::from_le_bytes(raw);
                let dma = RamSlotDma {
                    ram: &self.ram,
                    ram_base: self.ram_base,
                    ram_size: self.ram_size,
                };
                let dev = self
                    .virtio_blk
                    .as_mut()
                    .expect("virtio-blk presence checked by in_virtio_blk");
                dev.write_control_u32(offset, value, &dma)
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
                self.reconcile_plic_source(SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE);
                Ok(PhysicalResponse::new(
                    descriptor,
                    PhysicalResponseCompletion::WriteAcknowledgement,
                ))
            }
            PhysicalAccessKind::Fetch => unreachable!(),
        }
    }

    /// Creates a validated raw native backend view over this exact bus.
    ///
    /// The caller supplies the shared bus handle used by the legacy typed
    /// `MemoryInterface` view; this method only wraps that handle and never
    /// clones RAM, UART state, or the HTIF callback.
    pub fn physical_backend(bus: Arc<Mutex<Self>>) -> NativeSystemBusBackend {
        NativeSystemBusBackend::new(bus)
    }

    /// Alias for [`Self::physical_backend`].
    pub fn native_backend(bus: Arc<Mutex<Self>>) -> NativeSystemBusBackend {
        Self::physical_backend(bus)
    }

    /// Services one complete raw non-atomic request for the native map.
    ///
    /// This is deliberately separate from the legacy typed methods below.  The
    /// typed methods preserve their historical start-address HTIF checks and
    /// alignment/error behavior; this method applies full-span routing and raw
    /// byte semantics for the T2 adapter only.
    fn native_transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        self.native_transact_from(request, BlockingInitiator::Hart)
    }

    /// Services one raw request with explicit transport initiator provenance.
    ///
    /// The Hart ports use [`BlockingInitiator::Hart`]; the Debug Module's
    /// inbound system bus port uses [`BlockingInitiator::DebugInbound`]
    /// (dev-plan D3). Routing, fault semantics and side effects are identical.
    fn native_transact_from(
        &mut self,
        request: &PhysicalRequest<'_>,
        initiator: BlockingInitiator,
    ) -> PhysicalBackendResult {
        request
            .validate()
            .map_err(|error| PhysicalBackendError::protocol(error.to_string()))?;

        let descriptor = request.descriptor();
        if !request.span().is_non_wrapping() {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::RangeOverflow,
                format!(
                    "physical span starting at {:#018x} with width {} wraps the address space",
                    descriptor.paddr,
                    descriptor.width.bytes()
                ),
            ));
        }

        // RAM retains first-match priority, but only when it accepts the whole
        // request span.  A request that crosses RAM's end is not stitched from
        // RAM and another target.  The selected slot is either the native
        // `SimpleMemory` or the caller's blocking RAM target.
        if contains_range(
            self.ram_base,
            self.ram_size,
            descriptor.paddr,
            descriptor.width.bytes(),
        ) {
            let offset = descriptor.paddr.checked_sub(self.ram_base).ok_or_else(|| {
                PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::Unmapped,
                    "RAM address is below its configured base",
                )
            })?;
            // quantum D11: a Hart transaction carries the turn's local time
            // from the anchor; a Debug Module inbound request carries none.
            let local_base_ticks = if initiator == BlockingInitiator::Hart {
                self.turn_local_base()
            } else {
                0
            };
            return self.ram.raw(request, offset, initiator, local_base_ticks);
        }

        // quantum F1: a Hart-origin access routed to a device window flushes
        // the local offset under this same bus lock, before the device sees
        // the access, so the device observes the parity `mtime`; this turn's
        // delay is still pending. The turn is marked either way, so a marked
        // turn ends in a boundary sync. An unmapped address is not a device,
        // and a `DebugInbound` request is F4's.
        if initiator == BlockingInitiator::Hart
            && self.in_device(descriptor.paddr, descriptor.width.bytes())
        {
            self.flush_local_time();
        }

        if self.in_clint(descriptor.paddr, descriptor.width.bytes()) {
            return self.transact_clint(request);
        }

        if self.in_plic(descriptor.paddr, descriptor.width.bytes()) {
            return self.transact_plic(request);
        }

        if self.in_gateway(descriptor.paddr, descriptor.width.bytes()) {
            return self.transact_gateway(request);
        }

        if self.in_syscon(descriptor.paddr, descriptor.width.bytes()) {
            return self.transact_syscon(request);
        }

        if self.in_virtio_blk(descriptor.paddr, descriptor.width.bytes()) {
            return self.transact_virtio_blk(request);
        }

        // The native UART keeps the historical 0x100-byte SystemBus window,
        // but the raw target is byte-only and cannot be fetched as code.  On
        // the TLM route these answers are still the Platform's pre-target
        // policy, and the selected device target answers the access itself
        // (device D1/D3).
        if contains_range(
            self.uart_base,
            self.uart_size,
            descriptor.paddr,
            descriptor.width.bytes(),
        ) {
            if descriptor.category == PhysicalAccessKind::Fetch {
                return Err(PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::UnsupportedCategory,
                    "UART does not support instruction fetches",
                ));
            }
            if descriptor.width != PhysicalWidth::Byte {
                return Err(PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::UnsupportedWidth,
                    "UART native accesses are byte-only",
                ));
            }

            if self.devices.is_some() {
                let outcome = self
                    .devices
                    .as_ref()
                    .expect("checked above")
                    .uart()
                    .transact(request, initiator);
                return self.finish_device(outcome, initiator, descriptor.paddr);
            }

            let offset = descriptor.paddr - self.uart_base;
            let mut uart = self
                .uart
                .lock()
                .map_err(|_| PhysicalBackendError::host("UART lock poisoned"))?;
            return match descriptor.category {
                PhysicalAccessKind::DataRead => {
                    let byte = uart.read_reg(offset);
                    drop(uart);
                    self.reconcile_in_tree_uart_irq();
                    Ok(PhysicalResponse::new(
                        descriptor,
                        PhysicalResponseCompletion::Read(PhysicalResponseBytes::from_slice(&[
                            byte,
                        ])),
                    ))
                }
                PhysicalAccessKind::DataWrite => {
                    let payload = request.write_payload().ok_or_else(|| {
                        PhysicalBackendError::protocol(
                            "validated native UART write was missing its payload",
                        )
                    })?;
                    // device D4: the register helper reports the transmitted
                    // byte, and the window's sink publishes it once.  The
                    // UART lock is not held across the host callback.
                    let transmitted = uart.write_reg_reporting(offset, payload[0]);
                    drop(uart);
                    self.reconcile_in_tree_uart_irq();
                    if let Some(byte) = transmitted {
                        self.publish_uart(byte);
                    }
                    Ok(PhysicalResponse::new(
                        descriptor,
                        PhysicalResponseCompletion::WriteAcknowledgement,
                    ))
                }
                PhysicalAccessKind::Fetch => {
                    unreachable!("native UART fetch category was rejected before device access")
                }
            };
        }

        // HTIF is an exact eight-byte endpoint for the raw port.  Its legacy
        // typed SystemBus methods intentionally remain start-address-only
        // below; this stricter check is not applied to that compatibility path.
        if contains_range(
            self.htif_base,
            self.htif_size,
            descriptor.paddr,
            descriptor.width.bytes(),
        ) {
            if descriptor.category == PhysicalAccessKind::Fetch {
                return Err(PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::UnsupportedCategory,
                    "HTIF does not support instruction fetches",
                ));
            }
            if descriptor.width != PhysicalWidth::Doubleword {
                return Err(PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::UnsupportedWidth,
                    "HTIF native endpoint requires one complete eight-byte transfer",
                ));
            }
            if descriptor.paddr != self.htif_base {
                return Err(PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::Unmapped,
                    "HTIF request does not start at its complete endpoint",
                ));
            }

            // device D1/D3, htif D3: on the TLM route the endpoint's plain dword
            // read and write are one blocking transaction to the selected
            // target, which is the in-tree endpoint unless the selection names a
            // host one.  The atomic envelope below stays Platform-side and never
            // reaches it.
            if self.devices.is_some() {
                let outcome = self
                    .devices
                    .as_ref()
                    .expect("checked above")
                    .htif()
                    .transact(request, initiator);
                return self.finish_device(outcome, initiator, descriptor.paddr);
            }

            return match descriptor.category {
                PhysicalAccessKind::DataRead => Ok(PhysicalResponse::new(
                    descriptor,
                    PhysicalResponseCompletion::Read(PhysicalResponseBytes::from_slice(&[0; 8])),
                )),
                PhysicalAccessKind::DataWrite => {
                    let payload = request.write_payload().ok_or_else(|| {
                        PhysicalBackendError::protocol(
                            "validated native HTIF write was missing its payload",
                        )
                    })?;
                    let value = match <[u8; 8]>::try_from(payload) {
                        Ok(bytes) => u64::from_le_bytes(bytes),
                        Err(_) => {
                            return Err(PhysicalBackendError::protocol(
                                "validated HTIF write payload was not eight bytes",
                            ));
                        }
                    };
                    self.publish_htif_write(value);
                    Ok(PhysicalResponse::new(
                        descriptor,
                        PhysicalResponseCompletion::WriteAcknowledgement,
                    ))
                }
                PhysicalAccessKind::Fetch => {
                    unreachable!("native HTIF fetch category was rejected before device access")
                }
            };
        }

        Err(PhysicalBackendError::target(
            PhysicalTargetRejectionReason::Unmapped,
            format!(
                "no native target accepts the complete {:?} span at {:#018x} ({} bytes)",
                descriptor.category,
                descriptor.paddr,
                descriptor.width.bytes()
            ),
        ))
    }

    /// Services one atomic operation envelope for the native map (dev-plan
    /// §5.2 M1, §5.6 D-c).
    ///
    /// Routing mirrors the ordinary raw path: RAM executes the shared
    /// critical-section primitive, the byte-only UART window rejects every
    /// atomic request on width before mutation, and the HTIF endpoint
    /// applies the approved D-c policy — LR and SC are target rejections
    /// before any callback or mutation, while one RMW envelope is a single
    /// indivisible transaction whose old value is the endpoint's zero read
    /// and whose write side invokes the callback exactly once inside this
    /// critical section.  A backend that cannot provide the envelope
    /// rejects before mutation; lock poison is a host failure, never a
    /// fabricated target response.
    fn native_transact_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
        request
            .validate()
            .map_err(|error| PhysicalBackendError::protocol(error.to_string()))?;

        let descriptor = request.descriptor();
        if !request.span().is_non_wrapping() {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::RangeOverflow,
                format!(
                    "atomic span starting at {:#018x} with width {} wraps the address space",
                    descriptor.paddr,
                    descriptor.width.bytes()
                ),
            ));
        }

        // RAM retains first-match priority for complete spans, exactly as the
        // ordinary raw path, and executes the shared critical section.
        if contains_range(
            self.ram_base,
            self.ram_size,
            descriptor.paddr,
            descriptor.width.bytes(),
        ) {
            // quantum D11: every atomic envelope is Hart-origin, so it carries
            // the turn's local time from the anchor.
            return self.ram.atomic(request, self.turn_local_base());
        }

        // quantum F1: an atomic envelope routed to a device window flushes the
        // local offset under this same bus lock and marks the turn, exactly as
        // the plain path does. Every atomic envelope is Hart-origin.
        if self.in_device(descriptor.paddr, descriptor.width.bytes()) {
            self.flush_local_time();
        }

        if self.in_clint(descriptor.paddr, descriptor.width.bytes()) {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                "CLINT window accepts plain loads and stores only",
            ));
        }

        if self.in_plic(descriptor.paddr, descriptor.width.bytes())
            || self.in_gateway(descriptor.paddr, descriptor.width.bytes())
        {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                "PLIC window accepts plain loads and stores only",
            ));
        }

        if self.in_syscon(descriptor.paddr, descriptor.width.bytes()) {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                "syscon window accepts plain loads and stores only",
            ));
        }

        if self.in_virtio_blk(descriptor.paddr, descriptor.width.bytes()) {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                "virtio-blk window accepts plain loads and stores only",
            ));
        }

        // The UART window is byte-only: every atomic width (4 or 8 bytes) is
        // a target rejection before any register, FIFO, or callback effect.
        if contains_range(
            self.uart_base,
            self.uart_size,
            descriptor.paddr,
            descriptor.width.bytes(),
        ) {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedWidth,
                "UART native accesses are byte-only; no atomic width is supported",
            ));
        }

        // The HTIF endpoint implements approved D-c: LR/SC reject before any
        // callback or mutation; one dword RMW at the exact endpoint is a
        // single indivisible envelope whose old value is the zero read and
        // whose write side fires the callback exactly once.
        if contains_range(
            self.htif_base,
            self.htif_size,
            descriptor.paddr,
            descriptor.width.bytes(),
        ) {
            if descriptor.width != PhysicalWidth::Doubleword {
                return Err(PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::UnsupportedWidth,
                    "HTIF native endpoint requires one complete eight-byte transfer",
                ));
            }
            if descriptor.paddr != self.htif_base {
                return Err(PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::Unmapped,
                    "HTIF request does not start at its complete endpoint",
                ));
            }
            return match descriptor.kind {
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
                        PhysicalBackendError::protocol(
                            "validated RMW envelope was missing its operand",
                        )
                    })?;
                    // One critical section under the bus lock: the old value
                    // is the endpoint's zero read, the transformed write
                    // fires the callback exactly once, and the commit bumps
                    // the endpoint bookkeeping.
                    let old = [0u8; 8];
                    let new = transform.apply(&old, operand);
                    self.publish_htif_write(u64::from_le_bytes(new));
                    Ok(AtomicResponse::rmw_for(request, &old))
                }
            };
        }

        Err(PhysicalBackendError::target(
            PhysicalTargetRejectionReason::Unmapped,
            format!(
                "no native target accepts the complete {:?} atomic span at {:#018x} ({} bytes)",
                descriptor.kind,
                descriptor.paddr,
                descriptor.width.bytes()
            ),
        ))
    }
    /// Inner typed byte write (kept separate from PLIC reconciliation so
    /// stage6 mutation patches on the UART publication block stay intact).
    fn write_byte_inner(&mut self, addr: u64, value: u8) -> Result<(), MemoryError> {
        if self.is_ram(addr) {
            return self.ram.write_byte(addr - self.ram_base, value);
        }
        if self.is_uart(addr) {
            // device D5: a host-served window has no register state to mutate.
            if self.uart_typed_access_refused() {
                return Err(MemoryError::InvalidAddress(addr));
            }
            let offset = addr - self.uart_base;
            // device D4: the typed byte write publishes through the UART sink,
            // exactly as the raw and device paths do.
            let transmitted = self
                .uart
                .lock()
                .map_err(|_| MemoryError::Backend("UART lock poisoned".into()))?
                .write_reg_reporting(offset, value);
            if let Some(byte) = transmitted {
                self.publish_uart(byte);
            }
            return Ok(());
        }
        Err(MemoryError::InvalidAddress(addr))
    }
}

impl MemoryInterface for SystemBus {
    fn read_dword(&self, addr: u64) -> Result<u64, MemoryError> {
        if contains_range(self.ram_base, self.ram_size, addr, 8) {
            return self.ram.read_dword(addr - self.ram_base);
        }
        if self.is_uart(addr) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        if self.is_htif(addr) {
            // HTIF tohost register reads return 0 (no signal pending)
            // This matches Spike behavior
            return Ok(0);
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn read_word(&self, addr: u64) -> Result<u32, MemoryError> {
        if contains_range(self.ram_base, self.ram_size, addr, 4) {
            return self.ram.read_word(addr - self.ram_base);
        }
        if self.in_syscon(addr, 4) && (addr - SYSTEM_BUS_SYSCON_BASE).is_multiple_of(4) {
            return Ok(0);
        }
        if self.is_uart(addr) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn read_half(&self, addr: u64) -> Result<u16, MemoryError> {
        if contains_range(self.ram_base, self.ram_size, addr, 2) {
            return self.ram.read_half(addr - self.ram_base);
        }
        if self.is_uart(addr) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn read_byte(&self, addr: u64) -> Result<u8, MemoryError> {
        if self.is_ram(addr) {
            return self.ram.read_byte(addr - self.ram_base);
        }
        if self.is_uart(addr) {
            // device D5: a host-served window has no register state to read.
            if self.uart_typed_access_refused() {
                return Err(MemoryError::InvalidAddress(addr));
            }
            let offset = addr - self.uart_base;
            return Ok(self
                .uart
                .lock()
                .map_err(|_| MemoryError::Backend("UART lock poisoned".into()))?
                .read_reg(offset));
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn read_word_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_word(addr)? as u64)
    }

    fn read_half_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_half(addr)? as u64)
    }

    fn read_byte_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_byte(addr)? as u64)
    }

    fn read_word_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        let val = self.read_word(addr)?;
        Ok((val as i32) as i64 as u64)
    }

    fn read_half_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        let val = self.read_half(addr)?;
        Ok((val as i16) as i64 as u64)
    }

    fn read_byte_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        let val = self.read_byte(addr)?;
        Ok((val as i8) as i64 as u64)
    }

    fn write_dword(&mut self, addr: u64, value: u64) -> Result<(), MemoryError> {
        if contains_range(self.ram_base, self.ram_size, addr, 8) {
            return self.ram.write_dword(addr - self.ram_base, value);
        }
        if self.is_uart(addr) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        if self.is_htif(addr) {
            // HTIF tohost write: one accepted write reaches the endpoint's
            // single sink and bumps its committed-write bookkeeping.
            self.publish_htif_write(value);
            return Ok(());
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn write_word(&mut self, addr: u64, value: u32) -> Result<(), MemoryError> {
        if contains_range(self.ram_base, self.ram_size, addr, 4) {
            return self.ram.write_word(addr - self.ram_base, value);
        }
        if self.in_syscon(addr, 4) && (addr - SYSTEM_BUS_SYSCON_BASE).is_multiple_of(4) {
            if addr == SYSTEM_BUS_SYSCON_BASE {
                self.handle_syscon_write(value);
            }
            return Ok(());
        }
        if self.is_uart(addr) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn write_half(&mut self, addr: u64, value: u16) -> Result<(), MemoryError> {
        if contains_range(self.ram_base, self.ram_size, addr, 2) {
            return self.ram.write_half(addr - self.ram_base, value);
        }
        if self.is_uart(addr) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn write_byte(&mut self, addr: u64, value: u8) -> Result<(), MemoryError> {
        let result = self.write_byte_inner(addr, value);
        if result.is_ok() && self.is_uart(addr) && !self.uart_typed_access_refused() {
            self.reconcile_in_tree_uart_irq();
        }
        result
    }

    fn size(&self) -> usize {
        self.ram_size + self.uart_size + self.clint_size // Approximate
    }
}

impl NativePhysicalTarget for SystemBus {
    fn transact_native(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        self.native_transact(request)
    }
}

impl NativeAtomicTarget for SystemBus {
    fn transact_native_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
        self.native_transact_atomic(request)
    }
}

// Retain a direct backend implementation for callers that own a bus value.  A
// shared `NativeSystemBusBackend` is the adapter to use when the legacy typed
// view must remain attached to the same `Arc<Mutex<SystemBus>>` instance.
impl PhysicalBackend for SystemBus {
    fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        self.native_transact(request)
    }
}

/// The DM's inbound physical backend: the same bus routing and lock domain as
/// the Hart ports, marked with debug-inbound initiator provenance.
pub(crate) struct InboundSystemBusBackend {
    bus: Arc<Mutex<SystemBus>>,
}

impl InboundSystemBusBackend {
    pub(crate) const fn new(bus: Arc<Mutex<SystemBus>>) -> Self {
        Self { bus }
    }
}

impl PhysicalBackend for InboundSystemBusBackend {
    fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        self.bus
            .lock()
            .map_err(|_| PhysicalBackendError::host("System bus lock poisoned"))?
            .native_transact_from(request, BlockingInitiator::DebugInbound)
    }
}

impl AtomicBackend for SystemBus {
    fn transact_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
        self.native_transact_atomic(request)
    }
}

#[cfg(test)]
mod loopback_typed_tests {
    use super::*;

    #[test]
    fn typed_write_byte_loopback_routes_to_rbr_and_suppresses_uart_sink() {
        let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
        let uart = Arc::new(Mutex::new(Uart16550::new(SYSTEM_BUS_UART_BASE)));
        let mut bus = SystemBus::new(ram, uart, 0x8000_0000, 0x4000);
        let published = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sink = published.clone();
        bus.set_uart_sink(move |b| sink.lock().unwrap().push(b));

        bus.write_byte(SYSTEM_BUS_UART_BASE + 4, 0x10).unwrap(); // MCR.LOOP
        bus.write_byte(SYSTEM_BUS_UART_BASE, b'K').unwrap(); // THR under loopback
        assert_eq!(bus.read_byte(SYSTEM_BUS_UART_BASE).unwrap(), b'K');
        assert!(
            published.lock().unwrap().is_empty(),
            "typed write_byte under MCR.LOOP must not publish to UART sink"
        );
    }
}
