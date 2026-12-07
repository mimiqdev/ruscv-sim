//! M5 ELF Executor
//!
//! Implements ELF loading and execution for the RISC-V simulator.
//! Provides `load_and_run` function for loading and executing ELF files
//! with tohost exit signal support.

use crate::blocking::{BlockingDeviceEvent, BlockingInitiator, DeviceOutcome, DevicePath};
use crate::core::{
    commits::CommitLogger, CoreState, RiscvCore, SimulatorFailure, StepOutcome,
    TrapContinuationPolicy,
};
use crate::elf::{ElfError, LoadImage, SignatureInfo};
use crate::jtag::{BitbangSession, DmiBus, DmiFault, RemoteBitbangConfig};
use crate::machine::{
    DebugBoundary, IsaProfile, MachineConfig, OwnedMachine, PlatformEvent, PlatformKind,
};
use crate::memory::{contains_range, MemoryError, MemoryInterface, SimpleMemory};
use crate::peripherals::{Clint, Plic, Uart16550, CLINT_SIZE, PLIC_SIZE};
pub use crate::physical::NativeSystemBusBackend;
use crate::physical::{
    AtomicAccessKind, AtomicBackend, AtomicBackendResult, AtomicRequest, AtomicResponse,
    NativeAtomicTarget, NativePhysicalTarget, PhysicalAccessKind, PhysicalBackend,
    PhysicalBackendError, PhysicalBackendResult, PhysicalRequest, PhysicalResponse,
    PhysicalResponseBytes, PhysicalResponseCompletion, PhysicalTargetRejectionReason,
    PhysicalWidth,
};
use crate::ram::RamSlot;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use thiserror::Error;

/// Execution result
#[derive(Debug, Clone, Default)]
pub struct ExecutionResult {
    /// Guest exit code when available (retained even on a reporting error),
    /// otherwise the run's failure code. A zero code alone does not establish
    /// success; callers must also inspect `error` and `timed_out`.
    pub exit_code: u32,
    /// Number of completed Hart turns, including retired instructions and trap
    /// entries. A started turn that ends in `SimulatorFailure` is not included.
    pub cycles: u64,
    /// Final program counter
    pub final_pc: u64,
    /// Whether execution timed out
    pub timed_out: bool,
    /// Whether an error occurred
    pub error: Option<String>,
    /// Signature section address (if available)
    pub signature_addr: Option<u64>,
    /// Signature data (if available)
    pub signature_data: Option<Vec<u8>>,
    /// The run's quantum facts (quantum D10); `None` when the quantum is off,
    /// whose stdout stays byte-identical.
    pub quantum: Option<crate::machine::QuantumFacts>,
}

/// What a configuration's attempt to read its declared signature region produced.
///
/// The two entry points read the region differently — the native bus through
/// [`dump_signature`], the flat library through its bounded inspection helper —
/// but they describe the outcome the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ArtifactOutcome {
    /// The image declares no signature region.
    Absent,
    /// The declared region was read.
    Read(Vec<u8>),
    /// The declared region is empty, which needs no bytes.
    Empty,
    /// The declared region could not be read; the message is diagnostic.
    Failed(String),
}

/// How a configuration reports a declared region it could not read.
///
/// The policy is an explicit input to the shared result construction rather than
/// a property of the read, because the two entry points document different
/// behavior: the CLI suppresses signature read errors, and the flat library
/// reports them through the result's error surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArtifactPolicy {
    /// Add the failure to the result's error surface.
    Report,
    /// Keep the documented CLI behavior of silent absence.
    Suppress,
}

/// The observed facts one run produced, in either entry point.
///
/// The exit code is supplied by the caller because a guest's RAM signal may
/// already have been cleared: nothing here reads memory, so no path can re-read
/// a signal it already consumed.
#[derive(Debug, Clone)]
struct ResultInputs<'a> {
    /// The guest's exit code, or the configuration's failure code.
    exit_code: u32,
    /// Completed Hart turns.
    cycles: u64,
    /// Final program counter describing the boundary of the run.
    final_pc: u64,
    /// Whether the budget was exhausted rather than the guest exiting.
    timed_out: bool,
    /// The primary failure, if the run ended in one.
    error: Option<String>,
    /// The image's declared signature metadata, if any.
    signature: Option<&'a SignatureInfo>,
    /// How an unreadable declared region is reported.
    artifact_policy: ArtifactPolicy,
}

impl<'a> ResultInputs<'a> {
    fn new(
        exit_code: u32,
        cycles: u64,
        final_pc: u64,
        timed_out: bool,
        error: Option<String>,
        signature: Option<&'a SignatureInfo>,
        artifact_policy: ArtifactPolicy,
    ) -> Self {
        Self {
            exit_code,
            cycles,
            final_pc,
            timed_out,
            error,
            signature,
            artifact_policy,
        }
    }

    /// Build the public result from the observed facts and artifact outcome.
    ///
    /// A primary failure is preserved; an artifact failure is appended when the
    /// policy reports it, so the exit, cycle count, final PC and the primary
    /// failure all survive artifact reporting.
    fn build(self, artifact: ArtifactOutcome) -> ExecutionResult {
        let (signature_data, artifact_error) = match artifact {
            ArtifactOutcome::Absent => (None, None),
            ArtifactOutcome::Read(bytes) => (Some(bytes), None),
            ArtifactOutcome::Empty => (Some(Vec::new()), None),
            ArtifactOutcome::Failed(message) => match self.artifact_policy {
                ArtifactPolicy::Report => (None, Some(message)),
                ArtifactPolicy::Suppress => (None, None),
            },
        };

        let error = match (self.error, artifact_error) {
            (primary, None) => primary,
            (None, Some(artifact)) => Some(artifact),
            (Some(primary), Some(artifact)) => Some(format!("{primary}; {artifact}")),
        };

        ExecutionResult {
            exit_code: self.exit_code,
            cycles: self.cycles,
            final_pc: self.final_pc,
            timed_out: self.timed_out,
            error,
            signature_addr: self.signature.map(|info| info.vaddr),
            signature_data,
            quantum: None,
        }
    }
}

