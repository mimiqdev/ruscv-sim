//! The native `SystemBus`: RAM and pluggable `MmioDevice` SoC bus over `AddressMap`.

use crate::blocking::{BlockingDeviceEvent, BlockingInitiator, DeviceOutcome, DevicePath};
use crate::csr::AiaMode;
use crate::memory::{MemoryError, MemoryInterface, SimpleMemory};
use crate::peripherals::aplic::{
    Aplic, AplicDeliveryMode, APLIC_DOMAIN_SIZE, APLIC_ROOT_BASE, APLIC_S_BASE,
};
use crate::peripherals::{
    Clint, Plic, Uart16550, VirtioMmioBlk, CLINT_SIZE, PLIC_SIZE, VIRTIO_MMIO_SIZE,
};
use crate::physical::{
    AtomicAccessKind, AtomicBackend, AtomicBackendResult, AtomicRequest, NativeAtomicTarget,
    NativePhysicalTarget, NativeSystemBusBackend, PhysicalAccessKind, PhysicalBackend,
    PhysicalBackendError, PhysicalBackendResult, PhysicalRequest, PhysicalResponse,
    PhysicalResponseCompletion, PhysicalTargetRejectionReason,
};
use crate::ram::RamSlot;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::board::BoardDescriptor;
use super::device::{BusAccessContext, DmaPolicy, DmaPort, MmioDevice, ResetKind};
use super::diagnostics::{
    payload_to_u64, DiagnosticContext, MmioTraceAccess, MmioTraceRecord, MmioTraceResult,
    MmioTraceSink, MmioWarning,
};
use super::ledger::QuantumLedger;
use super::ref_soc_devices::{
    BootFlash, BootRom, CrgSyscon, RefDmaAccel, REF_SOC_BOOT_FLASH_BASE, REF_SOC_BOOT_FLASH_SIZE,
    REF_SOC_BOOT_ROM_BASE, REF_SOC_BOOT_ROM_SIZE, REF_SOC_CLINT_BASE, REF_SOC_CLINT_SIZE,
    REF_SOC_CRG_SYSCON_BASE, REF_SOC_CRG_SYSCON_SIZE, REF_SOC_DMA_BASE, REF_SOC_DMA_SIZE,
    REF_SOC_PLIC_BASE, REF_SOC_PLIC_DMA_SOURCE, REF_SOC_PLIC_SIZE, REF_SOC_PLIC_UART_SOURCE,
    REF_SOC_PLIC_VIRTIO_BLK_SOURCE, REF_SOC_UART_BASE, REF_SOC_UART_SIZE, REF_SOC_VIRTIO_BLK_BASE,
    REF_SOC_VIRTIO_BLK_SIZE,
};
use super::region::{AddressMap, AddressRegion, IrqBinding, MmioAperture, RegionKind, RegionMap};
use super::virt_devices::{
    aplic_mmio_read, aplic_mmio_write, clint_mmio_read, clint_mmio_reset, clint_mmio_write,
    plic_mmio_read, plic_mmio_write, HtifDevice, PlicGatewayDevice, TestSysconDevice,
    Uart16550Device, VirtioBlkDevice,
};
use super::{merge_warm_reset_kind, PlatformEvent, SecondaryHartResetPolicy};

/// Fixed native UART base address.
pub const SYSTEM_BUS_UART_BASE: u64 = 0x1000_0000;
/// Native SystemBus UART window.
pub const SYSTEM_BUS_UART_WINDOW: usize = 0x100;
/// Fixed native HTIF/tohost endpoint base address.
pub const SYSTEM_BUS_HTIF_BASE: u64 = 0x4000_8000;
/// Native HTIF endpoint span.
pub const SYSTEM_BUS_HTIF_SIZE: usize = 8;
/// SiFive CLINT window. ACLINT 1.0-rc4 packs one MSWI and one MTIMER here.
pub const SYSTEM_BUS_CLINT_BASE: u64 = 0x0200_0000;
/// Byte length of [`SYSTEM_BUS_CLINT_BASE`]. The window ends at `0x0200_C000`.
pub const SYSTEM_BUS_CLINT_SIZE: usize = CLINT_SIZE;
/// PLIC 1.0.0 window. One hart, context 0 machine and context 1 supervisor.
pub const SYSTEM_BUS_PLIC_BASE: u64 = 0x0C00_0000;
/// Byte length of the implemented [`SYSTEM_BUS_PLIC_BASE`] window.
pub const SYSTEM_BUS_PLIC_SIZE: usize = PLIC_SIZE;
/// Simulator-only level word for PLIC source 1. Bit 0. Not a PLIC register.
pub const SYSTEM_BUS_PLIC_GATEWAY: u64 = 0x4000_0000;
/// Total number of PLIC interrupt source IDs in the native Platform (`1..32` valid; `0` reserved).
pub const SYSTEM_BUS_PLIC_NUM_SOURCES: u32 = 32;
/// PLIC interrupt source ID wired to the in-tree native UART16550 (`QEMU virt` convention).
pub const SYSTEM_BUS_PLIC_UART_SOURCE: u32 = 10;
/// VirtIO-MMIO v2 block device (`virtio-blk`) base address (`QEMU virt` slot 0).
pub const SYSTEM_BUS_VIRTIO_BLK_BASE: u64 = 0x1000_1000;
/// Byte length of [`SYSTEM_BUS_VIRTIO_BLK_BASE`].
pub const SYSTEM_BUS_VIRTIO_BLK_SIZE: usize = VIRTIO_MMIO_SIZE;
/// PLIC interrupt source ID wired to the optional in-tree VirtIO-MMIO block device.
pub const SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE: u32 = 8;
/// SiFive Test Finisher (`sifive,test1`) syscon window base address (`QEMU virt` convention).
pub const SYSTEM_BUS_SYSCON_BASE: u64 = 0x0010_0000;
/// Byte length of [`SYSTEM_BUS_SYSCON_BASE`].
pub const SYSTEM_BUS_SYSCON_SIZE: usize = 0x1000;
/// SiFive Test Finisher command: failure (`(code << 16) | 0x3333`).
pub const SYSCON_FINISHER_FAIL: u32 = 0x3333;
/// SiFive Test Finisher command: clean poweroff (`0x5555`).
pub const SYSCON_FINISHER_PASS: u32 = 0x5555;
/// SiFive Test Finisher command: reboot/reset (`0x7777`).
pub const SYSCON_FINISHER_RESET: u32 = 0x7777;
/// M-level IMSIC doorbell aperture base (ADR-0008 §4.4).
pub const SYSTEM_BUS_IMSIC_M_BASE: u64 = 0x2400_0000;
/// Supervisor and guest IMSIC doorbell aperture base (ADR-0008 §4.4).
pub const SYSTEM_BUS_IMSIC_S_BASE: u64 = 0x2800_0000;
/// One IMSIC interrupt-file doorbell page.
pub const IMSIC_PAGE_SIZE: u64 = 0x1000;
/// Supervisor/guest doorbell stride per Hart (S page + 7 guest pages).
pub const IMSIC_S_HART_STRIDE: u64 = 0x8000;
/// Number of interrupt files per Hart in the doorbell map (M, S, 7 guest).
pub(crate) const IMSIC_FILES_PER_HART: usize = 9;
/// APLIC root M-domain control region base (ADR-0008 §5.1).
pub const SYSTEM_BUS_APLIC_ROOT_BASE: u64 = APLIC_ROOT_BASE;
/// APLIC supervisor child-domain control region base (ADR-0008 §5.1).
pub const SYSTEM_BUS_APLIC_S_BASE: u64 = APLIC_S_BASE;
/// Byte length of one APLIC domain control region.
pub const SYSTEM_BUS_APLIC_SIZE: usize = APLIC_DOMAIN_SIZE;

