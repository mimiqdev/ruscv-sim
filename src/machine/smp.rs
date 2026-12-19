//! Deterministic round-robin SMP scheduler, unified `next_event_tick`, and
//! multi-hart `run_fast_batch` / `settle_wait` (ADR-0006 §§3, 4).

use super::{
    BoundaryFacts, HartLifecycle, Installed, Lease, MachineError, MachineTurn, PlatformEvent,
    WaitSettlement,
};
use crate::core::observation::ControlFacts;
use crate::core::observation::HartTransition;
use crate::core::{DebugCause, StepOutcome};
use crate::platform::HartControlAction;

impl Installed {
    /// Bitmask of harts currently in [`HartLifecycle::Parked`].
    #[inline]
    pub(super) fn parked_mask(&self) -> u32 {
        let mut mask = 0u32;
        for (h, slot) in self.harts.iter().enumerate() {
            if slot.lifecycle == HartLifecycle::Parked && h < crate::memory::MAX_SMP_HARTS {
                mask |= 1u32 << h;
            }
        }
        mask
    }

    #[inline]
    pub(super) fn advance_slice_cursor(&mut self, from_hart: u32) {
        self.active_hart_cursor = (from_hart + 1) % self.num_harts;
        self.slice_turns_completed = 0;
    }

    #[inline]
    pub(super) fn hart_wfi_can_wake(&self, hart_id: usize) -> bool {
        let core = &self.harts[hart_id].core;
        if core.haltreq() {
            return true;
        }
        let csr = &core.state().csr;
        (csr.mip() & csr.mie()) != 0
    }

    #[inline]
    fn all_non_parked_wfi_waiting(&self) -> bool {
        let mut any = false;
        for slot in &self.harts {
            if slot.lifecycle == HartLifecycle::Parked {
                continue;
            }
            if !slot.core.is_wfi_waiting() {
                return false;
            }
            any = true;
        }
        any
    }

    /// Refreshes shared `mtime` and presented interrupt lines for one hart.
    #[inline]
    fn publish_single_hart_time(&mut self, hart_id: usize) -> Result<(), MachineError> {
        let mtime = self.platform.read_local_time()?;
        let lines = self.platform.interrupt_lines_for_hart(hart_id as u32)?;
        let csr = &mut self.harts[hart_id].core.state_mut().csr;
        csr.set_time(mtime);
        csr.set_machine_interrupt_lines(lines.msip, lines.mtip, lines.meip);
        csr.set_seip_external(lines.seip);
        Ok(())
    }

    /// Unified earliest future event timestamp across all non-`Parked`,
    /// non-`DebugHalted` harts, timed `MmioDevice`s, and `virtual_deadline`
    /// (ADR-0006 §3.2.2).
    pub(super) fn next_event_tick_smp(&self, now_tick: u64, mtime: u64) -> Option<u64> {
        const STIE: u64 = 1 << 5;
        const VSTIE: u64 = 1 << 6;
        const MTIE: u64 = 1 << 7;
        let mut earliest: Option<u64> = self.virtual_deadline;
        let mut consider = |tick: u64| {
            earliest = Some(earliest.map_or(tick, |cur| cur.min(tick)));
        };

        for (h, slot) in self.harts.iter().enumerate() {
            if slot.lifecycle == HartLifecycle::Parked || slot.core.in_debug_mode() {
                continue;
            }
            let csr = &slot.core.state().csr;
            if (csr.mie() & MTIE) != 0 {
                if let Ok(Some(compare)) = self.platform.read_mtimecmp_for_hart(h as u32) {
                    if mtime < compare {
                        if let Some(target) = now_tick.checked_add(compare - mtime) {
                            if target > now_tick {
                                consider(target);
                            }
                        }
                    }
                }
            }
            if csr.sstc_enabled() && (csr.mie() & STIE) != 0 {
                let compare = csr.stimecmp();
                if mtime < compare {
                    if let Some(target) = now_tick.checked_add(compare - mtime) {
                        if target > now_tick {
                            consider(target);
                        }
                    }
                }
            }
            if csr.vsstc_enabled() && (csr.mie() & VSTIE) != 0 {
                let vtime = mtime.wrapping_add(csr.htimedelta());
                let compare = csr.vstimecmp();
                if vtime < compare {
                    if let Some(target) = now_tick.checked_add(compare - vtime) {
                        if target > now_tick {
                            consider(target);
                        }
                    }
                }
            }
        }
        if self.has_custom_devices {
            if let Ok(Some(dev_deadline)) = self.platform.next_device_deadline() {
                if dev_deadline > now_tick {
                    consider(dev_deadline);
                }
            }
        }
        if let Some(replay_tick) = self.next_replay_tick() {
            if replay_tick > now_tick {
                consider(replay_tick);
            }
        }
        earliest
    }

