//! Milestone 6-C public ELF CLI parity tests (`--isa rva23s64`, `V = 1` guest).
//!
//! Executes the actual `ruscv-sim` binary with `--isa rva23s64 --fast-path-stats`
//! vs `--log-commits` (single-step reference) on minimal RV64 ELFs verifying:
//! 1. M -> `mret` -> VS (`priv=1`) -> `sret` -> VU (`priv=0`) -> `ecall` -> M
//!    under `(vsatp=Bare, hgatp=Sv39x4)` with `PMM=7` pointer masking,
//!    `vstimecmp` mid-batch cap, dual `mstatus.FS`/`vsstatus.FS` dirtying,
//!    fail-closed M-mode handler checking `mcause`, `mepc`, `mstatus.{MPV,MPP}`,
//!    VS & VU loop counts, checksums, tagged loads, RAM values, and dirty `FS`/`SD`,
//!    plus strict `(priv_level, pc, tail)` `--log-commits` verification and exact
//!    cycle / retired-instruction parity.
//! 2. Discriminating `Bare + Sv57x4` high-GPA (`bit 56 == 1`) pointer-masking
//!    ELF proving `data_vs_paged` zero-extends rather than sign-extends GPAs.

use ruscv_sim::csr::{
    envcfg, hypervisor, machine, mstatus, supervisor, virtualization, HGATP_MODE_SV39X4,
    HGATP_MODE_SV57X4,
};
use ruscv_sim::mmu::pte::flags;
use std::process::Command;
use tempfile::tempdir;

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: u64 = 4 * 1024 * 1024;
const TOHOST_PA: u64 = RAM_BASE + 0x001F_F000;
const ALLOW_ALL_NAPOT: u64 = (1u64 << 54) - 1;
const G_ROOT_PA: u64 = RAM_BASE + 0x0010_0000;
const G_L1_PA: u64 = G_ROOT_PA + 0x4000;
const GUEST_VS_GPA: u64 = 0x0020_0000;
const GUEST_VU_GPA: u64 = 0x0020_0400;
const GUEST_CODE_HPA: u64 = RAM_BASE + 0x0020_0000;
const GUEST_VS_DATA_GPA: u64 = 0x0020_1000;
const GUEST_VU_DATA_GPA: u64 = 0x0020_2000;
const GUEST_VS_DATA_HPA: u64 = RAM_BASE + 0x0020_1000;
const GUEST_VU_DATA_HPA: u64 = RAM_BASE + 0x0020_2000;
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
fn add(rd: u32, rs1: u32, rs2: u32) -> u32 {
    enc_r(0, rs2, rs1, 0, rd, 0x33)
}
fn and(rd: u32, rs1: u32, rs2: u32) -> u32 {
    enc_r(0, rs2, rs1, 7, rd, 0x33)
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
fn sret() -> u32 {
    0x1020_0073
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

fn push_fail_if_ne(code: &mut Vec<u32>, reg: u32, expect: u64, fail_code: u64) {
    // On mismatch, set x31 = fail_code and jump over the passing path; patched below.
    let _ = fail_code;
    push_li64(code, 28, expect);
    code.push(bne(reg, 28, 0));
}

struct FailCheck {
    branch_idx: usize,
    fail_code: i32,
}

fn emit_fail_epilogue(trap: &mut Vec<u32>, checks: Vec<FailCheck>) {
    // Success path: write tohost = 1 and spin.
    push_li64(trap, 30, TOHOST_PA);
    trap.push(addi(31, 0, 1));
    trap.push(sd(31, 30, 0));
    trap.push(jal(0, 0));
    // Distinct failure landing pads: write unique odd fail_code to tohost and spin.
    let common_fail_idx = trap.len();
    push_li64(trap, 30, TOHOST_PA);
    trap.push(sd(31, 30, 0));
    trap.push(jal(0, 0));
    for chk in checks {
        let pad_idx = trap.len();
        trap.push(addi(31, 0, chk.fail_code));
        let back_off = ((common_fail_idx as isize - (pad_idx + 1) as isize) * 4) as i32;
        trap.push(jal(0, back_off));
        let br_off = ((pad_idx as isize - chk.branch_idx as isize) * 4) as i32;
        let orig = trap[chk.branch_idx];
        trap[chk.branch_idx] = bne((orig >> 15) & 31, (orig >> 20) & 31, br_off);
    }
}

struct CommitRecord<'a> {
    priv_level: u8,
    pc: u64,
    tail: &'a str,
}

fn parse_commit_line(line: &str) -> CommitRecord<'_> {
    let rest = line
        .strip_prefix("core   0: ")
        .unwrap_or_else(|| panic!("unexpected commit-log line prefix: {line}"));
    let (priv_str, rest) = rest
        .split_once(' ')
        .unwrap_or_else(|| panic!("missing privilege field in commit-log line: {line}"));
    let priv_level: u8 = priv_str.parse().unwrap_or_else(|e| {
        panic!("invalid privilege '{priv_str}' in commit-log line: {line}: {e}")
    });
    let (pc_str, tail) = rest
        .split_once(' ')
        .unwrap_or_else(|| panic!("missing pc field in commit-log line: {line}"));
    let pc_hex = pc_str
        .strip_prefix("0x")
        .unwrap_or_else(|| panic!("expected 0x-prefixed pc '{pc_str}' in commit-log line: {line}"));
    let pc = u64::from_str_radix(pc_hex, 16)
        .unwrap_or_else(|e| panic!("invalid pc '{pc_str}' in commit-log line: {line}: {e}"));
    CommitRecord {
        priv_level,
        pc,
        tail,
    }
}

