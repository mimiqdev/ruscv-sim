//! Pre-decoded basic-block cache and batched direct-RAM execution fast path.
//!
//! Used exclusively when observation is disabled, no debugger or single-step is
//! active, translation is inactive (bare/M-mode with no effective MPRV), and
//! execution targets direct guest RAM. Any instruction outside the fast-path
//! subset (MMIO, CSR, SYSTEM, AMO, FP, traps, misaligned accesses, or code
//! outside RAM) stops the batch at the exact pre-instruction boundary so the
//! single-step engine handles it with full architectural fidelity (ADR-0001 §1).

use super::{CoreState, PrivilegeMode, RiscvCore};
use crate::csr::mstatus;
use crate::decode::{DecodedInstruction, Funct3, InstructionDecoder, Opcode};
use crate::isa::rv64c::{CompressedDecoder, ZcaProfile};
use crate::machine::IsaProfile;

/// Number of entries in the direct-mapped basic-block cache (power of two).
const CACHE_BITS: usize = 10;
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
}

impl FastOp {
    const NOP: Self = Self {
        imm: 0,
        kind: FastOpKind::Addi,
        rd: 0,
        rs1: 0,
        rs2: 0,
        len: 4,
        pc_offset: 0,
    };
}

#[derive(Debug, Clone, Copy)]
struct FastBlock {
    tag_pc: u64,
    len: u8,
    ops: [FastOp; MAX_BLOCK_OPS],
}

impl FastBlock {
    const EMPTY: Self = Self {
        tag_pc: EMPTY_TAG,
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
}

/// Direct-mapped cache of pre-decoded basic blocks backed by a code-page bitmap.
pub(crate) struct FastBlockCache {
    blocks: Box<[FastBlock; CACHE_SIZE]>,
    /// Bitset of 4 KiB RAM page indices containing at least one cached block.
    cached_pages: Vec<u64>,
    ram_base: u64,
    ram_size: usize,
    ram_write_gen: u64,
    isa: IsaProfile,
}

impl FastBlockCache {
    pub(crate) fn new(isa: IsaProfile, ram_base: u64, ram_size: usize, ram_write_gen: u64) -> Self {
        let num_pages = ram_size.div_ceil(4096);
        let words = num_pages.div_ceil(64);
        Self {
            blocks: Box::new([FastBlock::EMPTY; CACHE_SIZE]),
            cached_pages: vec![0u64; words],
            ram_base,
            ram_size,
            ram_write_gen,
            isa,
        }
    }

