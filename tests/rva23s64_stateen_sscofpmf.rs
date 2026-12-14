#![allow(dead_code)]
mod common;

use common::public_elf::{self as elf, addi, lui, ori, sd, slli, BASE, TOHOST};
use ruscv_sim::csr::{machine, mhpmevent, mstatus, stateen, supervisor, unprivileged, LCOFI_BIT};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::load_and_run_image_with_config_and_rx;
use ruscv_sim::ext::oracle::is_base_csr_occupied_with_capabilities;
use ruscv_sim::ext::{
    CompositionRoute, ContextStatusClass, CsrAccessContext, CsrRange, CsrWriteOutcome,
    ExtensionClass, ExtensionConfigError, ExtensionDescriptor, ExtensionExecError,
    ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction, ExtensionRegistry,
    ExtensionState, IsaExtension, TransactionBudget,
};
use ruscv_sim::isa::{IsaProfile, MaxPagingMode, PmpEntries};
use ruscv_sim::machine::{Machine, MachineConfig, MachineError, PlatformKind};
use ruscv_sim::memory::SimpleMemory;
use ruscv_sim::{RiscVSimulator, RiscvCore};
use std::process::Command;
use std::sync::{Arc, Mutex};

fn csrr(rd: u8, csr: u16) -> u32 {
    (u32::from(csr) << 20) | (0b010 << 12) | (u32::from(rd) << 7) | 0x73
}

fn csrw(csr: u16, rs1: u8) -> u32 {
    (u32::from(csr) << 20) | (u32::from(rs1) << 15) | (0b001 << 12) | 0x73
}

fn csrs(csr: u16, rs1: u8) -> u32 {
    (u32::from(csr) << 20) | (u32::from(rs1) << 15) | (0b010 << 12) | 0x73
}

fn csrc(csr: u16, rs1: u8) -> u32 {
    (u32::from(csr) << 20) | (u32::from(rs1) << 15) | (0b011 << 12) | 0x73
}

