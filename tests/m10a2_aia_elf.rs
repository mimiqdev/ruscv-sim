//! Milestone 10-A2 public ELF-path proofs (ADR-0008 §10).
//!
//! Bare-metal ELFs exercise Hart-side AIA CSRs, IMSIC claim/threshold/delivery,
//! M/S/VS and guest interrupt files, IPIs through doorbells, injection through
//! mvien/hvien/hvictl, fast-batch/single-step parity, and checkpoint/restore.

#![allow(dead_code)]

mod common;

use common::rv64::{
    add, addi, and, csrc, csrr, csrrw, csrs, csrw, lw, mret, nop, or, slli, sret, sw, wfi, Asm,
};
use ruscv_sim::csr::{hstatus, hypervisor, machine, mstatus, supervisor, virtualization, AiaMode};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::load_and_run_image_with_config_and_rx;
use ruscv_sim::machine::{Machine, MachineConfig, PlatformKind};
use std::sync::Arc;
use tempfile::NamedTempFile;

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x2_0000;
const TOHOST: u64 = RAM_BASE + 0x1000;

fn exit_ok(a: &mut Asm) {
    a.exit_with_code(TOHOST, 0);
}

fn exit_code(a: &mut Asm, code: u64) {
    a.exit_with_code(TOHOST, code);
}

fn run_runner_parity(
    image: Arc<LoadImage>,
    config: MachineConfig,
    max_cycles: u64,
) -> ruscv_sim::executor::ExecutionResult {
    let fast = load_and_run_image_with_config_and_rx(
        image.clone(),
        config.clone(),
        Some(max_cycles),
        Some(TOHOST),
        None,
        false,
        None,
        None,
    )
    .expect("fast-batch AIA guest");
    let tmp = NamedTempFile::new().expect("temp commit log");
    let slow = load_and_run_image_with_config_and_rx(
        image,
        config,
        Some(max_cycles),
        Some(TOHOST),
        Some(tmp.path().to_path_buf()),
        false,
        None,
        None,
    )
    .expect("single-step AIA guest");
    assert_eq!(
        fast.exit_code, slow.exit_code,
        "AIA fast/slow exit mismatch"
    );
    assert_eq!(fast.cycles, slow.cycles, "AIA fast/slow cycle mismatch");
    assert_eq!(
        fast.final_pc, slow.final_pc,
        "AIA fast/slow final_pc mismatch"
    );
    assert_eq!(
        fast.timed_out, slow.timed_out,
        "AIA fast/slow timeout mismatch"
    );
    assert_eq!(fast.error, slow.error, "AIA fast/slow error mismatch");
    fast
}

fn raw_image(words: &[u32]) -> Arc<LoadImage> {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).unwrap())
}

fn aia_config(geilen: u8) -> MachineConfig {
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_aia(AiaMode::AplicImsic)
        .with_geilen(geilen)
        .with_hypervisor(true);
    cfg.ram_size_override = Some(RAM_SIZE);
    cfg.tohost_override = Some(TOHOST);
    cfg
}

// Common helper to emit csrw/csrr through select/reg sequences.
fn emit_select_write(a: &mut Asm, sel: u16, reg: u16, value_reg: u32, tmp: u32) {
    a.li(tmp, u64::from(sel));
    a.emit(csrw(machine::MISELECT, tmp));
    let _ = reg;
    a.emit(csrw(machine::MIREG, value_reg));
}

fn emit_expected_cause(a: &mut Asm, rd: u32, code: u32) {
    a.emit(addi(rd, 0, 1));
    a.emit(slli(rd, rd, 63));
    if code != 0 {
        a.emit(addi(rd, rd, code as i32));
    }
}

// ---------------------------------------------------------------------------
// 1. M-level claim, threshold, eidelivery, and self-IPI through the doorbell
// ---------------------------------------------------------------------------

#[test]
fn m_level_imsic_claim_threshold_eidelivery_and_self_ipi_elf() {
    let mut a = Asm::new();
    let check_eq = |a: &mut Asm, reg: u32, expected: u64, label: &str| {
        a.li(20, expected);
        a.bne(reg, 20, label);
    };
    // Enable identity 7 in M eie0.
    a.li(10, 0xC0);
    a.emit(csrw(machine::MISELECT, 10));
    a.li(11, 1 << 7);
    a.emit(csrw(machine::MIREG, 11));
    // eidelivery=1.
    a.li(10, 0x70);
    a.emit(csrw(machine::MISELECT, 10));
    a.li(11, 1);
    a.emit(csrw(machine::MIREG, 11));
    // Self-IPI identity 7 via M doorbell.
    a.li(10, 0x2400_0000);
    a.li(11, 7);
    a.emit(sw(11, 10, 0));
    // Next instruction sees pending identity 7.
    a.emit(csrr(12, machine::MTOPEI));
    check_eq(&mut a, 12, (7 << 16) | 7, "fail_top_topei");
    // MEIP is asserted in mip.
    a.emit(csrr(13, machine::MIP));
    a.li(20, 1 << 11);
    a.emit(and(13, 13, 20));
    check_eq(&mut a, 13, 1 << 11, "fail_meip");
    // threshold 7 filters identity 7 (identities >= threshold do not contribute).
    a.li(10, 0x72);
    a.emit(csrw(machine::MISELECT, 10));
    a.li(11, 7);
    a.emit(csrw(machine::MIREG, 11));
    a.emit(csrr(12, machine::MTOPEI));
    check_eq(&mut a, 12, 0, "fail_threshold");
    a.emit(csrr(13, machine::MIP));
    a.li(20, 1 << 11);
    a.emit(and(13, 13, 20));
    check_eq(&mut a, 13, 0, "fail_threshold_meip");
    // threshold 0 exposes it again; eidelivery=0 hides only MEIP.
    a.li(11, 0);
    a.emit(csrw(machine::MIREG, 11));
    a.li(10, 0x70);
    a.emit(csrw(machine::MISELECT, 10));
    a.emit(csrw(machine::MIREG, 11));
    a.emit(csrr(12, machine::MTOPEI));
    check_eq(&mut a, 12, (7 << 16) | 7, "fail_eidelivery_top");
    a.emit(csrr(13, machine::MIP));
    a.li(20, 1 << 11);
    a.emit(and(13, 13, 20));
    check_eq(&mut a, 13, 0, "fail_eidelivery_mip");
    // eidelivery=1; claim in one CSR instruction with CSRRW rd, mtopei, x0.
    a.li(11, 1);
    a.emit(csrw(machine::MIREG, 11));
    a.emit(csrrw(14, machine::MTOPEI, 0));
    a.li(20, (7 << 16) | 7);
    a.bne(14, 20, "fail_claim");
    a.emit(csrr(12, machine::MTOPEI));
    a.li(20, 0);
    a.bne(12, 20, "fail_after_claim");
    // Pending {2,5}, threshold 4 -> only identity 2 is visible.
    a.li(10, 0xC0);
    a.emit(csrw(machine::MISELECT, 10));
    a.li(11, (1 << 2) | (1 << 5));
    a.emit(csrw(machine::MIREG, 11));
    a.li(10, 0x80);
    a.emit(csrw(machine::MISELECT, 10));
    a.emit(csrw(machine::MIREG, 11));
    a.li(10, 0x72);
    a.emit(csrw(machine::MISELECT, 10));
    a.li(11, 4);
    a.emit(csrw(machine::MIREG, 11));
    a.emit(csrr(14, machine::MTOPEI));
    a.li(20, (2 << 16) | 2);
    a.bne(14, 20, "fail_multi_top");
    a.emit(csrrw(14, machine::MTOPEI, 0));
    a.emit(csrr(12, machine::MTOPEI));
    a.li(20, 0);
    a.bne(12, 20, "fail_multi_after");
    // Raise threshold to 6: identity 5 appears.
    a.li(10, 0x72);
    a.emit(csrw(machine::MISELECT, 10));
    a.li(11, 6);
    a.emit(csrw(machine::MIREG, 11));
    a.emit(csrr(14, machine::MTOPEI));
    a.li(20, (5 << 16) | 5);
    a.bne(14, 20, "fail_multi_top5");
    // Claim by writing the register (value ignored).
    a.li(11, 0xDEAD_BEEF);
    a.emit(csrw(machine::MTOPEI, 11));
    a.emit(csrr(14, machine::MTOPEI));
    a.li(20, 0);
    a.bne(14, 20, "fail_claim_write");
    exit_ok(&mut a);
    a.label("fail_top_topei");
    a.exit_with_code(TOHOST, 1);
    a.label("fail_meip");
    a.exit_with_code(TOHOST, 2);
    a.label("fail_threshold");
    a.exit_with_code(TOHOST, 3);
    a.label("fail_threshold_meip");
    a.exit_with_code(TOHOST, 4);
    a.label("fail_eidelivery_top");
    a.exit_with_code(TOHOST, 5);
    a.label("fail_eidelivery_mip");
    a.exit_with_code(TOHOST, 6);
    a.label("fail_claim");
    a.exit_with_code(TOHOST, 7);
    a.label("fail_after_claim");
    a.exit_with_code(TOHOST, 8);
    a.label("fail_multi_top");
    a.exit_with_code(TOHOST, 9);
    a.label("fail_multi_after");
    a.exit_with_code(TOHOST, 10);
    a.label("fail_multi_top5");
    a.exit_with_code(TOHOST, 11);
    a.label("fail_claim_write");
    a.exit_with_code(TOHOST, 12);

    let words = a.finish();
    let image = raw_image(&words);
    let config = aia_config(0);
    let result = run_runner_parity(image, config, 1000);
    assert_eq!(result.exit_code, 0, "failure code {:?}", result.exit_code);
    assert!(!result.timed_out);
    assert!(result.error.is_none(), "{:?}", result.error);
}

