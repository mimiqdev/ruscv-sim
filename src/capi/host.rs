//! The C-ABI grant host (dev-plan D8, ADR-0004 §4.4/§7).
//!
//! One grant carries an authoritative start time, a maximum end time and a
//! measurable Hart-turn budget, and returns the consumed modeled time, the
//! boundary facts and whether a grant bound was reached.  The host is a
//! Runner-side adapter: it grants budgets and classifies results.  It never
//! becomes a second Hart path, never advances the caller's clock, and never
//! turns a transport status, a callback return or a host stop into a ruscv-sim
//! terminal result.
//!
//! Time authority.  The Machine owns its Platform cursor in ticks; the caller
//! owns global time in exact femtoseconds.  A grant converts its own slack
//! (`max_end - start`) downward to whole ticks, so its inclusive deadline can
//! only be conservative, and returns `consumed` as the exact advance of the
//! Machine's committed time.  A start earlier than the Machine's last committed
//! time is an adapter failure (ADR-0004 §4.4); reset restarts the epoch at zero,
//! which is the exception that clause names.
//!
//! Deadline safety.  Before a turn starts, the host forms the turn's
//! conservative completion bound: one completed-turn tick plus the target's
//! declared per-transaction maximum for every worst-case transaction of that
//! turn (dev-plan D7).  A turn that would cross the inclusive deadline is not
//! started, and the grant reports `DeadlineBlocked` with the residual slack and
//! the refused bound (ADR-0004 §7.2).  At the deadline itself no normal turn
//! begins.

use super::target::CBlockingTarget;
use super::{ApiError, Status};
use crate::blocking::{Femtoseconds, TickPeriod, TurnCompletionBound};
use crate::core::commits::CommitLogger;
use crate::core::{SimulatorFailure, StepOutcome};
use crate::elf::LoadImage;
use crate::executor::{is_host_view_failure, RunControl};
use crate::machine::{Lifecycle, MachineConfig, MachineError, MachineTurn, PlatformEvent};
use crate::platform::{try_extract_exit_code, SYSTEM_BUS_PLIC_NUM_SOURCES};
use std::path::Path;
use std::sync::Arc;

/// Completed Hart turns one grant step can produce.
///
/// A waiting Hart retires its `WFI` turn and, when the wake is earlier than the
/// deadline, takes the wake turn inside the same step (the Machine settles the
/// idle jump before it returns).  The lookahead therefore reserves two completed
/// turns, each with its own worst-case transaction delay, so a step can never
/// need more time than the bound it was granted.
const GRANT_STEP_TURNS: u64 = 2;

/// Applies the caller-frame horizon facts to one boundary.
///
/// The internal deadline is the last whole tick before the caller's horizon, so
/// only the caller's own time base can say whether the horizon was reached; a
/// remaining fraction is slack.  Residual slack is reported whenever a grant
/// bound applies, in the caller's time base.
fn finalize_horizon(
    facts: &mut GrantFacts,
    caller_end: u64,
    max_end_fs: u64,
    deadline_stop_seen: bool,
) {
    if caller_end >= max_end_fs {
        facts.deadline_reached = true;
        facts.deadline_blocked = false;
    } else {
        facts.deadline_reached = false;
        facts.deadline_blocked |= deadline_stop_seen;
    }
    if facts.deadline_blocked || facts.deadline_reached || facts.budget_exhausted {
        facts.residual_slack_fs = max_end_fs.saturating_sub(caller_end);
    }
}

/// Grant-scoped wrapper over `crate::machine::OwnedMachine` that routes
/// time-authority queries to the monotonic scheduling cursor (`virtual_time` /
/// `local_virtual_time`) so guest or debug MMIO stores to CLINT `mtime` cannot
/// erase elapsed grant time or desynchronize external host clocks
/// (ADR-0004 §4.1/§4.4, issue #207).
struct OwnedMachine(crate::machine::OwnedMachine);

impl OwnedMachine {
    fn new(config: MachineConfig, image: Arc<LoadImage>) -> Result<Self, MachineError> {
        crate::machine::OwnedMachine::new(config, image).map(Self)
    }

    fn platform_mtime(&self) -> Result<u64, MachineError> {
        self.0.platform_virtual_time()
    }

    fn platform_local_time(&self) -> Result<u64, MachineError> {
        self.0.platform_local_virtual_time()
    }
}

