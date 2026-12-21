//! `Installed` single-turn execution, replay admission, time publication, and wait settlement.

use super::*;

impl Installed {
    #[inline]
    pub(super) fn next_replay_tick(&self) -> Option<u64> {
        self.replay_player
            .as_ref()
            .and_then(|p| p.next_event_tick())
    }

    #[inline]
    pub(super) fn has_due_replay_event(&self, now_tick: u64) -> bool {
        self.replay_player
            .as_ref()
            .is_some_and(|p| p.has_due_event(now_tick))
    }

    #[inline]
    pub(super) fn has_replay_player(&self) -> bool {
        self.replay_player.is_some()
    }

    /// Step 1 of ADR-0006 §3.2.2 canonical due-event admission: injects all
    /// unconsumed replay inputs with `virtual_time <= now_tick` in canonical
    /// `(virtual_time, source_id, admission_seq)` order.
    pub(super) fn admit_due_replay_inputs(&mut self, now_tick: u64) -> Result<(), MachineError> {
        let Some(player) = self.replay_player.as_mut() else {
            return Ok(());
        };
        let due = player.drain_due(now_tick);
        for ev in due {
            match ev.payload {
                replay::ReplayPayload::UartRx(byte) => {
                    self.platform.receive_uart(byte)?;
                }
                replay::ReplayPayload::ExternalIrqLevel { source, high } => {
                    self.platform.set_external_irq(source, high)?;
                }
                replay::ReplayPayload::FromhostWrite(value) => {
                    self.platform.write_fromhost(value)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn replay_error_to_failure(
        pc: u64,
        err: MachineError,
    ) -> (crate::core::SimulatorFailure, bool) {
        (
            crate::core::SimulatorFailure {
                pc,
                kind: crate::core::SimulatorFailureKind::HostBackend,
                message: format!("deterministic replay input admission failed: {err}"),
            },
            false,
        )
    }

    pub(super) fn admit_due_events_or_failure(
        &mut self,
        now_tick: u64,
    ) -> Result<Option<(crate::core::SimulatorFailure, bool)>, MachineError> {
        match self.platform.admit_due_events(now_tick)? {
            Ok(outcome) => {
                if outcome.has_terminal_event {
                    self.pending_terminal_event = true;
                }
                if let Some(kind) = outcome.warm_reset {
                    self.handle_warm_reset(kind)?;
                }
                Ok(None)
            }
            Err((device, err)) => Ok(Some(Self::on_time_error_to_failure(
                self.harts[self.active_hart_cursor as usize].core.state().pc,
                device,
                err,
            ))),
        }
    }

    pub(super) fn waiting_transition(&self) -> HartTransition {
        let state = self.harts[self.active_hart_cursor as usize].core.state();
        let minstret = state.csr.minstret_value();
        HartTransition {
            outcome: StepOutcome::Waiting,
            control: crate::core::observation::ControlFacts {
                before_pc: state.pc,
                after_pc: state.pc,
                before_privilege: state.privilege,
                after_privilege: state.privilege,
                instruction_attempted: false,
                retired: false,
                trap_entered: false,
                minstret_before: minstret,
                minstret_after: minstret,
            },
            observation: None,
        }
    }

    pub(super) fn failure_transition(
        &self,
        failure: crate::core::SimulatorFailure,
    ) -> HartTransition {
        let state = self.harts[self.active_hart_cursor as usize].core.state();
        let minstret = state.csr.minstret_value();
        HartTransition {
            outcome: StepOutcome::SimulatorFailure(failure),
            control: crate::core::observation::ControlFacts {
                before_pc: state.pc,
                after_pc: state.pc,
                before_privilege: state.privilege,
                after_privilege: state.privilege,
                instruction_attempted: false,
                retired: false,
                trap_entered: false,
                minstret_before: minstret,
                minstret_after: minstret,
            },
            observation: None,
        }
    }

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
    /// quantum D10: this boundary's quantum facts, present only when a
    /// quantum is selected.  `reached` is the D5 threshold test's result.
    pub(super) fn quantum_facts(
        &self,
        reached: bool,
    ) -> Result<Option<QuantumFacts>, MachineError> {
        if self.quantum == 0 {
            return Ok(None);
        }
        Ok(Some(QuantumFacts {
            ticks: self.quantum,
            interrupt_latency_bound_ticks: interrupt_latency_bound_ticks(
                self.quantum,
                self.platform.turn_completion_bound_ticks().unwrap_or(0),
            ),
            reduced_accuracy: self.quantum >= 2,
            syncs: self.platform.quantum_syncs()?,
            reached,
        }))
    }
    /// Publish the post-advance local time `L` and the machine lines derived
    /// from committed time (quantum D3).
    pub(super) fn publish_platform_time(&mut self) -> Result<(), MachineError> {
        let mtime = self.platform.read_local_time()?;
        for (h, slot) in self.harts.iter_mut().enumerate() {
            if slot.lifecycle == HartLifecycle::Parked {
                continue;
            }
            slot.core.state_mut().csr.set_time(mtime);
            let lines = self.platform.interrupt_lines_for_hart(h as u32)?;
            slot.core
                .state_mut()
                .csr
                .set_machine_interrupt_lines(lines.msip, lines.mtip, lines.meip);
            slot.core.state_mut().csr.set_seip_external(lines.seip);
        }
        Ok(())
    }

    /// True when one more turn's conservative completion bound fits the
    /// configured virtual deadline.
    ///
    /// The reserve is one completed turn plus the selected RAM target's declared
    /// per-transaction maximum for the turn's worst-case transaction count.  A
    /// Machine without a virtual deadline has no such bound to honor.
    pub(super) fn wake_turn_fits(&self) -> bool {
        let Some(deadline) = self.virtual_deadline else {
            return true;
        };
        let Some(reserve) = self
            .platform
            .turn_completion_bound_ticks()
            .unwrap_or(0)
            .checked_add(1)
        else {
            return false;
        };
        self.platform.read_virtual_time().is_ok_and(|vtime| {
            vtime
                .checked_add(reserve)
                .is_some_and(|end| end <= deadline)
        })
    }

    /// True when the cursor has reached the configured virtual deadline.
    ///
    /// The deadline is an inclusive completion bound: an exchange may settle on
    /// it and admit the event due there, but it starts no normal turn.
    pub(super) fn reached_virtual_deadline(&self) -> bool {
        let Some(deadline) = self.virtual_deadline else {
            return false;
        };
        self.platform
            .read_virtual_time()
            .is_ok_and(|vtime| vtime >= deadline)
    }

    /// Returns true if a WFI-waiting hart can now wake (either `mip & mie` is
    /// already non-zero after sampling current platform lines, or a locally
    /// enabled future timer compare is armed).
    pub(super) fn wfi_wake_pending(&mut self) -> Result<bool, MachineError> {
        const STIE: u64 = 1 << 5;
        const VSTIE: u64 = 1 << 6;
        const MTIE: u64 = 1 << 7;
        if self.harts[0].core.haltreq() {
            return Ok(true);
        }
        self.publish_platform_time()?;
        let csr = &self.harts[0].core.state().csr;
        if (csr.mip() & csr.mie()) != 0 {
            return Ok(true);
        }
        let mtime = self.platform.read_mtime()?;
        if (csr.mie() & MTIE) != 0
            && matches!(self.platform.read_mtimecmp()?, Some(compare) if compare > mtime)
        {
            return Ok(true);
        }
        if csr.sstc_enabled() && (csr.mie() & STIE) != 0 && csr.stimecmp() > mtime {
            return Ok(true);
        }
        if csr.vsstc_enabled() && (csr.mie() & VSTIE) != 0 {
            let vtime = mtime.wrapping_add(csr.htimedelta());
            if csr.vstimecmp() > vtime {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Jump `mtime` to the next wake, or stop. Does not retire an instruction.
    /// Privileged §3.3.3 wakes on `mip & mie` only. The future events this
    /// profile can raise while the hart waits are `mtime` reaching `mtimecmp`
    /// with `MTIE` set, `mtime` reaching `stimecmp` with `menvcfg.STCE` and
    /// `STIE` set, or `mtime + htimedelta` reaching `vstimecmp` with `henvcfg.STCE`
    /// and `VSTIE` set.
    pub(super) fn settle_wait(&mut self) -> WaitSettlement {
        const STIE: u64 = 1 << 5;
        const VSTIE: u64 = 1 << 6;
        const MTIE: u64 = 1 << 7;
        let Ok(mtime) = self.platform.read_mtime() else {
            return WaitSettlement::NoProgress;
        };
        let Ok(vtime) = self.platform.read_virtual_time() else {
            return WaitSettlement::NoProgress;
        };
        let csr = &self.harts[0].core.state().csr;
        let finite_delta = |delta: u64| {
            vtime
                .checked_add(delta)
                .is_some_and(|t| t > vtime)
                .then_some(delta)
        };
        let mtimer_delta = if csr.mie() & MTIE == 0 {
            None
        } else {
            match self.platform.read_mtimecmp() {
                Ok(Some(compare)) if compare > mtime => finite_delta(compare - mtime),
                _ => None,
            }
        };
        let stimer_delta = if csr.sstc_enabled() && (csr.mie() & STIE) != 0 {
            let compare = csr.stimecmp();
            (compare > mtime)
                .then(|| compare - mtime)
                .and_then(finite_delta)
        } else {
            None
        };
        let vstimer_delta = if csr.vsstc_enabled() && (csr.mie() & VSTIE) != 0 {
            let vtime_guest = mtime.wrapping_add(csr.htimedelta());
            let compare = csr.vstimecmp();
            (compare > vtime_guest)
                .then(|| compare - vtime_guest)
                .and_then(finite_delta)
        } else {
            None
        };
        let timer_delta = [mtimer_delta, stimer_delta, vstimer_delta]
            .into_iter()
            .flatten()
            .min();
        let dev_deadline = if self.has_custom_devices {
            match self.platform.next_device_deadline() {
                Ok(d) => d,
                Err(_) => return WaitSettlement::NoProgress,
            }
        } else {
            None
        };
        let replay_deadline = self.next_replay_tick();
        let replay_active = self.has_replay_player();
        let timed_devices_active = dev_deadline.is_some();
        let has_due_replay = replay_deadline.is_some_and(|d| d <= vtime);
        let replay_delta = replay_deadline.and_then(|d| (d > vtime).then(|| d - vtime));
        let device_delta = dev_deadline.and_then(|d| (d > vtime).then(|| d - vtime));
        let has_due_device = dev_deadline.is_some_and(|d| d <= vtime);
        let has_due_event = has_due_replay || has_due_device;
        let event_delta = [timer_delta, device_delta, replay_delta]
            .into_iter()
            .flatten()
            .min();
        let deadline_delta = self
            .virtual_deadline
            .map(|deadline| deadline.saturating_sub(vtime));
        let (jump_delta, settlement) = if has_due_event {
            (0, WaitSettlement::Jumped)
        } else {
            match (event_delta, deadline_delta) {
                (Some(t_delta), Some(d_delta)) if d_delta < t_delta => {
                    (d_delta, WaitSettlement::Deadline)
                }
                (Some(t_delta), _) => (t_delta, WaitSettlement::Jumped),
                (None, Some(d_delta)) => (d_delta, WaitSettlement::Deadline),
                (None, None) => {
                    return if self.harts[0].core.in_debug_mode() {
                        WaitSettlement::DebugHalted
                    } else {
                        WaitSettlement::NoProgress
                    };
                }
            }
        };
        // A deadline that is not strictly ahead of the scheduling cursor has
        // already arrived. Stop there without advancing or rewinding clocks.
        if settlement == WaitSettlement::Deadline && jump_delta == 0 {
            return WaitSettlement::Deadline;
        }
        // Never report `Jumped` with zero time advance unless a custom device
        // or replay input is actually due right now.
        if !has_due_event && settlement == WaitSettlement::Jumped && jump_delta == 0 {
            return if self.harts[0].core.in_debug_mode() {
                WaitSettlement::DebugHalted
            } else {
                WaitSettlement::NoProgress
            };
        }
        // ADR-0006 §3.2.2: classify jump *before* destination admission.
        let had_finite_non_device_before = (timed_devices_active || replay_active)
            && self.has_finite_non_device_wake(vtime, mtime);
        if jump_delta > 0 {
            if self.platform.advance_idle_jump(jump_delta).is_err() {
                return WaitSettlement::NoProgress;
            }
            if matches!(settlement, WaitSettlement::Jumped) {
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.record_wfi_idle_jump(jump_delta);
                }
            }
            // quantum D9: the idle jump is charged as its distance in ticks.
            #[cfg(test)]
            {
                let mut ledger = self.ledger.get();
                ledger.charge_jump(jump_delta);
                self.ledger.set(ledger);
            }
        }
        let mut warm_reset_fired = false;
        let mut terminal_or_reset = false;
        let target_vtime = if timed_devices_active || replay_active {
            let tv = self.platform.read_virtual_time().unwrap_or(vtime);
            // Step 1 (ADR-0006 §3.2.2): admit due replay inputs first.
            if replay_active && self.has_due_replay_event(tv) {
                if let Err(err) = self.admit_due_replay_inputs(tv) {
                    let failure = Self::replay_error_to_failure(self.harts[0].core.state().pc, err);
                    self.pending_on_time_failure = Some(failure);
                    return WaitSettlement::Jumped;
                }
            }
            // Step 2: invoke due MmioDevice::on_time callbacks.
            if timed_devices_active {
                match self.platform.admit_due_events(tv) {
                    Ok(Ok(outcome)) => {
                        warm_reset_fired = outcome.warm_reset.is_some();
                        terminal_or_reset = outcome.terminal_or_reset();
                        if outcome.has_terminal_event {
                            self.pending_terminal_event = true;
                        }
                        if let Some(kind) = outcome.warm_reset {
                            if self.handle_warm_reset(kind).is_err() {
                                return WaitSettlement::NoProgress;
                            }
                        }
                    }
                    Ok(Err((device, err))) => {
                        let failure = Self::on_time_error_to_failure(
                            self.harts[0].core.state().pc,
                            device,
                            err,
                        );
                        self.pending_on_time_failure = Some(failure);
                        return WaitSettlement::Jumped;
                    }
                    Err(_) => return WaitSettlement::NoProgress,
                }
            }
            tv
        } else {
            vtime
        };
        let _ = self.publish_platform_time();
        if timed_devices_active
            && !warm_reset_fired
            && !terminal_or_reset
            && matches!(settlement, WaitSettlement::Jumped)
        {
            let new_mtime = self.platform.read_mtime().unwrap_or(0);
            let has_finite_non_device_after =
                self.has_finite_non_device_wake(target_vtime, new_mtime);
            let is_device_only = !had_finite_non_device_before && !has_finite_non_device_after;
            let csr = &self.harts[0].core.state().csr;
            let woke = self.harts[0].core.haltreq() || (csr.mip() & csr.mie()) != 0;
            if is_device_only && !woke {
                self.consecutive_idle_jumps_without_turn =
                    self.consecutive_idle_jumps_without_turn.saturating_add(1);
                if self.consecutive_idle_jumps_without_turn >= self.max_consecutive_idle_jumps.get()
                {
                    return if self.harts[0].core.in_debug_mode() {
                        WaitSettlement::DebugHalted
                    } else {
                        WaitSettlement::NoProgress
                    };
                }
            }
        }
        settlement
    }

    pub(super) fn sample(&self) -> TohostSample {
        TohostSample {
            address: self.platform.selected_tohost,
            value: self.platform.tohost_value(),
        }
    }
}
