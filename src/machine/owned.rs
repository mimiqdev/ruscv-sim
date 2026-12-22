//! Exclusive borrowing adapter for the compatibility facade. The actual installed
//! Hart is owned here, never copied or exposed as a core. Shared host admission,
//! composition, transition and last-owner quarantine remain the T2 mechanisms.
use super::*;
use std::io::Write;
use std::sync::Arc;

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SignalOperation {
    Poll,
    Clear,
    Signature,
}
#[cfg(test)]
type BeforeSignal = Arc<dyn Fn(SignalOperation) + Send + Sync>;
#[cfg(test)]
type SignalLockProbe = Arc<dyn Fn(SignalOperation, bool) + Send + Sync>;
#[cfg(test)]
#[derive(Default)]
struct SignalHooks {
    before: Option<BeforeSignal>,
    probe: Option<SignalLockProbe>,
    after_clear: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// What servicing a staged system bus access produced at a debug boundary.
#[derive(Default)]
struct SbaService {
    /// A failure the DM cannot express as `sberror` (contract D5).
    failure: Option<crate::core::SimulatorFailure>,
    /// The Machine cannot prove whether the transaction committed.
    uncertain: bool,
}

/// Completed fast-path batch bound to its live boundary admission receipt.
///
/// Keeping `_receipt` alive until `tohost` sampling and clearing finish
/// ensures concurrent `request_quiesce`/`try_drain` cannot observe zero
/// boundary work while a post-batch signal clear is still pending.
pub(crate) struct FastBatchTurn {
    pub(crate) outcome: crate::core::fast::FastBatchOutcome,
    _receipt: Option<Lease>,
}

pub(crate) struct OwnedMachine {
    control: Machine,
    installed: Option<Installed>,
    memory: SharedMemory,
    edited: bool,
    edit_reservation: Option<crate::isa::rv64a::lr_sc::ReservationSet>,
    /// Platform effects produced by debug work. Held until the next debug
    /// boundary so a reset cannot discard an effect committed before it.
    debug_events: Vec<PlatformEvent>,
    /// A simulator failure produced by debug work. Held the same way so a
    /// boundary reports it instead of blocking for DMI that cannot finish the
    /// affected work.
    debug_failure: Option<crate::core::SimulatorFailure>,
    #[cfg(test)]
    before_drain: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    signal_hooks: SignalHooks,
    #[cfg(test)]
    data_replaced: bool,
}
impl OwnedMachine {
    pub(crate) fn new(config: MachineConfig, image: Arc<LoadImage>) -> Result<Self, MachineError> {
        let control = Machine::new(config);
        control.install(image)?;
        let installed = control
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .take();
        let memory = control.memory()?;
        control.resume()?;
        Ok(Self {
            control,
            installed,
            memory,
            edited: false,
            edit_reservation: None,
            debug_events: Vec::new(),
            debug_failure: None,
            #[cfg(test)]
            before_drain: None,
            #[cfg(test)]
            signal_hooks: SignalHooks::default(),
            #[cfg(test)]
            data_replaced: false,
        })
    }
    /// Wraps a Machine returned by [`Machine::restore`] in the exclusive
    /// facade adapter, resuming it after construction (ADR-0007 §§5.4, 6).
    pub(crate) fn from_restored(control: Machine) -> Result<Self, MachineError> {
        let installed = control
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .take()
            .ok_or(MachineError::NoImage)?;
        let memory = control.memory()?;
        control.resume()?;
        Ok(Self {
            control,
            installed: Some(installed),
            memory,
            edited: false,
            edit_reservation: None,
            debug_events: Vec::new(),
            debug_failure: None,
            #[cfg(test)]
            before_drain: None,
            #[cfg(test)]
            signal_hooks: SignalHooks::default(),
            #[cfg(test)]
            data_replaced: false,
        })
    }

    /// Runs one Runner-owned §4.1 checkpoint request against the installed
    /// Machine, temporarily returning the exclusive domain to its shared
    /// control handle so `Machine::process_checkpoint_request` owns the
    /// quiesce/drain/eligibility transition.
    pub(crate) fn process_checkpoint_request<W: Write + ?Sized>(
        &mut self,
        request: &mut CheckpointRequest,
        writer: &mut W,
    ) -> Result<CheckpointProgress, MachineError> {
        let installed = self.installed.take().ok_or(MachineError::NoImage)?;
        *self
            .control
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)? = Some(installed);
        let result = self.control.process_checkpoint_request(request, writer);
        self.installed = self
            .control
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .take();
        result
    }

    fn domain(&self) -> &Installed {
        self.installed
            .as_ref()
            .expect("exclusive installed Machine")
    }
    fn domain_mut(&mut self) -> &mut Installed {
        self.installed
            .as_mut()
            .expect("exclusive installed Machine")
    }
    #[cfg(test)]
    pub(super) fn test_domain(&self) -> &Installed {
        self.domain()
    }
    #[cfg(test)]
    pub(super) fn test_domain_mut(&mut self) -> &mut Installed {
        self.domain_mut()
    }
    #[cfg(test)]
    pub(crate) fn test_advance_idle_jump(&mut self, delta: u64) -> Result<u64, MachineError> {
        self.domain_mut().platform.advance_idle_jump(delta)
    }
    #[cfg(test)]
    pub(crate) fn test_read_mtime(&mut self) -> Result<u64, MachineError> {
        self.domain_mut().platform.read_mtime()
    }
    #[cfg(test)]
    pub(crate) fn test_can_run_fast_batch(&self) -> bool {
        self.domain().harts[0].core.can_run_fast_batch()
    }
    pub(crate) fn state(&self) -> &CoreState {
        self.domain().harts[0].core.state()
    }
    #[cfg(test)]
    pub(crate) fn max_paging_mode(&self) -> crate::isa::MaxPagingMode {
        self.domain().harts[0].core.max_paging_mode()
    }
    #[cfg(test)]
    pub(crate) fn pmp_entries(&self) -> crate::isa::PmpEntries {
        self.domain().harts[0].core.pmp_entries()
    }
    #[cfg(test)]
    pub(crate) fn pointer_masking(&self) -> bool {
        self.domain().harts[0].core.pointer_masking()
    }
    #[cfg(test)]
    pub(crate) fn svinval(&self) -> bool {
        self.domain().harts[0].core.svinval()
    }
    #[cfg(test)]
    pub(crate) fn svnapot(&self) -> bool {
        self.domain().harts[0].core.svnapot()
    }
    #[cfg(test)]
    pub(crate) fn ssstateen(&self) -> bool {
        self.domain().harts[0].core.ssstateen()
    }
    #[cfg(test)]
    pub(crate) fn sscofpmf(&self) -> bool {
        self.domain().harts[0].core.sscofpmf()
    }
    #[cfg(test)]
    pub(crate) fn hypervisor(&self) -> bool {
        self.domain().harts[0].core.hypervisor()
    }
    pub(crate) fn read_csr(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        self.domain().harts[0].core.read_csr(addr)
    }
    pub(crate) fn read_csr_as_machine(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        self.domain().harts[0].core.read_csr_as_machine(addr)
    }
    pub(crate) fn write_csr(&mut self, addr: u16, value: u64) -> Result<(), crate::csr::CsrError> {
        self.quiesce()
            .expect("cannot edit failed/undrained Machine state");
        let res = self.domain_mut().harts[0].core.write_csr(addr, value);
        let _ = self.admit();
        res
    }
    pub(crate) fn ext_states(&self) -> &[Box<dyn crate::ext::ExtensionState>] {
        self.domain().harts[0].core.ext_states()
    }
    pub(crate) fn ext_state(&self, index: usize) -> &dyn crate::ext::ExtensionState {
        self.domain().harts[0].core.ext_state(index)
    }
    pub(crate) fn memory(&self) -> &SharedMemory {
        &self.memory
    }
    pub(crate) fn image(&self) -> &LoadImage {
        &self.domain().image
    }
    /// nb D4/D5: exact total host elapsed time the RAM slot's counted
    /// transactions of this generation reported.
    ///
    /// A C host reads it before and after a grant to report that grant's `W`.
    /// It is zero on the native route, for a target that lets no host time
    /// pass, and for debug work, whose time is validated but neither charged
    /// nor totalled.
    #[cfg(any(test, feature = "capi"))]
    pub(crate) fn transport_host_elapsed_femtoseconds(&self) -> u64 {
        self.domain().platform.transport_host_elapsed_femtoseconds()
    }
    /// True if any counted suspending transaction reported nonzero host elapsed
    /// time that overflowed u64 accounting totals.
    #[cfg(feature = "capi")]
    pub(crate) fn transport_host_elapsed_overflowed(&self) -> bool {
        self.domain().platform.transport_host_elapsed_overflowed()
    }
    /// delay D4: exact total charged guest-turn delay this generation accepted.
    ///
    /// It is the RAM slot's one ledger, so a guest-RAM response and a
    /// Hart device response enter it through the same accounting.  It is zero
    /// on the native route and for a run that annotates no delay.
    #[cfg(test)]
    pub(crate) fn transport_delay_femtoseconds(&self) -> u64 {
        self.domain().platform.transport_delay_femtoseconds()
    }
    pub(crate) fn set_verbose(&mut self, verbose: bool) {
        self.domain_mut().harts[0].core.set_verbose(verbose);
    }
    pub(crate) fn write_dcsr(&mut self, value: u64) -> u64 {
        assert!(
            !self.control.inner.config.has_replay_mode(),
            "write_dcsr is disallowed while --record-inputs or --replay-inputs is active"
        );
        self.domain_mut().harts[0].core.write_dcsr(value)
    }
    pub(crate) fn dcsr(&self) -> u64 {
        self.domain().harts[0].core.dcsr()
    }
    pub(crate) fn dpc(&self) -> u64 {
        self.domain().harts[0].core.dpc()
    }
    /// Virtual-time deadline for an idle jump (dev-plan D8 grant horizon).
    #[cfg(any(test, feature = "capi"))]
    pub(crate) fn set_virtual_deadline(&mut self, deadline: Option<u64>) {
        self.domain_mut().virtual_deadline = deadline;
    }
    pub(crate) fn select_signal(&mut self, address: u64) {
        if self.control.status().is_ok_and(|status| !status.uncertain) {
            let platform_kind = self.control.inner.config.platform;
            let domain = self.domain_mut();
            domain.platform.selected_tohost = address;
            let base = domain.platform.ram_base();
            let ram_size = domain.platform.ram_size();
            let offset = match platform_kind {
                PlatformKind::Native => address.checked_sub(base),
                PlatformKind::Flat => Some(address),
            }
            .filter(|off| crate::memory::contains_range(0, ram_size, *off, 8));
            domain.platform.ram_tohost_offset = offset;
            domain.harts[0]
                .core
                .set_ram_tohost_window(offset.map(|off| base + off));
        }
    }

