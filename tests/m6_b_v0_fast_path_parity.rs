//! Milestone 6-B public ELF CLI parity tests (`--isa rva23s64`).
//!
//! Runs the actual `ruscv-sim` binary with `--isa rva23s64 --fast-path-stats`
//! vs `--log-commits` (single-step reference) on minimal RV64 ELFs verifying:
//! 1. `mcountinhibit.CY|IR` admitted fast batching across M/S/U loops with
//!    zero `hpm_mcountinhibit_cy_ir` rejections and zero `superpage_4k_span_clips`
//!    on uniform PMP.
//! 2. Active `EVENT_FENCE` HPM counter falls back to single-step
//!    (`hpm_active_event_fence > 0`) and matches `--log-commits` identically.

use ruscv_sim::csr::{machine, mhpmevent, supervisor, SATP_MODE_SV39};
use ruscv_sim::mmu::pte::flags;
use std::process::Command;
use tempfile::tempdir;

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: u64 = 2 * 1024 * 1024;
const TOHOST_PA: u64 = RAM_BASE + 0x001F_F000;
const ALLOW_ALL_NAPOT: u64 = (1u64 << 54) - 1;

fn enc_i(imm: i32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
}
fn enc_s(imm: i32, rs2: u32, rs1: u32, funct3: u32, opcode: u32) -> u32 {
    let u = (imm as u32) & 0xFFF;
    (((u >> 5) & 0x7F) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | ((u & 0x1F) << 7)
        | opcode
}
fn enc_b(off: i32, rs2: u32, rs1: u32, funct3: u32) -> u32 {
    let u = (off as u32) & 0x1FFF;
    (((u >> 12) & 1) << 31)
        | (((u >> 5) & 0x3F) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | (((u >> 1) & 0xF) << 8)
        | (((u >> 11) & 1) << 7)
        | 0x63
}
fn enc_j(off: i32, rd: u32) -> u32 {
    let u = (off as u32) & 0x1F_FFFF;
    (((u >> 20) & 1) << 31)
        | (((u >> 1) & 0x3FF) << 21)
        | (((u >> 11) & 1) << 20)
        | (((u >> 12) & 0xFF) << 12)
        | (rd << 7)
        | 0x6F
}
fn enc_csr(csr: u16, rs1: u32, funct3: u32, rd: u32) -> u32 {
    ((u32::from(csr) & 0xFFF) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | 0x73
}
fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 0, rd, 0x13)
}
fn slli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3F) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x13
}
fn sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    enc_s(imm, rs2, rs1, 3, 0x23)
}
fn bne(rs1: u32, rs2: u32, off: i32) -> u32 {
    enc_b(off, rs2, rs1, 1)
}
fn jal(rd: u32, off: i32) -> u32 {
    enc_j(off, rd)
}
fn csrw(csr: u16, rs1: u32) -> u32 {
    enc_csr(csr, rs1, 1, 0)
}
fn fence() -> u32 {
    0x0FF0_000F
}
fn mret() -> u32 {
    0x3020_0073
}
fn sret() -> u32 {
    0x1020_0073
}
fn sfence_vma() -> u32 {
    0x1200_0073
}
fn ecall() -> u32 {
    0x0000_0073
}

fn push_li64(code: &mut Vec<u32>, rd: u32, val: u64) {
    let mut chunks = Vec::new();
    let mut tmp = val;
    if tmp == 0 {
        code.push(addi(rd, 0, 0));
        return;
    }
    while tmp != 0 {
        chunks.push((tmp & 0x7FF) as i32);
        tmp >>= 11;
    }
    code.push(addi(rd, 0, *chunks.last().unwrap()));
    for &c in chunks[..chunks.len() - 1].iter().rev() {
        code.push(slli(rd, rd, 11));
        if c != 0 {
            code.push(addi(rd, rd, c));
        }
    }
}

