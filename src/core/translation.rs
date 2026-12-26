//! Hart-owned Sv39 address translation and unobserved native software TLB.
//!
//! On observed (`observe == true`), Debug Mode, and TLM / custom-port routes,
//! every translated fetch, load, store, and AMO effective address walks the
//! three-level Sv39 page table through the validated physical data port with
//! zero bypass (ADR-0002). Walk reads are `DataRead` requests at the
//! guest-physical PTE address; the step-9 A/D update is a walk-private
//! load-reserved/store-conditional envelope whose reservation is never the
//! Hart's architectural reservation (ADR-0002 §5).
//!
//! When observation is disabled (`observe == false`) on the native RAM route,
//! the Hart consults a private [`SoftwareTlb`] keyed by
//! `(vpn, asid, priv, sum, mxr, access_kind)` storing `(ppn, page_shift, perm)`.
//! Only verified leaf PTEs whose architectural A/D bits are already satisfied
//! (`A=1` for fetch or load; `A=1 && D=1` for store) are admitted after a
//! standard walk. Entries are deterministically invalidated on `SFENCE.VMA`,
//! `satp` writes, `mstatus`/`sstatus` translation-control writes (`SUM`, `MXR`,
//! `MPRV`, `MPP`), changes to ADUE, reset, and competing RAM or page-table writes.
//!
//! Fault classification follows ADR-0001 and ADR-0002. Page faults keep the
//! original virtual address in `mtval`; a target-rejected walk read or A/D
//! write-back is an access fault of the original access kind; host, protocol,
//! and unknown completions are `SimulatorFailure`, never guest traps. Under the
//! ADR-0004 bounded-turn transaction contract, step-9 leaf A/D updates perform
//! at most one walk-private LR/SC attempt (zero retries): a concurrent PTE
//! change observed on `LR` or a failed `SC` aborts the walk with
//! `SimulatorFailureKind::HostBackend` without issuing extra walk reads.

use super::{
    hart_issued_paddr, ExceptionCause, PrivilegeMode, RiscvCore, SimulatorFailureKind, StepOutcome,
    Trap, TrapExtra,
};
use crate::core::observation::{AtomicEffect, MemoryEffect};
use crate::csr::{
    mstatus, HGATP_MODE_SV39X4, HGATP_MODE_SV48X4, HGATP_MODE_SV57X4, HGATP_PPN_ALIGN_MASK,
    HGATP_VMID_MASK, SATP_MODE_SV39, SATP_MODE_SV48, SATP_MODE_SV57,
};
use crate::mmu::pte::{flags, PagePermissions, PageTableEntry};
use crate::physical::{
    AtomicAccessError, AtomicOrdering, AtomicRequest, AtomicReservationContext, ConditionalStatus,
    PhysicalAccessError, PhysicalAccessKind, PhysicalDataAccess, PhysicalRequest, PhysicalWidth,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Native RAM attachment metadata for the Hart-owned software TLB.
///
/// Present only when the Hart is bound to the native `SimpleMemory` route
/// (dev-plan D2). Carries the shared committed-write generation counter plus
/// the guest-physical native RAM window `(ram_base, ram_size)` so walks
/// through non-RAM targets (e.g., MMIO) are never admitted and non-RAM stores
/// never advance the tracked RAM write generation.
pub(super) struct NativeRamTlbBinding {
    pub(super) write_gen: Arc<AtomicU64>,
    pub(super) ram_base: u64,
    pub(super) ram_size: usize,
}

impl NativeRamTlbBinding {
    #[inline]
    pub(super) fn contains_span(&self, paddr: u64, width: usize) -> bool {
        crate::memory::contains_range(self.ram_base, self.ram_size, paddr, width)
    }
}

/// Virtual-memory paging geometry supported by the Hart's page-table walker.
///
/// `PagingMode` parameterizes the walker geometry across `Bare`, `Sv39` (3 levels),
/// `Sv48` (4 levels), and `Sv57` (5 levels).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PagingMode {
    Bare,
    Sv39,
    Sv48,
    Sv57,
}

impl PagingMode {
    /// Maximum number of page-table levels supported across Sv39/Sv48/Sv57.
    pub(crate) const MAX_LEVELS: usize = 5;

    /// Decodes `satp.MODE` gated by the Hart's configured `max_paging` capability.
    /// Modes above `max_paging` degrade to `Bare` as defense-in-depth alongside
    /// `CsrFile`'s `satp.MODE` WARL enforcement.
    #[inline]
    pub(crate) const fn from_satp_capped(satp: u64, max_paging: crate::isa::MaxPagingMode) -> Self {
        match (satp >> 60, max_paging) {
            (SATP_MODE_SV39, _) => Self::Sv39,
            (SATP_MODE_SV48, crate::isa::MaxPagingMode::Sv48 | crate::isa::MaxPagingMode::Sv57) => {
                Self::Sv48
            }
            (SATP_MODE_SV57, crate::isa::MaxPagingMode::Sv57) => Self::Sv57,
            _ => Self::Bare,
        }
    }

    #[inline]
    pub(crate) const fn is_paged(self) -> bool {
        !matches!(self, Self::Bare)
    }

    #[inline]
    pub(crate) const fn levels(self) -> usize {
        match self {
            Self::Bare => 0,
            Self::Sv39 => 3,
            Self::Sv48 => 4,
            Self::Sv57 => 5,
        }
    }

    #[inline]
    pub(crate) const fn va_bits(self) -> u32 {
        match self {
            Self::Bare => 64,
            _ => 12 + (self.levels() as u32) * 9,
        }
    }

    #[inline]
    pub(crate) const fn level_shift(self, level: usize) -> u32 {
        assert!(level < self.levels(), "invalid page table level");
        12 + (level as u32) * 9
    }

    #[cfg(test)]
    #[inline]
    pub(crate) const fn page_size(self, level: usize) -> u64 {
        1u64 << self.level_shift(level)
    }

    #[inline]
    pub(crate) const fn is_canonical(self, vaddr: u64) -> bool {
        match self {
            Self::Bare => true,
            _ => {
                let shift = 64 - self.va_bits();
                (((vaddr as i64) << shift) >> shift) as u64 == vaddr
            }
        }
    }

    #[inline]
    pub(crate) const fn vpn(self, vaddr: u64, level: usize) -> u64 {
        (vaddr >> self.level_shift(level)) & 0x1FF
    }

    #[inline]
    #[cfg(test)]
    pub(crate) const fn max_walk_reads(self) -> usize {
        self.levels()
    }

    #[inline]
    pub(crate) const fn pte_address(table_ppn: u64, vpn: u64) -> u64 {
        (table_ppn << 12) + (vpn * 8)
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn build_physical_address(
        self,
        pte: &PageTableEntry,
        vaddr: u64,
        level: usize,
    ) -> u64 {
        let offset_mask = self.page_size(level) - 1;
        ((pte.ppn() << 12) & !offset_mask) | (vaddr & offset_mask)
    }
}

/// G-stage virtual-memory paging geometry (`hgatp`: `Bare`, `Sv39x4`, `Sv48x4`, `Sv57x4`).
///
/// Per RISC-V Privileged ISA §18.5, G-stage extends the root table by 4x (16 KiB,
/// 2048 8-byte PTEs, 11-bit root VPN index, `hgatp.PPN[1:0] == 0`) and extends
/// guest-physical addresses by 2 bits (`41`, `50`, or `59` bits) with **zero-extension**
/// (upper GPA bits must be zero).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GStageMode {
    Bare,
    Sv39x4,
    Sv48x4,
    Sv57x4,
}

impl GStageMode {
    /// Decodes `hgatp.MODE` gated by `max_paging` (`Sv39` -> `Sv39x4`,
    /// `Sv48` -> `Sv39x4`/`Sv48x4`, `Sv57` -> `Sv39x4`/`Sv48x4`/`Sv57x4`).
    #[inline]
    pub(crate) const fn from_hgatp_capped(
        hgatp: u64,
        max_paging: crate::isa::MaxPagingMode,
    ) -> Self {
        match (hgatp >> 60, max_paging) {
            (HGATP_MODE_SV39X4, _) => Self::Sv39x4,
            (
                HGATP_MODE_SV48X4,
                crate::isa::MaxPagingMode::Sv48 | crate::isa::MaxPagingMode::Sv57,
            ) => Self::Sv48x4,
            (HGATP_MODE_SV57X4, crate::isa::MaxPagingMode::Sv57) => Self::Sv57x4,
            _ => Self::Bare,
        }
    }

    #[inline]
    pub(crate) const fn is_paged(self) -> bool {
        !matches!(self, Self::Bare)
    }

    #[inline]
    pub(crate) const fn levels(self) -> usize {
        match self {
            Self::Bare => 0,
            Self::Sv39x4 => 3,
            Self::Sv48x4 => 4,
            Self::Sv57x4 => 5,
        }
    }

    #[inline]
    pub(crate) const fn gpa_bits(self) -> u32 {
        match self {
            Self::Bare => 64,
            Self::Sv39x4 => 41,
            Self::Sv48x4 => 50,
            Self::Sv57x4 => 59,
        }
    }

    #[inline]
    pub(crate) const fn is_valid_gpa(self, gpa: u64) -> bool {
        match self {
            Self::Bare => true,
            _ => (gpa >> self.gpa_bits()) == 0,
        }
    }

    #[inline]
    pub(crate) const fn level_shift(self, level: usize) -> u32 {
        assert!(level < self.levels(), "invalid G-stage page table level");
        12 + (level as u32) * 9
    }

    #[inline]
    pub(crate) const fn vpn(self, gpa: u64, level: usize) -> u64 {
        let mask = if level + 1 == self.levels() {
            0x7FF
        } else {
            0x1FF
        };
        (gpa >> self.level_shift(level)) & mask
    }

    #[inline]
    pub(crate) const fn root_table_paddr(hgatp: u64) -> u64 {
        (hgatp & HGATP_PPN_ALIGN_MASK) << 12
    }
}

/// Applies ratified pointer masking (`Smnpm`/`Ssnpm`/`Supm`) to an explicit data
/// virtual address: zero-extends bits `[63 - pmlen : 0]` when `paged == false` (`Bare`),
/// or sign-extends bit `63 - pmlen` into `[63 : 64 - pmlen]` when `paged == true`
/// (`Sv39`/`Sv48`/`Sv57`).
#[inline]
pub(crate) const fn apply_pointer_mask(addr: u64, pmlen: u8, paged: bool) -> u64 {
    if pmlen == 0 {
        return addr;
    }
    if paged {
        (((addr as i64) << pmlen) >> pmlen) as u64
    } else {
        let keep_bits = 64 - (pmlen as u32);
        addr & ((1u64 << keep_bits) - 1)
    }
}

/// Fault raised when a [`PhysicalPermissionChecker`] denies a physical access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalPermissionFault {
    pub paddr: u64,
    pub access: PhysicalAccessKind,
    pub privilege: PrivilegeMode,
}

/// Authoritative physical-permission check hook (e.g., future PMP).
///
/// Invoked at the authoritative physical-access boundary for both explicit
/// accesses (bare and translated) and implicit page-table PTE reads/writes.
/// Returning `Err` maps directly to the architectural `AccessFault` for the
/// originating access kind without issuing a backend transaction.
pub trait PhysicalPermissionChecker: Send + Sync + std::fmt::Debug {
    /// Checks physical access permissions over the contiguous byte span
    /// `[paddr, paddr + len)`. On denial, `PhysicalPermissionFault::paddr`
    /// should identify the first offending physical byte within the span.
    fn check_physical(
        &self,
        paddr: u64,
        len: usize,
        access: PhysicalAccessKind,
        privilege: PrivilegeMode,
    ) -> Result<(), PhysicalPermissionFault>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PhysicalCheckMode {
    /// Check the single physical access kind corresponding to `AccessKind`.
    Standard,
    /// Require both `DataRead` and `DataWrite` (read-modify-write AMOs).
    ReadAndWrite,
    /// Permit if either `DataRead` or `DataWrite` holds (`cbo.{clean,flush,inval}`).
    ReadOrWrite,
    /// Require both `DataRead` and `InstructionFetch` (`hlvx.hu`, `hlvx.wu`).
    ReadAndExecute,
}

#[inline]
fn physical_fault_tval(
    span_va: u64,
    span_pa: u64,
    len: usize,
    fault: PhysicalPermissionFault,
) -> u64 {
    if fault.paddr >= span_pa && fault.paddr < span_pa.saturating_add(len as u64) {
        span_va.wrapping_add(fault.paddr - span_pa)
    } else {
        span_va
    }
}

/// Number of sets in the 2-way 4 KiB software TLB table (power of two).
const TLB_4K_SETS: usize = 256;
/// Ways per set in the 4 KiB software TLB table.
const TLB_4K_WAYS: usize = 2;
/// Total 4 KiB slots (256 sets × 2 ways = 512 entries).
const TLB_4K_SLOTS: usize = TLB_4K_SETS * TLB_4K_WAYS;
/// Fully-associative slots for superpages (2 MiB, 1 GiB, and future Sv48/Sv57).
const TLB_SUPERPAGE_SLOTS: usize = 16;
/// Upper bound on exact tracked 4 KiB page-table guest-physical page numbers
/// before conservatively treating any RAM store as a potential PT write.
const MAX_TRACKED_PT_PAGES: usize = 512;

/// The original access kind a translation serves. It selects the fault cause
/// and is retained through every failure path (ADR-0001 §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub(crate) enum AccessKind {
    Fetch = 0,
    Load = 1,
    Store = 2,
}

