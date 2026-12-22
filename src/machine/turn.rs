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

    /// Returns true if a WFI-waiting hart can now wake (either a top interrupt
    /// candidate is already pending after sampling current platform lines, or a
    /// locally enabled future timer compare is armed).
    pub(super) fn wfi_wake_pending(&mut self) -> Result<bool, MachineError> {
        const STIE: u64 = 1 << 5;
        const VSTIE: u64 = 1 << 6;
        const MTIE: u64 = 1 << 7;
        if self.harts[0].core.haltreq() {
            return Ok(true);
        }
        self.publish_platform_time()?;
        let core = &self.harts[0].core;
        if core.any_top_pending() {
            return Ok(true);
        }
        let csr = &core.state().csr;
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
    /// Privileged §3.3.3 wakes on any top interrupt candidate only. The future
    /// events this profile can raise while the hart waits are `mtime` reaching `mtimecmp`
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
            let core = &self.harts[0].core;
            let woke = core.haltreq() || core.any_top_pending();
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
