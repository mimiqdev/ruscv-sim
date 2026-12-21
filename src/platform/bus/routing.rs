//! `SystemBus` MMIO diagnostics, TLM/native transaction routing, and atomic dispatch.

use super::*;

impl SystemBus {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_mmio_diag(
        &mut self,
        initiator_hart: Option<u32>,
        device: &'static str,
        paddr: u64,
        offset: u64,
        access: MmioTraceAccess,
        width: u8,
        value: u64,
        old_value: Option<u64>,
        result: MmioTraceResult,
    ) {
        if let Some(sink) = &self.mmio_trace {
            if sink.filter().matches(device, paddr, width) {
                let record = MmioTraceRecord {
                    seq: self.mmio_trace_seq,
                    virtual_time: self.virtual_time(),
                    mtime: self.mtime(),
                    hart_id: initiator_hart,
                    initiating_pc: self.diag_ctx.pc,
                    privilege: self.diag_ctx.privilege,
                    device,
                    paddr,
                    offset,
                    access,
                    width,
                    value,
                    old_value,
                    result,
                };
                self.mmio_trace_seq = self.mmio_trace_seq.wrapping_add(1);
                sink.record(&record);
            }
        }
        if self.warn_mmio {
            if let MmioTraceResult::Fault(reason) = result {
                let warning = MmioWarning {
                    hart_id: initiator_hart,
                    pc: self.diag_ctx.pc,
                    privilege: self.diag_ctx.privilege,
                    access,
                    paddr,
                    width,
                    reason,
                    nearest: self.address_map.nearest_region(paddr),
                };
                eprintln!("{}", warning.format_line());
            }
        }
    }

    pub(super) fn backend_err_to_trace(err: &PhysicalBackendError) -> MmioTraceResult {
        match err {
            PhysicalBackendError::Target { reason, .. } => MmioTraceResult::Fault(*reason),
            PhysicalBackendError::Host { .. } => MmioTraceResult::BackendError,
            PhysicalBackendError::Protocol { .. } => MmioTraceResult::ProtocolError,
            PhysicalBackendError::Unknown { .. } => MmioTraceResult::UnknownCompletion,
        }
    }

    /// Creates a validated raw native backend view over this exact bus.
    pub fn physical_backend(bus: Arc<Mutex<Self>>) -> NativeSystemBusBackend {
        NativeSystemBusBackend::new(bus)
    }

    /// Alias for [`Self::physical_backend`].
    pub fn native_backend(bus: Arc<Mutex<Self>>) -> NativeSystemBusBackend {
        Self::physical_backend(bus)
    }