impl AccessKind {
    const fn physical_kind(self) -> PhysicalAccessKind {
        match self {
            Self::Fetch => PhysicalAccessKind::Fetch,
            Self::Load => PhysicalAccessKind::DataRead,
            Self::Store => PhysicalAccessKind::DataWrite,
        }
    }

    fn page_fault(self) -> ExceptionCause {
        match self {
            Self::Fetch => ExceptionCause::InstructionPageFault,
            Self::Load => ExceptionCause::LoadPageFault,
            Self::Store => ExceptionCause::StorePageFault,
        }
    }

    fn guest_page_fault(self) -> ExceptionCause {
        match self {
            Self::Fetch => ExceptionCause::InstructionGuestPageFault,
            Self::Load => ExceptionCause::LoadGuestPageFault,
            Self::Store => ExceptionCause::StoreGuestPageFault,
        }
    }

    fn access_fault(self) -> ExceptionCause {
        match self {
            Self::Fetch => ExceptionCause::InstructionAccessFault,
            Self::Load => ExceptionCause::LoadAccessFault,
            Self::Store => ExceptionCause::StoreAccessFault,
        }
    }
}

/// Lookup key for the Hart-owned software TLB (dev-plan D2, M4-B).
///
/// Keyed by `(vpn, asid, vmid, virtualized, vsatp_root, hgatp_root, privilege, sum, mxr, g_mxr, is_hlvx, access_kind)`.
/// `vpn` retains all upper bits (`va >> 12`, with the low `page_shift - 12` bits cleared for
/// superpages) so non-canonical addresses can never alias a cached entry, host `V=0` and guest
/// `V=1` (per-VMID) never alias, and `hlvx.*` never aliases normal loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SoftwareTlbKey {
    pub(crate) vpn: u64,
    pub(crate) asid: u16,
    pub(crate) vmid: u16,
    pub(crate) virtualized: bool,
    pub(crate) vsatp_root: u64,
    pub(crate) hgatp_root: u64,
    pub(crate) privilege: PrivilegeMode,
    pub(crate) sum: bool,
    pub(crate) mxr: bool,
    pub(crate) g_mxr: bool,
    pub(crate) is_hlvx: bool,
    pub(crate) access_kind: AccessKind,
}

impl SoftwareTlbKey {
    pub(super) const EMPTY: Self = Self {
        vpn: 0,
        asid: 0,
        vmid: 0,
        virtualized: false,
        vsatp_root: 0,
        hgatp_root: 0,
        privilege: PrivilegeMode::User,
        sum: false,
        mxr: false,
        g_mxr: false,
        is_hlvx: false,
        access_kind: AccessKind::Fetch,
    };
}

/// Cached translation value for one verified leaf PTE (dev-plan D2).
///
/// Stores `(ppn, page_shift, perm)` where `ppn` is the leaf PTE's base
/// 4 KiB-granule PPN (with the low `page_shift - 12` bits zero) and
/// `page_shift` is 12 (4 KiB), 21 (2 MiB), or 30 (1 GiB) for Sv39 (and
/// 39 / 48 for future Sv48 / Sv57 modes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SoftwareTlbValue {
    pub(crate) ppn: u64,
    pub(crate) page_shift: u8,
    pub(crate) perm: PagePermissions,
}

impl SoftwareTlbValue {
    /// Computes the guest-physical address for `va` under this entry.
    #[inline]
    pub(crate) fn translate(self, va: u64) -> u64 {
        let offset_mask = (1u64 << self.page_shift) - 1;
        (self.ppn << 12) | (va & offset_mask)
    }
}

/// Resolved translation returned by a software TLB hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SoftwareTlbLookup {
    pub(crate) paddr: u64,
    pub(crate) ppn: u64,
    pub(crate) page_shift: u8,
    pub(crate) perm: PagePermissions,
}

/// Counters for software TLB verification and diagnostics.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SoftwareTlbStats {
    pub(crate) hits: u64,
    pub(crate) misses: u64,
    pub(crate) admissions: u64,
    pub(crate) invalidations: u64,
}

#[derive(Debug, Clone, Copy)]
struct GpaTracking {
    gpa_vpn: u64,
    g_page_shift: u8,
    vs_pt_gpa_vpns: [u64; PagingMode::MAX_LEVELS],
    vs_pt_g_page_shifts: [u8; PagingMode::MAX_LEVELS],
    vs_pt_gpa_count: u8,
}

impl GpaTracking {
    const NONE: Self = Self {
        gpa_vpn: 0,
        g_page_shift: 0,
        vs_pt_gpa_vpns: [0; PagingMode::MAX_LEVELS],
        vs_pt_g_page_shifts: [0; PagingMode::MAX_LEVELS],
        vs_pt_gpa_count: 0,
    };

    #[inline]
    fn matches_gpa(self, gpa: u64) -> bool {
        let target_vpn = gpa >> 12;
        if self.g_page_shift != 0
            && (target_vpn & superpage_vpn_mask(self.g_page_shift)) == self.gpa_vpn
        {
            return true;
        }
        for i in 0..self.vs_pt_gpa_count as usize {
            let shift = self.vs_pt_g_page_shifts[i];
            let masked_target = if shift != 0 {
                target_vpn & superpage_vpn_mask(shift)
            } else {
                target_vpn
            };
            if masked_target == self.vs_pt_gpa_vpns[i] {
                return true;
            }
        }
        false
    }
}

#[derive(Debug, Clone, Copy)]
struct TlbSlot {
    valid: bool,
    key: SoftwareTlbKey,
    value: SoftwareTlbValue,
    gpa_tracking: GpaTracking,
}

impl TlbSlot {
    const EMPTY: Self = Self {
        valid: false,
        key: SoftwareTlbKey {
            vpn: 0,
            asid: 0,
            vmid: 0,
            virtualized: false,
            vsatp_root: 0,
            hgatp_root: 0,
            privilege: PrivilegeMode::User,
            sum: false,
            mxr: false,
            g_mxr: false,
            is_hlvx: false,
            access_kind: AccessKind::Fetch,
        },
        value: SoftwareTlbValue {
            ppn: 0,
            page_shift: 12,
            perm: PagePermissions::none(),
        },
        gpa_tracking: GpaTracking::NONE,
    };
}

/// Mask over `va >> 12` that zeroes the sub-superpage VPN bits while keeping
/// all upper canonical sign-extension bits intact.
#[inline]
const fn superpage_vpn_mask(page_shift: u8) -> u64 {
    let vpn_shift = page_shift - 12;
    !((1u64 << vpn_shift) - 1)
}

#[inline]
const fn pt_bloom_bit(ppn: u64) -> u64 {
    let h = ppn.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    1u64 << ((h >> 58) as u32)
}

/// Hart-owned software TLB for unobserved native RAM execution (dev-plan D2).
///
/// Combines a 2-way set-associative 4 KiB table (256 sets × 2 ways = 512 slots)
/// with a 16-entry fully-associative superpage table (2 MiB / 1 GiB, ready for
/// Sv48 / Sv57), plus epoch and page-table-page tracking for deterministic
/// invalidation on CSR updates, `SFENCE.VMA`, reset, and RAM writes.
pub(crate) struct SoftwareTlb {
    entries_4k: [TlbSlot; TLB_4K_SLOTS],
    /// Per-set LRU victim way bit (0 or 1) for the 2-way 4 KiB table.
    lru_way: [u64; TLB_4K_SETS / 64],
    superpages: [TlbSlot; TLB_SUPERPAGE_SLOTS],
    /// High-water mark of initialized slots in `superpages` for O(1) skip
    /// when no superpages are cached.
    superpage_count: usize,
    /// Round-robin replacement cursor in `superpages`.
    superpage_next: usize,
    /// 64-bit bloom filter over tracked 4 KiB page-table physical pages.
    pt_bloom: u64,
    /// Exact tracked 4 KiB page-table guest-physical page numbers.
    pt_pages: Vec<u64>,
    /// True if more than `MAX_TRACKED_PT_PAGES` distinct PT pages were seen
    /// since the last full invalidation.
    pt_pages_overflow: bool,
    /// Number of times `pt_pages_overflow` transitioned `false -> true`.
    pt_pages_overflow_count: u64,
    /// Peak number of tracked PT pages observed before overflow.
    pt_pages_tracked_peak: usize,
    /// Last synchronized `SimpleMemory::write_generation`.
    ram_write_gen: u64,
    /// Last synchronized `DirtyPageLog` sequence number (used when `num_harts > 1`).
    synced_dirty_seq: u64,
    /// Last synchronized `DirtyPageLog` bulk-invalidation generation.
    synced_bulk_gen: u64,
    /// Last synchronized `CsrFile::translation_epoch` (for legacy 6-arg sync API).
    #[cfg(test)]
    csr_epoch: u64,
    /// Last synchronized `satp` value (for legacy 6-arg sync API).
    #[cfg(test)]
    satp: u64,
    /// Last synchronized `mstatus & mstatus::TRANSLATION_CONTROL_MASK`.
    #[cfg(test)]
    mstatus_ctrl: u64,
    /// Last synchronized host/G-stage `Svpbmt` active state (`rva23 && menvcfg.PBMTE`).
    svpbmt_enabled: bool,
    /// Last synchronized VS-stage `Svpbmt` active state (`rva23 && menvcfg.PBMTE && henvcfg.PBMTE`).
    svpbmt_guest_enabled: bool,
    /// Last synchronized `Svnapot` capability state.
    svnapot_enabled: bool,
    /// Per-scope CSR epochs from `CsrFile::tlb_epochs()`.
    tlb_global_epoch: u64,
    tlb_host_epoch: u64,
    tlb_vs_epoch: u64,
    tlb_hgatp_epoch: u64,
    stats: SoftwareTlbStats,
}

impl SoftwareTlb {
    #[allow(dead_code)] // Convenience constructor for tests and future callers.
    pub(crate) fn new() -> Self {
        Self::with_epochs(0, 0, 0, 0, false, false)
    }

    pub(crate) fn with_epochs(
        ram_write_gen: u64,
        #[allow(unused_variables)] csr_epoch: u64,
        #[allow(unused_variables)] satp: u64,
        #[allow(unused_variables)] mstatus_ctrl: u64,
        svpbmt_enabled: bool,
        svnapot_enabled: bool,
    ) -> Self {
        Self {
            entries_4k: [TlbSlot::EMPTY; TLB_4K_SLOTS],
            lru_way: [0; TLB_4K_SETS / 64],
            superpages: [TlbSlot::EMPTY; TLB_SUPERPAGE_SLOTS],
            superpage_count: 0,
            superpage_next: 0,
            pt_bloom: 0,
            pt_pages: Vec::new(),
            pt_pages_overflow: false,
            pt_pages_overflow_count: 0,
            pt_pages_tracked_peak: 0,
            ram_write_gen,
            synced_dirty_seq: 0,
            synced_bulk_gen: 0,
            #[cfg(test)]
            csr_epoch,
            #[cfg(test)]
            satp,
            #[cfg(test)]
            mstatus_ctrl,
            svpbmt_enabled,
            svpbmt_guest_enabled: svpbmt_enabled,
            svnapot_enabled,
            tlb_global_epoch: 0,
            tlb_host_epoch: 0,
            tlb_vs_epoch: 0,
            tlb_hgatp_epoch: 0,
            stats: SoftwareTlbStats::default(),
        }
    }

    #[inline]
    fn set_index(vpn: u64, access_kind: AccessKind) -> usize {
        // Spread Fetch (0), Load (85), and Store (170) into distinct sets so
        // instruction fetch and data accesses to the same 4 KiB page never
        // contend for the same set.
        let mix = vpn ^ ((access_kind as u64) * 85);
        (mix as usize) & (TLB_4K_SETS - 1)
    }

    #[inline]
    fn lru_victim(&self, set: usize) -> usize {
        ((self.lru_way[set >> 6] >> (set & 63)) & 1) as usize
    }

    #[inline]
    fn set_lru_victim(&mut self, set: usize, victim_way: usize) {
        let bit = 1u64 << (set & 63);
        if victim_way == 1 {
            self.lru_way[set >> 6] |= bit;
        } else {
            self.lru_way[set >> 6] &= !bit;
        }
    }

    /// True when the TLB's tracked RAM write generation and CSR translation
    /// epochs already match the supplied current values.
    #[cfg(test)]
    #[inline]
    pub(crate) fn is_synced_with(
        &self,
        ram_write_gen: u64,
        csr_epoch: u64,
        satp: u64,
        mstatus_ctrl: u64,
        svpbmt_enabled: bool,
        svnapot_enabled: bool,
    ) -> bool {
        self.ram_write_gen == ram_write_gen
            && self.csr_epoch == csr_epoch
            && self.satp == satp
            && self.mstatus_ctrl == mstatus_ctrl
            && self.svpbmt_enabled == svpbmt_enabled
            && self.svnapot_enabled == svnapot_enabled
    }

