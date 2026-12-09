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
//! and unknown completions are `SimulatorFailure`, never guest traps. A lost
//! A/D race restarts the walk. The specification gives that restart no budget.

use super::{
    hart_issued_paddr, ExceptionCause, PrivilegeMode, RiscvCore, SimulatorFailureKind, StepOutcome,
    Trap,
};
use crate::core::observation::{AtomicEffect, MemoryEffect};
use crate::csr::{mstatus, supervisor, SATP_MODE_SV39};
use crate::mmu::pte::{flags, PagePermissions, PageTableEntry};
use crate::mmu::sv39::{Sv39, VirtualAddress};
use crate::physical::{
    AtomicAccessError, AtomicOrdering, AtomicRequest, AtomicReservationContext, ConditionalStatus,
    PhysicalAccessError, PhysicalDataAccess, PhysicalRequest, PhysicalWidth,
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

const LEVELS: usize = 3;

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
    stats: SoftwareTlbStats,
}

impl SoftwareTlb {
    #[allow(dead_code)] // Convenience constructor for tests and future callers.
    pub(crate) fn new() -> Self {
        Self::with_epochs(0, 0, 0, 0)
    }

    pub(crate) fn with_epochs(
        ram_write_gen: u64,
        csr_epoch: u64,
        satp: u64,
        mstatus_ctrl: u64,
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
    ) -> bool {
        self.ram_write_gen == ram_write_gen
            && self.csr_epoch == csr_epoch
            && self.satp == satp
            && self.mstatus_ctrl == mstatus_ctrl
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
    ) {
        if !self.is_synced_with(ram_write_gen, csr_epoch, satp, mstatus_ctrl) {
            self.invalidate_all();
            self.ram_write_gen = ram_write_gen;
            self.csr_epoch = csr_epoch;
            self.satp = satp;
            self.mstatus_ctrl = mstatus_ctrl;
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
        if !matches!(page_shift, 12 | 21 | 30 | 39 | 48) {
            return false;
        }
        if !pte.is_valid_leaf() || !pte.has_valid_permissions() || (pte.bits() >> 54) != 0 {
            return false;
        }
        let low_ppn_mask = (1u64 << (page_shift - 12)) - 1;
        if pte.ppn() & low_ppn_mask != 0 {
            return false;
        }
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
                ppn: pte.ppn(),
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
            pre_gen == self.ram_write_gen && post_gen == pre_gen.wrapping_add(1);
        if !expected_single_write {
            self.invalidate_all();
            self.ram_write_gen = post_gen;
            return;
        }
        let first_page = paddr >> 12;
        let last_page = paddr.wrapping_add(width.saturating_sub(1)) >> 12;
        if self.is_page_table_page(first_page)
            || (last_page != first_page && self.is_page_table_page(last_page))
        {
            self.invalidate_all();
        }
        self.ram_write_gen = post_gen;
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
    /// Guest-physical 8-byte PTE addresses visited during this walk (L2..leaf).
    pte_addrs: [u64; LEVELS],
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
    /// Nothing was written; the walk resumes at step 2 for the same table
    /// and level. `pte` carries the re-read value when the walk-private LR
    /// already observed the newer PTE.
    Retry {
        pte: Option<u64>,
    },
    Fault(Walk),
}

impl RiscvCore {
    /// Effective privilege for one access kind (privileged specification
    /// `mstatus` MPRV). Only an M-mode load or store adopts MPP; fetch never
    /// does, and below M the bit is unreachable because every transition out
    /// of M clears it.
    pub(crate) fn translation_privilege(&self, access: AccessKind) -> PrivilegeMode {
        let status = self.state.csr.mstatus();
        if access != AccessKind::Fetch
            && self.state.privilege == PrivilegeMode::Machine
            && status & mstatus::MPRV != 0
        {
            match (status >> mstatus::MPP_SHIFT) & 0b11 {
                0 => PrivilegeMode::User,
                1 => PrivilegeMode::Supervisor,
                _ => PrivilegeMode::Machine,
            }
        } else {
            self.state.privilege
        }
    }

    /// True when Sv39 translation applies at the effective privilege. Bare
    /// mode (`satp` MODE 0) and M-mode effective privilege keep the
    /// untranslated guest address (D2, D9).
    pub(crate) fn translation_active(&self, privilege: PrivilegeMode) -> bool {
        privilege != PrivilegeMode::Machine && self.state.csr.satp() >> 60 == SATP_MODE_SV39
    }

    /// True when the Hart may consult and populate its software TLB:
    /// native RAM route attached, observation disabled (`observe == false`),
    /// and not halted in Debug Mode or executing a program-buffer instruction
    /// (dev-plan D2).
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
        let csr_epoch = self.state.csr.translation_epoch();
        let satp = self.state.csr.satp();
        let mstatus_ctrl = self.state.csr.mstatus() & mstatus::TRANSLATION_CONTROL_MASK;
        tlb.sync_epochs(ram_write_gen, csr_epoch, satp, mstatus_ctrl);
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
        if !self.translation_active(privilege) {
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
        if !self.software_tlb.as_deref()?.is_synced_with(
            live_ram_gen,
            csr_epoch,
            satp,
            mstatus_ctrl,
        ) {
            return None;
        }
        let privilege = self.translation_privilege(access);
        if !self.translation_active(privilege) {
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
        let status = self.state.csr.mstatus();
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

    /// Translates one virtual address, or completes the architectural failure
    /// path. `faulting_pc` and `instruction` feed trap entry exactly as the
    /// surrounding execution step would.
    pub(super) fn translate_address(
        &mut self,
        address: u64,
        access: AccessKind,
        faulting_pc: u64,
        instruction: Option<u32>,
    ) -> Result<u64, StepOutcome> {
        let privilege = self.translation_privilege(access);
        if !self.translation_active(privilege) {
            return Ok(address);
        }
        let use_tlb = self.software_tlb_enabled();
        let walk_start_ram_gen = if use_tlb {
            let ram_gen = self
                .native_ram_tlb
                .as_ref()
                .map_or(0, |binding| binding.write_gen.load(Ordering::Acquire));
            self.sync_software_tlb_with_ram_gen(ram_gen);
            if let Some(hit) = self.lookup_software_tlb_synced_at(address, access, privilege) {
                return Ok(hit.paddr);
            }
            ram_gen
        } else {
            0
        };
        match self.walk(address, access, privilege) {
            Walk::Translated(result) => {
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
                        let status = self.state.csr.mstatus();
                        let sum = status & mstatus::SUM != 0;
                        let mxr = status & mstatus::MXR != 0;
                        let page_shift = 12 + (result.level as u8) * 9;
                        let mut pt_pages = [0u64; LEVELS];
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
            Walk::PageFault => Err(self.enter_trap(
                Trap::Exception(access.page_fault()),
                faulting_pc,
                address,
                instruction,
            )),
            Walk::AccessFault => Err(self.enter_trap(
                Trap::Exception(access.access_fault()),
                faulting_pc,
                address,
                instruction,
            )),
            Walk::Failure(kind, message) => Err(self.simulator_failure(faulting_pc, kind, message)),
            Walk::Unresolved(message) => {
                Err(self.unresolved_physical_failure(faulting_pc, message))
            }
        }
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
        let access = if require_write {
            AccessKind::Store
        } else {
            AccessKind::Load
        };
        let privilege = self.translation_privilege(access);
        if !self.translation_active(privilege) {
            return Ok(block_va);
        }
        let use_tlb = self.software_tlb_enabled();
        let walk_start_ram_gen = if use_tlb {
            let ram_gen = self
                .native_ram_tlb
                .as_ref()
                .map_or(0, |binding| binding.write_gen.load(Ordering::Acquire));
            self.sync_software_tlb_with_ram_gen(ram_gen);
            if let Some(hit) = self.lookup_software_tlb_synced_at(block_va, access, privilege) {
                return Ok(hit.paddr);
            }
            ram_gen
        } else {
            0
        };
        match self.walk(block_va, access, privilege) {
            Walk::Translated(result) => {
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
                        let status = self.state.csr.mstatus();
                        let sum = status & mstatus::SUM != 0;
                        let mxr = status & mstatus::MXR != 0;
                        let page_shift = 12 + (result.level as u8) * 9;
                        let mut pt_pages = [0u64; LEVELS];
                        for (slot, &pte_addr) in pt_pages
                            .iter_mut()
                            .zip(&result.pte_addrs[..result.pte_count])
                        {
                            *slot = pte_addr >> 12;
                        }
                        if let Some(tlb) = self.software_tlb.as_deref_mut() {
                            tlb.admit(
                                block_va,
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
            Walk::PageFault => Err(self.enter_trap(
                Trap::Exception(ExceptionCause::StorePageFault),
                faulting_pc,
                va,
                instruction,
            )),
            Walk::AccessFault => Err(self.enter_trap(
                Trap::Exception(ExceptionCause::StoreAccessFault),
                faulting_pc,
                va,
                instruction,
            )),
            Walk::Failure(kind, message) => Err(self.simulator_failure(faulting_pc, kind, message)),
            Walk::Unresolved(message) => {
                Err(self.unresolved_physical_failure(faulting_pc, message))
            }
        }
    }

    fn walk(&mut self, address: u64, access: AccessKind, privilege: PrivilegeMode) -> Walk {
        // Step 1: canonicity is a property of the virtual address and is
        // checked before any walk read (D3).
        let va = match VirtualAddress::new(address) {
            Ok(va) => va,
            Err(_) => return Walk::PageFault,
        };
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
        let status = self.state.csr.mstatus();
        let satp = self.state.csr.architectural_value(supervisor::SATP);
        let vpns = va.vpns();
        let mut table_ppn = satp & ((1 << 44) - 1);
        let mut level = LEVELS - 1;
        let mut pte_addrs = [0u64; LEVELS];
        let mut pte_count = 0usize;
        let first_pte_addr = Sv39::pte_address(table_ppn, vpns[level]);
        pte_addrs[pte_count] = first_pte_addr;
        pte_count += 1;
        let mut pte_value = match self.walk_read(&mut *port, first_pte_addr) {
            Ok(value) => value,
            Err(walk) => return walk,
        };
        loop {
            let pte = PageTableEntry::from_raw(pte_value);
            if !pte.valid_sv39_at_level(level) {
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
                let next_pte_addr = Sv39::pte_address(table_ppn, vpns[level]);
                if pte_count < LEVELS {
                    pte_addrs[pte_count] = next_pte_addr;
                    pte_count += 1;
                }
                pte_value = match self.walk_read(&mut *port, next_pte_addr) {
                    Ok(value) => value,
                    Err(walk) => return walk,
                };
                continue;
            }
            // Leaf: permission checks (steps 6 and 8).
            if !leaf_permits(&pte, access, privilege, status) {
                return Walk::PageFault;
            }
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
                    paddr: Sv39::build_physical_address(&pte, va, level),
                    pte,
                    level,
                    ad_already_satisfied: true,
                    pte_addrs,
                    pte_count,
                });
            }
            let pte_addr = Sv39::pte_address(table_ppn, vpns[level]);
            match self.update_leaf_ad(&mut *port, pte_addr, pte_value, updated) {
                AdUpdate::Committed => {
                    return Walk::Translated(WalkTranslation {
                        paddr: Sv39::build_physical_address(&pte, va, level),
                        pte: PageTableEntry::from_raw(updated),
                        level,
                        ad_already_satisfied: false,
                        pte_addrs,
                        pte_count,
                    });
                }
                AdUpdate::Retry { pte } => {
                    pte_value = match pte {
                        Some(value) => value,
                        None => {
                            // A failed store-conditional wrote nothing; the
                            // PTE may have changed. Re-read step 2.
                            match self.walk_read(&mut *port, pte_addr) {
                                Ok(value) => value,
                                Err(walk) => return walk,
                            }
                        }
                    };
                }
                AdUpdate::Fault(walk) => return walk,
            }
        }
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
            return AdUpdate::Retry { pte: Some(current) };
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
            Err(error) => return AdUpdate::Fault(classify_ad_update(error)),
        };
        match stored.conditional_status() {
            Some(ConditionalStatus::Success) => {
                self.record_ad_effect(pte_addr, current, updated);
                AdUpdate::Committed
            }
            Some(ConditionalStatus::Failure) => AdUpdate::Retry { pte: None },
            None => AdUpdate::Fault(Walk::Failure(
                SimulatorFailureKind::Invariant,
                "Sv39 A/D store-conditional returned no conditional status".into(),
            )),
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
mod tests {
    use super::*;
    use crate::core::DebugExecOutcome;
    use crate::csr::machine;
    use crate::memory::{MemoryInterface, SimpleMemory};
    use crate::physical::{
        AtomicBackend, AtomicBackendResult, NativeRamBackend, PhysicalAccessKind, PhysicalBackend,
        PhysicalBackendResult, ValidatedPhysicalAccess,
    };
    use std::sync::{Arc, Mutex};

    const PAGE: u64 = 0x1000;
    const BASE: u64 = 0x8000_0000;
    const RAM_SIZE: usize = 0x40_0000; // 4 MiB (enough for 2 MiB superpage testing)
    const ROOT_PPN: u64 = 0x80000;
    const MID_PPN: u64 = 0x80001;
    const LEAF_PPN: u64 = 0x80002;
    const ROOT2_PPN: u64 = 0x80003;
    const MID2_PPN: u64 = 0x80004;
    const LEAF2_PPN: u64 = 0x80005;
    const PROG_PA: u64 = 0x8001_0000;
    const DATA_PA: u64 = 0x8001_1000;
    const DATA2_PA: u64 = 0x8001_2000;
    const BARE_PA: u64 = 0x8001_3000;
    const MEGA_PA: u64 = 0x8020_0000; // 2 MiB-aligned inside 4 MiB RAM
    const PROG_VA: u64 = 0x1000;
    const DATA_VA: u64 = 0x2000;
    const DATA2_VA: u64 = 0x3000;
    const MEGA_VA: u64 = 0x0020_0000;
    const GIGA_VA: u64 = 0x8000_0000; // Identity 1 GiB superpage base
    const MTVEC: u64 = 0x8001_4000;

    fn satp_sv39(ppn: u64) -> u64 {
        (SATP_MODE_SV39 << 60) | ppn
    }

    fn pte_leaf(ppn: u64, perm_flags: u64) -> PageTableEntry {
        PageTableEntry::from_raw((ppn << 10) | perm_flags | flags::V)
    }

    fn ld(rd: u8, rs1: u8, imm: i32) -> u32 {
        (((imm as u32) & 0xfff) << 20)
            | (u32::from(rs1) << 15)
            | (3 << 12)
            | (u32::from(rd) << 7)
            | 0x03
    }

    fn sd(rs2: u8, rs1: u8, imm: i32) -> u32 {
        let imm = (imm as u32) & 0xfff;
        ((imm >> 5) << 25)
            | (u32::from(rs2) << 20)
            | (u32::from(rs1) << 15)
            | (3 << 12)
            | ((imm & 0x1f) << 7)
            | 0x23
    }

    fn csrw(csr: u16, rs1: u8) -> u32 {
        (u32::from(csr) << 20) | (u32::from(rs1) << 15) | (1 << 12) | 0x73
    }

    fn csrs(csr: u16, rs1: u8) -> u32 {
        (u32::from(csr) << 20) | (u32::from(rs1) << 15) | (2 << 12) | 0x73
    }

    fn csrc(csr: u16, rs1: u8) -> u32 {
        (u32::from(csr) << 20) | (u32::from(rs1) << 15) | (3 << 12) | 0x73
    }

    fn sfence_vma(rs1: u8, rs2: u8) -> u32 {
        (0b000_1001u32 << 25) | (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | 0x73
    }

    /// `sc.d rd, rs2, (rs1)`: funct5 = 00011, funct3 = 011 (D), opcode = 0x2f.
    fn sc_d(rd: u8, rs2: u8, rs1: u8) -> u32 {
        (0b00011u32 << 27)
            | (u32::from(rs2) << 20)
            | (u32::from(rs1) << 15)
            | (3 << 12)
            | (u32::from(rd) << 7)
            | 0x2f
    }

    #[derive(Debug, Default, Clone)]
    struct PortLog {
        data_reads: Vec<u64>,
        data_writes: Vec<u64>,
        atomics: usize,
    }

    /// Guest-physical MMIO address outside `[BASE, BASE + RAM_SIZE)` served
    /// directly by `CountingBackend` for non-RAM store regression tests.
    const MOCK_MMIO_PA: u64 = BASE + (RAM_SIZE as u64) + 0x1000;

    type CompetingHook = Arc<Mutex<Option<Box<dyn FnMut() + Send>>>>;

    struct CountingBackend {
        inner: NativeRamBackend,
        log: Arc<Mutex<PortLog>>,
        on_mmio_write: CompetingHook,
        on_sc: CompetingHook,
    }

    impl PhysicalBackend for CountingBackend {
        fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
            let desc = request.descriptor();
            match desc.category {
                PhysicalAccessKind::DataRead => {
                    self.log.lock().unwrap().data_reads.push(desc.paddr);
                }
                PhysicalAccessKind::DataWrite => {
                    self.log.lock().unwrap().data_writes.push(desc.paddr);
                    if desc.paddr == MOCK_MMIO_PA - BASE {
                        if let Some(hook) = self.on_mmio_write.lock().unwrap().as_mut() {
                            hook();
                        }
                        return Ok(crate::physical::PhysicalResponse::new(
                            desc,
                            crate::physical::PhysicalResponseCompletion::WriteAcknowledgement,
                        ));
                    }
                }
                PhysicalAccessKind::Fetch => {}
            }
            self.inner.transact(request)
        }
    }

    impl AtomicBackend for CountingBackend {
        fn transact_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
            self.log.lock().unwrap().atomics += 1;
            let result = self.inner.transact_atomic(request);
            if request.kind() == crate::physical::AtomicAccessKind::StoreConditional {
                if let Some(hook) = self.on_sc.lock().unwrap().as_mut() {
                    hook();
                }
            }
            result
        }
    }

    struct Harness {
        core: RiscvCore,
        ram: Arc<Mutex<SimpleMemory>>,
        log: Arc<Mutex<PortLog>>,
        on_mmio_write: CompetingHook,
        on_sc: CompetingHook,
    }

    impl Harness {
        fn new(enable_tlb: bool) -> Self {
            let ram = Arc::new(Mutex::new(SimpleMemory::new(RAM_SIZE)));
            let log = Arc::new(Mutex::new(PortLog::default()));
            let on_mmio_write: CompetingHook = Arc::new(Mutex::new(None));
            let on_sc: CompetingHook = Arc::new(Mutex::new(None));
            let typed: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = ram.clone();
            let fetch = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
                NativeRamBackend::new(ram.clone(), 0, RAM_SIZE),
            )));
            let data = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(CountingBackend {
                inner: NativeRamBackend::new(ram.clone(), 0, RAM_SIZE),
                log: log.clone(),
                on_mmio_write: on_mmio_write.clone(),
                on_sc: on_sc.clone(),
            })));
            let mut core = RiscvCore::new_with_physical_ports(typed.clone(), typed, fetch, data);
            core.reset(0, BASE);
            core.state_mut().csr.write(machine::MTVEC, MTVEC).unwrap();
            if enable_tlb {
                let gen = ram.lock().unwrap().write_generation_counter();
                core.enable_native_ram_tlb(gen, BASE, RAM_SIZE);
            }
            Self {
                core,
                ram,
                log,
                on_mmio_write,
                on_sc,
            }
        }

        fn gp_write(&self, guest: u64, value: u64) {
            self.ram
                .lock()
                .unwrap()
                .write_dword(guest - BASE, value)
                .unwrap();
        }

        fn gp_read(&self, guest: u64) -> u64 {
            self.ram.lock().unwrap().read_dword(guest - BASE).unwrap()
        }

        fn store_code(&self, guest: u64, words: &[u32]) {
            let mut ram = self.ram.lock().unwrap();
            let base = guest - BASE;
            for (i, &w) in words.iter().enumerate() {
                ram.write_word(base + (i as u64) * 4, w).unwrap();
            }
        }

        fn install_4k_in(
            &self,
            root: u64,
            mid: u64,
            leaf: u64,
            va: u64,
            pa: u64,
            perm: u64,
        ) -> u64 {
            let vpn = [(va >> 12) & 0x1ff, (va >> 21) & 0x1ff, (va >> 30) & 0x1ff];
            self.gp_write(root * PAGE + vpn[2] * 8, (mid << 10) | flags::V);
            self.gp_write(mid * PAGE + vpn[1] * 8, (leaf << 10) | flags::V);
            let leaf_addr = leaf * PAGE + vpn[0] * 8;
            self.gp_write(leaf_addr, ((pa >> 12) << 10) | perm | flags::V);
            leaf_addr
        }

        fn install_4k(&self, va: u64, pa: u64, perm: u64) -> u64 {
            self.install_4k_in(ROOT_PPN, MID_PPN, LEAF_PPN, va, pa, perm)
        }

        fn install_2m(&self, va: u64, pa: u64, perm: u64) -> u64 {
            let vpn2 = (va >> 30) & 0x1ff;
            let vpn1 = (va >> 21) & 0x1ff;
            self.gp_write(ROOT_PPN * PAGE + vpn2 * 8, (MID_PPN << 10) | flags::V);
            let pte_addr = MID_PPN * PAGE + vpn1 * 8;
            self.gp_write(pte_addr, ((pa >> 12) << 10) | perm | flags::V);
            pte_addr
        }

        fn install_1g(&self, va: u64, pa: u64, perm: u64) -> u64 {
            let vpn2 = (va >> 30) & 0x1ff;
            let pte_addr = ROOT_PPN * PAGE + vpn2 * 8;
            self.gp_write(pte_addr, ((pa >> 12) << 10) | perm | flags::V);
            pte_addr
        }

        fn enter_sv39(&mut self, mode: PrivilegeMode, pc: u64) {
            self.core
                .state_mut()
                .csr
                .set_privilege(PrivilegeMode::Machine);
            self.core
                .state_mut()
                .csr
                .write(supervisor::SATP, satp_sv39(ROOT_PPN))
                .unwrap();
            self.core.state_mut().privilege = mode;
            self.core.state_mut().csr.set_privilege(mode);
            self.core.state_mut().pc = pc;
        }

        fn clear_log(&self) {
            *self.log.lock().unwrap() = PortLog::default();
        }

        /// Count data-port reads targeting the page-table pages (`ROOT_PPN..=LEAF2_PPN`).
        fn walk_reads(&self) -> usize {
            let pt_end = ((LEAF2_PPN + 1) * PAGE) - BASE;
            self.log
                .lock()
                .unwrap()
                .data_reads
                .iter()
                .filter(|&&addr| addr < pt_end)
                .count()
        }

        fn atomics(&self) -> usize {
            self.log.lock().unwrap().atomics
        }
    }

    #[test]
    fn software_tlb_4k_2m_1g_and_sv48_sv57_page_shifts() {
        let mut tlb = SoftwareTlb::new();

        // 4 KiB page
        let pte_4k = pte_leaf(
            0x80010,
            flags::R | flags::W | flags::X | flags::A | flags::D,
        );
        assert!(tlb.admit(
            0x0000_0000_0000_1234,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
            pte_4k,
            12,
            &[0x80000, 0x80001, 0x80002],
        ));
        let hit = tlb
            .lookup(
                0x0000_0000_0000_1ABC,
                0,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load,
            )
            .expect("4 KiB hit");
        assert_eq!(hit.paddr, 0x8001_0ABC);
        assert_eq!(hit.page_shift, 12);
        assert_eq!(hit.ppn, 0x80010);

        // Non-canonical Sv39 VA must never alias canonical VA 0x1000.
        assert!(tlb
            .lookup(
                0x0000_0080_0000_1ABC,
                0,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load,
            )
            .is_none());

        // AccessKind isolation on the same VPN.
        assert!(tlb
            .lookup(
                0x0000_0000_0000_1ABC,
                0,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Store,
            )
            .is_none());
        assert!(tlb.admit(
            0x0000_0000_0000_1000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Fetch,
            pte_4k,
            12,
            &[0x80000, 0x80001, 0x80002],
        ));
        assert!(tlb.admit(
            0x0000_0000_0000_1000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Store,
            pte_4k,
            12,
            &[0x80000, 0x80001, 0x80002],
        ));
        // All three access kinds coexist without evicting one another.
        for kind in [AccessKind::Fetch, AccessKind::Load, AccessKind::Store] {
            assert_eq!(
                tlb.lookup(0x1008, 0, PrivilegeMode::Supervisor, false, false, kind)
                    .unwrap()
                    .paddr,
                0x8001_0008
            );
        }

        // 2 MiB megapage (page_shift = 21)
        let pte_2m = pte_leaf(0x80200, flags::R | flags::W | flags::A | flags::D);
        assert!(tlb.admit(
            0x0020_3456,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
            pte_2m,
            21,
            &[0x80000, 0x80001],
        ));
        // Different 4 KiB page inside the same 2 MiB megapage hits!
        let hit_2m = tlb
            .lookup(
                0x003F_E789,
                0,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load,
            )
            .expect("2 MiB superpage hit across 4 KiB pages");
        assert_eq!(hit_2m.paddr, 0x803F_E789);
        assert_eq!(hit_2m.page_shift, 21);

        // Misaligned 2 MiB PPN (PPN[0] != 0) is rejected.
        let bad_2m = pte_leaf(0x80201, flags::R | flags::A);
        assert!(!tlb.admit(
            0x0040_0000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
            bad_2m,
            21,
            &[],
        ));

        // 1 GiB gigapage (page_shift = 30), including negative canonical Sv39 VA.
        let pte_1g = pte_leaf(0x80000, flags::R | flags::X | flags::A);
        let neg_va = 0xFFFF_FFC0_1234_5678u64;
        assert!(tlb.admit(
            neg_va,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Fetch,
            pte_1g,
            30,
            &[0x80000],
        ));
        let hit_1g = tlb
            .lookup(
                0xFFFF_FFC0_3FFF_F004,
                0,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Fetch,
            )
            .expect("1 GiB negative-canonical hit");
        assert_eq!(hit_1g.paddr, 0xBFFF_F004);
        assert_eq!(hit_1g.page_shift, 30);
        // Non-canonical counterpart with high bits cleared must miss.
        assert!(tlb
            .lookup(
                0x0000_0040_3FFF_F004,
                0,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Fetch,
            )
            .is_none());

        // Future Sv48 (512 GiB, page_shift = 39) & Sv57 (256 TiB, page_shift = 48)
        let pte_512g = pte_leaf(1u64 << 27, flags::R | flags::A);
        assert!(tlb.admit(
            0x0000_0080_0000_0000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
            pte_512g,
            39,
            &[],
        ));
        let hit_512g = tlb
            .lookup(
                0x0000_00FF_ABCD_EF00,
                0,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load,
            )
            .expect("Sv48 512 GiB superpage hit");
        assert_eq!(hit_512g.paddr, (1u64 << 39) | 0x007F_ABCD_EF00);
        assert_eq!(hit_512g.page_shift, 39);

        let pte_256t = pte_leaf(1u64 << 36, flags::R | flags::A);
        assert!(tlb.admit(
            0x0001_0000_0000_0000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
            pte_256t,
            48,
            &[],
        ));
        let hit_256t = tlb
            .lookup(
                0x0001_1234_5678_9000,
                0,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load,
            )
            .expect("Sv57 256 TiB superpage hit");
        assert_eq!(hit_256t.paddr, (1u64 << 48) | 0x1234_5678_9000);
        assert_eq!(hit_256t.page_shift, 48);
    }

    #[test]
    fn software_tlb_asid_isolation_and_selective_invalidation() {
        let mut tlb = SoftwareTlb::new();
        let pte_a = pte_leaf(0x80010, flags::R | flags::A);
        let pte_b = pte_leaf(0x80020, flags::R | flags::A);
        let pte_super = pte_leaf(0x80200, flags::R | flags::A);

        assert!(tlb.admit(
            0x1000,
            1,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
            pte_a,
            12,
            &[]
        ));
        assert!(tlb.admit(
            0x2000,
            1,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
            pte_a,
            12,
            &[]
        ));
        assert!(tlb.admit(
            0x1000,
            2,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
            pte_b,
            12,
            &[]
        ));
        assert!(tlb.admit(
            0x0020_0000,
            1,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
            pte_super,
            21,
            &[]
        ));
        assert!(tlb.admit(
            0x0020_0000,
            2,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
            pte_super,
            21,
            &[]
        ));

        assert_eq!(
            tlb.lookup(
                0x1040,
                1,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load
            )
            .unwrap()
            .paddr,
            0x8001_0040
        );
        assert_eq!(
            tlb.lookup(
                0x1040,
                2,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load
            )
            .unwrap()
            .paddr,
            0x8002_0040
        );
        assert!(tlb
            .lookup(
                0x1040,
                3,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load
            )
            .is_none());

        // invalidate_va_asid clears only (0x1000, asid=1).
        tlb.invalidate_va_asid(0x1000, 1);
        assert!(tlb
            .lookup(
                0x1040,
                1,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load
            )
            .is_none());
        assert!(tlb
            .lookup(
                0x2040,
                1,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load
            )
            .is_some());
        assert!(tlb
            .lookup(
                0x1040,
                2,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load
            )
            .is_some());

        // invalidate_va clears superpage across all ASIDs for any VA inside it.
        tlb.invalidate_va(0x003F_F000);
        assert!(tlb
            .lookup(
                0x0020_0000,
                1,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load
            )
            .is_none());
        assert!(tlb
            .lookup(
                0x0020_0000,
                2,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load
            )
            .is_none());

        // invalidate_asid clears remaining ASID 1 entries while preserving ASID 2.
        tlb.invalidate_asid(1);
        assert!(tlb
            .lookup(
                0x2040,
                1,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load
            )
            .is_none());
        assert!(tlb
            .lookup(
                0x1040,
                2,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load
            )
            .is_some());
    }

    #[test]
    fn software_tlb_ad_admission_and_permission_guards() {
        let mut tlb = SoftwareTlb::new();

        // A=0 rejected for all access kinds.
        let pte_no_a = pte_leaf(0x80010, flags::R | flags::W | flags::X);
        for kind in [AccessKind::Fetch, AccessKind::Load, AccessKind::Store] {
            assert!(!tlb.admit(
                0x1000,
                0,
                PrivilegeMode::Supervisor,
                false,
                false,
                kind,
                pte_no_a,
                12,
                &[]
            ));
        }

        // A=1, D=0 admitted for Fetch/Load, rejected for Store.
        let pte_a_only = pte_leaf(0x80010, flags::R | flags::W | flags::X | flags::A);
        assert!(tlb.admit(
            0x1000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Fetch,
            pte_a_only,
            12,
            &[]
        ));
        assert!(tlb.admit(
            0x1000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
            pte_a_only,
            12,
            &[]
        ));
        assert!(!tlb.admit(
            0x1000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Store,
            pte_a_only,
            12,
            &[]
        ));

        // A=1, D=1 admitted for Store.
        let pte_ad = pte_leaf(0x80010, flags::R | flags::W | flags::A | flags::D);
        assert!(tlb.admit(
            0x1000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Store,
            pte_ad,
            12,
            &[]
        ));

        // Permission checks: U=1 page in S requires SUM=1 for data, never allowed for Fetch.
        let pte_u = pte_leaf(
            0x80011,
            flags::R | flags::W | flags::X | flags::U | flags::A | flags::D,
        );
        assert!(!tlb.admit(
            0x2000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
            pte_u,
            12,
            &[]
        ));
        assert!(!tlb.admit(
            0x2000,
            0,
            PrivilegeMode::Supervisor,
            true,
            false,
            AccessKind::Fetch,
            pte_u,
            12,
            &[]
        ));
        assert!(tlb.admit(
            0x2000,
            0,
            PrivilegeMode::Supervisor,
            true,
            false,
            AccessKind::Load,
            pte_u,
            12,
            &[]
        ));
        // Keyed by SUM: lookup with SUM=0 misses.
        assert!(tlb
            .lookup(
                0x2000,
                0,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load
            )
            .is_none());
        assert!(tlb
            .lookup(
                0x2000,
                0,
                PrivilegeMode::Supervisor,
                true,
                false,
                AccessKind::Load
            )
            .is_some());

        // MXR: X-only page requires MXR=1 for Load.
        let pte_x = pte_leaf(0x80012, flags::X | flags::A);
        assert!(!tlb.admit(
            0x3000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
            pte_x,
            12,
            &[]
        ));
        assert!(tlb.admit(
            0x3000,
            0,
            PrivilegeMode::Supervisor,
            false,
            true,
            AccessKind::Load,
            pte_x,
            12,
            &[]
        ));
        assert!(tlb
            .lookup(
                0x3000,
                0,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load
            )
            .is_none());
        assert!(tlb
            .lookup(
                0x3000,
                0,
                PrivilegeMode::Supervisor,
                false,
                true,
                AccessKind::Load
            )
            .is_some());

        // Machine privilege, reserved W|!R, non-leaf pointer, and reserved high bits are rejected.
        assert!(!tlb.admit(
            0x4000,
            0,
            PrivilegeMode::Machine,
            false,
            false,
            AccessKind::Load,
            pte_ad,
            12,
            &[]
        ));
        let bad_w = pte_leaf(0x80013, flags::W | flags::A | flags::D);
        assert!(!tlb.admit(
            0x4000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Store,
            bad_w,
            12,
            &[]
        ));
        let ptr = PageTableEntry::new_pointer(0x80013);
        assert!(!tlb.admit(
            0x4000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
            ptr,
            12,
            &[]
        ));
        let reserved_hi = PageTableEntry::from_raw(pte_ad.bits() | (1u64 << 63));
        assert!(!tlb.admit(
            0x4000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
            reserved_hi,
            12,
            &[]
        ));
    }

    #[test]
    fn hart_tlb_hit_miss_superpages_and_non_pt_store_preservation() {
        let mut h = Harness::new(true);
        // 4 KiB code page (A=1), 4 KiB data page (A=1, D=1), 2 MiB megapage, 1 GiB gigapage.
        h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
        h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A | flags::D);
        h.install_2m(MEGA_VA, MEGA_PA, flags::R | flags::W | flags::A | flags::D);
        h.install_1g(GIGA_VA, BASE, flags::R | flags::W | flags::A | flags::D);

        h.gp_write(DATA_PA, 0x1111_2222);
        h.gp_write(MEGA_PA, 0xAAAA_0001);
        h.gp_write(MEGA_PA + 0x5000, 0xAAAA_0002); // different 4 KiB page inside same 2 MiB page
        h.gp_write(DATA2_PA, 0xBBBB_0001); // inside 1 GiB identity superpage

        // Program:
        // 0: ld x5, 0(x1)   (4 KiB miss: 3 fetch + 3 data = 6 walk reads)
        // 1: ld x6, 0(x1)   (4 KiB hit:  0 fetch + 0 data = 0 walk reads)
        // 2: sd x5, 8(x1)   (4 KiB store miss: 0 fetch + 3 data = 3 walk reads; non-PT store!)
        // 3: sd x5, 16(x1)  (4 KiB store hit:  0 walk reads!)
        // 4: ld x7, 0(x2)   (2 MiB miss: 0 fetch + 2 data = 2 walk reads)
        // 5: ld x8, 0(x3)   (2 MiB hit at +0x5000 offset: 0 walk reads!)
        // 6: ld x9, 0(x4)   (1 GiB miss: 0 fetch + 1 data = 1 walk read)
        // 7: ld x10, 0(x11) (1 GiB hit at different 4 KiB page: 0 walk reads!)
        h.store_code(
            PROG_PA,
            &[
                ld(5, 1, 0),
                ld(6, 1, 0),
                sd(5, 1, 8),
                sd(5, 1, 16),
                ld(7, 2, 0),
                ld(8, 3, 0),
                ld(9, 4, 0),
                ld(10, 11, 0),
            ],
        );
        h.core.state_mut().regs[1] = DATA_VA;
        h.core.state_mut().regs[2] = MEGA_VA;
        h.core.state_mut().regs[3] = MEGA_VA + 0x5000;
        h.core.state_mut().regs[4] = DATA2_PA; // via 1 GiB identity map
        h.core.state_mut().regs[11] = DATA_PA; // different 4 KiB page inside same 1 GiB map
        h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);

