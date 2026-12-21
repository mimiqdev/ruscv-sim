//! N=1 composition and explicit lifecycle, separate from Runner budgets/results.
//! Shared and exclusive ownership adapters use the same composition/turn path.
//! Returned boundary receipts
//! keep accepted control/observation work admitted until consumed (dropped).
mod admission;
mod debug_hub;
mod host_memory;
mod host_port;
mod inbound;
mod owned;
mod platform;
mod replay;
mod smp;
use debug_hub::DebugHub;
pub(crate) use owned::OwnedMachine;
#[cfg(test)]
pub(crate) use owned::SignalOperation;
pub use replay::{
    check_output_path_no_alias, check_record_path_no_alias, open_output_file_no_alias, ReplayEvent,
    ReplayHeader, ReplayPayload, REPLAY_FORMAT_VERSION, REPLAY_SOURCE_EXTERNAL_IRQ,
    REPLAY_SOURCE_FROMHOST, REPLAY_SOURCE_UART_RX,
};

use crate::blocking::{DeviceTargets, TickPeriod, Transport};
use crate::core::observation::{HartTransition, ObservationSink};
use crate::core::{CoreState, RiscvCore, StepOutcome};
use crate::elf::LoadImage;
pub use crate::isa::{InvalidPmpEntriesError, IsaProfile, MaxPagingMode, PmpEntries};
pub use crate::memory::MAX_SMP_HARTS;
use crate::memory::{MemoryError, MemoryInterface};
use crate::peripherals::uart16550::UartInspection;
use crate::physical::PhysicalBackendError;
pub use crate::platform::{
    BoardDescriptor, HartControlAction, MmioTraceSink, PlatformEvent, ResetKind,
    SecondaryHartResetPolicy,
};
use admission::{lock, Admission, Gate, Lease};
pub use admission::{Lifecycle, WorkCounts};
use host_memory::HostMemory;
use platform::{Platform, SharedMemory};
use std::num::NonZeroU64;
use std::sync::{Arc, Condvar, Mutex};

mod config;
mod facts;
mod installed;
mod turn;

pub use config::{
    BootBlob, BootRegs, FwDynamicInfo, HartLifecycle, HartSlot, MachineConfig, MachineError,
    PlatformKind, VirtioBlkBackend, VirtioBlkConfig, OPENSBI_FW_DYNAMIC_INFO_MAGIC,
    OPENSBI_FW_DYNAMIC_INFO_VERSION,
};
#[cfg(test)]
pub(crate) use facts::TimeLedger;
pub(crate) use facts::{interrupt_latency_bound_ticks, DebugBoundary};
pub use facts::{
    BoundaryFacts, DrainReport, MachineInspection, MachineStatus, MachineTurn, QuantumFacts,
    RoundStepResult, TohostSample, WaitSettlement,
};
#[cfg(test)]
use installed::AfterTurnStart;
use installed::{acknowledge_drain, Installed};

#[derive(Clone)]
struct HostView {
    memory: SharedMemory,
    writer: HostMemory,
    tohost_offset: Option<u64>,
}
struct Inner {
    config: MachineConfig,
    gate: Gate,
    installed: Mutex<Option<Installed>>,
    host: Mutex<Option<HostView>>,
    work_changed: Condvar,
    debug: DebugHub,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Active leases own Arc<Inner>, so the last control drop cannot tear
        // down a running request/callback or an outstanding boundary receipt.
        let quarantine = match self.gate.lock() {
            Ok(mut state) => {
                let uncertain = state.uncertain || !state.work.is_empty();
                if !uncertain {
                    state.lifecycle = Lifecycle::TornDown;
                    state.generation = state.generation.saturating_add(1);
                }
                uncertain
            }
            Err(_) => true,
        };
        if quarantine {
            // Rust Drop cannot return the explicit teardown refusal. Retain the
            // failed domain rather than disconnect an unresolved transport by
            // fiat. This intentionally consumes resources until process exit;
            // it is not DrainComplete, recovery, or fresh reconstruction.
            let slot = self
                .installed
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(domain) = slot.take() {
                std::mem::forget(domain);
            }
        }
    }
}