// ---------------------------------------------------------------------------
// 2. S-level claim, threshold, eidelivery, and trap delivery
// ---------------------------------------------------------------------------

#[test]
fn s_level_imsic_claim_threshold_eidelivery_and_trap_elf() {
    let mut a = Asm::new();
    let check_eq = |a: &mut Asm, reg: u32, expected: u64, label: &str| {
        a.li(20, expected);
        a.bne(reg, 20, label);
    };
    // M setup: delegate SEI to S, enable SEIE, enter S-mode.
    a.li(10, 1 << 9);
    a.emit(csrw(machine::MIDELEG, 10));
    a.emit(csrw(machine::MIE, 10));
    a.la(5, "s_entry");
    a.emit(csrw(machine::MEPC, 5));
    a.li(5, 1 << 11); // MPP = S
    a.emit(csrw(machine::MSTATUS, 5));
    a.emit(mret());

    a.label("s_entry");
    // Configure S file: delivery 1, eie {4,5}, threshold 6, pending {4,5}.
    a.li(10, 0x70);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, 1);
    a.emit(csrw(supervisor::SIREG, 11));
    a.li(10, 0xC0);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, (1 << 4) | (1 << 5));
    a.emit(csrw(supervisor::SIREG, 11));
    a.li(10, 0x72);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, 6);
    a.emit(csrw(supervisor::SIREG, 11));
    a.li(10, 0x80);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, (1 << 4) | (1 << 5));
    a.emit(csrw(supervisor::SIREG, 11));
    // Enable SEIE in sie (alias of mie bit9).
    a.li(11, 1 << 9);
    a.emit(csrw(supervisor::SIE, 11));
    a.emit(csrr(12, supervisor::STOPI));
    check_eq(&mut a, 12, (9 << 16) | 1, "s_fail_stopi");
    a.emit(csrr(13, supervisor::SIP));
    a.li(20, 1 << 9);
    a.emit(and(13, 13, 20));
    check_eq(&mut a, 13, 1 << 9, "s_fail_sip");
    a.emit(csrr(12, supervisor::STOPEI));
    check_eq(&mut a, 12, (4 << 16) | 4, "s_fail_topei");
    // threshold 4 filters identities 4 and 5.
    a.li(10, 0x72);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, 4);
    a.emit(csrw(supervisor::SIREG, 11));
    a.emit(csrr(12, supervisor::STOPEI));
    check_eq(&mut a, 12, 0, "s_fail_threshold_topei");
    a.emit(csrr(12, supervisor::STOPI));
    check_eq(&mut a, 12, 0, "s_fail_threshold_stopi");
    a.emit(csrr(13, supervisor::SIP));
    a.li(20, 1 << 9);
    a.emit(and(13, 13, 20));
    check_eq(&mut a, 13, 0, "s_fail_threshold_sip");
    // threshold 0 exposes identity 4 again.
    a.li(10, 0x72);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, 0);
    a.emit(csrw(supervisor::SIREG, 11));
    a.emit(csrr(12, supervisor::STOPEI));
    check_eq(&mut a, 12, (4 << 16) | 4, "s_fail_threshold0_topei");
    // eidelivery=0 hides SIP:SEIP and stopi but not stopei.
    a.li(10, 0x70);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, 0);
    a.emit(csrw(supervisor::SIREG, 11));
    a.emit(csrr(12, supervisor::STOPEI));
    check_eq(&mut a, 12, (4 << 16) | 4, "s_fail_eidelivery_topei");
    a.emit(csrr(12, supervisor::STOPI));
    check_eq(&mut a, 12, 0, "s_fail_eidelivery_stopi");
    a.emit(csrr(13, supervisor::SIP));
    a.li(20, 1 << 9);
    a.emit(and(13, 13, 20));
    check_eq(&mut a, 13, 0, "s_fail_eidelivery_sip");
    a.li(11, 1);
    a.emit(csrw(supervisor::SIREG, 11));
    // Claim identity 4 in one instruction; identity 5 becomes visible.
    a.emit(csrrw(14, supervisor::STOPEI, 0));
    check_eq(&mut a, 14, (4 << 16) | 4, "s_fail_claim4");
    a.emit(csrr(12, supervisor::STOPEI));
    check_eq(&mut a, 12, (5 << 16) | 5, "s_fail_next5");
    a.emit(csrrw(14, supervisor::STOPEI, 0));
    check_eq(&mut a, 14, (5 << 16) | 5, "s_fail_claim5");
    a.emit(csrr(12, supervisor::STOPEI));
    check_eq(&mut a, 12, 0, "s_fail_after_claim");
    a.emit(csrr(12, supervisor::STOPI));
    check_eq(&mut a, 12, 0, "s_fail_stopi_after_claim");

    // Trap delivery: stage identity 5, install stvec, enable SIE.
    a.li(10, 0x80);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, 1 << 5);
    a.emit(csrw(supervisor::SIREG, 11));
    a.la(5, "s_handler");
    a.emit(csrw(supervisor::STVEC, 5));
    a.li(25, 0);
    a.li(26, 0);
    a.li(11, mstatus::SIE);
    a.emit(csrs(supervisor::SSTATUS, 11));
    a.emit(addi(25, 25, 1)); // traps before retiring; retried after sret
    a.li(20, 1);
    a.bne(25, 20, "s_fail_retry");
    a.bne(26, 20, "s_fail_handler_flag");
    a.li(11, mstatus::SIE);
    a.emit(csrc(supervisor::SSTATUS, 11));
    exit_ok(&mut a);

    // S trap handler: scause must be 9 | (1<<63), claim identity 5.
    a.label("s_handler");
    a.emit(csrr(5, supervisor::SCAUSE));
    emit_expected_cause(&mut a, 6, 9);
    a.bne(5, 6, "s_fail_scause");
    a.emit(csrrw(7, supervisor::STOPEI, 0));
    a.li(8, (5 << 16) | 5);
    a.bne(7, 8, "s_fail_handler_claim");
    a.li(26, 1);
    a.emit(sret());

    a.label("s_fail_stopi");
    a.exit_with_code(TOHOST, 20);
    a.label("s_fail_sip");
    a.exit_with_code(TOHOST, 21);
    a.label("s_fail_topei");
    a.exit_with_code(TOHOST, 22);
    a.label("s_fail_threshold_topei");
    a.exit_with_code(TOHOST, 23);
    a.label("s_fail_threshold_stopi");
    a.exit_with_code(TOHOST, 24);
    a.label("s_fail_threshold_sip");
    a.exit_with_code(TOHOST, 25);
    a.label("s_fail_threshold0_topei");
    a.exit_with_code(TOHOST, 26);
    a.label("s_fail_eidelivery_topei");
    a.exit_with_code(TOHOST, 27);
    a.label("s_fail_eidelivery_stopi");
    a.exit_with_code(TOHOST, 28);
    a.label("s_fail_eidelivery_sip");
    a.exit_with_code(TOHOST, 29);
    a.label("s_fail_claim4");
    a.exit_with_code(TOHOST, 30);
    a.label("s_fail_next5");
    a.exit_with_code(TOHOST, 31);
    a.label("s_fail_claim5");
    a.exit_with_code(TOHOST, 32);
    a.label("s_fail_after_claim");
    a.exit_with_code(TOHOST, 33);
    a.label("s_fail_stopi_after_claim");
    a.exit_with_code(TOHOST, 34);
    a.label("s_fail_retry");
    a.exit_with_code(TOHOST, 35);
    a.label("s_fail_handler_flag");
    a.exit_with_code(TOHOST, 36);
    a.label("s_fail_scause");
    a.exit_with_code(TOHOST, 37);
    a.label("s_fail_handler_claim");
    a.exit_with_code(TOHOST, 38);

    let words = a.finish();
    let image = raw_image(&words);
    let cfg = aia_config(0);
    let result = run_runner_parity(image, cfg, 5000);
    assert_eq!(result.exit_code, 0);
    assert!(!result.timed_out);
    assert!(result.error.is_none(), "{:?}", result.error);
}

