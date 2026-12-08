//! End-to-end integration tests for OS Boot (OpenSBI & Linux Shell):
//! - Writable `medeleg`/`mideleg` and delegated S-mode trap/interrupt delivery
//! - Writable `mcounteren`/`scounteren` Zicntr counter gating
//! - Sstc (`stimecmp`, `menvcfg.STCE`, hardware `STIP`, WFI wake, fast-path parity)
//! - Configurable RAM sizing, DTB/payload boot blobs, `a0`/`a1` handoff, reset isolation
//! - SiFive Test Finisher syscon (`0x0010_0000`) poweroff/fail/reset & fault boundaries
//! - NS16550A console readiness (continuous >64-byte TX, IIR `FIFO_EN`, THRE latch, MCR loopback)
//! - Full synthetic M->S (Sv39)->U OS lifecycle with DTB, Sstc, UART RX PLIC IRQ 10, and syscon poweroff

#![allow(clippy::vec_init_then_push)]

#[allow(dead_code)]
mod common;

use common::public_elf::{self as elf, BASE, TOHOST};
use ruscv_sim::core::StepOutcome;
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::SystemBus;
use ruscv_sim::machine::{
    BootBlob, BootRegs, Machine, MachineConfig, MachineError, PlatformEvent, PlatformKind,
};
use ruscv_sim::memory::SimpleMemory;
use ruscv_sim::peripherals::Uart16550;
use ruscv_sim::physical::{
    AtomicOrdering, AtomicRequest, PhysicalBackend, PhysicalRequest, PhysicalWidth,
};
use ruscv_sim::{
    load_and_run_file_with_config, load_and_run_file_with_config_and_rx, SYSCON_FINISHER_FAIL,
    SYSCON_FINISHER_PASS, SYSCON_FINISHER_RESET, SYSTEM_BUS_PLIC_BASE, SYSTEM_BUS_PLIC_UART_SOURCE,
    SYSTEM_BUS_SYSCON_BASE, SYSTEM_BUS_UART_BASE,
};
use std::sync::{Arc, Mutex};

const CSR_MSTATUS: u32 = 0x300;
const CSR_MEDELEG: u32 = 0x302;
const CSR_MIDELEG: u32 = 0x303;
const CSR_MTVEC: u32 = 0x305;
const CSR_MCOUNTEREN: u32 = 0x306;
const CSR_MENVCFG: u32 = 0x30A;
const CSR_MEPC: u32 = 0x341;
const CSR_MCAUSE: u32 = 0x342;

const CSR_SSTATUS: u32 = 0x100;
const CSR_SIE: u32 = 0x104;
const CSR_STVEC: u32 = 0x105;
const CSR_SCOUNTEREN: u32 = 0x106;
const CSR_SEPC: u32 = 0x141;
const CSR_SCAUSE: u32 = 0x142;
const CSR_SIP: u32 = 0x144;
const CSR_STIMECMP: u32 = 0x14D;
const CSR_SATP: u32 = 0x180;

const CSR_CYCLE: u32 = 0xC00;
const CSR_TIME: u32 = 0xC01;
const CSR_INSTRET: u32 = 0xC02;

const ECALL: u32 = 0x0000_0073;
const MRET: u32 = 0x3020_0073;
const SRET: u32 = 0x1020_0073;
const WFI: u32 = 0x1050_0073;
const SFENCE_VMA: u32 = 0x1200_0073;

const PLIC_PRIORITY_BASE: u64 = SYSTEM_BUS_PLIC_BASE;
const PLIC_ENABLE_CTX1: u64 = SYSTEM_BUS_PLIC_BASE + 0x2080;
const PLIC_THRESHOLD_CTX1: u64 = SYSTEM_BUS_PLIC_BASE + 0x20_1000;
const PLIC_CLAIM_CTX1: u64 = SYSTEM_BUS_PLIC_BASE + 0x20_1004;