fn parse_summary_u64(stdout: &str, prefix: &str) -> u64 {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("missing '{prefix}' in stdout:\n{stdout}"))
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("failed to parse '{prefix}' in stdout:\n{stdout}\n{e}"))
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

fn run_fast_and_ss(dir_name: &str, image: &[u8]) -> (serde_json::Value, String, String, u64, u64) {
    let dir = tempdir().unwrap();
    let elf_path = dir.path().join(format!("{dir_name}.elf"));
    let stats_path = dir.path().join("stats.json");
    let log_path = dir.path().join("commits.log");
    std::fs::write(&elf_path, build_elf(image)).unwrap();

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
    let fast_stdout = String::from_utf8_lossy(&fast_out.stdout).into_owned();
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
    let ss_stdout = String::from_utf8_lossy(&ss_out.stdout).into_owned();
    let log_text = std::fs::read_to_string(&log_path).unwrap_or_default();
    let tail: String = log_text
        .lines()
        .rev()
        .take(35)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        fast_out.status.success(),
        "{dir_name}: fast run failed:\nstdout: {fast_stdout}\nstderr: {}\nss tail:\n{tail}",
        String::from_utf8_lossy(&fast_out.stderr)
    );
    assert!(
        ss_out.status.success(),
        "{dir_name}: single-step run failed:\nstdout: {ss_stdout}\nstderr: {}",
        String::from_utf8_lossy(&ss_out.stderr)
    );

    let stats: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&stats_path).unwrap()).unwrap();
    let fast_cycles = parse_summary_u64(&fast_stdout, "Cycles:");
    let slow_cycles = parse_summary_u64(&ss_stdout, "Cycles:");
    (stats, log_text, fast_stdout, fast_cycles, slow_cycles)
}

