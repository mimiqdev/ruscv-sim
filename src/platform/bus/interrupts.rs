//! Platform-internal interrupt-controller interface: PLIC or APLIC.
//!
//! The interface takes "source `n` now has level `x`" input and answers with
//! presented lines or synchronous MSI requests. The PLIC state machine stays
//! in `crate::peripherals::plic`; APLIC state lives in `crate::peripherals::aplic`.

use super::*;
use crate::peripherals::aplic::{Aplic, AplicDomain, AplicMsiRequest};

pub(super) enum InterruptController {
    Plic(Plic),
    Aplic(Box<Aplic>),
}

impl InterruptController {
    #[inline]
    pub(super) fn num_sources(&self) -> u32 {
        match self {
            Self::Plic(plic) => plic.num_sources(),
            Self::Aplic(_) => crate::peripherals::aplic::APLIC_SOURCE_BOUND,
        }
    }

    /// True when no level of `source` can change controller state now, so the
    /// caller need not compute it: the PLIC gateway holds an in-service or
    /// already pending source. An APLIC always takes the level.
    #[inline]
    pub(super) fn ignores_source_level(&self, source: u32) -> bool {
        match self {
            Self::Plic(plic) => plic.is_in_service(source) || plic.is_pending(source),
            Self::Aplic(_) => false,
        }
    }

    /// "Source `source` now has level `level`" input.
    pub(super) fn apply_source_level(&mut self, source: u32, level: bool) {
        match self {
            Self::Plic(plic) => {
                let num_sources = plic.num_sources();
                if source == 0 || source >= num_sources {
                    return;
                }
                if !level || plic.is_in_service(source) || plic.is_pending(source) {
                    return;
                }
                plic.trigger_interrupt(source);
            }
            Self::Aplic(aplic) => aplic.apply_source_level(source, level),
        }
    }

    /// Presented `(meip, seip)` lines for `hart_id`.
    pub(super) fn lines_for_hart(&self, hart_id: u32) -> (bool, bool) {
        match self {
            Self::Plic(plic) => {
                let m_ctx = hart_id.saturating_mul(2);
                let s_ctx = m_ctx.saturating_add(1);
                (
                    plic.find_highest_priority_interrupt(m_ctx) != 0,
                    plic.find_highest_priority_interrupt(s_ctx) != 0,
                )
            }
            Self::Aplic(aplic) => match aplic.mode() {
                crate::peripherals::aplic::AplicDeliveryMode::Direct => (
                    aplic.presented_line(AplicDomain::Root, hart_id),
                    aplic.presented_line(AplicDomain::Supervisor, hart_id),
                ),
                crate::peripherals::aplic::AplicDeliveryMode::Msi => (false, false),
            },
        }
    }

    pub(super) fn reset(&mut self) {
        match self {
            Self::Plic(plic) => {
                *plic = Plic::new(plic.base_addr(), plic.num_sources(), plic.num_contexts());
            }
            Self::Aplic(aplic) => aplic.reset(),
        }
    }
}

impl SystemBus {
    /// Drains APLIC MSI requests and delivers them to the IMSIC doorbell decode.
    pub(super) fn drain_aplic_msis(&mut self) {
        let requests = match &mut self.interrupts {
            InterruptController::Aplic(aplic) => aplic.take_msi_requests(),
            InterruptController::Plic(_) => return,
        };
        for request in requests {
            self.deliver_aplic_msi(request);
        }
    }

    /// Decodes one APLIC-forwarded MSI only against the IMSIC doorbell apertures.
    fn deliver_aplic_msi(&mut self, request: AplicMsiRequest) {
        let eiid = u32::from(request.eiid);
        let decoded = self.imsic_doorbell_target(request.address);
        let delivered = match decoded {
            Some((hart, Some(kind), 0)) if hart < self.num_harts => Some((hart, kind)),
            _ => None,
        };
        let domain_device = match request.domain {
            AplicDomain::Root => "imsic-m",
            AplicDomain::Supervisor => "imsic-s",
        };
        if let Some((hart, kind)) = delivered {
            if (1..=255).contains(&eiid) {
                if let Some(deposits) = self.aia_deposits.as_mut() {
                    let file_index = match kind {
                        ImsicFileKind::Machine => 0,
                        ImsicFileKind::Supervisor => 1,
                        ImsicFileKind::Guest(index) => usize::from(index) + 1,
                    };
                    let word = (eiid / 64) as usize;
                    let bit = eiid % 64;
                    if let Some(hart_deposits) = deposits.get_mut(hart as usize) {
                        if let Some(words) = hart_deposits.get_mut(file_index) {
                            words[word] |= 1u64 << bit;
                        }
                    }
                }
                let device = if matches!(kind, ImsicFileKind::Machine) {
                    "imsic-m"
                } else {
                    "imsic-s"
                };
                self.emit_external_mmio_diag(
                    device,
                    request.address,
                    0,
                    MmioTraceAccess::Write,
                    4,
                    u64::from(eiid),
                    MmioTraceResult::Ok,
                );
                return;
            }
            self.emit_external_mmio_diag(
                domain_device,
                request.address,
                0,
                MmioTraceAccess::Write,
                4,
                u64::from(eiid),
                MmioTraceResult::Fault(PhysicalTargetRejectionReason::PermissionDenied),
            );
            return;
        }
        self.emit_external_mmio_diag(
            domain_device,
            request.address,
            0,
            MmioTraceAccess::Write,
            4,
            u64::from(eiid),
            MmioTraceResult::Fault(PhysicalTargetRejectionReason::Unmapped),
        );
    }

    /// Emits a diagnostics record for a Platform-origin access with no
    /// initiating Hart, PC, or privilege context.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_external_mmio_diag(
        &mut self,
        device: &'static str,
        paddr: u64,
        offset: u64,
        access: MmioTraceAccess,
        width: u8,
        value: u64,
        result: MmioTraceResult,
    ) {
        if let Some(sink) = &self.mmio_trace {
            if sink.filter().matches(device, paddr, width) {
                let record = MmioTraceRecord {
                    seq: self.mmio_trace_seq,
                    virtual_time: self.virtual_time(),
                    mtime: self.mtime(),
                    hart_id: None,
                    initiating_pc: None,
                    privilege: None,
                    device,
                    paddr,
                    offset,
                    access,
                    width,
                    value,
                    old_value: None,
                    result,
                };
                self.mmio_trace_seq = self.mmio_trace_seq.wrapping_add(1);
                sink.record(&record);
            }
        }
        if self.warn_mmio {
            if let MmioTraceResult::Fault(reason) = result {
                let warning = MmioWarning {
                    hart_id: None,
                    pc: None,
                    privilege: None,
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
}