        let expected_walk_reads = [6usize, 0, 3, 0, 2, 0, 1, 0];
        for (step, &expected) in expected_walk_reads.iter().enumerate() {
            h.clear_log();
            let outcome = h.core.step_outcome();
            assert!(
                matches!(outcome, StepOutcome::InstructionRetired(_)),
                "step {step} failed: {outcome:?}"
            );
            assert_eq!(
                h.walk_reads(),
                expected,
                "step {step} walk read count mismatch"
            );
        }

        assert_eq!(h.core.state().regs[5], 0x1111_2222);
        assert_eq!(h.core.state().regs[6], 0x1111_2222);
        assert_eq!(h.gp_read(DATA_PA + 8), 0x1111_2222);
        assert_eq!(h.gp_read(DATA_PA + 16), 0x1111_2222);
        assert_eq!(h.core.state().regs[7], 0xAAAA_0001);
        assert_eq!(h.core.state().regs[8], 0xAAAA_0002);
        assert_eq!(h.core.state().regs[9], 0xBBBB_0001);
        assert_eq!(h.core.state().regs[10], 0x1111_2222);

        // Verify U3 internal lookup interface and page-table-page queries.
        let u3_hit = h
            .core
            .lookup_software_tlb(MEGA_VA + 0x12_3456, AccessKind::Load)
            .expect("U3 lookup should hit 2 MiB superpage");
        assert_eq!(u3_hit.paddr, MEGA_PA + 0x12_3456);
        assert_eq!(u3_hit.page_shift, 21);
        let u3_synced = h
            .core
            .lookup_software_tlb_synced(DATA_VA + 0x20, AccessKind::Store)
            .expect("U3 synced lookup should hit 4 KiB store entry");
        assert_eq!(u3_synced.paddr, DATA_PA + 0x20);
        assert!(h.core.tlb_is_page_table_page(ROOT_PPN));
        assert!(h.core.tlb_is_page_table_page(MID_PPN));
        assert!(h.core.tlb_is_page_table_page(LEAF_PPN));
        assert!(!h.core.tlb_is_page_table_page(DATA_PA >> 12));