/// Which interrupt file a drained Platform deposit targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImsicFileKind {
    Machine,
    Supervisor,
    Guest(u8),
}

/// One non-empty per-file deposit bitset drained from the Platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImsicDeposit {
    pub(crate) hart: u32,
    pub(crate) file: ImsicFileKind,
    pub(crate) bits: [u64; 4],
}

mod backends;
mod config;
mod interrupts;
mod routing;
mod snapshot;

pub(crate) use backends::{HartSystemBusBackend, InboundSystemBusBackend};
#[cfg(test)]
pub(crate) use config::DeviceTimes;
pub(crate) use config::DueEventOutcome;
use config::{BuiltinSlotKind, MmioDeviceSlot, SlotBackend};
pub use config::{PresentedInterruptLines, SysconAction, SystemBusConfig};
use interrupts::InterruptController;
pub(crate) use snapshot::{
    expected_builtin_device_slots, DeviceSlotSnapshot, InterruptControllerSnapshot,
    InterruptSectionKind, SystemBusSnapshot,
};

/// System Bus connecting CPU, RAM, and pluggable [`MmioDevice`] peripherals.
pub struct SystemBus {
    pub(in crate::platform::bus) ram: RamSlot,
    pub(in crate::platform::bus) uart: Arc<Mutex<Uart16550>>,
    pub(in crate::platform::bus) regions: RegionMap,
    pub(in crate::platform::bus) address_map: AddressMap,
    pub(in crate::platform::bus) device_slots: Vec<MmioDeviceSlot>,
    pub(in crate::platform::bus) ram_base: u64,
    pub(in crate::platform::bus) ram_size: usize,
    pub(in crate::platform::bus) uart_base: u64,
    pub(in crate::platform::bus) uart_size: usize,
    pub(in crate::platform::bus) syscon_base: u64,
    pub(in crate::platform::bus) virtio_blk_base: u64,
    pub(in crate::platform::bus) virtio_blk_size: usize,
    pub(in crate::platform::bus) uart_slot_index: Option<usize>,
    pub(in crate::platform::bus) htif_slot_index: Option<usize>,
    pub(in crate::platform::bus) is_ruscv_virt: bool,
    pub(in crate::platform::bus) warm_reboot_on_syscon_reset: bool,
    /// Callback for HTIF write events (exit signal detection).
    pub(in crate::platform::bus) htif_write_callback: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    /// Callback for SiFive Test Finisher syscon poweroff/reset writes.
    pub(in crate::platform::bus) syscon_callback: Option<Arc<dyn Fn(SysconAction) + Send + Sync>>,
    /// Sink for additional `PlatformEvent` variants (`WatchdogReset`, `HartControl`).
    pub(in crate::platform::bus) platform_event_sink:
        Option<Arc<dyn Fn(PlatformEvent) + Send + Sync>>,
    /// device D4: the UART window's one publication sink.
    pub(in crate::platform::bus) uart_sink: Option<Arc<dyn Fn(u8) + Send + Sync>>,
    /// device D1/D3: selected TLM device targets (`None` on native route).
    pub(in crate::platform::bus) devices: Option<DevicePath>,
    /// Configured hart count (`1..=MAX_SMP_HARTS`).
    pub(in crate::platform::bus) num_harts: u32,
    /// AIA selection and guest-file count (construction metadata).
    pub(in crate::platform::bus) aia_mode: AiaMode,
    pub(in crate::platform::bus) aia_geilen: u8,
    /// Per-Hart transient IMSIC deposit bitsets, indexed [hart][M,S,G1..G7].
    pub(in crate::platform::bus) aia_deposits: Option<Vec<[[u64; 4]; IMSIC_FILES_PER_HART]>>,
    pub(in crate::platform::bus) clint: Clint,
    pub(in crate::platform::bus) clint_size: usize,
    pub(in crate::platform::bus) interrupts: InterruptController,
    /// Host/gateway level bitmask for PLIC sources `1..=63` (shared with `PlicGatewayDevice`).
    pub(in crate::platform::bus) plic_source_levels: Arc<AtomicU64>,
    /// Set when a Hart-origin MMIO write (or non-RAM AMO RMW) committed during the current turn.
    pub(in crate::platform::bus) last_mmio_write_committed: bool,
    /// Wrapping delta `virtual_time.wrapping_sub(clint.mtime)`.
    pub(in crate::platform::bus) virtual_time_bias: u64,
    /// Committed-write bookkeeping for the HTIF endpoint.
    pub(in crate::platform::bus) htif_committed_writes: u64,
    /// Quantum time-accounting state (`O`, `E`, `device_marked`, sync counter).
    pub(in crate::platform::bus) ledger: QuantumLedger,
    /// Opt-in structured MMIO trace sink (`None` = disabled).
    pub(in crate::platform::bus) mmio_trace: Option<Arc<dyn MmioTraceSink>>,
    /// Monotonic trace sequence number (incremented only when tracing is enabled).
    pub(in crate::platform::bus) mmio_trace_seq: u64,
    /// Opt-in stderr warnings for unmapped/faulted MMIO accesses.
    pub(in crate::platform::bus) warn_mmio: bool,
    /// Optional initiating PC / privilege metadata when diagnostics are enabled.
    pub(in crate::platform::bus) diag_ctx: DiagnosticContext,
    /// Pending in-run warm reset kind (`Software` or `Watchdog`) triggered by a guest write.
    pub(in crate::platform::bus) pending_warm_reset: Option<ResetKind>,
    #[cfg(test)]
    pub(in crate::platform::bus) device_times: Vec<DeviceTimes>,
}

impl SystemBus {
    pub fn new(
        ram: Arc<Mutex<SimpleMemory>>,
        uart: Arc<Mutex<Uart16550>>,
        ram_base: u64,
        ram_size: usize,
    ) -> Self {
        Self::with_config(SystemBusConfig::new(ram_base, ram_size), ram, uart)
    }

    /// Creates a `SystemBus` from an explicit [`SystemBusConfig`].
    pub fn with_config(
        config: SystemBusConfig,
        ram: Arc<Mutex<SimpleMemory>>,
        uart: Arc<Mutex<Uart16550>>,
    ) -> Self {
        Self::with_config_and_slot(
            config,
            RamSlot::native(ram, config.ram_base, config.ram_size),
            uart,
            None,
        )
    }

    /// Adds the selectable guest-RAM slot without changing [`Self::new`].
    #[cfg(test)]
    pub(crate) fn with_ram_slot(
        ram: RamSlot,
        uart: Arc<Mutex<Uart16550>>,
        ram_base: u64,
        ram_size: usize,
        devices: Option<DevicePath>,
    ) -> Self {
        Self::with_config_and_slot(SystemBusConfig::new(ram_base, ram_size), ram, uart, devices)
    }