    #[inline]
    pub(crate) fn invalidate(&mut self) {
        for block in self.blocks.iter_mut() {
            block.tag_pc = EMPTY_TAG;
        }
        self.cached_pages.fill(0);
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

    /// Decode up to `MAX_BLOCK_OPS` sequential instructions inside one 4 KiB
    /// page starting at `start_pc`. Returns `true` if at least one fast-path
    /// op was cached at `slot_idx`.
    fn build_block(
        &mut self,
        slot_idx: usize,
        start_pc: u64,
        ram: &[u8],
        decoder: &InstructionDecoder,
        is_illegal: impl Fn(&DecodedInstruction) -> bool,
    ) -> bool {
        let Some(start_off) = start_pc.checked_sub(self.ram_base) else {
            return false;
        };
        let eff_len = (u64::MAX - self.ram_base)
            .checked_add(1)
            .map_or(ram.len(), |max_span| {
                max_span.min(ram.len() as u64) as usize
            });
        let fetch_align_mask = (self.isa.ialign_bytes() - 1) as usize;
        if start_off >= eff_len as u64 || (start_off as usize & fetch_align_mask) != 0 {
            return false;
        }
        let allows_compressed = self.isa.allows_compressed();
        let compressed_decoder = if self.isa.has_zcd() {
            CompressedDecoder::with_profile(ZcaProfile::Zcd)
        } else {
            CompressedDecoder::new()
        };

        let start_page = start_off >> 12;
        let mut ops = [FastOp::NOP; MAX_BLOCK_OPS];
        let mut count = 0usize;
        let mut byte_off = 0usize;

        while count < MAX_BLOCK_OPS {
            let cur_off = start_off as usize + byte_off;
            // Stay strictly within one 4 KiB page and within non-wrapping RAM.
            if (cur_off as u64 >> 12) != start_page || cur_off + 2 > eff_len {
                break;
            }
            let parcel = u16::from_le_bytes([ram[cur_off], ram[cur_off + 1]]);
            let (decoded, instr_len) = if allows_compressed && (parcel & 0b11 != 0b11) {
                match compressed_decoder.decode_16bit(parcel) {
                    Ok(d) => (d, 2u8),
                    Err(_) => break,
                }
            } else {
                // Keep 32-bit instructions strictly inside the same 4 KiB page.
                if ((cur_off + 3) as u64 >> 12) != start_page || cur_off + 4 > eff_len {
                    break;
                }
                let word = u32::from_le_bytes([
                    ram[cur_off],
                    ram[cur_off + 1],
                    ram[cur_off + 2],
                    ram[cur_off + 3],
                ]);
                match decoder.decode(word) {
                    Ok(d) => (d, 4u8),
                    Err(_) => break,
                }
            };

            if is_illegal(&decoded) {
                break;
            }
            let Some(op) = lower_decoded(&decoded, instr_len, byte_off as u8) else {
                break;
            };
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
            tag_pc: start_pc,
            len: count as u8,
            ops,
        };
        self.mark_page_cached(start_page as usize);
        true
    }
}

/// Lower a validated `DecodedInstruction` into a compact `FastOp`.
/// Returns `None` for opcodes that stay on the exact single-step path.
fn lower_decoded(instr: &DecodedInstruction, len: u8, pc_offset: u8) -> Option<FastOp> {
    let rd = instr.rd.unwrap_or(0);
    let rs1 = instr.rs1.unwrap_or(0);
    let rs2 = instr.rs2.unwrap_or(0);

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
    })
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
    /// batched execution slice (no debug halt/step/request, not in WFI wait,
    /// no unresolved physical fault, no active Sv39 translation, no pending
    /// takeable interrupt).
    #[inline]
    pub(crate) fn can_run_fast_batch(&self) -> bool {
        self.unresolved_physical_access.is_none()
            && !self.debug.halted
            && !self.debug.haltreq
            && !self.debug.step
            && !self.wfi_wait
            && !self.verbose
            && self.debug_word.is_none()
            && self.base_addr == 0
            && translation_inactive(&self.state)
            && self.accepted_interrupt().is_none()
    }

    /// Invalidates any cached pre-decoded basic blocks.
    #[inline]
    pub(crate) fn invalidate_fast_cache(&mut self) {
        if let Some(cache) = self.fast_cache.as_mut() {
            cache.invalidate();
        }
    }

    /// Executes up to `max_steps` instructions directly over the locked RAM
    /// byte slice using the direct-mapped pre-decoded basic-block cache.
    ///
    /// Stops immediately (before the instruction) on any non-fast-path opcode,
    /// misaligned access, out-of-RAM fetch/load/store, or misaligned jump
    /// target; stops immediately (after retiring the instruction) on a store
    /// touching `ram_tohost_offset` or a cached code page.
    pub(crate) fn run_fast_batch_on_ram(
        &mut self,
        ctx: FastRamSlice<'_>,
        max_steps: u64,
        record_write: &mut dyn FnMut(u64, usize),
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
            return FastBatchOutcome {
                executed: 0,
                hit_tohost: false,
                wrote_ram: false,
            };
        }

        // Sync CSR privilege mirror once at batch entry.
        if self.state.csr.get_privilege() != self.state.privilege {
            self.state.csr.set_privilege(self.state.privilege);
        }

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
        let mut last_branch_taken = self.state.branch_taken;
        let mut last_len = self.state.instruction_length;

