//! The ruscv-sim adapter that maps one physical access onto one blocking
//! transaction (dev-plan D3/D4/D6).
//!
//! The adapter owns every classification rule:
//!
//! * one [`PhysicalRequest`] becomes at most one `b_transport` call, never a
//!   split, merge or retry; a Hart fetch or load a cached grant covers copies
//!   through the target's pointer instead (direct-memory D4);
//! * a changed payload or a left-incomplete status is a protocol failure;
//! * the four fault statuses are guest-visible target faults, generic error is
//!   a host failure, and an unknown flag, panic or non-zero annotation is
//!   never silently accepted;
//! * an unknown completion poisons the transport, so no further access is
//!   issued until [`TlmRamAdapter::transport_reset`] obtains the target's
//!   acknowledgement;
//! * every completed write and AMO is recorded before the response returns
//!   (ADR-0002 §6 committed-write visibility).

use super::direct_mem::DirectMemRegions;
use super::{
    BlockingCommand, BlockingDebug, BlockingDirectMemAccess, BlockingDirectMemGrant,
    BlockingDirectMemQuery, BlockingDirectMemResponse, BlockingExtension, BlockingInitiator,
    BlockingResponseStatus, BlockingTarget, BlockingTransaction, DelayConversionError,
    Femtoseconds, TickPeriod, TurnCompletionBound,
};
use crate::physical::{
    AtomicBackendResult, AtomicRequest, AtomicResponse, PhysicalAccessKind, PhysicalBackendError,
    PhysicalBackendResult, PhysicalRequest, PhysicalRequestDescriptor, PhysicalResponse,
    PhysicalResponseBytes, PhysicalResponseCompletion, PhysicalTargetRejectionReason,
    MAX_PHYSICAL_ACCESS_BYTES,
};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};

/// One selectable TLM RAM route over a shared blocking target.
pub(crate) struct TlmRamAdapter {
    target: Arc<dyn BlockingTarget>,
    /// The Machine's declared Platform tick period for delay conversion.
    period: TickPeriod,
    /// The target's declared per-transaction maximum, read once at
    /// construction so the response limit and the turn bound use one snapshot.
    declared_max: Femtoseconds,
    /// The target's declared maximum delay reserved by one guest turn.
    bound: TurnCompletionBound,
    /// nb D2: whether this target lets host time pass, read once at
    /// construction.  Only such a target may report host elapsed time, and only
    /// for a charged transaction whose terms this adapter then checks.
    suspends: bool,
    /// quantum D11: whether a quantum is selected at all.  It is a build-time
    /// property of the Platform, not a per-turn value, because a transaction's
    /// offset is zero whenever the quantum is off -- including a turn that has
    /// already charged delay, which is why the per-turn base cannot decide it.
    quantum: bool,
    /// The cached grants, when direct memory is selected (direct-memory D4/D8).
    /// `None` means the adapter issues no query and ignores every hint.
    /// Dropping the adapter drops the cache, which is the teardown rule; the
    /// target's registration becomes inert because it holds only a weak handle.
    direct: Option<Arc<DirectMemRegions>>,
    state: Mutex<AdapterState>,
}

#[derive(Debug, Default)]
struct AdapterState {
    /// Why the transport can no longer issue a transaction, if it cannot.
    poisoned: Option<String>,
    /// Monotonic count of completed writes and AMOs.
    committed_writes: u64,
    /// True while a guest load-reserved's reservation may be live: the
    /// store-suspension gate of direct-memory D7.  A target's store-conditional
    /// check reads committed-write versions that a direct store never updates,
    /// so while this is set every store takes `b_transport` and the target
    /// records it.  A conclusive guest store-conditional clears it; a faulted
    /// one leaves it set, because the Hart keeps its reservation.
    writes_suspended: bool,
    /// Exact running total of charged guest-turn delay in femtoseconds.
    delay: Femtoseconds,
    /// nb D4: exact running total of the host elapsed time `e` reported by the
    /// transactions this adapter counted.  A transaction outside the guest-turn
    /// window adds nothing, so debug work never enters it.
    host_elapsed: Femtoseconds,
    /// Set when a counted transaction reported nonzero host elapsed time that
    /// could not be represented in the adapter's u64 time totals.
    host_elapsed_overflow: bool,
    /// True between [`TlmRamAdapter::begin_turn`] and its take/discard.
    /// Only an active guest turn charges Platform time; debug work is dropped.
    active: bool,
    /// Delay converted since the last turn boundary.
    pending: PendingDelay,
}

/// Delay accumulated since the last turn boundary.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PendingDelay {
    /// Converted Platform ticks.
    pub(crate) ticks: u64,
    /// Exact annotated femtoseconds.
    pub(crate) femtoseconds: Femtoseconds,
}

/// One access whose annotated delay is being accounted.
#[derive(Clone, Copy)]
enum DelayAccess {
    Physical(crate::physical::PhysicalAccessKind),
    Atomic(crate::physical::AtomicAccessKind),
    /// delay D4: one Hart device response charged through this same ledger.
    Device,
}

impl DelayAccess {
    fn label(self) -> String {
        match self {
            Self::Physical(kind) => format!("{kind:?}"),
            Self::Atomic(kind) => format!("atomic {kind:?}"),
            Self::Device => "device".to_string(),
        }
    }
}

/// The request identity and diagnostic label of one target response, as the
/// nb D4 response helper needs them.
#[derive(Clone, Copy)]
struct ResponsePath {
    /// The access this response answers, for the delay and rule diagnostics.
    access: DelayAccess,
    /// `"request"` on the plain path, `"atomic request"` for an envelope.
    subject: &'static str,
    /// The start address the payload must still report (nb D4 step 2).
    address: u64,
    /// The command the payload must still report.
    command: BlockingCommand,
    /// The transfer length the payload must still report.
    length: usize,
}

impl TlmRamAdapter {
    /// Wraps one shared blocking target under the Machine's declared tick
    /// period (dev-plan D7).
    ///
    /// The target's declared per-transaction maximum must be representable in
    /// that period; an overflowing or malformed bound is a configuration
    /// failure before any access is issued.
    ///
    /// With direct memory selected the adapter registers its own invalidation
    /// handle with the target here, before its first transport reset, and keeps
    /// one dedicated direct-memory lock for the cached grants (direct-memory
    /// D8/D9).
    pub(crate) fn with_tick_period(
        target: Arc<dyn BlockingTarget>,
        period: TickPeriod,
        direct_mem: bool,
        quantum: bool,
    ) -> Result<Self, DelayConversionError> {
        let declared_max = target.declared_max_delay();
        let bound = TurnCompletionBound::new(declared_max, period)?;
        let suspends = target.suspends_host_time();
        let direct = if direct_mem {
            let regions = DirectMemRegions::new();
            target.register_direct_mem_invalidator(regions.invalidator());
            Some(regions)
        } else {
            None
        };
        Ok(Self {
            target,
            period,
            declared_max,
            bound,
            suspends,
            quantum,
            direct,
            state: Mutex::new(AdapterState::default()),
        })
    }

