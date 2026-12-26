//! Integration tests for `IsaProfile::Rva23Scalar` (RVA23 non-vector mandatory
//! scalar extensions):
//! - `Zba`, `Zbb`, `Zbs`, `Zicond`, `Zimop`, `Zihintpause`, `Zihintntl`, `Zawrs`
//! - `Zcb`, `Zcmop` (16-bit compressed)
//! - `Zfa`, `Zfhmin` (floating-point + NaN-boxing + `mstatus.FS` Dirty/Off rules)
//! - `Zicbom`, `Zicboz`, `Zicbop` (`Zic64b` 64-byte block, `menvcfg`/`senvcfg` WARL
//!   and privilege gating, Sv39 R/W permission faults with `tval = rs1`, LR/SC + TLB coherence)
//! - `Zicclsm` (misaligned scalar integer/FP loads/stores across Native, TLM+DMI+quantum,
//!   and 4 KiB page-straddling Sv39 with zero partial writes on second-page fault; atomics
//!   and MMIO remain faulted)
//! - Per-profile `TurnCompletionBound` (`18` vs `33`) and CLI `--isa rva23-scalar`

#![allow(clippy::vec_init_then_push, clippy::identity_op)]

#[allow(dead_code)]
mod common;

use common::public_elf::{self as elf, BASE};

const TOHOST: u64 = BASE + 0xF000;
use ruscv_sim::blocking::{
    BlockingCommand, BlockingDebug, BlockingResponseStatus, BlockingTarget, BlockingTransaction,
    Femtoseconds, TickPeriod, Transport, TurnCompletionBound, ZeroDelayRam,
    MAX_GUEST_TRANSACTIONS_PER_TURN, RVA23_SCALAR_MAX_GUEST_TRANSACTIONS_PER_TURN,
};
use ruscv_sim::core::observation::Observation;
use ruscv_sim::core::{CoreState, ExceptionCause, StepOutcome, Trap};
use ruscv_sim::decode::InstructionDecoder;
use ruscv_sim::elf::LoadImage;
use ruscv_sim::execute::{ExecuteError, Executor};
use ruscv_sim::machine::{IsaProfile, Machine, MachineConfig, PlatformKind};
use ruscv_sim::memory::SimpleMemory;
use ruscv_sim::{load_and_run_image_with_config_and_rx, SYSTEM_BUS_UART_BASE};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const CSR_FFLAGS: u32 = 0x001;
const CSR_FRM: u32 = 0x002;
const CSR_FCSR: u32 = 0x003;
const CSR_SSTATUS: u32 = 0x100;
const CSR_STVEC: u32 = 0x105;
const CSR_SENVCFG: u32 = 0x10A;
const CSR_SEPC: u32 = 0x141;
const CSR_SCAUSE: u32 = 0x142;
const CSR_STVAL: u32 = 0x143;
const CSR_SATP: u32 = 0x180;
const CSR_MSTATUS: u32 = 0x300;
const CSR_MISA: u32 = 0x301;
const CSR_MEDELEG: u32 = 0x302;
const CSR_MTVEC: u32 = 0x305;
const CSR_MENVCFG: u32 = 0x30A;
const CSR_MEPC: u32 = 0x341;
const CSR_MCAUSE: u32 = 0x342;
const CSR_MTVAL: u32 = 0x343;

const MRET: u32 = 0x3020_0073;
const SRET: u32 = 0x1020_0073;
const SFENCE_VMA: u32 = 0x1200_0073;
const PAUSE: u32 = 0x0100_000F;
const WRS_NTO: u32 = 0x00D0_0073;
const WRS_STO: u32 = 0x01D0_0073;

// --- Instruction encoders ---
fn enc_r(funct7: u32, rs2: u32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
    (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
}
fn enc_i(imm: i32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
}
fn enc_s(imm: i32, rs2: u32, rs1: u32, funct3: u32, opcode: u32) -> u32 {
    let u = (imm as u32) & 0xFFF;
    ((u >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | ((u & 0x1F) << 7) | opcode
}
fn enc_b(imm: i32, rs2: u32, rs1: u32, funct3: u32) -> u32 {
    let u = imm as u32;
    (((u >> 12) & 1) << 31)
        | (((u >> 5) & 0x3F) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | (((u >> 1) & 0xF) << 8)
        | (((u >> 11) & 1) << 7)
        | 0x63
}
fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 0, rd, 0x13)
}
fn ori(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 6, rd, 0x13)
}
fn slli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    enc_i(shamt as i32, rs1, 1, rd, 0x13)
}
fn lui(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x37
}
fn lh(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 1, rd, 0x03)
}
fn lhu(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 5, rd, 0x03)
}
fn lw(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 2, rd, 0x03)
}
fn lwu(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 6, rd, 0x03)
}
fn ld(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 3, rd, 0x03)
}
fn sb(rs2: u32, rs1: u32, imm: i32) -> u32 {
    enc_s(imm, rs2, rs1, 0, 0x23)
}
fn sh(rs2: u32, rs1: u32, imm: i32) -> u32 {
    enc_s(imm, rs2, rs1, 1, 0x23)
}
fn sw(rs2: u32, rs1: u32, imm: i32) -> u32 {
    enc_s(imm, rs2, rs1, 2, 0x23)
}
fn sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    enc_s(imm, rs2, rs1, 3, 0x23)
}
fn flh(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 1, rd, 0x07)
}
fn flw(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 2, rd, 0x07)
}
fn fld(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 3, rd, 0x07)
}
fn fsh(rs2: u32, rs1: u32, imm: i32) -> u32 {
    enc_s(imm, rs2, rs1, 1, 0x27)
}
fn fsw(rs2: u32, rs1: u32, imm: i32) -> u32 {
    enc_s(imm, rs2, rs1, 2, 0x27)
}
fn fsd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    enc_s(imm, rs2, rs1, 3, 0x27)
}
fn csrrw(rd: u32, csr: u32, rs1: u32) -> u32 {
    enc_i(csr as i32, rs1, 1, rd, 0x73)
}
fn csrrs(rd: u32, csr: u32, rs1: u32) -> u32 {
    enc_i(csr as i32, rs1, 2, rd, 0x73)
}
fn csrrwi(rd: u32, csr: u32, zimm: u32) -> u32 {
    enc_i(csr as i32, zimm, 5, rd, 0x73)
}
fn bne(rs1: u32, rs2: u32, imm: i32) -> u32 {
    enc_b(imm, rs2, rs1, 1)
}
fn jal(rd: u32, imm: i32) -> u32 {
    let u = imm as u32;
    (((u >> 20) & 1) << 31)
        | (((u >> 1) & 0x3FF) << 21)
        | (((u >> 11) & 1) << 20)
        | (((u >> 12) & 0xFF) << 12)
        | (rd << 7)
        | 0x6F
}
fn lr_d(rd: u32, rs1: u32) -> u32 {
    enc_r(0b0001000, 0, rs1, 3, rd, 0x2F)
}
fn sc_d(rd: u32, rs2: u32, rs1: u32) -> u32 {
    enc_r(0b0001100, rs2, rs1, 3, rd, 0x2F)
}
fn cbo_inval(rs1: u32) -> u32 {
    enc_i(0x000, rs1, 2, 0, 0x0F)
}
fn cbo_clean(rs1: u32) -> u32 {
    enc_i(0x001, rs1, 2, 0, 0x0F)
}
fn cbo_flush(rs1: u32) -> u32 {
    enc_i(0x002, rs1, 2, 0, 0x0F)
}
fn cbo_zero(rs1: u32) -> u32 {
    enc_i(0x004, rs1, 2, 0, 0x0F)
}
fn prefetch_i(rs1: u32, imm: i32) -> u32 {
    ori(0, rs1, (imm & !0x1F) | 0)
}
fn prefetch_r(rs1: u32, imm: i32) -> u32 {
    ori(0, rs1, (imm & !0x1F) | 1)
}
fn prefetch_w(rs1: u32, imm: i32) -> u32 {
    ori(0, rs1, (imm & !0x1F) | 3)
}

/// Emit `li rd, val` (up to 64-bit arbitrary constant, using `rd` only, no clobbers).
fn emit_li64(code: &mut Vec<u32>, rd: u32, val: u64) {
    let hi = (val >> 32) as u32;
    let lo = val as u32;
    // Load upper 32 bits into rd, shift left 32, then OR in lower 32 bits in chunks.
    let hi_upper = hi.wrapping_add(0x800) >> 12;
    let hi_lower = (hi as i32) << 20 >> 20;
    code.push(lui(rd, hi_upper & 0xF_FFFF));
    if hi_lower != 0 {
        code.push(addi(rd, rd, hi_lower));
    }
    code.push(slli(rd, rd, 11));
    code.push(ori(rd, rd, ((lo >> 21) & 0x7FF) as i32));
    code.push(slli(rd, rd, 11));
    code.push(ori(rd, rd, ((lo >> 10) & 0x7FF) as i32));
    code.push(slli(rd, rd, 10));
    code.push(ori(rd, rd, (lo & 0x3FF) as i32));
}

/// Emit `write_tohost(val)` using `t6` (x31) and `t5` (x30).
fn emit_exit(code: &mut Vec<u32>, code_val: u64) {
    emit_li64(code, 31, TOHOST);
    emit_li64(code, 30, code_val);
    code.push(sd(30, 31, 0));
    code.push(jal(0, 0));
}

/// Emit a check: if `reg != expected`, exit with failure code `fail_code` (`(fail_code << 1) | 1`).
/// Uses `t5` (x30) as scratch (so never check `x30` directly).
fn emit_expect_eq(code: &mut Vec<u32>, reg: u32, expected: u64, fail_code: u64) {
    emit_li64(code, 30, expected);
    // If reg == x30, branch past failure exit sequence.
    let mut fail_seq = Vec::new();
    emit_exit(&mut fail_seq, (fail_code << 1) | 1);
    let skip_bytes = ((fail_seq.len() + 1) * 4) as i32;
    code.push(enc_b(skip_bytes, 30, reg, 0)); // beq reg, x30, +skip
    code.extend(fail_seq);
}

fn build_raw_words(words: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(words.len() * 4);
    for &w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    out
}

/// Runs a raw binary on the public fast-path (`observed == false`, via
/// `load_and_run_image_with_config_and_rx`) or the observed single-step path
/// (`observed == true`, via `Machine::step(true)`). Returns `(tohost_value,
/// optional_regs_and_fcsr)`.
fn run_raw(
    bytes: &[u8],
    isa: IsaProfile,
    observed: bool,
    transport: Transport,
    dmi: bool,
    quantum: u64,
    ram_size: usize,
) -> (u64, Option<([u64; 32], u32)>) {
    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, bytes).unwrap());
    let mut config = MachineConfig::new(PlatformKind::Native);
    config.isa = isa;
    config.transport = transport;
    config.dmi = dmi;
    config.quantum = quantum;
    config.ram_size_override = Some(ram_size);
    config.tohost_override = Some(TOHOST);

    if observed {
        let machine = Machine::new(config);
        machine.install(image).unwrap();
        machine.resume().unwrap();
        let mut tohost_val = None;
        for _ in 0..200_000 {
            let turn = machine.step(true).unwrap();
            if let Some(sample) = turn.tohost() {
                if let Ok(val) = sample.value {
                    if val != 0 {
                        tohost_val = Some(val);
                        break;
                    }
                }
            }
            let waiting = matches!(turn.hart().outcome, StepOutcome::Waiting);
            drop(turn);
            if waiting {
                let _ = machine.settle_wait().unwrap();
            }
        }
        let snap = machine.inspect().unwrap();
        let val = tohost_val.expect("observed run did not write tohost");
        (val, Some((snap.hart.regs, snap.hart.fcsr.read())))
    } else {
        let res = load_and_run_image_with_config_and_rx(
            image,
            config,
            Some(200_000),
            None,
            None,
            false,
            None,
            None,
        )
        .unwrap();
        assert!(!res.timed_out, "fast run timed out: {res:?}");
        assert!(res.error.is_none(), "fast run errored: {res:?}");
        let tohost_val = if res.exit_code == 0 {
            1
        } else {
            ((res.exit_code as u64) << 1) | 1
        };
        (tohost_val, None)
    }
}

#[test]
fn rva23_zba_zbb_zbs_zicond_zimop_zawrs_parity_and_isolation() {
    let mut code = Vec::new();

    // Base operands:
    // x1 = 0xFFFF_FFFF_8000_0005
    // x2 = 0x0000_0000_0000_0010
    // x3 = 0x0123_4567_89AB_CDEF
    // x4 = 0x0000_0000_0000_0000
    emit_li64(&mut code, 1, 0xFFFF_FFFF_8000_0005);
    emit_li64(&mut code, 2, 0x10);
    emit_li64(&mut code, 3, 0x0123_4567_89AB_CDEF);
    emit_li64(&mut code, 4, 0);

    // --- Zba ---
    // add.uw x5, x1, x2 => 0x8000_0005 + 0x10 = 0x8000_0015
    code.push(enc_r(0x04, 2, 1, 0, 5, 0x3B));
    emit_expect_eq(&mut code, 5, 0x8000_0015, 1);

    // sh1add / sh2add / sh3add
    code.push(enc_r(0x10, 2, 1, 2, 5, 0x33)); // sh1add
    emit_expect_eq(
        &mut code,
        5,
        (0xFFFF_FFFF_8000_0005u64 << 1).wrapping_add(0x10),
        2,
    );
    code.push(enc_r(0x10, 2, 1, 4, 5, 0x33)); // sh2add
    emit_expect_eq(
        &mut code,
        5,
        (0xFFFF_FFFF_8000_0005u64 << 2).wrapping_add(0x10),
        3,
    );
    code.push(enc_r(0x10, 2, 1, 6, 5, 0x33)); // sh3add
    emit_expect_eq(
        &mut code,
        5,
        (0xFFFF_FFFF_8000_0005u64 << 3).wrapping_add(0x10),
        4,
    );

    // sh1add.uw / sh2add.uw / sh3add.uw / slli.uw
    code.push(enc_r(0x10, 2, 1, 2, 5, 0x3B)); // sh1add.uw
    emit_expect_eq(&mut code, 5, (0x8000_0005u64 << 1) + 0x10, 5);
    code.push(enc_r(0x10, 2, 1, 4, 5, 0x3B)); // sh2add.uw
    emit_expect_eq(&mut code, 5, (0x8000_0005u64 << 2) + 0x10, 6);
    code.push(enc_r(0x10, 2, 1, 6, 5, 0x3B)); // sh3add.uw
    emit_expect_eq(&mut code, 5, (0x8000_0005u64 << 3) + 0x10, 7);
    code.push(enc_i(0x080 | 4, 1, 1, 5, 0x1B)); // slli.uw x5, x1, 4
    emit_expect_eq(&mut code, 5, 0x0000_0008_0000_0050, 8);

    // --- Zbb ---
    code.push(enc_r(0x20, 2, 3, 7, 5, 0x33)); // andn
    emit_expect_eq(&mut code, 5, 0x0123_4567_89AB_CDEF & !0x10, 9);
    code.push(enc_r(0x20, 2, 3, 6, 5, 0x33)); // orn
    emit_expect_eq(&mut code, 5, 0x0123_4567_89AB_CDEF | !0x10, 10);
    code.push(enc_r(0x20, 2, 3, 4, 5, 0x33)); // xnor
    emit_expect_eq(&mut code, 5, !(0x0123_4567_89AB_CDEF ^ 0x10), 11);

    code.push(enc_i(0x600, 3, 1, 5, 0x13)); // clz
    emit_expect_eq(&mut code, 5, 7, 12);
    code.push(enc_i(0x600, 2, 1, 5, 0x1B)); // clzw(0x10) = 27
    emit_expect_eq(&mut code, 5, 27, 13);
    code.push(enc_i(0x601, 2, 1, 5, 0x13)); // ctz(0x10) = 4
    emit_expect_eq(&mut code, 5, 4, 14);
    code.push(enc_i(0x601, 4, 1, 5, 0x1B)); // ctzw(0) = 32
    emit_expect_eq(&mut code, 5, 32, 15);
    code.push(enc_i(0x602, 3, 1, 5, 0x13)); // cpop
    emit_expect_eq(
        &mut code,
        5,
        u64::from(0x0123_4567_89AB_CDEFu64.count_ones()),
        16,
    );
    code.push(enc_i(0x602, 3, 1, 5, 0x1B)); // cpopw
    emit_expect_eq(&mut code, 5, u64::from(0x89AB_CDEFu32.count_ones()), 17);

    code.push(enc_r(0x05, 2, 1, 6, 5, 0x33)); // max(neg, 0x10) = 0x10
    emit_expect_eq(&mut code, 5, 0x10, 18);
    code.push(enc_r(0x05, 2, 1, 7, 5, 0x33)); // maxu
    emit_expect_eq(&mut code, 5, 0xFFFF_FFFF_8000_0005, 19);
    code.push(enc_r(0x05, 2, 1, 4, 5, 0x33)); // min
    emit_expect_eq(&mut code, 5, 0xFFFF_FFFF_8000_0005, 20);
    code.push(enc_r(0x05, 2, 1, 5, 5, 0x33)); // minu
    emit_expect_eq(&mut code, 5, 0x10, 21);

    code.push(enc_i(0x604, 3, 1, 5, 0x13)); // sext.b(0xEF) = -17
    emit_expect_eq(&mut code, 5, (-17i64) as u64, 22);
    code.push(enc_i(0x605, 3, 1, 5, 0x13)); // sext.h(0xCDEF) = -12817
    emit_expect_eq(&mut code, 5, (0xCDEFu16 as i16 as i64) as u64, 23);
    code.push(enc_r(0x04, 0, 3, 4, 5, 0x3B)); // zext.h
    emit_expect_eq(&mut code, 5, 0xCDEF, 24);

    code.push(enc_r(0x30, 2, 3, 1, 5, 0x33)); // rol(x3, 16)
    emit_expect_eq(&mut code, 5, 0x0123_4567_89AB_CDEFu64.rotate_left(16), 25);
    code.push(enc_r(0x30, 2, 3, 1, 5, 0x3B)); // rolw
    emit_expect_eq(
        &mut code,
        5,
        (0x89AB_CDEFu32.rotate_left(16) as i32 as i64) as u64,
        26,
    );
    code.push(enc_r(0x30, 2, 3, 5, 5, 0x33)); // ror(x3, 16)
    emit_expect_eq(&mut code, 5, 0x0123_4567_89AB_CDEFu64.rotate_right(16), 27);
    code.push(enc_r(0x30, 2, 3, 5, 5, 0x3B)); // rorw
    emit_expect_eq(
        &mut code,
        5,
        (0x89AB_CDEFu32.rotate_right(16) as i32 as i64) as u64,
        28,
    );
    code.push(enc_i(0x600 | 8, 3, 5, 5, 0x13)); // rori(x3, 8)
    emit_expect_eq(&mut code, 5, 0x0123_4567_89AB_CDEFu64.rotate_right(8), 29);
    code.push(enc_i(0x600 | 8, 3, 5, 5, 0x1B)); // roriw(x3, 8)
    emit_expect_eq(
        &mut code,
        5,
        (0x89AB_CDEFu32.rotate_right(8) as i32 as i64) as u64,
        30,
    );

    emit_li64(&mut code, 6, 0x0010_0001_FF00_0080);
    code.push(enc_i(0x287, 6, 5, 5, 0x13)); // orc.b
    emit_expect_eq(&mut code, 5, 0x00FF_00FF_FF00_00FF, 31);
    code.push(enc_i(0x6B8, 3, 5, 5, 0x13)); // rev8
    emit_expect_eq(&mut code, 5, 0x0123_4567_89AB_CDEFu64.swap_bytes(), 32);

    // --- Zbs ---
    code.push(enc_r(0x24, 2, 3, 1, 5, 0x33)); // bclr(x3, 16)
    emit_expect_eq(&mut code, 5, 0x0123_4567_89AB_CDEF & !(1u64 << 16), 33);
    code.push(enc_i(0x480 | 63, 1, 1, 5, 0x13)); // bclri(x1, 63)
    emit_expect_eq(&mut code, 5, 0xFFFF_FFFF_8000_0005 & !(1u64 << 63), 34);
    code.push(enc_r(0x24, 2, 3, 5, 5, 0x33)); // bext(x3, 16)
    emit_expect_eq(&mut code, 5, (0x0123_4567_89AB_CDEF >> 16) & 1, 35);
    code.push(enc_i(0x480 | 63, 1, 5, 5, 0x13)); // bexti(x1, 63) = 1
    emit_expect_eq(&mut code, 5, 1, 36);
    code.push(enc_r(0x34, 2, 3, 1, 5, 0x33)); // binv(x3, 16)
    emit_expect_eq(&mut code, 5, 0x0123_4567_89AB_CDEF ^ (1u64 << 16), 37);
    code.push(enc_i(0x680 | 0, 4, 1, 5, 0x13)); // binvi(0, 0) = 1
    emit_expect_eq(&mut code, 5, 1, 38);
    code.push(enc_r(0x14, 2, 4, 1, 5, 0x33)); // bset(0, 16) = 1<<16
    emit_expect_eq(&mut code, 5, 1u64 << 16, 39);
    code.push(enc_i(0x280 | 62, 4, 1, 5, 0x13)); // bseti(0, 62)
    emit_expect_eq(&mut code, 5, 1u64 << 62, 40);

    // --- Zicond ---
    code.push(enc_r(0x07, 4, 3, 5, 5, 0x33)); // czero.eqz(x3, 0) = 0
    emit_expect_eq(&mut code, 5, 0, 41);
    code.push(enc_r(0x07, 2, 3, 5, 5, 0x33)); // czero.eqz(x3, 0x10) = x3
    emit_expect_eq(&mut code, 5, 0x0123_4567_89AB_CDEF, 42);
    code.push(enc_r(0x07, 2, 3, 7, 5, 0x33)); // czero.nez(x3, 0x10) = 0
    emit_expect_eq(&mut code, 5, 0, 43);
    code.push(enc_r(0x07, 4, 3, 7, 5, 0x33)); // czero.nez(x3, 0) = x3
    emit_expect_eq(&mut code, 5, 0x0123_4567_89AB_CDEF, 44);

    // --- Zimop (must write 0 to rd, ignoring rs1/rs2; x0 stays 0) ---
    emit_li64(&mut code, 7, 0xCAFE);
    // mop.r.0 x7, x3: 0x81C0_4073 | (rs1<<15) | (rd<<7)
    code.push(0x81C0_4073 | (3 << 15) | (7 << 7));
    emit_expect_eq(&mut code, 7, 0, 45);
    emit_li64(&mut code, 7, 0xBEEF);
    // mop.rr.7 x7, x3, x2: 0xCE00_4073 | (rs2<<20) | (rs1<<15) | (rd<<7)
    code.push(0xCE00_4073 | (2 << 20) | (3 << 15) | (7 << 7));
    emit_expect_eq(&mut code, 7, 0, 46);

    // --- Zihintpause & Zihintntl (non-trapping no-ops) ---
    code.push(PAUSE);
    code.push(enc_r(0x00, 2, 0, 0, 0, 0x33)); // ntl.p1 = add x0, x0, x2
    code.push(enc_r(0x00, 5, 0, 0, 0, 0x33)); // ntl.all = add x0, x0, x5

    // --- Zawrs: wrs.nto / wrs.sto must retire cleanly and NOT clear an LR reservation ---
    emit_li64(&mut code, 8, BASE + 0x2000);
    code.push(lr_d(9, 8));
    code.push(WRS_NTO);
    code.push(WRS_STO);
    code.push(sc_d(10, 3, 8));
    emit_expect_eq(&mut code, 10, 0, 47); // SC succeeded (0)

    // Verify misa matches rv64imafdc (0x800000000014112D)
    code.push(csrrs(11, CSR_MISA, 0));
    emit_expect_eq(&mut code, 11, 0x8000_0000_0014_112D, 48);

    emit_exit(&mut code, 1);

    let bytes = build_raw_words(&code);
    let (stop_fast, _) = run_raw(
        &bytes,
        IsaProfile::Rva23Scalar,
        false,
        Transport::Native,
        false,
        0,
        0x10000,
    );
    let (stop_obs, _) = run_raw(
        &bytes,
        IsaProfile::Rva23Scalar,
        true,
        Transport::Native,
        false,
        0,
        0x10000,
    );
    assert_eq!(stop_fast, 1);
    assert_eq!(stop_obs, 1);

    // Isolation: under default `rv64imafdc`, RVA23-only encodings must trap IllegalInstruction (2).
    for (name, insn) in [
        ("sh1add", enc_r(0x10, 2, 1, 2, 5, 0x33)),
        ("clz", enc_i(0x600, 3, 1, 5, 0x13)),
        ("bset", enc_r(0x14, 2, 4, 1, 5, 0x33)),
        ("czero.eqz", enc_r(0x07, 4, 3, 5, 5, 0x33)),
        ("mop.r.0", 0x81C0_4073 | (3 << 15) | (7 << 7)),
        ("wrs.nto", WRS_NTO),
    ] {
        let mut trap_code = Vec::new();
        // Set mtvec to trap handler at BASE + 0x100
        emit_li64(&mut trap_code, 1, BASE + 0x100);
        trap_code.push(csrrw(0, CSR_MTVEC, 1));
        trap_code.push(insn);
        // Should NOT reach here
        emit_exit(&mut trap_code, 0xFF);
        while trap_code.len() * 4 < 0x100 {
            trap_code.push(0x0000_0013);
        }
        // Trap handler: read mcause into a0 (x10), exit with (mcause << 1) | 1
        trap_code.push(csrrs(10, CSR_MCAUSE, 0));
        emit_li64(&mut trap_code, 31, TOHOST);
        trap_code.push(slli(10, 10, 1));
        trap_code.push(ori(10, 10, 1));
        trap_code.push(sd(10, 31, 0));
        trap_code.push(jal(0, 0));

        let (stop, _) = run_raw(
            &build_raw_words(&trap_code),
            IsaProfile::Rv64imafdc,
            false,
            Transport::Native,
            false,
            0,
            0x10000,
        );
        // mcause == 2 => tohost == (2 << 1) | 1 == 5
        assert_eq!(
            stop, 5,
            "{name} must trap IllegalInstruction under rv64imafdc"
        );
    }
}

