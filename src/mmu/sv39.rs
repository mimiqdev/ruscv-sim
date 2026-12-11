//! Sv39 page table implementation
//!
//! Sv39 is the standard 39-bit virtual memory system for RISC-V RV64.
//! It uses a three-level page table with 4KB pages.
//!
//! # Virtual Address Format (Sv39)
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────────────────────┐
//! │ 38      30 │ 29      21 │ 20      12 │ 11                               0 │
//! ├────────────┼────────────┼────────────┼─────────────────────────────────────┤
//! │   VPN[2]   │   VPN[1]   │   VPN[0]   │          Page Offset               │
//! │  (9 bits)  │  (9 bits)  │  (9 bits)  │            (12 bits)               │
//! └────────────┴────────────┴────────────┴─────────────────────────────────────┘
//! ```
//!
//! # Page Table Entry Format
//!
//! See [`PageTableEntry`] for details.
//!
//! # Page Sizes
//!
//! | Level | Page Size | Description |
//! |-------|-----------|-------------|
//! | 0     | 4KB       | Standard page |
//! | 1     | 2MB       | Megapage |
//! | 2     | 1GB       | Gigapage |

use super::pte::PageTableEntry;
use super::MmuError;

/// Sv39 virtual address
#[derive(Debug, Clone, Copy)]
pub struct VirtualAddress(u64);

impl VirtualAddress {
    /// Width of each VPN field in bits
    pub const VPN_WIDTH: u32 = 9;
    /// Width of page offset in bits
    pub const PAGE_OFFSET_WIDTH: u32 = 12;
    /// Number of page table levels
    pub const LEVELS: usize = 3;
    /// Number of bits in virtual address
    pub const VA_BITS: u32 = 39;
    /// Mask for valid virtual address bits
    pub const VA_MASK: u64 = (1 << Self::VA_BITS) - 1;

    /// Create a new virtual address
    ///
    /// Validates that bits \[63:39\] are all 0 or all 1 (sign extension).
    ///
    /// # Arguments
    /// * `addr` - Raw 64-bit address
    ///
    /// # Returns
    /// Ok(VirtualAddress) if valid, Err(MmuError) if invalid
    ///
    /// # Example
    /// ```
    /// use ruscv_sim::mmu::sv39::VirtualAddress;
    /// let va = VirtualAddress::new(0x1000).unwrap();
    /// assert_eq!(va.page_offset(), 0);
    /// ```
    pub fn new(addr: u64) -> Result<Self, MmuError> {
        // Check sign extension for Sv39:
        // - Sv39 uses bits [38:0] (39 bits total)
        // - Bit 38 is the sign bit
        // - Bits [63:39] (25 bits) must be sign extension of bit 38
        const HIGH_BITS_MASK: u64 = 0x1FFFFFF; // 25 ones

        let sign_bit = (addr >> 38) & 1;
        let high_bits = (addr >> 39) & HIGH_BITS_MASK;

        if sign_bit == 0 && high_bits != 0 {
            // Positive address but high bits not zero
            return Err(MmuError::InvalidVirtualAddress(addr));
        }
        if sign_bit == 1 && high_bits != HIGH_BITS_MASK {
            // Negative address but high bits not all ones
            return Err(MmuError::InvalidVirtualAddress(addr));
        }
        Ok(Self(addr))
    }

    /// Create a virtual address without validation
    ///
    /// # Safety
    /// Caller must ensure the address is valid Sv39 format
    pub const fn new_unchecked(addr: u64) -> Self {
        Self(addr)
    }

    /// Get the raw address bits
    pub const fn bits(&self) -> u64 {
        self.0
    }

    /// Get the page offset (bits \[11:0\])
    pub fn page_offset(&self) -> u64 {
        self.0 & ((1 << Self::PAGE_OFFSET_WIDTH) - 1)
    }

    /// Get the VPN at the specified level
    ///
    /// # Arguments
    /// * `level` - Page table level (0, 1, or 2)
    ///
    /// # Panics
    /// Panics if level >= LEVELS
    pub fn vpn(&self, level: usize) -> u64 {
        assert!(level < Self::LEVELS, "Invalid page table level: {}", level);
        let shift = Self::PAGE_OFFSET_WIDTH + (level as u32) * Self::VPN_WIDTH;
        (self.0 >> shift) & ((1 << Self::VPN_WIDTH) - 1)
    }

    /// Get all VPNs as [VPN0, VPN1, VPN2]
    ///
    /// Note: This ordering matches the level index used in page table walks
    /// - vpns\[0\] = VPN0 (level 0)
    /// - vpns\[1\] = VPN1 (level 1)
    /// - vpns\[2\] = VPN2 (level 2)
    pub fn vpns(&self) -> [u64; 3] {
        [self.vpn(0), self.vpn(1), self.vpn(2)]
    }

