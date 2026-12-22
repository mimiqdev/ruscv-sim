//! Architectural checkpoint/restore through the public Rust API (ADR-0007).
//!
//! The machine layer owns the canonical container, effective-configuration
//! record, scheduler snapshot, §4.1 pending-request state machine, and the
//! public `Machine::checkpoint` / `Machine::restore` entry points.

mod header;

use self::header::*;
use super::admission::lock;
use super::installed::Installed;
use super::platform::PlatformSnapshot;
use super::replay::{to_hex, Sha256};
use super::snapshot::{SchedulerSnapshot, MACHINE_SCHEDULER_SCHEMA_VERSION};
use super::{
    BootRegs, HartLifecycle, Lifecycle, Machine, MachineConfig, MachineError, PlatformEvent,
    PlatformKind, SecondaryHartResetPolicy,
};
use crate::blocking::{DeviceTargets, Femtoseconds, TickPeriod, Transport};
use crate::core::validate_core_snapshot_bytes;
use crate::csr::AiaMode;
use crate::elf::{LoadImage, SignatureInfo};
use crate::ext::{InTreeExtensionKind, IsaExtension};
use crate::isa::{IsaProfile, MaxPagingMode, PmpEntries};
use crate::machine::replay::image_and_blob_manifest_digest;
use crate::memory::{
    LrWatchSnapshot, LR_WATCH_SNAPSHOT_SCHEMA_VERSION, RAM_SNAPSHOT_SCHEMA_VERSION,
};
use crate::peripherals::aplic::AplicDeliveryMode;
use crate::platform::{
    expected_builtin_device_slots, validate_ref_soc_device_snapshot, validate_virt_device_snapshot,
    BoardDescriptor, BuiltinBoardDeviceParams, BuiltinBoardParams, DeviceSlotSnapshot, DmaPolicy,
    InterruptControllerSnapshot, InterruptSectionKind, ResetKind, SystemBusSnapshot,
};
use crate::snapshot::{decode_zero_elided_pages, encode_zero_elided_pages, SNAPSHOT_PAGE_SIZE};
use crate::snapshot::{SnapshotError, SnapshotReader, SnapshotSection, SnapshotWriter};
use serde_json;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::num::NonZeroU64;
use std::sync::Arc;

/// Host-side bindings supplied again on restore (ADR-0007 §3.4).
#[derive(Clone, Default)]
pub struct RestoreHosts {
    /// Console/UART output callback rebound on the restored Machine.
    pub uart_output: Option<Arc<dyn Fn(u8) + Send + Sync>>,
    /// HTIF write callback rebound on the restored Machine.
    pub htif_write: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    /// Structured MMIO trace sink rebound on the restored Machine.
    pub mmio_trace: Option<Arc<dyn crate::platform::MmioTraceSink>>,
    /// Whether unmapped/faulted MMIO access warnings are enabled.
    pub warn_mmio: bool,
}

/// Public per-hart scheduler counters for continuation-equivalence checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HartCounters {
    /// Architecturally immutable hart ID.
    pub hart_id: u32,
    /// Scheduler lifecycle state captured with the hart slot.
    pub lifecycle: HartLifecycle,
    /// Completed Hart turns counted by the scheduler.
    pub completed_turns: u64,
    /// Retired instructions counted by the scheduler.
    pub retired_instructions: u64,
}

/// Pending checkpoint trigger (ADR-0007 §4.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckpointTrigger {
    /// Explicit request from the Runner or Rust API caller.
    Explicit,
    /// First inter-turn boundary where `virtual_time >= target`.
    VirtualTime {
        /// Requested scheduling virtual-time target.
        target: u64,
    },
    /// First inter-turn boundary whose committed UART TX bytes contain `pattern`.
    UartPattern {
        /// Byte pattern searched in committed guest UART TX output.
        pattern: Vec<u8>,
    },
}

impl CheckpointTrigger {
    /// Constructs an explicit trigger.
    pub const fn explicit() -> Self {
        Self::Explicit
    }

    /// Constructs a `virtual_time >= target` trigger.
    pub const fn virtual_time(target: u64) -> Self {
        Self::VirtualTime { target }
    }

    /// Constructs a UART TX byte-pattern trigger.
    pub fn uart_pattern(pattern: impl AsRef<[u8]>) -> Self {
        Self::UartPattern {
            pattern: pattern.as_ref().to_vec(),
        }
    }
}

/// Observable state of a §4.1 pending checkpoint request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointRequestState {
    /// Trigger is registered and not yet satisfied.
    Armed,
    /// Trigger is satisfied at an inter-turn boundary; eligible for evaluation.
    Fired,
    /// Evaluation found a temporary §4 condition; one more turn/round is required.
    Deferred,
    /// Checkpoint was written successfully.
    Done,
}

/// Public Runner-side §4.1 pending checkpoint request state machine.
#[derive(Debug, Clone)]
pub struct CheckpointRequest {
    trigger: CheckpointTrigger,
    state: CheckpointRequestState,
    deferral_steps: u64,
    uart_matched: bool,
    uart_tail: Vec<u8>,
}

impl CheckpointRequest {
    /// Creates an armed request for `trigger`.
    pub fn new(trigger: CheckpointTrigger) -> Self {
        let mut request = Self {
            trigger,
            state: CheckpointRequestState::Armed,
            deferral_steps: 0,
            uart_matched: false,
            uart_tail: Vec::new(),
        };
        if let CheckpointTrigger::UartPattern { pattern } = &request.trigger {
            if pattern.is_empty() {
                request.uart_matched = true;
            } else {
                request.uart_tail.reserve(pattern.len().saturating_sub(1));
            }
        }
        request
    }

    /// Creates an explicit request.
    pub fn explicit() -> Self {
        Self::new(CheckpointTrigger::Explicit)
    }

    /// Creates a `virtual_time >= target` request.
    pub fn at_virtual_time(target: u64) -> Self {
        Self::new(CheckpointTrigger::VirtualTime { target })
    }

    /// Creates a UART TX byte-pattern request.
    pub fn on_uart_tx(pattern: impl AsRef<[u8]>) -> Self {
        Self::new(CheckpointTrigger::uart_pattern(pattern))
    }

    /// Registered trigger.
    pub fn trigger(&self) -> &CheckpointTrigger {
        &self.trigger
    }

    /// Current request state.
    pub const fn state(&self) -> CheckpointRequestState {
        self.state
    }

    /// Number of deferral steps taken so far by this request.
    pub const fn deferral_steps(&self) -> u64 {
        self.deferral_steps
    }

    /// Records one inter-turn boundary's `virtual_time` and fully consumed
    /// Platform events, and advances Armed/Deferred -> Fired when the trigger
    /// is satisfied.  This never quiesces or checkpoints the Machine.
    pub fn observe_boundary(
        &mut self,
        virtual_time: u64,
        events: &[PlatformEvent],
    ) -> CheckpointRequestState {
        if self.state == CheckpointRequestState::Done {
            return self.state;
        }
        if let CheckpointTrigger::UartPattern { pattern } = &self.trigger {
            if !self.uart_matched && !pattern.is_empty() {
                let plen = pattern.len();
                for event in events {
                    let PlatformEvent::UartTransmit(byte) = event else {
                        continue;
                    };
                    self.uart_tail.push(*byte);
                    if self.uart_tail.len() > plen {
                        let excess = self.uart_tail.len() - plen;
                        self.uart_tail.drain(..excess);
                    }
                    if self.uart_tail.len() == plen && self.uart_tail.as_slice() == pattern {
                        self.uart_matched = true;
                        self.uart_tail.clear();
                        break;
                    }
                }
            }
        }
        self.evaluate_without_events(virtual_time);
        self.state
    }

    /// Evaluates only the `virtual_time` and explicit trigger conditions at an
    /// inter-turn boundary (UART events are supplied by `observe_boundary`).
    pub fn observe_virtual_time(&mut self, virtual_time: u64) -> CheckpointRequestState {
        if self.state == CheckpointRequestState::Done {
            return self.state;
        }
        self.evaluate_without_events(virtual_time);
        self.state
    }

    fn evaluate_without_events(&mut self, virtual_time: u64) {
        let satisfied = match &self.trigger {
            CheckpointTrigger::Explicit => true,
            CheckpointTrigger::VirtualTime { target } => virtual_time >= *target,
            CheckpointTrigger::UartPattern { .. } => self.uart_matched,
        };
        if satisfied {
            self.state = CheckpointRequestState::Fired;
        } else if self.state == CheckpointRequestState::Fired {
            self.state = CheckpointRequestState::Armed;
        }
    }

    fn mark_deferred(&mut self) {
        self.deferral_steps = self.deferral_steps.saturating_add(1);
        self.state = CheckpointRequestState::Deferred;
    }

    fn mark_done(&mut self) {
        self.state = CheckpointRequestState::Done;
    }
}

/// Summary returned after a checkpoint is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointSummary {
    /// Scheduling `virtual_time` at the captured boundary.
    pub virtual_time: u64,
    /// Per-hart completed turn counters at the captured boundary.
    pub completed_turns: Vec<u64>,
    /// Trigger metadata recorded in the header.
    pub trigger: CheckpointTrigger,
    /// Number of deferral steps before the checkpoint was taken.
    pub deferral_steps: u64,
    /// Number of container bytes written.
    pub bytes_written: usize,
    /// Hex SHA-256 trailer digest of the written container.
    pub sha256: String,
}

/// Progress of a Runner-side pending checkpoint request.
#[derive(Debug)]
pub enum CheckpointProgress {
    /// The request is not satisfied yet; admit another turn/round.
    NotFired,
    /// The request already completed successfully.
    Completed,
    /// Temporary §4 condition prevented checkpointing; the supplied drain
    /// report carries the events to deliver and one more turn/round is required.
    Deferred {
        /// Drain report produced by the failed eligibility attempt.
        report: super::DrainReport,
        /// Human-readable temporary ineligibility reason.
        reason: String,
    },
    /// Checkpoint was written successfully; deliver `report.events`.
    Taken {
        /// Drain report produced at the taken boundary.
        report: super::DrainReport,
        /// Checkpoint summary.
        summary: CheckpointSummary,
    },
}

enum AttemptError {
    Deferred(String),
    Refused(String),
}

fn refused_snapshot(context: &str, error: SnapshotError) -> AttemptError {
    AttemptError::Refused(format!("{context}: {error}"))
}

fn policy_name(policy: SecondaryHartResetPolicy) -> &'static str {
    match policy {
        SecondaryHartResetPolicy::AllRunnableAtReset => "all_runnable_at_reset",
        SecondaryHartResetPolicy::SecondaryParkedAtReset => "secondary_parked_at_reset",
    }
}

