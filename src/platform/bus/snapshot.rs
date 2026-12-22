//! Platform `SystemBus` snapshot composition and canonical section payloads.
//!
//! The bus snapshots CLINT, PLIC plus gateway source levels, HTIF committed
//! writes, and every device slot through its `MmioDevice` hook.  RAM and the
//! LR watch table are owned by `memory`; construction metadata and callbacks
//! are never serialized.

use super::config::SlotBackend;
use super::interrupts::InterruptController;
use super::{
    SystemBus, SYSTEM_BUS_HTIF_BASE, SYSTEM_BUS_SYSCON_BASE, SYSTEM_BUS_UART_BASE,
    SYSTEM_BUS_VIRTIO_BLK_BASE,
};
use crate::peripherals::aplic::AplicSnapshot;
use crate::peripherals::clint::ClintSnapshot;
use crate::peripherals::plic::PlicSnapshot;
use crate::snapshot::{SnapshotError, SnapshotReader, SnapshotSection, SnapshotWriter};
use std::sync::atomic::Ordering;

pub(crate) const BUS_CLINT_SECTION_VERSION: u32 = 1;
pub(crate) const BUS_PLIC_SECTION_VERSION: u32 = 1;
pub(crate) const BUS_APLIC_SECTION_VERSION: u32 = 1;
pub(crate) const BUS_HTIF_SECTION_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeviceSlotSnapshot {
    pub(crate) base: u64,
    pub(crate) name: String,
    pub(crate) section: SnapshotSection,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InterruptControllerSnapshot {
    Plic {
        plic: PlicSnapshot,
        source_levels: u64,
    },
    Aplic {
        aplic: Box<AplicSnapshot>,
        source_levels: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InterruptSectionKind {
    Plic,
    Aplic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SystemBusSnapshot {
    pub(crate) clint: ClintSnapshot,
    pub(crate) virtual_time_bias: u64,
    pub(crate) interrupts: InterruptControllerSnapshot,
    pub(crate) htif_committed_writes: u64,
    pub(crate) device_slots: Vec<DeviceSlotSnapshot>,
}

impl SystemBusSnapshot {
    pub(crate) fn clint_section(&self) -> SnapshotSection {
        let mut w = SnapshotWriter::new();
        w.write_u32(BUS_CLINT_SECTION_VERSION);
        w.write_len_prefixed(&self.clint.encode());
        w.write_u64(self.virtual_time_bias);
        SnapshotSection::new(BUS_CLINT_SECTION_VERSION, w.into_bytes())
    }

    pub(crate) fn interrupt_section(&self) -> (InterruptSectionKind, SnapshotSection) {
        match &self.interrupts {
            InterruptControllerSnapshot::Plic {
                plic,
                source_levels,
            } => {
                let mut w = SnapshotWriter::new();
                w.write_u32(BUS_PLIC_SECTION_VERSION);
                w.write_len_prefixed(&plic.encode());
                w.write_u64(*source_levels);
                (
                    InterruptSectionKind::Plic,
                    SnapshotSection::new(BUS_PLIC_SECTION_VERSION, w.into_bytes()),
                )
            }
            InterruptControllerSnapshot::Aplic {
                aplic,
                source_levels,
            } => {
                let mut w = SnapshotWriter::new();
                w.write_u32(BUS_APLIC_SECTION_VERSION);
                w.write_len_prefixed(&aplic.encode());
                w.write_u64(*source_levels);
                (
                    InterruptSectionKind::Aplic,
                    SnapshotSection::new(BUS_APLIC_SECTION_VERSION, w.into_bytes()),
                )
            }
        }
    }

    pub(crate) fn htif_section(&self) -> SnapshotSection {
        let mut w = SnapshotWriter::new();
        w.write_u32(BUS_HTIF_SECTION_VERSION);
        w.write_u64(self.htif_committed_writes);
        SnapshotSection::new(BUS_HTIF_SECTION_VERSION, w.into_bytes())
    }

    pub(crate) fn decode_clint_section(
        schema_version: u32,
        bytes: &[u8],
    ) -> Result<(ClintSnapshot, u64), SnapshotError> {
        if schema_version != BUS_CLINT_SECTION_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: BUS_CLINT_SECTION_VERSION,
                found: schema_version,
            });
        }
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != BUS_CLINT_SECTION_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: BUS_CLINT_SECTION_VERSION,
                found: version,
            });
        }
        let clint_bytes = r.read_len_prefixed()?;
        let clint = ClintSnapshot::decode(clint_bytes)?;
        let virtual_time_bias = r.read_u64()?;
        r.finish()?;
        Ok((clint, virtual_time_bias))
    }

    pub(crate) fn decode_plic_section(
        schema_version: u32,
        bytes: &[u8],
    ) -> Result<(PlicSnapshot, u64), SnapshotError> {
        if schema_version != BUS_PLIC_SECTION_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: BUS_PLIC_SECTION_VERSION,
                found: schema_version,
            });
        }
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != BUS_PLIC_SECTION_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: BUS_PLIC_SECTION_VERSION,
                found: version,
            });
        }
        let plic_bytes = r.read_len_prefixed()?;
        let plic = PlicSnapshot::decode(plic_bytes)?;
        let source_levels = r.read_u64()?;
        r.finish()?;
        Ok((plic, source_levels))
    }

    pub(crate) fn decode_aplic_section(
        schema_version: u32,
        bytes: &[u8],
    ) -> Result<(AplicSnapshot, u64), SnapshotError> {
        if schema_version != BUS_APLIC_SECTION_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: BUS_APLIC_SECTION_VERSION,
                found: schema_version,
            });
        }
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != BUS_APLIC_SECTION_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: BUS_APLIC_SECTION_VERSION,
                found: version,
            });
        }
        let aplic_bytes = r.read_len_prefixed()?;
        let aplic = AplicSnapshot::decode(aplic_bytes)?;
        let source_levels = r.read_u64()?;
        r.finish()?;
        Ok((aplic, source_levels))
    }

    pub(crate) fn decode_htif_section(
        schema_version: u32,
        bytes: &[u8],
    ) -> Result<u64, SnapshotError> {
        if schema_version != BUS_HTIF_SECTION_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: BUS_HTIF_SECTION_VERSION,
                found: schema_version,
            });
        }
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != BUS_HTIF_SECTION_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: BUS_HTIF_SECTION_VERSION,
                found: version,
            });
        }
        let committed_writes = r.read_u64()?;
        r.finish()?;
        Ok(committed_writes)
    }
}

