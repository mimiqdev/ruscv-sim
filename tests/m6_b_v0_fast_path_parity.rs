//! Milestone 6-B public ELF CLI parity tests (`--isa rva23s64`).
//!
//! Runs the actual `ruscv-sim` binary with `--isa rva23s64 --fast-path-stats`
//! vs `--log-commits` (single-step reference) on minimal RV64 ELFs verifying:
//! 1. `mcountinhibit.CY|IR` admitted fast batching across M/S/U loops with
//!    separate `U=0` S-mode and `U=1` U-mode 2 MiB superpages, fail-closed
//!    trap handler, RAM & register checksum verification, zero
//!    `hpm_mcountinhibit_cy_ir` rejections, zero `superpage_4k_span_clips`,
//!    nonzero software TLB admissions/hits and fetch/store mini-TLB misses,
//!    and exact cycle / retired-instruction / PC parity against `--log-commits`.
//! 2. Active `EVENT_FENCE` HPM counter falls back to single-step
//!    (`hpm_active_event_fence > 0`) and matches `--log-commits` identically.

mod common;

use common::elf64::{self, Segment};
use common::rv64::{
    addi, beq, bne, csrr, csrw, ecall, fence, jal, ld, mret, ori, push_li64, sd, sfence_vma, slli,
    sret,
};
use ruscv_sim::csr::{machine, mhpmevent, supervisor, SATP_MODE_SV39};
use ruscv_sim::mmu::pte::flags;
use std::process::Command;
use tempfile::tempdir;

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: u64 = 4 * 1024 * 1024;
const U_BASE: u64 = RAM_BASE + 0x0020_0000;
const TOHOST_PA: u64 = RAM_BASE + 0x001F_F000;
const ALLOW_ALL_NAPOT: u64 = (1u64 << 54) - 1;

/// Emit a fail-closed check in the M-mode trap handler (assumes `x28 = TOHOST_PA`).
/// Uses `x26` and `x29` as scratch; if `reg != expected`, writes `fail_code` to
/// `tohost` and spins forever.
fn emit_assert_reg_eq(code: &mut Vec<u32>, reg: u32, expected: u64, fail_code: u64) {
    assert_ne!(fail_code, 1, "fail_code must not collide with PASS (1)");
    assert_eq!(
        fail_code & 1,
        1,
        "fail_code must be odd to signal HTIF exit"
    );
    push_li64(code, 26, expected);
    let mut fail_stub = Vec::new();
    push_li64(&mut fail_stub, 29, fail_code);
    fail_stub.push(sd(29, 28, 0));
    fail_stub.push(jal(0, 0));
    let skip_bytes = ((fail_stub.len() + 1) * 4) as i32;
    code.push(beq(reg, 26, skip_bytes));
    code.extend(fail_stub);
}

fn emit_assert_mem_eq(code: &mut Vec<u32>, pa: u64, expected: u64, fail_code: u64) {
    push_li64(code, 27, pa);
    code.push(ld(27, 27, 0));
    emit_assert_reg_eq(code, 27, expected, fail_code);
}

fn build_elf(code: &[u32]) -> Vec<u8> {
    elf64::build_code(RAM_BASE, code, RAM_SIZE)
}