impl std::ops::Deref for OwnedMachine {
    type Target = crate::machine::OwnedMachine;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for OwnedMachine {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// What one completed boundary's exit observation produced.
#[derive(Debug)]
enum Exit {
    /// The guest named a terminal exit code.
    Code(u32),
    /// No terminal signal, or an ordinary unmapped/unmisaligned address.
    Absent,
    /// The debug transport failed while polling or clearing the signal.
    HostFailure(String),
}

/// How a run stands after one grant (the C ABI's `ruscv_run_state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunState {
    /// The grant ended at a grant bound; the guest may still make progress.
    Running,
    /// The guest signal named a terminal exit code.
    Exited,
    /// A simulator, host or transport failure ended the run.
    Failed,
}

impl RunState {
    pub(crate) const fn code(self) -> i32 {
        match self {
            Self::Running => 0,
            Self::Exited => 1,
            Self::Failed => 2,
        }
    }
}

/// The facts of one grant (the C ABI's `ruscv_grant`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GrantFacts {
    /// The Machine's committed virtual time at grant entry, in femtoseconds.
    pub(crate) committed_start_fs: u64,
    /// The Machine's committed virtual time after the grant, in femtoseconds.
    pub(crate) committed_end_fs: u64,
    /// `committed_end_fs - committed_start_fs`: turns, idle jumps and delay.
    pub(crate) consumed_fs: u64,
    /// The started-slot budget ended the grant.
    pub(crate) budget_exhausted: bool,
    /// The cursor reached the inclusive grant deadline.
    pub(crate) deadline_reached: bool,
    /// No Runnable turn's conservative completion bound fit the slack.
    pub(crate) deadline_blocked: bool,
    /// Remaining slack when a deadline was reached or blocked, in femtoseconds.
    pub(crate) residual_slack_fs: u64,
    /// The refused turn's conservative completion bound, in femtoseconds.
    pub(crate) candidate_bound_fs: u64,
    /// The Hart is waiting and this grant retired nothing.
    pub(crate) waiting: bool,
    /// A wait has no future Platform event.
    pub(crate) no_progress: bool,
    /// An unknown completion left the run non-resumable.
    pub(crate) uncertain: bool,
    /// A simulator or host failure ended the run.
    pub(crate) failed: bool,
    /// Total consumed blocking-transport delay so far, in femtoseconds.
    pub(crate) transport_delay_fs: u64,
    /// nb D5: this grant's host elapsed total `W`, in exact femtoseconds.
    ///
    /// It is the increase of the generation's host elapsed time from the
    /// grant's start to its return, never the cumulative value, and it is set
    /// for every grant: one that ran no turn reports zero.
    pub(crate) host_elapsed_fs: u64,
    /// Machine lifecycle acknowledgment at the grant boundary.
    pub(crate) lifecycle: Lifecycle,
    /// Completed Hart turns since the current image was installed.
    pub(crate) turns: u64,
    /// The selected quantum in Platform ticks, zero when off (quantum D12).
    pub(crate) quantum_ticks: u64,
    /// The declared interrupt-latency bound in ticks (quantum D8/D10).
    pub(crate) interrupt_latency_bound_ticks: u64,
    /// The cumulative counted-sync count, read after the return sync (D12).
    pub(crate) quantum_syncs: u64,
    /// quantum D5's threshold result at the grant's last boundary.
    pub(crate) quantum_reached: bool,
    /// A counted sync at a turn boundary ended a non-terminal grant
    /// (quantum D12).
    pub(crate) quantum_sync: bool,
}

impl Default for GrantFacts {
    fn default() -> Self {
        Self {
            committed_start_fs: 0,
            committed_end_fs: 0,
            consumed_fs: 0,
            budget_exhausted: false,
            deadline_reached: false,
            deadline_blocked: false,
            residual_slack_fs: 0,
            candidate_bound_fs: 0,
            waiting: false,
            no_progress: false,
            uncertain: false,
            failed: false,
            transport_delay_fs: 0,
            host_elapsed_fs: 0,
            lifecycle: Lifecycle::Running,
            turns: 0,
            quantum_ticks: 0,
            interrupt_latency_bound_ticks: 0,
            quantum_syncs: 0,
            quantum_reached: false,
            quantum_sync: false,
        }
    }
}

impl GrantFacts {
    /// True when a grant bound, rather than a terminal result, ended the grant.
    pub(crate) const fn boundary_reached(self) -> bool {
        self.budget_exhausted
            || self.deadline_reached
            || self.deadline_blocked
            || self.waiting
            || self.no_progress
            || self.quantum_sync
    }

    /// quantum D12: take the last boundary's quantum facts into the grant.
    ///
    /// The four reported fields are `GrantFacts::default()`'s zeros until the
    /// first grant of a load or reset, which is what
    /// `ruscv_machine_boundary` reports even with a quantum selected.
    fn record_quantum(&mut self, boundary: Option<crate::machine::QuantumFacts>) {
        let Some(facts) = boundary else {
            return;
        };
        self.quantum_ticks = facts.ticks;
        self.interrupt_latency_bound_ticks = facts.interrupt_latency_bound_ticks;
        self.quantum_syncs = facts.syncs;
        self.quantum_reached = facts.reached;
    }
}

/// One installed image and the Machine driving it for the C ABI.
///
/// Every operation is synchronous and runs on the creating thread only; the FFI
/// layer owns thread affinity, re-entry rejection and panic poisoning.
pub(crate) struct Session {
    config: MachineConfig,
    period: TickPeriod,
    image: Arc<LoadImage>,
    machine: Option<OwnedMachine>,
    tohost: u64,
    logger: Option<CommitLogger>,
    facts: GrantFacts,
    state: RunState,
    exit_code: u32,
    /// The failed run cannot continue without a fresh reset.
    failure: Option<String>,
    /// The current failure is an unknown completion, resolvable only by the
    /// target's transport-reset acknowledgement.
    unknown: bool,
    /// The caller's committed global time after its last grant, in femtoseconds.
    ///
    /// The kernel commits global time only from the amount a grant returns
    /// (ADR-0004 §4.4), so the next grant's authoritative start may not precede
    /// this value.  `None` after a load or reset, which restarts the epoch.
    caller_committed_fs: Option<u64>,
}

impl Session {
    /// Builds one Machine for the installed image through the caller's target.
    pub(crate) fn new(config: MachineConfig, image: Arc<LoadImage>) -> Result<Self, ApiError> {
        let machine = OwnedMachine::new(config.clone(), image.clone()).map_err(|error| {
            ApiError::new(Status::Elf, format!("cannot install the image: {error}"))
        })?;
        Ok(Self {
            period: config.tick_period,
            config,
            image,
            tohost: machine.selected_tohost(),
            machine: Some(machine),
            logger: None,
            facts: GrantFacts::default(),
            state: RunState::Running,
            exit_code: 0,
            failure: None,
            unknown: false,
            caller_committed_fs: None,
        })
    }