/// Expected `MmioDevice` slot keys for a built-in board: `(base, name)` in
/// ascending base order, matching `SystemBus::with_board`.
pub(crate) fn expected_builtin_device_slots(
    board_id: &str,
    virtio_blk: bool,
) -> Result<Vec<(u64, &'static str)>, String> {
    let mut slots = match board_id {
        crate::platform::RUSCV_VIRT_BOARD_ID => vec![
            (SYSTEM_BUS_SYSCON_BASE, "sifive-test-syscon"),
            (SYSTEM_BUS_UART_BASE, "uart16550"),
            (super::SYSTEM_BUS_PLIC_GATEWAY, "plic-gateway"),
            (SYSTEM_BUS_HTIF_BASE, "htif"),
        ],
        crate::platform::RUSCV_REF_SOC_BOARD_ID => vec![
            (crate::platform::REF_SOC_BOOT_ROM_BASE, "boot-rom"),
            (crate::platform::REF_SOC_CRG_SYSCON_BASE, "crg-syscon"),
            (crate::platform::REF_SOC_UART_BASE, "uart16550"),
            (crate::platform::REF_SOC_DMA_BASE, "ref-dma-accel"),
            (crate::platform::REF_SOC_BOOT_FLASH_BASE, "boot-flash"),
        ],
        other => return Err(format!("unknown built-in board id '{other}'")),
    };
    if virtio_blk {
        slots.push((SYSTEM_BUS_VIRTIO_BLK_BASE, "virtio-blk"));
    }
    slots.sort_by_key(|(base, _)| *base);
    Ok(slots)
}