    /// Executes `PlatformEvent::HartControl` lifecycle transitions emitted at
    /// turn end (ADR-0006 §3.3.1).
    pub(super) fn apply_hart_control_actions(
        &mut self,
        events: &[PlatformEvent],
        dm: Option<&crate::dm::DebugModule>,
    ) {
        for event in events {
            let PlatformEvent::HartControl(action) = event else {
                continue;
            };
            match *action {
                HartControlAction::Start { hart_id, start_pc } => {
                    let Some(slot) = self.harts.get_mut(hart_id as usize) else {
                        continue;
                    };
                    let stats = slot.core.take_fast_stats_for_reset();
                    let base = self.platform.form.core_translation_base();
                    slot.core.reset(start_pc, base);
                    if let Some(s) = stats {
                        slot.core.restore_fast_stats_after_reset(s);
                    }
                    slot.reset_pc = start_pc;
                    slot.lifecycle = HartLifecycle::Running;
                    if let Some(dm) = dm {
                        dm.apply_haltreq(&mut slot.core);
                        slot.dm_haltreq = slot.core.haltreq();
                    } else {
                        slot.core.set_haltreq(slot.dm_haltreq);
                    }
                }
                HartControlAction::Stop { hart_id } => {
                    let Some(slot) = self.harts.get_mut(hart_id as usize) else {
                        continue;
                    };
                    slot.lifecycle = HartLifecycle::Parked;
                    if self.active_hart_cursor == hart_id {
                        self.slice_turns_completed = 0;
                    }
                }
            }
        }
    }

    /// Partitions platform events so `HartControl` actions execute immediately
    /// while all other events (`SysconPoweroff`, `SysconReset`, `WatchdogReset`,
    /// `HtifWrite`, `UartTransmit`) are retained for delivery in `MachineTurn`.
    fn partition_and_apply_events(
        &mut self,
        due_events: Vec<PlatformEvent>,
        dm: Option<&crate::dm::DebugModule>,
    ) {
        if due_events.is_empty() {
            return;
        }
        let mut hart_control = Vec::new();
        for ev in due_events {
            if matches!(ev, PlatformEvent::HartControl(_)) {
                hart_control.push(ev);
            } else {
                self.pending_platform_events.push(ev);
            }
        }
        if !hart_control.is_empty() {
            self.apply_hart_control_actions(&hart_control, dm);
        }
    }

    fn append_platform_events(&mut self, out: &mut Vec<PlatformEvent>) -> Result<(), MachineError> {
        out.append(&mut self.pending_platform_events);
        out.extend(self.platform.take_events()?);
        Ok(())
    }

    fn event_is_terminal_or_reset(events: &[PlatformEvent]) -> bool {
        events.iter().any(PlatformEvent::is_terminal_or_reset)
    }

    pub(super) fn smp_fast_batch_configured(&self) -> bool {
        let mut cursor = self.active_hart_cursor as usize;
        for _ in 0..self.num_harts {
            let slot = &self.harts[cursor];
            if slot.lifecycle == HartLifecycle::Running
                && !slot.core.in_debug_mode()
                && !slot.core.is_wfi_waiting()
            {
                return slot.core.can_run_fast_batch();
            }
            cursor = (cursor + 1) % (self.num_harts as usize);
        }
        false
    }

    /// Selects the next runnable hart in cyclic ascending order starting from
    /// `active_hart_cursor`, skipping `Parked`, `DebugHalted`, and non-waking
    /// `WfiWaiting` harts.
    fn select_runnable_hart(&mut self) -> Result<(Option<u32>, bool, bool), MachineError> {
        let n = self.num_harts;
        let mut any_wfi = false;
        let mut any_debug = false;
        for _ in 0..n {
            let h = self.active_hart_cursor;
            let idx = h as usize;
            if self.harts[idx].lifecycle == HartLifecycle::Parked {
                self.advance_slice_cursor(h);
                continue;
            }
            if self.harts[idx].core.in_debug_mode() {
                any_debug = true;
                self.advance_slice_cursor(h);
                continue;
            }
            self.publish_single_hart_time(idx)?;
            if self.harts[idx].core.is_wfi_waiting() {
                if self.hart_wfi_can_wake(idx) {
                    return Ok((Some(h), any_wfi, any_debug));
                }
                any_wfi = true;
                self.advance_slice_cursor(h);
                continue;
            }
            return Ok((Some(h), any_wfi, any_debug));
        }
        Ok((None, any_wfi, any_debug))
    }

