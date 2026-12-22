//! Existing Platform configurations and placement, without run-stop policy.
use super::inbound::InboundPort;
use super::{MachineConfig, MachineError, PlatformKind};
use crate::blocking::{
    acknowledge_transport_reset, BlockingDeviceTarget, DevicePath, InTreeHtif, InTreeUart,
    Transport,
};
use crate::core::{SharedDataAccess, SharedPhysicalAccess};
use crate::elf::LoadImage;
use crate::image::{AddressForm, ImagePlacement};
use crate::memory::{MemoryInterface, SimpleMemory};
use crate::peripherals::uart16550::{Uart16550, UartInspection};
use crate::physical::{NativeRamBackend, PhysicalBackendError, ValidatedPhysicalAccess};
pub use crate::platform::PlatformEvent;
use crate::platform::{
    HartSystemBusBackend, InboundSystemBusBackend, PresentedInterruptLines, ResetKind,
    SecondaryHartResetPolicy, SysconAction, SystemBus, SystemBusConfig, SYSTEM_BUS_HTIF_BASE,
    SYSTEM_BUS_UART_BASE,
};
use crate::ram::RamSlot;
use std::sync::{Arc, Mutex};

mod snapshot;
pub(crate) use snapshot::PlatformSnapshot;

pub(super) type SharedMemory = Arc<Mutex<dyn MemoryInterface + Send + Sync>>;

pub(super) struct Platform {
    /// The single selectable guest-RAM slot.  Every RAM user in this Platform
    /// reaches memory through this object.
    pub ram: RamSlot,
    pub typed: SharedMemory,
    #[cfg_attr(not(test), allow(dead_code))]
    pub fetch: SharedPhysicalAccess,
    #[cfg_attr(not(test), allow(dead_code))]
    pub data: SharedDataAccess,
    /// Per-hart fetch ports tagged with `initiator_hart = Some(h)` (`0..num_harts`).
    pub hart_fetch: Vec<SharedPhysicalAccess>,
    /// Per-hart data ports tagged with `initiator_hart = Some(h)` (`0..num_harts`).
    pub hart_data: Vec<SharedDataAccess>,
    /// The DM's inbound physical port (ADR-0002 §9). A separate validated
    /// view over the same RAM/device backend as `data`, never the Hart's own
    /// port: no translation, PMP, trap or atomic envelope.
    pub inbound: InboundPort,
    pub form: AddressForm,
    pub placement: ImagePlacement,
    /// Effective guest-RAM base address (`board.fixed_ram_base()` or `image.base_addr()`).
    ram_base: u64,
    /// Allocated guest-RAM backing size (`>= image.memory_size()`).
    ram_size: usize,
    pub selected_tohost: u64,
    pub ram_tohost_offset: Option<u64>,
    pub ram_fromhost_offset: Option<u64>,
    /// The in-tree UART register file, or `None` when a host target serves the
    /// window or the Platform is flat (device D5).
    uart: Option<Arc<Mutex<Uart16550>>>,
    /// device D5/D6: the host target serving the UART window, if any.  A
    /// host-served window has no Rust register state to inspect, and
    /// `receive_uart` injects through the target instead.
    host_uart: Option<Arc<dyn BlockingDeviceTarget>>,
    events: Arc<Mutex<Vec<PlatformEvent>>>,
    /// Native CLINT. Flat has no device window.
    bus: Option<Arc<Mutex<SystemBus>>>,
    /// Flat `mtime`. Native time lives in the CLINT.
    flat_mtime: u64,
    /// Configured Platform tick period for transport delay conversion.
    tick_period: crate::blocking::TickPeriod,
}
impl Platform {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn build(config: &MachineConfig, image: &LoadImage) -> Result<Self, MachineError> {
        let route = if config.allow_unbounded_native_extensions
            && matches!(config.transport, Transport::Native)
        {
            crate::ext::CompositionRoute::UnboundedNative
        } else {
            crate::ext::CompositionRoute::Bounded
        };
        let built_ext = if config.extensions.is_empty() {
            None
        } else {
            Some(crate::ext::ExtensionRegistry::build_with_paging(
                config.isa,
                config.effective_max_paging_mode(),
                route,
                config.extensions.clone(),
            )?)
        };
        Self::build_with_extensions(config, image, built_ext.as_ref())
    }

    pub(crate) fn build_with_extensions(
        config: &MachineConfig,
        image: &LoadImage,
        extensions: Option<&crate::ext::ExtensionRegistry>,
    ) -> Result<Self, MachineError> {
        Self::build_with_extensions_and_reset(config, image, extensions, ResetKind::Por)
    }