    /// Wraps one shared blocking target with a per-ISA-profile turn completion bound.
    #[allow(dead_code)]
    pub(crate) fn with_tick_period_and_isa(
        target: Arc<dyn BlockingTarget>,
        period: TickPeriod,
        direct_mem: bool,
        quantum: bool,
        isa: crate::isa::IsaProfile,
    ) -> Result<Self, DelayConversionError> {
        Self::with_tick_period_and_composition(target, period, direct_mem, quantum, isa, None)
    }

    /// Wraps one shared blocking target with a composition-derived turn completion bound under `Sv39`.
    #[allow(dead_code)]
    pub(crate) fn with_tick_period_and_composition(
        target: Arc<dyn BlockingTarget>,
        period: TickPeriod,
        direct_mem: bool,
        quantum: bool,
        isa: crate::isa::IsaProfile,
        extensions: Option<&crate::ext::ExtensionRegistry>,
    ) -> Result<Self, DelayConversionError> {
        Self::with_tick_period_and_composition_with_paging(
            target,
            period,
            direct_mem,
            quantum,
            isa,
            crate::isa::MaxPagingMode::Sv39,
            extensions,
        )
    }

    /// Wraps one shared blocking target with a composition- and paging-derived turn completion bound.
    #[allow(dead_code)]
    pub(crate) fn with_tick_period_and_composition_with_paging(
        target: Arc<dyn BlockingTarget>,
        period: TickPeriod,
        direct_mem: bool,
        quantum: bool,
        isa: crate::isa::IsaProfile,
        max_paging: crate::isa::MaxPagingMode,
        extensions: Option<&crate::ext::ExtensionRegistry>,
    ) -> Result<Self, DelayConversionError> {
        Self::with_tick_period_and_composition_with_paging_and_hypervisor(
            target, period, direct_mem, quantum, isa, max_paging, false, extensions,
        )
    }

