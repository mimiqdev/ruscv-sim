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

use super::translation::{AccessKind, SoftwareTlb};
use super::{CoreState, PrivilegeMode, RiscvCore};
use crate::csr::mstatus;
use crate::decode::{
    DecodedInstruction, FpFormat, FpOp, Funct3, InstructionDecoder, IntWidth, Opcode,
};
use crate::fpu::arith::{self, FpFlags, Rounding};
use crate::fpu::{Fcsr, Fpr, FpuRegisterFile};
use crate::isa::rv64c::{CompressedDecoder, ZcaProfile};
use crate::machine::IsaProfile;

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
    // Scalar floating-point loads/stores (RV64F/D + Zfhmin + compressed Zcd)
    Flh,
    Flw,
    Fld,
    Fsh,
    Fsw,
    Fsd,
    // Scalar floating-point compute / convert / compare / classify / GPR move
    // (dispatched out-of-line via `FpSubOp` stored in `FastOp.imm`)
    FpCompute,
    // RVA23 scalar pure-register ALU / bit-manip / conditional / Zimop
    // (`Rva23IntOp` tag in `FastOp.rm`, optional shamt in `FastOp.imm`)
    Rva23Int,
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
        )
    }
}

/// Sub-operation tag for `FastOpKind::FpCompute`, stored in `FastOp.imm`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum FpSubOp {
    // Single-precision arithmetic
    FaddS = 0,
    FsubS = 1,
    FmulS = 2,
    FdivS = 3,
    FsqrtS = 4,
    // Double-precision arithmetic
    FaddD = 5,
    FsubD = 6,
    FmulD = 7,
    FdivD = 8,
    FsqrtD = 9,
    // Single-precision FMA
    FmaddS = 10,
    FmsubS = 11,
    FnmsubS = 12,
    FnmaddS = 13,
    // Double-precision FMA
    FmaddD = 14,
    FmsubD = 15,
    FnmsubD = 16,
    FnmaddD = 17,
    // Sign injection
    FsgnjS = 18,
    FsgnjnS = 19,
    FsgnjxS = 20,
    FsgnjD = 21,
    FsgnjnD = 22,
    FsgnjxD = 23,
    // Min / Max
    FminS = 24,
    FmaxS = 25,
    FminD = 26,
    FmaxD = 27,
    // Compare (writes GPR)
    FeqS = 28,
    FltS = 29,
    FleS = 30,
    FeqD = 31,
    FltD = 32,
    FleD = 33,
    // Classify (writes GPR, never alters FS)
    FclassS = 34,
    FclassD = 35,
    // FP -> integer conversions (writes GPR)
    FcvtWS = 36,
    FcvtWuS = 37,
    FcvtLS = 38,
    FcvtLuS = 39,
    FcvtWD = 40,
    FcvtWuD = 41,
    FcvtLD = 42,
    FcvtLuD = 43,
    // Integer -> FP conversions (writes FPR)
    FcvtSW = 44,
    FcvtSWu = 45,
    FcvtSL = 46,
    FcvtSLu = 47,
    FcvtDW = 48,
    FcvtDWu = 49,
    FcvtDL = 50,
    FcvtDLu = 51,
    // Format conversions
    FcvtSD = 52,
    FcvtDS = 53,
    // Bitwise GPR <-> FPR moves
    FmvXW = 54,
    FmvXD = 55,
    FmvWX = 56,
    FmvDX = 57,
    // Zfa
    FliS = 58,
    FliD = 59,
    FminmS = 60,
    FmaxmS = 61,
    FminmD = 62,
    FmaxmD = 63,
    FroundS = 64,
    FroundNxS = 65,
    FroundD = 66,
    FroundNxD = 67,
    FcvtModWD = 68,
    FleqS = 69,
    FltqS = 70,
    FleqD = 71,
    FltqD = 72,
    // Zfhmin
    FcvtSH = 73,
    FcvtDH = 74,
    FcvtHS = 75,
    FcvtHD = 76,
    FmvXH = 77,
    FmvHX = 78,
}

impl FpSubOp {
    #[inline]
    const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::FaddS),
            1 => Some(Self::FsubS),
            2 => Some(Self::FmulS),
            3 => Some(Self::FdivS),
            4 => Some(Self::FsqrtS),
            5 => Some(Self::FaddD),
            6 => Some(Self::FsubD),
            7 => Some(Self::FmulD),
            8 => Some(Self::FdivD),
            9 => Some(Self::FsqrtD),
            10 => Some(Self::FmaddS),
            11 => Some(Self::FmsubS),
            12 => Some(Self::FnmsubS),
            13 => Some(Self::FnmaddS),
            14 => Some(Self::FmaddD),
            15 => Some(Self::FmsubD),
            16 => Some(Self::FnmsubD),
            17 => Some(Self::FnmaddD),
            18 => Some(Self::FsgnjS),
            19 => Some(Self::FsgnjnS),
            20 => Some(Self::FsgnjxS),
            21 => Some(Self::FsgnjD),
            22 => Some(Self::FsgnjnD),
            23 => Some(Self::FsgnjxD),
            24 => Some(Self::FminS),
            25 => Some(Self::FmaxS),
            26 => Some(Self::FminD),
            27 => Some(Self::FmaxD),
            28 => Some(Self::FeqS),
            29 => Some(Self::FltS),
            30 => Some(Self::FleS),
            31 => Some(Self::FeqD),
            32 => Some(Self::FltD),
            33 => Some(Self::FleD),
            34 => Some(Self::FclassS),
            35 => Some(Self::FclassD),
            36 => Some(Self::FcvtWS),
            37 => Some(Self::FcvtWuS),
            38 => Some(Self::FcvtLS),
            39 => Some(Self::FcvtLuS),
            40 => Some(Self::FcvtWD),
            41 => Some(Self::FcvtWuD),
            42 => Some(Self::FcvtLD),
            43 => Some(Self::FcvtLuD),
            44 => Some(Self::FcvtSW),
            45 => Some(Self::FcvtSWu),
            46 => Some(Self::FcvtSL),
            47 => Some(Self::FcvtSLu),
            48 => Some(Self::FcvtDW),
            49 => Some(Self::FcvtDWu),
            50 => Some(Self::FcvtDL),
            51 => Some(Self::FcvtDLu),
            52 => Some(Self::FcvtSD),
            53 => Some(Self::FcvtDS),
            54 => Some(Self::FmvXW),
            55 => Some(Self::FmvXD),
            56 => Some(Self::FmvWX),
            57 => Some(Self::FmvDX),
            58 => Some(Self::FliS),
            59 => Some(Self::FliD),
            60 => Some(Self::FminmS),
            61 => Some(Self::FmaxmS),
            62 => Some(Self::FminmD),
            63 => Some(Self::FmaxmD),
            64 => Some(Self::FroundS),
            65 => Some(Self::FroundNxS),
            66 => Some(Self::FroundD),
            67 => Some(Self::FroundNxD),
            68 => Some(Self::FcvtModWD),
            69 => Some(Self::FleqS),
            70 => Some(Self::FltqS),
            71 => Some(Self::FleqD),
            72 => Some(Self::FltqD),
            73 => Some(Self::FcvtSH),
            74 => Some(Self::FcvtDH),
            75 => Some(Self::FcvtHS),
            76 => Some(Self::FcvtHD),
            77 => Some(Self::FmvXH),
            78 => Some(Self::FmvHX),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
#[repr(C)]
struct FastOp {
    imm: i32,
    kind: FastOpKind,
    rd: u8,
    rs1: u8,
    rs2: u8,
    len: u8,
    pc_offset: u8,
    rs3: u8,
    rm: u8,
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
    /// Physical address of the first instruction in this basic block
    /// (`EMPTY_TAG` when empty/invalid).
    tag_pa: u64,
    len: u8,
    ops: [FastOp; MAX_BLOCK_OPS],
}