impl SystemBus {
    pub(crate) fn snapshot_state(&mut self) -> Result<SystemBusSnapshot, SnapshotError> {
        if !self.imsic_deposits_empty() {
            return Err(SnapshotError::malformed(
                "IMSIC deposit bitset is non-empty at checkpoint boundary",
            ));
        }
        // Exhaustive classification of every SystemBus field without `..`.
        let SystemBus {
            ram: _,
            uart: _,
            regions: _,
            address_map: _,
            device_slots,
            ram_base: _,
            ram_size: _,
            uart_base: _,
            uart_size: _,
            syscon_base: _,
            virtio_blk_base: _,
            virtio_blk_size: _,
            uart_slot_index: _,
            htif_slot_index: _,
            is_ruscv_virt: _,
            warm_reboot_on_syscon_reset: _,
            htif_write_callback: _,
            syscon_callback: _,
            platform_event_sink: _,
            uart_sink: _,
            devices,
            num_harts: _,
            aia_mode: _,
            aia_geilen: _,
            aia_deposits,
            clint,
            clint_size: _,
            interrupts,
            plic_source_levels,
            last_mmio_write_committed,
            virtual_time_bias,
            htif_committed_writes,
            ledger,
            mmio_trace: _,
            mmio_trace_seq: _,
            warn_mmio: _,
            diag_ctx: _,
            pending_warm_reset,
            #[cfg(test)]
                device_times: _,
        } = self;
        if devices.is_some() {
            return Err(SnapshotError::malformed(
                "TLM/device-target SystemBus composition is not checkpointable",
            ));
        }
        if pending_warm_reset.is_some() {
            return Err(SnapshotError::malformed(
                "pending warm reset is queued at checkpoint boundary",
            ));
        }
        let _ = (aia_deposits, ledger, last_mmio_write_committed);
        let source_levels = plic_source_levels.load(Ordering::Relaxed);
        let interrupt_snapshot = match interrupts {
            InterruptController::Plic(plic) => InterruptControllerSnapshot::Plic {
                plic: plic.snapshot_state(),
                source_levels,
            },
            InterruptController::Aplic(aplic) => InterruptControllerSnapshot::Aplic {
                aplic: Box::new(aplic.snapshot_state()?),
                source_levels,
            },
        };
        let mut snapped_slots = Vec::new();
        for slot in device_slots.iter_mut() {
            if !matches!(slot.device, SlotBackend::Device(_)) {
                continue;
            }
            let base = slot.base;
            let name = slot.device_name().to_string();
            let section = slot
                .device_mut()
                .ok_or_else(|| SnapshotError::malformed("missing device slot"))?
                .snapshot_state()
                .map_err(|error| {
                    SnapshotError::malformed(format!(
                        "device '{name}' at base {base:#x} is not checkpointable: {error}"
                    ))
                })?;
            snapped_slots.push(DeviceSlotSnapshot {
                base,
                name,
                section,
            });
        }
        Ok(SystemBusSnapshot {
            clint: clint.snapshot_state(),
            virtual_time_bias: *virtual_time_bias,
            interrupts: interrupt_snapshot,
            htif_committed_writes: *htif_committed_writes,
            device_slots: snapped_slots,
        })
    }