/// Executor errors
#[derive(Error, Debug)]
pub enum ExecutorError {
    #[error("ELF loading failed: {0}")]
    ElfLoadError(#[from] ElfError),
    #[error("Memory allocation failed")]
    MemoryAllocationFailed,
    #[error("Execution timeout after {0} cycles")]
    Timeout(u64),
    #[error("Execution error: {0}")]
    ExecutionError(String),
    #[error("Invalid tohost address")]
    InvalidTohostAddress,
    #[error("Core execution error: {0}")]
    CoreError(#[from] anyhow::Error),
}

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
    /// PLIC source 1 level. Pending is set only while this is high and the
    /// source is not in service (PLIC specification 1.0.0, level gateway).
    gateway_level: bool,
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
            gateway_level: false,
        }
    }

    /// `mtime` in the native CLINT. Reset is 0 (ACLINT 1.0-rc4 line 198).
    pub fn mtime(&self) -> u64 {
        self.clint.read_mtime()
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
            if fits.is_none() {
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

    /// Set callback for HTIF write events
    pub fn set_htif_write_callback<F>(&mut self, callback: F)
    where
        F: Fn(u64) + Send + Sync + 'static,
    {
        self.htif_write_callback = Some(Arc::new(callback));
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
    /// this site and an accepted access publishes exactly one.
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
            || self.in_uart(addr, width)
            || self.in_htif(addr, width)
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

    fn source1_in_service(&self) -> bool {
        (0..2).any(|context| self.plic.get_claimed(context) == Some(1))
    }

    /// Forward source 1 once while its level is high and it is not in service.
    /// A forwarded request stays pending until claim. The gateway cannot
    /// retract it (PLIC specification 1.0.0, Interrupt Gateways).
    fn reconcile_source1(&mut self) {
        if self.source1_in_service() || !self.gateway_level || self.plic.is_pending(1) {
            return;
        }
        self.plic.trigger_interrupt(1);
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
                // not a flush.
                if offset == crate::peripherals::clint::reg_offset::MTIME
                    || offset == crate::peripherals::clint::reg_offset::MTIME + 4
                {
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
                    self.reconcile_source1();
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
                let value = u32::from(self.gateway_level);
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
                self.gateway_level = u32::from_le_bytes(raw) & 1 != 0;
                self.reconcile_source1();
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

/// Default maximum cycles before timeout
const DEFAULT_MAX_CYCLES: u64 = 10_000_000;

/// Default tohost address (matches Spike's HTIF at 0x40008000)
const DEFAULT_TOHOST: u64 = 0x4000_8000;

/// HTIF MMIO base address (matches Spike's HTIF device).
const HTIF_BASE: u64 = SYSTEM_BUS_HTIF_BASE;
/// HTIF MMIO size (single 8-byte register for tohost).
const HTIF_SIZE: usize = SYSTEM_BUS_HTIF_SIZE;

// HTIF (Host-Target Interface) constants
/// HTIF Device ID for syscall
pub(crate) const HTIF_DEVICE_SYSCALL: u64 = 0;
/// HTIF Command ID for syscall
pub(crate) const HTIF_CMD_SYSCALL: u64 = 0;
/// HTIF device shift
pub(crate) const HTIF_DEVICE_SHIFT: u64 = 56;
/// HTIF command shift
pub(crate) const HTIF_CMD_SHIFT: u64 = 48;
/// HTIF device mask
pub(crate) const HTIF_DEVICE_MASK: u64 = 0xFF << HTIF_DEVICE_SHIFT;
/// HTIF command mask
pub(crate) const HTIF_CMD_MASK: u64 = 0xFF << HTIF_CMD_SHIFT;
/// HTIF payload mask (lower 48 bits)
pub(crate) const HTIF_PAYLOAD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// Dump signature data from memory
///
/// Reads signature region from memory and returns as bytes.
/// Returns None if signature section info is not available.
pub fn dump_signature(
    mem: &Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
    sig_info: Option<&crate::elf::SignatureInfo>,
) -> Result<Option<Vec<u8>>, ExecutorError> {
    let sig_info = match sig_info {
        Some(info) => info,
        None => return Ok(None),
    };

    let addr = sig_info.vaddr;
    let size = sig_info.size;

    if size == 0 {
        return Ok(Some(Vec::new()));
    }

    let mut data = Vec::with_capacity(size as usize);
    let mut current_addr = addr;

    // Read memory in larger chunks to reduce lock overhead
    while data.len() < size as usize {
        let guard = mem.lock().unwrap();
        let bytes_to_read = ((size as usize - data.len()).min(8)).min(8);

        // Try to read 8 bytes at a time if aligned
        if bytes_to_read == 8 && current_addr % 8 == 0 {
            match guard.read_dword(current_addr) {
                Ok(value) => {
                    // Store bytes in little-endian order
                    for i in 0..8 {
                        data.push((value >> (i * 8)) as u8);
                    }
                    current_addr += 8;
                }
                Err(_) => {
                    // Fall back to byte-by-byte read
                    drop(guard);
                    break;
                }
            }
        } else {
            // Read byte by byte for remaining bytes
            match guard.read_byte(current_addr) {
                Ok(byte) => {
                    data.push(byte);
                    current_addr += 1;
                }
                Err(e) => {
                    return Err(ExecutorError::ExecutionError(format!(
                        "Failed to read signature byte at 0x{:016x}: {}",
                        current_addr, e
                    )));
                }
            }
        }
    }

    // Fall back to byte-by-byte read for remaining bytes
    while data.len() < size as usize {
        let guard = mem.lock().unwrap();
        match guard.read_byte(current_addr) {
            Ok(byte) => {
                data.push(byte);
                current_addr += 1;
            }
            Err(e) => {
                return Err(ExecutorError::ExecutionError(format!(
                    "Failed to read signature byte at 0x{:016x}: {}",
                    current_addr, e
                )));
            }
        }
    }

    Ok(Some(data))
}

/// Extract exit code from tohost value using HTIF format or alternative formats
///
/// Supports two formats:
/// 1. Standard HTIF format: tohost = (device << 56) | (cmd << 48) | payload
///    - device: 8 bits (device ID), must be 0 for syscall/exit
///    - cmd: 8 bits (command ID), must be 0 for exit
///    - payload: 48 bits, exit signal format: (exit_code << 1) | 1
///
/// 2. Alternative format (used by some test programs): tohost = (1 << 63) | exit_code
///    - bit 63: write marker
///    - bits 0-31: exit code directly
///
/// Extract exit code from tohost value using HTIF format or alternative formats
///
/// Returns the exit code if a valid exit signal is detected, None otherwise.
/// True for a host-view failure that must be reported, as opposed to an
/// ordinary unmapped/misaligned address that the run loop already treats as a
/// later observation (dev-plan D6: a failed debug transport is a host failure).
pub(crate) fn is_host_view_failure(error: &MemoryError) -> bool {
    matches!(
        error,
        MemoryError::Backend(_) | MemoryError::Protocol(_) | MemoryError::Unknown(_)
    )
}

pub(crate) fn try_extract_exit_code(tohost_value: u64) -> Option<u32> {
    // Skip zero value (no signal)
    if tohost_value == 0 {
        return None;
    }

    // Try standard HTIF format first
    // Extract device (bits 56-63)
    let device = (tohost_value & HTIF_DEVICE_MASK) >> HTIF_DEVICE_SHIFT;
    // Extract command (bits 48-55)
    let cmd = (tohost_value & HTIF_CMD_MASK) >> HTIF_CMD_SHIFT;
    // Extract payload (bits 0-47)
    let payload = tohost_value & HTIF_PAYLOAD_MASK;

    // Standard HTIF: device=0, cmd=0, payload lowest bit = 1
    if device == HTIF_DEVICE_SYSCALL && cmd == HTIF_CMD_SYSCALL && payload & 1 != 0 {
        return Some((payload >> 1) as u32);
    }

    // Try alternative format: (1 << 63) | exit_code
    // This is used by some RISC-V test programs that set bit 63 as a write marker
    if tohost_value & (1u64 << 63) != 0 {
        // Extract exit code from lower 32 bits (or 16 bits for small values)
        let exit_code = (tohost_value & 0xFFFFFFFF) as u32;
        return Some(exit_code);
    }

    // No recognized exit signal format
    None
}

/// Clear tohost value in memory (Spike-compatible behavior)
///
/// After processing a tohost write, the tohost location should be cleared to 0.
#[allow(dead_code)] // Retained raw-memory compatibility helper, not facade lifecycle.
pub(crate) fn clear_tohost(
    mem: &Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
    tohost_addr: u64,
    verbose: bool,
) {
    let tohost_pa = tohost_addr; // Already physical address in callers
    if let Ok(mut guard) = mem.lock() {
        // Write 8 bytes of zeros to clear tohost
        for i in 0..8 {
            if let Err(e) = guard.write_byte(tohost_pa + i, 0) {
                if verbose {
                    eprintln!("[WARN] Failed to clear tohost byte {}: {}", i, e);
                }
            }
        }
    } else if verbose {
        eprintln!("[WARN] Failed to lock memory for clear_tohost");
    }
}

/// Runner applies artifact policy to the Machine's raw inspection outcome.
fn machine_artifact(machine: &OwnedMachine) -> ArtifactOutcome {
    match machine.signature() {
        Some(Ok(bytes)) if bytes.is_empty() => ArtifactOutcome::Empty,
        Some(Ok(bytes)) => ArtifactOutcome::Read(bytes),
        None => ArtifactOutcome::Absent,
        Some(Err(error)) => {
            ArtifactOutcome::Failed(format!("Signature artifact unavailable: {error}"))
        }
    }
}

/// Build the CLI configuration's result from observed facts and its artifact read.
fn cli_result(
    machine: &OwnedMachine,
    placement: &ImagePlacement,
    exit_code: u32,
    cycles: u64,
    final_pc: u64,
    timed_out: bool,
    error: Option<String>,
) -> ExecutionResult {
    // quantum F7: every Runner return syncs before the facts are reported, so
    // the final result carries `C` = `L`. This is the bus-lock update F8
    // defines; no turn runs afterwards to need the Hart CSR republish. A
    // poisoned bus cannot report, so it appends to the run's error.
    let error = match machine.commit_local_time(true) {
        Ok(_) => error,
        Err(failure) => Some(match error {
            Some(error) => format!("{error}; {failure}"),
            None => failure.to_string(),
        }),
    };
    // quantum D10: the result carries the run's cumulative quantum facts,
    // present only when a quantum is selected.  A poisoned bus cannot report
    // them; the poisoned run has already failed elsewhere.
    let quantum = machine.quantum_facts(false).ok().flatten();
    let mut result = ResultInputs::new(
        exit_code,
        cycles,
        final_pc,
        timed_out,
        error,
        placement.signature_info(),
        ArtifactPolicy::Suppress,
    )
    .build(machine_artifact(machine));
    result.quantum = quantum;
    result
}

use std::path::Path;

/// The run-control decision both entry points share.
///
/// It owns the started-slot budget, counts completed Hart turns, names the
/// timeout diagnostic and applies the exit rule: an observed RAM exit signal is
/// decoded before it is cleared, so a run cannot lose the guest's code and no
/// path can re-read a signal it already consumed.
///
/// Configurations supply an ordered list of lazy signal observers, address
/// forms, diagnostics and result construction. This owner alone traverses that
/// list and selects the stop reason after accounting for the step.
#[derive(Debug)]
pub(crate) struct RunControl {
    /// Completed Hart turns (retirements and synchronous trap entries).
    cycles: u64,
    /// Started execution slots, including a slot that ended in a host failure.
    started_slots: u64,
    max_cycles: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum RunDecision<E> {
    Continue,
    GuestExit(u32),
    Timeout,
    ExecutionError(E),
}

fn format_failure(failure: SimulatorFailure) -> String {
    format!("{:?}: {}", failure.kind, failure.message)
}

impl RunControl {
    /// Start a run with a fixed instruction budget.
    pub(crate) fn new(max_cycles: u64) -> Self {
        Self {
            cycles: 0,
            started_slots: 0,
            max_cycles,
        }
    }

    /// Whether another execution slot may start inside the budget.
    pub(crate) fn may_execute(&self) -> bool {
        self.started_slots < self.max_cycles
    }

    /// Reserve one started slot.  A slot is consumed before the Hart is
    /// called, so a host/backend failure in the last slot cannot be retried.
    pub(crate) fn start_slot(&mut self) {
        debug_assert!(self.may_execute());
        self.started_slots += 1;
    }

    /// A halted poll, or a WFI wait that is parking for a debugger, did not
    /// complete a turn. D12: that time does not consume the turn budget.
    pub(crate) fn refund_uncompleted_slot(&mut self) {
        debug_assert!(self.started_slots > 0);
        self.started_slots -= 1;
    }

    /// Record one completed Hart turn.
    pub(crate) fn complete_turn(&mut self) {
        self.cycles += 1;
    }

    /// Legacy test/helper spelling: a manually retired turn also starts a slot.
    #[cfg(test)]
    fn retire(&mut self) {
        self.start_slot();
        self.complete_turn();
    }

    /// Decide whether execution may begin (including the zero-budget case).
    fn start<E>(&self) -> RunDecision<E> {
        if self.may_execute() {
            RunDecision::Continue
        } else {
            RunDecision::Timeout
        }
    }

    /// Account for a completed slot, then observe configured signals in
    /// priority order.  The slot was reserved before the Hart call.
    ///
    /// A failure consumes its started slot but does not complete a turn or run
    /// guest-visible stop observers.  A completed trap does complete a turn,
    /// and the same boundary observers can therefore let tohost retirement win
    /// over the final-slot timeout.
    fn after_completed<E>(
        &mut self,
        outcome: Result<(), E>,
        observers: &mut [&mut dyn FnMut(u64) -> Option<u32>],
    ) -> RunDecision<E> {
        if let Err(error) = outcome {
            return RunDecision::ExecutionError(error);
        }
        self.complete_turn();
        for observe in observers {
            if let Some(code) = observe(self.cycles) {
                return RunDecision::GuestExit(code);
            }
        }
        if self.may_execute() {
            RunDecision::Continue
        } else {
            RunDecision::Timeout
        }
    }

    /// Compatibility helper for existing callers that already reserve no
    /// explicit slot.  New runners use `start_slot` plus `after_completed`.
    #[cfg(test)]
    fn after_step<E>(
        &mut self,
        step: Result<(), E>,
        observers: &mut [&mut dyn FnMut(u64) -> Option<u32>],
    ) -> RunDecision<E> {
        if step.is_ok() {
            self.retire();
        }
        if let Err(error) = step {
            return RunDecision::ExecutionError(error);
        }
        for observe in observers {
            if let Some(code) = observe(self.cycles) {
                return RunDecision::GuestExit(code);
            }
        }
        self.start()
    }

    /// Instructions retired so far.
    pub(crate) fn cycles(&self) -> u64 {
        self.cycles
    }

    /// The timeout diagnostic a configuration reports when the budget ends the run.
    fn timeout_message(&self) -> String {
        format!("Timeout after {} cycles", self.max_cycles)
    }

    /// Apply the exit rule to an observed RAM signal.
    ///
    /// The decoded code is retained before `clear` runs and returned afterwards,
    /// so a caller cannot clear the signal first and report a zeroed code. A value
    /// that carries no exit command decodes to `None` and leaves the signal
    /// untouched for the next observation.
    pub(crate) fn take_ram_exit(
        observed: u64,
        clear: impl FnOnce() -> Result<(), MemoryError>,
    ) -> (Option<u32>, Option<MemoryError>) {
        match try_extract_exit_code(observed) {
            Some(code) => (Some(code), clear().err()),
            None => (None, None),
        }
    }
}

const REMOTE_BITBANG_CLOSED: &str = "remote_bitbang closed";

enum DebugHold {
    /// Fetch the next instruction.
    Run,
    /// Halted or held in `ndmreset`. Do not start a turn.
    Wait,
    /// The bitbang client disconnected or sent `Q`.
    Closed,
}

struct MachineDmi<'a> {
    machine: &'a mut OwnedMachine,
}

impl DmiBus for MachineDmi<'_> {
    fn dmi_read(&mut self, addr: u8) -> Result<u32, DmiFault> {
        self.machine
            .dmi_read(addr)
            .map_err(|error| DmiFault::Fatal(error.to_string()))
    }

    fn dmi_write(&mut self, addr: u8, value: u32) -> Result<(), DmiFault> {
        self.machine
            .dmi_write(addr, value)
            .map_err(|error| DmiFault::Fatal(error.to_string()))
    }
}

/// Admit debug traffic at this Hart boundary.
///
/// With a bitbang session, the socket is polled here, before the next fetch.
/// A running hart does not block (`K=1`). A halted hart, or `wait_for_command`
/// after a WFI with no platform event, blocks until the client sends a command.
/// Without a session, an attached debugger still uses the U3 DMI queue.
fn hold_for_debugger(
    machine: &mut OwnedMachine,
    control: &mut RunControl,
    session: Option<&mut BitbangSession>,
    wait_for_command: bool,
) -> Result<(DebugHold, DebugBoundary), ExecutorError> {
    // A started command advances one Hart grant per boundary with no further
    // client input, so it never depends on socket traffic.
    let busy = machine
        .debug_command_busy()
        .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
    if let Some(session) = session {
        let mut boundary = DebugBoundary::default();
        if busy {
            boundary.merge(
                machine
                    .advance_debug_command()
                    .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?,
            );
        }
        let block = (wait_for_command || machine.debug_blocked()) && !busy;
        let closed = session
            .poll(&mut MachineDmi { machine }, block)
            .map_err(ExecutorError::ExecutionError)?;
        // Direct DMI reached the DM at this boundary. A Platform effect it
        // caused is debug work, not a later guest turn.
        boundary.merge(machine.take_debug_boundary());
        machine.publish_completed_turns(control.cycles());
        if closed {
            return Ok((DebugHold::Closed, boundary));
        }
        let hold = if machine.debug_blocked() {
            DebugHold::Wait
        } else {
            DebugHold::Run
        };
        return Ok((hold, boundary));
    }
    if !machine.debugger_attached() {
        return Ok((DebugHold::Run, DebugBoundary::default()));
    }
    // The queued-DMI path grants inside `debug_boundary`, which drains the
    // queue before the next word.
    let block = (wait_for_command || machine.debug_blocked()) && !busy;
    let boundary = machine
        .debug_boundary(block)
        .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
    machine.publish_completed_turns(control.cycles());
    if wait_for_command {
        return Ok((DebugHold::Run, boundary));
    }
    let hold = if machine.debug_blocked() {
        DebugHold::Wait
    } else {
        DebugHold::Run
    };
    Ok((hold, boundary))
}

/// A debug boundary can end the run without a guest turn: a debug-word
/// simulator failure, or an HTIF exit written by the debugger. The Runner
/// keeps terminal classification and completes no turn, so `cycles` is
/// unchanged.
fn debug_stop(boundary: &DebugBoundary) -> Option<(u32, Option<String>)> {
    if let Some(failure) = &boundary.failure {
        return Some((
            1,
            Some(format!(
                "Execution error at PC 0x{:016x}: {}",
                failure.pc,
                format_failure(failure.clone())
            )),
        ));
    }
    boundary
        .events
        .iter()
        .filter_map(|event| match event {
            PlatformEvent::HtifWrite(value) => try_extract_exit_code(*value),
            _ => None,
        })
        .find(|code| *code != u32::MAX)
        .map(|code| (code, None))
}

fn open_bitbang(
    machine: &mut OwnedMachine,
    config: &RemoteBitbangConfig,
) -> Result<BitbangSession, ExecutorError> {
    let port = machine.attach_debugger();
    BitbangSession::bind(config, port).map_err(ExecutorError::ExecutionError)
}

use crate::image::AddressForm;

/// Compatibility adapter retains the existing ExecutorError representation.
/// Shared metadata conversion lives below Runner in crate::image; Machine does
/// not depend on a run result, stop policy or Runner diagnostic type.
#[derive(Debug, Clone, Default)]
struct ImagePlacement(crate::image::ImagePlacement);
impl ImagePlacement {
    fn new(
        base_addr: u64,
        memory_size: usize,
        tohost: Option<u64>,
        signature: Option<SignatureInfo>,
    ) -> Self {
        Self(crate::image::ImagePlacement::new(
            base_addr,
            memory_size,
            tohost,
            signature,
        ))
    }
    fn address_form(&self) -> AddressForm {
        self.0.address_form()
    }
    fn tohost(&self, form: AddressForm) -> Result<Option<u64>, ExecutorError> {
        self.0
            .tohost(form)
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))
    }
    #[cfg(test)]
    fn signature_address(
        &self,
        info: &SignatureInfo,
        form: AddressForm,
    ) -> Result<u64, ExecutorError> {
        self.0
            .signature_address(info, form)
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))
    }
    fn signature_info(&self) -> Option<&SignatureInfo> {
        self.0.signature_info()
    }
    fn tohost_guest(&self) -> Option<u64> {
        self.0.tohost_guest()
    }
}