fn parse_policy(value: &str) -> Result<SecondaryHartResetPolicy, String> {
    match value {
        "all_runnable_at_reset" => Ok(SecondaryHartResetPolicy::AllRunnableAtReset),
        "secondary_parked_at_reset" => Ok(SecondaryHartResetPolicy::SecondaryParkedAtReset),
        other => Err(format!("unknown secondary hart reset policy '{other}'")),
    }
}

fn platform_name(platform: PlatformKind) -> &'static str {
    match platform {
        PlatformKind::Native => "native",
        PlatformKind::Flat => "flat",
    }
}

fn parse_platform(value: &str) -> Result<PlatformKind, String> {
    match value {
        "native" => Ok(PlatformKind::Native),
        "flat" => Ok(PlatformKind::Flat),
        other => Err(format!("unknown platform kind '{other}'")),
    }
}

fn max_paging_name(mode: MaxPagingMode) -> &'static str {
    match mode {
        MaxPagingMode::Sv39 => "sv39",
        MaxPagingMode::Sv48 => "sv48",
        MaxPagingMode::Sv57 => "sv57",
    }
}

fn parse_max_paging(value: &str) -> Result<MaxPagingMode, String> {
    MaxPagingMode::parse(value).ok_or_else(|| format!("unknown max paging mode '{value}'"))
}

fn dma_policy_name(policy: DmaPolicy) -> &'static str {
    match policy {
        DmaPolicy::None => "none",
        DmaPolicy::RamOnly => "ram_only",
    }
}