    /// True when all per-scope epochs match the Hart's current `CsrFile::tlb_epochs()`.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn is_synced_with_all(
        &self,
        ram_write_gen: u64,
        global_epoch: u64,
        host_epoch: u64,
        vs_epoch: u64,
        hgatp_epoch: u64,
        svpbmt_host: bool,
        svpbmt_guest: bool,
        svnapot_enabled: bool,
    ) -> bool {
        self.ram_write_gen == ram_write_gen
            && self.tlb_global_epoch == global_epoch
            && self.tlb_host_epoch == host_epoch
            && self.tlb_vs_epoch == vs_epoch
            && self.tlb_hgatp_epoch == hgatp_epoch
            && self.svpbmt_enabled == svpbmt_host
            && self.svpbmt_guest_enabled == svpbmt_guest
            && self.svnapot_enabled == svnapot_enabled
    }

    /// Synchronizes the TLB against the current RAM write generation and
    /// translation-control CSR state, invalidating all entries if any
    /// tracked epoch or control value changed.
    #[cfg(test)]
    #[inline]
    pub(crate) fn sync_epochs(
        &mut self,
        ram_write_gen: u64,
        csr_epoch: u64,
        satp: u64,
        mstatus_ctrl: u64,
        svpbmt_enabled: bool,
        svnapot_enabled: bool,
    ) {
        if !self.is_synced_with(
            ram_write_gen,
            csr_epoch,
            satp,
            mstatus_ctrl,
            svpbmt_enabled,
            svnapot_enabled,
        ) {
            self.invalidate_all();
            self.ram_write_gen = ram_write_gen;
            self.csr_epoch = csr_epoch;
            self.satp = satp;
            self.mstatus_ctrl = mstatus_ctrl;
            self.svpbmt_enabled = svpbmt_enabled;
            self.svpbmt_guest_enabled = svpbmt_enabled;
            self.svnapot_enabled = svnapot_enabled;
        }
    }

    /// Synchronizes per-scope epochs without flushing unrelated `V` or `VMID` entries.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sync_all_epochs(
        &mut self,
        ram_write_gen: u64,
        global_epoch: u64,
        host_epoch: u64,
        vs_epoch: u64,
        vs_vmid: u16,
        hgatp_epoch: u64,
        hgatp_vmid: u16,
        svpbmt_host: bool,
        svpbmt_guest: bool,
        svnapot_enabled: bool,
    ) {
        if self.ram_write_gen != ram_write_gen
            || self.tlb_global_epoch != global_epoch
            || self.svpbmt_enabled != svpbmt_host
            || self.svpbmt_guest_enabled != svpbmt_guest
            || self.svnapot_enabled != svnapot_enabled
        {
            self.invalidate_all();
            self.ram_write_gen = ram_write_gen;
            self.tlb_global_epoch = global_epoch;
            self.tlb_host_epoch = host_epoch;
            self.tlb_vs_epoch = vs_epoch;
            self.tlb_hgatp_epoch = hgatp_epoch;
            self.svpbmt_enabled = svpbmt_host;
            self.svpbmt_guest_enabled = svpbmt_guest;
            self.svnapot_enabled = svnapot_enabled;
            return;
        }
        if self.tlb_host_epoch != host_epoch {
            self.invalidate_host();
            self.tlb_host_epoch = host_epoch;
        }
        if self.tlb_vs_epoch != vs_epoch {
            if vs_epoch == self.tlb_vs_epoch.wrapping_add(1) {
                self.invalidate_vmid(vs_vmid);
            } else {
                self.invalidate_all_virtualized();
            }
            self.tlb_vs_epoch = vs_epoch;
        }
        if self.tlb_hgatp_epoch != hgatp_epoch {
            if hgatp_epoch == self.tlb_hgatp_epoch.wrapping_add(1) {
                self.invalidate_vmid(hgatp_vmid);
            } else {
                self.invalidate_all_virtualized();
            }
            self.tlb_hgatp_epoch = hgatp_epoch;
        }
    }

    /// Looks up `(va, asid, privilege, sum, mxr, access_kind)` in non-virtualized (`V=0`) mode.
    ///
    /// Conservative Global (`G`) policy: cached entries always require an exact
    /// `asid` match (including entries whose leaf PTE had `G=1`), and
    /// ASID-selective `SFENCE.VMA` invalidations conservatively evict matching
    /// entries regardless of `G`. Over-fencing is architecturally permitted by
    /// the RISC-V Privileged Specification and has no hit-rate cost under the
    /// current `ASIDLEN = 0` profile.
    #[cfg(test)]
    #[inline]
    pub(crate) fn lookup(
        &mut self,
        va: u64,
        asid: u16,
        privilege: PrivilegeMode,
        sum: bool,
        mxr: bool,
        access_kind: AccessKind,
    ) -> Option<SoftwareTlbLookup> {
        self.lookup_in_mode(
            va,
            asid,
            0,
            false,
            0,
            0,
            privilege,
            sum,
            mxr,
            false,
            false,
            access_kind,
        )
    }

    /// Looks up an entry tagged with `(virtualized, vmid, vsatp_root, hgatp_root, asid, privilege, sum, mxr, g_mxr, is_hlvx, access_kind)`.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn lookup_in_mode(
        &mut self,
        va: u64,
        asid: u16,
        vmid: u16,
        virtualized: bool,
        vsatp_root: u64,
        hgatp_root: u64,
        privilege: PrivilegeMode,
        sum: bool,
        mxr: bool,
        g_mxr: bool,
        is_hlvx: bool,
        access_kind: AccessKind,
    ) -> Option<SoftwareTlbLookup> {
        let vpn = va >> 12;
        let key = SoftwareTlbKey {
            vpn,
            asid,
            vmid,
            virtualized,
            vsatp_root,
            hgatp_root,
            privilege,
            sum,
            mxr,
            g_mxr,
            is_hlvx,
            access_kind,
        };
        let set = Self::set_index(vpn, access_kind);
        let base = set * TLB_4K_WAYS;
        for way in 0..TLB_4K_WAYS {
            let slot = self.entries_4k[base + way];
            if slot.valid && slot.key == key {
                self.set_lru_victim(set, 1 - way);
                self.stats.hits += 1;
                return Some(SoftwareTlbLookup {
                    paddr: slot.value.translate(va),
                    ppn: slot.value.ppn,
                    page_shift: slot.value.page_shift,
                    perm: slot.value.perm,
                });
            }
        }
        if self.superpage_count > 0 {
            for slot in &self.superpages[..self.superpage_count] {
                if !slot.valid {
                    continue;
                }
                if slot.key.asid == asid
                    && slot.key.vmid == vmid
                    && slot.key.virtualized == virtualized
                    && slot.key.vsatp_root == vsatp_root
                    && slot.key.hgatp_root == hgatp_root
                    && slot.key.privilege == privilege
                    && slot.key.sum == sum
                    && slot.key.mxr == mxr
                    && slot.key.g_mxr == g_mxr
                    && slot.key.is_hlvx == is_hlvx
                    && slot.key.access_kind == access_kind
                    && (vpn & superpage_vpn_mask(slot.value.page_shift)) == slot.key.vpn
                {
                    self.stats.hits += 1;
                    return Some(SoftwareTlbLookup {
                        paddr: slot.value.translate(va),
                        ppn: slot.value.ppn,
                        page_shift: slot.value.page_shift,
                        perm: slot.value.perm,
                    });
                }
            }
        }
        self.stats.misses += 1;
        None
    }

    /// Admits a verified single-stage leaf PTE into the software TLB in `V=0` mode.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn admit(
        &mut self,
        va: u64,
        asid: u16,
        privilege: PrivilegeMode,
        sum: bool,
        mxr: bool,
        access_kind: AccessKind,
        pte: PageTableEntry,
        page_shift: u8,
        walk_pt_pages: &[u64],
    ) -> bool {
        if privilege == PrivilegeMode::Machine {
            return false;
        }
        if !matches!(page_shift, 12 | 16 | 21 | 30 | 39 | 48) {
            return false;
        }
        if !pte.is_valid_leaf()
            || !pte.has_valid_permissions()
            || !pte.valid_leaf_upper_bits_with_capabilities(
                self.svpbmt_enabled,
                self.svnapot_enabled && page_shift == flags::NAPOT_64K_PAGE_SHIFT,
            )
        {
            return false;
        }
        let low_ppn_mask = (1u64 << (page_shift - 12)) - 1;
        if page_shift == flags::NAPOT_64K_PAGE_SHIFT {
            if !self.svnapot_enabled || !pte.is_valid_napot_64k() {
                return false;
            }
        } else if pte.is_napot() || (pte.ppn() & low_ppn_mask != 0) {
            return false;
        }
        let base_ppn = pte.ppn() & !low_ppn_mask;
        if !pte.is_accessed() {
            return false;
        }
        if access_kind == AccessKind::Store && !pte.is_dirty() {
            return false;
        }
        let status = (if sum { mstatus::SUM } else { 0 }) | (if mxr { mstatus::MXR } else { 0 });
        if !leaf_permits(&pte, access_kind, privilege, status) {
            return false;
        }
        self.insert_slot(
            va,
            SoftwareTlbKey {
                vpn: (va >> 12) & superpage_vpn_mask(page_shift),
                asid,
                vmid: 0,
                virtualized: false,
                vsatp_root: 0,
                hgatp_root: 0,
                privilege,
                sum,
                mxr,
                g_mxr: false,
                is_hlvx: false,
                access_kind,
            },
            SoftwareTlbValue {
                ppn: base_ppn,
                page_shift,
                perm: pte.permissions(),
            },
            GpaTracking::NONE,
            walk_pt_pages,
        );
        true
    }

    /// Admits an already-verified (single-stage or two-stage) translation into the TLB.
    #[allow(clippy::too_many_arguments)]
    fn admit_resolved(
        &mut self,
        va: u64,
        key_template: SoftwareTlbKey,
        base_ppn: u64,
        page_shift: u8,
        perm: PagePermissions,
        gpa_tracking: GpaTracking,
        walk_pt_pages: &[u64],
    ) -> bool {
        if key_template.privilege == PrivilegeMode::Machine
            || !matches!(page_shift, 12 | 16 | 21 | 30 | 39 | 48)
        {
            return false;
        }
        self.insert_slot(
            va,
            SoftwareTlbKey {
                vpn: (va >> 12) & superpage_vpn_mask(page_shift),
                ..key_template
            },
            SoftwareTlbValue {
                ppn: base_ppn,
                page_shift,
                perm,
            },
            gpa_tracking,
            walk_pt_pages,
        );
        true
    }

    #[cfg(test)]
    pub(super) fn insert_for_test(
        &mut self,
        va: u64,
        key: SoftwareTlbKey,
        value: SoftwareTlbValue,
        walk_pt_pages: &[u64],
    ) {
        self.insert_slot(va, key, value, GpaTracking::NONE, walk_pt_pages);
    }

    fn insert_slot(
        &mut self,
        _va: u64,
        key: SoftwareTlbKey,
        value: SoftwareTlbValue,
        gpa_tracking: GpaTracking,
        walk_pt_pages: &[u64],
    ) {
        for &pt_ppn in walk_pt_pages {
            self.record_pt_page(pt_ppn);
        }

        let slot = TlbSlot {
            valid: true,
            key,
            value,
            gpa_tracking,
        };

        if value.page_shift == 12 {
            let set = Self::set_index(key.vpn, key.access_kind);
            let base = set * TLB_4K_WAYS;
            for way in 0..TLB_4K_WAYS {
                let existing = &mut self.entries_4k[base + way];
                if !existing.valid || existing.key == slot.key {
                    *existing = slot;
                    self.set_lru_victim(set, 1 - way);
                    self.stats.admissions += 1;
                    return;
                }
            }
            let victim = self.lru_victim(set);
            self.entries_4k[base + victim] = slot;
            self.set_lru_victim(set, 1 - victim);
        } else {
            let mut empty_idx = None;
            for idx in 0..self.superpage_count {
                if self.superpages[idx].valid && self.superpages[idx].key == slot.key {
                    self.superpages[idx] = slot;
                    self.stats.admissions += 1;
                    return;
                }
                if !self.superpages[idx].valid && empty_idx.is_none() {
                    empty_idx = Some(idx);
                }
            }
            if let Some(idx) = empty_idx {
                self.superpages[idx] = slot;
            } else if self.superpage_count < TLB_SUPERPAGE_SLOTS {
                self.superpages[self.superpage_count] = slot;
                self.superpage_count += 1;
            } else {
                let idx = self.superpage_next;
                self.superpages[idx] = slot;
                self.superpage_next = (idx + 1) % TLB_SUPERPAGE_SLOTS;
            }
        }
        self.stats.admissions += 1;
    }

    #[inline]
    fn record_pt_page(&mut self, pt_ppn: u64) {
        self.pt_bloom |= pt_bloom_bit(pt_ppn);
        if self.pt_pages_overflow {
            return;
        }
        if !self.pt_pages.contains(&pt_ppn) {
            if self.pt_pages.len() < MAX_TRACKED_PT_PAGES {
                self.pt_pages.push(pt_ppn);
                if self.pt_pages.len() > self.pt_pages_tracked_peak {
                    self.pt_pages_tracked_peak = self.pt_pages.len();
                }
            } else {
                self.pt_pages_overflow = true;
                self.pt_pages_overflow_count += 1;
            }
        }
    }

    /// True if `ppn` (guest-physical 4 KiB page number `paddr >> 12`) is among
    /// the page-table pages read by walks backing currently cached entries.
    #[inline]
    pub(crate) fn is_page_table_page(&self, ppn: u64) -> bool {
        if self.pt_pages_overflow {
            return true;
        }
        if self.pt_bloom & pt_bloom_bit(ppn) == 0 {
            return false;
        }
        self.pt_pages.contains(&ppn)
    }

    /// Returns the largest 4 KiB-aligned inclusive physical sub-range
    /// `[lo, hi_incl]` inside `[pa_lo, pa_hi_incl]` containing `pa_page` that
    /// overlaps zero tracked page-table pages, or `None` if `pa_page` itself is
    /// a tracked page-table page or tracking overflowed.
    pub(crate) fn clean_store_subrange(
        &self,
        pa_lo: u64,
        pa_hi_incl: u64,
        pa_page: u64,
    ) -> Option<(u64, u64)> {
        if self.pt_pages_overflow || pa_page < pa_lo || pa_page > pa_hi_incl {
            return None;
        }
        let mut lo = pa_lo;
        let mut hi_incl = pa_hi_incl;
        for &pt_ppn in &self.pt_pages {
            let pt_pa = pt_ppn << 12;
            if pt_pa == pa_page {
                return None;
            }
            if pt_pa >= lo && pt_pa < pa_page {
                lo = pt_pa.saturating_add(4096);
            } else if pt_pa > pa_page && pt_pa <= hi_incl {
                hi_incl = pt_pa - 1;
            }
        }
        (lo <= pa_page && pa_page <= hi_incl).then_some((lo, hi_incl))
    }

    /// Accounts for one Hart-originated RAM store at guest-physical address
    /// `paddr` of `width` bytes that bumped `SimpleMemory::write_generation`
    /// to `post_gen`. Invalidates the TLB if the store overlapped any tracked
    /// page-table page or if `post_gen` jumped unexpectedly; otherwise advances
    /// the tracked generation without flushing non-PT data translations.
    pub(crate) fn note_hart_ram_write(
        &mut self,
        paddr: u64,
        width: u64,
        pre_gen: u64,
        post_gen: u64,
    ) {
        if post_gen == pre_gen {
            return;
        }
        let expected_single_write =
            width > 0 && pre_gen == self.ram_write_gen && post_gen == pre_gen.wrapping_add(1);
        if !expected_single_write {
            self.invalidate_all();
            self.ram_write_gen = post_gen;
            return;
        }
        if self.span_touches_page_table(paddr, width) {
            self.invalidate_all();
        }
        self.ram_write_gen = post_gen;
    }

    fn span_touches_page_table(&self, paddr: u64, len: u64) -> bool {
        if len == 0 {
            return false;
        }
        let Some(last_byte) = paddr.checked_add(len - 1) else {
            return true;
        };
        let first_page = paddr >> 12;
        let last_page = last_byte >> 12;
        if last_page - first_page >= 64 {
            return true;
        }
        (first_page..=last_page).any(|page| self.is_page_table_page(page))
    }

    /// Accounts for one Hart-originated multi-transaction RAM write (such as
    /// `cbo.zero` or a page-straddling misaligned scalar store) that issued
    /// `writes` physical writes touching `first_page` and optionally
    /// `second_page`.
    pub(crate) fn note_hart_multi_ram_write(
        &mut self,
        first_page: u64,
        second_page: Option<u64>,
        writes: u64,
        pre_gen: u64,
        post_gen: u64,
    ) {
        if post_gen == pre_gen {
            return;
        }
        let expected = pre_gen == self.ram_write_gen && post_gen == pre_gen.wrapping_add(writes);
        if !expected
            || self.is_page_table_page(first_page)
            || second_page.is_some_and(|p| p != first_page && self.is_page_table_page(p))
        {
            self.invalidate_all();
        }
        self.ram_write_gen = post_gen;
    }

    /// Accounts for a batch of Hart-originated committed RAM stores whose
    /// `(paddr, len)` spans issued `spans.len() as u64` physical writes bumping
    /// `SimpleMemory::write_generation` from `pre_gen` to `post_gen`.
    pub(crate) fn note_hart_ram_write_spans(
        &mut self,
        spans: &[(u64, usize)],
        pre_gen: u64,
        post_gen: u64,
    ) {
        if post_gen == pre_gen {
            return;
        }
        let writes = spans.len() as u64;
        let expected = pre_gen == self.ram_write_gen
            && post_gen == pre_gen.wrapping_add(writes)
            && spans.iter().all(|&(_, len)| len > 0);
        let touches_pt = expected
            && spans
                .iter()
                .any(|&(paddr, len)| self.span_touches_page_table(paddr, len as u64));
        if !expected || touches_pt {
            self.invalidate_all();
        }
        self.ram_write_gen = post_gen;
    }

    /// Checked RAM write-generation transition for U3 batched fast paths that
    /// have already verified no store in the batch touched a tracked page-table
    /// page. Advances `ram_write_gen` from `expected_prev_gen` to `new_gen`
    /// only when `self.ram_write_gen == expected_prev_gen`; on any mismatch,
    /// conservatively invalidates all entries and returns `false`.
    #[inline]
    pub(crate) fn advance_ram_write_gen(&mut self, expected_prev_gen: u64, new_gen: u64) -> bool {
        if self.ram_write_gen == expected_prev_gen {
            self.ram_write_gen = new_gen;
            true
        } else {
            self.invalidate_all();
            self.ram_write_gen = new_gen;
            false
        }
    }

    /// Returns the last synchronized `(write_gen, dirty_seq, bulk_gen)` cursor.
    #[inline]
    pub(crate) fn dirty_cursor(&self) -> crate::memory::DirtyLogCursor {
        crate::memory::DirtyLogCursor {
            write_gen: self.ram_write_gen,
            dirty_seq: self.synced_dirty_seq,
            bulk_gen: self.synced_bulk_gen,
        }
    }

    /// Updates the synchronized `(write_gen, dirty_seq, bulk_gen)` cursor.
    #[inline]
    pub(crate) fn set_dirty_cursor(&mut self, cursor: crate::memory::DirtyLogCursor) {
        self.ram_write_gen = cursor.write_gen;
        self.synced_dirty_seq = cursor.dirty_seq;
        self.synced_bulk_gen = cursor.bulk_gen;
    }

    /// Incrementally synchronizes this TLB against `SimpleMemory`'s circular
    /// [`crate::memory::DirtyPageLog`] (ADR-0006 §4.3.3). Checks both `ppn_lo`
    /// and `ppn_hi` when `ram_base` is not 4 KiB aligned. Returns `true` when
    /// the TLB was invalidated.
    pub(crate) fn sync_with_dirty_log(
        &mut self,
        ram_base: u64,
        ram_size: usize,
        sync: crate::memory::DirtyLogSync<'_>,
    ) -> bool {
        use crate::memory::{DirtyLogSync, DIRTY_LOG_SLOTS};
        match sync {
            DirtyLogSync::Clean => false,
            DirtyLogSync::FullInvalidate { new_cursor } => {
                self.invalidate_all();
                self.set_dirty_cursor(new_cursor);
                true
            }
            DirtyLogSync::Pages {
                new_cursor,
                ring,
                start_seq,
                end_seq,
            } => {
                if self.pt_pages_overflow {
                    self.invalidate_all();
                    self.set_dirty_cursor(new_cursor);
                    return true;
                }
                if self.pt_pages.is_empty() {
                    self.set_dirty_cursor(new_cursor);
                    return false;
                }
                let ram_last_off = (ram_size as u64).saturating_sub(1);
                let unaligned_base = (ram_base & 0xFFF) != 0;
                for seq in start_seq..end_seq {
                    let page_idx = ring[(seq as usize) & (DIRTY_LOG_SLOTS - 1)] as u64;
                    let Some(page_off) = page_idx.checked_shl(12) else {
                        self.invalidate_all();
                        self.set_dirty_cursor(new_cursor);
                        return true;
                    };
                    let Some(first_pa) = ram_base.checked_add(page_off) else {
                        self.invalidate_all();
                        self.set_dirty_cursor(new_cursor);
                        return true;
                    };
                    let ppn_lo = first_pa >> 12;
                    if self.is_page_table_page(ppn_lo) {
                        self.invalidate_all();
                        self.set_dirty_cursor(new_cursor);
                        return true;
                    }
                    if unaligned_base {
                        let last_off = (page_off | 0xFFF).min(ram_last_off);
                        let Some(last_pa) = ram_base.checked_add(last_off) else {
                            self.invalidate_all();
                            self.set_dirty_cursor(new_cursor);
                            return true;
                        };
                        let ppn_hi = last_pa >> 12;
                        if ppn_hi != ppn_lo && self.is_page_table_page(ppn_hi) {
                            self.invalidate_all();
                            self.set_dirty_cursor(new_cursor);
                            return true;
                        }
                    }
                }
                self.set_dirty_cursor(new_cursor);
                false
            }
        }
    }

    /// Invalidates all entries (global `SFENCE.VMA`, reset, CSR/RAM epoch change).
    pub(crate) fn invalidate_all(&mut self) {
        for slot in &mut self.entries_4k {
            slot.valid = false;
        }
        self.lru_way = [0; TLB_4K_SETS / 64];
        for slot in &mut self.superpages[..self.superpage_count] {
            slot.valid = false;
        }
        self.superpage_count = 0;
        self.superpage_next = 0;
        self.pt_bloom = 0;
        self.pt_pages.clear();
        self.pt_pages_overflow = false;
        self.stats.invalidations += 1;
    }

    fn invalidate_matching(&mut self, mut pred: impl FnMut(&TlbSlot) -> bool) {
        for slot in &mut self.entries_4k {
            if slot.valid && pred(slot) {
                slot.valid = false;
            }
        }
        let mut any_super = false;
        for slot in &mut self.superpages[..self.superpage_count] {
            if slot.valid && pred(slot) {
                slot.valid = false;
            } else if slot.valid {
                any_super = true;
            }
        }
        if !any_super {
            self.superpage_count = 0;
            self.superpage_next = 0;
        }
        self.stats.invalidations += 1;
    }

    fn invalidate_va_matching(&mut self, va: u64, mut pred: impl FnMut(&TlbSlot) -> bool) {
        let vpn = va >> 12;
        for kind in [AccessKind::Fetch, AccessKind::Load, AccessKind::Store] {
            let base = Self::set_index(vpn, kind) * TLB_4K_WAYS;
            for way in 0..TLB_4K_WAYS {
                let slot = &mut self.entries_4k[base + way];
                if slot.valid && slot.key.vpn == vpn && pred(slot) {
                    slot.valid = false;
                }
            }
        }
        let mut any_super = false;
        for slot in &mut self.superpages[..self.superpage_count] {
            if slot.valid
                && (vpn & superpage_vpn_mask(slot.value.page_shift)) == slot.key.vpn
                && pred(slot)
            {
                slot.valid = false;
            } else if slot.valid {
                any_super = true;
            }
        }
        if !any_super {
            self.superpage_count = 0;
            self.superpage_next = 0;
        }
        self.stats.invalidations += 1;
    }

    /// Invalidates all non-virtualized (`V=0`) entries.
    pub(crate) fn invalidate_host(&mut self) {
        self.invalidate_matching(|slot| !slot.key.virtualized);
    }

    /// Invalidates all entries belonging to `asid` in `V=0` (`SFENCE.VMA x0, rs2` when `V=0`).
    pub(crate) fn invalidate_asid(&mut self, asid: u16) {
        self.invalidate_matching(|slot| !slot.key.virtualized && slot.key.asid == asid);
    }

    /// Invalidates all `V=0` entries covering virtual address `va` (`SFENCE.VMA rs1, x0` when `V=0`).
    pub(crate) fn invalidate_va(&mut self, va: u64) {
        self.invalidate_va_matching(va, |slot| !slot.key.virtualized);
    }

    /// Invalidates all `V=0` entries covering `(va, asid)` (`SFENCE.VMA rs1, rs2` when `V=0`).
    pub(crate) fn invalidate_va_asid(&mut self, va: u64, asid: u16) {
        self.invalidate_va_matching(va, |slot| !slot.key.virtualized && slot.key.asid == asid);
    }

    /// Invalidates all virtualized (`V=1`) entries across all VMIDs (`HFENCE.GVMA x0, x0`).
    pub(crate) fn invalidate_all_virtualized(&mut self) {
        self.invalidate_matching(|slot| slot.key.virtualized);
    }

    /// Invalidates all `V=1` entries belonging to `vmid` (`HFENCE.GVMA x0, rs2`, `HFENCE.VVMA x0, x0`).
    pub(crate) fn invalidate_vmid(&mut self, vmid: u16) {
        self.invalidate_matching(|slot| slot.key.virtualized && slot.key.vmid == vmid);
    }

    /// Invalidates all `V=1` entries in `vmid` matching `asid` (`HFENCE.VVMA x0, rs2`, `V=1 SFENCE.VMA x0, rs2`).
    pub(crate) fn invalidate_vmid_asid(&mut self, vmid: u16, asid: u16) {
        self.invalidate_matching(|slot| {
            slot.key.virtualized && slot.key.vmid == vmid && slot.key.asid == asid
        });
    }

    /// Invalidates all `V=1` entries in `vmid` covering `va` (`HFENCE.VVMA rs1, x0`, `V=1 SFENCE.VMA rs1, x0`).
    pub(crate) fn invalidate_vmid_va(&mut self, vmid: u16, va: u64) {
        self.invalidate_va_matching(va, |slot| slot.key.virtualized && slot.key.vmid == vmid);
    }

    /// Invalidates all `V=1` entries in `vmid` covering `(va, asid)` (`HFENCE.VVMA rs1, rs2`, `V=1 SFENCE.VMA rs1, rs2`).
    pub(crate) fn invalidate_vmid_va_asid(&mut self, vmid: u16, va: u64, asid: u16) {
        self.invalidate_va_matching(va, |slot| {
            slot.key.virtualized && slot.key.vmid == vmid && slot.key.asid == asid
        });
    }

    /// Invalidates all `V=1` entries whose G-stage translation or VS-stage PT pages cover `gpa` (`HFENCE.GVMA rs1, x0`).
    pub(crate) fn invalidate_gpa(&mut self, gpa: u64) {
        self.invalidate_matching(|slot| slot.key.virtualized && slot.gpa_tracking.matches_gpa(gpa));
    }

    /// Invalidates all `V=1` entries in `vmid` whose G-stage translation or VS-stage PT pages cover `gpa` (`HFENCE.GVMA rs1, rs2`).
    pub(crate) fn invalidate_gpa_vmid(&mut self, gpa: u64, vmid: u16) {
        self.invalidate_matching(|slot| {
            slot.key.virtualized && slot.key.vmid == vmid && slot.gpa_tracking.matches_gpa(gpa)
        });
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> SoftwareTlbStats {
        self.stats
    }

    pub(crate) fn diag_snapshot(&self) -> (SoftwareTlbStats, u64, bool, u64) {
        (
            self.stats,
            self.pt_pages_overflow_count,
            self.pt_pages_overflow,
            self.pt_pages_tracked_peak as u64,
        )
    }
}

