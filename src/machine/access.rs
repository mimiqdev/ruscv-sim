//! `Machine` hart inspection, CSR/state/memory access, debug control, teardown, and `DebugPort`.

use super::*;

impl Machine {
    pub(super) fn require_single_hart(&self) -> Result<(), MachineError> {
        if self.inner.config.num_harts > 1 {
            Err(MachineError::AmbiguousHartSelection)
        } else {
            Ok(())
        }
    }

    pub(super) fn with_core_at_mut<T>(
        &self,
        hart_id: u32,
        update: impl FnOnce(&mut RiscvCore) -> T,
    ) -> Result<T, MachineError> {
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
        let slot = installed
            .harts
            .get_mut(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        Ok(update(&mut slot.core))
    }

    pub(super) fn with_core_mut<T>(
        &self,
        update: impl FnOnce(&mut RiscvCore) -> T,
    ) -> Result<T, MachineError> {
        self.require_single_hart()?;
        self.with_core_at_mut(0, update)
    }

    /// Set the DM's Hart `hart_id` request and drive its Hart input.
    pub fn set_haltreq_at(&self, hart_id: u32, haltreq: bool) -> Result<(), MachineError> {
        if self.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "set_haltreq is disallowed while --record-inputs or --replay-inputs is active"
                    .into(),
            ));
        }
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
        let slot = installed
            .harts
            .get_mut(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        self.inner
            .debug
            .dm
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .set_haltreq_for_hart(hart_id, &mut slot.core, haltreq);
        slot.dm_haltreq = haltreq;
        Ok(())
    }

    /// Set the DM's Hart 0 request and drive its Hart input.
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn set_haltreq(&self, haltreq: bool) -> Result<(), MachineError> {
        self.require_single_hart()?;
        self.set_haltreq_at(0, haltreq)
    }

    pub fn dcsr(&self) -> Result<u64, MachineError> {
        self.with_core_mut(|core| core.dcsr())
    }

    /// Debugger write of `dcsr` on `hart_id`. Returns the stored value.
    pub fn write_dcsr_at(&self, hart_id: u32, value: u64) -> Result<u64, MachineError> {
        if self.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "write_dcsr is disallowed while --record-inputs or --replay-inputs is active"
                    .into(),
            ));
        }
        self.with_core_at_mut(hart_id, |core| core.write_dcsr(value))
    }

    /// Debugger write of `dcsr`. Returns the stored value.
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn write_dcsr(&self, value: u64) -> Result<u64, MachineError> {
        self.require_single_hart()?;
        self.write_dcsr_at(0, value)
    }

    pub fn dpc(&self) -> Result<u64, MachineError> {
        self.with_core_mut(|core| core.dpc())
    }

    /// Leave Debug Mode on `hart_id`. See [`RiscvCore::debug_resume`].
    pub fn debug_resume_at(&self, hart_id: u32) -> Result<bool, MachineError> {
        if self.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "debug_resume is disallowed while --record-inputs or --replay-inputs is active"
                    .into(),
            ));
        }
        self.with_core_at_mut(hart_id, |core| core.debug_resume())
    }

    /// Leave Debug Mode. See [`RiscvCore::debug_resume`].
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn debug_resume(&self) -> Result<bool, MachineError> {
        self.require_single_hart()?;
        self.debug_resume_at(0)
    }

    /// Coherent inspection of `hart_id` under admission exclusion.
    pub fn inspect_hart(&self, hart_id: u32) -> Result<MachineInspection, MachineError> {
        let admission = lock(&self.inner.gate)?;
        if admission.uncertain {
            return Err(MachineError::UnknownCompletion);
        }
        if !admission.work.is_empty() {
            return Err(MachineError::Busy);
        }
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        let slot = installed
            .harts
            .get(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        let signature = installed.platform.signature(&installed.image);
        Ok(MachineInspection {
            generation: admission.generation,
            image: installed.image.clone(),
            hart: slot.core.state().clone(),
            extensions: slot.core.extensions().cloned(),
            ext_states: slot
                .core
                .ext_states()
                .iter()
                .map(|s| s.clone_box())
                .collect(),
            uart: installed.platform.uart_inspection()?,
            tohost: installed.sample(),
            events: installed.platform.queued_events()?,
            signature,
        })
    }

    /// Coherent inspection of all harts `0..num_harts` under one admission hold.
    pub fn inspect_all(&self) -> Result<Vec<MachineInspection>, MachineError> {
        let admission = lock(&self.inner.gate)?;
        if admission.uncertain {
            return Err(MachineError::UnknownCompletion);
        }
        if !admission.work.is_empty() {
            return Err(MachineError::Busy);
        }
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        let signature = installed.platform.signature(&installed.image);
        let uart = installed.platform.uart_inspection()?;
        let events = installed.platform.queued_events()?;
        let mut out = Vec::with_capacity(installed.harts.len());
        for slot in &installed.harts {
            out.push(MachineInspection {
                generation: admission.generation,
                image: installed.image.clone(),
                hart: slot.core.state().clone(),
                extensions: slot.core.extensions().cloned(),
                ext_states: slot
                    .core
                    .ext_states()
                    .iter()
                    .map(|s| s.clone_box())
                    .collect(),
                uart: uart.clone(),
                tohost: installed.sample(),
                events: events.clone(),
                signature: signature.clone(),
            });
        }
        Ok(out)
    }

    /// Coherent inspection under admission exclusion, not raw volatile handles.
    pub fn inspect(&self) -> Result<MachineInspection, MachineError> {
        self.inspect_hart(0)
    }

    /// Reads any architectural or extension CSR on `hart_id` under admission exclusion.
    pub fn read_hart_csr(
        &self,
        hart_id: u32,
        addr: u16,
    ) -> Result<Result<u64, crate::csr::CsrError>, MachineError> {
        let admission = lock(&self.inner.gate)?;
        if admission.uncertain {
            return Err(MachineError::UnknownCompletion);
        }
        if !admission.work.is_empty() {
            return Err(MachineError::Busy);
        }
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        let slot = installed
            .harts
            .get(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        Ok(slot.core.read_csr(addr))
    }

    /// Reads any architectural or extension CSR under admission exclusion.
    pub fn read_csr(&self, addr: u16) -> Result<Result<u64, crate::csr::CsrError>, MachineError> {
        self.read_hart_csr(0, addr)
    }

    /// Reads any architectural or extension CSR as an M-mode abstract access
    /// under admission exclusion.
    pub fn read_csr_as_machine(
        &self,
        addr: u16,
    ) -> Result<Result<u64, crate::csr::CsrError>, MachineError> {
        let admission = lock(&self.inner.gate)?;
        if admission.uncertain {
            return Err(MachineError::UnknownCompletion);
        }
        if !admission.work.is_empty() {
            return Err(MachineError::Busy);
        }
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        Ok(installed.harts[0].core.read_csr_as_machine(addr))
    }

    /// Writes any architectural or extension CSR on `hart_id` under drained control exclusion.
    pub fn write_hart_csr(
        &self,
        hart_id: u32,
        addr: u16,
        value: u64,
    ) -> Result<Result<(), crate::csr::CsrError>, MachineError> {
        let admission = lock(&self.inner.gate)?;
        admission.mutation_allowed()?;
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let slot = domain
            .as_mut()
            .ok_or(MachineError::NoImage)?
            .harts
            .get_mut(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        Ok(slot.core.write_csr(addr, value))
    }

    /// Writes any architectural or extension CSR under drained control exclusion.
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn write_csr(
        &self,
        addr: u16,
        value: u64,
    ) -> Result<Result<(), crate::csr::CsrError>, MachineError> {
        self.require_single_hart()?;
        self.write_hart_csr(0, addr, value)
    }

    /// Writes any architectural or extension CSR as an M-mode abstract access
    /// under drained control exclusion.
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn write_csr_as_machine(
        &self,
        addr: u16,
        value: u64,
    ) -> Result<Result<(), crate::csr::CsrError>, MachineError> {
        self.require_single_hart()?;
        let admission = lock(&self.inner.gate)?;
        admission.mutation_allowed()?;
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let core = &mut domain.as_mut().ok_or(MachineError::NoImage)?.harts[0].core;
        Ok(core.write_csr_as_machine(addr, value))
    }

    /// Explicit drained control mutation of `hart_id` from an owned inspection value.
    /// Preserves the hart's immutable `mhartid` and invalidates reservations/caches.
    pub fn set_hart_state_at(
        &self,
        hart_id: u32,
        mut state: CoreState,
    ) -> Result<(), MachineError> {
        let admission = lock(&self.inner.gate)?;
        admission.mutation_allowed()?;
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        state.reservation = None;
        let slot = domain
            .as_mut()
            .ok_or(MachineError::NoImage)?
            .harts
            .get_mut(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        let core = &mut slot.core;
        core.clear_reservation();
        state.csr.enforce_hart_id(u64::from(core.hart_id()));
        *core.state_mut() = state;
        core.sync_and_sanitize_csr_metadata();
        core.invalidate_fast_cache();
        core.invalidate_tlb();
        Ok(())
    }

    /// Explicit drained control mutation from an owned inspection/edit value.
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn set_hart_state(&self, state: CoreState) -> Result<(), MachineError> {
        self.require_single_hart()?;
        self.set_hart_state_at(0, state)
    }
    /// Cloneable storage-offset RAM view, including the native image RAM. It
    /// cannot reach devices/ports/callbacks. Current writes use admission; stale
    /// writes remain usable on detached RAM and cannot affect a fresh generation.
    pub fn memory(&self) -> Result<SharedMemory, MachineError> {
        Ok(self.host_view()?.memory)
    }
    pub(super) fn host_view(&self) -> Result<HostView, MachineError> {
        self.inner
            .host
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .clone()
            .ok_or(MachineError::NoImage)
    }
    pub fn write_mem(&self, offset: u64, bytes: &[u8]) -> Result<(), MachineError> {
        self.host_view()?.writer.write_bytes(offset, bytes)?;
        Ok(())
    }
    /// Volatile host RAM read, not a coherent MachineInspection.
    pub fn read_mem(&self, offset: u64, size: usize) -> Result<Vec<u8>, MachineError> {
        Ok(self.host_view()?.writer.read_bytes(offset, size)?)
    }
    pub fn clear_tohost(&self) -> Result<(), MachineError> {
        let view = self.host_view()?;
        let offset = view.tohost_offset.ok_or(MachineError::NoRamTohost)?;
        let mut memory = view.writer;
        memory.write_dword(offset, 0)?;
        Ok(())
    }
    pub fn receive_uart(&self, byte: u8) -> Result<(), MachineError> {
        let generation = self.status()?.generation;
        let _lease =
            Lease::host_boundary(&self.inner.gate, generation)?.ok_or(MachineError::Busy)?;
        let mut domain = self
            .inner
            .installed
            .try_lock()
            .map_err(|_| MachineError::Busy)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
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

    /// Asserts or deasserts one external interrupt source level
    /// (`1..SYSTEM_BUS_PLIC_NUM_SOURCES`, PLIC or APLIC) under
    /// boundary-exclusive host admission.
    pub fn set_external_irq(&self, source_id: u32, level: bool) -> Result<(), MachineError> {
        let generation = self.status()?.generation;
        let _lease =
            Lease::host_boundary(&self.inner.gate, generation)?.ok_or(MachineError::Busy)?;
        let mut domain = self
            .inner
            .installed
            .try_lock()
            .map_err(|_| MachineError::Busy)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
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
    pub fn write_fromhost(&self, value: u64) -> Result<(), MachineError> {
        let generation = self.status()?.generation;
        let mut lease =
            Lease::host_boundary(&self.inner.gate, generation)?.ok_or(MachineError::Busy)?;
        let mut domain = self
            .inner
            .installed
            .try_lock()
            .map_err(|_| MachineError::Busy)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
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
    /// boundary-exclusive host admission (pinning the generation across the
    /// transfer and propagating unknown transport completion into admission).
    pub fn read_fromhost(&self) -> Result<u64, MachineError> {
        let generation = self.status()?.generation;
        let mut lease =
            Lease::host_boundary(&self.inner.gate, generation)?.ok_or(MachineError::Busy)?;
        let domain = self
            .inner
            .installed
            .try_lock()
            .map_err(|_| MachineError::Busy)?;
        let result = domain
            .as_ref()
            .ok_or(MachineError::NoImage)?
            .platform
            .read_fromhost();
        if matches!(result, Err(MachineError::Memory(MemoryError::Unknown(_)))) {
            lease.mark_unknown();
            return Err(MachineError::UnknownCompletion);
        }
        result
    }
    pub fn teardown(&self) -> Result<(), MachineError> {
        let mut admission = lock(&self.inner.gate)?;
        admission.mutation_allowed()?;
        let generation = admission
            .generation
            .checked_add(1)
            .ok_or_else(|| MachineError::Placement("generation exhausted".into()))?;
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let mut host = self.inner.host.lock().map_err(|_| MachineError::Poisoned)?;
        *domain = None;
        *host = None;
        admission.generation = generation;
        admission.lifecycle = Lifecycle::TornDown;
        Ok(())
    }
}

/// Cloneable DMI endpoint. Transactions are applied on the hart owner at a
/// Hart boundary, not on this thread and not mid-instruction.
pub struct DebugPort {
    pub(super) inner: Arc<Inner>,
}

impl DebugPort {
    /// Read one DMI register. The low 7 bits are the address.
    pub fn dmi_read(&self, addr: u8) -> Result<u32, MachineError> {
        if self.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "DebugPort::dmi_read is disallowed while --record-inputs or --replay-inputs is active"
                    .into(),
            ));
        }
        self.inner.debug.post(addr, None)
    }

    /// Write one DMI register. The low 7 bits are the address.
    pub fn dmi_write(&self, addr: u8, value: u32) -> Result<(), MachineError> {
        if self.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "DebugPort::dmi_write is disallowed while --record-inputs or --replay-inputs is active"
                    .into(),
            ));
        }
        self.inner.debug.post(addr, Some(value)).map(|_| ())
    }

    /// Completed Hart turns the attached run has counted. This is the value
    /// `ExecutionResult.cycles` will report. It does not move while the hart
    /// is halted.
    pub fn completed_turns(&self) -> u64 {
        self.inner.debug.completed_turns()
    }
}

impl Clone for DebugPort {
    fn clone(&self) -> Self {
        self.inner.debug.acquire_port();
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl Drop for DebugPort {
    fn drop(&mut self) {
        if self.inner.debug.release_port() {
            self.inner.debug.close();
        }
    }
}

/// Wakes a debugger blocked in [`DebugPort`] when the run returns.
pub(crate) struct DebugSessionGuard {
    pub(super) inner: Arc<Inner>,
}

impl Drop for DebugSessionGuard {
    fn drop(&mut self) {
        if self.inner.debug.attached() {
            self.inner.debug.close();
        }
    }
}