// ---------------------------------------------------------------------------
// 3. VS-level claim, threshold, eidelivery, and VS trap delivery
// ---------------------------------------------------------------------------

#[test]
fn vs_level_imsic_claim_threshold_eidelivery_and_trap_elf() {
    let mut a = Asm::new();
    let check_eq = |a: &mut Asm, reg: u32, expected: u64, label: &str| {
        a.li(20, expected);
        a.bne(reg, 20, label);
    };
    // M setup: VGEIN=1, hideleg VSEI (bit 10), enter VS via mret.
    a.li(10, 1 << hstatus::VGEIN_SHIFT);
    a.emit(csrw(hypervisor::HSTATUS, 10));
    a.li(10, 1 << 10);
    a.emit(csrw(hypervisor::HIDELEG, 10));
    a.la(5, "vs_entry");
    a.emit(csrw(machine::MEPC, 5));
    a.li(5, 1 << 11); // MPP = S
    a.li(6, 1 << 39); // MPV
    a.emit(or(5, 5, 6));
    a.emit(csrw(machine::MSTATUS, 5));
    a.emit(mret());

    a.label("vs_entry");
    // VS configures guest file 1 through siselect/sireg (really vs*).
    a.li(10, 0x70);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, 1);
    a.emit(csrw(supervisor::SIREG, 11));
    a.li(10, 0xC0);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, (1 << 3) | (1 << 4));
    a.emit(csrw(supervisor::SIREG, 11));
    a.li(10, 0x72);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, 6);
    a.emit(csrw(supervisor::SIREG, 11));
    a.li(10, 0x80);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, (1 << 3) | (1 << 4));
    a.emit(csrw(supervisor::SIREG, 11));
    // Enable vsie bit 9 (SEIE at VS level).
    a.li(11, 1 << 9);
    a.emit(csrw(supervisor::SIE, 11));
    a.emit(csrr(12, supervisor::STOPEI));
    check_eq(&mut a, 12, (3 << 16) | 3, "vs_fail_topei");
    a.emit(csrr(13, supervisor::SIP));
    a.li(20, 1 << 9);
    a.emit(and(13, 13, 20));
    check_eq(&mut a, 13, 1 << 9, "vs_fail_sip");
    a.emit(csrr(12, supervisor::STOPI));
    check_eq(&mut a, 12, (9 << 16) | 1, "vs_fail_stopi");
    // threshold 3 filters identities 3 and 4 (identities >= threshold do not contribute).
    a.li(10, 0x72);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, 3);
    a.emit(csrw(supervisor::SIREG, 11));
    a.emit(csrr(12, supervisor::STOPEI));
    check_eq(&mut a, 12, 0, "vs_fail_threshold_topei");
    a.emit(csrr(12, supervisor::STOPI));
    check_eq(&mut a, 12, 0, "vs_fail_threshold_stopi");
    // threshold 0 exposes identity 3; eidelivery 0 removes vsip/stopi only.
    a.li(11, 0);
    a.emit(csrw(supervisor::SIREG, 11));
    a.emit(csrr(12, supervisor::STOPEI));
    check_eq(&mut a, 12, (3 << 16) | 3, "vs_fail_threshold0");
    a.li(10, 0x70);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, 0);
    a.emit(csrw(supervisor::SIREG, 11));
    a.emit(csrr(12, supervisor::STOPEI));
    check_eq(&mut a, 12, (3 << 16) | 3, "vs_fail_eidelivery_topei");
    a.emit(csrr(12, supervisor::STOPI));
    check_eq(&mut a, 12, 0, "vs_fail_eidelivery_stopi");
    a.emit(csrr(13, supervisor::SIP));
    a.li(20, 1 << 9);
    a.emit(and(13, 13, 20));
    check_eq(&mut a, 13, 0, "vs_fail_eidelivery_sip");
    a.li(11, 1);
    a.emit(csrw(supervisor::SIREG, 11));
    // Claim identity 3 then 4.
    a.emit(csrrw(14, supervisor::STOPEI, 0));
    check_eq(&mut a, 14, (3 << 16) | 3, "vs_fail_claim3");
    a.emit(csrrw(14, supervisor::STOPEI, 0));
    check_eq(&mut a, 14, (4 << 16) | 4, "vs_fail_claim4");
    a.emit(csrr(12, supervisor::STOPI));
    check_eq(&mut a, 12, 0, "vs_fail_after_claim");

    // Trap delivery in VS mode: stage identity 4, install VS stvec, enable SIE.
    a.li(10, 0x80);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, 1 << 4);
    a.emit(csrw(supervisor::SIREG, 11));
    a.la(5, "vs_handler");
    a.emit(csrw(supervisor::STVEC, 5));
    a.li(25, 0);
    a.li(26, 0);
    a.li(11, mstatus::SIE);
    a.emit(csrs(supervisor::SSTATUS, 11));
    a.emit(addi(25, 25, 1));
    a.li(20, 1);
    a.bne(25, 20, "vs_fail_retry");
    a.bne(26, 20, "vs_fail_handler_flag");
    exit_ok(&mut a);

    a.label("vs_handler");
    a.emit(csrr(5, supervisor::SCAUSE));
    emit_expected_cause(&mut a, 6, 9);
    a.bne(5, 6, "vs_fail_scause");
    a.emit(csrrw(7, supervisor::STOPEI, 0));
    a.li(8, (4 << 16) | 4);
    a.bne(7, 8, "vs_fail_handler_claim");
    a.li(26, 1);
    a.emit(sret());

    a.label("vs_fail_topei");
    a.exit_with_code(TOHOST, 50);
    a.label("vs_fail_sip");
    a.exit_with_code(TOHOST, 51);
    a.label("vs_fail_stopi");
    a.exit_with_code(TOHOST, 52);
    a.label("vs_fail_threshold_topei");
    a.exit_with_code(TOHOST, 53);
    a.label("vs_fail_threshold_stopi");
    a.exit_with_code(TOHOST, 54);
    a.label("vs_fail_threshold0");
    a.exit_with_code(TOHOST, 55);
    a.label("vs_fail_eidelivery_topei");
    a.exit_with_code(TOHOST, 56);
    a.label("vs_fail_eidelivery_stopi");
    a.exit_with_code(TOHOST, 57);
    a.label("vs_fail_eidelivery_sip");
    a.exit_with_code(TOHOST, 58);
    a.label("vs_fail_claim3");
    a.exit_with_code(TOHOST, 59);
    a.label("vs_fail_claim4");
    a.exit_with_code(TOHOST, 60);
    a.label("vs_fail_after_claim");
    a.exit_with_code(TOHOST, 61);
    a.label("vs_fail_retry");
    a.exit_with_code(TOHOST, 62);
    a.label("vs_fail_handler_flag");
    a.exit_with_code(TOHOST, 63);
    a.label("vs_fail_scause");
    a.exit_with_code(TOHOST, 64);
    a.label("vs_fail_handler_claim");
    a.exit_with_code(TOHOST, 65);

    let words = a.finish();
    let image = raw_image(&words);
    let cfg = aia_config(1);
    let result = run_runner_parity(image, cfg, 5000);
    assert_eq!(result.exit_code, 0);
    assert!(!result.timed_out);
    assert!(result.error.is_none(), "{:?}", result.error);
}

