//! Pre-decoded basic-block cache and batched direct-RAM execution fast path.
//!
//! Used exclusively when observation is disabled, no debugger or single-step is
//! active, and execution targets direct native guest RAM. Supports both
//! untranslated (bare / M-mode) and Sv39 paged execution (S-mode, U-mode, and
//! M-mode `MPRV` via the Hart-owned software TLB, dev-plan D3/U3) across
//! RV64I, RV64M, RV64F, RV64D, and compressed Zca/Zcd instructions. Any
//! instruction outside the fast-path subset (TLB miss, A/D update needed,
//! MMIO, CSR, SYSTEM, AMO, FP illegal `mstatus.FS`/rounding traps, traps,
//! misaligned accesses, 4 KiB page-straddling 32-bit fetch at `0xFFE`, or code
//! outside RAM) stops the batch at the exact pre-instruction boundary so the
//! single-step engine handles it with full architectural fidelity (ADR-0001 §1).

use super::ext_exec::{ExtAttempt, HostMemory};
use super::fast_fp::{exec_fp_compute, FpSubOp};
use super::fast_stats::{
    AdmissionRejectReason, BlockBuildOpcodeCategory, CacheInvalidationReason, FastBailoutReason,
    FastPathStats,
};
use super::pmp::pmp_uniform_allowed_span;
use super::translation::{AccessKind, SoftwareTlb, SoftwareTlbKey, TranslationContext};
use super::{CoreState, PrivilegeMode, RiscvCore};
use crate::csr::{mstatus, PmpBank};
use crate::decode::{
    DecodedInstruction, FpFormat, FpOp, Funct3, InstructionDecoder, IntWidth, Opcode,
};
use crate::ext::MatchedExtension;
use crate::fpu::Fpr;
use crate::isa::rv64c::{CompressedDecoder, ZcaProfile};
use crate::isa::rv64i::{
    eval_add, eval_addw, eval_and, eval_auipc, eval_branch_cond, eval_lui, eval_or, eval_sll,
    eval_sllw, eval_slt, eval_sltu, eval_sra, eval_sraw, eval_srl, eval_srlw, eval_sub, eval_subw,
    eval_xor,
};
use crate::isa::rv64m::{
    eval_div, eval_divu, eval_divuw, eval_divw, eval_mul, eval_mulh, eval_mulhsu, eval_mulhu,
    eval_mulw, eval_rem, eval_remu, eval_remuw, eval_remw,
};
use crate::isa::IsaProfile;
use crate::physical::PhysicalAccessKind;

/// Number of slots in the direct-mapped physical-address basic-block cache
/// (4096 slots, power of two).
const CACHE_BITS: usize = 12;
const CACHE_SIZE: usize = 1 << CACHE_BITS;
const CACHE_MASK: usize = CACHE_SIZE - 1;

/// Maximum number of pre-decoded instructions per cached basic block.
const MAX_BLOCK_OPS: usize = 16;

/// Sentinel tag for an empty cache slot.
const EMPTY_TAG: u64 = u64::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum FastOpKind {
    // RV64I R-type
    Add,
    Sub,
    Sll,
    Slt,
    Sltu,
    Xor,
    Srl,
    Sra,
    Or,
    And,
    Addw,
    Subw,
    Sllw,
    Srlw,
    Sraw,
    // RV64M
    Mul,
    Mulh,
    Mulhsu,
    Mulhu,
    Div,
    Divu,
    Rem,
    Remu,
    Mulw,
    Divw,
    Divuw,
    Remw,
    Remuw,
    // RV64I I-type ALU
    Addi,
    Slti,
    Sltiu,
    Xori,
    Ori,
    Andi,
    Slli,
    Srli,
    Srai,
    Addiw,
    Slliw,
    Srliw,
    Sraiw,
    // Upper immediate
    Lui,
    Auipc,
    // Loads
    Lb,
    Lh,
    Lw,
    Ld,
    Lbu,
    Lhu,
    Lwu,
    // Stores
    Sb,
    Sh,
    Sw,
    Sd,
    // Control flow (always block terminators)
    Beq,
    Bne,
    Blt,
    Bge,
    Bltu,
    Bgeu,
    Jal,
    Jalr,
    // Scalar floating-point loads/stores (RV64F/D + compressed Zcd)
    Flw,
    Fld,
    Fsw,
    Fsd,
    // Scalar floating-point compute / convert / compare / classify / GPR move
    // (dispatched out-of-line via `FpSubOp` stored in `FastOp.imm`)
    FpCompute,
    // Phase 2 ratified extension lowered scalar ops:
    // `op.rm < 128` -> `FastScalarRrOp`, `op.rm >= 128` -> `FastScalarImmOp` (imm in `op.imm`).
    ExtScalar,
    // In-batch ratified non-memory register extension call via the single authoritative
    // `ExtensionHost` (`HostMemory::Denied`). Always a block terminator.
    ExtCall,
}

impl FastOpKind {
    #[inline]
    const fn is_terminator(self) -> bool {
        matches!(
            self,
            Self::Beq
                | Self::Bne
                | Self::Blt
                | Self::Bge
                | Self::Bltu
                | Self::Bgeu
                | Self::Jal
                | Self::Jalr
                | Self::ExtCall
        )
    }
}

#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub(super) struct FastOp {
    pub(super) imm: i32,
    kind: FastOpKind,
    pub(super) rd: u8,
    pub(super) rs1: u8,
    pub(super) rs2: u8,
    len: u8,
    pc_offset: u8,
    pub(super) rs3: u8,
    pub(super) rm: u8,
}

const _: () = assert!(std::mem::size_of::<FastOp>() == 12);

impl FastOp {
    const NOP: Self = Self {
        imm: 0,
        kind: FastOpKind::Addi,
        rd: 0,
        rs1: 0,
        rs2: 0,
        len: 4,
        pc_offset: 0,
        rs3: 0,
        rm: 0,
    };
}

#[derive(Debug, Clone, Copy)]
struct FastBlock {
    /// Physical address of the first instruction in this basic block.
    tag_pa: u64,
    /// Cache invalidation epoch in which this slot was populated (`0` = empty).
    epoch: u32,
    len: u8,
    ops: [FastOp; MAX_BLOCK_OPS],
}

impl FastBlock {
    const EMPTY: Self = Self {
        tag_pa: EMPTY_TAG,
        epoch: 0,
        len: 0,
        ops: [FastOp::NOP; MAX_BLOCK_OPS],
    };
}

/// Borrowed native RAM slice and metadata for one batched fast-path call.
pub(crate) struct FastRamSlice<'a> {
    pub(crate) bytes: &'a mut [u8],
    pub(crate) base: u64,
    pub(crate) write_gen: u64,
    pub(crate) tohost_offset: Option<u64>,
    pub(crate) track_writes: bool,
}

/// Outcome of one batched fast-path execution slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FastBatchOutcome {
    /// Number of guest instructions retired by the batch.
    pub(crate) executed: u64,
    /// True when the last retired instruction stored to the RAM `tohost` span.
    pub(crate) hit_tohost: bool,
    /// True when any store inside the batch modified RAM.
    pub(crate) wrote_ram: bool,
    /// True when the batch ran under a synced software TLB and checked every
    /// RAM store against tracked page-table pages without hitting any, so the
    /// caller may safely advance the TLB's tracked RAM write generation across
    /// `SimpleMemory::with_fast_slice`'s commit bump.
    pub(crate) preserve_tlb_write_gen: bool,
}

impl FastBatchOutcome {
    pub(crate) const ZERO: Self = Self {
        executed: 0,
        hit_tohost: false,
        wrote_ram: false,
        preserve_tlb_write_gen: false,
    };
}

/// Direct-mapped physical-address cache of pre-decoded basic blocks (4096
/// slots) backed by a 4 KiB code-page bitmap.
pub(crate) struct FastBlockCache {
    blocks: Box<[FastBlock; CACHE_SIZE]>,
    /// Bitset of 4 KiB RAM storage-offset page indices containing at least one
    /// cached block.
    cached_pages: Vec<u64>,
    /// Current live invalidation epoch (`>= 1`). Bumping `epoch` invalidates
    /// all 4096 block slots in O(1) without striding across the 852 KiB block
    /// array (`cached_pages` is cleared separately).
    epoch: u32,
    ram_base: u64,
    ram_size: usize,
    ram_write_gen: u64,
    synced_dirty_seq: u64,
    synced_bulk_gen: u64,
    pub(super) smp_mode: bool,
    pmp_epoch: u64,
    isa: IsaProfile,
    /// Latches true once an FP instruction is encountered with `mstatus.FS != Off`,
    /// routing subsequent batches directly into the FP-capable executor while keeping
    /// pure-integer workloads (even with `FS != Off`) on the spill-free integer loop.
    fp_hint: bool,
    /// Set for one immediate retry when a cold batch started on an FP op (`executed == 0`)
    /// so the caller transitions straight into the FP-capable loop on that same call.
    fp_retry: bool,
}

