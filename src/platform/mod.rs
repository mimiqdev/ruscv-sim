//! Physical address map, pluggable SoC bus, device traits, quantum ledger, and HTIF exit decoding.
//!
//! Owns the native [`SystemBus`], declarative [`AddressRegion`] and validated
//! [`AddressMap`] routing tables, pluggable [`MmioDevice`] / [`BoardDescriptor`]
//! abstractions, [`PlatformEvent`] / [`ResetKind`], [`QuantumLedger`] time
//! accounting, opt-in MMIO diagnostics, and HTIF/syscon termination helpers.
//! This module sits below `machine` and `executor` per ADR-0003.

mod board;
mod bus;
mod device;
mod diagnostics;
mod htif;
mod ledger;
mod ref_soc_devices;
mod region;
mod virt_devices;

/// Secondary hart lifecycle control action emitted by board syscon/CRG devices
/// (executed by the multi-hart scheduler in Milestone 7-B).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HartControlAction {
    Start { hart_id: u32, start_pc: u64 },
    Stop { hart_id: u32 },
}

/// Raw Platform facts; only Runner decodes/classifies a terminal exit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformEvent {
    HtifWrite(u64),
    UartTransmit(u8),
    /// SiFive Test Finisher poweroff or failure exit (`0` = clean poweroff).
    SysconPoweroff(u32),
    /// SiFive Test Finisher reset request (`0x7777`).
    SysconReset,
    /// Hardware watchdog reset request (`mtime = 0`, preserving `virtual_time`).
    WatchdogReset,
    /// Secondary hart start/stop lifecycle request.
    HartControl(HartControlAction),
}

impl PlatformEvent {
    /// Returns the exit code encoded by a terminal exit event (`HtifWrite`
    /// with a syscall/exit encoding, `SysconPoweroff`, or `SysconReset`),
    /// excluding the non-terminal `u32::MAX` sentinel and non-exit HTIF
    /// commands (such as console I/O).
    pub(crate) fn terminal_exit_code(&self) -> Option<u32> {
        let code = match self {
            Self::HtifWrite(value) => htif::try_extract_exit_code(*value)?,
            Self::SysconPoweroff(code) => *code,
            Self::SysconReset => 0,
            Self::UartTransmit(_) | Self::WatchdogReset | Self::HartControl(_) => return None,
        };
        (code != u32::MAX).then_some(code)
    }

    /// True for terminal exit events or watchdog reset. Non-exit `HtifWrite`
    /// commands (such as console output) return `false`.
    pub(crate) fn is_terminal_or_reset(&self) -> bool {
        self.terminal_exit_code().is_some() || matches!(self, Self::WatchdogReset)
    }

    /// True for terminal exit events that unconditionally dominate resets
    /// under coincident precedence `SysconPoweroff > SysconReset > WatchdogReset`.
    pub(crate) fn is_poweroff_or_htif_exit(&self) -> bool {
        match self {
            Self::SysconPoweroff(code) => *code != u32::MAX,
            Self::HtifWrite(value) => {
                htif::try_extract_exit_code(*value).is_some_and(|code| code != u32::MAX)
            }
            Self::UartTransmit(_)
            | Self::SysconReset
            | Self::WatchdogReset
            | Self::HartControl(_) => false,
        }
    }
}

/// Merges two pending in-run warm reset kinds under coincident precedence
/// `SysconReset (Software) > WatchdogReset (Watchdog)`.
pub(crate) const fn merge_warm_reset_kind(
    current: Option<ResetKind>,
    incoming: ResetKind,
) -> Option<ResetKind> {
    match (current, incoming) {
        (Some(ResetKind::Software), ResetKind::Watchdog) => Some(ResetKind::Software),
        (_, kind) => Some(kind),
    }
}