#[test]
fn public_elf_v1_guest_fast_path_matches_single_step() {
    let mut image = vec![0u8; 0x0021_0000];
    let vs_iters: u64 = 20;
    let vu_iters: u64 = 16;
    let vs_sum: u64 = vs_iters * (vs_iters + 1) / 2;
    let vu_sum: u64 = vu_iters * (vu_iters + 1) / 2;
    let vs_pattern: u64 = 0x4242_4242_1111_2222;
    let vu_pattern: u64 = 0x1357_2468_ABCD_EF01;

    // Build VS guest code (executes at V=1, priv=1, then sret into VU-mode).
    let mut vs_code = vec![
        fmv_d_x(1, 0),
        fmv_d_x(2, 0),
        fadd_d(3, 1, 2), // dirties both mstatus.FS and vsstatus.FS
        addi(13, 0, 0),
        addi(14, 0, vs_iters as i32),
        addi(15, 0, 0),
    ];
    let vs_loop_pc = GUEST_VS_GPA + (vs_code.len() as u64) * 4;
    vs_code.push(addi(13, 13, 1));
    vs_code.push(add(15, 15, 13));
    vs_code.push(sd(11, 10, 0));
    vs_code.push(ld(12, 10, 0));
    vs_code.push(sd(15, 10, 8));
    vs_code.push(bne(13, 14, -20));
    // Disarm vstimecmp (writes vstimecmp = u64::MAX via S-mode stimecmp alias in VS)
    // before entering VU-mode so delegated VSTIP does not preempt VU.
    vs_code.push(addi(5, 0, -1));
    vs_code.push(csrw(supervisor::STIMECMP, 5));
    push_li64(&mut vs_code, 5, GUEST_VU_GPA);
    vs_code.push(csrw(supervisor::SEPC, 5)); // writes vsepc in VS-mode
    vs_code.push(sret());
    for (i, w) in vs_code.iter().enumerate() {
        put_word(&mut image, GUEST_CODE_HPA + (i as u64) * 4, *w);
    }

    // Build VU guest code (executes at V=1, priv=0, then ecall -> M-mode trap handler).
    let mut vu_code = vec![addi(16, 0, 0), addi(21, 0, vu_iters as i32), addi(17, 0, 0)];
    let vu_loop_pc = GUEST_VU_GPA + (vu_code.len() as u64) * 4;
    vu_code.push(addi(16, 16, 1));
    vu_code.push(add(17, 17, 16));
    vu_code.push(sd(20, 19, 0));
    vu_code.push(ld(18, 19, 0));
    vu_code.push(sd(17, 19, 8));
    vu_code.push(bne(16, 21, -20));
    let expected_ecall_pc = GUEST_VU_GPA + (vu_code.len() as u64) * 4;
    vu_code.push(ecall());
    for (i, w) in vu_code.iter().enumerate() {
        put_word(&mut image, GUEST_CODE_HPA + 0x400 + (i as u64) * 4, *w);
    }

    // M-mode setup -> enter V=1 (VS-mode) with (vsatp=Bare, hgatp=Sv39x4),
    // pointer masking PMM=7 (zero-extended GPA), FP Initial, vstimecmp armed mid-VS-loop.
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
    boot.push(csrw(hypervisor::HENVCFG, 5));
    // Enable Supm pointer masking (PMM=7) for VU-mode via senvcfg.
    push_li64(&mut boot, 5, pmm7);
    boot.push(csrw(supervisor::SENVCFG, 5));
    // Permit Sstc stimecmp access in VS-mode (mcounteren.TM and hcounteren.TM).
    boot.push(addi(5, 0, 1 << 1));
    boot.push(csrw(machine::MCOUNTEREN, 5));
    boot.push(csrw(hypervisor::HCOUNTEREN, 5));
    let hgatp = (HGATP_MODE_SV39X4 << 60) | (1u64 << 44) | (G_ROOT_PA >> 12);
    push_li64(&mut boot, 5, hgatp);
    boot.push(csrw(hypervisor::HGATP, 5));
    boot.push(csrw(virtualization::VSATP, 0));
    // vsstatus: FS=Initial, SPP=0 (U-mode), SPIE=0 (keep vsstatus.SIE=0 in VU).
    push_li64(&mut boot, 5, mstatus::FS_INITIAL);
    boot.push(csrw(virtualization::VSSTATUS, 5));
    // Reserve one 64-bit placeholder slot for vstimecmp so we can place it deterministically
    // inside the VS loop (right after mret).
    let vstimecmp_patch_start = boot.len();
    push_li64(&mut boot, 5, 0x1FF);
    let vstimecmp_patch_len = boot.len() - vstimecmp_patch_start;
    boot.push(csrw(virtualization::VSTIMECMP, 5));
    boot.push(addi(5, 0, 1 << 6));
    boot.push(csrw(hypervisor::HIDELEG, 5));
    boot.push(csrw(machine::MIE, 5));
    // mstatus: MPP=S (1), MPV=1, FS=Initial
    let ms = (1u64 << mstatus::MPP_SHIFT) | mstatus::MPV | mstatus::FS_INITIAL;
    push_li64(&mut boot, 5, ms);
    boot.push(csrw(machine::MSTATUS, 5));
    push_li64(&mut boot, 5, GUEST_VS_GPA);
    boot.push(csrw(machine::MEPC, 5));
    // Guest pointers tagged in bits [63:57] (must zero-extend under vsatp=Bare + Sv39x4).
    push_li64(&mut boot, 10, 0xFE00_0000_0000_0000u64 | GUEST_VS_DATA_GPA);
    push_li64(&mut boot, 11, vs_pattern);
    push_li64(&mut boot, 19, 0xFE00_0000_0000_0000u64 | GUEST_VU_DATA_GPA);
    push_li64(&mut boot, 20, vu_pattern);
    boot.push(mret());
    let mut patched_vstimecmp = Vec::new();
    push_li64(&mut patched_vstimecmp, 5, (boot.len() as u64) + 30);
    assert!(patched_vstimecmp.len() <= vstimecmp_patch_len);
    patched_vstimecmp.resize(vstimecmp_patch_len, addi(0, 0, 0));
    boot[vstimecmp_patch_start..vstimecmp_patch_start + vstimecmp_patch_len]
        .copy_from_slice(&patched_vstimecmp);
    for (i, w) in boot.iter().enumerate() {
        put_word(&mut image, RAM_BASE + (i as u64) * 4, *w);
    }

    // Install Sv39x4 G-stage 2 MiB superpage mapping GPA 0x0020_0000 -> HPA RAM_BASE + 0x0020_0000.
    let rwxu = flags::R | flags::W | flags::X | flags::U | flags::A | flags::D | flags::V;
    put_u64(
        &mut image,
        G_ROOT_PA + ((GUEST_VS_GPA >> 30) * 8),
        ((G_L1_PA >> 12) << 10) | flags::V,
    );
    put_u64(
        &mut image,
        G_L1_PA + (((GUEST_VS_GPA >> 21) & 0x1FF) * 8),
        ((GUEST_CODE_HPA >> 12) << 10) | rwxu,
    );

    // Fail-closed M-mode trap handler verifying mcause, mepc, mstatus.{MPV,MPP,FS,SD},
    // vsstatus.{FS,SD}, VS & VU loop counts, checksums, tagged loads, and RAM words.
    let mut trap = Vec::new();
    let mut checks = Vec::new();
    let trap_mepc_read_pc = TRAP_PA + (trap.len() as u64) * 4;
    trap.push(csrr(27, machine::MEPC));
    // mcause == 8 (Environment call from VU-mode)
    trap.push(csrr(29, machine::MCAUSE));
    push_fail_if_ne(&mut trap, 29, 8, 3);
    checks.push(FailCheck {
        branch_idx: trap.len() - 1,
        fail_code: 3,
    });
    // mepc == expected_ecall_pc
    push_fail_if_ne(&mut trap, 27, expected_ecall_pc, 5);
    checks.push(FailCheck {
        branch_idx: trap.len() - 1,
        fail_code: 5,
    });
    // mstatus.{MPV,MPP} == (1, U=0)
    trap.push(csrr(29, machine::MSTATUS));
    push_li64(&mut trap, 28, mstatus::MPV | mstatus::MPP);
    trap.push(and(26, 29, 28));
    push_fail_if_ne(&mut trap, 26, mstatus::MPV, 7);
    checks.push(FailCheck {
        branch_idx: trap.len() - 1,
        fail_code: 7,
    });
    // mstatus.FS == Dirty and mstatus.SD == 1
    push_li64(&mut trap, 28, mstatus::FS | mstatus::SD);
    trap.push(and(26, 29, 28));
    push_fail_if_ne(&mut trap, 26, mstatus::FS_DIRTY | mstatus::SD, 9);
    checks.push(FailCheck {
        branch_idx: trap.len() - 1,
        fail_code: 9,
    });
    // vsstatus.FS == Dirty and vsstatus.SD == 1
    trap.push(csrr(29, virtualization::VSSTATUS));
    trap.push(and(26, 29, 28));
    push_fail_if_ne(&mut trap, 26, mstatus::FS_DIRTY | mstatus::SD, 11);
    checks.push(FailCheck {
        branch_idx: trap.len() - 1,
        fail_code: 11,
    });
    // VS count, checksum, tagged load
    for (reg, expect, code) in [
        (13, vs_iters, 13),
        (15, vs_sum, 15),
        (12, vs_pattern, 17),
        (16, vu_iters, 19),
        (17, vu_sum, 21),
        (18, vu_pattern, 23),
    ] {
        push_fail_if_ne(&mut trap, reg, expect, code as u64);
        checks.push(FailCheck {
            branch_idx: trap.len() - 1,
            fail_code: code,
        });
    }
    // Verify RAM contents directly from M-mode HPA.
    for (addr, expect, code) in [
        (GUEST_VS_DATA_HPA, vs_pattern, 25),
        (GUEST_VS_DATA_HPA + 8, vs_sum, 27),
        (GUEST_VU_DATA_HPA, vu_pattern, 29),
        (GUEST_VU_DATA_HPA + 8, vu_sum, 31),
    ] {
        push_li64(&mut trap, 29, addr);
        trap.push(ld(29, 29, 0));
        push_fail_if_ne(&mut trap, 29, expect, code as u64);
        checks.push(FailCheck {
            branch_idx: trap.len() - 1,
            fail_code: code,
        });
    }
    emit_fail_epilogue(&mut trap, checks);
    for (i, w) in trap.iter().enumerate() {
        put_word(&mut image, TRAP_PA + (i as u64) * 4, *w);
    }

    let (stats, log_text, _fast_stdout, fast_cycles, slow_cycles) =
        run_fast_and_ss("m6c_v1_vs_vu_guest", &image);
    assert_eq!(
        fast_cycles, slow_cycles,
        "cycle count diverged: fast={fast_cycles} slow={slow_cycles}"
    );

    let v1_fast = stats["execution"]["fast_retired_instructions_v1"]
        .as_u64()
        .unwrap();
    let virt_rejects = stats["admission_reject_reasons"]["virtualized"]
        .as_u64()
        .unwrap();
    let tlb_hits = stats["tlb"]["software_tlb_hits"].as_u64().unwrap();
    let vstimecmp_caps = stats["timer_caps"]["vstimecmp"].as_u64().unwrap();
    assert!(
        v1_fast >= 150,
        "expected V=1 fast retirements >= 150 across VS+VU loops, got {v1_fast}"
    );
    assert_eq!(virt_rejects, 0, "expected 0 Virtualized rejections");
    assert!(tlb_hits > 0, "expected nonzero software_tlb_hits");
    assert!(vstimecmp_caps > 0, "expected vstimecmp timer cap to fire");

    let records: Vec<CommitRecord<'_>> = log_text.lines().map(parse_commit_line).collect();
    assert_eq!(
        stats["total_retired_instructions"].as_u64(),
        Some(records.len() as u64),
        "fast-path retired instructions must equal --log-commits count"
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| r.priv_level == 1 && r.pc == GUEST_VS_GPA)
            .count(),
        1,
        "expected VS-mode (priv=1) entry PC retired exactly once"
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| r.priv_level == 1 && r.pc == vs_loop_pc)
            .count(),
        vs_iters as usize,
        "expected VS-mode (priv=1) loop PC retired {vs_iters} times"
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| r.priv_level == 0 && r.pc == GUEST_VU_GPA)
            .count(),
        1,
        "expected VU-mode (priv=0) entry PC retired exactly once"
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| r.priv_level == 0 && r.pc == vu_loop_pc)
            .count(),
        vu_iters as usize,
        "expected VU-mode (priv=0) loop PC retired {vu_iters} times"
    );
    assert!(
        !records.iter().any(|r| r.pc == expected_ecall_pc),
        "trapping VU-mode ecall at {expected_ecall_pc:#018x} must not appear as retired"
    );
    let expected_mepc_hex = format!("0x{expected_ecall_pc:016x}");
    let mepc_recs: Vec<&CommitRecord<'_>> = records
        .iter()
        .filter(|r| r.priv_level == 3 && r.pc == trap_mepc_read_pc)
        .collect();
    assert_eq!(
        mepc_recs.len(),
        1,
        "expected M-mode mepc read at {trap_mepc_read_pc:#018x} exactly once"
    );
    let mepc_tokens: Vec<&str> = mepc_recs[0].tail.split_whitespace().collect();
    assert!(
        mepc_tokens
            .windows(2)
            .any(|w| w[0] == "x27" && w[1] == expected_mepc_hex),
        "M-mode csrr x27, mepc did not report {expected_mepc_hex}: '{}'",
        mepc_recs[0].tail
    );
}