    /// Control edits explicitly fence and finish already admitted host work.
    /// The actual borrowed state is retained, not a facade snapshot. The next
    /// facade operation reopens ordinary admission after the borrow has ended.
    pub(crate) fn state_mut(&mut self) -> &mut CoreState {
        self.quiesce()
            .expect("cannot edit failed/undrained Machine state");
        if !self.edited {
            self.edit_reservation = self.state().reservation.clone();
        }
        self.edited = true;
        self.domain_mut().harts[0].core.state_mut()
    }
    pub(crate) fn admit(&self) -> Result<(), MachineError> {
        self.control.resume()
    }
    pub(crate) fn step(&mut self, observe: bool) -> Result<MachineTurn, MachineError> {
        self.step_request(observe, true, false)
    }

    pub(crate) fn enable_fast_stats(&mut self) {
        self.domain_mut().harts[0].core.enable_fast_stats();
    }

    #[inline]
    pub(crate) fn has_fast_stats(&self) -> bool {
        self.domain().harts[0].core.has_fast_stats()
    }

    #[inline]
    pub(crate) fn fast_stats_mut(&mut self) -> Option<&mut crate::core::fast_stats::FastPathStats> {
        self.domain_mut().harts[0].core.fast_stats_mut()
    }

    pub(crate) fn take_fast_stats(
        &mut self,
    ) -> Option<Box<crate::core::fast_stats::FastPathStats>> {
        self.domain_mut().harts[0].core.take_fast_stats()
    }

    /// Batched native-RAM fast execution for observation-off, debugger-free
    /// runs. Admits one Hart lease across the batch and returns a receipt-
    /// bearing [`FastBatchTurn`] that keeps boundary work live until the
    /// caller finishes post-batch signal handling and drops it.
    pub(crate) fn run_fast_batch(
        &mut self,
        max_steps: u64,
        tohost_pa: u64,
    ) -> Result<FastBatchTurn, MachineError> {
        let zero = FastBatchTurn {
            outcome: crate::core::fast::FastBatchOutcome::ZERO,
            _receipt: None,
        };
        if self.edited || max_steps == 0 || !self.domain().fast_batch_configured() {
            if self.has_fast_stats() {
                if !self.edited
                    && max_steps > 0
                    && !self.domain().harts[0].core.can_run_fast_batch()
                {
                    let _ = self.domain_mut().harts[0]
                        .core
                        .classify_admission_reject_reason();
                } else if let Some(s) = self.fast_stats_mut() {
                    s.record_admission_reject(
                        crate::core::fast_stats::AdmissionRejectReason::UnresolvedOrWfiOrOther,
                    );
                }
            }
            return Ok(zero);
        }
        #[cfg(test)]
        if self.data_replaced
            || self.before_drain.is_some()
            || self.signal_hooks.before.is_some()
            || self.signal_hooks.probe.is_some()
            || self.signal_hooks.after_clear.is_some()
        {
            return Ok(zero);
        }
        self.admit()?;
        let inner = Arc::clone(&self.control.inner);
        let _instruction = super::debug_hub::InInstruction::enter(&inner.debug.in_instruction);
        let lease = Lease::hart(&self.control.inner.gate)?;
        let outcome = self.domain_mut().run_fast_batch(max_steps, tohost_pa)?;
        let receipt = lease.boundary(false, None)?;
        Ok(FastBatchTurn {
            outcome,
            _receipt: (outcome.executed > 0).then_some(receipt),
        })
    }