#[test]
fn rva23_zcb_and_zcmop_compressed_parity_and_isolation() {
    // Build a raw byte stream mixing 32-bit setup and 16-bit Zcb / Zcmop instructions.
    let mut bytes = Vec::new();
    let emit32 = |buf: &mut Vec<u8>, w: u32| buf.extend_from_slice(&w.to_le_bytes());
    let emit16 = |buf: &mut Vec<u8>, h: u16| buf.extend_from_slice(&h.to_le_bytes());

    // Setup scratch buffer at BASE + 0x2000 in x8 (s0, c-reg 0)
    let mut setup = Vec::new();
    emit_li64(&mut setup, 8, BASE + 0x2000);
    emit_li64(&mut setup, 9, 0x1234_5678_9ABC_80FE); // x9 (s1, c-reg 1)
    emit_li64(&mut setup, 10, 0xFFFF_FFFF_FFFF_FFFD); // x10 (a0, c-reg 2) = -3
    emit_li64(&mut setup, 11, 7); // x11 (a1, c-reg 3)
    for w in setup {
        emit32(&mut bytes, w);
    }

    // Zcb stores/loads:
    // c.sb x9, 1(x8): funct6=0b100010, rs1'=0, uimm=1 (bit6=0, bit5=1 -> u[0]=1, u[1]=0), rs2'=1, op=00
    // bit layout: [15:10]=100010, [9:7]=rs1', [6]=uimm[0], [5]=uimm[1], [4:2]=rs2', [1:0]=00
    let c_sb_x9_1_x8: u16 = (0b100010 << 10) | (0 << 7) | (1 << 6) | (0 << 5) | (1 << 2);
    emit16(&mut bytes, c_sb_x9_1_x8);
    // c.lbu x12(c4), 1(x8): funct6=0b100000, rs1'=0, uimm=1, rd'=4, op=00
    let c_lbu_x12_1_x8: u16 = (0b100000 << 10) | (0 << 7) | (1 << 6) | (0 << 5) | (4 << 2);
    emit16(&mut bytes, c_lbu_x12_1_x8);

    // c.sh x9, 2(x8): funct6=0b100011, rs1'=0, [6]=0, [5]=uimm[1]=1, rs2'=1, op=00
    let c_sh_x9_2_x8: u16 = (0b100011 << 10) | (0 << 7) | (0 << 6) | (1 << 5) | (1 << 2);
    emit16(&mut bytes, c_sh_x9_2_x8);
    // c.lhu x13(c5), 2(x8): funct6=0b100001, rs1'=0, [6]=0 (lhu), [5]=uimm[1]=1, rd'=5
    let c_lhu_x13_2_x8: u16 = (0b100001 << 10) | (0 << 7) | (0 << 6) | (1 << 5) | (5 << 2);
    emit16(&mut bytes, c_lhu_x13_2_x8);
    // c.lh x14(c6), 2(x8): funct6=0b100001, rs1'=0, [6]=1 (lh), [5]=uimm[1]=1, rd'=6
    let c_lh_x14_2_x8: u16 = (0b100001 << 10) | (0 << 7) | (1 << 6) | (1 << 5) | (6 << 2);
    emit16(&mut bytes, c_lh_x14_2_x8);

    // c.mul x10(c2), x11(c3): 100111 | rd'=2 | 10 | rs2'=3 | 01 => -3 * 7 = -21
    let c_mul_x10_x11: u16 = (0b100111 << 10) | (2 << 7) | (0b10 << 5) | (3 << 2) | 0b01;
    emit16(&mut bytes, c_mul_x10_x11);

    // c.zext.b / c.sext.b / c.zext.h / c.sext.h / c.zext.w / c.not on copies of x9
    emit32(&mut bytes, addi(15, 9, 0)); // x15 (c7) = x9
                                        // c.zext.b x15(c7): 100111 | 7 | 11 | 000 | 01
    emit16(&mut bytes, (0b100111 << 10) | (7 << 7) | (0b11 << 5) | 0b01);
    emit32(&mut bytes, addi(16, 15, 0)); // save zext.b -> x16

    emit32(&mut bytes, addi(15, 9, 0));
    // c.sext.b x15(c7): rs2'=001
    emit16(
        &mut bytes,
        (0b100111 << 10) | (7 << 7) | (0b11 << 5) | (1 << 2) | 0b01,
    );
    emit32(&mut bytes, addi(17, 15, 0)); // save sext.b -> x17

    emit32(&mut bytes, addi(15, 9, 0));
    // c.zext.h x15(c7): rs2'=010
    emit16(
        &mut bytes,
        (0b100111 << 10) | (7 << 7) | (0b11 << 5) | (2 << 2) | 0b01,
    );
    emit32(&mut bytes, addi(18, 15, 0)); // save zext.h -> x18

    emit32(&mut bytes, addi(15, 9, 0));
    // c.sext.h x15(c7): rs2'=011
    emit16(
        &mut bytes,
        (0b100111 << 10) | (7 << 7) | (0b11 << 5) | (3 << 2) | 0b01,
    );
    emit32(&mut bytes, addi(19, 15, 0)); // save sext.h -> x19

    emit32(&mut bytes, addi(15, 9, 0));
    // c.zext.w x15(c7): rs2'=100
    emit16(
        &mut bytes,
        (0b100111 << 10) | (7 << 7) | (0b11 << 5) | (4 << 2) | 0b01,
    );
    emit32(&mut bytes, addi(20, 15, 0)); // save zext.w -> x20

    emit32(&mut bytes, addi(15, 9, 0));
    // c.not x15(c7): rs2'=101
    emit16(
        &mut bytes,
        (0b100111 << 10) | (7 << 7) | (0b11 << 5) | (5 << 2) | 0b01,
    );
    emit32(&mut bytes, addi(21, 15, 0)); // save not -> x21

    // Zcmop: c.mop.1 .. c.mop.15 (0x6081, 0x6181, ..., 0x6781) must all be no-ops!
    for n in (1u16..=15).step_by(2) {
        emit16(&mut bytes, 0x6001 | (n << 7));
    }

    // Pad to 4-byte alignment if needed, then verify all registers and exit.
    if !bytes.len().is_multiple_of(4) {
        emit16(&mut bytes, 0x0001); // c.nop
    }
    let mut check = Vec::new();
    emit_expect_eq(&mut check, 12, 0xFE, 1); // c.lbu
    emit_expect_eq(&mut check, 13, 0x80FE, 2); // c.lhu
    emit_expect_eq(&mut check, 14, (0x80FEu16 as i16 as i64) as u64, 3); // c.lh
    emit_expect_eq(&mut check, 10, (-21i64) as u64, 4); // c.mul
    emit_expect_eq(&mut check, 16, 0xFE, 5); // c.zext.b
    emit_expect_eq(&mut check, 17, (-2i64) as u64, 6); // c.sext.b
    emit_expect_eq(&mut check, 18, 0x80FE, 7); // c.zext.h
    emit_expect_eq(&mut check, 19, (0x80FEu16 as i16 as i64) as u64, 8); // c.sext.h
    emit_expect_eq(&mut check, 20, 0x9ABC_80FE, 9); // c.zext.w
    emit_expect_eq(&mut check, 21, !0x1234_5678_9ABC_80FEu64, 10); // c.not
    emit_exit(&mut check, 1);
    for w in check {
        emit32(&mut bytes, w);
    }

    let (stop_fast, _) = run_raw(
        &bytes,
        IsaProfile::Rva23Scalar,
        false,
        Transport::Native,
        false,
        0,
        0x10000,
    );
    let (stop_obs, _) = run_raw(
        &bytes,
        IsaProfile::Rva23Scalar,
        true,
        Transport::Native,
        false,
        0,
        0x10000,
    );
    assert_eq!(stop_fast, 1);
    assert_eq!(stop_obs, 1);

    // Isolation: c.zext.b and c.mop.1 trap IllegalInstruction with the 16-bit parcel in mtval on rv64imafdc.
    for parcel in [0x9F61u16, 0x6081u16] {
        let mut iso = Vec::new();
        let mut head = Vec::new();
        emit_li64(&mut head, 1, BASE + 0x100);
        head.push(csrrw(0, CSR_MTVEC, 1));
        for w in head {
            emit32(&mut iso, w);
        }
        emit16(&mut iso, parcel);
        emit16(&mut iso, 0x0001);
        let mut fail = Vec::new();
        emit_exit(&mut fail, 0xFF);
        for w in fail {
            emit32(&mut iso, w);
        }
        while iso.len() < 0x100 {
            emit32(&mut iso, 0x0000_0013);
        }
        let mut handler = Vec::new();
        handler.push(csrrs(10, CSR_MCAUSE, 0));
        handler.push(csrrs(11, CSR_MTVAL, 0));
        emit_expect_eq(&mut handler, 10, 2, 1);
        emit_expect_eq(&mut handler, 11, u64::from(parcel), 2);
        emit_exit(&mut handler, 1);
        for w in handler {
            emit32(&mut iso, w);
        }

        let (stop, _) = run_raw(
            &iso,
            IsaProfile::Rv64imafdc,
            false,
            Transport::Native,
            false,
            0,
            0x10000,
        );
        assert_eq!(stop, 1);
    }
}

