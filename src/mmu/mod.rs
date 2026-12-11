//! RISC-V Memory Management Unit (MMU) vocabulary and Sv39 helpers.
//!
//! Provides shared Sv39 page-table entry types ([`pte`]), virtual-address and
//! page-size geometry helpers ([`sv39`]), and SATP/access/fault vocabulary used
//! by Hart translation in [`crate::core`].

use thiserror::Error;

pub mod pte;
pub mod sv39;

pub use pte::{PagePermissions, PageTableEntry};
pub use sv39::{Sv39, VirtualAddress};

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

/// Address translation mode
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranslationMode {
    /// No translation (bare metal mode)
    Bare = 0,
    /// Sv39: 39-bit virtual addresses
    Sv39 = 8,
    /// Sv48: 48-bit virtual addresses
    Sv48 = 9,
    /// Sv57: 57-bit virtual addresses (not implemented)
    Sv57 = 10,
}

impl TranslationMode {
    /// Parse mode from SATP register value
    ///
    /// Returns `Some(mode)` for valid modes (0, 8, 9, 10),
    /// or `None` for invalid/unrecognized modes.
    ///
    /// # Arguments
    /// * `satp` - SATP register value
    ///
    /// # Returns
    /// * `Some(TranslationMode)` - Valid translation mode
    /// * `None` - Invalid mode value
    pub fn from_satp(satp: u64) -> Option<Self> {
        match (satp >> 60) & 0xF {
            0 => Some(Self::Bare),
            8 => Some(Self::Sv39),
            9 => Some(Self::Sv48),
            10 => Some(Self::Sv57),
            _ => None,
        }
    }
}

/// SATP (Supervisor Address Translation and Protection) register
#[derive(Debug, Clone, Copy)]
pub struct Satp(pub u64);

impl Satp {
    /// Get translation mode
    ///
    /// Returns `Some(mode)` for valid modes, or `None` for invalid modes.
    pub fn mode(&self) -> Option<TranslationMode> {
        TranslationMode::from_satp(self.0)
    }

    /// Architectural ASID. ASIDLEN is 0 in this profile, so the field is
    /// read-only zero even when bits 59:44 of the raw value are set.
    pub fn asid(&self) -> u16 {
        0
    }

    /// Get root page table PPN (Physical Page Number)
    pub fn ppn(&self) -> u64 {
        self.0 & ((1 << 44) - 1)
    }

    /// Get root page table physical address
    pub fn root_page_table_addr(&self) -> u64 {
        self.ppn() << 12
    }

    /// Check if paging is enabled
    ///
    /// Returns true if the translation mode is not Bare (i.e., Sv39, Sv48, etc.)
    /// Returns false for Bare mode or invalid modes.
    pub fn paging_enabled(&self) -> bool {
        matches!(
            self.mode(),
            Some(TranslationMode::Sv39) | Some(TranslationMode::Sv48) | Some(TranslationMode::Sv57)
        )
    }

    /// Check if the SATP configuration is valid
    ///
    /// Returns false if the mode field contains an invalid value.
    pub fn is_valid(&self) -> bool {
        self.mode().is_some()
    }
}

/// Page fault reason - used to avoid heap allocation
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageFaultReason {
    /// Permission denied for the requested access type
    PermissionDenied { access_type: AccessType, vaddr: u64 },
    /// Page fault at specific level during page table walk
    PageTableWalk { level: usize, vaddr: u64 },
    /// User mode access to supervisor page
    UserAccessToSupervisorPage { vaddr: u64 },
    /// Access to non-accessed page (A bit not set)
    NotAccessed { vaddr: u64 },
    /// Write to non-dirty page (D bit not set for write)
    NotDirty { vaddr: u64 },
    /// Sv39 bits 63:39 are not all equal to bit 38
    NonCanonicalAddress { access_type: AccessType, vaddr: u64 },
}

impl core::fmt::Display for PageFaultReason {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            PageFaultReason::PermissionDenied { access_type, vaddr } => {
                write!(
                    f,
                    "Permission denied for access {:?} at address 0x{:016x}",
                    access_type, vaddr
                )
            }
            PageFaultReason::PageTableWalk { level, vaddr } => {
                write!(
                    f,
                    "Page fault at level {} for address 0x{:016x}",
                    level, vaddr
                )
            }
            PageFaultReason::UserAccessToSupervisorPage { vaddr } => {
                write!(
                    f,
                    "User mode access to supervisor page at address 0x{:016x}",
                    vaddr
                )
            }
            PageFaultReason::NotAccessed { vaddr } => {
                write!(f, "Page not accessed (A=0) at address 0x{:016x}", vaddr)
            }
            PageFaultReason::NotDirty { vaddr } => {
                write!(
                    f,
                    "Page not dirty (D=0) for write at address 0x{:016x}",
                    vaddr
                )
            }
            PageFaultReason::NonCanonicalAddress { access_type, vaddr } => {
                write!(
                    f,
                    "Non-canonical address for access {:?} at address 0x{:016x}",
                    access_type, vaddr
                )
            }
        }
    }
}

/// MMU error types
#[derive(Debug, Error, PartialEq)]
pub enum MmuError {
    #[error("Invalid virtual address: 0x{0:016x}")]
    InvalidVirtualAddress(u64),
    #[error("Page fault: {0}")]
    PageFault(PageFaultReason),
    #[error("Access fault: address 0x{0:016x}")]
    AccessFault(u64),
    #[error("Walk host fault: address 0x{0:016x}")]
    WalkHostFault(u64),
    #[error("Walk protocol fault: address 0x{0:016x}")]
    WalkProtocolFault(u64),
    #[error("Walk unknown fault: address 0x{0:016x}")]
    WalkUnknownFault(u64),
    #[error("PMP violation: address 0x{0:016x}")]
    PmpViolation(u64),
    #[error("Translation mode not supported: {0:?}")]
    UnsupportedMode(TranslationMode),
    #[error("Invalid SATP mode: {0}")]
    InvalidSatpMode(u64),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_translation_mode_parsing() {
        assert_eq!(TranslationMode::from_satp(0), Some(TranslationMode::Bare));
        assert_eq!(
            TranslationMode::from_satp(8 << 60),
            Some(TranslationMode::Sv39)
        );
        assert_eq!(
            TranslationMode::from_satp(9 << 60),
            Some(TranslationMode::Sv48)
        );
        // Invalid mode returns None
        assert_eq!(TranslationMode::from_satp(15 << 60), None);
    }

    #[test]
    fn test_satp_parsing() {
        // Sv39 mode, ASID=1, PPN=0x12345
        let satp = Satp((8 << 60) | (1 << 44) | 0x12345);

        assert_eq!(satp.mode(), Some(TranslationMode::Sv39));
        assert_eq!(satp.asid(), 0, "ASIDLEN is 0");
        assert_eq!(satp.ppn(), 0x12345);
        assert_eq!(satp.root_page_table_addr(), 0x12345 << 12);
        assert!(satp.paging_enabled());
        assert!(satp.is_valid());
    }

    #[test]
    fn test_satp_bare_mode() {
        let satp = Satp(0);

        assert_eq!(satp.mode(), Some(TranslationMode::Bare));
        assert!(!satp.paging_enabled());
        assert!(satp.is_valid());
    }

    #[test]
    fn test_satp_invalid_mode() {
        // Invalid mode (15)
        let satp = Satp(15 << 60);

        assert_eq!(satp.mode(), None);
        assert!(!satp.paging_enabled());
        assert!(!satp.is_valid());
    }
}