/// Cloneable control handles refer to ONE owned Hart/Platform association.
/// The exclusive facade adapter retains the same composition/admission machinery;
/// the old typed Hart constructors remain explicit unmanaged compatibility routes.
#[derive(Clone)]
pub struct Machine {
    inner: Arc<Inner>,
}
impl Machine {
    pub fn new(config: MachineConfig) -> Self {
        let num_harts = config.num_harts;
        Self {
            inner: Arc::new_cyclic(|owner| Inner {
                config,
                gate: Arc::new(Mutex::new(Admission {
                    owner: owner.clone(),
                    ..Admission::default()
                })),
                installed: Mutex::new(None),
                host: Mutex::new(None),
                work_changed: Condvar::new(),
                debug: DebugHub::new_for_harts(num_harts),
            }),
        }
    }

    /// Configured hart count (`1..=MAX_SMP_HARTS`).
    pub fn num_harts(&self) -> u32 {
        self.inner.config.num_harts
    }
    pub fn status(&self) -> Result<MachineStatus, MachineError> {
        let state = lock(&self.inner.gate)?;
        Ok(MachineStatus {
            lifecycle: state.lifecycle,
            generation: state.generation,
            work: state.work,
            uncertain: state.uncertain,
            failed: state.failed,
            last_failure: state.failure.clone(),
        })
    }

    /// Reads the platform's committed `mtime` register.
    pub fn mtime(&self) -> Result<u64, MachineError> {
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        installed.platform.read_mtime()
    }

    /// Reads the platform's monotonic scheduling `virtual_time`.
    pub fn virtual_time(&self) -> Result<u64, MachineError> {
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        installed.platform.read_virtual_time()
    }

    /// Reads the native RAM backing's monotonic `write_generation` counter.
    pub fn ram_write_generation(&self) -> Result<Option<u64>, MachineError> {
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        match installed.platform.native_ram() {
            Some(ram) => Ok(Some(
                ram.lock()
                    .map_err(|_| MachineError::Poisoned)?
                    .write_generation(),
            )),
            None => Ok(None),
        }
    }
    /// Explicit image placement while drained; validation failure is atomic with
    /// respect to the existing composition. Replacing RAM isolates stale handles.
    pub fn install(&self, image: Arc<LoadImage>) -> Result<(), MachineError> {
        if self.inner.config.has_replay_mode() && self.inner.debug.attached() {
            return Err(MachineError::Replay(
                "cannot install record/replay run while a debugger is attached".into(),
            ));
        }
        let mut admission = lock(&self.inner.gate)?;
        admission.mutation_allowed()?;
        self.replace(&mut admission, image, false)
    }
    fn replace(
        &self,
        admission: &mut Admission,
        image: Arc<LoadImage>,
        preserve_fast_stats: bool,
    ) -> Result<(), MachineError> {
        self.replace_with_reset(admission, image, preserve_fast_stats, ResetKind::Por)
    }

    fn replace_with_reset(
        &self,
        admission: &mut Admission,
        image: Arc<LoadImage>,
        preserve_fast_stats: bool,
        reset_kind: ResetKind,
    ) -> Result<(), MachineError> {
        let installed = Installed::build_with_reset(&self.inner.config, image, reset_kind)?;
        self.publish(admission, installed, preserve_fast_stats)
    }
    fn publish(
        &self,
        admission: &mut Admission,
        mut installed: Installed,
        preserve_fast_stats: bool,
    ) -> Result<(), MachineError> {
        admission.mutation_allowed()?;
        let generation = admission
            .generation
            .checked_add(1)
            .ok_or_else(|| MachineError::Placement("generation exhausted".into()))?;
        let writer = HostMemory {
            ram: installed.platform.ram.clone(),
            gate: self.inner.gate.clone(),
            generation,
            size: installed.platform.ram_size(),
            #[cfg(test)]
            before_lock: Arc::new(Mutex::new(None)),
        };
        let view = HostView {
            memory: Arc::new(Mutex::new(writer.clone())),
            writer,
            tohost_offset: installed.platform.ram_tohost_offset,
        };
        host_port::attach(
            &mut installed,
            view.memory.clone(),
            self.inner.config.platform,
        );
        installed.attach_native_ram_tlb()?;
        // Acquire all publishing locks before changing any state.
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let dm = self
            .inner
            .debug
            .dm
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let mut host = self.inner.host.lock().map_err(|_| MachineError::Poisoned)?;
        if preserve_fast_stats {
            if let Some(old) = domain.as_mut() {
                for (h, new_slot) in installed.harts.iter_mut().enumerate() {
                    if let Some(stats) = old
                        .harts
                        .get_mut(h)
                        .and_then(|s| s.core.take_fast_stats_for_reset())
                    {
                        new_slot.core.restore_fast_stats_after_reset(stats);
                    }
                }
            }
        }
        for slot in &mut installed.harts {
            dm.apply_haltreq(&mut slot.core);
            slot.dm_haltreq = slot.core.haltreq();
        }
        *domain = Some(installed);
        *host = Some(view);
        admission.generation = generation;
        admission.failed = false;
        admission.failure = None;
        Ok(())
    }
    /// Restore immutable installed image/zero fill and fresh Hart/devices/events.
    /// Static configuration/connections and image identity are preserved. This is
    /// NOT legacy core.reset() over mutated RAM, nor unknown-completion recovery.
    pub fn fresh_reset(&self) -> Result<(), MachineError> {
        self.fresh_reset_with_kind(ResetKind::Por)
    }