#[test]
fn rva23_zfa_and_zfhmin_fp_parity_fs_dirty_and_isolation() {
    let mut code = Vec::new();

    // Enable mstatus.FS = Initial (0b01 << 13 = 0x2000)
    emit_li64(&mut code, 1, 0x2000);
    code.push(csrrw(0, CSR_MSTATUS, 1));

    // 1) FLI.S f1, 16 (1.0f = 0x3F80_0000) and FLI.D f2, 22 (3.0 = 0x4008_0000_0000_0000)
    // FLI.S: funct7=0x78, rs2=1, rs1=idx, funct3=0, op=0x53
    code.push(enc_r(0x78, 1, 16, 0, 1, 0x53));
    code.push(enc_r(0x79, 1, 22, 0, 2, 0x53));
    // Verify mstatus.FS became Dirty (0b11 << 13 = 0x6000)
    code.push(csrrs(5, CSR_MSTATUS, 0));
    code.push(enc_i(13, 5, 5, 5, 0x13)); // srli x5, x5, 13
    code.push(enc_i(3, 5, 7, 5, 0x13)); // andi x5, x5, 3
    emit_expect_eq(&mut code, 5, 3, 1);

    // fmv.x.w x6, f1 => 0x3F80_0000; fmv.x.d x7, f2 => 0x4008_0000_0000_0000
    code.push(enc_r(0x70, 0, 1, 0, 6, 0x53));
    emit_expect_eq(&mut code, 6, 0x3F80_0000, 2);
    code.push(enc_r(0x71, 0, 2, 0, 7, 0x53));
    emit_expect_eq(&mut code, 7, 0x4008_0000_0000_0000, 3);

    // 2) Zfhmin: FLH / FSH / FMV.H.X / FMV.X.H / FCVT.{S,D}.H / FCVT.H.{S,D}
    // Load 0xBC00 (-1.0f16) via FMV.H.X f3, x8
    emit_li64(&mut code, 8, 0xDEAD_BEEF_1234_BC00);
    code.push(enc_r(0x7A, 0, 8, 0, 3, 0x53)); // fmv.h.x f3, x8 (NaN-boxes low 16 bits!)
                                              // Verify upper 48 bits are all 1s via fmv.x.d x9, f3
    code.push(enc_r(0x71, 0, 3, 0, 9, 0x53));
    emit_expect_eq(&mut code, 9, 0xFFFF_FFFF_FFFF_BC00, 4);

    // Reset FS to Clean (0b10 << 13 = 0x4000), execute FMV.X.H x10, f3 -> sign-extends 0xBC00
    // AND must leave FS Clean (2)!
    emit_li64(&mut code, 1, 0x4000);
    code.push(csrrw(0, CSR_MSTATUS, 1));
    code.push(enc_r(0x72, 0, 3, 0, 10, 0x53)); // fmv.x.h x10, f3
    emit_expect_eq(&mut code, 10, 0xFFFF_FFFF_FFFF_BC00, 5);
    code.push(csrrs(5, CSR_MSTATUS, 0));
    code.push(enc_i(13, 5, 5, 5, 0x13));
    code.push(enc_i(3, 5, 7, 5, 0x13));
    emit_expect_eq(&mut code, 5, 2, 6); // FS stayed Clean

    // FSH f3, 0(x11) then FLH f4, 0(x11)
    emit_li64(&mut code, 11, BASE + 0x2000);
    code.push(fsh(3, 11, 0));
    code.push(flh(4, 11, 0));
    code.push(enc_r(0x71, 0, 4, 0, 12, 0x53)); // fmv.x.d x12, f4
    emit_expect_eq(&mut code, 12, 0xFFFF_FFFF_FFFF_BC00, 7);

    // FCVT.S.H f5, f4 (-1.0f16 -> -1.0f32 = 0xBF80_0000)
    code.push(enc_r(0x20, 2, 4, 0, 5, 0x53));
    code.push(enc_r(0x70, 0, 5, 0, 13, 0x53));
    emit_expect_eq(&mut code, 13, 0xFFFF_FFFF_BF80_0000, 8);

    // FCVT.D.H f6, f4 (-1.0f16 -> -1.0f64 = 0xBFF0_0000_0000_0000)
    code.push(enc_r(0x21, 2, 4, 0, 6, 0x53));
    code.push(enc_r(0x71, 0, 6, 0, 14, 0x53));
    emit_expect_eq(&mut code, 14, 0xBFF0_0000_0000_0000, 9);

    // Unboxed f16 read by FCVT.S.H must yield canonical f32 NaN (0x7FC0_0000)
    emit_li64(&mut code, 15, 0x0000_0000_0000_3C00); // NOT NaN-boxed!
    code.push(enc_r(0x79, 0, 15, 0, 7, 0x53)); // fmv.d.x f7, x15
    code.push(enc_r(0x20, 2, 7, 0, 8, 0x53)); // fcvt.s.h f8, f7
    code.push(enc_r(0x70, 0, 8, 0, 16, 0x53));
    emit_expect_eq(&mut code, 16, 0x7FC0_0000, 10);

    // FCVT.H.S (1.5f32 = 0x3FC0_0000 -> 0x3E00) and FCVT.H.D (3.0f64 -> 0x4200)
    emit_li64(&mut code, 17, 0x3FC0_0000);
    code.push(enc_r(0x78, 0, 17, 0, 9, 0x53)); // fmv.w.x f9, x17
    code.push(enc_r(0x22, 0, 9, 0, 10, 0x53)); // fcvt.h.s f10, f9, rne
    code.push(enc_r(0x71, 0, 10, 0, 18, 0x53));
    emit_expect_eq(&mut code, 18, 0xFFFF_FFFF_FFFF_3E00, 11);

    code.push(enc_r(0x22, 1, 2, 0, 11, 0x53)); // fcvt.h.d f11, f2 (3.0), rne
    code.push(enc_r(0x71, 0, 11, 0, 19, 0x53));
    emit_expect_eq(&mut code, 19, 0xFFFF_FFFF_FFFF_4200, 12);

    // 3) Zfa: FMINM / FMAXM / FLEQ / FLTQ / FROUND / FROUNDNX / FCVTMOD.W.D
    code.push(csrrwi(0, CSR_FFLAGS, 0));
    code.push(enc_r(0x78, 1, 31, 0, 12, 0x53)); // fli.s f12, 31 (qNaN)
    code.push(enc_r(0x14, 12, 1, 2, 13, 0x53)); // fminm.s f13, f1(1.0), f12(qNaN) -> qNaN
    code.push(enc_r(0x70, 0, 13, 0, 20, 0x53));
    emit_expect_eq(&mut code, 20, 0x7FC0_0000, 13);

    // fleq.s / fltq.s with qNaN -> 0 with NO NV flag!
    code.push(enc_r(0x50, 12, 1, 4, 21, 0x53)); // fleq.s x21, f1, f12
    code.push(enc_r(0x50, 12, 1, 5, 22, 0x53)); // fltq.s x22, f1, f12
    code.push(csrrs(23, CSR_FFLAGS, 0));
    emit_expect_eq(&mut code, 21, 0, 14);
    emit_expect_eq(&mut code, 22, 0, 15);
    emit_expect_eq(&mut code, 23, 0, 16); // quiet: fflags == 0

    // fround.s f14, f9(1.5), rne -> 2.0 (0x4000_0000), fflags stays 0!
    code.push(enc_r(0x20, 4, 9, 0, 14, 0x53));
    code.push(enc_r(0x70, 0, 14, 0, 24, 0x53));
    code.push(csrrs(25, CSR_FFLAGS, 0));
    emit_expect_eq(&mut code, 24, 0x4000_0000, 17);
    emit_expect_eq(&mut code, 25, 0, 18);

    // froundnx.s f15, f9(1.5), rmm (rm=4) -> 2.0, sets NX (bit 0 = 1)
    code.push(enc_r(0x20, 5, 9, 4, 15, 0x53));
    code.push(csrrs(25, CSR_FFLAGS, 0));
    emit_expect_eq(&mut code, 25, 1, 19);

    // fcvtmod.w.d on 2^32 + 5 (0x41F0_0000_0050_0000) -> 5, sets NV (bit 4 = 16)
    code.push(csrrwi(0, CSR_FFLAGS, 0));
    emit_li64(&mut code, 26, 0x41F0_0000_0050_0000);
    code.push(enc_r(0x79, 0, 26, 0, 16, 0x53)); // fmv.d.x f16, x26
    code.push(enc_r(0x61, 8, 16, 1, 27, 0x53)); // fcvtmod.w.d x27, f16, rtz
    code.push(csrrs(28, CSR_FFLAGS, 0));
    emit_expect_eq(&mut code, 27, 5, 20);
    emit_expect_eq(&mut code, 28, 16, 21); // NV set

    // Double-precision Zfa coverage: fmaxm.s, fminm.d, fmaxm.d, fleq.d, fltq.d, fround.d, froundnx.d
    code.push(csrrwi(0, CSR_FFLAGS, 0));
    code.push(enc_r(0x14, 12, 1, 3, 13, 0x53)); // fmaxm.s f13, f1(1.0), f12(qNaN) -> qNaN
    code.push(enc_r(0x70, 0, 13, 0, 20, 0x53));
    emit_expect_eq(&mut code, 20, 0x7FC0_0000, 22);

    code.push(enc_r(0x79, 1, 31, 0, 17, 0x53)); // fli.d f17, 31 (qNaN)
    code.push(enc_r(0x15, 17, 2, 2, 18, 0x53)); // fminm.d f18, f2(3.0), f17(qNaN) -> qNaN
    code.push(enc_r(0x71, 0, 18, 0, 20, 0x53));
    emit_expect_eq(&mut code, 20, 0x7FF8_0000_0000_0000, 23);
    code.push(enc_r(0x15, 17, 2, 3, 18, 0x53)); // fmaxm.d f18, f2(3.0), f17(qNaN) -> qNaN
    code.push(enc_r(0x71, 0, 18, 0, 20, 0x53));
    emit_expect_eq(&mut code, 20, 0x7FF8_0000_0000_0000, 24);

    code.push(enc_r(0x51, 17, 2, 4, 21, 0x53)); // fleq.d x21, f2, qNaN -> 0, no NV
    code.push(enc_r(0x51, 17, 2, 5, 22, 0x53)); // fltq.d x22, f2, qNaN -> 0, no NV
    code.push(csrrs(23, CSR_FFLAGS, 0));
    emit_expect_eq(&mut code, 21, 0, 25);
    emit_expect_eq(&mut code, 22, 0, 26);
    emit_expect_eq(&mut code, 23, 0, 27);

    // fround.d / froundnx.d on 2.5 (fli.d idx=21 = 0x4004_0000_0000_0000): RNE -> 2.0 (0x4000...), RMM -> 3.0 (0x4008...)
    code.push(enc_r(0x79, 1, 21, 0, 19, 0x53)); // fli.d f19, 21 (2.5)
    code.push(enc_r(0x21, 4, 19, 0, 20, 0x53)); // fround.d f20, f19, rne -> 2.0, no NX
    code.push(enc_r(0x71, 0, 20, 0, 24, 0x53));
    code.push(csrrs(25, CSR_FFLAGS, 0));
    emit_expect_eq(&mut code, 24, 0x4000_0000_0000_0000, 28);
    emit_expect_eq(&mut code, 25, 0, 29);

    code.push(enc_r(0x21, 5, 19, 4, 20, 0x53)); // froundnx.d f20, f19, rmm -> 3.0, NX set
    code.push(enc_r(0x71, 0, 20, 0, 24, 0x53));
    code.push(csrrs(25, CSR_FFLAGS, 0));
    emit_expect_eq(&mut code, 24, 0x4008_0000_0000_0000, 30);
    emit_expect_eq(&mut code, 25, 1, 31);

    emit_exit(&mut code, 1);

    let bytes = build_raw_words(&code);
    let (stop_fast, _) = run_raw(
        &bytes,
        IsaProfile::Rva23Scalar,
        false,
        Transport::Native,
        false,
        0,
        0x10000,
    );
    let (stop_obs, _) = run_raw(
        &bytes,
        IsaProfile::Rva23Scalar,
        true,
        Transport::Native,
        false,
        0,
        0x10000,
    );
    assert_eq!(stop_fast, 1);
    assert_eq!(stop_obs, 1);

    // Isolation & FS=Off trap checks
    for (isa, fs_bits, insn, label) in [
        (
            IsaProfile::Rv64imafdc,
            0x2000u64,
            enc_r(0x78, 1, 16, 0, 1, 0x53),
            "fli.s on rv64imafdc",
        ),
        (
            IsaProfile::Rv64imafdc,
            0x2000u64,
            enc_r(0x14, 1, 1, 2, 1, 0x53),
            "fminm.s on rv64imafdc",
        ),
        (
            IsaProfile::Rv64imafdc,
            0x2000u64,
            flh(1, 0, 0),
            "flh on rv64imafdc",
        ),
        (
            IsaProfile::Rv64imafdc,
            0x2000u64,
            enc_r(0x72, 0, 1, 0, 5, 0x53),
            "fmv.x.h on rv64imafdc",
        ),
        (
            IsaProfile::Rva23Scalar,
            0x0000u64,
            enc_r(0x78, 1, 16, 0, 1, 0x53),
            "fli.s with FS=Off",
        ),
        (
            IsaProfile::Rva23Scalar,
            0x0000u64,
            flh(1, 0, 0),
            "flh with FS=Off",
        ),
        (
            IsaProfile::Rva23Scalar,
            0x0000u64,
            enc_r(0x72, 0, 1, 0, 5, 0x53),
            "fmv.x.h with FS=Off",
        ),
        // Reserved rm=5 on FCVT.S.H must trap IllegalInstruction
        (
            IsaProfile::Rva23Scalar,
            0x2000u64,
            enc_r(0x20, 2, 1, 5, 2, 0x53),
            "fcvt.s.h rm=5",
        ),
    ] {
        let mut t = Vec::new();
        emit_li64(&mut t, 1, BASE + 0x100);
        t.push(csrrw(0, CSR_MTVEC, 1));
        emit_li64(&mut t, 2, fs_bits);
        t.push(csrrw(0, CSR_MSTATUS, 2));
        t.push(insn);
        emit_exit(&mut t, 0xFF);
        while t.len() * 4 < 0x100 {
            t.push(0x0000_0013);
        }
        t.push(csrrs(10, CSR_MCAUSE, 0));
        emit_expect_eq(&mut t, 10, 2, 1);
        emit_exit(&mut t, 1);

        let (stop, _) = run_raw(
            &build_raw_words(&t),
            isa,
            false,
            Transport::Native,
            false,
            0,
            0x10000,
        );
        assert_eq!(stop, 1, "{label}");
    }
    let _ = CSR_FRM;
    let _ = CSR_FCSR;
}

#[test]
fn zfa_claims_only_sd_leaves_hq_unclaimed_and_collision_free() {
    use ruscv_sim::ext::{
        zfa_extension, CompositionRoute, ContextStatusClass, EncodingClaim, ExtensionClass,
        ExtensionDescriptor, ExtensionExecError, ExtensionExecOutcome, ExtensionHost, ExtensionId,
        ExtensionInstruction, ExtensionRegistry, IsaExtension, TransactionBudget,
    };

    let zfa = zfa_extension();
    let claims = &zfa.descriptor().encodings;
    let is_claimed = |word: u32| claims.iter().any(|c| c.matches(word));

    // All fmt-parameterized Zfa ops match fmt=0 (.S) and fmt=1 (.D), never fmt=2 (.H) or fmt=3 (.Q).
    for (name, base_fmt0) in [
        ("fli", enc_r(0x78, 1, 16, 0, 1, 0x53)),
        ("fminm", enc_r(0x14, 2, 1, 2, 3, 0x53)),
        ("fmaxm", enc_r(0x14, 2, 1, 3, 3, 0x53)),
        ("fround", enc_r(0x20, 4, 1, 0, 3, 0x53)),
        ("froundnx", enc_r(0x20, 5, 1, 0, 3, 0x53)),
        ("fleq", enc_r(0x50, 2, 1, 4, 3, 0x53)),
        ("fltq", enc_r(0x50, 2, 1, 5, 3, 0x53)),
    ] {
        assert!(is_claimed(base_fmt0), "{name}.s (fmt=0) must be claimed");
        assert!(
            is_claimed(base_fmt0 | (1 << 25)),
            "{name}.d (fmt=1) must be claimed"
        );
        assert!(
            !is_claimed(base_fmt0 | (2 << 25)),
            "{name}.h (fmt=2) must NOT be claimed"
        );
        assert!(
            !is_claimed(base_fmt0 | (3 << 25)),
            "{name}.q (fmt=3) must NOT be claimed"
        );
    }

    // fcvtmod.w.d is strictly fmt=1 (.D).
    let fcvtmod_d = enc_r(0x61, 8, 1, 1, 3, 0x53);
    assert!(is_claimed(fcvtmod_d));
    assert!(!is_claimed(fcvtmod_d & !(3 << 25)));
    assert!(!is_claimed((fcvtmod_d & !(3 << 25)) | (2 << 25)));
    assert!(!is_claimed((fcvtmod_d & !(3 << 25)) | (3 << 25)));

    // Dummy Zfh/Q peer claiming fmt=2 (.H) and fmt=3 (.Q) registers alongside Zfa with no collision.
    #[derive(Debug)]
    struct DummyHq(ExtensionDescriptor);
    impl IsaExtension for DummyHq {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            _: ExtensionInstruction,
            _: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            Ok(ExtensionExecOutcome::default())
        }
    }
    let hq = Arc::new(DummyHq(ExtensionDescriptor {
        id: ExtensionId::new("dummy-hq", "1.0"),
        class: ExtensionClass::StandardOrDraft {
            spec_name: "ZfhQ".into(),
            spec_version: "1.0".into(),
            ratified: true,
            misa_bit: None,
        },
        encodings: vec![
            EncodingClaim::new_32(0xFFF0_707F, 0xF410_0053), // fli.h
            EncodingClaim::new_32(0xFE00_707F, 0x2C00_2053), // fminm.h
            EncodingClaim::new_32(0xFE00_707F, 0x2E00_2053), // fminm.q
            EncodingClaim::new_32(0xFE00_707F, 0x2C00_3053), // fmaxm.h
            EncodingClaim::new_32(0xFE00_707F, 0x2E00_3053), // fmaxm.q
            EncodingClaim::new_32(0xFFF0_007F, 0x4440_0053), // fround.h
            EncodingClaim::new_32(0xFFF0_007F, 0x4650_0053), // froundnx.q
            EncodingClaim::new_32(0xFE00_707F, 0xA400_4053), // fleq.h
            EncodingClaim::new_32(0xFE00_707F, 0xA600_5053), // fltq.q
        ],
        csrs: Vec::new(),
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: true,
        budget: TransactionBudget::ZERO,
    }));
    ExtensionRegistry::build(
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        vec![zfa, hq],
    )
    .expect("Zfa (.S/.D) must compose collision-free with fmt=2/3 (.H/.Q) claims");

    // Unclaimed fmt=2 (.H) and fmt=3 (.Q) encodings trap IllegalInstruction on Rva23Scalar.
    for (insn, label) in [
        (enc_r(0x16, 2, 1, 2, 3, 0x53), "fminm.h"),
        (enc_r(0x17, 2, 1, 2, 3, 0x53), "fminm.q"),
        (enc_r(0x52, 2, 1, 4, 3, 0x53), "fleq.h"),
        (enc_r(0x53, 2, 1, 5, 3, 0x53), "fltq.q"),
    ] {
        let mut t = Vec::new();
        emit_li64(&mut t, 1, BASE + 0x100);
        t.push(csrrw(0, CSR_MTVEC, 1));
        emit_li64(&mut t, 2, 0x2000);
        t.push(csrrw(0, CSR_MSTATUS, 2));
        t.push(insn);
        emit_exit(&mut t, 0xFF);
        while t.len() * 4 < 0x100 {
            t.push(0x0000_0013);
        }
        t.push(csrrs(10, CSR_MCAUSE, 0));
        emit_expect_eq(&mut t, 10, 2, 1);
        emit_exit(&mut t, 1);

        let (stop, _) = run_raw(
            &build_raw_words(&t),
            IsaProfile::Rva23Scalar,
            false,
            Transport::Native,
            false,
            0,
            0x10000,
        );
        assert_eq!(stop, 1, "{label} must trap IllegalInstruction");
    }
}