fn build_elf_two_segments(seg0: &[u32], seg1: &[u32]) -> Vec<u8> {
    let b0 = elf64::words_to_bytes(seg0);
    let b1 = elf64::words_to_bytes(seg1);
    assert!(b0.len() <= 0x1000, "seg0 exceeds 4 KiB window");
    elf64::build(
        RAM_BASE,
        &[
            Segment {
                vaddr: RAM_BASE,
                data: &b0,
                mem_size: 0x0020_0000,
            },
            Segment {
                vaddr: U_BASE,
                data: &b1,
                mem_size: 0x0020_0000,
            },
        ],
    )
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

#[test]
fn m6b_public_elf_inhibit_and_event_fence_parity() {
    let trap_off = 0x400u64;
    let s_off = 0x800u64;
    let root = RAM_BASE + 0x2000;
    let l1 = RAM_BASE + 0x3000;
    let s_data1 = RAM_BASE + 0x5000;
    let s_data2 = RAM_BASE + 0x6000;
    let u_data1 = U_BASE + 0x5000;
    let u_data2 = U_BASE + 0x6000;

    let m_iters = 10u64;
    let s_iters = 20u64;
    let u_iters = 20u64;
    let expected_x7 = m_iters;
    let expected_x13 = s_iters * 3;
    let expected_x8 = u_iters * 2;

    // Build U-mode segment first so we know exact `ecall_pc` for the fail-closed handler.
    let mut u_code: Vec<u32> = Vec::new();
    push_li64(&mut u_code, 11, u_data1);
    push_li64(&mut u_code, 12, u_data2);
    u_code.push(addi(8, 0, 0));
    u_code.push(addi(6, 0, u_iters as i32));
    let u_loop_pc = U_BASE + (u_code.len() as u64) * 4;
    u_code.push(addi(8, 8, 2));
    u_code.push(sd(8, 11, 0));
    u_code.push(sd(8, 12, 0));
    u_code.push(addi(6, 6, -1));
    u_code.push(bne(6, 0, -16));
    let expected_ecall_pc = U_BASE + (u_code.len() as u64) * 4;
    u_code.push(ecall());

    // Build M-mode setup + fail-closed trap handler + S-mode segment.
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
    code.push(addi(7, 0, 0));
    code.push(addi(6, 0, m_iters as i32));
    code.push(addi(7, 7, 1));
    code.push(addi(6, 6, -1));
    code.push(bne(6, 0, -8));

    // Build Sv39 page tables:
    //   L2[2] -> non-leaf L1 at RAM_BASE + 0x3000
    //   L1[0] -> 2 MiB leaf [RAM_BASE, RAM_BASE + 2 MiB) with U=0 (M/S code + S data)
    //   L1[1] -> 2 MiB leaf [U_BASE, U_BASE + 2 MiB) with U=1 (U code + U data)
    push_li64(&mut code, 10, root);
    push_li64(&mut code, 5, ((l1 >> 12) << 10) | flags::V);
    code.push(sd(5, 10, 2 * 8));
    push_li64(&mut code, 10, l1);
    push_li64(
        &mut code,
        5,
        ((RAM_BASE >> 12) << 10) | flags::V | flags::R | flags::W | flags::X | flags::A | flags::D,
    );
    code.push(sd(5, 10, 0));
    push_li64(
        &mut code,
        5,
        ((U_BASE >> 12) << 10)
            | flags::V
            | flags::R
            | flags::W
            | flags::X
            | flags::U
            | flags::A
            | flags::D,
    );
    code.push(sd(5, 10, 8));

    push_li64(&mut code, 5, (SATP_MODE_SV39 << 60) | (root >> 12));
    code.push(csrw(supervisor::SATP, 5));
    code.push(sfence_vma());
    push_li64(&mut code, 5, 1u64 << 11); // MPP = S
    code.push(csrw(machine::MSTATUS, 5));
    push_li64(&mut code, 5, RAM_BASE + s_off);
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());

    assert!(code.len() * 4 <= trap_off as usize);
    code.resize(trap_off as usize / 4, addi(0, 0, 0));
    // Fail-closed M-mode trap handler:
    // Verify mcause == 8 (U-mode ecall), mepc == expected_ecall_pc,
    // and both S-mode and U-mode loop registers + RAM checksums match.
    push_li64(&mut code, 28, TOHOST_PA);
    code.push(csrr(27, machine::MCAUSE));
    code.push(addi(26, 0, 8));
    code.push(beq(27, 26, 20));
    code.push(slli(29, 27, 2));
    code.push(ori(29, 29, 3));
    code.push(sd(29, 28, 0));
    code.push(jal(0, 0));
    let trap_mepc_read_pc = RAM_BASE + (code.len() as u64) * 4;
    code.push(csrr(27, machine::MEPC));
    emit_assert_reg_eq(&mut code, 27, expected_ecall_pc, 0x05);
    emit_assert_reg_eq(&mut code, 7, expected_x7, 0x07);
    emit_assert_reg_eq(&mut code, 13, expected_x13, 0x09);
    emit_assert_reg_eq(&mut code, 8, expected_x8, 0x0B);
    emit_assert_mem_eq(&mut code, s_data1, expected_x13, 0x0D);
    emit_assert_mem_eq(&mut code, s_data2, expected_x13, 0x0F);
    emit_assert_mem_eq(&mut code, u_data1, expected_x8, 0x11);
    emit_assert_mem_eq(&mut code, u_data2, expected_x8, 0x13);
    code.push(addi(29, 0, 1));
    code.push(sd(29, 28, 0));
    code.push(jal(0, 0));

    assert!(
        code.len() * 4 <= s_off as usize,
        "trap handler overflowed into s_off: {} > {}",
        code.len() * 4,
        s_off
    );
    code.resize(s_off as usize / 4, addi(0, 0, 0));
    // S-mode loop + stores across 2 pages inside U=0 2 MiB leaf.
    push_li64(&mut code, 11, s_data1);
    push_li64(&mut code, 12, s_data2);
    code.push(addi(13, 0, 0));
    code.push(addi(6, 0, s_iters as i32));
    let s_loop_pc = RAM_BASE + (code.len() as u64) * 4;
    code.push(addi(13, 13, 3));
    code.push(sd(13, 11, 0));
    code.push(sd(13, 12, 0));
    code.push(addi(6, 6, -1));
    code.push(bne(6, 0, -16));
    code.push(csrw(supervisor::SSTATUS, 0)); // SPP = U
    push_li64(&mut code, 5, U_BASE);
    code.push(csrw(supervisor::SEPC, 5));
    code.push(sret());

    let dir = tempdir().unwrap();
    let elf_path = dir.path().join("m6b_pos.elf");
    let stats_path = dir.path().join("m6b_pos_stats.json");
    let log_path = dir.path().join("m6b_pos.log");
    std::fs::write(&elf_path, build_elf_two_segments(&code, &u_code)).unwrap();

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
        "fast run failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&fast_out.stdout),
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
        "slow run failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&slow_out.stdout),
        String::from_utf8_lossy(&slow_out.stderr)
    );

    let fast_stdout = String::from_utf8_lossy(&fast_out.stdout);
    let slow_stdout = String::from_utf8_lossy(&slow_out.stdout);
    let fast_cycles = parse_summary_u64(&fast_stdout, "Cycles:");
    let slow_cycles = parse_summary_u64(&slow_stdout, "Cycles:");
    assert_eq!(
        fast_cycles, slow_cycles,
        "fast-path cycle count must match --log-commits"
    );

    let stats: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&stats_path).unwrap()).unwrap();
    assert_eq!(
        stats["admission_reject_reasons"]["hpm_mcountinhibit_cy_ir"].as_u64(),
        Some(0)
    );
    assert!(
        stats["tlb"]["software_tlb_admissions"].as_u64().unwrap() > 0,
        "expected S/U software TLB admissions > 0: {}",
        stats["tlb"]
    );
    assert!(
        stats["tlb"]["software_tlb_hits"].as_u64().unwrap() > 0,
        "expected S/U software TLB hits > 0: {}",
        stats["tlb"]
    );
    assert!(
        stats["tlb"]["mini_tlb_misses_fetch"].as_u64().unwrap() > 0,
        "expected S/U fetch mini-TLB misses > 0: {}",
        stats["tlb"]
    );
    assert!(
        stats["tlb"]["mini_tlb_misses_store"].as_u64().unwrap() > 0,
        "expected S/U store mini-TLB misses > 0: {}",
        stats["tlb"]
    );
    assert!(
        stats["execution"]["fast_retired_instructions_v0"]
            .as_u64()
            .unwrap()
            >= 200,
        "expected fast retirements across M/S/U ELF well above M-mode setup: {}",
        stats["execution"]
    );
    assert_eq!(stats["pmp"]["superpage_4k_span_clips"].as_u64(), Some(0));

    let log_text = std::fs::read_to_string(&log_path).unwrap();
    let records: Vec<CommitRecord<'_>> = log_text.lines().map(parse_commit_line).collect();
    assert_eq!(
        stats["total_retired_instructions"].as_u64(),
        Some(records.len() as u64),
        "fast-path host-retired instructions must equal --log-commits count"
    );
    let s_entry_pc = RAM_BASE + s_off;
    assert_eq!(
        records
            .iter()
            .filter(|r| r.priv_level == 1 && r.pc == s_entry_pc)
            .count(),
        1,
        "expected S-mode (priv=1) to retire entry PC {s_entry_pc:#018x} exactly once"
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| r.priv_level == 1 && r.pc == s_loop_pc)
            .count(),
        s_iters as usize,
        "expected S-mode (priv=1) to retire loop PC {s_loop_pc:#018x} {s_iters} times"
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| r.priv_level == 0 && r.pc == U_BASE)
            .count(),
        1,
        "expected U-mode (priv=0) to retire entry PC {U_BASE:#018x} exactly once"
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| r.priv_level == 0 && r.pc == u_loop_pc)
            .count(),
        u_iters as usize,
        "expected U-mode (priv=0) to retire loop PC {u_loop_pc:#018x} {u_iters} times"
    );
    assert!(
        !records.iter().any(|r| r.pc == expected_ecall_pc),
        "trapping U-mode ecall at {expected_ecall_pc:#018x} must not appear as a retired instruction"
    );
    // Trap metadata verification (not a retired ecall): M-mode handler reads mepc == expected_ecall_pc.
    let expected_mepc_hex = format!("0x{expected_ecall_pc:016x}");
    let mepc_read_records: Vec<&CommitRecord<'_>> = records
        .iter()
        .filter(|r| r.priv_level == 3 && r.pc == trap_mepc_read_pc)
        .collect();
    assert_eq!(
        mepc_read_records.len(),
        1,
        "expected M-mode (priv=3) trap handler mepc read at {trap_mepc_read_pc:#018x} exactly once"
    );
    let mepc_tokens: Vec<&str> = mepc_read_records[0].tail.split_whitespace().collect();
    assert!(
        mepc_tokens
            .windows(2)
            .any(|w| w[0] == "x27" && w[1] == expected_mepc_hex),
        "trap metadata verification failed: M-mode csrr x27, mepc at {trap_mepc_read_pc:#018x} did not report {expected_mepc_hex}: '{}'",
        mepc_read_records[0].tail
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
    let neg_log_path = dir.path().join("m6b_neg.log");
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
    let neg_slow_out = Command::new(bin)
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
        .arg(&neg_log_path)
        .arg(&neg_elf)
        .output()
        .unwrap();
    assert!(
        neg_slow_out.status.success(),
        "neg slow run failed: {}",
        String::from_utf8_lossy(&neg_slow_out.stderr)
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
    let neg_log_lines = std::fs::read_to_string(&neg_log_path)
        .unwrap()
        .lines()
        .count() as u64;
    assert_eq!(
        neg_stats["total_retired_instructions"].as_u64(),
        Some(neg_log_lines),
        "neg ELF retired instructions must equal --log-commits count"
    );
}