    /// Moves the configured commit-log sink into this session.
    ///
    /// Replacing the image keeps the observer connection topology, so a host
    /// that named a path keeps logging after a reload or reset (ADR-0003 §3).
    pub(crate) fn adopt_logger(&mut self, logger: Option<CommitLogger>) {
        if logger.is_some() {
            self.logger = logger;
        }
    }

    /// Takes the configured commit-log sink out of this session.
    pub(crate) fn take_logger(&mut self) -> Option<CommitLogger> {
        self.logger.take()
    }

    /// Routes the commit log to `path` from now on (dev-plan D8).
    ///
    /// The file is created and truncated here; the commits of every later grant
    /// are streamed to it.  A host that names a path wants observation, so
    /// observation is enabled exactly while a path is set.
    pub(crate) fn set_commit_log(&mut self, path: &Path) -> Result<(), ApiError> {
        let logger = CommitLogger::new_file(path).map_err(|error| {
            ApiError::new(
                Status::Io,
                format!(
                    "cannot create the commit log at {}: {error}",
                    path.display()
                ),
            )
        })?;
        self.logger = Some(logger);
        Ok(())
    }

    /// The last grant's facts.
    pub(crate) const fn facts(&self) -> GrantFacts {
        self.facts
    }

    /// The run's current classification.
    pub(crate) const fn state(&self) -> RunState {
        self.state
    }

    /// The guest exit code, valid once [`RunState::Exited`].
    pub(crate) const fn exit_code(&self) -> u32 {
        self.exit_code
    }

    /// The final program counter of the last boundary.
    pub(crate) fn pc(&self) -> u64 {
        self.machine
            .as_ref()
            .map_or(0, |machine| machine.state().pc)
    }