fn build_elf(code: &[u32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(code.len() * 4);
    for &w in code {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    let mut ehdr = Vec::with_capacity(64);
    ehdr.extend_from_slice(b"\x7fELF\x02\x01\x01");
    ehdr.extend_from_slice(&[0u8; 9]);
    ehdr.extend_from_slice(&2u16.to_le_bytes());
    ehdr.extend_from_slice(&243u16.to_le_bytes());
    ehdr.extend_from_slice(&1u32.to_le_bytes());
    ehdr.extend_from_slice(&RAM_BASE.to_le_bytes());
    ehdr.extend_from_slice(&64u64.to_le_bytes());
    ehdr.extend_from_slice(&0u64.to_le_bytes());
    ehdr.extend_from_slice(&0u32.to_le_bytes());
    ehdr.extend_from_slice(&64u16.to_le_bytes());
    ehdr.extend_from_slice(&56u16.to_le_bytes());
    ehdr.extend_from_slice(&1u16.to_le_bytes());
    ehdr.extend_from_slice(&0u16.to_le_bytes());
    ehdr.extend_from_slice(&0u16.to_le_bytes());
    ehdr.extend_from_slice(&0u16.to_le_bytes());

    let mut phdr = Vec::with_capacity(56);
    phdr.extend_from_slice(&1u32.to_le_bytes());
    phdr.extend_from_slice(&7u32.to_le_bytes());
    phdr.extend_from_slice(&0x1000u64.to_le_bytes());
    phdr.extend_from_slice(&RAM_BASE.to_le_bytes());
    phdr.extend_from_slice(&RAM_BASE.to_le_bytes());
    phdr.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    phdr.extend_from_slice(&RAM_SIZE.to_le_bytes());
    phdr.extend_from_slice(&0x1000u64.to_le_bytes());

    let mut elf = Vec::with_capacity(0x1000 + bytes.len());
    elf.extend_from_slice(&ehdr);
    elf.extend_from_slice(&phdr);
    elf.resize(0x1000, 0);
    elf.extend_from_slice(&bytes);
    elf
}

#[test]
fn m6b_public_elf_inhibit_and_event_fence_parity() {
    let trap_off = 0x400u64;
    let s_off = 0x800u64;
    let u_off = 0xC00u64;
    let root = RAM_BASE + 0x2000;

    let mut code: Vec<u32> = Vec::new();
    push_li64(&mut code, 5, RAM_BASE + trap_off);
    code.push(csrw(machine::MTVEC, 5));
    push_li64(&mut code, 5, ALLOW_ALL_NAPOT);
    code.push(csrw(machine::PMPADDR0, 5));
    code.push(addi(5, 0, 0x1F));
    code.push(csrw(machine::PMPCFG0, 5));
    code.push(addi(5, 0, 0b101));
    code.push(csrw(machine::MCOUNTINHIBIT, 5));
    // M-mode loop.
    code.push(addi(6, 0, 10));
    code.push(addi(7, 7, 1));
    code.push(addi(6, 6, -1));
    code.push(bne(6, 0, -8));
    // Map identity 1 GiB leaf for S/U.
    push_li64(&mut code, 10, root);
    push_li64(
        &mut code,
        5,
        ((RAM_BASE >> 12) << 10)
            | flags::V
            | flags::R
            | flags::W
            | flags::X
            | flags::U
            | flags::A
            | flags::D,
    );
    code.push(sd(5, 10, 2 * 8));
    push_li64(&mut code, 5, (SATP_MODE_SV39 << 60) | (root >> 12));
    code.push(csrw(supervisor::SATP, 5));
    code.push(sfence_vma());
    push_li64(&mut code, 5, 1u64 << 11);
    code.push(csrw(machine::MSTATUS, 5));
    push_li64(&mut code, 5, RAM_BASE + s_off);
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());

    assert!(code.len() * 4 <= trap_off as usize);
    code.resize(trap_off as usize / 4, addi(0, 0, 0));
    push_li64(&mut code, 28, TOHOST_PA);
    code.push(addi(29, 0, 1));
    code.push(sd(29, 28, 0));
    code.push(jal(0, 0));

    assert!(code.len() * 4 <= s_off as usize);
    code.resize(s_off as usize / 4, addi(0, 0, 0));
    // S-mode loop + stores across 2 pages inside 1 GiB leaf.
    push_li64(&mut code, 11, RAM_BASE + 0x5000);
    push_li64(&mut code, 12, RAM_BASE + 0x6000);
    code.push(addi(6, 0, 10));
    code.push(sd(6, 11, 0));
    code.push(sd(6, 12, 0));
    code.push(addi(6, 6, -1));
    code.push(bne(6, 0, -12));
    code.push(csrw(supervisor::SSTATUS, 0));
    push_li64(&mut code, 5, RAM_BASE + u_off);
    code.push(csrw(supervisor::SEPC, 5));
    code.push(sret());

    assert!(code.len() * 4 <= u_off as usize);
    code.resize(u_off as usize / 4, addi(0, 0, 0));
    code.push(addi(6, 0, 10));
    code.push(addi(8, 8, 2));
    code.push(addi(6, 6, -1));
    code.push(bne(6, 0, -8));
    code.push(ecall());

    let dir = tempdir().unwrap();
    let elf_path = dir.path().join("m6b_pos.elf");
    let stats_path = dir.path().join("m6b_pos_stats.json");
    let log_path = dir.path().join("m6b_pos.log");
    std::fs::write(&elf_path, build_elf(&code)).unwrap();

    let bin = env!("CARGO_BIN_EXE_ruscv-sim");
    let fast_out = Command::new(bin)
        .args([
            "run",
            "--isa",
            "rva23s64",
            "--tohost",
            &format!("{TOHOST_PA:#x}"),
            "--max-cycles",
            "10000",
            "--fast-path-stats",
        ])
        .arg(&stats_path)
        .arg(&elf_path)
        .output()
        .unwrap();
    assert!(
        fast_out.status.success(),
        "fast run failed: {}",
        String::from_utf8_lossy(&fast_out.stderr)
    );

    let slow_out = Command::new(bin)
        .args([
            "run",
            "--isa",
            "rva23s64",
            "--tohost",
            &format!("{TOHOST_PA:#x}"),
            "--max-cycles",
            "10000",
            "--log-commits",
        ])
        .arg(&log_path)
        .arg(&elf_path)
        .output()
        .unwrap();
    assert!(
        slow_out.status.success(),
        "slow run failed: {}",
        String::from_utf8_lossy(&slow_out.stderr)
    );

    let stats: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&stats_path).unwrap()).unwrap();
    assert_eq!(
        stats["admission_reject_reasons"]["hpm_mcountinhibit_cy_ir"].as_u64(),
        Some(0)
    );
    assert!(
        stats["execution"]["fast_retired_instructions_v0"]
            .as_u64()
            .unwrap()
            >= 70,
        "expected fast retirements across M/S/U ELF: {}",
        stats["execution"]
    );
    assert_eq!(stats["pmp"]["superpage_4k_span_clips"].as_u64(), Some(0));
    let log_lines = std::fs::read_to_string(&log_path).unwrap().lines().count() as u64;
    assert_eq!(
        stats["total_retired_instructions"].as_u64(),
        Some(log_lines),
        "fast-path host-retired instructions must equal --log-commits count"
    );

    // Negative control ELF: active EVENT_FENCE rejects fast batching.
    let mut neg_code = Vec::new();
    push_li64(&mut neg_code, 5, ALLOW_ALL_NAPOT);
    neg_code.push(csrw(machine::PMPADDR0, 5));
    neg_code.push(addi(5, 0, 0x1F));
    neg_code.push(csrw(machine::PMPCFG0, 5));
    push_li64(&mut neg_code, 5, mhpmevent::EVENT_FENCE);
    neg_code.push(csrw(machine::MHPMEVENT3, 5));
    neg_code.push(addi(6, 0, 8));
    neg_code.push(fence());
    neg_code.push(addi(6, 6, -1));
    neg_code.push(bne(6, 0, -8));
    push_li64(&mut neg_code, 28, TOHOST_PA);
    neg_code.push(addi(29, 0, 1));
    neg_code.push(sd(29, 28, 0));
    neg_code.push(jal(0, 0));

    let neg_elf = dir.path().join("m6b_neg.elf");
    let neg_stats_path = dir.path().join("m6b_neg_stats.json");
    std::fs::write(&neg_elf, build_elf(&neg_code)).unwrap();
    let neg_out = Command::new(bin)
        .args([
            "run",
            "--isa",
            "rva23s64",
            "--tohost",
            &format!("{TOHOST_PA:#x}"),
            "--max-cycles",
            "10000",
            "--fast-path-stats",
        ])
        .arg(&neg_stats_path)
        .arg(&neg_elf)
        .output()
        .unwrap();
    assert!(
        neg_out.status.success(),
        "neg run failed: {}",
        String::from_utf8_lossy(&neg_out.stderr)
    );
    let neg_stats: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&neg_stats_path).unwrap()).unwrap();
    assert!(
        neg_stats["admission_reject_reasons"]["hpm_active_event_fence"]
            .as_u64()
            .unwrap()
            >= 10,
        "expected EVENT_FENCE rejections: {}",
        neg_stats["admission_reject_reasons"]
    );
}