// ---------------------------------------------------------------------------
// 3b. Sstc supervisor timer from WFI with AIA (AplicImsic)
// ---------------------------------------------------------------------------

#[test]
fn s_mode_stimecmp_wfi_timer_interrupt_with_aia_elf() {
    let mut a = Asm::new();
    // M setup: enable Sstc STCE and mcounteren.TM, delegate STIP, enter S.
    a.li(10, 1 << 63);
    a.emit(csrw(machine::MENVCFG, 10));
    a.li(10, 1 << 1);
    a.emit(csrw(machine::MCOUNTEREN, 10));
    a.li(10, 1 << 5);
    a.emit(csrw(machine::MIDELEG, 10));
    a.emit(csrw(machine::MIE, 10));
    a.la(5, "s_timer_handler");
    a.emit(csrw(supervisor::STVEC, 5));
    a.la(5, "s_timer_entry");
    a.emit(csrw(machine::MEPC, 5));
    a.li(5, 1 << 11); // MPP = S
    a.emit(csrw(machine::MSTATUS, 5));
    a.emit(mret());

    a.label("s_timer_entry");
    a.li(25, 0);
    a.li(26, 0);
    a.emit(csrr(10, ruscv_sim::csr::unprivileged::TIME));
    a.li(11, 80);
    a.emit(add(10, 10, 11));
    a.emit(csrw(supervisor::STIMECMP, 10));
    a.li(11, mstatus::SIE);
    a.emit(csrs(supervisor::SSTATUS, 11));
    a.emit(wfi());
    a.emit(addi(25, 25, 1));
    a.li(20, 1);
    a.bne(25, 20, "s_timer_fail_wfi");
    a.bne(26, 20, "s_timer_fail_handler");
    exit_ok(&mut a);

    a.label("s_timer_handler");
    a.emit(csrr(5, supervisor::SCAUSE));
    emit_expected_cause(&mut a, 6, 5);
    a.bne(5, 6, "s_timer_fail_scause");
    a.li(26, 1);
    a.li(7, u64::MAX);
    a.emit(csrw(supervisor::STIMECMP, 7));
    a.emit(sret());

    a.label("s_timer_fail_wfi");
    a.exit_with_code(TOHOST, 95);
    a.label("s_timer_fail_handler");
    a.exit_with_code(TOHOST, 96);
    a.label("s_timer_fail_scause");
    a.exit_with_code(TOHOST, 97);

    let words = a.finish();
    let image = raw_image(&words);
    let cfg = aia_config(0);
    let result = run_runner_parity(image, cfg, 20000);
    assert_eq!(result.exit_code, 0);
    assert!(!result.timed_out);
    assert!(result.error.is_none(), "{:?}", result.error);
    assert!(
        result.cycles < 5000,
        "S timer WFI should jump to stimecmp, got {} cycles",
        result.cycles
    );
}

#[test]
fn vs_mode_vstimecmp_wfi_timer_interrupt_with_aia_elf() {
    let mut a = Asm::new();
    // M setup: enable Sstc in both envcfg registers, permit TM in both
    // counteren registers, delegate VSTI to VS, and enter VS at V=1.
    a.li(10, 1 << 63);
    a.emit(csrw(machine::MENVCFG, 10));
    a.emit(csrw(hypervisor::HENVCFG, 10));
    a.li(10, 1 << 1);
    a.emit(csrw(machine::MCOUNTEREN, 10));
    a.emit(csrw(hypervisor::HCOUNTEREN, 10));
    a.li(10, 1 << 6);
    a.emit(csrw(hypervisor::HIDELEG, 10));
    a.emit(csrw(machine::MIE, 10));
    a.la(5, "vs_timer_handler");
    a.emit(csrw(virtualization::VSTVEC, 5));
    a.la(5, "vs_timer_entry");
    a.emit(csrw(machine::MEPC, 5));
    a.li(5, 1 << 11); // MPP = S
    a.li(6, 1 << 39); // MPV
    a.emit(or(5, 5, 6));
    a.emit(csrw(machine::MSTATUS, 5));
    a.emit(mret());

    a.label("vs_timer_entry");
    a.li(25, 0);
    a.li(26, 0);
    a.emit(csrr(10, ruscv_sim::csr::unprivileged::TIME));
    a.li(11, 80);
    a.emit(add(10, 10, 11));
    a.emit(csrw(supervisor::STIMECMP, 10)); // VS alias of vstimecmp
    a.li(11, mstatus::SIE);
    a.emit(csrs(supervisor::SSTATUS, 11));
    a.emit(wfi());
    a.emit(addi(25, 25, 1));
    a.li(20, 1);
    a.bne(25, 20, "vs_timer_fail_wfi");
    a.bne(26, 20, "vs_timer_fail_handler");
    exit_ok(&mut a);

    a.label("vs_timer_handler");
    a.emit(csrr(5, supervisor::SCAUSE));
    emit_expected_cause(&mut a, 6, 5);
    a.bne(5, 6, "vs_timer_fail_scause");
    a.li(26, 1);
    a.li(7, u64::MAX);
    a.emit(csrw(supervisor::STIMECMP, 7));
    a.emit(sret());

    a.label("vs_timer_fail_wfi");
    a.exit_with_code(TOHOST, 98);
    a.label("vs_timer_fail_handler");
    a.exit_with_code(TOHOST, 99);
    a.label("vs_timer_fail_scause");
    a.exit_with_code(TOHOST, 100);

    let words = a.finish();
    let image = raw_image(&words);
    let cfg = aia_config(0);
    let result = run_runner_parity(image, cfg, 20000);
    assert_eq!(result.exit_code, 0);
    assert!(!result.timed_out);
    assert!(result.error.is_none(), "{:?}", result.error);
    assert!(
        result.cycles < 5000,
        "VS timer WFI should jump to vstimecmp, got {} cycles",
        result.cycles
    );
}