impl FastBlockCache {
    pub(crate) fn new(isa: IsaProfile, ram_base: u64, ram_size: usize, ram_write_gen: u64) -> Self {
        let num_pages = ram_size.div_ceil(4096);
        let words = num_pages.div_ceil(64);
        let blocks: Box<[FastBlock; CACHE_SIZE]> = vec![FastBlock::EMPTY; CACHE_SIZE]
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!("CACHE_SIZE matches allocation"));
        Self {
            blocks,
            cached_pages: vec![0u64; words],
            epoch: 1,
            ram_base,
            ram_size,
            ram_write_gen,
            synced_dirty_seq: 0,
            synced_bulk_gen: 0,
            smp_mode: false,
            pmp_epoch: 0,
            isa,
            fp_hint: false,
            fp_retry: false,
        }
    }

    /// Maps a physical instruction address to its slot index.
    ///
    /// XOR-folds `pa >> 1` (bits `12..1`, including RVC bit 1, all 1024 word
    /// offsets within a 4 KiB page, and page bit 0) with `pa >> (CACHE_BITS + 1)`
    /// (upper page bits starting at page bit 1). This uses all 4096 slots even
    /// for 4-byte-aligned code and avoids stride aliasing across multi-page
    /// footprints in just two parallel shifts and an XOR.
    #[inline(always)]
    fn slot_index(pa: u64) -> usize {
        (((pa >> 1) ^ (pa >> (CACHE_BITS + 1))) as usize) & CACHE_MASK
    }

    #[inline(always)]
    fn slot_matches(&self, idx: usize, pa: u64) -> bool {
        let block = &self.blocks[idx];
        block.epoch == self.epoch && block.tag_pa == pa
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn has_cached_block(&self, pa: u64) -> bool {
        self.slot_matches(Self::slot_index(pa), pa)
    }

    #[inline]
    pub(crate) fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.epoch = 1;
            for block in self.blocks.iter_mut() {
                block.epoch = 0;
            }
        }
        self.cached_pages.fill(0);
        self.fp_hint = false;
        self.fp_retry = false;
    }

    #[inline]
    fn span_overlaps_cached_page(&self, paddr: u64, width: u64) -> bool {
        if width == 0 {
            return false;
        }
        let Some(first_off) = paddr.checked_sub(self.ram_base) else {
            return false;
        };
        let Some(last_off) = first_off.checked_add(width - 1) else {
            return true;
        };
        let first_page = (first_off >> 12) as usize;
        let last_page = (last_off >> 12) as usize;
        (first_page..=last_page).any(|page| self.page_is_cached(page))
    }

    /// Invalidates cached blocks on the storage 4 KiB page(s) overlapped by
    /// `paddr..paddr + width` without flushing unrelated cached code pages.
    fn invalidate_overlapping_cached_pages(&mut self, paddr: u64, width: u64) {
        if width == 0 {
            return;
        }
        let Some(first_off) = paddr.checked_sub(self.ram_base) else {
            return;
        };
        let Some(last_off) = first_off.checked_add(width - 1) else {
            self.invalidate();
            return;
        };
        let first_page = (first_off >> 12) as usize;
        let last_page = (last_off >> 12) as usize;
        if last_page.saturating_sub(first_page) >= 4 || (self.ram_base & 1) != 0 {
            self.invalidate();
            return;
        }
        for page_idx in first_page..=last_page {
            if !self.page_is_cached(page_idx) {
                continue;
            }
            let word = page_idx >> 6;
            if let Some(slot) = self.cached_pages.get_mut(word) {
                *slot &= !(1u64 << (page_idx & 63));
            }
            let Some(page_start) = self.ram_base.checked_add((page_idx as u64) << 12) else {
                self.invalidate();
                return;
            };
            let page_last = page_start.saturating_add(4095);
            for off in (0..4096u64).step_by(2) {
                let Some(pa) = page_start.checked_add(off) else {
                    break;
                };
                let idx = Self::slot_index(pa);
                let block = &mut self.blocks[idx];
                if block.epoch == self.epoch
                    && block.tag_pa >= page_start
                    && block.tag_pa <= page_last
                {
                    block.epoch = 0;
                }
            }
        }
    }

    /// Accounts for one Hart-originated slow-path RAM store (e.g. AMO, SC, or
    /// TLB-miss store) that bumped `SimpleMemory::write_generation` from
    /// `pre_gen` to `post_gen`. Invalidates only overlapping cached code pages
    /// (or all blocks if `post_gen` jumped unexpectedly due to a concurrent
    /// external writer); otherwise advances `ram_write_gen` so the next fast
    /// batch preserves all cached basic blocks.
    pub(crate) fn note_hart_ram_write(
        &mut self,
        paddr: u64,
        width: u64,
        pre_gen: u64,
        post_gen: u64,
    ) -> Option<CacheInvalidationReason> {
        if post_gen == pre_gen {
            return None;
        }
        let expected = pre_gen == self.ram_write_gen && post_gen == pre_gen.wrapping_add(1);
        let reason = if !expected {
            self.invalidate();
            Some(CacheInvalidationReason::Full)
        } else if self.span_overlaps_cached_page(paddr, width) {
            self.invalidate_overlapping_cached_pages(paddr, width);
            Some(CacheInvalidationReason::PageScoped)
        } else {
            None
        };
        self.ram_write_gen = post_gen;
        reason
    }

    /// Accounts for one Hart-originated multi-write RAM store (`cbo.zero` or a
    /// page-straddling misaligned scalar store) that issued `writes` physical
    /// writes touching `first_pa..first_pa + first_len` and optionally
    /// `second_span`.
    pub(crate) fn note_hart_multi_ram_write(
        &mut self,
        first_pa: u64,
        first_len: usize,
        second_span: Option<(u64, usize)>,
        writes: u64,
        pre_gen: u64,
        post_gen: u64,
    ) -> Option<CacheInvalidationReason> {
        if post_gen == pre_gen {
            return None;
        }
        let expected = pre_gen == self.ram_write_gen && post_gen == pre_gen.wrapping_add(writes);
        let reason = if !expected {
            self.invalidate();
            Some(CacheInvalidationReason::Full)
        } else {
            let mut hit = false;
            if self.span_overlaps_cached_page(first_pa, first_len as u64) {
                self.invalidate_overlapping_cached_pages(first_pa, first_len as u64);
                hit = true;
            }
            if let Some((pa, len)) = second_span {
                if self.span_overlaps_cached_page(pa, len as u64) {
                    self.invalidate_overlapping_cached_pages(pa, len as u64);
                    hit = true;
                }
            }
            hit.then_some(CacheInvalidationReason::PageScoped)
        };
        self.ram_write_gen = post_gen;
        reason
    }

    /// Accounts for a batch of Hart-originated committed RAM stores whose
    /// `(paddr, len)` spans issued `spans.len() as u64` physical writes bumping
    /// `SimpleMemory::write_generation` from `pre_gen` to `post_gen`.
    pub(crate) fn note_hart_ram_write_spans(
        &mut self,
        spans: &[(u64, usize)],
        pre_gen: u64,
        post_gen: u64,
    ) -> Option<CacheInvalidationReason> {
        if post_gen == pre_gen {
            return None;
        }
        let writes = spans.len() as u64;
        let expected = pre_gen == self.ram_write_gen
            && post_gen == pre_gen.wrapping_add(writes)
            && spans.iter().all(|&(_, len)| len > 0);
        let reason = if !expected {
            self.invalidate();
            Some(CacheInvalidationReason::Full)
        } else {
            let mut hit = false;
            for &(paddr, len) in spans {
                if self.span_overlaps_cached_page(paddr, len as u64) {
                    self.invalidate_overlapping_cached_pages(paddr, len as u64);
                    hit = true;
                }
            }
            hit.then_some(CacheInvalidationReason::PageScoped)
        };
        self.ram_write_gen = post_gen;
        reason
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

    /// Invalidates cached blocks on one 4 KiB storage page if present.
    fn invalidate_storage_page(&mut self, page_idx: usize) -> bool {
        if !self.page_is_cached(page_idx) {
            return false;
        }
        if (self.ram_base & 1) != 0 {
            self.invalidate();
            return true;
        }
        let word = page_idx >> 6;
        if let Some(slot) = self.cached_pages.get_mut(word) {
            *slot &= !(1u64 << (page_idx & 63));
        }
        let Some(page_start) = self.ram_base.checked_add((page_idx as u64) << 12) else {
            self.invalidate();
            return true;
        };
        let page_last = page_start.saturating_add(4095);
        for off in (0..4096u64).step_by(2) {
            let Some(pa) = page_start.checked_add(off) else {
                break;
            };
            let idx = Self::slot_index(pa);
            let block = &mut self.blocks[idx];
            if block.epoch == self.epoch && block.tag_pa >= page_start && block.tag_pa <= page_last
            {
                block.epoch = 0;
            }
        }
        true
    }

    /// Incrementally synchronizes cached code pages against `SimpleMemory`'s
    /// circular [`crate::memory::DirtyPageLog`] (ADR-0006 §4.3.3).
    pub(crate) fn sync_with_dirty_log(
        &mut self,
        sync: crate::memory::DirtyLogSync<'_>,
    ) -> Option<CacheInvalidationReason> {
        use crate::memory::{DirtyLogSync, DIRTY_LOG_SLOTS};
        match sync {
            DirtyLogSync::Clean => None,
            DirtyLogSync::FullInvalidate { new_cursor } => {
                self.invalidate();
                self.set_dirty_cursor(new_cursor);
                Some(CacheInvalidationReason::Full)
            }
            DirtyLogSync::Pages {
                new_cursor,
                ring,
                start_seq,
                end_seq,
            } => {
                let mut invalidated_any = false;
                for seq in start_seq..end_seq {
                    let page_idx = ring[(seq as usize) & (DIRTY_LOG_SLOTS - 1)] as usize;
                    if self.invalidate_storage_page(page_idx) {
                        invalidated_any = true;
                    }
                }
                self.set_dirty_cursor(new_cursor);
                invalidated_any.then_some(CacheInvalidationReason::PageScoped)
            }
        }
    }

    #[inline]
    fn ensure_valid(
        &mut self,
        isa: IsaProfile,
        ram_base: u64,
        ram_size: usize,
        write_gen: u64,
        pmp_epoch: u64,
    ) {
        if self.isa != isa || self.ram_base != ram_base || self.ram_size != ram_size {
            self.isa = isa;
            self.ram_base = ram_base;
            self.ram_size = ram_size;
            let num_pages = ram_size.div_ceil(4096);
            let words = num_pages.div_ceil(64);
            self.cached_pages.resize(words, 0);
            self.invalidate();
            self.ram_write_gen = write_gen;
            self.pmp_epoch = pmp_epoch;
        } else if self.ram_write_gen != write_gen || self.pmp_epoch != pmp_epoch {
            self.invalidate();
            self.ram_write_gen = write_gen;
            self.pmp_epoch = pmp_epoch;
        }
    }

    #[inline]
    fn mark_page_cached(&mut self, page_idx: usize) {
        let word = page_idx >> 6;
        if let Some(slot) = self.cached_pages.get_mut(word) {
            *slot |= 1u64 << (page_idx & 63);
        }
    }

    #[inline]
    fn page_is_cached(&self, page_idx: usize) -> bool {
        let word = page_idx >> 6;
        self.cached_pages
            .get(word)
            .is_some_and(|&bits| (bits & (1u64 << (page_idx & 63))) != 0)
    }

    /// Decode up to `MAX_BLOCK_OPS` sequential instructions strictly inside one
    /// 4 KiB architectural physical page (and one 4 KiB RAM storage page)
    /// starting at physical address `start_pa`. Stops before any 32-bit
    /// instruction straddling a 4 KiB boundary (`offset == 0xFFE`) so single-step
    /// translates both parcels independently. Returns `true` if at least one
    /// fast-path op was cached at `slot_idx`.
    /// Attempts to encode an unclaimed extension instruction into a `FastOp`
    /// (`ExtScalar` for optional scalar lowering, or `ExtCall` terminator for
    /// ratified non-memory `RegisterCsrData` `AtomicInstruction` ops).
    #[cold]
    #[inline(never)]
    fn try_build_ext_op(
        &mut self,
        extensions: Option<&crate::ext::ExtensionRegistry>,
        raw_bits: u32,
        instr_len: u8,
        pc_offset: u8,
    ) -> Option<FastOp> {
        let reg = extensions?;
        let matched = reg.lookup_instruction(raw_bits, instr_len)?;
        if self.smp_mode && reg.yields_smp_slice_matched(matched, raw_bits) {
            return None;
        }
        if let Some(lowered) = reg.lower_fast_matched(matched, raw_bits) {
            let (rd, rs1, rs2, rm, imm) = lowered.into_compact_parts();
            return Some(FastOp {
                imm,
                kind: FastOpKind::ExtScalar,
                rd,
                rs1,
                rs2,
                len: instr_len,
                pc_offset,
                rs3: 0,
                rm,
            });
        }
        if !reg.can_admit_ext_call(matched) {
            return None;
        }
        let ext_index = u16::try_from(matched.ext_index).ok()?;
        if matched.claim_index > 0x00FF_FFFF {
            return None;
        }
        let [rd, rs1] = ext_index.to_le_bytes();
        let [rs2, rs3, rm, _] = (matched.claim_index as u32).to_le_bytes();
        Some(FastOp {
            imm: raw_bits as i32,
            kind: FastOpKind::ExtCall,
            rd,
            rs1,
            rs2,
            len: instr_len,
            pc_offset,
            rs3,
            rm,
        })
    }

    #[cfg(test)]
    #[inline(never)]
    fn build_block(
        &mut self,
        slot_idx: usize,
        start_pa: u64,
        ram: &[u8],
        decoder: &InstructionDecoder,
        extensions: Option<&crate::ext::ExtensionRegistry>,
        is_illegal: impl Fn(&DecodedInstruction) -> bool,
    ) -> bool {
        self.build_block_inner::<false>(
            slot_idx, start_pa, ram, decoder, extensions, is_illegal, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn build_block_inner<const DIAG: bool>(
        &mut self,
        slot_idx: usize,
        start_pa: u64,
        ram: &[u8],
        decoder: &InstructionDecoder,
        extensions: Option<&crate::ext::ExtensionRegistry>,
        is_illegal: impl Fn(&DecodedInstruction) -> bool,
        stats: Option<&mut FastPathStats>,
    ) -> bool {
        let mut stats = if DIAG { stats } else { None };
        let Some(start_off) = start_pa.checked_sub(self.ram_base) else {
            if let Some(s) = stats.as_deref_mut() {
                s.record_bailout(FastBailoutReason::BlockBuildOutOfRam);
            }
            return false;
        };
        let eff_len = (u64::MAX - self.ram_base)
            .checked_add(1)
            .map_or(ram.len(), |max_span| {
                max_span.min(ram.len() as u64) as usize
            });
        let fetch_align_mask = (self.isa.ialign_bytes() - 1) as usize;
        if start_off >= eff_len as u64 {
            if let Some(s) = stats.as_deref_mut() {
                s.record_bailout(FastBailoutReason::BlockBuildOutOfRam);
            }
            return false;
        }
        if (start_pa as usize & fetch_align_mask) != 0
            || (start_off as usize & fetch_align_mask) != 0
        {
            if let Some(s) = stats.as_deref_mut() {
                s.record_bailout(FastBailoutReason::BlockBuildAlignOrOther);
            }
            return false;
        }
        let allows_compressed = self.isa.allows_compressed();
        let rva23_scalar = self.isa.has_rva23_scalar();
        let compressed_decoder = if self.isa.has_zcd() {
            CompressedDecoder::with_profile(ZcaProfile::Zcd)
        } else {
            CompressedDecoder::new()
        };

        let start_pa_page_off = (start_pa & 0xFFF) as usize;
        let start_off_page = start_off >> 12;
        let start_off_page_off = (start_off & 0xFFF) as usize;
        let mut ops = [FastOp::NOP; MAX_BLOCK_OPS];
        let mut count = 0usize;
        let mut byte_off = 0usize;
        let mut fail_reason: Option<FastBailoutReason> = None;
        let mut fail_cat: Option<BlockBuildOpcodeCategory> = None;

        while count < MAX_BLOCK_OPS {
            let cur_off = start_off as usize + byte_off;
            // Stay strictly within one architectural 4 KiB page, one storage
            // 4 KiB page (for `cached_pages`), and within non-wrapping RAM.
            if start_pa_page_off + byte_off + 2 > 4096
                || start_off_page_off + byte_off + 2 > 4096
                || cur_off + 2 > eff_len
            {
                if DIAG && count == 0 {
                    fail_reason = Some(if cur_off + 2 > eff_len {
                        FastBailoutReason::BlockBuildOutOfRam
                    } else {
                        FastBailoutReason::BlockBuildStraddle4k
                    });
                }
                break;
            }
            let parcel = u16::from_le_bytes([ram[cur_off], ram[cur_off + 1]]);
            let (op, instr_len) = if allows_compressed && (parcel & 0b11 != 0b11) {
                match compressed_decoder.decode_16bit(parcel) {
                    Ok(decoded) if !is_illegal(&decoded) => {
                        let Some(op) = lower_decoded(&decoded, 2, byte_off as u8) else {
                            if DIAG && count == 0 {
                                fail_reason = Some(FastBailoutReason::BlockBuildNonFastOpcode);
                                fail_cat = Some(classify_decoded_opcode(&decoded));
                            }
                            break;
                        };
                        (op, 2u8)
                    }
                    _ => {
                        let Some(op) =
                            self.try_build_ext_op(extensions, u32::from(parcel), 2, byte_off as u8)
                        else {
                            if DIAG && count == 0 {
                                fail_reason = Some(FastBailoutReason::BlockBuildNonFastOpcode);
                                fail_cat = Some(classify_non_decoded_opcode(
                                    extensions,
                                    u32::from(parcel),
                                    2,
                                ));
                            }
                            break;
                        };
                        (op, 2u8)
                    }
                }
            } else {
                // Keep 32-bit instructions strictly inside the same 4 KiB page
                // so any instruction at offset `0xFFE` translates both parcels
                // independently in single-step.
                if start_pa_page_off + byte_off + 4 > 4096
                    || start_off_page_off + byte_off + 4 > 4096
                    || cur_off + 4 > eff_len
                {
                    if DIAG && count == 0 {
                        fail_reason = Some(if cur_off + 4 > eff_len {
                            FastBailoutReason::BlockBuildOutOfRam
                        } else {
                            FastBailoutReason::BlockBuildStraddle4k
                        });
                    }
                    break;
                }
                let word = u32::from_le_bytes([
                    ram[cur_off],
                    ram[cur_off + 1],
                    ram[cur_off + 2],
                    ram[cur_off + 3],
                ]);
                match decoder.decode_with_rva23(word, rva23_scalar) {
                    Ok(decoded) if !is_illegal(&decoded) => {
                        if self.smp_mode && word == 0x0100_000F {
                            if DIAG && count == 0 {
                                fail_reason = Some(FastBailoutReason::BlockBuildNonFastOpcode);
                                fail_cat = Some(classify_decoded_opcode(&decoded));
                            }
                            break;
                        }
                        let Some(op) = lower_decoded(&decoded, 4, byte_off as u8) else {
                            if DIAG && count == 0 {
                                fail_reason = Some(FastBailoutReason::BlockBuildNonFastOpcode);
                                fail_cat = Some(classify_decoded_opcode(&decoded));
                            }
                            break;
                        };
                        (op, 4u8)
                    }
                    _ => {
                        let Some(op) = self.try_build_ext_op(extensions, word, 4, byte_off as u8)
                        else {
                            if DIAG && count == 0 {
                                fail_reason = Some(FastBailoutReason::BlockBuildNonFastOpcode);
                                fail_cat = Some(classify_non_decoded_opcode(extensions, word, 4));
                            }
                            break;
                        };
                        (op, 4u8)
                    }
                }
            };
            if matches!(
                op.kind,
                FastOpKind::Flw
                    | FastOpKind::Fld
                    | FastOpKind::Fsw
                    | FastOpKind::Fsd
                    | FastOpKind::FpCompute
            ) {
                self.fp_hint = true;
            }
            ops[count] = op;
            count += 1;
            byte_off += instr_len as usize;
            if op.kind.is_terminator() {
                break;
            }
        }

        if count == 0 {
            if let Some(s) = stats.as_deref_mut() {
                s.record_bailout(fail_reason.unwrap_or(FastBailoutReason::BlockBuildAlignOrOther));
                if let Some(cat) = fail_cat {
                    s.record_block_build_opcode_category(cat);
                }
            }
            return false;
        }
        if let Some(s) = stats {
            s.fast_blocks_built += 1;
            s.fast_ops_built += count as u64;
        }

        self.blocks[slot_idx] = FastBlock {
            tag_pa: start_pa,
            epoch: self.epoch,
            len: count as u8,
            ops,
        };
        self.mark_page_cached(start_off_page as usize);
        true
    }
}

/// Lower a validated `DecodedInstruction` into a compact `FastOp`.
/// Returns `None` for opcodes that stay on the exact single-step path.
fn lower_decoded(instr: &DecodedInstruction, len: u8, pc_offset: u8) -> Option<FastOp> {
    let rd = instr.rd.unwrap_or(0);
    let rs1 = instr.rs1.unwrap_or(0);
    let rs2 = instr.rs2.unwrap_or(0);
    let mut rs3 = 0u8;
    let mut rm = 0u8;

    let (kind, imm) = match instr.opcode {
        Opcode::Lui => (FastOpKind::Lui, instr.imm? as i32),
        Opcode::Auipc => (FastOpKind::Auipc, instr.imm? as i32),
        Opcode::Jal => {
            let raw_imm = instr.imm?;
            let sext = (raw_imm as i32) << 11 >> 11;
            (FastOpKind::Jal, sext)
        }
        Opcode::Jalr => {
            let raw_imm = instr.imm?;
            let sext = (raw_imm as i32) << 20 >> 20;
            (FastOpKind::Jalr, sext)
        }
        Opcode::Branch => {
            let raw_imm = instr.imm?;
            let sext = (raw_imm as i32) << 19 >> 19;
            let kind = match instr.funct3? as u8 {
                0b000 => FastOpKind::Beq,
                0b001 => FastOpKind::Bne,
                0b100 => FastOpKind::Blt,
                0b101 => FastOpKind::Bge,
                0b110 => FastOpKind::Bltu,
                0b111 => FastOpKind::Bgeu,
                _ => return None,
            };
            (kind, sext)
        }
        Opcode::Load => {
            let raw_imm = instr.imm?;
            let sext = (raw_imm as i32) << 20 >> 20;
            let kind = match instr.funct3? as u8 {
                0b000 => FastOpKind::Lb,
                0b001 => FastOpKind::Lh,
                0b010 => FastOpKind::Lw,
                0b011 => FastOpKind::Ld,
                0b100 => FastOpKind::Lbu,
                0b101 => FastOpKind::Lhu,
                0b110 => FastOpKind::Lwu,
                _ => return None,
            };
            (kind, sext)
        }
        Opcode::Store => {
            let raw_imm = instr.imm?;
            let sext = (raw_imm as i32) << 20 >> 20;
            let kind = match instr.funct3? as u8 {
                0b000 => FastOpKind::Sb,
                0b001 => FastOpKind::Sh,
                0b010 => FastOpKind::Sw,
                0b011 => FastOpKind::Sd,
                _ => return None,
            };
            (kind, sext)
        }
        Opcode::OpImm => {
            let raw_imm = instr.imm?;
            let sext = (raw_imm as i32) << 20 >> 20;
            let f3 = instr.funct3?;
            match f3 {
                Funct3::AddSub => (FastOpKind::Addi, sext),
                Funct3::Slt => (FastOpKind::Slti, sext),
                Funct3::Sltu => (FastOpKind::Sltiu, sext),
                Funct3::Xor => (FastOpKind::Xori, sext),
                Funct3::Or => (FastOpKind::Ori, sext),
                Funct3::And => (FastOpKind::Andi, sext),
                Funct3::Sll => (FastOpKind::Slli, (raw_imm & 0x3f) as i32),
                Funct3::SrlSra => {
                    let is_arith = instr.funct7.unwrap_or(0) & 0x20 != 0;
                    let kind = if is_arith {
                        FastOpKind::Srai
                    } else {
                        FastOpKind::Srli
                    };
                    (kind, (raw_imm & 0x3f) as i32)
                }
            }
        }
        Opcode::OpImm32 => {
            let raw_imm = instr.imm?;
            let sext = (raw_imm as i32) << 20 >> 20;
            let f3 = instr.funct3?;
            match f3 {
                Funct3::AddSub => (FastOpKind::Addiw, sext),
                Funct3::Sll => (FastOpKind::Slliw, (raw_imm & 0x1f) as i32),
                Funct3::SrlSra => {
                    let is_arith = instr.funct7.unwrap_or(0) & 0x20 != 0;
                    let kind = if is_arith {
                        FastOpKind::Sraiw
                    } else {
                        FastOpKind::Srliw
                    };
                    (kind, (raw_imm & 0x1f) as i32)
                }
                _ => return None,
            }
        }
        Opcode::Op => {
            let f3 = instr.funct3? as u8;
            let f7 = instr.funct7?;
            let kind = if f7 == 0b000_0001 {
                match f3 {
                    0b000 => FastOpKind::Mul,
                    0b001 => FastOpKind::Mulh,
                    0b010 => FastOpKind::Mulhsu,
                    0b011 => FastOpKind::Mulhu,
                    0b100 => FastOpKind::Div,
                    0b101 => FastOpKind::Divu,
                    0b110 => FastOpKind::Rem,
                    0b111 => FastOpKind::Remu,
                    _ => return None,
                }
            } else {
                match (f3, f7) {
                    (0b000, 0x00) => FastOpKind::Add,
                    (0b000, 0x20) => FastOpKind::Sub,
                    (0b001, 0x00) => FastOpKind::Sll,
                    (0b010, 0x00) => FastOpKind::Slt,
                    (0b011, 0x00) => FastOpKind::Sltu,
                    (0b100, 0x00) => FastOpKind::Xor,
                    (0b101, 0x00) => FastOpKind::Srl,
                    (0b101, 0x20) => FastOpKind::Sra,
                    (0b110, 0x00) => FastOpKind::Or,
                    (0b111, 0x00) => FastOpKind::And,
                    _ => return None,
                }
            };
            (kind, 0)
        }
        Opcode::Op32 => {
            let f3 = instr.funct3? as u8;
            let f7 = instr.funct7?;
            let kind = if f7 == 0b000_0001 {
                match f3 {
                    0b000 => FastOpKind::Mulw,
                    0b100 => FastOpKind::Divw,
                    0b101 => FastOpKind::Divuw,
                    0b110 => FastOpKind::Remw,
                    0b111 => FastOpKind::Remuw,
                    _ => return None,
                }
            } else {
                match (f3, f7) {
                    (0b000, 0x00) => FastOpKind::Addw,
                    (0b000, 0x20) => FastOpKind::Subw,
                    (0b001, 0x00) => FastOpKind::Sllw,
                    (0b101, 0x00) => FastOpKind::Srlw,
                    (0b101, 0x20) => FastOpKind::Sraw,
                    _ => return None,
                }
            };
            (kind, 0)
        }
        Opcode::LoadFp => {
            let fp = instr.fp.as_ref()?;
            let raw_imm = instr.imm?;
            let sext = (raw_imm as i32) << 20 >> 20;
            let kind = match fp.fmt {
                FpFormat::Single => FastOpKind::Flw,
                FpFormat::Double => FastOpKind::Fld,
                FpFormat::Half => return None,
            };
            (kind, sext)
        }
        Opcode::StoreFp => {
            let fp = instr.fp.as_ref()?;
            let raw_imm = instr.imm?;
            let sext = (raw_imm as i32) << 20 >> 20;
            let kind = match fp.fmt {
                FpFormat::Single => FastOpKind::Fsw,
                FpFormat::Double => FastOpKind::Fsd,
                FpFormat::Half => return None,
            };
            (kind, sext)
        }
        Opcode::Madd | Opcode::Msub | Opcode::Nmsub | Opcode::Nmadd | Opcode::OpFp => {
            let fp = instr.fp.as_ref()?;
            if fp.op.requires_rounding() {
                let raw_rm = fp.rm?;
                // Statically reserved rounding modes (5, 6) stay on single-step
                // so they raise IllegalInstruction without caching.
                if raw_rm == 5 || raw_rm == 6 {
                    return None;
                }
                rm = raw_rm;
            }
            rs3 = instr.rs3.unwrap_or(0);
            let sub = match (fp.op, fp.fmt) {
                (FpOp::Add, FpFormat::Single) => FpSubOp::FaddS,
                (FpOp::Sub, FpFormat::Single) => FpSubOp::FsubS,
                (FpOp::Mul, FpFormat::Single) => FpSubOp::FmulS,
                (FpOp::Div, FpFormat::Single) => FpSubOp::FdivS,
                (FpOp::Sqrt, FpFormat::Single) => FpSubOp::FsqrtS,
                (FpOp::Add, FpFormat::Double) => FpSubOp::FaddD,
                (FpOp::Sub, FpFormat::Double) => FpSubOp::FsubD,
                (FpOp::Mul, FpFormat::Double) => FpSubOp::FmulD,
                (FpOp::Div, FpFormat::Double) => FpSubOp::FdivD,
                (FpOp::Sqrt, FpFormat::Double) => FpSubOp::FsqrtD,
                (FpOp::Madd, FpFormat::Single) => FpSubOp::FmaddS,
                (FpOp::Msub, FpFormat::Single) => FpSubOp::FmsubS,
                (FpOp::Nmsub, FpFormat::Single) => FpSubOp::FnmsubS,
                (FpOp::Nmadd, FpFormat::Single) => FpSubOp::FnmaddS,
                (FpOp::Madd, FpFormat::Double) => FpSubOp::FmaddD,
                (FpOp::Msub, FpFormat::Double) => FpSubOp::FmsubD,
                (FpOp::Nmsub, FpFormat::Double) => FpSubOp::FnmsubD,
                (FpOp::Nmadd, FpFormat::Double) => FpSubOp::FnmaddD,
                (FpOp::Sgnj, FpFormat::Single) => FpSubOp::FsgnjS,
                (FpOp::Sgnjn, FpFormat::Single) => FpSubOp::FsgnjnS,
                (FpOp::Sgnjx, FpFormat::Single) => FpSubOp::FsgnjxS,
                (FpOp::Sgnj, FpFormat::Double) => FpSubOp::FsgnjD,
                (FpOp::Sgnjn, FpFormat::Double) => FpSubOp::FsgnjnD,
                (FpOp::Sgnjx, FpFormat::Double) => FpSubOp::FsgnjxD,
                (FpOp::Min, FpFormat::Single) => FpSubOp::FminS,
                (FpOp::Max, FpFormat::Single) => FpSubOp::FmaxS,
                (FpOp::Min, FpFormat::Double) => FpSubOp::FminD,
                (FpOp::Max, FpFormat::Double) => FpSubOp::FmaxD,
                (FpOp::Eq, FpFormat::Single) => FpSubOp::FeqS,
                (FpOp::Lt, FpFormat::Single) => FpSubOp::FltS,
                (FpOp::Le, FpFormat::Single) => FpSubOp::FleS,
                (FpOp::Eq, FpFormat::Double) => FpSubOp::FeqD,
                (FpOp::Lt, FpFormat::Double) => FpSubOp::FltD,
                (FpOp::Le, FpFormat::Double) => FpSubOp::FleD,
                (FpOp::Classify, FpFormat::Single) => FpSubOp::FclassS,
                (FpOp::Classify, FpFormat::Double) => FpSubOp::FclassD,
                (
                    FpOp::CvtToInt {
                        width: IntWidth::Word,
                        signed: true,
                    },
                    FpFormat::Single,
                ) => FpSubOp::FcvtWS,
                (
                    FpOp::CvtToInt {
                        width: IntWidth::Word,
                        signed: false,
                    },
                    FpFormat::Single,
                ) => FpSubOp::FcvtWuS,
                (
                    FpOp::CvtToInt {
                        width: IntWidth::Long,
                        signed: true,
                    },
                    FpFormat::Single,
                ) => FpSubOp::FcvtLS,
                (
                    FpOp::CvtToInt {
                        width: IntWidth::Long,
                        signed: false,
                    },
                    FpFormat::Single,
                ) => FpSubOp::FcvtLuS,
                (
                    FpOp::CvtToInt {
                        width: IntWidth::Word,
                        signed: true,
                    },
                    FpFormat::Double,
                ) => FpSubOp::FcvtWD,
                (
                    FpOp::CvtToInt {
                        width: IntWidth::Word,
                        signed: false,
                    },
                    FpFormat::Double,
                ) => FpSubOp::FcvtWuD,
                (
                    FpOp::CvtToInt {
                        width: IntWidth::Long,
                        signed: true,
                    },
                    FpFormat::Double,
                ) => FpSubOp::FcvtLD,
                (
                    FpOp::CvtToInt {
                        width: IntWidth::Long,
                        signed: false,
                    },
                    FpFormat::Double,
                ) => FpSubOp::FcvtLuD,
                (
                    FpOp::CvtFromInt {
                        width: IntWidth::Word,
                        signed: true,
                    },
                    FpFormat::Single,
                ) => FpSubOp::FcvtSW,
                (
                    FpOp::CvtFromInt {
                        width: IntWidth::Word,
                        signed: false,
                    },
                    FpFormat::Single,
                ) => FpSubOp::FcvtSWu,
                (
                    FpOp::CvtFromInt {
                        width: IntWidth::Long,
                        signed: true,
                    },
                    FpFormat::Single,
                ) => FpSubOp::FcvtSL,
                (
                    FpOp::CvtFromInt {
                        width: IntWidth::Long,
                        signed: false,
                    },
                    FpFormat::Single,
                ) => FpSubOp::FcvtSLu,
                (
                    FpOp::CvtFromInt {
                        width: IntWidth::Word,
                        signed: true,
                    },
                    FpFormat::Double,
                ) => FpSubOp::FcvtDW,
                (
                    FpOp::CvtFromInt {
                        width: IntWidth::Word,
                        signed: false,
                    },
                    FpFormat::Double,
                ) => FpSubOp::FcvtDWu,
                (
                    FpOp::CvtFromInt {
                        width: IntWidth::Long,
                        signed: true,
                    },
                    FpFormat::Double,
                ) => FpSubOp::FcvtDL,
                (
                    FpOp::CvtFromInt {
                        width: IntWidth::Long,
                        signed: false,
                    },
                    FpFormat::Double,
                ) => FpSubOp::FcvtDLu,
                (FpOp::CvtToSingle, _) => FpSubOp::FcvtSD,
                (FpOp::CvtToDouble, _) => FpSubOp::FcvtDS,
                (FpOp::MoveToGpr, FpFormat::Single) => FpSubOp::FmvXW,
                (FpOp::MoveToGpr, FpFormat::Double) => FpSubOp::FmvXD,
                (FpOp::MoveFromGpr, FpFormat::Single) => FpSubOp::FmvWX,
                (FpOp::MoveFromGpr, FpFormat::Double) => FpSubOp::FmvDX,
                _ => return None,
            };
            (FastOpKind::FpCompute, sub as u8 as i32)
        }
        Opcode::MiscMem if instr.funct3 == Some(Funct3::AddSub) => {
            // Base RV64I `FENCE` (including `FENCE.TSO`, `PAUSE`, and HINT
            // encodings): exact architectural no-op on this synchronous
            // single-Hart machine (`src/isa/rv64i/fence.rs`). `FENCE.I`
            // (`funct3 == 1`) and `CBO` (`funct3 == 2`) stay on single-step.
            return Some(FastOp {
                imm: 0,
                kind: FastOpKind::Addi,
                rd: 0,
                rs1: 0,
                rs2: 0,
                len,
                pc_offset,
                rs3: 0,
                rm: 0,
            });
        }
        _ => return None,
    };

    Some(FastOp {
        imm,
        kind,
        rd,
        rs1,
        rs2,
        len,
        pc_offset,
        rs3,
        rm,
    })
}

/// True when address translation (VS/S-stage and, under `V = 1`, G-stage)
/// cannot activate for either fetch or data accesses in the current state.
#[inline]
pub(crate) fn translation_inactive(state: &CoreState) -> bool {
    if state.csr.hypervisor() && state.privilege != PrivilegeMode::Machine && state.virtualized {
        return (state.csr.vsatp() >> 60) == 0 && (state.csr.hgatp() >> 60) == 0;
    }
    if state.effective_data_virtualized() {
        return false;
    }
    if state.csr.satp() >> 60 == 0 {
        return true;
    }
    if state.privilege != PrivilegeMode::Machine {
        return false;
    }
    let ms = state.csr.mstatus();
    ms & mstatus::MPRV == 0 || ((ms >> mstatus::MPP_SHIFT) & 0b11) == 3
}

/// Check if a store of `width` bytes at `off` overlaps `[tohost_off, tohost_off + 8)`.
#[inline(always)]
fn overlaps_tohost(off: u64, width: u64, tohost_off: u64) -> bool {
    off.wrapping_add(width - 1).wrapping_sub(tohost_off) < (7 + width)
}

/// One superpage-capable inline translation mini-cache entry for a fast batch.
///
/// Covers `[va_base, va_base + span_len)` (always a 4 KiB-aligned multiple of
/// 4 KiB, up to a 1 GiB superpage) and maps `va` to `out_base + (va - va_base)`
/// in a single subtraction and unsigned compare. `span_len == 0` is empty.
#[derive(Debug, Clone, Copy)]
struct MiniTlbEntry {
    va_base: u64,
    span_len: u64,
    out_base: u64,
}

impl MiniTlbEntry {
    const EMPTY: Self = Self {
        va_base: 0,
        span_len: 0,
        out_base: 0,
    };
}

/// Cold opcode classifier for `build_block_inner` when `count == 0` under diagnostics.
#[cold]
fn classify_decoded_opcode(instr: &DecodedInstruction) -> BlockBuildOpcodeCategory {
    match instr.opcode {
        Opcode::System => BlockBuildOpcodeCategory::SystemCsrOrPriv,
        Opcode::Amo => BlockBuildOpcodeCategory::Amo,
        Opcode::MiscMem => BlockBuildOpcodeCategory::FenceIOrCbo,
        Opcode::LoadFp
        | Opcode::StoreFp
        | Opcode::Madd
        | Opcode::Msub
        | Opcode::Nmsub
        | Opcode::Nmadd
        | Opcode::OpFp => BlockBuildOpcodeCategory::FpUnsupported,
        _ => BlockBuildOpcodeCategory::Other,
    }
}

#[cold]
fn classify_non_decoded_opcode(
    extensions: Option<&crate::ext::ExtensionRegistry>,
    raw_bits: u32,
    instr_len: u8,
) -> BlockBuildOpcodeCategory {
    if let Some(reg) = extensions {
        if reg.lookup_instruction(raw_bits, instr_len).is_some() {
            return BlockBuildOpcodeCategory::ExtUnclaimedOrMem;
        }
    }
    BlockBuildOpcodeCategory::DecodeOrIllegal
}

/// Verified uniform 4 KiB-aligned physical address span for bare-mode PMP caching.
#[derive(Debug, Clone, Copy)]
struct PhysSpan {
    lo: u64,
    len: u64,
}

impl PhysSpan {
    const EMPTY: Self = Self { lo: 0, len: 0 };
}

/// Cold Sv39/Sv48/Sv57 fetch TLB miss path for `run_fast_batch_impl`: resolves
/// `pc` via the Hart's software TLB and populates `fetch_mini` with the safe
/// 4 KiB-aligned intersection of the translated leaf span, RAM bounds, and
/// (when hardware PMP is enabled) the maximal uniform lowest-index-priority
/// PMP region allowing `Fetch`.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn slow_translate_fetch<const DIAG: bool>(
    tlb: &mut Option<Box<SoftwareTlb>>,
    pmp_bank: Option<&PmpBank>,
    pc: u64,
    ram_base: u64,
    effective_ram_len: u64,
    ram_page_aligned: bool,
    key: &SoftwareTlbKey,
    fetch_mini: &mut MiniTlbEntry,
    stats: Option<&mut FastPathStats>,
) -> Option<u64> {
    let mut stats = if DIAG { stats } else { None };
    if let Some(s) = stats.as_deref_mut() {
        s.tlb.mini_tlb_misses_fetch += 1;
    }
    let Some(tlb_ref) = tlb.as_deref_mut() else {
        if let Some(s) = stats.as_deref_mut() {
            s.record_bailout(FastBailoutReason::FetchTlbMiss);
        }
        return None;
    };
    let Some(hit) = tlb_ref.lookup_in_mode(
        pc,
        key.asid,
        key.vmid,
        key.virtualized,
        key.vsatp_root,
        key.hgatp_root,
        key.privilege,
        key.sum,
        key.mxr,
        key.g_mxr,
        false,
        AccessKind::Fetch,
    ) else {
        if let Some(s) = stats.as_deref_mut() {
            s.record_bailout(FastBailoutReason::FetchTlbMiss);
        }
        return None;
    };
    let page_size = 1u64 << hit.page_shift;
    let va_base = pc & !(page_size - 1);
    let pa_base = hit.ppn << 12;
    let pa_page = hit.paddr & !0xFFFu64;
    if let Some(bank) = pmp_bank {
        if ram_page_aligned && effective_ram_len >= 4096 {
            let ram_4k_len = effective_ram_len & !0xFFFu64;
            let ram_last_incl = ram_base + (ram_4k_len - 1);
            let pa_end_incl = pa_base.saturating_add(page_size - 1);
            let clip_lo = pa_base.max(ram_base);
            let clip_hi_incl = pa_end_incl.min(ram_last_incl);
            if pa_page >= clip_lo && pa_page <= clip_hi_incl {
                let Some((span_lo, span_hi_incl)) = pmp_uniform_allowed_span(
                    bank,
                    clip_lo,
                    clip_hi_incl,
                    pa_page,
                    PhysicalAccessKind::Fetch,
                    key.privilege,
                ) else {
                    if let Some(s) = stats {
                        s.record_bailout(FastBailoutReason::FetchPmpDeny);
                    }
                    return None;
                };
                let span_len = (span_hi_incl - span_lo) + 1;
                let pmp_narrowed = span_lo > clip_lo || span_hi_incl < clip_hi_incl;
                if let Some(s) = stats {
                    if pmp_narrowed && span_len == 4096 {
                        s.pmp.mini_tlb_4k_inserts += 1;
                        if hit.page_shift > 12 {
                            s.pmp.superpage_4k_span_clips += 1;
                        }
                    }
                }
                *fetch_mini = MiniTlbEntry {
                    va_base: va_base + (span_lo - pa_base),
                    span_len,
                    out_base: span_lo,
                };
                return Some(hit.paddr);
            }
        }
        // Unaligned RAM base, < 4 KiB RAM, or tail/out-of-RAM fetch: validate single 4 KiB page only.
        if pmp_uniform_allowed_span(
            bank,
            pa_page,
            pa_page | 0xFFFu64,
            pa_page,
            PhysicalAccessKind::Fetch,
            key.privilege,
        )
        .is_none()
        {
            if let Some(s) = stats {
                s.record_bailout(FastBailoutReason::FetchPmpDeny);
            }
            return None;
        }
    } else {
        *fetch_mini = MiniTlbEntry {
            va_base,
            span_len: page_size,
            out_base: pa_base,
        };
    }
    Some(hit.paddr)
}

/// Cold bare-mode PMP check for instruction fetch, caching the maximal uniform
/// 4 KiB-aligned RAM span containing `page_pa`.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn slow_check_bare_fetch_pmp(
    bank: &PmpBank,
    page_pa: u64,
    ram_base: u64,
    effective_ram_len: u64,
    ram_page_aligned: bool,
    fetch_priv: PrivilegeMode,
    span: &mut PhysSpan,
    mut stats: Option<&mut FastPathStats>,
) -> bool {
    if let Some(s) = stats.as_deref_mut() {
        s.pmp.bare_fetch_checks += 1;
    }
    if ram_page_aligned && effective_ram_len >= 4096 {
        let ram_4k_len = effective_ram_len & !0xFFFu64;
        let ram_last_incl = ram_base + (ram_4k_len - 1);
        if page_pa >= ram_base && page_pa <= ram_last_incl {
            let Some((lo, hi_incl)) = pmp_uniform_allowed_span(
                bank,
                ram_base,
                ram_last_incl,
                page_pa,
                PhysicalAccessKind::Fetch,
                fetch_priv,
            ) else {
                if let Some(s) = stats {
                    s.pmp.bare_denies += 1;
                    s.record_bailout(FastBailoutReason::FetchPmpDeny);
                }
                return false;
            };
            *span = PhysSpan {
                lo,
                len: (hi_incl - lo) + 1,
            };
            return true;
        }
    }
    if pmp_uniform_allowed_span(
        bank,
        page_pa,
        page_pa | 0xFFFu64,
        page_pa,
        PhysicalAccessKind::Fetch,
        fetch_priv,
    )
    .is_none()
    {
        if let Some(s) = stats {
            s.pmp.bare_denies += 1;
            s.record_bailout(FastBailoutReason::FetchPmpDeny);
        }
        return false;
    }
    true
}