    pub(crate) fn restore_state(
        &mut self,
        snapshot: &SystemBusSnapshot,
    ) -> Result<(), SnapshotError> {
        let SystemBus {
            ram: _,
            uart: _,
            regions: _,
            address_map: _,
            device_slots,
            ram_base: _,
            ram_size: _,
            uart_base: _,
            uart_size: _,
            syscon_base: _,
            virtio_blk_base: _,
            virtio_blk_size: _,
            uart_slot_index: _,
            htif_slot_index: _,
            is_ruscv_virt: _,
            warm_reboot_on_syscon_reset: _,
            htif_write_callback: _,
            syscon_callback: _,
            platform_event_sink: _,
            uart_sink: _,
            devices,
            num_harts: _,
            aia_mode: _,
            aia_geilen: _,
            aia_deposits,
            clint,
            clint_size: _,
            interrupts,
            plic_source_levels,
            last_mmio_write_committed,
            virtual_time_bias,
            htif_committed_writes,
            ledger,
            mmio_trace: _,
            mmio_trace_seq: _,
            warn_mmio: _,
            diag_ctx: _,
            pending_warm_reset,
            #[cfg(test)]
                device_times: _,
        } = self;
        if devices.is_some() {
            return Err(SnapshotError::malformed(
                "TLM/device-target SystemBus composition is not restorable",
            ));
        }
        if let Some(deposits) = aia_deposits.as_mut() {
            for files in deposits.iter_mut() {
                for words in files.iter_mut() {
                    *words = [0; 4];
                }
            }
        }
        // Validate the device-slot sequence against this freshly built bus
        // before mutating any state.
        let device_count = device_slots
            .iter()
            .filter(|slot| matches!(slot.device, SlotBackend::Device(_)))
            .count();
        if device_count != snapshot.device_slots.len() {
            return Err(SnapshotError::malformed(format!(
                "checkpoint has {} device sections but board constructs {device_count} devices",
                snapshot.device_slots.len()
            )));
        }
        let mut live_devices = device_slots
            .iter()
            .filter(|slot| matches!(slot.device, SlotBackend::Device(_)));
        for saved in &snapshot.device_slots {
            let slot = live_devices
                .next()
                .ok_or_else(|| SnapshotError::malformed("missing board device slot"))?;
            let name = slot.device_name();
            if saved.base != slot.base || saved.name != name {
                return Err(SnapshotError::malformed(format!(
                    "device section {}@{} does not match board slot {}@{}",
                    saved.name, saved.base, name, slot.base
                )));
            }
        }
        // Restore CLINT, the interrupt controller, gateway levels and HTIF writes.
        clint.restore_state(&snapshot.clint)?;
        *virtual_time_bias = snapshot.virtual_time_bias;
        match (interrupts, &snapshot.interrupts) {
            (
                InterruptController::Plic(plic),
                InterruptControllerSnapshot::Plic {
                    plic: saved,
                    source_levels,
                },
            ) => {
                plic.restore_state(saved)?;
                plic_source_levels.store(*source_levels, Ordering::Relaxed);
            }
            (
                InterruptController::Aplic(aplic),
                InterruptControllerSnapshot::Aplic {
                    aplic: saved,
                    source_levels,
                },
            ) => {
                aplic.restore_state(saved)?;
                plic_source_levels.store(*source_levels, Ordering::Relaxed);
            }
            _ => {
                return Err(SnapshotError::malformed(
                    "interrupt controller snapshot does not match the configured controller",
                ))
            }
        }
        *htif_committed_writes = snapshot.htif_committed_writes;
        *last_mmio_write_committed = false;
        *pending_warm_reset = None;
        // Recompute the derived IRQ cache and ledger anchor without changing
        // restored PLIC pending/in-service state.
        for slot in device_slots.iter_mut() {
            slot.last_irq_mask = slot.device_mut().map_or(0, |device| device.irq_mask());
        }
        for (saved, slot) in snapshot.device_slots.iter().zip(
            device_slots
                .iter_mut()
                .filter(|slot| matches!(slot.device, SlotBackend::Device(_))),
        ) {
            slot.device_mut()
                .ok_or_else(|| SnapshotError::malformed("missing device slot"))?
                .restore_state(saved.section.schema_version, &saved.section.bytes)?;
        }
        // Recompute IRQ masks after device state installation too.
        for slot in device_slots.iter_mut() {
            slot.last_irq_mask = slot.device_mut().map_or(0, |device| device.irq_mask());
        }
        ledger.reanchor(clint.read_mtime());
        Ok(())
    }

    /// Peeks whether a warm reset is pending without consuming it.
    pub(crate) fn pending_warm_reset_kind(&self) -> Option<super::ResetKind> {
        self.pending_warm_reset
    }
}