// ---------------------------------------------------------------------------
// 4. Self-IPI and cross-Hart IPI with N = 4 (target in WFI)
// ---------------------------------------------------------------------------

fn run_machine_to_exit(machine: Machine, max_steps: usize) -> u32 {
    machine.resume().unwrap();
    for _ in 0..max_steps {
        let turn = machine.step(false).unwrap();
        let outcome = turn.hart().outcome.clone();
        drop(turn);
        if let Some(code) = read_tohost_exit(&machine) {
            return code;
        }
        if matches!(outcome, ruscv_sim::core::StepOutcome::SimulatorFailure(_)) {
            panic!("simulator failure: {outcome:?}");
        }
    }
    let mem = machine.read_mem(0x1000, 8).unwrap();
    let flags = machine.read_mem(0x1800, 32).unwrap();
    let states: Vec<_> = match machine.inspect_all() {
        Ok(all) => all
            .iter()
            .map(|i| {
                (
                    i.hart.pc,
                    i.hart.privilege,
                    i.hart.virtualized,
                    i.hart.regs[12],
                    i.hart.regs[14],
                )
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    panic!("guest did not exit; tohost={mem:?} flags={flags:?} states={states:?}");
}

fn read_tohost_exit(machine: &Machine) -> Option<u32> {
    let bytes = machine.read_mem(TOHOST - RAM_BASE, 8).ok()?;
    let word = u64::from_le_bytes(bytes.try_into().ok()?);
    if word == 0 {
        None
    } else if word & 1 == 1 {
        Some(((word & 0xffff_ffff) >> 1) as u32)
    } else {
        None
    }
}

#[test]
fn smp_four_hart_ipi_self_and_cross_hart_wfi_elf() {
    const FLAGS: u64 = 0x8000_1800;
    let mut a = Asm::new();
    // Common M setup: choose role-specific S entry, configure the S file,
    // delegate SEI, and enter S mode.
    a.emit(csrr(5, machine::MHARTID));
    a.beq(5, 0, "role0_m");
    a.li(6, 1);
    a.beq(5, 6, "role1_m");
    a.li(6, 2);
    a.beq(5, 6, "role2_m");
    a.jal(0, "role3_m");
    a.label("role0_m");
    a.la(7, "s0");
    a.jal(0, "common_m");
    a.label("role1_m");
    a.la(7, "s1");
    a.jal(0, "common_m");
    a.label("role2_m");
    a.la(7, "s2");
    a.jal(0, "common_m");
    a.label("role3_m");
    a.la(7, "s3");
    a.jal(0, "common_m");

    a.label("common_m");
    // S file: eidelivery=1, eie bits 7, 8 and 9, threshold 0.
    a.li(10, 0x70);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, 1);
    a.emit(csrw(supervisor::SIREG, 11));
    a.li(10, 0xC0);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, (1 << 7) | (1 << 8) | (1 << 9));
    a.emit(csrw(supervisor::SIREG, 11));
    a.li(10, 1 << 9);
    a.emit(csrw(machine::MIDELEG, 10));
    a.emit(csrw(machine::MIE, 10));
    a.emit(csrw(machine::MEPC, 7));
    a.li(10, 1 << 11);
    a.emit(csrw(machine::MSTATUS, 10));
    a.emit(mret());

    // Hart 0: wait for Hart 1 ready, send Hart 1 an S-level doorbell IPI
    // identity 9, wait for both Hart 1 and Hart 2 completion flags, exit.
    a.label("s0");
    a.li(10, FLAGS);
    a.label("h0_wait_ready");
    a.emit(lw(11, 10, 0));
    a.beq(11, 0, "h0_wait_ready");
    a.emit(lw(11, 10, 12));
    a.beq(11, 0, "h0_wait_ready");
    a.li(12, 0x2800_8000); // Hart 1 S-level file page
    a.li(13, 9);
    a.emit(sw(13, 12, 0));
    a.li(12, 0x2801_8000); // Hart 3 S-level file page (highest file index)
    a.li(13, 7);
    a.emit(sw(13, 12, 0));
    a.label("h0_wait_done");
    a.emit(lw(11, 10, 4));
    a.li(14, 9);
    a.bne(11, 14, "h0_wait_done");
    a.emit(lw(11, 10, 8));
    a.li(14, 8);
    a.bne(11, 14, "h0_wait_done");
    a.emit(lw(11, 10, 16));
    a.li(14, 7);
    a.bne(11, 14, "h0_wait_done");
    exit_ok(&mut a);

    // Hart 1: signal ready, wait for interrupt, claim identity 9, set flag.
    a.label("s1");
    a.li(10, FLAGS);
    a.li(11, 1);
    a.emit(sw(11, 10, 0));
    a.emit(wfi());
    a.emit(csrr(12, supervisor::STOPEI));
    a.li(13, (9 << 16) | 9);
    a.bne(12, 13, "s_fail_h1");
    a.emit(csrrw(14, supervisor::STOPEI, 0));
    a.bne(14, 13, "s_fail_h1_claim");
    a.li(11, 9);
    a.emit(sw(11, 10, 4));
    a.label("s1_spin");
    a.jal(0, "s1_spin");

    // Hart 2: self-IPI identity 8 through its own S doorbell page, claim it.
    a.label("s2");
    a.li(12, 0x2801_0000); // Hart 2 S-level file page
    a.li(13, 8);
    a.emit(sw(13, 12, 0));
    a.emit(csrr(14, supervisor::STOPEI));
    a.li(15, (8 << 16) | 8);
    a.bne(14, 15, "s_fail_h2");
    a.emit(csrrw(16, supervisor::STOPEI, 0));
    a.bne(16, 15, "s_fail_h2_claim");
    a.li(10, FLAGS);
    a.li(11, 8);
    a.emit(sw(11, 10, 8));
    a.label("s2_spin");
    a.jal(0, "s2_spin");

    // Hart 3: WFI target at the highest S/guest file index; claim identity 7.
    a.label("s3");
    a.li(10, FLAGS);
    a.li(11, 1);
    a.emit(sw(11, 10, 12));
    a.emit(wfi());
    a.emit(csrr(12, supervisor::STOPEI));
    a.li(13, (7 << 16) | 7);
    a.bne(12, 13, "s_fail_h3");
    a.emit(csrrw(14, supervisor::STOPEI, 0));
    a.bne(14, 13, "s_fail_h3_claim");
    a.li(11, 7);
    a.emit(sw(11, 10, 16));
    a.label("s3_spin");
    a.jal(0, "s3_spin");

    a.label("s_fail_h1");
    a.exit_with_code(TOHOST, 70);
    a.label("s_fail_h1_claim");
    a.exit_with_code(TOHOST, 71);
    a.label("s_fail_h2");
    a.exit_with_code(TOHOST, 72);
    a.label("s_fail_h2_claim");
    a.exit_with_code(TOHOST, 73);
    a.label("s_fail_h3");
    a.exit_with_code(TOHOST, 74);
    a.label("s_fail_h3_claim");
    a.exit_with_code(TOHOST, 75);

    let words = a.finish();
    let image = raw_image(&words);
    let mut cfg = aia_config(0)
        .with_num_harts(4)
        .with_smp_slice_turns(std::num::NonZeroU64::new(64).unwrap());
    cfg.ram_size_override = Some(RAM_SIZE);
    let cfg_for_runner = cfg.clone();
    let machine = Machine::new(cfg);
    machine.install(image.clone()).unwrap();
    assert_eq!(run_machine_to_exit(machine, 200_000), 0);
    assert_eq!(
        run_runner_parity(image, cfg_for_runner, 200_000).exit_code,
        0
    );
}

// ---------------------------------------------------------------------------
// 5. A guest file interrupts a running VS guest directly (cross-Hart doorbell)
// ---------------------------------------------------------------------------

#[test]
fn guest_file_interrupts_running_vs_guest_directly_elf() {
    const FLAGS: u64 = 0x8000_1800;
    let mut a = Asm::new();
    // Hart 0 enters VS; Hart 1 waits for the VS-ready flag and writes guest
    // file 1's doorbell page for Hart 0 with identity 5.
    a.emit(csrr(5, machine::MHARTID));
    a.bne(5, 0, "h1_m");

    // Hart 0 M setup.
    a.li(10, 1 << hstatus::VGEIN_SHIFT);
    a.emit(csrw(hypervisor::HSTATUS, 10));
    a.li(10, 1 << 10);
    a.emit(csrw(hypervisor::HIDELEG, 10));
    a.la(5, "vs_start");
    a.emit(csrw(machine::MEPC, 5));
    a.li(5, 1 << 11);
    a.li(6, 1 << 39);
    a.emit(or(5, 5, 6));
    a.emit(csrw(machine::MSTATUS, 5));
    a.emit(mret());

    a.label("vs_start");
    // Configure guest file 1: delivery 1, eie bit 5, threshold 0.
    a.li(10, 0x70);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, 1);
    a.emit(csrw(supervisor::SIREG, 11));
    a.li(10, 0xC0);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, 1 << 5);
    a.emit(csrw(supervisor::SIREG, 11));
    a.la(5, "vs_irq");
    a.emit(csrw(supervisor::STVEC, 5));
    a.li(11, 1 << 9);
    a.emit(csrw(supervisor::SIE, 11));
    // Signal ready to Hart 1, then spin in VS with SIE enabled.
    a.li(10, FLAGS);
    a.li(11, 1);
    a.emit(sw(11, 10, 0));
    a.li(11, mstatus::SIE);
    a.emit(csrw(supervisor::SSTATUS, 11));
    a.label("vs_spin");
    a.emit(addi(25, 25, 1));
    a.jal(0, "vs_spin");

    a.label("vs_irq");
    a.emit(csrr(5, supervisor::SCAUSE));
    emit_expected_cause(&mut a, 6, 9);
    a.bne(5, 6, "g_fail_scause");
    a.emit(csrrw(7, supervisor::STOPEI, 0));
    a.li(8, (5 << 16) | 5);
    a.bne(7, 8, "g_fail_claim");
    exit_ok(&mut a);

    // Hart 1 M setup waits for the flag and writes Hart 0 guest file 1 page.
    a.label("h1_m");
    a.li(10, FLAGS);
    a.label("h1_wait");
    a.emit(lw(11, 10, 0));
    a.beq(11, 0, "h1_wait");
    a.li(12, 0x2800_1000); // Hart 0, guest file 1 page
    a.li(13, 5);
    a.emit(sw(13, 12, 0));
    a.label("h1_spin");
    a.jal(0, "h1_spin");

    a.label("g_fail_scause");
    a.exit_with_code(TOHOST, 80);
    a.label("g_fail_claim");
    a.exit_with_code(TOHOST, 81);

    let words = a.finish();
    let image = raw_image(&words);
    let mut cfg = aia_config(1)
        .with_num_harts(2)
        .with_smp_slice_turns(std::num::NonZeroU64::new(64).unwrap());
    cfg.ram_size_override = Some(RAM_SIZE);
    let cfg_for_runner = cfg.clone();
    let machine = Machine::new(cfg);
    machine.install(image.clone()).unwrap();
    assert_eq!(run_machine_to_exit(machine, 200_000), 0);
    assert_eq!(
        run_runner_parity(image, cfg_for_runner, 200_000).exit_code,
        0
    );
}