    /// Get the page-aligned virtual address
    pub fn page_aligned(&self) -> u64 {
        self.0 & !((1 << Self::PAGE_OFFSET_WIDTH) - 1)
    }

    /// Get the virtual page number (VPN)
    ///
    /// This is the address shifted right by page offset bits
    pub fn vpn_all(&self) -> u64 {
        self.0 >> Self::PAGE_OFFSET_WIDTH
    }
}

/// Sv39 page table operations
pub struct Sv39;

impl Sv39 {
    /// Page table entry size in bytes
    pub const PTE_SIZE: u64 = 8;
    /// Number of entries per page table
    pub const ENTRIES_PER_TABLE: usize = 512;
    /// Page table size in bytes
    pub const PAGE_TABLE_SIZE: usize = 4096;

    /// Calculate the address of a PTE in the page table
    ///
    /// # Arguments
    /// * `table_ppn` - Physical Page Number of the page table
    /// * `vpn` - Virtual Page Number index at this level
    ///
    /// # Returns
    /// Physical address of the PTE
    pub fn pte_address(table_ppn: u64, vpn: u64) -> u64 {
        (table_ppn << 12) + (vpn * Self::PTE_SIZE)
    }

    /// Build physical address from PTE and virtual address
    ///
    /// # Arguments
    /// * `pte` - Page table entry (leaf)
    /// * `vaddr` - Virtual address
    /// * `level` - Page table level where leaf was found
    ///
    /// # Returns
    /// The translated physical address
    pub fn build_physical_address(
        pte: &PageTableEntry,
        vaddr: VirtualAddress,
        level: usize,
    ) -> u64 {
        let offset = vaddr.page_offset();

        match level {
            0 => {
                // 4KB page: use all PPN bits
                let ppn = pte.ppn();
                (ppn << 12) | offset
            }
            1 => {
                // 2MB megapage: VPN[0] becomes part of offset
                let ppn = pte.ppn();
                let vpn0 = vaddr.vpn(0);
                ((ppn << 12) | (vpn0 << 12)) | offset
            }
            2 => {
                // 1GB gigapage: VPN[1:0] become part of offset
                let ppn = pte.ppn();
                let vpn0 = vaddr.vpn(0);
                let vpn1 = vaddr.vpn(1);
                ((ppn << 12) | (vpn1 << 21) | (vpn0 << 12)) | offset
            }
            _ => panic!("Invalid page table level: {}", level),
        }
    }

    /// Check if page size is valid for level
    pub const fn is_valid_page_size(level: usize) -> bool {
        matches!(level, 0..=2)
    }

    /// Get page size for level
    ///
    /// # Arguments
    /// * `level` - Page table level (0, 1, or 2)
    ///
    /// # Returns
    /// Page size in bytes
    pub const fn page_size(level: usize) -> u64 {
        match level {
            0 => 4096,               // 4KB
            1 => 2 * 1024 * 1024,    // 2MB
            2 => 1024 * 1024 * 1024, // 1GB
            _ => panic!("Invalid level"),
        }
    }

    /// Get page mask for level
    ///
    /// Returns a mask for the bits that are part of the offset at this level
    pub const fn page_mask(level: usize) -> u64 {
        Self::page_size(level) - 1
    }

    /// Check if an address is aligned to the page size for the given level
    pub fn is_aligned(addr: u64, level: usize) -> bool {
        addr & Self::page_mask(level) == 0
    }

    /// Align address down to page boundary for the given level
    pub fn align_down(addr: u64, level: usize) -> u64 {
        addr & !Self::page_mask(level)
    }