const fn csrrw(rd: u32, csr: u32, rs1: u32) -> u32 {
    (csr << 20) | (rs1 << 15) | (0b001 << 12) | (rd << 7) | 0x73
}
const fn csrrs(rd: u32, csr: u32, rs1: u32) -> u32 {
    (csr << 20) | (rs1 << 15) | (0b010 << 12) | (rd << 7) | 0x73
}
const fn csrrc(rd: u32, csr: u32, rs1: u32) -> u32 {
    (csr << 20) | (rs1 << 15) | (0b011 << 12) | (rd << 7) | 0x73
}
const fn sw(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let imm = imm as u32;
    ((imm & 0xfe0) << 20) | (rs2 << 20) | (rs1 << 15) | (0b010 << 12) | ((imm & 0x1f) << 7) | 0x23
}
const fn sb(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let imm = imm as u32;
    ((imm & 0xfe0) << 20) | (rs2 << 20) | (rs1 << 15) | ((imm & 0x1f) << 7) | 0x23
}
const fn sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let imm = imm as u32;
    ((imm & 0xfe0) << 20) | (rs2 << 20) | (rs1 << 15) | (0b011 << 12) | ((imm & 0x1f) << 7) | 0x23
}
const fn lw(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (0b010 << 12) | (rd << 7) | 0x03
}
const fn lbu(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (0b100 << 12) | (rd << 7) | 0x03
}
const fn add(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (rd << 7) | 0x33
}
const fn or(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (0b110 << 12) | (rd << 7) | 0x33
}
const fn slli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3f) << 20) | (rs1 << 15) | (0b001 << 12) | (rd << 7) | 0x13
}
const fn srli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3f) << 20) | (rs1 << 15) | (0b101 << 12) | (rd << 7) | 0x13
}
const fn andi(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (0b111 << 12) | (rd << 7) | 0x13
}
const fn ori(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (0b110 << 12) | (rd << 7) | 0x13
}
const fn branch(funct3: u32, rs1: u32, rs2: u32, offset: i32) -> u32 {
    let imm = offset as u32;
    let bit12 = (imm >> 12) & 1;
    let bits10_5 = (imm >> 5) & 0x3f;
    let bits4_1 = (imm >> 1) & 0xf;
    let bit11 = (imm >> 11) & 1;
    (bit12 << 31)
        | (bits10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | (bits4_1 << 8)
        | (bit11 << 7)
        | 0x63
}
const fn beq(rs1: u32, rs2: u32, offset: i32) -> u32 {
    branch(0b000, rs1, rs2, offset)
}
const fn bne(rs1: u32, rs2: u32, offset: i32) -> u32 {
    branch(0b001, rs1, rs2, offset)
}

const fn jal(rd: u32, offset: i32) -> u32 {
    let imm = offset as u32;
    let bit20 = (imm >> 20) & 1;
    let bits10_1 = (imm >> 1) & 0x3ff;
    let bit11 = (imm >> 11) & 1;
    let bits19_12 = (imm >> 12) & 0xff;
    (bit20 << 31) | (bits10_1 << 21) | (bit11 << 20) | (bits19_12 << 12) | (rd << 7) | 0x6f
}

const fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

fn load_u32(code: &mut Vec<u32>, rd: u32, value: u64) {
    assert!(value <= u32::MAX as u64);
    let val = value as u32;
    let upper = val.wrapping_add(0x800) >> 12;
    let lower = ((val & 0xfff) as i32) << 20 >> 20;
    code.push(elf::lui(rd as u8, upper & 0xf_ffff));
    if lower != 0 {
        code.push(addi(rd, rd, lower));
    }
    if val >= 0x8000_0000 {
        code.push(slli(rd, rd, 32));
        code.push(srli(rd, rd, 32));
    }
}

fn emit_exit(code: &mut Vec<u32>, exit_code: i32) {
    load_u32(code, 30, TOHOST);
    code.push(addi(31, 0, (exit_code << 1) | 1));
    code.push(sd(31, 30, 0));
    code.push(jal(0, 0));
}

fn build_elf(code: &[u32]) -> Vec<u8> {
    elf::elf_with_code(code, 0, true, false, 0x4000)
}

fn step_until_tohost(machine: &Machine, limit: usize) -> Option<u64> {
    for _ in 0..limit {
        let turn = machine.step(false).unwrap();
        if let Some(sample) = turn.tohost() {
            if let Ok(val) = sample.value {
                if val != 0 {
                    return Some(val >> 1);
                }
            }
        }
        let waiting = matches!(turn.hart().outcome, StepOutcome::Waiting);
        drop(turn);
        if waiting {
            let _ = machine.settle_wait().unwrap();
        }
    }
    None
}

#[test]
fn medeleg_delegates_u_and_s_exceptions_to_s_mode_and_never_delegates_m_mode() {
    // Layout:
    //   0x8000_0000: M-mode setup -> enter S-mode
    //   0x8000_0100: S-mode entry -> enter U-mode via sret -> U ecall (delegated to stvec)
    //   0x8000_0200: stvec (handles EcallU, increments x20, invokes S-mode ecall -> mtvec)
    //   0x8000_0300: mtvec (handles EcallS in x21, then triggers M-mode ecall -> x22, exits 0)
    const S_ENTRY: u64 = BASE + 0x100;
    const S_VEC: u64 = BASE + 0x200;
    const M_VEC: u64 = BASE + 0x300;
    const U_ENTRY: u64 = BASE + 0x180;

    let mut code = vec![0u32; 0x100]; // 1024 bytes = 256 words (0x000..0x400)
    let mut m_setup = Vec::new();
    load_u32(&mut m_setup, 5, M_VEC);
    m_setup.push(csrrw(0, CSR_MTVEC, 5));
    load_u32(&mut m_setup, 5, S_VEC);
    m_setup.push(csrrw(0, CSR_STVEC, 5));
    // Delegate EcallU (bit 8) and LoadPageFault (bit 13); keep EcallS (bit 9) clear!
    load_u32(&mut m_setup, 5, (1 << 8) | (1 << 13));
    m_setup.push(csrrw(0, CSR_MEDELEG, 5));
    // Enter S-mode at S_ENTRY (MPP = S = 1 << 11)
    load_u32(&mut m_setup, 5, 1 << 11);
    m_setup.push(csrrw(0, CSR_MSTATUS, 5));
    load_u32(&mut m_setup, 5, S_ENTRY);
    m_setup.push(csrrw(0, CSR_MEPC, 5));
    m_setup.push(MRET);
    code[..m_setup.len()].copy_from_slice(&m_setup);

    // S-mode entry: drop to U-mode (SPP = 0) at U_ENTRY
    let mut s_entry = Vec::new();
    load_u32(&mut s_entry, 5, U_ENTRY);
    s_entry.push(csrrw(0, CSR_SEPC, 5));
    s_entry.push(csrrw(0, CSR_SSTATUS, 0)); // SPP = 0
    s_entry.push(SRET);
    code[0x40..0x40 + s_entry.len()].copy_from_slice(&s_entry);

    // U-mode entry: invoke ECALL (delegated to S-mode!)
    let u_entry = [ECALL, jal(0, 0)];
    code[0x60..0x60 + u_entry.len()].copy_from_slice(&u_entry);

    // stvec: verify scause == 8 (EcallU), sstatus.SPP == 0, sepc == U_ENTRY,
    // record x20 = 1, then invoke S-mode ECALL (NOT delegated -> enters mtvec!).
    let mut s_vec = Vec::new();
    s_vec.push(csrrs(6, CSR_SCAUSE, 0));
    s_vec.push(addi(7, 0, 8));
    s_vec.push(bne(6, 7, 40)); // fail
    s_vec.push(csrrs(6, CSR_SSTATUS, 0));
    s_vec.push(andi(6, 6, 1 << 8)); // SPP must be 0
    s_vec.push(bne(6, 0, 28)); // fail
    load_u32(&mut s_vec, 7, U_ENTRY);
    s_vec.push(csrrs(6, CSR_SEPC, 0));
    s_vec.push(bne(6, 7, 16)); // fail
    s_vec.push(addi(20, 0, 1));
    s_vec.push(ECALL); // S-mode ecall -> M-mode mtvec!
    emit_exit(&mut s_vec, 2);
    code[0x80..0x80 + s_vec.len()].copy_from_slice(&s_vec);

    // mtvec: first time receives mcause == 9 (EcallS), writes medeleg = -1
    // (bit 11 EcallM stays 0), sets x21 = 1, then executes M-mode ECALL;
    // second time receives mcause == 11 (EcallM), sets x22 = 1, exits 0!
    let mut m_vec = Vec::new();
    m_vec.push(csrrs(6, CSR_MCAUSE, 0));
    m_vec.push(addi(7, 0, 9));
    m_vec.push(bne(6, 7, 28)); // branch to check mcause == 11
    m_vec.push(addi(21, 0, 1));
    m_vec.push(addi(5, 0, -1));
    m_vec.push(csrrw(0, CSR_MEDELEG, 5)); // attempt to delegate everything
    m_vec.push(ECALL); // M-mode ecall -> must still enter M-mode!
                       // check mcause == 11:
    m_vec.push(addi(7, 0, 11));
    m_vec.push(bne(6, 7, 12)); // fail
    m_vec.push(addi(22, 0, 1));
    emit_exit(&mut m_vec, 0);
    // fail path:
    emit_exit(&mut m_vec, 3);
    code[0xC0..0xC0 + m_vec.len()].copy_from_slice(&m_vec);

    let bytes = build_elf(&code);
    let image = Arc::new(LoadImage::parse(&bytes).unwrap());
    let machine = Machine::new(MachineConfig::new(PlatformKind::Native));
    machine.install(image).unwrap();
    machine.resume().unwrap();
    let exit = step_until_tohost(&machine, 200);
    assert_eq!(exit, Some(0));
    let snap = machine.inspect().unwrap();
    assert_eq!(snap.hart.regs[20], 1, "U-mode ecall delegated to S-mode");
    assert_eq!(snap.hart.regs[21], 1, "S-mode ecall trapped to M-mode");
    assert_eq!(snap.hart.regs[22], 1, "M-mode ecall never delegated");
}

#[test]
fn mideleg_delivers_s_mode_interrupts_respects_sie_and_sip_write_rules() {
    // Verifies:
    // 1. `sip` writes ONLY SSIP (bit 1), ignoring STIP (bit 5) and SEIP (bit 9).
    // 2. Delegated SSIP is NEVER taken in M-mode even with mstatus.MIE == 1.
    // 3. In S-mode, SSIP is NOT taken while sstatus.SIE == 0, IS taken once
    //    sstatus.SIE == 1 -> enters stvec with scause = (1<<63)|1, SPP = 1, SPIE = 1, SIE = 0.
    // 4. Handler clears sip.SSIP and returns via sret.
    const S_ENTRY: u64 = BASE + 0x100;
    const S_VEC: u64 = BASE + 0x200;

    let mut code = vec![0u32; 0xC0];
    let mut m_setup = Vec::new();
    load_u32(&mut m_setup, 5, S_VEC);
    m_setup.push(csrrw(0, CSR_STVEC, 5));
    // Delegate all supervisor interrupts (SSIP | STIP | SEIP = 0x222).
    load_u32(&mut m_setup, 5, 0x222);
    m_setup.push(csrrw(0, CSR_MIDELEG, 5));
    // Enable all supervisor interrupts via sie.
    m_setup.push(csrrw(0, CSR_SIE, 5));
    // Attempt to write 0x222 via sip: ONLY SSIP (bit 1) must stick!
    m_setup.push(csrrw(0, CSR_SIP, 5));
    m_setup.push(csrrs(20, CSR_SIP, 0)); // x20 must equal 0x2 (only SSIP)
                                         // Enable MIE in M-mode: delegated SSIP must NOT fire in M-mode!
    m_setup.push(addi(5, 0, 1 << 3));
    m_setup.push(csrrs(0, CSR_MSTATUS, 5));
    m_setup.push(addi(21, 0, 1)); // reached in M-mode without interrupt
                                  // Enter S-mode with SIE = 0 (MPP = S = 1<<11, SIE = 0).
    load_u32(&mut m_setup, 5, 1 << 11);
    m_setup.push(csrrw(0, CSR_MSTATUS, 5));
    load_u32(&mut m_setup, 5, S_ENTRY);
    m_setup.push(csrrw(0, CSR_MEPC, 5));
    m_setup.push(MRET);
    code[..m_setup.len()].copy_from_slice(&m_setup);

    // S-mode entry: SIE == 0 initially so x22 = 1 runs before interrupt.
    // Then set sstatus.SIE = 1 -> delegated SSIP fires immediately!
    let mut s_entry = Vec::new();
    s_entry.push(addi(22, 0, 1)); // executed with SIE=0 while SSIP pending
    s_entry.push(addi(5, 0, 1 << 1)); // SIE
    s_entry.push(csrrs(0, CSR_SSTATUS, 5));
    // Interrupted here -> returns here after sret:
    s_entry.push(addi(24, 0, 1));
    emit_exit(&mut s_entry, 0);
    code[0x40..0x40 + s_entry.len()].copy_from_slice(&s_entry);

    // stvec: verify scause == (1<<63)|1, SPP=1, SPIE=1, SIE=0; clear sip.SSIP; sret.
    let mut s_vec = Vec::new();
    s_vec.push(csrrs(23, CSR_SCAUSE, 0));
    s_vec.push(csrrs(25, CSR_SSTATUS, 0));
    s_vec.push(addi(5, 0, 1 << 1));
    s_vec.push(csrrc(0, CSR_SIP, 5)); // clear SSIP via sip
    s_vec.push(SRET);
    code[0x80..0x80 + s_vec.len()].copy_from_slice(&s_vec);

    let bytes = build_elf(&code);
    let image = Arc::new(LoadImage::parse(&bytes).unwrap());
    let machine = Machine::new(MachineConfig::new(PlatformKind::Native));
    machine.install(image).unwrap();
    machine.resume().unwrap();
    let exit = step_until_tohost(&machine, 200);
    assert_eq!(exit, Some(0));
    let snap = machine.inspect().unwrap();
    assert_eq!(
        snap.hart.regs[20], 0x2,
        "sip writes only SSIP (bit 1), ignoring STIP and SEIP"
    );
    assert_eq!(
        snap.hart.regs[21], 1,
        "delegated SSIP must not fire in M-mode"
    );
    assert_eq!(
        snap.hart.regs[22], 1,
        "delegated SSIP must not fire in S-mode with SIE=0"
    );
    assert_eq!(snap.hart.regs[23], (1u64 << 63) | 1, "scause == SSIP");
    // In stvec: SIE (bit 1) == 0, SPIE (bit 5) == 1, SPP (bit 8) == 1.
    assert_eq!(snap.hart.regs[25] & 0x122, (1 << 5) | (1 << 8));
    assert_eq!(snap.hart.regs[24], 1, "sret resumed S-mode");
}

#[test]
fn counteren_gates_cycle_time_instret_across_m_s_u() {
    // M sets mcounteren = 0x2 (TM only), enters S:
    //   - rdtime succeeds -> x20 > 0
    //   - rdcycle traps (IllegalInstruction -> M mtvec increments x21, skips insn)
    // M sets mcounteren = 0x7, scounteren = 0x5 (CY | IR), drops to U:
    //   - rdcycle succeeds -> x22 > 0
    //   - rdinstret succeeds -> x23 > 0
    //   - rdtime traps -> M mtvec increments x24, exits 0
    const S_CODE: u64 = BASE + 0x100;
    const U_CODE: u64 = BASE + 0x180;
    const M_VEC: u64 = BASE + 0x200;

    let mut code = vec![0u32; 0xC0];
    let mut m_setup = Vec::new();
    load_u32(&mut m_setup, 5, M_VEC);
    m_setup.push(csrrw(0, CSR_MTVEC, 5));
    // mcounteren = TM (0x2), scounteren = CY | IR (0x5)
    m_setup.push(addi(5, 0, 0x2));
    m_setup.push(csrrw(0, CSR_MCOUNTEREN, 5));
    m_setup.push(addi(5, 0, 0x5));
    m_setup.push(csrrw(0, CSR_SCOUNTEREN, 5));
    // Enter S-mode at S_CODE
    load_u32(&mut m_setup, 5, 1 << 11);
    m_setup.push(csrrw(0, CSR_MSTATUS, 5));
    load_u32(&mut m_setup, 5, S_CODE);
    m_setup.push(csrrw(0, CSR_MEPC, 5));
    m_setup.push(MRET);
    code[..m_setup.len()].copy_from_slice(&m_setup);

    // S-mode: rdtime (ok), rdcycle (traps -> mtvec enables mcounteren=0x7 & returns),
    // then sret to U_CODE.
    let mut s_code = Vec::new();
    s_code.push(csrrs(20, CSR_TIME, 0)); // succeeds!
    s_code.push(csrrs(0, CSR_CYCLE, 0)); // traps (CY=0 in mcounteren)
    load_u32(&mut s_code, 5, U_CODE);
    s_code.push(csrrw(0, CSR_SEPC, 5));
    s_code.push(csrrw(0, CSR_SSTATUS, 0)); // SPP = 0
    s_code.push(SRET);
    code[0x40..0x40 + s_code.len()].copy_from_slice(&s_code);

    // U-mode: rdcycle (ok), rdinstret (ok), rdtime (traps -> scounteren.TM == 0!)
    let u_code = [
        csrrs(22, CSR_CYCLE, 0),
        csrrs(23, CSR_INSTRET, 0),
        csrrs(0, CSR_TIME, 0), // traps!
        jal(0, 0),
    ];
    code[0x60..0x60 + u_code.len()].copy_from_slice(&u_code);

    // mtvec: verify mcause == 2 (IllegalInstruction).
    // First trap (x21 == 0): set x21 = 1, set mcounteren = 0x7, advance mepc += 4, mret.
    // Second trap (x21 == 1): set x24 = 1, exit 0.
    let mut m_vec = Vec::new();
    m_vec.push(csrrs(6, CSR_MCAUSE, 0));
    m_vec.push(addi(7, 0, 2));
    let br_fail = m_vec.len();
    m_vec.push(0); // placeholder bne(6, 7, fail)
    let br_second = m_vec.len();
    m_vec.push(0); // placeholder bne(21, 0, second)
    m_vec.push(addi(21, 0, 1));
    m_vec.push(addi(5, 0, 0x7));
    m_vec.push(csrrw(0, CSR_MCOUNTEREN, 5));
    m_vec.push(csrrs(6, CSR_MEPC, 0));
    m_vec.push(addi(6, 6, 4));
    m_vec.push(csrrw(0, CSR_MEPC, 6));
    m_vec.push(MRET);
    let second_idx = m_vec.len();
    m_vec[br_second] = bne(21, 0, ((second_idx - br_second) * 4) as i32);
    m_vec.push(addi(24, 0, 1));
    emit_exit(&mut m_vec, 0);
    let fail_idx = m_vec.len();
    m_vec[br_fail] = bne(6, 7, ((fail_idx - br_fail) * 4) as i32);
    emit_exit(&mut m_vec, 4);
    code[0x80..0x80 + m_vec.len()].copy_from_slice(&m_vec);

    let bytes = build_elf(&code);
    let image = Arc::new(LoadImage::parse(&bytes).unwrap());
    let machine = Machine::new(MachineConfig::new(PlatformKind::Native));
    machine.install(image).unwrap();
    machine.resume().unwrap();
    let exit = step_until_tohost(&machine, 200);
    assert_eq!(exit, Some(0));
    let snap = machine.inspect().unwrap();
    assert!(snap.hart.regs[20] > 0, "S-mode rdtime succeeded");
    assert_eq!(snap.hart.regs[21], 1, "S-mode rdcycle trapped");
    assert!(snap.hart.regs[22] > 0, "U-mode rdcycle succeeded");
    assert!(snap.hart.regs[23] > 0, "U-mode rdinstret succeeded");
    assert_eq!(snap.hart.regs[24], 1, "U-mode rdtime trapped");
}

#[test]
fn sstc_stimecmp_gating_wfi_wake_and_fast_path_parity() {
    // Proves:
    // 1. S-mode access to stimecmp traps when menvcfg.STCE == 0 or mcounteren.TM == 0.
    // 2. With STCE == 1 and mcounteren.TM == 1, S-mode writes stimecmp = time + 120,
    //    spins in a pure integer loop (exercising fast-path batch bounding!) -> delegated
    //    Sstc STIP fires at exact deadline -> handler re-arms stimecmp = time + 50000 and
    //    enters WFI -> settle_wait jumps mtime to stimecmp -> second STIP fires and exits 0!
    const S_CODE: u64 = BASE + 0x100;
    const S_VEC: u64 = BASE + 0x200;
    const M_VEC: u64 = BASE + 0x300;

    let mut code = vec![0u32; 0x100];
    let mut m_setup = Vec::new();
    load_u32(&mut m_setup, 5, M_VEC);
    m_setup.push(csrrw(0, CSR_MTVEC, 5));
    load_u32(&mut m_setup, 5, S_VEC);
    m_setup.push(csrrw(0, CSR_STVEC, 5));
    // Delegate STIP (bit 5) to S-mode; enable STIE.
    m_setup.push(addi(5, 0, 1 << 5));
    m_setup.push(csrrw(0, CSR_MIDELEG, 5));
    m_setup.push(csrrw(0, CSR_SIE, 5));
    // Start with menvcfg.STCE = 0, mcounteren = 0 -> S-mode stimecmp access must trap!
    load_u32(&mut m_setup, 5, (1 << 11) | (1 << 1)); // MPP = S, SIE = 1
    m_setup.push(csrrw(0, CSR_MSTATUS, 5));
    load_u32(&mut m_setup, 5, S_CODE);
    m_setup.push(csrrw(0, CSR_MEPC, 5));
    m_setup.push(MRET);
    code[..m_setup.len()].copy_from_slice(&m_setup);

    // S-mode:
    //   insn 0: csrr x0, stimecmp -> traps (STCE=0); mtvec sets STCE=1 (TM still 0), advances mepc
    //   insn 1: csrr x0, stimecmp -> traps (TM=0); mtvec sets mcounteren=TM, advances mepc
    //   insn 2+: rdtime, stimecmp = time + 120, tight integer spin until x20 == 1,
    //            then stimecmp = time + 50000, WFI, loop until x20 == 2, exit 0!
    let mut s_code = Vec::new();
    s_code.push(csrrs(0, CSR_STIMECMP, 0)); // trap 1 (STCE=0)
    s_code.push(csrrs(0, CSR_STIMECMP, 0)); // trap 2 (TM=0)
    s_code.push(csrrs(6, CSR_TIME, 0));
    s_code.push(addi(6, 6, 120));
    s_code.push(csrrw(0, CSR_STIMECMP, 6));
    // Pure integer spin loop (runs in fast-path batch!) waiting for x20 != 0:
    let spin_idx = s_code.len();
    s_code.push(addi(21, 21, 1));
    s_code.push(beq(20, 0, -4)); // spin back to addi x21, x21, 1
    let _ = spin_idx;
    // Arm far-future stimecmp = time + 50000 and sleep in WFI:
    s_code.push(csrrs(6, CSR_TIME, 0));
    load_u32(&mut s_code, 7, 50_000);
    s_code.push(add(6, 6, 7));
    s_code.push(csrrw(0, CSR_STIMECMP, 6));
    s_code.push(WFI);
    // After WFI wake + second Sstc interrupt, x20 == 2:
    s_code.push(addi(7, 0, 2));
    s_code.push(bne(20, 7, 16)); // fail if x20 != 2
    emit_exit(&mut s_code, 0);
    emit_exit(&mut s_code, 5);
    code[0x40..0x40 + s_code.len()].copy_from_slice(&s_code);

    // S-mode stvec: verify scause == (1<<63)|5 (STIP), increment x20,
    // disarm stimecmp = u64::MAX, sret.
    let mut s_vec = Vec::new();
    s_vec.push(csrrs(6, CSR_SCAUSE, 0));
    s_vec.push(addi(7, 0, 1));
    s_vec.push(slli(7, 7, 63));
    s_vec.push(ori(7, 7, 5));
    s_vec.push(bne(6, 7, 20)); // fail
    s_vec.push(addi(20, 20, 1));
    s_vec.push(addi(5, 0, -1));
    s_vec.push(csrrw(0, CSR_STIMECMP, 5)); // disarm STIP
    s_vec.push(SRET);
    emit_exit(&mut s_vec, 6);
    code[0x80..0x80 + s_vec.len()].copy_from_slice(&s_vec);

    // M-mode mtvec: handles the two IllegalInstruction gating traps for stimecmp.
    let mut m_vec = Vec::new();
    m_vec.push(csrrs(6, CSR_MCAUSE, 0));
    m_vec.push(addi(7, 0, 2));
    m_vec.push(bne(6, 7, 52)); // fail
    m_vec.push(bne(22, 0, 24)); // second trap
                                // Trap 1: set x22 = 1, enable menvcfg.STCE (bit 63), keep mcounteren = 0
    m_vec.push(addi(22, 0, 1));
    m_vec.push(addi(5, 0, 1));
    m_vec.push(slli(5, 5, 63));
    m_vec.push(csrrw(0, CSR_MENVCFG, 5));
    m_vec.push(jal(0, 16)); // jump to advance mepc
                            // Trap 2: set x23 = 1, enable mcounteren.TM (bit 1)
    m_vec.push(addi(23, 0, 1));
    m_vec.push(addi(5, 0, 1 << 1));
    m_vec.push(csrrw(0, CSR_MCOUNTEREN, 5));
    // Advance mepc += 4 and mret
    m_vec.push(csrrs(6, CSR_MEPC, 0));
    m_vec.push(addi(6, 6, 4));
    m_vec.push(csrrw(0, CSR_MEPC, 6));
    m_vec.push(MRET);
    emit_exit(&mut m_vec, 7);
    code[0xC0..0xC0 + m_vec.len()].copy_from_slice(&m_vec);

    let bytes = build_elf(&code);

    // Pass 1: public Runner (exercises fast-path batching + settle_wait idle jump!)
    let result = ruscv_sim::load_and_run(&bytes, Some(200_000), None, None, false).unwrap();
    assert_eq!(result.exit_code, 0, "fast-path Sstc run failed: {result:?}");
    assert!(!result.timed_out);
    assert!(
        result.cycles < 5_000,
        "WFI idle jump should reach stimecmp (+50000) without burning 50000 turns, got {}",
        result.cycles
    );

    // Pass 2: single-step Machine (verifies exact architectural register state)
    let image = Arc::new(LoadImage::parse(&bytes).unwrap());
    let machine = Machine::new(MachineConfig::new(PlatformKind::Native));
    machine.install(image).unwrap();
    machine.resume().unwrap();
    let exit = step_until_tohost(&machine, 5_000);
    assert_eq!(exit, Some(0));
    let snap = machine.inspect().unwrap();
    assert_eq!(snap.hart.regs[22], 1, "STCE=0 trap observed");
    assert_eq!(snap.hart.regs[23], 1, "TM=0 trap observed");
    assert_eq!(snap.hart.regs[20], 2, "both spin and WFI Sstc timers fired");
    assert!(
        snap.hart.regs[21] > 0,
        "spin loop ran before first Sstc fire"
    );
}

#[test]
fn ram_size_override_boot_blobs_boot_regs_and_reset_isolation() {
    const RAM_SIZE: usize = 16 * 1024 * 1024;
    const DTB_ADDR: u64 = BASE + 0x00FF_0000;
    const PAYLOAD_ADDR: u64 = BASE + 0x0020_0000;
    const DTB_MAGIC: u32 = 0xEDFE_0DD0; // 0xd00dfeed big-endian in LE word
    const PAYLOAD_MAGIC: u32 = 0x1234_5678;

    let mut code = Vec::new();
    // Copy initial a0 (x10) -> x20, a1 (x11) -> x21
    code.push(addi(20, 10, 0));
    code.push(addi(21, 11, 0));
    // Read DTB magic at 0(a1) -> x22, then corrupt it in RAM to prove reset restores it
    code.push(lw(22, 11, 0));
    code.push(sw(0, 11, 0));
    // Read payload magic at PAYLOAD_ADDR -> x23, then corrupt it
    load_u32(&mut code, 5, PAYLOAD_ADDR);
    code.push(lw(23, 5, 0));
    code.push(sw(0, 5, 0));
    // Corrupt a0/a1
    code.push(addi(10, 0, 99));
    code.push(addi(11, 0, 77));
    emit_exit(&mut code, 0);

    let bytes = build_elf(&code);
    let image = Arc::new(LoadImage::parse(&bytes).unwrap());

    // Placement validation errors:
    {
        let mut bad = MachineConfig::new(PlatformKind::Native);
        bad.ram_size_override = Some(16); // smaller than ELF span
        let m = Machine::new(bad);
        assert!(matches!(
            m.install(image.clone()),
            Err(MachineError::Placement(_))
        ));
    }
    {
        let mut bad = MachineConfig::new(PlatformKind::Native);
        bad.ram_size_override = Some(RAM_SIZE);
        bad.boot_blobs.push(BootBlob {
            paddr: BASE + RAM_SIZE as u64 - 2,
            bytes: vec![1, 2, 3, 4], // crosses RAM end
        });
        let m = Machine::new(bad);
        assert!(matches!(
            m.install(image.clone()),
            Err(MachineError::Placement(_))
        ));
    }
    {
        let mut bad = MachineConfig::new(PlatformKind::Native);
        bad.ram_size_override = Some(RAM_SIZE);
        bad.boot_blobs.push(BootBlob {
            paddr: BASE, // overlaps ELF text segment
            bytes: vec![0xAA; 4],
        });
        let m = Machine::new(bad);
        assert!(matches!(
            m.install(image.clone()),
            Err(MachineError::Placement(_))
        ));
    }
    {
        let mut bad = MachineConfig::new(PlatformKind::Native);
        bad.ram_size_override = Some(RAM_SIZE);
        bad.boot_blobs.push(BootBlob {
            paddr: DTB_ADDR,
            bytes: vec![1; 16],
        });
        bad.boot_blobs.push(BootBlob {
            paddr: DTB_ADDR + 8, // overlaps previous blob
            bytes: vec![2; 16],
        });
        let m = Machine::new(bad);
        assert!(matches!(
            m.install(image.clone()),
            Err(MachineError::Placement(_))
        ));
    }

    // Valid installation + fresh_reset restoration:
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.ram_size_override = Some(RAM_SIZE);
    cfg.boot_blobs.push(BootBlob {
        paddr: DTB_ADDR,
        bytes: DTB_MAGIC.to_le_bytes().to_vec(),
    });
    cfg.boot_blobs.push(BootBlob {
        paddr: PAYLOAD_ADDR,
        bytes: PAYLOAD_MAGIC.to_le_bytes().to_vec(),
    });
    cfg.boot_regs = Some(BootRegs {
        a0: 0,
        a1: DTB_ADDR,
    });
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();

    for gen in 0..2 {
        machine.resume().unwrap();
        let exit = step_until_tohost(&machine, 100);
        assert_eq!(exit, Some(0), "generation {gen} failed");
        let snap = machine.inspect().unwrap();
        assert_eq!(snap.hart.regs[20], 0, "gen {gen}: a0 == 0");
        assert_eq!(snap.hart.regs[21], DTB_ADDR, "gen {gen}: a1 == DTB_ADDR");
        assert_eq!(
            snap.hart.regs[22] as u32, DTB_MAGIC,
            "gen {gen}: DTB blob restored"
        );
        assert_eq!(
            snap.hart.regs[23] as u32, PAYLOAD_MAGIC,
            "gen {gen}: payload blob restored"
        );
        machine.request_quiesce().unwrap();
        machine.try_drain().unwrap();
        machine.fresh_reset().unwrap();
    }
}

#[test]
fn syscon_finisher_pass_fail_reset_and_fault_boundaries() {
    // 1. Direct SystemBus checks: fetch and atomics rejected, read returns 0.
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let uart = Arc::new(Mutex::new(Uart16550::new(SYSTEM_BUS_UART_BASE)));
    let bus = Arc::new(Mutex::new(SystemBus::new(ram, uart, BASE, 0x4000)));
    let mut backend = SystemBus::physical_backend(bus.clone());
    assert!(backend
        .transact(&PhysicalRequest::fetch(SYSTEM_BUS_SYSCON_BASE, PhysicalWidth::Word).unwrap())
        .is_err());
    let read_resp = backend
        .transact(&PhysicalRequest::read(SYSTEM_BUS_SYSCON_BASE, PhysicalWidth::Word).unwrap())
        .unwrap();
    assert_eq!(read_resp.read_bytes().unwrap(), &[0, 0, 0, 0]);
    let lr = AtomicRequest::load_reserved(
        SYSTEM_BUS_SYSCON_BASE,
        PhysicalWidth::Word,
        AtomicOrdering {
            aq: false,
            rl: false,
        },
    )
    .unwrap();
    assert!(ruscv_sim::physical::AtomicBackend::transact_atomic(&mut backend, &lr).is_err());

    // 2. Guest syscon writes through public Runner: PASS (0), FAIL (42), FAIL code 0 (->1), RESET (0).
    let cases = [
        (SYSCON_FINISHER_PASS, 0u32),
        ((42u32 << 16) | SYSCON_FINISHER_FAIL, 42u32),
        (SYSCON_FINISHER_FAIL, 1u32),
        (SYSCON_FINISHER_RESET, 0u32),
    ];
    for (word, expected_exit) in cases {
        let mut code = Vec::new();
        load_u32(&mut code, 5, SYSTEM_BUS_SYSCON_BASE);
        load_u32(&mut code, 6, u64::from(word));
        code.push(sw(6, 5, 0));
        code.push(jal(0, 0));
        let bytes = build_elf(&code);
        let result = ruscv_sim::load_and_run(&bytes, Some(1_000), None, None, false).unwrap();
        assert_eq!(
            result.exit_code, expected_exit,
            "syscon word {word:#x} produced unexpected exit {result:?}"
        );
        assert!(!result.timed_out);
        assert!(result.error.is_none());
    }

    // 3. Machine turn reports typed PlatformEvent::SysconPoweroff / SysconReset.
    let mut code = Vec::new();
    load_u32(&mut code, 5, SYSTEM_BUS_SYSCON_BASE);
    load_u32(&mut code, 6, u64::from(SYSCON_FINISHER_PASS));
    code.push(sw(6, 5, 0));
    let bytes = build_elf(&code);
    let machine = Machine::new(MachineConfig::new(PlatformKind::Native));
    machine
        .install(Arc::new(LoadImage::parse(&bytes).unwrap()))
        .unwrap();
    machine.resume().unwrap();
    let mut saw_poweroff = false;
    for _ in 0..16 {
        let turn = machine.step(false).unwrap();
        if turn.events().contains(&PlatformEvent::SysconPoweroff(0)) {
            saw_poweroff = true;
            break;
        }
    }
    assert!(saw_poweroff);
}

#[test]
fn uart16550a_console_continuous_tx_iir_fifo_en_thre_latch_and_loopback() {
    // 1. Unit-level NS16550A checks: IIR FIFO_EN on NO_INT, THRE latch clear on IIR read, MCR.LOOP.
    let mut uart = Uart16550::new(SYSTEM_BUS_UART_BASE);
    uart.write_reg(2, 0x01); // FCR: enable FIFO
    assert_eq!(
        uart.read_reg(2),
        0xC1,
        "idle IIR must retain FIFO_EN (0xC0)"
    );

    // Enable OUT2 + ETBEI: THRE interrupt fires, then reading IIR clears it!
    uart.write_reg(4, 0x08); // MCR: OUT2
    uart.write_reg(1, 0x02); // IER: ETBEI
    assert!(uart.interrupt_pending());
    assert_eq!(
        uart.read_reg(2),
        0xC2,
        "IIR reports FIFO_EN | TRANSMIT_EMPTY"
    );
    assert!(
        !uart.interrupt_pending(),
        "reading IIR must clear THRE interrupt latch to prevent IRQ storms"
    );
    assert_eq!(uart.read_reg(2), 0xC1);

    // MCR.LOOP -> MSR loopback & THR -> RBR loopback
    uart.write_reg(1, 0x00); // disable interrupts
    uart.write_reg(4, 0x10 | 0x08 | 0x04 | 0x02 | 0x01); // LOOP|OUT2|OUT1|RTS|DTR
    assert_eq!(
        uart.read_reg(6),
        0xF0,
        "MSR reflects DCD|RI|DSR|CTS in loopback"
    );
    uart.write_reg(0, b'K');
    assert_eq!(
        uart.read_reg(0),
        b'K',
        "THR loops back to RBR in loopback mode"
    );

    // 2. Native Platform UART prints 64 bytes while polling LSR.THRE before every byte!
    let mut code = Vec::new();
    load_u32(&mut code, 5, SYSTEM_BUS_UART_BASE);
    code.push(addi(6, 0, 0x01));
    code.push(sb(6, 5, 2)); // FCR = FIFO_ENABLE
    code.push(addi(7, 0, 64)); // count = 64 (> FIFO_DEPTH=16!)
    code.push(addi(8, 0, b'A' as i32));
    // poll LSR.THRE (bit 5 = 0x20):
    code.push(lbu(9, 5, 5));
    code.push(andi(9, 9, 0x20));
    code.push(beq(9, 0, -8)); // spin until THRE != 0
    code.push(sb(8, 5, 0)); // THR = 'A'
    code.push(addi(7, 7, -1));
    code.push(bne(7, 0, -20)); // loop 64 times
    emit_exit(&mut code, 0);

    let bytes = build_elf(&code);
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let sink = captured.clone();
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.uart_output = Some(Arc::new(move |b| sink.lock().unwrap().push(b)));
    let tmp = std::env::temp_dir().join(format!("ruscv-os-boot-uart-{}.elf", std::process::id()));
    std::fs::write(&tmp, &bytes).unwrap();
    let res = load_and_run_file_with_config(
        tmp.to_str().unwrap(),
        cfg,
        Some(10_000),
        None,
        None,
        false,
        None,
    )
    .unwrap();
    let _ = std::fs::remove_file(&tmp);
    assert_eq!(
        res.exit_code, 0,
        "64-byte THRE-polled UART write stalled: {res:?}"
    );
    assert_eq!(captured.lock().unwrap().as_slice(), &[b'A'; 64]);
}

#[test]
fn full_sbi_linux_umode_boot_lifecycle_sv39_sstc_uart_rx_and_syscon_poweroff() {
    // Synthetic M -> S (Sv39) -> U OS lifecycle:
    // - RAM = 16 MiB at 0x8000_0000; DTB blob at 0x80FF_0000; kernel payload at 0x8020_0000.
    // - M-mode firmware (`0x8000_0000`):
    //   * checks a0 == 0, reads DTB magic at 0(a1)
    //   * sets medeleg (EcallU=bit 8), mideleg (0x222), mcounteren (0x7), menvcfg.STCE (bit 63)
    //   * installs mtvec for SBI calls (EcallS -> SBI SRST writes 0x5555 to syscon 0x0010_0000)
    //   * enters S-mode kernel at 0x8020_0000 with a0/a1 preserved via mret
    // - S-mode kernel (`0x8020_0000`, installed as a BootBlob!):
    //   * builds Sv39 1 GiB identity root table at 0x8030_0000 covering 0x0000_0000..0xC000_0000
    //     (0 GiB = MMIO RW, 2 GiB = RAM RWXU) and enables Sv39 via satp + sfence.vma
    //   * prints "OSBOOT:" (24 bytes via UART polling LSR.THRE)
    //   * configures PLIC ctx 1 source 10 + UART ERBFI + OUT2
    //   * arms stimecmp = time + 200, enables SIE & STIE|SEIE, waits for Sstc STIP
    //   * sets scounteren = 0x7, enters U-mode at 0x8020_0400 via sret (SPP=0)
    // - U-mode process (`0x8020_0400`):
    //   * executes rdtime, invokes EcallU (delegated to S-mode stvec!)
    // - S-mode stvec (`0x8020_0200`):
    //   * on STIP (scause = (1<<63)|5): sets x20 = 1, disarms stimecmp, sret
    //   * on EcallU (scause = 8): sets x21 = 1, enters WFI waiting for UART RX byte 'q' from --console channel
    //   * on SEIP (scause = (1<<63)|9): claims PLIC ctx 1, reads RBR ('q'), completes PLIC,
    //     prints "OK\n", invokes S-mode ecall (SBI SRST -> M-mode mtvec -> syscon 0x5555 poweroff!)
    const RAM_SIZE: usize = 16 * 1024 * 1024;
    const DTB_ADDR: u64 = BASE + 0x00FF_0000;
    const KERNEL_ADDR: u64 = BASE + 0x0020_0000;
    const S_VEC_ADDR: u64 = KERNEL_ADDR + 0x400;
    const U_PROC_ADDR: u64 = BASE + 0x0040_0000;
    const PT_ADDR: u64 = BASE + 0x0030_0000;
    const L1_ADDR: u64 = PT_ADDR + 0x1000;
    const M_VEC_ADDR: u64 = BASE + 0x200;
    const DTB_MAGIC: u32 = 0xEDFE_0DD0;

    // --- Build M-mode OpenSBI-like firmware ELF ---
    let mut fw = vec![0u32; 0xC0];
    let mut m_entry = Vec::new();
    // Verify a0 == 0 and *(u32*)a1 == DTB_MAGIC
    m_entry.push(bne(10, 0, 80)); // fail
    m_entry.push(lw(5, 11, 0));
    load_u32(&mut m_entry, 6, u64::from(DTB_MAGIC));
    // Sign-extend 32-bit lw vs load_u32: compare low 32 bits via slli 32; srli 32
    m_entry.push(slli(5, 5, 32));
    m_entry.push(srli(5, 5, 32));
    m_entry.push(bne(5, 6, 56)); // fail
    load_u32(&mut m_entry, 5, M_VEC_ADDR);
    m_entry.push(csrrw(0, CSR_MTVEC, 5));
    // medeleg: EcallU (bit 8)
    load_u32(&mut m_entry, 5, 1 << 8);
    m_entry.push(csrrw(0, CSR_MEDELEG, 5));
    // mideleg: SSIP | STIP | SEIP (0x222)
    load_u32(&mut m_entry, 5, 0x222);
    m_entry.push(csrrw(0, CSR_MIDELEG, 5));
    // mcounteren = 0x7 (CY | TM | IR)
    m_entry.push(addi(5, 0, 0x7));
    m_entry.push(csrrw(0, CSR_MCOUNTEREN, 5));
    // menvcfg.STCE = 1 (bit 63)
    m_entry.push(addi(5, 0, 1));
    m_entry.push(slli(5, 5, 63));
    m_entry.push(csrrw(0, CSR_MENVCFG, 5));
    // Enter S-mode at KERNEL_ADDR with a0/a1 intact (MPP = S = 1 << 11)
    load_u32(&mut m_entry, 5, 1 << 11);
    m_entry.push(csrrw(0, CSR_MSTATUS, 5));
    load_u32(&mut m_entry, 5, KERNEL_ADDR);
    m_entry.push(csrrw(0, CSR_MEPC, 5));
    m_entry.push(MRET);
    // fail path:
    load_u32(&mut m_entry, 5, SYSTEM_BUS_SYSCON_BASE);
    load_u32(
        &mut m_entry,
        6,
        (10u64 << 16) | u64::from(SYSCON_FINISHER_FAIL),
    );
    m_entry.push(sw(6, 5, 0));
    fw[..m_entry.len()].copy_from_slice(&m_entry);

    // M-mode SBI handler (mtvec at BASE + 0x200): expects mcause == 9 (EcallS)
    // and writes FINISHER_PASS (0x5555) to syscon 0x0010_0000!
    let mut m_vec = Vec::new();
    m_vec.push(csrrs(5, CSR_MCAUSE, 0));
    m_vec.push(addi(6, 0, 9));
    m_vec.push(bne(5, 6, 24)); // fail
    load_u32(&mut m_vec, 5, SYSTEM_BUS_SYSCON_BASE);
    load_u32(&mut m_vec, 6, u64::from(SYSCON_FINISHER_PASS));
    m_vec.push(sw(6, 5, 0));
    m_vec.push(jal(0, 0));
    // fail:
    load_u32(&mut m_vec, 5, SYSTEM_BUS_SYSCON_BASE);
    load_u32(
        &mut m_vec,
        6,
        (11u64 << 16) | u64::from(SYSCON_FINISHER_FAIL),
    );
    m_vec.push(sw(6, 5, 0));
    fw[0x80..0x80 + m_vec.len()].copy_from_slice(&m_vec);

    // --- Build S-mode kernel blob at KERNEL_ADDR ---
    let mut kernel = vec![0u32; 0x180]; // 0x000..0x600
    let mut s_entry = Vec::new();
    // 1. Build 2-level Sv39 page table at PT_ADDR / L1_ADDR:
    //    root[0] -> 0x0000_0000 1 GiB (V|R|W|A|D = 0xC7) for MMIO (syscon, CLINT, PLIC, UART)
    //    root[2] -> pointer to L1_ADDR (V = 1)
    //      l1[0] -> 0x8000_0000 2 MiB (V|R|W|X|A|D = 0xCF, U=0) firmware
    //      l1[1] -> 0x8020_0000 2 MiB (V|R|W|X|A|D = 0xCF, U=0) S-mode kernel
    //      l1[2] -> 0x8040_0000 2 MiB (V|R|W|X|U|A|D = 0xDF, U=1) U-mode process
    load_u32(&mut s_entry, 5, PT_ADDR);
    s_entry.push(addi(6, 0, 0xC7));
    s_entry.push(sd(6, 5, 0));
    load_u32(&mut s_entry, 6, L1_ADDR);
    s_entry.push(srli(6, 6, 12));
    s_entry.push(slli(6, 6, 10));
    s_entry.push(ori(6, 6, 0x01)); // non-leaf V=1
    s_entry.push(sd(6, 5, 16)); // root[2] = offset 16
    load_u32(&mut s_entry, 7, L1_ADDR);
    load_u32(&mut s_entry, 6, 0x80000); // PPN of 0x8000_0000
    s_entry.push(slli(6, 6, 10));
    s_entry.push(ori(6, 6, 0xCF)); // U=0
    s_entry.push(sd(6, 7, 0));
    load_u32(&mut s_entry, 6, 0x80200); // PPN of 0x8020_0000
    s_entry.push(slli(6, 6, 10));
    s_entry.push(ori(6, 6, 0xCF)); // U=0 (S-mode kernel!)
    s_entry.push(sd(6, 7, 8));
    load_u32(&mut s_entry, 6, 0x80400); // PPN of 0x8040_0000
    s_entry.push(slli(6, 6, 10));
    s_entry.push(ori(6, 6, 0xDF)); // U=1 (U-mode process!)
    s_entry.push(sd(6, 7, 16));
    // Enable Sv39: satp = (8 << 60) | (PT_ADDR >> 12)
    s_entry.push(srli(6, 5, 12));
    s_entry.push(addi(7, 0, 8));
    s_entry.push(slli(7, 7, 60));
    s_entry.push(or(6, 6, 7));
    s_entry.push(csrrw(0, CSR_SATP, 6));
    s_entry.push(SFENCE_VMA);
    // Install stvec
    load_u32(&mut s_entry, 5, S_VEC_ADDR);
    s_entry.push(csrrw(0, CSR_STVEC, 5));
    // 2. Configure UART FIFO + OUT2 + ERBFI, and print "BOOT:0123456789ABCDEF\n" (22 bytes)
    load_u32(&mut s_entry, 5, SYSTEM_BUS_UART_BASE);
    s_entry.push(addi(6, 0, 0x01));
    s_entry.push(sb(6, 5, 2)); // FCR = FIFO_ENABLE
    s_entry.push(addi(6, 0, 0x08));
    s_entry.push(sb(6, 5, 4)); // MCR = OUT2
    s_entry.push(addi(6, 0, 0x01));
    s_entry.push(sb(6, 5, 1)); // IER = ERBFI
    for &ch in b"BOOT:0123456789ABCDEF\n" {
        s_entry.push(lbu(7, 5, 5));
        s_entry.push(andi(7, 7, 0x20));
        s_entry.push(beq(7, 0, -8));
        s_entry.push(addi(6, 0, ch as i32));
        s_entry.push(sb(6, 5, 0));
    }
    // 3. Configure PLIC ctx 1 for UART source 10
    load_u32(
        &mut s_entry,
        5,
        PLIC_PRIORITY_BASE + 4 * u64::from(SYSTEM_BUS_PLIC_UART_SOURCE),
    );
    s_entry.push(addi(6, 0, 1));
    s_entry.push(sw(6, 5, 0));
    load_u32(&mut s_entry, 5, PLIC_ENABLE_CTX1);
    s_entry.push(addi(6, 0, 1 << SYSTEM_BUS_PLIC_UART_SOURCE));
    s_entry.push(sw(6, 5, 0));
    load_u32(&mut s_entry, 5, PLIC_THRESHOLD_CTX1);
    s_entry.push(sw(0, 5, 0));
    // 4. Arm Sstc timer (stimecmp = time + 500), enable STIE | SEIE and SIE, wait for STIP
    s_entry.push(csrrs(6, CSR_TIME, 0));
    s_entry.push(addi(6, 6, 500));
    s_entry.push(csrrw(0, CSR_STIMECMP, 6));
    load_u32(&mut s_entry, 5, (1 << 5) | (1 << 9));
    s_entry.push(csrrw(0, CSR_SIE, 5));
    s_entry.push(addi(5, 0, 1 << 1)); // SIE
    s_entry.push(csrrs(0, CSR_SSTATUS, 5));
    s_entry.push(WFI); // wakes on Sstc STIP -> s_vec sets x20 = 1
                       // 5. Drop to U-mode at U_PROC_ADDR with scounteren = 0x7
    s_entry.push(addi(5, 0, 0x7));
    s_entry.push(csrrw(0, CSR_SCOUNTEREN, 5));
    load_u32(&mut s_entry, 5, U_PROC_ADDR);
    s_entry.push(csrrw(0, CSR_SEPC, 5));
    load_u32(&mut s_entry, 5, 1 << 8); // clear SPP -> U-mode
    s_entry.push(csrrc(0, CSR_SSTATUS, 5));
    s_entry.push(SRET);
    assert!(s_entry.len() <= 0x100, "s_entry overflowed 0x400 bytes");
    kernel[..s_entry.len()].copy_from_slice(&s_entry);

    // S-mode stvec at KERNEL_ADDR + 0x400 (word offset 0x100):
    //   - scause == (1<<63)|5 (STIP): x20 = 1, stimecmp = -1, sret
    //   - scause == 8 (EcallU): x21 = 1, enable SIE, WFI loop waiting for UART RX 'q'
    //   - scause == (1<<63)|9 (SEIP): claim PLIC ctx 1, read RBR, complete PLIC,
    //     if byte == 'q', print "OK\n", invoke SBI SRST (ECALL from S-mode -> M-mode!)
    let mut s_vec = Vec::new();
    s_vec.push(csrrs(5, CSR_SCAUSE, 0));
    // Check STIP:
    s_vec.push(addi(6, 0, 1));
    s_vec.push(slli(6, 6, 63));
    s_vec.push(ori(6, 6, 5));
    let br_not_stip = s_vec.len();
    s_vec.push(0); // placeholder bne(5, 6, ...)
    s_vec.push(addi(20, 0, 1));
    s_vec.push(addi(6, 0, -1));
    s_vec.push(csrrw(0, CSR_STIMECMP, 6));
    s_vec.push(SRET);

    let check_ecall_u = s_vec.len();
    s_vec[br_not_stip] = bne(5, 6, ((check_ecall_u - br_not_stip) * 4) as i32);
    s_vec.push(addi(6, 0, 8));
    let br_not_ecall_u = s_vec.len();
    s_vec.push(0); // placeholder bne(5, 6, ...)
    s_vec.push(addi(21, 0, 1));
    // Enable SIE and wait in WFI until SEIP delivers console RX byte:
    s_vec.push(addi(6, 0, 1 << 1));
    s_vec.push(csrrs(0, CSR_SSTATUS, 6));
    s_vec.push(WFI);
    s_vec.push(jal(0, -4)); // stay waiting if woken spuriously

    let check_seip = s_vec.len();
    s_vec[br_not_ecall_u] = bne(5, 6, ((check_seip - br_not_ecall_u) * 4) as i32);
    s_vec.push(addi(6, 0, 1));
    s_vec.push(slli(6, 6, 63));
    s_vec.push(ori(6, 6, 9));
    let br_not_seip = s_vec.len();
    s_vec.push(0); // placeholder bne(5, 6, ...)
                   // Claim PLIC ctx 1:
    load_u32(&mut s_vec, 7, PLIC_CLAIM_CTX1);
    s_vec.push(lw(8, 7, 0)); // claimed source ID (10)
    load_u32(&mut s_vec, 9, SYSTEM_BUS_UART_BASE);
    s_vec.push(lbu(22, 9, 0)); // read RBR -> x22
    s_vec.push(sw(8, 7, 0)); // complete PLIC ctx 1
    s_vec.push(addi(6, 0, b'q' as i32));
    let br_not_q = s_vec.len();
    s_vec.push(0); // placeholder bne(22, 6, ...)
    for &ch in b"OK\n" {
        s_vec.push(addi(6, 0, ch as i32));
        s_vec.push(sb(6, 9, 0));
    }
    s_vec.push(ECALL); // SBI SRST -> M-mode mtvec -> syscon 0x5555!

    let return_s = s_vec.len();
    s_vec[br_not_q] = bne(22, 6, ((return_s - br_not_q) * 4) as i32);
    s_vec.push(SRET);

    let fail_s = s_vec.len();
    s_vec[br_not_seip] = bne(5, 6, ((fail_s - br_not_seip) * 4) as i32);
    load_u32(&mut s_vec, 5, SYSTEM_BUS_SYSCON_BASE);
    load_u32(
        &mut s_vec,
        6,
        (12u64 << 16) | u64::from(SYSCON_FINISHER_FAIL),
    );
    s_vec.push(sw(6, 5, 0));
    assert!(s_vec.len() <= 0x80, "s_vec overflowed 0x200 bytes");
    kernel[0x100..0x100 + s_vec.len()].copy_from_slice(&s_vec);

    // U-mode process blob at U_PROC_ADDR (separate U=1 2 MiB page!):
    let u_proc = [
        csrrs(23, CSR_TIME, 0), // rdtime in U-mode (gated by mcounteren & scounteren)
        ECALL,                  // delegated to S-mode stvec!
        jal(0, 0),
    ];

    let fw_elf = build_elf(&fw);
    let kernel_bytes: Vec<u8> = kernel.iter().flat_map(|w| w.to_le_bytes()).collect();
    let u_proc_bytes: Vec<u8> = u_proc.iter().flat_map(|w| w.to_le_bytes()).collect();
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let sink = captured.clone();

    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.ram_size_override = Some(RAM_SIZE);
    cfg.boot_blobs.push(BootBlob {
        paddr: DTB_ADDR,
        bytes: DTB_MAGIC.to_le_bytes().to_vec(),
    });
    cfg.boot_blobs.push(BootBlob {
        paddr: KERNEL_ADDR,
        bytes: kernel_bytes,
    });
    cfg.boot_blobs.push(BootBlob {
        paddr: U_PROC_ADDR,
        bytes: u_proc_bytes,
    });
    cfg.boot_regs = Some(BootRegs {
        a0: 0,
        a1: DTB_ADDR,
    });
    cfg.uart_output = Some(Arc::new(move |b| sink.lock().unwrap().push(b)));

    let (tx, rx) = std::sync::mpsc::channel::<u8>();
    // Send 'x' (ignored by kernel) followed by 'q' (triggers OK\n + SBI SRST -> syscon poweroff)
    let feeder = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        let _ = tx.send(b'x');
        std::thread::sleep(std::time::Duration::from_millis(20));
        let _ = tx.send(b'q');
    });

    let tmp = std::env::temp_dir().join(format!("ruscv-os-boot-full-{}.elf", std::process::id()));
    std::fs::write(&tmp, &fw_elf).unwrap();
    let result = load_and_run_file_with_config_and_rx(
        tmp.to_str().unwrap(),
        cfg,
        Some(500_000),
        None,
        None,
        false,
        None,
        Some(rx),
    )
    .unwrap();
    let _ = std::fs::remove_file(&tmp);
    let _ = feeder.join();

    assert_eq!(
        result.exit_code, 0,
        "full M->S(Sv39)->U OS lifecycle failed: {result:?}"
    );
    assert!(!result.timed_out);
    assert!(result.error.is_none());
    let output = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    assert_eq!(output, "BOOT:0123456789ABCDEF\nOK\n");
}