/// Maximum physical page-table HPAs visited during a single two-stage walk
/// (`Sv57` on `Sv57x4`: 5 VS steps × 6 + 5 final G-stage = 35).
const MAX_WALK_PT_HPAS: usize = 36;

/// Verified translation result from a single- or two-stage page-table walk.
struct WalkTranslation {
    paddr: u64,
    perm: PagePermissions,
    page_shift: u8,
    /// True when all visited leaf PTEs already had their architectural A/D bits
    /// satisfied (no atomic A/D update was performed in either stage).
    ad_already_satisfied: bool,
    /// Physical 8-byte PTE HPAs visited during this walk (VS + G stages).
    pte_addrs: [u64; MAX_WALK_PT_HPAS],
    pte_count: usize,
    /// G-stage GPA tracking metadata for exact `hfence.gvma` / `hinval.gvma`.
    gpa_tracking: GpaTracking,
}

/// One walk's outcome before Hart-level classification.
enum Walk {
    Translated(Box<WalkTranslation>),
    PageFault,
    GuestPageFault {
        faulting_gpa: u64,
        tinst: u64,
    },
    /// The target rejected a walk read or the A/D write-back.
    AccessFault,
    /// A simulator-side failure that must never become a guest trap.
    Failure(SimulatorFailureKind, String),
    /// Unknown physical completion: the Hart latches the sticky quarantine.
    Unresolved(String),
}