    pub(crate) fn with_config_and_slot(
        config: SystemBusConfig,
        ram: RamSlot,
        uart: Arc<Mutex<Uart16550>>,
        devices: Option<DevicePath>,
    ) -> Self {
        Self::with_board(
            config,
            &BoardDescriptor::ruscv_virt(),
            ram,
            uart,
            devices,
            None,
            ResetKind::Por,
            true,
        )
        .expect("default ruscv-virt board descriptor must always validate")
    }

    /// Constructs a [`SystemBus`] from a [`BoardDescriptor`] and validates its
    /// disjoint [`AddressMap`], device sizes, and IRQ bindings.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_board(
        config: SystemBusConfig,
        board: &BoardDescriptor,
        ram: RamSlot,
        uart: Arc<Mutex<Uart16550>>,
        devices: Option<DevicePath>,
        virtio_blk: Option<VirtioMmioBlk>,
        reset_kind: ResetKind,
        allow_ram_first_match: bool,
    ) -> Result<Self, String> {
        Self::with_board_and_harts(
            config,
            board,
            ram,
            uart,
            devices,
            virtio_blk,
            reset_kind,
            allow_ram_first_match,
            1,
            AiaMode::None,
            0,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_board_and_harts(
        config: SystemBusConfig,
        board: &BoardDescriptor,
        ram: RamSlot,
        uart: Arc<Mutex<Uart16550>>,
        devices: Option<DevicePath>,
        virtio_blk: Option<VirtioMmioBlk>,
        reset_kind: ResetKind,
        allow_ram_first_match: bool,
        num_harts: u32,
        aia_mode: AiaMode,
        aia_geilen: u8,
        has_hypervisor: bool,
    ) -> Result<Self, String> {
        if num_harts == 0 || num_harts as usize > crate::memory::MAX_SMP_HARTS {
            return Err(format!(
                "invalid hart count {num_harts}; expected 1..={}",
                crate::memory::MAX_SMP_HARTS
            ));
        }
        let (clint, plic_base, plic_num_sources) = if board.is_ruscv_ref_soc() {
            (
                Clint::new(REF_SOC_CLINT_BASE, num_harts, 0),
                REF_SOC_PLIC_BASE,
                board.plic_num_sources(),
            )
        } else {
            (
                Clint::new(config.clint_base, num_harts, 0),
                config.plic_base,
                board.plic_num_sources(),
            )
        };
        let interrupts = if aia_mode.has_csrs() {
            let mode = if aia_mode.has_imsic() {
                AplicDeliveryMode::Msi
            } else {
                AplicDeliveryMode::Direct
            };
            InterruptController::Aplic(Box::new(Aplic::new(mode, num_harts, has_hypervisor)))
        } else {
            InterruptController::Plic(Plic::new(plic_base, plic_num_sources, num_harts * 2))
        };
        let plic_source_levels = Arc::new(AtomicU64::new(0));
        let mut regions = config.build_region_map();
        let mut raw_slots: Vec<MmioDeviceSlot> = Vec::new();
        let uart_base = if board.is_ruscv_ref_soc() {
            REF_SOC_UART_BASE
        } else {
            config.uart_base
        };
        let uart_size = if board.is_ruscv_ref_soc() {
            REF_SOC_UART_SIZE
        } else {
            config.uart_size
        };
        let clint_size = if board.is_ruscv_ref_soc() {
            REF_SOC_CLINT_SIZE
        } else {
            config.clint_size
        };
        let virtio_blk_base = if board.is_ruscv_ref_soc() {
            REF_SOC_VIRTIO_BLK_BASE
        } else {
            config.virtio_blk_base
        };
        let virtio_blk_size = if board.is_ruscv_ref_soc() {
            REF_SOC_VIRTIO_BLK_SIZE
        } else {
            config.virtio_blk_size
        };

        if board.is_ruscv_virt() {
            raw_slots.push(MmioDeviceSlot {
                device: SlotBackend::Device(Mutex::new(Box::new(TestSysconDevice::new(
                    config.syscon_size as u64,
                )))),
                builtin: BuiltinSlotKind::TestSyscon,
                base: config.syscon_base,
                size: config.syscon_size as u64,
                dma_policy: DmaPolicy::None,
                irq_bindings: Vec::new(),
                last_irq_mask: 0,
            });
            raw_slots.push(MmioDeviceSlot {
                device: SlotBackend::DirectClint,
                builtin: BuiltinSlotKind::Clint,
                base: config.clint_base,
                size: config.clint_size as u64,
                dma_policy: DmaPolicy::None,
                irq_bindings: Vec::new(),
                last_irq_mask: 0,
            });
            if aia_mode.has_csrs() {
                raw_slots.push(MmioDeviceSlot {
                    device: SlotBackend::DirectAplicRoot,
                    builtin: BuiltinSlotKind::Aplic,
                    base: SYSTEM_BUS_APLIC_ROOT_BASE,
                    size: APLIC_DOMAIN_SIZE as u64,
                    dma_policy: DmaPolicy::None,
                    irq_bindings: Vec::new(),
                    last_irq_mask: 0,
                });
                raw_slots.push(MmioDeviceSlot {
                    device: SlotBackend::DirectAplicSupervisor,
                    builtin: BuiltinSlotKind::Aplic,
                    base: SYSTEM_BUS_APLIC_S_BASE,
                    size: APLIC_DOMAIN_SIZE as u64,
                    dma_policy: DmaPolicy::None,
                    irq_bindings: Vec::new(),
                    last_irq_mask: 0,
                });
            } else {
                raw_slots.push(MmioDeviceSlot {
                    device: SlotBackend::DirectPlic,
                    builtin: BuiltinSlotKind::Plic,
                    base: config.plic_base,
                    size: config.plic_size as u64,
                    dma_policy: DmaPolicy::None,
                    irq_bindings: Vec::new(),
                    last_irq_mask: 0,
                });
            }
            raw_slots.push(MmioDeviceSlot {
                device: SlotBackend::Device(Mutex::new(Box::new(Uart16550Device::new(
                    uart.clone(),
                    config.uart_base,
                    config.uart_size,
                )))),
                builtin: BuiltinSlotKind::Uart16550,
                base: config.uart_base,
                size: config.uart_size as u64,
                dma_policy: DmaPolicy::None,
                irq_bindings: vec![IrqBinding {
                    local_irq_bit: 0,
                    plic_source: SYSTEM_BUS_PLIC_UART_SOURCE,
                }],
                last_irq_mask: 0,
            });
            if let Some(blk) = virtio_blk {
                regions.enable_virtio_blk();
                raw_slots.push(MmioDeviceSlot {
                    device: SlotBackend::Device(Mutex::new(Box::new(VirtioBlkDevice::new(
                        blk,
                        config.virtio_blk_size,
                    )))),
                    builtin: BuiltinSlotKind::VirtioBlk,
                    base: config.virtio_blk_base,
                    size: config.virtio_blk_size as u64,
                    dma_policy: DmaPolicy::RamOnly,
                    irq_bindings: vec![IrqBinding {
                        local_irq_bit: 0,
                        plic_source: SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE,
                    }],
                    last_irq_mask: 0,
                });
            }
            raw_slots.push(MmioDeviceSlot {
                device: SlotBackend::Device(Mutex::new(Box::new(PlicGatewayDevice::new(
                    plic_source_levels.clone(),
                )))),
                builtin: BuiltinSlotKind::PlicGateway,
                base: config.gateway_base,
                size: 4,
                dma_policy: DmaPolicy::None,
                irq_bindings: vec![IrqBinding {
                    local_irq_bit: 0,
                    plic_source: 1,
                }],
                last_irq_mask: 0,
            });
            raw_slots.push(MmioDeviceSlot {
                device: SlotBackend::Device(Mutex::new(Box::new(HtifDevice::new()))),
                builtin: BuiltinSlotKind::Htif,
                base: config.htif_base,
                size: config.htif_size as u64,
                dma_policy: DmaPolicy::None,
                irq_bindings: Vec::new(),
                last_irq_mask: 0,
            });
        } else if board.is_ruscv_ref_soc() {
            board.validate_builtin_ruscv_ref_soc()?;
            let boot_rom_bytes = board
                .boot_rom()
                .cloned()
                .ok_or_else(|| "ruscv-ref-soc requires a BootRom image".to_string())?;
            let boot_rom = BootRom::new(boot_rom_bytes)?;
            let boot_flash_bytes = board
                .boot_flash()
                .cloned()
                .unwrap_or_else(|| Arc::from(&[][..]));
            let boot_flash = BootFlash::new(boot_flash_bytes)?;
            let secondary_running = matches!(
                board.secondary_hart_reset_policy(),
                SecondaryHartResetPolicy::AllRunnableAtReset
            );
            let reset_vec = board.reset_vector().unwrap_or(REF_SOC_BOOT_ROM_BASE);
            let crg = CrgSyscon::new(
                num_harts,
                reset_vec,
                board.boot_straps(),
                secondary_running,
                reset_kind,
            )?;

            raw_slots.push(MmioDeviceSlot {
                device: SlotBackend::Device(Mutex::new(Box::new(boot_rom))),
                builtin: BuiltinSlotKind::None,
                base: REF_SOC_BOOT_ROM_BASE,
                size: REF_SOC_BOOT_ROM_SIZE as u64,
                dma_policy: DmaPolicy::None,
                irq_bindings: Vec::new(),
                last_irq_mask: 0,
            });
            raw_slots.push(MmioDeviceSlot {
                device: SlotBackend::Device(Mutex::new(Box::new(crg))),
                builtin: BuiltinSlotKind::None,
                base: REF_SOC_CRG_SYSCON_BASE,
                size: REF_SOC_CRG_SYSCON_SIZE as u64,
                dma_policy: DmaPolicy::None,
                irq_bindings: Vec::new(),
                last_irq_mask: 0,
            });
            raw_slots.push(MmioDeviceSlot {
                device: SlotBackend::DirectClint,
                builtin: BuiltinSlotKind::Clint,
                base: REF_SOC_CLINT_BASE,
                size: REF_SOC_CLINT_SIZE as u64,
                dma_policy: DmaPolicy::None,
                irq_bindings: Vec::new(),
                last_irq_mask: 0,
            });
            raw_slots.push(MmioDeviceSlot {
                device: SlotBackend::DirectPlic,
                builtin: BuiltinSlotKind::Plic,
                base: REF_SOC_PLIC_BASE,
                size: REF_SOC_PLIC_SIZE as u64,
                dma_policy: DmaPolicy::None,
                irq_bindings: Vec::new(),
                last_irq_mask: 0,
            });
            raw_slots.push(MmioDeviceSlot {
                device: SlotBackend::Device(Mutex::new(Box::new(Uart16550Device::new(
                    uart.clone(),
                    REF_SOC_UART_BASE,
                    REF_SOC_UART_SIZE,
                )))),
                builtin: BuiltinSlotKind::Uart16550,
                base: REF_SOC_UART_BASE,
                size: REF_SOC_UART_SIZE as u64,
                dma_policy: DmaPolicy::None,
                irq_bindings: vec![IrqBinding {
                    local_irq_bit: 0,
                    plic_source: REF_SOC_PLIC_UART_SOURCE,
                }],
                last_irq_mask: 0,
            });
            if let Some(blk) = virtio_blk {
                regions.enable_virtio_blk();
                raw_slots.push(MmioDeviceSlot {
                    device: SlotBackend::Device(Mutex::new(Box::new(VirtioBlkDevice::new(
                        blk,
                        REF_SOC_VIRTIO_BLK_SIZE,
                    )))),
                    builtin: BuiltinSlotKind::VirtioBlk,
                    base: REF_SOC_VIRTIO_BLK_BASE,
                    size: REF_SOC_VIRTIO_BLK_SIZE as u64,
                    dma_policy: DmaPolicy::RamOnly,
                    irq_bindings: vec![IrqBinding {
                        local_irq_bit: 0,
                        plic_source: REF_SOC_PLIC_VIRTIO_BLK_SOURCE,
                    }],
                    last_irq_mask: 0,
                });
            }
            raw_slots.push(MmioDeviceSlot {
                device: SlotBackend::Device(Mutex::new(Box::new(RefDmaAccel::new()))),
                builtin: BuiltinSlotKind::None,
                base: REF_SOC_DMA_BASE,
                size: REF_SOC_DMA_SIZE as u64,
                dma_policy: DmaPolicy::RamOnly,
                irq_bindings: vec![IrqBinding {
                    local_irq_bit: 0,
                    plic_source: REF_SOC_PLIC_DMA_SOURCE,
                }],
                last_irq_mask: 0,
            });
            raw_slots.push(MmioDeviceSlot {
                device: SlotBackend::Device(Mutex::new(Box::new(boot_flash))),
                builtin: BuiltinSlotKind::None,
                base: REF_SOC_BOOT_FLASH_BASE,
                size: REF_SOC_BOOT_FLASH_SIZE as u64,
                dma_policy: DmaPolicy::None,
                irq_bindings: Vec::new(),
                last_irq_mask: 0,
            });
        } else {
            for reg in board.devices() {
                let device = (reg.factory)().map_err(|err| {
                    format!(
                        "board '{}' device '{}' factory failed: {err}",
                        board.id(),
                        reg.name
                    )
                })?;
                if device.size() != reg.size {
                    return Err(format!(
                        "board '{}' device '{}' reported size {:#x} != registered size {:#x}",
                        board.id(),
                        reg.name,
                        device.size(),
                        reg.size
                    ));
                }
                raw_slots.push(MmioDeviceSlot {
                    device: SlotBackend::Device(Mutex::new(device)),
                    builtin: BuiltinSlotKind::None,
                    base: reg.base,
                    size: reg.size,
                    dma_policy: reg.dma_policy,
                    irq_bindings: reg.irq_bindings.clone(),
                    last_irq_mask: 0,
                });
            }
        }

        // Apply initial reset kind to custom board factory-built devices.
        // Built-in `ruscv-virt` peripherals are freshly constructed by callers
        // (and `SystemBus::new` callers may have pre-attached callbacks or RX
        // bytes to the passed-in `Arc<Mutex<Uart16550>>`).
        for slot in &mut raw_slots {
            if let Some(dev) = slot.device_mut() {
                if !board.is_ruscv_virt() {
                    dev.reset(reset_kind);
                }
                slot.last_irq_mask = dev.irq_mask();
            }
        }

        // Sort device slots by ascending base address so `AddressMap` slot
        // indices and `on_time` admission order are both deterministic.
        raw_slots.sort_by_key(|s| s.base);

        let apertures: Vec<MmioAperture> = raw_slots
            .iter()
            .enumerate()
            .map(|(slot_index, s)| MmioAperture {
                base: s.base,
                size: s.size,
                name: s.device_name(),
                slot_index,
                irq_bindings: s.irq_bindings.clone(),
            })
            .collect();

        let address_map = AddressMap::build(
            config.ram_base,
            config.ram_size,
            plic_num_sources,
            allow_ram_first_match && board.is_ruscv_virt(),
            apertures,
        )
        .map_err(|e| e.to_string())?;

        let uart_slot_index = raw_slots
            .iter()
            .position(|s| s.builtin == BuiltinSlotKind::Uart16550);
        let htif_slot_index = raw_slots
            .iter()
            .position(|s| s.builtin == BuiltinSlotKind::Htif);

        let mut bus = Self {
            ram,
            uart,
            regions,
            address_map,
            device_slots: raw_slots,
            ram_base: config.ram_base,
            ram_size: config.ram_size,
            uart_base,
            uart_size,
            syscon_base: config.syscon_base,
            virtio_blk_base,
            virtio_blk_size,
            uart_slot_index,
            htif_slot_index,
            is_ruscv_virt: board.is_ruscv_virt(),
            warm_reboot_on_syscon_reset: board.warm_reboot_on_syscon_reset(),
            htif_write_callback: None,
            syscon_callback: None,
            platform_event_sink: None,
            uart_sink: None,
            devices,
            num_harts,
            aia_mode,
            aia_geilen,
            aia_deposits: aia_mode
                .has_imsic()
                .then(|| vec![[[0u64; 4]; IMSIC_FILES_PER_HART]; num_harts as usize]),
            clint,
            clint_size,
            interrupts,
            plic_source_levels,
            last_mmio_write_committed: false,
            virtual_time_bias: 0,
            htif_committed_writes: 0,
            ledger: QuantumLedger::new(),
            mmio_trace: None,
            mmio_trace_seq: 0,
            warn_mmio: false,
            diag_ctx: DiagnosticContext::default(),
            pending_warm_reset: None,
            #[cfg(test)]
            device_times: Vec::new(),
        };
        bus.reconcile_all_plic_sources();
        Ok(bus)
    }

    /// Returns the declarative legacy address-region map for this bus.
    pub fn regions(&self) -> &RegionMap {
        &self.regions
    }

    /// Returns the validated sorted disjoint [`AddressMap`] for this bus.
    pub fn address_map(&self) -> &AddressMap {
        &self.address_map
    }

    /// Installs an opt-in structured [`MmioTraceSink`].
    pub fn set_mmio_trace_sink(&mut self, sink: Option<Arc<dyn MmioTraceSink>>) {
        self.mmio_trace = sink;
    }

    /// Enables or disables structured stderr warnings on unmapped/faulted MMIO accesses.
    pub fn set_warn_mmio(&mut self, enabled: bool) {
        self.warn_mmio = enabled;
    }

    /// Returns `true` when either MMIO tracing or MMIO warning diagnostics are active.
    pub fn diagnostics_enabled(&self) -> bool {
        self.mmio_trace.is_some() || self.warn_mmio
    }

    /// Supplies initiating PC and privilege provenance for diagnostics.
    pub(crate) fn set_diagnostic_context(&mut self, ctx: DiagnosticContext) {
        self.diag_ctx = ctx;
    }

    /// Installs the sink for `WatchdogReset` and `HartControl` platform events.
    pub(crate) fn set_platform_event_sink<F>(&mut self, sink: F)
    where
        F: Fn(PlatformEvent) + Send + Sync + 'static,
    {
        self.platform_event_sink = Some(Arc::new(sink));
    }

    /// Drains any pending in-run warm reset kind (`Software` or `Watchdog`)
    /// triggered by a guest MMIO write.
    pub(crate) fn take_pending_warm_reset(&mut self) -> Option<ResetKind> {
        self.pending_warm_reset.take()
    }

    /// Returns the earliest armed `next_deadline()` across all registered devices.
    #[inline]
    pub fn next_device_deadline(&self) -> Option<u64> {
        if self.is_ruscv_virt {
            return None;
        }
        self.device_slots
            .iter()
            .filter_map(|s| s.next_deadline())
            .min()
    }

    /// Returns the earliest armed `next_deadline()` without taking per-slot mutex locks.
    #[inline]
    pub(crate) fn next_device_deadline_mut(&mut self) -> Option<u64> {
        if self.is_ruscv_virt {
            return None;
        }
        self.device_slots
            .iter_mut()
            .filter_map(|s| s.device_mut().and_then(|d| d.next_deadline()))
            .min()
    }

    /// Returns `true` when any registered device has a deadline `<= now_tick`.
    #[inline]
    pub fn has_due_device_deadline(&self, now_tick: u64) -> bool {
        if self.is_ruscv_virt {
            return false;
        }
        self.device_slots
            .iter()
            .any(|s| s.next_deadline().is_some_and(|d| d <= now_tick))
    }

    /// Admits all due `MmioDevice::on_time(now_tick, ctx)` callbacks in
    /// ascending `AddressMap` base-address order, enforcing post-call deadline
    /// progression and reconciling each device's bound PLIC lines immediately.
    pub(crate) fn admit_due_events(
        &mut self,
        now_tick: u64,
    ) -> Result<DueEventOutcome, (&'static str, PhysicalBackendError)> {
        if self.is_ruscv_virt {
            return Ok(DueEventOutcome::default());
        }
        let mut outcome = DueEventOutcome::default();
        let mut all_emitted = Vec::new();
        let num_slots = self.device_slots.len();
        for slot_idx in 0..num_slots {
            let Some(due) = self.device_slots[slot_idx]
                .device_mut()
                .map(|d| d.next_deadline().is_some_and(|t| t <= now_tick))
            else {
                continue;
            };
            if !due {
                continue;
            }
            let dev_name = self.device_slots[slot_idx]
                .device_mut()
                .expect("checked above")
                .name();
            let cur_mtime = self.mtime();
            let cur_vtime = self.virtual_time();
            let dma_policy = self.device_slots[slot_idx].dma_policy;
            let mut emitted = Vec::new();
            let res = {
                let dma = (dma_policy == DmaPolicy::RamOnly)
                    .then(|| DmaPort::new(&self.ram, self.ram_base, self.ram_size));
                let mut sink = |ev: PlatformEvent| emitted.push(ev);
                let mut ctx = BusAccessContext::new(None, cur_mtime, cur_vtime, &mut sink, dma);
                self.device_slots[slot_idx]
                    .device_mut()
                    .expect("checked above")
                    .on_time(now_tick, &mut ctx)
            };
            if let Err(err) = res {
                return Err((dev_name, err));
            }
            if let Some(next) = self.device_slots[slot_idx]
                .device_mut()
                .and_then(|d| d.next_deadline())
            {
                if next <= now_tick {
                    return Err((
                        dev_name,
                        PhysicalBackendError::protocol(format!(
                            "device '{dev_name}' returned non-advancing deadline {next} at tick {now_tick}"
                        )),
                    ));
                }
            }
            self.reconcile_device_irqs(slot_idx);
            if self.warm_reboot_on_syscon_reset {
                all_emitted.extend(emitted);
            } else {
                let emitted_outcome = self.publish_emitted_events(emitted, true);
                if emitted_outcome.has_terminal_event {
                    outcome.has_terminal_event = true;
                }
                if let Some(kind) = emitted_outcome.warm_reset {
                    outcome.warm_reset = merge_warm_reset_kind(outcome.warm_reset, kind);
                    // `publish_emitted_events` already ran `apply_warm_reset`;
                    // remaining slots belong to the pre-reset instant.
                    self.pending_warm_reset = None;
                    break;
                }
            }
        }
        if self.warm_reboot_on_syscon_reset && !all_emitted.is_empty() {
            outcome = self.publish_emitted_events(all_emitted, true);
            if outcome.warm_reset.is_some() {
                self.pending_warm_reset = None;
            }
        }
        if let Some(mem) = self.ram.native_memory() {
            if let Ok(ram) = mem.lock() {
                ram.clear_remote_reservation_invalidated();
            }
        }
        Ok(outcome)
    }

    /// Drains every non-empty per-file deposit bitset and clears it.
    pub(crate) fn take_imsic_deposits(&mut self) -> Vec<ImsicDeposit> {
        let Some(deposits) = self.aia_deposits.as_mut() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (hart, files) in deposits.iter_mut().enumerate() {
            for (index, words) in files.iter_mut().enumerate() {
                if words.iter().any(|&word| word != 0) {
                    let file = match index {
                        0 => ImsicFileKind::Machine,
                        1 => ImsicFileKind::Supervisor,
                        other => ImsicFileKind::Guest((other - 1) as u8),
                    };
                    out.push(ImsicDeposit {
                        hart: hart as u32,
                        file,
                        bits: std::mem::take(words),
                    });
                }
            }
        }
        out
    }

    /// True when all transient IMSIC deposit bitsets are empty.
    pub(crate) fn imsic_deposits_empty(&self) -> bool {
        self.aia_deposits.as_ref().is_none_or(|deposits| {
            deposits
                .iter()
                .all(|files| files.iter().all(|words| words.iter().all(|&w| w == 0)))
        })
    }

    /// Test-only direct injection of a transient deposit bit.
    #[cfg(test)]
    pub(crate) fn inject_imsic_deposit_for_test(
        &mut self,
        hart: usize,
        file: usize,
        word: usize,
        bit: u32,
    ) {
        if let Some(deposits) = self.aia_deposits.as_mut() {
            deposits[hart][file][word] |= 1u64 << bit;
        }
    }

    /// Executes an in-run warm SoC reset (`ResetKind::Software` or
    /// `ResetKind::Watchdog`): resets `mtime` to `0` while preserving monotonic
    /// `virtual_time` via `virtual_time_bias`, resets `CLINT`, `PLIC`, all
    /// registered devices with `kind`, and clears RAM coherence state
    /// (reservation watches and dirty-page log).
    pub(crate) fn apply_warm_reset(&mut self, kind: ResetKind) {
        let old_vtime = self.virtual_time();
        clint_mmio_reset(&mut self.clint);
        self.virtual_time_bias = old_vtime;
        self.ledger.reanchor(0);
        self.interrupts.reset();
        self.plic_source_levels.store(0, Ordering::Relaxed);
        if let Some(deposits) = self.aia_deposits.as_mut() {
            for files in deposits.iter_mut() {
                for words in files.iter_mut() {
                    *words = [0; 4];
                }
            }
        }
        self.htif_committed_writes = 0;
        if let Some(mem) = self.ram.native_memory() {
            if let Ok(ram) = mem.lock() {
                ram.clear_coherence_state();
            }
        }
        for slot in &mut self.device_slots {
            if let Some(dev) = slot.device_mut() {
                dev.reset(kind);
                slot.last_irq_mask = dev.irq_mask();
            }
        }
        self.reconcile_all_plic_sources();
    }

    /// `mtime` in the native CLINT. Reset is 0 (ACLINT 1.0-rc4 line 198).
    #[inline]
    pub fn mtime(&self) -> u64 {
        self.clint.read_mtime()
    }

    /// Monotonic committed scheduling virtual time in Platform ticks.
    #[inline]
    pub fn virtual_time(&self) -> u64 {
        self.mtime().wrapping_add(self.virtual_time_bias)
    }

    /// Monotonic local scheduling virtual time (`virtual_time + local_offset`).
    #[cfg(feature = "capi")]
    pub(crate) fn local_virtual_time(&self) -> u64 {
        self.virtual_time().wrapping_add(self.ledger.local_offset())
    }

    /// Interrupt lines presented to `hart_id` (`0..num_harts`).
    #[inline]
    pub fn interrupt_lines_for_hart(&self, hart_id: u32) -> PresentedInterruptLines {
        let msip = self
            .clint
            .read_msip(hart_id)
            .is_some_and(|value| value & 1 != 0);
        let mtime = self.clint.read_mtime();
        let mtip = self
            .clint
            .read_mtimecmp(hart_id)
            .is_some_and(|compare| mtime >= compare);
        let (meip, seip) = self.interrupts.lines_for_hart(hart_id);
        PresentedInterruptLines {
            msip,
            mtip,
            meip,
            seip,
        }
    }

    #[inline]
    pub fn machine_interrupt_lines(&self) -> PresentedInterruptLines {
        self.interrupt_lines_for_hart(0)
    }

    /// Configured hart count on this bus.
    #[inline]
    pub fn num_harts(&self) -> u32 {
        self.num_harts
    }

    /// `mtimecmp` register for `hart_id`. Reset is all-ones.
    #[inline]
    pub fn mtimecmp_for_hart(&self, hart_id: u32) -> Option<u64> {
        self.clint.read_mtimecmp(hart_id)
    }

    /// Drains whether a Hart-origin MMIO write (or non-RAM AMO RMW) committed
    /// since the last turn start.
    #[inline]
    pub(crate) fn take_mmio_write_committed(&mut self) -> bool {
        std::mem::take(&mut self.last_mmio_write_committed)
    }

    /// Add one tick. Does not touch `mcycle` or `minstret`.
    #[inline]
    pub fn advance_mtime(&mut self) {
        self.clint.advance_one_tick();
        self.ledger.reanchor(self.clint.read_mtime());
    }

    /// quantum D3: the Hart's local offset `O` in Platform ticks.
    pub(crate) fn local_offset(&self) -> u64 {
        self.ledger.local_offset()
    }

    /// quantum D11: this turn's local time measured from the anchor `E`.
    pub(crate) fn turn_local_base(&self) -> u64 {
        self.ledger.turn_local_base(self.mtime())
    }

    #[cfg(test)]
    pub(crate) fn anchor(&self) -> u64 {
        self.ledger.anchor()
    }

    pub(crate) fn begin_transport_turn(&mut self) {
        self.last_mmio_write_committed = false;
        self.ledger.begin_transport_turn();
    }

    pub(crate) fn device_marked(&self) -> bool {
        self.ledger.device_marked()
    }

    #[cfg(test)]
    pub(crate) fn take_mtime_store(&mut self) -> Option<u64> {
        self.ledger.take_mtime_store()
    }

    #[cfg(test)]
    pub(crate) fn seed_local_offset(&mut self, offset: u64) {
        self.ledger.seed_local_offset(offset);
    }

    #[cfg(test)]
    pub(crate) fn seed_turn_mark(&mut self) {
        self.ledger.seed_turn_mark();
    }

    #[cfg(test)]
    pub(crate) fn flush_local_time_for_test(&mut self) {
        self.ledger.flush_local_time(&mut self.clint);
    }

    pub(crate) fn quantum_syncs(&self) -> u64 {
        self.ledger.quantum_syncs()
    }

    pub(crate) fn accumulate_local_offset(
        &mut self,
        advance: u64,
        checked: bool,
    ) -> Result<(), String> {
        let vtime = self.virtual_time();
        self.ledger.accumulate_local_offset(
            &self.clint,
            vtime,
            self.virtual_time_bias,
            advance,
            checked,
        )
    }

    pub(crate) fn commit_local_time(&mut self, count: bool) -> bool {
        self.ledger.commit_local_time(&mut self.clint, count)
    }

    /// Hart 0 compare. Reset is all-ones.
    #[inline]
    pub fn mtimecmp(&self) -> Option<u64> {
        self.clint.read_mtimecmp(0)
    }

    /// Idle-jump `mtime`. Does not tick `mcycle` or `minstret`.
    #[inline]
    pub fn set_mtime(&mut self, value: u64) {
        self.clint.write_mtime(value);
        self.ledger.reanchor(self.clint.read_mtime());
    }

    /// Advance committed `mtime` by `ticks` (wrapping) for a native zero-delay
    /// fast-path batch, keeping `anchor` synchronized.
    #[inline]
    pub(crate) fn advance_mtime_by_wrapping(&mut self, ticks: u64) {
        let next = self.clint.read_mtime().wrapping_add(ticks);
        self.clint.write_mtime(next);
        self.ledger.reanchor(next);
    }

    /// Configured guest-RAM physical base address and byte size.
    pub(crate) fn ram_window(&self) -> (u64, usize) {
        (self.ram_base, self.ram_size)
    }

    /// Set callback for HTIF write events.
    pub fn set_htif_write_callback<F>(&mut self, callback: F)
    where
        F: Fn(u64) + Send + Sync + 'static,
    {
        self.htif_write_callback = Some(Arc::new(callback));
    }

    /// Installs the single Platform sink for SiFive Test Finisher writes.
    pub fn set_syscon_callback<F>(&mut self, callback: F)
    where
        F: Fn(SysconAction) + Send + Sync + 'static,
    {
        self.syscon_callback = Some(Arc::new(callback));
    }

    /// Attaches an in-tree VirtIO-MMIO block device at [`SYSTEM_BUS_VIRTIO_BLK_BASE`]
    /// wired to PLIC source [`SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE`].
    pub fn set_virtio_blk(&mut self, device: VirtioMmioBlk) {
        self.regions.enable_virtio_blk();
        let slot = MmioDeviceSlot {
            device: SlotBackend::Device(Mutex::new(Box::new(VirtioBlkDevice::new(
                device,
                self.virtio_blk_size,
            )))),
            builtin: BuiltinSlotKind::VirtioBlk,
            base: self.virtio_blk_base,
            size: self.virtio_blk_size as u64,
            dma_policy: DmaPolicy::RamOnly,
            irq_bindings: vec![IrqBinding {
                local_irq_bit: 0,
                plic_source: SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE,
            }],
            last_irq_mask: 0,
        };
        if let Some(existing) = self
            .device_slots
            .iter_mut()
            .find(|s| s.builtin == BuiltinSlotKind::VirtioBlk)
        {
            *existing = slot;
        } else {
            self.device_slots.push(slot);
            self.device_slots.sort_by_key(|s| s.base);
            self.uart_slot_index = self
                .device_slots
                .iter()
                .position(|s| s.builtin == BuiltinSlotKind::Uart16550);
            self.htif_slot_index = self
                .device_slots
                .iter()
                .position(|s| s.builtin == BuiltinSlotKind::Htif);
            let apertures: Vec<MmioAperture> = self
                .device_slots
                .iter()
                .enumerate()
                .map(|(slot_index, s)| MmioAperture {
                    base: s.base,
                    size: s.size,
                    name: s.device_name(),
                    slot_index,
                    irq_bindings: s.irq_bindings.clone(),
                })
                .collect();
            self.address_map = AddressMap::build(
                self.ram_base,
                self.ram_size,
                self.address_map.num_plic_sources(),
                self.address_map.allow_ram_first_match(),
                apertures,
            )
            .expect("adding virtio-blk to ruscv-virt must remain disjoint");
        }
        if let Some(idx) = self
            .device_slots
            .iter()
            .position(|s| s.builtin == BuiltinSlotKind::VirtioBlk)
        {
            self.reconcile_device_irqs(idx);
        }
    }

    /// Installs the UART window's one publication sink (device D4).
    pub(crate) fn set_uart_sink<F>(&mut self, sink: F)
    where
        F: Fn(u8) + Send + Sync + 'static,
    {
        self.uart_sink = Some(Arc::new(sink));
    }

    pub(in crate::platform::bus) fn publish_uart(&self, byte: u8) {
        if let Some(sink) = &self.uart_sink {
            sink(byte);
        }
    }

    pub(in crate::platform::bus) fn publish_htif_write(&mut self, value: u64) {
        if let Some(callback) = &self.htif_write_callback {
            callback(value);
        }
        self.htif_committed_writes += 1;
    }

    pub(in crate::platform::bus) fn publish_emitted_events(
        &mut self,
        events: Vec<PlatformEvent>,
        reset_immediately: bool,
    ) -> DueEventOutcome {
        let mut outcome = DueEventOutcome::default();
        let batch_has_poweroff = self.warm_reboot_on_syscon_reset
            && events.iter().any(PlatformEvent::is_poweroff_or_htif_exit);
        for event in events {
            let is_terminal = if self.warm_reboot_on_syscon_reset {
                event.is_poweroff_or_htif_exit()
            } else {
                event.terminal_exit_code().is_some()
            };
            if is_terminal {
                outcome.has_terminal_event = true;
            }
            match event {
                PlatformEvent::UartTransmit(byte) => self.publish_uart(byte),
                PlatformEvent::HtifWrite(value) => {
                    self.publish_htif_write(value);
                }
                PlatformEvent::SysconPoweroff(code) => {
                    if let Some(cb) = &self.syscon_callback {
                        cb(SysconAction::Poweroff(code));
                    }
                }
                PlatformEvent::SysconReset => {
                    if self.warm_reboot_on_syscon_reset {
                        if !batch_has_poweroff {
                            outcome.warm_reset =
                                merge_warm_reset_kind(outcome.warm_reset, ResetKind::Software);
                        }
                    } else if let Some(cb) = &self.syscon_callback {
                        cb(SysconAction::Reset);
                    }
                }
                PlatformEvent::WatchdogReset => {
                    if !batch_has_poweroff {
                        outcome.warm_reset =
                            merge_warm_reset_kind(outcome.warm_reset, ResetKind::Watchdog);
                    }
                    if let Some(sink) = &self.platform_event_sink {
                        sink(PlatformEvent::WatchdogReset);
                    }
                }
                PlatformEvent::HartControl(action) => {
                    if let Some(sink) = &self.platform_event_sink {
                        sink(PlatformEvent::HartControl(action));
                    }
                }
            }
        }
        if batch_has_poweroff {
            self.pending_warm_reset = None;
            return outcome;
        }
        if let Some(kind) = outcome.warm_reset {
            if reset_immediately {
                self.apply_warm_reset(kind);
            } else {
                // Defer the bus reset until the originating guest turn finishes
                // charging its tick so post-reset `mtime` starts at `0`.
                self.pending_warm_reset = merge_warm_reset_kind(self.pending_warm_reset, kind);
            }
        }
        outcome
    }

    pub(in crate::platform::bus) fn finish_device(
        &mut self,
        outcome: DeviceOutcome,
        initiator: BlockingInitiator,
        address: u64,
    ) -> PhysicalBackendResult {
        let DeviceOutcome {
            response,
            event,
            delay,
        } = outcome;
        #[cfg(test)]
        self.record_device_times();
        self.ram
            .charge_device_delay(address, delay, initiator == BlockingInitiator::Hart)?;
        #[cfg(test)]
        self.record_device_times();
        match event {
            Some(BlockingDeviceEvent::UartTransmit(byte)) => self.publish_uart(byte),
            Some(BlockingDeviceEvent::HtifWrite(value)) => self.publish_htif_write(value),
            None => {}
        }
        if response.is_ok()
            && self.regions.contains_kind(RegionKind::Uart, address, 1)
            && !self.uart_typed_access_refused()
        {
            self.reconcile_in_tree_uart_irq();
        }
        response
    }

    #[cfg(test)]
    pub(in crate::platform::bus) fn record_device_times(&mut self) {
        self.device_times.push(DeviceTimes {
            committed: self.mtime(),
            local_offset: self.ledger.local_offset(),
            pending_ticks: self.ram.pending_transport_ticks(),
        });
    }

    #[cfg(test)]
    pub(crate) fn take_device_times(&mut self) -> Vec<DeviceTimes> {
        std::mem::take(&mut self.device_times)
    }

    /// Returns the HTIF endpoint's committed-write version.
    pub fn htif_committed_write_version(&self) -> u64 {
        self.htif_committed_writes
    }

    pub(in crate::platform::bus) fn uart_typed_access_refused(&self) -> bool {
        self.devices
            .as_ref()
            .is_some_and(DevicePath::uart_window_is_host_served)
    }

    pub(in crate::platform::bus) fn plic_source_effective_level(&self, source_id: u32) -> bool {
        let num_sources = self.interrupts.num_sources();
        if source_id == 0 || source_id >= num_sources {
            return false;
        }
        let host_or_gw = source_id < 64
            && ((self.plic_source_levels.load(Ordering::Relaxed) >> source_id) & 1 != 0);
        if host_or_gw {
            return true;
        }
        if self.is_ruscv_virt && source_id == SYSTEM_BUS_PLIC_UART_SOURCE {
            return !self.uart_typed_access_refused()
                && self.uart.lock().is_ok_and(|u| u.interrupt_pending());
        }
        for slot in &self.device_slots {
            if slot.last_irq_mask == 0 {
                continue;
            }
            for binding in &slot.irq_bindings {
                if binding.plic_source == source_id
                    && (slot.last_irq_mask >> binding.local_irq_bit) & 1 != 0
                {
                    return true;
                }
            }
        }
        false
    }

    /// Samples one source wire level into the controller without draining MSIs.
    fn reconcile_plic_source_level(&mut self, source_id: u32) {
        let num_sources = self.interrupts.num_sources();
        if source_id == 0
            || source_id >= num_sources
            || self.interrupts.ignores_source_level(source_id)
        {
            return;
        }
        let level = self.plic_source_effective_level(source_id);
        self.interrupts.apply_source_level(source_id, level);
    }

    pub(in crate::platform::bus) fn reconcile_plic_source(&mut self, source_id: u32) {
        self.reconcile_plic_source_level(source_id);
        self.drain_aplic_msis();
    }

    pub(in crate::platform::bus) fn reconcile_device_irqs(&mut self, slot_idx: usize) {
        let Some(dev) = self.device_slots[slot_idx].device_mut() else {
            return;
        };
        let mask = dev.irq_mask();
        self.device_slots[slot_idx].last_irq_mask = mask;
        let bindings_len = self.device_slots[slot_idx].irq_bindings.len();
        for i in 0..bindings_len {
            let source_id = self.device_slots[slot_idx].irq_bindings[i].plic_source;
            self.reconcile_plic_source_level(source_id);
        }
        self.drain_aplic_msis();
    }

    pub(in crate::platform::bus) fn reconcile_all_plic_sources(&mut self) {
        let num_sources = self.interrupts.num_sources();
        for source_id in 1..num_sources {
            self.reconcile_plic_source_level(source_id);
        }
        self.drain_aplic_msis();
    }

    /// Sets the host/gateway level for external interrupt `source_id`
    /// (`1..num_sources`) and reconciles its level gateway.
    pub fn set_plic_source_level(&mut self, source_id: u32, level: bool) -> bool {
        let num_sources = self.interrupts.num_sources();
        if source_id == 0 || source_id >= num_sources || source_id >= 64 {
            return false;
        }
        let mut cur = self.plic_source_levels.load(Ordering::Relaxed);
        if level {
            cur |= 1u64 << source_id;
        } else {
            cur &= !(1u64 << source_id);
        }
        self.plic_source_levels.store(cur, Ordering::Relaxed);
        self.reconcile_plic_source(source_id);
        true
    }

    /// Effective level currently seen by the PLIC gateway for `source_id`.
    pub fn plic_source_level(&self, source_id: u32) -> bool {
        self.plic_source_effective_level(source_id)
    }

    pub(in crate::platform::bus) fn reconcile_in_tree_uart_irq(&mut self) {
        if let Some(idx) = self.uart_slot_index {
            if let Some(dev) = self.device_slots[idx].device_mut() {
                self.device_slots[idx].last_irq_mask = dev.irq_mask();
            }
        }
        self.reconcile_plic_source(SYSTEM_BUS_PLIC_UART_SOURCE);
    }

    pub(crate) fn receive_in_tree_uart(&mut self, byte: u8) -> Result<(), MemoryError> {
        {
            let mut uart = self
                .uart
                .lock()
                .map_err(|_| MemoryError::Backend("UART lock poisoned".into()))?;
            uart.receive_byte(byte);
        }
        self.reconcile_in_tree_uart_irq();
        Ok(())
    }
}

#[cfg(test)]
mod loopback_typed_tests {
    use super::*;

    #[test]
    fn typed_write_byte_loopback_routes_to_rbr_and_suppresses_uart_sink() {
        let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
        let uart = Arc::new(Mutex::new(Uart16550::new(SYSTEM_BUS_UART_BASE)));
        let mut bus = SystemBus::new(ram, uart, 0x8000_0000, 0x4000);
        let published = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sink = published.clone();
        bus.set_uart_sink(move |b| sink.lock().unwrap().push(b));

        bus.write_byte(SYSTEM_BUS_UART_BASE + 4, 0x10).unwrap(); // MCR.LOOP
        bus.write_byte(SYSTEM_BUS_UART_BASE, b'K').unwrap(); // THR under loopback
        assert_eq!(bus.read_byte(SYSTEM_BUS_UART_BASE).unwrap(), b'K');
        assert!(
            published.lock().unwrap().is_empty(),
            "typed write_byte under MCR.LOOP must not publish to UART sink"
        );
    }
}