/// Cold bare-mode PMP check for data load/store, caching up to two maximal
/// uniform 4 KiB-aligned RAM spans containing `page_pa`.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn slow_check_bare_data_pmp(
    bank: &PmpBank,
    page_pa: u64,
    ram_base: u64,
    effective_ram_len: u64,
    ram_page_aligned: bool,
    data_priv: PrivilegeMode,
    need_write: bool,
    spans: &mut [PhysSpan; 2],
    mut stats: Option<&mut FastPathStats>,
) -> bool {
    if let Some(s) = stats.as_deref_mut() {
        s.pmp.bare_data_checks += 1;
    }
    let access = if need_write {
        PhysicalAccessKind::DataWrite
    } else {
        PhysicalAccessKind::DataRead
    };
    let deny_reason = if need_write {
        FastBailoutReason::StorePmpDeny
    } else {
        FastBailoutReason::LoadPmpDeny
    };
    if ram_page_aligned && effective_ram_len >= 4096 {
        let ram_4k_len = effective_ram_len & !0xFFFu64;
        let ram_last_incl = ram_base + (ram_4k_len - 1);
        if page_pa >= ram_base && page_pa <= ram_last_incl {
            let Some((lo, hi_incl)) =
                pmp_uniform_allowed_span(bank, ram_base, ram_last_incl, page_pa, access, data_priv)
            else {
                if let Some(s) = stats {
                    s.pmp.bare_denies += 1;
                    s.record_bailout(deny_reason);
                }
                return false;
            };
            spans[1] = spans[0];
            spans[0] = PhysSpan {
                lo,
                len: (hi_incl - lo) + 1,
            };
            return true;
        }
    }
    if pmp_uniform_allowed_span(
        bank,
        page_pa,
        page_pa | 0xFFFu64,
        page_pa,
        access,
        data_priv,
    )
    .is_none()
    {
        if let Some(s) = stats {
            s.pmp.bare_denies += 1;
            s.record_bailout(deny_reason);
        }
        return false;
    }
    true
}

