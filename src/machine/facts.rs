//! Machine turn facts, boundary receipts, inspection views, status, and wait-settlement types.

use super::*;

/// Raw selected signal, without guest-exit decoding or run-stop classification.
#[derive(Debug)]
pub struct TohostSample {
    pub address: u64,
    pub value: Result<u64, MemoryError>,
}

/// Supported outer boundary facts, not a selected Runner terminal reason.
#[derive(Debug)]
pub struct BoundaryFacts {
    pub budget_exhausted: bool,
    pub single_step: bool,
    pub reporting_error: Option<String>,
    pub lifecycle: Lifecycle,
    pub uncertain: bool,
    /// The hart is waiting and this call retired nothing.
    pub waiting: bool,
    /// A wait has no future platform event.
    pub no_progress: bool,
    /// The idle jump stopped at a virtual-time deadline.
    pub deadline_stop: bool,
    /// Total consumed blocking-transport delay in exact femtoseconds.
    ///
    /// This is the guest-turn delay converted and charged to Platform time so
    /// far under ADR-0004 §5.3, including a Hart device access's charged
    /// annotation (delay D4).  It is zero on the native route and for a run
    /// that annotates no delay, and excludes SBA/Debug Mode delay, which is
    /// validated but not charged.
    pub transport_delay_femtoseconds: u64,
    /// Total host elapsed time the counted transactions reported, in exact
    /// femtoseconds (nb D4).
    ///
    /// This is the `e` of every transaction whose charge the adapter counted --
    /// the guest turns of this generation -- whichever charged amount each one
    /// contributed.  It is zero on the native route, for a target that lets no
    /// host time pass, and for debug work, whose time is validated but neither
    /// charged nor totalled here.
    pub host_elapsed_femtoseconds: u64,
    /// The boundary's quantum facts (quantum D10); `None` when the quantum
    /// is off, whose stdout stays byte-identical.
    pub quantum: Option<QuantumFacts>,
}
impl Default for BoundaryFacts {
    fn default() -> Self {
        Self {
            budget_exhausted: false,
            single_step: false,
            reporting_error: None,
            lifecycle: Lifecycle::Running,
            uncertain: false,
            waiting: false,
            no_progress: false,
            deadline_stop: false,
            transport_delay_femtoseconds: 0,
            host_elapsed_femtoseconds: 0,
            quantum: None,
        }
    }
}

/// quantum D9: the in-crate conservation ledger of one Platform generation.
///
/// Committed time equals `base` plus the run's completed turns, charged delay
/// ticks and idle-jump distance, with any guest or debug `mtime` store
/// rebasing `base` exactly as in a parity run. It is checked in ticks because
/// no public fact exposes them (quantum D9).
#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TimeLedger {
    /// Committed time at install, a fresh Platform, or the last rebase.
    pub(super) base: u64,
    /// Completed Hart turns charged since that rebase.
    pub(super) completed_turns: u64,
    /// Converted blocking-transport delay ticks charged since that rebase.
    pub(super) delay_ticks: u64,
    /// Idle-jump distance in ticks since that rebase.
    pub(super) jump_ticks: u64,
}

#[cfg(test)]
impl TimeLedger {
    /// Everything charged since the last rebase.
    pub(crate) fn charged(&self) -> u64 {
        self.completed_turns + self.delay_ticks + self.jump_ticks
    }

    /// Charge a zero-delay native fast batch of `turns` completed turns.
    pub(super) fn charge_fast_turns(&mut self, turns: u64) {
        self.completed_turns += turns;
    }

    /// The committed time this ledger's identity requires.
    pub(crate) fn expected_mtime(&self) -> u64 {
        self.base.wrapping_add(self.charged())
    }

    /// A rebase: a guest, debug or in-crate `mtime` store replaces committed
    /// time, so the identity restarts from the stored value.
    pub(super) fn rebase(&mut self, committed: u64) {
        self.base = committed;
        self.completed_turns = 0;
        self.delay_ticks = 0;
        self.jump_ticks = 0;
    }