    /// The most recent terminal failure or classification message.
    pub(crate) fn diagnostic(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    /// Runs one grant and classifies its result.
    ///
    /// A classified failure (`SimulatorFailure`, a host-view failure, an
    /// unknown completion) is a *result*, not an API error: it is reported
    /// through the grant facts and [`Session::state`] so the host can
    /// distinguish it from a guest exit.  An invalid grant, a refused Machine
    /// operation or an already terminal run is an API error.
    pub(crate) fn run_grant(
        &mut self,
        start_fs: u64,
        max_end_fs: u64,
        turn_budget: u64,
    ) -> Result<(), ApiError> {
        if self.state != RunState::Running {
            return Err(self.terminal_error());
        }
        // The Machine is driven through one local handle for the whole grant so
        // a classified failure can still read its clock and reinstall it.
        let mut machine = self
            .machine
            .take()
            .ok_or(ApiError::status(Status::NoImage))?;
        let outcome = self.run_grant_inner(&mut machine, start_fs, max_end_fs, turn_budget);
        self.machine = Some(machine);
        outcome
    }

    fn run_grant_inner(
        &mut self,
        machine: &mut OwnedMachine,
        start_fs: u64,
        max_end_fs: u64,
        turn_budget: u64,
    ) -> Result<(), ApiError> {
        let period = self.period.femtoseconds().as_u64();
        let start_ticks = machine.platform_mtime().map_err(MachineRefusal::status)?;
        // nb D5: `W` is the increase from here to the grant's return, so a
        // grant reports its own host elapsed time and never the cumulative
        // generation total.
        let host_elapsed_start = machine.transport_host_elapsed_femtoseconds();
        let committed_start_fs = start_ticks
            .checked_mul(period)
            .ok_or_else(|| ApiError::new(Status::TimeAuthority, "the committed time overflows"))?;
        // ADR-0004 §4.4: the Machine never rewinds its cursor to honor a start.
        if start_fs < committed_start_fs {
            return Err(ApiError::new(
                Status::TimeAuthority,
                format!(
                    "grant start {start_fs} fs is earlier than the Machine's last committed time \
                     {committed_start_fs} fs; reset restarts the epoch"
                ),
            ));
        }
        if max_end_fs < start_fs {
            return Err(ApiError::new(
                Status::TimeAuthority,
                format!("grant end {max_end_fs} fs is earlier than its start {start_fs} fs"),
            ));
        }
        // The kernel commits global time only from the amount a grant returned
        // (ADR-0004 §4.4), so its own clock cannot rewind either.  This check is
        // the caller-facing half of the earlier-start rule; the Machine-cursor
        // check above is the other.
        if let Some(committed) = self.caller_committed_fs {
            if start_fs < committed {
                return Err(ApiError::new(
                    Status::TimeAuthority,
                    format!(
                        "grant start {start_fs} fs is earlier than the caller's committed time \
                         {committed} fs"
                    ),
                ));
            }
        }
        // The horizon is the caller's inclusive end.  The Machine's deadline is
        // the last whole tick that starts at or before it, so a step can never be
        // granted time the caller did not give, and a remaining fraction stays
        // visible as slack rather than time.
        let slack_ticks = (max_end_fs - start_fs) / period;
        let deadline = start_ticks
            .checked_add(slack_ticks)
            .ok_or_else(|| ApiError::new(Status::TimeAuthority, "the grant deadline overflows"))?;
        machine.set_virtual_deadline(Some(deadline));

        let mut control = RunControl::new(turn_budget);
        let mut facts = GrantFacts {
            committed_start_fs,
            committed_end_fs: committed_start_fs,
            lifecycle: Lifecycle::Running,
            turns: self.facts.turns,
            // quantum D12: the sync count is cumulative for the generation, so
            // this grant compares its boundaries against the previous grant's
            // count instead of starting from zero.
            quantum_syncs: self.facts.quantum_syncs,
            ..GrantFacts::default()
        };
        // One step can complete a waiting turn and its wake, and each reserves
        // its own turn tick plus the target's declared per-transaction maximum
        // for the worst-case transaction count.  The arithmetic is checked: a
        // configuration that cannot be bounded is a failure, never a wrap.
        let turn_bound = machine.turn_completion_bound_ticks().unwrap_or(0);
        let bound_ticks =
            GRANT_STEP_TURNS
                .checked_mul(turn_bound.checked_add(1).ok_or_else(|| {
                    ApiError::new(Status::Config, "the completion bound overflows")
                })?)
                .ok_or_else(|| ApiError::new(Status::Config, "the completion bound overflows"))?;
        let wake_bound_ticks = turn_bound
            .checked_add(1)
            .ok_or_else(|| ApiError::new(Status::Config, "the completion bound overflows"))?;
        // quantum D12: the grant's horizon, `deadline_blocked` and
        // `residual_slack_fs` tests read the Hart's local time `L`, not
        // committed time.  Every grant return syncs first, so the caller's
        // committed clock ends at `L`, and a step granted against `C` could
        // put that clock past the horizon (quantum D8's zero overshoot).
        let local = |machine: &mut OwnedMachine| -> Result<u64, ApiError> {
            let now = machine
                .platform_local_time()
                .map_err(MachineRefusal::status)?;
            now.checked_mul(period)
                .ok_or_else(|| ApiError::new(Status::TimeAuthority, "the local time overflows"))
        };
        // The caller's own clock: its start plus everything the grant consumed.
        let caller_now = |consumed_fs: u64| -> Result<u64, ApiError> {
            start_fs
                .checked_add(consumed_fs)
                .ok_or_else(|| ApiError::new(Status::TimeAuthority, "the caller clock overflows"))
        };
        let mut deadline_stop_seen = false;

        loop {
            let now_fs = local(machine)?;
            let elapsed_fs = now_fs - facts.committed_start_fs;
            let at_horizon = caller_now(elapsed_fs)? >= max_end_fs;
            if !control.may_execute() || at_horizon {
                // ADR-0004 §4.3 phase 3: report every coincident fact, so a zero
                // budget at a reached horizon is not collapsed into one.
                facts.budget_exhausted = !control.may_execute();
                facts.deadline_reached = at_horizon;
                break;
            }
            let now_ticks = machine
                .platform_local_time()
                .map_err(MachineRefusal::status)?;
            // ADR-0004 §7.2: start a step only when its conservative completion
            // bound fits the inclusive deadline; otherwise report the residual
            // slack and the refused bound instead of speculative work.
            // A reserve that cannot be added to the cursor cannot fit either:
            // overflow is refusal, never a wrapped or saturated "fits".
            if now_ticks
                .checked_add(bound_ticks)
                .is_none_or(|end| end > deadline)
            {
                facts.deadline_blocked = true;
                facts.candidate_bound_fs = bound_ticks.saturating_mul(period);
                break;
            }
            control.start_slot();
            let last_slot = !control.may_execute();
            let observe = self.logger.is_some();
            let mut turn = match machine.step_request(observe, false, last_slot) {
                Ok(turn) => turn,
                Err(error) => return Err(self.refusal(error)),
            };
            facts.lifecycle = turn.boundary().lifecycle;
            facts.transport_delay_fs = turn.boundary().transport_delay_femtoseconds;
            facts.waiting |= turn.boundary().waiting;
            facts.no_progress |= turn.boundary().no_progress;
            deadline_stop_seen |= turn.boundary().deadline_stop;
            facts.uncertain |= turn.boundary().uncertain;
            // quantum D12: the grant reports the last boundary's quantum facts,
            // and a counted sync at a turn boundary ends a non-terminal grant.
            // The count before this boundary is kept for the comparison the
            // `Exit::Absent` arm makes, because F2 can sync inside
            // `observe_exit` and refresh the boundary's count.
            let syncs_before = facts.quantum_syncs;
            facts.record_quantum(turn.boundary().quantum);

            // A completed Hart outcome is accounted before fallible observer
            // delivery: a commit-log write cannot unretire or drop a committed
            // transition (ADR-0004 §4.3/§5.1).
            let completed = matches!(
                turn.hart().outcome,
                StepOutcome::InstructionRetired(_)
                    | StepOutcome::InstructionInProgress(_)
                    | StepOutcome::TrapEntered(_)
                    | StepOutcome::DebugHalted {
                        completed_turn: true,
                        ..
                    }
            );
            if completed {
                control.complete_turn();
            }
            if let Some(message) = self.deliver(&turn) {
                return self.finish_failure(
                    machine,
                    facts,
                    start_fs,
                    host_elapsed_start,
                    max_end_fs,
                    control.cycles(),
                    last_slot && completed,
                    message,
                    false,
                );
            }
            match &turn.hart().outcome {
                StepOutcome::SimulatorFailure(failure) => {
                    // A started failed slot consumes its budget but completes no
                    // turn, and it never becomes a guest exit or passing result.
                    let message = format_failure(failure);
                    let unknown = turn.boundary().uncertain;
                    return self.finish_failure(
                        machine,
                        facts,
                        start_fs,
                        host_elapsed_start,
                        max_end_fs,
                        control.cycles(),
                        false,
                        message,
                        unknown,
                    );
                }
                StepOutcome::Waiting => {
                    // A parked wait retires nothing here: the WFI transition that
                    // completed is already counted, and a wait that starts no
                    // turn consumes no budget slot (ADR-0004 §7.1).  A jump that
                    // left too little slack for the wake turn ends the step, and
                    // the refused bound is reported like any other blocked turn.
                    control.refund_uncompleted_slot();
                    if turn.wake_blocked() {
                        facts.deadline_blocked = true;
                        facts.candidate_bound_fs = wake_bound_ticks.saturating_mul(period);
                    }
                    break;
                }
                StepOutcome::DebugHalted {
                    completed_turn: false,
                    ..
                } => {
                    control.refund_uncompleted_slot();
                    return self.finish_failure(
                        machine,
                        facts,
                        start_fs,
                        host_elapsed_start,
                        max_end_fs,
                        control.cycles(),
                        false,
                        "the Hart is halted in Debug Mode and no debugger can resume it".into(),
                        false,
                    );
                }
                StepOutcome::InstructionRetired(_)
                | StepOutcome::InstructionInProgress(_)
                | StepOutcome::TrapEntered(_)
                | StepOutcome::DebugHalted {
                    completed_turn: true,
                    ..
                } => {}
            }
            match self.observe_exit(machine, &mut turn) {
                Exit::Code(code) => {
                    facts.turns = self.facts.turns + control.cycles();
                    facts.committed_end_fs = self.grant_end_fs(machine)?;
                    facts.consumed_fs = facts.committed_end_fs - facts.committed_start_fs;
                    facts.host_elapsed_fs = self.grant_host_elapsed(machine, host_elapsed_start);
                    let caller_end = caller_now(facts.consumed_fs)?;
                    // A terminal exit does not discard coincident bound facts.
                    facts.budget_exhausted = !control.may_execute();
                    finalize_horizon(&mut facts, caller_end, max_end_fs, false);
                    self.refresh_quantum_syncs(machine, &mut facts)?;
                    self.commit_run(facts, caller_end, RunState::Exited, code)?;
                    return Ok(());
                }
                Exit::Absent => {
                    // quantum D12: a counted sync at a turn boundary ends the
                    // grant before another turn starts, so the next grant's
                    // transactions begin at the anchor again and `E` stays `C`
                    // for a whole grant.  A terminal exit and a waiting
                    // settlement keep their own exits, and a jump-ended grant
                    // is `waiting`'s.  This comparison reads the boundary the
                    // F2 helper may have refreshed, so a sync that a non-zero
                    // RAM `tohost` sample triggered ends its own grant too.
                    let synced = turn
                        .boundary()
                        .quantum
                        .is_some_and(|quantum| quantum.syncs > syncs_before);
                    facts.record_quantum(turn.boundary().quantum);
                    if synced {
                        facts.quantum_sync = true;
                        facts.budget_exhausted = !control.may_execute();
                        break;
                    }
                }
                Exit::HostFailure(message) => {
                    return self.finish_failure(
                        machine,
                        facts,
                        start_fs,
                        host_elapsed_start,
                        max_end_fs,
                        control.cycles(),
                        last_slot,
                        message,
                        false,
                    );
                }
            }
        }

        facts.committed_end_fs = self.grant_end_fs(machine)?;
        facts.consumed_fs = facts.committed_end_fs - facts.committed_start_fs;
        facts.host_elapsed_fs = self.grant_host_elapsed(machine, host_elapsed_start);
        facts.turns = self.facts.turns + control.cycles();
        let caller_end = caller_now(facts.consumed_fs)?;
        finalize_horizon(&mut facts, caller_end, max_end_fs, deadline_stop_seen);
        self.refresh_quantum_syncs(machine, &mut facts)?;
        self.commit_run(facts, caller_end, RunState::Running, 0)?;
        Ok(())
    }

    /// quantum F7: sync the pending local offset and read the committed end.
    ///
    /// Every grant return goes through this one helper, before facts are
    /// reported, so `committed_end_fs` and `consumed_fs` are post-sync and the
    /// caller's `wait(consumed_fs - host_elapsed_fs)` still ends its clock at
    /// `committed_end_fs` (nb D5).  The sync is the bus-lock update alone: the
    /// Hart sees no further turn in this grant, so nothing needs republishing.
    /// A no-op sync is not counted (quantum D3).
    fn grant_end_fs(&self, machine: &OwnedMachine) -> Result<u64, ApiError> {
        machine
            .commit_local_time(true)
            .map_err(MachineRefusal::status)?;
        let period = self.period.femtoseconds().as_u64();
        let now = machine.platform_mtime().map_err(MachineRefusal::status)?;
        now.checked_mul(period)
            .ok_or_else(|| ApiError::new(Status::TimeAuthority, "the committed time overflows"))
    }

    /// nb D5: this grant's host elapsed total `W`.
    ///
    /// It is the increase of the generation's host elapsed total from the
    /// grant's start to its return, never the cumulative value, and every
    /// returned grant reports it.  Each counted transaction lands in a turn of
    /// the same grant and its charge is at least its `e`, so `W <= consumed_fs`
    /// and a host that waits `consumed_fs - host_elapsed_fs` ends its clock at
    /// `committed_end_fs`.
    fn grant_host_elapsed(&self, machine: &OwnedMachine, host_elapsed_start: u64) -> u64 {
        machine.transport_host_elapsed_femtoseconds() - host_elapsed_start
    }

    /// quantum D12: report the sync count read after the grant-return sync.
    ///
    /// The four reported quantum facts otherwise keep the grant's last boundary
    /// values, including `reached`, which a forced sync does not change.
    fn refresh_quantum_syncs(
        &self,
        machine: &OwnedMachine,
        facts: &mut GrantFacts,
    ) -> Result<(), ApiError> {
        let Some(boundary) = machine
            .quantum_facts(false)
            .map_err(MachineRefusal::status)?
        else {
            return Ok(());
        };
        facts.quantum_ticks = boundary.ticks;
        facts.interrupt_latency_bound_ticks = boundary.interrupt_latency_bound_ticks;
        facts.quantum_syncs = boundary.syncs;
        Ok(())
    }

    /// Records one non-terminal grant boundary and the caller's committed time.
    fn commit_run(
        &mut self,
        facts: GrantFacts,
        caller_end: u64,
        state: RunState,
        code: u32,
    ) -> Result<(), ApiError> {
        self.facts = facts;
        self.state = state;
        self.exit_code = code;
        self.caller_committed_fs = Some(caller_end);
        Ok(())
    }

    /// Asserts or deasserts one PLIC external interrupt source level between
    /// grants (`1..SYSTEM_BUS_PLIC_NUM_SOURCES`).
    pub(crate) fn set_external_irq(&mut self, source_id: u32, level: bool) -> Result<(), ApiError> {
        if source_id == 0 || source_id >= SYSTEM_BUS_PLIC_NUM_SOURCES {
            return Err(ApiError::new(
                Status::InvalidArgument,
                format!(
                    "invalid PLIC external interrupt source {source_id}; valid sources are 1..{}",
                    SYSTEM_BUS_PLIC_NUM_SOURCES
                ),
            ));
        }
        if self.state != RunState::Running {
            return Err(self.terminal_error());
        }
        let result = {
            let machine = self
                .machine
                .as_ref()
                .ok_or(ApiError::status(Status::NoImage))?;
            machine.set_external_irq(source_id, level)
        };
        result.map_err(|error| self.refusal(error))
    }

    /// Pushes one host-to-guest byte into the UART window's receive direction
    /// between grants.
    pub(crate) fn uart_receive(&mut self, byte: u8) -> Result<(), ApiError> {
        if self.state != RunState::Running {
            return Err(self.terminal_error());
        }
        let result = {
            let machine = self
                .machine
                .as_ref()
                .ok_or(ApiError::status(Status::NoImage))?;
            machine.receive_uart(byte)
        };
        result.map_err(|error| self.refusal(error))
    }

    /// Writes one 64-bit host-to-guest value to the installed image's
    /// RAM-resident `fromhost` doubleword between grants.
    pub(crate) fn write_fromhost(&mut self, value: u64) -> Result<(), ApiError> {
        if self.state != RunState::Running {
            return Err(self.terminal_error());
        }
        let result = {
            let machine = self
                .machine
                .as_ref()
                .ok_or(ApiError::status(Status::NoImage))?;
            machine.write_fromhost(value)
        };
        result.map_err(|error| self.refusal(error))
    }

    /// Reads the installed image's RAM-resident `fromhost` doubleword between
    /// grants.
    pub(crate) fn read_fromhost(&mut self) -> Result<u64, ApiError> {
        if self.state != RunState::Running {
            return Err(self.terminal_error());
        }
        let result = {
            let machine = self
                .machine
                .as_ref()
                .ok_or(ApiError::status(Status::NoImage))?;
            machine.read_fromhost()
        };
        result.map_err(|error| self.refusal(error))
    }

    /// Reinstalls the image through the Machine's own reset lifecycle.
    ///
    /// An ordinary reset (running, drained or failed) uses the composition's
    /// coordinated fresh reset: it quiesces, zero-fills the RAM window and
    /// republishes the same image, so the installed generation is replaced
    /// rather than silently reused (ADR-0003 §3).
    ///
    /// After an unknown completion the poisoned composition is never resumed,
    /// rewired or force-drained.  Its transport is resolved by the target's
    /// transport-reset acknowledgement, which a fresh composition obtains while
    /// it zero-fills and reinstalls (dev-plan D6), and the failed domain stays
    /// quarantined exactly as the Machine's own teardown records it.  A target
    /// that withholds the acknowledgement keeps the handle unusable.
    pub(crate) fn reset(&mut self) -> Result<(), ApiError> {
        if self.machine.is_none() {
            return Err(ApiError::status(Status::NoImage));
        }
        // A refused reset leaves the session exactly as it was: the failed
        // Machine stays installed (and quarantined), so a host that later
        // obtains the target's acknowledgement can retry.
        if self.unknown {
            let fresh =
                OwnedMachine::new(self.config.clone(), self.image.clone()).map_err(|error| {
                    ApiError::new(
                        Status::Machine,
                        format!("cannot reset the Machine: {error}"),
                    )
                })?;
            self.tohost = fresh.selected_tohost();
            self.machine = Some(fresh);
        } else {
            self.machine
                .as_mut()
                .ok_or(ApiError::status(Status::NoImage))?
                .fresh_reset()
                .map_err(|error| {
                    ApiError::new(
                        Status::Machine,
                        format!("cannot reset the Machine: {error}"),
                    )
                })?;
        }
        self.facts = GrantFacts::default();
        self.state = RunState::Running;
        self.exit_code = 0;
        self.failure = None;
        self.unknown = false;
        self.caller_committed_fs = None;
        Ok(())
    }

    /// Delivers one completed Hart transition to the commit log.
    ///
    /// An observer failure is a control fact: it ends the run and retains the
    /// committed transition, never rewrites it.
    fn deliver(&mut self, turn: &MachineTurn) -> Option<String> {
        let logger = self.logger.as_mut()?;
        turn.deliver(logger)
            .err()
            .map(|error| format!("commit log reporting failure: {error}"))
    }

    /// Decodes a terminal guest signal, retaining the code before clearing it.
    ///
    /// Only RAM-resident signals are polled through the selected RAM slot.  A
    /// failed or short debug transport while polling or clearing is a host
    /// failure, never a silent absence and never a guest exit (dev-plan D6), so
    /// it is returned for failure classification with the completed transition
    /// and its consumed time intact.
    fn observe_exit(&mut self, machine: &mut OwnedMachine, turn: &mut MachineTurn) -> Exit {
        let htif = turn
            .events()
            .iter()
            .filter_map(|event| match event {
                PlatformEvent::HtifWrite(value) => try_extract_exit_code(*value),
                PlatformEvent::SysconPoweroff(code) => Some(*code),
                PlatformEvent::SysconReset => Some(0),
                _ => None,
            })
            .find(|code| *code != u32::MAX);
        if let Some(code) = htif {
            return Exit::Code(code);
        }
        if !turn.hart().control.retired {
            return Exit::Absent;
        }
        let tohost = self.tohost;
        machine.observe_tohost(turn, tohost);
        // quantum F2: a non-zero RAM `tohost` value syncs before the exit rule
        // decodes it; the sample itself is RAM and does not depend on time.
        if let Err(error) = machine.sync_after_tohost(turn) {
            return Exit::HostFailure(format!("tohost sync failed: {error}"));
        }
        let Some(sample) = turn.tohost() else {
            return Exit::Absent;
        };
        let observed = match &sample.value {
            Ok(value) => *value,
            Err(error) => {
                return if is_host_view_failure(error) {
                    Exit::HostFailure(format!("tohost read failed: {error}"))
                } else {
                    Exit::Absent
                };
            }
        };
        let (code, clear_error) =
            RunControl::take_ram_exit(observed, || machine.clear_signal(turn, tohost, false));
        if let Some(error) = clear_error.filter(is_host_view_failure) {
            return Exit::HostFailure(format!("tohost clear failed: {error}"));
        }
        code.map_or(Exit::Absent, Exit::Code)
    }

    /// Populates `committed_end_fs`, `consumed_fs`, and `host_elapsed_fs` for
    /// a grant return and enforces the nb D5 invariant
    /// `host_elapsed_fs <= consumed_fs` before any grant facts are published.
    fn finalize_grant_times(
        &self,
        machine: &OwnedMachine,
        facts: &mut GrantFacts,
        host_elapsed_start: u64,
    ) -> Result<(), ApiError> {
        if machine.transport_host_elapsed_overflowed() {
            return Err(ApiError::new(
                Status::TimeAuthority,
                "the grant's host elapsed time overflows u64 femtoseconds",
            ));
        }
        facts.committed_end_fs = self.grant_end_fs(machine)?;
        facts.consumed_fs = facts
            .committed_end_fs
            .checked_sub(facts.committed_start_fs)
            .ok_or_else(|| {
                ApiError::new(
                    Status::TimeAuthority,
                    "the grant's committed time moved backwards",
                )
            })?;
        facts.host_elapsed_fs = self.grant_host_elapsed(machine, host_elapsed_start);
        if facts.consumed_fs < facts.host_elapsed_fs {
            return Err(ApiError::new(
                Status::TimeAuthority,
                format!(
                    "the grant's committed time ({} fs) cannot represent its host elapsed time ({} fs)",
                    facts.consumed_fs, facts.host_elapsed_fs
                ),
            ));
        }
        Ok(())
    }

    /// Classifies a terminal failure and records it as the grant result.
    // The grant window and the Machine are both required: the caller's clock
    // and the horizon are not derivable from the Machine cursor.
    #[allow(clippy::too_many_arguments)]
    fn finish_failure(
        &mut self,
        machine: &mut OwnedMachine,
        mut facts: GrantFacts,
        start_fs: u64,
        host_elapsed_start: u64,
        max_end_fs: u64,
        completed_turns: u64,
        budget_exhausted: bool,
        message: String,
        unknown: bool,
    ) -> Result<(), ApiError> {
        let accounted = (|| -> Result<u64, ApiError> {
            self.finalize_grant_times(machine, &mut facts, host_elapsed_start)?;
            facts.turns = self.facts.turns + completed_turns;
            facts.failed = true;
            facts.uncertain |= unknown;
            facts.budget_exhausted |= budget_exhausted;
            // The caller's grant context, not the Machine cursor, gives its
            // committed time; the coincident horizon facts are retained too.  A
            // failed attempt never adds `budget_exhausted` merely because it used
            // the last slot (ADR-0004 §7.1).
            start_fs
                .checked_add(facts.consumed_fs)
                .ok_or_else(|| ApiError::new(Status::TimeAuthority, "the caller clock overflows"))
        })();
        let caller_end = match accounted {
            Ok(caller_end) => caller_end,
            Err(error) => {
                // Never publish inconsistent grant facts, but still record the
                // terminal failure on the session so result/diagnostic queries
                // and subsequent grants observe the failed Machine.
                let combined = match error.message() {
                    Some(detail) => format!("{message}; {detail}"),
                    None => message,
                };
                self.state = RunState::Failed;
                self.exit_code = 0;
                self.unknown = unknown;
                self.failure = Some(combined);
                return Err(error);
            }
        };
        finalize_horizon(&mut facts, caller_end, max_end_fs, false);
        self.refresh_quantum_syncs(machine, &mut facts)?;
        self.facts = facts;
        self.state = RunState::Failed;
        self.exit_code = 0;
        self.caller_committed_fs = Some(caller_end);
        self.unknown = unknown;
        self.failure = Some(message);
        Ok(())
    }

    /// The API error for a grant attempted on an already terminal run.
    fn terminal_error(&self) -> ApiError {
        match (&self.failure, self.unknown) {
            (message, true) => ApiError::new(
                Status::UnknownCompletion,
                message
                    .clone()
                    .unwrap_or_else(|| "the transport has an unknown completion; reset it".into()),
            ),
            (Some(message), false) => ApiError::new(
                Status::Machine,
                format!("the run already ended ({message}); reset before another grant"),
            ),
            (None, false) => ApiError::new(
                Status::Machine,
                "the run already ended; reset before another grant",
            ),
        }
    }

    /// Classifies one Machine refusal.
    fn refusal(&mut self, error: MachineError) -> ApiError {
        let refusal = MachineRefusal::new(error);
        if refusal.status == Status::UnknownCompletion {
            self.unknown = true;
            self.state = RunState::Failed;
            self.failure = Some(refusal.message.clone());
        }
        refusal.into()
    }
}

/// One Machine error as an API status plus its diagnostic.
struct MachineRefusal {
    status: Status,
    message: String,
}

impl MachineRefusal {
    fn new(error: MachineError) -> Self {
        let status = match &error {
            MachineError::UnknownCompletion
            | MachineError::Memory(crate::memory::MemoryError::Unknown(_)) => {
                Status::UnknownCompletion
            }
            MachineError::InvalidExternalIrq(_) => Status::InvalidArgument,
            MachineError::NoImage => Status::NoImage,
            MachineError::Placement(_)
            | MachineError::UnsupportedTransport
            | MachineError::NoUart
            | MachineError::NoPlic
            | MachineError::NoRamFromhost => Status::Config,
            _ => Status::Machine,
        };
        Self {
            status,
            message: error.to_string(),
        }
    }

