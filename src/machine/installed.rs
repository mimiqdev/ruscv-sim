//! Installed Machine runtime association, Platform build, fast-batch execution, and warm reset.

use super::*;

/// A test hook that runs at every turn start with the installed Platform.
#[cfg(test)]
pub(super) type AfterTurnStart = Arc<dyn Fn(&Platform) + Send + Sync>;

pub(super) struct Installed {
    pub(super) harts: Vec<HartSlot>,
    pub(super) num_harts: u32,
    pub(super) smp_slice_turns: NonZeroU64,
    pub(super) active_hart_cursor: u32,
    pub(super) slice_turns_completed: u64,
    pub(super) secondary_hart_reset_policy: SecondaryHartResetPolicy,
    pub(super) boot_a2: Option<u64>,
    pub(super) platform: Platform,
    pub(super) image: Arc<LoadImage>,
    /// The Machine's selected temporal-coupling quantum in Platform ticks
    /// (quantum D2/D3); zero is off.
    pub(super) quantum: u64,
    /// Stops an idle jump when it is earlier than the next `mtimecmp`.
    /// Not a CLI flag.
    pub(super) virtual_deadline: Option<u64>,
    /// Pending `on_time` failure captured inside `settle_wait`.
    pub(super) pending_on_time_failure: Option<(crate::core::SimulatorFailure, bool)>,
    /// Set when a timed device emitted a terminal/reset event (`SysconPoweroff`,
    /// `SysconReset`, or terminal `HtifWrite`) outside a completed guest turn.
    pub(super) pending_terminal_event: bool,
    /// Non-`HartControl` platform events drained during SMP due-event admission
    /// so they are never dropped before being returned in `MachineTurn::events`.
    pub(super) pending_platform_events: Vec<PlatformEvent>,
    /// Maximum consecutive device-only zero-wake idle jumps allowed.
    pub(super) max_consecutive_idle_jumps: NonZeroU64,
    /// Consecutive device-only zero-wake idle jumps without a completed turn.
    pub(super) consecutive_idle_jumps_without_turn: u64,
    /// Whether `--trace-mmio` or `--warn-mmio` diagnostics are enabled.
    pub(super) diagnostics_enabled: bool,
    /// Cached construction predicate: true only when the selected AIA mode has
    /// an IMSIC, so `transfer_deposits()` is one failed branch when it does not.
    pub(super) imsic_present: bool,
    /// Whether a non-`ruscv-virt` custom board is installed (timed hooks / watchdog reset).
    pub(super) has_custom_devices: bool,
    /// Whether `PlatformEvent::SysconReset` executes an in-run `ResetKind::Software`
    /// warm reboot instead of terminating with exit code `0`.
    pub(super) warm_reboot_on_syscon_reset: bool,
    /// Effective Hart `0` reset vector (`board.reset_vector()` or `image.entry_point()`).
    pub(super) reset_pc: u64,
    /// Initial boot handoff registers re-applied on in-run watchdog resets.
    pub(super) boot_regs: Option<BootRegs>,
    /// Active deterministic input recorder (`--record-inputs`).
    pub(super) replay_recorder: Option<replay::ReplayRecorder>,
    /// Active deterministic input player (`--replay-inputs`).
    pub(super) replay_player: Option<replay::ReplayPlayer>,
    #[cfg(test)]
    pub(super) before_turn: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Runs inside the turn, after the turn-start sample and before the Hart's
    /// own access, so a test can inject the flush only a turn in progress holds.
    #[cfg(test)]
    pub(super) after_turn_start: Option<AfterTurnStart>,
    /// quantum D9: see [`TimeLedger`].
    #[cfg(test)]
    pub(super) ledger: std::cell::Cell<TimeLedger>,
}

impl Installed {
    pub(super) fn build(
        config: &MachineConfig,
        image: Arc<LoadImage>,
    ) -> Result<Self, MachineError> {
        Self::build_with_reset(config, image, ResetKind::Por)
    }