#[test]
fn mcountinhibit_is_read_only_zero_and_raw_binary_boots() {
    // OpenSBI probes `mcountinhibit` (0x320) to detect Privileged v1.11+ before
    // probing `menvcfg` (v1.12) and enabling `menvcfg.STCE`. Verify it reads 0
    // and ignores writes without trapping, and verify `LoadImage::from_raw_binary`
    // executes directly from `0x8000_0000`.
    const CSR_MCOUNTINHIBIT: u32 = 0x320;
    let mut code = Vec::new();
    code.push(addi(5, 0, -1));
    code.push(csrrw(0, CSR_MCOUNTINHIBIT, 5));
    code.push(csrrs(6, CSR_MCOUNTINHIBIT, 0));
    // Exit via syscon PASS (0) if mcountinhibit == 0, else FAIL (9).
    let br_fail = code.len();
    code.push(0);
    load_u32(&mut code, 7, SYSTEM_BUS_SYSCON_BASE);
    load_u32(&mut code, 8, u64::from(SYSCON_FINISHER_PASS));
    code.push(sw(8, 7, 0));
    code.push(jal(0, 0));
    let fail_idx = code.len();
    code[br_fail] = bne(6, 0, ((fail_idx - br_fail) * 4) as i32);
    load_u32(&mut code, 7, SYSTEM_BUS_SYSCON_BASE);
    load_u32(&mut code, 8, (9u64 << 16) | u64::from(SYSCON_FINISHER_FAIL));
    code.push(sw(8, 7, 0));
    code.push(jal(0, 0));

    let raw_bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert!(LoadImage::from_raw_binary(BASE, BASE, &[]).is_err());
    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &raw_bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.ram_size_override = Some(0x10000);
    let result = ruscv_sim::load_and_run_image_with_config_and_rx(
        image,
        cfg,
        Some(1_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(result.exit_code, 0, "raw binary boot failed: {result:?}");
    assert!(!result.timed_out);
    assert!(result.error.is_none());
}

#[test]
fn simple_memory_reservation_bookkeeping_scales_across_large_bss_clear() {
    use ruscv_sim::memory::MemoryInterface;
    use ruscv_sim::physical::{AtomicBackend, NativeRamBackend};

    // Regression test for quadratic BTreeMap::retain in CommittedWriteBookkeeping:
    // after one LR enables reservation tracking, clearing 64 KiB of sequential
    // 8-byte stores (8192 disjoint intervals) must complete rapidly in O(N log N).
    let mem = Arc::new(Mutex::new(SimpleMemory::new(128 * 1024)));
    let mut backend = NativeRamBackend::new(mem.clone(), 0, 128 * 1024);
    let lr = AtomicRequest::load_reserved(
        0,
        PhysicalWidth::Word,
        AtomicOrdering {
            aq: false,
            rl: false,
        },
    )
    .unwrap();
    let _ = backend.transact_atomic(&lr).unwrap();
    let start = std::time::Instant::now();
    {
        let mut guard = mem.lock().unwrap();
        for i in 0..8192u64 {
            guard.write_dword(i * 8, i).unwrap();
        }
    }
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "sequential writes after LR took too long: {:?}",
        start.elapsed()
    );
    assert_eq!(mem.lock().unwrap().read_dword(8191 * 8).unwrap(), 8191);
}

#[test]
fn console_rx_backpressures_burst_larger_than_uart_fifo() {
    // Regression test: piping a burst larger than NS16550A FIFO_DEPTH (16 bytes)
    // into `--console` RX must backpressure instead of overflowing rx_fifo and
    // dropping bytes with LSR.OE.
    let payload = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKL";
    assert_eq!(payload.len(), 48);

    let mut code = Vec::new();
    load_u32(&mut code, 5, SYSTEM_BUS_UART_BASE);
    // Enable FIFO (FCR = 0x01)
    code.push(addi(6, 0, 0x01));
    code.push(sb(6, 5, 2));
    // x10 = remaining count = 48
    code.push(addi(10, 0, payload.len() as i32));
    // loop:
    let loop_idx = code.len();
    code.push(lbu(7, 5, 5)); // LSR
    code.push(andi(8, 7, 0x02)); // LSR.OE
    let br_oe = code.len();
    code.push(0); // bne x8, x0, fail
    code.push(andi(8, 7, 0x01)); // LSR.DR
    let back_to_loop = -(((code.len() - loop_idx) * 4) as i32);
    code.push(beq(8, 0, back_to_loop));
    code.push(lbu(9, 5, 0)); // RBR
    code.push(sb(9, 5, 0)); // echo to THR
    code.push(addi(10, 10, -1));
    let loop_again = -(((code.len() - loop_idx) * 4) as i32);
    code.push(bne(10, 0, loop_again));
    // Done: poweroff PASS
    load_u32(&mut code, 11, SYSTEM_BUS_SYSCON_BASE);
    load_u32(&mut code, 12, u64::from(SYSCON_FINISHER_PASS));
    code.push(sw(12, 11, 0));
    code.push(jal(0, 0));
    // fail (OE set):
    let fail_idx = code.len();
    code[br_oe] = bne(8, 0, ((fail_idx - br_oe) * 4) as i32);
    load_u32(&mut code, 11, SYSTEM_BUS_SYSCON_BASE);
    load_u32(
        &mut code,
        12,
        (2u64 << 16) | u64::from(SYSCON_FINISHER_FAIL),
    );
    code.push(sw(12, 11, 0));
    code.push(jal(0, 0));

    let raw_bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &raw_bytes).unwrap());
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let sink = captured.clone();
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.ram_size_override = Some(0x10000);
    cfg.uart_output = Some(Arc::new(move |b| sink.lock().unwrap().push(b)));

    let (tx, rx) = std::sync::mpsc::channel();
    for &b in payload {
        tx.send(b).unwrap();
    }
    drop(tx);

    let result = ruscv_sim::load_and_run_image_with_config_and_rx(
        image,
        cfg,
        Some(50_000),
        None,
        None,
        false,
        None,
        Some(rx),
    )
    .unwrap();
    assert_eq!(result.exit_code, 0, "console RX burst failed: {result:?}");
    assert!(!result.timed_out);
    assert!(result.error.is_none());
    assert_eq!(captured.lock().unwrap().as_slice(), payload);
}
