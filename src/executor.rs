//! M5 ELF Executor
//!
//! Implements ELF loading and execution for the RISC-V simulator.
//! Provides `load_and_run` function for loading and executing ELF files
//! with tohost exit signal support.

pub use crate::physical::NativeSystemBusBackend;
pub use crate::platform::{
    PresentedInterruptLines, SysconAction, SystemBus, SYSCON_FINISHER_FAIL, SYSCON_FINISHER_PASS,
    SYSCON_FINISHER_RESET, SYSTEM_BUS_CLINT_BASE, SYSTEM_BUS_CLINT_SIZE, SYSTEM_BUS_HTIF_BASE,
    SYSTEM_BUS_HTIF_SIZE, SYSTEM_BUS_PLIC_BASE, SYSTEM_BUS_PLIC_GATEWAY,
    SYSTEM_BUS_PLIC_NUM_SOURCES, SYSTEM_BUS_PLIC_SIZE, SYSTEM_BUS_PLIC_UART_SOURCE,
    SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE, SYSTEM_BUS_SYSCON_BASE, SYSTEM_BUS_SYSCON_SIZE,
    SYSTEM_BUS_UART_BASE, SYSTEM_BUS_UART_WINDOW, SYSTEM_BUS_VIRTIO_BLK_BASE,
    SYSTEM_BUS_VIRTIO_BLK_SIZE,
};

mod debug;
mod flat;
mod htif;
mod native;
mod placement;
mod result;
mod run_control;

use self::debug::*;
pub use self::flat::*;
pub use self::htif::*;
pub use self::native::*;
use self::placement::*;
pub use self::result::*;
pub(crate) use self::run_control::*;

#[cfg(test)]
mod facade_tests;

#[cfg(test)]
mod u3_tests;

#[cfg(test)]
mod device_tests;

#[cfg(test)]
#[allow(dead_code)]
#[path = "../tests/common/public_elf.rs"]
pub(crate) mod observation_fixture;

#[cfg(test)]
mod tests;