    pub(crate) fn fresh_reset_with_kind(&self, reset_kind: ResetKind) -> Result<(), MachineError> {
        let mut admission = lock(&self.inner.gate)?;
        admission.mutation_allowed()?;
        let image = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .as_ref()
            .ok_or(MachineError::NoImage)?
            .image
            .clone();
        self.replace_with_reset(&mut admission, image, true, reset_kind)
    }
    pub fn resume(&self) -> Result<(), MachineError> {
        let mut admission = lock(&self.inner.gate)?;
        if admission.uncertain {
            return Err(MachineError::UnknownCompletion);
        }
        if admission.failed {
            return Err(MachineError::NeedsFreshReset);
        }
        if admission.lifecycle == Lifecycle::TornDown {
            return Err(MachineError::TornDown);
        }
        if !matches!(
            admission.lifecycle,
            Lifecycle::DrainComplete | Lifecycle::Running
        ) {
            return Err(MachineError::NotDrained);
        }
        if self
            .inner
            .host
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .is_none()
        {
            return Err(MachineError::NoImage);
        }
        admission.lifecycle = Lifecycle::Running;
        Ok(())
    }
    /// Virtual-time deadline for an idle jump. Earlier than the next
    /// `mtimecmp`, the jump stops there and retires nothing. Not a CLI flag.
    pub fn set_virtual_deadline(&self, deadline: Option<u64>) -> Result<(), MachineError> {
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
        installed.virtual_deadline = deadline;
        Ok(())
    }

    /// Idle-jump a waiting hart. A single-step does not call this.
    /// `mtime` changes on [`WaitSettlement::Jumped`], and on
    /// [`WaitSettlement::Deadline`] only when that deadline is strictly
    /// ahead of the current `mtime`. A deadline that has already arrived
    /// stops the wait and leaves `mtime` where it is.
    pub fn settle_wait(&self) -> Result<WaitSettlement, MachineError> {
        let lease = Lease::hart(&self.inner.gate)?;
        let (settlement, pending) = {
            let mut domain = match self.inner.installed.lock() {
                Ok(domain) => domain,
                Err(_) => {
                    drop(lease.boundary(false, None));
                    return Err(MachineError::Poisoned);
                }
            };
            let Some(installed) = domain.as_mut() else {
                drop(lease.boundary(false, None));
                return Err(MachineError::NoImage);
            };
            if let Some(pending) = installed.pending_on_time_failure.take() {
                (WaitSettlement::NotWaiting, Some(pending))
            } else if installed.num_harts > 1 {
                let s = installed.settle_wait_smp_public();
                (s, installed.pending_on_time_failure.take())
            } else if installed.harts[0].core.in_debug_mode() {
                (WaitSettlement::DebugHalted, None)
            } else if !installed.harts[0].core.is_wfi_waiting() {
                (WaitSettlement::NotWaiting, None)
            } else {
                let s = installed.settle_wait();
                (s, installed.pending_on_time_failure.take())
            }
        };
        if let Some((failure, is_unknown)) = pending {
            drop(lease.boundary(is_unknown, Some(failure.clone()))?);
            return Err(MachineError::SimulatorFailure(failure));
        }
        drop(lease.boundary(false, None)?);
        Ok(settlement)
    }