#[derive(Clone, Copy)]
struct GStageWalkParams {
    g_mode: GStageMode,
    hgatp: u64,
    mstatus_bits: u64,
    g_svpbmt: bool,
    svnapot: bool,
    hardware_ad_update: bool,
}

/// The step-9 atomic conditional update of one leaf PTE.
enum AdUpdate {
    Committed,
    Fault(Walk),
}

/// Effective translation context for one fetch, data access, or `hlv`/`hsv`.
#[derive(Debug, Clone, Copy)]
pub(super) struct TranslationContext {
    pub(super) effective_v: bool,
    pub(super) privilege: PrivilegeMode,
    pub(super) is_hlvx: bool,
    pub(super) force_gva: bool,
}

/// Translation failure returned without mutating architectural trap state, so
/// callers that must perform atomic rollback before entering a guest trap can
/// defer `enter_trap` until rollback succeeds.
pub(super) enum DeferredTranslationError {
    Trap(ExceptionCause, u64, TrapExtra),
    Failure(SimulatorFailureKind, String),
    Unresolved(String),
}

impl RiscvCore {
    /// Effective virtualization state for `access`: instruction fetch uses live
    /// `V` (`hypervisor && privilege != Machine && virtualized`), while explicit
    /// data accesses also adopt `MPRV=1 && MPP!=M && MPV=1` from M-mode.
    #[inline]
    pub(crate) fn effective_virtualized(&self, access: AccessKind) -> bool {
        if access == AccessKind::Fetch {
            self.state.csr.hypervisor()
                && self.state.privilege != PrivilegeMode::Machine
                && self.state.virtualized
        } else {
            self.state.effective_data_virtualized()
        }
    }

    /// Effective privilege for one access kind (privileged specification
    /// `mstatus` MPRV). Only an M-mode load or store adopts MPP; fetch never
    /// does, and below M the bit is unreachable because every transition out
    /// of M clears it.
    pub(crate) fn translation_privilege(&self, access: AccessKind) -> PrivilegeMode {
        if access == AccessKind::Fetch {
            self.state.privilege
        } else {
            self.state.effective_data_privilege()
        }
    }

    /// Installs (or clears when `None`) a Hart-level physical permission
    /// checker for bare, translated, and implicit page-table physical accesses.
    ///
    /// Invalidates the software TLB and fast-path block cache so no cached
    /// translation or fast-batch block bypasses the updated policy.
    pub fn set_physical_permission_checker(
        &mut self,
        checker: Option<Arc<dyn PhysicalPermissionChecker>>,
    ) {
        self.physical_permission_checker = checker;
        self.invalidate_tlb();
        self.invalidate_fast_cache();
    }

    /// Returns the installed physical permission checker, if any.
    pub fn physical_permission_checker(&self) -> Option<&Arc<dyn PhysicalPermissionChecker>> {
        self.physical_permission_checker.as_ref()
    }

    #[inline(always)]
    fn check_physical_access(
        &self,
        paddr: u64,
        len: usize,
        access: PhysicalAccessKind,
        privilege: PrivilegeMode,
    ) -> Result<(), PhysicalPermissionFault> {
        if self.pmp_entries.is_enabled() && !self.debug.halted && self.debug_word.is_none() {
            super::pmp::check_pmp_access(self.state.csr.pmp_bank(), paddr, len, access, privilege)?;
        }
        match &self.physical_permission_checker {
            None => Ok(()),
            Some(checker) => checker.check_physical(paddr, len, access, privilege),
        }
    }

    #[inline(always)]
    fn check_physical_with_mode(
        &self,
        paddr: u64,
        len: usize,
        access: AccessKind,
        privilege: PrivilegeMode,
        check_mode: PhysicalCheckMode,
    ) -> Result<(), PhysicalPermissionFault> {
        if !self.pmp_entries.is_enabled() && self.physical_permission_checker.is_none() {
            return Ok(());
        }
        match check_mode {
            PhysicalCheckMode::Standard => {
                self.check_physical_access(paddr, len, access.physical_kind(), privilege)
            }
            PhysicalCheckMode::ReadAndWrite => {
                self.check_physical_access(paddr, len, PhysicalAccessKind::DataRead, privilege)?;
                self.check_physical_access(paddr, len, PhysicalAccessKind::DataWrite, privilege)
            }
            PhysicalCheckMode::ReadOrWrite => self
                .check_physical_access(paddr, len, PhysicalAccessKind::DataRead, privilege)
                .or_else(|_| {
                    self.check_physical_access(paddr, len, PhysicalAccessKind::DataWrite, privilege)
                }),
            PhysicalCheckMode::ReadAndExecute => {
                self.check_physical_access(paddr, len, PhysicalAccessKind::DataRead, privilege)?;
                self.check_physical_access(paddr, len, PhysicalAccessKind::Fetch, privilege)
            }
        }
    }

    /// Active paging geometry for `privilege`. M-mode effective privilege,
    /// `satp.MODE = Bare`, and any `satp.MODE` exceeding `self.max_paging_mode`
    /// stay untranslated.
    #[cfg(test)]
    #[inline]
    pub(crate) fn paging_mode(&self, privilege: PrivilegeMode) -> PagingMode {
        let v = self.state.csr.hypervisor()
            && self.state.privilege != PrivilegeMode::Machine
            && self.state.virtualized;
        self.paging_mode_with_v(v, privilege)
    }

    /// Active paging geometry for `(effective_v, privilege)`.
    #[inline]
    pub(crate) fn paging_mode_with_v(
        &self,
        effective_v: bool,
        privilege: PrivilegeMode,
    ) -> PagingMode {
        if privilege == PrivilegeMode::Machine {
            PagingMode::Bare
        } else {
            PagingMode::from_satp_capped(
                self.state.csr.satp_for_virtualized(effective_v),
                self.max_paging_mode,
            )
        }
    }

    /// Active G-stage paging geometry (`hgatp` gated by `self.max_paging_mode`).
    #[inline]
    pub(crate) fn gstage_mode(&self) -> GStageMode {
        if self.state.csr.hypervisor() {
            GStageMode::from_hgatp_capped(self.state.csr.hgatp(), self.max_paging_mode)
        } else {
            GStageMode::Bare
        }
    }

    #[inline]
    pub(super) fn standard_translation_context(&self, access: AccessKind) -> TranslationContext {
        TranslationContext {
            effective_v: self.effective_virtualized(access),
            privilege: self.translation_privilege(access),
            is_hlvx: false,
            force_gva: false,
        }
    }

    /// True when the Hart may consult and populate its software TLB:
    /// native RAM route attached, observation disabled (`observe == false`),
    /// and not halted in Debug Mode or executing a program-buffer instruction.
    #[inline]
    pub(crate) fn software_tlb_enabled(&self) -> bool {
        self.native_ram_tlb.is_some()
            && !self.observation_demand
            && !self.debug.halted
            && self.debug_word.is_none()
    }

    /// Synchronizes the software TLB against the attached native RAM write
    /// generation and translation-control CSR epochs.
    #[inline]
    pub(crate) fn sync_software_tlb(&mut self) {
        let Some(ram_gen) = self
            .native_ram_tlb
            .as_ref()
            .map(|binding| binding.write_gen.load(Ordering::Acquire))
        else {
            return;
        };
        self.sync_software_tlb_with_ram_gen(ram_gen);
    }

    /// Synchronizes the software TLB using a caller-supplied RAM write
    /// generation (e.g., from `SimpleMemory::with_fast_slice` in U3).
    #[inline]
    pub(crate) fn sync_software_tlb_with_ram_gen(&mut self, ram_write_gen: u64) {
        let Some(tlb) = self.software_tlb.as_deref_mut() else {
            return;
        };
        let (global_epoch, host_epoch, vs_epoch, vs_vmid, hgatp_epoch, hgatp_vmid) =
            self.state.csr.tlb_epochs();
        let svpbmt_host = self.state.csr.svpbmt_host_enabled();
        let svpbmt_guest = self.state.csr.svpbmt_enabled_for_virtualized(true);
        let svnapot_enabled = self.state.csr.svnapot();
        tlb.sync_all_epochs(
            ram_write_gen,
            global_epoch,
            host_epoch,
            vs_epoch,
            vs_vmid,
            hgatp_epoch,
            hgatp_vmid,
            svpbmt_host,
            svpbmt_guest,
            svnapot_enabled,
        );
    }

    /// Looks up `va` in the software TLB for `access` without triggering a
    /// page-table walk, synchronizing RAM and CSR epochs first. Returns `None`
    /// when the TLB is disabled, translation is inactive, or the lookup misses.
    #[allow(dead_code)] // Consumed by U3 Sv39 paged fast path (`src/core/fast.rs`).
    pub(crate) fn lookup_software_tlb(
        &mut self,
        va: u64,
        access: AccessKind,
    ) -> Option<SoftwareTlbLookup> {
        if !self.software_tlb_enabled() {
            return None;
        }
        let ctx = self.standard_translation_context(access);
        let vs_paged = self
            .paging_mode_with_v(ctx.effective_v, ctx.privilege)
            .is_paged();
        let g_paged = ctx.effective_v && self.gstage_mode().is_paged();
        if !vs_paged && !g_paged {
            return None;
        }
        self.sync_software_tlb();
        self.lookup_software_tlb_synced_at(va, access, ctx)
    }

    /// Checked fast-path TLB lookup for U3 callers that synchronized epochs at
    /// batch entry. Refuses (`None`) whenever observation or Debug Mode is
    /// active, the TLB is detached, translation is inactive, or the live RAM
    /// write generation / CSR translation epochs have diverged from the TLB.
    #[allow(dead_code)] // Consumed by U3 Sv39 paged fast path (`src/core/fast.rs`).
    #[inline]
    pub(crate) fn lookup_software_tlb_synced(
        &mut self,
        va: u64,
        access: AccessKind,
    ) -> Option<SoftwareTlbLookup> {
        if !self.software_tlb_enabled() {
            return None;
        }
        let live_ram_gen = self
            .native_ram_tlb
            .as_ref()?
            .write_gen
            .load(Ordering::Acquire);
        let (global_epoch, host_epoch, vs_epoch, _, hgatp_epoch, _) = self.state.csr.tlb_epochs();
        let svpbmt_host = self.state.csr.svpbmt_host_enabled();
        let svpbmt_guest = self.state.csr.svpbmt_enabled_for_virtualized(true);
        let svnapot_enabled = self.state.csr.svnapot();
        if !self.software_tlb.as_deref()?.is_synced_with_all(
            live_ram_gen,
            global_epoch,
            host_epoch,
            vs_epoch,
            hgatp_epoch,
            svpbmt_host,
            svpbmt_guest,
            svnapot_enabled,
        ) {
            return None;
        }
        let ctx = self.standard_translation_context(access);
        let vs_paged = self
            .paging_mode_with_v(ctx.effective_v, ctx.privilege)
            .is_paged();
        let g_paged = ctx.effective_v && self.gstage_mode().is_paged();
        if !vs_paged && !g_paged {
            return None;
        }
        self.lookup_software_tlb_synced_at(va, access, ctx)
    }