    fn status(error: MachineError) -> ApiError {
        Self::new(error).into()
    }
}

impl From<MachineRefusal> for ApiError {
    fn from(refusal: MachineRefusal) -> Self {
        ApiError::new(refusal.status, refusal.message)
    }
}

/// Formats one Hart-owned simulator failure for the host diagnostic.
fn format_failure(failure: &SimulatorFailure) -> String {
    format!("{:?}: {}", failure.kind, failure.message)
}

/// The composition one C-ABI handle uses.
///
/// The C ABI is a hosting adapter for the native Platform; a caller-supplied
/// TLM target becomes that Platform's selected RAM slot (dev-plan D2).
pub(crate) fn native_config() -> MachineConfig {
    MachineConfig::new(crate::machine::PlatformKind::Native)
}

/// One declared Platform tick period, validated.
pub(crate) fn tick_period(femtoseconds: u64) -> Result<TickPeriod, ApiError> {
    if femtoseconds == 0 {
        return Err(ApiError::new(
            Status::InvalidArgument,
            "the tick period must be positive",
        ));
    }
    Ok(TickPeriod::new(Femtoseconds::new(femtoseconds)))
}

/// Validates a selected quantum before a Machine is built (quantum D2).
///
/// The Machine itself is built later, at load, so `ruscv_machine_create` runs
/// the same rules here: a quantum needs the TLM route, a suspending target
/// cannot select one (nb D6), and `(Q + t + 1) x tick_period` must be
/// representable as `u64` femtoseconds, where `t` is the target's conservative
/// turn completion bound.  `Q` = 0 accepts everything accepted today.  A NULL
/// table selects the native route, which has no local offset to bound, so it
/// cannot select a quantum.
pub(crate) fn validate_quantum(
    quantum: u64,
    target: Option<&CBlockingTarget>,
    period: TickPeriod,
    isa: crate::machine::IsaProfile,
    extensions: Option<&crate::ext::ExtensionRegistry>,
) -> Result<(), ApiError> {
    if quantum == 0 {
        return Ok(());
    }
    let Some(target) = target else {
        return Err(ApiError::new(
            Status::Config,
            "a quantum needs a TLM RAM target; a NULL target selects the native route, which has \
             no local offset to bound",
        ));
    };
    // nb D6: host time passing inside a grant would stop the kernel's clock
    // from being the quantum anchor `E` for the whole grant, which the Machine
    // refuses too; create refuses it before an image is installed.
    if target.suspends_host_time() {
        return Err(ApiError::new(
            Status::Config,
            format!(
                "a suspending target cannot select the quantum of {quantum} ticks: host time \
                 passing inside a grant would stop the kernel's clock from being the quantum \
                 anchor for the whole grant"
            ),
        ));
    }
    let turn_bound = TurnCompletionBound::new_for_composition(
        target.declared_max_delay(),
        period,
        isa,
        extensions,
    )
    .map_err(|error| {
        ApiError::new(
            Status::Config,
            format!(
                "the target's declared per-transaction maximum delay {} fs is not \
                 representable under the declared tick period: {error}",
                target.declared_max_delay().as_u64()
            ),
        )
    })?
    .ticks();
    let period_fs = period.femtoseconds().as_u64();
    let represented = quantum
        .checked_add(turn_bound)
        .and_then(|sum| sum.checked_add(1))
        .and_then(|sum| sum.checked_mul(period_fs));
    if represented.is_none() {
        return Err(ApiError::new(
            Status::Config,
            format!(
                "quantum {quantum} ticks plus the route's turn completion bound of \
                 {turn_bound} ticks cannot be represented under the declared tick period of \
                 {period_fs} fs"
            ),
        ));
    }
    Ok(())
}

/// Validates a target's declared maximum before a Machine is built.
pub(crate) fn validate_target(
    target: &CBlockingTarget,
    period: TickPeriod,
    isa: crate::machine::IsaProfile,
    extensions: Option<&crate::ext::ExtensionRegistry>,
) -> Result<(), ApiError> {
    TurnCompletionBound::new_for_composition(target.declared_max_delay(), period, isa, extensions)
        .map(|_| ())
        .map_err(|error| {
            ApiError::new(
                Status::Config,
                format!(
                    "the target's declared per-transaction maximum delay {} fs is not \
                     representable under the declared tick period: {error}",
                    target.declared_max_delay().as_u64()
                ),
            )
        })
}
