//! M5 ELF Executor
//!
//! Implements ELF loading and execution for the RISC-V simulator.
//! Provides `load_and_run` function for loading and executing ELF files
//! with tohost exit signal support.

pub use crate::physical::NativeSystemBusBackend;

mod bus;
mod debug;
mod flat;
mod htif;
mod native;
mod placement;
mod result;
mod run_control;

pub use self::bus::*;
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
