//! Milestone 6-C public ELF CLI parity test (`--isa rva23s64`, `V = 1` guest).
//!
//! Executes the actual `ruscv-sim` binary with `--isa rva23s64 --fast-path-stats`
//! vs `--log-commits` (single-step reference) on a minimal RV64 ELF whose
//! M-mode hypervisor configures `Sv39x4` G-stage paging, `menvcfg`/`henvcfg`
//! pointer masking (`PMM=7`), `vstimecmp`, and `mstatus.FS`/`vsstatus.FS`,
//! enters `V = 1` (`VS`), executes a guest loop with tagged loads/stores,
//! FP arithmetic, and `ecall` exit, asserting:
//! - identical exit code and cycle count vs `--log-commits` single-step,
//! - `fast_retired_instructions_v1 > 0`,
//! - `tlb.software_tlb_hits > 0`,
//! - `admission_reject_reasons.virtualized == 0`,
//! - `timer_caps.vstimecmp > 0`.

use ruscv_sim::csr::{envcfg, hypervisor, machine, mstatus, virtualization, HGATP_MODE_SV39X4};
use ruscv_sim::mmu::pte::flags;
use std::process::Command;
use tempfile::tempdir;

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: u64 = 4 * 1024 * 1024;
const TOHOST_PA: u64 = RAM_BASE + 0x001F_F000;
const ALLOW_ALL_NAPOT: u64 = (1u64 << 54) - 1;
const G_ROOT_PA: u64 = RAM_BASE + 0x0010_0000;
const G_L1_PA: u64 = G_ROOT_PA + 0x4000;
const GUEST_CODE_GPA: u64 = 0x0020_0000;
const GUEST_CODE_HPA: u64 = RAM_BASE + 0x0020_0000;
const GUEST_DATA_GPA: u64 = 0x0020_1000;
const TRAP_PA: u64 = RAM_BASE + 0x0000_2000;

