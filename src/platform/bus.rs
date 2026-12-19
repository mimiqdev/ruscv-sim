//! The native `SystemBus`: RAM and pluggable `MmioDevice` SoC bus over `AddressMap`.

use crate::blocking::{BlockingDeviceEvent, BlockingInitiator, DeviceOutcome, DevicePath};
use crate::memory::{MemoryError, MemoryInterface, SimpleMemory};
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
    clint_mmio_read, clint_mmio_reset, clint_mmio_write, plic_mmio_read, plic_mmio_reset,
    plic_mmio_write, HtifDevice, PlicGatewayDevice, TestSysconDevice, Uart16550Device,
    VirtioBlkDevice,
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

/// Static physical address-map configuration for [`SystemBus`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemBusConfig {
    pub ram_base: u64,
    pub ram_size: usize,
    pub uart_base: u64,
    pub uart_size: usize,
    pub htif_base: u64,
    pub htif_size: usize,
    pub clint_base: u64,
    pub clint_size: usize,
    pub plic_base: u64,
    pub plic_size: usize,
    pub gateway_base: u64,
    pub syscon_base: u64,
    pub syscon_size: usize,
    pub virtio_blk_base: u64,
    pub virtio_blk_size: usize,
}

impl SystemBusConfig {
    /// Creates a standard `SystemBus` address map with the given guest-RAM window.
    pub const fn new(ram_base: u64, ram_size: usize) -> Self {
        Self {
            ram_base,
            ram_size,
            uart_base: SYSTEM_BUS_UART_BASE,
            uart_size: SYSTEM_BUS_UART_WINDOW,
            htif_base: SYSTEM_BUS_HTIF_BASE,
            htif_size: SYSTEM_BUS_HTIF_SIZE,
            clint_base: SYSTEM_BUS_CLINT_BASE,
            clint_size: SYSTEM_BUS_CLINT_SIZE,
            plic_base: SYSTEM_BUS_PLIC_BASE,
            plic_size: SYSTEM_BUS_PLIC_SIZE,
            gateway_base: SYSTEM_BUS_PLIC_GATEWAY,
            syscon_base: SYSTEM_BUS_SYSCON_BASE,
            syscon_size: SYSTEM_BUS_SYSCON_SIZE,
            virtio_blk_base: SYSTEM_BUS_VIRTIO_BLK_BASE,
            virtio_blk_size: SYSTEM_BUS_VIRTIO_BLK_SIZE,
        }
    }

    fn build_region_map(&self) -> RegionMap {
        RegionMap::new(vec![
            AddressRegion::new(self.ram_base, self.ram_size, RegionKind::Ram),
            AddressRegion::new(self.clint_base, self.clint_size, RegionKind::Clint),
            AddressRegion::new(self.plic_base, self.plic_size, RegionKind::Plic),
            AddressRegion::new(self.gateway_base, 4, RegionKind::PlicGateway),
            AddressRegion::new(self.syscon_base, self.syscon_size, RegionKind::TestSyscon),
            AddressRegion::new(
                self.virtio_blk_base,
                self.virtio_blk_size,
                RegionKind::VirtioBlk,
            ),
            AddressRegion::new(self.uart_base, self.uart_size, RegionKind::Uart),
            AddressRegion::new(self.htif_base, self.htif_size, RegionKind::Htif),
        ])
    }
}

/// Decoded action emitted by a guest write to the SiFive Test Finisher window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SysconAction {
    /// Clean poweroff or failure exit with code (`0` for `FINISHER_PASS`).
    Poweroff(u32),
    /// System reset (`FINISHER_RESET`).
    Reset,
}

/// Lines the platform presents to a hart at an instruction boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentedInterruptLines {
    pub msip: bool,
    pub mtip: bool,
    pub meip: bool,
    pub seip: bool,
}