    /// Wraps one shared blocking target with a composition-, paging-, and
    /// hypervisor-derived turn completion bound.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_tick_period_and_composition_with_paging_and_hypervisor(
        target: Arc<dyn BlockingTarget>,
        period: TickPeriod,
        direct_mem: bool,
        quantum: bool,
        isa: crate::isa::IsaProfile,
        max_paging: crate::isa::MaxPagingMode,
        hypervisor: bool,
        extensions: Option<&crate::ext::ExtensionRegistry>,
    ) -> Result<Self, DelayConversionError> {
        let bound = TurnCompletionBound::new_for_composition_with_paging_and_hypervisor(
            target.declared_max_delay(),
            period,
            isa,
            max_paging,
            hypervisor,
            extensions,
        )?;
        let mut adapter = Self::with_tick_period(target, period, direct_mem, quantum)?;
        adapter.bound = bound;
        Ok(adapter)
    }

    /// Opens one guest turn's delay accounting.
    pub(crate) fn begin_turn(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.pending = PendingDelay::default();
            state.active = true;
        }
    }

    /// One guest turn's conservative completion bound in Platform ticks.
    pub(crate) fn turn_completion_bound_ticks(&self) -> u64 {
        self.bound.ticks()
    }

    /// Consumes the guest turn's accumulated delay into Platform time
    /// accounting and returns it once.
    ///
    /// The per-transaction and per-turn limits are enforced where the response
    /// arrives, so this step cannot fail and never discards known elapsed
    /// time: an overshooting or overflowing response fails the access that
    /// produced it, and the failed turn still consumes the delay accumulated
    /// before it (ADR-0004 §5.3).
    pub(crate) fn take_turn_delay(&self) -> PendingDelay {
        match self.state.lock() {
            Ok(mut state) => {
                state.active = false;
                std::mem::take(&mut state.pending)
            }
            Err(_) => PendingDelay::default(),
        }
    }

    /// The open turn's pending ticks, read without consuming them.
    #[cfg(test)]
    pub(crate) fn pending_ticks(&self) -> u64 {
        self.state.lock().unwrap().pending.ticks
    }

    /// delay D4: charges one device response's annotated delay.
    ///
    /// This is the one crate-internal entry the device path uses, so a device
    /// charge runs the same conversion, debug-window rule, round-up,
    /// declared-maximum overshoot check, turn bound, pending amount and
    /// generation total as a guest-RAM response; there is no second ledger and
    /// no second accounting path.
    ///
    /// `counted` is true for a Hart access and false for debug-inbound work,
    /// exactly as [`Self::account_delay`] takes it.  A Hart access outside an
    /// open guest turn (Debug Mode Hart-port work) is validated by the same
    /// call and accumulates nothing, because the turn window is closed.
    pub(crate) fn charge_device_delay(
        &self,
        address: u64,
        delay: Femtoseconds,
        counted: bool,
    ) -> Result<(), PhysicalBackendError> {
        match self.state.lock() {
            Ok(mut state) => self.account_delay(
                &mut state,
                address,
                delay,
                counted,
                DelayAccess::Device,
                Femtoseconds::ZERO,
            ),
            Err(_) => Err(PhysicalBackendError::host(
                "TLM adapter state lock is poisoned",
            )),
        }
    }

    /// Drops the delay validated since the last boundary without charging
    /// Platform time.
    ///
    /// SBA and Debug Mode RAM accesses (including program-buffer execution)
    /// are converted and validated the same way, but the 2026-10-28 and
    /// 2026-10-30 ADR-0004 amendments keep them out of Platform time.
    pub(crate) fn discard_turn_delay(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.pending = PendingDelay::default();
            state.active = false;
        }
    }

    /// Number of completed writes and AMOs recorded for committed-write
    /// visibility.  A direct store is one of them (direct-memory D7).
    #[cfg(test)]
    pub(crate) fn committed_write_version(&self) -> u64 {
        match self.state.lock() {
            Ok(state) => state.committed_writes,
            Err(_) => 0,
        }
    }

    /// Exact total charged guest-turn delay accepted so far.
    pub(crate) fn consumed_delay(&self) -> Femtoseconds {
        match self.state.lock() {
            Ok(state) => state.delay,
            Err(_) => Femtoseconds::ZERO,
        }
    }

    /// Exact total host elapsed time of the transactions this adapter counted
    /// (nb D4).  It is zero for a target that lets no host time pass.
    pub(crate) fn host_elapsed(&self) -> Femtoseconds {
        match self.state.lock() {
            Ok(state) => state.host_elapsed,
            Err(_) => Femtoseconds::ZERO,
        }
    }

    /// True if any counted transaction reported nonzero host elapsed time that
    /// overflowed u64 accounting totals.
    #[cfg(feature = "capi")]
    pub(crate) fn host_elapsed_overflowed(&self) -> bool {
        match self.state.lock() {
            Ok(state) => state.host_elapsed_overflow,
            Err(_) => false,
        }
    }

    /// Why the transport refuses further transactions, if it does.
    #[cfg(test)]
    pub(crate) fn poison_reason(&self) -> Option<String> {
        match self.state.lock() {
            Ok(state) => state.poisoned.clone(),
            Err(_) => Some("TLM adapter state lock is poisoned".into()),
        }
    }

    /// quantum D11: the local-time offset one transaction carries.
    ///
    /// It is the turn's `L - E` in Platform ticks, which the caller passes
    /// because committed time, the offset and the anchor live on the bus, plus
    /// the delay ticks this turn already charged, which live here.  Measuring
    /// from `E` keeps the value correct after an F1 flush, which moves `C` and
    /// `O` but not the anchor.  A `DebugInbound` request carries none: debug
    /// work never adds to `O` (quantum D4).
    fn local_offset(
        &self,
        state: &AdapterState,
        local_base_ticks: u64,
        initiator: BlockingInitiator,
    ) -> Femtoseconds {
        if initiator != BlockingInitiator::Hart || !self.quantum {
            return Femtoseconds::ZERO;
        }
        let ticks = local_base_ticks.wrapping_add(state.pending.ticks);
        // quantum D2 makes `(Q + t + 1) x tick_period` representable, and a
        // turn's `L - E` plus its delay stays under `Q + t`, so this product
        // cannot overflow under a validated selection; saturation keeps an
        // unvalidated test configuration from wrapping into a small value.
        Femtoseconds::new(ticks.saturating_mul(self.period.femtoseconds().as_u64()))
    }

    /// nb D3: whether one request is a charged transaction to a suspending
    /// target.
    ///
    /// The three facts the flag is set from are the target's declaration, a
    /// Hart initiator and the open guest-turn window.  `begin_turn` opens that
    /// window and only `Installed::turn` calls it, so Debug Mode Hart-port work
    /// (abstract command, program buffer) and system bus access run after
    /// `take_turn_delay` has closed it and never carry the flag.
    fn may_suspend(&self, state: &AdapterState, initiator: BlockingInitiator) -> bool {
        self.suspends && matches!(initiator, BlockingInitiator::Hart) && state.active
    }

    /// Classifies one target response under the six steps of nb D4 and takes
    /// its charge.
    ///
    /// This is the one site for steps 1, 2 and 4–6, shared by the plain and the
    /// atomic response path so neither can drift.  `record` is the path's step
    /// 3: the committed-write record and the direct-memory D7
    /// store-conditional gate, applied as before, after steps 1 and 2 and
    /// before the rules below, so a written `Ok` response that then fails a
    /// rule stays recorded (ADR-0002 §6).  `Ok(())` means the response passed
    /// every rule and step 6 charged it; the caller then classifies the
    /// terminal status exactly as before.
    fn classify_response(
        &self,
        state: &mut AdapterState,
        transaction: &BlockingTransaction<'_>,
        path: ResponsePath,
        unknown: Option<String>,
        record: impl FnOnce(&mut AdapterState, BlockingResponseStatus),
    ) -> Result<(), PhysicalBackendError> {
        let status = transaction.status();
        let elapsed = transaction.host_elapsed();
        let delay = transaction.response_delay();
        // nb D4: a terminal response is any non-`Incomplete` status, including
        // a guest-visible fault and a generic error.
        let terminal = status != BlockingResponseStatus::Incomplete;

        // Step 1: a target panic or the outcome-unknown flag is an unknown
        // completion, before every rule below and before the overshoot rule,
        // whatever `e`, `d` or `may_suspend` it carries.  It is charged its
        // `e`, and no later step reclassifies it.
        if let Some(reason) = unknown {
            let failure =
                self.charge_failure(state, path, elapsed, PhysicalBackendError::unknown(reason));
            self.poison(state, failure_context(&failure).to_owned());
            return Err(failure);
        }

        // Step 2: a changed request payload is today's protocol failure,
        // charged its `e`.
        if transaction.address() != path.address
            || transaction.command() != path.command
            || transaction.data_length() != path.length
        {
            let failure = PhysicalBackendError::protocol(format!(
                "blocking target changed the {} payload for {} at {:#018x}: address {:#018x}, \
                 command {}, length {} (expected address {:#018x}, command {}, length {})",
                path.subject,
                path.access.label(),
                path.address,
                transaction.address(),
                command_label(transaction.command()),
                transaction.data_length(),
                path.address,
                command_label(path.command),
                path.length,
            ));
            return Err(self.charge_failure(state, path, elapsed, failure));
        }

        // Step 3: this path's committed-write record and store-conditional
        // gate, before the rules below.
        record(state, status);

        // Step 4: the unmarked-elapsed rule.  Only a charged transaction to a
        // suspending target may report host time, so an `e` here would be time
        // the adapter could not attribute to an open guest turn.
        if !transaction.may_suspend() && !elapsed.is_zero() {
            let failure = PhysicalBackendError::protocol(format!(
                "blocking target reported {} fs of host elapsed time on a request that may not \
                 suspend for {} at {:#018x}",
                elapsed.as_u64(),
                path.access.label(),
                path.address,
            ));
            return Err(self.charge_failure(state, path, elapsed, failure));
        }

        // Step 5: the elapsed-above-delay rule.  A terminal response's `d`
        // counts from issue, so it must cover the host time the callback took.
        if terminal && elapsed > delay {
            let failure = PhysicalBackendError::protocol(format!(
                "blocking target reported {} fs of host elapsed time above its {} fs response \
                 delay for {} at {:#018x}",
                elapsed.as_u64(),
                delay.as_u64(),
                path.access.label(),
                path.address,
            ));
            return Err(self.charge_failure(state, path, elapsed, failure));
        }

        // Step 6: today's classification.  A terminal response is charged its
        // `d`, including a fault status, with today's malformed-delay and
        // overshoot checks.  An incomplete response is always charged its `e`,
        // because its annotation is still untrusted but host time that has
        // passed is a fact; its uncounted `d` still keeps today's checks.
        if terminal {
            return self.account_delay(state, path.address, delay, true, path.access, elapsed);
        }
        let charged = self.account_delay(state, path.address, elapsed, true, path.access, elapsed);
        if let Err(error) = self.account_delay(
            state,
            path.address,
            delay,
            false,
            path.access,
            Femtoseconds::ZERO,
        ) {
            return Err(append_diagnostic(error, charged.err().as_ref()));
        }
        let failure = PhysicalBackendError::protocol(format!(
            "target left {} for {} at {:#018x}",
            BlockingResponseStatus::Incomplete.name(),
            path.access.label(),
            path.address,
        ));
        Err(append_diagnostic(failure, charged.err().as_ref()))
    }

    /// device D2: only a device window publishes a device event, so a RAM
    /// target that reports one is a protocol failure of that access.
    ///
    /// The response helper has already charged the access's delay and host
    /// elapsed time and recorded a committed write, so this rule adds no
    /// charge of its own (ADR-0002 §6 stays truthful for a written `Ok`).
    fn reject_device_events(
        &self,
        transaction: &BlockingTransaction<'_>,
        path: ResponsePath,
    ) -> Result<(), PhysicalBackendError> {
        let events = transaction.device_events();
        if events.is_empty() {
            return Ok(());
        }
        Err(PhysicalBackendError::protocol(format!(
            "RAM target reported {} device event(s) for {} at {:#018x}; only a device window \
             publishes one",
            events.len(),
            path.access.label(),
            path.address,
        )))
    }

    /// Charges one rule failure's host elapsed time and returns the reported
    /// failure.
    ///
    /// The rule's own failure stays the classification.  An overshoot, turn
    /// bound or accounting error the charge raises is appended to its
    /// diagnostic, never reported in its place (nb D4).
    fn charge_failure(
        &self,
        state: &mut AdapterState,
        path: ResponsePath,
        elapsed: Femtoseconds,
        failure: PhysicalBackendError,
    ) -> PhysicalBackendError {
        match self.account_delay(state, path.address, elapsed, true, path.access, elapsed) {
            Ok(()) => failure,
            Err(error) => append_diagnostic(failure, Some(&error)),
        }
    }

    /// Converts and accounts one access's transport delay.
    ///
    /// This is the one accounting path for every charge: a `b_transport`
    /// response that annotates a delay, an incomplete or unknown response whose
    /// charge is its host elapsed time, and a direct access that charges its
    /// grant's latency, so the conversion, the debug-not-charged rule, the
    /// boundary total, the overshoot rule and the turn bound are identical
    /// (direct-memory D6, nb D4).
    ///
    /// `host_elapsed` is that transaction's `e`, which the host-elapsed total
    /// follows: a charge this call counts adds it, whichever amount was
    /// charged, and one it does not count adds nothing.
    ///
    /// The delay is accumulated before a limit is enforced, so an over-limit
    /// response still consumes its known time on the failed turn.
    fn account_delay(
        &self,
        state: &mut AdapterState,
        address: u64,
        delay: Femtoseconds,
        counted: bool,
        access: DelayAccess,
        host_elapsed: Femtoseconds,
    ) -> Result<(), PhysicalBackendError> {
        let ticks = delay.to_platform_ticks(self.period).map_err(|error| {
            PhysicalBackendError::host(format!(
                "blocking target annotated a malformed delay of {} fs for {} at {address:#018x}: \
                 {error}",
                delay.as_u64(),
                access.label()
            ))
        })?;
        if counted && state.active {
            // Accumulate this response before classifying a limit failure, so
            // a known over-limit delay is still consumed once by the failed
            // turn.  An unrepresentable total fails the access without
            // dropping delay already known.
            self.accumulate_counted(state, address, delay, ticks, access, host_elapsed)?;
        }
        if delay > self.declared_max {
            let overshoot = Femtoseconds::new(delay.as_u64() - self.declared_max.as_u64());
            return Err(PhysicalBackendError::host(format!(
                "target reported {} fs of delay for one {} transaction at {address:#018x}, above \
                 its declared per-transaction maximum of {} fs (overshoot {} fs); the turn's \
                 conservative completion bound is {} ticks",
                delay.as_u64(),
                access.label(),
                self.declared_max.as_u64(),
                overshoot.as_u64(),
                self.bound.ticks(),
            )));
        }
        if counted && state.active && state.pending.ticks > self.bound.ticks() {
            return Err(PhysicalBackendError::host(format!(
                "the turn consumed {} Platform ticks of transport delay, above its conservative \
                 completion bound of {} ticks ({} ticks per transaction x {} transactions); \
                 overshoot {} ticks",
                state.pending.ticks,
                self.bound.ticks(),
                self.bound.ticks_per_transaction(),
                self.bound.transactions(),
                state.pending.ticks - self.bound.ticks(),
            )));
        }
        Ok(())
    }

    /// Accumulates one counted transaction's delay and host elapsed time.
    ///
    /// When the reported `delay` overflows an accounting total on a suspending
    /// transaction, real host elapsed time that already passed is preserved
    /// (charged at its own tick conversion) before returning the overflow
    /// failure, so committed time and `host_elapsed` stay consistent (nb D5).
    fn accumulate_counted(
        &self,
        state: &mut AdapterState,
        address: u64,
        delay: Femtoseconds,
        ticks: u64,
        access: DelayAccess,
        host_elapsed: Femtoseconds,
    ) -> Result<(), PhysicalBackendError> {
        let Some(host_elapsed_total) = state.host_elapsed.checked_add(host_elapsed) else {
            state.host_elapsed_overflow = true;
            return Err(PhysicalBackendError::host(format!(
                "total blocking-transport host elapsed time overflowed after {} fs",
                state.host_elapsed.as_u64()
            )));
        };
        let delay_totals =
            (|| -> Result<(u64, Femtoseconds, Femtoseconds), PhysicalBackendError> {
                let pending_ticks = state.pending.ticks.checked_add(ticks).ok_or_else(|| {
                    PhysicalBackendError::host(format!(
                        "blocking-transport tick accounting overflowed while converting {} fs \
                     for {} at {address:#018x}",
                        delay.as_u64(),
                        access.label()
                    ))
                })?;
                let pending_femtoseconds = state
                    .pending
                    .femtoseconds
                    .checked_add(delay)
                    .ok_or_else(|| {
                        PhysicalBackendError::host(format!(
                            "blocking-transport delay accounting overflowed after {} fs",
                            state.pending.femtoseconds.as_u64()
                        ))
                    })?;
                let total = state.delay.checked_add(delay).ok_or_else(|| {
                    PhysicalBackendError::host(format!(
                        "total blocking-transport delay overflowed after {} fs",
                        state.delay.as_u64()
                    ))
                })?;
                Ok((pending_ticks, pending_femtoseconds, total))
            })();
        match delay_totals {
            Ok((pending_ticks, pending_femtoseconds, total)) => {
                // nb D4: `e` enters the generation's host-elapsed total only
                // here, so a transaction this charge counts adds its host time
                // and a debug access outside the window adds nothing.
                state.pending.ticks = pending_ticks;
                state.pending.femtoseconds = pending_femtoseconds;
                state.delay = total;
                state.host_elapsed = host_elapsed_total;
                Ok(())
            }
            Err(overflow) => {
                if !host_elapsed.is_zero() {
                    let preserved = host_elapsed.to_platform_ticks(self.period).ok().and_then(
                        |elapsed_ticks| {
                            Some((
                                state.pending.ticks.checked_add(elapsed_ticks)?,
                                state.pending.femtoseconds.checked_add(host_elapsed)?,
                                state.delay.checked_add(host_elapsed)?,
                            ))
                        },
                    );
                    if let Some((pending_ticks, pending_fs, total)) = preserved {
                        state.pending.ticks = pending_ticks;
                        state.pending.femtoseconds = pending_fs;
                        state.delay = total;
                        state.host_elapsed = host_elapsed_total;
                    } else {
                        state.host_elapsed_overflow = true;
                    }
                }
                Err(overflow)
            }
        }
    }

    /// Maps one validated physical request onto one completion.
    ///
    /// `initiator` distinguishes a Hart-issued access from the Debug Module's
    /// inbound system bus access (dev-plan D3).  A Hart-initiated read that a
    /// cached grant covers completes through the target's host pointer without
    /// a `b_transport` call; every other request takes one blocking transaction
    /// unchanged (direct-memory D4).  `local_base_ticks` is the turn's `L - E`,
    /// which every Hart transaction publishes as its D11 local offset.
    pub(crate) fn transact(
        &self,
        request: &PhysicalRequest<'_>,
        initiator: BlockingInitiator,
        local_base_ticks: u64,
    ) -> PhysicalBackendResult {
        request
            .validate()
            .map_err(|error| PhysicalBackendError::protocol(error.to_string()))?;
        if !request.span().is_non_wrapping() {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::RangeOverflow,
                format!(
                    "blocking span starting at {:#018x} with width {} wraps the address space",
                    request.paddr(),
                    request.width().bytes()
                ),
            ));
        }
        if let Some(result) = self.direct_transact(request, initiator) {
            return result;
        }
        self.blocking_transact(request, initiator, local_base_ticks)
    }

    /// The direct-memory read and write path (direct-memory D4–D7).
    ///
    /// Returns `None` when this request must take `b_transport`: direct memory
    /// is off, the access was not Hart-initiated, no single cached grant covers
    /// the whole span with the required permission, or a store arrives while
    /// the D7 write-suspension gate is open.  A span that crosses a grant's end
    /// therefore stays one transaction instead of being split.
    ///
    /// The adapter's state lock is taken first and the direct-memory lock
    /// second, and only for the copy itself: the direct-memory lock stays a
    /// leaf that is never held across a target call, so an invalidation may
    /// arrive from inside `b_transport`.
    fn direct_transact(
        &self,
        request: &PhysicalRequest<'_>,
        initiator: BlockingInitiator,
    ) -> Option<PhysicalBackendResult> {
        let regions = self.direct.as_deref()?;
        if !matches!(initiator, BlockingInitiator::Hart) {
            return None;
        }
        let descriptor = request.descriptor();
        let store = match descriptor.category {
            PhysicalAccessKind::Fetch | PhysicalAccessKind::DataRead => false,
            PhysicalAccessKind::DataWrite => true,
        };
        let width = descriptor.width.bytes();
        let mut state = self.state.lock().ok()?;
        // A poisoned transport refuses the direct path exactly as it refuses
        // `b_transport`, and the blocking path owns that diagnostic.
        if state.poisoned.is_some() {
            return None;
        }
        if store && state.writes_suspended {
            // direct-memory D7: a live guest reservation must observe every
            // store through the target's committed-write record, so the store
            // takes `b_transport` until a guest store-conditional completes.
            return None;
        }
        if store {
            let payload = request.write_payload()?;
            let latency = regions.write(descriptor.paddr, width, payload)?;
            // The bytes are already in the target's storage, so the write is
            // recorded before delay accounting can fail (ADR-0002 §6).
            state.committed_writes = state.committed_writes.saturating_add(1);
            Some(
                self.account_delay(
                    &mut state,
                    descriptor.paddr,
                    latency,
                    true,
                    DelayAccess::Physical(descriptor.category),
                    Femtoseconds::ZERO,
                )
                .map(|()| {
                    PhysicalResponse::new(
                        descriptor,
                        PhysicalResponseCompletion::WriteAcknowledgement,
                    )
                }),
            )
        } else {
            let mut bytes = [0u8; MAX_PHYSICAL_ACCESS_BYTES];
            let latency = regions.read(descriptor.paddr, width, &mut bytes[..width])?;
            Some(
                self.account_delay(
                    &mut state,
                    descriptor.paddr,
                    latency,
                    true,
                    DelayAccess::Physical(descriptor.category),
                    Femtoseconds::ZERO,
                )
                .map(|()| {
                    PhysicalResponse::new(
                        descriptor,
                        PhysicalResponseCompletion::Read(PhysicalResponseBytes::from_slice(
                            &bytes[..width],
                        )),
                    )
                }),
            )
        }
    }

    /// Maps one validated physical request onto one blocking transaction.
    fn blocking_transact(
        &self,
        request: &PhysicalRequest<'_>,
        initiator: BlockingInitiator,
        local_base_ticks: u64,
    ) -> PhysicalBackendResult {
        let mut state = self.state.lock().map_err(|_| {
            PhysicalBackendError::host("TLM adapter state lock is poisoned by an earlier panic")
        })?;
        if let Some(reason) = &state.poisoned {
            return Err(PhysicalBackendError::unknown(format!(
                "the TLM RAM transport is poisoned by an earlier unknown completion ({reason}); \
                 the target's transport reset must be acknowledged before any further access"
            )));
        }

        let descriptor = request.descriptor();
        let width = descriptor.width.bytes();
        let command = match descriptor.category {
            crate::physical::PhysicalAccessKind::Fetch
            | crate::physical::PhysicalAccessKind::DataRead => BlockingCommand::Read,
            crate::physical::PhysicalAccessKind::DataWrite => BlockingCommand::Write,
        };
        let mut bytes = [0u8; MAX_PHYSICAL_ACCESS_BYTES];
        if let Some(payload) = request.write_payload() {
            bytes[..width].copy_from_slice(payload);
        }
        let extension = BlockingExtension::new(descriptor.category, initiator);
        let mut transaction =
            BlockingTransaction::new(descriptor.paddr, command, &mut bytes[..width], extension);
        transaction.set_local_offset(self.local_offset(&state, local_base_ticks, initiator));
        transaction.set_may_suspend(self.may_suspend(&state, initiator));

        let panic = catch_unwind(AssertUnwindSafe(|| {
            self.target.b_transport(&mut transaction);
        }));
        // nb D4 step 1: a panic and an outcome-unknown flag are the same
        // unknown completion, classified by the response helper before every
        // rule and before the overshoot check.  A target that panics reports
        // no host elapsed time of its own, so its `e` is whatever it set.
        let unknown = if panic.is_err() {
            Some(format!(
                "blocking target panicked while servicing {} {:?} at {:#018x}",
                command_label(command),
                descriptor.category,
                descriptor.paddr
            ))
        } else if transaction.extension().is_outcome_unknown() {
            Some(format!(
                "blocking target could not establish the outcome of {} {:?} at {:#018x}",
                command_label(command),
                descriptor.category,
                descriptor.paddr
            ))
        } else {
            None
        };

        let status = transaction.status();
        let path = ResponsePath {
            access: DelayAccess::Physical(descriptor.category),
            subject: "request",
            address: descriptor.paddr,
            command,
            length: width,
        };
        self.classify_response(&mut state, &transaction, path, unknown, |state, status| {
            // An `Ok` write committed its effects before any delay
            // accounting or overshoot classification can fail; record it
            // first so committed-write visibility stays truthful even when
            // the access ends in a simulator failure (ADR-0002 §6).
            if status == BlockingResponseStatus::Ok && command == BlockingCommand::Write {
                state.committed_writes = state.committed_writes.saturating_add(1);
            }
        })?;
        self.reject_device_events(&transaction, path)?;

        // A target may offer direct memory only on a completed non-atomic
        // transaction, and the adapter queries it once, for the access
        // direction of a Hart-initiated read or write, before the response
        // returns (direct-memory D3).  A store that took `b_transport` because
        // the D7 gate is open may still answer with a write or read-write
        // grant; the gate alone decides whether a store may use it.
        if status == BlockingResponseStatus::Ok
            && initiator == BlockingInitiator::Hart
            && transaction.is_dmi_allowed()
        {
            if let Some(regions) = self.direct.as_deref() {
                let access = match command {
                    BlockingCommand::Read => BlockingDirectMemAccess::Read,
                    BlockingCommand::Write => BlockingDirectMemAccess::Write,
                };
                self.query_grant(regions, &mut state, &descriptor, access)?;
            }
        }

        match status {
            BlockingResponseStatus::Ok => {
                if command == BlockingCommand::Write {
                    Ok(PhysicalResponse::new(
                        descriptor,
                        PhysicalResponseCompletion::WriteAcknowledgement,
                    ))
                } else {
                    Ok(PhysicalResponse::new(
                        descriptor,
                        PhysicalResponseCompletion::Read(PhysicalResponseBytes::from_slice(
                            transaction.data(),
                        )),
                    ))
                }
            }
            status if status.is_guest_visible_fault() => Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::TargetError,
                format!(
                    "target reported {} for {:?} at {:#018x}",
                    status.name(),
                    descriptor.category,
                    descriptor.paddr
                ),
            )),
            BlockingResponseStatus::GenericError => Err(PhysicalBackendError::host(format!(
                "target reported {} for {:?} at {:#018x}",
                BlockingResponseStatus::GenericError.name(),
                descriptor.category,
                descriptor.paddr
            ))),
            // nb D4 step 6: the response helper already reported an incomplete
            // or unknown response, so only a terminal status reaches here.
            _ => unreachable!("the response helper classifies every failure"),
        }
    }

    /// Marks the transport poisoned and drops every cached grant.
    ///
    /// An unknown completion means no proof excludes late effects, so no grant
    /// may survive it: the next access takes `b_transport`, which the poisoned
    /// transport refuses until a reset is acknowledged (direct-memory D9).
    fn poison(&self, state: &mut AdapterState, reason: String) {
        state.poisoned = Some(reason);
        if let Some(regions) = &self.direct {
            regions.clear();
        }
    }

    /// Queries the target once for one completed access and caches a valid
    /// grant (direct-memory D3/D5).
    ///
    /// A denial caches nothing and is not an error.  A malformed grant is a
    /// protocol failure of the access that queried it.  A panic in the query, or
    /// a target's contained failure, is an unknown completion of that access and
    /// poisons the transport.  No grant failure is guest-visible.
    fn query_grant(
        &self,
        regions: &DirectMemRegions,
        state: &mut AdapterState,
        descriptor: &PhysicalRequestDescriptor,
        access: BlockingDirectMemAccess,
    ) -> Result<(), PhysicalBackendError> {
        let query = BlockingDirectMemQuery::new(descriptor.paddr, descriptor.width.bytes(), access);
        // Sampled before the query begins: an invalidation that arrives while
        // the query is in flight discards the grant (direct-memory D8).
        let epoch = regions.epoch();
        let reply = catch_unwind(AssertUnwindSafe(|| self.target.get_direct_mem_ptr(query)));
        let reply = match reply {
            Ok(reply) => reply,
            Err(_) => {
                let reason = format!(
                    "blocking target panicked in its direct-memory query for a {} at {:#018x}",
                    access.name(),
                    descriptor.paddr
                );
                self.poison(state, reason.clone());
                return Err(PhysicalBackendError::unknown(reason));
            }
        };
        let grant = match reply {
            BlockingDirectMemResponse::Granted(grant) => grant,
            BlockingDirectMemResponse::Denied => return Ok(()),
            BlockingDirectMemResponse::Failed => {
                let reason = format!(
                    "blocking target could not complete its direct-memory query for a {} at \
                     {:#018x}",
                    access.name(),
                    descriptor.paddr
                );
                self.poison(state, reason.clone());
                return Err(PhysicalBackendError::unknown(reason));
            }
        };
        self.validate_grant(&grant, query)?;
        // A grant the target races with an invalidation is discarded rather
        // than installed (direct-memory D8).
        regions.install(grant, epoch);
        Ok(())
    }

    /// Rejects a grant whose shape a target cannot have promised
    /// (direct-memory D3/D10).
    ///
    /// The adapter checks only the shape.  The pointer's validity is the
    /// target's `unsafe` promise, which an invalidation must end.
    fn validate_grant(
        &self,
        grant: &BlockingDirectMemGrant,
        query: BlockingDirectMemQuery,
    ) -> Result<(), PhysicalBackendError> {
        let malformed = |detail: String| {
            PhysicalBackendError::protocol(format!(
                "the blocking target's direct-memory grant for the {} at {:#018x} is malformed: \
                 {detail}",
                query.access().name(),
                query.address()
            ))
        };
        if grant.start() > grant.end() {
            return Err(malformed(format!(
                "its inclusive range {:#018x}..={:#018x} is inverted",
                grant.start(),
                grant.end()
            )));
        }
        if grant
            .end()
            .checked_sub(grant.start())
            .and_then(|span| span.checked_add(1))
            .and_then(|len| isize::try_from(len).ok())
            .is_none()
        {
            return Err(malformed(
                "its inclusive range does not fit a representable length".into(),
            ));
        }
        if !grant.access().has_access() {
            return Err(malformed("it grants no access".into()));
        }
        if grant.pointer().is_null() {
            return Err(malformed("its pointer is null".into()));
        }
        if !(grant.start() <= query.address() && query.address() <= grant.end()) {
            return Err(malformed(format!(
                "it does not contain the queried address {:#018x}",
                query.address()
            )));
        }
        for (latency, direction) in [
            (grant.read_latency(), "read"),
            (grant.write_latency(), "write"),
        ] {
            if latency > self.declared_max {
                return Err(malformed(format!(
                    "its {direction} latency of {} fs is above the declared per-transaction \
                     maximum of {} fs",
                    latency.as_u64(),
                    self.declared_max.as_u64()
                )));
            }
        }
        Ok(())
    }

    /// Drops every cached grant (direct-memory D9).
    pub(crate) fn drop_regions(&self) {
        if let Some(regions) = &self.direct {
            regions.clear();
        }
    }

    /// Installs the test-only pause point inside a direct copy.
    #[cfg(test)]
    pub(crate) fn set_direct_copy_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Some(regions) = &self.direct {
            regions.set_copy_hook(hook);
        }
    }

    /// True while a direct copy holds the direct-memory lock, for tests.
    #[cfg(test)]
    pub(crate) fn direct_memory_lock_held(&self) -> bool {
        self.direct
            .as_ref()
            .is_some_and(|regions| regions.lock_held())
    }

    /// Number of cached grants, for tests.
    #[cfg(test)]
    pub(crate) fn cached_regions(&self) -> usize {
        match &self.direct {
            Some(regions) => regions.len(),
            None => 0,
        }
    }

    /// Maps one validated atomic envelope onto one blocking transaction with
    /// the ruscv-sim atomic extension (dev-plan D5).
    ///
    /// One envelope is one `b_transport` call, whatever grants the adapter has
    /// cached: no load-reserved, store-conditional, AMO or translation A/D leg
    /// is ever served through a host pointer (direct-memory D7).  The target
    /// applies the encoded operation indivisibly and reports the old bytes,
    /// committed-write snapshot or conditional status in that same transaction.
    /// A target that does not accept the extension answers
    /// `TLM_COMMAND_ERROR_RESPONSE`, which maps to the native load or
    /// store/AMO access fault.  The Hart-owned transform function pointer
    /// never crosses the transport: only the encoded operation does.
    ///
    /// A guest load-reserved suspends direct stores until a guest
    /// store-conditional conclusively completes, and a translation A/D
    /// envelope, marked by the walker, changes neither direction of that gate
    /// (direct-memory D7).
    pub(crate) fn transact_atomic(
        &self,
        request: &AtomicRequest<'_>,
        local_base_ticks: u64,
    ) -> AtomicBackendResult {
        request
            .validate()
            .map_err(|error| PhysicalBackendError::protocol(error.to_string()))?;
        if !request.span().is_non_wrapping() {
            let descriptor = request.descriptor();
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::RangeOverflow,
                format!(
                    "blocking atomic span starting at {:#018x} with width {} wraps the address space",
                    descriptor.paddr,
                    descriptor.width.bytes()
                ),
            ));
        }

        let descriptor = request.descriptor();
        let width =
            crate::physical::AmoWidth::from_physical_width(descriptor.width).ok_or_else(|| {
                PhysicalBackendError::protocol(format!(
                    "atomic envelope width {} is not a 4/8-byte width",
                    descriptor.width.bytes()
                ))
            })?;
        let atomic = match descriptor.kind {
            crate::physical::AtomicAccessKind::Rmw => {
                let operation = request
                    .transform()
                    .and_then(|transform| transform.operation());
                let operation = operation.ok_or_else(|| {
                    PhysicalBackendError::protocol(
                        "RMW envelope carries no encoded operation identity for the transport",
                    )
                })?;
                crate::blocking::BlockingAtomicExtension::rmw(operation, width, request.ordering())
            }
            crate::physical::AtomicAccessKind::LoadReserved => {
                crate::blocking::BlockingAtomicExtension::load_reserved(width, request.ordering())
            }
            crate::physical::AtomicAccessKind::StoreConditional => {
                crate::blocking::BlockingAtomicExtension::store_conditional(
                    width,
                    request.ordering(),
                    request.reservation(),
                )
            }
        };

        let mut state = self.state.lock().map_err(|_| {
            PhysicalBackendError::host("TLM adapter state lock is poisoned by an earlier panic")
        })?;
        if let Some(reason) = &state.poisoned {
            return Err(PhysicalBackendError::unknown(format!(
                "the TLM RAM transport is poisoned by an earlier unknown completion ({reason}); \
                 the target's transport reset must be acknowledged before any further access"
            )));
        }
        let page_table_update = request.is_page_table_update();
        if !page_table_update
            && matches!(
                descriptor.kind,
                crate::physical::AtomicAccessKind::LoadReserved
            )
        {
            // direct-memory D7: this load-reserved may create the Hart's
            // reservation, whose later store-conditional check reads the
            // target's committed-write versions that a direct store never
            // updates, so every store takes `b_transport` from here until a
            // guest store-conditional completes.  A load-reserved that faults
            // or never completes therefore opens the gate too: a gate left open
            // with no store-conditional is correct and only slower, so the
            // conservative direction is the safe one.
            state.writes_suspended = true;
        }

        let command = match descriptor.kind {
            crate::physical::AtomicAccessKind::LoadReserved => BlockingCommand::Read,
            crate::physical::AtomicAccessKind::Rmw
            | crate::physical::AtomicAccessKind::StoreConditional => BlockingCommand::Write,
        };
        let access_kind = match command {
            BlockingCommand::Read => crate::physical::PhysicalAccessKind::DataRead,
            BlockingCommand::Write => crate::physical::PhysicalAccessKind::DataWrite,
        };
        let mut bytes = [0u8; MAX_PHYSICAL_ACCESS_BYTES];
        if let Some(payload) = request.operand_bytes().or_else(|| request.store_payload()) {
            bytes[..width.bytes()].copy_from_slice(payload);
        }
        let extension = BlockingExtension::atomic(access_kind, BlockingInitiator::Hart, atomic);
        let mut transaction = BlockingTransaction::new(
            descriptor.paddr,
            command,
            &mut bytes[..width.bytes()],
            extension,
        );
        // Every atomic envelope is Hart-origin, so it publishes the turn's
        // offset too (quantum D11).
        transaction.set_local_offset(self.local_offset(
            &state,
            local_base_ticks,
            BlockingInitiator::Hart,
        ));
        transaction.set_may_suspend(self.may_suspend(&state, BlockingInitiator::Hart));

        let panic = catch_unwind(AssertUnwindSafe(|| {
            self.target.b_transport(&mut transaction);
        }));
        // nb D4 step 1: a panic and an outcome-unknown flag are the same
        // unknown completion, classified by the response helper before every
        // rule and before the overshoot check.
        let unknown = if panic.is_err() {
            Some(format!(
                "blocking target panicked while servicing atomic {:?} at {:#018x}",
                descriptor.kind, descriptor.paddr
            ))
        } else if transaction.extension().is_outcome_unknown() {
            Some(format!(
                "blocking target could not establish the outcome of atomic {:?} at {:#018x}",
                descriptor.kind, descriptor.paddr
            ))
        } else {
            None
        };

        let status = transaction.status();
        let outcome = transaction
            .atomic_extension()
            .and_then(|extension| extension.outcome());
        let path = ResponsePath {
            access: DelayAccess::Atomic(descriptor.kind),
            subject: "atomic request",
            address: descriptor.paddr,
            command,
            length: width.bytes(),
        };
        self.classify_response(
            &mut state,
            &transaction,
            path,
            unknown,
            // Step 3: a successful RMW or SC committed its effects before
            // delay accounting can fail, so it is recorded first (ADR-0002
            // §6), and only a conclusively completed guest store-conditional
            // closes the D7 write-suspension gate.  A faulted or unresolved
            // one leaves it open, because the Hart keeps the reservation that
            // authored it, and a translation A/D leg never closes it at all.
            //
            // A reported success is decisive only if the validated boundary
            // will accept it.  The boundary rejects a success that the Hart's
            // reservation context does not cover (`crate::physical::
            // store_conditional_success_rejection`), and that rejection is a
            // protocol failure of the envelope, so the Hart keeps its
            // reservation and the gate stays open.
            |state, status| {
                if status == BlockingResponseStatus::Ok {
                    match (descriptor.kind, outcome) {
                        (
                            crate::physical::AtomicAccessKind::Rmw,
                            Some(crate::blocking::BlockingAtomicOutcome::Rmw),
                        )
                        | (
                            crate::physical::AtomicAccessKind::StoreConditional,
                            Some(crate::blocking::BlockingAtomicOutcome::StoreConditional(
                                crate::physical::ConditionalStatus::Success,
                            )),
                        ) => {
                            state.committed_writes = state.committed_writes.saturating_add(1);
                        }
                        _ => {}
                    }
                }
                let conclusive = status == BlockingResponseStatus::Ok
                    && match outcome {
                        Some(crate::blocking::BlockingAtomicOutcome::StoreConditional(
                            crate::physical::ConditionalStatus::Success,
                        )) => {
                            crate::physical::store_conditional_success_rejection(request).is_none()
                        }
                        Some(crate::blocking::BlockingAtomicOutcome::StoreConditional(
                            crate::physical::ConditionalStatus::Failure,
                        )) => true,
                        _ => false,
                    };
                if !page_table_update
                    && matches!(
                        descriptor.kind,
                        crate::physical::AtomicAccessKind::StoreConditional
                    )
                    && conclusive
                {
                    state.writes_suspended = false;
                }
            },
        )?;
        self.reject_device_events(&transaction, path)?;

        match status {
            BlockingResponseStatus::Ok => match (descriptor.kind, outcome) {
                (
                    crate::physical::AtomicAccessKind::Rmw,
                    Some(crate::blocking::BlockingAtomicOutcome::Rmw),
                ) => Ok(AtomicResponse::rmw_for(request, transaction.data())),
                (
                    crate::physical::AtomicAccessKind::LoadReserved,
                    Some(crate::blocking::BlockingAtomicOutcome::LoadReserved { snapshot }),
                ) => Ok(AtomicResponse::load_reserved_for(
                    request,
                    transaction.data(),
                    snapshot,
                )),
                (
                    crate::physical::AtomicAccessKind::StoreConditional,
                    Some(crate::blocking::BlockingAtomicOutcome::StoreConditional(status)),
                ) => Ok(AtomicResponse::store_conditional_for(request, status)),
                (_, Some(outcome)) => Err(PhysicalBackendError::protocol(format!(
                    "target returned an atomic completion of kind {:?} for a {:?} request",
                    outcome.kind(),
                    descriptor.kind
                ))),
                (_, None) => Err(PhysicalBackendError::protocol(format!(
                    "target returned {} for atomic {:?} at {:#018x} without an atomic \
                         completion; it did not accept the atomic extension",
                    BlockingResponseStatus::Ok.name(),
                    descriptor.kind,
                    descriptor.paddr
                ))),
            },
            status if status.is_guest_visible_fault() => Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::TargetError,
                format!(
                    "target reported {} for atomic {:?} at {:#018x}",
                    status.name(),
                    descriptor.kind,
                    descriptor.paddr
                ),
            )),
            BlockingResponseStatus::GenericError => Err(PhysicalBackendError::host(format!(
                "target reported {} for atomic {:?} at {:#018x}",
                BlockingResponseStatus::GenericError.name(),
                descriptor.kind,
                descriptor.paddr
            ))),
            // nb D4 step 6: the response helper already reported an incomplete
            // or unknown response, so only a terminal status reaches here.
            _ => unreachable!("the response helper classifies every failure"),
        }
    }

    /// Reads bytes through the target's debug transport (dev-plan D6).
    pub(crate) fn debug_read(
        &self,
        address: u64,
        len: usize,
    ) -> Result<Vec<u8>, PhysicalBackendError> {
        let mut bytes = vec![0; len];
        self.debug_transfer(address, BlockingCommand::Read, &mut bytes)?;
        Ok(bytes)
    }

    /// Writes bytes through the target's debug transport (dev-plan D6).
    pub(crate) fn debug_write(
        &self,
        address: u64,
        bytes: &[u8],
    ) -> Result<(), PhysicalBackendError> {
        let mut local = bytes.to_vec();
        self.debug_transfer(address, BlockingCommand::Write, &mut local)
    }

    fn debug_transfer(
        &self,
        address: u64,
        command: BlockingCommand,
        bytes: &mut [u8],
    ) -> Result<(), PhysicalBackendError> {
        let mut state = self.state.lock().map_err(|_| {
            PhysicalBackendError::host("TLM adapter state lock is poisoned by an earlier panic")
        })?;
        if let Some(reason) = &state.poisoned {
            return Err(PhysicalBackendError::unknown(format!(
                "the TLM RAM transport is poisoned by an earlier unknown completion ({reason}); \
                 the target's transport reset must be acknowledged before any further access"
            )));
        }
        let len = bytes.len();
        let mut transaction = BlockingDebug::new(address, command, bytes);
        let transferred = catch_unwind(AssertUnwindSafe(|| {
            self.target.transport_dbg(&mut transaction)
        }));
        let transferred = transferred.map_err(|_| {
            let reason = format!(
                "blocking target panicked in its debug transport for {} at {address:#018x}",
                command_label(command)
            );
            self.poison(&mut state, reason.clone());
            PhysicalBackendError::unknown(reason)
        })?;
        if transferred != len {
            return Err(PhysicalBackendError::host(format!(
                "target debug transport transferred {transferred} of {len} bytes for {} at \
                 {address:#018x}",
                command_label(command)
            )));
        }
        Ok(())
    }

    /// Performs the target's transport reset and clears any poison only when
    /// the target acknowledges it.
    ///
    /// The adapter drops its own grants and closes its write-suspension gate
    /// before it calls the target, as the Platform's reset entry point requires
    /// (direct-memory D7/D9).  That covers this composition; the target must
    /// still invalidate every registration before it frees storage, which
    /// covers a composition that is being replaced and stays current until
    /// publication.
    pub(crate) fn transport_reset(&self) -> Result<(), PhysicalBackendError> {
        self.drop_regions();
        let mut state = self.state.lock().map_err(|_| {
            PhysicalBackendError::host("TLM adapter state lock is poisoned by an earlier panic")
        })?;
        state.writes_suspended = false;
        let acknowledged = catch_unwind(AssertUnwindSafe(|| self.target.transport_reset()));
        match acknowledged {
            Ok(true) => {
                state.poisoned = None;
                state.host_elapsed_overflow = false;
                Ok(())
            }
            Ok(false) => {
                let reason = "blocking target did not acknowledge the transport reset".to_string();
                self.poison(&mut state, reason.clone());
                Err(PhysicalBackendError::host(reason))
            }
            Err(_) => {
                let reason = "blocking target panicked during its transport reset".to_string();
                self.poison(&mut state, reason.clone());
                Err(PhysicalBackendError::unknown(reason))
            }
        }
    }
}