impl FastBlock {
    const EMPTY: Self = Self {
        tag_pa: EMPTY_TAG,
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
    ram_base: u64,
    ram_size: usize,
    ram_write_gen: u64,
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
            ram_base,
            ram_size,
            ram_write_gen,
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

    #[inline]
    pub(crate) fn invalidate(&mut self) {
        for block in self.blocks.iter_mut() {
            block.tag_pa = EMPTY_TAG;
        }
        self.cached_pages.fill(0);
        self.fp_hint = false;
        self.fp_retry = false;
    }

    #[inline]
    fn ensure_valid(&mut self, isa: IsaProfile, ram_base: u64, ram_size: usize, write_gen: u64) {
        if self.isa != isa || self.ram_base != ram_base || self.ram_size != ram_size {
            self.isa = isa;
            self.ram_base = ram_base;
            self.ram_size = ram_size;
            let num_pages = ram_size.div_ceil(4096);
            let words = num_pages.div_ceil(64);
            self.cached_pages.resize(words, 0);
            self.invalidate();
            self.ram_write_gen = write_gen;
        } else if self.ram_write_gen != write_gen {
            self.invalidate();
            self.ram_write_gen = write_gen;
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
    #[cold]
    #[inline(never)]
    fn build_block(
        &mut self,
        slot_idx: usize,
        start_pa: u64,
        ram: &[u8],
        decoder: &InstructionDecoder,
        is_illegal: impl Fn(&DecodedInstruction) -> bool,
    ) -> bool {
        let Some(start_off) = start_pa.checked_sub(self.ram_base) else {
            return false;
        };
        let eff_len = (u64::MAX - self.ram_base)
            .checked_add(1)
            .map_or(ram.len(), |max_span| {
                max_span.min(ram.len() as u64) as usize
            });
        let fetch_align_mask = (self.isa.ialign_bytes() - 1) as usize;
        if start_off >= eff_len as u64
            || (start_pa as usize & fetch_align_mask) != 0
            || (start_off as usize & fetch_align_mask) != 0
        {
            return false;
        }
        let allows_compressed = self.isa.allows_compressed();
        let rva23_scalar = self.isa.has_rva23_scalar();
        let compressed_decoder = if self.isa.has_zcd() {
            CompressedDecoder::with_profile(ZcaProfile::Zcd).with_rva23_scalar(rva23_scalar)
        } else {
            CompressedDecoder::new()
        };

        let start_pa_page_off = (start_pa & 0xFFF) as usize;
        let start_off_page = start_off >> 12;
        let start_off_page_off = (start_off & 0xFFF) as usize;
        let mut ops = [FastOp::NOP; MAX_BLOCK_OPS];
        let mut count = 0usize;
        let mut byte_off = 0usize;

        while count < MAX_BLOCK_OPS {
            let cur_off = start_off as usize + byte_off;
            // Stay strictly within one architectural 4 KiB page, one storage
            // 4 KiB page (for `cached_pages`), and within non-wrapping RAM.
            if start_pa_page_off + byte_off + 2 > 4096
                || start_off_page_off + byte_off + 2 > 4096
                || cur_off + 2 > eff_len
            {
                break;
            }
            let parcel = u16::from_le_bytes([ram[cur_off], ram[cur_off + 1]]);
            let (decoded, instr_len) = if allows_compressed && (parcel & 0b11 != 0b11) {
                match compressed_decoder.decode_16bit(parcel) {
                    Ok(d) => (d, 2u8),
                    Err(_) => break,
                }
            } else {
                // Keep 32-bit instructions strictly inside the same 4 KiB page
                // so any instruction at offset `0xFFE` translates both parcels
                // independently in single-step.
                if start_pa_page_off + byte_off + 4 > 4096
                    || start_off_page_off + byte_off + 4 > 4096
                    || cur_off + 4 > eff_len
                {
                    break;
                }
                let word = u32::from_le_bytes([
                    ram[cur_off],
                    ram[cur_off + 1],
                    ram[cur_off + 2],
                    ram[cur_off + 3],
                ]);
                match decoder.decode_with_rva23(word, rva23_scalar) {
                    Ok(d) => (d, 4u8),
                    Err(_) => break,
                }
            };

            if is_illegal(&decoded) {
                break;
            }
            let Some(op) = lower_decoded(&decoded, instr_len, byte_off as u8, rva23_scalar) else {
                break;
            };
            if matches!(
                op.kind,
                FastOpKind::Flh
                    | FastOpKind::Flw
                    | FastOpKind::Fld
                    | FastOpKind::Fsh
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
            return false;
        }

        self.blocks[slot_idx] = FastBlock {
            tag_pa: start_pa,
            len: count as u8,
            ops,
        };
        self.mark_page_cached(start_off_page as usize);
        true
    }
}

/// Lower a validated `DecodedInstruction` into a compact `FastOp`.
/// Returns `None` for opcodes that stay on the exact single-step path.
fn lower_decoded(
    instr: &DecodedInstruction,
    len: u8,
    pc_offset: u8,
    rva23_scalar: bool,
) -> Option<FastOp> {
    let rd = instr.rd.unwrap_or(0);
    let rs1 = instr.rs1.unwrap_or(0);
    let rs2 = instr.rs2.unwrap_or(0);
    let mut rs3 = 0u8;
    let mut rm = 0u8;

    if rva23_scalar {
        if let Some(rva_op) = crate::isa::rva23::decode_rva23_int(instr) {
            let (tag, imm) = rva_op.encode_fast()?;
            return Some(FastOp {
                imm,
                kind: FastOpKind::Rva23Int,
                rd,
                rs1,
                rs2,
                len,
                pc_offset,
                rs3: 0,
                rm: tag,
            });
        }
    }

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
                FpFormat::Half => FastOpKind::Flh,
                FpFormat::Single => FastOpKind::Flw,
                FpFormat::Double => FastOpKind::Fld,
            };
            (kind, sext)
        }
        Opcode::StoreFp => {
            let fp = instr.fp.as_ref()?;
            let raw_imm = instr.imm?;
            let sext = (raw_imm as i32) << 20 >> 20;
            let kind = match fp.fmt {
                FpFormat::Half => FastOpKind::Fsh,
                FpFormat::Single => FastOpKind::Fsw,
                FpFormat::Double => FastOpKind::Fsd,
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
                (FpOp::MoveToGpr, FpFormat::Half) => FpSubOp::FmvXH,
                (FpOp::MoveToGpr, FpFormat::Single) => FpSubOp::FmvXW,
                (FpOp::MoveToGpr, FpFormat::Double) => FpSubOp::FmvXD,
                (FpOp::MoveFromGpr, FpFormat::Half) => FpSubOp::FmvHX,
                (FpOp::MoveFromGpr, FpFormat::Single) => FpSubOp::FmvWX,
                (FpOp::MoveFromGpr, FpFormat::Double) => FpSubOp::FmvDX,
                (FpOp::Fli, FpFormat::Single) => FpSubOp::FliS,
                (FpOp::Fli, FpFormat::Double) => FpSubOp::FliD,
                (FpOp::Minm, FpFormat::Single) => FpSubOp::FminmS,
                (FpOp::Maxm, FpFormat::Single) => FpSubOp::FmaxmS,
                (FpOp::Minm, FpFormat::Double) => FpSubOp::FminmD,
                (FpOp::Maxm, FpFormat::Double) => FpSubOp::FmaxmD,
                (FpOp::Round, FpFormat::Single) => FpSubOp::FroundS,
                (FpOp::RoundNx, FpFormat::Single) => FpSubOp::FroundNxS,
                (FpOp::Round, FpFormat::Double) => FpSubOp::FroundD,
                (FpOp::RoundNx, FpFormat::Double) => FpSubOp::FroundNxD,
                (FpOp::CvtModW, FpFormat::Double) => FpSubOp::FcvtModWD,
                (FpOp::Leq, FpFormat::Single) => FpSubOp::FleqS,
                (FpOp::Ltq, FpFormat::Single) => FpSubOp::FltqS,
                (FpOp::Leq, FpFormat::Double) => FpSubOp::FleqD,
                (FpOp::Ltq, FpFormat::Double) => FpSubOp::FltqD,
                (FpOp::CvtHalfToSingle, FpFormat::Single) => FpSubOp::FcvtSH,
                (FpOp::CvtHalfToDouble, FpFormat::Double) => FpSubOp::FcvtDH,
                (FpOp::CvtSingleToHalf, FpFormat::Half) => FpSubOp::FcvtHS,
                (FpOp::CvtDoubleToHalf, FpFormat::Half) => FpSubOp::FcvtHD,
                _ => return None,
            };
            (FastOpKind::FpCompute, sub as u8 as i32)
        }
        Opcode::MiscMem if rva23_scalar && instr.raw == 0x0100_000F => {
            // `Zihintpause` (`pause`): architectural no-op in the native block cache.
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

/// Execute one non-memory scalar RV64F/D instruction inside a fast batch.
///
/// Reuses the exact bit-exact `crate::fpu::arith` core, NaN-boxing rules,
/// sticky `fcsr.fflags` accrual, `x0` clamping, and `mstatus.FS` Dirty rule
/// (`*fs_dirty = true` only on FPR writes or nonzero flag accruals).
///
/// Returns `false` without mutating any architectural state when a dynamic
/// rounding mode (`rm == 7`) resolves to a reserved `fcsr.frm` value (`5..=7`),
/// causing the caller to bail cleanly to single-step for `IllegalInstruction`.
#[cold]
#[inline(never)]
fn exec_fp_compute(
    op: FastOp,
    regs: &mut [u64; 32],
    fpr: &mut FpuRegisterFile,
    fcsr: &mut Fcsr,
    fs_dirty: &mut bool,
) -> bool {
    let Some(sub) = FpSubOp::from_u8(op.imm as u8) else {
        return false;
    };
    let rd = op.rd as usize;
    let rs1 = op.rs1 as usize;
    let rs2 = op.rs2 as usize;
    let rs3 = op.rs3 as usize;

    #[inline(always)]
    fn resolve_rm(raw_rm: u8, fcsr: &Fcsr) -> Option<Rounding> {
        let resolved = if raw_rm == 7 { fcsr.frm_bits() } else { raw_rm };
        Rounding::from_encoding(resolved)
    }

    #[inline(always)]
    fn accrue(fcsr: &mut Fcsr, fs_dirty: &mut bool, flags: FpFlags) {
        if !flags.is_empty() {
            fcsr.write_flags_bits(fcsr.flags_bits() | flags.bits());
            *fs_dirty = true;
        }
    }

    #[inline(always)]
    fn write_single(fpr: &mut FpuRegisterFile, fs_dirty: &mut bool, rd: usize, result: u32) {
        fpr.write_u32(rd, result);
        *fs_dirty = true;
    }

    #[inline(always)]
    fn write_double(fpr: &mut FpuRegisterFile, fs_dirty: &mut bool, rd: usize, result: u64) {
        fpr.write(rd, Fpr::from_bits(result));
        *fs_dirty = true;
    }

    match sub {
        FpSubOp::FaddS | FpSubOp::FsubS | FpSubOp::FmulS | FpSubOp::FdivS | FpSubOp::FsqrtS => {
            let Some(rm) = resolve_rm(op.rm, fcsr) else {
                return false;
            };
            let a = fpr.read_single_bits(rs1);
            let (result, flags) = match sub {
                FpSubOp::FaddS => arith::single::add(a, fpr.read_single_bits(rs2), rm),
                FpSubOp::FsubS => arith::single::sub(a, fpr.read_single_bits(rs2), rm),
                FpSubOp::FmulS => arith::single::mul(a, fpr.read_single_bits(rs2), rm),
                FpSubOp::FdivS => arith::single::div(a, fpr.read_single_bits(rs2), rm),
                _ => arith::single::sqrt(a, rm),
            };
            write_single(fpr, fs_dirty, rd, result);
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FaddD | FpSubOp::FsubD | FpSubOp::FmulD | FpSubOp::FdivD | FpSubOp::FsqrtD => {
            let Some(rm) = resolve_rm(op.rm, fcsr) else {
                return false;
            };
            let a = fpr.read(rs1).bits();
            let (result, flags) = match sub {
                FpSubOp::FaddD => arith::double::add(a, fpr.read(rs2).bits(), rm),
                FpSubOp::FsubD => arith::double::sub(a, fpr.read(rs2).bits(), rm),
                FpSubOp::FmulD => arith::double::mul(a, fpr.read(rs2).bits(), rm),
                FpSubOp::FdivD => arith::double::div(a, fpr.read(rs2).bits(), rm),
                _ => arith::double::sqrt(a, rm),
            };
            write_double(fpr, fs_dirty, rd, result);
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FmaddS | FpSubOp::FmsubS | FpSubOp::FnmsubS | FpSubOp::FnmaddS => {
            let Some(rm) = resolve_rm(op.rm, fcsr) else {
                return false;
            };
            let (a, b, c) = (
                fpr.read_single_bits(rs1),
                fpr.read_single_bits(rs2),
                fpr.read_single_bits(rs3),
            );
            let (result, flags) = match sub {
                FpSubOp::FmaddS => arith::single::fmadd(a, b, c, rm),
                FpSubOp::FmsubS => arith::single::fmsub(a, b, c, rm),
                FpSubOp::FnmsubS => arith::single::fnmsub(a, b, c, rm),
                _ => arith::single::fnmadd(a, b, c, rm),
            };
            write_single(fpr, fs_dirty, rd, result);
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FmaddD | FpSubOp::FmsubD | FpSubOp::FnmsubD | FpSubOp::FnmaddD => {
            let Some(rm) = resolve_rm(op.rm, fcsr) else {
                return false;
            };
            let (a, b, c) = (
                fpr.read(rs1).bits(),
                fpr.read(rs2).bits(),
                fpr.read(rs3).bits(),
            );
            let (result, flags) = match sub {
                FpSubOp::FmaddD => arith::double::fmadd(a, b, c, rm),
                FpSubOp::FmsubD => arith::double::fmsub(a, b, c, rm),
                FpSubOp::FnmsubD => arith::double::fnmsub(a, b, c, rm),
                _ => arith::double::fnmadd(a, b, c, rm),
            };
            write_double(fpr, fs_dirty, rd, result);
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FsgnjS | FpSubOp::FsgnjnS | FpSubOp::FsgnjxS => {
            let (a, b) = (fpr.read_single_bits(rs1), fpr.read_single_bits(rs2));
            let result = match sub {
                FpSubOp::FsgnjS => arith::single::fsgnj(a, b),
                FpSubOp::FsgnjnS => arith::single::fsgnjn(a, b),
                _ => arith::single::fsgnjx(a, b),
            };
            write_single(fpr, fs_dirty, rd, result);
        }
        FpSubOp::FsgnjD | FpSubOp::FsgnjnD | FpSubOp::FsgnjxD => {
            let (a, b) = (fpr.read(rs1).bits(), fpr.read(rs2).bits());
            let result = match sub {
                FpSubOp::FsgnjD => arith::double::fsgnj(a, b),
                FpSubOp::FsgnjnD => arith::double::fsgnjn(a, b),
                _ => arith::double::fsgnjx(a, b),
            };
            write_double(fpr, fs_dirty, rd, result);
        }
        FpSubOp::FminS | FpSubOp::FmaxS => {
            let (a, b) = (fpr.read_single_bits(rs1), fpr.read_single_bits(rs2));
            let (result, flags) = if sub == FpSubOp::FminS {
                arith::single::min(a, b)
            } else {
                arith::single::max(a, b)
            };
            write_single(fpr, fs_dirty, rd, result);
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FminD | FpSubOp::FmaxD => {
            let (a, b) = (fpr.read(rs1).bits(), fpr.read(rs2).bits());
            let (result, flags) = if sub == FpSubOp::FminD {
                arith::double::min(a, b)
            } else {
                arith::double::max(a, b)
            };
            write_double(fpr, fs_dirty, rd, result);
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FeqS | FpSubOp::FltS | FpSubOp::FleS => {
            let (a, b) = (fpr.read_single_bits(rs1), fpr.read_single_bits(rs2));
            let (value, flags) = match sub {
                FpSubOp::FeqS => arith::single::eq(a, b),
                FpSubOp::FltS => arith::single::lt(a, b),
                _ => arith::single::le(a, b),
            };
            regs[rd] = u64::from(value);
            regs[0] = 0;
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FeqD | FpSubOp::FltD | FpSubOp::FleD => {
            let (a, b) = (fpr.read(rs1).bits(), fpr.read(rs2).bits());
            let (value, flags) = match sub {
                FpSubOp::FeqD => arith::double::eq(a, b),
                FpSubOp::FltD => arith::double::lt(a, b),
                _ => arith::double::le(a, b),
            };
            regs[rd] = u64::from(value);
            regs[0] = 0;
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FclassS => {
            regs[rd] = u64::from(arith::single::classify(fpr.read_single_bits(rs1)));
            regs[0] = 0;
        }
        FpSubOp::FclassD => {
            regs[rd] = arith::double::classify(fpr.read(rs1).bits());
            regs[0] = 0;
        }
        FpSubOp::FcvtWS | FpSubOp::FcvtWuS | FpSubOp::FcvtLS | FpSubOp::FcvtLuS => {
            let Some(rm) = resolve_rm(op.rm, fcsr) else {
                return false;
            };
            let a = fpr.read_single_bits(rs1);
            let (value, flags) = match sub {
                FpSubOp::FcvtWS => arith::single::to_i32(a, rm),
                FpSubOp::FcvtWuS => arith::single::to_ui32(a, rm),
                FpSubOp::FcvtLS => arith::single::to_i64(a, rm),
                _ => arith::single::to_ui64(a, rm),
            };
            regs[rd] = value;
            regs[0] = 0;
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FcvtWD | FpSubOp::FcvtWuD | FpSubOp::FcvtLD | FpSubOp::FcvtLuD => {
            let Some(rm) = resolve_rm(op.rm, fcsr) else {
                return false;
            };
            let a = fpr.read(rs1).bits();
            let (value, flags) = match sub {
                FpSubOp::FcvtWD => arith::double::to_i32(a, rm),
                FpSubOp::FcvtWuD => arith::double::to_ui32(a, rm),
                FpSubOp::FcvtLD => arith::double::to_i64(a, rm),
                _ => arith::double::to_ui64(a, rm),
            };
            regs[rd] = value;
            regs[0] = 0;
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FcvtSW | FpSubOp::FcvtSWu | FpSubOp::FcvtSL | FpSubOp::FcvtSLu => {
            let Some(rm) = resolve_rm(op.rm, fcsr) else {
                return false;
            };
            let source = regs[rs1];
            let (result, flags) = match sub {
                FpSubOp::FcvtSW => arith::single::from_i32(source as i32, rm),
                FpSubOp::FcvtSWu => arith::single::from_ui32(source as u32, rm),
                FpSubOp::FcvtSL => arith::single::from_i64(source as i64, rm),
                _ => arith::single::from_ui64(source, rm),
            };
            write_single(fpr, fs_dirty, rd, result);
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FcvtDW | FpSubOp::FcvtDWu | FpSubOp::FcvtDL | FpSubOp::FcvtDLu => {
            let Some(rm) = resolve_rm(op.rm, fcsr) else {
                return false;
            };
            let source = regs[rs1];
            let (result, flags) = match sub {
                FpSubOp::FcvtDW => arith::double::from_i32(source as i32, rm),
                FpSubOp::FcvtDWu => arith::double::from_ui32(source as u32, rm),
                FpSubOp::FcvtDL => arith::double::from_i64(source as i64, rm),
                _ => arith::double::from_ui64(source, rm),
            };
            write_double(fpr, fs_dirty, rd, result);
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FcvtSD => {
            let Some(rm) = resolve_rm(op.rm, fcsr) else {
                return false;
            };
            let (result, flags) = arith::single::from_double(fpr.read(rs1).bits(), rm);
            write_single(fpr, fs_dirty, rd, result);
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FcvtDS => {
            // FCVT.D.S validates `rm` even though widening is exact.
            let Some(_rm) = resolve_rm(op.rm, fcsr) else {
                return false;
            };
            let (result, flags) = arith::double::from_single(fpr.read_single_bits(rs1));
            write_double(fpr, fs_dirty, rd, result);
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FmvXW => {
            let raw = fpr.read_raw_u32(rs1);
            regs[rd] = (raw as i32 as i64) as u64;
            regs[0] = 0;
        }
        FpSubOp::FmvXD => {
            regs[rd] = fpr.read(rs1).bits();
            regs[0] = 0;
        }
        FpSubOp::FmvWX => {
            write_single(fpr, fs_dirty, rd, regs[rs1] as u32);
        }
        FpSubOp::FmvDX => {
            write_double(fpr, fs_dirty, rd, regs[rs1]);
        }
        FpSubOp::FliS => {
            write_single(fpr, fs_dirty, rd, arith::rva23_fp::FLI_S_TABLE[rs1]);
        }
        FpSubOp::FliD => {
            write_double(fpr, fs_dirty, rd, arith::rva23_fp::FLI_D_TABLE[rs1]);
        }
        FpSubOp::FminmS | FpSubOp::FmaxmS => {
            let (a, b) = (fpr.read_single_bits(rs1), fpr.read_single_bits(rs2));
            let (result, flags) = if sub == FpSubOp::FminmS {
                arith::rva23_fp::fminm_s(a, b)
            } else {
                arith::rva23_fp::fmaxm_s(a, b)
            };
            write_single(fpr, fs_dirty, rd, result);
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FminmD | FpSubOp::FmaxmD => {
            let (a, b) = (fpr.read(rs1).bits(), fpr.read(rs2).bits());
            let (result, flags) = if sub == FpSubOp::FminmD {
                arith::rva23_fp::fminm_d(a, b)
            } else {
                arith::rva23_fp::fmaxm_d(a, b)
            };
            write_double(fpr, fs_dirty, rd, result);
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FroundS | FpSubOp::FroundNxS => {
            let Some(rm) = resolve_rm(op.rm, fcsr) else {
                return false;
            };
            let (result, flags) =
                arith::rva23_fp::fround_s(fpr.read_single_bits(rs1), rm, sub == FpSubOp::FroundNxS);
            write_single(fpr, fs_dirty, rd, result);
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FroundD | FpSubOp::FroundNxD => {
            let Some(rm) = resolve_rm(op.rm, fcsr) else {
                return false;
            };
            let (result, flags) =
                arith::rva23_fp::fround_d(fpr.read(rs1).bits(), rm, sub == FpSubOp::FroundNxD);
            write_double(fpr, fs_dirty, rd, result);
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FcvtModWD => {
            let (value, flags) = arith::rva23_fp::fcvtmod_w_d(fpr.read(rs1).bits());
            regs[rd] = value;
            regs[0] = 0;
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FleqS | FpSubOp::FltqS => {
            let (a, b) = (fpr.read_single_bits(rs1), fpr.read_single_bits(rs2));
            let (value, flags) = if sub == FpSubOp::FleqS {
                arith::rva23_fp::fleq_s(a, b)
            } else {
                arith::rva23_fp::fltq_s(a, b)
            };
            regs[rd] = u64::from(value);
            regs[0] = 0;
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FleqD | FpSubOp::FltqD => {
            let (a, b) = (fpr.read(rs1).bits(), fpr.read(rs2).bits());
            let (value, flags) = if sub == FpSubOp::FleqD {
                arith::rva23_fp::fleq_d(a, b)
            } else {
                arith::rva23_fp::fltq_d(a, b)
            };
            regs[rd] = u64::from(value);
            regs[0] = 0;
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FcvtSH => {
            let Some(_rm) = resolve_rm(op.rm, fcsr) else {
                return false;
            };
            let (result, flags) = arith::rva23_fp::f16_to_f32(fpr.read_half_bits(rs1));
            write_single(fpr, fs_dirty, rd, result);
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FcvtDH => {
            let Some(_rm) = resolve_rm(op.rm, fcsr) else {
                return false;
            };
            let (result, flags) = arith::rva23_fp::f16_to_f64(fpr.read_half_bits(rs1));
            write_double(fpr, fs_dirty, rd, result);
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FcvtHS => {
            let Some(rm) = resolve_rm(op.rm, fcsr) else {
                return false;
            };
            let (result, flags) = arith::rva23_fp::f32_to_f16(fpr.read_single_bits(rs1), rm);
            fpr.write_u16(rd, result);
            *fs_dirty = true;
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FcvtHD => {
            let Some(rm) = resolve_rm(op.rm, fcsr) else {
                return false;
            };
            let (result, flags) = arith::rva23_fp::f64_to_f16(fpr.read(rs1).bits(), rm);
            fpr.write_u16(rd, result);
            *fs_dirty = true;
            accrue(fcsr, fs_dirty, flags);
        }
        FpSubOp::FmvXH => {
            let raw = fpr.read_raw_u16(rs1);
            regs[rd] = (raw as i16 as i64) as u64;
            regs[0] = 0;
        }
        FpSubOp::FmvHX => {
            fpr.write_u16(rd, regs[rs1] as u16);
            *fs_dirty = true;
        }
    }

    true
}

/// True when Sv39 address translation cannot activate for either fetch or data
/// accesses in the current state.
#[inline]
pub(crate) fn translation_inactive(state: &CoreState) -> bool {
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

impl RiscvCore {
    /// True when the Hart is in a clean runnable state eligible for a fast
    /// batched execution slice (no observation demand, no debug halt/step/
    /// request, not in WFI wait, no unresolved physical fault, bare/M-mode OR
    /// Sv39 with the Hart-owned software TLB enabled, and no pending takeable
    /// interrupt).
    #[inline]
    pub(crate) fn can_run_fast_batch(&self) -> bool {
        self.unresolved_physical_access.is_none()
            && !self.observation_demand
            && !self.debug.halted
            && !self.debug.haltreq
            && !self.debug.step
            && !self.wfi_wait
            && !self.verbose
            && self.debug_word.is_none()
            && self.base_addr == 0
            && (translation_inactive(&self.state) || self.software_tlb_enabled())
            && self.accepted_interrupt().is_none()
    }

    /// Invalidates any cached pre-decoded basic blocks.
    #[inline]
    pub(crate) fn invalidate_fast_cache(&mut self) {
        if let Some(cache) = self.fast_cache.as_mut() {
            cache.invalidate();
        }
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
        record_write: F,
    ) -> FastBatchOutcome {
        // Sync CSR privilege mirror once at batch entry.
        if self.state.csr.get_privilege() != self.state.privilege {
            self.state.csr.set_privilege(self.state.privilege);
        }

        let fetch_priv = self.translation_privilege(AccessKind::Fetch);
        let data_priv = self.translation_privilege(AccessKind::Load);
        let fetch_translated = self.translation_active(fetch_priv);
        let data_translated = self.translation_active(data_priv);
        let fp_enabled =
            self.state.csr.has_fp() && (self.state.csr.mstatus() & mstatus::FS != mstatus::FS_OFF);
        let use_fp_loop = fp_enabled
            && self
                .fast_cache
                .as_deref()
                .is_some_and(|cache| cache.fp_hint);

        match (fetch_translated, data_translated, use_fp_loop) {
            (false, false, false) => self.run_fast_batch_bare_int(ctx, max_steps, record_write),
            (false, false, true) => self.run_fast_batch_bare_fp(ctx, max_steps, record_write),
            (true, true, false) => self.run_fast_batch_paged::<true, true, false, _>(
                ctx,
                max_steps,
                fetch_priv,
                data_priv,
                record_write,
            ),
            (true, true, true) => self.run_fast_batch_paged::<true, true, true, _>(
                ctx,
                max_steps,
                fetch_priv,
                data_priv,
                record_write,
            ),
            (false, true, false) => self.run_fast_batch_paged::<false, true, false, _>(
                ctx,
                max_steps,
                fetch_priv,
                data_priv,
                record_write,
            ),
            (false, true, true) => self.run_fast_batch_paged::<false, true, true, _>(
                ctx,
                max_steps,
                fetch_priv,
                data_priv,
                record_write,
            ),
            // In RISC-V Sv39, `translation_privilege(Fetch)` is only below M
            // when `privilege != Machine`, in which case data translation is
            // equally active.
            (true, false, _) => FastBatchOutcome::ZERO,
        }
    }

    #[inline(always)]
    fn run_fast_batch_bare_int<F: FnMut(u64, usize)>(
        &mut self,
        ctx: FastRamSlice<'_>,
        max_steps: u64,
        record_write: F,
    ) -> FastBatchOutcome {
        self.run_fast_batch_impl::<false, false, false, _>(
            ctx,
            max_steps,
            PrivilegeMode::Machine,
            PrivilegeMode::Machine,
            record_write,
        )
    }

    #[inline(never)]
    fn run_fast_batch_bare_fp<F: FnMut(u64, usize)>(
        &mut self,
        ctx: FastRamSlice<'_>,
        max_steps: u64,
        record_write: F,
    ) -> FastBatchOutcome {
        self.run_fast_batch_impl::<false, false, true, _>(
            ctx,
            max_steps,
            PrivilegeMode::Machine,
            PrivilegeMode::Machine,
            record_write,
        )
    }

    #[inline(never)]
    fn run_fast_batch_paged<
        const FETCH_TRANSLATED: bool,
        const DATA_TRANSLATED: bool,
        const FP_CAPABLE: bool,
        F: FnMut(u64, usize),
    >(
        &mut self,
        ctx: FastRamSlice<'_>,
        max_steps: u64,
        fetch_priv: PrivilegeMode,
        data_priv: PrivilegeMode,
        record_write: F,
    ) -> FastBatchOutcome {
        self.run_fast_batch_impl::<FETCH_TRANSLATED, DATA_TRANSLATED, FP_CAPABLE, _>(
            ctx,
            max_steps,
            fetch_priv,
            data_priv,
            record_write,
        )
    }

    #[inline(always)]
    fn run_fast_batch_impl<
        const FETCH_TRANSLATED: bool,
        const DATA_TRANSLATED: bool,
        const FP_CAPABLE: bool,
        F: FnMut(u64, usize),
    >(
        &mut self,
        ctx: FastRamSlice<'_>,
        max_steps: u64,
        fetch_priv: PrivilegeMode,
        data_priv: PrivilegeMode,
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
            return FastBatchOutcome::ZERO;
        }

        let (asid, sum, mxr, mut tlb): (u16, bool, bool, Option<Box<SoftwareTlb>>) =
            if FETCH_TRANSLATED || DATA_TRANSLATED {
                if !self.software_tlb_enabled() {
                    return FastBatchOutcome::ZERO;
                }
                self.sync_software_tlb_with_ram_gen(ram_write_gen);
                let Some(tlb) = self.software_tlb.take() else {
                    return FastBatchOutcome::ZERO;
                };
                let satp = self.state.csr.satp();
                let asid = ((satp >> 44) & 0xFFFF) as u16;
                let status = self.state.csr.mstatus();
                let sum = status & mstatus::SUM != 0;
                let mxr = status & mstatus::MXR != 0;
                (asid, sum, mxr, Some(tlb))
            } else {
                (0, false, false, None)
            };

        let isa = self.isa;
        let ialign_mask = isa.ialign_bytes() - 1;
        let ram_max_1 = effective_ram_len - 1;
        let ram_max_2 = effective_ram_len - 2;
        let ram_max_4 = effective_ram_len - 4;
        let ram_max_8 = effective_ram_len - 8;
        // Sentinel guaranteed never to overlap any offset < ram_len.
        let tohost_off = ram_tohost_offset.unwrap_or(u64::MAX - 32);

        let mut cache = self.fast_cache.take().unwrap_or_else(|| {
            Box::new(FastBlockCache::new(isa, ram_base, ram_len, ram_write_gen))
        });
        cache.ensure_valid(isa, ram_base, ram_len, ram_write_gen);

        let mut pc = self.state.pc;
        let mut executed: u64 = 0;
        let mut wrote_ram = false;
        let mut hit_tohost = false;
        let mut invalidate_after = false;
        let mut touched_pt_page = false;
        let mut fs_dirty = false;
        let mut last_branch_taken = self.state.branch_taken;
        let mut last_len = self.state.instruction_length;

        // 1-entry inline mini-caches for the current batch (u64::MAX can never
        // match `va >> 12`, whose top 12 bits are always zero).
        //
        // For loads/stores when `ram_base` is 4 KiB-aligned and the translated
        // 4 KiB physical page lies wholly inside `[ram_base, ram_base + effective_ram_len)`,
        // we cache the pre-validated RAM byte offset base (`pa_page - ram_base`).
        // Any aligned access within that 4 KiB page is then guaranteed in-bounds
        // and storage-aligned. For stores, `cached_store_vpn` is only populated
        // after proving `!tlb.is_page_table_page(pa_page >> 12)`; TLB admission
        // never occurs inside a fast batch, so a hit guarantees `pt_write == false`.
        let ram_page_aligned = (ram_base & 0xFFFu64) == 0;
        let ram_full_page_max = effective_ram_len.saturating_sub(4096);
        let mut cached_fetch_vpn: u64 = u64::MAX;
        let mut cached_fetch_pa_page: u64 = 0;
        let mut cached_load_vpn: u64 = u64::MAX;
        let mut cached_load_off_page: u64 = 0;
        let mut cached_store_vpn: u64 = u64::MAX;
        let mut cached_store_off_page: u64 = 0;

        'batch: while executed < max_steps {
            if pc & ialign_mask != 0 {
                break;
            }
            let fetch_pa = if FETCH_TRANSLATED {
                let vpn = pc >> 12;
                let pa_page = if vpn == cached_fetch_vpn {
                    cached_fetch_pa_page
                } else {
                    let Some(tlb_ref) = tlb.as_deref_mut() else {
                        break;
                    };
                    let Some(hit) =
                        tlb_ref.lookup(pc, asid, fetch_priv, sum, mxr, AccessKind::Fetch)
                    else {
                        break;
                    };
                    let page = hit.paddr & !0xFFFu64;
                    cached_fetch_vpn = vpn;
                    cached_fetch_pa_page = page;
                    page
                };
                pa_page | (pc & 0xFFFu64)
            } else {
                pc
            };

            let slot_idx = FastBlockCache::slot_index(fetch_pa);
            if cache.blocks[slot_idx].tag_pa != fetch_pa {
                let ok = cache.build_block(slot_idx, fetch_pa, ram, &self.decoder, |d| {
                    self.is_illegal_encoding(d)
                });
                if !ok {
                    break;
                }
            }

            let block = &cache.blocks[slot_idx];
            let block_len = block.len as usize;
            let remaining = (max_steps - executed) as usize;
            let run_len = block_len.min(remaining);
            let block_pc = pc;
            let regs = &mut self.state.regs;
            let fpr = &mut self.state.fpr;
            let fcsr = &mut self.state.fcsr;
            let mut terminated_by_control = false;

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
            }

            // Translate a load VA -> RAM byte offset. Checks architectural
            // alignment BEFORE translation to preserve misalignment-over-page-
            // fault trap priority; bare-metal uses the minimal single-check path.
            macro_rules! load_ram_off {
                ($idx:expr, $op:expr, $align_mask:expr, $ram_max:expr) => {{
                    let vaddr = regs[$op.rs1 as usize].wrapping_add($op.imm as i64 as u64);
                    if DATA_TRANSLATED {
                        if (vaddr & $align_mask) != 0 {
                            bail_before_op!($idx, $op);
                        }
                        let vpn = vaddr >> 12;
                        if vpn == cached_load_vpn {
                            cached_load_off_page | (vaddr & 0xFFFu64)
                        } else {
                            let Some(tlb_ref) = tlb.as_deref_mut() else {
                                bail_before_op!($idx, $op);
                            };
                            let Some(hit) =
                                tlb_ref.lookup(vaddr, asid, data_priv, sum, mxr, AccessKind::Load)
                            else {
                                bail_before_op!($idx, $op);
                            };
                            let pa_page = hit.paddr & !0xFFFu64;
                            let paddr = pa_page | (vaddr & 0xFFFu64);
                            let Some(off) = paddr.checked_sub(ram_base) else {
                                bail_before_op!($idx, $op);
                            };
                            if (off & $align_mask) != 0 || off > $ram_max {
                                bail_before_op!($idx, $op);
                            }
                            if ram_page_aligned && effective_ram_len >= 4096 {
                                if let Some(off_page) = pa_page.checked_sub(ram_base) {
                                    if off_page <= ram_full_page_max {
                                        cached_load_vpn = vpn;
                                        cached_load_off_page = off_page;
                                    }
                                }
                            }
                            off
                        }
                    } else {
                        let Some(off) = vaddr.checked_sub(ram_base) else {
                            bail_before_op!($idx, $op);
                        };
                        if ((vaddr | off) & $align_mask) != 0 || off > $ram_max {
                            bail_before_op!($idx, $op);
                        }
                        off
                    }
                }};
                ($idx:expr, $op:expr, $ram_max:expr) => {{
                    let vaddr = regs[$op.rs1 as usize].wrapping_add($op.imm as i64 as u64);
                    if DATA_TRANSLATED {
                        let vpn = vaddr >> 12;
                        if vpn == cached_load_vpn {
                            cached_load_off_page | (vaddr & 0xFFFu64)
                        } else {
                            let Some(tlb_ref) = tlb.as_deref_mut() else {
                                bail_before_op!($idx, $op);
                            };
                            let Some(hit) =
                                tlb_ref.lookup(vaddr, asid, data_priv, sum, mxr, AccessKind::Load)
                            else {
                                bail_before_op!($idx, $op);
                            };
                            let pa_page = hit.paddr & !0xFFFu64;
                            let paddr = pa_page | (vaddr & 0xFFFu64);
                            let Some(off) = paddr.checked_sub(ram_base) else {
                                bail_before_op!($idx, $op);
                            };
                            if off > $ram_max {
                                bail_before_op!($idx, $op);
                            }
                            if ram_page_aligned && effective_ram_len >= 4096 {
                                if let Some(off_page) = pa_page.checked_sub(ram_base) {
                                    if off_page <= ram_full_page_max {
                                        cached_load_vpn = vpn;
                                        cached_load_off_page = off_page;
                                    }
                                }
                            }
                            off
                        }
                    } else {
                        let Some(off) = vaddr.checked_sub(ram_base) else {
                            bail_before_op!($idx, $op);
                        };
                        if off > $ram_max {
                            bail_before_op!($idx, $op);
                        }
                        off
                    }
                }};
            }

            // Translate a store VA -> `(ram_off, pt_write)`. Checks
            // architectural alignment BEFORE translation to preserve
            // misalignment-over-page-fault trap priority; bare-metal uses the
            // minimal single-check path.
            macro_rules! store_ram_off {
                ($idx:expr, $op:expr, $align_mask:expr, $ram_max:expr) => {{
                    let vaddr = regs[$op.rs1 as usize].wrapping_add($op.imm as i64 as u64);
                    if DATA_TRANSLATED {
                        if (vaddr & $align_mask) != 0 {
                            bail_before_op!($idx, $op);
                        }
                        let vpn = vaddr >> 12;
                        if vpn == cached_store_vpn {
                            (cached_store_off_page | (vaddr & 0xFFFu64), false)
                        } else {
                            let Some(tlb_ref) = tlb.as_deref_mut() else {
                                bail_before_op!($idx, $op);
                            };
                            let Some(hit) =
                                tlb_ref.lookup(vaddr, asid, data_priv, sum, mxr, AccessKind::Store)
                            else {
                                bail_before_op!($idx, $op);
                            };
                            let pa_page = hit.paddr & !0xFFFu64;
                            let paddr = pa_page | (vaddr & 0xFFFu64);
                            let Some(off) = paddr.checked_sub(ram_base) else {
                                bail_before_op!($idx, $op);
                            };
                            if (off & $align_mask) != 0 || off > $ram_max {
                                bail_before_op!($idx, $op);
                            }
                            let is_pt = tlb_ref.is_page_table_page(pa_page >> 12);
                            if !is_pt && ram_page_aligned && effective_ram_len >= 4096 {
                                if let Some(off_page) = pa_page.checked_sub(ram_base) {
                                    if off_page <= ram_full_page_max {
                                        cached_store_vpn = vpn;
                                        cached_store_off_page = off_page;
                                    }
                                }
                            }
                            (off, is_pt)
                        }
                    } else {
                        let Some(off) = vaddr.checked_sub(ram_base) else {
                            bail_before_op!($idx, $op);
                        };
                        if ((vaddr | off) & $align_mask) != 0 || off > $ram_max {
                            bail_before_op!($idx, $op);
                        }
                        (off, false)
                    }
                }};
                ($idx:expr, $op:expr, $ram_max:expr) => {{
                    let vaddr = regs[$op.rs1 as usize].wrapping_add($op.imm as i64 as u64);
                    if DATA_TRANSLATED {
                        let vpn = vaddr >> 12;
                        if vpn == cached_store_vpn {
                            (cached_store_off_page | (vaddr & 0xFFFu64), false)
                        } else {
                            let Some(tlb_ref) = tlb.as_deref_mut() else {
                                bail_before_op!($idx, $op);
                            };
                            let Some(hit) =
                                tlb_ref.lookup(vaddr, asid, data_priv, sum, mxr, AccessKind::Store)
                            else {
                                bail_before_op!($idx, $op);
                            };
                            let pa_page = hit.paddr & !0xFFFu64;
                            let paddr = pa_page | (vaddr & 0xFFFu64);
                            let Some(off) = paddr.checked_sub(ram_base) else {
                                bail_before_op!($idx, $op);
                            };
                            if off > $ram_max {
                                bail_before_op!($idx, $op);
                            }
                            let is_pt = tlb_ref.is_page_table_page(pa_page >> 12);
                            if !is_pt && ram_page_aligned && effective_ram_len >= 4096 {
                                if let Some(off_page) = pa_page.checked_sub(ram_base) {
                                    if off_page <= ram_full_page_max {
                                        cached_store_vpn = vpn;
                                        cached_store_off_page = off_page;
                                    }
                                }
                            }
                            (off, is_pt)
                        }
                    } else {
                        let Some(off) = vaddr.checked_sub(ram_base) else {
                            bail_before_op!($idx, $op);
                        };
                        if off > $ram_max {
                            bail_before_op!($idx, $op);
                        }
                        (off, false)
                    }
                }};
            }

            // Post-store coherency check: retire the store and stop cleanly on
            // cached code-page SMC (including across virtual aliases), tracked
            // page-table page writes, or RAM `tohost` writes.
            macro_rules! finish_store {
                ($idx:expr, $op:expr, $off:expr, $width:expr, $pt_write:expr) => {{
                    wrote_ram = true;
                    if track_writes {
                        record_write($off, $width as usize);
                    }
                    let smc = cache.page_is_cached(($off >> 12) as usize);
                    let tohost = overlaps_tohost($off, $width, tohost_off);
                    if smc || $pt_write || tohost {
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
                match op.kind {
                    FastOpKind::Addi => {
                        let v = regs[op.rs1 as usize].wrapping_add(op.imm as i64 as u64);
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Add => {
                        let v = regs[op.rs1 as usize].wrapping_add(regs[op.rs2 as usize]);
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Sub => {
                        let v = regs[op.rs1 as usize].wrapping_sub(regs[op.rs2 as usize]);
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Sll => {
                        let v = regs[op.rs1 as usize]
                            .wrapping_shl((regs[op.rs2 as usize] & 0x3f) as u32);
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Slt => {
                        let v = u64::from(
                            (regs[op.rs1 as usize] as i64) < (regs[op.rs2 as usize] as i64),
                        );
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Sltu => {
                        let v = u64::from(regs[op.rs1 as usize] < regs[op.rs2 as usize]);
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Xor => {
                        let v = regs[op.rs1 as usize] ^ regs[op.rs2 as usize];
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Srl => {
                        let v = regs[op.rs1 as usize]
                            .wrapping_shr((regs[op.rs2 as usize] & 0x3f) as u32);
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Sra => {
                        let v = ((regs[op.rs1 as usize] as i64)
                            .wrapping_shr((regs[op.rs2 as usize] & 0x3f) as u32))
                            as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Or => {
                        let v = regs[op.rs1 as usize] | regs[op.rs2 as usize];
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::And => {
                        let v = regs[op.rs1 as usize] & regs[op.rs2 as usize];
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Addw => {
                        let v = ((regs[op.rs1 as usize] as u32)
                            .wrapping_add(regs[op.rs2 as usize] as u32)
                            as i32) as i64 as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Subw => {
                        let v = ((regs[op.rs1 as usize] as u32)
                            .wrapping_sub(regs[op.rs2 as usize] as u32)
                            as i32) as i64 as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Sllw => {
                        let v = ((regs[op.rs1 as usize] as u32)
                            .wrapping_shl((regs[op.rs2 as usize] & 0x1f) as u32)
                            as i32) as i64 as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Srlw => {
                        let v = ((regs[op.rs1 as usize] as u32)
                            .wrapping_shr((regs[op.rs2 as usize] & 0x1f) as u32)
                            as i32) as i64 as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Sraw => {
                        let v = ((regs[op.rs1 as usize] as i32)
                            .wrapping_shr((regs[op.rs2 as usize] & 0x1f) as u32))
                            as i64 as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Slti => {
                        let v = u64::from((regs[op.rs1 as usize] as i64) < (op.imm as i64));
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Sltiu => {
                        let v = u64::from(regs[op.rs1 as usize] < (op.imm as i64 as u64));
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Xori => {
                        let v = regs[op.rs1 as usize] ^ (op.imm as i64 as u64);
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Ori => {
                        let v = regs[op.rs1 as usize] | (op.imm as i64 as u64);
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Andi => {
                        let v = regs[op.rs1 as usize] & (op.imm as i64 as u64);
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Slli => {
                        let v = regs[op.rs1 as usize].wrapping_shl(op.imm as u32);
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Srli => {
                        let v = regs[op.rs1 as usize].wrapping_shr(op.imm as u32);
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Srai => {
                        let v = ((regs[op.rs1 as usize] as i64).wrapping_shr(op.imm as u32)) as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Addiw => {
                        let v = ((regs[op.rs1 as usize] as u32).wrapping_add(op.imm as u32) as i32)
                            as i64 as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Slliw => {
                        let v = ((regs[op.rs1 as usize] as u32).wrapping_shl(op.imm as u32) as i32)
                            as i64 as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Srliw => {
                        let v = ((regs[op.rs1 as usize] as u32).wrapping_shr(op.imm as u32) as i32)
                            as i64 as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Sraiw => {
                        let v = ((regs[op.rs1 as usize] as i32).wrapping_shr(op.imm as u32)) as i64
                            as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Lui => {
                        regs[op.rd as usize] = (op.imm as i64) as u64;
                        regs[0] = 0;
                    }
                    FastOpKind::Auipc => {
                        let cur_pc = block_pc.wrapping_add(op.pc_offset as u64);
                        regs[op.rd as usize] = cur_pc.wrapping_add((op.imm as i64) as u64);
                        regs[0] = 0;
                    }
                    FastOpKind::Mul => {
                        let v = regs[op.rs1 as usize].wrapping_mul(regs[op.rs2 as usize]);
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Mulh => {
                        let a = regs[op.rs1 as usize] as i64 as i128;
                        let b = regs[op.rs2 as usize] as i64 as i128;
                        regs[op.rd as usize] = ((a * b) >> 64) as u64;
                        regs[0] = 0;
                    }
                    FastOpKind::Mulhsu => {
                        let a = regs[op.rs1 as usize] as i64 as i128;
                        let b = regs[op.rs2 as usize] as u128 as i128;
                        regs[op.rd as usize] = ((a * b) >> 64) as u64;
                        regs[0] = 0;
                    }
                    FastOpKind::Mulhu => {
                        let a = regs[op.rs1 as usize] as u128;
                        let b = regs[op.rs2 as usize] as u128;
                        regs[op.rd as usize] = ((a * b) >> 64) as u64;
                        regs[0] = 0;
                    }
                    FastOpKind::Div => {
                        let a = regs[op.rs1 as usize] as i64;
                        let b = regs[op.rs2 as usize] as i64;
                        let v = if b == 0 {
                            u64::MAX
                        } else {
                            a.wrapping_div(b) as u64
                        };
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Divu => {
                        let a = regs[op.rs1 as usize];
                        let b = regs[op.rs2 as usize];
                        regs[op.rd as usize] = a.checked_div(b).unwrap_or(u64::MAX);
                        regs[0] = 0;
                    }
                    FastOpKind::Rem => {
                        let a = regs[op.rs1 as usize] as i64;
                        let b = regs[op.rs2 as usize] as i64;
                        let v = if b == 0 {
                            a as u64
                        } else {
                            a.wrapping_rem(b) as u64
                        };
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Remu => {
                        let a = regs[op.rs1 as usize];
                        let b = regs[op.rs2 as usize];
                        regs[op.rd as usize] = a.checked_rem(b).unwrap_or(a);
                        regs[0] = 0;
                    }
                    FastOpKind::Mulw => {
                        let v = ((regs[op.rs1 as usize] as u32)
                            .wrapping_mul(regs[op.rs2 as usize] as u32)
                            as i32) as i64 as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Divw => {
                        let a = regs[op.rs1 as usize] as i32;
                        let b = regs[op.rs2 as usize] as i32;
                        let v = if b == 0 {
                            u64::MAX
                        } else {
                            a.wrapping_div(b) as i64 as u64
                        };
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Divuw => {
                        let a = regs[op.rs1 as usize] as u32;
                        let b = regs[op.rs2 as usize] as u32;
                        let v = a.checked_div(b).unwrap_or(u32::MAX) as i32 as i64 as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Remw => {
                        let a = regs[op.rs1 as usize] as i32;
                        let b = regs[op.rs2 as usize] as i32;
                        let v = if b == 0 {
                            a as i64 as u64
                        } else {
                            a.wrapping_rem(b) as i64 as u64
                        };
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Remuw => {
                        let a = regs[op.rs1 as usize] as u32;
                        let b = regs[op.rs2 as usize] as u32;
                        let v = a.checked_rem(b).unwrap_or(a) as i32 as i64 as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Ld => {
                        let off = load_ram_off!(i, op, 7, ram_max_8);
                        let o = off as usize;
                        let v = u64::from_le_bytes(ram[o..o + 8].try_into().unwrap());
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Lw => {
                        let off = load_ram_off!(i, op, 3, ram_max_4);
                        let o = off as usize;
                        let v = i32::from_le_bytes(ram[o..o + 4].try_into().unwrap()) as i64 as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Lwu => {
                        let off = load_ram_off!(i, op, 3, ram_max_4);
                        let o = off as usize;
                        let v = u32::from_le_bytes(ram[o..o + 4].try_into().unwrap()) as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Lh => {
                        let off = load_ram_off!(i, op, 1, ram_max_2);
                        let o = off as usize;
                        let v = i16::from_le_bytes([ram[o], ram[o + 1]]) as i64 as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Lhu => {
                        let off = load_ram_off!(i, op, 1, ram_max_2);
                        let o = off as usize;
                        let v = u16::from_le_bytes([ram[o], ram[o + 1]]) as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Lb => {
                        let off = load_ram_off!(i, op, ram_max_1);
                        regs[op.rd as usize] = (ram[off as usize] as i8) as i64 as u64;
                        regs[0] = 0;
                    }
                    FastOpKind::Lbu => {
                        let off = load_ram_off!(i, op, ram_max_1);
                        regs[op.rd as usize] = ram[off as usize] as u64;
                        regs[0] = 0;
                    }
                    FastOpKind::Sd => {
                        let (off, pt_write) = store_ram_off!(i, op, 7, ram_max_8);
                        let o = off as usize;
                        ram[o..o + 8].copy_from_slice(&regs[op.rs2 as usize].to_le_bytes());
                        finish_store!(i, op, off, 8, pt_write);
                    }
                    FastOpKind::Sw => {
                        let (off, pt_write) = store_ram_off!(i, op, 3, ram_max_4);
                        let o = off as usize;
                        ram[o..o + 4]
                            .copy_from_slice(&(regs[op.rs2 as usize] as u32).to_le_bytes());
                        finish_store!(i, op, off, 4, pt_write);
                    }
                    FastOpKind::Sh => {
                        let (off, pt_write) = store_ram_off!(i, op, 1, ram_max_2);
                        let o = off as usize;
                        ram[o..o + 2]
                            .copy_from_slice(&(regs[op.rs2 as usize] as u16).to_le_bytes());
                        finish_store!(i, op, off, 2, pt_write);
                    }
                    FastOpKind::Sb => {
                        let (off, pt_write) = store_ram_off!(i, op, ram_max_1);
                        ram[off as usize] = regs[op.rs2 as usize] as u8;
                        finish_store!(i, op, off, 1, pt_write);
                    }
                    FastOpKind::Flh
                    | FastOpKind::Flw
                    | FastOpKind::Fld
                    | FastOpKind::Fsh
                    | FastOpKind::Fsw
                    | FastOpKind::Fsd
                    | FastOpKind::FpCompute
                        if !FP_CAPABLE =>
                    {
                        bail_before_op!(i, op);
                    }
                    FastOpKind::Flh => {
                        let off = load_ram_off!(i, op, 1, ram_max_2);
                        let o = off as usize;
                        let v = u16::from_le_bytes(ram[o..o + 2].try_into().unwrap());
                        fpr.write_u16(op.rd as usize, v);
                        fs_dirty = true;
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
                    FastOpKind::Fsh => {
                        let (off, pt_write) = store_ram_off!(i, op, 1, ram_max_2);
                        let o = off as usize;
                        let v = fpr.read_raw_u16(op.rs2 as usize);
                        ram[o..o + 2].copy_from_slice(&v.to_le_bytes());
                        finish_store!(i, op, off, 2, pt_write);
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
                            bail_before_op!(i, op);
                        }
                    }
                    FastOpKind::Rva23Int => {
                        let Some(rva_op) =
                            crate::isa::rva23::Rva23IntOp::decode_fast(op.rm, op.imm)
                        else {
                            bail_before_op!(i, op);
                        };
                        let a = regs[op.rs1 as usize];
                        let b = regs[op.rs2 as usize];
                        if let Some(val) = crate::isa::rva23::eval_rva23_int(rva_op, a, b) {
                            regs[op.rd as usize] = val;
                            regs[0] = 0;
                        }
                    }
                    FastOpKind::Beq
                    | FastOpKind::Bne
                    | FastOpKind::Blt
                    | FastOpKind::Bge
                    | FastOpKind::Bltu
                    | FastOpKind::Bgeu => {
                        let a = regs[op.rs1 as usize];
                        let b = regs[op.rs2 as usize];
                        let taken = match op.kind {
                            FastOpKind::Beq => a == b,
                            FastOpKind::Bne => a != b,
                            FastOpKind::Blt => (a as i64) < (b as i64),
                            FastOpKind::Bge => (a as i64) >= (b as i64),
                            FastOpKind::Bltu => a < b,
                            FastOpKind::Bgeu => a >= b,
                            _ => unreachable!(),
                        };
                        let cur_pc = block_pc.wrapping_add(op.pc_offset as u64);
                        if taken {
                            let target = cur_pc.wrapping_add((op.imm as i64) as u64);
                            if target & ialign_mask != 0 {
                                bail_before_op!(i, op);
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
                            bail_before_op!(i, op);
                        }
                        regs[op.rd as usize] = cur_pc.wrapping_add(op.len as u64);
                        regs[0] = 0;
                        pc = target;
                        last_branch_taken = true;
                        last_len = op.len;
                        executed += (i + 1) as u64;
                        terminated_by_control = true;
                        break;
                    }
                    FastOpKind::Jalr => {
                        let cur_pc = block_pc.wrapping_add(op.pc_offset as u64);
                        let target =
                            regs[op.rs1 as usize].wrapping_add((op.imm as i64) as u64) & !1u64;
                        if target & ialign_mask != 0 {
                            bail_before_op!(i, op);
                        }
                        regs[op.rd as usize] = cur_pc.wrapping_add(op.len as u64);
                        regs[0] = 0;
                        pc = target;
                        last_branch_taken = true;
                        last_len = op.len;
                        executed += (i + 1) as u64;
                        terminated_by_control = true;
                        break;
                    }
                }
            }

            if !terminated_by_control {
                let last_op = block.ops[run_len - 1];
                pc = block_pc.wrapping_add(last_op.pc_offset as u64 + last_op.len as u64);
                executed += run_len as u64;
                last_branch_taken = false;
                last_len = last_op.len;
            }
        }

        if invalidate_after {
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
            && (self.state.csr.mstatus() & mstatus::FS != mstatus::FS_OFF)
        {
            cache.fp_retry = true;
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
                assert!(cache.build_block(idx, pa, &ram, &decoder, |_| false));
                assert_eq!(cache.blocks[idx].tag_pa, pa);
            }
        }
        assert!(
            seen.iter().all(|&used| used),
            "every one of the {CACHE_SIZE} slots must be visited"
        );
        assert!(cache.page_is_cached(0));
        assert!(cache.page_is_cached(NUM_PAGES - 1));

        // Same write_gen leaves all cached entries intact.
        cache.ensure_valid(IsaProfile::Rv64imafdc, BASE, ram.len(), 0);
        assert!(
            cache.blocks.iter().all(|b| b.tag_pa != EMPTY_TAG),
            "unchanged write_gen must preserve all 4096 cached blocks"
        );

        // Changed write_gen in `ensure_valid` invalidates all 4096 tags and clears page bits.
        cache.ensure_valid(IsaProfile::Rv64imafdc, BASE, ram.len(), 1);
        assert!(
            cache.blocks.iter().all(|b| b.tag_pa == EMPTY_TAG),
            "bumped write_gen must invalidate every cached block tag"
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
            !cache.build_block(0, BASE + 0x0FFE, &ram, &decoder, |_| false),
            "32-bit instruction straddling 0xFFE must not be cached"
        );

        // Now place a 16-bit compressed `c.addi x1, 1` (0x0085) at 0xFFE: fits
        // completely inside page 0 and must be accepted as a 1-op block.
        let insn16 = 0x0085u16.to_le_bytes();
        ram[0x0FFE..0x1000].copy_from_slice(&insn16);
        assert!(
            cache.build_block(0, BASE + 0x0FFE, &ram, &decoder, |_| false),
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
        assert!(cache.build_block(0, BASE, &ram, &decoder, |_| false));
        assert_eq!(
            cache.blocks[0].len, 3,
            "pause must stay inside the basic block rather than breaking it"
        );
    }
}
