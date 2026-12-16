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
//! `MPRV`, `MPP`), reset, and competing RAM or page-table writes.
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
    Trap,
};
use crate::core::observation::{AtomicEffect, MemoryEffect};
use crate::csr::{mstatus, supervisor, SATP_MODE_SV39, SATP_MODE_SV48, SATP_MODE_SV57};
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

    fn access_fault(self) -> ExceptionCause {
        match self {
            Self::Fetch => ExceptionCause::InstructionAccessFault,
            Self::Load => ExceptionCause::LoadAccessFault,
            Self::Store => ExceptionCause::StoreAccessFault,
        }
    }
}

/// Lookup key for the Hart-owned software TLB (dev-plan D2).
///
/// Keyed by `(vpn, asid, priv, sum, mxr, access_kind)`. `vpn` retains all
/// upper bits (`va >> 12`, with the low `page_shift - 12` bits cleared for
/// superpages) so non-canonical addresses can never alias a cached entry and
/// future Sv48/Sv57 paging modes reuse the exact same representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SoftwareTlbKey {
    pub(crate) vpn: u64,
    pub(crate) asid: u16,
    pub(crate) privilege: PrivilegeMode,
    pub(crate) sum: bool,
    pub(crate) mxr: bool,
    pub(crate) access_kind: AccessKind,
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
struct TlbSlot {
    valid: bool,
    key: SoftwareTlbKey,
    value: SoftwareTlbValue,
}

impl TlbSlot {
    const EMPTY: Self = Self {
        valid: false,
        key: SoftwareTlbKey {
            vpn: 0,
            asid: 0,
            privilege: PrivilegeMode::User,
            sum: false,
            mxr: false,
            access_kind: AccessKind::Fetch,
        },
        value: SoftwareTlbValue {
            ppn: 0,
            page_shift: 12,
            perm: PagePermissions::none(),
        },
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
    /// Last synchronized `SimpleMemory::write_generation`.
    ram_write_gen: u64,
    /// Last synchronized `CsrFile::translation_epoch`.
    csr_epoch: u64,
    /// Last synchronized `satp` value.
    satp: u64,
    /// Last synchronized `mstatus & mstatus::TRANSLATION_CONTROL_MASK`.
    mstatus_ctrl: u64,
    /// Last synchronized `Svpbmt` active state (`Rva23Scalar && menvcfg.PBMTE`).
    svpbmt_enabled: bool,
    /// Last synchronized `Svnapot` capability state.
    svnapot_enabled: bool,
    stats: SoftwareTlbStats,
}

impl SoftwareTlb {
    #[allow(dead_code)] // Convenience constructor for tests and future callers.
    pub(crate) fn new() -> Self {
        Self::with_epochs(0, 0, 0, 0, false, false)
    }

    pub(crate) fn with_epochs(
        ram_write_gen: u64,
        csr_epoch: u64,
        satp: u64,
        mstatus_ctrl: u64,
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
            ram_write_gen,
            csr_epoch,
            satp,
            mstatus_ctrl,
            svpbmt_enabled,
            svnapot_enabled,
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

    /// Synchronizes the TLB against the current RAM write generation and
    /// translation-control CSR state, invalidating all entries if any
    /// tracked epoch or control value changed.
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
            self.svnapot_enabled = svnapot_enabled;
        }
    }