#[test]
fn rva23_zicbom_zicboz_zicbop_warl_privileges_sv39_and_coherence() {
    // Part 1: M-mode WARL, cbo.zero 64B alignment + LR/SC invalidation, prefetch non-faulting,
    // and MMIO cbo.zero / cbo.flush StoreAccessFault with tval = original rs1.
    let mut code = Vec::new();
    emit_li64(&mut code, 1, BASE + 0x1000); // trap handler
    code.push(csrrw(0, CSR_MTVEC, 1));

    // WARL on menvcfg & senvcfg: write CBIE=0b10 (0x20), CBCFE=1 (0x40), CBZE=1 (0x80) -> CBIE legalized to 0b00!
    emit_li64(&mut code, 2, 0xE0);
    code.push(csrrw(0, CSR_MENVCFG, 2));
    code.push(csrrs(3, CSR_MENVCFG, 0));
    emit_expect_eq(&mut code, 3, 0xC0, 1);

    code.push(csrrw(0, CSR_SENVCFG, 2));
    code.push(csrrs(3, CSR_SENVCFG, 0));
    emit_expect_eq(&mut code, 3, 0xC0, 2);

    // Valid CBIE=0b11 | CBCFE | CBZE (0xF0) sticks.
    emit_li64(&mut code, 2, 0xF0);
    code.push(csrrw(0, CSR_MENVCFG, 2));
    code.push(csrrs(3, CSR_MENVCFG, 0));
    emit_expect_eq(&mut code, 3, 0xF0, 3);

    // Fill [BASE+0x2000 .. BASE+0x20C0) with non-zero bytes, then cbo.zero on unaligned BASE+0x2057
    // (must zero [BASE+0x2040 .. BASE+0x2080) and preserve BASE+0x2038 and BASE+0x2080).
    emit_li64(&mut code, 4, BASE + 0x2038);
    emit_li64(&mut code, 5, 0xA5A5_A5A5_A5A5_A5A5);
    for i in 0..10 {
        code.push(sd(5, 4, i * 8));
    }
    // Establish LR reservation inside the target 64-byte block; cbo.zero must clear it so SC fails (!= 0)!
    emit_li64(&mut code, 6, BASE + 0x2050);
    code.push(lr_d(7, 6));
    emit_li64(&mut code, 8, BASE + 0x2057); // unaligned inside [0x2040, 0x2080)
    code.push(cbo_zero(8));
    code.push(sc_d(9, 5, 6));
    // SC must fail (rd != 0) because cbo.zero wrote the block!
    emit_expect_eq(&mut code, 9, 1, 4);

    // Check guard words before/after block are intact and block words are zero
    code.push(ld(10, 4, 0)); // BASE+0x2038
    emit_expect_eq(&mut code, 10, 0xA5A5_A5A5_A5A5_A5A5, 5);
    code.push(ld(10, 4, 8)); // BASE+0x2040
    emit_expect_eq(&mut code, 10, 0, 6);
    code.push(ld(10, 4, 64)); // BASE+0x2078
    emit_expect_eq(&mut code, 10, 0, 7);
    code.push(ld(10, 4, 72)); // BASE+0x2080
    emit_expect_eq(&mut code, 10, 0xA5A5_A5A5_A5A5_A5A5, 8);

    // cbo.clean / cbo.flush / cbo.inval on valid RAM must succeed cleanly
    code.push(cbo_clean(8));
    code.push(cbo_flush(8));
    code.push(cbo_inval(8));

    // Zicbop prefetch.{i,r,w} on unmapped address must NOT fault!
    emit_li64(&mut code, 11, 0xDEAD_BEEF_0000);
    code.push(prefetch_i(11, 0));
    code.push(prefetch_r(11, 32));
    code.push(prefetch_w(11, 64));

    // cbo.zero on MMIO UART+5 must trap StoreAccessFault (7) with mtval == UART+5!
    emit_li64(&mut code, 12, SYSTEM_BUS_UART_BASE + 5);
    emit_li64(&mut code, 13, 0); // trap count
    code.push(cbo_zero(12));
    emit_expect_eq(&mut code, 13, 1, 9);
    emit_expect_eq(&mut code, 14, 7, 10); // mcause == StoreAccessFault
    emit_expect_eq(&mut code, 15, SYSTEM_BUS_UART_BASE + 5, 11); // mtval == original rs1

    emit_exit(&mut code, 1);

    assert!(
        code.len() * 4 <= 0x1000,
        "code overflowed handler at 0x1000: {:#x}",
        code.len() * 4
    );
    while code.len() * 4 < 0x1000 {
        code.push(0x0000_0013);
    }
    // Trap handler at BASE + 0x1000: record mcause->x14, mtval->x15, increment x13, advance mepc by 4
    code.push(csrrs(14, CSR_MCAUSE, 0));
    code.push(csrrs(15, CSR_MTVAL, 0));
    code.push(addi(13, 13, 1));
    code.push(csrrs(16, CSR_MEPC, 0));
    code.push(addi(16, 16, 4));
    code.push(csrrw(0, CSR_MEPC, 16));
    code.push(MRET);

    let bytes = build_raw_words(&code);
    for (transport, dmi) in [
        (Transport::Native, false),
        (Transport::Tlm(Arc::new(ZeroDelayRam::new())), true),
    ] {
        let (stop, _) = run_raw(
            &bytes,
            IsaProfile::Rva23Scalar,
            false,
            transport,
            dmi,
            0,
            0x10000,
        );
        assert_eq!(stop, 1);
    }

    // Part 2: Sv39 S-mode permission check & *envcfg gating:
    // - menvcfg.CBZE=0 -> S-mode cbo.zero traps IllegalInstruction (2)
    // - menvcfg.CBIE=0b01 (Flush), CBCFE=1, CBZE=1 on a Read-Only Sv39 page (R=1, W=0):
    //   * cbo.clean / cbo.flush / cbo.inval(Flush) SUCCEED
    //   * cbo.zero traps StorePageFault (15) with stval == original unaligned rs1!
    // - menvcfg.CBIE=0b11 (Inval) on the same Read-Only page:
    //   * cbo.inval traps StorePageFault (15) with stval == original unaligned rs1!
    let mut sv = Vec::new();
    // Root L2 page table at BASE + 0x10000 (1 GiB leaf for code/data at BASE, plus L1->L0 for VA 0x1_0000_0000)
    // Actually simpler: map two 4 KiB pages via L2(0x10000) -> L1(0x11000) -> L0(0x12000):
    //   - VA 0x8000_0000..0x8000_4000 (4 pages): RWX + A + D (code + stack + tohost)
    //   - VA 0x8000_5000: Read-Only (V|R|A = 0x43, W=0) mapped to PA 0x8000_5000
    // Delegate IllegalInstruction (bit 2) and StorePageFault (bit 15) to S-mode!
    emit_li64(&mut sv, 1, (1 << 2) | (1 << 15));
    sv.push(csrrw(0, CSR_MEDELEG, 1));
    emit_li64(&mut sv, 1, BASE + 0x2400);
    sv.push(csrrw(0, CSR_STVEC, 1));

    // Build Sv39 page tables for BASE = 0x8000_0000 (VPN2=2, VPN1=0, VPN0=0..5)
    let l2 = BASE + 0x10000;
    let l1 = BASE + 0x11000;
    let l0 = BASE + 0x12000;
    emit_li64(&mut sv, 2, l2);
    emit_li64(&mut sv, 3, ((l1 >> 12) << 10) | 0x01); // non-leaf valid
    sv.push(sd(3, 2, 2 * 8)); // VPN2 = 2
    emit_li64(&mut sv, 2, l1);
    emit_li64(&mut sv, 3, ((l0 >> 12) << 10) | 0x01);
    sv.push(sd(3, 2, 0)); // VPN1 = 0
    emit_li64(&mut sv, 2, l0);
    // Pages 0..=4: RWX + A + D + V = 0xCF
    for p in 0u64..5 {
        let pa = BASE + p * 0x1000;
        emit_li64(&mut sv, 3, ((pa >> 12) << 10) | 0xCF);
        sv.push(sd(3, 2, (p * 8) as i32));
    }
    // Page 5 (0x8000_5000): R + A + V = 0x43 (NO W!)
    emit_li64(&mut sv, 3, (((BASE + 0x5000) >> 12) << 10) | 0x43);
    sv.push(sd(3, 2, 5 * 8));
    // Page 6 (0x8000_6000): R + W + A + V = 0x47 (D = 0!)
    emit_li64(&mut sv, 3, (((BASE + 0x6000) >> 12) << 10) | 0x47);
    sv.push(sd(3, 2, 6 * 8));
    // Page 7 (0x8000_7000): X + A + V = 0x49 (neither R nor W!)
    emit_li64(&mut sv, 3, (((BASE + 0x7000) >> 12) << 10) | 0x49);
    sv.push(sd(3, 2, 7 * 8));
    // Page 14 (0x8000_E000): L0 page table (RWAD = 0xC7) so S-mode can inspect PTE D bit
    emit_li64(&mut sv, 3, ((l0 >> 12) << 10) | 0xC7);
    sv.push(sd(3, 2, 14 * 8));
    // Page 15 (0x8000_F000): TOHOST page (RWAD = 0xC7)
    emit_li64(&mut sv, 3, ((TOHOST >> 12) << 10) | 0xC7);
    sv.push(sd(3, 2, 15 * 8));

    // Enable Sv39 satp = (8 << 60) | (l2 >> 12)
    emit_li64(&mut sv, 2, (8u64 << 60) | (l2 >> 12));
    sv.push(csrrw(0, CSR_SATP, 2));
    sv.push(SFENCE_VMA);

    // Start with menvcfg = 0 (all CBO forbidden in S-mode); enter S-mode at BASE + 0x1000
    sv.push(csrrw(0, CSR_MENVCFG, 0));
    emit_li64(&mut sv, 2, BASE + 0x1000);
    sv.push(csrrw(0, CSR_MEPC, 2));
    emit_li64(&mut sv, 2, 1u64 << 11); // MPP = S-mode (1)
    sv.push(csrrw(0, CSR_MSTATUS, 2));
    // M-mode trap handler at BASE + 0x2000 (handles ECALL from S-mode to update menvcfg!)
    emit_li64(&mut sv, 2, BASE + 0x2000);
    sv.push(csrrw(0, CSR_MTVEC, 2));
    sv.push(MRET);

    // S-mode entry at BASE + 0x1000
    assert!(
        sv.len() * 4 <= 0x1000,
        "M setup overflowed 0x1000: {:#x}",
        sv.len() * 4
    );
    while sv.len() * 4 < 0x1000 {
        sv.push(0x0000_0013);
    }
    emit_li64(&mut sv, 20, BASE + 0x5019); // unaligned VA in read-only page 5
    emit_li64(&mut sv, 21, 0); // S trap counter
                               // (a) menvcfg = 0 -> cbo.zero must trap IllegalInstruction (2) to S-mode
    sv.push(cbo_zero(20));
    emit_expect_eq(&mut sv, 21, 1, 20);
    emit_expect_eq(&mut sv, 22, 2, 21); // scause == IllegalInstruction

    // Ask M-mode (ecall with a0 = new menvcfg) to set CBIE=0b01 | CBCFE | CBZE = 0xD0
    emit_li64(&mut sv, 10, 0xD0);
    sv.push(0x0000_0073); // ecall

    // (b) On R-only page 5 with CBIE=0b01 (Flush): clean, flush, inval ALL succeed (no trap!)
    sv.push(cbo_clean(20));
    sv.push(cbo_flush(20));
    sv.push(cbo_inval(20));
    emit_expect_eq(&mut sv, 21, 1, 22); // still 1 trap

    // (c) cbo.zero on R-only page 5 must trap StorePageFault (15) with stval == BASE + 0x5019
    sv.push(cbo_zero(20));
    emit_expect_eq(&mut sv, 21, 2, 23);
    emit_expect_eq(&mut sv, 22, 15, 24);
    emit_expect_eq(&mut sv, 23, BASE + 0x5019, 25);

    // Ask M-mode to set CBIE=0b11 (Inval) | CBCFE | CBZE = 0xF0
    emit_li64(&mut sv, 10, 0xF0);
    sv.push(0x0000_0073); // ecall

    // (d) Per ratified RISC-V CMO 1.0 §2.5.1, cbo.inval with CBIE=0b11 requires R or W
    //     (NOT W-only!), so on readable RO page 5 it MUST succeed with zero traps!
    sv.push(cbo_inval(20));
    emit_expect_eq(&mut sv, 21, 2, 26);

    // (e) On writable page 6 with D=0 (0x47), cbo.clean / cbo.flush / cbo.inval (CBIE=0b11)
    //     ALL succeed AND must leave PTE bit D (0x80) clear (0)!
    emit_li64(&mut sv, 19, BASE + 0x6023);
    sv.push(cbo_clean(19));
    sv.push(cbo_flush(19));
    sv.push(cbo_inval(19));
    emit_expect_eq(&mut sv, 21, 2, 27);
    emit_li64(&mut sv, 18, BASE + 0xE000 + 6 * 8); // VA of L0[6]
    sv.push(ld(17, 18, 0));
    sv.push(enc_i(0x80, 17, 7, 17, 0x13)); // andi x17, x17, 0x80 (PTE.D)
    emit_expect_eq(&mut sv, 17, 0, 28); // PTE.D must remain 0!

    // (f) On execute-only page 7 (neither R nor W, MXR=0), cbo.inval/clean/flush MUST trap
    //     StorePageFault (15) with stval == original unaligned rs1!
    emit_li64(&mut sv, 19, BASE + 0x702B);
    sv.push(cbo_inval(19));
    emit_expect_eq(&mut sv, 21, 3, 29);
    emit_expect_eq(&mut sv, 22, 15, 30);
    emit_expect_eq(&mut sv, 23, BASE + 0x702B, 31);

    emit_exit(&mut sv, 1);

    // M-mode ECALL handler at BASE + 0x2000: menvcfg = a0; mepc += 4; mret
    assert!(
        sv.len() * 4 <= 0x2000,
        "S body overflowed 0x2000: {:#x}",
        sv.len() * 4
    );
    while sv.len() * 4 < 0x2000 {
        sv.push(0x0000_0013);
    }
    sv.push(csrrw(0, CSR_MENVCFG, 10));
    sv.push(csrrs(25, CSR_MEPC, 0));
    sv.push(addi(25, 25, 4));
    sv.push(csrrw(0, CSR_MEPC, 25));
    sv.push(MRET);

    // S-mode trap handler at BASE + 0x2400: scause->x22, stval->x23, x21++, sepc+=4, sret
    assert!(
        sv.len() * 4 <= 0x2400,
        "M handler overflowed 0x2400: {:#x}",
        sv.len() * 4
    );
    while sv.len() * 4 < 0x2400 {
        sv.push(0x0000_0013);
    }
    sv.push(csrrs(22, CSR_SCAUSE, 0));
    sv.push(csrrs(23, CSR_STVAL, 0));
    sv.push(addi(21, 21, 1));
    sv.push(csrrs(24, CSR_SEPC, 0));
    sv.push(addi(24, 24, 4));
    sv.push(csrrw(0, CSR_SEPC, 24));
    sv.push(SRET);

    let (stop, _) = run_raw(
        &build_raw_words(&sv),
        IsaProfile::Rva23Scalar,
        false,
        Transport::Native,
        false,
        0,
        0x20000,
    );
    assert_eq!(stop, 1);
    let _ = CSR_SSTATUS;
}

#[test]
fn rva23_zicclsm_misaligned_scalar_native_tlm_dmi_quantum_and_sv39() {
    // Part 1: M-mode misaligned integer & FP loads/stores across odd offsets + negative tests
    // for misaligned atomic (must trap Store/LoadAddressMisaligned) and misaligned MMIO (AccessFault).
    let mut code = Vec::new();
    emit_li64(&mut code, 1, BASE + 0x1000); // trap handler
    code.push(csrrw(0, CSR_MTVEC, 1));
    emit_li64(&mut code, 1, 0x2000); // mstatus.FS = Initial
    code.push(csrrw(0, CSR_MSTATUS, 1));

    emit_li64(&mut code, 2, BASE + 0x2000);
    emit_li64(&mut code, 3, 0x0123_4567_89AB_CDEF);

    // Misaligned SD/LD/LW/LWU/LH/LHU at +1, +3, +5
    code.push(sd(3, 2, 1));
    code.push(ld(4, 2, 1));
    emit_expect_eq(&mut code, 4, 0x0123_4567_89AB_CDEF, 1);
    code.push(lw(4, 2, 1));
    emit_expect_eq(&mut code, 4, (0x89AB_CDEFu32 as i32 as i64) as u64, 2);
    code.push(lwu(4, 2, 1));
    emit_expect_eq(&mut code, 4, 0x89AB_CDEF, 3);
    code.push(lh(4, 2, 1));
    emit_expect_eq(&mut code, 4, (0xCDEFu16 as i16 as i64) as u64, 4);
    code.push(lhu(4, 2, 1));
    emit_expect_eq(&mut code, 4, 0xCDEF, 5);

    // Misaligned SW / SH at +3 and +5
    emit_li64(&mut code, 5, 0xCAFE_BABE);
    code.push(sw(5, 2, 3));
    code.push(lwu(4, 2, 3));
    emit_expect_eq(&mut code, 4, 0xCAFE_BABE, 6);
    emit_li64(&mut code, 5, 0x5AA5);
    code.push(sh(5, 2, 5));
    code.push(lhu(4, 2, 5));
    emit_expect_eq(&mut code, 4, 0x5AA5, 7);

    // Misaligned FLH/FSH (+1), FLW/FSW (+3), FLD/FSD (+5)
    emit_li64(&mut code, 5, 0x3C00); // 1.0f16
    code.push(enc_r(0x7A, 0, 5, 0, 1, 0x53)); // fmv.h.x f1, x5
    code.push(fsh(1, 2, 0x21));
    code.push(flh(2, 2, 0x21));
    code.push(enc_r(0x71, 0, 2, 0, 6, 0x53));
    emit_expect_eq(&mut code, 6, 0xFFFF_FFFF_FFFF_3C00, 8);

    emit_li64(&mut code, 5, 0x3F80_0000);
    code.push(enc_r(0x78, 0, 5, 0, 3, 0x53)); // fmv.w.x f3, x5
    code.push(fsw(3, 2, 0x33));
    code.push(flw(4, 2, 0x33));
    code.push(enc_r(0x70, 0, 4, 0, 6, 0x53));
    emit_expect_eq(&mut code, 6, 0x3F80_0000, 9);

    emit_li64(&mut code, 5, 0x4009_21FB_5444_2D18);
    code.push(enc_r(0x79, 0, 5, 0, 5, 0x53)); // fmv.d.x f5, x5
    code.push(fsd(5, 2, 0x45));
    code.push(fld(6, 2, 0x45));
    code.push(enc_r(0x71, 0, 6, 0, 6, 0x53));
    emit_expect_eq(&mut code, 6, 0x4009_21FB_5444_2D18, 10);

    // Misaligned LR.D at BASE+0x2001 MUST still trap LoadAddressMisaligned (4)!
    emit_li64(&mut code, 13, 0); // trap count
    emit_li64(&mut code, 7, BASE + 0x2001);
    code.push(lr_d(8, 7));
    emit_expect_eq(&mut code, 13, 1, 11);
    emit_expect_eq(&mut code, 14, 4, 12); // LoadAddressMisaligned
    emit_expect_eq(&mut code, 15, BASE + 0x2001, 13);

    // Misaligned SW to MMIO UART+1 MUST trap StoreAccessFault (7) with zero side effects!
    emit_li64(&mut code, 7, SYSTEM_BUS_UART_BASE + 1);
    code.push(sw(5, 7, 0));
    emit_expect_eq(&mut code, 13, 2, 14);
    emit_expect_eq(&mut code, 14, 7, 15); // StoreAccessFault
    emit_expect_eq(&mut code, 15, SYSTEM_BUS_UART_BASE + 1, 16);

    emit_exit(&mut code, 1);

    assert!(
        code.len() * 4 <= 0x1000,
        "zicclsm code overflowed 0x1000: {:#x}",
        code.len() * 4
    );
    while code.len() * 4 < 0x1000 {
        code.push(0x0000_0013);
    }
    code.push(csrrs(14, CSR_MCAUSE, 0));
    code.push(csrrs(15, CSR_MTVAL, 0));
    code.push(addi(13, 13, 1));
    code.push(csrrs(16, CSR_MEPC, 0));
    code.push(addi(16, 16, 4));
    code.push(csrrw(0, CSR_MEPC, 16));
    code.push(MRET);

    let bytes = build_raw_words(&code);
    for (observed, transport, dmi, quantum) in [
        (false, Transport::Native, false, 0),
        (true, Transport::Native, false, 0),
        (
            false,
            Transport::Tlm(Arc::new(ZeroDelayRam::new())),
            false,
            0,
        ),
        (
            false,
            Transport::Tlm(Arc::new(ZeroDelayRam::new())),
            true,
            64,
        ),
    ] {
        let (stop, _) = run_raw(
            &bytes,
            IsaProfile::Rva23Scalar,
            observed,
            transport,
            dmi,
            quantum,
            0x10000,
        );
        assert_eq!(stop, 1);
    }

    // Isolation: under rv64imafdc, misaligned SD at BASE+0x2001 traps StoreAddressMisaligned (6).
    let mut iso = Vec::new();
    emit_li64(&mut iso, 1, BASE + 0x100);
    iso.push(csrrw(0, CSR_MTVEC, 1));
    emit_li64(&mut iso, 2, BASE + 0x2000);
    iso.push(sd(3, 2, 1));
    emit_exit(&mut iso, 0xFF);
    while iso.len() * 4 < 0x100 {
        iso.push(0x0000_0013);
    }
    iso.push(csrrs(10, CSR_MCAUSE, 0));
    iso.push(csrrs(11, CSR_MTVAL, 0));
    emit_expect_eq(&mut iso, 10, 6, 1);
    emit_expect_eq(&mut iso, 11, BASE + 0x2001, 2);
    emit_exit(&mut iso, 1);
    let (stop, _) = run_raw(
        &build_raw_words(&iso),
        IsaProfile::Rv64imafdc,
        false,
        Transport::Native,
        false,
        0,
        0x10000,
    );
    assert_eq!(stop, 1);

    // Part 2: Sv39 4 KiB page-straddling misaligned SD/LD + zero partial writes on second-page fault!
    // Map:
    //   - VA 0x8000_0000..0x8000_4000 -> identity RWXAD
    //   - VA 0x8000_5000 -> PA 0x8000_9000 (RWAD, non-contiguous!)
    //   - VA 0x8000_6000 -> PA 0x8000_7000 (RWAD, non-contiguous!)
    //   - VA 0x8000_7000 -> PA 0x8000_8000 (R-only, W=0!)
    // Test A: straddling SD/LD at VA 0x8000_5FFD (3 bytes in PA 0x8000_9FFD + 5 bytes in PA 0x8000_7000)
    // Test B: straddling SD at VA 0x8000_6FFD (3 bytes in RW PA 0x8000_7FFD + 5 bytes in RO VA 0x8000_7000)
    //         MUST trap StorePageFault (15) with stval == 0x8000_7000 AND leave sentinel at VA 0x8000_6FFD intact!
    let mut sv = Vec::new();
    emit_li64(&mut sv, 1, 1 << 15); // delegate StorePageFault to S-mode
    sv.push(csrrw(0, CSR_MEDELEG, 1));
    emit_li64(&mut sv, 1, BASE + 0x2000);
    sv.push(csrrw(0, CSR_STVEC, 1));

    let l2 = BASE + 0x10000;
    let l1 = BASE + 0x11000;
    let l0 = BASE + 0x12000;
    emit_li64(&mut sv, 2, l2);
    emit_li64(&mut sv, 3, ((l1 >> 12) << 10) | 0x01);
    sv.push(sd(3, 2, 2 * 8));
    emit_li64(&mut sv, 2, l1);
    emit_li64(&mut sv, 3, ((l0 >> 12) << 10) | 0x01);
    sv.push(sd(3, 2, 0));
    emit_li64(&mut sv, 2, l0);
    for p in 0u64..4 {
        let pa = BASE + p * 0x1000;
        emit_li64(&mut sv, 3, ((pa >> 12) << 10) | 0xCF);
        sv.push(sd(3, 2, (p * 8) as i32));
    }
    // VA page 5 -> PA page 9 (RWAD = 0xC7)
    emit_li64(&mut sv, 3, (((BASE + 0x9000) >> 12) << 10) | 0xC7);
    sv.push(sd(3, 2, 5 * 8));
    // VA page 6 -> PA page 7 (RWAD = 0xC7)
    emit_li64(&mut sv, 3, (((BASE + 0x7000) >> 12) << 10) | 0xC7);
    sv.push(sd(3, 2, 6 * 8));
    // VA page 7 -> PA page 8 (R-only, V|R|A = 0x43)
    emit_li64(&mut sv, 3, (((BASE + 0x8000) >> 12) << 10) | 0x43);
    sv.push(sd(3, 2, 7 * 8));
    // VA page 14 (0x8000_E000) -> PA of L0 page table (RWAD = 0xC7) for Test C
    emit_li64(&mut sv, 3, ((l0 >> 12) << 10) | 0xC7);
    sv.push(sd(3, 2, 14 * 8));
    // VA page 15 -> PA page 15 (TOHOST, RWAD = 0xC7)
    emit_li64(&mut sv, 3, ((TOHOST >> 12) << 10) | 0xC7);
    sv.push(sd(3, 2, 15 * 8));

    emit_li64(&mut sv, 2, (8u64 << 60) | (l2 >> 12));
    sv.push(csrrw(0, CSR_SATP, 2));
    sv.push(SFENCE_VMA);
    emit_li64(&mut sv, 2, BASE + 0x1000);
    sv.push(csrrw(0, CSR_MEPC, 2));
    emit_li64(&mut sv, 2, 1u64 << 11); // MPP = S-mode
    sv.push(csrrw(0, CSR_MSTATUS, 2));
    sv.push(MRET);

    assert!(
        sv.len() * 4 <= 0x1000,
        "sv setup overflowed 0x1000: {:#x}",
        sv.len() * 4
    );
    while sv.len() * 4 < 0x1000 {
        sv.push(0x0000_0013);
    }
    // Test A: straddling SD + LD at VA 0x8000_5FFD
    emit_li64(&mut sv, 4, BASE + 0x5FFD);
    emit_li64(&mut sv, 5, 0x1122_3344_5566_7788);
    sv.push(sd(5, 4, 0));
    sv.push(ld(6, 4, 0));
    emit_expect_eq(&mut sv, 6, 0x1122_3344_5566_7788, 30);
    // Also verify the 5 upper bytes landed at VA 0x8000_6000 (PA 0x8000_7000)
    emit_li64(&mut sv, 7, BASE + 0x6000);
    sv.push(lwu(8, 7, 0));
    emit_expect_eq(&mut sv, 8, 0x2233_4455, 31);

    // Test B: seed sentinel 0xAA at VA 0x8000_6FFD..6FFF, then straddling SD at 0x8000_6FFD
    emit_li64(&mut sv, 9, BASE + 0x6FFD);
    emit_li64(&mut sv, 10, 0xAA);
    sv.push(sb(10, 9, 0));
    sv.push(sb(10, 9, 1));
    sv.push(sb(10, 9, 2));

    emit_li64(&mut sv, 21, 0); // trap count
    sv.push(sd(5, 9, 0)); // MUST fault on page 7 (0x8000_7000) with ZERO partial writes!
    emit_expect_eq(&mut sv, 21, 1, 32);
    emit_expect_eq(&mut sv, 22, 15, 33); // StorePageFault
    emit_expect_eq(&mut sv, 23, BASE + 0x7000, 34); // stval == second page VA!

    // Verify all 3 bytes at 0x8000_6FFD..6FFF are STILL 0xAA (zero partial writes!)
    sv.push(enc_i(0, 9, 4, 11, 0x03)); // lbu x11, 0(x9)
    emit_expect_eq(&mut sv, 11, 0xAA, 35);
    sv.push(enc_i(1, 9, 4, 11, 0x03)); // lbu x11, 1(x9)
    emit_expect_eq(&mut sv, 11, 0xAA, 36);
    sv.push(enc_i(2, 9, 4, 11, 0x03)); // lbu x11, 2(x9)
    emit_expect_eq(&mut sv, 11, 0xAA, 37);

    // Test C: software TLB coherence under misaligned PTE store!
    // Map VA page 14 (0x8000_E000) -> PA 0x8001_2000 (the L0 page table!) and warm TLB for VA page 5
    // (currently PA 0x8000_9000, holding 0x667788 at +0xFFD). Overwrite L0[5] via misaligned SD
    // at 0x8000_E027 (offset 5*8 - 1 = 39) to remap VA page 5 -> PA 0x8000_7000 (which holds 0x22334455 at +0),
    // then load VA 0x8000_5000 WITHOUT sfence.vma and observe 0x22334455!
    emit_li64(&mut sv, 12, BASE + 0x5000);
    sv.push(lwu(13, 12, 0)); // warm software TLB for VA page 5 (PA 0x8000_9000 -> 0)
    emit_expect_eq(&mut sv, 13, 0, 38);
    // Construct new PTE for PA 0x8000_7000 (RWAD = 0xC7) shifted left 8 bits to write via misaligned SD at L0 + 39
    // First preserve byte at L0 + 39 (0x00) and write L0[5] = new_pte via two misaligned SWs at L0+39 / L0+43
    // Actually simpler: write new_pte at L0[5] by storing its low 32 bits at L0+40 (aligned? no, use misaligned SD at L0+39!):
    // L0[4] is 0 (unmapped), so byte at L0+39 is 0x00; high byte of L0[5] is 0x00 ->
    // value = new_pte << 8 stored at L0 + 39 overwrites L0+39..L0+46 with exact new_pte at L0[5] (40..47)!
    emit_li64(&mut sv, 14, BASE + 0xE027); // VA of L0 + 39 (misaligned!)
    let new_pte_p5 = (((BASE + 0x7000) >> 12) << 10) | 0xC7;
    emit_li64(&mut sv, 15, new_pte_p5 << 8);
    sv.push(sd(15, 14, 0)); // misaligned store into L0 page-table page!
                            // Read VA 0x8000_5000 WITHOUT sfence.vma -> must observe PA 0x8000_7000 (0x2233_4455)!
    sv.push(lwu(13, 12, 0));
    emit_expect_eq(&mut sv, 13, 0x2233_4455, 39);

    emit_exit(&mut sv, 1);

    assert!(
        sv.len() * 4 <= 0x2000,
        "sv body overflowed 0x2000: {:#x}",
        sv.len() * 4
    );
    while sv.len() * 4 < 0x2000 {
        sv.push(0x0000_0013);
    }
    sv.push(csrrs(22, CSR_SCAUSE, 0));
    sv.push(csrrs(23, CSR_STVAL, 0));
    sv.push(addi(21, 21, 1));
    sv.push(csrrs(24, CSR_SEPC, 0));
    sv.push(addi(24, 24, 4));
    sv.push(csrrw(0, CSR_SEPC, 24));
    sv.push(SRET);

    for (observed, transport, dmi) in [
        (false, Transport::Native, false),
        (true, Transport::Native, false),
        (false, Transport::Tlm(Arc::new(ZeroDelayRam::new())), true),
    ] {
        let (stop, _) = run_raw(
            &build_raw_words(&sv),
            IsaProfile::Rva23Scalar,
            observed,
            transport,
            dmi,
            0,
            0x20000,
        );
        assert_eq!(stop, 1);
    }
    let _ = bne;
    let _ = elf::addi;
}