fn beq(rs1: u8, rs2: u8, offset: i32) -> u32 {
    let imm = offset as u32;
    let b12 = (imm >> 12) & 1;
    let b11 = (imm >> 11) & 1;
    let b10_5 = (imm >> 5) & 0x3f;
    let b4_1 = (imm >> 1) & 0xf;
    (b12 << 31)
        | (b10_5 << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (b4_1 << 8)
        | (b11 << 7)
        | 0x63
}

fn bne(rs1: u8, rs2: u8, offset: i32) -> u32 {
    let imm = offset as u32;
    let b12 = (imm >> 12) & 1;
    let b11 = (imm >> 11) & 1;
    let b10_5 = (imm >> 5) & 0x3f;
    let b4_1 = (imm >> 1) & 0xf;
    (b12 << 31)
        | (b10_5 << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (1 << 12)
        | (b4_1 << 8)
        | (b11 << 7)
        | 0x63
}

fn jal(rd: u8, offset: i32) -> u32 {
    let imm = offset as u32;
    let b20 = (imm >> 20) & 1;
    let b10_1 = (imm >> 1) & 0x3ff;
    let b11 = (imm >> 11) & 1;
    let b19_12 = (imm >> 12) & 0xff;
    (b20 << 31) | (b10_1 << 21) | (b11 << 20) | (b19_12 << 12) | (u32::from(rd) << 7) | 0x6f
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

fn fence() -> u32 {
    0x0FF0_000F
}

fn nop() -> u32 {
    0x0000_0013
}

fn push_li64(code: &mut Vec<u32>, rd: u8, val: u64) {
    let sval = val as i64;
    if (-2048..=2047).contains(&sval) {
        code.push(addi(rd, 0, sval as i32));
        return;
    }
    if i64::from(val as i32) == sval {
        let lo32 = val as i32;
        let hi20 = ((lo32.wrapping_add(0x800) >> 12) as u32) & 0xfffff;
        let lo12 = (lo32 << 20) >> 20;
        code.push(lui(rd, hi20));
        if lo12 != 0 {
            code.push(addi(rd, rd, lo12));
        }
        return;
    }
    let hi32 = (val >> 32) as u32;
    let hi20 = (hi32.wrapping_add(0x800) >> 12) & 0xfffff;
    let lo12 = ((hi32 as i32) << 20) >> 20;
    code.push(lui(rd, hi20));
    code.push(addi(rd, rd, lo12));
    let lo32 = val as u32;
    code.push(slli(rd, rd, 11));
    code.push(ori(rd, rd, ((lo32 >> 21) & 0x7ff) as i32));
    code.push(slli(rd, rd, 11));
    code.push(ori(rd, rd, ((lo32 >> 10) & 0x7ff) as i32));
    code.push(slli(rd, rd, 10));
    code.push(ori(rd, rd, (lo32 & 0x3ff) as i32));
}

fn push_halt_tohost(code: &mut Vec<u32>, payload: u64) {
    push_li64(code, 30, TOHOST);
    push_li64(code, 31, payload);
    code.push(sd(31, 30, 0));
    code.push(jal(0, 0));
}

#[test]
fn simulator_capability_defaults_and_opt_in() {
    for isa in [
        IsaProfile::Rv64ima,
        IsaProfile::Rv64imac,
        IsaProfile::Rv64imafd,
        IsaProfile::Rv64imafdc,
        IsaProfile::Rva23Scalar,
        IsaProfile::Rva23U64,
    ] {
        assert!(!isa.default_ssstateen());
        assert!(!isa.default_sscofpmf());
        let sim = RiscVSimulator::new_with_isa(0x4000, isa);
        assert!(!sim.ssstateen());
        assert!(!sim.sscofpmf());
    }

    let sim = RiscVSimulator::new_with_rva23s64_capabilities(
        0x4000,
        IsaProfile::Rva23Scalar,
        Some(MaxPagingMode::Sv57),
        PmpEntries::Sixteen,
        Some(true),
        true,
        true,
        true,
        true,
        Vec::new(),
    )
    .expect("build simulator with all M3 capabilities");
    assert!(sim.svinval());
    assert!(sim.svnapot());
    assert!(sim.ssstateen());
    assert!(sim.sscofpmf());
}

fn build_stateen_guest_elf() -> Vec<u8> {
    // M-mode trap handler at [1]:
    // - on cause == 2 (IllegalInstruction): x20 += 1, mepc += 4, mret
    // - on cause == 8 or 9 (ecall U/S): set MPP=3 (M-mode), mepc += 4, mret
    let mut code: Vec<u32> = Vec::new();
    code.push(jal(0, 0)); // [0] patched to main_idx
    let trap_idx = code.len();
    code.push(csrr(21, machine::MCAUSE));
    code.push(addi(22, 0, 2));
    let bne_ecall_idx = code.len();
    code.push(bne(21, 22, 0));
    code.push(addi(20, 20, 1));
    code.push(csrr(23, machine::MEPC));
    code.push(addi(23, 23, 4));
    code.push(csrw(machine::MEPC, 23));
    code.push(mret());

    let ecall_idx = code.len();
    let ecall_off = ((ecall_idx as i32) - (bne_ecall_idx as i32)) * 4;
    code[bne_ecall_idx] = bne(21, 22, ecall_off);
    push_li64(&mut code, 24, mstatus::MPP);
    code.push(csrs(machine::MSTATUS, 24));
    code.push(csrr(23, machine::MEPC));
    code.push(addi(23, 23, 4));
    code.push(csrw(machine::MEPC, 23));
    code.push(mret());

    let fail_idx = code.len();
    push_halt_tohost(&mut code, 3);

    let main_idx = code.len();
    code[0] = jal(0, (main_idx as i32) * 4);
    push_li64(&mut code, 5, BASE + (trap_idx as u64) * 4);
    code.push(csrw(machine::MTVEC, 5));
    code.push(addi(20, 0, 0));

    // Check mstateen0 reset == 0, write -1 -> SE0 | ENVCFG, mstateen1..3 -> 0
    code.push(csrr(6, machine::MSTATEEN0));
    code.push(bne(6, 0, ((fail_idx as i32) - (code.len() as i32)) * 4));
    code.push(addi(5, 0, -1));
    code.push(csrw(machine::MSTATEEN0, 5));
    code.push(csrw(machine::MSTATEEN1, 5));
    code.push(csrr(6, machine::MSTATEEN0));
    push_li64(&mut code, 7, stateen::SE0 | stateen::ENVCFG);
    code.push(bne(6, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));
    code.push(csrr(6, machine::MSTATEEN1));
    code.push(bne(6, 0, ((fail_idx as i32) - (code.len() as i32)) * 4));

    // Clear mstateen0 = 0, verify M-mode can still read sstateen0 and write/read senvcfg.
    code.push(csrw(machine::MSTATEEN0, 0));
    code.push(addi(5, 0, 1));
    code.push(csrw(supervisor::SENVCFG, 5));
    code.push(csrr(6, supervisor::SENVCFG));
    code.push(bne(6, 5, ((fail_idx as i32) - (code.len() as i32)) * 4));
    code.push(csrr(6, supervisor::SSTATEEN0));
    code.push(bne(6, 0, ((fail_idx as i32) - (code.len() as i32)) * 4));

    // Enter S-mode with mstateen0 = 0: sstateen0, sstateen1, senvcfg must all trap (3 traps).
    push_li64(&mut code, 5, mstatus::MPP);
    code.push(csrc(machine::MSTATUS, 5));
    push_li64(&mut code, 5, 1 << mstatus::MPP_SHIFT);
    code.push(csrs(machine::MSTATUS, 5));
    let s1_patch_idx = code.len();
    push_li64(&mut code, 5, BASE); // placeholder, replaced below
    let s1_pc_off = s1_patch_idx;
    let _ = s1_pc_off;
    // Actually use a known fixed offset by overwriting `code` from a second pass:
    // simpler to write `csrr` after setting mepc via jal/auipc!
    // Use `jal x5, 8`? Let's compute exact address since push_li64 length is deterministic!
    code.truncate(s1_patch_idx);
    // Reserve 16 words before s1? Even simpler: compute s1 address after building, or use auipc!
    // auipc x5, 0; addi x5, x5, 16; csrw mepc, x5; mret
    code.push(0x0000_0297); // auipc x5, 0
    code.push(addi(5, 5, 16));
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());
    // Now in S-mode:
    code.push(csrr(6, supervisor::SSTATEEN0)); // trap #1
    code.push(csrr(6, supervisor::SSTATEEN1)); // trap #2
    code.push(csrr(6, supervisor::SENVCFG)); // trap #3
    code.push(ecall()); // elevate back to M-mode
    code.push(addi(7, 0, 3));
    code.push(bne(20, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));

    // Enable mstateen0.SE0 only: sstateen0 succeeds in S-mode, sstateen1 & senvcfg trap (+2 => 5).
    push_li64(&mut code, 5, stateen::SE0);
    code.push(csrw(machine::MSTATEEN0, 5));
    push_li64(&mut code, 5, mstatus::MPP);
    code.push(csrc(machine::MSTATUS, 5));
    push_li64(&mut code, 5, 1 << mstatus::MPP_SHIFT);
    code.push(csrs(machine::MSTATUS, 5));
    code.push(0x0000_0297); // auipc x5, 0
    code.push(addi(5, 5, 16));
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());
    // In S-mode:
    code.push(csrr(6, supervisor::SSTATEEN0)); // succeeds
    code.push(csrr(6, supervisor::SSTATEEN1)); // trap #4
    code.push(csrr(6, supervisor::SENVCFG)); // trap #5
    code.push(ecall());
    code.push(addi(7, 0, 5));
    code.push(bne(20, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));

    // Enable mstateen0 = SE0 | ENVCFG: senvcfg succeeds in S-mode, traps in U-mode (+1 => 6).
    push_li64(&mut code, 5, stateen::SE0 | stateen::ENVCFG);
    code.push(csrw(machine::MSTATEEN0, 5));
    push_li64(&mut code, 5, mstatus::MPP);
    code.push(csrc(machine::MSTATUS, 5));
    push_li64(&mut code, 5, 1 << mstatus::MPP_SHIFT);
    code.push(csrs(machine::MSTATUS, 5));
    code.push(0x0000_0297);
    code.push(addi(5, 5, 16));
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());
    // In S-mode: senvcfg succeeds, then drop to U-mode via sret!
    code.push(csrr(6, supervisor::SENVCFG));
    code.push(addi(7, 0, 1));
    code.push(bne(6, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));
    push_li64(&mut code, 5, mstatus::SPP);
    code.push(csrc(supervisor::SSTATUS, 5));
    code.push(0x0000_0297);
    code.push(addi(5, 5, 16));
    code.push(csrw(supervisor::SEPC, 5));
    code.push(sret());
    // In U-mode: senvcfg & sstateen0 trap (+2 => 8)
    code.push(csrr(6, supervisor::SENVCFG)); // trap #6
    code.push(csrr(6, supervisor::SSTATEEN0)); // trap #7
    code.push(ecall());
    code.push(addi(7, 0, 7));
    code.push(bne(20, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));

    push_halt_tohost(&mut code, 1);
    elf::elf_with_signature(&code, 0, BASE, Some(TOHOST), None, 0x10000)
}