    pub(super) fn transact_uart_tlm(
        &mut self,
        request: &PhysicalRequest<'_>,
        initiator: BlockingInitiator,
    ) -> PhysicalBackendResult {
        let descriptor = request.descriptor();
        if descriptor.category == PhysicalAccessKind::Fetch {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                "UART does not support instruction fetches",
            ));
        }
        if descriptor.width != crate::physical::PhysicalWidth::Byte {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedWidth,
                "UART native accesses are byte-only",
            ));
        }
        let outcome = self
            .devices
            .as_ref()
            .expect("checked above")
            .uart()
            .transact(request, initiator);
        self.finish_device(outcome, initiator, descriptor.paddr)
    }

    pub(super) fn transact_htif_tlm(
        &mut self,
        request: &PhysicalRequest<'_>,
        initiator: BlockingInitiator,
    ) -> PhysicalBackendResult {
        let descriptor = request.descriptor();
        if descriptor.category == PhysicalAccessKind::Fetch {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                "HTIF does not support instruction fetches",
            ));
        }
        if descriptor.width != crate::physical::PhysicalWidth::Doubleword {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedWidth,
                "HTIF native endpoint requires one complete eight-byte transfer",
            ));
        }
        let htif_base = self
            .htif_slot_index
            .map_or(SYSTEM_BUS_HTIF_BASE, |i| self.device_slots[i].base);
        if descriptor.paddr != htif_base {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::Unmapped,
                "HTIF request does not start at its complete endpoint",
            ));
        }
        let outcome = self
            .devices
            .as_ref()
            .expect("checked above")
            .htif()
            .transact(request, initiator);
        self.finish_device(outcome, initiator, descriptor.paddr)
    }

    pub(super) fn native_transact(
        &mut self,
        request: &PhysicalRequest<'_>,
    ) -> PhysicalBackendResult {
        self.native_transact_from(request, BlockingInitiator::Hart)
    }

    pub(super) fn native_transact_from(
        &mut self,
        request: &PhysicalRequest<'_>,
        initiator: BlockingInitiator,
    ) -> PhysicalBackendResult {
        self.native_transact_from_hart(
            request,
            initiator,
            (initiator == BlockingInitiator::Hart).then_some(0),
        )
    }

    pub(super) fn native_transact_from_hart(
        &mut self,
        request: &PhysicalRequest<'_>,
        initiator: BlockingInitiator,
        initiator_hart: Option<u32>,
    ) -> PhysicalBackendResult {
        request
            .validate()
            .map_err(|error| PhysicalBackendError::protocol(error.to_string()))?;

        let descriptor = request.descriptor();
        let trace_access = match descriptor.category {
            PhysicalAccessKind::Fetch => MmioTraceAccess::Fetch,
            PhysicalAccessKind::DataRead => MmioTraceAccess::Read,
            PhysicalAccessKind::DataWrite => MmioTraceAccess::Write,
        };
        let width_u8 = descriptor.width.bytes() as u8;

        if !request.span().is_non_wrapping() {
            let err = PhysicalBackendError::target(
                PhysicalTargetRejectionReason::RangeOverflow,
                format!(
                    "physical span starting at {:#018x} with width {} wraps the address space",
                    descriptor.paddr,
                    descriptor.width.bytes()
                ),
            );
            if self.diagnostics_enabled() {
                self.emit_mmio_diag(
                    initiator_hart,
                    "overflow",
                    descriptor.paddr,
                    0,
                    trace_access,
                    width_u8,
                    request.write_payload().map_or(0, payload_to_u64),
                    None,
                    MmioTraceResult::Fault(PhysicalTargetRejectionReason::RangeOverflow),
                );
            }
            return Err(err);
        }

        // O(1) RAM fast path: zero extra branches when hitting guest RAM.
        if self
            .address_map
            .contains_ram(descriptor.paddr, descriptor.width.bytes())
        {
            let offset = descriptor.paddr - self.ram_base;
            let local_base_ticks = if initiator == BlockingInitiator::Hart {
                self.turn_local_base()
            } else {
                0
            };
            return self
                .ram
                .raw_by(request, offset, initiator, initiator_hart, local_base_ticks);
        }

        let Some(ap) = self
            .address_map
            .lookup_mmio(descriptor.paddr, descriptor.width.bytes())
        else {
            let err = PhysicalBackendError::target(
                PhysicalTargetRejectionReason::Unmapped,
                format!(
                    "no native target accepts the complete {:?} span at {:#018x} ({} bytes)",
                    descriptor.category,
                    descriptor.paddr,
                    descriptor.width.bytes()
                ),
            );
            if self.diagnostics_enabled() {
                self.emit_mmio_diag(
                    initiator_hart,
                    "unmapped",
                    descriptor.paddr,
                    0,
                    trace_access,
                    width_u8,
                    request.write_payload().map_or(0, payload_to_u64),
                    None,
                    MmioTraceResult::Fault(PhysicalTargetRejectionReason::Unmapped),
                );
            }
            return Err(err);
        };
        let slot_idx = ap.slot_index;
        let slot_builtin = self.device_slots[slot_idx].builtin;
        let ap_base = ap.base;
        let ap_name = ap.name;
        let offset = descriptor.paddr - ap_base;

        // quantum F1: Hart-origin access to a device window flushes local offset.
        if initiator == BlockingInitiator::Hart {
            self.ledger.flush_local_time(&mut self.clint);
        }

        // TLM route preserves external device targets for built-in UART and HTIF.
        if self.devices.is_some() {
            if slot_builtin == BuiltinSlotKind::Uart16550 {
                let res = self.transact_uart_tlm(request, initiator);
                if self.diagnostics_enabled() {
                    let (val, status) = match &res {
                        Ok(resp) => (
                            resp.read_bytes().map(payload_to_u64).unwrap_or_else(|| {
                                request.write_payload().map_or(0, payload_to_u64)
                            }),
                            MmioTraceResult::Ok,
                        ),
                        Err(e) => (
                            request.write_payload().map_or(0, payload_to_u64),
                            Self::backend_err_to_trace(e),
                        ),
                    };
                    self.emit_mmio_diag(
                        initiator_hart,
                        ap_name,
                        descriptor.paddr,
                        offset,
                        trace_access,
                        width_u8,
                        val,
                        None,
                        status,
                    );
                }
                return res;
            }
            if slot_builtin == BuiltinSlotKind::Htif {
                let res = self.transact_htif_tlm(request, initiator);
                if self.diagnostics_enabled() {
                    let (val, status) = match &res {
                        Ok(resp) => (
                            resp.read_bytes().map(payload_to_u64).unwrap_or_else(|| {
                                request.write_payload().map_or(0, payload_to_u64)
                            }),
                            MmioTraceResult::Ok,
                        ),
                        Err(e) => (
                            request.write_payload().map_or(0, payload_to_u64),
                            Self::backend_err_to_trace(e),
                        ),
                    };
                    self.emit_mmio_diag(
                        initiator_hart,
                        ap_name,
                        descriptor.paddr,
                        offset,
                        trace_access,
                        width_u8,
                        val,
                        None,
                        status,
                    );
                }
                return res;
            }
        }

        // Enforce `supports_fetch()` pre-dispatch for non-executable MMIO windows.
        let supports_fetch = self.device_slots[slot_idx]
            .device_mut()
            .is_some_and(|d| d.supports_fetch());
        if descriptor.category == PhysicalAccessKind::Fetch && !supports_fetch {
            let label = match slot_builtin {
                BuiltinSlotKind::Uart16550 => "UART",
                BuiltinSlotKind::Htif => "HTIF",
                BuiltinSlotKind::Clint => "CLINT",
                BuiltinSlotKind::Plic => "PLIC",
                _ => ap_name,
            };
            let err = PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                format!("{label} does not support instruction fetches"),
            );
            if self.diagnostics_enabled() {
                self.emit_mmio_diag(
                    initiator_hart,
                    ap_name,
                    descriptor.paddr,
                    offset,
                    trace_access,
                    width_u8,
                    0,
                    None,
                    MmioTraceResult::Fault(PhysicalTargetRejectionReason::UnsupportedCategory),
                );
            }
            return Err(err);
        }

        let old_vtime = self.virtual_time();
        let cur_mtime = self.mtime();
        let is_direct_clint = self.device_slots[slot_idx].is_direct_clint();
        let is_direct_plic = self.device_slots[slot_idx].is_direct_plic();
        let mut clint_mtime_written = false;
        let mut plic_reconcile_all = false;
        let mut emitted = Vec::new();
        let result: PhysicalBackendResult = if is_direct_clint {
            match descriptor.category {
                PhysicalAccessKind::Fetch | PhysicalAccessKind::DataRead => clint_mmio_read(
                    &self.clint,
                    offset,
                    descriptor.width,
                    descriptor.category,
                )
                .map(|bytes| {
                    PhysicalResponse::new(descriptor, PhysicalResponseCompletion::Read(bytes))
                }),
                PhysicalAccessKind::DataWrite => {
                    let payload = request.write_payload().ok_or_else(|| {
                        PhysicalBackendError::protocol(format!(
                            "validated native {ap_name} write was missing its payload"
                        ))
                    })?;
                    clint_mmio_write(&mut self.clint, offset, descriptor.width, payload).map(
                        |wrote_mtime| {
                            clint_mtime_written = wrote_mtime;
                            PhysicalResponse::new(
                                descriptor,
                                PhysicalResponseCompletion::WriteAcknowledgement,
                            )
                        },
                    )
                }
            }
        } else if is_direct_plic {
            match descriptor.category {
                PhysicalAccessKind::Fetch | PhysicalAccessKind::DataRead => plic_mmio_read(
                    &mut self.plic,
                    offset,
                    descriptor.width,
                    descriptor.category,
                )
                .map(|bytes| {
                    PhysicalResponse::new(descriptor, PhysicalResponseCompletion::Read(bytes))
                }),
                PhysicalAccessKind::DataWrite => {
                    let payload = request.write_payload().ok_or_else(|| {
                        PhysicalBackendError::protocol(format!(
                            "validated native {ap_name} write was missing its payload"
                        ))
                    })?;
                    plic_mmio_write(&mut self.plic, offset, descriptor.width, payload).map(
                        |reconcile| {
                            plic_reconcile_all = reconcile;
                            PhysicalResponse::new(
                                descriptor,
                                PhysicalResponseCompletion::WriteAcknowledgement,
                            )
                        },
                    )
                }
            }
        } else {
            let dma_policy = self.device_slots[slot_idx].dma_policy;
            match descriptor.category {
                PhysicalAccessKind::Fetch | PhysicalAccessKind::DataRead => {
                    let res = {
                        let dma = (dma_policy == DmaPolicy::RamOnly)
                            .then(|| DmaPort::new(&self.ram, self.ram_base, self.ram_size));
                        let mut sink = |ev: PlatformEvent| emitted.push(ev);
                        let mut ctx = BusAccessContext::new(
                            initiator_hart,
                            cur_mtime,
                            old_vtime,
                            &mut sink,
                            dma,
                        );
                        self.device_slots[slot_idx]
                            .device_mut()
                            .expect("non-direct slot")
                            .read(offset, descriptor.width, descriptor.category, &mut ctx)
                    };
                    res.map(|bytes| {
                        PhysicalResponse::new(descriptor, PhysicalResponseCompletion::Read(bytes))
                    })
                }
                PhysicalAccessKind::DataWrite => {
                    let payload = request.write_payload().ok_or_else(|| {
                        PhysicalBackendError::protocol(format!(
                            "validated native {ap_name} write was missing its payload"
                        ))
                    })?;
                    let res = {
                        let dma = (dma_policy == DmaPolicy::RamOnly)
                            .then(|| DmaPort::new(&self.ram, self.ram_base, self.ram_size));
                        let mut sink = |ev: PlatformEvent| emitted.push(ev);
                        let mut ctx = BusAccessContext::new(
                            initiator_hart,
                            cur_mtime,
                            old_vtime,
                            &mut sink,
                            dma,
                        );
                        self.device_slots[slot_idx]
                            .device_mut()
                            .expect("non-direct slot")
                            .write(offset, descriptor.width, payload, &mut ctx)
                    };
                    res.map(|()| {
                        PhysicalResponse::new(
                            descriptor,
                            PhysicalResponseCompletion::WriteAcknowledgement,
                        )
                    })
                }
            }
        };

        if clint_mtime_written {
            let committed = self.mtime();
            self.virtual_time_bias = old_vtime.wrapping_sub(committed);
            self.ledger.store_anchors_mtime(committed);
        }
        if result.is_ok() {
            if initiator == BlockingInitiator::Hart
                && descriptor.category == PhysicalAccessKind::DataWrite
            {
                self.last_mmio_write_committed = true;
            }
            if plic_reconcile_all {
                self.reconcile_all_plic_sources();
            } else if !is_direct_clint && !is_direct_plic {
                self.reconcile_device_irqs(slot_idx);
            }
            let _ = self.publish_emitted_events(emitted, false);
        }

        if self.diagnostics_enabled() {
            let (val, status) = match &result {
                Ok(resp) => (
                    resp.read_bytes()
                        .map(payload_to_u64)
                        .unwrap_or_else(|| request.write_payload().map_or(0, payload_to_u64)),
                    MmioTraceResult::Ok,
                ),
                Err(e) => (
                    request.write_payload().map_or(0, payload_to_u64),
                    Self::backend_err_to_trace(e),
                ),
            };
            self.emit_mmio_diag(
                initiator_hart,
                ap_name,
                descriptor.paddr,
                offset,
                trace_access,
                width_u8,
                val,
                None,
                status,
            );
        }

        result
    }

    pub(super) fn native_transact_atomic(
        &mut self,
        request: &AtomicRequest<'_>,
    ) -> AtomicBackendResult {
        self.native_transact_atomic_by(request, Some(0))
    }

    pub(super) fn native_transact_atomic_by(
        &mut self,
        request: &AtomicRequest<'_>,
        initiator_hart: Option<u32>,
    ) -> AtomicBackendResult {
        request
            .validate()
            .map_err(|error| PhysicalBackendError::protocol(error.to_string()))?;

        let descriptor = request.descriptor();
        let trace_access = MmioTraceAccess::Atomic(descriptor.kind);
        let width_u8 = descriptor.width.bytes() as u8;
        let operand_u64 = request.operand_bytes().map_or(0, payload_to_u64);

        if !request.span().is_non_wrapping() {
            let err = PhysicalBackendError::target(
                PhysicalTargetRejectionReason::RangeOverflow,
                format!(
                    "atomic span starting at {:#018x} with width {} wraps the address space",
                    descriptor.paddr,
                    descriptor.width.bytes()
                ),
            );
            if self.diagnostics_enabled() {
                self.emit_mmio_diag(
                    initiator_hart,
                    "overflow",
                    descriptor.paddr,
                    0,
                    trace_access,
                    width_u8,
                    operand_u64,
                    None,
                    MmioTraceResult::Fault(PhysicalTargetRejectionReason::RangeOverflow),
                );
            }
            return Err(err);
        }

        // O(1) RAM fast path.
        if self
            .address_map
            .contains_ram(descriptor.paddr, descriptor.width.bytes())
        {
            return self
                .ram
                .atomic_by(request, initiator_hart, self.turn_local_base());
        }

        let Some(ap) = self
            .address_map
            .lookup_mmio(descriptor.paddr, descriptor.width.bytes())
        else {
            let err = PhysicalBackendError::target(
                PhysicalTargetRejectionReason::Unmapped,
                format!(
                    "no native target accepts the complete {:?} atomic span at {:#018x} ({} bytes)",
                    descriptor.kind,
                    descriptor.paddr,
                    descriptor.width.bytes()
                ),
            );
            if self.diagnostics_enabled() {
                self.emit_mmio_diag(
                    initiator_hart,
                    "unmapped",
                    descriptor.paddr,
                    0,
                    trace_access,
                    width_u8,
                    operand_u64,
                    None,
                    MmioTraceResult::Fault(PhysicalTargetRejectionReason::Unmapped),
                );
            }
            return Err(err);
        };
        let slot_idx = ap.slot_index;
        let slot_builtin = self.device_slots[slot_idx].builtin;
        let ap_base = ap.base;
        let ap_name = ap.name;
        let offset = descriptor.paddr - ap_base;

        // quantum F1: every atomic envelope is Hart-origin.
        self.ledger.flush_local_time(&mut self.clint);

        // Pre-dispatch atomic capability enforcement (ADR-0006 §6.1.2).
        if slot_builtin == BuiltinSlotKind::Uart16550 {
            let err = PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedWidth,
                "UART native accesses are byte-only; no atomic width is supported",
            );
            if self.diagnostics_enabled() {
                self.emit_mmio_diag(
                    initiator_hart,
                    ap_name,
                    descriptor.paddr,
                    offset,
                    trace_access,
                    width_u8,
                    operand_u64,
                    None,
                    MmioTraceResult::Fault(PhysicalTargetRejectionReason::UnsupportedWidth),
                );
            }
            return Err(err);
        }
        if matches!(
            descriptor.kind,
            AtomicAccessKind::LoadReserved | AtomicAccessKind::StoreConditional
        ) {
            let err = PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                format!("{ap_name} does not support load-reserved or store-conditional"),
            );
            if self.diagnostics_enabled() {
                self.emit_mmio_diag(
                    Some(0),
                    ap_name,
                    descriptor.paddr,
                    offset,
                    trace_access,
                    width_u8,
                    operand_u64,
                    None,
                    MmioTraceResult::Fault(PhysicalTargetRejectionReason::UnsupportedCategory),
                );
            }
            return Err(err);
        }
        if slot_builtin == BuiltinSlotKind::Htif {
            if descriptor.width != crate::physical::PhysicalWidth::Doubleword {
                let err = PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::UnsupportedWidth,
                    "HTIF native endpoint requires one complete eight-byte transfer",
                );
                if self.diagnostics_enabled() {
                    self.emit_mmio_diag(
                        initiator_hart,
                        ap_name,
                        descriptor.paddr,
                        offset,
                        trace_access,
                        width_u8,
                        operand_u64,
                        None,
                        MmioTraceResult::Fault(PhysicalTargetRejectionReason::UnsupportedWidth),
                    );
                }
                return Err(err);
            }
            if offset != 0 {
                let err = PhysicalBackendError::target(
                    PhysicalTargetRejectionReason::Unmapped,
                    "HTIF request does not start at its complete endpoint",
                );
                if self.diagnostics_enabled() {
                    self.emit_mmio_diag(
                        initiator_hart,
                        ap_name,
                        descriptor.paddr,
                        offset,
                        trace_access,
                        width_u8,
                        operand_u64,
                        None,
                        MmioTraceResult::Fault(PhysicalTargetRejectionReason::Unmapped),
                    );
                }
                return Err(err);
            }
        }
        if matches!(
            descriptor.kind,
            AtomicAccessKind::LoadReserved | AtomicAccessKind::StoreConditional
        ) {
            let err = PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                format!("{ap_name} does not support load-reserved or store-conditional"),
            );
            if self.diagnostics_enabled() {
                self.emit_mmio_diag(
                    initiator_hart,
                    ap_name,
                    descriptor.paddr,
                    offset,
                    trace_access,
                    width_u8,
                    operand_u64,
                    None,
                    MmioTraceResult::Fault(PhysicalTargetRejectionReason::UnsupportedCategory),
                );
            }
            return Err(err);
        }
        let supports_atomic_rmw = self.device_slots[slot_idx]
            .device_mut()
            .is_some_and(|d| d.supports_atomic_rmw());
        if !supports_atomic_rmw {
            let err = PhysicalBackendError::target(
                PhysicalTargetRejectionReason::UnsupportedCategory,
                format!("{ap_name} window accepts plain loads and stores only"),
            );
            if self.diagnostics_enabled() {
                self.emit_mmio_diag(
                    initiator_hart,
                    ap_name,
                    descriptor.paddr,
                    offset,
                    trace_access,
                    width_u8,
                    operand_u64,
                    None,
                    MmioTraceResult::Fault(PhysicalTargetRejectionReason::UnsupportedCategory),
                );
            }
            return Err(err);
        }

        let old_vtime = self.virtual_time();
        let cur_mtime = self.mtime();
        let dma_policy = self.device_slots[slot_idx].dma_policy;
        let mut emitted = Vec::new();
        let result = {
            let dma = (dma_policy == DmaPolicy::RamOnly)
                .then(|| DmaPort::new(&self.ram, self.ram_base, self.ram_size));
            let mut sink = |ev: PlatformEvent| emitted.push(ev);
            let mut ctx =
                BusAccessContext::new(initiator_hart, cur_mtime, old_vtime, &mut sink, dma);
            self.device_slots[slot_idx]
                .device_mut()
                .expect("non-direct atomic slot")
                .atomic_rmw(request, offset, &mut ctx)
        };

        if result.is_ok() {
            if initiator_hart.is_some() && descriptor.kind == AtomicAccessKind::Rmw {
                self.last_mmio_write_committed = true;
            }
            self.reconcile_device_irqs(slot_idx);
            let _ = self.publish_emitted_events(emitted, false);
        }

        if self.diagnostics_enabled() {
            let (old_val, val, status) = match &result {
                Ok(resp) => {
                    let old_bytes = resp.old_bytes();
                    let old_u64 = old_bytes.map(payload_to_u64);
                    let new_u64 = match (old_bytes, request.transform(), request.operand_bytes()) {
                        (Some(old_b), Some(tr), Some(op)) => {
                            let new_b = tr.apply(old_b, op);
                            payload_to_u64(&new_b)
                        }
                        _ => operand_u64,
                    };
                    (old_u64, new_u64, MmioTraceResult::Ok)
                }
                Err(e) => (None, operand_u64, Self::backend_err_to_trace(e)),
            };
            self.emit_mmio_diag(
                initiator_hart,
                ap_name,
                descriptor.paddr,
                offset,
                trace_access,
                width_u8,
                val,
                old_val,
                status,
            );
        }

        result
    }

    /// Inner typed byte write (kept separate from PLIC reconciliation so
    /// stage6 mutation patches on the UART publication block stay intact).
    pub(super) fn write_byte_inner(&mut self, addr: u64, value: u8) -> Result<(), MemoryError> {
        if self.regions.contains_kind(RegionKind::Ram, addr, 1) {
            return self.ram.write_byte(addr - self.ram_base, value);
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Uart, addr, 1) {
            // device D5: a host-served window has no register state to mutate.
            if self.uart_typed_access_refused() {
                return Err(MemoryError::InvalidAddress(addr));
            }
            let offset = addr - self.uart_base;
            let transmitted = self
                .uart
                .lock()
                .map_err(|_| MemoryError::Backend("UART lock poisoned".into()))?
                .write_reg_reporting(offset, value);
            if let Some(byte) = transmitted {
                self.publish_uart(byte);
            }
            return Ok(());
        }
        Err(MemoryError::InvalidAddress(addr))
    }
}