#[test]
fn rva23_turn_completion_bound_and_cli_smoke() {
    let delay = Femtoseconds::new(2_000_000);
    let period = TickPeriod::DEFAULT;

    let baseline = TurnCompletionBound::new_for_isa(delay, period, IsaProfile::Rv64imafdc).unwrap();
    assert_eq!(baseline.transactions(), MAX_GUEST_TRANSACTIONS_PER_TURN);
    assert_eq!(baseline.transactions(), 18);
    assert_eq!(baseline.ticks(), 36);

    let rva23 = TurnCompletionBound::new_for_isa(delay, period, IsaProfile::Rva23Scalar).unwrap();
    assert_eq!(
        rva23.transactions(),
        RVA23_SCALAR_MAX_GUEST_TRANSACTIONS_PER_TURN
    );
    assert_eq!(rva23.transactions(), 33);
    assert_eq!(rva23.ticks(), 66);

    // End-to-end public ELF64 test (NO `--raw`!) exercising Zba (`sh1add`), Zbb (`rev8`),
    // Zbs (`bseti`), Zicond (`czero.eqz`), Zfa (`fli.s`), Zfhmin (`fmv.h.x`/`fcvt.s.h`),
    // Zicboz (`cbo.zero`), and Zicclsm (misaligned `sd`/`ld`) via both `LoadImage::from_bytes`
    // and the real `ruscv-sim run <file.elf> --isa rva23-scalar` CLI.
    let mut code = Vec::new();
    emit_li64(&mut code, 1, 0x2000); // mstatus.FS = Initial
    code.push(csrrw(0, CSR_MSTATUS, 1));
    emit_li64(&mut code, 1, 0x20);
    emit_li64(&mut code, 2, 0x12);
    // sh1add x3, x1, x2 => 0x40 + 0x12 = 0x52 ('R')
    code.push(enc_r(0x10, 2, 1, 2, 3, 0x33));
    // bseti x7, x0, 3 => 8; czero.eqz x3, x3, x7 => keeps 'R'
    code.push(enc_i(0x280 | 3, 0, 1, 7, 0x13));
    code.push(enc_r(0x07, 7, 3, 5, 3, 0x33));
    // Zfa fli.s f1, 16 (1.0f) + Zfhmin fcvt.h.s f2, f1 -> 0x3C00 -> fcvt.s.h f3, f2 -> 0x3F80_0000
    code.push(enc_r(0x78, 1, 16, 0, 1, 0x53));
    code.push(enc_r(0x22, 0, 1, 0, 2, 0x53));
    code.push(enc_r(0x20, 2, 2, 0, 3, 0x53));
    code.push(enc_r(0x70, 0, 3, 0, 8, 0x53));
    emit_expect_eq(&mut code, 8, 0x3F80_0000, 1);

    emit_li64(&mut code, 4, BASE + 0x2000);
    code.push(cbo_zero(4));
    code.push(sd(3, 4, 3)); // misaligned store
    code.push(ld(5, 4, 3)); // misaligned load -> 'R'
    emit_li64(&mut code, 6, SYSTEM_BUS_UART_BASE);
    code.push(sb(5, 6, 0)); // print 'R'
                            // Exit via standard ELF `.tohost` (`common::public_elf::TOHOST = BASE + 0x1000`)
    emit_li64(&mut code, 31, elf::TOHOST);
    emit_li64(&mut code, 30, 1);
    code.push(sd(30, 31, 0));
    code.push(jal(0, 0));

    let elf_bytes = elf::elf_with_placement(&code, 0, BASE, Some(elf::TOHOST), 0x10000);

    // 1) Public library ELF loader (`LoadImage::parse`)
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rva23Scalar;
    let res = load_and_run_image_with_config_and_rx(
        image,
        cfg,
        Some(50_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(res.exit_code, 0, "public ELF rva23-scalar failed: {res:?}");
    assert!(!res.timed_out);
    assert!(res.error.is_none());

    // 2) Public CLI ELF execution (`ruscv-sim run <file.elf> --isa rva23-scalar`, NO `--raw`)
    let tmp_path =
        std::env::temp_dir().join(format!("ruscv_rva23_cli_smoke_{}.elf", std::process::id()));
    std::fs::write(&tmp_path, &elf_bytes).unwrap();

    let exe = env!("CARGO_BIN_EXE_ruscv-sim");
    let out = Command::new(exe)
        .args(["run", tmp_path.to_str().unwrap(), "--isa", "rva23-scalar"])
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&tmp_path);

    assert!(
        out.status.success(),
        "CLI ELF rva23-scalar failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains('R'),
        "expected UART byte 'R' in CLI stdout, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn rva23_cbo_umode_senvcfg_and_fast_cache_invalidation() {
    // 1) U-mode `senvcfg` gating: with menvcfg.CBZE=1 and senvcfg.CBZE=0, U-mode `cbo.zero`
    //    traps IllegalInstruction (2); with senvcfg.CBZE=1, U-mode `cbo.zero` succeeds.
    // 2) Fast-path code cache invalidation: call a helper at BASE+0x1200 twice (warming
    //    FastBlockCache), then `cbo.zero` its 64-byte line (turning it into 0x0000 illegal),
    //    then call it again and observe IllegalInstruction (2) with mtval == 0!
    let mut code = Vec::new();
    emit_li64(&mut code, 1, BASE + 0x1000); // M-mode trap handler
    code.push(csrrw(0, CSR_MTVEC, 1));

    // Step A: call helper at BASE + 0x1200 twice to warm FastBlockCache
    emit_li64(&mut code, 2, BASE + 0x1200);
    emit_li64(&mut code, 3, 0);
    // jalr x1, x2, 0 twice
    code.push(enc_i(0, 2, 0, 1, 0x67));
    code.push(enc_i(0, 2, 0, 1, 0x67));
    emit_expect_eq(&mut code, 3, 2, 1);

    // Zero the helper's 64-byte line with cbo.zero, then call it again -> must trap IllegalInstruction (2)!
    code.push(cbo_zero(2));
    emit_li64(&mut code, 13, 0); // trap count
    code.push(enc_i(0, 2, 0, 1, 0x67));
    emit_expect_eq(&mut code, 13, 1, 2);
    emit_expect_eq(&mut code, 14, 2, 3); // mcause == IllegalInstruction
    emit_expect_eq(&mut code, 15, 0, 4); // mtval == 0x0000 (zeroed parcel!)

    // Step B: enter U-mode (MPP = 0) with menvcfg.CBZE=1 (0x80), senvcfg.CBZE=0
    emit_li64(&mut code, 4, 0x80);
    code.push(csrrw(0, CSR_MENVCFG, 4));
    code.push(csrrw(0, CSR_SENVCFG, 0));
    emit_li64(&mut code, 4, BASE + 0x1400);
    code.push(csrrw(0, CSR_MEPC, 4));
    code.push(csrrw(0, CSR_MSTATUS, 0)); // MPP = U-mode (0)
    code.push(MRET);

    // M-mode trap handler at BASE + 0x1000
    assert!(code.len() * 4 <= 0x1000);
    while code.len() * 4 < 0x1000 {
        code.push(0x0000_0013);
    }
    // If mcause == 8 (EcallU): set senvcfg = a0 (x10), mepc += 4, mret.
    // Else if mcause == 2 and mepc == BASE+0x1200 (zeroed helper): record mcause/mtval, inc x13, mepc = ra (x1), mret.
    // Else (U-mode cbo.zero trap): record mcause/mtval, inc x13, mepc += 4, mret.
    code.push(csrrs(14, CSR_MCAUSE, 0));
    code.push(csrrs(15, CSR_MTVAL, 0));
    code.push(addi(16, 0, 8));
    // bne x14, x16, +24 (skip ecall handling: 5 insns)
    code.push(bne(14, 16, 24));
    code.push(csrrw(0, CSR_SENVCFG, 10));
    code.push(csrrs(17, CSR_MEPC, 0));
    code.push(addi(17, 17, 4));
    code.push(csrrw(0, CSR_MEPC, 17));
    code.push(MRET);

    // Non-ecall trap: inc x13; if mepc == BASE+0x1200 return to ra (x1), else mepc += 4
    code.push(addi(13, 13, 1));
    code.push(csrrs(17, CSR_MEPC, 0));
    emit_li64(&mut code, 18, BASE + 0x1200);
    code.push(bne(17, 18, 12)); // if mepc != helper, skip 2 insns
    code.push(csrrw(0, CSR_MEPC, 1)); // return to ra
    code.push(MRET);
    code.push(addi(17, 17, 4));
    code.push(csrrw(0, CSR_MEPC, 17));
    code.push(MRET);

    // Helper at BASE + 0x1200: addi x3, x3, 1; jalr x0, x1, 0
    assert!(code.len() * 4 <= 0x1200);
    while code.len() * 4 < 0x1200 {
        code.push(0x0000_0013);
    }
    code.push(addi(3, 3, 1));
    code.push(enc_i(0, 1, 0, 0, 0x67));

    // U-mode body at BASE + 0x1400
    assert!(code.len() * 4 <= 0x1400);
    while code.len() * 4 < 0x1400 {
        code.push(0x0000_0013);
    }
    emit_li64(&mut code, 20, BASE + 0x2000);
    emit_li64(&mut code, 21, 0x5555_5555_5555_5555);
    code.push(sd(21, 20, 0));
    emit_li64(&mut code, 13, 0); // reset trap counter
                                 // senvcfg.CBZE == 0 -> cbo.zero must trap IllegalInstruction (2) and leave RAM untouched!
    code.push(cbo_zero(20));
    emit_expect_eq(&mut code, 13, 1, 10);
    emit_expect_eq(&mut code, 14, 2, 11);
    code.push(ld(22, 20, 0));
    emit_expect_eq(&mut code, 22, 0x5555_5555_5555_5555, 12);

    // Ask M-mode to enable senvcfg.CBZE = 1 (0x80) via ecall
    emit_li64(&mut code, 10, 0x80);
    code.push(0x0000_0073); // ecall

    // Now U-mode cbo.zero MUST succeed (no trap, RAM zeroed)!
    code.push(cbo_zero(20));
    emit_expect_eq(&mut code, 13, 1, 13);
    code.push(ld(22, 20, 0));
    emit_expect_eq(&mut code, 22, 0, 14);
    emit_exit(&mut code, 1);

    let (stop, _) = run_raw(
        &build_raw_words(&code),
        IsaProfile::Rva23Scalar,
        false,
        Transport::Native,
        false,
        0,
        0x10000,
    );
    assert_eq!(stop, 1);
}

/// Custom TLM target that forwards to `ZeroDelayRam` while selectively
/// rejecting reads or writes (optionally rejecting rollback writes after a
/// first write to `reject_second_write_addr`) and counting writes.
struct SelectiveRejectRam {
    inner: ZeroDelayRam,
    reject_write_addr: Option<u64>,
    reject_read_addr: Option<u64>,
    reject_second_write_addr: Option<u64>,
    first_write_seen: AtomicUsize,
    write_count_8b: AtomicUsize,
    write_count_total: AtomicUsize,
}

impl SelectiveRejectRam {
    fn new(reject_write_addr: Option<u64>, reject_read_addr: Option<u64>) -> Self {
        Self {
            inner: ZeroDelayRam::new(),
            reject_write_addr,
            reject_read_addr,
            reject_second_write_addr: None,
            first_write_seen: AtomicUsize::new(0),
            write_count_8b: AtomicUsize::new(0),
            write_count_total: AtomicUsize::new(0),
        }
    }

    fn with_rejected_rollback(mut self, addr: u64) -> Self {
        self.reject_second_write_addr = Some(addr);
        self
    }
}

impl BlockingTarget for SelectiveRejectRam {
    fn b_transport(&self, tx: &mut BlockingTransaction<'_>) {
        let addr = tx.address();
        let len = tx.data_length() as u64;
        if tx.command() == BlockingCommand::Write {
            self.write_count_total.fetch_add(1, Ordering::Relaxed);
            if let Some(bad) = self.reject_write_addr {
                if addr <= bad && bad < addr + len {
                    tx.set_status(BlockingResponseStatus::AddressError);
                    return;
                }
            }
            if let Some(rb_addr) = self.reject_second_write_addr {
                if addr <= rb_addr && rb_addr < addr + len {
                    let prev = self.first_write_seen.fetch_add(1, Ordering::SeqCst);
                    if prev >= 1 {
                        tx.set_status(BlockingResponseStatus::AddressError);
                        return;
                    }
                }
            }
            if len == 8 {
                self.write_count_8b.fetch_add(1, Ordering::Relaxed);
            }
        } else if tx.command() == BlockingCommand::Read {
            if let Some(bad) = self.reject_read_addr {
                if addr <= bad && bad < addr + len {
                    tx.set_status(BlockingResponseStatus::AddressError);
                    return;
                }
            }
        }
        self.inner.b_transport(tx);
    }

    fn transport_dbg(&self, dbg: &mut BlockingDebug<'_>) -> usize {
        self.inner.transport_dbg(dbg)
    }

    fn transport_reset(&self) -> bool {
        self.inner.transport_reset()
    }

    fn declared_max_delay(&self) -> Femtoseconds {
        self.inner.declared_max_delay()
    }
}

#[test]
fn rva23_misaligned_store_flat_and_tlm_precision_and_mtval() {
    // 1) Flat 128-byte machine: `sh` at address 127 straddles [127, 129) past RAM end.
    //    Must trap StoreAccessFault (7) with mtval == 128 and leave byte 127 == 0x00!
    let mut flat_code = Vec::new();
    // mtvec = 0x40 (trap handler inside 128B)
    flat_code.push(addi(1, 0, 0x40));
    flat_code.push(csrrw(0, CSR_MTVEC, 1));
    flat_code.push(addi(2, 0, 127));
    flat_code.push(addi(3, 0, 0x11)); // value 0x0011 -> low byte 0x11 at addr 127
    flat_code.push(sh(3, 2, 0)); // MUST fault without writing byte 127!
    flat_code.push(jal(0, 0));
    while flat_code.len() * 4 < 0x40 {
        flat_code.push(0x0000_0013);
    }
    // Handler at 0x40: capture mcause->x10, mtval->x11, read byte 127->x12, loop
    flat_code.push(csrrs(10, CSR_MCAUSE, 0));
    flat_code.push(csrrs(11, CSR_MTVAL, 0));
    flat_code.push(enc_i(0, 2, 4, 12, 0x03)); // lbu x12, 0(x2) (addr 127)
    flat_code.push(jal(0, 0));
    let mut flat_bytes = build_raw_words(&flat_code);
    flat_bytes.resize(128, 0);

    let flat_img = Arc::new(LoadImage::from_raw_binary(0, 0, &flat_bytes).unwrap());
    let mut flat_cfg = MachineConfig::new(PlatformKind::Flat);
    flat_cfg.isa = IsaProfile::Rva23Scalar;
    let flat_m = Machine::new(flat_cfg);
    flat_m.install(flat_img).unwrap();
    flat_m.resume().unwrap();
    for _ in 0..20 {
        let _ = flat_m.step(false).unwrap();
    }
    let snap = flat_m.inspect().unwrap();
    assert_eq!(
        snap.hart.regs[10], 7,
        "Flat sh at 127 must trap StoreAccessFault"
    );
    assert_eq!(
        snap.hart.regs[11], 128,
        "mtval must identify the first out-of-range byte (128)"
    );
    assert_eq!(
        snap.hart.regs[12], 0,
        "byte 127 must remain untouched (zero partial write)"
    );

    let build_tlm_sh_program = || {
        let mut tlm_code = Vec::new();
        emit_li64(&mut tlm_code, 1, BASE + 0x100);
        tlm_code.push(csrrw(0, CSR_MTVEC, 1));
        emit_li64(&mut tlm_code, 2, BASE + 0x81);
        emit_li64(&mut tlm_code, 3, 0x3322);
        tlm_code.push(sh(3, 2, 0));
        tlm_code.push(jal(0, 0));
        assert!(tlm_code.len() * 4 <= 0x80);
        while tlm_code.len() * 4 < 0x100 {
            tlm_code.push(0x0000_0013);
        }
        tlm_code.push(csrrs(10, CSR_MCAUSE, 0));
        tlm_code.push(csrrs(11, CSR_MTVAL, 0));
        tlm_code.push(enc_i(0, 2, 4, 12, 0x03)); // lbu x12, 0(0x8000_0081)
        tlm_code.push(enc_i(1, 2, 4, 13, 0x03)); // lbu x13, 1(0x8000_0082)
        tlm_code.push(jal(0, 0));
        build_raw_words(&tlm_code)
    };
    let tlm_prog = build_tlm_sh_program();

    // 2a) TLM target accepting write at 0x8000_0081 and rejecting write at 0x8000_0082
    //     (with rollback accepted): `sh` (0x3322) at 0x8000_0081 must trap
    //     StoreAccessFault (7) with mtval == 0x8000_0082, restore [0x8000_0081, 0x8000_0082]
    //     to [0x00, 0x00], and publish ZERO explicit architectural writes in the trap record!
    let target = Arc::new(SelectiveRejectRam::new(Some(BASE + 0x82), None));
    let tlm_img = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &tlm_prog).unwrap());
    let mut tlm_cfg = MachineConfig::new(PlatformKind::Native);
    tlm_cfg.isa = IsaProfile::Rva23Scalar;
    tlm_cfg.transport = Transport::Tlm(target.clone());
    tlm_cfg.ram_size_override = Some(0x1000);
    let tlm_m = Machine::new(tlm_cfg);
    tlm_m.install(tlm_img).unwrap();
    tlm_m.resume().unwrap();
    let mut saw_trap_observation = false;
    for _ in 0..40 {
        let turn = tlm_m.step(true).unwrap();
        if let Some(Observation::Trap(record)) = &turn.hart().observation {
            saw_trap_observation = true;
            let explicit_writes: Vec<_> = record
                .effects
                .memory
                .iter()
                .filter(|eff| !eff.implicit && eff.write.is_some())
                .collect();
            assert!(
                explicit_writes.is_empty(),
                "rolled-back faulting misaligned store must not publish architectural writes in trap record: {explicit_writes:?}"
            );
        }
    }
    assert!(saw_trap_observation, "must observe Trap record for TLM sh");
    let snap = tlm_m.inspect().unwrap();
    assert_eq!(snap.hart.regs[10], 7, "TLM sh must trap StoreAccessFault");
    assert_eq!(
        snap.hart.regs[11],
        BASE + 0x82,
        "TLM mtval must report the rejected second-byte address 0x8000_0082"
    );
    assert_eq!(snap.hart.regs[12], 0, "byte 0x8000_0081 must remain 0x00");
    assert_eq!(snap.hart.regs[13], 0, "byte 0x8000_0082 must remain 0x00");

    // 2b) TLM target rejecting BOTH read and write at 0x8000_0082:
    //     snapshot read catches the fault before ANY write reaches the target
    //     (zero writes, zero committed-write version advance).
    let hole_target = Arc::new(SelectiveRejectRam::new(
        Some(BASE + 0x82),
        Some(BASE + 0x82),
    ));
    let hole_img = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &tlm_prog).unwrap());
    let mut hole_cfg = MachineConfig::new(PlatformKind::Native);
    hole_cfg.isa = IsaProfile::Rva23Scalar;
    hole_cfg.transport = Transport::Tlm(hole_target.clone());
    hole_cfg.ram_size_override = Some(0x1000);
    let hole_m = Machine::new(hole_cfg);
    hole_m.install(hole_img).unwrap();
    hole_m.resume().unwrap();
    let mut hole_trap = None;
    for _ in 0..40 {
        let turn = hole_m.step(true).unwrap();
        if let Some(Observation::Trap(record)) = &turn.hart().observation {
            hole_trap = Some(record.clone());
            break;
        }
    }
    let hole_trap = hole_trap.expect("hole target must trap on misaligned sh");
    assert_eq!(
        hole_trap.trap.cause,
        Trap::Exception(ExceptionCause::StoreAccessFault),
        "must trap StoreAccessFault"
    );
    assert_eq!(
        hole_trap.trap.mtval,
        BASE + 0x82,
        "mtval must report the rejected second-byte address 0x8000_0082"
    );
    assert!(
        hole_trap
            .effects
            .memory
            .iter()
            .all(|eff| eff.implicit || eff.write.is_none()),
        "hole fault must publish zero explicit writes in trap observation"
    );
    assert_eq!(
        hole_target.write_count_total.load(Ordering::Relaxed),
        0,
        "unreadable second chunk must fault during snapshot with zero writes"
    );
    let hole_mem = hole_m.memory().unwrap();
    assert_eq!(
        hole_mem.lock().unwrap().read_byte(0x81).unwrap(),
        0,
        "byte 0x8000_0081 must remain 0x00"
    );

    // 2c) TLM target rejecting the rollback restoration write at 0x8000_0081 after
    //     accepting the first write and rejecting 0x8000_0082:
    //     must STOP the simulator with SimulatorFailure before entering mtvec!
    let rb_fail_target = Arc::new(
        SelectiveRejectRam::new(Some(BASE + 0x82), None).with_rejected_rollback(BASE + 0x81),
    );
    let rb_img = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &tlm_prog).unwrap());
    let mut rb_cfg = MachineConfig::new(PlatformKind::Native);
    rb_cfg.isa = IsaProfile::Rva23Scalar;
    rb_cfg.transport = Transport::Tlm(rb_fail_target);
    rb_cfg.ram_size_override = Some(0x1000);
    let rb_m = Machine::new(rb_cfg);
    rb_m.install(rb_img).unwrap();
    rb_m.resume().unwrap();
    let mut saw_sim_failure = false;
    for _ in 0..40 {
        let turn = rb_m.step(true).unwrap();
        if matches!(turn.hart().outcome, StepOutcome::SimulatorFailure(_)) {
            saw_sim_failure = true;
            break;
        }
        assert!(
            !matches!(turn.hart().outcome, StepOutcome::TrapEntered(_)),
            "failed rollback must not enter guest StoreAccessFault handler"
        );
    }
    assert!(
        saw_sim_failure,
        "rejected rollback must stop the simulator with SimulatorFailure"
    );
    let rb_snap = rb_m.inspect().unwrap();
    assert_ne!(
        rb_snap.hart.pc,
        BASE + 0x100,
        "guest trap handler at mtvec must never run after failed rollback"
    );

    // 2d) Normal succeeding misaligned TLM stores (`sh` at +1 = 2 chunks, `sd` at +1 = 4 chunks)
    //     must issue exact 1:1 chunk writes with ZERO speculative probe writes!
    let ok_target = Arc::new(SelectiveRejectRam::new(None, None));
    let mut ok_code = Vec::new();
    emit_li64(&mut ok_code, 2, BASE + 0x81);
    emit_li64(&mut ok_code, 3, 0x1122_3344_5566_7788);
    ok_code.push(sh(3, 2, 0)); // 2 chunks (1B + 1B)
    emit_li64(&mut ok_code, 4, BASE + 0x91);
    ok_code.push(sd(3, 4, 0)); // 4 chunks (1B + 2B + 4B + 1B)
    ok_code.push(jal(0, 0));
    let ok_img =
        Arc::new(LoadImage::from_raw_binary(BASE, BASE, &build_raw_words(&ok_code)).unwrap());
    let mut ok_cfg = MachineConfig::new(PlatformKind::Native);
    ok_cfg.isa = IsaProfile::Rva23Scalar;
    ok_cfg.transport = Transport::Tlm(ok_target.clone());
    ok_cfg.ram_size_override = Some(0x1000);
    let ok_m = Machine::new(ok_cfg);
    ok_m.install(ok_img).unwrap();
    ok_m.resume().unwrap();
    for _ in 0..25 {
        let _ = ok_m.step(false).unwrap();
    }
    assert_eq!(
        ok_target.write_count_total.load(Ordering::Relaxed),
        6,
        "succeeding misaligned sh (2 chunks) + sd (4 chunks) must issue exactly 6 writes (no probe writes)"
    );

    // 3) TLM target rejecting read at 0x8000_0082: `lhu` at 0x8000_0081 must trap
    //    LoadAccessFault (5) with mtval == 0x8000_0082!
    let rtarget = Arc::new(SelectiveRejectRam::new(None, Some(BASE + 0x82)));
    let mut rd_code = Vec::new();
    emit_li64(&mut rd_code, 1, BASE + 0x100);
    rd_code.push(csrrw(0, CSR_MTVEC, 1));
    emit_li64(&mut rd_code, 2, BASE + 0x81);
    rd_code.push(lhu(4, 2, 0));
    rd_code.push(jal(0, 0));
    assert!(rd_code.len() * 4 <= 0x80);
    while rd_code.len() * 4 < 0x100 {
        rd_code.push(0x0000_0013);
    }
    rd_code.push(csrrs(10, CSR_MCAUSE, 0));
    rd_code.push(csrrs(11, CSR_MTVAL, 0));
    rd_code.push(jal(0, 0));

    let rd_img =
        Arc::new(LoadImage::from_raw_binary(BASE, BASE, &build_raw_words(&rd_code)).unwrap());
    let mut rd_cfg = MachineConfig::new(PlatformKind::Native);
    rd_cfg.isa = IsaProfile::Rva23Scalar;
    rd_cfg.transport = Transport::Tlm(rtarget);
    rd_cfg.ram_size_override = Some(0x1000);
    let rd_m = Machine::new(rd_cfg);
    rd_m.install(rd_img).unwrap();
    rd_m.resume().unwrap();
    for _ in 0..40 {
        let _ = rd_m.step(false).unwrap();
    }
    let snap = rd_m.inspect().unwrap();
    assert_eq!(snap.hart.regs[10], 5, "TLM lhu must trap LoadAccessFault");
    assert_eq!(
        snap.hart.regs[11],
        BASE + 0x82,
        "TLM load mtval must report the rejected second-byte address 0x8000_0082"
    );
}