fn build_sscofpmf_guest_elf() -> Vec<u8> {
    // Tests:
    // 1. scountovf write traps (RO), M-mode scountovf ignores mcounteren, S-mode masks by mcounteren
    // 2. FENCE counting + MINH/SINH/UINH across M->S->U
    // 3. Overflow 0xFFFF_FFFF_FFFF_FFFF -> 0 sets OF & LCOFIP, fires M-mode LCOFI (0x8000...000D)
    // 4. Delegated LCOFI fires in S-mode (scause = 0x8000...000D) and sip.LCOFIP can be cleared
    // 5. Repeat overflow with OF=1 wraps without setting LCOFIP
    // 6. Priority: STI outranks LCOFI when both are pending & enabled
    let mut code: Vec<u32> = Vec::new();
    code.push(jal(0, 0)); // [0] -> main_idx

    // M-mode trap handler at [1]:
    // - Interrupt (bit 63 set): record mcause into x25, clear pending mip bit, clear MPIE
    // - IllegalInstruction (2): x20 += 1, mepc += 4
    // - Ecall (8 or 9): elevate MPP=3, mepc += 4
    let mtrap_idx = code.len();
    code.push(csrr(21, machine::MCAUSE));
    // Check MSB < 0 -> interrupt if (x21 < 0) via blt x21, x0
    let blt_irq_idx = code.len();
    code.push(0); // placeholder for blt x21, x0
    code.push(addi(22, 0, 2));
    let bne_ecall_idx = code.len();
    code.push(bne(21, 22, 0));
    code.push(addi(20, 20, 1));
    code.push(csrr(23, machine::MEPC));
    code.push(addi(23, 23, 4));
    code.push(csrw(machine::MEPC, 23));
    code.push(mret());

    let ecall_idx = code.len();
    code[bne_ecall_idx] = bne(21, 22, ((ecall_idx as i32) - (bne_ecall_idx as i32)) * 4);
    push_li64(&mut code, 24, mstatus::MPP);
    code.push(csrs(machine::MSTATUS, 24));
    code.push(csrr(23, machine::MEPC));
    code.push(addi(23, 23, 4));
    code.push(csrw(machine::MEPC, 23));
    code.push(mret());

    let mirq_idx = code.len();
    let blt_off = ((mirq_idx as i32) - (blt_irq_idx as i32)) * 4;
    let imm = blt_off as u32;
    code[blt_irq_idx] = (((imm >> 12) & 1) << 31)
        | (((imm >> 5) & 0x3f) << 25)
        | (21 << 15)
        | (4 << 12) // BLT
        | (((imm >> 1) & 0xf) << 8)
        | (((imm >> 11) & 1) << 7)
        | 0x63;
    code.push(addi(25, 21, 0)); // save mcause in x25
    code.push(addi(26, 26, 1)); // m_irq_count += 1
                                // Clear corresponding mip bit: 1 << (mcause & 0x3f)
    code.push(andi_u(22, 21, 0x3f));
    code.push(addi(23, 0, 1));
    code.push(sll_u(23, 23, 22));
    code.push(csrc(machine::MIP, 23));
    // Clear MPIE so mret leaves MIE=0
    push_li64(&mut code, 24, mstatus::MPIE);
    code.push(csrc(machine::MSTATUS, 24));
    code.push(mret());

    // S-mode trap handler: records scause in x27, clears sip.LCOFIP, clears SPIE
    let strap_idx = code.len();
    code.push(csrr(27, supervisor::SCAUSE));
    code.push(addi(28, 28, 1));
    push_li64(&mut code, 24, LCOFI_BIT);
    code.push(csrc(supervisor::SIP, 24));
    push_li64(&mut code, 24, mstatus::SPIE);
    code.push(csrc(supervisor::SSTATUS, 24));
    code.push(sret());

    let fail_idx = code.len();
    push_halt_tohost(&mut code, 3);

    let main_idx = code.len();
    code[0] = jal(0, (main_idx as i32) * 4);
    push_li64(&mut code, 5, BASE + (mtrap_idx as u64) * 4);
    code.push(csrw(machine::MTVEC, 5));
    push_li64(&mut code, 5, BASE + (strap_idx as u64) * 4);
    code.push(csrw(supervisor::STVEC, 5));
    code.push(addi(20, 0, 0));
    code.push(addi(26, 0, 0));
    code.push(addi(28, 0, 0));

    // 1. scountovf write traps; M-mode read ignores mcounteren.
    code.push(csrw(machine::MCOUNTEREN, 0));
    push_li64(&mut code, 5, mhpmevent::OF | mhpmevent::EVENT_FENCE);
    code.push(csrw(machine::MHPMEVENT3, 5));
    code.push(csrr(6, supervisor::SCOUNTOVF));
    code.push(addi(7, 0, 8));
    code.push(bne(6, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));
    code.push(csrw(supervisor::SCOUNTOVF, 0)); // trap #1 (RO)
    code.push(addi(7, 0, 1));
    code.push(bne(20, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));

    // 2. S-mode scountovf masked by mcounteren (0 -> 0) and hpmcounter3 gated (traps when 0).
    push_li64(&mut code, 5, mstatus::MPP);
    code.push(csrc(machine::MSTATUS, 5));
    push_li64(&mut code, 5, 1 << mstatus::MPP_SHIFT);
    code.push(csrs(machine::MSTATUS, 5));
    code.push(0x0000_0297);
    code.push(addi(5, 5, 16));
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());
    // In S-mode:
    code.push(csrr(6, supervisor::SCOUNTOVF)); // must be 0
    code.push(bne(6, 0, ((fail_idx as i32) - (code.len() as i32)) * 4));
    code.push(csrr(6, unprivileged::HPMCOUNTER3)); // trap #2
    code.push(ecall());
    code.push(addi(7, 0, 2));
    code.push(bne(20, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));

    // Enable mcounteren[3], scountovf in S-mode reads 8, hpmcounter3 succeeds.
    code.push(addi(5, 0, 8));
    code.push(csrw(machine::MCOUNTEREN, 5));
    code.push(addi(5, 0, 0x55));
    code.push(csrw(machine::MHPMCOUNTER3, 5));
    push_li64(&mut code, 5, mstatus::MPP);
    code.push(csrc(machine::MSTATUS, 5));
    push_li64(&mut code, 5, 1 << mstatus::MPP_SHIFT);
    code.push(csrs(machine::MSTATUS, 5));
    code.push(0x0000_0297);
    code.push(addi(5, 5, 16));
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());
    code.push(csrr(6, supervisor::SCOUNTOVF));
    code.push(addi(7, 0, 8));
    code.push(bne(6, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));
    code.push(csrr(6, unprivileged::HPMCOUNTER3));
    code.push(addi(7, 0, 0x55));
    code.push(bne(6, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));
    code.push(ecall());

    // 3. M-mode overflow -> OF=1, LCOFIP=1, fires LCOFI (mcause = 0x8000..000D).
    code.push(csrw(machine::MIDELEG, 0));
    code.push(csrw(machine::MIP, 0));
    push_li64(&mut code, 5, LCOFI_BIT);
    code.push(csrw(machine::MIE, 5));
    push_li64(&mut code, 5, mhpmevent::EVENT_FENCE);
    code.push(csrw(machine::MHPMEVENT3, 5));
    code.push(addi(5, 0, -1));
    code.push(csrw(machine::MHPMCOUNTER3, 5));
    push_li64(&mut code, 5, mstatus::MIE);
    code.push(csrs(machine::MSTATUS, 5));
    code.push(fence()); // overflows here -> LCOFI taken on next instruction!
    code.push(nop());
    // Check m_irq_count == 1, mcause == (1<<63)|13, mhpmcounter3 == 0, OF == 1
    code.push(addi(7, 0, 1));
    code.push(bne(26, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));
    push_li64(&mut code, 7, (1u64 << 63) | 13);
    code.push(bne(25, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));
    code.push(csrr(6, machine::MHPMCOUNTER3));
    code.push(bne(6, 0, ((fail_idx as i32) - (code.len() as i32)) * 4));
    code.push(csrr(6, machine::MHPMEVENT3));
    push_li64(&mut code, 7, mhpmevent::OF | mhpmevent::EVENT_FENCE);
    code.push(bne(6, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));

    // 4. Repeat overflow while OF=1 wraps without setting mip.LCOFIP.
    code.push(addi(5, 0, -1));
    code.push(csrw(machine::MHPMCOUNTER3, 5));
    code.push(fence());
    code.push(csrr(6, machine::MIP));
    push_li64(&mut code, 7, LCOFI_BIT);
    code.push(and_u(6, 6, 7));
    code.push(bne(6, 0, ((fail_idx as i32) - (code.len() as i32)) * 4));

    // 5. Delegated S-mode overflow via SINH=0, MINH=1, UINH=1.
    push_li64(&mut code, 5, LCOFI_BIT);
    code.push(csrw(machine::MIDELEG, 5));
    code.push(csrw(machine::MIE, 5));
    push_li64(
        &mut code,
        5,
        mhpmevent::MINH | mhpmevent::UINH | mhpmevent::EVENT_FENCE,
    );
    code.push(csrw(machine::MHPMEVENT3, 5));
    code.push(addi(5, 0, -1));
    code.push(csrw(machine::MHPMCOUNTER3, 5));
    // Fence in M-mode with MINH=1 does NOT increment!
    code.push(fence());
    code.push(csrr(6, machine::MHPMCOUNTER3));
    code.push(addi(7, 0, -1));
    code.push(bne(6, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));

    // Drop to S-mode with SIE=1 and execute fence -> overflows & triggers delegated S-mode LCOFI!
    push_li64(&mut code, 5, mstatus::MPP | mstatus::SIE);
    code.push(csrc(machine::MSTATUS, 5));
    push_li64(&mut code, 5, (1 << mstatus::MPP_SHIFT) | mstatus::SIE);
    code.push(csrs(machine::MSTATUS, 5));
    code.push(0x0000_0297);
    code.push(addi(5, 5, 16));
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());
    // In S-mode:
    code.push(fence());
    code.push(nop());
    code.push(ecall());
    code.push(addi(7, 0, 1));
    code.push(bne(28, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));
    push_li64(&mut code, 7, (1u64 << 63) | 13);
    code.push(bne(27, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));

    // 6. Priority check in M-mode: STI (5) outranks LCOFI (13) when both pending & enabled.
    push_li64(&mut code, 5, mstatus::MIE);
    code.push(csrc(machine::MSTATUS, 5));
    code.push(csrw(machine::MIDELEG, 0));
    push_li64(&mut code, 5, (1 << 5) | LCOFI_BIT);
    code.push(csrw(machine::MIE, 5));
    code.push(csrw(machine::MIP, 5));
    push_li64(&mut code, 5, mstatus::MIE);
    code.push(csrs(machine::MSTATUS, 5));
    code.push(nop());
    push_li64(&mut code, 7, (1u64 << 63) | 5);
    code.push(bne(25, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));
    // Re-enable MIE -> remaining LCOFI (13) fires next!
    push_li64(&mut code, 5, mstatus::MIE);
    code.push(csrs(machine::MSTATUS, 5));
    code.push(nop());
    push_li64(&mut code, 7, (1u64 << 63) | 13);
    code.push(bne(25, 7, ((fail_idx as i32) - (code.len() as i32)) * 4));

    push_halt_tohost(&mut code, 1);
    elf::elf_with_signature(&code, 0, BASE, Some(TOHOST), None, 0x10000)
}