impl PresentedInterruptLines {
    pub(crate) const fn clear() -> Self {
        Self {
            msip: false,
            mtip: false,
            meip: false,
            seip: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuiltinSlotKind {
    None,
    Clint,
    Plic,
    Uart16550,
    Htif,
    TestSyscon,
    PlicGateway,
    VirtioBlk,
}

enum SlotBackend {
    Device(Mutex<Box<dyn MmioDevice>>),
    DirectClint,
    DirectPlic,
}

struct MmioDeviceSlot {
    device: SlotBackend,
    builtin: BuiltinSlotKind,
    base: u64,
    size: u64,
    dma_policy: DmaPolicy,
    irq_bindings: Vec<IrqBinding>,
    last_irq_mask: u32,
}

impl MmioDeviceSlot {
    #[inline]
    fn device_mut(&mut self) -> Option<&mut dyn MmioDevice> {
        match &mut self.device {
            SlotBackend::Device(m) => Some(
                m.get_mut()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut(),
            ),
            SlotBackend::DirectClint | SlotBackend::DirectPlic => None,
        }
    }

    #[inline]
    fn device_name(&self) -> &'static str {
        match &self.device {
            SlotBackend::Device(m) => m
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .name(),
            SlotBackend::DirectClint => "clint",
            SlotBackend::DirectPlic => "plic",
        }
    }

    #[inline]
    fn next_deadline(&self) -> Option<u64> {
        match &self.device {
            SlotBackend::Device(m) => m
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .next_deadline(),
            SlotBackend::DirectClint | SlotBackend::DirectPlic => None,
        }
    }

    #[inline]
    fn is_direct_clint(&self) -> bool {
        matches!(self.device, SlotBackend::DirectClint)
    }

    #[inline]
    fn is_direct_plic(&self) -> bool {
        matches!(self.device, SlotBackend::DirectPlic)
    }
}

/// delay D5: the Platform's time at one point of a device completion.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeviceTimes {
    /// Committed `mtime`.
    pub(crate) committed: u64,
    /// The quantum's uncommitted local offset.
    pub(crate) local_offset: u64,
    /// The open turn's pending transport ticks.
    pub(crate) pending_ticks: u64,
}

/// Outcome of `SystemBus::admit_due_events`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct DueEventOutcome {
    pub(crate) warm_reset: Option<ResetKind>,
    pub(crate) has_terminal_event: bool,
}

impl DueEventOutcome {
    pub(crate) fn terminal_or_reset(self) -> bool {
        self.has_terminal_event || self.warm_reset.is_some()
    }
}