#[test]
fn rva23_cbo_zero_tlm_unaligned_ram_base_issues_exact_8_dwords() {
    // Regression: with TLM RAM based at 0x8000_0002 (2-byte aligned, not 8-byte aligned),
    // `cbo.zero` targeting 0x8000_0080 must issue EXACTLY 8 8-byte Doubleword writes
    // (NOT 32 halfword writes that exceed the turn bound).
    let unaligned_base = BASE + 2;
    let target = Arc::new(SelectiveRejectRam::new(None, None));

    let mut code = Vec::new();
    emit_li64(&mut code, 2, BASE + 0x80);
    code.push(cbo_zero(2));
    code.push(jal(0, 0));

    let img = Arc::new(
        LoadImage::from_raw_binary(unaligned_base, unaligned_base, &build_raw_words(&code))
            .unwrap(),
    );
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rva23Scalar;
    cfg.transport = Transport::Tlm(target.clone());
    cfg.ram_size_override = Some(0x1000);
    let machine = Machine::new(cfg);
    machine.install(img).unwrap();
    machine.resume().unwrap();
    // Seed non-zero bytes in [0x8000_0080..0x8000_00C0) via host view before stepping.
    {
        let mem = machine.memory().unwrap();
        let mut guard = mem.lock().unwrap();
        for off in 0x7Eu64..0xBEu64 {
            guard.write_byte(off, 0xAA).unwrap();
        }
    }
    for _ in 0..16 {
        let _ = machine.step(false).unwrap();
    }
    assert_eq!(
        target.write_count_total.load(Ordering::Relaxed),
        8,
        "cbo.zero must issue exactly 8 writes total"
    );
    assert_eq!(
        target.write_count_8b.load(Ordering::Relaxed),
        8,
        "all 8 cbo.zero writes must be 8-byte Doublewords even at ram_base 0x8000_0002"
    );
    // Verify all 64 bytes in [0x8000_0080..0x8000_00C0) were zeroed.
    let mem = machine.memory().unwrap();
    let guard = mem.lock().unwrap();
    for off in 0x7Eu64..0xBEu64 {
        assert_eq!(
            guard.read_byte(off).unwrap(),
            0,
            "offset {off:#x} not zeroed"
        );
    }
}

#[test]
fn rva23_flat_cbo_management_validates_complete_64b_block() {
    // Regression: on 129-byte Flat RAM ([0, 129)), `cbo.clean`, `cbo.flush`, and `cbo.inval`
    // targeting address 143 (block [128, 192)) must ALL trap StoreAccessFault (7) with
    // mtval == 143 because bytes [129, 192) lie outside RAM.
    for (name, cbo_insn) in [
        ("cbo.clean", cbo_clean(2)),
        ("cbo.flush", cbo_flush(2)),
        ("cbo.inval", cbo_inval(2)),
    ] {
        let mut code = Vec::new();
        code.push(addi(1, 0, 0x40));
        code.push(csrrw(0, CSR_MTVEC, 1));
        code.push(addi(2, 0, 143));
        code.push(cbo_insn);
        code.push(jal(0, 0));
        while code.len() * 4 < 0x40 {
            code.push(0x0000_0013);
        }
        code.push(csrrs(10, CSR_MCAUSE, 0));
        code.push(csrrs(11, CSR_MTVAL, 0));
        code.push(jal(0, 0));
        let mut bytes = build_raw_words(&code);
        bytes.resize(129, 0);

        let img = Arc::new(LoadImage::from_raw_binary(0, 0, &bytes).unwrap());
        let mut cfg = MachineConfig::new(PlatformKind::Flat);
        cfg.isa = IsaProfile::Rva23Scalar;
        let machine = Machine::new(cfg);
        machine.install(img).unwrap();
        machine.resume().unwrap();
        for _ in 0..20 {
            let _ = machine.step(false).unwrap();
        }
        let snap = machine.inspect().unwrap();
        assert_eq!(
            snap.hart.regs[10], 7,
            "{name} at 143 on 129B flat RAM must trap StoreAccessFault"
        );
        assert_eq!(
            snap.hart.regs[11], 143,
            "{name} mtval must preserve original rs1 (143)"
        );
    }
}

#[test]
fn rva23_component_executor_gates_on_isa_profile() {
    let decoder = InstructionDecoder::new();
    let mut executor = Executor::new();
    let mut mem = SimpleMemory::new(4096);

    // Integer RVA23 instructions (`wrs.nto`, `sh1add`, `clz`, `slli.uw`, `roriw`, `rolw`)
    // AND floating-point RVA23 instructions (`fli.s`, `flh`, `fsh`, `fmv.x.h`, `fcvt.s.h`)
    // must ALL be rejected by the public component `Executor::execute` on default `CoreState`
    // (not `IsaProfile::Rva23Scalar`), even when decoded with `decode_with_rva23(..., true)`.
    let sh1add = enc_r(0x10, 2, 1, 2, 5, 0x33); // sh1add x5, x1, x2
    let sh1add_uw = enc_r(0x10, 2, 1, 2, 5, 0x3B); // sh1add.uw x5, x1, x2 (0x2020_a2bb)
    let zext_h = enc_r(0x04, 0, 1, 4, 5, 0x3B); // zext.h x5, x1 (0x0800_c2bb)
    let clz = 0x6000_9293u32; // clz x5, x1
    let slli_uw = 0x0820_929Bu32; // slli.uw x5, x1, 2
    let roriw = 0x6010_D29Bu32; // roriw x5, x1, 1
    let rolw = enc_r(0x30, 2, 1, 1, 5, 0x3B); // rolw x5, x1, x2
    let fli_s = 0xF018_00D3u32; // fli.s f1, 16 (1.0f)
    let flh = enc_i(0, 1, 1, 1, 0x07); // flh f1, 0(x1)
    let fsh = enc_s(0, 1, 1, 1, 0x27); // fsh f1, 0(x1)
    let fmv_x_h = enc_r(0x72, 0, 1, 0, 5, 0x53); // fmv.x.h x5, f1
    let fcvt_s_h = enc_r(0x20, 2, 1, 0, 2, 0x53); // fcvt.s.h f2, f1

    for raw in [
        WRS_NTO, sh1add, sh1add_uw, zext_h, clz, slli_uw, roriw, rolw, fli_s, flh, fsh, fmv_x_h,
        fcvt_s_h,
    ] {
        let decoded = decoder.decode_with_rva23(raw, true).unwrap();
        let mut default_state = CoreState::default();
        default_state.regs[1] = 1;
        default_state.regs[2] = 3;
        assert!(
            matches!(
                executor.execute(&decoded, &mut default_state, &mut mem),
                Err(ExecuteError::IllegalInstruction)
            ),
            "component Executor::execute must reject RVA23 instruction {raw:#010x} without Rva23Scalar profile"
        );
        assert_eq!(default_state.regs[5], 0);
    }

    // With `IsaProfile::Rva23Scalar` active on `CoreState`, migrated integer plugins must
    // execute with their exact architectural results through `Executor::execute`.
    let mut rva_core = ruscv_sim::RiscvCore::new_with_memory(4096);
    rva_core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    let mut rva_state = rva_core.state().clone();
    rva_state.regs[1] = 1;
    rva_state.regs[2] = 3;
    for (raw, expected_x5) in [
        (clz, 63u64),
        (sh1add, 5u64),
        (sh1add_uw, 5u64),
        (zext_h, 1u64),
        (slli_uw, 4u64),
        (roriw, 0xFFFF_FFFF_8000_0000u64),
        (rolw, 8u64),
        (WRS_NTO, 8u64),
    ] {
        let decoded = decoder.decode_with_rva23(raw, true).unwrap();
        executor
            .execute(&decoded, &mut rva_state, &mut mem)
            .unwrap();
        assert_eq!(
            rva_state.regs[5], expected_x5,
            "component Executor::execute mismatch for RVA23 instruction {raw:#010x}"
        );
    }

    // Regression: `Executor::execute` must NOT silently return `Ok(())` for non-Zawrs
    // claimed instructions that it did not execute:
    // 1. `cbo.zero (x1)` must fail with `IllegalInstruction` rather than returning `Ok(())`
    //    with memory untouched.
    let cbo_zero_x1 = 0x0040_A00Fu32;
    let decoded_cbo = decoder.decode_with_rva23(cbo_zero_x1, true).unwrap();
    assert!(
        matches!(
            executor.execute(&decoded_cbo, &mut rva_state, &mut mem),
            Err(ExecuteError::IllegalInstruction)
        ),
        "component Executor::execute must not report Ok(()) for cbo.zero"
    );
    // 2. `Zfa` `fround.s f2, f1, dyn` (`rm = 7`) with reserved `frm = 5` must return
    //    `IllegalInstruction`, not be swallowed by the plugin fallback.
    let mstatus_now = rva_state.csr.read(0x300).unwrap();
    rva_state
        .csr
        .write(0x300, mstatus_now | ruscv_sim::csr::mstatus::FS_INITIAL)
        .unwrap();
    rva_state.fcsr.write_frm_bits(5);
    let fround_s_dyn = enc_r(0x20, 4, 1, 7, 2, 0x53);
    let decoded_fround = decoder.decode_with_rva23(fround_s_dyn, true).unwrap();
    assert!(
        matches!(
            executor.execute(&decoded_fround, &mut rva_state, &mut mem),
            Err(ExecuteError::IllegalInstruction)
        ),
        "component Executor::execute must not swallow IllegalInstruction on reserved frm in Zfa"
    );

    // Regression: public `CompressedDecoder::with_rva23_scalar(true)` remains available for
    // component callers, while the default base decoder and base oracle leave Zcb/Zcmop unclaimed.
    let base_cdec = ruscv_sim::isa::rv64c::CompressedDecoder::new();
    let rva_cdec = ruscv_sim::isa::rv64c::CompressedDecoder::new().with_rva23_scalar(true);
    for parcel in [0x6081u16, 0x8000u16, 0x9C41u16] {
        assert!(
            base_cdec.decode_16bit(parcel).is_err(),
            "base CompressedDecoder must reject RVA23 parcel {parcel:#06x}"
        );
        assert!(
            rva_cdec.decode_16bit(parcel).is_ok(),
            "CompressedDecoder::with_rva23_scalar(true) must decode RVA23 parcel {parcel:#06x}"
        );
        assert!(
            ruscv_sim::ext::oracle::find_base_encoding_collision(
                IsaProfile::Rva23Scalar,
                ruscv_sim::ext::EncodingClaim::new_16(0xFFFF, parcel),
            )
            .is_none(),
            "base oracle must keep RVA23 parcel {parcel:#06x} plugin-owned"
        );
    }
}