fn andi_u(rd: u8, rs1: u8, imm: u32) -> u32 {
    ((imm & 0xfff) << 20) | (u32::from(rs1) << 15) | (7 << 12) | (u32::from(rd) << 7) | 0x13
}

fn sll_u(rd: u8, rs1: u8, rs2: u8) -> u32 {
    (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | (1 << 12) | (u32::from(rd) << 7) | 0x33
}

fn and_u(rd: u8, rs1: u8, rs2: u8) -> u32 {
    (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | (7 << 12) | (u32::from(rd) << 7) | 0x33
}

#[test]
fn public_elf_stateen_privilege_gating_and_envcfg_traps() {
    let elf_bytes = build_stateen_guest_elf();
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());

    // Disabled by default: mstateen0 traps on first access, trap_handler increments x20 and exits fail.
    let res_disabled = load_and_run_image_with_config_and_rx(
        image.clone(),
        MachineConfig::new(PlatformKind::Native),
        Some(50_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert_ne!(res_disabled.exit_code, 0);

    // Enabled: full M -> S -> U stateen test passes!
    let cfg = MachineConfig::new(PlatformKind::Native).with_ssstateen(true);
    let res_enabled = load_and_run_image_with_config_and_rx(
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
    assert_eq!(res_enabled.exit_code, 0, "err={:?}", res_enabled.error);
}

#[test]
fn public_elf_sscofpmf_fast_vs_single_step_parity() {
    let elf_bytes = build_sscofpmf_guest_elf();
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());

    // Disabled by default: fails.
    let res_disabled = load_and_run_image_with_config_and_rx(
        image.clone(),
        MachineConfig::new(PlatformKind::Native),
        Some(50_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert_ne!(res_disabled.exit_code, 0);

    // Fast-path execution via OwnedMachine/load_and_run_image_with_config_and_rx.
    let fast_res = load_and_run_image_with_config_and_rx(
        image.clone(),
        MachineConfig::new(PlatformKind::Native).with_sscofpmf(true),
        Some(50_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(fast_res.exit_code, 0, "fast-path failed: {fast_res:?}");

    // Single-step Machine::step execution.
    let ss_machine = Machine::new(MachineConfig::new(PlatformKind::Native).with_sscofpmf(true));
    ss_machine.install(image).unwrap();
    ss_machine.resume().unwrap();
    let mut ss_steps = 0;
    loop {
        let _ = ss_machine.step(false).unwrap();
        ss_steps += 1;
        let val = ss_machine.inspect().unwrap().tohost.value.unwrap();
        if val != 0 {
            assert_eq!(val, 1, "single-step guest failed");
            break;
        }
        assert!(ss_steps < 10_000, "single-step timed out");
    }

    let ss_hart = ss_machine.inspect().unwrap().hart;
    assert_eq!(ss_hart.pc, fast_res.final_pc);
    assert_eq!(ss_steps, fast_res.cycles);
    assert_ne!(
        ss_hart.csr.read_as_machine(machine::MHPMEVENT3).unwrap() & mhpmevent::OF,
        0
    );
    assert_eq!(
        ss_hart.csr.read_as_machine(supervisor::SCOUNTOVF).unwrap(),
        1 << 3
    );
}

#[test]
fn cli_flags_ssstateen_and_sscofpmf_control_elf_execution() {
    let dir = tempfile::tempdir().unwrap();
    let stateen_elf = dir.path().join("stateen.elf");
    let sscofpmf_elf = dir.path().join("sscofpmf.elf");
    std::fs::write(&stateen_elf, build_stateen_guest_elf()).unwrap();
    std::fs::write(&sscofpmf_elf, build_sscofpmf_guest_elf()).unwrap();

    let bin = env!("CARGO_BIN_EXE_ruscv-sim");

    // Without --ssstateen, stateen guest fails.
    let out_no_stateen = Command::new(bin)
        .args([
            "run",
            stateen_elf.to_str().unwrap(),
            "--max-cycles",
            "50000",
        ])
        .output()
        .unwrap();
    assert!(!out_no_stateen.status.success());

    // With --ssstateen, stateen guest passes.
    let out_stateen = Command::new(bin)
        .args([
            "run",
            stateen_elf.to_str().unwrap(),
            "--ssstateen",
            "--max-cycles",
            "50000",
        ])
        .output()
        .unwrap();
    assert!(
        out_stateen.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&out_stateen.stdout),
        String::from_utf8_lossy(&out_stateen.stderr)
    );

    // Without --sscofpmf, sscofpmf guest fails.
    let out_no_sscofpmf = Command::new(bin)
        .args([
            "run",
            sscofpmf_elf.to_str().unwrap(),
            "--max-cycles",
            "50000",
        ])
        .output()
        .unwrap();
    assert!(!out_no_sscofpmf.status.success());

    // With --sscofpmf, sscofpmf guest passes.
    let out_sscofpmf = Command::new(bin)
        .args([
            "run",
            sscofpmf_elf.to_str().unwrap(),
            "--sscofpmf",
            "--max-cycles",
            "50000",
        ])
        .output()
        .unwrap();
    assert!(
        out_sscofpmf.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&out_sscofpmf.stdout),
        String::from_utf8_lossy(&out_sscofpmf.stderr)
    );
}

#[derive(Debug, Clone)]
struct DummyCsrState;

impl ExtensionState for DummyCsrState {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn clone_box(&self) -> Box<dyn ExtensionState> {
        Box::new(self.clone())
    }
}

#[derive(Debug)]
struct DummyCsrExt {
    desc: ExtensionDescriptor,
}

impl IsaExtension for DummyCsrExt {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.desc
    }

    fn init_state(&self) -> Box<dyn ExtensionState> {
        Box::new(DummyCsrState)
    }

    fn execute(
        &self,
        _instr: ExtensionInstruction,
        _host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        Err(ExtensionExecError::illegal_instruction())
    }

    fn inspect_csr(
        &self,
        _state: &dyn ExtensionState,
        _addr: u16,
        _ctx: CsrAccessContext,
    ) -> Result<u64, ruscv_sim::CsrError> {
        Ok(0)
    }

    fn write_csr(
        &self,
        _state: &mut dyn ExtensionState,
        _addr: u16,
        value: u64,
        _ctx: CsrAccessContext,
    ) -> Result<CsrWriteOutcome, ruscv_sim::CsrError> {
        Ok(CsrWriteOutcome {
            new_value: value,
            side_effects: Default::default(),
        })
    }
}

#[test]
fn ext_oracle_and_live_rvv_state_preservation_for_stateen_sscofpmf() {
    let make_csr_ext = |name: &str, addr: u16| -> Arc<dyn IsaExtension> {
        Arc::new(DummyCsrExt {
            desc: ExtensionDescriptor {
                id: ExtensionId::new(name, "1.0"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: name.to_string(),
                    spec_version: "1.0".to_string(),
                    ratified: true,
                    misa_bit: None,
                },
                encodings: Vec::new(),
                csrs: vec![CsrRange::single(addr)],
                has_state: false,
                context_status: ContextStatusClass::None,
                program_buffer_eligible: false,
                budget: TransactionBudget::ZERO,
            },
        })
    };

    for addr in [
        machine::MSTATEEN0,
        machine::MSTATEEN1,
        machine::MSTATEEN2,
        machine::MSTATEEN3,
        supervisor::SSTATEEN0,
        supervisor::SSTATEEN1,
        supervisor::SSTATEEN2,
        supervisor::SSTATEEN3,
    ] {
        assert!(!is_base_csr_occupied_with_capabilities(
            IsaProfile::Rv64imafdc,
            false,
            false,
            addr
        ));
        assert!(is_base_csr_occupied_with_capabilities(
            IsaProfile::Rv64imafdc,
            true,
            false,
            addr
        ));
    }
    for addr in [
        supervisor::SCOUNTOVF,
        unprivileged::HPMCOUNTER3,
        unprivileged::HPMCOUNTER31,
    ] {
        assert!(!is_base_csr_occupied_with_capabilities(
            IsaProfile::Rv64imafdc,
            false,
            false,
            addr
        ));
        assert!(is_base_csr_occupied_with_capabilities(
            IsaProfile::Rv64imafdc,
            false,
            true,
            addr
        ));
    }

    // Machine::install rejects shadowed CSRs when ssstateen/sscofpmf are enabled.
    let mut cfg = MachineConfig::new(PlatformKind::Native).with_ssstateen(true);
    cfg.extensions
        .push(make_csr_ext("conflict-stateen", machine::MSTATEEN0));
    let machine = Machine::new(cfg);
    let image =
        Arc::new(LoadImage::from_raw_binary(BASE, BASE, &0x0000_0013u32.to_le_bytes()).unwrap());
    let err = machine.install(image.clone()).unwrap_err();
    assert!(matches!(
        err,
        MachineError::Extension(ExtensionConfigError::BaseCsrCollision { .. })
    ));

    let err = ExtensionRegistry::build_with_privileged_capabilities(
        IsaProfile::Rv64imafdc,
        MaxPagingMode::Sv39,
        false,
        false,
        true,
        CompositionRoute::Bounded,
        vec![make_csr_ext("conflict-scountovf", supervisor::SCOUNTOVF)],
    )
    .unwrap_err();
    assert!(matches!(
        err,
        ExtensionConfigError::BaseCsrCollision {
            addr: supervisor::SCOUNTOVF,
            ..
        }
    ));

    // Enabling ssstateen + sscofpmf on live Rva23U64 core preserves live RVV vstart.
    let mem_rvv: Arc<Mutex<dyn ruscv_sim::memory::MemoryInterface + Send + Sync>> =
        Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
    let mut rvv_core = RiscvCore::new(mem_rvv.clone(), mem_rvv);
    rvv_core
        .compose_isa(IsaProfile::Rva23U64, Vec::new(), CompositionRoute::Bounded)
        .unwrap();
    rvv_core
        .state_mut()
        .csr
        .write_as_machine(machine::MSTATUS, 1 << 9)
        .unwrap();
    rvv_core.write_csr_as_machine(0x008, 7).unwrap();
    assert_eq!(rvv_core.read_csr_as_machine(0x008).unwrap(), 7);
    rvv_core.set_ssstateen(true).unwrap();
    rvv_core.set_sscofpmf(true).unwrap();
    assert!(rvv_core.ssstateen());
    assert!(rvv_core.sscofpmf());
    assert_eq!(rvv_core.read_csr_as_machine(0x008).unwrap(), 7);
}