// ---------------------------------------------------------------------------
// 6. SGEI for a guest file that is not currently running
// ---------------------------------------------------------------------------

#[test]
fn sgei_for_non_running_guest_file_interrupts_s_mode_elf() {
    let mut a = Asm::new();
    // M setup: configure guest file 1 while VGEIN=1, enable hgeie[1],
    // then set VGEIN=0 so the guest file belongs to a non-running guest.
    a.li(10, 1 << hstatus::VGEIN_SHIFT);
    a.emit(csrw(hypervisor::HSTATUS, 10));
    a.li(10, 0x70);
    a.emit(csrw(virtualization::VSISELECT, 10));
    a.li(11, 1);
    a.emit(csrw(virtualization::VSIREG, 11));
    a.li(10, 0xC0);
    a.emit(csrw(virtualization::VSISELECT, 10));
    a.li(11, 1 << 3);
    a.emit(csrw(virtualization::VSIREG, 11));
    a.li(10, 0x80);
    a.emit(csrw(virtualization::VSISELECT, 10));
    a.li(11, 1 << 3);
    a.emit(csrw(virtualization::VSIREG, 11));
    a.li(10, 0);
    a.emit(csrw(hypervisor::HSTATUS, 10)); // VGEIN = 0
    a.li(10, 1 << 1);
    a.emit(csrw(hypervisor::HGEIE, 10));
    // Enter S mode.
    a.la(5, "s_entry");
    a.emit(csrw(machine::MEPC, 5));
    a.li(5, 1 << 11);
    a.emit(csrw(machine::MSTATUS, 5));
    a.emit(mret());

    a.label("s_entry");
    a.la(5, "s_handler");
    a.emit(csrw(supervisor::STVEC, 5));
    // SIE bit 12 is read-only zero (SGEI is only in hip/hie and mip/mie).
    a.li(11, u64::MAX);
    a.emit(csrw(supervisor::SIE, 11));
    a.emit(csrr(12, supervisor::SIE));
    a.li(20, 0);
    a.bne(12, 20, "sgei_fail_sie");
    // SGEIE is bit 12 of hie (alias of mie bit 12; mideleg[12] is RO1).
    a.li(11, 1 << 12);
    a.emit(csrw(hypervisor::HIE, 11));
    a.emit(csrr(12, supervisor::STOPI));
    a.li(20, (12 << 16) | 1);
    a.bne(12, 20, "sgei_fail_stopi");
    a.li(13, 0);
    a.li(11, mstatus::SIE);
    a.emit(csrs(supervisor::SSTATUS, 11));
    a.emit(addi(25, 25, 1));
    a.li(20, 1);
    a.bne(25, 20, "sgei_fail_retry");
    a.bne(13, 20, "sgei_fail_flag");
    exit_ok(&mut a);

    a.label("s_handler");
    a.emit(csrr(5, supervisor::SCAUSE));
    emit_expected_cause(&mut a, 6, 12);
    a.bne(5, 6, "sgei_fail_scause");
    // Clear hgeie[1] to withdraw the signal.
    a.li(7, 1 << 1);
    a.emit(csrc(hypervisor::HGEIE, 7));
    a.li(13, 1);
    a.emit(sret());

    a.label("sgei_fail_stopi");
    a.exit_with_code(TOHOST, 90);
    a.label("sgei_fail_retry");
    a.exit_with_code(TOHOST, 91);
    a.label("sgei_fail_flag");
    a.exit_with_code(TOHOST, 92);
    a.label("sgei_fail_scause");
    a.exit_with_code(TOHOST, 93);
    a.label("sgei_fail_sie");
    a.exit_with_code(TOHOST, 94);

    let words = a.finish();
    // Patch the unused dummy load? None: remove it below by constructing cleanly.
    let image = raw_image(&words);
    let cfg = aia_config(1);
    let result = run_runner_parity(image, cfg, 20000);
    assert_eq!(result.exit_code, 0);
    assert!(!result.timed_out);
    assert!(result.error.is_none(), "{:?}", result.error);
}