#[test]
fn rva23_fast_vs_single_step_unaligned_ram_base_traps_identically() {
    // Regression: on an unaligned RAM base (e.g. `0x8000_0004` or `0x8000_0002`),
    // RVA23 fast execution must preserve single-step's storage-alignment
    // access-fault semantics for naturally aligned integer/FP loads & stores
    // (`LD`/`SD`/`FLD`/`FSD` at `0x8000_0008`, storage offset `4`) AND for
    // guest-misaligned accesses whose single-step physical sub-chunks exceed
    // `ram_base` alignment (`LD`/`SD` at `0x8000_0004` with `ram_base = 0x8000_0002`).
    let run_pair = |ram_base: u64, code: &[u32], tohost: Option<u64>, max_cycles: u64| {
        let elf_bytes = elf::elf_with_placement(code, 0, ram_base, tohost, 0x4000);
        let img = Arc::new(LoadImage::parse(&elf_bytes).unwrap());

        let mut fast_cfg = MachineConfig::new(PlatformKind::Flat);
        fast_cfg.isa = IsaProfile::Rva23Scalar;
        fast_cfg.tohost_override = tohost;
        let fast = load_and_run_image_with_config_and_rx(
            Arc::clone(&img),
            fast_cfg,
            Some(max_cycles),
            None,
            None,
            false,
            None,
            None,
        )
        .unwrap();

        let mut step_cfg = MachineConfig::new(PlatformKind::Flat);
        step_cfg.isa = IsaProfile::Rva23Scalar;
        step_cfg.tohost_override = tohost;
        let step = load_and_run_image_with_config_and_rx(
            img,
            step_cfg,
            Some(max_cycles),
            None,
            None,
            true,
            None,
            None,
        )
        .unwrap();
        (fast, step)
    };

    // 1. Exact 3-turn trap check with `ram_base = 0x8000_0004` and default `mtvec = 0`:
    //    `addi x1, x0, 1; slli x1, x1, 31; ld/sd x2, 8(x1)` targets `0x0000_0000_8000_0008`
    //    (naturally aligned in guest VA, storage offset `4`) and must trap to PC 0 on both
    //    fast and single-step.
    let base_4 = 0x8000_0004u64;
    for (name, mem_op) in [("ld", ld(2, 1, 8)), ("sd", sd(2, 1, 8))] {
        let code = [addi(1, 0, 1), slli(1, 1, 31), mem_op, addi(3, 0, 1)];
        let (fast, step) = run_pair(base_4, &code, None, 3);
        assert_eq!(step.final_pc, 0, "{name} single-step must trap to mtvec=0");
        assert_eq!(
            fast.final_pc, step.final_pc,
            "{name} fast path must match single-step trap PC on unaligned ram_base"
        );
        assert_eq!(fast.cycles, step.cycles, "{name} cycle count mismatch");
    }

    // 2. Full trap-handler verification (`mcause`, `mtval`, `mepc`) for `LD`, `SD`,
    //    `FLD`, and `FSD` on `ram_base = 0x8000_0004` (including FP-capable fast loop).
    //    The handler spins at `pass_pc` iff `mcause`, `mtval`, and `mepc` all match,
    //    and spins at `fail_pc` otherwise (or if the faulting op ever retired).
    let handler_off = 0x100usize;
    let handler_pc = base_4 + handler_off as u64;
    // `fadd.d f0, f0, f0` warms `FastBlockCache::fp_hint` so the batch enters the FP loop.
    let fadd_d = enc_r(0x01, 0, 0, 0, 0, 0x53);

    for (name, mem_op, expected_cause, warm_fp) in [
        ("ld", ld(2, 1, 8), 5i32, false),
        ("sd", sd(2, 1, 8), 7i32, false),
        ("fld", fld(2, 1, 8), 5i32, true),
        ("fsd", fsd(2, 1, 8), 7i32, true),
    ] {
        let mut code = Vec::new();
        // x1 = 0x0000_0000_8000_0000 (cannot use `lui` in RV64 because bit 31 sign-extends).
        code.push(addi(1, 0, 1));
        code.push(slli(1, 1, 31));
        // Set mtvec = handler_pc = x1 + (handler_pc - 0x8000_0000).
        code.push(addi(5, 1, (handler_pc - 0x8000_0000) as i32));
        code.push(csrrw(0, CSR_MTVEC, 5));
        if warm_fp {
            // Enable mstatus.FS = Initial (bit 13 = 0x2000).
            code.push(lui(6, 2)); // 0x2000
            code.push(csrrs(0, CSR_MSTATUS, 6));
            code.push(fadd_d);
        }
        let fault_pc = base_4 + (code.len() * 4) as u64;
        code.push(mem_op);
        // Must never retire past `mem_op`: spin at a distinct fall-through PC.
        code.push(jal(0, 0));

        assert!(code.len() * 4 <= handler_off);
        while code.len() * 4 < handler_off {
            code.push(0x0000_0013);
        }
        // Trap handler: verify mcause == expected_cause, mtval == 0x8000_0008, mepc == fault_pc.
        code.push(csrrs(10, CSR_MCAUSE, 0)); // +0
        code.push(addi(11, 0, expected_cause)); // +4
        code.push(bne(10, 11, 32)); // +8 -> +40 (fail_pc)
        code.push(csrrs(12, CSR_MTVAL, 0)); // +12
        code.push(addi(13, 1, 8)); // +16
        code.push(bne(12, 13, 20)); // +20 -> +40 (fail_pc)
        code.push(csrrs(14, CSR_MEPC, 0)); // +24
        code.push(addi(15, 1, (fault_pc - 0x8000_0000) as i32)); // +28
        code.push(bne(14, 15, 8)); // +32 -> +40 (fail_pc)
        let pass_pc = base_4 + (code.len() * 4) as u64;
        code.push(jal(0, 0)); // +36 (pass_pc)
        code.push(jal(0, 0)); // +40 (fail_pc)

        let (fast, step) = run_pair(base_4, &code, None, 40);
        assert_eq!(
            step.final_pc, pass_pc,
            "{name} single-step handler did not reach pass_pc ({pass_pc:#x}): {step:?}"
        );
        assert_eq!(
            fast.final_pc, pass_pc,
            "{name} fast path did not match single-step trap ({pass_pc:#x}): {fast:?}"
        );
        assert_eq!(
            fast.cycles, step.cycles,
            "{name} fast vs single-step cycle drift"
        );
    }

    // 3. `ram_base = 0x8000_0002`: naturally aligned `LW`/`SW` at `0x8000_0004`
    //    (storage offset `2`) must trap to `mtvec=0` on both fast and single-step,
    //    while guest-misaligned `LD`/`SD` at `0x8000_0004` retires identically on
    //    both paths (bailing cleanly to `execute_misaligned_scalar`).
    let base_2 = 0x8000_0002u64;
    for (name, mem_op, expected_pc) in [
        ("misaligned_ld_base2", ld(2, 1, 4), base_2 + 12),
        ("misaligned_sd_base2", sd(2, 1, 4), base_2 + 12),
        ("aligned_lw_base2", lw(2, 1, 4), 0),
        ("aligned_sw_base2", sw(2, 1, 4), 0),
    ] {
        let code = [addi(1, 0, 1), slli(1, 1, 31), mem_op, addi(3, 0, 1)];
        let (fast, step) = run_pair(base_2, &code, None, 3);
        assert_eq!(
            step.final_pc, expected_pc,
            "{name} single-step ended at unexpected PC"
        );
        assert_eq!(
            fast.final_pc, step.final_pc,
            "{name} fast path must match single-step PC on ram_base=0x8000_0002"
        );
        assert_eq!(fast.cycles, step.cycles, "{name} cycle count mismatch");
    }
}

#[test]
fn rva23_misaligned_zcb_and_flh_loads_preflight_mmio_and_sv39_second_page() {
    use ruscv_sim::physical::{
        AtomicAccess, AtomicAccessError, AtomicRequest, AtomicResponse, NativeRamBackend,
        PhysicalAccess, PhysicalAccessError, PhysicalAccessKind, PhysicalRequest, PhysicalResponse,
        ValidatedPhysicalAccess,
    };

    const RAM_BASE: u64 = 0x8000_0000;
    const RAM_SIZE: u64 = 0x4000; // 4 pages
    const RAM_END: u64 = RAM_BASE + RAM_SIZE;

    struct SpyPort {
        inner: ValidatedPhysicalAccess<NativeRamBackend>,
        data_reads: Arc<AtomicUsize>,
    }
    impl PhysicalAccess for SpyPort {
        fn access(
            &mut self,
            request: PhysicalRequest<'_>,
        ) -> Result<PhysicalResponse, PhysicalAccessError> {
            let desc = request.descriptor();
            // Count every explicit DataRead outside the Sv39 page-table pages (0..0x3000).
            if desc.category == PhysicalAccessKind::DataRead && !(0..0x3000).contains(&desc.paddr) {
                self.data_reads.fetch_add(1, Ordering::SeqCst);
            }
            self.inner.access(request)
        }
    }
    impl AtomicAccess for SpyPort {
        fn access_atomic(
            &mut self,
            request: AtomicRequest<'_>,
        ) -> Result<AtomicResponse, AtomicAccessError> {
            self.inner.access_atomic(request)
        }
    }

    // c.lhu x9, 0(x8): 0x8404; c.lh x9, 0(x8): 0x8444; flh f9, 0(x8): enc_i(0, 8, 1, 9, 0x07)
    let c_lhu_x9_x8: u32 = 0x8404;
    let c_lh_x9_x8: u32 = 0x8444;
    let flh_f9_x8: u32 = enc_i(0, 8, 1, 9, 0x07);

    let dummy_mem = Arc::new(std::sync::Mutex::new(SimpleMemory::new(64)));

    for (name, word, is_fp) in [
        ("c.lhu", c_lhu_x9_x8, false),
        ("c.lh", c_lh_x9_x8, false),
        ("flh", flh_f9_x8, true),
    ] {
        for (case, addr, expected_mtval) in [
            ("byte0_mmio", 0x1000_0001u64, 0x1000_0001u64),
            ("byte1_mmio", RAM_END - 1, RAM_END),
        ] {
            let mut ram = SimpleMemory::new(RAM_SIZE as usize);
            ram.write_bytes(0, &word.to_le_bytes()).unwrap();
            let data_reads = Arc::new(AtomicUsize::new(0));
            let port = Arc::new(std::sync::Mutex::new(SpyPort {
                inner: ValidatedPhysicalAccess::new(NativeRamBackend::new(
                    Arc::new(std::sync::Mutex::new(ram)),
                    0,
                    RAM_SIZE as usize,
                )),
                data_reads: data_reads.clone(),
            }));
            let mut core = ruscv_sim::RiscvCore::new_with_physical_access(
                dummy_mem.clone(),
                dummy_mem.clone(),
                port.clone(),
                port,
            );
            core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
            core.set_ram_window(RAM_BASE, RAM_SIZE as usize);
            core.reset(RAM_BASE, RAM_BASE);
            let mstatus_now = core.state().csr.read(0x300).unwrap();
            core.state_mut()
                .csr
                .write(0x300, mstatus_now | ruscv_sim::csr::mstatus::FS_INITIAL)
                .unwrap();
            core.state_mut().regs[8] = addr;
            core.state_mut().regs[9] = 0xDEAD_BEEF_CAFE_BABEu64;
            core.state_mut()
                .fpr
                .write(9, ruscv_sim::Fpr::from_bits(0x1122_3344_5566_7788u64));

            let out = core.step_outcome();
            assert!(
                matches!(
                    out,
                    StepOutcome::TrapEntered(ref t)
                        if t.cause == Trap::Exception(ExceptionCause::LoadAccessFault)
                            && t.mtval == expected_mtval
                ),
                "{name} ({case}) must trap LoadAccessFault with mtval={expected_mtval:#x}, got {out:?}"
            );
            assert_eq!(
                data_reads.load(Ordering::SeqCst),
                0,
                "{name} ({case}) must issue zero data reads when either byte is non-reversible/MMIO"
            );
            if is_fp {
                assert_eq!(core.state().fpr.read(9).bits(), 0x1122_3344_5566_7788u64);
            } else {
                assert_eq!(core.state().regs[9], 0xDEAD_BEEF_CAFE_BABEu64);
            }
        }

        // Case C: Sv39 page-straddling where page 0 (VA 0x4000_0000 -> PA RAM_BASE + 0x3000) is
        // mapped R+V+A+D and page 1 (VA 0x4000_1000) is unmapped.
        let mut ram = SimpleMemory::new(RAM_SIZE as usize);
        ram.write_bytes(0x3000, &word.to_le_bytes()).unwrap();
        let l1_pa = RAM_BASE + 0x1000;
        let l0_pa = RAM_BASE + 0x2000;
        let data_pa = RAM_BASE + 0x3000;
        let pte_ptr = |pa: u64| ((pa >> 12) << 10) | 0x1;
        let pte_leaf_rwx = |pa: u64| ((pa >> 12) << 10) | 0xEF; // V|R|W|X|A|D
        ram.write_bytes(8, &pte_ptr(l1_pa).to_le_bytes()).unwrap(); // VPN[2]=1
        ram.write_bytes(0x1000, &pte_ptr(l0_pa).to_le_bytes())
            .unwrap(); // VPN[1]=0
        ram.write_bytes(0x2000, &pte_leaf_rwx(data_pa).to_le_bytes())
            .unwrap(); // VPN[0]=0 mapped; VPN[0]=1 unmapped (0)

        let data_reads = Arc::new(AtomicUsize::new(0));
        let port = Arc::new(std::sync::Mutex::new(SpyPort {
            inner: ValidatedPhysicalAccess::new(NativeRamBackend::new(
                Arc::new(std::sync::Mutex::new(ram)),
                0,
                RAM_SIZE as usize,
            )),
            data_reads: data_reads.clone(),
        }));
        let mut core = ruscv_sim::RiscvCore::new_with_physical_access(
            dummy_mem.clone(),
            dummy_mem.clone(),
            port.clone(),
            port,
        );
        core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
        core.set_ram_window(RAM_BASE, RAM_SIZE as usize);
        core.reset(0x4000_0000, RAM_BASE);
        core.state_mut().privilege = ruscv_sim::core::PrivilegeMode::Supervisor;
        let mstatus_now = core.state().csr.read(0x300).unwrap();
        core.state_mut()
            .csr
            .write(0x300, mstatus_now | ruscv_sim::csr::mstatus::FS_INITIAL)
            .unwrap();
        let satp_val = (8u64 << 60) | (RAM_BASE >> 12);
        core.state_mut().csr.write(0x180, satp_val).unwrap();
        core.state_mut().regs[8] = 0x4000_0FFF;
        core.state_mut().regs[9] = 0xDEAD_BEEF_CAFE_BABEu64;
        core.state_mut()
            .fpr
            .write(9, ruscv_sim::Fpr::from_bits(0x1122_3344_5566_7788u64));

        let out = core.step_outcome();
        assert!(
            matches!(
                out,
                StepOutcome::TrapEntered(ref t)
                    if t.cause == Trap::Exception(ExceptionCause::LoadPageFault)
                        && t.mtval == 0x4000_1000
            ),
            "{name} (sv39_page1_fault) must trap LoadPageFault with mtval=0x4000_1000, got {out:?}"
        );
        assert_eq!(
            data_reads.load(Ordering::SeqCst),
            0,
            "{name} (sv39_page1_fault) must issue zero explicit data reads before second-page translation succeeds"
        );
        if is_fp {
            assert_eq!(core.state().fpr.read(9).bits(), 0x1122_3344_5566_7788u64);
        } else {
            assert_eq!(core.state().regs[9], 0xDEAD_BEEF_CAFE_BABEu64);
        }
    }
}

#[test]
fn rva23_execute_cache_block_op_enforces_budget_debug_mode_and_error_precedence() {
    use ruscv_sim::ext::{
        CacheBlockOp, CompositionRoute, ContextStatusClass, EncodingClaim, ExtensionClass,
        ExtensionDescriptor, ExtensionExecError, ExtensionExecOutcome, ExtensionHost, ExtensionId,
        ExtensionInstruction, IsaExtension, TransactionBudget,
    };

    const CUSTOM_CBO_OP: u32 = 0x0000_000B; // custom-0, rs1=x0, rd=x0
    const TARGET_ADDR: u64 = 0x100;

    #[derive(Debug)]
    struct CustomCboExt {
        desc: ExtensionDescriptor,
        trap_after: bool,
    }
    impl IsaExtension for CustomCboExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            host.execute_cache_block_op(CacheBlockOp::Zero, TARGET_ADDR)?;
            if self.trap_after {
                return Err(ExtensionExecError::illegal_instruction());
            }
            Ok(ExtensionExecOutcome::default())
        }
    }

    let make_ext = |budget: TransactionBudget, trap_after: bool| -> Arc<dyn IsaExtension> {
        Arc::new(CustomCboExt {
            desc: ExtensionDescriptor {
                id: ExtensionId::new("custom-cbo-probe", "1.0"),
                class: ExtensionClass::Custom,
                encodings: vec![EncodingClaim::new_32(0xFFFF_FFFF, CUSTOM_CBO_OP)],
                csrs: Vec::new(),
                has_state: false,
                context_status: ContextStatusClass::None,
                program_buffer_eligible: true,
                budget,
            },
            trap_after,
        })
    };

    // Case A: zero-budget extension cannot invoke `cbo.zero` (fails with SimulatorFailure, RAM untouched).
    {
        let mut mem = SimpleMemory::new(4096);
        mem.write_bytes(0, &CUSTOM_CBO_OP.to_le_bytes()).unwrap();
        mem.write_bytes(TARGET_ADDR, &[0xAAu8; 64]).unwrap();
        let mem = Arc::new(std::sync::Mutex::new(mem));
        let mut core = ruscv_sim::RiscvCore::new(mem.clone(), mem.clone());
        core.set_ram_window(0, 4096);
        core.compose_isa(
            IsaProfile::Rva23Scalar,
            vec![make_ext(TransactionBudget::ZERO, false)],
            CompositionRoute::Bounded,
        )
        .unwrap();
        core.reset(0, 0);
        let out = core.step_outcome();
        assert!(
            matches!(out, StepOutcome::SimulatorFailure(_)),
            "zero-budget execute_cache_block_op must fail with SimulatorFailure, got {out:?}"
        );
        let after = mem.lock().unwrap().read_bytes(TARGET_ADDR, 64).unwrap();
        assert_eq!(
            after.as_slice(),
            &[0xAAu8; 64],
            "zero-budget CBO must not zero RAM"
        );
    }

    // Case B: program-buffer-eligible caller with full budget is still rejected in Debug Mode
    // (cmderr = 3, RAM untouched).
    {
        let mut mem = SimpleMemory::new(4096);
        mem.write_bytes(0, &0x0000_0013u32.to_le_bytes()).unwrap();
        mem.write_bytes(TARGET_ADDR, &[0xBBu8; 64]).unwrap();
        let mem = Arc::new(std::sync::Mutex::new(mem));
        let mut core = ruscv_sim::RiscvCore::new(mem.clone(), mem.clone());
        core.set_ram_window(0, 4096);
        core.compose_isa(
            IsaProfile::Rva23Scalar,
            vec![make_ext(
                TransactionBudget {
                    max_data_translations: 1,
                    max_data_transactions: 8,
                },
                false,
            )],
            CompositionRoute::Bounded,
        )
        .unwrap();
        core.reset(0, 0);
        let mut dm = ruscv_sim::DebugModule::new();
        dm.dmi_write(&mut core, 0x10, 0x8000_0001); // dmactive + haltreq
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::DebugHalted { .. }
        ));
        dm.dmi_write(&mut core, 0x20, CUSTOM_CBO_OP); // progbuf0
        dm.dmi_write(&mut core, 0x21, 0x0010_0073); // ebreak
        dm.dmi_write(&mut core, 0x17, (3 << 20) | (1 << 18)); // postexec
        while dm.busy() {
            let _ = dm.advance(&mut core);
        }
        let cmderr = (dm.dmi_read(&mut core, 0x16) >> 8) & 0x7;
        assert_eq!(
            cmderr, 3,
            "execute_cache_block_op inside Debug Mode program buffer must fail with cmderr=3"
        );
        let after = mem.lock().unwrap().read_bytes(TARGET_ADDR, 64).unwrap();
        assert_eq!(
            after.as_slice(),
            &[0xBBu8; 64],
            "Debug Mode CBO must not zero RAM"
        );
    }

    // Case C: returning a trap after a committed CBO must not be discarded (becomes
    // SimulatorFailure) and must NOT have retired the instruction (pre-step pc and minstret
    // remain unchanged).
    {
        let mut mem = SimpleMemory::new(4096);
        mem.write_bytes(0, &CUSTOM_CBO_OP.to_le_bytes()).unwrap();
        mem.write_bytes(TARGET_ADDR, &[0xCCu8; 64]).unwrap();
        let mem = Arc::new(std::sync::Mutex::new(mem));
        let mut core = ruscv_sim::RiscvCore::new(mem.clone(), mem.clone());
        core.set_ram_window(0, 4096);
        core.compose_isa(
            IsaProfile::Rva23Scalar,
            vec![make_ext(
                TransactionBudget {
                    max_data_translations: 1,
                    max_data_transactions: 8,
                },
                true,
            )],
            CompositionRoute::Bounded,
        )
        .unwrap();
        core.reset(0, 0);
        let minstret_before = core.state().csr.read(0xB02).unwrap();
        let out = core.step_outcome();
        assert!(
            matches!(out, StepOutcome::SimulatorFailure(_)),
            "handler trap after committed CBO must produce SimulatorFailure, got {out:?}"
        );
        assert_eq!(
            core.state().pc,
            0,
            "SimulatorFailure after committed CBO must preserve pre-step PC"
        );
        assert_eq!(
            core.state().csr.read(0xB02).unwrap(),
            minstret_before,
            "SimulatorFailure after committed CBO must not increment minstret"
        );
    }

    // Case D: a 16-bit compressed extension delegating a CBO must retire with
    // instruction_length == 2 and advance PC by 2 (not 4).
    {
        const DRAFT_CBO_16: u16 = 0x0000; // unclaimed reserved 16-bit parcel
        let ext_16: Arc<dyn IsaExtension> = Arc::new(CustomCboExt {
            desc: ExtensionDescriptor {
                id: ExtensionId::new("draft-cbo-16", "0.1"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: "DraftCbo16".into(),
                    spec_version: "0.1".into(),
                    ratified: false,
                    misa_bit: None,
                },
                encodings: vec![EncodingClaim::new_16(0xFFFF, DRAFT_CBO_16)],
                csrs: Vec::new(),
                has_state: false,
                context_status: ContextStatusClass::None,
                program_buffer_eligible: false,
                budget: TransactionBudget {
                    max_data_translations: 1,
                    max_data_transactions: 8,
                },
            },
            trap_after: false,
        });
        let mut mem = SimpleMemory::new(4096);
        mem.write_bytes(0, &DRAFT_CBO_16.to_le_bytes()).unwrap();
        mem.write_bytes(2, &0x0001u16.to_le_bytes()).unwrap(); // c.nop at PC=2
        mem.write_bytes(TARGET_ADDR, &[0xDDu8; 64]).unwrap();
        let mem = Arc::new(std::sync::Mutex::new(mem));
        let mut core = ruscv_sim::RiscvCore::new(mem.clone(), mem.clone());
        core.set_ram_window(0, 4096);
        core.compose_isa(
            IsaProfile::Rva23Scalar,
            vec![ext_16],
            CompositionRoute::Bounded,
        )
        .unwrap();
        core.reset(0, 0);
        let out = core.step_outcome();
        assert!(
            matches!(
                out,
                StepOutcome::InstructionRetired(ref r)
                    if r.instruction_length == 2 && r.next_pc == 2
            ),
            "16-bit extension delegating CBO must retire with length=2 and next_pc=2, got {out:?}"
        );
        assert_eq!(core.state().pc, 2);
        let after = mem.lock().unwrap().read_bytes(TARGET_ADDR, 64).unwrap();
        assert_eq!(after.as_slice(), &[0u8; 64], "16-bit CBO must zero RAM");
    }
}