    pub(super) fn count_non_runnable_state(&self) -> (bool, bool, bool) {
        let mut any_runnable = false;
        let mut any_wfi = false;
        let mut any_debug = false;
        for (h, slot) in self.harts.iter().enumerate() {
            if slot.lifecycle == HartLifecycle::Parked {
                continue;
            }
            if slot.core.in_debug_mode() {
                any_debug = true;
            } else if slot.core.is_wfi_waiting() && !self.hart_wfi_can_wake(h) {
                any_wfi = true;
            } else {
                any_runnable = true;
            }
        }
        (any_runnable, any_wfi, any_debug)
    }

    /// Bounded multi-hart fast-path batch execution (ADR-0006 §3.4).
    ///
    /// Maintains bit-exact parity with `turn_smp` single-step execution at the
    /// same `smp_slice_turns`.
    pub(super) fn run_fast_batch_smp(
        &mut self,
        max_steps: u64,
        tohost_pa: u64,
    ) -> Result<crate::core::fast::FastBatchOutcome, MachineError> {
        use crate::core::fast::FastBatchOutcome;
        if max_steps == 0 || self.quantum != 0 {
            return Ok(FastBatchOutcome::ZERO);
        }
        let (Some(bus_arc), Some(ram_arc)) = (
            self.platform.native_bus().cloned(),
            self.platform.native_ram(),
        ) else {
            return Ok(FastBatchOutcome::ZERO);
        };
        if self.pending_terminal_event
            || self.pending_on_time_failure.is_some()
            || !self.pending_platform_events.is_empty()
            || !self.platform.events_empty()?
        {
            return Ok(FastBatchOutcome::ZERO);
        }
        // Check for due replay inputs or custom device deadlines before entering the batch.
        if self.has_replay_player() {
            let vtime = self.platform.read_virtual_time()?;
            if self.has_due_replay_event(vtime) {
                return Ok(FastBatchOutcome::ZERO);
            }
        }
        if self.has_custom_devices {
            let vtime = self.platform.read_virtual_time()?;
            if self
                .platform
                .next_device_deadline()?
                .is_some_and(|d| d <= vtime)
            {
                return Ok(FastBatchOutcome::ZERO);
            }
        }

        self.publish_platform_time()?;
        let (Some(h), _, _) = self.select_runnable_hart()? else {
            return Ok(FastBatchOutcome::ZERO);
        };
        let idx = h as usize;
        if !self.harts[idx].core.can_run_fast_batch() {
            return Ok(FastBatchOutcome::ZERO);
        }

        let (now_tick, mtime, ram_base, ram_size) = {
            let bus = bus_arc.lock().map_err(|_| MachineError::Poisoned)?;
            let (base, size) = bus.ram_window();
            (bus.virtual_time(), bus.mtime(), base, size)
        };
        let remaining_slice = self
            .smp_slice_turns
            .get()
            .saturating_sub(self.slice_turns_completed);
        let mut limit = max_steps.min(4096).min(remaining_slice);
        if let Some(next_tick) = self.next_event_tick_smp(now_tick, mtime) {
            if next_tick <= now_tick {
                return Ok(FastBatchOutcome::ZERO);
            }
            let delta = next_tick - now_tick;
            if delta < limit {
                limit = delta;
            }
        }
        if mtime.checked_add(limit).is_none() {
            limit = u64::MAX - mtime;
        }
        if now_tick.checked_add(limit).is_none() {
            limit = limit.min(u64::MAX - now_tick);
        }
        if limit == 0 {
            return Ok(FastBatchOutcome::ZERO);
        }

        let ram_tohost_offset = tohost_pa
            .checked_sub(ram_base)
            .filter(|&off| crate::memory::contains_range(0, ram_size, off, 8));

        let ram = ram_arc.lock().map_err(|_| MachineError::Poisoned)?;
        let core = &mut self.harts[idx].core;
        core.sync_caches_with_locked_ram(&ram);
        let mut rejected_pre_tohost = false;
        let (mut outcome, mut invalidated_remote, mut pre_cursor, mut post_cursor) = ram
            .with_fast_slice_for_hart(h, |slice, track_writes, cursor, recorder| {
                if let Some(off) = ram_tohost_offset {
                    let o = off as usize;
                    let existing = u64::from_le_bytes(slice[o..o + 8].try_into().unwrap());
                    if crate::platform::try_extract_exit_code(existing).is_some() {
                        rejected_pre_tohost = true;
                        return (FastBatchOutcome::ZERO, false);
                    }
                }
                let out = core.run_fast_batch_on_ram_with_break(
                    crate::core::fast::FastRamSlice {
                        bytes: slice,
                        base: ram_base,
                        write_gen: cursor.write_gen,
                        tohost_offset: ram_tohost_offset,
                        track_writes,
                    },
                    limit,
                    |off, len| recorder.record_and_check(off, len),
                );
                (out, out.wrote_ram)
            });
        drop(ram);

        if rejected_pre_tohost {
            return Ok(FastBatchOutcome::ZERO);
        }
        if outcome.executed == 0 && self.harts[idx].core.take_fast_fp_retry() {
            let ram = ram_arc.lock().map_err(|_| MachineError::Poisoned)?;
            let core = &mut self.harts[idx].core;
            (outcome, invalidated_remote, pre_cursor, post_cursor) =
                ram.with_fast_slice_for_hart(h, |slice, track_writes, cursor, recorder| {
                    if let Some(off) = ram_tohost_offset {
                        let o = off as usize;
                        let existing = u64::from_le_bytes(slice[o..o + 8].try_into().unwrap());
                        if crate::platform::try_extract_exit_code(existing).is_some() {
                            return (FastBatchOutcome::ZERO, false);
                        }
                    }
                    let out = core.run_fast_batch_on_ram_with_break(
                        crate::core::fast::FastRamSlice {
                            bytes: slice,
                            base: ram_base,
                            write_gen: cursor.write_gen,
                            tohost_offset: ram_tohost_offset,
                            track_writes,
                        },
                        limit,
                        |off, len| recorder.record_and_check(off, len),
                    );
                    (out, out.wrote_ram)
                });
            drop(ram);
        }

        // Advance this hart's own dirty-log cursor so its non-SMC/non-PT cache
        // entries survive its own batch stores (remote harts still see the
        // dirty-log entries). On `bulk_gen` change, keep the old cursor so the
        // next sync conservatively performs a full invalidation.
        if post_cursor.bulk_gen == pre_cursor.bulk_gen {
            self.harts[idx].core.set_caches_dirty_cursor(
                post_cursor,
                outcome.wrote_ram && outcome.preserve_tlb_write_gen,
            );
        }

        if outcome.executed > 0 {
            self.consecutive_idle_jumps_without_turn = 0;
            self.harts[idx].completed_turns += outcome.executed;
            self.harts[idx].retired_instructions += outcome.executed;
            self.slice_turns_completed += outcome.executed;
            {
                let mut bus = bus_arc.lock().map_err(|_| MachineError::Poisoned)?;
                bus.advance_mtime_by_wrapping(outcome.executed);
            }
            self.publish_platform_time()?;
            // Strict ADR-0006 §3.1.4 slice-yield check. Reaching `batch_limit`
            // from `next_event_tick` or `4096` without exhausting the slice is
            // batch-split-only and resumes the same hart.
            if outcome.hit_tohost
                || invalidated_remote
                || self.slice_turns_completed >= self.smp_slice_turns.get()
            {
                self.advance_slice_cursor(h);
            }
        }
        Ok(outcome)
    }