    /// Execute exactly one existing Hart transition; no Runner budget/exit policy.
    pub fn step(&self, observe: bool) -> Result<MachineTurn, MachineError> {
        let lease = Lease::hart(&self.inner.gate)?;
        let _instruction = debug_hub::InInstruction::enter(&self.inner.debug.in_instruction);
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
        installed.turn(lease, observe, true, true)
    }
    /// Stop admission, including new host writes to the live generation. Already
    /// admitted writes/turns/callbacks/boundary deliveries are allowed to finish.
    pub fn request_quiesce(&self) -> Result<(), MachineError> {
        let mut admission = lock(&self.inner.gate)?;
        if admission.lifecycle == Lifecycle::TornDown {
            return Err(MachineError::TornDown);
        }
        if admission.lifecycle != Lifecycle::DrainComplete {
            admission.lifecycle = Lifecycle::QuiesceRequested;
        }
        Ok(())
    }
    /// Nonblocking acknowledgment: counts AND synchronous completion/receipt
    /// consumption establish drain. Idle/NoProgress/run-return/timeout alone do
    /// not. No resolution API guesses that an unknown backend has terminated.
    pub fn try_drain(&self) -> Result<DrainReport, MachineError> {
        let mut admission = lock(&self.inner.gate)?;
        admission.drain_allowed()?;
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        acknowledge_drain(&mut admission, domain.as_ref())
    }
    /// Execute up to one round-robin pass across all runnable harts in
    /// deterministic cyclic ascending `mhartid` order (one turn per distinct
    /// runnable hart, yielding the slice after each turn regardless of
    /// `smp_slice_turns`), returning per-hart outcomes and emitted platform
    /// events and stopping early on any terminal/reset platform event,
    /// `Waiting`, `DebugHalted`, or `SimulatorFailure`.
    pub fn step_round(&self, observe: bool) -> Result<RoundStepResult, MachineError> {
        let n = self.inner.config.num_harts;
        let mut turns = Vec::with_capacity(n as usize);
        let mut events = Vec::new();
        let mut seen = 0u32;
        for _ in 0..n {
            if n > 1 && !turns.is_empty() {
                let mut domain = self
                    .inner
                    .installed
                    .lock()
                    .map_err(|_| MachineError::Poisoned)?;
                if let Some(installed) = domain.as_mut() {
                    let next_runnable = (0..n)
                        .map(|off| (installed.active_hart_cursor + off) % n)
                        .find(|&h| {
                            let s = &installed.harts[h as usize];
                            s.lifecycle != HartLifecycle::Parked
                                && !s.core.in_debug_mode()
                                && (!s.core.is_wfi_waiting()
                                    || installed.hart_wfi_can_wake(h as usize))
                        });
                    if next_runnable.is_some_and(|h| (seen & (1u32 << h)) != 0) {
                        break;
                    }
                }
            }
            let turn = self.step(observe)?;
            let hid = turn.hart_id();
            let outcome = turn.hart().outcome.clone();
            let turn_events = turn.events().to_vec();
            let terminal_or_reset = turn_events.iter().any(PlatformEvent::is_terminal_or_reset);
            let stop = terminal_or_reset
                || matches!(
                    outcome,
                    StepOutcome::Waiting
                        | StepOutcome::DebugHalted { .. }
                        | StepOutcome::SimulatorFailure(_)
                );
            drop(turn);
            events.extend(turn_events);
            if n > 1 {
                seen |= 1u32 << hid;
                if !stop {
                    let mut domain = self
                        .inner
                        .installed
                        .lock()
                        .map_err(|_| MachineError::Poisoned)?;
                    if let Some(installed) = domain.as_mut() {
                        installed.advance_slice_cursor(hid);
                    }
                }
            }
            turns.push((hid, outcome));
            if stop {
                break;
            }
        }
        Ok(RoundStepResult { turns, events })
    }

    fn require_single_hart(&self) -> Result<(), MachineError> {
        if self.inner.config.num_harts > 1 {
            Err(MachineError::AmbiguousHartSelection)
        } else {
            Ok(())
        }
    }