    /// Reads and clears a RAM `tohost` exit signal while the fast batch's
    /// boundary receipt is held, retaining any decoded exit code even if
    /// clearing reports a failure.
    pub(crate) fn read_and_clear_tohost_if_exit(
        &self,
        _turn: &FastBatchTurn,
        address: u64,
        verbose: bool,
    ) -> (Option<u32>, Option<MemoryError>) {
        let value = match self
            .signal_memory()
            .lock()
            .map_err(|_| MemoryError::Backend("poisoned Platform".into()))
            .and_then(|mem| mem.read_dword(address))
        {
            Ok(v) => v,
            Err(err) => return (None, Some(err)),
        };
        crate::platform::take_ram_exit(value, || {
            let mut memory = self
                .domain()
                .platform
                .typed
                .lock()
                .map_err(|_| MemoryError::Backend("poisoned Platform".into()))?;
            let mut first_error = None;
            for i in 0..8 {
                let res = address
                    .checked_add(i)
                    .ok_or(MemoryError::InvalidAddress(address))
                    .and_then(|addr| memory.write_byte(addr, 0));
                if let Err(err) = res {
                    if verbose {
                        eprintln!("[WARN] Failed to clear tohost byte {}: {}", i, err);
                    }
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
            match first_error {
                Some(err) => Err(err),
                None => Ok(()),
            }
        })
    }
    pub(crate) fn step_request(
        &mut self,
        observe: bool,
        single_step: bool,
        last_slot: bool,
    ) -> Result<MachineTurn, MachineError> {
        self.admit()?;
        let inner = Arc::clone(&self.control.inner);
        let _instruction = super::debug_hub::InInstruction::enter(&inner.debug.in_instruction);
        if self.edited {
            // Borrowed compatibility edits may retain the current reservation,
            // but cannot introduce an opaque LR snapshot from another domain.
            if self.state().reservation != self.edit_reservation {
                if let Some(prev) = self.edit_reservation.take() {
                    self.domain_mut().harts[0]
                        .core
                        .release_ram_reservation(&prev);
                }
                self.domain_mut().harts[0].core.clear_reservation();
            }
            self.edited = false;
            self.edit_reservation = None;
        }
        let lease = Lease::hart(&self.control.inner.gate)?;
        // Native Runner requests the selected signal lazily after callback facts.
        let mut turn = self.domain_mut().turn(lease, observe, false, single_step)?;
        if matches!(&turn.hart.outcome, StepOutcome::SimulatorFailure(failure)
            if failure.kind == crate::core::SimulatorFailureKind::UnsupportedLegalInstruction
                && !turn.boundary.uncertain)
        {
            // Legacy facade permits host correction and a NEW run/step request
            // after an unsupported legal operation. It has no uncertain physical
            // completion, and is still a failed slot with no observation/exit.
            // Never apply this compatibility rule to transport/host failures.
            lock(&self.control.inner.gate)?.failed = false;
        }
        turn.boundary.single_step = single_step;
        turn.boundary.budget_exhausted =
            last_slot && !matches!(turn.hart.outcome, StepOutcome::SimulatorFailure(_));
        if last_slot {
            // quantum F7: a run's last slot syncs before the facts are reported,
            // so the `--max-cycles` boundary carries `C` = `L`.
            self.commit_local_time(true)?;
            self.refresh_quantum_syncs(&mut turn)?;
        }
        Ok(turn)
    }

    /// quantum D3: commit this boundary's local offset through the bus lock
    /// alone, without the Hart CSR republish. Every forced sync outside
    /// `Installed::turn` shares it (quantum F2, F4, F7, F8).
    pub(crate) fn commit_local_time(&self, count: bool) -> Result<bool, MachineError> {
        self.domain().platform.commit_local_time(count)
    }

    /// quantum D10: refresh `syncs` of a boundary `Installed::turn` already
    /// built, keeping `reached`. The `last_slot` sync and the F2 sync run after
    /// the boundary was built, so each refreshes it from `control_boundary`.
    fn refresh_quantum_syncs(&self, turn: &mut MachineTurn) -> Result<(), MachineError> {
        let Some(syncs) = self
            .control_boundary(false)?
            .quantum
            .map(|facts| facts.syncs)
        else {
            return Ok(());
        };
        if let Some(facts) = &mut turn.boundary.quantum {
            facts.syncs = syncs;
        }
        Ok(())
    }

    /// quantum F2: sync after a RAM-resident `tohost` sample, before the Runner
    /// decodes it. A zero poll is not a sync. The sample itself is RAM and does
    /// not depend on time, so it is read first; a non-zero value then makes the
    /// boundary's sync count and refreshes it (quantum D10).
    pub(crate) fn sync_after_tohost(&mut self, turn: &mut MachineTurn) -> Result<(), MachineError> {
        let non_zero = matches!(turn.tohost.as_ref().map(|sample| &sample.value), Some(Ok(value)) if *value != 0);
        if !non_zero {
            return Ok(());
        }
        self.commit_local_time(true)?;
        self.refresh_quantum_syncs(turn)
    }
    pub(crate) fn control_boundary(
        &self,
        budget_exhausted: bool,
    ) -> Result<BoundaryFacts, MachineError> {
        let status = self.control.status()?;
        Ok(BoundaryFacts {
            budget_exhausted,
            lifecycle: status.lifecycle,
            uncertain: status.uncertain,
            transport_delay_femtoseconds: self.domain().platform.transport_delay_femtoseconds(),
            host_elapsed_femtoseconds: self.domain().platform.transport_host_elapsed_femtoseconds(),
            // quantum D10: a control boundary starts no turn, so its
            // threshold result is false.
            quantum: self.quantum_facts(false)?,
            ..BoundaryFacts::default()
        })
    }
    /// quantum D10: this boundary's quantum facts for the installed domain,
    /// present only when a quantum is selected.  `reached` is the D5 threshold
    /// result; a control or result boundary reports false.  A poisoned bus is
    /// `MachineError::Poisoned`, as `D3` names it.
    pub(crate) fn quantum_facts(
        &self,
        reached: bool,
    ) -> Result<Option<QuantumFacts>, MachineError> {
        let quantum = self.control.inner.config.quantum;
        if quantum == 0 {
            return Ok(None);
        }
        Ok(Some(QuantumFacts {
            ticks: quantum,
            interrupt_latency_bound_ticks: interrupt_latency_bound_ticks(
                quantum,
                self.domain()
                    .platform
                    .turn_completion_bound_ticks()
                    .unwrap_or(0),
            ),
            reduced_accuracy: quantum >= 2,
            syncs: self.domain().platform.quantum_syncs()?,
            reached,
        }))
    }
    #[cfg(test)]
    pub(crate) fn test_data(&self) -> crate::core::SharedDataAccess {
        self.domain().platform.data.clone()
    }
    #[cfg(test)]
    pub(super) fn test_sba_access(
        &self,
        request: crate::dm::SbaRequest,
    ) -> Result<u64, super::inbound::SbaAccessError> {
        self.domain().platform.sba_access(request)
    }
    #[cfg(test)]
    pub(super) fn test_before_sba(&mut self, hook: Arc<dyn Fn() + Send + Sync>) {
        self.domain_mut().platform.inbound.set_before(hook);
    }
    #[cfg(test)]
    pub(super) fn test_replace_inbound(&mut self, port: crate::core::SharedPhysicalAccess) {
        self.domain_mut().platform.inbound = super::inbound::InboundPort::new(port);
    }
    #[cfg(test)]
    pub(super) fn test_replace_platform_data(&mut self, data: crate::core::SharedDataAccess) {
        self.data_replaced = true;
        self.domain_mut().platform.data = data;
    }
    #[cfg(test)]
    pub(crate) fn test_control(&self) -> Machine {
        self.control.clone()
    }
    #[cfg(test)]
    pub(super) fn test_with_installed_in_control<R>(&mut self, f: impl FnOnce(&Machine) -> R) -> R {
        let installed = self.installed.take().expect("exclusive installed Machine");
        *self
            .control
            .inner
            .installed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(installed);
        let result = f(&self.control);
        self.installed = self
            .control
            .inner
            .installed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        result
    }
    #[cfg(test)]
    pub(crate) fn test_before_drain(&mut self, hook: Arc<dyn Fn() + Send + Sync>) {
        self.before_drain = Some(hook);
    }
    #[cfg(test)]
    pub(crate) fn test_replace_data(&mut self, data: crate::core::SharedDataAccess) {
        self.data_replaced = true;
        let fetch = self.domain().platform.fetch.clone();
        self.domain_mut().harts[0]
            .core
            .set_physical_access(fetch, data);
    }
    #[cfg(test)]
    pub(crate) fn test_software_tlb_enabled(&self) -> bool {
        self.domain().harts[0].core.software_tlb_enabled()
    }
    #[cfg(test)]
    pub(crate) fn test_software_tlb_stats(&self) -> Option<crate::core::SoftwareTlbStats> {
        self.domain().harts[0].core.software_tlb_stats()
    }

    #[cfg(test)]
    pub(crate) fn test_native_ram(
        &self,
    ) -> Option<Arc<std::sync::Mutex<crate::memory::SimpleMemory>>> {
        self.domain().platform.native_ram()
    }
    #[cfg(test)]
    pub(crate) fn test_before_turn(&mut self, hook: Arc<dyn Fn() + Send + Sync>) {
        self.domain_mut().before_turn = Some(hook);
    }
    #[cfg(test)]
    pub(crate) fn test_settle_wait(&mut self) -> WaitSettlement {
        self.domain_mut().settle_wait()
    }
    #[cfg(test)]
    pub(crate) fn test_before_host(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        let view = self.control.host_view().unwrap();
        *view.writer.before_lock.lock().unwrap() = Some(hook);
    }
    #[cfg(test)]
    pub(crate) fn test_signal_hooks(
        &mut self,
        before: BeforeSignal,
        probe: SignalLockProbe,
        after_clear: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.signal_hooks = SignalHooks {
            before: Some(before),
            probe: Some(probe),
            after_clear: Some(after_clear),
        };
    }
    #[cfg(test)]
    fn probe_signal_lock(&self, operation: SignalOperation, memory: &SharedMemory) {
        if let Some(before) = &self.signal_hooks.before {
            before(operation);
        }
        if let Some(probe) = &self.signal_hooks.probe {
            // Probe only the actual selected mutex, dropping any acquired guard
            // before the normal blocking acquisition. Never used as drain proof.
            let contended = matches!(memory.try_lock(), Err(std::sync::TryLockError::WouldBlock));
            probe(operation, contended);
        }
    }
    pub(crate) fn failure(&self) -> Option<crate::core::SimulatorFailure> {
        self.control
            .status()
            .ok()
            .and_then(|status| status.last_failure)
    }
    fn signal_memory(&self) -> &SharedMemory {
        match self.control.inner.config.platform {
            // Preserve the flat facade's public clone-guard serialization.
            PlatformKind::Flat => &self.memory,
            // Native bus/device callbacks retain their independent RAM writers.
            PlatformKind::Native => &self.domain().platform.typed,
        }
    }
    pub(crate) fn observe_tohost(&self, turn: &mut MachineTurn, address: u64) {
        let signal_memory = self.signal_memory();
        #[cfg(test)]
        self.probe_signal_lock(SignalOperation::Poll, signal_memory);
        turn.tohost = Some(TohostSample {
            address,
            value: signal_memory
                .lock()
                .map_err(|_| MemoryError::Backend("poisoned Platform".into()))
                .and_then(|memory| memory.read_dword(address)),
        });
    }
    /// Decode belongs to Runner; accepted post-boundary clearing stays within
    /// the receipt and the same Platform/version domain. Retain byte-clear policy.
    /// Flat acquires the public capability before RAM, with no admission gate
    /// held. Write through the owned storage beneath that guard, not HostMemory:
    /// this already accepted receipt may finish even after quiesce stops new work.
    pub(crate) fn clear_signal(
        &self,
        _turn: &MachineTurn,
        address: u64,
        verbose: bool,
    ) -> Result<(), MemoryError> {
        let signal_memory = self.signal_memory();
        #[cfg(test)]
        self.probe_signal_lock(SignalOperation::Clear, signal_memory);
        let result = (|| -> Result<(), MemoryError> {
            let _serialization =
                if self.control.inner.config.platform == PlatformKind::Flat {
                    Some(signal_memory.lock().map_err(|_| {
                        MemoryError::Backend("poisoned host memory capability".into())
                    })?)
                } else {
                    None
                };
            let mut memory = self
                .domain()
                .platform
                .typed
                .lock()
                .map_err(|_| MemoryError::Backend("poisoned Platform".into()))?;
            let mut first_error = None;
            for i in 0..8 {
                let result = address
                    .checked_add(i)
                    .ok_or(MemoryError::InvalidAddress(address))
                    .and_then(|address| memory.write_byte(address, 0));
                if let Err(error) = result {
                    if verbose {
                        eprintln!("[WARN] Failed to clear tohost byte {}: {}", i, error);
                    }
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
            match first_error {
                Some(error) => Err(error),
                None => Ok(()),
            }
        })();
        if let Err(error) = &result {
            if verbose {
                eprintln!("[WARN] Failed to clear tohost: {error}");
            }
        }
        #[cfg(test)]
        if let Some(after_clear) = &self.signal_hooks.after_clear {
            after_clear();
        }
        result
    }
    pub(crate) fn signature(&self) -> Option<Result<Vec<u8>, String>> {
        let info = self.image().signature()?;
        if info.size == 0 {
            return Some(Ok(Vec::new()));
        }
        #[cfg(test)]
        self.probe_signal_lock(SignalOperation::Signature, self.signal_memory());
        // A flat clone can retain its guard between individually admitted writes.
        // Acquire that guard BEFORE the admission gate: the holder must remain
        // able to admit and finish its remaining writes while extraction waits.
        let _serialization = if self.control.inner.config.platform == PlatformKind::Flat {
            Some(match self.memory.lock() {
                Ok(memory) => memory,
                Err(_) => return Some(Err("poisoned host memory capability".into())),
            })
        } else {
            None
        };
        // Keep the existing coherent-inspection checks as well: raw admitted
        // owner writers need not hold the facade mutex. No drain is inferred,
        // and ordinary resumable admission is not disabled by artifact assembly.
        let mut admission = match lock(&self.control.inner.gate) {
            Ok(state) => state,
            Err(error) => return Some(Err(error.to_string())),
        };
        loop {
            if admission.uncertain {
                return Some(Err(MachineError::UnknownCompletion.to_string()));
            }
            if admission.work.hart != 0 || admission.work.boundary != 0 {
                return Some(Err(MachineError::Busy.to_string()));
            }
            if admission.work.host == 0 {
                break;
            }
            admission = match self.control.inner.work_changed.wait(admission) {
                Ok(state) => state,
                Err(_) => return Some(Err(MachineError::Poisoned.to_string())),
            };
        }
        if self.memory.is_poisoned() {
            return Some(Err("poisoned host memory capability".into()));
        }
        self.domain().platform.signature(self.image())
    }
    pub(crate) fn quiesce(&self) -> Result<DrainReport, MachineError> {
        self.control.request_quiesce()?;
        #[cfg(test)]
        if let Some(hook) = &self.before_drain {
            hook();
        }
        let mut state = lock(&self.control.inner.gate)?;
        loop {
            if state.uncertain {
                return Err(MachineError::UnknownCompletion);
            }
            if state.work.hart != 0 || state.work.boundary != 0 {
                return Err(MachineError::Busy);
            }
            if state.work.host == 0 {
                break;
            }
            state = self
                .control
                .inner
                .work_changed
                .wait(state)
                .map_err(|_| MachineError::Poisoned)?;
        }
        // The SAME drain checks and causal facts as the shared owner, not a
        // mutex-only acknowledgment or an empty-controller stand-in.
        acknowledge_drain(&mut state, self.installed.as_ref())
    }
    pub(crate) fn install(&mut self, image: Arc<LoadImage>) -> Result<(), MachineError> {
        self.install_inner(image, false)
    }
    fn install_inner(
        &mut self,
        image: Arc<LoadImage>,
        preserve_fast_stats: bool,
    ) -> Result<(), MachineError> {
        // Validate/build before closing current admission: bad input must retain
        // the complete current association and ordinary writable behavior.
        if self.control.status()?.uncertain {
            return Err(MachineError::UnknownCompletion);
        }
        let candidate = Installed::build(&self.control.inner.config, image)?;
        self.quiesce()?;
        let saved_stats = if preserve_fast_stats {
            self.installed
                .as_mut()
                .and_then(|d| d.harts[0].core.take_fast_stats_for_reset())
        } else {
            None
        };
        let published = {
            let mut admission = lock(&self.control.inner.gate)?;
            self.control.publish(&mut admission, candidate, false)
        };
        if let Err(err) = published {
            if let (Some(stats), Some(domain)) = (saved_stats, self.installed.as_mut()) {
                domain.harts[0].core.restore_fast_stats_after_reset(stats);
            }
            return Err(err);
        }
        let mut installed = self
            .control
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .take();
        if let (Some(stats), Some(domain)) = (saved_stats, installed.as_mut()) {
            domain.harts[0].core.restore_fast_stats_after_reset(stats);
        }
        self.installed = installed;
        // Held debug effects belong to the replaced generation. A reset
        // inside a debug boundary retains them; an explicit new image does not.
        self.debug_events.clear();
        self.debug_failure = None;
        self.memory = self.control.memory()?;
        self.edited = false;
        self.edit_reservation = None;
        self.control.resume()
    }
    pub(crate) fn fresh_reset(&mut self) -> Result<(), MachineError> {
        let image = self.domain().image.clone();
        self.install_inner(image, true)
    }

    /// The Machine owns the Debug Module. A later [`Machine::fresh_reset`]
    /// reloads the hart and leaves this module in place.
    pub(crate) fn attach_debugger(&mut self) -> DebugPort {
        assert!(
            !self.control.inner.config.has_replay_mode(),
            "attach_debugger is disallowed while --record-inputs or --replay-inputs is active"
        );
        self.control.inner.debug.attach();
        DebugPort {
            inner: Arc::clone(&self.control.inner),
        }
    }

    pub(crate) fn is_replaying(&self) -> bool {
        self.control.inner.config.replay_inputs.is_some()
    }

    pub(crate) fn debugger_attached(&self) -> bool {
        self.control.inner.debug.attached()
    }

    /// `--halted`. The next Hart boundary enters Debug Mode before fetch.
    pub(crate) fn request_halt(&mut self) -> Result<(), MachineError> {
        if self.control.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "--halted / request_halt is disallowed while --record-inputs or --replay-inputs is active"
                    .into(),
            ));
        }
        let hub = Arc::clone(&self.control.inner);
        let slot = &mut self.domain_mut().harts[0];
        hub.debug
            .dm
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .set_haltreq(&mut slot.core, true);
        slot.dm_haltreq = true;
        Ok(())
    }

    pub(crate) fn arm_debug_session(&self) -> DebugSessionGuard {
        self.control.inner.debug.open_session();
        DebugSessionGuard {
            inner: Arc::clone(&self.control.inner),
        }
    }

    pub(crate) fn publish_completed_turns(&self, turns: u64) {
        self.control.inner.debug.publish_turns(turns);
    }

    /// Returns `true` when the runner must block for DMI traffic instead of
    /// advancing guest execution or time (ADR-0006 §§3.2.2 & 3.3.3).
    ///
    /// - `ndmreset` always blocks.
    /// - Pending DM abstract/progbuf command or SBA work never blocks.
    /// - If any hart is runnable, other harts continue executing.
    /// - If zero harts are runnable, at least one is `DebugHalted`, and at
    ///   least one is `WfiWaiting`, block only when no strictly future event
    ///   (or due custom device) exists to advance shared time.
    /// - If zero harts are runnable and all non-`Parked` harts are
    ///   `DebugHalted`, `dcsr.stoptime == 1` freezes time and blocks.
    pub(crate) fn debug_blocked(&self) -> bool {
        let (ndmreset, dm_busy) = self
            .control
            .inner
            .debug
            .dm
            .lock()
            .map(|dm| (dm.ndmreset(), dm.busy() || dm.has_pending_sba()))
            .unwrap_or((true, false));
        if ndmreset {
            return true;
        }
        if dm_busy {
            return false;
        }
        let domain = self.domain();
        let (any_runnable, any_wfi, any_debug) = domain.count_non_runnable_state();
        if any_runnable || !any_debug {
            return false;
        }
        if !any_wfi {
            return true;
        }
        if domain.consecutive_idle_jumps_without_turn >= domain.max_consecutive_idle_jumps.get() {
            return true;
        }
        let Ok(mtime) = domain.platform.read_mtime() else {
            return true;
        };
        let Ok(now_tick) = domain.platform.read_virtual_time() else {
            return true;
        };
        if domain.has_custom_devices
            && domain
                .platform
                .next_device_deadline()
                .ok()
                .flatten()
                .is_some_and(|d| d <= now_tick)
        {
            return false;
        }
        if domain.num_harts > 1 {
            domain.next_event_tick_smp(now_tick, mtime).is_none()
        } else {
            true
        }
    }

    /// Apply queued DMI transactions. A transaction posted during an
    /// instruction stays queued: this returns without applying it.
    /// `block` waits for the next command while the hart is halted, held in
    /// `ndmreset`, or parked by the caller.
    ///
    /// Platform effects and a simulator failure that belong to this debug
    /// boundary are returned here. Debug work has no guest turn, so they are
    /// not attached to a later instruction.
    pub(crate) fn debug_boundary(&mut self, block: bool) -> Result<DebugBoundary, MachineError> {
        if self.control.inner.debug.in_instruction() {
            return Ok(DebugBoundary::default());
        }
        loop {
            if self.control.inner.debug.closed() {
                return Err(MachineError::Debug(
                    "debug run ended before the transaction was admitted".into(),
                ));
            }
            let batch = self.drain_debug_queue()?;
            if batch.is_empty() {
                // A started command advances without socket input. The caller
                // re-enters here between grants, so DMI is serviced first at
                // the next boundary.
                if self.debug_command_busy()? {
                    return self.advance_debug_command();
                }
                // An idle transport still makes progress on a system bus
                // access the DM already staged: it is admissible debug work,
                // not a reason to wait or to end the run.
                self.service_pending_sba()?;
                if self.has_debug_facts() {
                    return Ok(self.take_debug_boundary());
                }
                if !block {
                    return Ok(DebugBoundary::default());
                }
                self.wait_for_debug_queue()?;
                continue;
            }
            for call in batch {
                let result = self.apply_dmi(call.addr, call.write);
                let _ = call.reply.send(result);
            }
            // Return collected effects instead of waiting again: a terminal
            // debugger effect must reach the Runner at this boundary.
            if self.has_debug_facts() || !block || !self.debug_blocked() {
                return Ok(self.take_debug_boundary());
            }
        }
    }

    fn drain_debug_queue(&self) -> Result<Vec<super::debug_hub::DmiCall>, MachineError> {
        let mut queue = self
            .control
            .inner
            .debug
            .queue()
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        Ok(queue.drain(..).collect())
    }

    /// Wait for the next queued transaction. The queue predicate is rechecked
    /// under the mutex, so a post or close that lands between an empty drain
    /// and this wait is not lost.
    fn wait_for_debug_queue(&self) -> Result<(), MachineError> {
        let debug = &self.control.inner.debug;
        let mut queue = debug.queue().lock().map_err(|_| MachineError::Poisoned)?;
        while queue.is_empty() && !debug.closed() {
            queue = debug
                .wake()
                .wait(queue)
                .map_err(|_| MachineError::Poisoned)?;
        }
        Ok(())
    }

    pub(crate) fn debug_command_busy(&self) -> Result<bool, MachineError> {
        Ok(self
            .control
            .inner
            .debug
            .dm
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .busy())
    }

    /// Run one program-buffer grant of the active command.
    ///
    /// The DM lock selects the opcode and records the result; it is released
    /// while the Hart executes the word and reaches any physical target. A
    /// Machine that cannot admit a Hart turn (quiesce, reset, failure, unknown
    /// completion) ends the command instead of running another word. Platform
    /// effects and a simulator failure from this word are returned at this
    /// boundary.
    pub(crate) fn advance_debug_command(&mut self) -> Result<DebugBoundary, MachineError> {
        let hub = Arc::clone(&self.control.inner);
        let Ok(lease) = Lease::hart(&hub.gate) else {
            let mut dm = hub.debug.dm.lock().map_err(|_| MachineError::Poisoned)?;
            dm.abort_command();
            // The refused grant also rejects staged-but-ungranted system bus
            // work: a Machine that admits no Hart turn grants no access.
            dm.reject_pending_sba();
            return Ok(DebugBoundary::default());
        };
        let (target_hart, word) = {
            let mut dm = hub.debug.dm.lock().map_err(|_| MachineError::Poisoned)?;
            let installed = self
                .installed
                .as_ref()
                .expect("exclusive installed Machine");
            let parked_mask = installed.parked_mask();
            let harts: Vec<_> = installed.harts.iter().collect();
            let _ = harts;
            let target = dm.exec_hart().unwrap_or(0) as usize;
            let word = {
                // Borrow cores as a temporary lookup: `next_word_harts` only reads.
                if let Some(slot) = installed.harts.get(target) {
                    if slot.lifecycle == HartLifecycle::Parked || dm.ndmreset() {
                        dm.abort_command();
                        None
                    } else {
                        dm.next_word(&slot.core)
                    }
                } else {
                    dm.abort_command();
                    None
                }
            };
            let _ = parked_mask;
            (target, word)
        };
        let Some(word) = word else {
            lease.boundary(false, None)?;
            return Ok(DebugBoundary::default());
        };
        // quantum F4: a busy program-buffer command is pending debug work, so
        // it starts at `O` = 0 and `sample_debug_inputs` writes parity time.
        self.commit_local_time(true)?;
        self.sample_debug_inputs()?;
        let (outcome, failure, uncertain) = {
            let core = &mut self
                .installed
                .as_mut()
                .expect("exclusive installed Machine")
                .harts[target_hart]
                .core;
            let outcome = core.debug_execute(word);
            let failure = match &outcome {
                crate::core::DebugExecOutcome::Failure(failure) => Some(failure.clone()),
                _ => None,
            };
            (
                outcome,
                failure,
                core.unresolved_physical_access().is_some(),
            )
        };
        self.domain_mut().transfer_deposits();
        hub.debug
            .dm
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .complete_grant(outcome);
        // The grant may have been the command's last, so a staged system bus
        // access is serviced here instead of waiting for further DMI — unless
        // this grant already failed or cannot be proven complete: a failing
        // boundary admits no further deterministic work, so the request waits
        // out the recorded failure.
        let sba = if failure.is_none() && !uncertain {
            self.service_sba()?
        } else {
            SbaService::default()
        };
        self.capture_debug_events()?;
        let failure = sba.failure.or(failure);
        lease.boundary(uncertain || sba.uncertain, failure.clone())?;
        Ok(DebugBoundary {
            events: std::mem::take(&mut self.debug_events),
            failure,
        })
    }

    /// Service one staged system bus access at this coherent boundary.
    ///
    /// The request is taken under the DM lock, the target access runs without
    /// it, and the result is recorded under a second acquisition. Contract §3
    /// forbids holding a DM lock across a target access.
    ///
    /// The Machine grants no access while it is quiesced, while a previous
    /// boundary recorded a failure, or while completion is unresolved: a
    /// quarantined Machine admits no new deterministic work (ADR-0004 §12.2).
    /// A refused request stays pending until the debugger clears it with a
    /// DM reset. An active abstract command or program-buffer execution is
    /// not disturbed: while `abstractcs.busy` the staged request stays
    /// pending and is serviced after the command's last grant.
    fn service_sba(&mut self) -> Result<SbaService, MachineError> {
        let status = self.control.status()?;
        if status.uncertain || status.failed || status.lifecycle != Lifecycle::Running {
            return Ok(SbaService::default());
        }
        let hub = Arc::clone(&self.control.inner);
        let request = {
            let mut dm = hub.debug.dm.lock().map_err(|_| MachineError::Poisoned)?;
            if dm.busy() {
                return Ok(SbaService::default());
            }
            dm.next_sba_request()
        };
        let Some(request) = request else {
            return Ok(SbaService::default());
        };
        // quantum F4: staged system bus work is pending debug work, so it runs
        // at `O` = 0 and observes parity time.
        self.commit_local_time(true)?;
        // The DM lock is released above; only the Platform's target is reached.
        let result = self.domain().platform.sba_access(request);
        self.domain_mut().transfer_deposits();
        let mut dm = hub.debug.dm.lock().map_err(|_| MachineError::Poisoned)?;
        match result {
            Ok(value) => {
                dm.complete_sba_access(Ok(value));
                Ok(SbaService::default())
            }
            // A target refusal is `sberror`: sticky in the DM, and a debugger
            // retries after W1C.
            Err(super::inbound::SbaAccessError::Target(fault)) => {
                dm.complete_sba_access(Err(fault));
                Ok(SbaService::default())
            }
            // The Debug specification has no non-guest `sberror` for a host or
            // protocol failure, and contract D5 forbids inventing one. The
            // request keeps `sbbusy` set and the Machine keeps its own failure
            // classification.
            Err(super::inbound::SbaAccessError::Simulator(message)) => Ok(SbaService {
                failure: Some(self.sba_failure(message)),
                uncertain: false,
            }),
            // Unknown completion is the non-resumable quarantine of ADR-0002
            // §4: no completion is recorded and no error is fabricated.
            Err(super::inbound::SbaAccessError::UnknownCompletion(message)) => Ok(SbaService {
                failure: Some(self.sba_failure(message)),
                uncertain: true,
            }),
        }
    }

    /// Service a staged system bus access under its own debug admission.
    ///
    /// Used when the transport is idle: the DM already holds a request that no
    /// target received, and a blocking wait must not strand it.
    fn service_pending_sba(&mut self) -> Result<(), MachineError> {
        let hub = Arc::clone(&self.control.inner);
        let lease = Lease::debug(&hub.gate)?;
        let sba = self.service_sba()?;
        self.capture_debug_events()?;
        self.hold_debug_failure(sba.failure.clone());
        lease.boundary(sba.uncertain, sba.failure)?;
        Ok(())
    }

    /// Classify a system bus access failure that has no guest or `sberror` form.
    fn sba_failure(&self, message: String) -> crate::core::SimulatorFailure {
        crate::core::SimulatorFailure {
            pc: self.domain().harts[0].core.state().pc,
            kind: crate::core::SimulatorFailureKind::HostBackend,
            message: format!("system bus access: {message}"),
        }
    }

    /// Platform effects and a simulator failure produced by debug work since
    /// the last debug boundary. A guest turn drains its own effects, so these
    /// belong to debug work. The caller consumes them once.
    pub(crate) fn take_debug_boundary(&mut self) -> DebugBoundary {
        DebugBoundary {
            events: std::mem::take(&mut self.debug_events),
            failure: self.debug_failure.take(),
        }
    }

    /// Whether this boundary already holds debug-work facts to report.
    fn has_debug_facts(&self) -> bool {
        !self.debug_events.is_empty() || self.debug_failure.is_some()
    }

    /// Hold this boundary's debug-work facts for the next debug boundary.
    fn hold_debug_failure(&mut self, failure: Option<crate::core::SimulatorFailure>) {
        if failure.is_some() && self.debug_failure.is_none() {
            self.debug_failure.clone_from(&failure);
        }
    }

    /// Move the Platform queue into the held debug events. Called before a
    /// later operation can replace the Platform.
    ///
    /// Debug-work transport delay (program buffer and system bus access) is
    /// converted and validated when the access runs, but it is not charged to
    /// Platform time: the 2026-10-28 and 2026-10-30 ADR-0004 amendments keep
    /// the fixed stopcount/stoptime profile free of automatic guest time
    /// charges for debug work.  Dropping the pending amount here keeps it
    /// from leaking into the next guest turn.
    fn capture_debug_events(&mut self) -> Result<(), MachineError> {
        let raw_events = self.domain().platform.take_events()?;
        let pending_reset = self.domain().platform.take_pending_warm_reset()?;
        let warm_reboot_enabled = self.domain().warm_reboot_on_syscon_reset;
        let dominated = warm_reboot_enabled
            && raw_events
                .iter()
                .any(PlatformEvent::is_poweroff_or_htif_exit);
        if let Some(kind) = pending_reset.filter(|_| !dominated) {
            self.domain().platform.apply_warm_reset(kind)?;
            self.domain_mut().handle_warm_reset(kind)?;
        } else if raw_events
            .iter()
            .any(|ev| matches!(ev, PlatformEvent::HartControl(_)))
        {
            let dm = self
                .control
                .inner
                .debug
                .dm
                .lock()
                .map_err(|_| MachineError::Poisoned)?;
            let installed = self
                .installed
                .as_mut()
                .expect("exclusive installed Machine");
            installed.apply_hart_control_actions(&raw_events, Some(&dm));
            drop(dm);
            let mut started_mask = 0u32;
            for ev in &raw_events {
                if let PlatformEvent::HartControl(HartControlAction::Start { hart_id, .. }) = *ev {
                    if (hart_id as usize) < crate::memory::MAX_SMP_HARTS {
                        started_mask |= 1u32 << hart_id;
                    }
                }
            }
            while started_mask != 0 {
                let h = started_mask.trailing_zeros() as usize;
                started_mask &= started_mask - 1;
                if let Some(slot) = installed.harts.get_mut(h) {
                    if slot.lifecycle != HartLifecycle::Parked
                        && slot.core.haltreq()
                        && !slot.core.in_debug_mode()
                    {
                        let _ = slot.core.step_outcome();
                    }
                }
            }
        }
        self.debug_events.extend(raw_events);
        self.domain().platform.discard_transport_turn_delay();
        // quantum D9: a debug store to `mtime` is a rebase, as a guest store is.
        #[cfg(test)]
        self.domain_mut().reconcile_ledger()?;
        Ok(())
    }

    pub(crate) fn dmi_read(&mut self, addr: u8) -> Result<u32, MachineError> {
        if self.control.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "dmi_read is disallowed while --record-inputs or --replay-inputs is active".into(),
            ));
        }
        self.admit_direct(addr, None)
    }

    pub(crate) fn dmi_write(&mut self, addr: u8, value: u32) -> Result<(), MachineError> {
        if self.control.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "dmi_write is disallowed while --record-inputs or --replay-inputs is active".into(),
            ));
        }
        self.admit_direct(addr, Some(value)).map(|_| ())
    }

    fn admit_direct(&mut self, addr: u8, write: Option<u32>) -> Result<u32, MachineError> {
        if self.control.inner.debug.in_instruction() {
            return Err(MachineError::Debug(
                "DMI is admitted only at a Hart boundary".into(),
            ));
        }
        self.apply_dmi(addr, write)
    }

    /// Sample Platform inputs at a debug boundary. This mirrors the guest
    /// pre-turn sample: `time` and the machine lines become current, but no
    /// clock, counter or turn advances (contract §3, ADR-0004 amendment).
    fn sample_debug_inputs(&mut self) -> Result<(), MachineError> {
        let (mtime, lines) = {
            let platform = &self.domain().platform;
            (platform.read_mtime()?, platform.machine_interrupt_lines()?)
        };
        let csr = &mut self.domain_mut().harts[0].core.state_mut().csr;
        csr.set_time(mtime);
        csr.set_machine_interrupt_lines(lines.msip, lines.mtip, lines.meip);
        csr.set_seip_external(lines.seip);
        Ok(())
    }

    fn apply_dmi(&mut self, addr: u8, write: Option<u32>) -> Result<u32, MachineError> {
        let hub = Arc::clone(&self.control.inner);
        let lease = Lease::debug(&hub.gate)?;
        // quantum F4: a queued batch is pending debug work, so it starts at
        // `O` = 0 and `sample_debug_inputs` writes parity time. It also covers
        // `reload_for_ndmreset`, which runs later in this call.
        self.commit_local_time(true)?;
        self.sample_debug_inputs()?;
        let uncertain = lease.boundary_state()?.1;
        let (value, before, after, failure) = {
            let mut dm = hub.debug.dm.lock().map_err(|_| MachineError::Poisoned)?;
            let refused = dm.access_triggers_command(addr)
                || write.is_some_and(|value| !dm.terminal_write_allowed(addr, value));
            if uncertain && refused {
                return Err(MachineError::UnknownCompletion);
            }
            let installed = self
                .installed
                .as_mut()
                .expect("exclusive installed Machine");
            let parked_mask = installed.parked_mask();
            let before = dm.ndmreset();
            let mut cores: Vec<&mut RiscvCore> = installed
                .harts
                .iter_mut()
                .map(|slot| &mut slot.core)
                .collect();
            let value = match write {
                Some(value) => {
                    dm.dmi_write_refs(&mut cores, parked_mask, addr, value);
                    0
                }
                None => dm.dmi_read_refs(&mut cores, parked_mask, addr),
            };
            let after = dm.ndmreset();
            if !before && after {
                // The reset request rejects staged-but-ungranted system bus
                // work (contract D9). A request already reaching its target
                // finishes inside its own boundary and is drained there.
                dm.reject_pending_sba();
            }
            let unresolved = cores
                .iter()
                .find_map(|c| c.unresolved_physical_access().cloned());
            drop(cores);
            if write.is_some() {
                for (h, slot) in installed.harts.iter_mut().enumerate() {
                    slot.dm_haltreq = dm.haltreq_for_hart(h as u32);
                }
            }
            (value, before, after, unresolved)
        };
        self.domain_mut().transfer_deposits();
        // The DM lock is released above. A system bus access this transaction
        // staged reaches its target here, at this boundary, without that lock
        // — unless this boundary already ended the current machine state: a
        // failing or quarantined boundary admits no new deterministic work,
        // and a rising `ndmreset` stops new grants.
        let sba = if failure.is_none() && !uncertain && !(!before && after) {
            self.service_sba()?
        } else {
            SbaService::default()
        };
        self.capture_debug_events()?;
        self.hold_debug_failure(sba.failure.clone());
        // A DMI-path failure is only ever an unresolved physical completion,
        // so it is unknown completion; an SBA host failure is not.
        let unknown = failure.is_some() || sba.uncertain;
        let failure = sba.failure.or(failure);
        let receipt = lease.boundary(unknown, failure)?;
        let uncertain = receipt.boundary_state()?.1;
        if !before && after {
            drop(receipt);
            self.reload_for_ndmreset()?;
        }
        if before && !after && !uncertain {
            hub.debug
                .dm
                .lock()
                .map_err(|_| MachineError::Poisoned)?
                .note_reset_release();
            let installed = self
                .installed
                .as_mut()
                .expect("exclusive installed Machine");
            for slot in &mut installed.harts {
                if slot.lifecycle != HartLifecycle::Parked
                    && slot.core.haltreq()
                    && !slot.core.in_debug_mode()
                {
                    let _ = slot.core.step_outcome();
                }
            }
        }
        Ok(value)
    }

    /// `ndmreset` rose. Reload the installed image through
    /// [`Machine::fresh_reset`]. The Debug Module stays on the Machine.
    fn reload_for_ndmreset(&mut self) -> Result<(), MachineError> {
        let signal = self.domain().platform.selected_tohost;
        let verbose = self.domain().harts[0].core.verbose();
        self.quiesce()?;
        {
            let mut slot = self
                .control
                .inner
                .installed
                .lock()
                .map_err(|_| MachineError::Poisoned)?;
            *slot = self.installed.take();
        }
        let reset = self.control.fresh_reset_with_kind(ResetKind::Ndm);
        {
            let mut slot = self
                .control
                .inner
                .installed
                .lock()
                .map_err(|_| MachineError::Poisoned)?;
            self.installed = slot.take();
        }
        self.memory = self.control.memory()?;
        self.edited = false;
        self.edit_reservation = None;
        reset?;
        self.control.resume()?;
        self.select_signal(signal);
        self.domain_mut().harts[0].core.set_verbose(verbose);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_in_instruction_for_test(&self, active: bool) {
        self.control.inner.debug.set_in_instruction(active);
    }

    #[cfg(test)]
    pub(crate) fn hart_haltreq(&self) -> bool {
        self.domain().harts[0].core.haltreq()
    }

    #[cfg(test)]
    pub(crate) fn hart_in_debug_mode(&self) -> bool {
        self.domain().harts[0].core.in_debug_mode()
    }

    /// One guest turn's conservative completion bound in Platform ticks.
    #[cfg(any(test, feature = "capi"))]
    pub(crate) fn turn_completion_bound_ticks(&self) -> Option<u64> {
        self.domain().platform.turn_completion_bound_ticks()
    }

    /// quantum D9: the installed generation's conservation ledger.
    #[cfg(test)]
    pub(crate) fn test_ledger(&self) -> TimeLedger {
        self.domain().ledger()
    }

    /// quantum D3: the installed generation's anchor `E`.
    #[cfg(test)]
    pub(crate) fn platform_anchor(&self) -> Result<u64, MachineError> {
        self.domain().platform.anchor()
    }

    /// Stage one system bus read on the DM without the DMI path, so F4's
    /// `service_sba` point is not preceded by `apply_dmi`'s own sync.
    #[cfg(test)]
    pub(super) fn test_stage_sba_read(&mut self, address: u64) {
        // Debug Specification 1.0 §3.14 `sbcs`/`sbaddress`: the same register
        // block `src/dm/regs.rs` names.
        const DMCONTROL: u8 = 0x10;
        const SBCS: u8 = 0x38;
        const SBADDRESS0: u8 = 0x39;
        const SBADDRESS1: u8 = 0x3a;
        const SBACCESS_WORD: u32 = 2 << 17;
        const SBREADONADDR: u32 = 1 << 20;
        let hub = Arc::clone(&self.control.inner);
        let mut dm = hub.debug.dm.lock().expect("debug module lock");
        let mut cores: Vec<&mut RiscvCore> = self
            .installed
            .as_mut()
            .expect("exclusive installed Machine")
            .harts
            .iter_mut()
            .map(|s| &mut s.core)
            .collect();
        dm.dmi_write_refs(&mut cores, 0, DMCONTROL, 1);
        dm.dmi_write_refs(&mut cores, 0, SBCS, SBACCESS_WORD | SBREADONADDR);
        dm.dmi_write_refs(&mut cores, 0, SBADDRESS1, (address >> 32) as u32);
        dm.dmi_write_refs(&mut cores, 0, SBADDRESS0, address as u32);
    }

    /// Run `hook` at every turn start, after the F1 mark clear, so a test can
    /// inject the flush only a turn in progress can hold.
    #[cfg(test)]
    pub(super) fn test_after_turn_start(&mut self, hook: AfterTurnStart) {
        self.domain_mut().after_turn_start = Some(hook);
    }

    /// Sead an F1 turn mark with no device access behind it.
    #[cfg(test)]
    pub(crate) fn test_seed_turn_mark(&self) -> Result<(), MachineError> {
        self.domain().platform.seed_turn_mark()
    }

    /// Sead a local offset at a boundary whose production path always syncs
    /// (quantum D6). Used to reach F4's busy-command sync, which `run_command`
    /// and `next_word` otherwise only reach at `O` = 0.
    #[cfg(test)]
    pub(crate) fn test_seed_offset(&self, offset: u64) -> Result<(), MachineError> {
        self.domain().platform.seed_local_offset(offset)
    }

    /// delay D5: the time facts recorded around each device charge.
    #[cfg(test)]
    pub(crate) fn test_take_device_times(
        &self,
    ) -> Result<Vec<crate::platform::DeviceTimes>, MachineError> {
        self.domain().platform.take_device_times()
    }

    /// Current Platform `mtime` of the installed domain.
    #[cfg(test)]
    pub(crate) fn platform_mtime(&self) -> Result<u64, MachineError> {
        self.domain().platform.read_mtime()
    }

    /// quantum D3: the Hart's local time `L` of the installed domain.
    #[cfg(test)]
    pub(crate) fn platform_local_time(&self) -> Result<u64, MachineError> {
        self.domain().platform.read_local_time()
    }

    /// Monotonic committed scheduling virtual time of the installed domain
    /// (ADR-0004 §4.1/§4.4), unaffected by guest/debug MMIO stores to `mtime`.
    pub(crate) fn platform_virtual_time(&self) -> Result<u64, MachineError> {
        self.domain().platform.read_virtual_time()
    }

    /// Per-hart completed scheduler turn counters at the current boundary.
    pub(crate) fn completed_turns_by_hart(&self) -> Vec<u64> {
        self.domain()
            .harts
            .iter()
            .map(|slot| slot.completed_turns)
            .collect()
    }

    /// Per-hart virtualization state (`V = 1`) at the current boundary.
    pub(crate) fn virtualized_by_hart(&self) -> Vec<bool> {
        self.domain()
            .harts
            .iter()
            .map(|slot| slot.core.state().virtualized)
            .collect()
    }

    /// Monotonic local scheduling virtual time (`virtual_time + local_offset`).
    #[cfg(feature = "capi")]
    pub(crate) fn platform_local_virtual_time(&self) -> Result<u64, MachineError> {
        self.domain().platform.read_local_virtual_time()
    }

    /// quantum D3: the installed domain's local offset `O`.
    #[cfg(test)]
    pub(crate) fn platform_local_offset(&self) -> Result<u64, MachineError> {
        self.domain().platform.local_offset()
    }

    /// quantum D3/D10: the installed domain's cumulative sync count.
    #[cfg(test)]
    pub(crate) fn platform_quantum_syncs(&self) -> Result<u64, MachineError> {
        self.domain().platform.quantum_syncs()
    }

    /// The guest/bus address of the selected RAM exit signal.
    ///
    /// The C-ABI grant host polls and clears `tohost` through this address
    /// exactly like the native Runner (dev-plan D6), so a fail-closed
    /// observation never guesses the location.
    pub(crate) fn selected_tohost(&self) -> u64 {
        self.domain().platform.selected_tohost
    }

    /// Returns how many additional RX bytes the UART window can accept without
    /// overflowing its receive buffer.
    pub(crate) fn uart_rx_available(&self) -> Result<usize, MachineError> {
        self.domain().platform.uart_rx_available()
    }

    /// Returns whether a WFI-waiting hart currently has an enabled pending
    /// interrupt or armed future timer compare (e.g., modified by debugger SBA).
    pub(crate) fn wfi_wake_pending(&mut self) -> Result<bool, MachineError> {
        self.domain_mut().wfi_wake_pending()
    }

    /// Injects one byte into the UART window's receive direction under
    /// boundary-exclusive host admission.
    pub(crate) fn receive_uart(&mut self, byte: u8) -> Result<(), MachineError> {
        let generation = self.control.status()?.generation;
        let _lease = Lease::host_boundary(&self.control.inner.gate, generation)?
            .ok_or(MachineError::Busy)?;
        let installed = self.domain_mut();
        if installed.replay_player.is_some() {
            return Err(MachineError::Replay(
                "external receive_uart is disallowed during active replay".into(),
            ));
        }
        installed.platform.receive_uart(byte)?;
        installed.transfer_deposits();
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
    #[cfg(any(test, feature = "capi"))]
    pub(crate) fn set_external_irq(
        &mut self,
        source_id: u32,
        level: bool,
    ) -> Result<(), MachineError> {
        let generation = self.control.status()?.generation;
        let _lease = Lease::host_boundary(&self.control.inner.gate, generation)?
            .ok_or(MachineError::Busy)?;
        let installed = self.domain_mut();
        if installed.replay_player.is_some() {
            return Err(MachineError::Replay(
                "external set_external_irq is disallowed during active replay".into(),
            ));
        }
        installed.platform.set_external_irq(source_id, level)?;
        installed.transfer_deposits();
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
    #[cfg(any(test, feature = "capi"))]
    pub(crate) fn write_fromhost(&mut self, value: u64) -> Result<(), MachineError> {
        let generation = self.control.status()?.generation;
        let mut lease = Lease::host_boundary(&self.control.inner.gate, generation)?
            .ok_or(MachineError::Busy)?;
        let installed = self.domain_mut();
        if installed.replay_player.is_some() {
            return Err(MachineError::Replay(
                "external write_fromhost is disallowed during active replay".into(),
            ));
        }
        let result = installed.platform.write_fromhost(value);
        installed.transfer_deposits();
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
    /// boundary-exclusive host admission.
    #[cfg(any(test, feature = "capi"))]
    pub(crate) fn read_fromhost(&self) -> Result<u64, MachineError> {
        let generation = self.control.status()?.generation;
        let mut lease = Lease::host_boundary(&self.control.inner.gate, generation)?
            .ok_or(MachineError::Busy)?;
        let result = self.domain().platform.read_fromhost();
        if matches!(result, Err(MachineError::Memory(MemoryError::Unknown(_)))) {
            lease.mark_unknown();
            return Err(MachineError::UnknownCompletion);
        }
        result
    }

    /// Replace Platform `mtime` directly, as a guest CLINT write would.
    #[cfg(test)]
    pub(crate) fn set_platform_mtime(&mut self, value: u64) -> Result<(), MachineError> {
        self.domain_mut().platform.set_mtime(value)?;
        // quantum D9: an in-crate `mtime` store is a rebase, as a guest store is.
        self.domain_mut().rebase_ledger(value);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn debug_queue_len(&self) -> usize {
        self.control.inner.debug.queue_len()
    }
}
impl Drop for OwnedMachine {
    fn drop(&mut self) {
        // Reattach the SAME domain before dropping the controller. Active leases
        // retain it through completion; Inner::drop quarantines unknown domains.
        let mut slot = self
            .control
            .inner
            .installed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = self.installed.take();
    }
}

#[cfg(test)]
mod fast_batch_receipt_tests {
    use super::*;

    fn build_tohost_exit_elf() -> Vec<u8> {
        const BASE: u64 = 0x8000_0000;
        let words: [u32; 6] = [
            0x0000_2e17, // auipc x28, 2 -> 0x8000_2000
            0x0010_0e93, // addi x29, x0, 1
            0x03fe_9e93, // slli x29, x29, 63
            0x007e_ee93, // ori x29, x29, 7
            0x01de_3023, // sd x29, 0(x28)
            0x0000_0013, // nop
        ];
        let mut code = Vec::with_capacity(words.len() * 4);
        for w in words {
            code.extend_from_slice(&w.to_le_bytes());
        }
        let mut ehdr = Vec::with_capacity(64);
        ehdr.extend_from_slice(b"\x7fELF\x02\x01\x01");
        ehdr.extend_from_slice(&[0u8; 9]);
        ehdr.extend_from_slice(&2u16.to_le_bytes());
        ehdr.extend_from_slice(&243u16.to_le_bytes());
        ehdr.extend_from_slice(&1u32.to_le_bytes());
        ehdr.extend_from_slice(&BASE.to_le_bytes());
        ehdr.extend_from_slice(&64u64.to_le_bytes());
        ehdr.extend_from_slice(&0u64.to_le_bytes());
        ehdr.extend_from_slice(&0u32.to_le_bytes());
        ehdr.extend_from_slice(&64u16.to_le_bytes());
        ehdr.extend_from_slice(&56u16.to_le_bytes());
        ehdr.extend_from_slice(&1u16.to_le_bytes());
        ehdr.extend_from_slice(&0u16.to_le_bytes());
        ehdr.extend_from_slice(&0u16.to_le_bytes());
        ehdr.extend_from_slice(&0u16.to_le_bytes());

        let mut phdr = Vec::with_capacity(56);
        phdr.extend_from_slice(&1u32.to_le_bytes());
        phdr.extend_from_slice(&7u32.to_le_bytes());
        phdr.extend_from_slice(&0x1000u64.to_le_bytes());
        phdr.extend_from_slice(&BASE.to_le_bytes());
        phdr.extend_from_slice(&BASE.to_le_bytes());
        phdr.extend_from_slice(&(code.len() as u64).to_le_bytes());
        phdr.extend_from_slice(&0x10000u64.to_le_bytes());
        phdr.extend_from_slice(&0x1000u64.to_le_bytes());

        let mut elf = Vec::with_capacity(0x1000 + code.len());
        elf.extend_from_slice(&ehdr);
        elf.extend_from_slice(&phdr);
        elf.resize(0x1000, 0);
        elf.extend_from_slice(&code);
        elf
    }

    #[test]
    fn fast_batch_keeps_boundary_receipt_busy_through_tohost_clear() {
        const TOHOST: u64 = 0x8000_2000;
        let image = Arc::new(LoadImage::parse(&build_tohost_exit_elf()).expect("valid ELF"));
        let mut config = MachineConfig::new(PlatformKind::Native);
        config.tohost_override = Some(TOHOST);
        let mut machine = OwnedMachine::new(config, image).expect("owned machine");
        let control = machine.test_control();

        let batch = machine
            .run_fast_batch(64, TOHOST)
            .expect("fast batch executes");
        assert_eq!(batch.outcome.executed, 5);
        assert!(batch.outcome.hit_tohost);

        // Concurrent quiesce/drain MUST see outstanding boundary work while
        // the fast batch's receipt is held across tohost read and clear.
        control.request_quiesce().expect("request quiesce");
        assert!(
            matches!(control.try_drain(), Err(MachineError::Busy)),
            "drain must stay Busy until tohost clear completes and receipt drops"
        );

        let (code, err) = machine.read_and_clear_tohost_if_exit(&batch, TOHOST, false);
        assert_eq!(code, Some(7));
        assert!(err.is_none());
        assert!(
            matches!(control.try_drain(), Err(MachineError::Busy)),
            "drain stays Busy until boundary receipt is dropped"
        );

        drop(batch);
        assert!(
            control.try_drain().is_ok(),
            "drain succeeds once receipt is dropped after tohost clear"
        );
    }

    fn build_non_command_tohost_elf() -> Vec<u8> {
        const BASE: u64 = 0x8000_0000;
        let words: [u32; 12] = [
            0x0000_2e17, // 0x00: auipc x28, 2 -> 0x8000_2000 (TOHOST)
            0x0000_1eb7, // 0x04: lui x29, 1 -> 0x1000
            0x234e_8e93, // 0x08: addi x29, x29, 0x234 -> 0x1234 (non-command)
            0x01de_3023, // 0x0c: sd x29, 0(x28) -> write non-command to TOHOST
            0x00a0_0293, // 0x10: addi x5, x0, 10
            0xfff2_8293, // 0x14: addi x5, x5, -1
            0xfe02_9ee3, // 0x18: bne x5, x0, -4
            0x0010_0e93, // 0x1c: addi x29, x0, 1
            0x03fe_9e93, // 0x20: slli x29, x29, 63
            0x04de_ee93, // 0x24: ori x29, x29, 77
            0x01de_3023, // 0x28: sd x29, 0(x28) -> write exit code 77
            0x0000_0013, // 0x2c: nop
        ];
        let mut code = Vec::with_capacity(words.len() * 4);
        for w in words {
            code.extend_from_slice(&w.to_le_bytes());
        }
        let mut ehdr = Vec::with_capacity(64);
        ehdr.extend_from_slice(b"\x7fELF\x02\x01\x01");
        ehdr.extend_from_slice(&[0u8; 9]);
        ehdr.extend_from_slice(&2u16.to_le_bytes());
        ehdr.extend_from_slice(&243u16.to_le_bytes());
        ehdr.extend_from_slice(&1u32.to_le_bytes());
        ehdr.extend_from_slice(&BASE.to_le_bytes());
        ehdr.extend_from_slice(&64u64.to_le_bytes());
        ehdr.extend_from_slice(&0u64.to_le_bytes());
        ehdr.extend_from_slice(&0u32.to_le_bytes());
        ehdr.extend_from_slice(&64u16.to_le_bytes());
        ehdr.extend_from_slice(&56u16.to_le_bytes());
        ehdr.extend_from_slice(&1u16.to_le_bytes());
        ehdr.extend_from_slice(&0u16.to_le_bytes());
        ehdr.extend_from_slice(&0u16.to_le_bytes());
        ehdr.extend_from_slice(&0u16.to_le_bytes());

        let mut phdr = Vec::with_capacity(56);
        phdr.extend_from_slice(&1u32.to_le_bytes());
        phdr.extend_from_slice(&7u32.to_le_bytes());
        phdr.extend_from_slice(&0x1000u64.to_le_bytes());
        phdr.extend_from_slice(&BASE.to_le_bytes());
        phdr.extend_from_slice(&BASE.to_le_bytes());
        phdr.extend_from_slice(&(code.len() as u64).to_le_bytes());
        phdr.extend_from_slice(&0x10000u64.to_le_bytes());
        phdr.extend_from_slice(&0x1000u64.to_le_bytes());

        let mut elf = Vec::with_capacity(0x1000 + code.len());
        elf.extend_from_slice(&ehdr);
        elf.extend_from_slice(&phdr);
        elf.resize(0x1000, 0);
        elf.extend_from_slice(&code);
        elf
    }

    #[test]
    fn fast_batch_continues_executing_while_tohost_holds_non_command_value() {
        const TOHOST: u64 = 0x8000_2000;
        let image = Arc::new(LoadImage::parse(&build_non_command_tohost_elf()).expect("valid ELF"));
        let mut config = MachineConfig::new(PlatformKind::Native);
        config.tohost_override = Some(TOHOST);
        let mut machine = OwnedMachine::new(config, image).expect("owned machine");

        // Batch 1 stops right after storing the non-command value 0x1234 to TOHOST.
        let batch1 = machine
            .run_fast_batch(64, TOHOST)
            .expect("batch 1 executes");
        assert_eq!(batch1.outcome.executed, 4);
        assert!(batch1.outcome.hit_tohost);
        let (code1, err1) = machine.read_and_clear_tohost_if_exit(&batch1, TOHOST, false);
        assert_eq!(code1, None);
        assert!(err1.is_none());
        drop(batch1);

        // TOHOST still holds the non-zero non-command value 0x1234.
        let tohost_val = machine
            .domain()
            .platform
            .typed
            .lock()
            .unwrap()
            .read_dword(TOHOST)
            .expect("read tohost");
        assert_eq!(tohost_val, 0x1234);

        // Batch 2 MUST keep executing in fast-batch mode (not fall back to executed == 0)
        // while TOHOST still holds 0x1234.
        let batch2 = machine
            .run_fast_batch(10, TOHOST)
            .expect("batch 2 executes while tohost holds non-command value");
        assert_eq!(
            batch2.outcome.executed, 10,
            "non-command tohost value must not disable fast batching"
        );
        assert!(!batch2.outcome.hit_tohost);
        drop(batch2);

        let tohost_still = machine
            .domain()
            .platform
            .typed
            .lock()
            .unwrap()
            .read_dword(TOHOST)
            .expect("read tohost after batch 2");
        assert_eq!(tohost_still, 0x1234);

        // Batch 3 finishes the loop and writes exit code 77.
        let batch3 = machine
            .run_fast_batch(64, TOHOST)
            .expect("batch 3 executes to exit");
        assert!(batch3.outcome.executed > 0);
        assert!(batch3.outcome.hit_tohost);
        let (code3, err3) = machine.read_and_clear_tohost_if_exit(&batch3, TOHOST, false);
        assert_eq!(code3, Some(77));
        assert!(err3.is_none());
        drop(batch3);
    }

    #[test]
    fn fast_batch_caps_at_future_locally_enabled_timers_even_when_globally_masked() {
        // ADR-0004 (2026-12-08): cap a fast batch at each future locally enabled
        // timer compare (`MTIE` -> `mtimecmp`, `STCE && STIE` -> `stimecmp`)
        // regardless of global `MIE`/`SIE` enable, while allowing batching past
        // an already-pending masked interrupt.
        const BASE: u64 = 0x8000_0000;
        const TOHOST: u64 = 0x8000_2000;
        const CSR_MIDELEG: u16 = 0x303;
        const CSR_MIE: u16 = 0x304;
        const CSR_MENVCFG: u16 = 0x30A;
        const CSR_STIMECMP: u16 = 0x14D;
        // Simple infinite integer loop: `addi x1, x1, 1; jal x0, -4`
        let insns: [u32; 2] = [0x0010_8093, 0xffdf_f06f];
        let raw: Vec<u8> = insns.iter().flat_map(|w| w.to_le_bytes()).collect();
        let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &raw).expect("valid raw"));
        let mut config = MachineConfig::new(PlatformKind::Native);
        config.ram_size_override = Some(0x10000);
        config.tohost_override = Some(TOHOST);
        let mut machine = OwnedMachine::new(config, image).expect("owned machine");

        // 1. M-mode, MIE=0 (globally masked), MTIE=1, mtime=0, mtimecmp=5 -> capped at 5
        {
            let dom = machine.domain_mut();
            dom.harts[0].core.state_mut().privilege = crate::core::PrivilegeMode::Machine;
            dom.harts[0].core.state_mut().csr.set_mstatus(0);
            dom.harts[0]
                .core
                .state_mut()
                .csr
                .write_as_machine(CSR_MIE, 1 << 7)
                .unwrap();
            let bytes = 5u64.to_le_bytes();
            let req = crate::physical::PhysicalRequest::write(
                crate::platform::SYSTEM_BUS_CLINT_BASE + 0x4000,
                crate::physical::PhysicalWidth::Doubleword,
                &bytes,
            )
            .unwrap();
            dom.platform.fetch.lock().unwrap().access(req).unwrap();
        }
        let b1 = machine.run_fast_batch(64, TOHOST).expect("mtie cap batch");
        assert_eq!(b1.outcome.executed, 5, "future MTIE compare must cap batch");
        drop(b1);

        // 2. Now mtime == 5 >= mtimecmp (MTIP pending, still globally masked MIE=0):
        //    fast batch must be allowed to continue past already-pending masked timer!
        let b2 = machine
            .run_fast_batch(10, TOHOST)
            .expect("already-pending masked MTIP batch");
        assert_eq!(
            b2.outcome.executed, 10,
            "already-pending masked MTIP must not stall fast batch"
        );
        drop(b2);

        // 3. S-mode, SIE=0 (globally masked), mideleg.STIP=1, STIE=1, STCE=1,
        //    mtime=15, stimecmp=22 -> capped at 7!
        {
            let dom = machine.domain_mut();
            dom.harts[0].core.state_mut().privilege = crate::core::PrivilegeMode::Supervisor;
            dom.harts[0].core.state_mut().csr.set_mstatus(0); // SIE=0
            dom.harts[0]
                .core
                .state_mut()
                .csr
                .write_as_machine(CSR_MIDELEG, 1 << 5)
                .unwrap();
            dom.harts[0]
                .core
                .state_mut()
                .csr
                .write_as_machine(CSR_MIE, 1 << 5)
                .unwrap(); // STIE=1, MTIE=0
            dom.harts[0]
                .core
                .state_mut()
                .csr
                .write_as_machine(CSR_MENVCFG, 1u64 << 63)
                .unwrap();
            dom.harts[0]
                .core
                .state_mut()
                .csr
                .write_as_machine(CSR_STIMECMP, 22)
                .unwrap();
        }
        let b3 = machine.run_fast_batch(64, TOHOST).expect("stie cap batch");
        assert_eq!(
            b3.outcome.executed, 7,
            "future delegated Sstc compare must cap batch even with SIE=0"
        );
        drop(b3);

        // 4. Now mtime == 22 >= stimecmp (STIP pending, still masked SIE=0):
        //    fast batch must be allowed to continue!
        let b4 = machine
            .run_fast_batch(10, TOHOST)
            .expect("already-pending masked STIP batch");
        assert_eq!(
            b4.outcome.executed, 10,
            "already-pending masked STIP must not stall fast batch"
        );
        drop(b4);
    }
}