    #[inline]
    pub(super) fn tlb_key_template(
        &self,
        ctx: TranslationContext,
        access: AccessKind,
    ) -> SoftwareTlbKey {
        if ctx.effective_v {
            let vsatp = self.state.csr.vsatp();
            let asid = ((vsatp >> 44) & 0xFFFF) as u16;
            let vsatp_root = vsatp & !(0xFFFFu64 << 44);
            let vmid = self.state.csr.hgatp_vmid();
            let hgatp_root = self.state.csr.hgatp() & !HGATP_VMID_MASK;
            let vsstatus = self.state.csr.vsstatus();
            let mstatus = self.state.csr.mstatus();
            SoftwareTlbKey {
                vpn: 0,
                asid,
                vmid,
                virtualized: true,
                vsatp_root,
                hgatp_root,
                privilege: ctx.privilege,
                sum: (vsstatus & mstatus::SUM) != 0,
                mxr: ((vsstatus | mstatus) & mstatus::MXR) != 0,
                g_mxr: (mstatus & mstatus::MXR) != 0,
                is_hlvx: ctx.is_hlvx,
                access_kind: access,
            }
        } else {
            let satp = self.state.csr.satp();
            let asid = ((satp >> 44) & 0xFFFF) as u16;
            let mstatus = self.state.csr.mstatus();
            SoftwareTlbKey {
                vpn: 0,
                asid,
                vmid: 0,
                virtualized: false,
                vsatp_root: 0,
                hgatp_root: 0,
                privilege: ctx.privilege,
                sum: (mstatus & mstatus::SUM) != 0,
                mxr: (mstatus & mstatus::MXR) != 0,
                g_mxr: false,
                is_hlvx: false,
                access_kind: access,
            }
        }
    }

    #[inline]
    fn lookup_software_tlb_synced_at(
        &mut self,
        va: u64,
        access: AccessKind,
        ctx: TranslationContext,
    ) -> Option<SoftwareTlbLookup> {
        let key = self.tlb_key_template(ctx, access);
        let tlb = self.software_tlb.as_deref_mut()?;
        tlb.lookup_in_mode(
            va,
            key.asid,
            key.vmid,
            key.virtualized,
            key.vsatp_root,
            key.hgatp_root,
            key.privilege,
            key.sum,
            key.mxr,
            key.g_mxr,
            key.is_hlvx,
            key.access_kind,
        )
    }