    /// Public `Machine::settle_wait` entry point for `num_harts > 1`.
    pub(super) fn settle_wait_smp_public(&mut self) -> WaitSettlement {
        let (any_runnable, any_wfi, any_debug) = self.count_non_runnable_state();
        if any_runnable || (any_debug && !any_wfi) {
            return WaitSettlement::NotWaiting;
        }
        self.settle_wait_smp()
    }

    /// Unified multi-hart `settle_wait` honoring `next_event_tick_smp`,
    /// `DebugHalted` precedence, all-`Parked` device deadlines, and the
    /// bounded zero-wake idle-jump guard (ADR-0006 §§3.2.2, 3.3.3).
    pub(super) fn settle_wait_smp(&mut self) -> WaitSettlement {
        let Ok(mtime) = self.platform.read_mtime() else {
            return WaitSettlement::NoProgress;
        };
        let Ok(now_tick) = self.platform.read_virtual_time() else {
            return WaitSettlement::NoProgress;
        };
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
        let has_due_replay = replay_deadline.is_some_and(|d| d <= now_tick);
        let has_due_device = dev_deadline.is_some_and(|d| d <= now_tick);
        let has_due_event = has_due_replay || has_due_device;
        let next_tick = self.next_event_tick_smp(now_tick, mtime);
        let (jump_delta, settlement) = if has_due_event {
            (0, WaitSettlement::Jumped)
        } else if let Some(target) = next_tick {
            let delta = target.saturating_sub(now_tick);
            if self.virtual_deadline == Some(target) {
                (delta, WaitSettlement::Deadline)
            } else {
                (delta, WaitSettlement::Jumped)
            }
        } else {
            let (_, _, any_debug) = self.count_non_runnable_state();
            return if any_debug {
                WaitSettlement::DebugHalted
            } else {
                WaitSettlement::NoProgress
            };
        };

        if settlement == WaitSettlement::Deadline && jump_delta == 0 {
            return WaitSettlement::Deadline;
        }
        if !has_due_event && settlement == WaitSettlement::Jumped && jump_delta == 0 {
            let (_, _, any_debug) = self.count_non_runnable_state();
            return if any_debug {
                WaitSettlement::DebugHalted
            } else {
                WaitSettlement::NoProgress
            };
        }

        let had_finite_non_device_before = (timed_devices_active || replay_active)
            && self.has_finite_non_device_wake(now_tick, mtime);

        if jump_delta > 0 {
            let clamped = jump_delta.min(u64::MAX - now_tick);
            if self.platform.advance_idle_jump(clamped).is_err() {
                return WaitSettlement::NoProgress;
            }
            // ADR-0006 §3.1.2: reset persistent cursor after global idle advance.
            self.active_hart_cursor = 0;
            self.slice_turns_completed = 0;
        }

        let mut warm_reset_fired = false;
        let mut terminal_event = false;
        let target_vtime = self.platform.read_virtual_time().unwrap_or(now_tick);
        // Step 1 (ADR-0006 §3.2.2): admit due replay inputs first.
        if replay_active && self.has_due_replay_event(target_vtime) {
            if let Err(err) = self.admit_due_replay_inputs(target_vtime) {
                let pc = self.harts[self.active_hart_cursor as usize].core.state().pc;
                let failure = Self::replay_error_to_failure(pc, err);
                self.pending_on_time_failure = Some(failure);
                return WaitSettlement::Jumped;
            }
        }
        // Step 2: invoke due MmioDevice::on_time callbacks.
        if self.has_custom_devices {
            match self.platform.admit_due_events(target_vtime) {
                Ok(Ok(outcome)) => {
                    warm_reset_fired = outcome.warm_reset.is_some();
                    terminal_event = outcome.has_terminal_event;
                    if terminal_event {
                        self.pending_terminal_event = true;
                    }
                    if let Some(kind) = outcome.warm_reset {
                        if self.handle_warm_reset(kind).is_err() {
                            return WaitSettlement::NoProgress;
                        }
                    }
                    if let Ok(due_events) = self.platform.take_events() {
                        self.partition_and_apply_events(due_events, None);
                    }
                }
                Ok(Err((device, err))) => {
                    let pc = self.harts[self.active_hart_cursor as usize].core.state().pc;
                    let failure = Self::on_time_error_to_failure(pc, device, err);
                    self.pending_on_time_failure = Some(failure);
                    return WaitSettlement::Jumped;
                }
                Err(_) => return WaitSettlement::NoProgress,
            }
        }
        let _ = self.publish_platform_time();
        let _ = self.platform.clear_remote_reservation_invalidated();

        if timed_devices_active
            && !warm_reset_fired
            && !terminal_event
            && matches!(settlement, WaitSettlement::Jumped)
        {
            let new_mtime = self.platform.read_mtime().unwrap_or(0);
            let has_finite_non_device_after =
                self.has_finite_non_device_wake(target_vtime, new_mtime);
            let is_device_only = !had_finite_non_device_before && !has_finite_non_device_after;
            let (any_runnable, _, _) = self.count_non_runnable_state();
            if is_device_only && !any_runnable {
                self.consecutive_idle_jumps_without_turn =
                    self.consecutive_idle_jumps_without_turn.saturating_add(1);
                if self.consecutive_idle_jumps_without_turn >= self.max_consecutive_idle_jumps.get()
                {
                    let (_, _, any_debug) = self.count_non_runnable_state();
                    return if any_debug {
                        WaitSettlement::DebugHalted
                    } else {
                        WaitSettlement::NoProgress
                    };
                }
            }
        }
        settlement
    }

