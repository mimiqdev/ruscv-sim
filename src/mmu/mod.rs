//! RISC-V Memory Management Unit (MMU) vocabulary and page-table entry helpers.
//!
//! Provides shared page-table entry types ([`pte`]) and the [`AccessType`]
//! vocabulary used by Hart translation in [`crate::core`].

pub mod pte;

pub use pte::{PagePermissions, PageTableEntry};

/// Memory access type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessType {
    /// Instruction fetch
    InstructionFetch,
    /// Data read
    Read,
    /// Data write
    Write,
}