// ---------------------------------------------------------------------------
// 7. mvien, hvien, and hvictl injection
// ---------------------------------------------------------------------------

#[test]
fn mvien_injected_supervisor_external_interrupt_elf() {
    let mut a = Asm::new();
    // M setup: mvien[9]=1, mvip[9]=1; mideleg[9]=0; enter S-mode.
    a.li(10, 1 << 9);
    a.emit(csrw(machine::MVIEN, 10));
    a.emit(csrw(machine::MVIP, 10));
    a.li(10, 0);
    a.emit(csrw(machine::MIDELEG, 10));
    a.la(5, "s_entry");
    a.emit(csrw(machine::MEPC, 5));
    a.li(5, 1 << 11);
    a.emit(csrw(machine::MSTATUS, 5));
    a.emit(mret());

    a.label("s_entry");
    // SIE bit 9 is the separate writable bit for mvien[9].
    a.li(11, 1 << 9);
    a.emit(csrw(supervisor::SIE, 11));
    a.emit(csrr(12, supervisor::SIP));
    a.li(20, 1 << 9);
    a.emit(and(12, 12, 20));
    a.li(20, 1 << 9);
    a.bne(12, 20, "mv_fail_sip");
    a.emit(csrr(12, supervisor::STOPI));
    a.li(20, (9 << 16) | 1);
    a.bne(12, 20, "mv_fail_stopi");
    a.la(5, "s_handler");
    a.emit(csrw(supervisor::STVEC, 5));
    a.li(25, 0);
    a.li(26, 0);
    a.li(11, mstatus::SIE);
    a.emit(csrs(supervisor::SSTATUS, 11));
    a.emit(addi(25, 25, 1));
    a.li(20, 1);
    a.bne(25, 20, "mv_fail_retry");
    a.bne(26, 20, "mv_fail_flag");
    exit_ok(&mut a);

    a.label("s_handler");
    a.emit(csrr(5, supervisor::SCAUSE));
    emit_expected_cause(&mut a, 6, 9);
    a.bne(5, 6, "mv_fail_scause");
    // Clear the separate sie bit to withdraw the virtual interrupt.
    a.li(7, 1 << 9);
    a.emit(csrc(supervisor::SIE, 7));
    a.li(26, 1);
    a.emit(sret());

    a.label("mv_fail_sip");
    a.exit_with_code(TOHOST, 100);
    a.label("mv_fail_stopi");
    a.exit_with_code(TOHOST, 101);
    a.label("mv_fail_retry");
    a.exit_with_code(TOHOST, 102);
    a.label("mv_fail_flag");
    a.exit_with_code(TOHOST, 103);
    a.label("mv_fail_scause");
    a.exit_with_code(TOHOST, 104);

    let words = a.finish();
    let image = raw_image(&words);
    let cfg = aia_config(0);
    let result = run_runner_parity(image, cfg, 20000);
    assert_eq!(result.exit_code, 0);
    assert!(!result.timed_out);
    assert!(result.error.is_none(), "{:?}", result.error);
}

#[test]
fn hvien_injected_vs_counter_overflow_interrupt_elf() {
    let mut a = Asm::new();
    // M setup: hvien[13]=1, hvip[13]=1; enter VS-mode.
    a.li(10, 1 << 13);
    a.emit(csrw(hypervisor::HVIEN, 10));
    a.emit(csrw(hypervisor::HVIP, 10));
    a.la(5, "vs_entry");
    a.emit(csrw(machine::MEPC, 5));
    a.li(5, 1 << 11);
    a.li(6, 1 << 39);
    a.emit(or(5, 5, 6));
    a.emit(csrw(machine::MSTATUS, 5));
    a.emit(mret());

    a.label("vs_entry");
    // vsie[13] is independent writable while hvien[13]=1.
    a.li(11, 1 << 13);
    a.emit(csrw(supervisor::SIE, 11));
    a.emit(csrr(12, supervisor::SIP));
    a.li(20, 1 << 13);
    a.emit(and(12, 12, 20));
    a.li(20, 1 << 13);
    a.bne(12, 20, "hv_fail_sip");
    a.emit(csrr(12, supervisor::STOPI));
    a.li(20, (13 << 16) | 1);
    a.bne(12, 20, "hv_fail_stopi");
    a.la(5, "vs_handler");
    a.emit(csrw(supervisor::STVEC, 5));
    a.li(25, 0);
    a.li(26, 0);
    a.li(11, mstatus::SIE);
    a.emit(csrs(supervisor::SSTATUS, 11));
    a.emit(addi(25, 25, 1));
    a.li(20, 1);
    a.bne(25, 20, "hv_fail_retry");
    a.bne(26, 20, "hv_fail_flag");
    exit_ok(&mut a);

    a.label("vs_handler");
    a.emit(csrr(5, supervisor::SCAUSE));
    emit_expected_cause(&mut a, 6, 13);
    a.bne(5, 6, "hv_fail_scause");
    a.li(7, 1 << 13);
    a.emit(csrc(supervisor::SIE, 7));
    a.li(26, 1);
    a.emit(sret());

    a.label("hv_fail_sip");
    a.exit_with_code(TOHOST, 110);
    a.label("hv_fail_stopi");
    a.exit_with_code(TOHOST, 111);
    a.label("hv_fail_retry");
    a.exit_with_code(TOHOST, 112);
    a.label("hv_fail_flag");
    a.exit_with_code(TOHOST, 113);
    a.label("hv_fail_scause");
    a.exit_with_code(TOHOST, 114);

    let words = a.finish();
    let image = raw_image(&words);
    let mut cfg = aia_config(0).with_sscofpmf(true);
    cfg.ram_size_override = Some(RAM_SIZE);
    cfg.tohost_override = Some(TOHOST);
    let result = run_runner_parity(image, cfg, 20000);
    assert_eq!(result.exit_code, 0);
    assert!(!result.timed_out);
    assert!(result.error.is_none(), "{:?}", result.error);
}