    /// Invalidates all entries in the Hart's software TLB.
    #[inline]
    pub(crate) fn invalidate_tlb(&mut self) {
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.invalidate_all();
        }
    }

    /// Invalidates `V=0` software TLB entries matching `asid` (`SFENCE.VMA x0, rs2`).
    #[inline]
    pub(crate) fn invalidate_tlb_asid(&mut self, asid: u16) {
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.invalidate_asid(asid);
        }
    }

    /// Invalidates `V=0` software TLB entries covering `va` across all ASIDs
    /// (`SFENCE.VMA rs1, x0`).
    #[inline]
    pub(crate) fn invalidate_tlb_va(&mut self, va: u64) {
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.invalidate_va(va);
        }
    }

    /// Invalidates `V=0` software TLB entries covering `va` in `asid`
    /// (`SFENCE.VMA rs1, rs2`).
    #[inline]
    pub(crate) fn invalidate_tlb_va_asid(&mut self, va: u64, asid: u16) {
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.invalidate_va_asid(va, asid);
        }
    }

    /// Invalidates `V=0` software TLB entries (`SFENCE.VMA x0, x0` when `V=0`).
    #[inline]
    pub(crate) fn invalidate_tlb_host(&mut self) {
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.invalidate_host();
        }
    }

    /// Invalidates all virtualized (`V=1`) entries across all VMIDs (`HFENCE.GVMA x0, x0`).
    #[inline]
    pub(crate) fn invalidate_tlb_all_virtualized(&mut self) {
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.invalidate_all_virtualized();
        }
    }

    /// Invalidates all `V=1` entries for `vmid` (`HFENCE.GVMA x0, rs2`, `HFENCE.VVMA x0, x0`).
    #[inline]
    pub(crate) fn invalidate_tlb_vmid(&mut self, vmid: u16) {
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.invalidate_vmid(vmid);
        }
    }

    /// Invalidates `V=1` entries in `vmid` matching `asid` (`HFENCE.VVMA x0, rs2`).
    #[inline]
    pub(crate) fn invalidate_tlb_vmid_asid(&mut self, vmid: u16, asid: u16) {
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.invalidate_vmid_asid(vmid, asid);
        }
    }

    /// Invalidates `V=1` entries in `vmid` covering `va` (`HFENCE.VVMA rs1, x0`).
    #[inline]
    pub(crate) fn invalidate_tlb_vmid_va(&mut self, vmid: u16, va: u64) {
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.invalidate_vmid_va(vmid, va);
        }
    }

    /// Invalidates `V=1` entries in `vmid` covering `(va, asid)` (`HFENCE.VVMA rs1, rs2`).
    #[inline]
    pub(crate) fn invalidate_tlb_vmid_va_asid(&mut self, vmid: u16, va: u64, asid: u16) {
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.invalidate_vmid_va_asid(vmid, va, asid);
        }
    }

    /// Invalidates `V=1` entries covering `gpa` across all VMIDs (`HFENCE.GVMA rs1, x0`).
    #[inline]
    pub(crate) fn invalidate_tlb_gpa(&mut self, gpa: u64) {
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.invalidate_gpa(gpa);
        }
    }

    /// Invalidates `V=1` entries in `vmid` covering `gpa` (`HFENCE.GVMA rs1, rs2`).
    #[inline]
    pub(crate) fn invalidate_tlb_gpa_vmid(&mut self, gpa: u64, vmid: u16) {
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.invalidate_gpa_vmid(gpa, vmid);
        }
    }

    /// True if `ppn` (guest-physical 4 KiB page number `paddr >> 12`) is a
    /// tracked page-table page backing currently cached TLB entries.
    #[allow(dead_code)] // Consumed by U3 Sv39 paged fast path (`src/core/fast.rs`).
    #[inline]
    pub(crate) fn tlb_is_page_table_page(&self, ppn: u64) -> bool {
        self.software_tlb
            .as_deref()
            .is_some_and(|tlb| tlb.is_page_table_page(ppn))
    }

    /// Checked RAM write-generation advance for U3 fast batches that have
    /// already verified no store in the batch touched a tracked PT page.
    /// Returns `true` when the TLB was synced at `expected_prev_gen` and
    /// advanced cleanly; otherwise invalidates all entries and returns `false`.
    #[inline]
    pub(crate) fn tlb_advance_ram_write_gen(
        &mut self,
        expected_prev_gen: u64,
        new_gen: u64,
    ) -> bool {
        self.software_tlb
            .as_deref_mut()
            .is_some_and(|tlb| tlb.advance_ram_write_gen(expected_prev_gen, new_gen))
    }

    /// Populates the fetch software TLB entry for `vaddr` without mutating
    /// architectural counters or entering a trap on fault.
    pub(crate) fn warm_fetch_tlb(&mut self, vaddr: u64) {
        let _ = self.translate_address_deferred(vaddr, 2, AccessKind::Fetch);
    }

    fn translate_paged(
        &mut self,
        ctx: TranslationContext,
        modes: (PagingMode, GStageMode),
        address: u64,
        len: usize,
        access: AccessKind,
        check_mode: PhysicalCheckMode,
    ) -> Result<u64, DeferredTranslationError> {
        let (vs_mode, g_mode) = modes;
        let use_tlb = self.software_tlb_enabled();
        let walk_start_ram_gen = if use_tlb {
            let ram_gen = self
                .native_ram_tlb
                .as_ref()
                .map_or(0, |binding| binding.write_gen.load(Ordering::Acquire));
            self.sync_software_tlb_with_ram_gen(ram_gen);
            if let Some(hit) = self.lookup_software_tlb_synced_at(address, access, ctx) {
                if let Err(fault) =
                    self.check_physical_with_mode(hit.paddr, len, access, ctx.privilege, check_mode)
                {
                    return Err(DeferredTranslationError::Trap(
                        access.access_fault(),
                        physical_fault_tval(address, hit.paddr, len, fault),
                        TrapExtra {
                            tval2: 0,
                            tinst: 0,
                            force_gva: ctx.force_gva,
                        },
                    ));
                }
                return Ok(hit.paddr);
            }
            ram_gen
        } else {
            0
        };
        match self.walk_two_stage(ctx, vs_mode, g_mode, address, access) {
            Walk::Translated(result) => {
                if let Err(fault) = self.check_physical_with_mode(
                    result.paddr,
                    len,
                    access,
                    ctx.privilege,
                    check_mode,
                ) {
                    return Err(DeferredTranslationError::Trap(
                        access.access_fault(),
                        physical_fault_tval(address, result.paddr, len, fault),
                        TrapExtra {
                            tval2: 0,
                            tinst: 0,
                            force_gva: ctx.force_gva,
                        },
                    ));
                }
                if use_tlb && result.ad_already_satisfied {
                    let can_admit = self.native_ram_tlb.as_ref().is_some_and(|binding| {
                        binding.write_gen.load(Ordering::Acquire) == walk_start_ram_gen
                            && result.pte_addrs[..result.pte_count]
                                .iter()
                                .all(|&pte_addr| binding.contains_span(pte_addr, 8))
                    });
                    if can_admit {
                        let key_template = self.tlb_key_template(ctx, access);
                        let low_ppn_mask = (1u64 << (result.page_shift - 12)) - 1;
                        let base_ppn = (result.paddr >> 12) & !low_ppn_mask;
                        let mut pt_pages = [0u64; MAX_WALK_PT_HPAS];
                        for (slot, &pte_addr) in pt_pages
                            .iter_mut()
                            .zip(&result.pte_addrs[..result.pte_count])
                        {
                            *slot = pte_addr >> 12;
                        }
                        if let Some(tlb) = self.software_tlb.as_deref_mut() {
                            tlb.admit_resolved(
                                address,
                                key_template,
                                base_ppn,
                                result.page_shift,
                                result.perm,
                                result.gpa_tracking,
                                &pt_pages[..result.pte_count],
                            );
                        }
                    }
                }
                Ok(result.paddr)
            }
            Walk::PageFault => Err(DeferredTranslationError::Trap(
                access.page_fault(),
                address,
                TrapExtra {
                    tval2: 0,
                    tinst: 0,
                    force_gva: ctx.force_gva,
                },
            )),
            Walk::GuestPageFault {
                faulting_gpa,
                tinst,
            } => Err(DeferredTranslationError::Trap(
                access.guest_page_fault(),
                address,
                TrapExtra {
                    tval2: faulting_gpa >> 2,
                    tinst,
                    force_gva: ctx.force_gva,
                },
            )),
            Walk::AccessFault => Err(DeferredTranslationError::Trap(
                access.access_fault(),
                address,
                TrapExtra {
                    tval2: 0,
                    tinst: 0,
                    force_gva: ctx.force_gva,
                },
            )),
            Walk::Failure(kind, message) => Err(DeferredTranslationError::Failure(kind, message)),
            Walk::Unresolved(message) => Err(DeferredTranslationError::Unresolved(message)),
        }
    }

    /// Translates one virtual address without entering a guest trap or simulator
    /// failure on error, so callers that must complete rollback first can defer
    /// architectural trap entry until rollback succeeds.
    pub(super) fn translate_address_deferred(
        &mut self,
        address: u64,
        len: usize,
        access: AccessKind,
    ) -> Result<u64, DeferredTranslationError> {
        let ctx = self.standard_translation_context(access);
        self.translate_address_deferred_with_context(
            ctx,
            address,
            len,
            access,
            PhysicalCheckMode::Standard,
        )
    }

    fn translate_address_deferred_with_context(
        &mut self,
        ctx: TranslationContext,
        address: u64,
        len: usize,
        access: AccessKind,
        check_mode: PhysicalCheckMode,
    ) -> Result<u64, DeferredTranslationError> {
        let vs_mode = self.paging_mode_with_v(ctx.effective_v, ctx.privilege);
        let g_mode = if ctx.effective_v {
            self.gstage_mode()
        } else {
            GStageMode::Bare
        };
        if !vs_mode.is_paged() && !g_mode.is_paged() {
            if let Err(fault) =
                self.check_physical_with_mode(address, len, access, ctx.privilege, check_mode)
            {
                return Err(DeferredTranslationError::Trap(
                    access.access_fault(),
                    physical_fault_tval(address, address, len, fault),
                    TrapExtra {
                        tval2: 0,
                        tinst: 0,
                        force_gva: ctx.force_gva,
                    },
                ));
            }
            return Ok(address);
        }
        self.translate_paged(ctx, (vs_mode, g_mode), address, len, access, check_mode)
    }

    /// Translates one virtual address, or completes the architectural failure
    /// path. `faulting_pc` and `instruction` feed trap entry exactly as the
    /// surrounding execution step would.
    pub(super) fn translate_address(
        &mut self,
        address: u64,
        len: usize,
        access: AccessKind,
        faulting_pc: u64,
        instruction: Option<u32>,
    ) -> Result<u64, StepOutcome> {
        let ctx = self.standard_translation_context(access);
        self.translate_address_with_context(
            ctx,
            address,
            len,
            access,
            PhysicalCheckMode::Standard,
            faulting_pc,
            instruction,
        )
    }

    pub(super) fn translate_address_with_mode(
        &mut self,
        address: u64,
        len: usize,
        access: AccessKind,
        check_mode: PhysicalCheckMode,
        faulting_pc: u64,
        instruction: Option<u32>,
    ) -> Result<u64, StepOutcome> {
        let ctx = self.standard_translation_context(access);
        self.translate_address_with_context(
            ctx,
            address,
            len,
            access,
            check_mode,
            faulting_pc,
            instruction,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn translate_address_with_context(
        &mut self,
        ctx: TranslationContext,
        address: u64,
        len: usize,
        access: AccessKind,
        check_mode: PhysicalCheckMode,
        faulting_pc: u64,
        instruction: Option<u32>,
    ) -> Result<u64, StepOutcome> {
        self.translate_address_deferred_with_context(ctx, address, len, access, check_mode)
            .map_err(|err| match err {
                DeferredTranslationError::Trap(cause, tval, extra) => self.enter_trap_with_extra(
                    Trap::Exception(cause),
                    faulting_pc,
                    tval,
                    extra,
                    instruction,
                ),
                DeferredTranslationError::Failure(kind, message) => {
                    self.simulator_failure(faulting_pc, kind, message)
                }
                DeferredTranslationError::Unresolved(message) => {
                    self.unresolved_physical_failure(faulting_pc, message)
                }
            })
    }

    /// Translates the 64-byte cache-block virtual address for `cbo.*`
    /// (`Zicbom`/`Zicboz`), preserving Store/AMO fault causes and the original
    /// `rs1` virtual address in `tval` (RISC-V Zicbom/Zicboz §2.5.1).
    pub(super) fn translate_cbo_address(
        &mut self,
        va: u64,
        block_va: u64,
        require_write: bool,
        faulting_pc: u64,
        instruction: Option<u32>,
    ) -> Result<u64, StepOutcome> {
        const CBO_BLOCK_LEN: usize = 64;
        let (access, check_mode) = if require_write {
            (AccessKind::Store, PhysicalCheckMode::Standard)
        } else {
            (AccessKind::Load, PhysicalCheckMode::ReadOrWrite)
        };
        let ctx = self.standard_translation_context(access);
        match self.translate_address_deferred_with_context(
            ctx,
            block_va,
            CBO_BLOCK_LEN,
            access,
            check_mode,
        ) {
            Ok(paddr) => Ok(paddr),
            Err(DeferredTranslationError::Trap(cause, _, mut extra)) => {
                let cbo_cause = match cause {
                    ExceptionCause::LoadPageFault | ExceptionCause::StorePageFault => {
                        ExceptionCause::StorePageFault
                    }
                    ExceptionCause::LoadGuestPageFault | ExceptionCause::StoreGuestPageFault => {
                        ExceptionCause::StoreGuestPageFault
                    }
                    _ => ExceptionCause::StoreAccessFault,
                };
                if matches!(cbo_cause, ExceptionCause::StoreGuestPageFault) && extra.tinst == 0 {
                    // Explicit G-stage fault: preserve the original byte offset of `va`
                    // within the 64-byte cache block in `tval2` (`gpa >> 2`), while leaving
                    // implicit VS-stage PTE walk faults (`tinst != 0`) untouched.
                    extra.tval2 |= (va & 63) >> 2;
                }
                Err(self.enter_trap_with_extra(
                    Trap::Exception(cbo_cause),
                    faulting_pc,
                    va,
                    extra,
                    instruction,
                ))
            }
            Err(DeferredTranslationError::Failure(kind, message)) => {
                Err(self.simulator_failure(faulting_pc, kind, message))
            }
            Err(DeferredTranslationError::Unresolved(message)) => {
                Err(self.unresolved_physical_failure(faulting_pc, message))
            }
        }
    }

    fn walk_gstage(
        &self,
        port: &mut (dyn PhysicalDataAccess + Send),
        params: GStageWalkParams,
        gpa: u64,
        access: AccessKind,
        is_hlvx: bool,
    ) -> Result<GStageWalkOk, Walk> {
        let g_mode = params.g_mode;
        let hgatp = params.hgatp;
        let mstatus_bits = params.mstatus_bits;
        let g_svpbmt = params.g_svpbmt;
        let svnapot = params.svnapot;
        if !g_mode.is_valid_gpa(gpa) {
            return Err(Walk::GuestPageFault {
                faulting_gpa: gpa,
                tinst: 0,
            });
        }
        let levels = g_mode.levels();
        if levels == 0 || levels > PagingMode::MAX_LEVELS {
            return Err(Walk::Failure(
                SimulatorFailureKind::Invariant,
                format!("unsupported G-stage paging walk depth {levels}"),
            ));
        }
        let mut table_paddr = GStageMode::root_table_paddr(hgatp);
        let mut level = levels - 1;
        let mut pte_addrs = [0u64; PagingMode::MAX_LEVELS];
        let mut pte_count = 0usize;
        let first_pte_addr = table_paddr + g_mode.vpn(gpa, level) * 8;
        pte_addrs[pte_count] = first_pte_addr;
        pte_count += 1;
        let mut pte_value = self.walk_read_checked(port, first_pte_addr)?;
        let mut pte_addr = first_pte_addr;
        loop {
            let pte = PageTableEntry::from_raw(pte_value);
            if !pte.valid_at_level_with_capabilities(level, g_svpbmt, svnapot) {
                return Err(Walk::GuestPageFault {
                    faulting_gpa: gpa,
                    tinst: 0,
                });
            }
            if !pte.is_leaf() {
                if level == 0 {
                    return Err(Walk::GuestPageFault {
                        faulting_gpa: gpa,
                        tinst: 0,
                    });
                }
                table_paddr = pte.ppn() << 12;
                level -= 1;
                pte_addr = table_paddr + g_mode.vpn(gpa, level) * 8;
                if pte_count < levels {
                    pte_addrs[pte_count] = pte_addr;
                    pte_count += 1;
                }
                pte_value = self.walk_read_checked(port, pte_addr)?;
                continue;
            }
            let access_type = match access {
                AccessKind::Fetch => crate::mmu::AccessType::InstructionFetch,
                AccessKind::Load => crate::mmu::AccessType::Read,
                AccessKind::Store => crate::mmu::AccessType::Write,
            };
            if !crate::mmu::pte::gstage_leaf_permits(
                pte.permissions(),
                access_type,
                mstatus_bits,
                is_hlvx,
            ) {
                return Err(Walk::GuestPageFault {
                    faulting_gpa: gpa,
                    tinst: 0,
                });
            }
            let page_shift = pte.leaf_page_shift(level, svnapot);
            let hpa = pte.leaf_physical_address(gpa, page_shift);
            let updated = pte_value
                | flags::A
                | if access == AccessKind::Store {
                    flags::D
                } else {
                    0
                };
            if updated == pte_value {
                return Ok(GStageWalkOk {
                    hpa,
                    page_shift,
                    perm: pte.permissions(),
                    ad_already_satisfied: true,
                    committed_ad_update: None,
                    pte_addrs,
                    pte_count,
                });
            }
            if !params.hardware_ad_update {
                return Err(Walk::GuestPageFault {
                    faulting_gpa: gpa,
                    tinst: 0,
                });
            }
            match self.update_leaf_ad_checked(port, pte_addr, pte_value, updated) {
                AdUpdate::Committed => {
                    return Ok(GStageWalkOk {
                        hpa,
                        page_shift,
                        perm: pte.permissions(),
                        ad_already_satisfied: false,
                        committed_ad_update: Some((pte_addr, updated)),
                        pte_addrs,
                        pte_count,
                    });
                }
                AdUpdate::Fault(walk) => return Err(walk),
            }
        }
    }

    fn walk_two_stage(
        &mut self,
        ctx: TranslationContext,
        vs_mode: PagingMode,
        g_mode: GStageMode,
        address: u64,
        access: AccessKind,
    ) -> Walk {
        if vs_mode.is_paged() && !vs_mode.is_canonical(address) {
            return Walk::PageFault;
        }
        let Some(port) = self.data_access.clone() else {
            return Walk::Failure(
                SimulatorFailureKind::HostBackend,
                "address translation requires the physical data port".into(),
            );
        };
        let mut port = match port.lock() {
            Ok(port) => port,
            Err(_) => {
                return Walk::Failure(
                    SimulatorFailureKind::HostBackend,
                    "failed to lock physical page-table access".into(),
                )
            }
        };

        let mstatus_bits = self.state.csr.mstatus();
        let g_params = GStageWalkParams {
            g_mode,
            hgatp: self.state.csr.hgatp(),
            mstatus_bits,
            g_svpbmt: self.state.csr.svpbmt_host_enabled(),
            svnapot: self.state.csr.svnapot(),
            hardware_ad_update: self.state.csr.hardware_ad_update(false),
        };
        let svnapot = g_params.svnapot;

        if !vs_mode.is_paged() {
            return match self.walk_gstage(&mut *port, g_params, address, access, ctx.is_hlvx) {
                Ok(g) => {
                    let mut pte_addrs = [0u64; MAX_WALK_PT_HPAS];
                    pte_addrs[..g.pte_count].copy_from_slice(&g.pte_addrs[..g.pte_count]);
                    Walk::Translated(Box::new(WalkTranslation {
                        paddr: g.hpa,
                        perm: g.perm,
                        page_shift: g.page_shift,
                        ad_already_satisfied: g.ad_already_satisfied,
                        pte_addrs,
                        pte_count: g.pte_count,
                        gpa_tracking: GpaTracking {
                            gpa_vpn: (address >> 12) & superpage_vpn_mask(g.page_shift),
                            g_page_shift: g.page_shift,
                            vs_pt_gpa_vpns: [0; PagingMode::MAX_LEVELS],
                            vs_pt_g_page_shifts: [0; PagingMode::MAX_LEVELS],
                            vs_pt_gpa_count: 0,
                        },
                    }))
                }
                Err(walk) => walk,
            };
        }

        let levels = vs_mode.levels();
        if levels == 0 || levels > PagingMode::MAX_LEVELS {
            return Walk::Failure(
                SimulatorFailureKind::Invariant,
                format!("unsupported paging walk depth {levels}"),
            );
        }
        let vs_status = if ctx.effective_v {
            self.state.csr.vsstatus() | (mstatus_bits & mstatus::MXR)
        } else {
            mstatus_bits
        };
        let vs_svpbmt = self
            .state
            .csr
            .svpbmt_enabled_for_virtualized(ctx.effective_v);
        let satp = self.state.csr.satp_for_virtualized(ctx.effective_v);
        let mut table_ppn = satp & ((1 << 44) - 1);
        let mut level = levels - 1;
        let mut all_pte_addrs = [0u64; MAX_WALK_PT_HPAS];
        let mut all_pte_count = 0usize;
        let mut vs_pt_gpa_vpns = [0u64; PagingMode::MAX_LEVELS];
        let mut vs_pt_g_page_shifts = [0u8; PagingMode::MAX_LEVELS];
        let mut vs_pt_gpa_count = 0usize;
        let mut g_ad_all_satisfied = true;

        let push_pt_hpas = |all: &mut [u64; MAX_WALK_PT_HPAS], count: &mut usize, addrs: &[u64]| {
            for &addr in addrs {
                if *count < MAX_WALK_PT_HPAS {
                    all[*count] = addr;
                    *count += 1;
                }
            }
        };

        let g_params_implicit = GStageWalkParams {
            mstatus_bits: g_params.mstatus_bits & !mstatus::MXR,
            ..g_params
        };

        loop {
            let pte_gpa = PagingMode::pte_address(table_ppn, vs_mode.vpn(address, level));
            let (pte_hpa, pte_g_page_shift) = if g_mode.is_paged() {
                match self.walk_gstage(
                    &mut *port,
                    g_params_implicit,
                    pte_gpa,
                    AccessKind::Load,
                    false,
                ) {
                    Ok(g) => {
                        g_ad_all_satisfied &= g.ad_already_satisfied;
                        push_pt_hpas(
                            &mut all_pte_addrs,
                            &mut all_pte_count,
                            &g.pte_addrs[..g.pte_count],
                        );
                        (g.hpa, g.page_shift)
                    }
                    Err(Walk::GuestPageFault { .. }) => {
                        return Walk::GuestPageFault {
                            faulting_gpa: pte_gpa,
                            tinst: 0x3000,
                        };
                    }
                    Err(walk) => return walk,
                }
            } else {
                (pte_gpa, 0)
            };
            if vs_pt_gpa_count < PagingMode::MAX_LEVELS {
                let raw_vpn = pte_gpa >> 12;
                vs_pt_gpa_vpns[vs_pt_gpa_count] = if pte_g_page_shift != 0 {
                    raw_vpn & superpage_vpn_mask(pte_g_page_shift)
                } else {
                    raw_vpn
                };
                vs_pt_g_page_shifts[vs_pt_gpa_count] = pte_g_page_shift;
                vs_pt_gpa_count += 1;
            }
            push_pt_hpas(&mut all_pte_addrs, &mut all_pte_count, &[pte_hpa]);
            let pte_value = match self.walk_read_checked(&mut *port, pte_hpa) {
                Ok(value) => value,
                Err(walk) => return walk,
            };
            let pte = PageTableEntry::from_raw(pte_value);
            if !pte.valid_at_level_with_capabilities(level, vs_svpbmt, svnapot) {
                return Walk::PageFault;
            }
            if !pte.is_leaf() {
                if level == 0 {
                    return Walk::PageFault;
                }
                table_ppn = pte.ppn();
                level -= 1;
                continue;
            }
            if !leaf_permits_with_hlvx(&pte, access, ctx.privilege, vs_status, ctx.is_hlvx) {
                return Walk::PageFault;
            }
            let vs_page_shift = pte.leaf_page_shift(level, svnapot);
            let final_gpa = pte.leaf_physical_address(address, vs_page_shift);

            let updated = pte_value
                | flags::A
                | if access == AccessKind::Store {
                    flags::D
                } else {
                    0
                };
            let vs_ad_already_satisfied = if updated == pte_value {
                true
            } else {
                if !self.state.csr.hardware_ad_update(ctx.effective_v) {
                    return Walk::PageFault;
                }
                let (write_pte_hpa, expected_pte_value) = if g_mode.is_paged() {
                    match self.walk_gstage(
                        &mut *port,
                        g_params_implicit,
                        pte_gpa,
                        AccessKind::Store,
                        false,
                    ) {
                        Ok(g) => {
                            let expected = match g.committed_ad_update {
                                Some((g_pte_addr, new_val)) if g_pte_addr == g.hpa => new_val,
                                _ => pte_value,
                            };
                            (g.hpa, expected)
                        }
                        Err(Walk::GuestPageFault { .. }) => {
                            return Walk::GuestPageFault {
                                faulting_gpa: pte_gpa,
                                tinst: 0x3020,
                            };
                        }
                        Err(walk) => return walk,
                    }
                } else {
                    (pte_hpa, pte_value)
                };
                let final_updated = expected_pte_value
                    | flags::A
                    | if access == AccessKind::Store {
                        flags::D
                    } else {
                        0
                    };
                if final_updated == expected_pte_value {
                    // The aliased G-stage leaf A/D update at the exact same physical address
                    // already committed every required A/D bit; no redundant LR/SC needed.
                    false
                } else {
                    match self.update_leaf_ad_checked(
                        &mut *port,
                        write_pte_hpa,
                        expected_pte_value,
                        final_updated,
                    ) {
                        AdUpdate::Committed => false,
                        AdUpdate::Fault(walk) => return walk,
                    }
                }
            };

            if !g_mode.is_paged() {
                let gpa_tracking = if ctx.effective_v {
                    GpaTracking {
                        gpa_vpn: 0,
                        g_page_shift: 0,
                        vs_pt_gpa_vpns,
                        vs_pt_g_page_shifts,
                        vs_pt_gpa_count: vs_pt_gpa_count as u8,
                    }
                } else {
                    GpaTracking::NONE
                };
                return Walk::Translated(Box::new(WalkTranslation {
                    paddr: final_gpa,
                    perm: pte.permissions(),
                    page_shift: vs_page_shift,
                    ad_already_satisfied: vs_ad_already_satisfied,
                    pte_addrs: all_pte_addrs,
                    pte_count: all_pte_count,
                    gpa_tracking,
                }));
            }

            return match self.walk_gstage(&mut *port, g_params, final_gpa, access, ctx.is_hlvx) {
                Ok(g) => {
                    push_pt_hpas(
                        &mut all_pte_addrs,
                        &mut all_pte_count,
                        &g.pte_addrs[..g.pte_count],
                    );
                    Walk::Translated(Box::new(WalkTranslation {
                        paddr: g.hpa,
                        perm: pte.permissions(),
                        page_shift: vs_page_shift.min(g.page_shift),
                        ad_already_satisfied: vs_ad_already_satisfied
                            && g_ad_all_satisfied
                            && g.ad_already_satisfied,
                        pte_addrs: all_pte_addrs,
                        pte_count: all_pte_count,
                        gpa_tracking: GpaTracking {
                            gpa_vpn: (final_gpa >> 12) & superpage_vpn_mask(g.page_shift),
                            g_page_shift: g.page_shift,
                            vs_pt_gpa_vpns,
                            vs_pt_g_page_shifts,
                            vs_pt_gpa_count: vs_pt_gpa_count as u8,
                        },
                    }))
                }
                Err(walk) => walk,
            };
        }
    }

    /// Physical-permission guard for an implicit page-table read. Per RISC-V
    /// Privileged Spec §3.7.1, implicit PTE accesses check physical
    /// permissions with Supervisor effective privilege.
    fn walk_read_checked(
        &self,
        port: &mut (dyn PhysicalDataAccess + Send),
        pte_addr: u64,
    ) -> Result<u64, Walk> {
        if self
            .check_physical_access(
                pte_addr,
                8,
                PhysicalAccessKind::DataRead,
                PrivilegeMode::Supervisor,
            )
            .is_err()
        {
            return Err(Walk::AccessFault);
        }
        self.walk_read(port, pte_addr)
    }

    /// Physical-permission guard for an implicit page-table A/D update.
    fn update_leaf_ad_checked(
        &self,
        port: &mut (dyn PhysicalDataAccess + Send),
        pte_addr: u64,
        checked: u64,
        updated: u64,
    ) -> AdUpdate {
        if self
            .check_physical_access(
                pte_addr,
                8,
                PhysicalAccessKind::DataWrite,
                PrivilegeMode::Supervisor,
            )
            .is_err()
        {
            return AdUpdate::Fault(Walk::AccessFault);
        }
        self.update_leaf_ad(port, pte_addr, checked, updated)
    }

    /// One step-2 walk read at a guest-physical PTE address (D3). The
    /// address follows the same guest-physical-to-storage conversion every
    /// explicit access uses (D7): `satp` PPN and PTE PPNs are guest physical
    /// page numbers, and the port expects the issued offset.
    fn walk_read(
        &self,
        port: &mut (dyn PhysicalDataAccess + Send),
        pte_addr: u64,
    ) -> Result<u64, Walk> {
        let issued = match hart_issued_paddr(
            pte_addr,
            self.base_addr,
            self.physical_storage_alignment,
            PhysicalWidth::Doubleword,
        ) {
            Ok(issued) => issued,
            Err(_) => return Err(Walk::AccessFault),
        };
        let request = match PhysicalRequest::data_read(issued, PhysicalWidth::Doubleword) {
            Ok(request) => request,
            Err(error) => {
                return Err(Walk::Failure(
                    SimulatorFailureKind::Invariant,
                    format!("malformed Sv39 walk read: {error}"),
                ))
            }
        };
        let response = match port.access(request) {
            Ok(response) => response,
            Err(error) => return Err(classify_walk_read(error)),
        };
        let bytes = response.read_bytes().ok_or_else(|| {
            Walk::Failure(
                SimulatorFailureKind::Invariant,
                "Sv39 walk read returned no byte completion".into(),
            )
        })?;
        if bytes.len() != PhysicalWidth::Doubleword.bytes() {
            return Err(Walk::Failure(
                SimulatorFailureKind::Invariant,
                format!("Sv39 walk read returned {} bytes, expected 8", bytes.len()),
            ));
        }
        Ok(u64::from_le_bytes(
            bytes[..8]
                .try_into()
                .expect("the length check fixes the count"),
        ))
    }

    /// The step-9 atomic conditional update of one leaf PTE. The
    /// load-reserved/store-conditional pair is private to this walk; its
    /// snapshot is never the Hart reservation.
    fn update_leaf_ad(
        &self,
        port: &mut (dyn PhysicalDataAccess + Send),
        pte_addr: u64,
        checked: u64,
        updated: u64,
    ) -> AdUpdate {
        let issued = match hart_issued_paddr(
            pte_addr,
            self.base_addr,
            self.physical_storage_alignment,
            PhysicalWidth::Doubleword,
        ) {
            Ok(issued) => issued,
            Err(_) => return AdUpdate::Fault(Walk::AccessFault),
        };
        let lr = match AtomicRequest::load_reserved(
            issued,
            PhysicalWidth::Doubleword,
            AtomicOrdering::default(),
        )
        .map(AtomicRequest::with_page_table_update)
        {
            Ok(request) => request,
            Err(error) => {
                return AdUpdate::Fault(Walk::Failure(
                    SimulatorFailureKind::Invariant,
                    format!("malformed Sv39 A/D load-reserved: {error}"),
                ))
            }
        };
        let reserved = lr.span();
        let loaded = match port.access_atomic(lr) {
            Ok(response) => response,
            Err(error) => return AdUpdate::Fault(classify_ad_update(error)),
        };
        let (Some(bytes), Some(snapshot)) = (loaded.old_bytes(), loaded.snapshot()) else {
            return AdUpdate::Fault(Walk::Failure(
                SimulatorFailureKind::Invariant,
                "Sv39 A/D load-reserved returned an incomplete completion".into(),
            ));
        };
        let Ok(bytes) = <[u8; 8]>::try_from(bytes) else {
            return AdUpdate::Fault(Walk::Failure(
                SimulatorFailureKind::Invariant,
                "Sv39 A/D load-reserved returned the wrong byte count".into(),
            ));
        };
        let current = u64::from_le_bytes(bytes);
        if current != checked {
            self.release_ram_reservation_span(reserved, &snapshot);
            return AdUpdate::Fault(Walk::Failure(
                SimulatorFailureKind::HostBackend,
                format!(
                    "Sv39 A/D update aborted: PTE at {pte_addr:#x} changed concurrently before load-reserved (expected {checked:#018x}, observed {current:#018x})"
                ),
            ));
        }
        let payload = updated.to_le_bytes();
        let sc = match AtomicRequest::store_conditional(
            issued,
            PhysicalWidth::Doubleword,
            AtomicOrdering::default(),
            &payload,
            AtomicReservationContext { reserved, snapshot },
        )
        .map(AtomicRequest::with_page_table_update)
        {
            Ok(request) => request,
            Err(error) => {
                return AdUpdate::Fault(Walk::Failure(
                    SimulatorFailureKind::Invariant,
                    format!("malformed Sv39 A/D store-conditional: {error}"),
                ))
            }
        };
        let stored = match port.access_atomic(sc) {
            Ok(response) => response,
            Err(error) => {
                self.release_ram_reservation_span(reserved, &snapshot);
                return AdUpdate::Fault(classify_ad_update(error));
            }
        };
        match stored.conditional_status() {
            Some(ConditionalStatus::Success) => {
                self.record_ad_effect(pte_addr, current, updated);
                AdUpdate::Committed
            }
            Some(ConditionalStatus::Failure) => {
                self.release_ram_reservation_span(reserved, &snapshot);
                AdUpdate::Fault(Walk::Failure(
                    SimulatorFailureKind::HostBackend,
                    format!(
                        "Sv39 A/D update aborted: store-conditional failed at PTE {pte_addr:#x} under bounded single-attempt cap"
                    ),
                ))
            }
            None => {
                self.release_ram_reservation_span(reserved, &snapshot);
                AdUpdate::Fault(Walk::Failure(
                    SimulatorFailureKind::Invariant,
                    "Sv39 A/D store-conditional returned no conditional status".into(),
                ))
            }
        }
    }

    /// A committed A/D write is a visible memory effect even when the
    /// instruction later faults (D4, ADR-0001 §2). The effect carries
    /// `implicit: true` and is journaled before the explicit access.
    fn record_ad_effect(&self, pte_addr: u64, old: u64, new: u64) {
        if let Some(journal) = &self.memory_journal {
            journal.borrow_mut().push(MemoryEffect {
                guest_address: pte_addr,
                issued_address: Some(pte_addr),
                width: PhysicalWidth::Doubleword,
                read: Some(old.to_le_bytes()),
                write: Some(new.to_le_bytes()),
                atomic: Some(AtomicEffect {
                    kind: crate::physical::AtomicAccessKind::StoreConditional,
                    ordering: AtomicOrdering::default(),
                    conditional: Some(ConditionalStatus::Success),
                    indivisible: true,
                }),
                implicit: true,
            });
        }
    }
}

fn classify_walk_read(error: PhysicalAccessError) -> Walk {
    match error {
        PhysicalAccessError::TargetRejected(_) => Walk::AccessFault,
        PhysicalAccessError::BackendFailure(failure) => Walk::Failure(
            SimulatorFailureKind::HostBackend,
            format!("Sv39 walk read: {failure}"),
        ),
        PhysicalAccessError::Protocol(error) => Walk::Failure(
            SimulatorFailureKind::Invariant,
            format!("Sv39 walk read protocol failure: {error}"),
        ),
        PhysicalAccessError::UnknownCompletion(unknown) => {
            Walk::Unresolved(format!("Sv39 walk read: {unknown}"))
        }
    }
}

fn classify_ad_update(error: AtomicAccessError) -> Walk {
    match error {
        AtomicAccessError::TargetRejected(_) => Walk::AccessFault,
        AtomicAccessError::BackendFailure(failure) => Walk::Failure(
            SimulatorFailureKind::HostBackend,
            format!("Sv39 A/D update: {failure}"),
        ),
        AtomicAccessError::Protocol(error) => Walk::Failure(
            SimulatorFailureKind::Invariant,
            format!("Sv39 A/D update protocol failure: {error}"),
        ),
        AtomicAccessError::UnknownCompletion(unknown) => {
            Walk::Unresolved(format!("Sv39 A/D update: {unknown}"))
        }
    }
}

struct GStageWalkOk {
    hpa: u64,
    page_shift: u8,
    perm: PagePermissions,
    ad_already_satisfied: bool,
    committed_ad_update: Option<(u64, u64)>,
    pte_addrs: [u64; PagingMode::MAX_LEVELS],
    pte_count: usize,
}

fn leaf_permits_with_hlvx(
    pte: &PageTableEntry,
    access: AccessKind,
    privilege: PrivilegeMode,
    status: u64,
    is_hlvx: bool,
) -> bool {
    if is_hlvx && access == AccessKind::Load {
        return crate::mmu::pte::leaf_permits_hlvx(pte.permissions(), privilege, status);
    }
    leaf_permits(pte, access, privilege, status)
}

/// Steps 6 and 8 of the Sv39 walk. The component walker and TLB use the same
/// predicate, so SUM and MXR cannot drift between the two.
fn leaf_permits(
    pte: &PageTableEntry,
    access: AccessKind,
    privilege: PrivilegeMode,
    status: u64,
) -> bool {
    let access = match access {
        AccessKind::Fetch => crate::mmu::AccessType::InstructionFetch,
        AccessKind::Load => crate::mmu::AccessType::Read,
        AccessKind::Store => crate::mmu::AccessType::Write,
    };
    crate::mmu::pte::leaf_permits(pte.permissions(), access, privilege, status)
}

#[cfg(test)]
#[path = "translation_tests.rs"]
mod tests;