/// Historical typed-constructor fixture for component/helper compatibility.
/// This is not a standard facade composition or certified physical target.
#[cfg(test)]
fn install_image(
    program: &[u8],
    base_addr: u64,
    entry_point: u64,
    form: AddressForm,
    verbose: bool,
    backend: impl FnOnce(Arc<Mutex<SimpleMemory>>) -> Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
) -> (RiscvCore, Arc<Mutex<dyn MemoryInterface + Send + Sync>>) {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(program.len())));
    {
        let guard = ram.lock().unwrap();
        guard.load_program(program, base_addr);
    }

    let memory = backend(ram);
    let mut core = RiscvCore::new(memory.clone(), memory.clone());
    core.set_verbose(verbose);
    core.reset(entry_point, form.core_translation_base());
    (core, memory)
}

/// Load and execute an ELF file
///
/// # Arguments
/// * `elf_data` - Raw ELF file bytes
/// * `max_cycles` - Maximum cycles before timeout (default: 10 million)
/// * `tohost_addr` - Optional tohost address (auto-detected from ELF if not provided)
/// * `log_commits` - Optional path to write commit log (Spike-compatible format)
/// * `verbose` - Whether to print verbose debug output
///
/// # Returns
/// ExecutionResult containing exit code, cycle count, and final state
pub fn load_and_run(
    elf_data: &[u8],
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<&Path>,
    verbose: bool,
) -> Result<ExecutionResult, ExecutorError> {
    load_and_run_with_isa(
        elf_data,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        IsaProfile::default(),
    )
}

/// [`load_and_run`] under an explicit Machine ISA profile (contract D3).
///
/// The profile is Machine composition configuration; no ELF metadata
/// changes it. The unpinned facade uses the `rv64imafdc` Machine default
/// (contract D2); explicit `rv64ima` is bit-for-bit unchanged.
pub fn load_and_run_with_isa(
    elf_data: &[u8],
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<&Path>,
    verbose: bool,
    isa: IsaProfile,
) -> Result<ExecutionResult, ExecutorError> {
    run_native_inner(
        elf_data,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        None,
        NativeHooks {
            isa,
            ..NativeHooks::default()
        },
    )
}

/// [`load_and_run`] with a `remote_bitbang` socket.
///
/// Without a socket the native loop is unchanged. `--halted` is the `halted`
/// field and is only meaningful together with a port.
pub fn load_and_run_with_debug(
    elf_data: &[u8],
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<&Path>,
    verbose: bool,
    debug: RemoteBitbangConfig,
) -> Result<ExecutionResult, ExecutorError> {
    load_and_run_with_debug_isa(
        elf_data,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        debug,
        IsaProfile::default(),
    )
}

/// [`load_and_run_with_debug`] under an explicit Machine ISA profile
/// (contract D3).
pub fn load_and_run_with_debug_isa(
    elf_data: &[u8],
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<&Path>,
    verbose: bool,
    debug: RemoteBitbangConfig,
    isa: IsaProfile,
) -> Result<ExecutionResult, ExecutorError> {
    let hooks = NativeHooks {
        debug: Some(debug),
        isa,
        ..NativeHooks::default()
    };
    run_native_inner(
        elf_data,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        None,
        hooks,
    )
}

type NativeObserver =
    Box<dyn crate::core::observation::ObservationSink<Error = std::io::Error> + Send>;
type PrepareMachine = Box<dyn FnOnce(&mut OwnedMachine) + Send>;
type BoundaryObserver = Box<dyn FnMut(&crate::machine::MachineTurn) + Send>;
#[derive(Default)]
struct NativeHooks {
    observer: Option<NativeObserver>,
    prepare: Option<PrepareMachine>,
    boundary: Option<BoundaryObserver>,
    /// Machine composition supplied by the additive config entry point.
    config: Option<MachineConfig>,
    debug: Option<RemoteBitbangConfig>,
    /// Machine-owned ISA profile forwarded into `MachineConfig` (contract D3).
    isa: IsaProfile,
}

// Same native Runner with bounded internal test seams; no alternate engine.
#[cfg(test)]
fn run_native(
    elf_data: &[u8],
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<&Path>,
    verbose: bool,
    logger_override: Option<CommitLogger>,
) -> Result<ExecutionResult, ExecutorError> {
    run_native_inner(
        elf_data,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        logger_override,
        NativeHooks::default(),
    )
}