#[test]
fn hvictl_injected_vs_interrupt_with_arbitrary_iid_elf() {
    let mut a = Asm::new();
    // M setup: hvictl VTI=1, IID=42, DPR=0, IPRIOM=1, IPRIO=7.
    a.li(10, 1 << 30);
    a.li(11, 42 << 16);
    a.emit(or(10, 10, 11));
    a.li(11, (1 << 8) | 7);
    a.emit(or(10, 10, 11));
    a.emit(csrw(hypervisor::HVICTL, 10));
    a.la(5, "vs_entry");
    a.emit(csrw(machine::MEPC, 5));
    a.li(5, 1 << 11);
    a.li(6, 1 << 39);
    a.emit(or(5, 5, 6));
    a.emit(csrw(machine::MSTATUS, 5));
    a.emit(mret());

    a.label("vs_entry");
    // vstopi reports the injected IID and IPRIO=7 with IPRIOM=1.
    a.emit(csrr(12, supervisor::STOPI));
    a.li(20, (42 << 16) | 7);
    a.bne(12, 20, "hc_fail_stopi");
    a.la(5, "vs_handler");
    a.emit(csrw(supervisor::STVEC, 5));
    a.li(11, mstatus::SIE);
    a.emit(csrs(supervisor::SSTATUS, 11));
    a.emit(nop());
    a.emit(addi(25, 25, 1));
    a.exit_with_code(TOHOST, 120);

    a.label("vs_handler");
    a.emit(csrr(5, supervisor::SCAUSE));
    emit_expected_cause(&mut a, 6, 42);
    a.bne(5, 6, "hc_fail_scause");
    exit_ok(&mut a);

    a.label("hc_fail_stopi");
    a.exit_with_code(TOHOST, 121);
    a.label("hc_fail_scause");
    a.exit_with_code(TOHOST, 122);

    let words = a.finish();
    let image = raw_image(&words);
    let cfg = aia_config(0);
    let result = run_runner_parity(image, cfg, 20000);
    assert_eq!(result.exit_code, 0);
    assert!(!result.timed_out);
    assert!(result.error.is_none(), "{:?}", result.error);
}

// ---------------------------------------------------------------------------
// 8. Checkpoint and restore with pending identities in every file
// ---------------------------------------------------------------------------

#[test]
fn checkpoint_restore_preserves_pending_identities_in_every_file_elf() {
    use ruscv_sim::machine::RestoreHosts;
    use std::io::Cursor;

    let mut a = Asm::new();
    // Configure M file: identity 1.
    a.li(10, 0x70);
    a.emit(csrw(machine::MISELECT, 10));
    a.li(11, 1);
    a.emit(csrw(machine::MIREG, 11));
    a.li(10, 0xC0);
    a.emit(csrw(machine::MISELECT, 10));
    a.li(11, 1 << 1);
    a.emit(csrw(machine::MIREG, 11));
    a.li(10, 0x80);
    a.emit(csrw(machine::MISELECT, 10));
    a.emit(csrw(machine::MIREG, 11));
    // Configure S file: identity 2.
    a.li(10, 0x70);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, 1);
    a.emit(csrw(supervisor::SIREG, 11));
    a.li(10, 0xC0);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.li(11, 1 << 2);
    a.emit(csrw(supervisor::SIREG, 11));
    a.li(10, 0x80);
    a.emit(csrw(supervisor::SISELECT, 10));
    a.emit(csrw(supervisor::SIREG, 11));
    // Configure guest file 1: identity 3.
    a.li(10, 1 << hstatus::VGEIN_SHIFT);
    a.emit(csrw(hypervisor::HSTATUS, 10));
    a.li(10, 0x70);
    a.emit(csrw(virtualization::VSISELECT, 10));
    a.li(11, 1);
    a.emit(csrw(virtualization::VSIREG, 11));
    a.li(10, 0xC0);
    a.emit(csrw(virtualization::VSISELECT, 10));
    a.li(11, 1 << 3);
    a.emit(csrw(virtualization::VSIREG, 11));
    a.li(10, 0x80);
    a.emit(csrw(virtualization::VSISELECT, 10));
    a.emit(csrw(virtualization::VSIREG, 11));
    // Configure guest file 2: identity 4; leave VGEIN=1.
    a.li(10, 2 << hstatus::VGEIN_SHIFT);
    a.emit(csrw(hypervisor::HSTATUS, 10));
    a.li(10, 0x70);
    a.emit(csrw(virtualization::VSISELECT, 10));
    a.li(11, 1);
    a.emit(csrw(virtualization::VSIREG, 11));
    a.li(10, 0xC0);
    a.emit(csrw(virtualization::VSISELECT, 10));
    a.li(11, 1 << 4);
    a.emit(csrw(virtualization::VSIREG, 11));
    a.li(10, 0x80);
    a.emit(csrw(virtualization::VSISELECT, 10));
    a.emit(csrw(virtualization::VSIREG, 11));
    a.li(10, 1 << hstatus::VGEIN_SHIFT);
    a.emit(csrw(hypervisor::HSTATUS, 10));
    a.li(5, 0xACE);
    a.label("spin");
    a.jal(0, "spin");

    let spin_addr = RAM_BASE + (a.label_index("spin") as u64) * 4;
    let words = a.finish();
    let image = raw_image(&words);
    let cfg = aia_config(2);
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();
    for _ in 0..2000 {
        let turn = machine.step(false).unwrap();
        let pc = turn.hart().control.after_pc;
        drop(turn);
        let insp = machine.inspect().unwrap();
        if insp.hart.regs[5] == 0xACE && insp.hart.pc == spin_addr {
            break;
        }
        assert_ne!(pc, 0, "guest trapped unexpectedly");
    }
    assert_eq!(machine.inspect().unwrap().hart.regs[5], 0xACE);
    machine.request_quiesce().unwrap();
    let report = machine.try_drain().unwrap();
    assert!(report.events.is_empty());
    let mut bytes = Vec::new();
    machine.checkpoint(&mut bytes).unwrap();
    let digest_before = machine.architectural_digest().unwrap();

    let restored = Machine::restore(Cursor::new(&bytes), RestoreHosts::default()).unwrap();
    let digest_after = restored.architectural_digest().unwrap();
    assert_eq!(digest_before, digest_after);
    let mut csr = restored.inspect().unwrap().hart.csr;
    csr.set_privilege(ruscv_sim::PrivilegeMode::Machine);
    assert_eq!(csr.read(machine::MTOPEI).unwrap(), (1u64 << 16) | 1);
    assert_eq!(csr.read(supervisor::STOPEI).unwrap(), (2u64 << 16) | 2);
    assert_eq!(csr.read(virtualization::VSTOPEI).unwrap(), (3u64 << 16) | 3);
    csr.write(hypervisor::HSTATUS, 2 << hstatus::VGEIN_SHIFT)
        .unwrap();
    assert_eq!(csr.read(virtualization::VSTOPEI).unwrap(), (4u64 << 16) | 4);
    // Idempotent immediate re-checkpoint of the restored drained Machine.
    let mut again = Vec::new();
    restored.checkpoint(&mut again).unwrap();
    let restored2 = Machine::restore(Cursor::new(&again), RestoreHosts::default()).unwrap();
    assert_eq!(
        restored.architectural_digest().unwrap(),
        restored2.architectural_digest().unwrap()
    );
}