fn parse_dma_policy(value: &str) -> Result<DmaPolicy, String> {
    match value {
        "none" => Ok(DmaPolicy::None),
        "ram_only" => Ok(DmaPolicy::RamOnly),
        other => Err(format!("unknown DMA policy '{other}'")),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    to_hex(&Sha256::digest(bytes))
}

fn trigger_record(trigger: &CheckpointTrigger) -> TriggerRecord {
    match trigger {
        CheckpointTrigger::Explicit => TriggerRecord {
            kind: "explicit".into(),
            virtual_time_target: None,
            uart_pattern_hex: None,
        },
        CheckpointTrigger::VirtualTime { target } => TriggerRecord {
            kind: "virtual_time".into(),
            virtual_time_target: Some(*target),
            uart_pattern_hex: None,
        },
        CheckpointTrigger::UartPattern { pattern } => TriggerRecord {
            kind: "uart_pattern".into(),
            virtual_time_target: None,
            uart_pattern_hex: Some(bytes_to_hex(pattern)),
        },
    }
}

fn signature_record(signature: &SignatureInfo) -> SignatureRecord {
    SignatureRecord {
        vaddr: signature.vaddr,
        size: signature.size,
        file_offset: signature.file_offset,
    }
}

fn board_device_records(params: &BuiltinBoardParams) -> Vec<BoardDeviceRecord> {
    params
        .devices
        .iter()
        .map(|device| BoardDeviceRecord {
            name: device.name.clone(),
            base: device.base,
            size: device.size,
            dma_policy: dma_policy_name(device.dma_policy).into(),
            irq_bindings: device
                .irq_bindings
                .iter()
                .map(|irq| IrqRecord {
                    local_irq_bit: irq.local_irq_bit,
                    plic_source: irq.plic_source,
                })
                .collect(),
        })
        .collect()
}

fn effective_config_record(
    config: &MachineConfig,
    installed: &Installed,
    board_params: &BuiltinBoardParams,
    extension_records: Vec<ExtensionRecord>,
    virtio_blk: Option<VirtioBlkRecord>,
    manifest_hex: String,
) -> EffectiveConfigRecord {
    let mut rvv_enabled = false;
    let mut rvv_vlen = None;
    let mut rvv_zvbb = false;
    let mut rvv_zvfhmin = false;
    if let Some(reg) = installed.harts[0].core.extensions() {
        for ext in reg.extensions() {
            if let Some(InTreeExtensionKind::Rvv { vlen, features }) =
                InTreeExtensionKind::identify(ext.as_ref())
            {
                rvv_enabled = true;
                rvv_vlen = Some(vlen);
                rvv_zvbb = features.zvbb;
                rvv_zvfhmin = features.zvfhmin;
            }
        }
    }
    EffectiveConfigRecord {
        platform: platform_name(config.platform).into(),
        transport_native: config.transport.is_native(),
        dmi: config.dmi,
        quantum: config.quantum,
        devices_none: config.devices.uart().is_none() && config.devices.htif().is_none(),
        record_replay_active: config.has_replay_mode(),
        board_id: config.board.id().to_string(),
        board_plic_num_sources: board_params.plic_num_sources,
        board_secondary_hart_reset_policy: policy_name(board_params.secondary_hart_reset_policy)
            .into(),
        board_has_explicit_reset_policy: board_params.has_explicit_reset_policy,
        board_reset_vector: board_params.reset_vector,
        board_fixed_ram_base: board_params.fixed_ram_base,
        board_warm_reboot_on_syscon_reset: board_params.warm_reboot_on_syscon_reset,
        board_boot_rom_len: board_params
            .boot_rom
            .as_ref()
            .map(|bytes| bytes.len() as u64),
        board_boot_rom_sha256: board_params
            .boot_rom
            .as_ref()
            .map(|bytes| sha256_hex(bytes)),
        board_boot_flash_len: board_params
            .boot_flash
            .as_ref()
            .map(|bytes| bytes.len() as u64),
        board_boot_flash_sha256: board_params
            .boot_flash
            .as_ref()
            .map(|bytes| sha256_hex(bytes)),
        board_boot_straps: board_params.boot_straps,
        board_devices: board_device_records(board_params),
        num_harts: installed.num_harts,
        smp_slice_turns: installed.smp_slice_turns.get(),
        max_consecutive_idle_jumps: installed.max_consecutive_idle_jumps.get(),
        tick_period_fs: config.tick_period.femtoseconds().as_u64(),
        secondary_hart_reset_policy: policy_name(installed.secondary_hart_reset_policy).into(),
        boot_regs: installed.boot_regs.map(|regs| [regs.a0, regs.a1]),
        boot_a2: installed.boot_a2,
        reset_pc: installed.reset_pc,
        ram_base: installed.platform.ram_base(),
        ram_size: installed.platform.ram_size() as u64,
        selected_tohost: installed.platform.selected_tohost,
        selected_fromhost: config
            .fromhost_override
            .or_else(|| installed.image.fromhost()),
        image_and_blob_manifest_sha256: manifest_hex,
        isa: config.isa.name().into(),
        max_paging_mode: max_paging_name(config.effective_max_paging_mode()).into(),
        pmp_entries: config.effective_pmp_entries().count(),
        pointer_masking: config.effective_pointer_masking(),
        svinval: config.effective_svinval(),
        svnapot: config.effective_svnapot(),
        svade: config.svade.unwrap_or_else(|| config.isa.default_svade()),
        svadu: config.svadu.unwrap_or_else(|| config.isa.default_svadu()),
        ssstateen: config.effective_ssstateen(),
        sscofpmf: config.effective_sscofpmf(),
        hypervisor: config.effective_hypervisor(),
        rvv_enabled,
        rvv_vlen,
        rvv_zvbb,
        rvv_zvfhmin,
        allow_unbounded_native_extensions: config.allow_unbounded_native_extensions,
        extensions: extension_records,
        virtio_blk,
        verbose: config.verbose,
        aia: (config.aia != AiaMode::None).then(|| AiaRecord {
            mode: config.aia.as_str().into(),
            geilen: config.geilen,
        }),
    }
}

fn image_metadata_record(image: &LoadImage, manifest_sha256: String) -> ImageMetadataRecord {
    ImageMetadataRecord {
        entry_point: image.entry_point(),
        base_addr: image.base_addr(),
        memory_size: image.memory_size() as u64,
        tohost: image.tohost(),
        fromhost: image.fromhost(),
        signature: image.signature().map(signature_record),
        manifest_sha256,
    }
}

fn section_entry(tag: &str, schema_version: u32, bytes: &[u8]) -> SectionTableEntry {
    SectionTableEntry {
        tag: tag.to_string(),
        schema_version,
        length: bytes.len() as u64,
        sha256: sha256_hex(bytes),
    }
}

fn capture_checkpoint(
    machine: &Machine,
    trigger: CheckpointTrigger,
    deferral_steps: u64,
) -> Result<(Vec<u8>, CheckpointSummary), AttemptError> {
    let admission =
        lock(&machine.inner.gate).map_err(|error| AttemptError::Refused(error.to_string()))?;
    if admission.uncertain {
        return Err(AttemptError::Refused(
            "Machine completion is uncertain (unknown completion)".into(),
        ));
    }
    if admission.failed {
        return Err(AttemptError::Refused(
            "Machine is in a failed state; fresh reset required".into(),
        ));
    }
    if admission.lifecycle != Lifecycle::DrainComplete {
        return Err(AttemptError::Refused(format!(
            "Machine is not in DrainComplete (lifecycle={:?})",
            admission.lifecycle
        )));
    }
    if !admission.work.is_empty() {
        return Err(AttemptError::Refused(
            "Machine has work in flight at checkpoint boundary".into(),
        ));
    }
    let config = &machine.inner.config;
    if config.devices.uart().is_some() || config.devices.htif().is_some() {
        return Err(AttemptError::Refused(
            "host device-target composition is not checkpointable".into(),
        ));
    }
    if config.dmi {
        return Err(AttemptError::Refused(
            "DMI direct-memory composition is not checkpointable".into(),
        ));
    }
    if config.quantum != 0 {
        return Err(AttemptError::Refused(
            "non-zero quantum composition is not checkpointable".into(),
        ));
    }
    if !config.transport.is_native() {
        return Err(AttemptError::Refused(
            "TLM transport composition is not checkpointable".into(),
        ));
    }
    if config.has_replay_mode() {
        return Err(AttemptError::Refused(
            "active record/replay run is not checkpointable".into(),
        ));
    }
    if machine.inner.debug.attached() {
        return Err(AttemptError::Refused("RBB debug server is attached".into()));
    }
    if machine.inner.debug.in_instruction() {
        return Err(AttemptError::Refused(
            "an instruction/turn is in progress".into(),
        ));
    }
    if machine
        .inner
        .debug
        .queue()
        .lock()
        .map(|queue| !queue.is_empty())
        .unwrap_or(true)
    {
        return Err(AttemptError::Refused(
            "Debug Module has pending DMI work".into(),
        ));
    }
    let board_params = config.board.builtin_parameters();
    if !config
        .board
        .is_exact_builtin(config.board.id(), &board_params)
    {
        return Err(AttemptError::Refused(format!(
            "board '{}' is not an exact built-in board",
            config.board.id()
        )));
    }
    let mut domain = machine
        .inner
        .installed
        .lock()
        .map_err(|_| AttemptError::Refused("Platform lock poisoned".into()))?;
    let installed = domain
        .as_mut()
        .ok_or_else(|| AttemptError::Refused("Machine has no installed image".into()))?;
    // §4 condition 3: queued Platform events / terminal / on_time failure /
    // pending warm reset must be drained first.  These are temporary and cause
    // deterministic deferral in the Runner helper.
    if installed.pending_on_time_failure.is_some()
        || installed.pending_terminal_event
        || !installed.pending_platform_events.is_empty()
    {
        return Err(AttemptError::Deferred(
            "pending Platform event/terminal state at boundary".into(),
        ));
    }
    if !installed
        .platform
        .events_empty()
        .map_err(|error| AttemptError::Refused(error.to_string()))?
    {
        return Err(AttemptError::Deferred(
            "Platform event queue is non-empty at boundary".into(),
        ));
    }
    if let Some(bus) = installed.platform.native_bus() {
        if bus
            .lock()
            .map_err(|_| AttemptError::Refused("SystemBus lock poisoned".into()))?
            .pending_warm_reset_kind()
            .is_some()
        {
            return Err(AttemptError::Deferred(
                "warm reset is pending at boundary".into(),
            ));
        }
    }
    if installed.replay_recorder.is_some() || installed.replay_player.is_some() {
        return Err(AttemptError::Refused(
            "active record/replay run is not checkpointable".into(),
        ));
    }
    // Validate extensions are all in-tree and collect their stable records.
    let registry = installed.harts[0].core.extensions();
    let extension_descriptors: Vec<(String, String)> = registry
        .map(|reg| {
            reg.extensions()
                .iter()
                .map(|ext| {
                    let id = &ext.descriptor().id;
                    (id.name.clone(), id.version.clone())
                })
                .collect()
        })
        .unwrap_or_default();
    let mut extension_kinds = Vec::with_capacity(extension_descriptors.len());
    for (index, (name, version)) in extension_descriptors.iter().enumerate() {
        let ext = registry
            .expect("descriptor list came from registry")
            .extensions()
            .get(index)
            .expect("index from descriptor list");
        let kind = InTreeExtensionKind::identify(ext.as_ref()).ok_or_else(|| {
            AttemptError::Refused(format!(
                "installed extension '{name}@{version}' has no stable in-tree constructor"
            ))
        })?;
        let (kind_name, kind_version) = kind.id();
        if kind_name != name || kind_version != version {
            return Err(AttemptError::Refused(format!(
                "installed extension '{name}@{version}' does not match in-tree identity '{kind_name}@{kind_version}'"
            )));
        }
        extension_kinds.push(kind);
    }
    for slot in &installed.harts {
        let slot_registry = slot.core.extensions();
        let slot_count = slot_registry.map_or(0, |reg| reg.extensions().len());
        if slot_count != extension_descriptors.len() {
            return Err(AttemptError::Refused(
                "harts have different installed extension counts".into(),
            ));
        }
    }
    let platform_snapshot = installed
        .platform
        .snapshot_state()
        .map_err(|error| refused_snapshot("platform snapshot", error))?;
    let scheduler = installed
        .snapshot_scheduler()
        .map_err(|error| refused_snapshot("scheduler snapshot", error))?;
    let mut core_bundles = Vec::with_capacity(installed.harts.len());
    for slot in &installed.harts {
        let bundle = slot
            .core
            .snapshot_core()
            .map_err(|error| refused_snapshot("core snapshot", error))?;
        core_bundles.push(bundle);
    }
    // Validate extension section identity/schema consistency across harts and
    // build the header extension records from the first hart.
    let mut extension_records = Vec::with_capacity(extension_kinds.len());
    for (index, kind) in extension_kinds.iter().enumerate() {
        let first = core_bundles
            .first()
            .and_then(|bundle| bundle.extensions.get(index))
            .ok_or_else(|| AttemptError::Refused("core snapshot missing extension state".into()))?;
        let schema_version = first.section.schema_version;
        for (hart, bundle) in core_bundles.iter().enumerate() {
            let entry = bundle.extensions.get(index).ok_or_else(|| {
                AttemptError::Refused(format!("hart {hart} core snapshot missing extension state"))
            })?;
            let expected = registry
                .and_then(|reg| reg.extensions().get(index))
                .map(|ext| ext.descriptor().id.clone())
                .ok_or_else(|| AttemptError::Refused("extension registry missing".into()))?;
            if entry.name != expected.name || entry.version != expected.version {
                return Err(AttemptError::Refused(format!(
                    "hart {hart} extension state identity does not match registry"
                )));
            }
            if entry.section.schema_version != schema_version {
                return Err(AttemptError::Refused(format!(
                    "extension '{}@{}' has inconsistent schema versions across harts",
                    entry.name, entry.version
                )));
            }
        }
        let (name, version) = kind.id();
        let builtin_count = registry.map_or(0, |reg| reg.builtin_count());
        extension_records.push(ExtensionRecord {
            name: name.into(),
            version: version.into(),
            schema_version,
            capability_fingerprint: kind.fingerprint(),
            origin: if index < builtin_count {
                "builtin".into()
            } else {
                "caller".into()
            },
        });
    }
    // VirtIO capacity/read_only record from the would-be device section.
    let mut virtio_record = None;
    if let Some(bus) = platform_snapshot.bus.as_ref() {
        for slot in &bus.device_slots {
            if slot.name == "virtio-blk" {
                if slot.section.schema_version
                    != crate::peripherals::virtio_blk::VIRTIO_BLK_SNAPSHOT_SCHEMA_VERSION
                {
                    return Err(AttemptError::Refused(format!(
                        "virtio-blk section schema version {} is unsupported",
                        slot.section.schema_version
                    )));
                }
                let snapshot =
                    crate::peripherals::virtio_blk::VirtioBlkSnapshot::decode(&slot.section.bytes)
                        .map_err(|error| refused_snapshot("virtio-blk snapshot", error))?;
                virtio_record = Some(VirtioBlkRecord {
                    capacity_sectors: snapshot.capacity_sectors(),
                    read_only: snapshot.read_only(),
                });
            }
        }
    }
    if config.virtio_blk.is_some() && virtio_record.is_none() {
        return Err(AttemptError::Refused(
            "configured VirtIO device is missing from the bus snapshot".into(),
        ));
    }
    if config.virtio_blk.is_none() && virtio_record.is_some() {
        return Err(AttemptError::Refused(
            "bus snapshot has VirtIO device but configuration has none".into(),
        ));
    }
    let manifest_hex = match installed.image.checkpoint_manifest_digest() {
        Some(digest) => to_hex(&digest),
        None => sha256_hex(&image_and_blob_manifest_digest(config, &installed.image)),
    };
    let effective_config = effective_config_record(
        config,
        installed,
        &board_params,
        extension_records,
        virtio_record,
        manifest_hex.clone(),
    );
    let image_record = image_metadata_record(&installed.image, manifest_hex);
    let virtual_time = installed
        .platform
        .read_virtual_time()
        .map_err(|error| AttemptError::Refused(error.to_string()))?;
    let mtime = installed
        .platform
        .read_mtime()
        .map_err(|error| AttemptError::Refused(error.to_string()))?;
    let boundary = BoundaryRecord {
        virtual_time,
        mtime,
        completed_turns: scheduler.harts.iter().map(|h| h.completed_turns).collect(),
        retired_instructions: scheduler
            .harts
            .iter()
            .map(|h| h.retired_instructions)
            .collect(),
        source_generation: admission.generation,
        deferral_steps,
    };
    // Build canonical section list and table.
    let mut sections: Vec<(String, u32, Vec<u8>)> = Vec::new();
    let ram_bytes = encode_zero_elided_pages(&platform_snapshot.ram, SNAPSHOT_PAGE_SIZE);
    if platform_snapshot.ram.len() != installed.platform.ram_size() {
        return Err(AttemptError::Refused(
            "RAM snapshot length does not match configured RAM size".into(),
        ));
    }
    sections.push((
        RAM_SECTION_TAG.into(),
        RAM_SNAPSHOT_SCHEMA_VERSION,
        ram_bytes,
    ));
    sections.push((
        LR_WATCH_SECTION_TAG.into(),
        LR_WATCH_SNAPSHOT_SCHEMA_VERSION,
        platform_snapshot.lr_watch.encode(),
    ));
    match &platform_snapshot.bus {
        Some(bus) => {
            let clint = bus.clint_section();
            sections.push((CLINT_SECTION_TAG.into(), clint.schema_version, clint.bytes));
            let (interrupt_kind, interrupt_section) = bus.interrupt_section();
            let (interrupt_tag, interrupt_section) = match interrupt_kind {
                InterruptSectionKind::Plic => (PLIC_SECTION_TAG, interrupt_section),
                InterruptSectionKind::Aplic => (APLIC_SECTION_TAG, interrupt_section),
            };
            sections.push((
                interrupt_tag.into(),
                interrupt_section.schema_version,
                interrupt_section.bytes,
            ));
            let htif = bus.htif_section();
            sections.push((HTIF_SECTION_TAG.into(), htif.schema_version, htif.bytes));
            for slot in &bus.device_slots {
                sections.push((
                    format!("device.{:016x}.{}", slot.base, slot.name),
                    slot.section.schema_version,
                    slot.section.bytes.clone(),
                ));
            }
        }
        None => {
            let flat_mtime = platform_snapshot.flat_mtime.ok_or_else(|| {
                AttemptError::Refused("flat platform snapshot missing flat_mtime".into())
            })?;
            let mut w = SnapshotWriter::new();
            w.write_u32(PLATFORM_FLAT_SECTION_VERSION);
            w.write_u64(flat_mtime);
            sections.push((
                FLAT_SECTION_TAG.into(),
                PLATFORM_FLAT_SECTION_VERSION,
                w.into_bytes(),
            ));
        }
    }
    if let Some(rom) = board_params.boot_rom.as_ref() {
        sections.push((
            BOARD_BOOT_ROM_SECTION_TAG.into(),
            BOARD_BOOT_ROM_SECTION_VERSION,
            rom.to_vec(),
        ));
    }
    if let Some(flash) = board_params.boot_flash.as_ref() {
        sections.push((
            BOARD_BOOT_FLASH_SECTION_TAG.into(),
            BOARD_BOOT_FLASH_SECTION_VERSION,
            flash.to_vec(),
        ));
    }
    let scheduler_section = scheduler.section();
    sections.push((
        SCHEDULER_SECTION_TAG.into(),
        scheduler_section.schema_version,
        scheduler_section.bytes,
    ));
    for (slot, bundle) in installed.harts.iter().zip(&core_bundles) {
        let hart_id = slot.core.hart_id();
        sections.push((
            format!("core.{hart_id}"),
            bundle.core.schema_version,
            bundle.core.bytes.clone(),
        ));
        for extension in &bundle.extensions {
            sections.push((
                format!(
                    "extension.{hart_id}.{}@{}",
                    extension.name, extension.version
                ),
                extension.section.schema_version,
                extension.section.bytes.clone(),
            ));
        }
        let aia_section = slot
            .core
            .snapshot_aia_section()
            .map_err(|error| refused_snapshot("AIA snapshot", error))?;
        match (aia_section, config.aia != AiaMode::None) {
            (Some(section), true) => {
                sections.push((
                    format!("aia.{hart_id}"),
                    section.schema_version,
                    section.bytes,
                ));
            }
            (None, false) => {}
            (Some(_), false) => {
                return Err(AttemptError::Refused(
                    "AIA section present while AIA selection is none".into(),
                ));
            }
            (None, true) => {
                return Err(AttemptError::Refused(
                    "AIA section missing while AIA selection is enabled".into(),
                ));
            }
        }
    }
    let mut seen_tags = HashSet::new();
    let mut table = Vec::with_capacity(sections.len());
    for (tag, schema_version, bytes) in &sections {
        if !seen_tags.insert(tag.clone()) {
            return Err(AttemptError::Refused(format!(
                "duplicate checkpoint section tag '{tag}'"
            )));
        }
        table.push(section_entry(tag, *schema_version, bytes));
    }
    let header = CheckpointHeader {
        header_version: CHECKPOINT_HEADER_VERSION,
        effective_config,
        image: image_record,
        trigger: trigger_record(&trigger),
        boundary: boundary.clone(),
        sections: table,
    };
    let header_json = serde_json::to_vec(&header)
        .map_err(|error| AttemptError::Refused(format!("header serialization failed: {error}")))?;
    let header_len = u32::try_from(header_json.len())
        .map_err(|_| AttemptError::Refused("checkpoint header exceeds u32 length".into()))?;
    let payload_len: usize = sections.iter().map(|(_, _, bytes)| bytes.len()).sum();
    let mut out = Vec::with_capacity(16 + header_json.len() + payload_len + 32);
    out.extend_from_slice(CHECKPOINT_MAGIC);
    out.extend_from_slice(&CHECKPOINT_CONTAINER_VERSION.to_le_bytes());
    out.extend_from_slice(&header_len.to_le_bytes());
    out.extend_from_slice(&header_json);
    for (_, _, bytes) in &sections {
        out.extend_from_slice(bytes);
    }
    let trailer = Sha256::digest(&out);
    let trailer_hex = to_hex(&trailer);
    out.extend_from_slice(&trailer);
    let summary = CheckpointSummary {
        virtual_time,
        completed_turns: boundary.completed_turns.clone(),
        trigger,
        deferral_steps,
        bytes_written: out.len(),
        sha256: trailer_hex,
    };
    Ok((out, summary))
}

impl Machine {
    /// Writes a canonical checkpoint of this drained Machine to `writer`
    /// (ADR-0007 §§4, 5.4, 7).
    ///
    /// The Machine must be in [`Lifecycle::DrainComplete`] and satisfy every
    /// §4/§9 condition; validation and serialization complete before any byte
    /// is written, so a refused checkpoint writes no partial output.
    pub fn checkpoint<W: Write + ?Sized>(
        &self,
        writer: &mut W,
    ) -> Result<CheckpointSummary, MachineError> {
        let (bytes, summary) = capture_checkpoint(self, CheckpointTrigger::Explicit, 0).map_err(
            |error| match error {
                AttemptError::Deferred(reason) | AttemptError::Refused(reason) => {
                    MachineError::Checkpoint(reason)
                }
            },
        )?;
        writer.write_all(&bytes).map_err(|error| {
            MachineError::Checkpoint(format!("checkpoint write failed: {error}"))
        })?;
        Ok(summary)
    }

    /// Evaluates a fired §4.1 pending request at an inter-turn boundary:
    /// quiesces, drains, checks eligibility, writes the checkpoint, or resumes
    /// and reports a deterministic deferral.
    pub fn process_checkpoint_request<W: Write + ?Sized>(
        &self,
        request: &mut CheckpointRequest,
        writer: &mut W,
    ) -> Result<CheckpointProgress, MachineError> {
        if request.state() == CheckpointRequestState::Done {
            return Ok(CheckpointProgress::Completed);
        }
        if request.state() == CheckpointRequestState::Armed {
            let virtual_time = self.virtual_time()?;
            request.observe_virtual_time(virtual_time);
        }
        if request.state() != CheckpointRequestState::Fired {
            return Ok(CheckpointProgress::NotFired);
        }
        self.request_quiesce()?;
        let report = self.try_drain()?;
        // ADR-0007 §4 condition 3: events the drain returned were queued for
        // return at this boundary. Capture would consume them without saving
        // them, so the boundary is ineligible: hand them to the caller for
        // normal delivery and defer to the next boundary.
        if !report.events.is_empty() {
            self.resume()?;
            request.mark_deferred();
            return Ok(CheckpointProgress::Deferred {
                report,
                reason: "drain returned queued Platform events at boundary".into(),
            });
        }
        match capture_checkpoint(self, request.trigger().clone(), request.deferral_steps()) {
            Ok((bytes, summary)) => {
                writer.write_all(&bytes).map_err(|error| {
                    MachineError::Checkpoint(format!("checkpoint write failed: {error}"))
                })?;
                request.mark_done();
                Ok(CheckpointProgress::Taken { report, summary })
            }
            Err(AttemptError::Deferred(reason)) => {
                self.resume()?;
                request.mark_deferred();
                Ok(CheckpointProgress::Deferred { report, reason })
            }
            Err(AttemptError::Refused(reason)) => Err(MachineError::Checkpoint(reason)),
        }
    }
}

#[derive(Debug)]
struct RawSection<'a> {
    tag: String,
    schema_version: u32,
    payload: &'a [u8],
}