    pub(crate) fn build_with_extensions_and_reset(
        config: &MachineConfig,
        image: &LoadImage,
        extensions: Option<&crate::ext::ExtensionRegistry>,
        reset_kind: ResetKind,
    ) -> Result<Self, MachineError> {
        // ADR-0008 §9 fail-closed rules run before any guest RAM is allocated.
        super::config::validate_aia_config(config)?;
        // Validate built-in `ruscv-ref-soc` fixed ADR-0006 §6.2 contract and
        // ensure scheduler and `CrgSyscon` reset policy never diverge.
        if config.board.is_ruscv_ref_soc() {
            config
                .board
                .validate_builtin_ruscv_ref_soc()
                .map_err(MachineError::Placement)?;
            if config.secondary_hart_reset_policy
                != SecondaryHartResetPolicy::SecondaryParkedAtReset
            {
                return Err(MachineError::Placement(
                    "ruscv-ref-soc requires SecondaryHartResetPolicy::SecondaryParkedAtReset"
                        .into(),
                ));
            }
        }
        let ram_base = config
            .board
            .fixed_ram_base()
            .unwrap_or_else(|| image.base_addr());
        let ram_size = match config.ram_size_override {
            Some(override_size) => {
                if config.board.fixed_ram_base().is_none() && override_size < image.memory_size() {
                    return Err(MachineError::Placement(format!(
                        "configured RAM size {override_size} is smaller than ELF image span {}",
                        image.memory_size()
                    )));
                }
                if ram_base.checked_add(override_size as u64).is_none() {
                    return Err(MachineError::Placement(format!(
                        "configured RAM window at {ram_base:#x} with size {override_size} overflows 64-bit address space"
                    )));
                }
                override_size
            }
            None => {
                if let Some(fixed_base) = config.board.fixed_ram_base() {
                    let mut max_end = fixed_base;
                    for seg in image.segments() {
                        let seg_len = seg.file_bytes.len().saturating_add(seg.zero_fill) as u64;
                        if seg_len == 0 {
                            continue;
                        }
                        if seg.guest_address < fixed_base {
                            return Err(MachineError::Placement(format!(
                                "DRAM preload segment at {:#018x} lies below fixed RAM base {fixed_base:#018x}",
                                seg.guest_address
                            )));
                        }
                        let seg_end = seg.guest_address.checked_add(seg_len).ok_or_else(|| {
                            MachineError::Placement("segment overflows u64".into())
                        })?;
                        if seg_end > max_end {
                            max_end = seg_end;
                        }
                    }
                    let span = max_end.saturating_sub(fixed_base);
                    if span == 0 {
                        0
                    } else {
                        let rounded = span
                            .checked_next_power_of_two()
                            .ok_or_else(|| MachineError::Placement("RAM size overflow".into()))?
                            .max(0x10000);
                        usize::try_from(rounded).map_err(|_| {
                            MachineError::Placement("RAM size exceeds host usize".into())
                        })?
                    }
                } else {
                    image.memory_size()
                }
            }
        };
        if config.board.fixed_ram_base().is_some() {
            for seg in image.segments() {
                let seg_len = seg.file_bytes.len().saturating_add(seg.zero_fill);
                if seg_len == 0 {
                    continue;
                }
                if !crate::memory::contains_range(ram_base, ram_size, seg.guest_address, seg_len) {
                    return Err(MachineError::Placement(format!(
                        "DRAM preload segment [{:#018x}, len={seg_len}) lies outside fixed RAM window [{ram_base:#018x}, {:#018x})",
                        seg.guest_address,
                        ram_base.saturating_add(ram_size as u64)
                    )));
                }
            }
        }
        let placement = ImagePlacement::new(
            ram_base,
            ram_size,
            image.tohost(),
            image.signature().cloned(),
        );
        let form = match config.platform {
            PlatformKind::Native => AddressForm::Bus,
            PlatformKind::Flat => placement.address_form(),
        };
        let declared = placement
            .tohost(form)
            .map_err(|error| MachineError::Placement(error.to_string()))?;
        if config.platform == PlatformKind::Flat
            && declared.is_some_and(|offset| !offset.is_multiple_of(8))
        {
            return Err(MachineError::Placement(
                "ELF tohost is not eight-byte aligned at its flat offset".into(),
            ));
        }
        let selected_tohost = match config.platform {
            PlatformKind::Native => config.tohost_override.or(declared),
            PlatformKind::Flat => declared.or(config.tohost_override),
        }
        .unwrap_or(SYSTEM_BUS_HTIF_BASE);
        // A TLM route needs the native Platform's device map; the flat
        // configuration has no device transport and no TLM route.
        if config.platform == PlatformKind::Flat && !config.transport.is_native() {
            return Err(MachineError::UnsupportedTransport);
        }
        // Validate hart count (`1..=MAX_SMP_HARTS`).
        if config.num_harts == 0 || config.num_harts as usize > crate::memory::MAX_SMP_HARTS {
            return Err(MachineError::Placement(format!(
                "invalid num_harts {}; expected 1..={}",
                config.num_harts,
                crate::memory::MAX_SMP_HARTS
            )));
        }
        // ADR-0006 §6.4.2: multi-hart SMP fails closed on TLM and Flat platforms.
        if config.num_harts > 1
            && (config.platform == PlatformKind::Flat || !config.transport.is_native())
        {
            return Err(MachineError::UnsupportedTransport);
        }
        // ADR-0006 §6.4.2: custom boards fail closed on TLM and Flat platforms.
        if !config.board.is_ruscv_virt()
            && (config.platform == PlatformKind::Flat || !config.transport.is_native())
        {
            return Err(MachineError::UnsupportedTransport);
        }
        // device D2, htif D2: a device target is a TLM-route selection on the
        // native Platform.  A flat Platform has no device window, and the native
        // route answers each window itself, so either combination is the
        // existing unsupported-transport error.  Either window is enough to make
        // the selection a host-target selection.
        if (config.devices.uart().is_some() || config.devices.htif().is_some())
            && (config.platform != PlatformKind::Native || config.transport.is_native())
        {
            return Err(MachineError::UnsupportedTransport);
        }
        // Direct memory is a property of the blocking route, so a native
        // selection that enables it has no transport to grant it
        // (direct-memory D2).
        if config.dmi && config.transport.is_native() {
            return Err(MachineError::UnsupportedTransport);
        }
        // Validate every configured boot blob (RAM bounds, ELF segment overlap,
        // and pairwise blob overlap) before allocating RAM or resetting shared
        // host targets, so a rejected replacement install cannot disturb a live
        // generation or mutate backing TLM storage.
        let mut validated_blobs: Vec<(u64, u64)> = Vec::with_capacity(config.boot_blobs.len());
        for blob in &config.boot_blobs {
            if !crate::memory::contains_range(ram_base, ram_size, blob.paddr, blob.bytes.len()) {
                return Err(MachineError::Placement(format!(
                    "boot blob at {:#018x} ({} bytes) lies outside RAM window [{:#018x}, {:#018x})",
                    blob.paddr,
                    blob.bytes.len(),
                    ram_base,
                    ram_base.saturating_add(ram_size as u64)
                )));
            }
            if !blob.bytes.is_empty() {
                let blob_start = blob.paddr;
                let blob_end = blob_start + blob.bytes.len() as u64;
                for seg in image.segments() {
                    let seg_len = (seg.file_bytes.len() + seg.zero_fill) as u64;
                    if seg_len == 0 {
                        continue;
                    }
                    let seg_start = seg.guest_address;
                    let seg_end = seg_start.saturating_add(seg_len);
                    if blob_start < seg_end && seg_start < blob_end {
                        return Err(MachineError::Placement(format!(
                            "boot blob [{blob_start:#018x}, {blob_end:#018x}) overlaps ELF segment [{seg_start:#018x}, {seg_end:#018x})"
                        )));
                    }
                }
                for &(prev_start, prev_end) in &validated_blobs {
                    if blob_start < prev_end && prev_start < blob_end {
                        return Err(MachineError::Placement(format!(
                            "boot blob [{blob_start:#018x}, {blob_end:#018x}) overlaps another boot blob [{prev_start:#018x}, {prev_end:#018x})"
                        )));
                    }
                }
                validated_blobs.push((blob_start, blob_end));
            }
        }
        // Validate and open any configured VirtIO-MMIO block device before RAM
        // allocation or shared target resets so a rejected install cannot
        // disturb a live generation.
        let virtio_blk = match &config.virtio_blk {
            Some(blk_cfg) => {
                if config.platform != PlatformKind::Native {
                    return Err(MachineError::UnsupportedTransport);
                }
                let dev = match &blk_cfg.backend {
                    super::VirtioBlkBackend::Memory(bytes) => {
                        crate::peripherals::VirtioMmioBlk::from_memory(
                            bytes.clone(),
                            blk_cfg.read_only,
                        )
                    }
                    super::VirtioBlkBackend::File(path) => {
                        crate::peripherals::VirtioMmioBlk::from_file(path, blk_cfg.read_only)
                    }
                }
                .map_err(MachineError::Placement)?;
                Some(dev)
            }
            None => None,
        };
        // quantum D2: a non-zero quantum is a TLM-route selection. The native
        // route has no local offset to bound, and a flat Platform has no TLM
        // route at all.
        if config.quantum != 0 && config.transport.is_native() {
            return Err(MachineError::UnsupportedTransport);
        }
        // nb D2: host time passing inside a grant would stop the kernel's clock
        // from being the quantum anchor `E` for the whole grant (archived
        // quantum D12), so a suspending target and a quantum cannot combine.
        if config.quantum != 0
            && config
                .transport
                .target()
                .is_some_and(|target| target.suspends_host_time())
        {
            return Err(MachineError::UnsupportedTransport);
        }
        let ram = match &config.transport {
            Transport::Native => {
                let mem = SimpleMemory::try_new(ram_size)
                    .map_err(|error| MachineError::Placement(error.to_string()))?;
                if config.num_harts > 1 {
                    mem.enable_dirty_log();
                }
                RamSlot::native(Arc::new(Mutex::new(mem)), ram_base, ram_size)
            }
            Transport::Tlm(target) => RamSlot::tlm_for_composition_with_paging_and_hypervisor(
                target.clone(),
                ram_base,
                ram_size,
                config.tick_period,
                config.dmi,
                // quantum D11: with the quantum off every transaction's local
                // offset is zero, whatever this turn has already charged.
                config.quantum != 0,
                config.isa,
                config.effective_max_paging_mode(),
                config.effective_hypervisor(),
                extensions,
            )
            .map_err(|error| {
                MachineError::Placement(format!(
                    "blocking target declares an invalid maximum delay: {error}"
                ))
            })?,
        };
        // device D6, htif D6: the selected host targets are reset once per build
        // and before the image is placed, so no device state crosses a
        // generation.  The order is fixed: the UART target first and the HTIF
        // target second.  A refusal must not disturb the running association, and
        // the RAM slot's reset is the step that already discards the previous
        // window's contents, so both resets run ahead of it.  A refused second
        // reset leaves the previous association in place even though the first
        // target has already been reset.  Every install builds a fresh Platform,
        // including `fresh_reset`, `reload_for_ndmreset` and
        // `ruscv_machine_reset`.  A refused reset fails the build like a refused
        // RAM reset.
        if let Some(target) = config.devices.uart() {
            acknowledge_transport_reset(target.as_ref()).map_err(|reason| {
                MachineError::Placement(format!("the UART device target {reason}"))
            })?;
        }
        if let Some(target) = config.devices.htif() {
            acknowledge_transport_reset(target.as_ref()).map_err(|reason| {
                MachineError::Placement(format!("the HTIF device target {reason}"))
            })?;
        }
        // After every transport reset and before installation, zero-fill the
        // whole RAM window so no prior run's contents survive (dev-plan D6).
        ram.begin_window()?;
        // quantum D2: the selected quantum's declared maximum turn bound
        // `(Q + t + 1) x tick_period` must fit as u64 femtoseconds, where `t`
        // is the route's conservative turn completion bound.  The check does
        // not run for `Q` = 0, which accepts everything accepted today.
        if config.quantum != 0 {
            let turn_bound = ram.turn_completion_bound_ticks().unwrap_or(0);
            let period = config.tick_period.femtoseconds().as_u64();
            let represented = config
                .quantum
                .checked_add(turn_bound)
                .and_then(|sum| sum.checked_add(1))
                .and_then(|sum| sum.checked_mul(period));
            if represented.is_none() {
                return Err(MachineError::Placement(format!(
                    "quantum {} ticks plus the route's turn completion bound of {} ticks cannot \
                     be represented under the declared tick period of {} fs",
                    config.quantum, turn_bound, period
                )));
            }
        }
        Self::place(&ram, ram_base, image)?;
        for blob in &config.boot_blobs {
            if !blob.bytes.is_empty() {
                let offset = blob.paddr - ram_base;
                ram.host_write(offset, &blob.bytes).map_err(|error| {
                    MachineError::Placement(format!("boot blob write failed: {error}"))
                })?;
            }
        }
        let events = Arc::new(Mutex::new(Vec::new()));
        // device D2/D5, htif D2/D3: the selection comes from
        // `MachineConfig.devices`.  Without one, each window keeps its in-tree
        // target; a selected UART target is host-served and leaves the Platform
        // no register state to view.  The two windows are selected
        // independently, so either host target composes with the other window's
        // in-tree target.
        let host_uart = config.devices.uart().cloned();
        let host_htif = config.devices.htif().cloned();
        let (typed, fetch, data, hart_fetch, hart_data, uart, bus): (
            SharedMemory,
            SharedPhysicalAccess,
            SharedDataAccess,
            Vec<SharedPhysicalAccess>,
            Vec<SharedDataAccess>,
            _,
            _,
        ) = match config.platform {
            PlatformKind::Flat => {
                let memory = ram
                    .native_memory()
                    .ok_or(MachineError::UnsupportedTransport)?;
                let port = || {
                    Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
                        NativeRamBackend::new(memory.clone(), 0, ram_size),
                    )))
                };
                let fetch = port();
                let data = port();
                (
                    memory,
                    fetch.clone(),
                    data.clone(),
                    vec![fetch],
                    vec![data],
                    None,
                    None,
                )
            }
            PlatformKind::Native => {
                // The bus always holds one UART register file.  A host-served
                // window leaves it unreachable: the typed view refuses
                // (device D5) and the device path answers the window.
                let uart_base = if config.board.is_ruscv_ref_soc() {
                    crate::platform::REF_SOC_UART_BASE
                } else {
                    SYSTEM_BUS_UART_BASE
                };
                let mut uart_dev = Uart16550::new(uart_base);
                uart_dev.set_instant_tx_ready(true);
                let uart = Arc::new(Mutex::new(uart_dev));
                let devices = match &config.transport {
                    Transport::Native => None,
                    Transport::Tlm(_) => {
                        let uart_target: Arc<dyn BlockingDeviceTarget> = match &host_uart {
                            Some(target) => target.clone(),
                            None => Arc::new(InTreeUart::new(uart.clone())),
                        };
                        let htif_target: Arc<dyn BlockingDeviceTarget> = match &host_htif {
                            Some(target) => target.clone(),
                            None => Arc::new(InTreeHtif::new()),
                        };
                        Some(if host_uart.is_some() {
                            DevicePath::with_host_uart(uart_target, htif_target)
                        } else {
                            DevicePath::new(uart_target, htif_target)
                        })
                    }
                };
                let virtio_blk_for_bus =
                    if config.board.is_ruscv_virt() || config.board.is_ruscv_ref_soc() {
                        virtio_blk
                    } else if virtio_blk.is_some() {
                        return Err(MachineError::UnsupportedTransport);
                    } else {
                        None
                    };
                let allow_ram_first_match = config.board.is_ruscv_virt() && config.num_harts == 1;
                let bus = Arc::new(Mutex::new(
                    SystemBus::with_board_and_harts(
                        SystemBusConfig::new(ram_base, ram_size),
                        &config.board,
                        ram.clone(),
                        uart.clone(),
                        devices,
                        virtio_blk_for_bus,
                        reset_kind,
                        allow_ram_first_match,
                        config.num_harts,
                        config.aia,
                        config.geilen,
                        config.effective_hypervisor(),
                    )
                    .map_err(MachineError::Placement)?,
                ));
                {
                    let mut bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
                    bus.set_mmio_trace_sink(config.mmio_trace.clone());
                    bus.set_warn_mmio(config.warn_mmio);
                    let queue = events.clone();
                    bus.set_platform_event_sink(move |event| {
                        queue.lock().expect("Platform event lock").push(event);
                    });
                    let queue = events.clone();
                    bus.set_syscon_callback(move |action| {
                        let event = match action {
                            SysconAction::Poweroff(code) => PlatformEvent::SysconPoweroff(code),
                            SysconAction::Reset => PlatformEvent::SysconReset,
                        };
                        queue.lock().expect("Platform event lock").push(event);
                    });
                    // device D4: one publication sink per window, installed
                    // once here.  A transmitted byte reaches the event queue and
                    // the host output callback through the UART sink and not
                    // through the UART's own output callback.
                    let queue = events.clone();
                    let output = config.uart_output.clone();
                    bus.set_uart_sink(move |byte| {
                        queue
                            .lock()
                            .expect("Platform event lock")
                            .push(PlatformEvent::UartTransmit(byte));
                        if let Some(callback) = &output {
                            callback(byte);
                        }
                    });
                    let queue = events.clone();
                    let callback = config.htif_write.clone();
                    bus.set_htif_write_callback(move |value| {
                        queue
                            .lock()
                            .expect("Platform event lock")
                            .push(PlatformEvent::HtifWrite(value));
                        if let Some(callback) = &callback {
                            callback(value);
                        }
                    });
                }
                let mut hart_fetch = Vec::with_capacity(config.num_harts as usize);
                let mut hart_data = Vec::with_capacity(config.num_harts as usize);
                for h in 0..config.num_harts {
                    let f: SharedPhysicalAccess = Arc::new(Mutex::new(
                        ValidatedPhysicalAccess::new(HartSystemBusBackend::new(bus.clone(), h)),
                    ));
                    let d: SharedDataAccess = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
                        HartSystemBusBackend::new(bus.clone(), h),
                    )));
                    hart_fetch.push(f);
                    hart_data.push(d);
                }
                let fetch = hart_fetch[0].clone();
                let data = hart_data[0].clone();
                // device D5: a host-served window has no Rust state to view.
                let state = if host_uart.is_some() {
                    None
                } else {
                    Some(uart)
                };
                (
                    bus.clone(),
                    fetch,
                    data,
                    hart_fetch,
                    hart_data,
                    state,
                    Some(bus),
                )
            }
        };
        // The inbound master is the DM, not the Hart. It shares the routing,
        // raw-byte and side-effect semantics through the same backend object
        // and lock domain, but it gets its own port so no Hart fetch/data
        // capability (translation delta, host admission) can serve it.
        let inbound_port: SharedPhysicalAccess = match &bus {
            Some(bus) => Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
                InboundSystemBusBackend::new(bus.clone()),
            ))),
            None => {
                let memory = ram
                    .native_memory()
                    .ok_or(MachineError::UnsupportedTransport)?;
                Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
                    NativeRamBackend::new(memory, 0, ram_size),
                )))
            }
        };
        let offset = match config.platform {
            PlatformKind::Native => selected_tohost.checked_sub(ram_base),
            PlatformKind::Flat => Some(selected_tohost),
        };
        let ram_tohost_offset =
            offset.filter(|offset| crate::memory::contains_range(0, ram_size, *offset, 8));
        let declared_fromhost = image.fromhost();
        let ram_fromhost_offset = match config.platform {
            PlatformKind::Native => config
                .fromhost_override
                .or(declared_fromhost)
                // Validate eight-byte alignment in the native bus address space
                // before converting to a storage offset (segments may start at
                // non-8-byte-aligned addresses).
                .filter(|addr| addr.is_multiple_of(8))
                .and_then(|addr| addr.checked_sub(ram_base)),
            PlatformKind::Flat => declared_fromhost
                .and_then(|addr| addr.checked_sub(ram_base))
                .or(config.fromhost_override)
                .filter(|offset| offset.is_multiple_of(8)),
        }
        .filter(|offset| crate::memory::contains_range(0, ram_size, *offset, 8));
        Ok(Self {
            ram,
            typed,
            fetch,
            data,
            hart_fetch,
            hart_data,
            inbound: InboundPort::new(inbound_port),
            form,
            placement,
            ram_base,
            ram_size,
            selected_tohost,
            ram_tohost_offset,
            ram_fromhost_offset,
            uart,
            host_uart,
            events,
            bus,
            flat_mtime: 0,
            tick_period: config.tick_period,
        })
    }

    /// One DM-originated system bus access through the inbound port.
    ///
    /// [`crate::machine::Machine`]'s hart owner calls this at a coherent Hart
    /// boundary. The DM lock is not held here; this method only reaches the
    /// Platform's target. A target refusal is `sberror` material, while a
    /// simulator-side failure must keep its own classification.
    pub(super) fn sba_access(
        &self,
        request: crate::dm::SbaRequest,
    ) -> Result<u64, super::inbound::SbaAccessError> {
        self.inbound.access(request)
    }

    pub(super) fn read_mtime(&self) -> Result<u64, MachineError> {
        if let Some(bus) = &self.bus {
            let bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
            return Ok(bus.mtime());
        }
        Ok(self.flat_mtime)
    }

    /// Effective guest-RAM base address.
    pub(super) fn ram_base(&self) -> u64 {
        self.ram_base
    }

    /// Allocated guest-RAM backing size in bytes (`>= image.memory_size()`).
    pub(super) fn ram_size(&self) -> usize {
        self.ram_size
    }

    /// Direct handle to the native `SimpleMemory` slot, when on the native route.
    pub(super) fn native_ram(&self) -> Option<Arc<Mutex<SimpleMemory>>> {
        self.ram.native_memory()
    }

    /// Direct handle to the native `SystemBus`, when on the native platform.
    pub(super) fn native_bus(&self) -> Option<&Arc<Mutex<crate::platform::SystemBus>>> {
        self.bus.as_ref()
    }

    pub(super) fn set_diagnostic_context(
        &self,
        pc: Option<u64>,
        privilege: Option<crate::core::PrivilegeMode>,
    ) {
        if let Some(bus) = &self.bus {
            if let Ok(mut bus) = bus.lock() {
                bus.set_diagnostic_context(crate::platform::DiagnosticContext { pc, privilege });
            }
        }
    }

    pub(super) fn next_device_deadline(&self) -> Result<Option<u64>, MachineError> {
        if let Some(bus) = &self.bus {
            return Ok(bus
                .lock()
                .map_err(|_| MachineError::Poisoned)?
                .next_device_deadline());
        }
        Ok(None)
    }

    pub(super) fn admit_due_events(
        &self,
        now_tick: u64,
    ) -> Result<
        Result<crate::platform::DueEventOutcome, (&'static str, PhysicalBackendError)>,
        MachineError,
    > {
        if let Some(bus) = &self.bus {
            let mut bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
            return Ok(bus.admit_due_events(now_tick));
        }
        Ok(Ok(crate::platform::DueEventOutcome::default()))
    }

    pub(super) fn apply_warm_reset(&self, kind: ResetKind) -> Result<(), MachineError> {
        if let Some(bus) = &self.bus {
            bus.lock()
                .map_err(|_| MachineError::Poisoned)?
                .apply_warm_reset(kind);
        }
        Ok(())
    }

    /// Drains transient IMSIC deposits from the native bus (cannot fail or advance time).
    pub(super) fn take_imsic_deposits(&self) -> Vec<crate::platform::ImsicDeposit> {
        let Some(bus) = &self.bus else {
            return Vec::new();
        };
        match bus.lock() {
            Ok(mut bus) => bus.take_imsic_deposits(),
            Err(_) => Vec::new(),
        }
    }

    pub(super) fn take_pending_warm_reset(&self) -> Result<Option<ResetKind>, MachineError> {
        if let Some(bus) = &self.bus {
            return Ok(bus
                .lock()
                .map_err(|_| MachineError::Poisoned)?
                .take_pending_warm_reset());
        }
        Ok(None)
    }

    /// Test-only: queue a Platform event between turns.
    #[cfg(test)]
    pub(super) fn push_event_for_test(&self, event: PlatformEvent) {
        self.events.lock().expect("Platform event lock").push(event);
    }

    /// True when the queued Platform events buffer is empty.
    pub(super) fn events_empty(&self) -> Result<bool, MachineError> {
        Ok(self
            .events
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .is_empty())
    }

    /// Exact total charged blocking-transport delay in this Platform's RAM
    /// slot, including a Hart device access's charged annotation (delay D4).
    /// Zero on native and for a run that annotates no delay, and unchanged by
    /// debug work whose delay is validated but not charged.
    pub(super) fn transport_delay_femtoseconds(&self) -> u64 {
        self.ram.consumed_delay().as_u64()
    }

    /// Exact total host elapsed time the RAM slot's counted transactions
    /// reported (nb D4).  Covers the guest turns of this generation only, so
    /// debug work's validated but uncharged time stays out of it.
    pub(super) fn transport_host_elapsed_femtoseconds(&self) -> u64 {
        self.ram.host_elapsed().as_u64()
    }

    /// True if a counted suspending transaction reported nonzero host elapsed
    /// time that overflowed u64 accounting totals.
    #[cfg(feature = "capi")]
    pub(super) fn transport_host_elapsed_overflowed(&self) -> bool {
        self.ram.host_elapsed_overflowed()
    }

    /// Configured Platform tick period for transport delay conversion.
    pub(super) fn tick_period(&self) -> crate::blocking::TickPeriod {
        self.tick_period
    }

    /// Opens one guest turn's transport-delay accounting and clears the F1
    /// turn mark, so a Hart device access by debug work cannot sync the next
    /// guest turn (quantum F1).
    pub(super) fn begin_transport_turn(&self) -> Result<(), MachineError> {
        self.ram.begin_transport_turn();
        if let Some(bus) = &self.bus {
            bus.lock()
                .map_err(|_| MachineError::Poisoned)?
                .begin_transport_turn();
        }
        Ok(())
    }

    /// quantum F1: whether this turn's Hart device access marked it for a
    /// boundary sync.
    pub(super) fn device_access_marked(&self) -> Result<bool, MachineError> {
        if let Some(bus) = &self.bus {
            return Ok(bus
                .lock()
                .map_err(|_| MachineError::Poisoned)?
                .device_marked());
        }
        Ok(false)
    }

    /// quantum D3: the anchor `E` in Platform ticks.
    #[cfg(test)]
    pub(super) fn anchor(&self) -> Result<u64, MachineError> {
        if let Some(bus) = &self.bus {
            return Ok(bus.lock().map_err(|_| MachineError::Poisoned)?.anchor());
        }
        Ok(self.flat_mtime)
    }

    /// quantum D3/D9: the last guest or debug store to `mtime`, for the
    /// in-crate rebase of the conservation ledger.
    #[cfg(test)]
    pub(super) fn take_mtime_store(&self) -> Result<Option<u64>, MachineError> {
        if let Some(bus) = &self.bus {
            return Ok(bus
                .lock()
                .map_err(|_| MachineError::Poisoned)?
                .take_mtime_store());
        }
        Ok(None)
    }

    /// delay D5: the time facts recorded around each device charge.
    #[cfg(test)]
    pub(super) fn take_device_times(
        &self,
    ) -> Result<Vec<crate::platform::DeviceTimes>, MachineError> {
        match &self.bus {
            Some(bus) => Ok(bus
                .lock()
                .map_err(|_| MachineError::Poisoned)?
                .take_device_times()),
            None => Ok(Vec::new()),
        }
    }

    /// quantum F1: flush the pending offset exactly as a Hart device access
    /// does, for the flush-only boundary state a test cannot otherwise reach
    /// without an unknown completion behind a translation walk.
    #[cfg(test)]
    pub(super) fn test_device_flush(&self) -> Result<bool, MachineError> {
        match &self.bus {
            Some(bus) => {
                bus.lock()
                    .map_err(|_| MachineError::Poisoned)?
                    .flush_local_time_for_test();
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Sead an F1 turn mark with no device access behind it, so a test can
    /// check that a turn start clears it (quantum F1).
    #[cfg(test)]
    pub(super) fn seed_turn_mark(&self) -> Result<(), MachineError> {
        if let Some(bus) = &self.bus {
            bus.lock()
                .map_err(|_| MachineError::Poisoned)?
                .seed_turn_mark();
        }
        Ok(())
    }

    /// Sead a local offset without moving committed time. Only a test seeds a
    /// boundary with `O` non-zero, because every production boundary syncs
    /// (quantum D6/F7).
    #[cfg(test)]
    pub(super) fn seed_local_offset(&self, offset: u64) -> Result<(), MachineError> {
        if let Some(bus) = &self.bus {
            bus.lock()
                .map_err(|_| MachineError::Poisoned)?
                .seed_local_offset(offset);
        }
        Ok(())
    }

    /// Consumes one guest turn's transport delay into Platform time once.
    pub(super) fn take_transport_turn_delay(&self) -> crate::blocking::adapter::PendingDelay {
        self.ram.take_transport_turn_delay()
    }

    /// Drops debug-work delay after validation, without charging Platform
    /// time (ADR-0004 2026-10-28 and 2026-10-30 amendments).
    pub(super) fn discard_transport_turn_delay(&self) {
        self.ram.discard_transport_turn_delay();
    }

    /// One guest turn's conservative completion bound in Platform ticks.
    pub(super) fn turn_completion_bound_ticks(&self) -> Option<u64> {
        self.ram.turn_completion_bound_ticks()
    }

    /// Hart 0 lines. Flat has no CLINT or PLIC, so every line stays clear.
    pub(super) fn machine_interrupt_lines(&self) -> Result<PresentedInterruptLines, MachineError> {
        self.interrupt_lines_for_hart(0)
    }

    /// Per-hart presented interrupt lines (`msip`, `mtip`, `meip`, `seip`).
    pub(super) fn interrupt_lines_for_hart(
        &self,
        hart_id: u32,
    ) -> Result<PresentedInterruptLines, MachineError> {
        if let Some(bus) = &self.bus {
            let bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
            return Ok(bus.interrupt_lines_for_hart(hart_id));
        }
        Ok(PresentedInterruptLines::clear())
    }

    /// Hart 0 `mtimecmp`, if this platform has a CLINT.
    pub(super) fn read_mtimecmp(&self) -> Result<Option<u64>, MachineError> {
        self.read_mtimecmp_for_hart(0)
    }

    /// `mtimecmp` for `hart_id`, if this platform has a CLINT.
    pub(super) fn read_mtimecmp_for_hart(&self, hart_id: u32) -> Result<Option<u64>, MachineError> {
        if let Some(bus) = &self.bus {
            let bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
            return Ok(bus.mtimecmp_for_hart(hart_id));
        }
        Ok(None)
    }

    /// Drains whether a Hart-origin MMIO write committed since turn start.
    pub(super) fn take_mmio_write_committed(&self) -> Result<bool, MachineError> {
        if let Some(bus) = &self.bus {
            return Ok(bus
                .lock()
                .map_err(|_| MachineError::Poisoned)?
                .take_mmio_write_committed());
        }
        Ok(false)
    }

    /// Drains whether a guest-hart slow-path RAM write invalidated a remote reservation.
    pub(super) fn take_remote_reservation_invalidated(&self) -> Result<bool, MachineError> {
        if let Some(ram) = self.ram.native_memory() {
            return Ok(ram
                .lock()
                .map_err(|_| MachineError::Poisoned)?
                .take_remote_reservation_invalidated());
        }
        Ok(false)
    }

    /// Clears any latched remote-reservation invalidation flag.
    pub(super) fn clear_remote_reservation_invalidated(&self) -> Result<(), MachineError> {
        if let Some(ram) = self.ram.native_memory() {
            ram.lock()
                .map_err(|_| MachineError::Poisoned)?
                .clear_remote_reservation_invalidated();
        }
        Ok(())
    }

    /// Replace `mtime`. Does not tick `mcycle` or `minstret`.
    #[cfg(test)]
    pub(super) fn set_mtime(&mut self, value: u64) -> Result<u64, MachineError> {
        if let Some(bus) = &self.bus {
            let mut bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
            bus.set_mtime(value);
            return Ok(bus.mtime());
        }
        self.flat_mtime = value;
        Ok(self.flat_mtime)
    }

    /// Monotonic committed scheduling virtual time in Platform ticks.
    pub(super) fn read_virtual_time(&self) -> Result<u64, MachineError> {
        if let Some(bus) = &self.bus {
            let bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
            return Ok(bus.virtual_time());
        }
        Ok(self.flat_mtime)
    }

    /// Monotonic local scheduling virtual time (`virtual_time + local_offset`).
    #[cfg(feature = "capi")]
    pub(super) fn read_local_virtual_time(&self) -> Result<u64, MachineError> {
        if let Some(bus) = &self.bus {
            let bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
            return Ok(bus.local_virtual_time());
        }
        Ok(self.flat_mtime)
    }

    /// Advance both CLINT `mtime` and the monotonic scheduling cursor by one
    /// WFI idle-jump delta `jump_ticks`, without touching `mcycle`/`minstret`.
    pub(super) fn advance_idle_jump(&mut self, jump_ticks: u64) -> Result<u64, MachineError> {
        if let Some(bus) = &self.bus {
            let mut bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
            bus.virtual_time().checked_add(jump_ticks).ok_or_else(|| {
                MachineError::Placement(format!(
                    "Platform virtual time overflow jumping by {jump_ticks} ticks"
                ))
            })?;
            let next_mtime = bus.mtime().wrapping_add(jump_ticks);
            bus.set_mtime(next_mtime);
            return Ok(bus.mtime());
        }
        self.flat_mtime = self.flat_mtime.checked_add(jump_ticks).ok_or_else(|| {
            MachineError::Placement(format!(
                "Platform virtual time overflow jumping by {jump_ticks} ticks"
            ))
        })?;
        Ok(self.flat_mtime)
    }

    /// One completed Hart turn. A `SimulatorFailure` does not call this.
    /// Returns the `mtime` visible to the next instruction.
    pub(super) fn advance_mtime(&mut self) -> Result<u64, MachineError> {
        if let Some(bus) = &self.bus {
            let mut bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
            bus.advance_mtime();
            return Ok(bus.mtime());
        }
        self.flat_mtime = self.flat_mtime.wrapping_add(1);
        Ok(self.flat_mtime)
    }

    /// Add `ticks` Platform ticks without touching `mcycle` or `minstret`.
    ///
    /// Transport-derived time uses this checked addition, so modeled time
    /// never wraps.  A completed turn with no transport delay keeps the
    /// existing native one-tick path.
    pub(super) fn advance_mtime_by(&mut self, ticks: u64) -> Result<u64, MachineError> {
        if let Some(bus) = &self.bus {
            let mut bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
            bus.virtual_time().checked_add(ticks).ok_or_else(|| {
                MachineError::Placement(format!(
                    "Platform mtime overflow advancing by {ticks} ticks"
                ))
            })?;
            let next = bus.mtime().wrapping_add(ticks);
            bus.set_mtime(next);
            return Ok(bus.mtime());
        }
        self.flat_mtime = self.flat_mtime.checked_add(ticks).ok_or_else(|| {
            MachineError::Placement(format!(
                "Platform mtime overflow advancing by {ticks} ticks"
            ))
        })?;
        Ok(self.flat_mtime)
    }

    /// quantum D3: the Hart's local time `L`, committed time plus the local
    /// offset with wrapping addition.  The offset is zero when the quantum is
    /// off, so this is committed time on the pre-quantum path.
    pub(super) fn read_local_time(&self) -> Result<u64, MachineError> {
        if let Some(bus) = &self.bus {
            let bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
            return Ok(bus.mtime().wrapping_add(bus.local_offset()));
        }
        Ok(self.flat_mtime)
    }

    /// quantum D3: the Platform's local offset `O` in Platform ticks.
    pub(super) fn local_offset(&self) -> Result<u64, MachineError> {
        if let Some(bus) = &self.bus {
            let bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
            return Ok(bus.local_offset());
        }
        Ok(0)
    }

    /// quantum D3/D10: the cumulative boundary-sync count of this Platform.
    pub(super) fn quantum_syncs(&self) -> Result<u64, MachineError> {
        if let Some(bus) = &self.bus {
            let bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
            return Ok(bus.quantum_syncs());
        }
        Ok(0)
    }

    /// quantum D4: one turn's `advance` enters the local offset `O` in place
    /// of committed time.  A turn with delay ticks is checked and a refused
    /// advance enters neither committed time nor the offset; a turn with no
    /// delay ticks wraps `L` like the native one-tick path (quantum F10).
    pub(super) fn accumulate_local_offset(
        &self,
        advance: u64,
        checked: bool,
    ) -> Result<(), MachineError> {
        if let Some(bus) = &self.bus {
            let mut bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
            return bus
                .accumulate_local_offset(advance, checked)
                .map_err(MachineError::Placement);
        }
        // A non-zero quantum is refused without the native bus (quantum D2),
        // so a flat Platform never accumulates an offset.
        Ok(())
    }

    /// quantum D3: one boundary sync.  Committed time takes the local offset
    /// and the offset returns to zero under the bus lock; the boundary counts
    /// its sync once, so `count` is true only for its first moving sync.  It
    /// makes no target call, charges no delay and changes no architectural or
    /// delay counter.  Returns whether it moved committed time.
    pub(super) fn commit_local_time(&self, count: bool) -> Result<bool, MachineError> {
        if let Some(bus) = &self.bus {
            let mut bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
            return Ok(bus.commit_local_time(count));
        }
        Ok(false)
    }

    /// One active RAM allocation; image descriptions are immutable restoration
    /// inputs. Preserve segment order, explicit zero tails, gaps and padding.
    ///
    /// Placement uses the selected slot's debug transport, never
    /// `b_transport` (dev-plan D6).
    fn place(ram: &RamSlot, ram_base: u64, image: &LoadImage) -> Result<(), MachineError> {
        for segment in image.segments() {
            let offset = segment
                .guest_address
                .checked_sub(ram_base)
                .ok_or_else(|| MachineError::Placement("segment below base".into()))?;
            if !segment.file_bytes.is_empty() {
                ram.program(offset, &segment.file_bytes)?;
            }
            let mut zero_offset = offset
                .checked_add(segment.file_bytes.len() as u64)
                .ok_or_else(|| MachineError::Placement("segment overflow".into()))?;
            let mut remaining = segment.zero_fill;
            let zeros = [0; 4096];
            while remaining != 0 {
                let count = remaining.min(zeros.len());
                ram.program(zero_offset, &zeros[..count])?;
                zero_offset += count as u64;
                remaining -= count;
            }
        }
        Ok(())
    }
    pub fn take_events(&self) -> Result<Vec<PlatformEvent>, MachineError> {
        Ok(std::mem::take(
            &mut *self.events.lock().map_err(|_| MachineError::Poisoned)?,
        ))
    }
    pub fn queued_events(&self) -> Result<Vec<PlatformEvent>, MachineError> {
        Ok(self
            .events
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .clone())
    }
    pub fn tohost_value(&self) -> Result<u64, crate::memory::MemoryError> {
        self.typed
            .lock()
            .map_err(|_| crate::memory::MemoryError::Backend("poisoned Platform".into()))?
            .read_dword(self.selected_tohost)
    }
    /// The in-tree UART register file's coherent inspection.
    ///
    /// `None` when the Platform has no UART window, and `None` when a host
    /// target serves the window: it owns the register state and this version
    /// has no inspection snapshot for it (device D5).
    pub fn uart_inspection(&self) -> Result<Option<UartInspection>, MachineError> {
        self.uart
            .as_ref()
            .map(|uart| {
                uart.lock()
                    .map(|uart| uart.inspect())
                    .map_err(|_| MachineError::Poisoned)
            })
            .transpose()
    }
    /// Returns how many additional RX bytes the UART window can currently accept
    /// without overflowing the hardware RX FIFO.
    pub(crate) fn uart_rx_available(&self) -> Result<usize, MachineError> {
        if self.host_uart.is_some() {
            return Ok(1);
        }
        if let Some(uart) = &self.uart {
            let uart = uart.lock().map_err(|_| MachineError::Poisoned)?;
            return Ok(uart.rx_available());
        }
        Ok(0)
    }
    /// Injects one byte into the UART window's receive direction (device D5).
    ///
    /// A host-served window receives through the target's `receive`; an in-tree
    /// window pushes into `Uart16550` and reconciles PLIC source 10. A Platform
    /// without a UART window has nothing to receive through, which is
    /// [`MachineError::NoUart`].
    pub fn receive_uart(&self, byte: u8) -> Result<(), MachineError> {
        if let Some(target) = &self.host_uart {
            target.receive(byte);
            return Ok(());
        }
        if let Some(bus) = &self.bus {
            return bus
                .lock()
                .map_err(|_| MachineError::Poisoned)?
                .receive_in_tree_uart(byte)
                .map_err(|_| MachineError::Poisoned);
        }
        Err(MachineError::NoUart)
    }

    /// Asserts or deasserts one PLIC external interrupt source level
    /// (`1..SYSTEM_BUS_PLIC_NUM_SOURCES`) on the native Platform.
    pub fn set_external_irq(&self, source_id: u32, level: bool) -> Result<(), MachineError> {
        let bus = self.bus.as_ref().ok_or(MachineError::NoPlic)?;
        let mut bus = bus.lock().map_err(|_| MachineError::Poisoned)?;
        if !bus.set_plic_source_level(source_id, level) {
            return Err(MachineError::InvalidExternalIrq(source_id));
        }
        Ok(())
    }

    /// Writes one 64-bit host-to-guest value to the RAM-resident `fromhost`
    /// mailbox via byte-span transfer (supporting non-8-byte-aligned segment
    /// bases while preserving bus-address alignment).
    pub fn write_fromhost(&self, value: u64) -> Result<(), MachineError> {
        let offset = self
            .ram_fromhost_offset
            .ok_or(MachineError::NoRamFromhost)?;
        self.ram.host_write(offset, &value.to_le_bytes())?;
        Ok(())
    }

    /// Reads the RAM-resident `fromhost` mailbox via byte-span transfer.
    pub fn read_fromhost(&self) -> Result<u64, MachineError> {
        let offset = self
            .ram_fromhost_offset
            .ok_or(MachineError::NoRamFromhost)?;
        let bytes = self.ram.host_read(offset, 8)?;
        let raw: [u8; 8] = bytes.try_into().map_err(|_| {
            MachineError::Memory(crate::memory::MemoryError::Backend(
                "short fromhost read".into(),
            ))
        })?;
        Ok(u64::from_le_bytes(raw))
    }
    pub fn signature(&self, image: &LoadImage) -> Option<Result<Vec<u8>, String>> {
        image.signature().map(|info| {
            // Empty artifacts preserve metadata without mapping or target reads
            // (ADR-0003 §7), even when the declared address is outside RAM.
            if info.size == 0 {
                return Ok(Vec::new());
            }
            let addr = self
                .placement
                .signature_address(info, self.form)
                .map_err(|error| error.to_string())?;
            let len = usize::try_from(info.size)
                .map_err(|_| "signature size exceeds host capacity".to_owned())?;
            let memory = self
                .typed
                .lock()
                .map_err(|_| "poisoned Platform".to_owned())?;
            (0..len)
                .map(|offset| {
                    addr.checked_add(offset as u64)
                        .ok_or_else(|| "signature address overflow".to_owned())
                        .and_then(|address| {
                            memory.read_byte(address).map_err(|error| error.to_string())
                        })
                })
                .collect()
        })
    }
}