fn run_native_inner(
    elf_data: &[u8],
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<&Path>,
    verbose: bool,
    logger_override: Option<CommitLogger>,
    mut hooks: NativeHooks,
) -> Result<ExecutionResult, ExecutorError> {
    let max_cycles = max_cycles.unwrap_or(DEFAULT_MAX_CYCLES);

    let image = Arc::new(LoadImage::parse(elf_data)?);
    let entry_point = image.entry_point();
    let base_addr = image.base_addr();
    if verbose {
        eprintln!("[DEBUG] load_elf_file returned: entry_point=0x{:016x}, base_addr=0x{:016x}, memory.len()={}, elf_tohost={:?}",
            entry_point, base_addr, image.memory_size(), image.tohost());
    }
    let placement = ImagePlacement::new(
        base_addr,
        image.memory_size(),
        image.tohost(),
        image.signature().cloned(),
    );
    let tohost = tohost_addr
        .or(placement.tohost(AddressForm::Bus)?)
        .unwrap_or(DEFAULT_TOHOST);
    let config = match hooks.config.take() {
        Some(config) => config,
        None => {
            let mut config = MachineConfig::new(PlatformKind::Native);
            config.isa = hooks.isa;
            config.verbose = verbose;
            config.tohost_override = tohost_addr;
            config.uart_output = Some(Arc::new(|byte| print!("{}", byte as char)));
            config
        }
    };
    let mut machine = OwnedMachine::new(config, image)
        .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
    if let Some(prepare) = hooks.prepare.take() {
        prepare(&mut machine);
    }

    // Create commit logger if requested
    let mut commit_logger: Option<CommitLogger> = if let Some(logger) = logger_override {
        Some(logger)
    } else {
        log_commits
            .map(|path| {
                CommitLogger::new_file(path).map_err(|e| {
                    let error_type = match e.kind() {
                        std::io::ErrorKind::PermissionDenied => "Permission denied",
                        std::io::ErrorKind::NotFound => "Path not found",
                        std::io::ErrorKind::AlreadyExists => "File already exists",
                        std::io::ErrorKind::IsADirectory => "Path is a directory",
                        _ => "Unknown error",
                    };
                    ExecutorError::ExecutionError(format!(
                        "Failed to create commit log file '{}': {} ({})",
                        path.display(),
                        error_type,
                        e
                    ))
                })
            })
            .transpose()?
    };

    // Step 4: Execution loop. The started-slot budget, completed-turn count and the exit rule
    // live in the shared run control; this loop supplies stepping, signal order,
    // commit logging and its own diagnostics.
    let mut control = RunControl::new(max_cycles);
    let _debug_session = machine.arm_debug_session();
    let mut last_tohost_value: u64 = 0;

    // Convert tohost virtual address to physical address for checking
    // Since we use SystemBus with base_addr=0 in Core, VA = PA.
    let tohost_pa = tohost;

    if verbose {
        eprintln!("[DEBUG] Starting execution: entry_point=0x{:016x}, base_addr=0 (for bus), tohost=0x{:016x}",
                  entry_point, tohost_pa);
    }

    let initial = machine
        .control_boundary(!control.may_execute())
        .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
    let mut decision = if initial.budget_exhausted {
        RunDecision::Timeout
    } else {
        control.start::<String>()
    };
    let mut bitbang = match hooks.debug.as_ref() {
        Some(config) => Some(open_bitbang(&mut machine, config)?),
        None => None,
    };
    if hooks.debug.as_ref().is_some_and(|config| config.halted) {
        machine
            .request_halt()
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
    }
    while matches!(decision, RunDecision::Continue) {
        let (hold, boundary) =
            hold_for_debugger(&mut machine, &mut control, bitbang.as_mut(), false)?;
        if let Some((code, error)) = debug_stop(&boundary) {
            return Ok(cli_result(
                &machine,
                &placement,
                code,
                control.cycles(),
                machine.state().pc,
                false,
                error,
            ));
        }
        match hold {
            DebugHold::Wait => continue,
            DebugHold::Closed => {
                return Ok(cli_result(
                    &machine,
                    &placement,
                    1,
                    control.cycles(),
                    machine.state().pc,
                    false,
                    Some(REMOTE_BITBANG_CLOSED.to_string()),
                ));
            }
            DebugHold::Run => {}
        }
        // Reserve the slot before invoking the Hart.  A host failure in this
        // slot therefore cannot be retried even when it is the final budget
        // slot.
        control.start_slot();

        let current_pc = machine.state().pc;

        // Execute one Hart turn.  Only an InstructionRetired fact is a commit;
        // TrapEntered consumes a completed turn but is not an instruction
        // retirement.
        let mut turn = match machine.step_request(
            commit_logger.is_some() || hooks.observer.is_some(),
            false,
            !control.may_execute(),
        ) {
            Ok(turn) => turn,
            Err(error) => {
                let detail = machine
                    .failure()
                    .map(format_failure)
                    .unwrap_or_else(|| error.to_string());
                return Ok(cli_result(
                    &machine,
                    &placement,
                    1,
                    control.cycles(),
                    current_pc,
                    false,
                    Some(format!(
                        "Execution error at PC 0x{current_pc:016x}: {detail}"
                    )),
                ));
            }
        };
        // Delivery is after completed Hart execution. It cannot roll back or
        // change the Hart outcome. Causal exit polling/accounting still runs.
        let mut reporting_error = commit_logger
            .as_mut()
            .and_then(|logger| turn.deliver(logger).err())
            .or_else(|| {
                hooks
                    .observer
                    .as_deref_mut()
                    .and_then(|sink| turn.deliver(sink).err())
            })
            .map(|error| format!("Commit log reporting failure after Hart boundary: {error}"));
        if let Err(error) = turn.finish_reporting(reporting_error.clone()) {
            reporting_error = Some(format!(
                "Boundary reporting synchronization failure: {error}{}",
                reporting_error
                    .map(|detail| format!("; {detail}"))
                    .unwrap_or_default()
            ));
        }
        if matches!(turn.hart().outcome, StepOutcome::Waiting) {
            // D12: a WFI that has no future platform event waits for the next
            // DMI command instead of NoProgress when a debugger is attached.
            if machine.debugger_attached()
                && turn.boundary().no_progress
                && !turn.boundary().deadline_stop
            {
                control.refund_uncompleted_slot();
                drop(turn);
                let (hold, boundary) =
                    hold_for_debugger(&mut machine, &mut control, bitbang.as_mut(), true)?;
                if let Some((code, error)) = debug_stop(&boundary) {
                    return Ok(cli_result(
                        &machine,
                        &placement,
                        code,
                        control.cycles(),
                        machine.state().pc,
                        false,
                        error,
                    ));
                }
                match hold {
                    DebugHold::Closed => {
                        return Ok(cli_result(
                            &machine,
                            &placement,
                            1,
                            control.cycles(),
                            machine.state().pc,
                            false,
                            Some(REMOTE_BITBANG_CLOSED.to_string()),
                        ));
                    }
                    DebugHold::Run | DebugHold::Wait => continue,
                }
            }
            let diagnostic = if turn.boundary().deadline_stop {
                "DeadlineReached"
            } else {
                "NoProgress"
            };
            return Ok(cli_result(
                &machine,
                &placement,
                1,
                control.cycles(),
                current_pc,
                false,
                Some(diagnostic.to_string()),
            ));
        }
        // An entry that did not complete a turn has no guest exit to report.
        // A completed single-step still runs the Stage 5 exit check. Contract
        // D9 counts the step. D12 ends the process on guest exit.
        let completed_debug = matches!(
            turn.hart().outcome,
            StepOutcome::DebugHalted {
                completed_turn: true,
                ..
            }
        );
        if let StepOutcome::DebugHalted {
            completed_turn: false,
            ..
        } = turn.hart().outcome
        {
            if machine.debugger_attached() {
                control.refund_uncompleted_slot();
                machine.publish_completed_turns(control.cycles());
                drop(turn);
                continue;
            }
            let pc = turn.hart().control.after_pc;
            drop(turn);
            return Ok(cli_result(
                &machine,
                &placement,
                1,
                control.cycles(),
                pc,
                false,
                Some("DebugHalted".to_string()),
            ));
        }
        let step = match &turn.hart().outcome {
            StepOutcome::InstructionRetired(_) => Ok(()),
            StepOutcome::TrapEntered(trap) => match trap.continuation {
                TrapContinuationPolicy::ContinueToGuestHandler => Ok(()),
            },
            StepOutcome::Waiting => unreachable!("a waiting hart already stopped the run"),
            StepOutcome::DebugHalted {
                completed_turn: true,
                ..
            } => Ok(()),
            StepOutcome::DebugHalted {
                completed_turn: false,
                ..
            } => unreachable!("an incomplete debug halt already stopped the run"),
            StepOutcome::SimulatorFailure(failure) => Err(format_failure(failure.clone())),
        };
        // Raw callback facts are visible only after the parent Hart transition.
        let htif_exit = turn
            .events()
            .iter()
            .filter_map(|event| match event {
                PlatformEvent::HtifWrite(value) => try_extract_exit_code(*value),
                _ => None,
            })
            .find(|code| *code != u32::MAX);
        let mut observe_htif = |_| {
            if verbose {
                if let Some(code) = htif_exit {
                    eprintln!("[DEBUG] HTIF exit signal detected: code={}", code);
                }
            }
            htif_exit
        };
        let mut poll_error: Option<String> = None;
        let mut observe_ram = |cycles: u64| {
            if !turn.hart().control.retired {
                return None;
            }
            {
                machine.observe_tohost(&mut turn, tohost_pa);
                // quantum F2: a non-zero RAM `tohost` value syncs before the
                // shared exit rule decodes it; a zero poll is not a sync.
                if let Err(error) = machine.sync_after_tohost(&mut turn) {
                    poll_error = Some(format!("tohost sync failed: {error}"));
                }
                match &turn.tohost().expect("requested signal fact").value {
                    Ok(value) => {
                        let tohost_value = *value;
                        // Track tohost value changes for debugging
                        if verbose && tohost_value != last_tohost_value {
                            eprintln!(
                                "[DEBUG] Cycle {}: tohost changed from 0x{:016x} to 0x{:016x}",
                                cycles, last_tohost_value, tohost_value
                            );
                            last_tohost_value = tohost_value;
                        }

                        // The shared exit rule decodes the value and clears
                        // the signal only after the code is retained.
                        let (exit_code, clear_failure) =
                            RunControl::take_ram_exit(tohost_value, || {
                                machine.clear_signal(&turn, tohost_pa, verbose)
                            });
                        if let Some(error) = clear_failure {
                            if is_host_view_failure(&error) {
                                poll_error = Some(format!("tohost clear failed: {error}"));
                            }
                        }
                        if let Some(exit_code_val) = exit_code {
                            if verbose {
                                eprintln!("[DEBUG] Exit signal detected: code={}", exit_code_val);
                            }
                            return Some(exit_code_val);
                        } else if tohost_value != 0 && verbose {
                            // Non-zero but without exit command marker - possible memory corruption or other command
                            eprintln!("[WARN] tohost has non-command value: {:#x}", tohost_value);
                        }
                    }
                    Err(e) => {
                        // A failed or short debug transport is a host failure,
                        // never a guest-visible fault (dev-plan D6). An ordinary
                        // unmapped address keeps the existing lower-priority
                        // observation behavior: a later HTIF exit still wins.
                        if is_host_view_failure(e) {
                            poll_error = Some(format!("tohost read failed: {e}"));
                            if verbose {
                                eprintln!("[DEBUG] Cycle {}: tohost read failed: {}", cycles, e);
                            }
                        } else if verbose && cycles.is_multiple_of(1000) {
                            eprintln!("[DEBUG] Cycle {}: tohost read failed: {}", cycles, e);
                        }
                    }
                }
            }

            None
        };
        // Priority is configuration data; RunControl traverses it lazily.
        decision = control.after_completed(
            step.map_err(|e| format!("Execution error at PC 0x{:016x}: {}", current_pc, e)),
            &mut [&mut observe_htif, &mut observe_ram],
        );
        if let Some(boundary) = hooks.boundary.as_mut() {
            boundary(&turn);
        }
        if reporting_error.is_none() {
            reporting_error = poll_error;
        }
        if let Some(error) = reporting_error {
            let (code, boundary_context) = match decision {
                RunDecision::GuestExit(code) => {
                    (code, format!("; guest exit code {code} retained"))
                }
                RunDecision::Timeout => (
                    1,
                    "; execution budget exhausted at this boundary".to_owned(),
                ),
                _ => (1, String::new()),
            };
            drop(turn);
            return Ok(cli_result(
                &machine,
                &placement,
                code,
                control.cycles(),
                machine.state().pc,
                false,
                Some(error + &boundary_context),
            ));
        }
        drop(turn);
        match &decision {
            RunDecision::GuestExit(code) => {
                return Ok(cli_result(
                    &machine,
                    &placement,
                    *code,
                    control.cycles(),
                    machine.state().pc,
                    false,
                    None,
                ));
            }
            RunDecision::Continue | RunDecision::Timeout => {
                if completed_debug {
                    if machine.debugger_attached() {
                        machine.publish_completed_turns(control.cycles());
                        continue;
                    }
                    return Ok(cli_result(
                        &machine,
                        &placement,
                        1,
                        control.cycles(),
                        machine.state().pc,
                        false,
                        Some("DebugHalted".to_string()),
                    ));
                }
                // Preserve periodic diagnostics on the final timeout slot.
                if verbose && control.cycles().is_multiple_of(1000) {
                    let state = machine.state();
                    eprintln!(
                        "[DEBUG] Cycle {}: PC=0x{:010x}, ra={}, sp={}, gp={}",
                        control.cycles(),
                        current_pc,
                        state.regs[1],
                        state.regs[2],
                        state.regs[3]
                    );
                }
            }
            RunDecision::ExecutionError(error) => {
                return Ok(cli_result(
                    &machine,
                    &placement,
                    1,
                    control.cycles(),
                    current_pc,
                    false,
                    Some(error.clone()),
                ));
            }
        }
    }

    // Timeout reached
    if verbose {
        eprintln!(
            "[DEBUG] Timeout at cycle {}: PC=0x{:016x}, tohost=0x{:016x}",
            control.cycles(),
            machine.state().pc,
            last_tohost_value
        );
    }

    Ok(cli_result(
        &machine,
        &placement,
        1, // Non-zero indicates abnormal termination
        control.cycles(),
        machine.state().pc,
        true,
        Some(control.timeout_message()),
    ))
}

/// Load and execute an ELF file from a file path
///
/// # Arguments
/// * `elf_path` - Path to ELF file
/// * `max_cycles` - Maximum cycles before timeout
/// * `tohost_addr` - Optional tohost address for exit detection
/// * `log_commits` - Optional path to write commit log (Spike-compatible format)
/// * `verbose` - Whether to print verbose debug output
///
/// # Returns
/// ExecutionResult
pub fn load_and_run_file(
    elf_path: &str,
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
) -> Result<ExecutionResult, ExecutorError> {
    load_and_run_file_with_isa(
        elf_path,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        IsaProfile::default(),
    )
}

/// [`load_and_run_file`] under an explicit Machine ISA profile
/// (contract D3). The profile is not inferred from ELF `e_flags`.
pub fn load_and_run_file_with_isa(
    elf_path: &str,
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
    isa: IsaProfile,
) -> Result<ExecutionResult, ExecutorError> {
    // Read ELF file
    let elf_data = std::fs::read(elf_path)
        .map_err(|e| ExecutorError::ElfLoadError(ElfError::IoError(e.to_string())))?;

    load_and_run_with_isa(
        &elf_data,
        max_cycles,
        tohost_addr,
        log_commits.as_deref(),
        verbose,
        isa,
    )
}

/// [`load_and_run_file`] with a `remote_bitbang` socket.
pub fn load_and_run_file_with_debug(
    elf_path: &str,
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
    debug: RemoteBitbangConfig,
) -> Result<ExecutionResult, ExecutorError> {
    load_and_run_file_with_debug_isa(
        elf_path,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        debug,
        IsaProfile::default(),
    )
}

/// [`load_and_run_file_with_debug`] under an explicit Machine ISA profile
/// (contract D3).
pub fn load_and_run_file_with_debug_isa(
    elf_path: &str,
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
    debug: RemoteBitbangConfig,
    isa: IsaProfile,
) -> Result<ExecutionResult, ExecutorError> {
    let elf_data = std::fs::read(elf_path)
        .map_err(|e| ExecutorError::ElfLoadError(ElfError::IoError(e.to_string())))?;
    load_and_run_with_debug_isa(
        &elf_data,
        max_cycles,
        tohost_addr,
        log_commits.as_deref(),
        verbose,
        debug,
        isa,
    )
}

/// Runs one ELF file under an explicit [`MachineConfig`].
///
/// This is the additive public entry point for a selectable RAM transport
/// (dev-plan D2).  The configuration supplies the Platform kind, ISA profile,
/// blocking target and host callbacks; ELF parsing still supplies image
/// placement and the declared `tohost` location.  `tohost_addr` takes
/// precedence over [`MachineConfig::tohost_override`] and is applied to both
/// the Machine and the run loop's exit polling.
///
/// `debug` attaches the existing `remote_bitbang` OpenOCD transport when
/// present.  Every other facade keeps the native route unchanged.
pub fn load_and_run_file_with_config(
    elf_path: &str,
    config: MachineConfig,
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
    debug: Option<RemoteBitbangConfig>,
) -> Result<ExecutionResult, ExecutorError> {
    let elf_data = std::fs::read(elf_path)
        .map_err(|e| ExecutorError::ElfLoadError(ElfError::IoError(e.to_string())))?;
    let mut config = config;
    let tohost_addr = tohost_addr.or(config.tohost_override);
    config.tohost_override = tohost_addr;
    let hooks = NativeHooks {
        config: Some(config),
        debug,
        ..NativeHooks::default()
    };
    run_native_inner(
        &elf_data,
        max_cycles,
        tohost_addr,
        log_commits.as_deref(),
        verbose,
        None,
        hooks,
    )
}