#[test]
fn svpbmt_sv39_pbmt_leaf_nonleaf_reserved_and_pbmte_gating() {
    // Regression test for Svpbmt under IsaProfile::Rva23Scalar (and negative control under Rv64ima):
    // - menvcfg.PBMTE (bit 62) is writable only under Rva23Scalar, resetting to 0.
    // - When PBMTE=0, leaf PTEs with PBMT=1/2 fault (LoadPageFault=13 / StorePageFault=15).
    // - When PBMTE=1, leaf PTEs with PBMT=1 (NC) and PBMT=2 (IO) translate to the masked PA
    //   for store, load, and fetch, while PBMT=3 and non-leaf PBMT!=0 fault.
    // - After clearing PBMTE=0 (via M-mode ECALL/MRET without sfence.vma), subsequent S-mode
    //   accesses to the PBMT=1 page fault again (the isolated PBMTE epoch bump and TLB
    //   `svpbmt_enabled` sync are covered by unit tests in `csr` and `core::translation_tests`).
    fn jalr(rd: u32, rs1: u32, imm: i32) -> u32 {
        enc_i(imm, rs1, 0, rd, 0x67)
    }

    let l2 = BASE + 0x1_0000u64;
    let l1 = BASE + 0x1_1000u64;
    let l0 = BASE + 0x1_2000u64;
    let l1_nonleaf_pbmt = BASE + 0x1_3000u64;
    let l0_nonleaf_pbmt = BASE + 0x1_4000u64;
    let pbmte_bit = 1u64 << 62;

    // VA layout:
    //   0x8000_0000 .. 0x8000_FFFF -> identity mapped (pages 0..15)
    //   0x4000_0000 (VPN[2]=1): non-leaf L2[1] with PBMT=1 -> l1_nonleaf_pbmt -> l0_nonleaf_pbmt -> page 5
    //   Pages 5 (NC, PBMT=1): VA BASE+0x5000 -> PA BASE+0x5000 (RWX+A+D)
    //   Pages 6 (IO, PBMT=2): VA BASE+0x6000 -> PA BASE+0x6000 (RWX+A+D)
    //   Pages 7 (Reserved, PBMT=3): VA BASE+0x7000 -> PA BASE+0x7000 (RWX+A+D)
    let mut sv = Vec::new();
    // Delegate instruction/load/store page faults (12, 13, 15) to S-mode
    emit_li64(&mut sv, 2, (1u64 << 12) | (1u64 << 13) | (1u64 << 15));
    sv.push(csrrw(0, CSR_MEDELEG, 2));
    emit_li64(&mut sv, 2, BASE + 0x2400); // S-mode trap handler
    sv.push(csrrw(0, CSR_STVEC, 2));

    // L2[2] -> l1, L1[0] -> l0
    emit_li64(&mut sv, 2, l2);
    emit_li64(&mut sv, 3, ((l1 >> 12) << 10) | 0x01);
    sv.push(sd(3, 2, 2 * 8));
    // L2[1] (VA 0x4000_0000) -> non-leaf with PBMT=1 (reserved!)
    emit_li64(
        &mut sv,
        3,
        (1u64 << 61) | ((l1_nonleaf_pbmt >> 12) << 10) | 0x01,
    );
    sv.push(sd(3, 2, 1 * 8));

    emit_li64(&mut sv, 2, l1);
    emit_li64(&mut sv, 3, ((l0 >> 12) << 10) | 0x01);
    sv.push(sd(3, 2, 0));

    emit_li64(&mut sv, 2, l1_nonleaf_pbmt);
    emit_li64(&mut sv, 3, ((l0_nonleaf_pbmt >> 12) << 10) | 0x01);
    sv.push(sd(3, 2, 0));

    emit_li64(&mut sv, 2, l0_nonleaf_pbmt);
    emit_li64(&mut sv, 3, (((BASE + 0x5000) >> 12) << 10) | 0xCF);
    sv.push(sd(3, 2, 0));

    emit_li64(&mut sv, 2, l0);
    for p in [0u64, 1, 2, 3, 4, 15] {
        let pa = BASE + p * 0x1000;
        emit_li64(&mut sv, 3, ((pa >> 12) << 10) | 0xCF);
        sv.push(sd(3, 2, (p * 8) as i32));
    }
    // Page 5: PBMT=1 (NC), PA BASE+0x5000
    emit_li64(
        &mut sv,
        3,
        (1u64 << 61) | (((BASE + 0x5000) >> 12) << 10) | 0xCF,
    );
    sv.push(sd(3, 2, 5 * 8));
    // Page 6: PBMT=2 (IO), PA BASE+0x6000
    emit_li64(
        &mut sv,
        3,
        (2u64 << 61) | (((BASE + 0x6000) >> 12) << 10) | 0xCF,
    );
    sv.push(sd(3, 2, 6 * 8));
    // Page 7: PBMT=3 (reserved), PA BASE+0x7000
    emit_li64(
        &mut sv,
        3,
        (3u64 << 61) | (((BASE + 0x7000) >> 12) << 10) | 0xCF,
    );
    sv.push(sd(3, 2, 7 * 8));

    // Seed executable code at PA BASE+0x5000 and BASE+0x6000 (`addi a0, a0, 7; jalr zero, ra, 0`)
    emit_li64(&mut sv, 2, BASE + 0x5000);
    emit_li64(&mut sv, 3, u64::from(addi(10, 10, 7)));
    sv.push(enc_s(0, 3, 2, 2, 0x23)); // sw
    emit_li64(&mut sv, 3, u64::from(jalr(0, 1, 0)));
    sv.push(enc_s(4, 3, 2, 2, 0x23)); // sw at +4
    emit_li64(&mut sv, 2, BASE + 0x6000);
    emit_li64(&mut sv, 3, u64::from(addi(10, 10, 11)));
    sv.push(enc_s(0, 3, 2, 2, 0x23));
    emit_li64(&mut sv, 3, u64::from(jalr(0, 1, 0)));
    sv.push(enc_s(4, 3, 2, 2, 0x23));

    // Verify menvcfg resets to 0
    sv.push(csrrs(4, CSR_MENVCFG, 0));
    emit_expect_eq(&mut sv, 4, 0, 1);

    // Enable Sv39 and enter S-mode at BASE + 0x1000
    emit_li64(&mut sv, 2, (8u64 << 60) | (l2 >> 12));
    sv.push(csrrw(0, CSR_SATP, 2));
    sv.push(SFENCE_VMA);
    emit_li64(&mut sv, 2, BASE + 0x1000);
    sv.push(csrrw(0, CSR_MEPC, 2));
    emit_li64(&mut sv, 2, 1u64 << 11); // MPP = S
    sv.push(csrrw(0, CSR_MSTATUS, 2));
    emit_li64(&mut sv, 2, BASE + 0x2000); // M-mode trap handler
    sv.push(csrrw(0, CSR_MTVEC, 2));
    sv.push(MRET);

    while sv.len() * 4 < 0x1000 {
        sv.push(0x0000_0013);
    }
    // S-mode entry at BASE + 0x1000: x21 = S-trap count, x22 = scause, x23 = stval
    sv.push(addi(21, 0, 0));
    // 1) With PBMTE=0, accessing PBMT=1 (load) and PBMT=2 (store) must page fault!
    emit_li64(&mut sv, 18, BASE + 0x5020);
    sv.push(ld(19, 18, 0));
    emit_expect_eq(&mut sv, 21, 1, 2);
    emit_expect_eq(&mut sv, 22, 13, 3);
    emit_expect_eq(&mut sv, 23, BASE + 0x5020, 4);

    emit_li64(&mut sv, 18, BASE + 0x6020);
    sv.push(sd(18, 18, 0));
    emit_expect_eq(&mut sv, 21, 2, 5);
    emit_expect_eq(&mut sv, 22, 15, 6);
    emit_expect_eq(&mut sv, 23, BASE + 0x6020, 7);

    // 2) Ask M-mode via ECALL to set menvcfg.PBMTE = 1
    emit_li64(&mut sv, 10, pbmte_bit);
    sv.push(0x0000_0073); // ecall -> M sets menvcfg = a0, returns readback in a0
    emit_expect_eq(&mut sv, 10, pbmte_bit, 8);

    // 3) PBMT=1 (NC): store, load, and fetch execute cleanly at BASE+0x5000
    emit_li64(&mut sv, 18, BASE + 0x5020);
    emit_li64(&mut sv, 19, 0x1122_3344_5566_7788);
    sv.push(sd(19, 18, 0));
    sv.push(ld(20, 18, 0));
    emit_expect_eq(&mut sv, 20, 0x1122_3344_5566_7788, 9);
    sv.push(addi(10, 0, 10));
    emit_li64(&mut sv, 18, BASE + 0x5000);
    sv.push(jalr(1, 18, 0));
    emit_expect_eq(&mut sv, 10, 17, 10);
    emit_expect_eq(&mut sv, 21, 2, 11); // no new traps!

    // 4) PBMT=2 (IO): store, load, and fetch execute cleanly at BASE+0x6000
    emit_li64(&mut sv, 18, BASE + 0x6020);
    emit_li64(&mut sv, 19, 0xAABB_CCDD_EEFF_0011);
    sv.push(sd(19, 18, 0));
    sv.push(ld(20, 18, 0));
    emit_expect_eq(&mut sv, 20, 0xAABB_CCDD_EEFF_0011, 12);
    sv.push(addi(10, 0, 20));
    emit_li64(&mut sv, 18, BASE + 0x6000);
    sv.push(jalr(1, 18, 0));
    emit_expect_eq(&mut sv, 10, 31, 13);
    emit_expect_eq(&mut sv, 21, 2, 14);

    // 5) PBMT=3 (reserved) MUST trap LoadPageFault (13) and StorePageFault (15)
    emit_li64(&mut sv, 18, BASE + 0x7020);
    sv.push(ld(19, 18, 0));
    emit_expect_eq(&mut sv, 21, 3, 15);
    emit_expect_eq(&mut sv, 22, 13, 16);
    sv.push(sd(19, 18, 0));
    emit_expect_eq(&mut sv, 21, 4, 17);
    emit_expect_eq(&mut sv, 22, 15, 18);

    // 6) Non-leaf PTE with PBMT=1 (VA 0x4000_0000) MUST trap LoadPageFault (13)
    emit_li64(&mut sv, 18, 0x4000_0020);
    sv.push(ld(19, 18, 0));
    emit_expect_eq(&mut sv, 21, 5, 19);
    emit_expect_eq(&mut sv, 22, 13, 20);
    emit_expect_eq(&mut sv, 23, 0x4000_0020, 21);

    // 7) Clear menvcfg.PBMTE back to 0 via M-mode ECALL/MRET (no sfence.vma): PBMT=1 page must fault again
    sv.push(addi(10, 0, 0));
    sv.push(0x0000_0073); // ecall -> menvcfg = 0
    emit_expect_eq(&mut sv, 10, 0, 22);
    emit_li64(&mut sv, 18, BASE + 0x5020);
    sv.push(ld(19, 18, 0));
    emit_expect_eq(&mut sv, 21, 6, 23);
    emit_expect_eq(&mut sv, 22, 13, 24);

    emit_exit(&mut sv, 1);

    // M-mode ECALL handler at BASE + 0x2000: menvcfg = a0; a0 = csrr(menvcfg); mepc += 4; mret
    while sv.len() * 4 < 0x2000 {
        sv.push(0x0000_0013);
    }
    sv.push(csrrw(0, CSR_MENVCFG, 10));
    sv.push(csrrs(10, CSR_MENVCFG, 0));
    sv.push(csrrs(25, CSR_MEPC, 0));
    sv.push(addi(25, 25, 4));
    sv.push(csrrw(0, CSR_MEPC, 25));
    sv.push(MRET);

    // S-mode trap handler at BASE + 0x2400: scause->x22, stval->x23, x21++, sepc+=4, sret
    while sv.len() * 4 < 0x2400 {
        sv.push(0x0000_0013);
    }
    sv.push(csrrs(22, CSR_SCAUSE, 0));
    sv.push(csrrs(23, CSR_STVAL, 0));
    sv.push(addi(21, 21, 1));
    sv.push(csrrs(24, CSR_SEPC, 0));
    sv.push(addi(24, 24, 4));
    sv.push(csrrw(0, CSR_SEPC, 24));
    sv.push(SRET);

    let bin = build_raw_words(&sv);
    for observed in [false, true] {
        let (stop, _) = run_raw(
            &bin,
            IsaProfile::Rva23Scalar,
            observed,
            Transport::Native,
            false,
            0,
            0x20000,
        );
        assert_eq!(stop, 1, "Svpbmt Rva23Scalar failed for observed={observed}");
    }

    // Negative control under Rv64ima: PBMTE is read-only 0 and PBMT=1 leaf PTE faults.
    let mut base_prog = Vec::new();
    emit_li64(&mut base_prog, 10, pbmte_bit);
    base_prog.push(csrrw(0, CSR_MENVCFG, 10));
    base_prog.push(csrrs(10, CSR_MENVCFG, 0));
    emit_expect_eq(&mut base_prog, 10, 0, 1);
    emit_exit(&mut base_prog, 1);
    let (stop_base, _) = run_raw(
        &build_raw_words(&base_prog),
        IsaProfile::Rv64ima,
        false,
        Transport::Native,
        false,
        0,
        0x20000,
    );
    assert_eq!(stop_base, 1);
}

#[test]
fn cli_max_paging_flag_controls_satp_mode_warl_and_rejects_invalid() {
    use ruscv_sim::MaxPagingMode;

    // Program writes Sv48 (mode=9) into satp in M-mode, reads satp.MODE >> 60 into x10,
    // and exits 0 iff satp.MODE == expected_mode.
    let make_prog = |expected_mode: u64| {
        let mut prog = Vec::new();
        // Set x11 = 9 << 60 (Sv48 mode, PPN = 0)
        emit_li64(&mut prog, 11, 9u64 << 60);
        prog.push(csrrw(0, CSR_SATP, 11));
        prog.push(csrrs(10, CSR_SATP, 0));
        prog.push(enc_i(60, 10, 0b101, 10, 0x13)); // srli x10, x10, 60
        emit_expect_eq(&mut prog, 10, expected_mode, 1);
        emit_exit(&mut prog, 1); // pass code 0 (tohost = 1)
        build_raw_words(&prog)
    };

    let tmp_dir = tempfile::tempdir().unwrap();
    let bin_accept = tmp_dir.path().join("sv48_accept.bin");
    let bin_reject = tmp_dir.path().join("sv48_reject.bin");
    std::fs::write(&bin_accept, make_prog(9)).unwrap();
    std::fs::write(&bin_reject, make_prog(0)).unwrap();

    let exe = env!("CARGO_BIN_EXE_ruscv-sim");
    // `--isa rv64imafdc --max-paging sv48` accepts Sv48 (satp.MODE becomes 9).
    let ok_sv48 = Command::new(exe)
        .args([
            "run",
            bin_accept.to_str().unwrap(),
            "--raw",
            "--ram-size",
            "128K",
            "--tohost",
            "0x8000f000",
            "--isa",
            "rv64imafdc",
            "--max-paging",
            MaxPagingMode::Sv48.name(),
        ])
        .output()
        .unwrap();
    assert!(
        ok_sv48.status.success(),
        "expected exit 0, stdout={}, stderr={}",
        String::from_utf8_lossy(&ok_sv48.stdout),
        String::from_utf8_lossy(&ok_sv48.stderr)
    );

    // `--isa rva23-scalar --max-paging sv39` restricts satp.MODE to Sv39 (Sv48 rejected -> mode stays 0).
    let ok_capped = Command::new(exe)
        .args([
            "run",
            bin_reject.to_str().unwrap(),
            "--raw",
            "--ram-size",
            "128K",
            "--tohost",
            "0x8000f000",
            "--isa",
            "rva23-scalar",
            "--max-paging",
            MaxPagingMode::Sv39.name(),
        ])
        .output()
        .unwrap();
    assert!(
        ok_capped.status.success(),
        "expected exit 0, stdout={}, stderr={}",
        String::from_utf8_lossy(&ok_capped.stdout),
        String::from_utf8_lossy(&ok_capped.stderr)
    );

    // Invalid `--max-paging sv64` is rejected by CLI parser.
    let bad = Command::new(exe)
        .args([
            "run",
            bin_accept.to_str().unwrap(),
            "--raw",
            "--max-paging",
            "sv64",
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success());
}

#[test]
fn cli_pmp_entries_flag_controls_pmp_csrs_and_rejects_invalid() {
    const CSR_PMPCFG0: u32 = 0x3A0;
    const CSR_PMPADDR0: u32 = 0x3B0;

    let make_prog = |expected_addr0: u64, expected_cfg0: u64| {
        let mut prog = Vec::new();
        emit_li64(&mut prog, 11, 0x1234);
        prog.push(csrrw(0, CSR_PMPADDR0, 11));
        prog.push(csrrs(10, CSR_PMPADDR0, 0));
        emit_expect_eq(&mut prog, 10, expected_addr0, 1);

        emit_li64(&mut prog, 12, 0x1F); // NAPOT | R | W | X
        prog.push(csrrw(0, CSR_PMPCFG0, 12));
        prog.push(csrrs(13, CSR_PMPCFG0, 0));
        emit_expect_eq(&mut prog, 13, expected_cfg0, 2);

        emit_exit(&mut prog, 1);
        build_raw_words(&prog)
    };

    let tmp_dir = tempfile::tempdir().unwrap();
    let bin_enabled = tmp_dir.path().join("pmp16.bin");
    let bin_disabled = tmp_dir.path().join("pmp0.bin");
    std::fs::write(&bin_enabled, make_prog(0x1234, 0x1F)).unwrap();
    std::fs::write(&bin_disabled, make_prog(0, 0)).unwrap();

    let exe = env!("CARGO_BIN_EXE_ruscv-sim");
    let ok_16 = Command::new(exe)
        .args([
            "run",
            bin_enabled.to_str().unwrap(),
            "--raw",
            "--ram-size",
            "128K",
            "--tohost",
            "0x8000f000",
            "--isa",
            "rva23-scalar",
            "--pmp-entries",
            "16",
        ])
        .output()
        .unwrap();
    assert!(
        ok_16.status.success(),
        "expected exit 0 for --pmp-entries 16, stdout={}, stderr={}",
        String::from_utf8_lossy(&ok_16.stdout),
        String::from_utf8_lossy(&ok_16.stderr)
    );

    let ok_default_0 = Command::new(exe)
        .args([
            "run",
            bin_disabled.to_str().unwrap(),
            "--raw",
            "--ram-size",
            "128K",
            "--tohost",
            "0x8000f000",
            "--isa",
            "rva23-scalar",
        ])
        .output()
        .unwrap();
    assert!(
        ok_default_0.status.success(),
        "expected exit 0 for default --pmp-entries 0, stdout={}, stderr={}",
        String::from_utf8_lossy(&ok_default_0.stdout),
        String::from_utf8_lossy(&ok_default_0.stderr)
    );

    let bad = Command::new(exe)
        .args([
            "run",
            bin_enabled.to_str().unwrap(),
            "--raw",
            "--pmp-entries",
            "8",
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success());
}
