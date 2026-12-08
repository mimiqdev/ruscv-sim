//! Run control shared by the native and flat Runners.

use crate::core::SimulatorFailure;
use crate::memory::MemoryError;

use super::*;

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
pub(super) enum RunDecision<E> {
    Continue,
    GuestExit(u32),
    Timeout,
    ExecutionError(E),
}

pub(super) fn format_failure(failure: SimulatorFailure) -> String {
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

    /// Remaining execution slots in the budget.
    pub(crate) fn remaining_slots(&self) -> u64 {
        self.max_cycles.saturating_sub(self.started_slots)
    }

    /// Account for `count` retired instructions executed in a fast batch.
    pub(crate) fn advance_fast_batch(&mut self, count: u64) {
        debug_assert!(count <= self.remaining_slots());
        self.started_slots += count;
        self.cycles += count;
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
    pub(super) fn retire(&mut self) {
        self.start_slot();
        self.complete_turn();
    }

    /// Decide whether execution may begin (including the zero-budget case).
    pub(super) fn start<E>(&self) -> RunDecision<E> {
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
    pub(super) fn after_completed<E>(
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
    pub(super) fn after_step<E>(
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
    pub(super) fn timeout_message(&self) -> String {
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