    pub(super) fn charge_turn(&mut self, delay_ticks: u64, completed: bool) {
        if completed {
            self.completed_turns += 1;
        }
        self.delay_ticks += delay_ticks;
    }

    pub(super) fn charge_jump(&mut self, ticks: u64) {
        self.jump_ticks += ticks;
    }
}

/// The reduced-accuracy facts of one boundary under a selected quantum
/// (quantum D10).  Present only when the quantum is non-zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuantumFacts {
    /// The selected quantum `Q` in Platform ticks.
    pub ticks: u64,
    /// The declared interrupt-latency bound: zero for `Q` = 1, otherwise
    /// `Q - 1 + t`, with `t` the selected route's turn completion bound
    /// (quantum D8/D10).
    pub interrupt_latency_bound_ticks: u64,
    /// True for `Q` >= 2: the explicit ADR-0004 §6.3 reduced-accuracy request.
    pub reduced_accuracy: bool,
    /// The cumulative `D3` sync count for the current Platform generation.
    pub syncs: u64,
    /// Whether quantum D5's threshold test passed at this boundary.
    pub reached: bool,
}

/// The declared interrupt-latency bound of a selected quantum (quantum D10).
///
/// It is zero for `Q` = 1 and `Q - 1 + t` otherwise.  The build-time quantum
/// validation guarantees the sum is representable.
pub(crate) fn interrupt_latency_bound_ticks(quantum: u64, turn_bound: u64) -> u64 {
    if quantum == 1 {
        0
    } else {
        quantum - 1 + turn_bound
    }
}

/// What an idle wait did. The jump itself retires nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitSettlement {
    /// The hart was not waiting.
    NotWaiting,
    /// `mtime` moved to the next timer compare.
    Jumped,
    /// No locally enabled interrupt can ever become pending.
    NoProgress,
    /// `mtime` stopped at the virtual-time deadline, before the next compare.
    Deadline,
    /// Zero harts are runnable, at least one is `DebugHalted`, and no wake
    /// event or zero-wake budget remains (ADR-0006 §3.2.2).
    DebugHalted,
}

/// Summary of one deterministic round-robin pass from [`Machine::step_round`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundStepResult {
    /// `(hart_id, StepOutcome)` for each turn executed in this round.
    pub turns: Vec<(u32, StepOutcome)>,
    /// Platform events emitted during this round, in exact emission order.
    pub events: Vec<PlatformEvent>,
}

/// Facts from debug service at one Hart boundary.
///
/// Debug work has no guest turn, so these facts carry their own provenance:
/// a Platform effect or simulator failure produced by a debug instruction, or
/// by debugger DMI, since the previous Hart boundary. The Runner classifies a
/// terminal effect without inventing guest retirement.
#[derive(Debug, Default)]
pub(crate) struct DebugBoundary {
    pub(crate) events: Vec<PlatformEvent>,
    pub(crate) failure: Option<crate::core::SimulatorFailure>,
}
impl DebugBoundary {
    pub(crate) fn merge(&mut self, other: Self) {
        self.events.extend(other.events);
        if self.failure.is_none() {
            self.failure = other.failure;
        }
    }
}

