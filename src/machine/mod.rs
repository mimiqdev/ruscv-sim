//! N=1 composition and explicit lifecycle, separate from Runner budgets/results.
//! Shared and exclusive ownership adapters use the same composition/turn path.
//! Returned boundary receipts
//! keep accepted control/observation work admitted until consumed (dropped).
mod admission;
mod checkpoint;
mod debug_hub;
mod host_memory;
mod host_port;
mod inbound;
mod owned;
mod platform;
mod replay;
mod smp;
mod snapshot;
use debug_hub::DebugHub;
pub(crate) use owned::OwnedMachine;
#[cfg(test)]
pub(crate) use owned::SignalOperation;
pub use replay::{
    check_output_path_no_alias, check_record_path_no_alias, open_output_file_no_alias,
    ReplayAiaRecord, ReplayEvent, ReplayHeader, ReplayPayload, REPLAY_FORMAT_VERSION,
    REPLAY_SOURCE_EXTERNAL_IRQ, REPLAY_SOURCE_FROMHOST, REPLAY_SOURCE_UART_RX,
};

use crate::blocking::{DeviceTargets, TickPeriod, Transport};
use crate::core::observation::{HartTransition, ObservationSink};
use crate::core::{CoreState, RiscvCore, StepOutcome};
pub use crate::csr::AiaMode;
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

mod access;
mod config;
mod facts;
mod installed;
mod turn;

pub use access::DebugPort;
pub(crate) use access::DebugSessionGuard;
pub use checkpoint::{
    CheckpointProgress, CheckpointRequest, CheckpointRequestState, CheckpointSummary,
    CheckpointTrigger, HartCounters, RestoreHosts,
};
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
pub(in crate::machine) struct HostView {
    pub(in crate::machine) memory: SharedMemory,
    pub(in crate::machine) writer: HostMemory,
    pub(in crate::machine) tohost_offset: Option<u64>,
}
pub(in crate::machine) struct Inner {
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
    pub(in crate::machine) inner: Arc<Inner>,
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
}