#[derive(Debug)]
struct HartRestore {
    hart_id: u32,
    core: SnapshotSection,
    extensions: Vec<(String, String, SnapshotSection)>,
    aia: Option<SnapshotSection>,
}

struct RestorePlan {
    config: MachineConfig,
    image: Arc<LoadImage>,
    platform: PlatformSnapshot,
    scheduler: SchedulerSnapshot,
    harts: Vec<HartRestore>,
}

fn checkpoint_error(message: impl Into<String>) -> MachineError {
    MachineError::Checkpoint(message.into())
}

fn parse_container<'a>(
    input: &'a [u8],
) -> Result<(CheckpointHeader, Vec<RawSection<'a>>), MachineError> {
    let prefix_len = CHECKPOINT_MAGIC.len() + 4 + 4;
    if input.len() < prefix_len + 32 {
        return Err(checkpoint_error(format!(
            "truncated checkpoint container ({} bytes)",
            input.len()
        )));
    }
    if &input[..CHECKPOINT_MAGIC.len()] != CHECKPOINT_MAGIC {
        return Err(checkpoint_error("invalid checkpoint container magic"));
    }
    let version = u32::from_le_bytes(
        input[CHECKPOINT_MAGIC.len()..CHECKPOINT_MAGIC.len() + 4]
            .try_into()
            .unwrap(),
    );
    if version != CHECKPOINT_CONTAINER_VERSION {
        return Err(checkpoint_error(format!(
            "unsupported checkpoint container version {version} (expected {CHECKPOINT_CONTAINER_VERSION})"
        )));
    }
    let header_len = u32::from_le_bytes(
        input[CHECKPOINT_MAGIC.len() + 4..prefix_len]
            .try_into()
            .unwrap(),
    ) as usize;
    let header_start = prefix_len;
    let header_end = header_start
        .checked_add(header_len)
        .ok_or_else(|| checkpoint_error("checkpoint header length overflow"))?;
    let data_end = input.len() - 32;
    if header_end > data_end {
        return Err(checkpoint_error("truncated checkpoint header"));
    }
    // Verify the container SHA-256 trailer over everything before it.
    let expected_trailer = &input[data_end..];
    let actual_trailer = Sha256::digest(&input[..data_end]);
    if expected_trailer != actual_trailer.as_slice() {
        return Err(checkpoint_error("checkpoint SHA-256 trailer mismatch"));
    }
    let header: CheckpointHeader = serde_json::from_slice(&input[header_start..header_end])
        .map_err(|error| checkpoint_error(format!("malformed checkpoint header: {error}")))?;
    if header.header_version != CHECKPOINT_HEADER_VERSION {
        return Err(checkpoint_error(format!(
            "unsupported checkpoint header version {} (expected {CHECKPOINT_HEADER_VERSION})",
            header.header_version
        )));
    }
    let mut cursor = header_end;
    let mut sections = Vec::with_capacity(header.sections.len());
    let mut seen = HashSet::new();
    for entry in &header.sections {
        if entry.tag.is_empty() {
            return Err(checkpoint_error("empty checkpoint section tag"));
        }
        if !seen.insert(entry.tag.clone()) {
            return Err(checkpoint_error(format!(
                "duplicate checkpoint section '{}'",
                entry.tag
            )));
        }
        let length = usize::try_from(entry.length)
            .map_err(|_| checkpoint_error(format!("section '{}' length overflow", entry.tag)))?;
        let end = cursor
            .checked_add(length)
            .ok_or_else(|| checkpoint_error(format!("section '{}' length overflow", entry.tag)))?;
        if end > data_end {
            return Err(checkpoint_error(format!(
                "truncated checkpoint section '{}'",
                entry.tag
            )));
        }
        let payload = &input[cursor..end];
        if sha256_hex(payload) != entry.sha256 {
            return Err(checkpoint_error(format!(
                "section '{}' SHA-256 mismatch",
                entry.tag
            )));
        }
        cursor = end;
        sections.push(RawSection {
            tag: entry.tag.clone(),
            schema_version: entry.schema_version,
            payload,
        });
    }
    if cursor != data_end {
        return Err(checkpoint_error(
            "checkpoint section table does not cover the payload length",
        ));
    }
    Ok((header, sections))
}