/// Returns whether a RAM load/store of `width = align_mask + 1` bytes at
/// `(vaddr, off)` matches the single-step engine's non-faulting RAM access
/// rules and stays inside one 4 KiB virtual and RAM-storage page.
///
/// Naturally aligned guest accesses (`(vaddr & align_mask) == 0`) bypass
/// `execute_misaligned_scalar` in single-step and require backing-storage
/// alignment (`(off & align_mask) == 0`) even under `Rva23Scalar`, and
/// `execute_misaligned_scalar` issues power-of-two aligned physical chunks
/// up to `width / 2` that also rely on `ram_base` alignment. Bailing whenever
/// `(ram_base & align_mask) != 0` preserves exact single-step fault parity.
#[inline(always)]
fn fast_ram_access_allowed(
    vaddr: u64,
    off: u64,
    align_mask: u64,
    ram_max: u64,
    allow_misaligned: bool,
    ram_base: u64,
) -> bool {
    if off > ram_max || (ram_base & align_mask) != 0 {
        return false;
    }
    if (vaddr & align_mask) == 0 {
        (off & align_mask) == 0
    } else {
        allow_misaligned
            && ((vaddr & 0xFFFu64) + (align_mask + 1)) <= 4096
            && ((off & 0xFFFu64) + (align_mask + 1)) <= 4096
    }
}

/// Cold Sv39/Sv48/Sv57 load TLB miss path for `run_fast_batch_impl`: resolves
/// `vaddr`, validates RAM bounds, and rotates the 2-entry superpage-aware
/// `load_mini` cache clipped to 4 KiB-aligned native RAM bounds and (when PMP
/// is enabled) the maximal uniform lowest-index-priority PMP span allowing `DataRead`.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn slow_translate_load<const DIAG: bool>(
    tlb: &mut Option<Box<SoftwareTlb>>,
    pmp_bank: Option<&PmpBank>,
    vaddr: u64,
    align_mask: u64,
    ram_max: u64,
    allow_misaligned: bool,
    ram_base: u64,
    effective_ram_len: u64,
    ram_page_aligned: bool,
    key: &SoftwareTlbKey,
    load_mini: &mut [MiniTlbEntry; 2],
    stats: Option<&mut FastPathStats>,
) -> Option<u64> {
    let mut stats = if DIAG { stats } else { None };
    if let Some(s) = stats.as_deref_mut() {
        s.tlb.mini_tlb_misses_load += 1;
    }
    let Some(tlb_ref) = tlb.as_deref_mut() else {
        if let Some(s) = stats.as_deref_mut() {
            s.record_bailout(FastBailoutReason::LoadTlbMiss);
        }
        return None;
    };
    let Some(hit) = tlb_ref.lookup_in_mode(
        vaddr,
        key.asid,
        key.vmid,
        key.virtualized,
        key.vsatp_root,
        key.hgatp_root,
        key.privilege,
        key.sum,
        key.mxr,
        key.g_mxr,
        false,
        AccessKind::Load,
    ) else {
        if let Some(s) = stats.as_deref_mut() {
            s.record_bailout(FastBailoutReason::LoadTlbMiss);
        }
        return None;
    };
    let pa_page = hit.paddr & !0xFFFu64;
    let paddr = pa_page | (vaddr & 0xFFFu64);
    let Some(off) = paddr.checked_sub(ram_base) else {
        if let Some(s) = stats.as_deref_mut() {
            s.record_bailout(FastBailoutReason::LoadAlignOrRam);
        }
        return None;
    };
    if !fast_ram_access_allowed(vaddr, off, align_mask, ram_max, allow_misaligned, ram_base) {
        if let Some(s) = stats.as_deref_mut() {
            s.record_bailout(FastBailoutReason::LoadAlignOrRam);
        }
        return None;
    }
    if ram_page_aligned && effective_ram_len >= 4096 {
        let ram_4k_len = effective_ram_len & !0xFFFu64;
        let page_size = 1u64 << hit.page_shift;
        let va_base = vaddr & !(page_size - 1);
        let pa_base = hit.ppn << 12;
        let pa_end_incl = pa_base.saturating_add(page_size - 1);
        let ram_last_incl = ram_base + (ram_4k_len - 1);
        let clip_lo = pa_base.max(ram_base);
        let clip_hi_incl = pa_end_incl.min(ram_last_incl);
        if pa_page >= clip_lo && pa_page <= clip_hi_incl {
            let (span_lo, span_hi_incl) = if let Some(bank) = pmp_bank {
                let Some(span) = pmp_uniform_allowed_span(
                    bank,
                    clip_lo,
                    clip_hi_incl,
                    pa_page,
                    PhysicalAccessKind::DataRead,
                    key.privilege,
                ) else {
                    if let Some(s) = stats {
                        s.record_bailout(FastBailoutReason::LoadPmpDeny);
                    }
                    return None;
                };
                let span_len = (span.1 - span.0) + 1;
                let pmp_narrowed = span.0 > clip_lo || span.1 < clip_hi_incl;
                if let Some(s) = stats {
                    if pmp_narrowed && span_len == 4096 {
                        s.pmp.mini_tlb_4k_inserts += 1;
                        if hit.page_shift > 12 {
                            s.pmp.superpage_4k_span_clips += 1;
                        }
                    }
                }
                span
            } else {
                (clip_lo, clip_hi_incl)
            };
            load_mini[1] = load_mini[0];
            load_mini[0] = MiniTlbEntry {
                va_base: va_base + (span_lo - pa_base),
                span_len: (span_hi_incl - span_lo) + 1,
                out_base: span_lo - ram_base,
            };
            return Some(off);
        }
    }
    if let Some(bank) = pmp_bank {
        if pmp_uniform_allowed_span(
            bank,
            pa_page,
            pa_page | 0xFFFu64,
            pa_page,
            PhysicalAccessKind::DataRead,
            key.privilege,
        )
        .is_none()
        {
            if let Some(s) = stats {
                s.record_bailout(FastBailoutReason::LoadPmpDeny);
            }
            return None;
        }
    }
    Some(off)
}

/// Cold Sv39/Sv48/Sv57 store TLB miss path for `run_fast_batch_impl`: resolves
/// `vaddr`, validates RAM bounds, checks tracked page-table pages, and populates
/// `store_mini` with the largest clean 4 KiB-aligned sub-range containing
/// `pa_page` within RAM bounds and (when PMP is enabled) the maximal uniform
/// lowest-index-priority PMP span allowing `DataWrite` that overlaps zero
/// tracked page-table pages.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn slow_translate_store<const DIAG: bool>(
    tlb: &mut Option<Box<SoftwareTlb>>,
    pmp_bank: Option<&PmpBank>,
    vaddr: u64,
    align_mask: u64,
    ram_max: u64,
    allow_misaligned: bool,
    ram_base: u64,
    effective_ram_len: u64,
    ram_page_aligned: bool,
    key: &SoftwareTlbKey,
    store_mini: &mut [MiniTlbEntry; 2],
    stats: Option<&mut FastPathStats>,
) -> Option<(u64, bool)> {
    let mut stats = if DIAG { stats } else { None };
    if let Some(s) = stats.as_deref_mut() {
        s.tlb.mini_tlb_misses_store += 1;
    }
    let Some(tlb_ref) = tlb.as_deref_mut() else {
        if let Some(s) = stats.as_deref_mut() {
            s.record_bailout(FastBailoutReason::StoreTlbMiss);
        }
        return None;
    };
    let Some(hit) = tlb_ref.lookup_in_mode(
        vaddr,
        key.asid,
        key.vmid,
        key.virtualized,
        key.vsatp_root,
        key.hgatp_root,
        key.privilege,
        key.sum,
        key.mxr,
        key.g_mxr,
        false,
        AccessKind::Store,
    ) else {
        if let Some(s) = stats.as_deref_mut() {
            s.record_bailout(FastBailoutReason::StoreTlbMiss);
        }
        return None;
    };
    let pa_page = hit.paddr & !0xFFFu64;
    let paddr = pa_page | (vaddr & 0xFFFu64);
    let Some(off) = paddr.checked_sub(ram_base) else {
        if let Some(s) = stats.as_deref_mut() {
            s.record_bailout(FastBailoutReason::StoreAlignOrRam);
        }
        return None;
    };
    if !fast_ram_access_allowed(vaddr, off, align_mask, ram_max, allow_misaligned, ram_base) {
        if let Some(s) = stats.as_deref_mut() {
            s.record_bailout(FastBailoutReason::StoreAlignOrRam);
        }
        return None;
    }
    let is_pt = tlb_ref.is_page_table_page(pa_page >> 12);
    if !is_pt && ram_page_aligned && effective_ram_len >= 4096 {
        let ram_4k_len = effective_ram_len & !0xFFFu64;
        let ram_last_incl = ram_base + (ram_4k_len - 1);
        let page_size = 1u64 << hit.page_shift;
        let va_base = vaddr & !(page_size - 1);
        let pa_base = hit.ppn << 12;
        let pa_end_incl = pa_base.saturating_add(page_size - 1);
        let clip_lo = pa_base.max(ram_base);
        let clip_hi_incl = pa_end_incl.min(ram_last_incl);
        if pa_page >= clip_lo && pa_page <= clip_hi_incl {
            let (pmp_lo, pmp_hi_incl) = if let Some(bank) = pmp_bank {
                let Some(span) = pmp_uniform_allowed_span(
                    bank,
                    clip_lo,
                    clip_hi_incl,
                    pa_page,
                    PhysicalAccessKind::DataWrite,
                    key.privilege,
                ) else {
                    if let Some(s) = stats {
                        s.record_bailout(FastBailoutReason::StorePmpDeny);
                    }
                    return None;
                };
                let pmp_span_len = (span.1 - span.0) + 1;
                let pmp_narrowed = span.0 > clip_lo || span.1 < clip_hi_incl;
                if pmp_narrowed && pmp_span_len == 4096 {
                    if let Some(s) = stats {
                        s.pmp.mini_tlb_4k_inserts += 1;
                        if hit.page_shift > 12 {
                            s.pmp.superpage_4k_span_clips += 1;
                        }
                    }
                }
                span
            } else {
                (clip_lo, clip_hi_incl)
            };
            if let Some((clean_lo, clean_hi_incl)) =
                tlb_ref.clean_store_subrange(pmp_lo, pmp_hi_incl, pa_page)
            {
                let span_len = (clean_hi_incl - clean_lo) + 1;
                store_mini[1] = store_mini[0];
                store_mini[0] = MiniTlbEntry {
                    va_base: va_base + (clean_lo - pa_base),
                    span_len,
                    out_base: clean_lo - ram_base,
                };
            }
            return Some((off, false));
        }
    }
    if let Some(bank) = pmp_bank {
        if pmp_uniform_allowed_span(
            bank,
            pa_page,
            pa_page | 0xFFFu64,
            pa_page,
            PhysicalAccessKind::DataWrite,
            key.privilege,
        )
        .is_none()
        {
            if let Some(s) = stats {
                s.record_bailout(FastBailoutReason::StorePmpDeny);
            }
            return None;
        }
    }
    Some((off, is_pt))
}

impl RiscvCore {
    /// True when the Hart is in a clean runnable state eligible for a fast
    /// batched execution slice (no observation demand, no debug halt/step/
    /// request, not in WFI wait, no unresolved physical fault, not mixed
    /// M-mode `MPRV=1, MPP!=M, MPV=1`, bare OR paged via the Hart-owned
    /// software TLB across `V=0` and `V=1`, and no pending takeable interrupt).
    #[inline]
    pub(crate) fn can_run_fast_batch(&self) -> bool {
        self.unresolved_physical_access.is_none()
            && self.physical_permission_checker.is_none()
            && !(self.state.privilege == PrivilegeMode::Machine
                && self.state.effective_data_virtualized())
            && !self.observation_demand
            && !self.debug.halted
            && !self.debug.haltreq
            && !self.debug.step
            && !self.wfi_wait
            && !self.verbose
            && self.debug_word.is_none()
            && self.base_addr == 0
            && (translation_inactive(&self.state) || self.software_tlb_enabled())
            && !self.state.csr.has_active_event_fence_hpm()
            && self.accepted_interrupt().is_none()
    }

    /// Invalidates any cached pre-decoded basic blocks.
    #[inline]
    pub(crate) fn invalidate_fast_cache(&mut self) {
        if let Some(stats) = self.fast_stats.as_deref_mut() {
            stats.record_cache_invalidation(CacheInvalidationReason::Full);
        }
        if let Some(cache) = self.fast_cache.as_mut() {
            cache.invalidate();
        }
    }

    pub(crate) fn enable_fast_stats(&mut self) {
        if self.fast_stats.is_none() {
            self.fast_stats = Some(Box::new(FastPathStats::new()));
        }
    }

    #[inline]
    pub(crate) fn has_fast_stats(&self) -> bool {
        self.fast_stats.is_some()
    }

    #[inline]
    pub(crate) fn fast_stats_mut(&mut self) -> Option<&mut FastPathStats> {
        self.fast_stats.as_deref_mut()
    }

    pub(crate) fn take_fast_stats(&mut self) -> Option<Box<FastPathStats>> {
        self.sync_tlb_stats_into_fast_stats();
        self.fast_stats.take()
    }

    pub(crate) fn take_fast_stats_for_reset(&mut self) -> Option<Box<FastPathStats>> {
        self.sync_tlb_stats_into_fast_stats();
        let mut stats = self.fast_stats.take()?;
        stats.prepare_for_reset();
        Some(stats)
    }

    pub(crate) fn restore_fast_stats_after_reset(&mut self, mut stats: Box<FastPathStats>) {
        stats.observe_virtualization(self.state.virtualized);
        self.fast_stats = Some(stats);
    }

    pub(crate) fn sync_tlb_stats_into_fast_stats(&mut self) {
        let Some(stats) = self.fast_stats.as_deref_mut() else {
            return;
        };
        if let Some(tlb) = self.software_tlb.as_deref() {
            let (tlb_stats, overflow_count, overflow_active, peak) = tlb.diag_snapshot();
            let base = &stats.tlb_offset;
            stats.tlb.software_tlb_hits = base.software_tlb_hits + tlb_stats.hits;
            stats.tlb.software_tlb_misses = base.software_tlb_misses + tlb_stats.misses;
            stats.tlb.software_tlb_admissions = base.software_tlb_admissions + tlb_stats.admissions;
            stats.tlb.software_tlb_invalidations =
                base.software_tlb_invalidations + tlb_stats.invalidations;
            stats.tlb.pt_tracking_overflows = base.pt_tracking_overflows + overflow_count;
            stats.tlb.pt_pages_overflow_active = overflow_active;
            stats.tlb.pt_pages_tracked_peak = base.pt_pages_tracked_peak.max(peak);
        }
    }