    pub(super) fn build_with_reset(
        config: &MachineConfig,
        image: Arc<LoadImage>,
        reset_kind: ResetKind,
    ) -> Result<Self, MachineError> {
        super::config::validate_aia_config(config)?;
        if config.isa != IsaProfile::Rva23S64
            && (config.svade == Some(true) || config.svadu == Some(true))
        {
            return Err(MachineError::UnsupportedAdCapabilities);
        }
        // ADR-0006 §6.3.3: deterministic record/replay is native-only and cannot
        // run both record and replay simultaneously.
        if config.record_inputs.is_some() && config.replay_inputs.is_some() {
            return Err(MachineError::Replay(
                "cannot enable --record-inputs and --replay-inputs simultaneously".into(),
            ));
        }
        if config.has_replay_mode()
            && (config.platform != PlatformKind::Native || !config.transport.is_native())
        {
            return Err(MachineError::UnsupportedTransport);
        }
        let route = if config.allow_unbounded_native_extensions
            && matches!(config.transport, Transport::Native)
        {
            crate::ext::CompositionRoute::UnboundedNative
        } else {
            crate::ext::CompositionRoute::Bounded
        };
        let effective_max_paging = config.effective_max_paging_mode();
        let effective_pmp_entries = config.effective_pmp_entries();
        let effective_pointer_masking = config.effective_pointer_masking();
        let effective_svinval = config.effective_svinval();
        let effective_svnapot = config.effective_svnapot();
        let effective_ssstateen = config.effective_ssstateen();
        let effective_sscofpmf = config.effective_sscofpmf();
        let effective_hypervisor = config.effective_hypervisor();
        let registry = if config.extensions.is_empty() && config.isa.builtin_extensions().is_empty()
        {
            None
        } else {
            Some(Arc::new(
                crate::ext::ExtensionRegistry::build_with_all_capabilities(
                    config.isa,
                    effective_max_paging,
                    effective_svinval,
                    effective_ssstateen,
                    effective_sscofpmf,
                    effective_hypervisor,
                    route,
                    config.extensions.clone(),
                )?,
            ))
        };
        let platform = Platform::build_with_extensions_and_reset(
            config,
            &image,
            registry.as_deref(),
            reset_kind,
        )?;
        let reset_pc = config
            .board
            .reset_vector()
            .unwrap_or_else(|| image.entry_point());
        let ram_base = platform.ram_base();
        let num_harts = config.num_harts;
        let smp_mode = num_harts > 1;
        let mut harts = Vec::with_capacity(num_harts as usize);
        for h in 0..num_harts {
            let mut core = RiscvCore::new_with_physical_access_and_hart_id(
                platform.typed.clone(),
                platform.typed.clone(),
                platform.hart_fetch[h as usize].clone(),
                platform.hart_data[h as usize].clone(),
                h,
            );
            core.set_smp_mode(smp_mode);
            core.configure_aia(config.aia, config.geilen);
            // The Machine owns the ISA profile + extension recipe and composes them
            // transactionally at Hart construction (ADR-0003, ADR-0005 §2.1.2).
            core.set_max_paging_mode_unchecked(effective_max_paging);
            core.set_pmp_entries(effective_pmp_entries);
            core.install_composed_registry(config.isa, registry.clone());
            core.set_pointer_masking(effective_pointer_masking);
            core.set_svinval_unchecked(effective_svinval);
            core.set_svnapot(effective_svnapot);
            core.set_svade(config.svade.unwrap_or_else(|| config.isa.default_svade()));
            core.set_svadu(config.svadu.unwrap_or_else(|| config.isa.default_svadu()));
            core.set_ssstateen_unchecked(effective_ssstateen);
            core.set_sscofpmf_unchecked(effective_sscofpmf);
            core.set_hypervisor_unchecked(effective_hypervisor);
            core.set_ram_window(ram_base, platform.ram_size());
            core.set_ram_tohost_window(platform.ram_tohost_offset.map(|off| ram_base + off));
            if config.platform == PlatformKind::Native {
                core.set_physical_storage_alignment(ram_base, platform.ram_size());
            }
            core.set_verbose(config.verbose);
            core.reset(reset_pc, platform.form.core_translation_base());
            if let Some(regs) = config.boot_regs {
                core.state_mut().regs[10] = if num_harts > 1 { u64::from(h) } else { regs.a0 };
                core.state_mut().regs[11] = regs.a1;
                core.state_mut().regs[12] = config.boot_a2.unwrap_or(0);
            } else if let Some(a2) = config.boot_a2 {
                core.state_mut().regs[12] = a2;
            }
            let lifecycle = match config.secondary_hart_reset_policy {
                SecondaryHartResetPolicy::AllRunnableAtReset => HartLifecycle::Running,
                SecondaryHartResetPolicy::SecondaryParkedAtReset => {
                    if h == 0 {
                        HartLifecycle::Running
                    } else {
                        HartLifecycle::Parked
                    }
                }
            };
            harts.push(HartSlot {
                core,
                lifecycle,
                reset_pc,
                completed_turns: 0,
                retired_instructions: 0,
                dm_haltreq: false,
            });
        }
        let (replay_recorder, replay_player) = if config.has_replay_mode() {
            let misa = harts[0].core.read_csr(crate::csr::machine::MISA).ok();
            let rvv_vlen_bytes = harts[0].core.read_csr(crate::ext::rvv::CSR_VLENB).ok();
            let selected_fromhost = config.fromhost_override.or_else(|| image.fromhost());
            let mut input_paths: Vec<&std::path::Path> = config
                .record_forbidden_inputs
                .iter()
                .map(std::path::PathBuf::as_path)
                .collect();
            if let Some(ref blk) = config.virtio_blk {
                if let VirtioBlkBackend::File(ref disk_path) = blk.backend {
                    input_paths.push(disk_path.as_path());
                }
            }
            if let Some(ref record_path) = config.record_inputs {
                replay::check_record_path_no_alias(record_path, &input_paths)?;
            }
            let header = replay::compute_replay_header(
                config,
                &image,
                ram_base,
                reset_pc,
                platform.ram_size(),
                platform.selected_tohost,
                selected_fromhost,
                registry.as_deref(),
                misa,
                rvv_vlen_bytes,
            )?;
            if let Some(ref record_path) = config.record_inputs {
                (
                    Some(replay::ReplayRecorder::create(
                        record_path,
                        &header,
                        &input_paths,
                    )?),
                    None,
                )
            } else if let Some(ref replay_path) = config.replay_inputs {
                (
                    None,
                    Some(replay::ReplayPlayer::load_and_validate(
                        replay_path,
                        &header,
                    )?),
                )
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };
        Ok(Self {
            harts,
            num_harts,
            smp_slice_turns: config.smp_slice_turns,
            active_hart_cursor: 0,
            slice_turns_completed: 0,
            secondary_hart_reset_policy: config.secondary_hart_reset_policy,
            boot_a2: config.boot_a2,
            platform,
            image,
            quantum: config.quantum,
            virtual_deadline: None,
            pending_on_time_failure: None,
            pending_terminal_event: false,
            pending_platform_events: Vec::new(),
            max_consecutive_idle_jumps: config.max_consecutive_idle_jumps,
            consecutive_idle_jumps_without_turn: 0,
            diagnostics_enabled: config.mmio_trace.is_some() || config.warn_mmio,
            imsic_present: config.aia.has_imsic(),
            has_custom_devices: !config.board.is_ruscv_virt(),
            warm_reboot_on_syscon_reset: config.board.warm_reboot_on_syscon_reset(),
            reset_pc,
            boot_regs: config.boot_regs,
            replay_recorder,
            replay_player,
            #[cfg(test)]
            before_turn: None,
            #[cfg(test)]
            after_turn_start: None,
            #[cfg(test)]
            ledger: std::cell::Cell::new(TimeLedger::default()),
        })
    }
    /// The one Machine deposit-transfer function (ADR-0008 §4.2).
    ///
    /// ORs every Platform deposit bitset into the target Hart's interrupt file
    /// and clears the bitsets. It cannot fail and does not advance time.
    #[inline]
    pub(super) fn transfer_deposits(&mut self) {
        if !self.imsic_present {
            return;
        }
        let deposits = self.platform.take_imsic_deposits();
        for deposit in deposits {
            let Some(slot) = self.harts.get_mut(deposit.hart as usize) else {
                continue;
            };
            let kind = match deposit.file {
                crate::platform::ImsicFileKind::Machine => crate::csr::AiaFileKind::Machine,
                crate::platform::ImsicFileKind::Supervisor => crate::csr::AiaFileKind::Supervisor,
                crate::platform::ImsicFileKind::Guest(index) => {
                    crate::csr::AiaFileKind::Guest(index)
                }
            };
            slot.core
                .state_mut()
                .csr
                .apply_imsic_deposit(kind, &deposit.bits);
        }
    }

    /// Attaches the Hart-owned software TLB after `host_port::attach` installs
    /// the standard physical-port wrappers (dev-plan D2). Only active on the
    /// native RAM route (`platform.native_ram()` is `Some`); TLM routes keep
    /// explicit physical page-table walks with zero bypass.
    pub(super) fn attach_native_ram_tlb(&mut self) -> Result<(), MachineError> {
        if let Some(ram) = self.platform.native_ram() {
            let write_gen = ram
                .lock()
                .map_err(|_| MachineError::Poisoned)?
                .write_generation_counter();
            let base = self.platform.ram_base();
            let size = self.platform.ram_size();
            for slot in &mut self.harts {
                slot.core
                    .enable_native_ram_tlb(write_gen.clone(), base, size);
                slot.core.attach_native_ram_handle(ram.clone());
            }
        }
        Ok(())
    }

    /// quantum D9: the generation's conservation ledger, for an in-crate check
    /// against `C` (`OwnedMachine::platform_mtime`).
    #[cfg(test)]
    pub(super) fn ledger(&self) -> TimeLedger {
        self.ledger.get()
    }
    /// quantum D9: a guest or debug `mtime` store rebases the ledger.
    #[cfg(test)]
    pub(super) fn reconcile_ledger(&mut self) -> Result<(), MachineError> {
        if let Some(committed) = self.platform.take_mtime_store()? {
            let mut ledger = self.ledger.get();
            ledger.rebase(committed);
            self.ledger.set(ledger);
        }
        Ok(())
    }
    /// quantum D9: an in-crate `mtime` store rebases the ledger.
    #[cfg(test)]
    pub(super) fn rebase_ledger(&mut self, committed: u64) {
        let mut ledger = self.ledger.get();
        ledger.rebase(committed);
        self.ledger.set(ledger);
    }
    /// Quick pre-check before acquiring a Hart admission lease for a fast batch.
    pub(super) fn fast_batch_configured(&self) -> bool {
        #[cfg(test)]
        if self.before_turn.is_some() || self.after_turn_start.is_some() {
            return false;
        }
        if self.quantum != 0
            || self.platform.native_bus().is_none()
            || self.platform.native_ram().is_none()
        {
            return false;
        }
        if self.num_harts > 1 {
            return self.smp_fast_batch_configured();
        }
        self.harts[0].core.can_run_fast_batch()
    }

    /// Fast batched execution over native RAM when observation, debug,
    /// quantum, and hooks are inactive. Returns `executed == 0` when the
    /// current state is ineligible, falling back to `turn()`.
    pub(super) fn run_fast_batch(
        &mut self,
        max_steps: u64,
        tohost_pa: u64,
    ) -> Result<crate::core::fast::FastBatchOutcome, MachineError> {
        if self.num_harts > 1 {
            return self.run_fast_batch_smp(max_steps, tohost_pa);
        }
        use crate::core::fast::FastBatchOutcome;
        let stats_active = self.harts[0].core.has_fast_stats();
        if stats_active {
            if let Some(s) = self.harts[0].core.fast_stats_mut() {
                s.clear_pending_batch();
            }
        }
        #[cfg(test)]
        if self.before_turn.is_some() || self.after_turn_start.is_some() {
            if stats_active {
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.record_admission_reject(
                        crate::core::fast_stats::AdmissionRejectReason::UnresolvedOrWfiOrOther,
                    );
                }
            }
            return Ok(FastBatchOutcome::ZERO);
        }
        if max_steps == 0 || self.quantum != 0 {
            if stats_active {
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.record_admission_reject(
                        crate::core::fast_stats::AdmissionRejectReason::UnresolvedOrWfiOrOther,
                    );
                }
            }
            return Ok(FastBatchOutcome::ZERO);
        }
        let (Some(bus_arc), Some(ram_arc)) =
            (self.platform.native_bus(), self.platform.native_ram())
        else {
            if stats_active {
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.record_admission_reject(
                        crate::core::fast_stats::AdmissionRejectReason::UnresolvedOrWfiOrOther,
                    );
                }
            }
            return Ok(FastBatchOutcome::ZERO);
        };
        if self.pending_terminal_event
            || self.pending_on_time_failure.is_some()
            || !self.pending_platform_events.is_empty()
            || !self.platform.events_empty()?
        {
            if stats_active {
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.record_admission_reject(
                        crate::core::fast_stats::AdmissionRejectReason::UnresolvedOrWfiOrOther,
                    );
                }
            }
            return Ok(FastBatchOutcome::ZERO);
        }

        let mut bus = bus_arc.lock().map_err(|_| MachineError::Poisoned)?;
        let custom_dev_deadline = if self.has_custom_devices {
            let vtime = bus.virtual_time();
            let dev_deadline = bus.next_device_deadline_mut();
            if dev_deadline.is_some_and(|d| d <= vtime) {
                if stats_active {
                    if let Some(s) = self.harts[0].core.fast_stats_mut() {
                        s.record_admission_reject(
                            crate::core::fast_stats::AdmissionRejectReason::UnresolvedOrWfiOrOther,
                        );
                    }
                }
                return Ok(FastBatchOutcome::ZERO);
            }
            dev_deadline.map(|d| (vtime, d))
        } else {
            None
        };
        let mtime = bus.mtime();
        let lines = bus.machine_interrupt_lines();
        self.harts[0].core.state_mut().csr.set_time(mtime);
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

        if !self.harts[0].core.can_run_fast_batch() {
            if stats_active {
                let _ = self.harts[0].core.classify_admission_reject_reason();
            }
            return Ok(FastBatchOutcome::ZERO);
        }

        let requested_limit = max_steps.min(4096);
        let mut limit = requested_limit;
        let mut mtimecmp_capped = false;
        let mut stimecmp_capped = false;
        let mut vstimecmp_capped = false;
        let mut u64_max_capped = false;
        let state = self.harts[0].core.state();
        // ADR-0004 (2026-12-08 OS Boot amendment): cap a fast batch at each
        // future locally enabled timer compare (`MTIE` -> `mtimecmp`,
        // `STCE && STIE` -> `stimecmp`) regardless of global enable/privilege.
        // An already-pending *eligible* timer was rejected by
        // `can_run_fast_batch()` above, while an already-pending *masked*
        // timer (`mtime >= compare`) does not block batching.
        if (state.csr.mie() & (1 << 7)) != 0 {
            if let Some(mtimecmp) = bus.mtimecmp() {
                if mtime < mtimecmp {
                    let delta = mtimecmp - mtime;
                    if delta < limit {
                        limit = delta;
                        mtimecmp_capped = true;
                    }
                }
            }
        }
        if state.csr.sstc_enabled() && (state.csr.mie() & (1 << 5)) != 0 {
            let stimecmp = state.csr.stimecmp();
            if mtime < stimecmp {
                let delta = stimecmp - mtime;
                if delta < limit {
                    limit = delta;
                    stimecmp_capped = true;
                }
            }
        }
        if state.csr.vs_timer_can_wake() {
            let vtime = mtime.wrapping_add(state.csr.htimedelta());
            let vstimecmp = state.csr.vstimecmp();
            if vtime < vstimecmp {
                let delta = vstimecmp - vtime;
                if delta < limit {
                    limit = delta;
                    vstimecmp_capped = true;
                }
            }
        }
        // Cap fast batch at any future armed MmioDevice deadline so `on_time`
        // runs at the exact `virtual_time` tick matching single-step mode.
        if let Some((vtime, dev_deadline)) = custom_dev_deadline {
            if dev_deadline > vtime {
                let delta = dev_deadline - vtime;
                if delta < limit {
                    limit = delta;
                }
            } else {
                limit = 0;
            }
        }
        // Cap fast batch at the next recorded replay event timestamp.
        if let Some(replay_tick) = self.next_replay_tick() {
            let vtime = bus.virtual_time();
            if replay_tick <= vtime {
                return Ok(FastBatchOutcome::ZERO);
            }
            let delta = replay_tick - vtime;
            if delta < limit {
                limit = delta;
            }
        }
        // Keep `mtime + executed` from wrapping past `u64::MAX` inside a batch.
        if mtime.checked_add(limit).is_none() {
            limit = u64::MAX - mtime;
            u64_max_capped = true;
        }
        if stats_active {
            if let Some(s) = self.harts[0].core.fast_stats_mut() {
                s.record_timer_caps(
                    mtimecmp_capped,
                    stimecmp_capped,
                    vstimecmp_capped,
                    u64_max_capped,
                    limit < requested_limit,
                );
            }
        }
        if limit == 0 {
            if stats_active {
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.record_admission_reject(
                        crate::core::fast_stats::AdmissionRejectReason::UnresolvedOrWfiOrOther,
                    );
                }
            }
            return Ok(FastBatchOutcome::ZERO);
        }

        let (ram_base, ram_size) = bus.ram_window();
        let ram_tohost_offset = tohost_pa
            .checked_sub(ram_base)
            .filter(|&off| crate::memory::contains_range(0, ram_size, off, 8));

        let ram = ram_arc.lock().map_err(|_| MachineError::Poisoned)?;
        let core = &mut self.harts[0].core;
        let mut rejected_pre_tohost = false;
        let (mut outcome, mut pre_write_gen) =
            ram.with_fast_slice(|slice, track_writes, write_gen, record_write| {
                // If RAM `tohost` already holds an exit command (e.g. from an
                // external host write or pre-populated image), stop before
                // executing so single-step observes it immediately. Non-command
                // values are left untouched by single-step and must not disable
                // batching indefinitely.
                if let Some(off) = ram_tohost_offset {
                    let o = off as usize;
                    let existing = u64::from_le_bytes(slice[o..o + 8].try_into().unwrap());
                    if crate::platform::try_extract_exit_code(existing).is_some() {
                        rejected_pre_tohost = true;
                        return ((FastBatchOutcome::ZERO, write_gen), false);
                    }
                }
                let out = core.run_fast_batch_on_ram(
                    crate::core::fast::FastRamSlice {
                        bytes: slice,
                        base: ram_base,
                        write_gen,
                        tohost_offset: ram_tohost_offset,
                        track_writes,
                    },
                    limit,
                    record_write,
                );
                ((out, write_gen), out.wrote_ram)
            });
        drop(ram);
        if rejected_pre_tohost {
            if stats_active {
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.record_admission_reject(
                        crate::core::fast_stats::AdmissionRejectReason::UnresolvedOrWfiOrOther,
                    );
                }
            }
            return Ok(FastBatchOutcome::ZERO);
        }
        if outcome.executed == 0 && self.harts[0].core.take_fast_fp_retry() {
            if stats_active {
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.fp_retries += 1;
                }
            }
            (outcome, pre_write_gen) = Self::retry_fast_batch_fp(
                &mut self.harts[0].core,
                &ram_arc,
                ram_base,
                ram_tohost_offset,
                limit,
            )?;
        }

        // When the batch ran under the synced software TLB and verified that no
        // RAM store touched a tracked page-table page, advance the TLB's tracked
        // RAM write generation across `with_fast_slice`'s +1 bump so ordinary
        // data stores do not spuriously flush the TLB on the next batch.
        if outcome.wrote_ram && outcome.preserve_tlb_write_gen {
            self.harts[0]
                .core
                .tlb_advance_ram_write_gen(pre_write_gen, pre_write_gen.wrapping_add(1));
        }

        if outcome.executed > 0 {
            self.consecutive_idle_jumps_without_turn = 0;
            self.harts[0].completed_turns += outcome.executed;
            self.harts[0].retired_instructions += outcome.executed;
            if stats_active {
                let virtualized = self.harts[0].core.state().virtualized;
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.record_fast_retired(outcome.executed, virtualized, limit);
                }
            }
            bus.advance_mtime_by_wrapping(outcome.executed);
            let next_mtime = bus.mtime();
            let next_lines = bus.machine_interrupt_lines();
            self.harts[0].core.state_mut().csr.set_time(next_mtime);
            self.harts[0]
                .core
                .state_mut()
                .csr
                .set_machine_interrupt_lines(next_lines.msip, next_lines.mtip, next_lines.meip);
            self.harts[0]
                .core
                .state_mut()
                .csr
                .set_seip_external(next_lines.seip);
            #[cfg(test)]
            {
                let mut ledger = self.ledger.get();
                ledger.charge_fast_turns(outcome.executed);
                self.ledger.set(ledger);
            }
        }
        Ok(outcome)
    }

    #[cold]
    #[inline(never)]
    pub(super) fn retry_fast_batch_fp(
        core: &mut RiscvCore,
        ram_arc: &Arc<Mutex<crate::memory::SimpleMemory>>,
        ram_base: u64,
        ram_tohost_offset: Option<u64>,
        limit: u64,
    ) -> Result<(crate::core::fast::FastBatchOutcome, u64), MachineError> {
        let ram = ram_arc.lock().map_err(|_| MachineError::Poisoned)?;
        Ok(
            ram.with_fast_slice(|slice, track_writes, write_gen, record_write| {
                // Repeat the RAM `tohost` pre-check under the reacquired RAM
                // lock so a host write arriving between unlock and relock is
                // never stepped past or overwritten.
                if let Some(off) = ram_tohost_offset {
                    let o = off as usize;
                    let existing = u64::from_le_bytes(slice[o..o + 8].try_into().unwrap());
                    if crate::platform::try_extract_exit_code(existing).is_some() {
                        return (
                            (crate::core::fast::FastBatchOutcome::ZERO, write_gen),
                            false,
                        );
                    }
                }
                let out = core.run_fast_batch_on_ram(
                    crate::core::fast::FastRamSlice {
                        bytes: slice,
                        base: ram_base,
                        write_gen,
                        tohost_offset: ram_tohost_offset,
                        track_writes,
                    },
                    limit,
                    record_write,
                );
                ((out, write_gen), out.wrote_ram)
            }),
        )
    }

    pub(super) fn on_time_error_to_failure(
        pc: u64,
        device: &str,
        err: PhysicalBackendError,
    ) -> (crate::core::SimulatorFailure, bool) {
        use crate::core::{SimulatorFailure, SimulatorFailureKind};
        match err {
            PhysicalBackendError::Host { context } => (
                SimulatorFailure {
                    pc,
                    kind: SimulatorFailureKind::HostBackend,
                    message: format!("timed device '{device}' on_time failed: {context}"),
                },
                false,
            ),
            PhysicalBackendError::Protocol { context } => (
                SimulatorFailure {
                    pc,
                    kind: SimulatorFailureKind::Invariant,
                    message: format!("timed device '{device}' on_time protocol error: {context}"),
                },
                false,
            ),
            PhysicalBackendError::Target { reason, context } => (
                SimulatorFailure {
                    pc,
                    kind: SimulatorFailureKind::Invariant,
                    message: format!(
                        "timed device '{device}' on_time target error ({reason:?}): {context}"
                    ),
                },
                false,
            ),
            PhysicalBackendError::Unknown { context } => (
                SimulatorFailure {
                    pc,
                    kind: SimulatorFailureKind::HostBackend,
                    message: format!(
                        "timed device '{device}' on_time unknown completion: {context}"
                    ),
                },
                true,
            ),
        }
    }

    pub(super) fn handle_warm_reset(&mut self, _kind: ResetKind) -> Result<(), MachineError> {
        let base = self.platform.form.core_translation_base();
        let entry = self.reset_pc;
        let num_harts = self.num_harts;
        let policy = self.secondary_hart_reset_policy;
        let boot_regs = self.boot_regs;
        let boot_a2 = self.boot_a2;
        for (h, slot) in self.harts.iter_mut().enumerate() {
            let stats = slot.core.take_fast_stats_for_reset();
            slot.core.reset(entry, base);
            slot.core.set_haltreq(slot.dm_haltreq);
            if let Some(regs) = boot_regs {
                slot.core.state_mut().regs[10] = if num_harts > 1 { h as u64 } else { regs.a0 };
                slot.core.state_mut().regs[11] = regs.a1;
                slot.core.state_mut().regs[12] = boot_a2.unwrap_or(0);
            } else if let Some(a2) = boot_a2 {
                slot.core.state_mut().regs[12] = a2;
            }
            if let Some(s) = stats {
                slot.core.restore_fast_stats_after_reset(s);
            }
            slot.reset_pc = entry;
            slot.lifecycle = match policy {
                SecondaryHartResetPolicy::AllRunnableAtReset => HartLifecycle::Running,
                SecondaryHartResetPolicy::SecondaryParkedAtReset => {
                    if h == 0 {
                        HartLifecycle::Running
                    } else {
                        HartLifecycle::Parked
                    }
                }
            };
        }
        self.active_hart_cursor = 0;
        self.slice_turns_completed = 0;
        self.consecutive_idle_jumps_without_turn = 0;
        self.publish_platform_time()?;
        Ok(())
    }

    /// Returns `true` when at least one finite non-device wake source exists
    /// (armed non-`Parked`, non-`DebugHalted` hart timer with both compare AND
    /// saturated target tick strictly `< u64::MAX`, or a finite `virtual_deadline < u64::MAX`).
    pub(super) fn has_finite_non_device_wake(&self, now_tick: u64, mtime: u64) -> bool {
        const STIE: u64 = 1 << 5;
        const MTIE: u64 = 1 << 7;
        if let Some(deadline) = self.virtual_deadline {
            if deadline < u64::MAX {
                return true;
            }
        }
        if let Some(replay_tick) = self.next_replay_tick() {
            if replay_tick < u64::MAX {
                return true;
            }
        }
        for (h, slot) in self.harts.iter().enumerate() {
            if slot.lifecycle == HartLifecycle::Parked || slot.core.in_debug_mode() {
                continue;
            }
            let csr = &slot.core.state().csr;
            if (csr.mie() & MTIE) != 0 {
                if let Ok(Some(compare)) = self.platform.read_mtimecmp_for_hart(h as u32) {
                    if compare < u64::MAX && mtime < compare {
                        if let Some(target) = now_tick.checked_add(compare - mtime) {
                            if target < u64::MAX {
                                return true;
                            }
                        }
                    }
                }
            }
            if csr.sstc_enabled() && (csr.mie() & STIE) != 0 {
                let compare = csr.stimecmp();
                if compare < u64::MAX && mtime < compare {
                    if let Some(target) = now_tick.checked_add(compare - mtime) {
                        if target < u64::MAX {
                            return true;
                        }
                    }
                }
            }
            if csr.vs_timer_can_wake() {
                let vtime = mtime.wrapping_add(csr.htimedelta());
                let compare = csr.vstimecmp();
                if compare < u64::MAX && vtime < compare {
                    if let Some(target) = now_tick.checked_add(compare - vtime) {
                        if target < u64::MAX {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }
}

pub(super) fn acknowledge_drain(
    admission: &mut Admission,
    installed: Option<&Installed>,
) -> Result<DrainReport, MachineError> {
    admission.drain_allowed()?;
    let (tohost, events) = match installed {
        Some(domain) => {
            // quantum F8: commit the local offset at this stopping point before
            // the drain facts are sampled. `quiesce` takes `&self` and this
            // holds `Option<&Installed>`, so it is the bus-lock update alone:
            // it moves `C`, zeroes `O`, re-anchors `E` and counts under D3, and
            // omits only the Hart CSR republish.
            domain.platform.commit_local_time(true)?;
            (Some(domain.sample()), domain.platform.take_events()?)
        }
        None => (None, Vec::new()),
    };
    admission.lifecycle = Lifecycle::DrainComplete;
    Ok(DrainReport {
        generation: admission.generation,
        lifecycle: Lifecycle::DrainComplete,
        tohost,
        events,
    })
}