/// Reset only Hart architectural state through the legacy compatibility API.
/// This does not restore RAM/devices or prove Machine drain/fresh lifecycle.
pub fn reset_core(core: &mut RiscvCore, entry_point: u64, base_addr: u64) {
    core.reset(entry_point, base_addr);
}

/// Run one Hart step through the legacy core API.
///
/// `Ok(())` includes [`StepOutcome::Waiting`]. This helper does not publish
/// interrupt lines or advance `mtime`, so a caller that loops while the
/// result is `Ok` spins after a legal WFI. The public run loops stop on
/// that wait.
pub fn step_once(core: &mut RiscvCore) -> Result<(), ExecutorError> {
    core.step()
        .map_err(|e| ExecutorError::ExecutionError(e.to_string()))
}

/// Get current core state
pub fn get_core_state(core: &RiscvCore) -> CoreState {
    core.state().clone()
}

/// Execute multiple steps and check for exit signal
pub fn run_until_exit(
    simulator: &mut RiscVSimulator,
    max_cycles: u64,
) -> Result<ExecutionResult, ExecutorError> {
    simulator.run(Some(max_cycles))
}

/// Simplified RISC-V Simulator wrapper
///
/// The wrapper owns one flat RAM image. Guest virtual addresses are converted to
/// flat storage offsets by subtracting the loaded image's base address; those
/// flat offsets are the same address space used by [`RiscVSimulator::read_mem`],
/// [`RiscVSimulator::write_mem`] and [`RiscVSimulator::set_tohost`].
///
/// # Exit signal configuration
///
/// The exit signal polled by [`RiscVSimulator::run`] is selected in this order:
///
/// 1. An explicit [`RiscVSimulator::set_tohost`] flat offset.
/// 2. The `.tohost`/`tohost` metadata of the loaded image, converted from its
///    guest address to a flat offset at load time.
/// 3. The default tohost address.
///
/// Loading an image that declares its own tohost discards a manual offset set
/// *before* the load, so the image's declared signal wins. Calling `set_tohost`
/// after loading always overrides the image. Loading an image with no declared
/// tohost clears a previous image's derived offset instead of reusing it.
pub struct RiscVSimulator {
    /// Exclusive Machine owns the actual Hart and borrows it without copying.
    machine: OwnedMachine,
    /// Shared memory
    memory: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
    /// Explicit flat storage offset set through `set_tohost`
    manual_tohost: Option<u64>,
    /// Loaded image placement; resolved through the shared address forms
    image: ImagePlacement,
    /// Maximum cycles
    max_cycles: u64,
    /// Verbose output flag
    verbose: bool,
}

impl RiscVSimulator {
    /// Create new simulator with memory
    pub fn new(mem_size: usize) -> Self {
        Self::new_with_isa(mem_size, IsaProfile::default())
    }

    /// [`Self::new`] under an explicit Machine ISA profile (contract D3).
    ///
    /// The profile is Machine composition configuration fixed for the
    /// Machine's lifetime; it is not inferred from any loaded ELF.
    pub fn new_with_isa(mem_size: usize, isa: IsaProfile) -> Self {
        let mut config = MachineConfig::new(PlatformKind::Flat);
        config.isa = isa;
        let machine = OwnedMachine::new(config, Arc::new(LoadImage::blank(mem_size)))
            .expect("flat compatibility constructor");
        let memory = machine.memory().clone();
        Self {
            machine,
            memory,
            manual_tohost: None,
            image: ImagePlacement::default(),
            max_cycles: DEFAULT_MAX_CYCLES,
            verbose: false,
        }
    }

    /// Flat storage offset polled by [`RiscVSimulator::run`] for the exit signal.
    ///
    /// Re-resolving the image's declared signal cannot fail here: the loaded
    /// image and its memory are replaced together in [`RiscVSimulator::load_elf`],
    /// and a declared signal that this configuration cannot address is rejected
    /// before either is assigned. Keep that pairing if the load path changes.
    fn tohost_offset(&self) -> Result<u64, ExecutorError> {
        match self.manual_tohost {
            Some(addr) => Ok(addr),
            None => Ok(self
                .image
                .tohost(self.image.address_form())?
                .unwrap_or(DEFAULT_TOHOST)),
        }
    }

    /// Set verbosity
    pub fn set_verbose(&mut self, verbose: bool) {
        self.verbose = verbose;
        self.machine.set_verbose(verbose);
    }

    /// Attach a debugger. DMI transactions on the returned port are admitted
    /// at Hart boundaries. [`Self::run_debug`] is the JTAG `remote_bitbang` path.
    pub fn attach_debugger(&mut self) -> crate::machine::DebugPort {
        self.machine.attach_debugger()
    }