    /// Classifies the mutually exclusive primary reason `can_run_fast_batch()`
    /// rejected admission (checked in the exact same priority order as the gate).
    #[cold]
    pub(crate) fn classify_admission_reject_reason(&mut self) -> AdmissionRejectReason {
        let reason = if self.unresolved_physical_access.is_some()
            || self.physical_permission_checker.is_some()
        {
            AdmissionRejectReason::UnresolvedOrWfiOrOther
        } else if self.state.privilege == PrivilegeMode::Machine
            && self.state.effective_data_virtualized()
        {
            AdmissionRejectReason::EffectiveDataVirtualizedMprvMpv
        } else if self.observation_demand
            || self.debug.halted
            || self.debug.haltreq
            || self.debug.step
        {
            AdmissionRejectReason::ObservationOrDebug
        } else if self.wfi_wait {
            AdmissionRejectReason::UnresolvedOrWfiOrOther
        } else if self.verbose || self.debug_word.is_some() {
            AdmissionRejectReason::ObservationOrDebug
        } else if self.base_addr != 0
            || !(translation_inactive(&self.state) || self.software_tlb_enabled())
        {
            AdmissionRejectReason::UnresolvedOrWfiOrOther
        } else if self.state.csr.has_active_event_fence_hpm() {
            AdmissionRejectReason::HpmActiveEventFence
        } else if self.accepted_interrupt().is_some() {
            AdmissionRejectReason::PendingInterrupt
        } else {
            AdmissionRejectReason::UnresolvedOrWfiOrOther
        };
        if self.state.virtualized && self.fast_stats.is_some() {
            let hpm_cy_ir = (self.state.csr.mcountinhibit() & 0b101) != 0;
            let hpm_event_fence = self.state.csr.has_active_event_fence_hpm();
            let pending_irq = self.accepted_interrupt().is_some();
            if let Some(stats) = self.fast_stats.as_deref_mut() {
                if hpm_cy_ir {
                    stats.v1_coincident_hpm_cy_ir += 1;
                }
                if hpm_event_fence {
                    stats.v1_coincident_hpm_event_fence += 1;
                }
                if pending_irq {
                    stats.v1_coincident_pending_interrupt += 1;
                }
            }
        }
        if let Some(stats) = self.fast_stats.as_deref_mut() {
            stats.record_admission_reject(reason);
        }
        reason
    }

    /// Consumes the one-shot FP retry latch set when the integer fast loop hit
    /// an FP instruction at `executed == 0` with `mstatus.FS != Off`.
    #[inline]
    pub(crate) fn take_fast_fp_retry(&mut self) -> bool {
        self.fast_cache
            .as_deref_mut()
            .is_some_and(|cache| std::mem::take(&mut cache.fp_retry))
    }

    /// Executes up to `max_steps` instructions directly over the locked RAM
    /// byte slice using the 4096-slot direct-mapped physical-address
    /// pre-decoded basic-block cache and (when Sv39 is active) the Hart-owned
    /// software TLB.
    ///
    /// Stops immediately (before the instruction) on any TLB miss, non-canonical
    /// VA, A/D update needed, non-fast-path opcode, misaligned access,
    /// out-of-RAM fetch/load/store, 4 KiB page-straddling 32-bit fetch
    /// (`0xFFE`), or misaligned jump target; stops immediately (after retiring
    /// the instruction) on a store touching `ram_tohost_offset`, a cached
    /// physical code page (including across virtual aliases), or a tracked
    /// page-table page.
    #[inline]
    pub(crate) fn run_fast_batch_on_ram<F: FnMut(u64, usize)>(
        &mut self,
        ctx: FastRamSlice<'_>,
        max_steps: u64,
        mut record_write: F,
    ) -> FastBatchOutcome {
        self.run_fast_batch_on_ram_with_break(ctx, max_steps, |off, len| {
            record_write(off, len);
            false
        })
    }