        let stats = h.core.software_tlb_stats().unwrap();
        assert!(stats.hits >= 10);
        assert!(stats.admissions >= 5);

        // Exercise U3 coherence-bound hooks (Should-Fix #5):
        // 1. Checked generation advance succeeds when `expected_prev` matches.
        let cur_gen = h
            .ram
            .lock()
            .unwrap()
            .write_generation_counter()
            .load(Ordering::Acquire);
        assert!(h.core.tlb_advance_ram_write_gen(cur_gen, cur_gen));
        assert!(h
            .core
            .lookup_software_tlb_synced(DATA_VA + 0x20, AccessKind::Store)
            .is_some());

        // 2. Observation active or Debug Mode active forces `lookup_software_tlb_synced` -> None.
        h.core.observation_demand = true;
        assert!(h
            .core
            .lookup_software_tlb_synced(DATA_VA + 0x20, AccessKind::Store)
            .is_none());
        h.core.observation_demand = false;
        h.core.debug.halted = true;
        assert!(h
            .core
            .lookup_software_tlb_synced(DATA_VA + 0x20, AccessKind::Store)
            .is_none());
        h.core.debug.halted = false;

        // 3. An intervening RAM write without resync forces `lookup_software_tlb_synced` -> None,
        //    and a mismatched `tlb_advance_ram_write_gen` flushes and returns false.
        h.gp_write(DATA_PA + 64, 0x1234);
        assert!(
            h.core
                .lookup_software_tlb_synced(DATA_VA + 0x20, AccessKind::Store)
                .is_none(),
            "intervening RAM write must force lookup_software_tlb_synced to miss"
        );
        let new_gen = h
            .ram
            .lock()
            .unwrap()
            .write_generation_counter()
            .load(Ordering::Acquire);
        assert!(
            !h.core
                .tlb_advance_ram_write_gen(cur_gen.wrapping_add(99), new_gen),
            "mismatched expected_prev_gen must flush and return false"
        );
        assert!(
            h.core
                .lookup_software_tlb_synced(DATA_VA + 0x20, AccessKind::Store)
                .is_none(),
            "mismatched advance must have invalidated cached entries"
        );
    }

    #[test]
    fn hart_tlb_ad_admission_on_fresh_pages() {
        let mut h = Harness::new(true);
        h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
        // Data page starts with A=0, D=0!
        let leaf_addr = h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W);
        h.gp_write(DATA_PA, 0xCAFE_BABE);
        h.store_code(
            PROG_PA,
            &[
                ld(5, 1, 0),  // Load #1: A=0 -> walks & commits A=1 (not admitted yet)
                ld(6, 1, 0),  // Load #2: A=1 already satisfied -> walks & admits Load
                ld(7, 1, 0),  // Load #3: TLB hit! 0 walk reads
                sd(5, 1, 8),  // Store #1: Store misses Load entry -> walks & commits D=1
                sd(5, 1, 16), // Store #2: A=1&D=1 already satisfied -> walks & admits Store
                sd(5, 1, 24), // Store #3: TLB hit! 0 walk reads
            ],
        );
        h.core.state_mut().regs[1] = DATA_VA;
        h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);

        // Step 0: Fetch (miss, A=1 -> admitted) + Load #1 (miss, A=0 -> atomic A update).
        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.walk_reads(), 6);
        assert_eq!(h.atomics(), 2, "LR+SC for A bit");
        assert_eq!(h.gp_read(leaf_addr) & (flags::A | flags::D), flags::A);

        // Step 1: Load #2 sees A=1 already set -> admits Load (no atomic).
        // (Note: step 0's A-bit atomic bumped RAM write_gen so fetch also re-admits here.)
        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.walk_reads(), 6);
        assert_eq!(h.atomics(), 0);

        // Step 2: Load #3 -> BOTH fetch and load hit TLB!
        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.walk_reads(), 0, "Load #3 must be a pure TLB hit");
        assert_eq!(h.atomics(), 0);

        // Step 3: Store #1 -> MUST miss Load TLB entry, walk, and set D=1!
        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.walk_reads(), 3, "Store #1 must walk data page for D bit");
        assert_eq!(h.atomics(), 2, "LR+SC for D bit");
        assert_eq!(
            h.gp_read(leaf_addr) & (flags::A | flags::D),
            flags::A | flags::D
        );

        // Step 4: Store #2 -> sees A=1 && D=1 already set -> admits Store (0 atomics).
        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.walk_reads(), 6);
        assert_eq!(h.atomics(), 0);

        // Step 5: Store #3 -> BOTH fetch and store hit TLB!
        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.walk_reads(), 0, "Store #3 must be a pure TLB hit");
        assert_eq!(h.gp_read(DATA_PA + 24), 0xCAFE_BABE);
    }

    #[test]
    fn hart_tlb_sum_mxr_mprv_invalidation_and_enforcement() {
        // 1. SUM toggle via sstatus in S-mode on a U=1 page.
        let mut h = Harness::new(true);
        h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
        h.install_4k(
            DATA_VA,
            DATA_PA,
            flags::R | flags::W | flags::U | flags::A | flags::D,
        );
        h.gp_write(DATA_PA, 0x55AA);
        h.store_code(
            PROG_PA,
            &[
                ld(5, 1, 0),                  // SUM=1: miss -> admit
                ld(6, 1, 0),                  // SUM=1: hit (0 walk reads)
                csrc(supervisor::SSTATUS, 2), // clear SUM -> must invalidate TLB!
                ld(7, 1, 0),                  // SUM=0: must LoadPageFault (no stale hit!)
            ],
        );
        h.core.state_mut().regs[1] = DATA_VA;
        h.core.state_mut().regs[2] = mstatus::SUM;
        h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);
        h.core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
        h.core
            .state_mut()
            .csr
            .write(machine::MSTATUS, mstatus::SUM)
            .unwrap();
        h.core
            .state_mut()
            .csr
            .set_privilege(PrivilegeMode::Supervisor);

        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.walk_reads(), 6);
        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.walk_reads(), 0);
        assert_eq!(h.core.state().regs[6], 0x55AA);
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        let StepOutcome::TrapEntered(trap) = h.core.step_outcome() else {
            panic!("clearing SUM must trap on U=1 load");
        };
        assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadPageFault));
        assert_eq!(trap.mtval, DATA_VA);

        // 2. MXR toggle via sstatus in S-mode on an X-only page.
        let mut h = Harness::new(true);
        h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
        h.install_4k(DATA_VA, DATA_PA, flags::X | flags::A);
        h.gp_write(DATA_PA, 0x7788);
        h.store_code(
            PROG_PA,
            &[
                ld(5, 1, 0),                  // MXR=1: miss -> admit
                ld(6, 1, 0),                  // MXR=1: hit (0 walk reads)
                csrc(supervisor::SSTATUS, 2), // clear MXR -> must invalidate TLB!
                ld(7, 1, 0),                  // MXR=0: must LoadPageFault
            ],
        );
        h.core.state_mut().regs[1] = DATA_VA;
        h.core.state_mut().regs[2] = mstatus::MXR;
        h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);
        h.core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
        h.core
            .state_mut()
            .csr
            .write(machine::MSTATUS, mstatus::MXR)
            .unwrap();
        h.core
            .state_mut()
            .csr
            .set_privilege(PrivilegeMode::Supervisor);

        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.walk_reads(), 0);
        assert_eq!(h.core.state().regs[6], 0x7788);
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        let StepOutcome::TrapEntered(trap) = h.core.step_outcome() else {
            panic!("clearing MXR must trap on X-only load");
        };
        assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadPageFault));

        // 3. M-mode MPRV=1, MPP=S -> hit -> change MPP to U (U=0 page must fault!).
        let mut h = Harness::new(true);
        h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A | flags::D); // U=0
        h.gp_write(DATA_PA, 0x99AA);
        h.store_code(
            BARE_PA,
            &[
                ld(5, 1, 0),               // MPRV=1, MPP=S: fetch bare, data translated (3 walks)
                ld(6, 1, 0),               // MPRV=1, MPP=S: data TLB hit (0 walks)
                csrc(machine::MSTATUS, 2), // clear MPP bit 11 -> MPP becomes U!
                ld(7, 1, 0),               // MPRV=1, MPP=U: U=0 page -> LoadPageFault!
            ],
        );
        h.core.state_mut().regs[1] = DATA_VA;
        h.core.state_mut().regs[2] = mstatus::MPP;
        h.core.state_mut().privilege = PrivilegeMode::Machine;
        h.core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
        h.core
            .state_mut()
            .csr
            .write(supervisor::SATP, satp_sv39(ROOT_PPN))
            .unwrap();
        h.core
            .state_mut()
            .csr
            .write(machine::MSTATUS, mstatus::MPRV | (1 << mstatus::MPP_SHIFT))
            .unwrap();
        h.core.state_mut().pc = BARE_PA;

        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(
            h.walk_reads(),
            3,
            "only data translates under MPRV, fetch is bare"
        );
        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.walk_reads(), 0, "MPRV data load hits TLB");
        assert_eq!(h.core.state().regs[6], 0x99AA);
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        let StepOutcome::TrapEntered(trap) = h.core.step_outcome() else {
            panic!("changing MPP from S to U must invalidate and fault on U=0 page");
        };
        assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadPageFault));
        assert_eq!(trap.mtval, DATA_VA);
    }

    #[test]
    fn hart_tlb_every_invalidation_trigger() {
        // Test SFENCE.VMA (all 4 forms + non-canonical VA), satp write,
        // mstatus translation-control vs non-translation writes, reset,
        // competing external RAM write, Hart PT-page write, and debug_physical_store.
        let mut h = Harness::new(true);
        h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
        let leaf_data = h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A | flags::D);
        h.install_4k(
            DATA2_VA,
            DATA2_PA,
            flags::R | flags::W | flags::A | flags::D,
        );
        // Map leaf table itself at VA 0x4000 so S-mode guest can rewrite leaf_data via store!
        const PT_VA: u64 = 0x4000;
        h.install_4k(
            PT_VA,
            LEAF_PPN * PAGE,
            flags::R | flags::W | flags::A | flags::D,
        );
        // Second page table mapping DATA_VA -> DATA2_PA.
        h.install_4k_in(
            ROOT2_PPN,
            MID2_PPN,
            LEAF2_PPN,
            PROG_VA,
            PROG_PA,
            flags::R | flags::X | flags::A,
        );
        h.install_4k_in(
            ROOT2_PPN,
            MID2_PPN,
            LEAF2_PPN,
            DATA_VA,
            DATA2_PA,
            flags::R | flags::W | flags::A | flags::D,
        );

        h.gp_write(DATA_PA, 0x1111);
        h.gp_write(DATA2_PA, 0x2222);

        h.store_code(
            PROG_PA,
            &[
                // 0-1: warm PROG_VA, DATA_VA, DATA2_VA
                ld(5, 1, 0),
                ld(6, 2, 0),
                // 2: sfence.vma rs1=x1 (DATA_VA), rs2=x0 -> invalidates DATA_VA only!
                sfence_vma(1, 0),
                // 3: ld DATA2_VA -> STILL hits (0 walk reads)!
                ld(6, 2, 0),
                // 4: ld DATA_VA -> misses (3 walk reads)!
                ld(5, 1, 0),
                // 5: sfence.vma rs1=x1 (DATA_VA), rs2=x3 (ASID) -> invalidates DATA_VA only!
                sfence_vma(1, 3),
                // 6: ld DATA2_VA -> STILL hits (0 walk reads)!
                ld(6, 2, 0),
                // 7: ld DATA_VA -> misses (3 walk reads)!
                ld(5, 1, 0),
                // 8: sfence.vma x0, x3 (ASID form) -> invalidates all ASID 0 entries!
                sfence_vma(0, 3),
                // 9: ld DATA_VA -> fetch + data both miss (6 walk reads)!
                ld(5, 1, 0),
                // 10: sfence.vma x0, x0 (global form)
                sfence_vma(0, 0),
                // 11: ld DATA_VA -> fetch + data both miss (6 walk reads)!
                ld(5, 1, 0),
                // 12: sfence.vma with non-canonical rs1 (x4) -> no exception, DATA_VA stays warm!
                sfence_vma(4, 0),
                // 13: ld DATA_VA -> hits (0 walk reads)!
                ld(5, 1, 0),
                // 14: csrw satp, x10 (same satp value) -> invalidates deterministically!
                csrw(supervisor::SATP, 10),
                // 15: ld DATA_VA -> fetch + data both miss (6 walk reads)!
                ld(5, 1, 0),
                // 16: csrs sstatus, x11 (SIE only, non-translation bit) -> does NOT invalidate!
                csrs(supervisor::SSTATUS, 11),
                // 17: ld DATA_VA -> hits (0 walk reads)!
                ld(5, 1, 0),
                // 18: csrw satp, x12 (switch to ROOT2_PPN where DATA_VA -> DATA2_PA)!
                csrw(supervisor::SATP, 12),
                // 19: ld DATA_VA -> misses (6 walk reads) and observes 0x2222!
                ld(5, 1, 0),
                // 20: csrw satp, x10 (back to ROOT_PPN)
                csrw(supervisor::SATP, 10),
                // 21: ld DATA_VA -> 0x1111
                ld(5, 1, 0),
                // 22: Hart guest store to leaf_table (PT_VA + offset) remapping DATA_VA -> DATA2_PA!
                sd(13, 14, 0),
                // 23: ld DATA_VA without SFENCE -> PT-page store invalidated TLB -> observes 0x2222!
                ld(5, 1, 0),
            ],
        );

        let leaf_offset = leaf_data - (LEAF_PPN * PAGE);
        let new_pte =
            ((DATA2_PA >> 12) << 10) | flags::R | flags::W | flags::A | flags::D | flags::V;

        h.core.state_mut().regs[1] = DATA_VA;
        h.core.state_mut().regs[2] = DATA2_VA;
        h.core.state_mut().regs[3] = 0;
        h.core.state_mut().regs[4] = 1u64 << 63; // non-canonical VA
        h.core.state_mut().regs[10] = satp_sv39(ROOT_PPN);
        h.core.state_mut().regs[11] = mstatus::SIE;
        h.core.state_mut().regs[12] = satp_sv39(ROOT2_PPN);
        h.core.state_mut().regs[13] = new_pte;
        h.core.state_mut().regs[14] = PT_VA + leaf_offset;
        h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);

        let expected: &[(usize, Option<usize>, Option<u64>)] = &[
            (0, Some(6), Some(0x1111)), // warm PROG + DATA
            (1, Some(3), None),         // warm DATA2
            (2, Some(0), None),         // sfence.vma DATA_VA, x0
            (3, Some(0), None),         // DATA2 still warm!
            (4, Some(3), Some(0x1111)), // DATA_VA missed!
            (5, Some(0), None),         // sfence.vma DATA_VA, x3
            (6, Some(0), None),         // DATA2 still warm!
            (7, Some(3), Some(0x1111)), // DATA_VA missed!
            (8, Some(0), None),         // sfence.vma x0, x3
            (9, Some(6), Some(0x1111)), // all invalidated
            (10, Some(0), None),        // sfence.vma x0, x0
            (11, Some(6), Some(0x1111)),
            (12, Some(0), None), // non-canonical sfence.vma
            (13, Some(0), Some(0x1111)),
            (14, Some(0), None), // csrw satp, same
            (15, Some(6), Some(0x1111)),
            (16, Some(0), None), // csrs sstatus, SIE (non-translation)
            (17, Some(0), Some(0x1111)),
            (18, Some(0), None), // csrw satp, ROOT2_PPN
            (19, Some(6), Some(0x2222)),
            (20, Some(0), None), // csrw satp, ROOT_PPN
            (21, Some(6), Some(0x1111)),
            (22, Some(3), None), // sd to PT_VA (misses PT_VA, writes leaf_table -> flushes!)
            (23, Some(6), Some(0x2222)),
        ];

        for &(step, exp_walks, exp_x5) in expected {
            h.clear_log();
            let outcome = h.core.step_outcome();
            assert!(
                matches!(outcome, StepOutcome::InstructionRetired(_)),
                "step {step} failed: {outcome:?}"
            );
            if let Some(w) = exp_walks {
                assert_eq!(h.walk_reads(), w, "step {step} walk_reads mismatch");
            }
            if let Some(val) = exp_x5 {
                assert_eq!(h.core.state().regs[5], val, "step {step} x5 mismatch");
            }
        }

        // Competing external RAM write (simulating host write_mem / SBA) must invalidate TLB!
        // Re-map DATA_VA back to DATA_PA directly in RAM and re-execute step 23.
        let orig_pte =
            ((DATA_PA >> 12) << 10) | flags::R | flags::W | flags::A | flags::D | flags::V;
        h.gp_write(leaf_data, orig_pte);
        h.core.state_mut().pc = PROG_VA + 23 * 4;
        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.walk_reads(), 6, "competing RAM write must invalidate TLB");
        assert_eq!(h.core.state().regs[5], 0x1111);

        // Confirm warm hit before testing debug_physical_store invalidation.
        h.core.state_mut().pc = PROG_VA + 23 * 4;
        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.walk_reads(), 0);

        // debug_physical_store must invalidate TLB.
        h.core.debug_physical_store(leaf_data, 8, new_pte).unwrap();
        h.core.state_mut().pc = PROG_VA + 23 * 4;
        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(
            h.walk_reads(),
            6,
            "debug_physical_store must invalidate TLB"
        );
        assert_eq!(h.core.state().regs[5], 0x2222);

        // core.reset() must invalidate TLB.
        h.core.reset(PROG_VA, BASE);
        h.core.state_mut().regs[1] = DATA_VA;
        h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);
        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.walk_reads(), 6, "reset must invalidate TLB");
    }

    #[test]
    fn hart_tlb_zero_bypass_on_observe_debug_and_unattached_port() {
        // 1. Observed step (`observe == true`) must NEVER bypass physical walks even when TLB is hot!
        let mut h = Harness::new(true);
        h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
        h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A | flags::D);
        h.gp_write(DATA_PA, 0xABCD);
        h.store_code(PROG_PA, &[ld(5, 1, 0), ld(6, 1, 0), ld(7, 1, 0)]);
        h.core.state_mut().regs[1] = DATA_VA;
        h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);

        // Step 0 (unobserved): populates TLB (6 walk reads).
        h.clear_log();
        assert!(matches!(
            h.core.step_transition(false).outcome,
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.walk_reads(), 6);

        // Step 1 (unobserved): hits TLB (0 walk reads).
        h.clear_log();
        assert!(matches!(
            h.core.step_transition(false).outcome,
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.walk_reads(), 0);
        assert_eq!(h.core.state().regs[6], 0xABCD);

        // Step 2 (OBSERVED): MUST issue all 6 walk reads with zero bypass!
        h.clear_log();
        assert!(matches!(
            h.core.step_transition(true).outcome,
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(
            h.walk_reads(),
            6,
            "observe=true must never bypass page-table walks"
        );
        assert_eq!(h.core.state().regs[7], 0xABCD);

        // 2. Debug Mode program-buffer execution must NEVER bypass physical walks even when
        //    controls are unchanged across repeated executions (Should-Fix #4).
        h.core.set_haltreq(true);
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::DebugHalted { .. }
        ));
        h.core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
        h.core
            .state_mut()
            .csr
            .write(machine::MSTATUS, mstatus::MPRV | (1 << mstatus::MPP_SHIFT))
            .unwrap();
        for attempt in 0..2 {
            h.clear_log();
            assert_eq!(
                h.core.debug_execute(ld(8, 1, 0)),
                DebugExecOutcome::Completed
            );
            assert_eq!(
                h.walk_reads(),
                3,
                "debug_execute attempt {attempt} must never bypass page-table walks"
            );
            assert_eq!(h.core.state().regs[8], 0xABCD);
        }

        // 3. Replacing ports via `set_physical_access` on a warm core must clear the TLB
        //    and force all subsequent translations to walk through the replacement port.
        let mut warmed = Harness::new(true);
        warmed.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
        warmed.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A | flags::D);
        warmed.gp_write(DATA_PA, 0xBEEF);
        warmed.store_code(
            PROG_PA,
            &[ld(5, 1, 0), ld(6, 1, 0), ld(7, 1, 0), ld(8, 1, 0)],
        );
        warmed.core.state_mut().regs[1] = DATA_VA;
        warmed.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);

        // Warm the TLB and prove hit (0 walk reads) before port replacement.
        assert!(matches!(
            warmed.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        warmed.clear_log();
        assert!(matches!(
            warmed.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(
            warmed.walk_reads(),
            0,
            "TLB should be warm before replacement"
        );

        // Replace fetch/data ports with a fresh counting backend via `set_physical_access`.
        let replaced_log = Arc::new(Mutex::new(PortLog::default()));
        let new_fetch: crate::core::SharedPhysicalAccess = Arc::new(Mutex::new(
            ValidatedPhysicalAccess::new(NativeRamBackend::new(warmed.ram.clone(), 0, RAM_SIZE)),
        ));
        let new_data: crate::core::SharedDataAccess =
            Arc::new(Mutex::new(ValidatedPhysicalAccess::new(CountingBackend {
                inner: NativeRamBackend::new(warmed.ram.clone(), 0, RAM_SIZE),
                log: replaced_log.clone(),
                on_mmio_write: Arc::new(Mutex::new(None)),
                on_sc: Arc::new(Mutex::new(None)),
            })));
        warmed.core.set_physical_access(new_fetch, new_data);
        assert!(!warmed.core.software_tlb_enabled());

        let pt_end = ((LEAF2_PPN + 1) * PAGE) - BASE;
        for step in 0..2 {
            replaced_log.lock().unwrap().data_reads.clear();
            assert!(matches!(
                warmed.core.step_outcome(),
                StepOutcome::InstructionRetired(_)
            ));
            let walks = replaced_log
                .lock()
                .unwrap()
                .data_reads
                .iter()
                .filter(|&&addr| addr < pt_end)
                .count();
            assert_eq!(
                walks, 6,
                "replacement port step {step} must issue all 6 physical walk reads"
            );
        }
        assert_eq!(warmed.core.state().regs[7], 0xBEEF);
        assert_eq!(warmed.core.state().regs[8], 0xBEEF);
    }

    #[test]
    fn hart_tlb_failed_sc_and_mmio_store_cannot_hide_competing_pte_write() {
        // Must-Fix #2 regression:
        // (a) A failed `sc.d` at ordinary data RAM does NOT write RAM. If a competing
        //     host PTE write supplies the sole `+1` RAM write-generation increment during
        //     that failed SC, the Hart must NOT advance `ram_write_gen` and must
        //     invalidate the stale TLB entry.
        let mut h = Harness::new(true);
        h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
        let leaf_data = h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A | flags::D);
        h.gp_write(DATA_PA, 0x1111_0001);
        h.gp_write(DATA2_PA, 0x2222_0002);
        h.store_code(
            PROG_PA,
            &[
                ld(5, 1, 0),   // 0: warm TLB with DATA_VA -> DATA_PA
                sc_d(6, 7, 1), // 1: no reservation -> SC fails; hook rewrites leaf_data -> DATA2_PA
                ld(8, 1, 0),   // 2: must miss stale TLB and read DATA2_PA (0x2222_0002)!
            ],
        );
        h.core.state_mut().regs[1] = DATA_VA;
        h.core.state_mut().regs[7] = 0x9999;
        h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);

        // Step 0: populate TLB.
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.core.state().regs[5], 0x1111_0001);

        // Install competing host PTE write triggered during SC (the sole `+1` write_gen bump).
        let ram_clone = h.ram.clone();
        let remapped_pte =
            ((DATA2_PA >> 12) << 10) | flags::R | flags::W | flags::A | flags::D | flags::V;
        *h.on_sc.lock().unwrap() = Some(Box::new(move || {
            ram_clone
                .lock()
                .unwrap()
                .write_dword(leaf_data - BASE, remapped_pte)
                .unwrap();
        }));

        // Step 1: SC fails conditionally (rd = 1), host hook bumped RAM write_gen by +1.
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(
            h.core.state().regs[6],
            1,
            "SC without reservation must fail"
        );

        // Step 2: Next load MUST see the remapped PTE (0x2222_0002), not stale DATA_PA!
        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(
            h.walk_reads(),
            6,
            "competing PTE write during failed SC must invalidate TLB"
        );
        assert_eq!(h.core.state().regs[8], 0x2222_0002);

        // (b) A successful store to MMIO (outside native RAM) does NOT write SimpleMemory.
        //     If a competing host PTE write supplies the sole `+1` generation increment
        //     during that MMIO store, the Hart must NOT advance `ram_write_gen`.
        const MMIO_VA: u64 = 0x6000;
        let mut h = Harness::new(true);
        h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
        let leaf_data = h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A | flags::D);
        h.install_4k(
            MMIO_VA,
            MOCK_MMIO_PA,
            flags::R | flags::W | flags::A | flags::D,
        );
        h.gp_write(DATA_PA, 0x3333_0003);
        h.gp_write(DATA2_PA, 0x4444_0004);
        h.store_code(
            PROG_PA,
            &[
                ld(5, 1, 0), // 0: warm TLB with DATA_VA -> DATA_PA
                sd(7, 2, 0), // 1: MMIO store to MOCK_MMIO_PA; hook rewrites leaf_data -> DATA2_PA
                ld(8, 1, 0), // 2: must miss stale TLB and read DATA2_PA (0x4444_0004)!
            ],
        );
        h.core.state_mut().regs[1] = DATA_VA;
        h.core.state_mut().regs[2] = MMIO_VA;
        h.core.state_mut().regs[7] = 0x55;
        h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);

        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(h.core.state().regs[5], 0x3333_0003);

        let ram_clone = h.ram.clone();
        *h.on_mmio_write.lock().unwrap() = Some(Box::new(move || {
            ram_clone
                .lock()
                .unwrap()
                .write_dword(leaf_data - BASE, remapped_pte)
                .unwrap();
        }));

        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        h.clear_log();
        assert!(matches!(
            h.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(
            h.walk_reads(),
            6,
            "competing PTE write during MMIO store must invalidate TLB"
        );
        assert_eq!(h.core.state().regs[8], 0x4444_0004);
    }
}