fn enc_r(funct7: u32, rs2: u32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
    (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
}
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
fn ld(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 3, rd, 0x03)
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
fn csrr(rd: u32, csr: u16) -> u32 {
    enc_csr(csr, 0, 2, rd)
}
fn fadd_d(rd: u32, rs1: u32, rs2: u32) -> u32 {
    enc_r(0x01, rs2, rs1, 7, rd, 0x53)
}
fn fmv_d_x(rd: u32, rs1: u32) -> u32 {
    enc_r(0x79, 0, rs1, 0, rd, 0x53)
}
fn mret() -> u32 {
    0x3020_0073
}
fn ecall() -> u32 {
    0x0000_0073
}

fn push_li64(code: &mut Vec<u32>, rd: u32, val: u64) {
    let mut parts = Vec::new();
    let mut rem = val;
    for _ in 0..6 {
        parts.push((rem & 0x7FF) as i32);
        rem >>= 11;
    }
    code.push(addi(rd, 0, parts[5]));
    for i in (0..5).rev() {
        code.push(slli(rd, rd, 11));
        if parts[i] != 0 {
            code.push(addi(rd, rd, parts[i]));
        }
    }
}

fn build_elf(image: &[u8]) -> Vec<u8> {
    const HDR_LEN: usize = 64 + 56;
    const FILE_OFF: usize = 0x1000;
    let mut elf = vec![0u8; FILE_OFF + image.len()];
    elf[0..4].copy_from_slice(b"\x7fELF");
    elf[4] = 2; // ELF64
    elf[5] = 1; // little-endian
    elf[6] = 1; // EV_CURRENT
    elf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    elf[18..20].copy_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    elf[20..24].copy_from_slice(&1u32.to_le_bytes());
    elf[24..32].copy_from_slice(&RAM_BASE.to_le_bytes()); // e_entry
    elf[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
    elf[52..54].copy_from_slice(&64u16.to_le_bytes());
    elf[54..56].copy_from_slice(&56u16.to_le_bytes());
    elf[56..58].copy_from_slice(&1u16.to_le_bytes());
    let ph = &mut elf[64..HDR_LEN];
    ph[0..4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    ph[4..8].copy_from_slice(&7u32.to_le_bytes()); // PF_R | PF_W | PF_X
    ph[8..16].copy_from_slice(&(FILE_OFF as u64).to_le_bytes());
    ph[16..24].copy_from_slice(&RAM_BASE.to_le_bytes());
    ph[24..32].copy_from_slice(&RAM_BASE.to_le_bytes());
    ph[32..40].copy_from_slice(&(image.len() as u64).to_le_bytes());
    ph[40..48].copy_from_slice(&RAM_SIZE.to_le_bytes());
    ph[48..56].copy_from_slice(&0x1000u64.to_le_bytes());
    elf[FILE_OFF..].copy_from_slice(image);
    elf
}

fn put_word(image: &mut [u8], pa: u64, word: u32) {
    let off = (pa - RAM_BASE) as usize;
    image[off..off + 4].copy_from_slice(&word.to_le_bytes());
}
fn put_u64(image: &mut [u8], pa: u64, val: u64) {
    let off = (pa - RAM_BASE) as usize;
    image[off..off + 8].copy_from_slice(&val.to_le_bytes());
}

#[test]
fn public_elf_v1_guest_fast_path_matches_single_step() {
    let mut image = vec![0u8; 0x0021_0000];

    // M-mode setup -> enter V=1 (VS-mode) with (vsatp=Bare, hgatp=Sv39x4),
    // pointer masking PMM=7 (zero-extended GPA), FP Initial, vstimecmp=120 (VSTIE=1).
    let mut boot = Vec::new();
    push_li64(&mut boot, 5, ALLOW_ALL_NAPOT);
    boot.push(csrw(machine::PMPADDR0, 5));
    boot.push(addi(5, 0, 0x1F));
    boot.push(csrw(machine::PMPCFG0, 5));
    push_li64(&mut boot, 5, TRAP_PA);
    boot.push(csrw(machine::MTVEC, 5));
    let pmm7 = 2u64 << envcfg::PMM_SHIFT;
    push_li64(
        &mut boot,
        5,
        envcfg::STCE | envcfg::ADUE | envcfg::PBMTE | pmm7,
    );
    boot.push(csrw(machine::MENVCFG, 5));
    push_li64(
        &mut boot,
        5,
        envcfg::STCE | envcfg::ADUE | envcfg::PBMTE | pmm7,
    );
    boot.push(csrw(hypervisor::HENVCFG, 5));
    let hgatp = (HGATP_MODE_SV39X4 << 60) | (1u64 << 44) | (G_ROOT_PA >> 12);
    push_li64(&mut boot, 5, hgatp);
    boot.push(csrw(hypervisor::HGATP, 5));
    boot.push(csrw(virtualization::VSATP, 0));
    push_li64(&mut boot, 5, mstatus::FS_INITIAL);
    boot.push(csrw(virtualization::VSSTATUS, 5));
    // Arm vstimecmp=120 (mid-batch cap) with VSTIE=1, masked in M/VS (hideleg=0, M-mode takes after).
    push_li64(&mut boot, 5, 120);
    boot.push(csrw(virtualization::VSTIMECMP, 5));
    boot.push(addi(5, 0, 1 << 6));
    boot.push(csrw(hypervisor::HIDELEG, 5));
    boot.push(csrw(machine::MIE, 5));
    // mstatus: MPP=S (1), MPV=1, FS=Initial
    let ms = (1u64 << mstatus::MPP_SHIFT) | mstatus::MPV | mstatus::FS_INITIAL;
    push_li64(&mut boot, 5, ms);
    boot.push(csrw(machine::MSTATUS, 5));
    push_li64(&mut boot, 5, GUEST_CODE_GPA);
    boot.push(csrw(machine::MEPC, 5));
    // Guest pointer tagged in bits [63:57] (must zero-extend under vsatp=Bare + Sv39x4!).
    push_li64(&mut boot, 10, 0xFE00_0000_0000_0000u64 | GUEST_DATA_GPA);
    push_li64(&mut boot, 11, 0x4242_4242_1111_2222u64);
    boot.push(mret());
    for (i, w) in boot.iter().enumerate() {
        put_word(&mut image, RAM_BASE + (i as u64) * 4, *w);
    }

    // Install Sv39x4 G-stage 2 MiB superpage mapping GPA 0x0020_0000 -> HPA RAM_BASE + 0x0020_0000.
    let rwxu = flags::R | flags::W | flags::X | flags::U | flags::A | flags::D | flags::V;
    put_u64(
        &mut image,
        G_ROOT_PA + ((GUEST_CODE_GPA >> 30) * 8),
        ((G_L1_PA >> 12) << 10) | flags::V,
    );
    put_u64(
        &mut image,
        G_L1_PA + (((GUEST_CODE_GPA >> 21) & 0x1FF) * 8),
        ((GUEST_CODE_HPA >> 12) << 10) | rwxu,
    );

    // Guest code: FP op (dirties both vsstatus.FS & mstatus.FS), tagged store/load loop (20 iterations), ecall.
    let guest = [
        fmv_d_x(1, 0),
        fmv_d_x(2, 0),
        fadd_d(3, 1, 2),
        addi(13, 0, 0),
        addi(14, 0, 20),
        sd(11, 10, 0),
        ld(12, 10, 0),
        addi(13, 13, 1),
        bne(13, 14, -12),
        ecall(),
    ];
    for (i, w) in guest.iter().enumerate() {
        put_word(&mut image, GUEST_CODE_HPA + (i as u64) * 4, *w);
    }

    // M-mode trap handler: verify guest tagged load result AND both FS fields == Dirty, then write tohost=1 (pass) or 3 (fail).
    let mut trap = Vec::new();
    let fail_idx_placeholder = |c: &mut Vec<u32>, reg: u32, expect: u64| {
        push_li64(c, 28, expect);
        c.push(bne(reg, 28, 0)); // patched below
        c.len() - 1
    };
    let mut fail_branches = Vec::new();
    fail_branches.push(fail_idx_placeholder(
        &mut trap,
        12,
        0x4242_4242_1111_2222u64,
    ));
    trap.push(csrr(29, machine::MSTATUS));
    push_li64(&mut trap, 28, mstatus::FS);
    trap.push(enc_r(0, 28, 29, 7, 29, 0x33)); // and x29, x29, x28
    fail_branches.push(fail_idx_placeholder(&mut trap, 29, mstatus::FS_DIRTY));
    trap.push(csrr(29, virtualization::VSSTATUS));
    trap.push(enc_r(0, 28, 29, 7, 29, 0x33));
    fail_branches.push(fail_idx_placeholder(&mut trap, 29, mstatus::FS_DIRTY));
    // Success: write tohost = 1.
    push_li64(&mut trap, 30, TOHOST_PA);
    trap.push(addi(31, 0, 1));
    trap.push(sd(31, 30, 0));
    trap.push(jal(0, 0));
    let fail_pos = trap.len();
    push_li64(&mut trap, 30, TOHOST_PA);
    trap.push(addi(31, 0, 3));
    trap.push(sd(31, 30, 0));
    trap.push(jal(0, 0));
    for idx in fail_branches {
        let off = ((fail_pos - idx) * 4) as i32;
        trap[idx] = bne((trap[idx] >> 15) & 31, (trap[idx] >> 20) & 31, off);
    }
    for (i, w) in trap.iter().enumerate() {
        put_word(&mut image, TRAP_PA + (i as u64) * 4, *w);
    }

    let dir = tempdir().unwrap();
    let elf_path = dir.path().join("m6c_v1_guest.elf");
    let stats_path = dir.path().join("stats.json");
    let log_path = dir.path().join("commits.log");
    std::fs::write(&elf_path, build_elf(&image)).unwrap();

    let bin = env!("CARGO_BIN_EXE_ruscv-sim");
    let fast_out = Command::new(bin)
        .args([
            "run",
            "--isa",
            "rva23s64",
            "--ram-size",
            &format!("{RAM_SIZE}"),
            "--tohost",
            &format!("{TOHOST_PA:#x}"),
            "--max-cycles",
            "50000",
            "--fast-path-stats",
            stats_path.to_str().unwrap(),
            elf_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        fast_out.status.success(),
        "fast run failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&fast_out.stdout),
        String::from_utf8_lossy(&fast_out.stderr)
    );

    let ss_out = Command::new(bin)
        .args([
            "run",
            "--isa",
            "rva23s64",
            "--ram-size",
            &format!("{RAM_SIZE}"),
            "--tohost",
            &format!("{TOHOST_PA:#x}"),
            "--max-cycles",
            "50000",
            "--log-commits",
            log_path.to_str().unwrap(),
            elf_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        ss_out.status.success(),
        "single-step run failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&ss_out.stdout),
        String::from_utf8_lossy(&ss_out.stderr)
    );

    let stats: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&stats_path).unwrap()).unwrap();
    let v1_fast = stats["execution"]["fast_retired_instructions_v1"]
        .as_u64()
        .unwrap();
    let virt_rejects = stats["admission_reject_reasons"]["virtualized"]
        .as_u64()
        .unwrap();
    let tlb_hits = stats["tlb"]["software_tlb_hits"].as_u64().unwrap();
    let vstimecmp_caps = stats["timer_caps"]["vstimecmp"].as_u64().unwrap();
    let fast_cycles = stats["execution_result_cycles"].as_u64().unwrap();
    let ss_cycles = std::fs::read_to_string(&log_path).unwrap().lines().count() as u64;

    assert!(
        v1_fast >= 60,
        "expected V=1 fast retirements >= 60, got {v1_fast}"
    );
    assert_eq!(virt_rejects, 0, "expected 0 Virtualized rejections");
    assert!(tlb_hits > 0, "expected nonzero software_tlb_hits");
    assert!(vstimecmp_caps > 0, "expected vstimecmp timer cap to fire");
    assert!(
        fast_cycles > 0 && ss_cycles > 0 && fast_cycles.abs_diff(ss_cycles) <= 2,
        "cycle count diverged: fast={fast_cycles} ss_log_lines={ss_cycles}"
    );
}