fn decode_board_payload(
    tag: &str,
    section: Option<&RawSection<'_>>,
    recorded_len: Option<u64>,
    recorded_sha: Option<&str>,
    expected_schema: u32,
) -> Result<Option<Arc<[u8]>>, MachineError> {
    match (section, recorded_len, recorded_sha) {
        (None, None, None) => Ok(None),
        (Some(section), Some(len), Some(sha)) => {
            if section.schema_version != expected_schema {
                return Err(checkpoint_error(format!(
                    "unsupported schema version {} for section '{tag}' (expected {expected_schema})",
                    section.schema_version
                )));
            }
            if section.payload.len() as u64 != len {
                return Err(checkpoint_error(format!(
                    "configuration conflict: section '{tag}' length {} does not match recorded length {len}",
                    section.payload.len()
                )));
            }
            if sha256_hex(section.payload) != sha {
                return Err(checkpoint_error(format!(
                    "configuration conflict: section '{tag}' digest does not match header"
                )));
            }
            Ok(Some(Arc::from(section.payload)))
        }
        _ => Err(checkpoint_error(format!(
            "configuration conflict: board payload metadata for '{tag}' does not match its section"
        ))),
    }
}

fn parse_restore_plan(
    header: &CheckpointHeader,
    sections: &[RawSection<'_>],
    hosts: &RestoreHosts,
) -> Result<RestorePlan, MachineError> {
    let rec = &header.effective_config;
    let mut by_tag: HashMap<&str, &RawSection<'_>> = HashMap::new();
    for section in sections {
        by_tag.insert(section.tag.as_str(), section);
    }
    let find = |tag: &str| -> Option<&RawSection<'_>> { by_tag.get(tag).copied() };

    if !rec.transport_native {
        return Err(checkpoint_error(
            "configuration conflict: TLM transport is not checkpointable",
        ));
    }
    if rec.dmi {
        return Err(checkpoint_error(
            "configuration conflict: DMI direct memory is not checkpointable",
        ));
    }
    if rec.quantum != 0 {
        return Err(checkpoint_error(
            "configuration conflict: non-zero quantum is not checkpointable",
        ));
    }
    if !rec.devices_none {
        return Err(checkpoint_error(
            "configuration conflict: device targets must be DeviceTargets::none()",
        ));
    }
    if rec.record_replay_active {
        return Err(checkpoint_error(
            "configuration conflict: record/replay mode is not checkpointable",
        ));
    }
    let platform = parse_platform(&rec.platform)
        .map_err(|error| checkpoint_error(format!("configuration conflict: {error}")))?;
    let isa = IsaProfile::parse(&rec.isa).ok_or_else(|| {
        checkpoint_error(format!(
            "configuration conflict: unknown ISA profile '{}'",
            rec.isa
        ))
    })?;
    let max_paging = parse_max_paging(&rec.max_paging_mode)
        .map_err(|error| checkpoint_error(format!("configuration conflict: {error}")))?;
    let pmp_entries = PmpEntries::from_count(rec.pmp_entries).map_err(|error| {
        checkpoint_error(format!(
            "configuration conflict: invalid PMP entries: {error}"
        ))
    })?;
    let (aia_mode, aia_geilen) = match &rec.aia {
        None => (AiaMode::None, 0u8),
        Some(record) => {
            let mode = AiaMode::parse(&record.mode).ok_or_else(|| {
                checkpoint_error(format!(
                    "configuration conflict: unknown AIA selection '{}'",
                    record.mode
                ))
            })?;
            if mode == AiaMode::None {
                return Err(checkpoint_error(
                    "configuration conflict: AIA entry must be omitted when AIA is off",
                ));
            }
            if record.geilen > crate::csr::AIA_MAX_GEILEN {
                return Err(checkpoint_error(format!(
                    "configuration conflict: GEILEN {} is outside 0..=7",
                    record.geilen
                )));
            }
            (mode, record.geilen)
        }
    };
    if rec.tick_period_fs == 0 {
        return Err(checkpoint_error(
            "configuration conflict: tick period must be non-zero",
        ));
    }
    let tick_period = TickPeriod::new(Femtoseconds::new(rec.tick_period_fs));
    if !tick_period.is_valid() {
        return Err(checkpoint_error(
            "configuration conflict: invalid tick period",
        ));
    }
    if rec.num_harts == 0 || rec.num_harts as usize > crate::memory::MAX_SMP_HARTS {
        return Err(checkpoint_error(format!(
            "configuration conflict: invalid num_harts {}",
            rec.num_harts
        )));
    }
    let smp_slice_turns = NonZeroU64::new(rec.smp_slice_turns).ok_or_else(|| {
        checkpoint_error("configuration conflict: smp_slice_turns must be non-zero")
    })?;
    let max_consecutive_idle_jumps =
        NonZeroU64::new(rec.max_consecutive_idle_jumps).ok_or_else(|| {
            checkpoint_error("configuration conflict: max_consecutive_idle_jumps must be non-zero")
        })?;
    let board_policy = parse_policy(&rec.board_secondary_hart_reset_policy)
        .map_err(|error| checkpoint_error(format!("configuration conflict: {error}")))?;
    let effective_policy = parse_policy(&rec.secondary_hart_reset_policy)
        .map_err(|error| checkpoint_error(format!("configuration conflict: {error}")))?;
    if rec.ram_base.checked_add(rec.ram_size).is_none() {
        return Err(checkpoint_error(
            "configuration conflict: RAM window overflows 64-bit address space",
        ));
    }
    let ram_size = usize::try_from(rec.ram_size)
        .map_err(|_| checkpoint_error("configuration conflict: RAM size exceeds host capacity"))?;
    if rec.image_and_blob_manifest_sha256.len() != 64
        || hex_to_bytes(&rec.image_and_blob_manifest_sha256).is_none()
        || header.image.manifest_sha256 != rec.image_and_blob_manifest_sha256
    {
        return Err(checkpoint_error(
            "configuration conflict: image manifest digest is malformed or inconsistent",
        ));
    }
    if isa != IsaProfile::Rva23S64 && (rec.svade || rec.svadu) {
        return Err(checkpoint_error(
            "configuration conflict: Svade/Svadu require rva23s64",
        ));
    }
    if platform == PlatformKind::Flat && rec.num_harts > 1 {
        return Err(checkpoint_error(
            "configuration conflict: Flat platform supports only one hart",
        ));
    }
    if platform == PlatformKind::Flat && rec.virtio_blk.is_some() {
        return Err(checkpoint_error(
            "configuration conflict: Flat platform has no VirtIO device",
        ));
    }

    // Board params and immutable payloads.
    let board_rom = decode_board_payload(
        BOARD_BOOT_ROM_SECTION_TAG,
        find(BOARD_BOOT_ROM_SECTION_TAG),
        rec.board_boot_rom_len,
        rec.board_boot_rom_sha256.as_deref(),
        BOARD_BOOT_ROM_SECTION_VERSION,
    )?;
    let board_flash = decode_board_payload(
        BOARD_BOOT_FLASH_SECTION_TAG,
        find(BOARD_BOOT_FLASH_SECTION_TAG),
        rec.board_boot_flash_len,
        rec.board_boot_flash_sha256.as_deref(),
        BOARD_BOOT_FLASH_SECTION_VERSION,
    )?;
    let mut board_devices = Vec::with_capacity(rec.board_devices.len());
    for device in &rec.board_devices {
        let dma_policy = parse_dma_policy(&device.dma_policy)
            .map_err(|error| checkpoint_error(format!("configuration conflict: {error}")))?;
        let mut irq_bindings = Vec::with_capacity(device.irq_bindings.len());
        for irq in &device.irq_bindings {
            irq_bindings.push(crate::platform::IrqBinding {
                local_irq_bit: irq.local_irq_bit,
                plic_source: irq.plic_source,
            });
        }
        board_devices.push(BuiltinBoardDeviceParams {
            name: device.name.clone(),
            base: device.base,
            size: device.size,
            dma_policy,
            irq_bindings,
        });
    }
    let board_params = BuiltinBoardParams {
        plic_num_sources: rec.board_plic_num_sources,
        secondary_hart_reset_policy: board_policy,
        has_explicit_reset_policy: rec.board_has_explicit_reset_policy,
        reset_vector: rec.board_reset_vector,
        fixed_ram_base: rec.board_fixed_ram_base,
        warm_reboot_on_syscon_reset: rec.board_warm_reboot_on_syscon_reset,
        boot_rom: board_rom.clone(),
        boot_flash: board_flash.clone(),
        boot_straps: rec.board_boot_straps,
        devices: board_devices,
    };
    let board = BoardDescriptor::from_builtin_parameters(&rec.board_id, &board_params)
        .map_err(|error| checkpoint_error(format!("configuration conflict: {error}")))?;
    if let Some(fixed) = board.fixed_ram_base() {
        if fixed != rec.ram_base {
            return Err(checkpoint_error(format!(
                "configuration conflict: recorded RAM base {:#x} does not match board fixed base {fixed:#x}",
                rec.ram_base
            )));
        }
    }
    if board.is_ruscv_ref_soc()
        && effective_policy != SecondaryHartResetPolicy::SecondaryParkedAtReset
    {
        return Err(checkpoint_error(
            "configuration conflict: ruscv-ref-soc requires SecondaryHartResetPolicy::SecondaryParkedAtReset",
        ));
    }
    if aia_mode != AiaMode::None {
        if platform != PlatformKind::Native || !rec.transport_native {
            return Err(checkpoint_error(
                "configuration conflict: AIA requires Transport::Native and PlatformKind::Native",
            ));
        }
        if !board.is_ruscv_virt() {
            return Err(checkpoint_error(
                "configuration conflict: AIA supports only the built-in ruscv-virt board",
            ));
        }
        if aia_geilen > 0 && aia_mode != AiaMode::AplicImsic {
            return Err(checkpoint_error(
                "configuration conflict: GEILEN > 0 requires AIA mode aplic-imsic",
            ));
        }
        if aia_geilen > 0 && !rec.hypervisor {
            return Err(checkpoint_error(
                "configuration conflict: GEILEN > 0 requires the H extension",
            ));
        }
    }

    // Device sections and expected built-in slot layout.
    let boot_rom_len = board_rom.as_ref().map_or(0, |bytes| bytes.len());
    let boot_flash_len = board_flash.as_ref().map_or(0, |bytes| bytes.len());
    let virtio_present = rec.virtio_blk.is_some();
    let mut device_entries: Vec<(u64, String, &RawSection<'_>)> = Vec::new();
    for section in sections {
        if let Some(rest) = section.tag.strip_prefix("device.") {
            let Some((base_hex, name)) = rest.split_once('.') else {
                return Err(checkpoint_error(format!(
                    "malformed device section tag '{}'",
                    section.tag
                )));
            };
            if base_hex.len() != 16
                || !base_hex
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                || name.is_empty()
            {
                return Err(checkpoint_error(format!(
                    "malformed device section tag '{}'",
                    section.tag
                )));
            }
            let base = u64::from_str_radix(base_hex, 16).map_err(|_| {
                checkpoint_error(format!("malformed device section tag '{}'", section.tag))
            })?;
            if platform == PlatformKind::Flat {
                return Err(checkpoint_error(format!(
                    "configuration conflict: Flat platform has unexpected device section '{}'",
                    section.tag
                )));
            }
            device_entries.push((base, name.to_string(), section));
        }
    }
    device_entries.sort_by_key(|(base, _, _)| *base);
    let expected_slots = if platform == PlatformKind::Flat {
        Vec::new()
    } else {
        expected_builtin_device_slots(&rec.board_id, virtio_present)
            .map_err(|error| checkpoint_error(format!("configuration conflict: {error}")))?
    };
    if device_entries.len() != expected_slots.len() {
        return Err(checkpoint_error(format!(
            "configuration conflict: checkpoint has {} device sections but built-in board expects {}",
            device_entries.len(),
            expected_slots.len()
        )));
    }
    let mut virtio_snapshot: Option<crate::peripherals::virtio_blk::VirtioBlkSnapshot> = None;
    let mut plic_gateway_levels: Option<u64> = None;
    for ((base, name, section), (expected_base, expected_name)) in
        device_entries.iter().zip(expected_slots.iter())
    {
        if base != expected_base || name != expected_name {
            return Err(checkpoint_error(format!(
                "configuration conflict: device section {name}@{base:#x} does not match expected {expected_name}@{expected_base:#x}"
            )));
        }
        let is_ref_device = matches!(
            name.as_str(),
            "boot-rom" | "boot-flash" | "crg-syscon" | "ref-dma-accel"
        );
        if is_ref_device {
            validate_ref_soc_device_snapshot(
                name,
                section.schema_version,
                section.payload,
                rec.num_harts,
                board
                    .reset_vector()
                    .unwrap_or(crate::platform::REF_SOC_BOOT_ROM_BASE),
                boot_rom_len,
                boot_flash_len,
            )
            .map_err(|error| {
                checkpoint_error(format!(
                    "configuration conflict in section '{}': {error}",
                    section.tag
                ))
            })?;
        } else {
            validate_virt_device_snapshot(name, section.schema_version, section.payload).map_err(
                |error| {
                    checkpoint_error(format!(
                        "configuration conflict in section '{}': {error}",
                        section.tag
                    ))
                },
            )?;
        }
        if name == "plic-gateway" {
            let mut reader = SnapshotReader::new(section.payload);
            let version = reader
                .read_u32()
                .map_err(|error| checkpoint_error(format!("configuration conflict: {error}")))?;
            if version != 1 {
                return Err(checkpoint_error(format!(
                    "unsupported schema version {version} for section '{}' (expected 1)",
                    section.tag
                )));
            }
            let levels = reader
                .read_u64()
                .map_err(|error| checkpoint_error(format!("configuration conflict: {error}")))?;
            reader
                .finish()
                .map_err(|error| checkpoint_error(format!("configuration conflict: {error}")))?;
            plic_gateway_levels = Some(levels);
        }
        if name == "virtio-blk" {
            let virtio_record = rec.virtio_blk.as_ref().ok_or_else(|| {
                checkpoint_error("configuration conflict: unexpected VirtIO device section")
            })?;
            if section.schema_version
                != crate::peripherals::virtio_blk::VIRTIO_BLK_SNAPSHOT_SCHEMA_VERSION
            {
                return Err(checkpoint_error(format!(
                    "unsupported schema version {} for section '{}' (expected {})",
                    section.schema_version,
                    section.tag,
                    crate::peripherals::virtio_blk::VIRTIO_BLK_SNAPSHOT_SCHEMA_VERSION
                )));
            }
            let snapshot =
                crate::peripherals::virtio_blk::VirtioBlkSnapshot::decode(section.payload)
                    .map_err(|error| {
                        checkpoint_error(format!(
                            "configuration conflict in section '{}': {error}",
                            section.tag
                        ))
                    })?;
            if snapshot.read_only() != virtio_record.read_only
                || snapshot.capacity_sectors() != virtio_record.capacity_sectors
            {
                return Err(checkpoint_error(format!(
                    "configuration conflict: section '{}' disagrees with VirtIO record",
                    section.tag
                )));
            }
            virtio_snapshot = Some(snapshot);
        }
    }
    if virtio_present && virtio_snapshot.is_none() {
        return Err(checkpoint_error(
            "configuration conflict: VirtIO record present without device section",
        ));
    }

    // Extension records, reconstruction, and registry/capability cross-check.
    let mut extension_kinds = Vec::with_capacity(rec.extensions.len());
    let mut caller_extensions: Vec<Arc<dyn IsaExtension>> = Vec::new();
    let mut seen_extensions = HashSet::new();
    let mut rvv_found: Option<(u32, bool, bool)> = None;
    for record in &rec.extensions {
        if record.origin != "builtin" && record.origin != "caller" {
            return Err(checkpoint_error(format!(
                "configuration conflict: invalid extension origin '{}'",
                record.origin
            )));
        }
        if !seen_extensions.insert((record.name.clone(), record.version.clone())) {
            return Err(checkpoint_error(format!(
                "configuration conflict: duplicate extension '{}@{}'",
                record.name, record.version
            )));
        }
        let kind = InTreeExtensionKind::from_record(
            &record.name,
            &record.version,
            &record.capability_fingerprint,
        )
        .map_err(|error| checkpoint_error(format!("configuration conflict: {error}")))?;
        if let InTreeExtensionKind::Rvv { vlen, features } = &kind {
            if rvv_found.is_some() {
                return Err(checkpoint_error(
                    "configuration conflict: multiple RVV extension records",
                ));
            }
            rvv_found = Some((*vlen, features.zvbb, features.zvfhmin));
        }
        let instantiated = kind
            .instantiate()
            .map_err(|error| checkpoint_error(format!("configuration conflict: {error}")))?;
        let id = &instantiated.descriptor().id;
        if id.name != record.name || id.version != record.version {
            return Err(checkpoint_error(
                "configuration conflict: extension constructor identity mismatch",
            ));
        }
        if record.origin == "caller" {
            caller_extensions.push(instantiated);
        }
        extension_kinds.push(kind);
    }
    match rvv_found {
        Some((vlen, zvbb, zvfhmin)) => {
            if !rec.rvv_enabled
                || rec.rvv_vlen != Some(vlen)
                || rec.rvv_zvbb != zvbb
                || rec.rvv_zvfhmin != zvfhmin
            {
                return Err(checkpoint_error(
                    "configuration conflict: RVV capability record disagrees with extension list",
                ));
            }
        }
        None => {
            if rec.rvv_enabled || rec.rvv_vlen.is_some() || rec.rvv_zvbb || rec.rvv_zvfhmin {
                return Err(checkpoint_error(
                    "configuration conflict: RVV capability record present without RVV extension",
                ));
            }
        }
    }
    let route = if rec.allow_unbounded_native_extensions {
        crate::ext::CompositionRoute::UnboundedNative
    } else {
        crate::ext::CompositionRoute::Bounded
    };
    let built_registry = if caller_extensions.is_empty() && isa.builtin_extensions().is_empty() {
        None
    } else {
        Some(
            crate::ext::ExtensionRegistry::build_with_all_capabilities(
                isa,
                max_paging,
                rec.svinval,
                rec.ssstateen,
                rec.sscofpmf,
                rec.hypervisor,
                route,
                caller_extensions.clone(),
            )
            .map_err(|error| {
                checkpoint_error(format!(
                    "configuration conflict: extension composition failed: {error}"
                ))
            })?,
        )
    };
    match &built_registry {
        None => {
            if !rec.extensions.is_empty() {
                return Err(checkpoint_error(
                    "configuration conflict: extension records present without a registry",
                ));
            }
        }
        Some(registry) => {
            if registry.extensions().len() != rec.extensions.len() {
                return Err(checkpoint_error(
                    "configuration conflict: installed extension count disagrees with record",
                ));
            }
            for (index, record) in rec.extensions.iter().enumerate() {
                let ext = &registry.extensions()[index];
                let id = &ext.descriptor().id;
                if id.name != record.name || id.version != record.version {
                    return Err(checkpoint_error(format!(
                        "configuration conflict: extension {}@{index} is '{}@{}' but record says '{}@{}'",
                        index, id.name, id.version, record.name, record.version
                    )));
                }
                let kind = InTreeExtensionKind::identify(ext.as_ref()).ok_or_else(|| {
                    checkpoint_error(format!(
                        "configuration conflict: extension '{}@{}' is not in-tree",
                        id.name, id.version
                    ))
                })?;
                if kind.fingerprint() != record.capability_fingerprint {
                    return Err(checkpoint_error(format!(
                        "configuration conflict: extension '{}@{}' fingerprint mismatch",
                        id.name, id.version
                    )));
                }
                let expected_origin = if index < registry.builtin_count() {
                    "builtin"
                } else {
                    "caller"
                };
                if record.origin != expected_origin {
                    return Err(checkpoint_error(format!(
                        "configuration conflict: extension '{}@{}' origin mismatch",
                        id.name, id.version
                    )));
                }
            }
        }
    }

    // Exact canonical section sequence (ADR-0007 §7.2): the same order
    // `capture_checkpoint` emits. Unknown tags, missing tags, and reordered
    // sections all fail closed, so `checkpoint(restore(C))` stays canonical.
    let mut expected_order: Vec<String> = vec![RAM_SECTION_TAG.into(), LR_WATCH_SECTION_TAG.into()];
    match platform {
        PlatformKind::Native => {
            expected_order.push(CLINT_SECTION_TAG.into());
            if aia_mode == AiaMode::None {
                expected_order.push(PLIC_SECTION_TAG.into());
            } else {
                expected_order.push(APLIC_SECTION_TAG.into());
            }
            expected_order.push(HTIF_SECTION_TAG.into());
            for (base, name, _) in &device_entries {
                expected_order.push(format!("device.{base:016x}.{name}"));
            }
        }
        PlatformKind::Flat => {
            expected_order.push(FLAT_SECTION_TAG.into());
        }
    }
    if board_rom.is_some() {
        expected_order.push(BOARD_BOOT_ROM_SECTION_TAG.into());
    }
    if board_flash.is_some() {
        expected_order.push(BOARD_BOOT_FLASH_SECTION_TAG.into());
    }
    expected_order.push(SCHEDULER_SECTION_TAG.into());
    for hart_id in 0..rec.num_harts {
        expected_order.push(format!("core.{hart_id}"));
        for record in &rec.extensions {
            expected_order.push(format!(
                "extension.{hart_id}.{}@{}",
                record.name, record.version
            ));
        }
        if aia_mode != AiaMode::None {
            expected_order.push(format!("aia.{hart_id}"));
        }
    }
    let expected_tags: HashSet<&str> = expected_order.iter().map(String::as_str).collect();
    for section in sections {
        if !expected_tags.contains(section.tag.as_str()) {
            return Err(checkpoint_error(format!(
                "unknown checkpoint section '{}'",
                section.tag
            )));
        }
    }
    for tag in &expected_order {
        if !by_tag.contains_key(tag.as_str()) {
            return Err(checkpoint_error(format!(
                "missing checkpoint section '{tag}'"
            )));
        }
    }
    if sections
        .iter()
        .map(|section| section.tag.as_str())
        .ne(expected_order.iter().map(String::as_str))
    {
        return Err(checkpoint_error("non-canonical checkpoint section order"));
    }
    let scheduler_section = find(SCHEDULER_SECTION_TAG).expect("checked present");
    if scheduler_section.schema_version != MACHINE_SCHEDULER_SCHEMA_VERSION {
        return Err(checkpoint_error(format!(
            "unsupported schema version {} for section '{SCHEDULER_SECTION_TAG}' (expected {MACHINE_SCHEDULER_SCHEMA_VERSION})",
            scheduler_section.schema_version
        )));
    }
    let scheduler = SchedulerSnapshot::decode(scheduler_section.payload).map_err(|error| {
        checkpoint_error(format!(
            "configuration conflict in section '{SCHEDULER_SECTION_TAG}': {error}"
        ))
    })?;
    if scheduler.harts.len() != rec.num_harts as usize
        || scheduler.active_hart_cursor >= rec.num_harts
    {
        return Err(checkpoint_error(
            "configuration conflict: scheduler snapshot hart layout disagrees with header",
        ));
    }
    let mut harts = Vec::with_capacity(rec.num_harts as usize);
    for hart_id in 0..rec.num_harts {
        let core_tag = format!("core.{hart_id}");
        let core_section = find(&core_tag).expect("checked present");
        validate_core_snapshot_bytes(core_section.schema_version, core_section.payload, hart_id)
            .map_err(|error| {
                checkpoint_error(format!(
                    "configuration conflict in section '{core_tag}': {error}"
                ))
            })?;
        let mut extension_sections = Vec::with_capacity(rec.extensions.len());
        for (index, record) in rec.extensions.iter().enumerate() {
            let tag = format!("extension.{hart_id}.{}@{}", record.name, record.version);
            let section = find(&tag).expect("checked present");
            if section.schema_version != record.schema_version {
                return Err(checkpoint_error(format!(
                    "unsupported schema version {} for section '{tag}' (expected {})",
                    section.schema_version, record.schema_version
                )));
            }
            let ext = extension_kinds[index]
                .instantiate()
                .map_err(|error| checkpoint_error(format!("configuration conflict: {error}")))?;
            let mut fresh_state = ext.init_state();
            fresh_state
                .restore_state(section.schema_version, section.payload)
                .map_err(|error| {
                    checkpoint_error(format!(
                        "configuration conflict in section '{tag}': {error}"
                    ))
                })?;
            extension_sections.push((
                record.name.clone(),
                record.version.clone(),
                SnapshotSection::new(section.schema_version, section.payload.to_vec()),
            ));
        }
        let aia_section = if aia_mode != AiaMode::None {
            let tag = format!("aia.{hart_id}");
            let section = find(&tag).expect("checked present");
            crate::core::RiscvCore::validate_aia_section_bytes(
                section.schema_version,
                section.payload,
                aia_mode,
                aia_geilen,
            )
            .map_err(|error| {
                checkpoint_error(format!(
                    "configuration conflict in section '{tag}': {error}"
                ))
            })?;
            Some(SnapshotSection::new(
                section.schema_version,
                section.payload.to_vec(),
            ))
        } else {
            None
        };
        harts.push(HartRestore {
            hart_id,
            core: SnapshotSection::new(core_section.schema_version, core_section.payload.to_vec()),
            extensions: extension_sections,
            aia: aia_section,
        });
    }
    // Platform sections (validated before decoding/allocating RAM bytes).
    let lr_section = find(LR_WATCH_SECTION_TAG).expect("checked present");
    if lr_section.schema_version != LR_WATCH_SNAPSHOT_SCHEMA_VERSION {
        return Err(checkpoint_error(format!(
            "unsupported schema version {} for section '{LR_WATCH_SECTION_TAG}' (expected {LR_WATCH_SNAPSHOT_SCHEMA_VERSION})",
            lr_section.schema_version
        )));
    }
    let lr_watch = LrWatchSnapshot::decode(lr_section.payload).map_err(|error| {
        checkpoint_error(format!(
            "configuration conflict in section '{LR_WATCH_SECTION_TAG}': {error}"
        ))
    })?;
    lr_watch.validate_ram_bounds(ram_size).map_err(|error| {
        checkpoint_error(format!(
            "configuration conflict in section '{LR_WATCH_SECTION_TAG}': {error}"
        ))
    })?;
    let (flat_mtime, bus) = match platform {
        PlatformKind::Flat => {
            let section = find(FLAT_SECTION_TAG).expect("checked present");
            if section.schema_version != PLATFORM_FLAT_SECTION_VERSION {
                return Err(checkpoint_error(format!(
                    "unsupported schema version {} for section '{FLAT_SECTION_TAG}' (expected {PLATFORM_FLAT_SECTION_VERSION})",
                    section.schema_version
                )));
            }
            let mut r = SnapshotReader::new(section.payload);
            let version = r.read_u32().map_err(|error| {
                checkpoint_error(format!(
                    "configuration conflict in section '{FLAT_SECTION_TAG}': {error}"
                ))
            })?;
            if version != PLATFORM_FLAT_SECTION_VERSION {
                return Err(checkpoint_error(format!(
                    "unsupported schema version {version} for section '{FLAT_SECTION_TAG}' (expected {PLATFORM_FLAT_SECTION_VERSION})"
                )));
            }
            let mtime = r.read_u64().map_err(|error| {
                checkpoint_error(format!(
                    "configuration conflict in section '{FLAT_SECTION_TAG}': {error}"
                ))
            })?;
            r.finish().map_err(|error| {
                checkpoint_error(format!(
                    "configuration conflict in section '{FLAT_SECTION_TAG}': {error}"
                ))
            })?;
            (Some(mtime), None)
        }
        PlatformKind::Native => {
            let clint_section = find(CLINT_SECTION_TAG).expect("checked present");
            let (clint, virtual_time_bias) = SystemBusSnapshot::decode_clint_section(
                clint_section.schema_version,
                clint_section.payload,
            )
            .map_err(|error| {
                checkpoint_error(format!(
                    "configuration conflict in section '{CLINT_SECTION_TAG}': {error}"
                ))
            })?;
            if clint.mtimecmp.len() != rec.num_harts as usize
                || clint.msip.len() != rec.num_harts as usize
                || clint.timer_interrupt_pending.len() != rec.num_harts as usize
                || clint.software_interrupt_pending.len() != rec.num_harts as usize
            {
                return Err(checkpoint_error(
                    "configuration conflict: CLINT snapshot hart count disagrees with header",
                ));
            }
            let (interrupts, source_levels) = if aia_mode == AiaMode::None {
                let plic_section = find(PLIC_SECTION_TAG).expect("checked present");
                let (plic, source_levels) = SystemBusSnapshot::decode_plic_section(
                    plic_section.schema_version,
                    plic_section.payload,
                )
                .map_err(|error| {
                    checkpoint_error(format!(
                        "configuration conflict in section '{PLIC_SECTION_TAG}': {error}"
                    ))
                })?;
                if plic.num_sources != rec.board_plic_num_sources
                    || plic.num_contexts != rec.num_harts.saturating_mul(2)
                {
                    return Err(checkpoint_error(
                        "configuration conflict: PLIC snapshot shape disagrees with header",
                    ));
                }
                (
                    InterruptControllerSnapshot::Plic {
                        plic,
                        source_levels,
                    },
                    source_levels,
                )
            } else {
                let aplic_section = find(APLIC_SECTION_TAG).expect("checked present");
                let (aplic, source_levels) = SystemBusSnapshot::decode_aplic_section(
                    aplic_section.schema_version,
                    aplic_section.payload,
                )
                .map_err(|error| {
                    checkpoint_error(format!(
                        "configuration conflict in section '{APLIC_SECTION_TAG}': {error}"
                    ))
                })?;
                let expected_mode = if aia_mode == AiaMode::Aplic {
                    AplicDeliveryMode::Direct
                } else {
                    AplicDeliveryMode::Msi
                };
                if aplic.mode != expected_mode
                    || aplic.num_harts != rec.num_harts
                    || aplic.has_hypervisor != rec.hypervisor
                {
                    return Err(checkpoint_error(
                        "configuration conflict: APLIC snapshot shape disagrees with header",
                    ));
                }
                (
                    InterruptControllerSnapshot::Aplic {
                        aplic: Box::new(aplic),
                        source_levels,
                    },
                    source_levels,
                )
            };
            if let Some(levels) = plic_gateway_levels {
                if levels != source_levels {
                    return Err(checkpoint_error(
                        "configuration conflict: source-gateway section disagrees with interrupt controller source levels",
                    ));
                }
            }
            let htif_section = find(HTIF_SECTION_TAG).expect("checked present");
            let htif_committed_writes = SystemBusSnapshot::decode_htif_section(
                htif_section.schema_version,
                htif_section.payload,
            )
            .map_err(|error| {
                checkpoint_error(format!(
                    "configuration conflict in section '{HTIF_SECTION_TAG}': {error}"
                ))
            })?;
            let device_slots = device_entries
                .iter()
                .map(|(base, name, section)| DeviceSlotSnapshot {
                    base: *base,
                    name: name.clone(),
                    section: SnapshotSection::new(section.schema_version, section.payload.to_vec()),
                })
                .collect();
            (
                None,
                Some(SystemBusSnapshot {
                    clint,
                    virtual_time_bias,
                    interrupts,
                    htif_committed_writes,
                    device_slots,
                }),
            )
        }
    };
    // Image metadata and synthetic LoadImage.
    let image_memory_size = usize::try_from(header.image.memory_size)
        .map_err(|_| checkpoint_error("configuration conflict: image memory size exceeds usize"))?;
    if image_memory_size > ram_size {
        return Err(checkpoint_error(
            "configuration conflict: RAM size is smaller than recorded image span",
        ));
    }
    let image_end = header
        .image
        .base_addr
        .checked_add(header.image.memory_size)
        .ok_or_else(|| {
            checkpoint_error("configuration conflict: image span overflows 64-bit address space")
        })?;
    if board.fixed_ram_base().is_none() && header.image.base_addr != rec.ram_base {
        return Err(checkpoint_error(
            "configuration conflict: image base disagrees with recorded RAM base",
        ));
    }
    if board.fixed_ram_base().is_some()
        && (header.image.base_addr < rec.ram_base || image_end > rec.ram_base + rec.ram_size)
    {
        return Err(checkpoint_error(
            "configuration conflict: image span lies outside fixed RAM window",
        ));
    }
    let signature = header.image.signature.as_ref().map(|sig| SignatureInfo {
        vaddr: sig.vaddr,
        size: sig.size,
        file_offset: sig.file_offset,
    });
    let manifest_bytes: [u8; 32] = hex_to_bytes(&rec.image_and_blob_manifest_sha256)
        .ok_or_else(|| checkpoint_error("configuration conflict: malformed manifest digest"))?
        .try_into()
        .map_err(|_| checkpoint_error("configuration conflict: malformed manifest digest"))?;
    let image = Arc::new(LoadImage::from_checkpoint_metadata(
        header.image.entry_point,
        header.image.base_addr,
        image_memory_size,
        signature.clone(),
        header.image.tohost,
        header.image.fromhost,
        Some(manifest_bytes),
    ));
    let expected_reset_pc = board.reset_vector().unwrap_or(header.image.entry_point);
    if expected_reset_pc != rec.reset_pc {
        return Err(checkpoint_error(
            "configuration conflict: recorded reset vector disagrees with board/image metadata",
        ));
    }
    let placement =
        crate::image::ImagePlacement::new(rec.ram_base, ram_size, header.image.tohost, signature);
    let form = match platform {
        PlatformKind::Native => crate::image::AddressForm::Bus,
        PlatformKind::Flat => placement.address_form(),
    };
    let declared = placement
        .tohost(form)
        .map_err(|error| checkpoint_error(format!("configuration conflict: {error}")))?;
    if platform == PlatformKind::Flat {
        if declared.is_some_and(|offset| !offset.is_multiple_of(8)) {
            return Err(checkpoint_error(
                "configuration conflict: Flat tohost is not eight-byte aligned",
            ));
        }
        if let Some(declared) = declared {
            if declared != rec.selected_tohost {
                return Err(checkpoint_error(
                    "configuration conflict: Flat tohost resolution disagrees with recorded address",
                ));
            }
        }
    }
    if rec.selected_fromhost.is_none() && header.image.fromhost.is_some() {
        return Err(checkpoint_error(
            "configuration conflict: fromhost metadata present without recorded address",
        ));
    }
    if rec.selected_fromhost.is_some() && header.image.fromhost.is_some() {
        // The override may intentionally differ from ELF metadata; both are
        // recorded and reapplied verbatim.
    }
    let mut config = MachineConfig::new(platform);
    config.isa = isa;
    config.transport = Transport::Native;
    config.dmi = false;
    config.quantum = 0;
    config.devices = DeviceTargets::none();
    config.tick_period = tick_period;
    config.verbose = rec.verbose;
    config.tohost_override = Some(rec.selected_tohost);
    config.fromhost_override = rec.selected_fromhost;
    config.ram_size_override = Some(ram_size);
    config.boot_blobs = Vec::new();
    config.boot_regs = rec.boot_regs.map(|[a0, a1]| BootRegs { a0, a1 });
    config.boot_a2 = rec.boot_a2;
    config.virtio_blk = virtio_snapshot.map(|snapshot| crate::machine::VirtioBlkConfig {
        backend: crate::machine::VirtioBlkBackend::Memory(snapshot.disk_bytes().to_vec()),
        read_only: snapshot.read_only(),
    });
    config.extensions = caller_extensions;
    config.allow_unbounded_native_extensions = rec.allow_unbounded_native_extensions;
    config.max_paging_mode = Some(max_paging);
    config.pmp_entries = Some(pmp_entries);
    config.pointer_masking = Some(rec.pointer_masking);
    config.svinval = Some(rec.svinval);
    config.svnapot = Some(rec.svnapot);
    config.svade = Some(rec.svade);
    config.svadu = Some(rec.svadu);
    config.ssstateen = Some(rec.ssstateen);
    config.sscofpmf = Some(rec.sscofpmf);
    config.hypervisor = Some(rec.hypervisor);
    config.aia = aia_mode;
    config.geilen = aia_geilen;
    config.board = board;
    config.max_consecutive_idle_jumps = max_consecutive_idle_jumps;
    config.mmio_trace = hosts.mmio_trace.clone();
    config.warn_mmio = hosts.warn_mmio;
    config.num_harts = rec.num_harts;
    config.smp_slice_turns = smp_slice_turns;
    config.uart_output = hosts.uart_output.clone();
    config.htif_write = hosts.htif_write.clone();
    config.secondary_hart_reset_policy = effective_policy;
    config.record_inputs = None;
    config.record_forbidden_inputs = Vec::new();
    config.replay_inputs = None;

    // Only after every container, configuration, board, device, core,
    // extension, scheduler, platform and image check has succeeded do we
    // allocate the guest RAM byte image.
    let ram_section = find(RAM_SECTION_TAG).expect("checked present");
    if ram_section.schema_version != RAM_SNAPSHOT_SCHEMA_VERSION {
        return Err(checkpoint_error(format!(
            "unsupported schema version {} for section '{RAM_SECTION_TAG}' (expected {RAM_SNAPSHOT_SCHEMA_VERSION})",
            ram_section.schema_version
        )));
    }
    let ram = decode_zero_elided_pages(ram_section.payload, SNAPSHOT_PAGE_SIZE, ram_size).map_err(
        |error| {
            checkpoint_error(format!(
                "configuration conflict in section '{RAM_SECTION_TAG}': {error}"
            ))
        },
    )?;

    let platform_snapshot = PlatformSnapshot {
        ram,
        lr_watch,
        flat_mtime,
        bus,
    };
    Ok(RestorePlan {
        config,
        image,
        platform: platform_snapshot,
        scheduler,
        harts,
    })
}

impl Machine {
    /// Constructs a fresh Machine from a canonical checkpoint reader and
    /// caller-supplied host bindings (ADR-0007 §§5.4, 6).
    ///
    /// The complete container, configuration record, and every section are
    /// validated before guest RAM is allocated.  The returned Machine is in
    /// [`Lifecycle::DrainComplete`] with a fresh admission generation.
    pub fn restore<R: Read>(mut reader: R, hosts: RestoreHosts) -> Result<Machine, MachineError> {
        let mut bytes = Vec::new();
        reader
            .read_to_end(&mut bytes)
            .map_err(|error| checkpoint_error(format!("checkpoint read failed: {error}")))?;
        let (header, sections) = parse_container(&bytes)?;
        let plan = parse_restore_plan(&header, &sections, &hosts)?;
        let machine = Machine::new(plan.config);
        let mut admission = lock(&machine.inner.gate)?;
        let mut installed =
            Installed::build_with_reset(&machine.inner.config, plan.image, ResetKind::Por)
                .map_err(|error| {
                    checkpoint_error(format!("restore construction failed: {error}"))
                })?;
        installed
            .platform
            .restore_state(&plan.platform)
            .map_err(|error| {
                checkpoint_error(format!("restore platform snapshot failed: {error}"))
            })?;
        for hart in &plan.harts {
            let slot = installed
                .harts
                .get_mut(hart.hart_id as usize)
                .ok_or_else(|| checkpoint_error("restore hart index out of range"))?;
            slot.core
                .restore_core(hart.core.schema_version, &hart.core.bytes, &hart.extensions)
                .map_err(|error| {
                    checkpoint_error(format!(
                        "restore hart {} core snapshot failed: {error}",
                        hart.hart_id
                    ))
                })?;
            if let Some(aia) = &hart.aia {
                slot.core
                    .restore_aia_section(aia.schema_version, &aia.bytes)
                    .map_err(|error| {
                        checkpoint_error(format!(
                            "restore hart {} AIA snapshot failed: {error}",
                            hart.hart_id
                        ))
                    })?;
            }
        }
        installed
            .restore_scheduler(&plan.scheduler)
            .map_err(|error| {
                checkpoint_error(format!("restore scheduler snapshot failed: {error}"))
            })?;
        machine.publish(&mut admission, installed, false)?;
        drop(admission);
        Ok(machine)
    }
}

impl Machine {
    /// Per-hart scheduler counters and lifecycle states (read-only inspection).
    pub fn hart_counters(&self) -> Result<Vec<HartCounters>, MachineError> {
        let _admission = lock(&self.inner.gate)?;
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        Ok(installed
            .harts
            .iter()
            .map(|slot| HartCounters {
                hart_id: slot.core.hart_id(),
                lifecycle: slot.lifecycle,
                completed_turns: slot.completed_turns,
                retired_instructions: slot.retired_instructions,
            })
            .collect())
    }

    /// Canonical SHA-256 digest of the architectural/platform snapshot sections
    /// (the same snapshot types used by checkpointing, excluding header
    /// metadata such as source generation, trigger and deferral count).
    pub fn architectural_digest(&self) -> Result<String, MachineError> {
        let (bytes, _) = capture_checkpoint(self, CheckpointTrigger::Explicit, 0).map_err(
            |error| match error {
                AttemptError::Deferred(reason) | AttemptError::Refused(reason) => {
                    MachineError::Checkpoint(reason)
                }
            },
        )?;
        if bytes.len() < 20 + 32 {
            return Err(checkpoint_error("internal checkpoint sizing error"));
        }
        let header_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
        let header: serde_json::Value = serde_json::from_slice(&bytes[16..16 + header_len])
            .map_err(|error| checkpoint_error(format!("header parse failed: {error}")))?;
        let mut cursor = 16 + header_len;
        let sections = header
            .get("sections")
            .and_then(|value| value.as_array())
            .ok_or_else(|| checkpoint_error("header missing sections"))?;
        let mut hasher = Sha256::new();
        for section in sections {
            let tag = section
                .get("tag")
                .and_then(|value| value.as_str())
                .ok_or_else(|| checkpoint_error("section table missing tag"))?;
            let schema = section
                .get("schema_version")
                .and_then(|value| value.as_u64())
                .ok_or_else(|| checkpoint_error("section table missing schema_version"))?
                as u32;
            let length = section
                .get("length")
                .and_then(|value| value.as_u64())
                .ok_or_else(|| checkpoint_error("section table missing length"))?
                as usize;
            let payload = bytes
                .get(cursor..cursor.saturating_add(length))
                .ok_or_else(|| checkpoint_error("section payload out of bounds"))?;
            cursor += length;
            hasher.update(&(tag.len() as u64).to_le_bytes());
            hasher.update(tag.as_bytes());
            hasher.update(&schema.to_le_bytes());
            hasher.update(&(payload.len() as u64).to_le_bytes());
            hasher.update(payload);
        }
        Ok(to_hex(&hasher.finalize()))
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