        'batch: while executed < max_steps {
            if pc & ialign_mask != 0 {
                break;
            }
            let slot_idx = ((pc >> 1) as usize) & CACHE_MASK;
            if cache.blocks[slot_idx].tag_pc != pc {
                let ok = cache.build_block(slot_idx, pc, ram, &self.decoder, |d| {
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
                        let addr = regs[op.rs1 as usize].wrapping_add(op.imm as i64 as u64);
                        let Some(off) = addr.checked_sub(ram_base) else {
                            bail_before_op!(i, op);
                        };
                        if ((addr | off) & 7) != 0 || off > ram_max_8 {
                            bail_before_op!(i, op);
                        }
                        let o = off as usize;
                        let v = u64::from_le_bytes(ram[o..o + 8].try_into().unwrap());
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Lw => {
                        let addr = regs[op.rs1 as usize].wrapping_add(op.imm as i64 as u64);
                        let Some(off) = addr.checked_sub(ram_base) else {
                            bail_before_op!(i, op);
                        };
                        if ((addr | off) & 3) != 0 || off > ram_max_4 {
                            bail_before_op!(i, op);
                        }
                        let o = off as usize;
                        let v = i32::from_le_bytes(ram[o..o + 4].try_into().unwrap()) as i64 as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Lwu => {
                        let addr = regs[op.rs1 as usize].wrapping_add(op.imm as i64 as u64);
                        let Some(off) = addr.checked_sub(ram_base) else {
                            bail_before_op!(i, op);
                        };
                        if ((addr | off) & 3) != 0 || off > ram_max_4 {
                            bail_before_op!(i, op);
                        }
                        let o = off as usize;
                        let v = u32::from_le_bytes(ram[o..o + 4].try_into().unwrap()) as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Lh => {
                        let addr = regs[op.rs1 as usize].wrapping_add(op.imm as i64 as u64);
                        let Some(off) = addr.checked_sub(ram_base) else {
                            bail_before_op!(i, op);
                        };
                        if ((addr | off) & 1) != 0 || off > ram_max_2 {
                            bail_before_op!(i, op);
                        }
                        let o = off as usize;
                        let v = i16::from_le_bytes([ram[o], ram[o + 1]]) as i64 as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Lhu => {
                        let addr = regs[op.rs1 as usize].wrapping_add(op.imm as i64 as u64);
                        let Some(off) = addr.checked_sub(ram_base) else {
                            bail_before_op!(i, op);
                        };
                        if ((addr | off) & 1) != 0 || off > ram_max_2 {
                            bail_before_op!(i, op);
                        }
                        let o = off as usize;
                        let v = u16::from_le_bytes([ram[o], ram[o + 1]]) as u64;
                        regs[op.rd as usize] = v;
                        regs[0] = 0;
                    }
                    FastOpKind::Lb => {
                        let addr = regs[op.rs1 as usize].wrapping_add(op.imm as i64 as u64);
                        let Some(off) = addr.checked_sub(ram_base) else {
                            bail_before_op!(i, op);
                        };
                        if off > ram_max_1 {
                            bail_before_op!(i, op);
                        }
                        regs[op.rd as usize] = (ram[off as usize] as i8) as i64 as u64;
                        regs[0] = 0;
                    }
                    FastOpKind::Lbu => {
                        let addr = regs[op.rs1 as usize].wrapping_add(op.imm as i64 as u64);
                        let Some(off) = addr.checked_sub(ram_base) else {
                            bail_before_op!(i, op);
                        };
                        if off > ram_max_1 {
                            bail_before_op!(i, op);
                        }
                        regs[op.rd as usize] = ram[off as usize] as u64;
                        regs[0] = 0;
                    }
                    FastOpKind::Sd => {
                        let addr = regs[op.rs1 as usize].wrapping_add(op.imm as i64 as u64);
                        let Some(off) = addr.checked_sub(ram_base) else {
                            bail_before_op!(i, op);
                        };
                        if ((addr | off) & 7) != 0 || off > ram_max_8 {
                            bail_before_op!(i, op);
                        }
                        let o = off as usize;
                        ram[o..o + 8].copy_from_slice(&regs[op.rs2 as usize].to_le_bytes());
                        wrote_ram = true;
                        if track_writes {
                            record_write(off, 8);
                        }
                        let smc = cache.page_is_cached((off >> 12) as usize);
                        let tohost = overlaps_tohost(off, 8, tohost_off);
                        if smc || tohost {
                            pc = block_pc.wrapping_add(op.pc_offset as u64 + op.len as u64);
                            executed += (i + 1) as u64;
                            last_branch_taken = false;
                            last_len = op.len;
                            hit_tohost = tohost;
                            invalidate_after = smc;
                            break 'batch;
                        }
                    }
                    FastOpKind::Sw => {
                        let addr = regs[op.rs1 as usize].wrapping_add(op.imm as i64 as u64);
                        let Some(off) = addr.checked_sub(ram_base) else {
                            bail_before_op!(i, op);
                        };
                        if ((addr | off) & 3) != 0 || off > ram_max_4 {
                            bail_before_op!(i, op);
                        }
                        let o = off as usize;
                        ram[o..o + 4]
                            .copy_from_slice(&(regs[op.rs2 as usize] as u32).to_le_bytes());
                        wrote_ram = true;
                        if track_writes {
                            record_write(off, 4);
                        }
                        let smc = cache.page_is_cached((off >> 12) as usize);
                        let tohost = overlaps_tohost(off, 4, tohost_off);
                        if smc || tohost {
                            pc = block_pc.wrapping_add(op.pc_offset as u64 + op.len as u64);
                            executed += (i + 1) as u64;
                            last_branch_taken = false;
                            last_len = op.len;
                            hit_tohost = tohost;
                            invalidate_after = smc;
                            break 'batch;
                        }
                    }
                    FastOpKind::Sh => {
                        let addr = regs[op.rs1 as usize].wrapping_add(op.imm as i64 as u64);
                        let Some(off) = addr.checked_sub(ram_base) else {
                            bail_before_op!(i, op);
                        };
                        if ((addr | off) & 1) != 0 || off > ram_max_2 {
                            bail_before_op!(i, op);
                        }
                        let o = off as usize;
                        ram[o..o + 2]
                            .copy_from_slice(&(regs[op.rs2 as usize] as u16).to_le_bytes());
                        wrote_ram = true;
                        if track_writes {
                            record_write(off, 2);
                        }
                        let smc = cache.page_is_cached((off >> 12) as usize);
                        let tohost = overlaps_tohost(off, 2, tohost_off);
                        if smc || tohost {
                            pc = block_pc.wrapping_add(op.pc_offset as u64 + op.len as u64);
                            executed += (i + 1) as u64;
                            last_branch_taken = false;
                            last_len = op.len;
                            hit_tohost = tohost;
                            invalidate_after = smc;
                            break 'batch;
                        }
                    }
                    FastOpKind::Sb => {
                        let addr = regs[op.rs1 as usize].wrapping_add(op.imm as i64 as u64);
                        let Some(off) = addr.checked_sub(ram_base) else {
                            bail_before_op!(i, op);
                        };
                        if off > ram_max_1 {
                            bail_before_op!(i, op);
                        }
                        ram[off as usize] = regs[op.rs2 as usize] as u8;
                        wrote_ram = true;
                        if track_writes {
                            record_write(off, 1);
                        }
                        let smc = cache.page_is_cached((off >> 12) as usize);
                        let tohost = overlaps_tohost(off, 1, tohost_off);
                        if smc || tohost {
                            pc = block_pc.wrapping_add(op.pc_offset as u64 + op.len as u64);
                            executed += (i + 1) as u64;
                            last_branch_taken = false;
                            last_len = op.len;
                            hit_tohost = tohost;
                            invalidate_after = smc;
                            break 'batch;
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
        // Account for our own RAM writes so the next batch does not treat them
        // as external writes and spuriously invalidate the block cache.
        if wrote_ram {
            cache.ram_write_gen = ram_write_gen.wrapping_add(1);
        }
        self.fast_cache = Some(cache);

        if executed > 0 {
            self.state.pc = pc;
            self.state.branch_taken = last_branch_taken;
            self.state.instruction_length = last_len;
            self.state.regs[0] = 0;
            self.state.csr.add_retired_counters(executed);
        }

        FastBatchOutcome {
            executed,
            hit_tohost,
            wrote_ram,
        }
    }
}