/// A completed boundary. No mutable core/port/device capability escapes.
/// Keep this receipt through sink delivery and causal accounting, then drop it
/// before the next turn or drain acknowledgment. Historical fact copies are not
/// an attached asynchronous delivery queue.
pub struct MachineTurn {
    pub(super) hart_id: u32,
    pub(super) hart: HartTransition,
    pub(super) events: Vec<PlatformEvent>,
    pub(super) tohost: Option<TohostSample>,
    pub(super) boundary: BoundaryFacts,
    /// A wake turn was refused because its conservative bound did not fit the
    /// configured virtual deadline (ADR-0004 §7.2).
    #[cfg(feature = "capi")]
    pub(super) wake_blocked: bool,
    /// True when this boundary delivered a pending timed terminal event on a
    /// runnable hart via a synthetic `StepOutcome::Waiting` transition without
    /// entering or advancing a genuine WFI wait.
    pub(super) synthetic_terminal_boundary: bool,
    pub(super) _receipt: Lease,
}
impl MachineTurn {
    /// Hardware thread ID (`mhartid`) that produced this turn.
    pub fn hart_id(&self) -> u32 {
        self.hart_id
    }
    pub fn boundary(&self) -> &BoundaryFacts {
        &self.boundary
    }
    /// True when an idle jump settled before the deadline but the wake turn's
    /// conservative completion bound did not fit it, so no turn started.
    #[cfg(feature = "capi")]
    pub(crate) const fn wake_blocked(&self) -> bool {
        self.wake_blocked
    }
    /// True when this turn is a synthetic runnable terminal-event boundary
    /// rather than a genuine WFI wait turn.
    pub(crate) const fn synthetic_terminal_boundary(&self) -> bool {
        self.synthetic_terminal_boundary
    }
    /// Attach downstream reporting context and the lifecycle facts now visible
    /// after delivery, without changing the immutable completed Hart record.
    pub(crate) fn finish_reporting(&mut self, error: Option<String>) -> Result<(), MachineError> {
        self.boundary.reporting_error = error;
        let (lifecycle, uncertain) = self._receipt.boundary_state()?;
        self.boundary.lifecycle = lifecycle;
        self.boundary.uncertain = uncertain;
        Ok(())
    }
    pub fn hart(&self) -> &HartTransition {
        &self.hart
    }
    pub fn events(&self) -> &[PlatformEvent] {
        &self.events
    }
    pub fn tohost(&self) -> Option<&TohostSample> {
        self.tohost.as_ref()
    }
    /// The receipt covers the entire callback, even if another control clone
    /// requests quiesce. Errors leave all completed Hart/Platform facts intact.
    pub fn deliver<S: ObservationSink + ?Sized>(&self, sink: &mut S) -> Result<(), S::Error> {
        self.hart.deliver(sink)
    }
}

#[derive(Debug)]
pub struct MachineInspection {
    pub generation: u64,
    pub image: Arc<LoadImage>,
    pub hart: CoreState,
    pub(super) extensions: Option<Arc<crate::ext::ExtensionRegistry>>,
    pub(super) ext_states: Vec<Box<dyn crate::ext::ExtensionState>>,
    pub uart: Option<UartInspection>,
    pub tohost: TohostSample,
    pub events: Vec<PlatformEvent>,
    pub signature: Option<Result<Vec<u8>, String>>,
}

impl MachineInspection {
    /// Reads any architectural or extension CSR from this coherent snapshot
    /// with current-privilege checks.
    pub fn read_csr(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        RiscvCore::read_csr_parts(
            &self.hart,
            self.extensions.as_ref(),
            &self.ext_states,
            addr,
            false,
        )
    }

    /// Reads any architectural or extension CSR from this coherent snapshot
    /// as an M-mode abstract access.
    pub fn read_csr_as_machine(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        RiscvCore::read_csr_parts(
            &self.hart,
            self.extensions.as_ref(),
            &self.ext_states,
            addr,
            true,
        )
    }

    /// Installed extension registry at the time of inspection, if any.
    pub fn extensions(&self) -> Option<&Arc<crate::ext::ExtensionRegistry>> {
        self.extensions.as_ref()
    }

    /// Snapshotted per-Hart extension states in registry index order.
    pub fn ext_states(&self) -> &[Box<dyn crate::ext::ExtensionState>] {
        &self.ext_states
    }
}
/// Acknowledgment and causal Platform facts at proven synchronous drain.
#[derive(Debug)]
pub struct DrainReport {
    pub generation: u64,
    pub lifecycle: Lifecycle,
    pub tohost: Option<TohostSample>,
    pub events: Vec<PlatformEvent>,
}
#[derive(Debug, Clone)]
pub struct MachineStatus {
    pub lifecycle: Lifecycle,
    pub generation: u64,
    pub work: WorkCounts,
    pub uncertain: bool,
    pub failed: bool,
    /// Original failure diagnostic, retained without attempting another turn.
    pub last_failure: Option<crate::core::SimulatorFailure>,
}