pub use self::board::{
    BoardDescriptor, BoardDeviceRegistration, MmioDeviceFactory, SecondaryHartResetPolicy,
    RUSCV_REF_SOC_BOARD_ID, RUSCV_VIRT_BOARD_ID,
};
pub(crate) use self::board::{BuiltinBoardDeviceParams, BuiltinBoardParams};
pub(crate) use self::bus::expected_builtin_device_slots;
#[cfg(test)]
pub(crate) use self::bus::DeviceTimes;
pub(crate) use self::bus::{
    DeviceSlotSnapshot, DueEventOutcome, HartSystemBusBackend, ImsicDeposit, ImsicFileKind,
    InboundSystemBusBackend, InterruptControllerSnapshot, InterruptSectionKind, SystemBusSnapshot,
};
pub use self::bus::{
    PresentedInterruptLines, SysconAction, SystemBus, SystemBusConfig, SYSCON_FINISHER_FAIL,
    SYSCON_FINISHER_PASS, SYSCON_FINISHER_RESET, SYSTEM_BUS_APLIC_ROOT_BASE, SYSTEM_BUS_APLIC_SIZE,
    SYSTEM_BUS_APLIC_S_BASE, SYSTEM_BUS_CLINT_BASE, SYSTEM_BUS_CLINT_SIZE, SYSTEM_BUS_HTIF_BASE,
    SYSTEM_BUS_HTIF_SIZE, SYSTEM_BUS_IMSIC_M_BASE, SYSTEM_BUS_IMSIC_S_BASE, SYSTEM_BUS_PLIC_BASE,
    SYSTEM_BUS_PLIC_GATEWAY, SYSTEM_BUS_PLIC_NUM_SOURCES, SYSTEM_BUS_PLIC_SIZE,
    SYSTEM_BUS_PLIC_UART_SOURCE, SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE, SYSTEM_BUS_SYSCON_BASE,
    SYSTEM_BUS_SYSCON_SIZE, SYSTEM_BUS_UART_BASE, SYSTEM_BUS_UART_WINDOW,
    SYSTEM_BUS_VIRTIO_BLK_BASE, SYSTEM_BUS_VIRTIO_BLK_SIZE,
};
pub use self::device::{
    BusAccessContext, DmaPolicy, DmaPort, MmioDevice, ResetKind, MAX_DMA_CHUNK_BYTES,
};
pub(crate) use self::diagnostics::DiagnosticContext;
pub use self::diagnostics::{
    FileMmioTraceSink, MmioTraceAccess, MmioTraceFilter, MmioTraceRecord, MmioTraceResult,
    MmioTraceSink, MmioWarning,
};
pub(crate) use self::htif::take_ram_exit;
pub use self::htif::try_extract_exit_code;
#[cfg(test)]
pub(crate) use self::htif::{
    HTIF_CMD_SHIFT, HTIF_CMD_SYSCALL, HTIF_DEVICE_SHIFT, HTIF_DEVICE_SYSCALL,
};
pub use self::ledger::QuantumLedger;
pub(crate) use self::ref_soc_devices::validate_ref_soc_device_snapshot;
pub use self::ref_soc_devices::{
    crg_reg, ieee_crc32, ref_dma_reg, reset_cause, BootFlash, BootFlashHeader, BootRom, CrgSyscon,
    RefDmaAccel, REF_SOC_BOOT_FLASH_BASE, REF_SOC_BOOT_FLASH_HEADER_MAGIC,
    REF_SOC_BOOT_FLASH_HEADER_SIZE, REF_SOC_BOOT_FLASH_HEADER_VERSION, REF_SOC_BOOT_FLASH_SIZE,
    REF_SOC_BOOT_ROM_BASE, REF_SOC_BOOT_ROM_SIZE, REF_SOC_CLINT_BASE, REF_SOC_CLINT_SIZE,
    REF_SOC_CRG_SYSCON_BASE, REF_SOC_CRG_SYSCON_SIZE, REF_SOC_DEFAULT_KERNEL_LOAD_OFFSET,
    REF_SOC_DMA_BASE, REF_SOC_DMA_SIZE, REF_SOC_PLIC_BASE, REF_SOC_PLIC_DMA_SOURCE,
    REF_SOC_PLIC_NUM_SOURCES, REF_SOC_PLIC_SIZE, REF_SOC_PLIC_UART_SOURCE,
    REF_SOC_PLIC_VIRTIO_BLK_SOURCE, REF_SOC_RAM_BASE, REF_SOC_UART_BASE, REF_SOC_UART_SIZE,
    REF_SOC_VIRTIO_BLK_BASE, REF_SOC_VIRTIO_BLK_SIZE,
};
pub use self::region::{
    AddressMap, AddressMapError, AddressRegion, IrqBinding, MmioAperture, RegionKind, RegionMap,
    RegionRange,
};
pub(crate) use self::virt_devices::validate_virt_device_snapshot;

#[cfg(test)]
mod tests;
