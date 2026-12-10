//! Physical address map, device bus, quantum ledger, and HTIF exit decoding.
//!
//! Owns the native [`SystemBus`], declarative [`AddressRegion`] routing table,
//! [`QuantumLedger`] time accounting, and HTIF/syscon termination helpers.
//! This module sits below `machine` and `executor` per ADR-0003.

mod bus;
mod htif;
mod ledger;
mod region;

#[cfg(test)]
pub(crate) use self::bus::DeviceTimes;
pub(crate) use self::bus::InboundSystemBusBackend;
pub use self::bus::{
    PresentedInterruptLines, SysconAction, SystemBus, SystemBusConfig, SYSCON_FINISHER_FAIL,
    SYSCON_FINISHER_PASS, SYSCON_FINISHER_RESET, SYSTEM_BUS_CLINT_BASE, SYSTEM_BUS_CLINT_SIZE,
    SYSTEM_BUS_HTIF_BASE, SYSTEM_BUS_HTIF_SIZE, SYSTEM_BUS_PLIC_BASE, SYSTEM_BUS_PLIC_GATEWAY,
    SYSTEM_BUS_PLIC_NUM_SOURCES, SYSTEM_BUS_PLIC_SIZE, SYSTEM_BUS_PLIC_UART_SOURCE,
    SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE, SYSTEM_BUS_SYSCON_BASE, SYSTEM_BUS_SYSCON_SIZE,
    SYSTEM_BUS_UART_BASE, SYSTEM_BUS_UART_WINDOW, SYSTEM_BUS_VIRTIO_BLK_BASE,
    SYSTEM_BUS_VIRTIO_BLK_SIZE,
};
pub(crate) use self::htif::take_ram_exit;
pub use self::htif::try_extract_exit_code;
#[cfg(test)]
pub(crate) use self::htif::{
    HTIF_CMD_SHIFT, HTIF_CMD_SYSCALL, HTIF_DEVICE_SHIFT, HTIF_DEVICE_SYSCALL,
};
pub use self::ledger::QuantumLedger;
pub use self::region::{AddressRegion, RegionKind, RegionMap, RegionRange};

#[cfg(test)]
mod tests;