    fn non_runnable_transition(&self, outcome: StepOutcome, hart_id: usize) -> HartTransition {
        let state = self.harts[hart_id].core.state();
        let minstret = state.csr.minstret_value();
        HartTransition {
            outcome,
            control: ControlFacts {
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

    /// Multi-hart SMP turn execution preserving exact single-step parity with
    /// [`Self::run_fast_batch_smp`] (ADR-0006 §3).
    pub(super) fn turn_smp(
        &mut self,
        lease: Lease,
        observe: bool,
        sample: bool,
        single_step: bool,
    ) -> Result<MachineTurn, MachineError> {
        let mut idle_stop = (false, false);
        let mut on_time_unknown = false;
        let mut synthetic_terminal_boundary = false;
        let mut chosen_hart_id = self.active_hart_cursor;
        let mut events = Vec::new();

        let hart = loop {
            self.platform.begin_transport_turn()?;
            if let Some((failure, is_unknown)) = self.pending_on_time_failure.take() {
                on_time_unknown = is_unknown;
                break self.failure_transition(failure);
            }
            if self.pending_terminal_event {
                self.pending_terminal_event = false;
                synthetic_terminal_boundary = !self.all_non_parked_wfi_waiting();
                self.append_platform_events(&mut events)?;
                break self.non_runnable_transition(
                    StepOutcome::Waiting,
                    self.active_hart_cursor as usize,
                );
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
                let was_all_wfi = self.all_non_parked_wfi_waiting();
                let now_vtime = self.platform.read_virtual_time()?;
                if let Some((failure, is_unknown)) = self.admit_due_events_or_failure(now_vtime)? {
                    on_time_unknown = is_unknown;
                    break self.failure_transition(failure);
                }
                let due_events = self.platform.take_events()?;
                self.partition_and_apply_events(due_events, None);
                if self.pending_terminal_event {
                    self.pending_terminal_event = false;
                    synthetic_terminal_boundary = !was_all_wfi;
                    self.append_platform_events(&mut events)?;
                    break self.non_runnable_transition(
                        StepOutcome::Waiting,
                        self.active_hart_cursor as usize,
                    );
                }
                let _ = self.platform.clear_remote_reservation_invalidated();
            }
            self.publish_platform_time()?;
            let (selected, any_wfi, any_debug) = self.select_runnable_hart()?;
            if let Some(h) = selected {
                chosen_hart_id = h;
                let idx = h as usize;
                if self.diagnostics_enabled {
                    let st = self.harts[idx].core.state();
                    self.platform
                        .set_diagnostic_context(Some(st.pc), Some(st.privilege));
                }
                self.harts[idx].core.sync_caches_with_dirty_log();
                let transition = self.harts[idx].core.step_transition(observe);
                let waiting = matches!(transition.outcome, StepOutcome::Waiting);
                let debug_without_turn = matches!(
                    transition.outcome,
                    StepOutcome::DebugHalted {
                        completed_turn: false,
                        ..
                    }
                );
                let outcome_failed = matches!(transition.outcome, StepOutcome::SimulatorFailure(_));
                let completed_turn = !(outcome_failed || waiting || debug_without_turn);

                let mmio_write_committed = self.platform.take_mmio_write_committed()?;
                let remote_res_invalidated = self.platform.take_remote_reservation_invalidated()?;
                let mut warm_reset = false;
                if completed_turn {
                    self.consecutive_idle_jumps_without_turn = 0;
                    self.harts[idx].completed_turns += 1;
                    self.slice_turns_completed += 1;
                    if matches!(transition.outcome, StepOutcome::InstructionRetired(_)) {
                        self.harts[idx].retired_instructions += 1;
                    }
                    let new_start = events.len();
                    self.append_platform_events(&mut events)?;
                    let pending_reset = if self.has_custom_devices {
                        self.platform.take_pending_warm_reset()?
                    } else {
                        None
                    };
                    let dominated = self.warm_reboot_on_syscon_reset
                        && events.iter().any(PlatformEvent::is_poweroff_or_htif_exit);
                    // Charge the originating completed turn's tick BEFORE
                    // capturing the warm-reset virtual_time bias so post-reset
                    // `mtime` starts at `0` while `virtual_time` retains this
                    // turn's tick (matching single-hart `turn()` and ADR-0006 §3.2.1).
                    self.platform.advance_mtime()?;
                    if let Some(kind) = pending_reset.filter(|_| !dominated) {
                        warm_reset = true;
                        self.platform.apply_warm_reset(kind)?;
                        self.handle_warm_reset(kind)?;
                    } else {
                        self.apply_hart_control_actions(&events[new_start..], None);
                        self.publish_platform_time()?;
                    }
                } else if !outcome_failed {
                    self.append_platform_events(&mut events)?;
                }

                let entered_wfi = self.harts[idx].core.is_wfi_waiting();
                let spin_wait_yield = match &transition.outcome {
                    StepOutcome::InstructionRetired(info) => self.harts[idx]
                        .core
                        .instruction_yields_smp_slice(info.instruction, info.instruction_length),
                    _ => false,
                };
                let parked_now = self.harts[idx].lifecycle == HartLifecycle::Parked;
                let entered_debug = matches!(transition.outcome, StepOutcome::DebugHalted { .. });
                let terminal_or_reset = warm_reset || Self::event_is_terminal_or_reset(&events);
                let should_yield = self.slice_turns_completed >= self.smp_slice_turns.get()
                    || mmio_write_committed
                    || remote_res_invalidated
                    || spin_wait_yield
                    || entered_wfi
                    || waiting
                    || entered_debug
                    || parked_now
                    || terminal_or_reset
                    || outcome_failed;
                if should_yield && !warm_reset {
                    self.advance_slice_cursor(h);
                }

                // Under multi-hart `run()`, a single hart entering `WfiWaiting`
                // or `DebugHalted` must not stop other runnable harts unless a
                // terminal or reset event was admitted on this iteration.
                if !single_step && (waiting || debug_without_turn) && !terminal_or_reset {
                    let (still_runnable, _, _) = self.count_non_runnable_state();
                    if still_runnable {
                        continue;
                    }
                    // No runnable hart left: fall through to non-runnable handling.
                    let (_, now_wfi, now_debug) = self.count_non_runnable_state();
                    if now_debug && !now_wfi {
                        self.append_platform_events(&mut events)?;
                        break self.non_runnable_transition(
                            StepOutcome::DebugHalted {
                                cause: DebugCause::HaltReq,
                                completed_turn: false,
                            },
                            idx,
                        );
                    }
                    let was_all_wfi = self.all_non_parked_wfi_waiting();
                    match self.settle_wait_smp() {
                        WaitSettlement::NoProgress | WaitSettlement::DebugHalted => {
                            self.append_platform_events(&mut events)?;
                            if self.pending_terminal_event {
                                self.pending_terminal_event = false;
                                synthetic_terminal_boundary = !was_all_wfi;
                                break self.non_runnable_transition(StepOutcome::Waiting, idx);
                            }
                            if now_debug {
                                break self.non_runnable_transition(
                                    StepOutcome::DebugHalted {
                                        cause: DebugCause::HaltReq,
                                        completed_turn: false,
                                    },
                                    idx,
                                );
                            }
                            idle_stop = (true, false);
                            break self.non_runnable_transition(StepOutcome::Waiting, idx);
                        }
                        WaitSettlement::Deadline => {
                            self.append_platform_events(&mut events)?;
                            let has_terminal = self.pending_terminal_event
                                || events.iter().any(|ev| ev.terminal_exit_code().is_some());
                            self.pending_terminal_event = false;
                            if has_terminal {
                                synthetic_terminal_boundary = !was_all_wfi;
                                idle_stop = (false, false);
                            } else {
                                idle_stop = (false, true);
                            }
                            break self.non_runnable_transition(StepOutcome::Waiting, idx);
                        }
                        WaitSettlement::Jumped | WaitSettlement::NotWaiting => {
                            if let Some((failure, is_unknown)) = self.pending_on_time_failure.take()
                            {
                                on_time_unknown = is_unknown;
                                break self.failure_transition(failure);
                            }
                            if self.pending_terminal_event {
                                self.pending_terminal_event = false;
                                synthetic_terminal_boundary = !was_all_wfi;
                                self.append_platform_events(&mut events)?;
                                break self.non_runnable_transition(StepOutcome::Waiting, idx);
                            }
                            if self.reached_virtual_deadline() {
                                self.append_platform_events(&mut events)?;
                                idle_stop = (false, true);
                                break self.non_runnable_transition(StepOutcome::Waiting, idx);
                            }
                            continue;
                        }
                    }
                }
                break transition;
            }

            // Zero runnable harts across all N slots.
            let fallback_idx = self.active_hart_cursor as usize;
            if single_step {
                self.append_platform_events(&mut events)?;
                if any_wfi {
                    break self.non_runnable_transition(StepOutcome::Waiting, fallback_idx);
                }
                if any_debug {
                    break self.non_runnable_transition(
                        StepOutcome::DebugHalted {
                            cause: DebugCause::HaltReq,
                            completed_turn: false,
                        },
                        fallback_idx,
                    );
                }
                idle_stop = (true, false);
                break self.non_runnable_transition(StepOutcome::Waiting, fallback_idx);
            }
            if any_debug && !any_wfi {
                self.append_platform_events(&mut events)?;
                break self.non_runnable_transition(
                    StepOutcome::DebugHalted {
                        cause: DebugCause::HaltReq,
                        completed_turn: false,
                    },
                    fallback_idx,
                );
            }
            let was_all_wfi = self.all_non_parked_wfi_waiting();
            match self.settle_wait_smp() {
                WaitSettlement::NoProgress | WaitSettlement::DebugHalted => {
                    self.append_platform_events(&mut events)?;
                    if self.pending_terminal_event {
                        self.pending_terminal_event = false;
                        synthetic_terminal_boundary = !was_all_wfi;
                        break self.non_runnable_transition(StepOutcome::Waiting, fallback_idx);
                    }
                    if any_debug {
                        break self.non_runnable_transition(
                            StepOutcome::DebugHalted {
                                cause: DebugCause::HaltReq,
                                completed_turn: false,
                            },
                            fallback_idx,
                        );
                    }
                    idle_stop = (true, false);
                    break self.non_runnable_transition(StepOutcome::Waiting, fallback_idx);
                }
                WaitSettlement::Deadline => {
                    self.append_platform_events(&mut events)?;
                    let has_terminal = self.pending_terminal_event
                        || events.iter().any(|ev| ev.terminal_exit_code().is_some());
                    self.pending_terminal_event = false;
                    if has_terminal {
                        synthetic_terminal_boundary = !was_all_wfi;
                        idle_stop = (false, false);
                    } else {
                        idle_stop = (false, true);
                    }
                    break self.non_runnable_transition(StepOutcome::Waiting, fallback_idx);
                }
                WaitSettlement::Jumped | WaitSettlement::NotWaiting => {
                    if let Some((failure, is_unknown)) = self.pending_on_time_failure.take() {
                        on_time_unknown = is_unknown;
                        break self.failure_transition(failure);
                    }
                    if self.pending_terminal_event {
                        self.pending_terminal_event = false;
                        synthetic_terminal_boundary = !was_all_wfi;
                        self.append_platform_events(&mut events)?;
                        break self.non_runnable_transition(StepOutcome::Waiting, fallback_idx);
                    }
                    if self.reached_virtual_deadline() {
                        self.append_platform_events(&mut events)?;
                        idle_stop = (false, true);
                        break self.non_runnable_transition(StepOutcome::Waiting, fallback_idx);
                    }
                }
            }
        };

        let waiting = matches!(hart.outcome, StepOutcome::Waiting);
        let outcome_failed = matches!(hart.outcome, StepOutcome::SimulatorFailure(_));
        let uncertain = on_time_unknown
            || self
                .harts
                .iter()
                .any(|s| s.core.unresolved_physical_access().is_some());
        let failure = match &hart.outcome {
            StepOutcome::SimulatorFailure(failure) => Some(failure.clone()),
            _ => None,
        };
        let tohost = (sample && !outcome_failed).then(|| self.sample());
        let receipt = lease.boundary(uncertain, failure)?;
        let (lifecycle, uncertain) = receipt.boundary_state()?;
        Ok(MachineTurn {
            hart_id: chosen_hart_id,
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
                quantum: None,
                ..BoundaryFacts::default()
            },
            #[cfg(feature = "capi")]
            wake_blocked: false,
            synthetic_terminal_boundary,
            _receipt: receipt,
        })
    }
}