    /// Variant of [`Self::run_fast_batch_on_ram`] whose `record_write` hook
    /// returns `true` when the committed store invalidated a remote hart's `LR`
    /// reservation, retiring that store cleanly and immediately ending the batch
    /// so the SMP scheduler yields the slice (ADR-0006 §§3.1.4 & 3.4.3).
    #[inline]
    pub(crate) fn run_fast_batch_on_ram_with_break<F: FnMut(u64, usize) -> bool>(
        &mut self,
        ctx: FastRamSlice<'_>,
        max_steps: u64,
        record_write: F,
    ) -> FastBatchOutcome {
        if self.physical_permission_checker.is_some()
            || (self.state.privilege == PrivilegeMode::Machine
                && self.state.effective_data_virtualized())
        {
            if let Some(s) = self.fast_stats.as_deref_mut() {
                s.record_bailout(FastBailoutReason::InternalGuard);
            }
            return FastBatchOutcome::ZERO;
        }
        // Sync CSR privilege mirror and extension/capability metadata first so any
        // capability downgrade invalidation latched by sync takes effect immediately.
        if self.state.csr.get_privilege() != self.state.privilege {
            self.state.csr.set_privilege(self.state.privilege);
        }
        self.sync_csr_extension_metadata();
        if self.state.csr.take_fast_cache_invalidation() {
            if let Some(s) = self.fast_stats.as_deref_mut() {
                s.record_cache_invalidation(CacheInvalidationReason::CsrRequested);
            }
            self.invalidate_fast_cache();
        }

        let fetch_v = self.effective_virtualized(AccessKind::Fetch);
        let data_v = self.effective_virtualized(AccessKind::Load);
        let fetch_priv = self.translation_privilege(AccessKind::Fetch);
        let data_priv = self.translation_privilege(AccessKind::Load);
        let fetch_vs_paged = self.paging_mode_with_v(fetch_v, fetch_priv).is_paged();
        let data_vs_paged = self.paging_mode_with_v(data_v, data_priv).is_paged();
        let g_paged = (fetch_v || data_v) && self.gstage_mode().is_paged();
        let fetch_translated = fetch_vs_paged || (fetch_v && g_paged);
        let data_translated = data_vs_paged || (data_v && g_paged);
        let data_pmlen = self
            .state
            .csr
            .effective_data_pmlen_in_mode(data_priv, data_v);
        let fp_enabled = self.state.csr.has_fp() && self.state.csr.fp_state_not_off();
        let use_fp_loop = fp_enabled
            && self
                .fast_cache
                .as_deref()
                .is_some_and(|cache| cache.fp_hint);

        if self.fast_stats.is_some() {
            return self.run_fast_batch_on_ram_diag(
                ctx,
                max_steps,
                fetch_v,
                data_v,
                fetch_priv,
                data_priv,
                fetch_translated,
                data_translated,
                data_vs_paged,
                data_pmlen,
                use_fp_loop,
                record_write,
            );
        }

        if data_pmlen != 0 {
            return match (fetch_translated, data_translated, use_fp_loop) {
                (false, false, false) => self.run_fast_batch_masked::<false, false, false, _>(
                    ctx,
                    max_steps,
                    fetch_v,
                    data_v,
                    fetch_priv,
                    data_priv,
                    data_vs_paged,
                    data_pmlen,
                    record_write,
                ),
                (false, false, true) => self.run_fast_batch_masked::<false, false, true, _>(
                    ctx,
                    max_steps,
                    fetch_v,
                    data_v,
                    fetch_priv,
                    data_priv,
                    data_vs_paged,
                    data_pmlen,
                    record_write,
                ),
                (true, true, false) => self.run_fast_batch_masked::<true, true, false, _>(
                    ctx,
                    max_steps,
                    fetch_v,
                    data_v,
                    fetch_priv,
                    data_priv,
                    data_vs_paged,
                    data_pmlen,
                    record_write,
                ),
                (true, true, true) => self.run_fast_batch_masked::<true, true, true, _>(
                    ctx,
                    max_steps,
                    fetch_v,
                    data_v,
                    fetch_priv,
                    data_priv,
                    data_vs_paged,
                    data_pmlen,
                    record_write,
                ),
                (false, true, false) => self.run_fast_batch_masked::<false, true, false, _>(
                    ctx,
                    max_steps,
                    fetch_v,
                    data_v,
                    fetch_priv,
                    data_priv,
                    data_vs_paged,
                    data_pmlen,
                    record_write,
                ),
                (false, true, true) => self.run_fast_batch_masked::<false, true, true, _>(
                    ctx,
                    max_steps,
                    fetch_v,
                    data_v,
                    fetch_priv,
                    data_priv,
                    data_vs_paged,
                    data_pmlen,
                    record_write,
                ),
                (true, false, _) => FastBatchOutcome::ZERO,
            };
        }

        match (fetch_translated, data_translated, use_fp_loop) {
            (false, false, false) => self.run_fast_batch_bare_int(
                ctx,
                max_steps,
                fetch_v,
                data_v,
                fetch_priv,
                data_priv,
                record_write,
            ),
            (false, false, true) => self.run_fast_batch_bare_fp(
                ctx,
                max_steps,
                fetch_v,
                data_v,
                fetch_priv,
                data_priv,
                record_write,
            ),
            (true, true, false) => self.run_fast_batch_paged::<true, true, false, _>(
                ctx,
                max_steps,
                fetch_v,
                data_v,
                fetch_priv,
                data_priv,
                record_write,
            ),
            (true, true, true) => self.run_fast_batch_paged::<true, true, true, _>(
                ctx,
                max_steps,
                fetch_v,
                data_v,
                fetch_priv,
                data_priv,
                record_write,
            ),
            (false, true, false) => self.run_fast_batch_paged::<false, true, false, _>(
                ctx,
                max_steps,
                fetch_v,
                data_v,
                fetch_priv,
                data_priv,
                record_write,
            ),
            (false, true, true) => self.run_fast_batch_paged::<false, true, true, _>(
                ctx,
                max_steps,
                fetch_v,
                data_v,
                fetch_priv,
                data_priv,
                record_write,
            ),
            // In RISC-V Sv39/Sv48/Sv57, `translation_privilege(Fetch)` is only below M
            // when `privilege != Machine`, in which case data translation is
            // equally active.
            (true, false, _) => FastBatchOutcome::ZERO,
        }
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn run_fast_batch_on_ram_diag<F: FnMut(u64, usize) -> bool>(
        &mut self,
        ctx: FastRamSlice<'_>,
        max_steps: u64,
        fetch_v: bool,
        data_v: bool,
        fetch_priv: PrivilegeMode,
        data_priv: PrivilegeMode,
        fetch_translated: bool,
        data_translated: bool,
        data_vs_paged: bool,
        data_pmlen: u8,
        use_fp_loop: bool,
        record_write: F,
    ) -> FastBatchOutcome {
        if data_pmlen != 0 {
            return match (fetch_translated, data_translated, use_fp_loop) {
                (false, false, false) => self
                    .run_fast_batch_impl::<false, false, false, true, true, _>(
                        ctx,
                        max_steps,
                        fetch_v,
                        data_v,
                        fetch_priv,
                        data_priv,
                        data_vs_paged,
                        data_pmlen,
                        record_write,
                    ),
                (false, false, true) => self
                    .run_fast_batch_impl::<false, false, true, true, true, _>(
                        ctx,
                        max_steps,
                        fetch_v,
                        data_v,
                        fetch_priv,
                        data_priv,
                        data_vs_paged,
                        data_pmlen,
                        record_write,
                    ),
                (true, true, false) => self
                    .run_fast_batch_impl::<true, true, false, true, true, _>(
                        ctx,
                        max_steps,
                        fetch_v,
                        data_v,
                        fetch_priv,
                        data_priv,
                        data_vs_paged,
                        data_pmlen,
                        record_write,
                    ),
                (true, true, true) => self.run_fast_batch_impl::<true, true, true, true, true, _>(
                    ctx,
                    max_steps,
                    fetch_v,
                    data_v,
                    fetch_priv,
                    data_priv,
                    data_vs_paged,
                    data_pmlen,
                    record_write,
                ),
                (false, true, false) => self
                    .run_fast_batch_impl::<false, true, false, true, true, _>(
                        ctx,
                        max_steps,
                        fetch_v,
                        data_v,
                        fetch_priv,
                        data_priv,
                        data_vs_paged,
                        data_pmlen,
                        record_write,
                    ),
                (false, true, true) => self
                    .run_fast_batch_impl::<false, true, true, true, true, _>(
                        ctx,
                        max_steps,
                        fetch_v,
                        data_v,
                        fetch_priv,
                        data_priv,
                        data_vs_paged,
                        data_pmlen,
                        record_write,
                    ),
                (true, false, _) => {
                    if let Some(s) = self.fast_stats.as_deref_mut() {
                        s.record_bailout(FastBailoutReason::InternalGuard);
                    }
                    FastBatchOutcome::ZERO
                }
            };
        }
        match (fetch_translated, data_translated, use_fp_loop) {
            (false, false, false) => self
                .run_fast_batch_impl::<false, false, false, false, true, _>(
                    ctx,
                    max_steps,
                    fetch_v,
                    data_v,
                    fetch_priv,
                    data_priv,
                    false,
                    0,
                    record_write,
                ),
            (false, false, true) => self.run_fast_batch_impl::<false, false, true, false, true, _>(
                ctx,
                max_steps,
                fetch_v,
                data_v,
                fetch_priv,
                data_priv,
                false,
                0,
                record_write,
            ),
            (true, true, false) => self.run_fast_batch_impl::<true, true, false, false, true, _>(
                ctx,
                max_steps,
                fetch_v,
                data_v,
                fetch_priv,
                data_priv,
                false,
                0,
                record_write,
            ),
            (true, true, true) => self.run_fast_batch_impl::<true, true, true, false, true, _>(
                ctx,
                max_steps,
                fetch_v,
                data_v,
                fetch_priv,
                data_priv,
                false,
                0,
                record_write,
            ),
            (false, true, false) => self.run_fast_batch_impl::<false, true, false, false, true, _>(
                ctx,
                max_steps,
                fetch_v,
                data_v,
                fetch_priv,
                data_priv,
                false,
                0,
                record_write,
            ),
            (false, true, true) => self.run_fast_batch_impl::<false, true, true, false, true, _>(
                ctx,
                max_steps,
                fetch_v,
                data_v,
                fetch_priv,
                data_priv,
                false,
                0,
                record_write,
            ),
            (true, false, _) => {
                if let Some(s) = self.fast_stats.as_deref_mut() {
                    s.record_bailout(FastBailoutReason::InternalGuard);
                }
                FastBatchOutcome::ZERO
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn build_fast_block<const DIAG: bool>(
        &self,
        cache: &mut FastBlockCache,
        slot_idx: usize,
        fetch_pa: u64,
        ram: &[u8],
        stats: Option<&mut FastPathStats>,
    ) -> bool {
        cache.build_block_inner::<DIAG>(
            slot_idx,
            fetch_pa,
            ram,
            &self.decoder,
            self.extensions.as_deref(),
            |d| self.is_illegal_encoding(d),
            stats,
        )
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn run_fast_batch_bare_int<F: FnMut(u64, usize) -> bool>(
        &mut self,
        ctx: FastRamSlice<'_>,
        max_steps: u64,
        fetch_v: bool,
        data_v: bool,
        fetch_priv: PrivilegeMode,
        data_priv: PrivilegeMode,
        record_write: F,
    ) -> FastBatchOutcome {
        self.run_fast_batch_impl::<false, false, false, false, false, _>(
            ctx,
            max_steps,
            fetch_v,
            data_v,
            fetch_priv,
            data_priv,
            false,
            0,
            record_write,
        )
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn run_fast_batch_bare_fp<F: FnMut(u64, usize) -> bool>(
        &mut self,
        ctx: FastRamSlice<'_>,
        max_steps: u64,
        fetch_v: bool,
        data_v: bool,
        fetch_priv: PrivilegeMode,
        data_priv: PrivilegeMode,
        record_write: F,
    ) -> FastBatchOutcome {
        self.run_fast_batch_impl::<false, false, true, false, false, _>(
            ctx,
            max_steps,
            fetch_v,
            data_v,
            fetch_priv,
            data_priv,
            false,
            0,
            record_write,
        )
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn run_fast_batch_paged<
        const FETCH_TRANSLATED: bool,
        const DATA_TRANSLATED: bool,
        const FP_CAPABLE: bool,
        F: FnMut(u64, usize) -> bool,
    >(
        &mut self,
        ctx: FastRamSlice<'_>,
        max_steps: u64,
        fetch_v: bool,
        data_v: bool,
        fetch_priv: PrivilegeMode,
        data_priv: PrivilegeMode,
        record_write: F,
    ) -> FastBatchOutcome {
        self.run_fast_batch_impl::<FETCH_TRANSLATED, DATA_TRANSLATED, FP_CAPABLE, false, false, _>(
            ctx,
            max_steps,
            fetch_v,
            data_v,
            fetch_priv,
            data_priv,
            false,
            0,
            record_write,
        )
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn run_fast_batch_masked<
        const FETCH_TRANSLATED: bool,
        const DATA_TRANSLATED: bool,
        const FP_CAPABLE: bool,
        F: FnMut(u64, usize) -> bool,
    >(
        &mut self,
        ctx: FastRamSlice<'_>,
        max_steps: u64,
        fetch_v: bool,
        data_v: bool,
        fetch_priv: PrivilegeMode,
        data_priv: PrivilegeMode,
        data_vs_paged: bool,
        data_pmlen: u8,
        record_write: F,
    ) -> FastBatchOutcome {
        self.run_fast_batch_impl::<FETCH_TRANSLATED, DATA_TRANSLATED, FP_CAPABLE, true, false, _>(
            ctx,
            max_steps,
            fetch_v,
            data_v,
            fetch_priv,
            data_priv,
            data_vs_paged,
            data_pmlen,
            record_write,
        )
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn run_fast_batch_impl<
        const FETCH_TRANSLATED: bool,
        const DATA_TRANSLATED: bool,
        const FP_CAPABLE: bool,
        const DATA_MASKED: bool,
        const DIAG: bool,
        F: FnMut(u64, usize) -> bool,
    >(
        &mut self,
        ctx: FastRamSlice<'_>,
        max_steps: u64,
        fetch_v: bool,
        data_v: bool,
        fetch_priv: PrivilegeMode,
        data_priv: PrivilegeMode,
        data_vs_paged: bool,
        data_pmlen: u8,
        mut record_write: F,
    ) -> FastBatchOutcome {
        let FastRamSlice {
            bytes: ram,
            base: ram_base,
            write_gen: ram_write_gen,
            tohost_offset: ram_tohost_offset,
            track_writes,
        } = ctx;
        let ram_len = ram.len();
        let effective_ram_len = (u64::MAX - ram_base)
            .checked_add(1)
            .map_or(ram_len as u64, |max_span| max_span.min(ram_len as u64));
        if max_steps == 0 || effective_ram_len < 8 {
            if DIAG {
                if let Some(s) = self.fast_stats.as_deref_mut() {
                    s.record_bailout(FastBailoutReason::InternalGuard);
                }
            }
            return FastBatchOutcome::ZERO;
        }

        let (fetch_key, data_key, mut tlb): (
            SoftwareTlbKey,
            SoftwareTlbKey,
            Option<Box<SoftwareTlb>>,
        ) = if FETCH_TRANSLATED || DATA_TRANSLATED {
            if !self.software_tlb_enabled() {
                if DIAG {
                    if let Some(s) = self.fast_stats.as_deref_mut() {
                        s.record_bailout(FastBailoutReason::InternalGuard);
                    }
                }
                return FastBatchOutcome::ZERO;
            }
            self.sync_software_tlb_with_ram_gen(ram_write_gen);
            let fetch_key = self.tlb_key_template(
                TranslationContext {
                    effective_v: fetch_v,
                    privilege: fetch_priv,
                    is_hlvx: false,
                    force_gva: false,
                },
                AccessKind::Fetch,
            );
            let data_key = self.tlb_key_template(
                TranslationContext {
                    effective_v: data_v,
                    privilege: data_priv,
                    is_hlvx: false,
                    force_gva: false,
                },
                AccessKind::Load,
            );
            let Some(tlb) = self.software_tlb.take() else {
                if DIAG {
                    if let Some(s) = self.fast_stats.as_deref_mut() {
                        s.record_bailout(FastBailoutReason::InternalGuard);
                    }
                }
                return FastBatchOutcome::ZERO;
            };
            (fetch_key, data_key, Some(tlb))
        } else {
            (SoftwareTlbKey::EMPTY, SoftwareTlbKey::EMPTY, None)
        };

        let isa = self.isa;
        let pmp_enabled = self.pmp_entries.is_enabled();
        let pmp_epoch = self.state.csr.pmp_epoch();
        let allow_misaligned = isa.has_rva23_scalar();
        let ialign_mask = isa.ialign_bytes() - 1;
        let ram_max_1 = effective_ram_len - 1;
        let ram_max_2 = effective_ram_len - 2;
        let ram_max_4 = effective_ram_len - 4;
        let ram_max_8 = effective_ram_len - 8;
        // Sentinel guaranteed never to overlap any offset < ram_len.
        let tohost_off = ram_tohost_offset.unwrap_or(u64::MAX - 32);

        let mut cache = self.fast_cache.take().unwrap_or_else(|| {
            let mut c = Box::new(FastBlockCache::new(isa, ram_base, ram_len, ram_write_gen));
            c.smp_mode = self.smp_mode;
            c
        });
        cache.smp_mode = self.smp_mode;
        if DIAG {
            if let Some(s) = self.fast_stats.as_deref_mut() {
                if cache.isa != isa || cache.ram_base != ram_base || cache.ram_size != ram_len {
                    s.record_cache_invalidation(CacheInvalidationReason::ConfigChanged);
                } else if cache.ram_write_gen != ram_write_gen {
                    s.record_cache_invalidation(CacheInvalidationReason::WriteGenMismatch);
                } else if cache.pmp_epoch != pmp_epoch {
                    s.record_cache_invalidation(CacheInvalidationReason::PmpEpochMismatch);
                }
            }
        }
        cache.ensure_valid(isa, ram_base, ram_len, ram_write_gen, pmp_epoch);
        let mut diag_stats = if DIAG { self.fast_stats.take() } else { None };

        let mut pc = self.state.pc;
        let mut executed: u64 = 0;
        let mut wrote_ram = false;
        let mut hit_tohost = false;
        let mut invalidate_after = false;
        let mut touched_pt_page = false;
        let mut fs_dirty = false;
        let mut last_branch_taken = self.state.branch_taken;
        let mut last_len = self.state.instruction_length;

        // Superpage-aware inline translation mini-caches for the current batch.
        //
        // Each entry caches a verified 4 KiB-aligned VA range (up to a 1 GiB
        // superpage) clipped to 4 KiB-aligned native RAM bounds; for stores,
        // `slow_translate_store` further clips around any tracked page-table
        // pages via `SoftwareTlb::clean_store_subrange`. Because TLB admission
        // never runs inside a fast batch, a store mini-cache hit guarantees
        // `pt_write == false`, and a single subtraction + compare resolves any
        // 4 KiB / 2 MiB / 1 GiB hit without touching `SoftwareTlb::lookup`.
        let ram_page_aligned = (ram_base & 0xFFFu64) == 0;
        let mut fetch_mini = MiniTlbEntry::EMPTY;
        let mut load_mini = [MiniTlbEntry::EMPTY; 2];
        let mut store_mini = [MiniTlbEntry::EMPTY; 2];
        // Bare-mode 4 KiB-aligned uniform PMP span caches.
        let mut bare_fetch_pmp = PhysSpan::EMPTY;
        let mut bare_load_pmp = [PhysSpan::EMPTY; 2];
        let mut bare_store_pmp = [PhysSpan::EMPTY; 2];

        'batch: while executed < max_steps {
            if pc & ialign_mask != 0 {
                if DIAG {
                    if let Some(s) = diag_stats.as_deref_mut() {
                        s.record_bailout(FastBailoutReason::FetchAlign);
                    }
                }
                break;
            }
            let fetch_pa = if FETCH_TRANSLATED {
                let rel = pc.wrapping_sub(fetch_mini.va_base);
                if rel < fetch_mini.span_len {
                    fetch_mini.out_base + rel
                } else {
                    let pmp_opt = pmp_enabled.then(|| self.state.csr.pmp_bank());
                    let Some(pa) = slow_translate_fetch::<DIAG>(
                        &mut tlb,
                        pmp_opt,
                        pc,
                        ram_base,
                        effective_ram_len,
                        ram_page_aligned,
                        &fetch_key,
                        &mut fetch_mini,
                        if DIAG {
                            diag_stats.as_deref_mut()
                        } else {
                            None
                        },
                    ) else {
                        break;
                    };
                    pa
                }
            } else {
                if pmp_enabled
                    && pc.wrapping_sub(bare_fetch_pmp.lo) >= bare_fetch_pmp.len
                    && !slow_check_bare_fetch_pmp(
                        self.state.csr.pmp_bank(),
                        pc & !0xFFFu64,
                        ram_base,
                        effective_ram_len,
                        ram_page_aligned,
                        fetch_priv,
                        &mut bare_fetch_pmp,
                        if DIAG {
                            diag_stats.as_deref_mut()
                        } else {
                            None
                        },
                    )
                {
                    break;
                }
                pc
            };

            let slot_idx = FastBlockCache::slot_index(fetch_pa);
            if !cache.slot_matches(slot_idx, fetch_pa)
                && !self.build_fast_block::<DIAG>(
                    &mut cache,
                    slot_idx,
                    fetch_pa,
                    ram,
                    if DIAG {
                        diag_stats.as_deref_mut()
                    } else {
                        None
                    },
                )
            {
                break;
            }

            let block = &cache.blocks[slot_idx];
            let block_len = (block.len as usize).min(MAX_BLOCK_OPS);
            let remaining = (max_steps - executed) as usize;
            let run_len = block_len.min(remaining);
            let block_pc = pc;
            let regs = &mut self.state.regs;
            let fpr = &mut self.state.fpr;
            let fcsr = &mut self.state.fcsr;
            let pmp_bank = self.state.csr.pmp_bank();
            let mut terminated_by_control = false;
            let mut pending_ext_call: Option<(usize, FastOp, u8)> = None;

            // Helper macro for exact pre-op early exit: commit ops `0..i` and
            // leave `pc` pointing at op `i` for the single-step engine.
            macro_rules! bail_before_op {
                ($idx:expr, $op:expr) => {{
                    pc = block_pc.wrapping_add($op.pc_offset as u64);
                    executed += $idx as u64;
                    if $idx > 0 {
                        last_branch_taken = false;
                        last_len = block.ops[$idx - 1].len;
                    }
                    break 'batch;
                }};
                ($idx:expr, $op:expr, $reason:expr) => {{
                    if DIAG {
                        if let Some(s) = diag_stats.as_deref_mut() {
                            s.record_bailout($reason);
                        }
                    }
                    bail_before_op!($idx, $op);
                }};
            }

            // Translate a load VA -> RAM byte offset. Checks architectural
            // alignment BEFORE translation to preserve misalignment-over-page-
            // fault trap priority on legacy profiles; under `Rva23Scalar`
            // (`Zicclsm`), intra-page misaligned RAM loads stay on the fast
            // path while page-straddling accesses bail to single-step.
            macro_rules! load_ram_off {
                ($idx:expr, $op:expr, $align_mask:expr, $ram_max:expr) => {{
                    let raw_vaddr =
                        regs[($op.rs1 & 31) as usize].wrapping_add($op.imm as i64 as u64);
                    let vaddr = if DATA_MASKED {
                        super::translation::apply_pointer_mask(raw_vaddr, data_pmlen, data_vs_paged)
                    } else {
                        raw_vaddr
                    };
                    if DATA_TRANSLATED {
                        if (vaddr & $align_mask) != 0
                            && (!allow_misaligned
                                || ((vaddr & 0xFFFu64) + ($align_mask + 1)) > 4096)
                        {
                            bail_before_op!($idx, $op, FastBailoutReason::LoadAlignOrRam);
                        }
                        let rel0 = vaddr.wrapping_sub(load_mini[0].va_base);
                        if rel0 < load_mini[0].span_len {
                            load_mini[0].out_base + rel0
                        } else {
                            let rel1 = vaddr.wrapping_sub(load_mini[1].va_base);
                            if rel1 < load_mini[1].span_len {
                                load_mini[1].out_base + rel1
                            } else {
                                let Some(off) = slow_translate_load::<DIAG>(
                                    &mut tlb,
                                    pmp_enabled.then_some(pmp_bank),
                                    vaddr,
                                    $align_mask,
                                    $ram_max,
                                    allow_misaligned,
                                    ram_base,
                                    effective_ram_len,
                                    ram_page_aligned,
                                    &data_key,
                                    &mut load_mini,
                                    if DIAG {
                                        diag_stats.as_deref_mut()
                                    } else {
                                        None
                                    },
                                ) else {
                                    bail_before_op!($idx, $op);
                                };
                                off
                            }
                        }
                    } else {
                        let Some(off) = vaddr.checked_sub(ram_base) else {
                            bail_before_op!($idx, $op, FastBailoutReason::LoadAlignOrRam);
                        };
                        if !fast_ram_access_allowed(
                            vaddr,
                            off,
                            $align_mask,
                            $ram_max,
                            allow_misaligned,
                            ram_base,
                        ) {
                            bail_before_op!($idx, $op, FastBailoutReason::LoadAlignOrRam);
                        }
                        if pmp_enabled
                            && vaddr.wrapping_sub(bare_load_pmp[0].lo) >= bare_load_pmp[0].len
                            && vaddr.wrapping_sub(bare_load_pmp[1].lo) >= bare_load_pmp[1].len
                            && !slow_check_bare_data_pmp(
                                pmp_bank,
                                vaddr & !0xFFFu64,
                                ram_base,
                                effective_ram_len,
                                ram_page_aligned,
                                data_priv,
                                false,
                                &mut bare_load_pmp,
                                if DIAG {
                                    diag_stats.as_deref_mut()
                                } else {
                                    None
                                },
                            )
                        {
                            bail_before_op!($idx, $op);
                        }
                        off
                    }
                }};
                ($idx:expr, $op:expr, $ram_max:expr) => {{
                    let raw_vaddr =
                        regs[($op.rs1 & 31) as usize].wrapping_add($op.imm as i64 as u64);
                    let vaddr = if DATA_MASKED {
                        super::translation::apply_pointer_mask(raw_vaddr, data_pmlen, data_vs_paged)
                    } else {
                        raw_vaddr
                    };
                    if DATA_TRANSLATED {
                        let rel0 = vaddr.wrapping_sub(load_mini[0].va_base);
                        if rel0 < load_mini[0].span_len {
                            load_mini[0].out_base + rel0
                        } else {
                            let rel1 = vaddr.wrapping_sub(load_mini[1].va_base);
                            if rel1 < load_mini[1].span_len {
                                load_mini[1].out_base + rel1
                            } else {
                                let Some(off) = slow_translate_load::<DIAG>(
                                    &mut tlb,
                                    pmp_enabled.then_some(pmp_bank),
                                    vaddr,
                                    0,
                                    $ram_max,
                                    false,
                                    ram_base,
                                    effective_ram_len,
                                    ram_page_aligned,
                                    &data_key,
                                    &mut load_mini,
                                    if DIAG {
                                        diag_stats.as_deref_mut()
                                    } else {
                                        None
                                    },
                                ) else {
                                    bail_before_op!($idx, $op);
                                };
                                off
                            }
                        }
                    } else {
                        let Some(off) = vaddr.checked_sub(ram_base) else {
                            bail_before_op!($idx, $op, FastBailoutReason::LoadAlignOrRam);
                        };
                        if off > $ram_max {
                            bail_before_op!($idx, $op, FastBailoutReason::LoadAlignOrRam);
                        }
                        if pmp_enabled
                            && vaddr.wrapping_sub(bare_load_pmp[0].lo) >= bare_load_pmp[0].len
                            && vaddr.wrapping_sub(bare_load_pmp[1].lo) >= bare_load_pmp[1].len
                            && !slow_check_bare_data_pmp(
                                pmp_bank,
                                vaddr & !0xFFFu64,
                                ram_base,
                                effective_ram_len,
                                ram_page_aligned,
                                data_priv,
                                false,
                                &mut bare_load_pmp,
                                if DIAG {
                                    diag_stats.as_deref_mut()
                                } else {
                                    None
                                },
                            )
                        {
                            bail_before_op!($idx, $op);
                        }
                        off
                    }
                }};
            }

            // Translate a store VA -> `(ram_off, pt_write)`. Checks
            // architectural alignment BEFORE translation to preserve
            // misalignment-over-page-fault trap priority on legacy profiles;
            // under `Rva23Scalar` (`Zicclsm`), intra-page misaligned RAM stores
            // stay on the fast path while page-straddling stores bail out.
            macro_rules! store_ram_off {
                ($idx:expr, $op:expr, $align_mask:expr, $ram_max:expr) => {{
                    let raw_vaddr =
                        regs[($op.rs1 & 31) as usize].wrapping_add($op.imm as i64 as u64);
                    let vaddr = if DATA_MASKED {
                        super::translation::apply_pointer_mask(raw_vaddr, data_pmlen, data_vs_paged)
                    } else {
                        raw_vaddr
                    };
                    if DATA_TRANSLATED {
                        if (vaddr & $align_mask) != 0
                            && (!allow_misaligned
                                || ((vaddr & 0xFFFu64) + ($align_mask + 1)) > 4096)
                        {
                            bail_before_op!($idx, $op, FastBailoutReason::StoreAlignOrRam);
                        }
                        let rel0 = vaddr.wrapping_sub(store_mini[0].va_base);
                        if rel0 < store_mini[0].span_len {
                            (store_mini[0].out_base + rel0, false)
                        } else {
                            let rel1 = vaddr.wrapping_sub(store_mini[1].va_base);
                            if rel1 < store_mini[1].span_len {
                                (store_mini[1].out_base + rel1, false)
                            } else {
                                let Some(res) = slow_translate_store::<DIAG>(
                                    &mut tlb,
                                    pmp_enabled.then_some(pmp_bank),
                                    vaddr,
                                    $align_mask,
                                    $ram_max,
                                    allow_misaligned,
                                    ram_base,
                                    effective_ram_len,
                                    ram_page_aligned,
                                    &data_key,
                                    &mut store_mini,
                                    if DIAG {
                                        diag_stats.as_deref_mut()
                                    } else {
                                        None
                                    },
                                ) else {
                                    bail_before_op!($idx, $op);
                                };
                                res
                            }
                        }
                    } else {
                        let Some(off) = vaddr.checked_sub(ram_base) else {
                            bail_before_op!($idx, $op, FastBailoutReason::StoreAlignOrRam);
                        };
                        if !fast_ram_access_allowed(
                            vaddr,
                            off,
                            $align_mask,
                            $ram_max,
                            allow_misaligned,
                            ram_base,
                        ) {
                            bail_before_op!($idx, $op, FastBailoutReason::StoreAlignOrRam);
                        }
                        if pmp_enabled
                            && vaddr.wrapping_sub(bare_store_pmp[0].lo) >= bare_store_pmp[0].len
                            && vaddr.wrapping_sub(bare_store_pmp[1].lo) >= bare_store_pmp[1].len
                            && !slow_check_bare_data_pmp(
                                pmp_bank,
                                vaddr & !0xFFFu64,
                                ram_base,
                                effective_ram_len,
                                ram_page_aligned,
                                data_priv,
                                true,
                                &mut bare_store_pmp,
                                if DIAG {
                                    diag_stats.as_deref_mut()
                                } else {
                                    None
                                },
                            )
                        {
                            bail_before_op!($idx, $op);
                        }
                        (off, false)
                    }
                }};
                ($idx:expr, $op:expr, $ram_max:expr) => {{
                    let raw_vaddr =
                        regs[($op.rs1 & 31) as usize].wrapping_add($op.imm as i64 as u64);
                    let vaddr = if DATA_MASKED {
                        super::translation::apply_pointer_mask(raw_vaddr, data_pmlen, data_vs_paged)
                    } else {
                        raw_vaddr
                    };
                    if DATA_TRANSLATED {
                        let rel0 = vaddr.wrapping_sub(store_mini[0].va_base);
                        if rel0 < store_mini[0].span_len {
                            (store_mini[0].out_base + rel0, false)
                        } else {
                            let rel1 = vaddr.wrapping_sub(store_mini[1].va_base);
                            if rel1 < store_mini[1].span_len {
                                (store_mini[1].out_base + rel1, false)
                            } else {
                                let Some(res) = slow_translate_store::<DIAG>(
                                    &mut tlb,
                                    pmp_enabled.then_some(pmp_bank),
                                    vaddr,
                                    0,
                                    $ram_max,
                                    false,
                                    ram_base,
                                    effective_ram_len,
                                    ram_page_aligned,
                                    &data_key,
                                    &mut store_mini,
                                    if DIAG {
                                        diag_stats.as_deref_mut()
                                    } else {
                                        None
                                    },
                                ) else {
                                    bail_before_op!($idx, $op);
                                };
                                res
                            }
                        }
                    } else {
                        let Some(off) = vaddr.checked_sub(ram_base) else {
                            bail_before_op!($idx, $op, FastBailoutReason::StoreAlignOrRam);
                        };
                        if off > $ram_max {
                            bail_before_op!($idx, $op, FastBailoutReason::StoreAlignOrRam);
                        }
                        if pmp_enabled
                            && vaddr.wrapping_sub(bare_store_pmp[0].lo) >= bare_store_pmp[0].len
                            && vaddr.wrapping_sub(bare_store_pmp[1].lo) >= bare_store_pmp[1].len
                            && !slow_check_bare_data_pmp(
                                pmp_bank,
                                vaddr & !0xFFFu64,
                                ram_base,
                                effective_ram_len,
                                ram_page_aligned,
                                data_priv,
                                true,
                                &mut bare_store_pmp,
                                if DIAG {
                                    diag_stats.as_deref_mut()
                                } else {
                                    None
                                },
                            )
                        {
                            bail_before_op!($idx, $op);
                        }
                        (off, false)
                    }
                }};
            }

            // Post-store coherency check: retire the store and stop cleanly on
            // cached code-page SMC (including across virtual aliases), tracked
            // page-table page writes, RAM `tohost` writes, or remote LR
            // reservation invalidations (ADR-0006 §§3.1.4 & 3.4.3).
            macro_rules! finish_store {
                ($idx:expr, $op:expr, $off:expr, $width:expr, $pt_write:expr) => {{
                    wrote_ram = true;
                    let remote_inv = if track_writes {
                        record_write($off, $width as usize)
                    } else {
                        false
                    };
                    let smc = cache.page_is_cached(($off >> 12) as usize);
                    let tohost = overlaps_tohost($off, $width, tohost_off);
                    if smc || $pt_write || tohost || remote_inv {
                        if DIAG {
                            if let Some(s) = diag_stats.as_deref_mut() {
                                if tohost {
                                    s.record_bailout(FastBailoutReason::TohostStore);
                                } else if smc {
                                    s.record_bailout(FastBailoutReason::SmcAfterStore);
                                } else if $pt_write {
                                    s.record_bailout(FastBailoutReason::PtPageStore);
                                } else {
                                    s.record_bailout(FastBailoutReason::InternalGuard);
                                }
                            }
                        }
                        pc = block_pc.wrapping_add($op.pc_offset as u64 + $op.len as u64);
                        executed += ($idx + 1) as u64;
                        last_branch_taken = false;
                        last_len = $op.len;
                        hit_tohost = tohost;
                        invalidate_after = smc;
                        touched_pt_page = $pt_write;
                        break 'batch;
                    }
                }};
            }

            for (i, &op) in block.ops[..run_len].iter().enumerate() {
                macro_rules! set_rd {
                    ($v:expr) => {{
                        regs[(op.rd & 31) as usize] = $v;
                        regs[0] = 0;
                    }};
                }
                let r1 = regs[(op.rs1 & 31) as usize];
                let r2 = regs[(op.rs2 & 31) as usize];
                match op.kind {
                    FastOpKind::Addi => set_rd!(eval_add(r1, op.imm as i64 as u64)),
                    FastOpKind::Add => set_rd!(eval_add(r1, r2)),
                    FastOpKind::Sub => set_rd!(eval_sub(r1, r2)),
                    FastOpKind::Sll => set_rd!(eval_sll(r1, r2 as u32)),
                    FastOpKind::Slt => set_rd!(eval_slt(r1, r2)),
                    FastOpKind::Sltu => set_rd!(eval_sltu(r1, r2)),
                    FastOpKind::Xor => set_rd!(eval_xor(r1, r2)),
                    FastOpKind::Srl => set_rd!(eval_srl(r1, r2 as u32)),
                    FastOpKind::Sra => set_rd!(eval_sra(r1, r2 as u32)),
                    FastOpKind::Or => set_rd!(eval_or(r1, r2)),
                    FastOpKind::And => set_rd!(eval_and(r1, r2)),
                    FastOpKind::Addw => set_rd!(eval_addw(r1, r2)),
                    FastOpKind::Subw => set_rd!(eval_subw(r1, r2)),
                    FastOpKind::Sllw => set_rd!(eval_sllw(r1, r2 as u32)),
                    FastOpKind::Srlw => set_rd!(eval_srlw(r1, r2 as u32)),
                    FastOpKind::Sraw => set_rd!(eval_sraw(r1, r2 as u32)),
                    FastOpKind::Slti => set_rd!(eval_slt(r1, op.imm as i64 as u64)),
                    FastOpKind::Sltiu => set_rd!(eval_sltu(r1, op.imm as i64 as u64)),
                    FastOpKind::Xori => set_rd!(eval_xor(r1, op.imm as i64 as u64)),
                    FastOpKind::Ori => set_rd!(eval_or(r1, op.imm as i64 as u64)),
                    FastOpKind::Andi => set_rd!(eval_and(r1, op.imm as i64 as u64)),
                    FastOpKind::Slli => set_rd!(eval_sll(r1, op.imm as u32)),
                    FastOpKind::Srli => set_rd!(eval_srl(r1, op.imm as u32)),
                    FastOpKind::Srai => set_rd!(eval_sra(r1, op.imm as u32)),
                    FastOpKind::Addiw => set_rd!(eval_addw(r1, op.imm as i64 as u64)),
                    FastOpKind::Slliw => set_rd!(eval_sllw(r1, op.imm as u32)),
                    FastOpKind::Srliw => set_rd!(eval_srlw(r1, op.imm as u32)),
                    FastOpKind::Sraiw => set_rd!(eval_sraw(r1, op.imm as u32)),
                    FastOpKind::Lui => set_rd!(eval_lui(op.imm)),
                    FastOpKind::Auipc => {
                        let cur_pc = block_pc.wrapping_add(op.pc_offset as u64);
                        set_rd!(eval_auipc(cur_pc, op.imm));
                    }
                    FastOpKind::Mul => set_rd!(eval_mul(r1, r2)),
                    FastOpKind::Mulh => set_rd!(eval_mulh(r1, r2)),
                    FastOpKind::Mulhsu => set_rd!(eval_mulhsu(r1, r2)),
                    FastOpKind::Mulhu => set_rd!(eval_mulhu(r1, r2)),
                    FastOpKind::Div => set_rd!(eval_div(r1, r2)),
                    FastOpKind::Divu => set_rd!(eval_divu(r1, r2)),
                    FastOpKind::Rem => set_rd!(eval_rem(r1, r2)),
                    FastOpKind::Remu => set_rd!(eval_remu(r1, r2)),
                    FastOpKind::Mulw => set_rd!(eval_mulw(r1, r2)),
                    FastOpKind::Divw => set_rd!(eval_divw(r1, r2)),
                    FastOpKind::Divuw => set_rd!(eval_divuw(r1, r2)),
                    FastOpKind::Remw => set_rd!(eval_remw(r1, r2)),
                    FastOpKind::Remuw => set_rd!(eval_remuw(r1, r2)),
                    FastOpKind::Ld => {
                        let o = load_ram_off!(i, op, 7, ram_max_8) as usize;
                        set_rd!(u64::from_le_bytes(ram[o..o + 8].try_into().unwrap()));
                    }
                    FastOpKind::Lw => {
                        let o = load_ram_off!(i, op, 3, ram_max_4) as usize;
                        set_rd!(i32::from_le_bytes(ram[o..o + 4].try_into().unwrap()) as i64 as u64);
                    }
                    FastOpKind::Lwu => {
                        let o = load_ram_off!(i, op, 3, ram_max_4) as usize;
                        set_rd!(u32::from_le_bytes(ram[o..o + 4].try_into().unwrap()) as u64);
                    }
                    FastOpKind::Lh => {
                        let o = load_ram_off!(i, op, 1, ram_max_2) as usize;
                        set_rd!(i16::from_le_bytes([ram[o], ram[o + 1]]) as i64 as u64);
                    }
                    FastOpKind::Lhu => {
                        let o = load_ram_off!(i, op, 1, ram_max_2) as usize;
                        set_rd!(u16::from_le_bytes([ram[o], ram[o + 1]]) as u64);
                    }
                    FastOpKind::Lb => {
                        let o = load_ram_off!(i, op, ram_max_1) as usize;
                        set_rd!((ram[o] as i8) as i64 as u64);
                    }
                    FastOpKind::Lbu => {
                        let o = load_ram_off!(i, op, ram_max_1) as usize;
                        set_rd!(ram[o] as u64);
                    }
                    FastOpKind::Sd => {
                        let (off, pt_write) = store_ram_off!(i, op, 7, ram_max_8);
                        let o = off as usize;
                        ram[o..o + 8].copy_from_slice(&r2.to_le_bytes());
                        finish_store!(i, op, off, 8, pt_write);
                    }
                    FastOpKind::Sw => {
                        let (off, pt_write) = store_ram_off!(i, op, 3, ram_max_4);
                        let o = off as usize;
                        ram[o..o + 4].copy_from_slice(&(r2 as u32).to_le_bytes());
                        finish_store!(i, op, off, 4, pt_write);
                    }
                    FastOpKind::Sh => {
                        let (off, pt_write) = store_ram_off!(i, op, 1, ram_max_2);
                        let o = off as usize;
                        ram[o..o + 2].copy_from_slice(&(r2 as u16).to_le_bytes());
                        finish_store!(i, op, off, 2, pt_write);
                    }
                    FastOpKind::Sb => {
                        let (off, pt_write) = store_ram_off!(i, op, ram_max_1);
                        ram[off as usize] = r2 as u8;
                        finish_store!(i, op, off, 1, pt_write);
                    }
                    FastOpKind::Flw
                    | FastOpKind::Fld
                    | FastOpKind::Fsw
                    | FastOpKind::Fsd
                    | FastOpKind::FpCompute
                        if !FP_CAPABLE =>
                    {
                        bail_before_op!(i, op, FastBailoutReason::FpNotCapable);
                    }
                    FastOpKind::Flw => {
                        let off = load_ram_off!(i, op, 3, ram_max_4);
                        let o = off as usize;
                        let v = u32::from_le_bytes(ram[o..o + 4].try_into().unwrap());
                        fpr.write_u32(op.rd as usize, v);
                        fs_dirty = true;
                    }
                    FastOpKind::Fld => {
                        let off = load_ram_off!(i, op, 7, ram_max_8);
                        let o = off as usize;
                        let v = u64::from_le_bytes(ram[o..o + 8].try_into().unwrap());
                        fpr.write(op.rd as usize, Fpr::from_bits(v));
                        fs_dirty = true;
                    }
                    FastOpKind::Fsw => {
                        let (off, pt_write) = store_ram_off!(i, op, 3, ram_max_4);
                        let o = off as usize;
                        let v = fpr.read_raw_u32(op.rs2 as usize);
                        ram[o..o + 4].copy_from_slice(&v.to_le_bytes());
                        finish_store!(i, op, off, 4, pt_write);
                    }
                    FastOpKind::Fsd => {
                        let (off, pt_write) = store_ram_off!(i, op, 7, ram_max_8);
                        let o = off as usize;
                        let v = fpr.read(op.rs2 as usize).bits();
                        ram[o..o + 8].copy_from_slice(&v.to_le_bytes());
                        finish_store!(i, op, off, 8, pt_write);
                    }
                    FastOpKind::FpCompute => {
                        if !exec_fp_compute(op, regs, fpr, fcsr, &mut fs_dirty) {
                            bail_before_op!(i, op, FastBailoutReason::FpComputeBail);
                        }
                    }
                    FastOpKind::ExtScalar => {
                        let Some(val) = eval_fast_ext_scalar(op.rm, op.imm, r1, r2) else {
                            bail_before_op!(i, op, FastBailoutReason::ExtScalarBail);
                        };
                        set_rd!(val);
                    }
                    FastOpKind::ExtCall => {
                        let prev_len = if i > 0 { block.ops[i - 1].len } else { 0 };
                        pending_ext_call = Some((i, op, prev_len));
                        terminated_by_control = true;
                        break;
                    }
                    FastOpKind::Beq
                    | FastOpKind::Bne
                    | FastOpKind::Blt
                    | FastOpKind::Bge
                    | FastOpKind::Bltu
                    | FastOpKind::Bgeu => {
                        let taken = match op.kind {
                            FastOpKind::Beq => eval_branch_cond(0b000, r1, r2),
                            FastOpKind::Bne => eval_branch_cond(0b001, r1, r2),
                            FastOpKind::Blt => eval_branch_cond(0b100, r1, r2),
                            FastOpKind::Bge => eval_branch_cond(0b101, r1, r2),
                            FastOpKind::Bltu => eval_branch_cond(0b110, r1, r2),
                            FastOpKind::Bgeu => eval_branch_cond(0b111, r1, r2),
                            _ => unreachable!(),
                        };
                        let cur_pc = block_pc.wrapping_add(op.pc_offset as u64);
                        if taken {
                            let target = cur_pc.wrapping_add((op.imm as i64) as u64);
                            if target & ialign_mask != 0 {
                                bail_before_op!(i, op, FastBailoutReason::JumpTargetMisaligned);
                            }
                            pc = target;
                            last_branch_taken = true;
                        } else {
                            pc = cur_pc.wrapping_add(op.len as u64);
                            last_branch_taken = false;
                        }
                        last_len = op.len;
                        executed += (i + 1) as u64;
                        terminated_by_control = true;
                        break;
                    }
                    FastOpKind::Jal => {
                        let cur_pc = block_pc.wrapping_add(op.pc_offset as u64);
                        let target = cur_pc.wrapping_add((op.imm as i64) as u64);
                        if target & ialign_mask != 0 {
                            bail_before_op!(i, op, FastBailoutReason::JumpTargetMisaligned);
                        }
                        set_rd!(cur_pc.wrapping_add(op.len as u64));
                        pc = target;
                        last_branch_taken = true;
                        last_len = op.len;
                        executed += (i + 1) as u64;
                        terminated_by_control = true;
                        break;
                    }
                    FastOpKind::Jalr => {
                        let cur_pc = block_pc.wrapping_add(op.pc_offset as u64);
                        let target = r1.wrapping_add((op.imm as i64) as u64) & !1u64;
                        if target & ialign_mask != 0 {
                            bail_before_op!(i, op, FastBailoutReason::JumpTargetMisaligned);
                        }
                        set_rd!(cur_pc.wrapping_add(op.len as u64));
                        pc = target;
                        last_branch_taken = true;
                        last_len = op.len;
                        executed += (i + 1) as u64;
                        terminated_by_control = true;
                        break;
                    }
                }
            }

            if let Some((ext_idx_in_block, ext_op, prev_len)) = pending_ext_call {
                let cur_pc = block_pc.wrapping_add(ext_op.pc_offset as u64);
                match self.ext_call_in_batch(ext_op, cur_pc) {
                    ExtCallBatchAction::Continue {
                        next_pc,
                        branch_taken,
                        len,
                        end_batch,
                        invalidate_cache,
                        invalidate_tlb,
                    } => {
                        if DIAG {
                            if let Some(s) = diag_stats.as_deref_mut() {
                                s.extension_calls += 1;
                                if end_batch {
                                    s.record_bailout(FastBailoutReason::ExtCallEndBatch);
                                }
                            }
                        }
                        pc = next_pc;
                        last_branch_taken = branch_taken;
                        last_len = len;
                        executed += (ext_idx_in_block + 1) as u64;
                        if invalidate_cache {
                            invalidate_after = true;
                        }
                        if invalidate_tlb {
                            if let Some(tlb_ref) = tlb.as_deref_mut() {
                                tlb_ref.invalidate_all();
                            }
                        }
                        if end_batch {
                            break 'batch;
                        }
                    }
                    ExtCallBatchAction::BailBeforeOp => {
                        if DIAG {
                            if let Some(s) = diag_stats.as_deref_mut() {
                                s.extension_call_bailouts += 1;
                                s.record_bailout(FastBailoutReason::ExtCallBail);
                            }
                        }
                        pc = cur_pc;
                        executed += ext_idx_in_block as u64;
                        if ext_idx_in_block > 0 {
                            last_branch_taken = false;
                            last_len = prev_len;
                        }
                        break 'batch;
                    }
                }
            } else if !terminated_by_control {
                let last_op = block.ops[run_len - 1];
                pc = block_pc.wrapping_add(last_op.pc_offset as u64 + last_op.len as u64);
                executed += run_len as u64;
                last_branch_taken = false;
                last_len = last_op.len;
            }
        }

        if invalidate_after {
            if DIAG {
                if let Some(s) = diag_stats.as_deref_mut() {
                    s.record_cache_invalidation(CacheInvalidationReason::SmcAfterBatch);
                }
            }
            cache.invalidate();
        }
        if touched_pt_page {
            if let Some(tlb_ref) = tlb.as_deref_mut() {
                tlb_ref.invalidate_all();
            }
        }
        // Account for our own RAM writes so the next batch does not treat them
        // as external writes and spuriously invalidate the block cache.
        if wrote_ram {
            cache.ram_write_gen = ram_write_gen.wrapping_add(1);
        }
        if !FP_CAPABLE
            && executed == 0
            && cache.fp_hint
            && self.state.csr.has_fp()
            && self.state.csr.fp_state_not_off()
        {
            cache.fp_retry = true;
        }
        if DIAG {
            self.fast_stats = diag_stats;
        }
        self.fast_cache = Some(cache);
        if let Some(tlb) = tlb {
            self.software_tlb = Some(tlb);
        }

        if executed > 0 {
            self.state.pc = pc;
            self.state.branch_taken = last_branch_taken;
            self.state.instruction_length = last_len;
            self.state.regs[0] = 0;
            self.state.csr.add_retired_counters(executed);
            if FP_CAPABLE && fs_dirty {
                self.state.mark_fs_dirty();
            }
        }

        FastBatchOutcome {
            executed,
            hit_tohost,
            wrote_ram,
            preserve_tlb_write_gen: DATA_TRANSLATED && wrote_ram && !touched_pt_page,
        }
    }
}

#[inline(always)]
fn eval_fast_ext_scalar(rm: u8, imm: i32, r1: u64, r2: u64) -> Option<u64> {
    crate::ext::FastLoweredOp::eval_compact(rm, imm, r1, r2)
}

enum ExtCallBatchAction {
    Continue {
        next_pc: u64,
        branch_taken: bool,
        len: u8,
        end_batch: bool,
        invalidate_cache: bool,
        invalidate_tlb: bool,
    },
    BailBeforeOp,
}

impl RiscvCore {
    #[cold]
    #[inline(never)]
    fn ext_call_in_batch(&mut self, op: FastOp, cur_pc: u64) -> ExtCallBatchAction {
        let raw = op.imm as u32;
        let ext_index = usize::from(u16::from_le_bytes([op.rd, op.rs1]));
        let claim_index = u32::from_le_bytes([op.rs2, op.rs3, op.rm, 0]) as usize;
        let Some(registry) = self.extensions.as_ref() else {
            return ExtCallBatchAction::BailBeforeOp;
        };
        let Some(ext) = registry.extensions().get(ext_index) else {
            return ExtCallBatchAction::BailBeforeOp;
        };
        let Some(&claim) = ext.descriptor().encodings.get(claim_index) else {
            return ExtCallBatchAction::BailBeforeOp;
        };
        let matched = MatchedExtension {
            ext_index,
            claim_index,
            claim,
        };
        match self.attempt_extension(matched, cur_pc, raw, op.len, HostMemory::Denied) {
            ExtAttempt::Retired {
                next_pc,
                branch_taken,
                instruction_length,
                wrote_ram,
                invalidate_fast_cache,
                translation_epoch_changed,
                ..
            } => ExtCallBatchAction::Continue {
                next_pc,
                branch_taken,
                len: instruction_length,
                end_batch: invalidate_fast_cache || wrote_ram || translation_epoch_changed,
                invalidate_cache: invalidate_fast_cache,
                invalidate_tlb: translation_epoch_changed,
            },
            ExtAttempt::NotRetired(_) => ExtCallBatchAction::BailBeforeOp,
        }
    }
}

#[cfg(test)]
#[path = "fast_ext_call_tests.rs"]
mod ext_call_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_cache_scaled_4096_geometry_and_generation_invalidation() {
        const BASE: u64 = 0x8000_0000;
        const NUM_PAGES: usize = 64;
        const BLOCKS_PER_PAGE: usize = 64; // 64 pages × 64 blocks = 4096 slots (full coverage)
        let mut ram = vec![0u8; NUM_PAGES * 4096];
        // Populate every 4-byte slot with `addi x1, x1, 1` (0x0010_8093).
        let addi_insn = 0x0010_8093u32.to_le_bytes();
        for chunk in ram.as_chunks_mut::<4>().0 {
            chunk.copy_from_slice(&addi_insn);
        }

        let decoder = InstructionDecoder::new();
        let mut cache = FastBlockCache::new(IsaProfile::Rv64imafdc, BASE, ram.len(), 0);

        // Verify 4-byte-aligned blocks map bijectively across ALL 4096 slots
        // (64 pages × 64 blocks/page at 64-byte stride) with zero collisions.
        let mut seen = vec![false; CACHE_SIZE];
        for page in 0..NUM_PAGES {
            for b in 0..BLOCKS_PER_PAGE {
                let pa = BASE + (page as u64) * 4096 + (b as u64) * 64;
                let idx = FastBlockCache::slot_index(pa);
                assert!(
                    !seen[idx],
                    "unexpected collision at page={page} b={b} pa={pa:#x} idx={idx}"
                );
                seen[idx] = true;
                assert!(cache.build_block(idx, pa, &ram, &decoder, None, |_| false));
                assert_eq!(cache.blocks[idx].tag_pa, pa);
            }
        }
        assert!(
            seen.iter().all(|&used| used),
            "every one of the {CACHE_SIZE} slots must be visited"
        );
        assert!(cache.page_is_cached(0));
        assert!(cache.page_is_cached(NUM_PAGES - 1));

        // Same write_gen and pmp_epoch leaves all cached entries intact.
        cache.ensure_valid(IsaProfile::Rv64imafdc, BASE, ram.len(), 0, 0);
        assert!(
            cache.blocks.iter().all(|b| b.epoch == cache.epoch),
            "unchanged write_gen must preserve all 4096 cached blocks"
        );

        // Changed write_gen in `ensure_valid` invalidates all 4096 slots via epoch bump and clears page bits.
        cache.ensure_valid(IsaProfile::Rv64imafdc, BASE, ram.len(), 1, 0);
        assert!(
            cache.blocks.iter().all(|b| b.epoch != cache.epoch),
            "bumped write_gen must invalidate every cached block slot"
        );
        assert!(!cache.page_is_cached(0));
        assert!(!cache.page_is_cached(NUM_PAGES - 1));
    }

    #[test]
    fn block_cache_stops_before_32bit_straddle_at_page_0xffe_but_allows_16bit() {
        const BASE: u64 = 0x8000_0000;
        let mut ram = vec![0u8; 8192];
        // Put a 32-bit `addi x1, x1, 1` straddling offset 0xFFE..0x1002.
        let insn32 = 0x0010_8093u32.to_le_bytes();
        ram[0x0FFE..0x1002].copy_from_slice(&insn32);

        let decoder = InstructionDecoder::new();
        let mut cache = FastBlockCache::new(IsaProfile::Rv64imafdc, BASE, ram.len(), 0);
        assert!(
            !cache.build_block(0, BASE + 0x0FFE, &ram, &decoder, None, |_| false),
            "32-bit instruction straddling 0xFFE must not be cached"
        );

        // Now place a 16-bit compressed `c.addi x1, 1` (0x0085) at 0xFFE: fits
        // completely inside page 0 and must be accepted as a 1-op block.
        let insn16 = 0x0085u16.to_le_bytes();
        ram[0x0FFE..0x1000].copy_from_slice(&insn16);
        assert!(
            cache.build_block(0, BASE + 0x0FFE, &ram, &decoder, None, |_| false),
            "16-bit compressed instruction at 0xFFE fits in one 4 KiB page"
        );
        assert_eq!(cache.blocks[0].len, 1);
        assert_eq!(cache.blocks[0].ops[0].len, 2);
    }

    #[test]
    fn rva23_pause_hint_stays_inside_fast_block() {
        const BASE: u64 = 0x8000_0000;
        let mut ram = vec![0u8; 4096];
        // addi x1, x0, 1; pause (0x0100_000F); addi x2, x1, 2
        let words: [u32; 3] = [0x0010_0093, 0x0100_000F, 0x0020_8113];
        for (i, w) in words.iter().enumerate() {
            ram[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
        let decoder = InstructionDecoder::new();
        let mut cache = FastBlockCache::new(IsaProfile::Rva23Scalar, BASE, ram.len(), 0);
        assert!(cache.build_block(0, BASE, &ram, &decoder, None, |_| false));
        assert_eq!(
            cache.blocks[0].len, 3,
            "pause must stay inside the basic block rather than breaking it"
        );
    }

    #[test]
    fn fence_and_fence_tso_stay_inside_fast_block_while_fence_i_and_cbo_break() {
        const BASE: u64 = 0x8000_0000;
        let mut ram = vec![0u8; 4096];
        // addi x1, x0, 1; fence iorw, iorw; fence.tso; addi x2, x1, 2; fence.i; cbo.zero (x0)
        let words: [u32; 6] = [
            0x0010_0093,
            0x0FF0_000F,
            0x8330_000F,
            0x0020_8113,
            0x0000_100F,
            0x0040_200F,
        ];
        for (i, w) in words.iter().enumerate() {
            ram[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
        let decoder = InstructionDecoder::new();
        for profile in [IsaProfile::Rv64imafdc, IsaProfile::Rva23Scalar] {
            let mut cache = FastBlockCache::new(profile, BASE, ram.len(), 0);
            assert!(cache.build_block(0, BASE, &ram, &decoder, None, |_| false));
            assert_eq!(
                cache.blocks[0].len, 4,
                "fence and fence.tso must stay inside the basic block and stop before fence.i on {profile:?}"
            );
            // Starting directly on fence.i or cbo.zero must bail to single-step.
            assert!(!cache.build_block(1, BASE + 16, &ram, &decoder, None, |_| false));
            assert!(!cache.build_block(2, BASE + 20, &ram, &decoder, None, |_| false));
        }
    }

    #[test]
    fn fast_cache_note_hart_ram_write_preserves_non_code_and_invalidates_smc_and_wrap() {
        const BASE: u64 = 0x8000_0000;
        let mut ram = vec![0u8; 3 * 4096];
        ram[0..4].copy_from_slice(&0x0010_8093u32.to_le_bytes());
        let decoder = InstructionDecoder::new();
        let mut cache = FastBlockCache::new(IsaProfile::Rv64imafdc, BASE, ram.len(), 10);
        let idx = FastBlockCache::slot_index(BASE);
        assert!(cache.build_block(idx, BASE, &ram, &decoder, None, |_| false));
        assert!(cache.slot_matches(idx, BASE));

        // Non-code write on page 1 preserves cached block on page 0 and advances write_gen.
        cache.note_hart_ram_write(BASE + 4096 + 16, 8, 10, 11);
        assert!(cache.slot_matches(idx, BASE));
        assert_eq!(cache.ram_write_gen, 11);

        // Multi-write (e.g. cbo.zero) on page 2 preserves cached block on page 0.
        cache.note_hart_multi_ram_write(BASE + 2 * 4096, 64, None, 8, 11, 19);
        assert!(cache.slot_matches(idx, BASE));
        assert_eq!(cache.ram_write_gen, 19);

        // Unexpected write_gen jump (concurrent external write) invalidates.
        cache.note_hart_ram_write(BASE + 4096, 8, 19, 25);
        assert!(!cache.slot_matches(idx, BASE));
        assert_eq!(cache.ram_write_gen, 25);

        // Rebuild and verify SMC on cached page 0 invalidates (both single and multi-write).
        assert!(cache.build_block(idx, BASE, &ram, &decoder, None, |_| false));
        cache.note_hart_ram_write(BASE + 4, 4, 25, 26);
        assert!(!cache.slot_matches(idx, BASE));

        assert!(cache.build_block(idx, BASE, &ram, &decoder, None, |_| false));
        cache.note_hart_multi_ram_write(BASE + 4096, 4, Some((BASE + 8, 4)), 2, 26, 28);
        assert!(!cache.slot_matches(idx, BASE));

        // Epoch wraparound from u32::MAX to 1 invalidates every slot cleanly.
        cache.epoch = u32::MAX;
        assert!(cache.build_block(idx, BASE, &ram, &decoder, None, |_| false));
        assert!(cache.slot_matches(idx, BASE));
        cache.invalidate();
        assert_eq!(cache.epoch, 1);
        assert!(!cache.slot_matches(idx, BASE));
    }

    #[test]
    fn rva23_fast_batch_handles_intrapage_misaligned_and_bails_on_straddle() {
        use crate::memory::{MemoryInterface, SimpleMemory};
        use std::sync::{Arc, Mutex};

        const BASE: u64 = 0x8000_0000;
        let mem = Arc::new(Mutex::new(SimpleMemory::new(2 * 4096)));
        // Program at 0x8000_0000:
        //   0: auipc x1, 1            (x1 = BASE + 0x1000)
        //   4: addi x2, x0, 0x55      (x2 = 0x55)
        //   8: sw   x2, 3(x1)         (intra-page misaligned store at page1 + 3)
        //  12: lw   x3, 3(x1)         (intra-page misaligned load at page1 + 3)
        //  16: sw   x2, -2(x1)        (page-straddling misaligned store at page0 + 0xFFE..0x1002 -> must bail!)
        let prog: [u32; 5] = [
            0x0000_1097,
            0x0550_0113,
            0x0020_A1A3,
            0x0030_A183,
            0xFE20_AF23,
        ];
        {
            let mut g = mem.lock().unwrap();
            for (i, w) in prog.iter().enumerate() {
                g.write_word((i * 4) as u64, *w).unwrap();
            }
        }

        // Under Rva23Scalar: first 4 ops execute in the fast batch, 5th (page-straddle) bails.
        let mut rva_core = RiscvCore::new(mem.clone(), mem.clone());
        rva_core.isa = IsaProfile::Rva23Scalar;
        rva_core.reset(BASE, BASE);
        let out = mem
            .lock()
            .unwrap()
            .with_fast_slice(|slice, track, wgen, rec| {
                let out = rva_core.run_fast_batch_on_ram(
                    FastRamSlice {
                        bytes: slice,
                        base: BASE,
                        write_gen: wgen,
                        tohost_offset: None,
                        track_writes: track,
                    },
                    16,
                    |off, len| rec.record(off, len),
                );
                (out, out.wrote_ram)
            });
        assert_eq!(out.executed, 4);
        assert_eq!(rva_core.state().regs[3], 0x55);
        assert_eq!(rva_core.state().pc, BASE + 16);

        // Under legacy Rv64imafdc: stops BEFORE op 2 (the first misaligned store).
        let mut gc_core = RiscvCore::new(mem.clone(), mem.clone());
        gc_core.isa = IsaProfile::Rv64imafdc;
        gc_core.reset(BASE, BASE);
        let out_gc = mem
            .lock()
            .unwrap()
            .with_fast_slice(|slice, track, wgen, rec| {
                let out = gc_core.run_fast_batch_on_ram(
                    FastRamSlice {
                        bytes: slice,
                        base: BASE,
                        write_gen: wgen,
                        tohost_offset: None,
                        track_writes: track,
                    },
                    16,
                    |off, len| rec.record(off, len),
                );
                (out, out.wrote_ram)
            });
        assert_eq!(out_gc.executed, 2);
        assert_eq!(gc_core.state().pc, BASE + 8);
    }

    #[test]
    fn fast_ram_access_allowed_enforces_storage_alignment_for_rva23() {
        // Naturally aligned LD/SD on unaligned ram_base=0x8000_0004 must bail even with RVA23.
        assert!(!fast_ram_access_allowed(
            0x8000_0008,
            4,
            7,
            0x1000,
            true,
            0x8000_0004
        ));
        // Naturally aligned LW/SW on ram_base=0x8000_0004 is storage-aligned and allowed.
        assert!(fast_ram_access_allowed(
            0x8000_0008,
            4,
            3,
            0x1000,
            true,
            0x8000_0004
        ));
        // Guest-misaligned LD/SD on ram_base=0x8000_0002 must bail (single-step 4B sub-chunk faults).
        assert!(!fast_ram_access_allowed(
            0x8000_0004,
            2,
            7,
            0x1000,
            true,
            0x8000_0002
        ));
        // Aligned ram_base=0x8000_0008: intra-page misaligned allowed, storage-page-straddling bails.
        assert!(fast_ram_access_allowed(
            0x8000_000b,
            3,
            7,
            0x2000,
            true,
            0x8000_0008
        ));
        assert!(!fast_ram_access_allowed(
            0x8000_1004,
            0x0ffc,
            7,
            0x2000,
            true,
            0x8000_0008
        ));
        // Legacy profile always rejects misaligned guest addresses.
        assert!(!fast_ram_access_allowed(
            0x8000_0003,
            3,
            7,
            0x2000,
            false,
            0x8000_0000
        ));
    }

    #[test]
    fn invalidate_overlapping_cached_pages_handles_high_ram_base_without_overflow() {
        let ram_base = 0xFFFF_FFFF_FFFF_F800u64;
        let mut cache = FastBlockCache::new(IsaProfile::Rva23Scalar, ram_base, 0x1000, 1);

        let block_pa = ram_base + 0x100;
        let idx = FastBlockCache::slot_index(block_pa);
        cache.blocks[idx].epoch = cache.epoch;
        cache.blocks[idx].tag_pa = block_pa;
        cache.mark_page_cached(0);

        // Must not overflow `page_start + off` at off == 0x800 and must invalidate the block.
        cache.note_hart_ram_write_spans(&[(block_pa, 4)], 1, 2);
        assert_ne!(cache.blocks[idx].epoch, cache.epoch);
        assert_eq!(cache.ram_write_gen, 2);

        // Zero-length span in `note_hart_ram_write_spans` must not satisfy `expected`.
        cache.blocks[idx].epoch = cache.epoch;
        cache.blocks[idx].tag_pa = block_pa;
        cache.mark_page_cached(0);
        let epoch_before = cache.epoch;
        cache.note_hart_ram_write_spans(&[(block_pa, 0)], 2, 3);
        assert_ne!(cache.epoch, epoch_before);
        assert_eq!(cache.ram_write_gen, 3);
    }
}