impl Installed {
    /// Sole Machine-to-Hart invocation used by shared controls and facades.
    pub(super) fn turn(
        &mut self,
        lease: Lease,
        observe: bool,
        sample: bool,
        single_step: bool,
    ) -> Result<MachineTurn, MachineError> {
        if self.num_harts > 1 {
            return self.turn_smp(lease, observe, sample, single_step);
        }
        #[cfg(test)]
        if let Some(hook) = &self.before_turn {
            hook();
        }
        // `time` and the hart lines are the values from the previous boundary.
        // A CLINT or PLIC write below shows up on the next boundary
        // (privileged §3.2.1, contract D1). This pre-fetch sample is the only
        // acceptance sample. An idle jump republishes and uses that same
        // sample again. It is not a second Hart entry point.
        self.platform.begin_transport_turn()?;
        let host_elapsed_before = self.platform.transport_host_elapsed_femtoseconds();
        let mut idle_stop = (false, false);
        let mut jumped = false;
        let mut on_time_unknown = false;
        let mut synthetic_terminal_boundary = false;
        #[cfg(feature = "capi")]
        let mut wake_blocked = false;
        // Whether a boundary sync moved committed time during this exchange,
        // so the turn-end publish re-presents it (quantum D3).
        let mut synced = false;
        let mut hart = loop {
            if self.diagnostics_enabled {
                self.platform.set_diagnostic_context(
                    Some(self.harts[0].core.state().pc),
                    Some(self.harts[0].core.state().privilege),
                );
            }
            if let Some((failure, is_unknown)) = self.pending_on_time_failure.take() {
                on_time_unknown = is_unknown;
                break self.failure_transition(failure);
            }
            if self.pending_terminal_event {
                self.pending_terminal_event = false;
                synthetic_terminal_boundary = !self.harts[0].core.is_wfi_waiting();
                break self.waiting_transition();
            }
            if self.has_replay_player() {
                let now_vtime = self.platform.read_virtual_time()?;
                if self.has_due_replay_event(now_vtime) {
                    if let Err(err) = self.admit_due_replay_inputs(now_vtime) {
                        let (failure, is_unknown) = Self::replay_error_to_failure(
                            self.harts[self.active_hart_cursor as usize].core.state().pc,
                            err,
                        );
                        on_time_unknown = is_unknown;
                        break self.failure_transition(failure);
                    }
                }
            }
            if self.has_custom_devices {
                let was_wfi_waiting = self.harts[0].core.is_wfi_waiting();
                let now_vtime = self.platform.read_virtual_time()?;
                if let Some((failure, is_unknown)) = self.admit_due_events_or_failure(now_vtime)? {
                    on_time_unknown = is_unknown;
                    break self.failure_transition(failure);
                }
                if self.pending_terminal_event {
                    self.pending_terminal_event = false;
                    synthetic_terminal_boundary = !was_wfi_waiting;
                    break self.waiting_transition();
                }
            }
            // quantum D3: each turn start presents the Hart's local time `L`,
            // which is committed time when the quantum is off.
            let mtime = self.platform.read_local_time()?;
            self.harts[0].core.state_mut().csr.set_time(mtime);
            let lines = self.platform.machine_interrupt_lines()?;
            self.harts[0]
                .core
                .state_mut()
                .csr
                .set_machine_interrupt_lines(lines.msip, lines.mtip, lines.meip);
            self.harts[0]
                .core
                .state_mut()
                .csr
                .set_seip_external(lines.seip);
            // A test injects the mid-turn device flush here, after the turn-start
            // sample and before the Hart's own access (quantum F1).
            #[cfg(test)]
            if let Some(hook) = &self.after_turn_start {
                hook(&self.platform);
            }
            let hart = self.harts[0].core.step_transition(observe);
            self.transfer_deposits();
            if matches!(hart.outcome, StepOutcome::Waiting) && self.pending_terminal_event {
                self.pending_terminal_event = false;
                break hart;
            }
            if !matches!(hart.outcome, StepOutcome::Waiting) || single_step || jumped {
                if jumped && matches!(hart.outcome, StepOutcome::Waiting) {
                    if self.harts[0].core.in_debug_mode() {
                        break HartTransition {
                            outcome: StepOutcome::DebugHalted {
                                cause: crate::core::DebugCause::HaltReq,
                                completed_turn: false,
                            },
                            ..hart
                        };
                    }
                    idle_stop = (true, false);
                }
                break hart;
            }
            // quantum F3: a waiting turn syncs ahead of the wake check, so
            // `settle_wait` and the idle jump see committed local time and
            // the jump lands with a zero offset.
            if self.quantum != 0 {
                synced |= self.platform.commit_local_time(!synced)?;
            }
            let timed_devices_active =
                self.has_custom_devices && self.platform.next_device_deadline()?.is_some();
            let replay_active = self.has_replay_player();
            match self.settle_wait() {
                WaitSettlement::NoProgress | WaitSettlement::DebugHalted => {
                    if self.harts[0].core.in_debug_mode() {
                        break HartTransition {
                            outcome: StepOutcome::DebugHalted {
                                cause: crate::core::DebugCause::HaltReq,
                                completed_turn: false,
                            },
                            ..hart
                        };
                    }
                    idle_stop = (true, false);
                    break hart;
                }
                WaitSettlement::Deadline => {
                    idle_stop = (false, true);
                    break hart;
                }
                settlement @ (WaitSettlement::Jumped | WaitSettlement::NotWaiting) => {
                    if let Some((failure, is_unknown)) = self.pending_on_time_failure.take() {
                        on_time_unknown = is_unknown;
                        break self.failure_transition(failure);
                    }
                    if self.pending_terminal_event {
                        self.pending_terminal_event = false;
                        break hart;
                    }
                    // A settlement at or after the inclusive deadline admits the
                    // event due there but starts no normal turn (ADR-0004 §7.2),
                    // so the exchange returns `DeadlineReached` instead of a
                    // wake turn the granted horizon did not reserve.
                    if self.reached_virtual_deadline() {
                        idle_stop = (false, true);
                        break hart;
                    }
                    // The idle jump consumed slack the exchange was granted for
                    // the waiting turn only.  A wake turn may begin only when its
                    // own conservative completion bound still fits the deadline
                    // (ADR-0004 §7.2); otherwise the exchange ends here and the
                    // host re-evaluates the bound before any further work.
                    if !self.wake_turn_fits() {
                        #[cfg(feature = "capi")]
                        {
                            wake_blocked = true;
                        }
                        break hart;
                    }
                    // quantum D12: a bounded exchange with a quantum ends at the
                    // idle jump, before the wake turn, so the exchange returns a
                    // grant boundary with `waiting` set and `deadline_blocked`
                    // clear, and the next grant runs the wake turn at zero
                    // offset.  The Runner sets no virtual deadline and has no
                    // external clock, so it keeps the jump and its wake turn in
                    // one `turn()`.
                    if matches!(settlement, WaitSettlement::Jumped)
                        && self.quantum != 0
                        && self.virtual_deadline.is_some()
                    {
                        break hart;
                    }
                    // Preserve single-jump NoProgress semantics when no timed
                    // device or replay stream is active; otherwise let the
                    // bounded consecutive zero-wake jump guard govern termination.
                    if !timed_devices_active && !replay_active {
                        jumped = true;
                    }
                }
            }
        };
        let waiting = matches!(hart.outcome, StepOutcome::Waiting);
        let debug_without_turn = matches!(
            hart.outcome,
            StepOutcome::DebugHalted {
                completed_turn: false,
                ..
            }
        );
        let outcome_failed = matches!(hart.outcome, StepOutcome::SimulatorFailure(_));
        let uncertain =
            on_time_unknown || self.harts[0].core.unresolved_physical_access().is_some();
        let completed_turn = !(outcome_failed || waiting || debug_without_turn);
        if completed_turn {
            self.consecutive_idle_jumps_without_turn = 0;
            self.harts[0].completed_turns += 1;
            if matches!(hart.outcome, StepOutcome::InstructionRetired(_)) {
                self.harts[0].retired_instructions += 1;
            }
        }
        // A completed turn contributes one framework `iss_tick` plus the
        // converted transport delay; a started failed turn contributes only
        // its known delay and no turn tick (ADR-0004 §5.3/§5.1).  Delay never
        // enters `mcycle` or `minstret`.
        let delay = self.platform.take_transport_turn_delay();
        let advance = delay.ticks + u64::from(completed_turn);
        // quantum D9: a guest store to `mtime` during this turn is a rebase that
        // starts the identity at the stored value, before this turn's charges.
        #[cfg(test)]
        self.reconcile_ledger()?;
        let events = if completed_turn || waiting {
            self.pending_terminal_event = false;
            self.platform.take_events()?
        } else {
            Vec::new()
        };
        let mut clock_failure = None;
        #[cfg(test)]
        let mut fallback_ticks = 0u64;
        let mut quantum_reached = false;
        if self.quantum == 0 {
            if advance != 0 {
                // Native and zero-delay turns keep the existing wrapping one-tick
                // path.  A transport-derived advance is checked, and an overflow
                // becomes a simulator failure that retains the completed facts
                // and the already-accounted delay instead of rewinding time.
                let advanced = if delay.ticks == 0 {
                    self.platform.advance_mtime()
                } else {
                    self.platform.advance_mtime_by(advance)
                };
                match advanced {
                    // The instruction read the pre-turn snapshot. Park `time`
                    // and the machine lines on the post-tick device so a host
                    // inspect matches the store plus the tick.
                    Ok(_) => self.publish_platform_time()?,
                    Err(error) => {
                        // When the full delay advance overflows virtual time on
                        // a suspending turn, preserve the host elapsed time
                        // that already passed if it fits, so committed time
                        // never trails real host time (nb D5).
                        let turn_host_elapsed = self
                            .platform
                            .transport_host_elapsed_femtoseconds()
                            .saturating_sub(host_elapsed_before);
                        if turn_host_elapsed != 0 {
                            if let Ok(elapsed_ticks) =
                                crate::blocking::Femtoseconds::new(turn_host_elapsed)
                                    .to_platform_ticks(self.platform.tick_period())
                            {
                                if elapsed_ticks != 0
                                    && self.platform.advance_mtime_by(elapsed_ticks).is_ok()
                                {
                                    #[cfg(test)]
                                    {
                                        fallback_ticks = elapsed_ticks;
                                    }
                                    self.publish_platform_time()?;
                                }
                            }
                        }
                        clock_failure = Some(error);
                    }
                }
            }
        } else {
            // quantum D4: with a quantum selected the same once-converted
            // `advance` enters the Platform's local offset `O` in place of
            // committed time.  The two overflow rules apply to `L` at the same
            // point: a turn with no delay ticks wraps, a turn with delay ticks
            // is checked, and a failed check is today's simulator failure,
            // retaining the completed facts.  That turn's advance enters
            // neither `C` nor `O`.
            if advance != 0 {
                let checked = delay.ticks != 0;
                if let Err(error) = self.platform.accumulate_local_offset(advance, checked) {
                    clock_failure = Some(error);
                }
            }
            // quantum F10: a zero-delay turn that left local time below
            // committed time wrapped past `u64::MAX`.
            let wrapped = advance != 0
                && delay.ticks == 0
                && self.platform.read_local_time()? < self.platform.read_mtime()?;
            // quantum D5: the threshold test runs first, on `O` after the
            // advance, so a coincident forced sync cannot clear `reached`.
            // A refused advance left `O` unchanged, so the test still reads
            // the pre-turn offset, which D5 keeps below `Q`.
            quantum_reached = self.platform.local_offset()? >= self.quantum;
            if quantum_reached {
                synced |= self.platform.commit_local_time(!synced)?;
            }
            // quantum F4: a debug halt of either form ends the turn in a sync,
            // so a debugger and its DMI work see parity time.
            if matches!(hart.outcome, StepOutcome::DebugHalted { .. }) {
                synced |= self.platform.commit_local_time(!synced)?;
            }
            // quantum F1: a marked turn ends with a sync, even when the flush
            // found `O` zero and this turn added nothing, so `C` = `L` and
            // `E` is re-anchored before the boundary returns.
            if self.platform.device_access_marked()? {
                synced |= self.platform.commit_local_time(!synced)?;
            }
            // quantum F6: a failed turn, including one that fails only this
            // D4 clock check, syncs the offset it knows, including known
            // delay, without touching the transport.
            if outcome_failed || clock_failure.is_some() {
                synced |= self.platform.commit_local_time(!synced)?;
            } else if single_step {
                // quantum F5: a single-step turn ends in a sync, so every
                // shared Machine control runs at a zero offset.
                synced |= self.platform.commit_local_time(!synced)?;
            }
            if wrapped {
                // quantum F10: the wrapped value presents as in a parity run,
                // so committed time takes the wrapped offset at turn end and
                // MTIP is never stale high.
                synced |= self.platform.commit_local_time(!synced)?;
            }
            if synced || (clock_failure.is_none() && advance != 0) {
                self.publish_platform_time()?;
            }
        }
        // quantum D9: charged ticks, the completed tick and no idle jump here.
        // A turn refused by the D4 clock check adds nothing beyond any
        // preserved host-elapsed fallback.
        #[cfg(test)]
        if clock_failure.is_none() {
            let mut ledger = self.ledger.get();
            ledger.charge_turn(delay.ticks, completed_turn);
            self.ledger.set(ledger);
        } else if fallback_ticks != 0 {
            let mut ledger = self.ledger.get();
            ledger.charge_turn(fallback_ticks, false);
            self.ledger.set(ledger);
        }
        // Apply deferred MMIO-triggered warm reset (`Software` or `Watchdog`)
        // after the originating turn's tick has been charged so post-reset
        // `mtime` starts at `0` while `virtual_time` retains the originating
        // turn's tick. Coincident poweroff/HTIF exit wins over any reset.
        if completed_turn && self.has_custom_devices {
            if let Some(kind) = self.platform.take_pending_warm_reset()? {
                let dominated = self.warm_reboot_on_syscon_reset
                    && events.iter().any(PlatformEvent::is_poweroff_or_htif_exit);
                if !dominated {
                    if self.quantum != 0 {
                        let _ = self.platform.commit_local_time(!synced)?;
                    }
                    self.platform.apply_warm_reset(kind)?;
                    self.handle_warm_reset(kind)?;
                }
            }
        }
        if let Some(error) = clock_failure {
            // Preserve a transport-failure diagnostic already produced
            // by this turn and append the clock failure, so the
            // original overshoot/maximum context is not lost.
            match &mut hart.outcome {
                StepOutcome::SimulatorFailure(existing) => {
                    existing.message.push_str("; clock advance also failed: ");
                    existing.message.push_str(&error.to_string());
                }
                _ => {
                    hart.outcome = StepOutcome::SimulatorFailure(crate::core::SimulatorFailure {
                        pc: self.harts[0].core.state().pc,
                        kind: crate::core::SimulatorFailureKind::Invariant,
                        message: format!("Platform time: {error}"),
                    });
                }
            }
        }
        let failure = match &hart.outcome {
            StepOutcome::SimulatorFailure(failure) => Some(failure.clone()),
            StepOutcome::DebugHalted { .. }
            | StepOutcome::InstructionRetired(_)
            | StepOutcome::InstructionInProgress(_)
            | StepOutcome::TrapEntered(_)
            | StepOutcome::Waiting => None,
        };
        let failed = failure.is_some();
        let tohost = (sample && !failed).then(|| self.sample());
        let receipt = lease.boundary(uncertain, failure)?;
        let (lifecycle, uncertain) = receipt.boundary_state()?;
        Ok(MachineTurn {
            hart_id: 0,
            hart,
            events,
            tohost,
            boundary: BoundaryFacts {
                single_step,
                lifecycle,
                uncertain,
                waiting,
                no_progress: idle_stop.0,
                deadline_stop: idle_stop.1,
                transport_delay_femtoseconds: self.platform.transport_delay_femtoseconds(),
                host_elapsed_femtoseconds: self.platform.transport_host_elapsed_femtoseconds(),
                quantum: self.quantum_facts(quantum_reached)?,
                ..BoundaryFacts::default()
            },
            #[cfg(feature = "capi")]
            wake_blocked,
            synthetic_terminal_boundary,
            _receipt: receipt,
        })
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

#[cfg(test)]
#[path = "aia_tests.rs"]
mod aia_tests;

#[cfg(test)]
#[path = "m10b_tests.rs"]
mod m10b_tests;