const fn command_label(command: BlockingCommand) -> &'static str {
    match command {
        BlockingCommand::Read => "read",
        BlockingCommand::Write => "write",
    }
}

/// Appends a charge's own error to a rule failure's diagnostic (nb D4).
///
/// The rule that classified the response stays the reported classification;
/// an overshoot, turn bound or accounting error the charge raised is appended,
/// never reported in its place.
fn append_diagnostic(
    failure: PhysicalBackendError,
    error: Option<&PhysicalBackendError>,
) -> PhysicalBackendError {
    let Some(error) = error else {
        return failure;
    };
    let context = |context: String| {
        format!(
            "{context}; charging the host elapsed time also failed: {}",
            failure_context(error)
        )
    };
    match failure {
        PhysicalBackendError::Target {
            reason,
            context: detail,
        } => PhysicalBackendError::Target {
            reason,
            context: context(detail),
        },
        PhysicalBackendError::Host { context: detail } => PhysicalBackendError::Host {
            context: context(detail),
        },
        PhysicalBackendError::Protocol { context: detail } => PhysicalBackendError::Protocol {
            context: context(detail),
        },
        PhysicalBackendError::Unknown { context: detail } => PhysicalBackendError::Unknown {
            context: context(detail),
        },
    }
}

/// One backend failure's diagnostic text, for appending and for the poison
/// record.
fn failure_context(error: &PhysicalBackendError) -> &str {
    match error {
        PhysicalBackendError::Target { context, .. }
        | PhysicalBackendError::Host { context }
        | PhysicalBackendError::Protocol { context }
        | PhysicalBackendError::Unknown { context } => context,
    }
}