#[test]
fn public_elf_v1_bare_sv57x4_high_gpa_pointer_mask() {
    // Discriminating test: GPA has bit 56 SET (0x0100_0000_8000_1000).
    // With PMLEN=7 and vsatp=Bare, tagged pointer 0xFF00_0000_8000_1000 MUST zero-extend
    // to 0x0100_0000_8000_1000 (sign-extension would leave bits [63:57]=0x7F and fault!).
    let mut image = vec![0u8; 0x0021_0000];
    let high_gpa_base: u64 = 0x0100_0000_8000_0000;
    let high_data_gpa: u64 = 0x0100_0000_8000_1000;
    let tagged_ptr: u64 = 0xFE00_0000_0000_0000 | high_data_gpa; // 0xFF00_0000_8000_1000
    assert_ne!((high_data_gpa >> 56) & 1, 0, "bit 56 must be set");
    let pattern: u64 = 0xD15C_B175_6A77_5744;
    let iters: u64 = 16;

    // 5-level Sv57x4 G-stage page tables mapping high_gpa_base (2 MiB leaf) -> GUEST_CODE_HPA.
    let g_l4 = G_ROOT_PA; // 16 KiB aligned
    let g_l3 = G_ROOT_PA + 0x4000;
    let g_l2 = G_ROOT_PA + 0x5000;
    let g_l1 = G_ROOT_PA + 0x6000;
    let rwxu = flags::R | flags::W | flags::X | flags::U | flags::A | flags::D | flags::V;
    put_u64(
        &mut image,
        g_l4 + (((high_gpa_base >> 48) & 0x7FF) * 8),
        ((g_l3 >> 12) << 10) | flags::V,
    );
    put_u64(
        &mut image,
        g_l3 + (((high_gpa_base >> 39) & 0x1FF) * 8),
        ((g_l2 >> 12) << 10) | flags::V,
    );
    put_u64(
        &mut image,
        g_l2 + (((high_gpa_base >> 30) & 0x1FF) * 8),
        ((g_l1 >> 12) << 10) | flags::V,
    );
    put_u64(
        &mut image,
        g_l1 + (((high_gpa_base >> 21) & 0x1FF) * 8),
        ((GUEST_CODE_HPA >> 12) << 10) | rwxu,
    );

    let mut guest = vec![addi(13, 0, 0), addi(14, 0, iters as i32)];
    let loop_pc = high_gpa_base + (guest.len() as u64) * 4;
    guest.push(sd(11, 10, 0));
    guest.push(ld(12, 10, 0));
    guest.push(addi(13, 13, 1));
    guest.push(bne(13, 14, -12));
    let expected_ecall_pc = high_gpa_base + (guest.len() as u64) * 4;
    guest.push(ecall());
    for (i, w) in guest.iter().enumerate() {
        put_word(&mut image, GUEST_CODE_HPA + (i as u64) * 4, *w);
    }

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
    boot.push(csrw(hypervisor::HENVCFG, 5));
    // Enable Supm pointer masking (PMM=7) for VU-mode via senvcfg.
    push_li64(&mut boot, 5, pmm7);
    boot.push(csrw(supervisor::SENVCFG, 5));
    // Permit Sstc stimecmp access in VS-mode (mcounteren.TM and hcounteren.TM).
    boot.push(addi(5, 0, 1 << 1));
    boot.push(csrw(machine::MCOUNTEREN, 5));
    boot.push(csrw(hypervisor::HCOUNTEREN, 5));
    let hgatp = (HGATP_MODE_SV57X4 << 60) | (2u64 << 44) | (g_l4 >> 12);
    push_li64(&mut boot, 5, hgatp);
    boot.push(csrw(hypervisor::HGATP, 5));
    boot.push(csrw(virtualization::VSATP, 0));
    let ms = (1u64 << mstatus::MPP_SHIFT) | mstatus::MPV;
    push_li64(&mut boot, 5, ms);
    boot.push(csrw(machine::MSTATUS, 5));
    push_li64(&mut boot, 5, high_gpa_base);
    boot.push(csrw(machine::MEPC, 5));
    push_li64(&mut boot, 10, tagged_ptr);
    push_li64(&mut boot, 11, pattern);
    boot.push(mret());
    for (i, w) in boot.iter().enumerate() {
        put_word(&mut image, RAM_BASE + (i as u64) * 4, *w);
    }

    let mut trap = Vec::new();
    let mut checks = Vec::new();
    let trap_mepc_read_pc = TRAP_PA + (trap.len() as u64) * 4;
    trap.push(csrr(27, machine::MEPC));
    // mcause == 10 (Environment call from VS-mode)
    trap.push(csrr(29, machine::MCAUSE));
    push_fail_if_ne(&mut trap, 29, 10, 3);
    checks.push(FailCheck {
        branch_idx: trap.len() - 1,
        fail_code: 3,
    });
    push_fail_if_ne(&mut trap, 27, expected_ecall_pc, 5);
    checks.push(FailCheck {
        branch_idx: trap.len() - 1,
        fail_code: 5,
    });
    for (reg, expect, code) in [(13, iters, 7), (12, pattern, 9)] {
        push_fail_if_ne(&mut trap, reg, expect, code as u64);
        checks.push(FailCheck {
            branch_idx: trap.len() - 1,
            fail_code: code,
        });
    }
    push_li64(&mut trap, 29, GUEST_VS_DATA_HPA);
    trap.push(ld(29, 29, 0));
    push_fail_if_ne(&mut trap, 29, pattern, 11);
    checks.push(FailCheck {
        branch_idx: trap.len() - 1,
        fail_code: 11,
    });
    emit_fail_epilogue(&mut trap, checks);
    for (i, w) in trap.iter().enumerate() {
        put_word(&mut image, TRAP_PA + (i as u64) * 4, *w);
    }

    let (stats, log_text, _fast_stdout, fast_cycles, slow_cycles) =
        run_fast_and_ss("m6c_v1_sv57x4_pmm", &image);
    assert_eq!(fast_cycles, slow_cycles);
    let v1_fast = stats["execution"]["fast_retired_instructions_v1"]
        .as_u64()
        .unwrap();
    assert!(
        v1_fast >= 50,
        "expected V=1 fast retirements >= 50 for Sv57x4 PMM test, got {v1_fast}"
    );
    assert_eq!(
        stats["admission_reject_reasons"]["virtualized"].as_u64(),
        Some(0)
    );
    assert!(stats["tlb"]["software_tlb_hits"].as_u64().unwrap() > 0);

    let records: Vec<CommitRecord<'_>> = log_text.lines().map(parse_commit_line).collect();
    assert_eq!(
        stats["total_retired_instructions"].as_u64(),
        Some(records.len() as u64)
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| r.priv_level == 1 && r.pc == loop_pc)
            .count(),
        iters as usize
    );
    assert!(!records.iter().any(|r| r.pc == expected_ecall_pc));
    let expected_mepc_hex = format!("0x{expected_ecall_pc:016x}");
    let mepc_recs: Vec<&CommitRecord<'_>> = records
        .iter()
        .filter(|r| r.priv_level == 3 && r.pc == trap_mepc_read_pc)
        .collect();
    assert_eq!(mepc_recs.len(), 1);
    let mepc_tokens: Vec<&str> = mepc_recs[0].tail.split_whitespace().collect();
    assert!(mepc_tokens
        .windows(2)
        .any(|w| w[0] == "x27" && w[1] == expected_mepc_hex));
}