    /// Read one DMI register on the owned hart. Refused while an instruction
    /// is in progress.
    pub fn dmi_read(&mut self, addr: u8) -> Result<u32, ExecutorError> {
        self.machine
            .dmi_read(addr)
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))
    }

    /// Write one DMI register on the owned hart. Refused while an instruction
    /// is in progress. A rising `ndmreset` reloads the installed image.
    pub fn dmi_write(&mut self, addr: u8, value: u32) -> Result<(), ExecutorError> {
        self.machine
            .dmi_write(addr, value)
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
        // `ndmreset` replaces the RAM generation. Later flat reads follow it.
        self.memory = self.machine.memory().clone();
        self.machine.set_verbose(self.verbose);
        self.machine.select_signal(self.tohost_offset()?);
        Ok(())
    }

    /// Debugger write of `dcsr` on the loaded hart. Returns the stored value.
    pub fn write_dcsr(&mut self, value: u64) -> u64 {
        self.machine.write_dcsr(value)
    }

    pub fn dcsr(&self) -> u64 {
        self.machine.dcsr()
    }

    pub fn dpc(&self) -> u64 {
        self.machine.dpc()
    }

    /// Load ELF data into memory and reset the core to its entry point.
    ///
    /// # Address handling
    /// The image is loaded into the wrapper's flat RAM relative to the lowest
    /// segment address, and the core is reset with that base so guest addresses
    /// translate to flat offsets by subtraction. The image's declared
    /// `.tohost`/`tohost` metadata is converted the same way, so
    /// [`RiscVSimulator::run`] polls the signal the guest actually writes. This
    /// is storage adaptation for the flat configuration; it is not guest
    /// virtual-to-physical translation and it grants no UART/HTIF device
    /// mapping. Use [`load_and_run`] for the native bus configuration.
    ///
    /// Loading replaces the previous image and its exit configuration.
    ///
    /// # Errors
    /// A declared tohost that the flat image cannot use, because it is below the
    /// image base, outside the image memory, or not eight-byte aligned at its
    /// flat offset, fails the load instead of silently timing out later.
    ///
    /// # Returns
    /// The entry point address from the ELF header
    pub fn load_elf(&mut self, elf_data: &[u8]) -> Result<u64, ExecutorError> {
        let description = Arc::new(LoadImage::parse(elf_data)?);
        let entry_point = description.entry_point();
        let base_addr = description.base_addr();
        let sig = description.signature().cloned();
        let tohost = description.tohost();
        // Resolve image-derived metadata before mutating wrapper state, so a
        // placement this configuration cannot address leaves the wrapper
        // unchanged.
        let image = ImagePlacement::new(base_addr, description.memory_size(), tohost, sig);
        if let (Some(guest), Some(offset)) =
            (image.tohost_guest(), image.tohost(image.address_form())?)
        {
            if !offset.is_multiple_of(8) {
                return Err(ExecutorError::ExecutionError(format!(
                    "ELF tohost address 0x{guest:016x} maps to flat offset 0x{offset:016x}, which the exit poll cannot read eight-byte aligned"
                )));
            }
        }

        self.machine
            .install(description)
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
        self.machine.set_verbose(self.verbose);
        self.memory = self.machine.memory().clone();

        // Replace image-owned metadata. A manual offset set before this load is
        // superseded when the image declares its own tohost; an image without
        // metadata must not inherit the previous image's derived offset.
        if image.tohost_guest().is_some() {
            self.manual_tohost = None;
        }
        self.image = image;
        self.machine.select_signal(self.tohost_offset()?);

        Ok(entry_point)
    }

    /// Load ELF from file
    pub fn load_elf_file(&mut self, path: &str) -> Result<u64, ExecutorError> {
        let data = std::fs::read(path)
            .map_err(|e| ExecutorError::ElfLoadError(ElfError::IoError(e.to_string())))?;
        self.load_elf(&data)
    }

    /// Set maximum cycles
    pub fn set_max_cycles(&mut self, cycles: u64) {
        self.max_cycles = cycles;
    }

    /// Set the flat storage offset polled for the guest exit signal.
    ///
    /// `addr` is an offset into the wrapper's flat RAM, the same address space
    /// used by [`RiscVSimulator::read_mem`] and [`RiscVSimulator::write_mem`]. It
    /// is not an ELF/guest virtual address and is not translated.
    ///
    /// An explicit offset overrides image-declared tohost metadata. When it is
    /// called before [`RiscVSimulator::load_elf`], the loaded image's own
    /// declared tohost still takes precedence; call it after loading to override
    /// the image.
    pub fn set_tohost(&mut self, addr: u64) {
        self.manual_tohost = Some(addr);
        self.machine.select_signal(addr);
    }

    /// Step one instruction
    pub fn step(&mut self) -> Result<(), ExecutorError> {
        let turn = self.machine.step(false).map_err(|error| {
            ExecutorError::ExecutionError(
                self.machine
                    .failure()
                    .map(format_failure)
                    .unwrap_or_else(|| error.to_string()),
            )
        })?;
        match &turn.hart().outcome {
            StepOutcome::SimulatorFailure(failure) => Err(ExecutorError::ExecutionError(
                format_failure(failure.clone()),
            )),
            StepOutcome::DebugHalted { .. }
            | StepOutcome::InstructionRetired(_)
            | StepOutcome::TrapEntered(_)
            | StepOutcome::Waiting => Ok(()),
        }
    }

    /// Run until the guest exits, the budget is exhausted, or a step fails.
    ///
    /// The exit signal is polled at the configured flat storage offset after
    /// every completed Hart turn. A decoded guest exit is retained before the
    /// RAM signal is cleared, so a nonzero exit code is reported exactly once.
    /// The reported cycle count and `final_pc` describe the completed boundary
    /// that exposed the signal. A zero budget executes no turn and reports a
    /// timeout, and an exit in the final permitted slot is not a timeout.
    pub fn run(&mut self, max_cycles: Option<u64>) -> Result<ExecutionResult, ExecutorError> {
        self.run_inner(max_cycles, None)
    }

    /// [`Self::run`] while serving `remote_bitbang` on `debug.port`.
    ///
    /// `debug.halted` stops the hart before the first instruction. The flat
    /// loop accepts the same flags as the native loop.
    pub fn run_debug(
        &mut self,
        max_cycles: Option<u64>,
        debug: RemoteBitbangConfig,
    ) -> Result<ExecutionResult, ExecutorError> {
        self.run_inner(max_cycles, Some(debug))
    }

    fn run_inner(
        &mut self,
        max_cycles: Option<u64>,
        debug: Option<RemoteBitbangConfig>,
    ) -> Result<ExecutionResult, ExecutorError> {
        let max_cycles = max_cycles.unwrap_or(self.max_cycles);
        let tohost = self.tohost_offset()?;
        // The started-slot budget, completed-turn count and exit rule come from the shared
        // run control; this loop owns stepping and its own diagnostics.
        let mut control = RunControl::new(max_cycles);
        let _debug_session = self.machine.arm_debug_session();
        if let Err(error) = self.machine.admit() {
            let detail = self
                .machine
                .failure()
                .map(format_failure)
                .unwrap_or_else(|| error.to_string());
            return Ok(self.finish(0, 1, false, Some(format!("Execution error: {detail}"))));
        }

        // Track last tohost value for verbose diagnostics
        let mut last_tohost_value: u64 = 0;

        let initial = self
            .machine
            .control_boundary(!control.may_execute())
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
        let mut decision = if initial.budget_exhausted {
            RunDecision::Timeout
        } else {
            control.start::<String>()
        };
        let mut bitbang = match debug.as_ref() {
            Some(config) => Some(open_bitbang(&mut self.machine, config)?),
            None => None,
        };
        if debug.as_ref().is_some_and(|config| config.halted) {
            self.machine
                .request_halt()
                .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
        }
        while matches!(decision, RunDecision::Continue) {
            let (hold, boundary) =
                hold_for_debugger(&mut self.machine, &mut control, bitbang.as_mut(), false)?;
            if let Some((code, error)) = debug_stop(&boundary) {
                self.memory = self.machine.memory().clone();
                return Ok(self.finish(control.cycles(), code, false, error));
            }
            match hold {
                DebugHold::Wait => {
                    self.memory = self.machine.memory().clone();
                    continue;
                }
                DebugHold::Closed => {
                    self.memory = self.machine.memory().clone();
                    return Ok(self.finish(
                        control.cycles(),
                        1,
                        false,
                        Some(REMOTE_BITBANG_CLOSED.to_string()),
                    ));
                }
                DebugHold::Run => {
                    self.memory = self.machine.memory().clone();
                }
            }
            // Reserve the slot before invoking the Hart.  A host failure in the
            // final slot consumes it without completing a reported turn.
            control.start_slot();
            let mut turn = match self
                .machine
                .step_request(false, false, !control.may_execute())
            {
                Ok(turn) => turn,
                Err(error) => {
                    let detail = self
                        .machine
                        .failure()
                        .map(format_failure)
                        .unwrap_or_else(|| error.to_string());
                    return Ok(self.finish(
                        control.cycles(),
                        1,
                        false,
                        Some(format!("Execution error: {detail}")),
                    ));
                }
            };
            if matches!(turn.hart().outcome, StepOutcome::Waiting) {
                // D12: a WFI that has no future platform event waits for the next
                // DMI command instead of NoProgress when a debugger is attached.
                if self.machine.debugger_attached()
                    && turn.boundary().no_progress
                    && !turn.boundary().deadline_stop
                {
                    control.refund_uncompleted_slot();
                    drop(turn);
                    let (hold, boundary) =
                        hold_for_debugger(&mut self.machine, &mut control, bitbang.as_mut(), true)?;
                    if let Some((code, error)) = debug_stop(&boundary) {
                        self.memory = self.machine.memory().clone();
                        return Ok(self.finish(control.cycles(), code, false, error));
                    }
                    match hold {
                        DebugHold::Closed => {
                            self.memory = self.machine.memory().clone();
                            return Ok(self.finish(
                                control.cycles(),
                                1,
                                false,
                                Some(REMOTE_BITBANG_CLOSED.to_string()),
                            ));
                        }
                        DebugHold::Run | DebugHold::Wait => {
                            self.memory = self.machine.memory().clone();
                            continue;
                        }
                    }
                }
                let diagnostic = if turn.boundary().deadline_stop {
                    "DeadlineReached"
                } else {
                    "NoProgress"
                };
                return Ok(self.finish(control.cycles(), 1, false, Some(diagnostic.to_string())));
            }
            // An entry that did not complete a turn has no guest exit to report.
            // A completed single-step still runs the Stage 5 exit check.
            let completed_debug = matches!(
                turn.hart().outcome,
                StepOutcome::DebugHalted {
                    completed_turn: true,
                    ..
                }
            );
            if let StepOutcome::DebugHalted {
                completed_turn: false,
                ..
            } = turn.hart().outcome
            {
                if self.machine.debugger_attached() {
                    control.refund_uncompleted_slot();
                    self.machine.publish_completed_turns(control.cycles());
                    drop(turn);
                    continue;
                }
                drop(turn);
                return Ok(self.finish(
                    control.cycles(),
                    1,
                    false,
                    Some("DebugHalted".to_string()),
                ));
            }
            let step = match &turn.hart().outcome {
                StepOutcome::InstructionRetired(_) => Ok(()),
                StepOutcome::TrapEntered(trap) => match trap.continuation {
                    TrapContinuationPolicy::ContinueToGuestHandler => Ok(()),
                },
                StepOutcome::Waiting => unreachable!("a waiting hart already stopped the run"),
                StepOutcome::DebugHalted {
                    completed_turn: true,
                    ..
                } => Ok(()),
                StepOutcome::DebugHalted {
                    completed_turn: false,
                    ..
                } => unreachable!("an incomplete debug halt already stopped the run"),
                StepOutcome::SimulatorFailure(failure) => Err(format!(
                    "Execution error: {}",
                    format_failure(failure.clone())
                )),
            };

            let mut observe_ram = |cycles: u64| {
                if !turn.hart().control.retired {
                    return None;
                }
                self.machine.observe_tohost(&mut turn, tohost);
                // quantum F2: a non-zero RAM sample syncs before the shared
                // exit rule decodes it, exactly as the native Runner's
                // observer does. A flat Platform cannot select a quantum
                // (quantum D2), so this is the same no-op as a `Q` = 0 run.
                let _ = self.machine.sync_after_tohost(&mut turn);
                let observed = &turn.tohost().expect("requested signal fact").value;
                match observed {
                    Ok(value) => {
                        let tohost_value = *value;
                        // Track tohost value changes for debugging
                        if self.verbose && tohost_value != last_tohost_value {
                            eprintln!(
                            "[DEBUG] Cycle {}: PC=0x{:010x}, tohost changed from 0x{:016x} to 0x{:016x}",
                            cycles,
                            self.machine.state().pc,
                            last_tohost_value,
                            tohost_value
                        );
                            last_tohost_value = tohost_value;
                        }

                        // The shared exit rule decodes the value and clears the signal
                        // only after the code is retained.
                        let (exit_code, _clear_failure) =
                            RunControl::take_ram_exit(tohost_value, || {
                                self.machine.clear_signal(&turn, tohost, self.verbose)
                            });
                        if let Some(exit_code) = exit_code {
                            if self.verbose {
                                eprintln!("[DEBUG] Exit signal detected: code={}", exit_code);
                            }
                            return Some(exit_code);
                        } else if tohost_value != 0 && self.verbose {
                            // Non-zero but without exit command marker - possible memory corruption or other command
                            eprintln!("[WARN] tohost has non-command value: {:#x}", tohost_value);
                        }
                    }
                    Err(e) => {
                        // Only log errors periodically to avoid spam
                        if self.verbose && cycles.is_multiple_of(1000) {
                            eprintln!(
                                "[DEBUG] Cycle {}: PC=0x{:010x}, tohost read failed: {}",
                                cycles,
                                self.machine.state().pc,
                                e
                            );
                        }
                    }
                }
                None
            };
            // The flat configuration has only its selected RAM observer.
            decision = control.after_completed(step, &mut [&mut observe_ram]);
            drop(turn);
            match &decision {
                RunDecision::GuestExit(code) => {
                    return Ok(self.finish(control.cycles(), *code, false, None));
                }
                RunDecision::ExecutionError(error) => {
                    return Ok(self.finish(control.cycles(), 1, false, Some(error.clone())));
                }
                RunDecision::Continue | RunDecision::Timeout => {
                    if completed_debug {
                        if self.machine.debugger_attached() {
                            self.machine.publish_completed_turns(control.cycles());
                            continue;
                        }
                        return Ok(self.finish(
                            control.cycles(),
                            1,
                            false,
                            Some("DebugHalted".to_string()),
                        ));
                    }
                }
            }
        }

        // Timeout - final debug output
        if self.verbose {
            eprintln!(
                "[DEBUG] Timeout at cycle {}: PC=0x{:010x}, tohost=0x{:016x}",
                control.cycles(),
                self.machine.state().pc,
                last_tohost_value
            );
        }

        Ok(self.finish(control.cycles(), 1, true, Some(control.timeout_message())))
    }

    /// Build an execution result from already-observed state.
    ///
    /// The exit code is supplied by the caller because the guest's RAM signal
    /// may already have been cleared. This configuration reports an unreadable
    /// declared region; the exit, cycle count, final PC and any primary failure
    /// are preserved.
    fn finish(
        &self,
        cycles: u64,
        exit_code: u32,
        timed_out: bool,
        error: Option<String>,
    ) -> ExecutionResult {
        // quantum D10: the flat configuration never selects a quantum, so its
        // report is absent and its stdout stays byte-identical.
        let quantum = self.machine.quantum_facts(false).ok().flatten();
        let mut result = ResultInputs::new(
            exit_code,
            cycles,
            self.machine.state().pc,
            timed_out,
            error,
            self.image.signature_info(),
            ArtifactPolicy::Report,
        )
        .build(self.artifact_outcome());
        result.quantum = quantum;
        result
    }

    /// Read the image's declared signature region from the flat image.
    ///
    /// The region is addressed through the shared placement resolution, so bytes
    /// come from the offset corresponding to the guest metadata. Absent metadata
    /// yields [`ArtifactOutcome::Absent`], a zero-length region yields
    /// [`ArtifactOutcome::Empty`] without a mapping check, and a region that
    /// cannot be mapped or read yields [`ArtifactOutcome::Failed`] instead of
    /// silent absence.
    fn artifact_outcome(&self) -> ArtifactOutcome {
        machine_artifact(&self.machine)
    }

    /// Coordinated fresh Machine reset, unlike legacy core-only reset helpers.
    /// Waits for already-admitted host writers after stopping new admission;
    /// restores installed image bytes/zero fill, Hart state and selected signal
    /// configuration. Unknown completion refuses restoration. Old memory clones
    /// stay usable only on detached RAM. Ordinary admission resumes on success.
    pub fn fresh_reset(&mut self) -> Result<(), ExecutorError> {
        self.machine
            .fresh_reset()
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
        self.machine.set_verbose(self.verbose);
        self.memory = self.machine.memory().clone();
        self.machine.select_signal(self.tohost_offset()?);
        Ok(())
    }

    /// Get current core state
    pub fn state(&self) -> &CoreState {
        let _ = self.machine.admit();
        self.machine.state()
    }

    /// Borrow actual Hart state after fencing and draining admitted host writes.
    /// New host writes remain refused until the next facade access/run operation
    /// ends this exclusive edit phase. Introducing a different reservation token
    /// through this borrow is rejected before the next turn.
    ///
    /// # Panics
    /// Panics if drain cannot be established (notably unknown completion). This
    /// legacy borrowed-reference API cannot return a typed lifecycle refusal.
    pub fn state_mut(&mut self) -> &mut CoreState {
        self.machine.state_mut()
    }

    /// Get memory reference
    pub fn memory(&self) -> &Arc<Mutex<dyn MemoryInterface + Send + Sync>> {
        let _ = self.machine.admit();
        &self.memory
    }

    /// Read `size` bytes from a flat storage offset.
    ///
    /// `addr` is a backend storage offset, not an ELF/guest virtual address and
    /// not a translated physical address. An empty request returns an empty
    /// vector without accessing memory. A nonempty in-range request returns
    /// exactly the requested bytes in ascending address order. A nonempty range
    /// that is out of range or overflows the address space returns
    /// [`ExecutorError`] and does not wrap, retry without progress, fabricate
    /// bytes, or return a partial vector as success. Inspection does not execute
    /// guest instructions or modify PC, registers, or RAM.
    pub fn read_mem(&self, addr: u64, size: usize) -> Result<Vec<u8>, ExecutorError> {
        if size == 0 {
            return Ok(Vec::new());
        }

        if addr.checked_add((size - 1) as u64).is_none() {
            return Err(ExecutorError::ExecutionError(format!(
                "Memory read error: address 0x{addr:016x} size {size} overflows the address space"
            )));
        }

        let _ = self.machine.admit(); // finish a prior exclusive state-edit phase
        let mut data = Vec::with_capacity(size);
        let guard = self.memory.lock().unwrap();
        for offset in 0..size {
            let current_addr = addr + offset as u64;
            match guard.read_byte(current_addr) {
                Ok(byte) => data.push(byte),
                Err(e) => {
                    return Err(ExecutorError::ExecutionError(format!(
                        "Memory read error at 0x{current_addr:016x}: {e}"
                    )));
                }
            }
        }

        Ok(data)
    }

    /// Write to memory
    pub fn write_mem(&self, addr: u64, data: &[u8]) -> Result<(), ExecutorError> {
        self.machine
            .admit()
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
        let mut guard = self.memory.lock().unwrap();
        for (i, &byte) in data.iter().enumerate() {
            guard
                .write_byte(addr + i as u64, byte)
                .map_err(|e| ExecutorError::ExecutionError(format!("Memory write error: {}", e)))?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "executor_facade_tests.rs"]
mod facade_tests;

#[cfg(test)]
#[path = "executor_u3_tests.rs"]
mod u3_tests;

#[cfg(test)]
#[path = "executor_device_tests.rs"]
mod device_tests;

#[cfg(test)]
#[allow(dead_code)]
#[path = "../tests/common/public_elf.rs"]
pub(crate) mod observation_fixture;

#[cfg(test)]
mod tests {
    use super::*;

    struct FailingLog {
        completed_lines: usize,
        fail_after: usize,
    }
    impl std::io::Write for FailingLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.contains(&b'\n') {
                if self.completed_lines == self.fail_after {
                    return Err(std::io::Error::other("injected sink failure"));
                }
                self.completed_lines += 1;
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// D9 and D12. A completed single-step on the native run still reaches the
    /// Stage 5 tohost check, so the guest exit is 0.
    #[test]
    fn stepped_guest_exit_on_the_native_run_exits_zero() {
        let fixture = observation_fixture::elf_with_code(
            &[
                observation_fixture::auipc(5, 1),
                observation_fixture::addi(6, 0, 1),
                observation_fixture::slli(6, 6, 63),
                observation_fixture::sd(6, 5, 0),
            ],
            0,
            true,
            false,
            0x4000,
        );
        let result = run_native_inner(
            &fixture,
            Some(4),
            None,
            None,
            false,
            None,
            NativeHooks {
                prepare: Some(Box::new(|machine| {
                    for _ in 0..3 {
                        machine.step(false).expect("setup");
                    }
                    machine.write_dcsr(machine.dcsr() | (1 << 2));
                })),
                ..NativeHooks::default()
            },
        )
        .expect("native run");
        assert_eq!(result.exit_code, 0, "{result:?}");
        assert!(result.error.is_none(), "{result:?}");
        assert!(!result.timed_out);
    }

    #[test]
    fn t1_reporting_failure_preserves_retired_exit_and_final_slot_causal_facts() {
        let fixture = observation_fixture::elf_with_code(
            &[
                observation_fixture::auipc(1, 1),
                observation_fixture::addi(2, 0, 7),
                observation_fixture::sd(2, 1, 0),
            ],
            0,
            true,
            false,
            0x4000,
        );
        let sink = CommitLogger::for_test(Box::new(FailingLog {
            completed_lines: 0,
            fail_after: 2,
        }));
        let result = run_native(&fixture, Some(3), None, None, false, Some(sink)).unwrap();
        assert_eq!(result.cycles, 3);
        assert_eq!(result.final_pc, observation_fixture::BASE + 12);
        assert_eq!(result.exit_code, 3);
        assert!(!result.timed_out);
        let error = result.error.unwrap();
        assert!(error.contains("Commit log reporting failure"));
        assert!(error.contains("guest exit code 3 retained"));
    }

    #[test]
    fn t1_reporting_failure_preserves_zero_guest_exit_after_completed_nop() {
        let mut fixture = observation_fixture::elf_with_code(
            &[observation_fixture::nop()],
            0,
            true,
            false,
            0x4000,
        );
        let offset =
            observation_fixture::LOAD_OFFSET + observation_fixture::TOHOST_SEGMENT_OFFSET as usize;
        fixture[offset..offset + 8].copy_from_slice(&1u64.to_le_bytes());
        let sink = CommitLogger::for_test(Box::new(FailingLog {
            completed_lines: 0,
            fail_after: 0,
        }));
        let result = run_native(&fixture, Some(1), None, None, false, Some(sink)).unwrap();
        assert_eq!(
            result.exit_code, 0,
            "reporting error must not overwrite guest success"
        );
        assert_eq!(result.cycles, 1);
        assert_eq!(result.final_pc, observation_fixture::BASE + 4);
        assert!(!result.timed_out);
        let error = result.error.unwrap();
        assert!(error.contains("Commit log reporting failure"));
        assert!(error.contains("guest exit code 0 retained"));
    }

    #[test]
    fn t1_reporting_failure_is_not_a_failed_hart_turn_or_timeout() {
        let fixture = observation_fixture::elf_with_code(
            &[observation_fixture::nop()],
            0,
            false,
            false,
            0x4000,
        );
        let sink = CommitLogger::for_test(Box::new(FailingLog {
            completed_lines: 0,
            fail_after: 0,
        }));
        let result = run_native(&fixture, Some(1), None, None, false, Some(sink)).unwrap();
        assert_eq!(result.cycles, 1);
        assert_eq!(result.final_pc, observation_fixture::BASE + 4);
        assert!(!result.timed_out);
        let error = result.error.unwrap();
        assert!(error.contains("Commit log reporting failure"));
        assert!(error.contains("execution budget exhausted"));
    }

    #[test]
    fn test_htif_exit_code_extraction() {
        // HTIF standard format: exit code 0
        let val = (HTIF_DEVICE_SYSCALL << HTIF_DEVICE_SHIFT)
            | (HTIF_CMD_SYSCALL << HTIF_CMD_SHIFT)
            | 1u64;
        assert_eq!(try_extract_exit_code(val), Some(0));

        // HTIF standard format: exit code 1
        let val = (HTIF_DEVICE_SYSCALL << HTIF_DEVICE_SHIFT)
            | (HTIF_CMD_SYSCALL << HTIF_CMD_SHIFT)
            | 3u64;
        assert_eq!(try_extract_exit_code(val), Some(1));

        // Alternative format
        let val = (1u64 << 63) | 42;
        assert_eq!(try_extract_exit_code(val), Some(42));
    }

    #[test]
    fn test_simulator_creation() {
        let sim = RiscVSimulator::new(0x10000);
        assert_eq!(sim.state().pc, 0);
    }

    #[test]
    fn test_load_and_run_simple() {
        // Create a minimal ELF-like program that exits immediately
        // For now, just verify the function signature works
        let result = load_and_run(&[], Some(100), None, None, false);
        // Should fail due to invalid ELF
        assert!(result.is_err());
    }

    #[test]
    fn test_system_bus_routing() {
        let ram_size = 0x1000;
        let ram_base = 0x80000000;
        let uart_base = 0x10000000;

        let ram = Arc::new(Mutex::new(SimpleMemory::new(ram_size)));
        let uart = Arc::new(Mutex::new(Uart16550::new(uart_base)));

        let mut bus = SystemBus::new(ram.clone(), uart.clone(), ram_base, ram_size);

        // Test RAM access
        let ram_addr = ram_base + 0x100;
        bus.write_word(ram_addr, 0x12345678).unwrap();
        assert_eq!(bus.read_word(ram_addr).unwrap(), 0x12345678);
        assert_eq!(ram.lock().unwrap().read_word(0x100).unwrap(), 0x12345678);

        // Test UART access
        // Uart IER register is at base + 1
        let uart_addr = uart_base + 1;
        bus.write_byte(uart_addr, 0x01).unwrap();
        assert_eq!(bus.read_byte(uart_addr).unwrap(), 0x01);
        assert_eq!(uart.lock().unwrap().read_reg(1), 0x01);

        // Test unmapped access
        let unmapped_addr = 0x20000000;
        assert!(bus.read_word(unmapped_addr).is_err());
    }

    #[test]
    fn test_simulator_load_elf_reinit() {
        let mut sim = RiscVSimulator::new(0x1000);

        let dummy_elf = vec![0; 100]; // Invalid ELF

        // First load attempt
        let _ = sim.load_elf(&dummy_elf);

        // Second load attempt - this should not panic or deadlock
        let _ = sim.load_elf(&dummy_elf);

        // Verify we can still access the simulator
        assert_eq!(sim.state().pc, 0);
    }

    const PLACEMENT_BASE: u64 = 0x8000_0000;

    fn signature(vaddr: u64, size: u64) -> SignatureInfo {
        SignatureInfo {
            vaddr,
            size,
            file_offset: 0,
        }
    }

    #[test]
    fn test_placement_resolves_both_address_forms() {
        let placement = ImagePlacement::new(
            PLACEMENT_BASE,
            0x1_0000,
            Some(PLACEMENT_BASE + 0x1000),
            Some(signature(PLACEMENT_BASE + 0x2000, 8)),
        );

        // The bus configuration maps RAM at the image base, so the guest
        // address is the address it polls and reads.
        assert_eq!(
            placement.tohost(AddressForm::Bus).unwrap(),
            Some(PLACEMENT_BASE + 0x1000)
        );
        assert_eq!(
            placement
                .signature_address(placement.signature_info().unwrap(), AddressForm::Bus)
                .unwrap(),
            PLACEMENT_BASE + 0x2000
        );

        // The flat configuration addresses the same metadata as offsets.
        assert_eq!(
            placement.tohost(placement.address_form()).unwrap(),
            Some(0x1000)
        );
        assert_eq!(
            placement
                .signature_address(
                    placement.signature_info().unwrap(),
                    placement.address_form()
                )
                .unwrap(),
            0x2000
        );
        assert_eq!(
            placement.signature_info().map(|info| info.vaddr),
            Some(PLACEMENT_BASE + 0x2000),
            "the reported signature address stays the guest metadata address"
        );
    }

    #[test]
    fn test_placement_base_zero_uses_raw_offsets() {
        let placement = ImagePlacement::new(0, 0x1_0000, Some(0x1000), None);

        assert_eq!(
            placement.tohost(placement.address_form()).unwrap(),
            Some(0x1000)
        );
        assert_eq!(
            placement.tohost(AddressForm::Bus).unwrap(),
            Some(0x1000),
            "both forms coincide at base zero"
        );
    }

    #[test]
    fn test_placement_rejects_unaddressable_flat_ranges() {
        let below_base =
            ImagePlacement::new(PLACEMENT_BASE, 0x1_0000, Some(PLACEMENT_BASE - 8), None);
        assert!(below_base.tohost(below_base.address_form()).is_err());

        let beyond_image = ImagePlacement::new(
            PLACEMENT_BASE,
            0x1_0000,
            Some(PLACEMENT_BASE + 0x1_0000),
            None,
        );
        assert!(
            beyond_image.tohost(beyond_image.address_form()).is_err(),
            "the eight-byte dword must fit inside the image memory"
        );

        let overflowing = ImagePlacement::new(0, 0x1_0000, Some(u64::MAX - 7), None);
        assert!(overflowing.tohost(overflowing.address_form()).is_err());

        // The bus form performs no conversion, so it neither wraps nor invents
        // an address: the configuration's own device map decides what exists.
        assert_eq!(
            overflowing.tohost(AddressForm::Bus).unwrap(),
            Some(u64::MAX - 7)
        );
    }

    #[test]
    fn test_placement_absent_metadata_is_none() {
        let placement = ImagePlacement::new(PLACEMENT_BASE, 0x1_0000, None, None);

        assert_eq!(placement.tohost(AddressForm::Bus).unwrap(), None);
        assert_eq!(placement.tohost(placement.address_form()).unwrap(), None);
        assert!(placement.signature_info().is_none());
    }

    #[test]
    fn test_placement_signature_range_boundaries() {
        // The last byte of the image is addressable; one past it is not.
        let ends_at_limit = ImagePlacement::new(
            PLACEMENT_BASE,
            0x1000,
            None,
            Some(signature(PLACEMENT_BASE + 0x800, 0x800)),
        );
        assert_eq!(
            ends_at_limit
                .signature_address(
                    ends_at_limit.signature_info().unwrap(),
                    ends_at_limit.address_form()
                )
                .unwrap(),
            0x800
        );

        let one_past = ImagePlacement::new(
            PLACEMENT_BASE,
            0x1000,
            None,
            Some(signature(PLACEMENT_BASE + 0x800, 0x801)),
        );
        assert!(one_past
            .signature_address(one_past.signature_info().unwrap(), one_past.address_form())
            .is_err());

        // An empty range needs no bytes; the library's empty-artifact rule
        // short-circuits before this call, and the conversion still refuses an
        // offset that leaves the image memory entirely.
        let empty_at_limit = ImagePlacement::new(
            PLACEMENT_BASE,
            0x1000,
            None,
            Some(signature(PLACEMENT_BASE + 0x1000, 0)),
        );
        assert_eq!(
            empty_at_limit
                .signature_address(
                    empty_at_limit.signature_info().unwrap(),
                    empty_at_limit.address_form()
                )
                .unwrap(),
            0x1000
        );

        let empty_beyond = ImagePlacement::new(
            PLACEMENT_BASE,
            0x1000,
            None,
            Some(signature(PLACEMENT_BASE + 0x1001, 0)),
        );
        assert!(empty_beyond
            .signature_address(
                empty_beyond.signature_info().unwrap(),
                empty_beyond.address_form()
            )
            .is_err());
    }

    fn inputs<'a>(
        error: Option<String>,
        signature: Option<&'a SignatureInfo>,
        artifact_policy: ArtifactPolicy,
    ) -> ResultInputs<'a> {
        ResultInputs::new(7, 42, 0x8000_1000, false, error, signature, artifact_policy)
    }

    #[test]
    fn test_result_inputs_assembles_observed_facts() {
        let info = signature(0x8000_2000, 8);
        let result = inputs(None, Some(&info), ArtifactPolicy::Report)
            .build(ArtifactOutcome::Read(vec![1, 2, 3]));

        assert_eq!(result.exit_code, 7);
        assert_eq!(result.cycles, 42);
        assert_eq!(result.final_pc, 0x8000_1000);
        assert!(!result.timed_out);
        assert!(result.error.is_none());
        assert_eq!(result.signature_addr, Some(0x8000_2000));
        assert_eq!(result.signature_data, Some(vec![1, 2, 3]));
    }

    #[test]
    fn test_result_inputs_reports_or_suppresses_artifact_failures() {
        let info = signature(0x8000_2000, 8);
        let failure = "Signature artifact unavailable: outside the image";

        let reported = inputs(None, Some(&info), ArtifactPolicy::Report)
            .build(ArtifactOutcome::Failed(failure.to_string()));
        assert_eq!(reported.error.as_deref(), Some(failure));
        assert_eq!(reported.signature_data, None);
        assert_eq!(reported.signature_addr, Some(0x8000_2000));
        assert_eq!(reported.exit_code, 7);

        let suppressed = inputs(None, Some(&info), ArtifactPolicy::Suppress)
            .build(ArtifactOutcome::Failed(failure.to_string()));
        assert!(
            suppressed.error.is_none(),
            "the CLI policy keeps its documented silent absence"
        );
        assert_eq!(suppressed.signature_data, None);
        assert_eq!(suppressed.signature_addr, Some(0x8000_2000));
    }

    #[test]
    fn test_result_inputs_preserves_a_primary_failure() {
        let info = signature(0x8000_2000, 8);
        let result = inputs(
            Some("Timeout after 6 cycles".to_string()),
            Some(&info),
            ArtifactPolicy::Report,
        )
        .build(ArtifactOutcome::Failed(
            "Signature artifact unavailable".to_string(),
        ));

        assert_eq!(
            result.error.as_deref(),
            Some("Timeout after 6 cycles; Signature artifact unavailable"),
            "the primary failure comes first and survives"
        );
        assert_eq!(result.exit_code, 7);
        assert_eq!(result.cycles, 42);
        assert_eq!(result.final_pc, 0x8000_1000);

        let suppressed = inputs(
            Some("Timeout after 6 cycles".to_string()),
            Some(&info),
            ArtifactPolicy::Suppress,
        )
        .build(ArtifactOutcome::Failed(
            "Signature artifact unavailable".to_string(),
        ));
        assert_eq!(suppressed.error.as_deref(), Some("Timeout after 6 cycles"));
    }

    #[test]
    fn test_result_inputs_absent_and_empty_artifacts() {
        let absent = inputs(None, None, ArtifactPolicy::Report).build(ArtifactOutcome::Absent);
        assert_eq!(absent.signature_addr, None);
        assert_eq!(absent.signature_data, None);
        assert!(absent.error.is_none());

        let info = signature(0x8000_2000, 0);
        let empty = inputs(None, Some(&info), ArtifactPolicy::Report).build(ArtifactOutcome::Empty);
        assert_eq!(empty.signature_addr, Some(0x8000_2000));
        assert_eq!(empty.signature_data, Some(Vec::new()));
        assert!(
            empty.error.is_none(),
            "an empty declared region is not a failure"
        );
    }

    #[test]
    fn test_result_inputs_timeout_shape_is_caller_supplied() {
        let result = ResultInputs::new(
            1,
            0,
            0x8000_0000,
            true,
            Some("Timeout after 0 cycles".to_string()),
            None,
            ArtifactPolicy::Report,
        )
        .build(ArtifactOutcome::Absent);

        assert!(result.timed_out);
        assert_eq!(result.cycles, 0);
        assert_eq!(result.final_pc, 0x8000_0000);
        assert_eq!(result.error.as_deref(), Some("Timeout after 0 cycles"));
    }

    #[test]
    fn test_run_control_counts_only_retired_instructions() {
        let mut control = RunControl::new(3);
        assert!(control.may_execute());
        assert_eq!(control.cycles(), 0);

        for expected in 1..=3 {
            control.retire();
            assert_eq!(control.cycles(), expected);
        }

        assert!(
            !control.may_execute(),
            "the budget is exhausted after the permitted instructions"
        );
        assert_eq!(control.timeout_message(), "Timeout after 3 cycles");
    }

    #[test]
    fn test_run_control_zero_budget_executes_nothing() {
        let control = RunControl::new(0);

        assert!(!control.may_execute());
        assert_eq!(control.cycles(), 0);
        assert_eq!(control.timeout_message(), "Timeout after 0 cycles");
    }

    #[test]
    fn test_run_control_retains_the_exit_before_clearing_the_signal() {
        let mut cleared = 0u32;

        // Standard HTIF payload for exit code 1.
        let (code, failure) = RunControl::take_ram_exit(3, || {
            cleared += 1;
            Ok(())
        });
        assert_eq!(code, Some(1));
        assert!(failure.is_none());
        assert_eq!(cleared, 1, "the decoded exit is retained, then cleared");

        // A value without the exit command leaves the signal untouched.
        let (none, failure) = RunControl::take_ram_exit(0, || {
            cleared += 1;
            Ok(())
        });
        assert_eq!(none, None);
        assert!(failure.is_none());
        assert_eq!(cleared, 1, "a non-exit value must not clear the signal");

        // An alternative high-bit encoding is decoded the same way.
        let (alternative, failure) = RunControl::take_ram_exit((1u64 << 63) | 42, || {
            cleared += 1;
            Ok(())
        });
        assert_eq!(alternative, Some(42));
        assert!(failure.is_none());
        assert_eq!(cleared, 2);

        // A host failure while clearing is reported, and the guest code is
        // retained (dev-plan D6: never guest-visible).
        let (code, failure) =
            RunControl::take_ram_exit(3, || Err(MemoryError::Backend("clear failed".into())));
        assert_eq!(code, Some(1));
        assert!(matches!(failure, Some(MemoryError::Backend(_))));
    }

    #[test]
    fn test_run_decision_zero_budget_never_steps_or_observes() {
        let mut control = RunControl::new(0);
        let mut decision = control.start::<&str>();
        let mut steps = 0;
        while matches!(decision, RunDecision::Continue) {
            steps += 1;
            decision = control.after_step(
                Ok(()),
                &mut [&mut |_| panic!("zero budget must not observe a signal")],
            );
        }
        assert_eq!(decision, RunDecision::Timeout);
        assert_eq!(steps, 0);
        assert_eq!(control.cycles(), 0);
    }

    #[test]
    fn test_run_decision_continue_then_exhaustion() {
        let mut control = RunControl::new(2);
        assert_eq!(control.start::<&str>(), RunDecision::Continue);
        let mut observed = Vec::new();
        let mut observe = |cycles| {
            observed.push(cycles);
            None
        };
        assert_eq!(
            control.after_step::<&str>(Ok(()), &mut [&mut observe]),
            RunDecision::Continue
        );
        assert_eq!(
            control.after_step::<&str>(Ok(()), &mut [&mut observe]),
            RunDecision::Timeout
        );
        assert_eq!(observed, [1, 2]);
        assert_eq!(control.cycles(), 2);
        assert_eq!(control.timeout_message(), "Timeout after 2 cycles");
    }

    #[test]
    fn test_run_decision_error_does_not_retire_or_observe() {
        let mut control = RunControl::new(2);
        assert_eq!(
            control.after_step::<&str>(Ok(()), &mut []),
            RunDecision::Continue
        );
        assert_eq!(
            control.after_step(
                Err("step failed"),
                &mut [&mut |_| { panic!("a failing step must not consume even a pending exit") }]
            ),
            RunDecision::ExecutionError("step failed")
        );
        assert_eq!(control.cycles(), 1);
    }

    #[test]
    fn test_run_decision_first_exit_skips_lower_priority_observer_on_final_slot() {
        let mut control = RunControl::new(1);
        assert_eq!(
            control.after_step::<&str>(
                Ok(()),
                &mut [
                    &mut |cycles| {
                        assert_eq!(cycles, 1);
                        Some(42)
                    },
                    &mut |_| panic!("lower-priority RAM must not be observed after HTIF exit"),
                ],
            ),
            RunDecision::GuestExit(42)
        );
        assert_eq!(control.cycles(), 1);
    }

    #[test]
    fn test_run_decision_observes_in_order_and_retains_ram_exit_on_final_slot() {
        let observations = std::cell::RefCell::new(Vec::new());
        let signal = std::cell::Cell::new(3);
        let mut control = RunControl::new(1);
        let decision = control.after_step::<&str>(
            Ok(()),
            &mut [
                &mut |_| {
                    observations.borrow_mut().push("htif");
                    None
                },
                &mut |_| {
                    observations.borrow_mut().push("ram");
                    let (code, _failure) = RunControl::take_ram_exit(signal.get(), || {
                        observations.borrow_mut().push("clear");
                        signal.set(0);
                        Ok(())
                    });
                    code
                },
            ],
        );
        assert_eq!(*observations.borrow(), ["htif", "ram", "clear"]);
        assert_eq!(signal.get(), 0);
        assert_eq!(decision, RunDecision::GuestExit(1));
        assert_eq!(control.cycles(), 1);
    }

    /// ADDI x5, x0, 7 - one retirable instruction for installation tests.
    const ADDI_X5_7: u32 = 0x0070_0293;

    #[test]
    fn test_install_image_loads_the_program_and_resets_to_the_entry_point() {
        let base = 0x8000_0000u64;
        let program = ADDI_X5_7.to_le_bytes();
        let mut seen_by_backend = None;

        let (core, memory) = install_image(
            &program,
            base,
            base,
            AddressForm::Flat {
                base_addr: base,
                memory_size: program.len() as u64,
            },
            false,
            |ram| {
                // The backend receives the RAM with the program already loaded.
                seen_by_backend = Some(ram.lock().unwrap().read_word(0).unwrap());
                let flat: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = ram;
                flat
            },
        );

        assert_eq!(seen_by_backend, Some(ADDI_X5_7));
        assert_eq!(core.state().pc, base);
        assert_eq!(memory.lock().unwrap().read_word(0).unwrap(), ADDI_X5_7);
    }

    #[test]
    fn test_install_image_flat_form_subtracts_the_image_base() {
        let base = 0x8000_1000u64;
        let program = ADDI_X5_7.to_le_bytes();

        let (mut core, _memory) = install_image(
            &program,
            base,
            base,
            AddressForm::Flat {
                base_addr: base,
                memory_size: program.len() as u64,
            },
            false,
            |ram| {
                let flat: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = ram;
                flat
            },
        );

        // The fetch at the guest entry point resolves to storage offset zero.
        core.step().expect("the flat form must translate the fetch");
        assert_eq!(core.state().regs[5], 7);
        assert_eq!(core.state().pc, base + 4);
    }

    #[test]
    fn test_install_image_bus_form_passes_guest_addresses_through() {
        let base = 0x8000_2000u64;
        let program = ADDI_X5_7.to_le_bytes();

        let (mut core, _memory) =
            install_image(&program, base, base, AddressForm::Bus, false, |ram| {
                // The bus configuration composes its devices around the RAM
                // and maps guest addresses itself.
                let uart = Arc::new(Mutex::new(Uart16550::new(0x1000_0000)));
                let bus: Arc<Mutex<dyn MemoryInterface + Send + Sync>> =
                    Arc::new(Mutex::new(SystemBus::new(ram, uart, base, 4)));
                bus
            });

        // The core passes the guest address through; the bus maps it to RAM.
        core.step()
            .expect("the bus form must map the fetch at the guest address");
        assert_eq!(core.state().regs[5], 7);
        assert_eq!(core.state().pc, base + 4);
    }
}