/// System Bus connecting CPU, RAM, and pluggable [`MmioDevice`] peripherals.
pub struct SystemBus {
    ram: RamSlot,
    uart: Arc<Mutex<Uart16550>>,
    regions: RegionMap,
    address_map: AddressMap,
    device_slots: Vec<MmioDeviceSlot>,
    ram_base: u64,
    ram_size: usize,
    uart_base: u64,
    uart_size: usize,
    syscon_base: u64,
    virtio_blk_base: u64,
    virtio_blk_size: usize,
    uart_slot_index: Option<usize>,
    htif_slot_index: Option<usize>,
    is_ruscv_virt: bool,
    warm_reboot_on_syscon_reset: bool,
    /// Callback for HTIF write events (exit signal detection).
    htif_write_callback: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    /// Callback for SiFive Test Finisher syscon poweroff/reset writes.
    syscon_callback: Option<Arc<dyn Fn(SysconAction) + Send + Sync>>,
    /// Sink for additional `PlatformEvent` variants (`WatchdogReset`, `HartControl`).
    platform_event_sink: Option<Arc<dyn Fn(PlatformEvent) + Send + Sync>>,
    /// device D4: the UART window's one publication sink.
    uart_sink: Option<Arc<dyn Fn(u8) + Send + Sync>>,
    /// device D1/D3: selected TLM device targets (`None` on native route).
    devices: Option<DevicePath>,
    /// Configured hart count (`1..=MAX_SMP_HARTS`).
    num_harts: u32,
    clint: Clint,
    clint_size: usize,
    plic: Plic,
    plic_base: u64,
    /// Host/gateway level bitmask for PLIC sources `1..=63` (shared with `PlicGatewayDevice`).
    plic_source_levels: Arc<AtomicU64>,
    /// Set when a Hart-origin MMIO write (or non-RAM AMO RMW) committed during the current turn.
    last_mmio_write_committed: bool,
    /// Wrapping delta `virtual_time.wrapping_sub(clint.mtime)`.
    virtual_time_bias: u64,
    /// Committed-write bookkeeping for the HTIF endpoint.
    htif_committed_writes: u64,
    /// Quantum time-accounting state (`O`, `E`, `device_marked`, sync counter).
    ledger: QuantumLedger,
    /// Opt-in structured MMIO trace sink (`None` = disabled).
    mmio_trace: Option<Arc<dyn MmioTraceSink>>,
    /// Monotonic trace sequence number (incremented only when tracing is enabled).
    mmio_trace_seq: u64,
    /// Opt-in stderr warnings for unmapped/faulted MMIO accesses.
    warn_mmio: bool,
    /// Optional initiating PC / privilege metadata when diagnostics are enabled.
    diag_ctx: DiagnosticContext,
    /// Pending in-run warm reset kind (`Software` or `Watchdog`) triggered by a guest write.
    pending_warm_reset: Option<ResetKind>,
    #[cfg(test)]
    device_times: Vec<DeviceTimes>,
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
        let plic = Plic::new(plic_base, plic_num_sources, num_harts * 2);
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
            raw_slots.push(MmioDeviceSlot {
                device: SlotBackend::DirectPlic,
                builtin: BuiltinSlotKind::Plic,
                base: config.plic_base,
                size: config.plic_size as u64,
                dma_policy: DmaPolicy::None,
                irq_bindings: Vec::new(),
                last_irq_mask: 0,
            });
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
            clint,
            clint_size,
            plic,
            plic_base,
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
        plic_mmio_reset(&mut self.plic, self.plic_base);
        self.plic_source_levels.store(0, Ordering::Relaxed);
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
        let m_ctx = hart_id.saturating_mul(2);
        let s_ctx = m_ctx.saturating_add(1);
        PresentedInterruptLines {
            msip,
            mtip,
            meip: self.plic.find_highest_priority_interrupt(m_ctx) != 0,
            seip: self.plic.find_highest_priority_interrupt(s_ctx) != 0,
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

    fn publish_uart(&self, byte: u8) {
        if let Some(sink) = &self.uart_sink {
            sink(byte);
        }
    }

    fn publish_htif_write(&mut self, value: u64) {
        if let Some(callback) = &self.htif_write_callback {
            callback(value);
        }
        self.htif_committed_writes += 1;
    }

    fn publish_emitted_events(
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

    fn finish_device(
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
    fn record_device_times(&mut self) {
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

    fn uart_typed_access_refused(&self) -> bool {
        self.devices
            .as_ref()
            .is_some_and(DevicePath::uart_window_is_host_served)
    }

    fn plic_source_in_service(&self, source_id: u32) -> bool {
        self.plic.is_in_service(source_id)
    }

    fn plic_source_effective_level(&self, source_id: u32) -> bool {
        let num_sources = self.plic.num_sources();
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

    fn reconcile_plic_source(&mut self, source_id: u32) {
        let num_sources = self.plic.num_sources();
        if source_id == 0 || source_id >= num_sources {
            return;
        }
        if self.plic_source_in_service(source_id)
            || !self.plic_source_effective_level(source_id)
            || self.plic.is_pending(source_id)
        {
            return;
        }
        self.plic.trigger_interrupt(source_id);
    }

    fn reconcile_device_irqs(&mut self, slot_idx: usize) {
        let Some(dev) = self.device_slots[slot_idx].device_mut() else {
            return;
        };
        let mask = dev.irq_mask();
        self.device_slots[slot_idx].last_irq_mask = mask;
        let bindings_len = self.device_slots[slot_idx].irq_bindings.len();
        for i in 0..bindings_len {
            let source_id = self.device_slots[slot_idx].irq_bindings[i].plic_source;
            self.reconcile_plic_source(source_id);
        }
    }

    fn reconcile_all_plic_sources(&mut self) {
        let num_sources = self.plic.num_sources();
        for source_id in 1..num_sources {
            self.reconcile_plic_source(source_id);
        }
    }

    /// Sets the host/gateway level for PLIC external interrupt `source_id`
    /// (`1..num_sources`) and reconciles its level gateway.
    pub fn set_plic_source_level(&mut self, source_id: u32, level: bool) -> bool {
        let num_sources = self.plic.num_sources();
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

    fn reconcile_in_tree_uart_irq(&mut self) {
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

    #[allow(clippy::too_many_arguments)]
    fn emit_mmio_diag(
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

    fn backend_err_to_trace(err: &PhysicalBackendError) -> MmioTraceResult {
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

    fn transact_uart_tlm(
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

    fn transact_htif_tlm(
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

    fn native_transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        self.native_transact_from(request, BlockingInitiator::Hart)
    }

    fn native_transact_from(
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

    fn native_transact_from_hart(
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

    fn native_transact_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
        self.native_transact_atomic_by(request, Some(0))
    }

    fn native_transact_atomic_by(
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
    fn write_byte_inner(&mut self, addr: u64, value: u8) -> Result<(), MemoryError> {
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

impl MemoryInterface for SystemBus {
    fn read_dword(&self, addr: u64) -> Result<u64, MemoryError> {
        if self.regions.contains_kind(RegionKind::Ram, addr, 8) {
            return self.ram.read_dword(addr - self.ram_base);
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Uart, addr, 1) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Htif, addr, 1) {
            return Ok(0);
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn read_word(&self, addr: u64) -> Result<u32, MemoryError> {
        if self.regions.contains_kind(RegionKind::Ram, addr, 4) {
            return self.ram.read_word(addr - self.ram_base);
        }
        if self.is_ruscv_virt
            && self.regions.contains_kind(RegionKind::TestSyscon, addr, 4)
            && (addr - self.syscon_base).is_multiple_of(4)
        {
            return Ok(0);
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Uart, addr, 1) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn read_half(&self, addr: u64) -> Result<u16, MemoryError> {
        if self.regions.contains_kind(RegionKind::Ram, addr, 2) {
            return self.ram.read_half(addr - self.ram_base);
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Uart, addr, 1) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn read_byte(&self, addr: u64) -> Result<u8, MemoryError> {
        if self.regions.contains_kind(RegionKind::Ram, addr, 1) {
            return self.ram.read_byte(addr - self.ram_base);
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Uart, addr, 1) {
            if self.uart_typed_access_refused() {
                return Err(MemoryError::InvalidAddress(addr));
            }
            let offset = addr - self.uart_base;
            return Ok(self
                .uart
                .lock()
                .map_err(|_| MemoryError::Backend("UART lock poisoned".into()))?
                .read_reg(offset));
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn read_word_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_word(addr)? as u64)
    }

    fn read_half_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_half(addr)? as u64)
    }

    fn read_byte_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_byte(addr)? as u64)
    }

    fn read_word_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        let val = self.read_word(addr)?;
        Ok((val as i32) as i64 as u64)
    }

    fn read_half_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        let val = self.read_half(addr)?;
        Ok((val as i16) as i64 as u64)
    }

    fn read_byte_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        let val = self.read_byte(addr)?;
        Ok((val as i8) as i64 as u64)
    }

    fn write_dword(&mut self, addr: u64, value: u64) -> Result<(), MemoryError> {
        if self.regions.contains_kind(RegionKind::Ram, addr, 8) {
            return self.ram.write_dword(addr - self.ram_base, value);
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Uart, addr, 1) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Htif, addr, 1) {
            self.publish_htif_write(value);
            return Ok(());
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn write_word(&mut self, addr: u64, value: u32) -> Result<(), MemoryError> {
        if self.regions.contains_kind(RegionKind::Ram, addr, 4) {
            return self.ram.write_word(addr - self.ram_base, value);
        }
        if self.is_ruscv_virt
            && self.regions.contains_kind(RegionKind::TestSyscon, addr, 4)
            && (addr - self.syscon_base).is_multiple_of(4)
        {
            if addr == self.syscon_base {
                let action = match value & 0xFFFF {
                    SYSCON_FINISHER_PASS => Some(SysconAction::Poweroff(0)),
                    SYSCON_FINISHER_FAIL => {
                        let code = value >> 16;
                        Some(SysconAction::Poweroff(if code == 0 { 1 } else { code }))
                    }
                    SYSCON_FINISHER_RESET => Some(SysconAction::Reset),
                    _ => None,
                };
                if let (Some(action), Some(callback)) = (action, self.syscon_callback.as_ref()) {
                    callback(action);
                }
            }
            return Ok(());
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Uart, addr, 1) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn write_half(&mut self, addr: u64, value: u16) -> Result<(), MemoryError> {
        if self.regions.contains_kind(RegionKind::Ram, addr, 2) {
            return self.ram.write_half(addr - self.ram_base, value);
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Uart, addr, 1) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn write_byte(&mut self, addr: u64, value: u8) -> Result<(), MemoryError> {
        let result = self.write_byte_inner(addr, value);
        if result.is_ok()
            && self.is_ruscv_virt
            && self.regions.contains_kind(RegionKind::Uart, addr, 1)
            && !self.uart_typed_access_refused()
        {
            self.reconcile_in_tree_uart_irq();
        }
        result
    }

    fn size(&self) -> usize {
        self.ram_size + self.uart_size + self.clint_size
    }
}

impl NativePhysicalTarget for SystemBus {
    fn transact_native(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        self.native_transact(request)
    }
}

impl NativeAtomicTarget for SystemBus {
    fn transact_native_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
        self.native_transact_atomic(request)
    }
}

impl PhysicalBackend for SystemBus {
    fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        self.native_transact(request)
    }
}

/// Per-hart physical backend view over the shared [`SystemBus`], tagging
/// every request and atomic envelope with `initiator_hart = Some(hart_id)`.
pub(crate) struct HartSystemBusBackend {
    bus: Arc<Mutex<SystemBus>>,
    hart_id: u32,
}

impl HartSystemBusBackend {
    pub(crate) const fn new(bus: Arc<Mutex<SystemBus>>, hart_id: u32) -> Self {
        Self { bus, hart_id }
    }
}

impl PhysicalBackend for HartSystemBusBackend {
    fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        self.bus
            .lock()
            .map_err(|_| PhysicalBackendError::host("System bus lock poisoned"))?
            .native_transact_from_hart(request, BlockingInitiator::Hart, Some(self.hart_id))
    }
}

impl AtomicBackend for HartSystemBusBackend {
    fn transact_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
        self.bus
            .lock()
            .map_err(|_| PhysicalBackendError::host("System bus lock poisoned"))?
            .native_transact_atomic_by(request, Some(self.hart_id))
    }
}

/// The DM's inbound physical backend: the same bus routing and lock domain as
/// the Hart ports, marked with debug-inbound initiator provenance.
pub(crate) struct InboundSystemBusBackend {
    bus: Arc<Mutex<SystemBus>>,
}

impl InboundSystemBusBackend {
    pub(crate) const fn new(bus: Arc<Mutex<SystemBus>>) -> Self {
        Self { bus }
    }
}

impl PhysicalBackend for InboundSystemBusBackend {
    fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        self.bus
            .lock()
            .map_err(|_| PhysicalBackendError::host("System bus lock poisoned"))?
            .native_transact_from(request, BlockingInitiator::DebugInbound)
    }
}

impl AtomicBackend for SystemBus {
    fn transact_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
        self.native_transact_atomic(request)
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