    /// Align address up to page boundary for the given level
    pub fn align_up(addr: u64, level: usize) -> u64 {
        Self::align_down(addr + Self::page_mask(level), level)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmu::pte::PagePermissions;

    #[test]
    fn test_virtual_address() {
        let va = VirtualAddress::new(0x1000).unwrap();
        assert_eq!(va.page_offset(), 0);
        assert_eq!(va.vpn(0), 1);

        let va = VirtualAddress::new(0x1234).unwrap();
        assert_eq!(va.page_offset(), 0x234);
    }

    #[test]
    fn test_invalid_virtual_address() {
        // Invalid sign extension - bits [63:39] not all 0 or all 1
        let result = VirtualAddress::new(0x0000_0080_0000_0000);
        assert!(result.is_err());

        // Valid: all zeros in high bits
        assert!(VirtualAddress::new(0x0000_0000_0000_0000).is_ok());
        // Valid: all ones in high bits (sign extended negative)
        assert!(VirtualAddress::new(0xFFFF_FFFF_FFFF_FFFF).is_ok());
    }

    #[test]
    fn test_vpn_extraction() {
        // 0x0040_0000 = VPN2=0, VPN1=2, VPN0=0
        let va = VirtualAddress::new(0x0040_0000).unwrap();
        assert_eq!(va.vpn(2), 0);
        assert_eq!(va.vpn(1), 2);
        assert_eq!(va.vpn(0), 0);

        // Check all VPNs
        let vpns = va.vpns();
        assert_eq!(vpns, [0, 2, 0]);
    }

    #[test]
    fn test_pte_address() {
        // Root PPN = 0x80000, VPN2 = 0 for address 0x0020_0000
        let root_ppn = 0x80000;
        let va = VirtualAddress::new(0x0020_0000).unwrap(); // VPN2=0, VPN1=1
        let pte_addr = Sv39::pte_address(root_ppn, va.vpn(2));

        // Expected: (0x80000 << 12) + (0 * 8) = 0x8000_0000
        assert_eq!(pte_addr, 0x80000 << 12);

        // Test with address that has VPN2 = 1 (0x4000_0000 and above)
        let va2 = VirtualAddress::new(0x4000_0000).unwrap(); // VPN2=1
        let pte_addr2 = Sv39::pte_address(root_ppn, va2.vpn(2));
        // Expected: (0x80000 << 12) + (1 * 8) = 0x8000_0008
        assert_eq!(pte_addr2, (0x80000 << 12) + 8);
    }

    #[test]
    fn test_build_physical_address_4kb() {
        // Level 0 (4KB page)
        let pte = PageTableEntry::new_leaf(0x12345, PagePermissions::rwx(), false);
        let va = VirtualAddress::new(0xABC).unwrap();
        let paddr = Sv39::build_physical_address(&pte, va, 0);

        // Expected: (0x12345 << 12) | 0xABC
        assert_eq!(paddr, (0x12345 << 12) | 0xABC);
    }

    #[test]
    fn test_build_physical_address_2mb() {
        // Level 1 (2MB page)
        let pte = PageTableEntry::new_leaf(0x100, PagePermissions::rwx(), false);
        // VA with VPN0=5, offset=0xABC
        let va = VirtualAddress::new((5 << 12) | 0xABC).unwrap();
        let paddr = Sv39::build_physical_address(&pte, va, 1);

        // For 2MB page: PPN full + VPN0 as part of offset
        // Expected: (0x100 << 12) | (5 << 12) | 0xABC = (0x100 << 12) | (5 << 12) | 0xABC
        assert_eq!(paddr, (0x100 << 12) | (5 << 12) | 0xABC);
    }

    #[test]
    fn test_build_physical_address_1gb() {
        // Level 2 (1GB page)
        let pte = PageTableEntry::new_leaf(0x10, PagePermissions::rwx(), false);
        // VA with VPN1=3, VPN0=5, offset=0xABC
        let va = VirtualAddress::new((3 << 21) | (5 << 12) | 0xABC).unwrap();
        let paddr = Sv39::build_physical_address(&pte, va, 2);

        // For 1GB page: PPN full + VPN1 + VPN0 as part of offset
        assert_eq!(paddr, (0x10 << 12) | (3 << 21) | (5 << 12) | 0xABC);
    }

    #[test]
    fn test_page_sizes() {
        assert_eq!(Sv39::page_size(0), 4096);
        assert_eq!(Sv39::page_size(1), 2 * 1024 * 1024);
        assert_eq!(Sv39::page_size(2), 1024 * 1024 * 1024);
    }

    #[test]
    fn test_page_alignment() {
        assert!(Sv39::is_aligned(0x1000, 0));
        assert!(!Sv39::is_aligned(0x1001, 0));

        assert!(Sv39::is_aligned(0x20_0000, 1));
        assert!(!Sv39::is_aligned(0x20_0001, 1));

        assert!(Sv39::is_aligned(0x4000_0000, 2));
        assert!(!Sv39::is_aligned(0x4000_0001, 2));
    }

    #[test]
    fn test_page_alignment_helpers() {
        assert_eq!(Sv39::align_down(0x1234, 0), 0x1000);
        assert_eq!(Sv39::align_up(0x1234, 0), 0x2000);

        assert_eq!(Sv39::align_down(0x1000, 0), 0x1000);
        assert_eq!(Sv39::align_up(0x1000, 0), 0x1000);
    }
}