    /// Looks up `(va, asid, privilege, sum, mxr, access_kind)`.
    ///
    /// Conservative Global (`G`) policy: cached entries always require an exact
    /// `asid` match (including entries whose leaf PTE had `G=1`), and
    /// ASID-selective `SFENCE.VMA` invalidations conservatively evict matching
    /// entries regardless of `G`. Over-fencing is architecturally permitted by
    /// the RISC-V Privileged Specification and has no hit-rate cost under the
    /// current `ASIDLEN = 0` profile.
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
        let vpn = va >> 12;
        let key = SoftwareTlbKey {
            vpn,
            asid,
            privilege,
            sum,
            mxr,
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
                    && slot.key.privilege == privilege
                    && slot.key.sum == sum
                    && slot.key.mxr == mxr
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

    /// Admits a verified leaf PTE into the software TLB iff:
    /// - `privilege` is below Machine mode;
    /// - `page_shift` is a valid Sv39/Sv48/Sv57 page shift (`12, 21, 30, 39, 48`);
    /// - `pte` is a valid leaf with aligned superpage PPN bits;
    /// - architectural A/D bits are already satisfied (`A=1` for fetch/load,
    ///   `A=1 && D=1` for store);
    /// - leaf permissions permit `(access_kind, privilege, sum, mxr)`.
    ///
    /// Returns `true` when the entry was admitted.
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

        for &pt_ppn in walk_pt_pages {
            self.record_pt_page(pt_ppn);
        }

        let vpn = (va >> 12) & superpage_vpn_mask(page_shift);
        let slot = TlbSlot {
            valid: true,
            key: SoftwareTlbKey {
                vpn,
                asid,
                privilege,
                sum,
                mxr,
                access_kind,
            },
            value: SoftwareTlbValue {
                ppn: base_ppn,
                page_shift,
                perm: pte.permissions(),
            },
        };

        if page_shift == 12 {
            let set = Self::set_index(vpn, access_kind);
            let base = set * TLB_4K_WAYS;
            for way in 0..TLB_4K_WAYS {
                let existing = &mut self.entries_4k[base + way];
                if !existing.valid || existing.key == slot.key {
                    *existing = slot;
                    self.set_lru_victim(set, 1 - way);
                    self.stats.admissions += 1;
                    return true;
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
                    return true;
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
        true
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
            } else {
                self.pt_pages_overflow = true;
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

    /// Invalidates all entries belonging to `asid` (`SFENCE.VMA x0, rs2`).
    ///
    /// Conservatively evicts matching entries even when their leaf PTE had
    /// `G=1` (architecturally permitted over-fencing; under `ASIDLEN = 0`,
    /// every entry carries `asid = 0`).
    pub(crate) fn invalidate_asid(&mut self, asid: u16) {
        for slot in &mut self.entries_4k {
            if slot.valid && slot.key.asid == asid {
                slot.valid = false;
            }
        }
        let mut any_super = false;
        for slot in &mut self.superpages[..self.superpage_count] {
            if slot.valid && slot.key.asid == asid {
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

    /// Invalidates all entries covering virtual address `va` across all ASIDs
    /// (`SFENCE.VMA rs1, x0`).
    pub(crate) fn invalidate_va(&mut self, va: u64) {
        let vpn = va >> 12;
        for kind in [AccessKind::Fetch, AccessKind::Load, AccessKind::Store] {
            let base = Self::set_index(vpn, kind) * TLB_4K_WAYS;
            for way in 0..TLB_4K_WAYS {
                let slot = &mut self.entries_4k[base + way];
                if slot.valid && slot.key.vpn == vpn {
                    slot.valid = false;
                }
            }
        }
        let mut any_super = false;
        for slot in &mut self.superpages[..self.superpage_count] {
            if slot.valid && (vpn & superpage_vpn_mask(slot.value.page_shift)) == slot.key.vpn {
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

    /// Invalidates all entries covering virtual address `va` in `asid`
    /// (`SFENCE.VMA rs1, rs2`).
    ///
    /// Conservatively evicts matching entries regardless of the leaf PTE `G`
    /// bit (architecturally permitted over-fencing).
    pub(crate) fn invalidate_va_asid(&mut self, va: u64, asid: u16) {
        let vpn = va >> 12;
        for kind in [AccessKind::Fetch, AccessKind::Load, AccessKind::Store] {
            let base = Self::set_index(vpn, kind) * TLB_4K_WAYS;
            for way in 0..TLB_4K_WAYS {
                let slot = &mut self.entries_4k[base + way];
                if slot.valid && slot.key.vpn == vpn && slot.key.asid == asid {
                    slot.valid = false;
                }
            }
        }
        let mut any_super = false;
        for slot in &mut self.superpages[..self.superpage_count] {
            if slot.valid
                && slot.key.asid == asid
                && (vpn & superpage_vpn_mask(slot.value.page_shift)) == slot.key.vpn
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

    #[cfg(test)]
    pub(crate) fn stats(&self) -> SoftwareTlbStats {
        self.stats
    }
}

/// Verified translation result from a standard Sv39 page-table walk.
struct WalkTranslation {
    paddr: u64,
    pte: PageTableEntry,
    level: usize,
    /// True when the leaf PTE already had its architectural A/D bits set
    /// before step 9 (no atomic A/D update was performed).
    ad_already_satisfied: bool,
    /// Guest-physical 8-byte PTE addresses visited during this walk (root..leaf).
    pte_addrs: [u64; PagingMode::MAX_LEVELS],
    pte_count: usize,
}

/// One walk's outcome before Hart-level classification.
enum Walk {
    Translated(WalkTranslation),
    PageFault,
    /// The target rejected a walk read or the A/D write-back.
    AccessFault,
    /// A simulator-side failure that must never become a guest trap.
    Failure(SimulatorFailureKind, String),
    /// Unknown physical completion: the Hart latches the sticky quarantine.
    Unresolved(String),
}

/// The step-9 atomic conditional update of one leaf PTE.
enum AdUpdate {
    Committed,
    Fault(Walk),
}

/// Translation failure returned without mutating architectural trap state, so
/// callers that must perform atomic rollback before entering a guest trap can
/// defer `enter_trap` until rollback succeeds.
pub(super) enum DeferredTranslationError {
    Trap(ExceptionCause, u64),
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
        }
    }

    /// Active paging geometry for `privilege`. M-mode effective privilege,
    /// `satp.MODE = Bare`, and any `satp.MODE` exceeding `self.max_paging_mode`
    /// stay untranslated.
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

    /// True when paged translation applies at the effective privilege. Bare
    /// mode (`satp` MODE 0) and M-mode effective privilege keep the
    /// untranslated guest address (D2, D9).
    pub(crate) fn translation_active(&self, privilege: PrivilegeMode) -> bool {
        self.paging_mode(privilege).is_paged()
    }

    /// True when paged translation applies for `(access, privilege)`.
    pub(crate) fn translation_active_for(
        &self,
        access: AccessKind,
        privilege: PrivilegeMode,
    ) -> bool {
        self.paging_mode_with_v(self.effective_virtualized(access), privilege)
            .is_paged()
    }

    /// True when the Hart may consult and populate its software TLB:
    /// native RAM route attached, observation disabled (`observe == false`),
    /// non-virtualized (`!effective_data_virtualized()`), and not halted in
    /// Debug Mode or executing a program-buffer instruction (dev-plan D2).
    #[inline]
    pub(crate) fn software_tlb_enabled(&self) -> bool {
        self.native_ram_tlb.is_some()
            && !self.state.effective_data_virtualized()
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
        let csr_epoch = self.state.csr.translation_epoch();
        let satp = self.state.csr.satp();
        let mstatus_ctrl = self.state.csr.mstatus() & mstatus::TRANSLATION_CONTROL_MASK;
        let svpbmt_enabled = self.state.csr.svpbmt_enabled();
        let svnapot_enabled = self.state.csr.svnapot();
        tlb.sync_epochs(
            ram_write_gen,
            csr_epoch,
            satp,
            mstatus_ctrl,
            svpbmt_enabled,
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
        let privilege = self.translation_privilege(access);
        if !self.translation_active_for(access, privilege) {
            return None;
        }
        self.sync_software_tlb();
        self.lookup_software_tlb_synced_at(va, access, privilege)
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
        let csr_epoch = self.state.csr.translation_epoch();
        let satp = self.state.csr.satp();
        let mstatus_ctrl = self.state.csr.mstatus() & mstatus::TRANSLATION_CONTROL_MASK;
        let svpbmt_enabled = self.state.csr.svpbmt_enabled();
        let svnapot_enabled = self.state.csr.svnapot();
        if !self.software_tlb.as_deref()?.is_synced_with(
            live_ram_gen,
            csr_epoch,
            satp,
            mstatus_ctrl,
            svpbmt_enabled,
            svnapot_enabled,
        ) {
            return None;
        }
        let privilege = self.translation_privilege(access);
        if !self.translation_active_for(access, privilege) {
            return None;
        }
        self.lookup_software_tlb_synced_at(va, access, privilege)
    }

    #[inline]
    fn lookup_software_tlb_synced_at(
        &mut self,
        va: u64,
        access: AccessKind,
        privilege: PrivilegeMode,
    ) -> Option<SoftwareTlbLookup> {
        let tlb = self.software_tlb.as_deref_mut()?;
        let satp = self.state.csr.satp();
        let asid = ((satp >> 44) & 0xFFFF) as u16;
        let status = if self.state.virtualized {
            self.state.csr.architectural_value(supervisor::SSTATUS)
                | (self.state.csr.mstatus() & mstatus::MXR)
        } else {
            self.state.csr.mstatus()
        };
        let sum = status & mstatus::SUM != 0;
        let mxr = status & mstatus::MXR != 0;
        tlb.lookup(va, asid, privilege, sum, mxr, access)
    }

    /// Invalidates all entries in the Hart's software TLB.
    #[inline]
    pub(crate) fn invalidate_tlb(&mut self) {
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.invalidate_all();
        }
    }

    /// Invalidates software TLB entries matching `asid` (`SFENCE.VMA x0, rs2`).
    #[inline]
    pub(crate) fn invalidate_tlb_asid(&mut self, asid: u16) {
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.invalidate_asid(asid);
        }
    }

    /// Invalidates software TLB entries covering `va` across all ASIDs
    /// (`SFENCE.VMA rs1, x0`).
    #[inline]
    pub(crate) fn invalidate_tlb_va(&mut self, va: u64) {
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.invalidate_va(va);
        }
    }

    /// Invalidates software TLB entries covering `va` in `asid`
    /// (`SFENCE.VMA rs1, rs2`).
    #[inline]
    pub(crate) fn invalidate_tlb_va_asid(&mut self, va: u64, asid: u16) {
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.invalidate_va_asid(va, asid);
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
        mode: PagingMode,
        address: u64,
        len: usize,
        access: AccessKind,
        privilege: PrivilegeMode,
        check_mode: PhysicalCheckMode,
    ) -> Result<u64, DeferredTranslationError> {
        let effective_v = self.effective_virtualized(access);
        let use_tlb = self.software_tlb_enabled();
        let walk_start_ram_gen = if use_tlb {
            let ram_gen = self
                .native_ram_tlb
                .as_ref()
                .map_or(0, |binding| binding.write_gen.load(Ordering::Acquire));
            self.sync_software_tlb_with_ram_gen(ram_gen);
            if let Some(hit) = self.lookup_software_tlb_synced_at(address, access, privilege) {
                if let Err(fault) =
                    self.check_physical_with_mode(hit.paddr, len, access, privilege, check_mode)
                {
                    return Err(DeferredTranslationError::Trap(
                        access.access_fault(),
                        physical_fault_tval(address, hit.paddr, len, fault),
                    ));
                }
                return Ok(hit.paddr);
            }
            ram_gen
        } else {
            0
        };
        match self.walk(mode, effective_v, address, access, privilege) {
            Walk::Translated(result) => {
                if let Err(fault) =
                    self.check_physical_with_mode(result.paddr, len, access, privilege, check_mode)
                {
                    return Err(DeferredTranslationError::Trap(
                        access.access_fault(),
                        physical_fault_tval(address, result.paddr, len, fault),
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
                        let satp = self.state.csr.satp();
                        let asid = ((satp >> 44) & 0xFFFF) as u16;
                        let status = if self.state.virtualized {
                            self.state.csr.architectural_value(supervisor::SSTATUS)
                                | (self.state.csr.mstatus() & mstatus::MXR)
                        } else {
                            self.state.csr.mstatus()
                        };
                        let sum = status & mstatus::SUM != 0;
                        let mxr = status & mstatus::MXR != 0;
                        let page_shift = result
                            .pte
                            .leaf_page_shift(result.level, self.state.csr.svnapot());
                        let mut pt_pages = [0u64; PagingMode::MAX_LEVELS];
                        for (slot, &pte_addr) in pt_pages
                            .iter_mut()
                            .zip(&result.pte_addrs[..result.pte_count])
                        {
                            *slot = pte_addr >> 12;
                        }
                        if let Some(tlb) = self.software_tlb.as_deref_mut() {
                            tlb.admit(
                                address,
                                asid,
                                privilege,
                                sum,
                                mxr,
                                access,
                                result.pte,
                                page_shift,
                                &pt_pages[..result.pte_count],
                            );
                        }
                    }
                }
                Ok(result.paddr)
            }
            Walk::PageFault => Err(DeferredTranslationError::Trap(access.page_fault(), address)),
            Walk::AccessFault => Err(DeferredTranslationError::Trap(
                access.access_fault(),
                address,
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
        self.translate_address_deferred_with_mode(address, len, access, PhysicalCheckMode::Standard)
    }

    fn translate_address_deferred_with_mode(
        &mut self,
        address: u64,
        len: usize,
        access: AccessKind,
        check_mode: PhysicalCheckMode,
    ) -> Result<u64, DeferredTranslationError> {
        let privilege = self.translation_privilege(access);
        let effective_v = self.effective_virtualized(access);
        let mode = self.paging_mode_with_v(effective_v, privilege);
        if !mode.is_paged() {
            if let Err(fault) =
                self.check_physical_with_mode(address, len, access, privilege, check_mode)
            {
                return Err(DeferredTranslationError::Trap(
                    access.access_fault(),
                    physical_fault_tval(address, address, len, fault),
                ));
            }
            return Ok(address);
        }
        self.translate_paged(mode, address, len, access, privilege, check_mode)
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
        self.translate_address_with_mode(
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
        self.translate_address_deferred_with_mode(address, len, access, check_mode)
            .map_err(|err| match err {
                DeferredTranslationError::Trap(cause, tval) => {
                    self.enter_trap(Trap::Exception(cause), faulting_pc, tval, instruction)
                }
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
        let privilege = self.translation_privilege(access);
        let effective_v = self.effective_virtualized(access);
        let mode = self.paging_mode_with_v(effective_v, privilege);
        if !mode.is_paged() {
            if self
                .check_physical_with_mode(block_va, CBO_BLOCK_LEN, access, privilege, check_mode)
                .is_err()
            {
                return Err(self.enter_trap(
                    Trap::Exception(ExceptionCause::StoreAccessFault),
                    faulting_pc,
                    va,
                    instruction,
                ));
            }
            return Ok(block_va);
        }
        match self.translate_paged(mode, block_va, CBO_BLOCK_LEN, access, privilege, check_mode) {
            Ok(paddr) => Ok(paddr),
            Err(DeferredTranslationError::Trap(cause, _)) => {
                let cbo_cause = match cause {
                    ExceptionCause::LoadPageFault | ExceptionCause::StorePageFault => {
                        ExceptionCause::StorePageFault
                    }
                    _ => ExceptionCause::StoreAccessFault,
                };
                Err(self.enter_trap(Trap::Exception(cbo_cause), faulting_pc, va, instruction))
            }
            Err(DeferredTranslationError::Failure(kind, message)) => {
                Err(self.simulator_failure(faulting_pc, kind, message))
            }
            Err(DeferredTranslationError::Unresolved(message)) => {
                Err(self.unresolved_physical_failure(faulting_pc, message))
            }
        }
    }

    fn walk(
        &mut self,
        mode: PagingMode,
        effective_v: bool,
        address: u64,
        access: AccessKind,
        privilege: PrivilegeMode,
    ) -> Walk {
        // Step 1: canonicity is a property of the virtual address and is
        // checked before any walk read (D3).
        if !mode.is_canonical(address) {
            return Walk::PageFault;
        }
        let levels = mode.levels();
        if levels == 0 || levels > PagingMode::MAX_LEVELS {
            return Walk::Failure(
                SimulatorFailureKind::Invariant,
                format!("unsupported paging walk depth {levels}"),
            );
        }
        let Some(port) = self.data_access.clone() else {
            return Walk::Failure(
                SimulatorFailureKind::HostBackend,
                "Sv39 translation requires the physical data port".into(),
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
        let status = if effective_v {
            self.state.csr.vsstatus() | (self.state.csr.mstatus() & mstatus::MXR)
        } else {
            self.state.csr.mstatus()
        };
        let svpbmt_enabled = self.state.csr.svpbmt_enabled_for_virtualized(effective_v);
        let svnapot_enabled = self.state.csr.svnapot();
        let satp = self.state.csr.satp_for_virtualized(effective_v);
        let mut table_ppn = satp & ((1 << 44) - 1);
        let mut level = levels - 1;
        let mut pte_addrs = [0u64; PagingMode::MAX_LEVELS];
        let mut pte_count = 0usize;
        let first_pte_addr = PagingMode::pte_address(table_ppn, mode.vpn(address, level));
        pte_addrs[pte_count] = first_pte_addr;
        pte_count += 1;
        let mut pte_value = match self.walk_read_checked(&mut *port, first_pte_addr) {
            Ok(value) => value,
            Err(walk) => return walk,
        };
        loop {
            let pte = PageTableEntry::from_raw(pte_value);
            if !pte.valid_at_level_with_capabilities(level, svpbmt_enabled, svnapot_enabled) {
                return Walk::PageFault;
            }
            if !pte.is_leaf() {
                // A non-leaf pointer at level 0 is a page fault; the walker
                // must end on a leaf (D3).
                if level == 0 {
                    return Walk::PageFault;
                }
                table_ppn = pte.ppn();
                level -= 1;
                let next_pte_addr = PagingMode::pte_address(table_ppn, mode.vpn(address, level));
                if pte_count < mode.max_walk_reads() {
                    pte_addrs[pte_count] = next_pte_addr;
                    pte_count += 1;
                }
                pte_value = match self.walk_read_checked(&mut *port, next_pte_addr) {
                    Ok(value) => value,
                    Err(walk) => return walk,
                };
                continue;
            }
            // Leaf: permission checks (steps 6 and 8).
            if !leaf_permits(&pte, access, privilege, status) {
                return Walk::PageFault;
            }
            let page_shift = pte.leaf_page_shift(level, svnapot_enabled);
            let paddr = pte.leaf_physical_address(address, page_shift);
            // Step 9: hardware sets A, and D for a store-class access.
            let updated = pte_value
                | flags::A
                | if access == AccessKind::Store {
                    flags::D
                } else {
                    0
                };
            if updated == pte_value {
                return Walk::Translated(WalkTranslation {
                    paddr,
                    pte,
                    level,
                    ad_already_satisfied: true,
                    pte_addrs,
                    pte_count,
                });
            }
            let pte_addr = PagingMode::pte_address(table_ppn, mode.vpn(address, level));
            return match self.update_leaf_ad_checked(&mut *port, pte_addr, pte_value, updated) {
                AdUpdate::Committed => Walk::Translated(WalkTranslation {
                    paddr,
                    pte: PageTableEntry::from_raw(updated),
                    level,
                    ad_already_satisfied: false,
                    pte_addrs,
                    pte_count,
                }),
                AdUpdate::Fault(walk) => walk,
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