    fn with_core_at_mut<T>(
        &self,
        hart_id: u32,
        update: impl FnOnce(&mut RiscvCore) -> T,
    ) -> Result<T, MachineError> {
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
        let slot = installed
            .harts
            .get_mut(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        Ok(update(&mut slot.core))
    }

    fn with_core_mut<T>(
        &self,
        update: impl FnOnce(&mut RiscvCore) -> T,
    ) -> Result<T, MachineError> {
        self.require_single_hart()?;
        self.with_core_at_mut(0, update)
    }

    /// Set the DM's Hart `hart_id` request and drive its Hart input.
    pub fn set_haltreq_at(&self, hart_id: u32, haltreq: bool) -> Result<(), MachineError> {
        if self.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "set_haltreq is disallowed while --record-inputs or --replay-inputs is active"
                    .into(),
            ));
        }
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
        let slot = installed
            .harts
            .get_mut(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        self.inner
            .debug
            .dm
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .set_haltreq_for_hart(hart_id, &mut slot.core, haltreq);
        slot.dm_haltreq = haltreq;
        Ok(())
    }

    /// Set the DM's Hart 0 request and drive its Hart input.
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn set_haltreq(&self, haltreq: bool) -> Result<(), MachineError> {
        self.require_single_hart()?;
        self.set_haltreq_at(0, haltreq)
    }

    pub fn dcsr(&self) -> Result<u64, MachineError> {
        self.with_core_mut(|core| core.dcsr())
    }

    /// Debugger write of `dcsr` on `hart_id`. Returns the stored value.
    pub fn write_dcsr_at(&self, hart_id: u32, value: u64) -> Result<u64, MachineError> {
        if self.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "write_dcsr is disallowed while --record-inputs or --replay-inputs is active"
                    .into(),
            ));
        }
        self.with_core_at_mut(hart_id, |core| core.write_dcsr(value))
    }

    /// Debugger write of `dcsr`. Returns the stored value.
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn write_dcsr(&self, value: u64) -> Result<u64, MachineError> {
        self.require_single_hart()?;
        self.write_dcsr_at(0, value)
    }

    pub fn dpc(&self) -> Result<u64, MachineError> {
        self.with_core_mut(|core| core.dpc())
    }

    /// Leave Debug Mode on `hart_id`. See [`RiscvCore::debug_resume`].
    pub fn debug_resume_at(&self, hart_id: u32) -> Result<bool, MachineError> {
        if self.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "debug_resume is disallowed while --record-inputs or --replay-inputs is active"
                    .into(),
            ));
        }
        self.with_core_at_mut(hart_id, |core| core.debug_resume())
    }

    /// Leave Debug Mode. See [`RiscvCore::debug_resume`].
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn debug_resume(&self) -> Result<bool, MachineError> {
        self.require_single_hart()?;
        self.debug_resume_at(0)
    }

    /// Coherent inspection of `hart_id` under admission exclusion.
    pub fn inspect_hart(&self, hart_id: u32) -> Result<MachineInspection, MachineError> {
        let admission = lock(&self.inner.gate)?;
        if admission.uncertain {
            return Err(MachineError::UnknownCompletion);
        }
        if !admission.work.is_empty() {
            return Err(MachineError::Busy);
        }
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        let slot = installed
            .harts
            .get(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        let signature = installed.platform.signature(&installed.image);
        Ok(MachineInspection {
            generation: admission.generation,
            image: installed.image.clone(),
            hart: slot.core.state().clone(),
            extensions: slot.core.extensions().cloned(),
            ext_states: slot
                .core
                .ext_states()
                .iter()
                .map(|s| s.clone_box())
                .collect(),
            uart: installed.platform.uart_inspection()?,
            tohost: installed.sample(),
            events: installed.platform.queued_events()?,
            signature,
        })
    }

    /// Coherent inspection of all harts `0..num_harts` under one admission hold.
    pub fn inspect_all(&self) -> Result<Vec<MachineInspection>, MachineError> {
        let admission = lock(&self.inner.gate)?;
        if admission.uncertain {
            return Err(MachineError::UnknownCompletion);
        }
        if !admission.work.is_empty() {
            return Err(MachineError::Busy);
        }
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        let signature = installed.platform.signature(&installed.image);
        let uart = installed.platform.uart_inspection()?;
        let events = installed.platform.queued_events()?;
        let mut out = Vec::with_capacity(installed.harts.len());
        for slot in &installed.harts {
            out.push(MachineInspection {
                generation: admission.generation,
                image: installed.image.clone(),
                hart: slot.core.state().clone(),
                extensions: slot.core.extensions().cloned(),
                ext_states: slot
                    .core
                    .ext_states()
                    .iter()
                    .map(|s| s.clone_box())
                    .collect(),
                uart: uart.clone(),
                tohost: installed.sample(),
                events: events.clone(),
                signature: signature.clone(),
            });
        }
        Ok(out)
    }

    /// Coherent inspection under admission exclusion, not raw volatile handles.
    pub fn inspect(&self) -> Result<MachineInspection, MachineError> {
        self.inspect_hart(0)
    }

    /// Reads any architectural or extension CSR on `hart_id` under admission exclusion.
    pub fn read_hart_csr(
        &self,
        hart_id: u32,
        addr: u16,
    ) -> Result<Result<u64, crate::csr::CsrError>, MachineError> {
        let admission = lock(&self.inner.gate)?;
        if admission.uncertain {
            return Err(MachineError::UnknownCompletion);
        }
        if !admission.work.is_empty() {
            return Err(MachineError::Busy);
        }
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        let slot = installed
            .harts
            .get(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        Ok(slot.core.read_csr(addr))
    }

    /// Reads any architectural or extension CSR under admission exclusion.
    pub fn read_csr(&self, addr: u16) -> Result<Result<u64, crate::csr::CsrError>, MachineError> {
        self.read_hart_csr(0, addr)
    }

    /// Reads any architectural or extension CSR as an M-mode abstract access
    /// under admission exclusion.
    pub fn read_csr_as_machine(
        &self,
        addr: u16,
    ) -> Result<Result<u64, crate::csr::CsrError>, MachineError> {
        let admission = lock(&self.inner.gate)?;
        if admission.uncertain {
            return Err(MachineError::UnknownCompletion);
        }
        if !admission.work.is_empty() {
            return Err(MachineError::Busy);
        }
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        Ok(installed.harts[0].core.read_csr_as_machine(addr))
    }

    /// Writes any architectural or extension CSR on `hart_id` under drained control exclusion.
    pub fn write_hart_csr(
        &self,
        hart_id: u32,
        addr: u16,
        value: u64,
    ) -> Result<Result<(), crate::csr::CsrError>, MachineError> {
        let admission = lock(&self.inner.gate)?;
        admission.mutation_allowed()?;
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let slot = domain
            .as_mut()
            .ok_or(MachineError::NoImage)?
            .harts
            .get_mut(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        Ok(slot.core.write_csr(addr, value))
    }

    /// Writes any architectural or extension CSR under drained control exclusion.
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn write_csr(
        &self,
        addr: u16,
        value: u64,
    ) -> Result<Result<(), crate::csr::CsrError>, MachineError> {
        self.require_single_hart()?;
        self.write_hart_csr(0, addr, value)
    }

    /// Writes any architectural or extension CSR as an M-mode abstract access
    /// under drained control exclusion.
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn write_csr_as_machine(
        &self,
        addr: u16,
        value: u64,
    ) -> Result<Result<(), crate::csr::CsrError>, MachineError> {
        self.require_single_hart()?;
        let admission = lock(&self.inner.gate)?;
        admission.mutation_allowed()?;
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let core = &mut domain.as_mut().ok_or(MachineError::NoImage)?.harts[0].core;
        Ok(core.write_csr_as_machine(addr, value))
    }

    /// Explicit drained control mutation of `hart_id` from an owned inspection value.
    /// Preserves the hart's immutable `mhartid` and invalidates reservations/caches.
    pub fn set_hart_state_at(
        &self,
        hart_id: u32,
        mut state: CoreState,
    ) -> Result<(), MachineError> {
        let admission = lock(&self.inner.gate)?;
        admission.mutation_allowed()?;
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        state.reservation = None;
        let slot = domain
            .as_mut()
            .ok_or(MachineError::NoImage)?
            .harts
            .get_mut(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        let core = &mut slot.core;
        core.clear_reservation();
        state.csr.enforce_hart_id(u64::from(core.hart_id()));
        *core.state_mut() = state;
        core.sync_and_sanitize_csr_metadata();
        core.invalidate_fast_cache();
        core.invalidate_tlb();
        Ok(())
    }

    /// Explicit drained control mutation from an owned inspection/edit value.
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn set_hart_state(&self, state: CoreState) -> Result<(), MachineError> {
        self.require_single_hart()?;
        self.set_hart_state_at(0, state)
    }
    /// Cloneable storage-offset RAM view, including the native image RAM. It
    /// cannot reach devices/ports/callbacks. Current writes use admission; stale
    /// writes remain usable on detached RAM and cannot affect a fresh generation.
    pub fn memory(&self) -> Result<SharedMemory, MachineError> {
        Ok(self.host_view()?.memory)
    }
    fn host_view(&self) -> Result<HostView, MachineError> {
        self.inner
            .host
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .clone()
            .ok_or(MachineError::NoImage)
    }
    pub fn write_mem(&self, offset: u64, bytes: &[u8]) -> Result<(), MachineError> {
        self.host_view()?.writer.write_bytes(offset, bytes)?;
        Ok(())
    }
    /// Volatile host RAM read, not a coherent MachineInspection.
    pub fn read_mem(&self, offset: u64, size: usize) -> Result<Vec<u8>, MachineError> {
        Ok(self.host_view()?.writer.read_bytes(offset, size)?)
    }
    pub fn clear_tohost(&self) -> Result<(), MachineError> {
        let view = self.host_view()?;
        let offset = view.tohost_offset.ok_or(MachineError::NoRamTohost)?;
        let mut memory = view.writer;
        memory.write_dword(offset, 0)?;
        Ok(())
    }
    pub fn receive_uart(&self, byte: u8) -> Result<(), MachineError> {
        let generation = self.status()?.generation;
        let _lease =
            Lease::host_boundary(&self.inner.gate, generation)?.ok_or(MachineError::Busy)?;
        let mut domain = self
            .inner
            .installed
            .try_lock()
            .map_err(|_| MachineError::Busy)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
        if installed.replay_player.is_some() {
            return Err(MachineError::Replay(
                "external receive_uart is disallowed during active replay".into(),
            ));
        }
        installed.platform.receive_uart(byte)?;
        if installed.replay_recorder.is_some() {
            let vtime = installed.platform.read_virtual_time()?;
            if let Some(rec) = installed.replay_recorder.as_mut() {
                rec.record(vtime, replay::ReplayPayload::UartRx(byte))?;
            }
        }
        Ok(())
    }

    /// Asserts or deasserts one PLIC external interrupt source level
    /// (`1..SYSTEM_BUS_PLIC_NUM_SOURCES`) under boundary-exclusive host admission.
    pub fn set_external_irq(&self, source_id: u32, level: bool) -> Result<(), MachineError> {
        let generation = self.status()?.generation;
        let _lease =
            Lease::host_boundary(&self.inner.gate, generation)?.ok_or(MachineError::Busy)?;
        let mut domain = self
            .inner
            .installed
            .try_lock()
            .map_err(|_| MachineError::Busy)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
        if installed.replay_player.is_some() {
            return Err(MachineError::Replay(
                "external set_external_irq is disallowed during active replay".into(),
            ));
        }
        installed.platform.set_external_irq(source_id, level)?;
        if installed.replay_recorder.is_some() {
            let vtime = installed.platform.read_virtual_time()?;
            if let Some(rec) = installed.replay_recorder.as_mut() {
                rec.record(
                    vtime,
                    replay::ReplayPayload::ExternalIrqLevel {
                        source: source_id,
                        high: level,
                    },
                )?;
            }
        }
        Ok(())
    }

    /// Writes one 64-bit host-to-guest value to the installed image's
    /// RAM-resident `fromhost` doubleword under boundary-exclusive host admission.
    pub fn write_fromhost(&self, value: u64) -> Result<(), MachineError> {
        let generation = self.status()?.generation;
        let mut lease =
            Lease::host_boundary(&self.inner.gate, generation)?.ok_or(MachineError::Busy)?;
        let mut domain = self
            .inner
            .installed
            .try_lock()
            .map_err(|_| MachineError::Busy)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
        if installed.replay_player.is_some() {
            return Err(MachineError::Replay(
                "external write_fromhost is disallowed during active replay".into(),
            ));
        }
        let result = installed.platform.write_fromhost(value);
        if matches!(result, Err(MachineError::Memory(MemoryError::Unknown(_)))) {
            lease.mark_unknown();
            return Err(MachineError::UnknownCompletion);
        }
        result?;
        if installed.replay_recorder.is_some() {
            let vtime = installed.platform.read_virtual_time()?;
            if let Some(rec) = installed.replay_recorder.as_mut() {
                rec.record(vtime, replay::ReplayPayload::FromhostWrite(value))?;
            }
        }
        Ok(())
    }

    /// Reads the installed image's RAM-resident `fromhost` doubleword under
    /// boundary-exclusive host admission (pinning the generation across the
    /// transfer and propagating unknown transport completion into admission).
    pub fn read_fromhost(&self) -> Result<u64, MachineError> {
        let generation = self.status()?.generation;
        let mut lease =
            Lease::host_boundary(&self.inner.gate, generation)?.ok_or(MachineError::Busy)?;
        let domain = self
            .inner
            .installed
            .try_lock()
            .map_err(|_| MachineError::Busy)?;
        let result = domain
            .as_ref()
            .ok_or(MachineError::NoImage)?
            .platform
            .read_fromhost();
        if matches!(result, Err(MachineError::Memory(MemoryError::Unknown(_)))) {
            lease.mark_unknown();
            return Err(MachineError::UnknownCompletion);
        }
        result
    }
    pub fn teardown(&self) -> Result<(), MachineError> {
        let mut admission = lock(&self.inner.gate)?;
        admission.mutation_allowed()?;
        let generation = admission
            .generation
            .checked_add(1)
            .ok_or_else(|| MachineError::Placement("generation exhausted".into()))?;
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let mut host = self.inner.host.lock().map_err(|_| MachineError::Poisoned)?;
        *domain = None;
        *host = None;
        admission.generation = generation;
        admission.lifecycle = Lifecycle::TornDown;
        Ok(())
    }
}

/// Cloneable DMI endpoint. Transactions are applied on the hart owner at a
/// Hart boundary, not on this thread and not mid-instruction.
pub struct DebugPort {
    inner: Arc<Inner>,
}

impl DebugPort {
    /// Read one DMI register. The low 7 bits are the address.
    pub fn dmi_read(&self, addr: u8) -> Result<u32, MachineError> {
        if self.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "DebugPort::dmi_read is disallowed while --record-inputs or --replay-inputs is active"
                    .into(),
            ));
        }
        self.inner.debug.post(addr, None)
    }

    /// Write one DMI register. The low 7 bits are the address.
    pub fn dmi_write(&self, addr: u8, value: u32) -> Result<(), MachineError> {
        if self.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "DebugPort::dmi_write is disallowed while --record-inputs or --replay-inputs is active"
                    .into(),
            ));
        }
        self.inner.debug.post(addr, Some(value)).map(|_| ())
    }

    /// Completed Hart turns the attached run has counted. This is the value
    /// `ExecutionResult.cycles` will report. It does not move while the hart
    /// is halted.
    pub fn completed_turns(&self) -> u64 {
        self.inner.debug.completed_turns()
    }
}

impl Clone for DebugPort {
    fn clone(&self) -> Self {
        self.inner.debug.acquire_port();
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl Drop for DebugPort {
    fn drop(&mut self) {
        if self.inner.debug.release_port() {
            self.inner.debug.close();
        }
    }
}

/// Wakes a debugger blocked in [`DebugPort`] when the run returns.
pub(crate) struct DebugSessionGuard {
    inner: Arc<Inner>,
}

impl Drop for DebugSessionGuard {
    fn drop(&mut self) {
        if self.inner.debug.attached() {
            self.inner.debug.close();
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod supm_tests;

#[cfg(test)]
mod svinval_svnapot_tests;

#[cfg(test)]
mod stateen_sscofpmf_tests;

#[cfg(test)]
mod hypervisor_tests;

#[cfg(test)]
mod m7a_tests;

#[cfg(test)]
mod m7b_tests;

#[cfg(test)]
mod m7c_tests;
