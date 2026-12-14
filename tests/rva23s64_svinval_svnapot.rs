#![allow(dead_code)]
mod common;

use common::public_elf::{self as elf, addi, ld, lui, ori, sd, slli, BASE, TOHOST};
use ruscv_sim::csr::{envcfg, machine, mstatus, supervisor};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::load_and_run_image_with_config_and_rx;
use ruscv_sim::isa::{IsaProfile, MaxPagingMode, PmpEntries};
use ruscv_sim::machine::{MachineConfig, PlatformKind};
use ruscv_sim::mmu::pte::flags;
use ruscv_sim::RiscVSimulator;
use std::process::Command;
use std::sync::Arc;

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

fn add_reg(rd: u8, rs1: u8, rs2: u8) -> u32 {
    (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | (u32::from(rd) << 7) | 0x33
}

fn or_reg(rd: u8, rs1: u8, rs2: u8) -> u32 {
    (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | (6 << 12) | (u32::from(rd) << 7) | 0x33
}

fn srli(rd: u8, rs1: u8, shamt: u8) -> u32 {
    (u32::from(shamt) << 20) | (u32::from(rs1) << 15) | (5 << 12) | (u32::from(rd) << 7) | 0x13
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

fn sfence_vma(rs1: u8, rs2: u8) -> u32 {
    (0b0001001 << 25) | (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | 0x73
}

fn sinval_vma(rs1: u8, rs2: u8) -> u32 {
    (0b0001011 << 25) | (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | 0x73
}

fn sfence_w_inval() -> u32 {
    0x1800_0073
}

fn sfence_inval_ir() -> u32 {
    0x1810_0073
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
        assert!(!isa.default_svinval());
        assert!(!isa.default_svnapot());
        let sim = RiscVSimulator::new_with_isa(0x4000, isa);
        assert!(!sim.svinval());
        assert!(!sim.svnapot());
    }

    let sim_sv = RiscVSimulator::new_with_privileged_capabilities(
        0x4000,
        IsaProfile::Rva23Scalar,
        Some(MaxPagingMode::Sv57),
        PmpEntries::Sixteen,
        Some(true),
        true,
        true,
        Vec::new(),
    )
    .expect("build simulator with svinval + svnapot");
    assert!(sim_sv.svinval());
    assert!(sim_sv.svnapot());
    assert!(sim_sv.pointer_masking());
    assert_eq!(sim_sv.pmp_entries(), PmpEntries::Sixteen);
    assert_eq!(sim_sv.max_paging_mode(), MaxPagingMode::Sv57);
}

#[test]
fn public_elf_svinval_privileges_tvm_and_invalid_encodings() {
    // Guest records trap count in x20 and last mcause in x21 when mtvec handler runs.
    // On ECALL from U/S (cause 8 or 9), handler elevates back to M-mode (MPP=3) and returns.
    // On IllegalInstruction (cause 2), handler increments x20 and returns to mepc + 4.
    let mut code: Vec<u32> = Vec::new();
    code.push(jal(0, 0)); // [0] patched to main_idx
    let trap_idx = code.len();
    code.push(csrr(21, machine::MCAUSE)); // [1]
    code.push(addi(22, 0, 2)); // [2]
    let bne_ecall_idx = code.len();
    code.push(bne(21, 22, 0)); // [3] patched to ecall_path
    code.push(addi(20, 20, 1)); // [4] illegal instr count += 1
    code.push(csrr(22, machine::MEPC)); // [5]
    code.push(addi(22, 22, 4)); // [6]
    code.push(csrw(machine::MEPC, 22)); // [7]
    code.push(mret()); // [8]
    let ecall_path_idx = code.len();
    code.push(addi(22, 0, 3));
    code.push(slli(22, 22, 11));
    code.push(csrs(machine::MSTATUS, 22));
    code.push(csrr(22, machine::MEPC));
    code.push(addi(22, 22, 4));
    code.push(csrw(machine::MEPC, 22));
    code.push(mret());

    let main_idx = code.len();
    let trap_addr = BASE + (trap_idx as u64) * 4;
    code[0] = jal(0, (main_idx * 4) as i32);
    code[bne_ecall_idx] = bne(21, 22, ((ecall_path_idx - bne_ecall_idx) * 4) as i32);

    // Main:
    push_li64(&mut code, 5, trap_addr);
    code.push(csrw(machine::MTVEC, 5));
    code.push(addi(20, 0, 0)); // trap counter = 0

    // 1. M-mode: valid Svinval instructions must NOT trap (x20 remains 0).
    code.push(sfence_w_inval());
    code.push(sinval_vma(0, 0));
    code.push(sfence_inval_ir());
    code.push(bne(20, 0, 0)); // fail if x20 != 0

    // Invalid Svinval encodings in M-mode: rd != 0 on sinval.vma, rd != 0 / rs1 != 0 / rs2 = 2 on funct7=0x0C.
    code.push(sinval_vma(0, 0) | (1 << 7));
    code.push(sfence_w_inval() | (1 << 7));
    code.push(sfence_w_inval() | (1 << 15));
    code.push(sfence_w_inval() | (2 << 20));
    code.push(addi(23, 0, 4));
    code.push(bne(20, 23, 0));

    // 2. Drop to S-mode with TVM=0: all 3 valid Svinval instructions must retire.
    code.push(addi(5, 0, 1));
    code.push(slli(5, 5, 11)); // MPP = S (1)
    code.push(csrs(machine::MSTATUS, 5));
    code.push(elf::auipc(5, 0));
    code.push(addi(5, 5, 16)); // 4 instructions ahead: auipc, addi, csrw, mret
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());

    // Now in S-mode (TVM=0):
    code.push(sfence_w_inval());
    code.push(sinval_vma(0, 0));
    code.push(sfence_inval_ir());
    code.push(ecall()); // return to M-mode
    code.push(bne(20, 23, 0)); // still 4 traps total

    // 3. Drop to S-mode with TVM=1: sfence.w.inval & sfence.inval.ir retire, sinval.vma traps!
    push_li64(&mut code, 5, mstatus::TVM | (1u64 << 11));
    code.push(csrs(machine::MSTATUS, 5));
    code.push(elf::auipc(5, 0));
    code.push(addi(5, 5, 16));
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());

    // In S-mode (TVM=1):
    code.push(sfence_w_inval()); // ok
    code.push(sinval_vma(0, 0)); // traps (+1 -> 5)
    code.push(sfence_inval_ir()); // ok
    code.push(ecall()); // return to M-mode
    code.push(addi(23, 0, 5));
    code.push(bne(20, 23, 0));

    // Clear TVM, drop to U-mode (MPP=0): all 3 must trap (+3 -> 8).
    push_li64(&mut code, 5, mstatus::TVM | (3u64 << 11));
    code.push(csrc(machine::MSTATUS, 5));
    code.push(elf::auipc(5, 0));
    code.push(addi(5, 5, 16));
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());

    // In U-mode:
    code.push(sfence_w_inval()); // traps (+1 -> 6)
    code.push(sinval_vma(0, 0)); // traps (+1 -> 7)
    code.push(sfence_inval_ir()); // traps (+1 -> 8)
    code.push(ecall()); // return to M-mode
    code.push(addi(23, 0, 8));
    code.push(bne(20, 23, 0));

    push_halt_tohost(&mut code, 1);
    let fail_idx = code.len();
    push_halt_tohost(&mut code, 3);
    for (idx, word) in code.iter_mut().enumerate() {
        if idx > bne_ecall_idx
            && idx < fail_idx
            && (*word & 0x7fff) == 0x1063
            && (*word >> 25) == 0
            && ((*word >> 7) & 0x1f) == 0
        {
            let off = ((fail_idx as isize - idx as isize) * 4) as i32;
            let rs1 = ((*word >> 15) & 0x1f) as u8;
            let rs2 = ((*word >> 20) & 0x1f) as u8;
            *word = bne(rs1, rs2, off);
        }
    }

    let elf_bytes = elf::elf_with_signature(&code, 0, BASE, Some(TOHOST), None, 0x10000);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());

    // With svinval = true: passes with exit_code == 0!
    let cfg_on = MachineConfig::new(PlatformKind::Native)
        .with_max_paging_mode(MaxPagingMode::Sv57)
        .with_svinval(true);
    let res_on = load_and_run_image_with_config_and_rx(
        image.clone(),
        cfg_on,
        Some(200_000),
        None,
        None,
        false,
        None,
        None,
    )
    .expect("run with svinval=true");
    assert_eq!(res_on.exit_code, 0, "svinval ELF failed: {res_on:?}");

    // With svinval = false: first sfence.w.inval traps (x20 becomes 1), bne(20, 0) fails (exit_code != 0).
    let cfg_off = MachineConfig::new(PlatformKind::Native)
        .with_max_paging_mode(MaxPagingMode::Sv57)
        .with_svinval(false);
    let res_off = load_and_run_image_with_config_and_rx(
        image,
        cfg_off,
        Some(200_000),
        None,
        None,
        false,
        None,
        None,
    )
    .expect("run with svinval=false");
    assert_ne!(res_off.exit_code, 0, "svinval=false must fail: {res_off:?}");
}

#[test]
fn public_elf_svnapot_sv39_sv48_sv57_svpbmt_svadu_and_reserved_faults() {
    // Build a guest parameterized by satp_mode (8=Sv39, 9=Sv48, 10=Sv57) that:
    // 1. Enables menvcfg.PBMTE | menvcfg.ADUE (under Rva23Scalar).
    // 2. Maps identity 1 GiB for code/tohost and maps VA 0x4000_0000 via a 64 KiB NAPOT leaf
    //    (N=1, PBMT=1 NC, ppn[3:0]=0b1000, initially A=0, D=0 so Svadu sets A/D) -> 0x8002_0000.
    // 3. Reads & writes at VA+0x0000, VA+0x2000, VA+0xFFF8 in S-mode.
    // 4. Remaps the 64 KiB NAPOT group to 0x8004_0000, executes SFENCE.VMA at VA+0x5000,
    //    and verifies load at VA+0x1000 observes the new backing 64 KiB region.
    // 5. Installs reserved ppn[3:0]=0b0001 with N=1 -> verifies LoadPageFault (cause 13).
    // 6. Installs level-1 superpage with N=1 -> verifies LoadPageFault (cause 13).
    // 7. Installs non-leaf pointer with N=1 -> verifies LoadPageFault (cause 13).
    for (paging_mode, satp_mode) in [
        (MaxPagingMode::Sv39, 8u64),
        (MaxPagingMode::Sv48, 9u64),
        (MaxPagingMode::Sv57, 10u64),
    ] {
        let root_pa = BASE + 0x1_0000;
        let l3_pa = BASE + 0x1_1000;
        let l2_pa = BASE + 0x1_2000;
        let l1_pa = BASE + 0x1_3000;
        let l0_pa = BASE + 0x1_4000;
        let data_a_pa = BASE + 0x2_0000; // 64 KiB aligned! (0x8002_0000)
        let data_b_pa = BASE + 0x4_0000; // 64 KiB aligned! (0x8004_0000)
        let va_base = 0x4000_0000u64; // VPN2=1, VPN1=0, VPN0=0

        let mut code: Vec<u32> = Vec::new();
        code.push(jal(0, 0)); // [0] patched to main
        let trap_idx = code.len();
        code.push(csrr(21, machine::MCAUSE)); // [1]
        code.push(addi(22, 0, 13)); // [2] LoadPageFault
        let bne_not_pf = code.len();
        code.push(bne(21, 22, 0)); // [3]
        code.push(addi(20, 20, 1)); // [4] fault count += 1
        code.push(csrr(22, machine::MEPC)); // [5]
        code.push(addi(22, 22, 4)); // [6]
        code.push(csrw(machine::MEPC, 22)); // [7]
        code.push(mret()); // [8]
        let not_pf_idx = code.len();
        // On S-mode ecall (cause 9), force MPP=M and return:
        code.push(addi(22, 0, 3));
        code.push(slli(22, 22, 11));
        code.push(csrs(machine::MSTATUS, 22));
        code.push(csrr(22, machine::MEPC));
        code.push(addi(22, 22, 4));
        code.push(csrw(machine::MEPC, 22));
        code.push(mret());

        let main_idx = code.len();
        code[0] = jal(0, (main_idx * 4) as i32);
        code[bne_not_pf] = bne(21, 22, ((not_pf_idx - bne_not_pf) * 4) as i32);

        push_li64(&mut code, 5, BASE + (trap_idx as u64) * 4);
        code.push(csrw(machine::MTVEC, 5));
        push_li64(&mut code, 5, envcfg::PBMTE);
        code.push(csrw(machine::MENVCFG, 5));
        // Delegate nothing (handle page faults in M-mode for easy counting).
        code.push(csrw(machine::MEDELEG, 0));

        // Seed magic values in data_a_pa and data_b_pa.
        push_li64(&mut code, 10, data_a_pa);
        push_li64(&mut code, 11, 0x1122_3344_5566_7788);
        code.push(sd(11, 10, 0));
        push_li64(&mut code, 10, data_a_pa + 0x2000);
        push_li64(&mut code, 11, 0x2233_4455_6677_8899);
        code.push(sd(11, 10, 0));
        push_li64(&mut code, 10, data_b_pa + 0x1000);
        push_li64(&mut code, 11, 0xAABB_CCDD_EEFF_0011);
        code.push(sd(11, 10, 0));

        // Set up page tables depending on satp_mode:
        // Note BASE = 0x8000_0000 -> vpn4=0, vpn3=0, vpn2=2; va_base = 0x4000_0000 -> vpn4=0, vpn3=0, vpn2=1.
        let prog_leaf =
            ((BASE >> 30) << 28) | flags::V | flags::R | flags::W | flags::X | flags::A | flags::D;
        let l2_table_pa = match satp_mode {
            8 => root_pa,
            9 => {
                push_li64(&mut code, 10, root_pa);
                push_li64(&mut code, 11, ((l2_pa >> 12) << 10) | flags::V);
                code.push(sd(11, 10, 0));
                l2_pa
            }
            _ => {
                push_li64(&mut code, 10, root_pa);
                push_li64(&mut code, 11, ((l3_pa >> 12) << 10) | flags::V);
                code.push(sd(11, 10, 0));
                push_li64(&mut code, 10, l3_pa);
                push_li64(&mut code, 11, ((l2_pa >> 12) << 10) | flags::V);
                code.push(sd(11, 10, 0));
                l2_pa
            }
        };
        // l2_table_pa[2] = prog_leaf; l2_table_pa[1] = l1_pa (pointer); l1_pa[0] = l0_pa (pointer).
        push_li64(&mut code, 10, l2_table_pa);
        push_li64(&mut code, 11, prog_leaf);
        code.push(sd(11, 10, 2 * 8));
        push_li64(&mut code, 11, ((l1_pa >> 12) << 10) | flags::V);
        code.push(sd(11, 10, 8));
        push_li64(&mut code, 10, l1_pa);
        push_li64(&mut code, 11, ((l0_pa >> 12) << 10) | flags::V);
        code.push(sd(11, 10, 0));

        // Write 16 contiguous NAPOT PTEs for data_a_pa (N=1, PBMT=1 NC, ppn[3:0]=0b1000, A=0, D=0).
        let napot_a = flags::N
            | (1u64 << 61)
            | (((data_a_pa >> 12) | flags::NAPOT_64K_PPN_LOW) << 10)
            | flags::V
            | flags::R
            | flags::W;
        push_li64(&mut code, 10, l0_pa);
        push_li64(&mut code, 11, napot_a);
        for idx in 0..16i32 {
            code.push(sd(11, 10, idx * 8));
        }

        // Write SATP and enter S-mode.
        push_li64(&mut code, 10, (satp_mode << 60) | (root_pa >> 12));
        code.push(csrw(supervisor::SATP, 10));
        code.push(sfence_vma(0, 0));
        push_li64(&mut code, 5, 1u64 << 11); // MPP = S
        code.push(csrs(machine::MSTATUS, 5));
        code.push(elf::auipc(5, 0));
        code.push(addi(5, 5, 16));
        code.push(csrw(machine::MEPC, 5));
        code.push(mret());

        // In S-mode: access va_base+0x0000, va_base+0x2000, and store/load at va_base+0xFFF8 (triggers Svadu A/D).
        code.push(addi(20, 0, 0)); // fault counter = 0
        push_li64(&mut code, 10, va_base);
        code.push(ld(12, 10, 0));
        push_li64(&mut code, 13, 0x1122_3344_5566_7788);
        code.push(bne(12, 13, 0));
        push_li64(&mut code, 10, va_base + 0x2000);
        code.push(ld(12, 10, 0));
        push_li64(&mut code, 13, 0x2233_4455_6677_8899);
        code.push(bne(12, 13, 0));
        push_li64(&mut code, 10, va_base + 0xF000);
        push_li64(&mut code, 14, 0xCAFE_BABE_1234_5678);
        code.push(sd(14, 10, 0x7F8)); // va_base + 0xF7F8
        code.push(ld(15, 10, 0x7F8));
        code.push(bne(14, 15, 0));

        // Return to M-mode, remap l0[0..16] to data_b_pa, SFENCE.VMA at va_base+0x5000, re-enter S-mode!
        code.push(ecall());
        let napot_b = flags::N
            | (((data_b_pa >> 12) | flags::NAPOT_64K_PPN_LOW) << 10)
            | flags::V
            | flags::R
            | flags::W
            | flags::A
            | flags::D;
        push_li64(&mut code, 10, l0_pa);
        push_li64(&mut code, 11, napot_b);
        for idx in 0..16i32 {
            code.push(sd(11, 10, idx * 8));
        }
        push_li64(&mut code, 10, va_base + 0x5000);
        code.push(sfence_vma(10, 0));
        push_li64(&mut code, 5, 1u64 << 11);
        code.push(csrs(machine::MSTATUS, 5));
        code.push(elf::auipc(5, 0));
        code.push(addi(5, 5, 16));
        code.push(csrw(machine::MEPC, 5));
        code.push(mret());

        // In S-mode: read va_base + 0x1000 -> must see data_b_pa+0x1000!
        push_li64(&mut code, 10, va_base + 0x1000);
        code.push(ld(12, 10, 0));
        push_li64(&mut code, 13, 0xAABB_CCDD_EEFF_0011);
        code.push(bne(12, 13, 0));
        code.push(bne(20, 0, 0)); // 0 faults so far

        // Test 3 reserved-encoding faults in S-mode:
        // (a) ppn[3:0] = 0b0001 with N=1 at level 0
        code.push(ecall());
        let bad_ppn_low =
            flags::N | (((data_b_pa >> 12) | 0b0001) << 10) | flags::V | flags::R | flags::A;
        push_li64(&mut code, 10, l0_pa);
        push_li64(&mut code, 11, bad_ppn_low);
        code.push(sd(11, 10, 0));
        code.push(sfence_vma(0, 0));
        push_li64(&mut code, 5, 1u64 << 11);
        code.push(csrs(machine::MSTATUS, 5));
        code.push(elf::auipc(5, 0));
        code.push(addi(5, 5, 16));
        code.push(csrw(machine::MEPC, 5));
        code.push(mret());
        push_li64(&mut code, 10, va_base);
        code.push(ld(12, 10, 0)); // traps (+1 -> 1)

        // (b) Level-1 superpage leaf with N=1
        code.push(ecall());
        let bad_superpage_napot = flags::N
            | (((data_b_pa >> 12) | flags::NAPOT_64K_PPN_LOW) << 10)
            | flags::V
            | flags::R
            | flags::A;
        push_li64(&mut code, 10, l1_pa);
        push_li64(&mut code, 11, bad_superpage_napot);
        code.push(sd(11, 10, 0));
        code.push(sfence_vma(0, 0));
        push_li64(&mut code, 5, 1u64 << 11);
        code.push(csrs(machine::MSTATUS, 5));
        code.push(elf::auipc(5, 0));
        code.push(addi(5, 5, 16));
        code.push(csrw(machine::MEPC, 5));
        code.push(mret());
        push_li64(&mut code, 10, va_base);
        code.push(ld(12, 10, 0)); // traps (+1 -> 2)

        // (c) Non-leaf pointer PTE with N=1
        code.push(ecall());
        let bad_nonleaf_napot = flags::N | ((l0_pa >> 12) << 10) | flags::V;
        push_li64(&mut code, 10, l1_pa);
        push_li64(&mut code, 11, bad_nonleaf_napot);
        code.push(sd(11, 10, 0));
        code.push(sfence_vma(0, 0));
        push_li64(&mut code, 5, 1u64 << 11);
        code.push(csrs(machine::MSTATUS, 5));
        code.push(elf::auipc(5, 0));
        code.push(addi(5, 5, 16));
        code.push(csrw(machine::MEPC, 5));
        code.push(mret());
        push_li64(&mut code, 10, va_base);
        code.push(ld(12, 10, 0)); // traps (+1 -> 3)

        code.push(ecall());
        code.push(addi(23, 0, 3));
        code.push(bne(20, 23, 0));
        push_halt_tohost(&mut code, 1);

        let fail_idx = code.len();
        push_halt_tohost(&mut code, 3);
        for (idx, word) in code.iter_mut().enumerate() {
            if idx > bne_not_pf
                && idx < fail_idx
                && (*word & 0x7fff) == 0x1063
                && (*word >> 25) == 0
                && ((*word >> 7) & 0x1f) == 0
            {
                let off = ((fail_idx as isize - idx as isize) * 4) as i32;
                let rs1 = ((*word >> 15) & 0x1f) as u8;
                let rs2 = ((*word >> 20) & 0x1f) as u8;
                *word = bne(rs1, rs2, off);
            }
        }

        let elf_bytes = elf::elf_with_signature(&code, 0, BASE, Some(TOHOST), None, 0x80000);
        let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());

        let mut cfg_on = MachineConfig::new(PlatformKind::Native)
            .with_max_paging_mode(paging_mode)
            .with_svnapot(true);
        cfg_on.isa = IsaProfile::Rva23Scalar;
        let res_on = load_and_run_image_with_config_and_rx(
            image.clone(),
            cfg_on,
            Some(500_000),
            None,
            None,
            false,
            None,
            None,
        )
        .expect("run with svnapot=true");
        assert_eq!(
            res_on.exit_code, 0,
            "svnapot {paging_mode:?} failed: {res_on:?}"
        );

        let mut cfg_off = MachineConfig::new(PlatformKind::Native)
            .with_max_paging_mode(paging_mode)
            .with_svnapot(false);
        cfg_off.isa = IsaProfile::Rva23Scalar;
        let res_off = load_and_run_image_with_config_and_rx(
            image,
            cfg_off,
            Some(500_000),
            None,
            None,
            false,
            None,
            None,
        )
        .expect("run with svnapot=false");
        assert_ne!(
            res_off.exit_code, 0,
            "svnapot=false {paging_mode:?} must fault on N=1: {res_off:?}"
        );
    }
}

#[test]
fn cli_svinval_and_svnapot_flags() {
    let bin = env!("CARGO_BIN_EXE_ruscv-sim");

    // ELF testing Svinval: sfence.w.inval + sinval.vma + sfence.inval.ir in M-mode.
    let mut code_svinval = Vec::new();
    code_svinval.push(sfence_w_inval());
    code_svinval.push(sinval_vma(0, 0));
    code_svinval.push(sfence_inval_ir());
    push_halt_tohost(&mut code_svinval, 1);

    // ELF testing Svnapot: Sv39 64 KiB NAPOT read in S-mode (MPRV=1, MPP=S).
    let root_pa = BASE + 0x1_0000;
    let l1_pa = BASE + 0x1_1000;
    let l0_pa = BASE + 0x1_2000;
    let data_pa = BASE + 0x2_0000;
    let va_base = 0x4000_0000u64;
    let mut code_svnapot = Vec::new();
    push_li64(&mut code_svnapot, 10, data_pa + 0x3000);
    push_li64(&mut code_svnapot, 11, 0xDEADBEEF_CAFEBABE);
    code_svnapot.push(sd(11, 10, 0));
    push_li64(&mut code_svnapot, 10, root_pa);
    push_li64(&mut code_svnapot, 11, ((l1_pa >> 12) << 10) | flags::V);
    code_svnapot.push(sd(11, 10, 8));
    push_li64(&mut code_svnapot, 10, l1_pa);
    push_li64(&mut code_svnapot, 11, ((l0_pa >> 12) << 10) | flags::V);
    code_svnapot.push(sd(11, 10, 0));
    let napot_pte = flags::N
        | (((data_pa >> 12) | flags::NAPOT_64K_PPN_LOW) << 10)
        | flags::V
        | flags::R
        | flags::A;
    push_li64(&mut code_svnapot, 10, l0_pa);
    push_li64(&mut code_svnapot, 11, napot_pte);
    for idx in 0..16i32 {
        code_svnapot.push(sd(11, 10, idx * 8));
    }
    push_li64(&mut code_svnapot, 10, (8u64 << 60) | (root_pa >> 12));
    code_svnapot.push(csrw(supervisor::SATP, 10));
    push_li64(&mut code_svnapot, 5, (1u64 << 17) | (1u64 << 11)); // MPRV=1, MPP=S
    code_svnapot.push(csrs(machine::MSTATUS, 5));
    push_li64(&mut code_svnapot, 10, va_base + 0x3000);
    code_svnapot.push(ld(12, 10, 0));
    code_svnapot.push(csrc(machine::MSTATUS, 5)); // clear MPRV/MPP before TOHOST store
    push_li64(&mut code_svnapot, 13, 0xDEADBEEF_CAFEBABE);
    code_svnapot.push(bne(12, 13, 0));
    push_halt_tohost(&mut code_svnapot, 1);
    let fail_idx = code_svnapot.len();
    push_halt_tohost(&mut code_svnapot, 3);
    for (idx, word) in code_svnapot.iter_mut().enumerate() {
        if idx < fail_idx
            && (*word & 0x7fff) == 0x1063
            && (*word >> 25) == 0
            && ((*word >> 7) & 0x1f) == 0
        {
            let off = ((fail_idx as isize - idx as isize) * 4) as i32;
            let rs1 = ((*word >> 15) & 0x1f) as u8;
            let rs2 = ((*word >> 20) & 0x1f) as u8;
            *word = bne(rs1, rs2, off);
        }
    }

    let tmp_dir = tempfile::tempdir().unwrap();
    let elf_svinval = tmp_dir.path().join("svinval.elf");
    let elf_svnapot = tmp_dir.path().join("svnapot.elf");
    std::fs::write(
        &elf_svinval,
        elf::elf_with_signature(&code_svinval, 0, BASE, Some(TOHOST), None, 0x10000),
    )
    .unwrap();
    std::fs::write(
        &elf_svnapot,
        elf::elf_with_signature(&code_svnapot, 0, BASE, Some(TOHOST), None, 0x40000),
    )
    .unwrap();

    // Without --svinval, svinval.elf must fail (trap on default mtvec=0 -> exit != 0 or timeout).
    let out_svinval_off = Command::new(bin)
        .args([
            "run",
            elf_svinval.to_str().unwrap(),
            "--isa",
            "rva23-scalar",
            "--max-cycles",
            "5000",
        ])
        .output()
        .unwrap();
    assert!(!out_svinval_off.status.success());

    // With --svinval, svinval.elf passes cleanly.
    let out_svinval_on = Command::new(bin)
        .args([
            "run",
            elf_svinval.to_str().unwrap(),
            "--isa",
            "rva23-scalar",
            "--svinval",
            "--max-cycles",
            "5000",
        ])
        .output()
        .unwrap();
    assert!(
        out_svinval_on.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_svinval_on.stdout),
        String::from_utf8_lossy(&out_svinval_on.stderr)
    );

    // Without --svnapot, svnapot.elf must fail.
    let out_svnapot_off = Command::new(bin)
        .args([
            "run",
            elf_svnapot.to_str().unwrap(),
            "--isa",
            "rva23-scalar",
            "--max-cycles",
            "5000",
        ])
        .output()
        .unwrap();
    assert!(!out_svnapot_off.status.success());

    // With --svnapot, svnapot.elf passes cleanly.
    let out_svnapot_on = Command::new(bin)
        .args([
            "run",
            elf_svnapot.to_str().unwrap(),
            "--isa",
            "rva23-scalar",
            "--svnapot",
            "--max-cycles",
            "5000",
        ])
        .output()
        .unwrap();
    assert!(
        out_svnapot_on.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_svnapot_on.stdout),
        String::from_utf8_lossy(&out_svnapot_on.stderr)
    );
}

#[test]
fn svinval_encoding_oracle_rejects_shadowing_claims_on_machine_and_core_transitions() {
    use ruscv_sim::ext::oracle::find_base_encoding_collision_with_svinval;
    use ruscv_sim::ext::{
        CompositionRoute, ContextStatusClass, EncodingClaim, ExtensionClass, ExtensionConfigError,
        ExtensionDescriptor, ExtensionExecError, ExtensionExecOutcome, ExtensionHost, ExtensionId,
        ExtensionInstruction, ExtensionRegistry, IsaExtension, TransactionBudget,
    };
    use ruscv_sim::machine::{Machine, MachineError};
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::RiscvCore;
    use std::sync::{Arc, Mutex};

    #[derive(Debug)]
    struct ConflictExt {
        desc: ExtensionDescriptor,
    }
    impl IsaExtension for ConflictExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn execute(
            &self,
            _inst: ExtensionInstruction,
            _host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            unreachable!()
        }
    }

    let make_ext = |name: &str, claims: Vec<EncodingClaim>| -> Arc<dyn IsaExtension> {
        Arc::new(ConflictExt {
            desc: ExtensionDescriptor {
                id: ExtensionId::new(name, "0.1.0"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: "DraftSvinvalCollision".into(),
                    spec_version: "0.1".into(),
                    ratified: false,
                    misa_bit: None,
                },
                encodings: claims,
                csrs: Vec::new(),
                has_state: false,
                context_status: ContextStatusClass::None,
                program_buffer_eligible: true,
                budget: TransactionBudget::ZERO,
            },
        })
    };

    let exact_sinval = EncodingClaim::new_32(0xFE00_7FFF, 0x1600_0073);
    let masked_sinval = EncodingClaim::new_32(0xFE00_707F, 0x1600_0073); // overlaps rd==0
    let exact_sfence_w = EncodingClaim::new_32(u32::MAX, 0x1800_0073);
    let exact_sfence_ir = EncodingClaim::new_32(u32::MAX, 0x1810_0073);
    let adjacent_legal_rs2_2 = EncodingClaim::new_32(u32::MAX, 0x1820_0073);
    let adjacent_legal_rd1 = EncodingClaim::new_32(0xFE00_7FFF, 0x1600_00F3); // rd=1 on funct7=0x0B

    // 1. Oracle reports collisions iff svinval == true; adjacent encodings remain free.
    for claim in [exact_sinval, masked_sinval, exact_sfence_w, exact_sfence_ir] {
        assert!(
            find_base_encoding_collision_with_svinval(IsaProfile::Rv64ima, false, claim).is_none()
        );
        assert!(
            find_base_encoding_collision_with_svinval(IsaProfile::Rv64ima, true, claim).is_some()
        );
    }
    for legal in [adjacent_legal_rs2_2, adjacent_legal_rd1] {
        assert!(
            find_base_encoding_collision_with_svinval(IsaProfile::Rv64ima, true, legal).is_none()
        );
    }

    // 2. ExtensionRegistry::build_with_capabilities & Machine::install reject conflicting claims when svinval=true.
    for claim in [exact_sinval, masked_sinval, exact_sfence_w, exact_sfence_ir] {
        let ext = make_ext("conflict-svinval", vec![claim]);
        let err = ExtensionRegistry::build_with_capabilities(
            IsaProfile::Rv64imafdc,
            MaxPagingMode::Sv39,
            true,
            CompositionRoute::Bounded,
            vec![ext.clone()],
        )
        .expect_err("svinval=true must reject colliding claim");
        assert!(matches!(
            err,
            ExtensionConfigError::BaseEncodingCollision { .. }
        ));

        let mut cfg = MachineConfig::new(PlatformKind::Native).with_svinval(true);
        cfg.extensions.push(ext);
        let machine = Machine::new(cfg);
        let image = Arc::new(
            LoadImage::from_raw_binary(BASE, BASE, &0x0000_0013u32.to_le_bytes()).unwrap(),
        );
        let install_err = machine
            .install(image)
            .expect_err("Machine::install must reject colliding claim when svinval=true");
        assert!(matches!(
            install_err,
            MachineError::Extension(ExtensionConfigError::BaseEncodingCollision { .. })
        ));
    }

    // 3. RiscvCore::set_svinval(true) transactionally rejects previously-installed conflicting claims
    //    and rolls back svinval to false, while allowing adjacent legal claims.
    let mem: Arc<Mutex<dyn ruscv_sim::memory::MemoryInterface + Send + Sync>> =
        Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
    let mut core = RiscvCore::new(mem.clone(), mem);
    core.compose_isa(
        IsaProfile::Rv64imafdc,
        vec![make_ext("pre-installed-sinval", vec![exact_sinval])],
        CompositionRoute::Bounded,
    )
    .expect("allowed while svinval=false");
    assert!(!core.svinval());

    let err = core
        .set_svinval(true)
        .expect_err("set_svinval(true) must reject colliding pre-installed extension");
    assert!(matches!(
        err,
        ExtensionConfigError::BaseEncodingCollision { .. }
    ));
    assert!(
        !core.svinval(),
        "failed set_svinval(true) must roll back cleanly"
    );
    assert!(!core.state().csr.svinval());

    // Adjacent legal claims succeed under set_svinval(true).
    core.compose_isa(
        IsaProfile::Rv64imafdc,
        vec![make_ext(
            "adjacent-legal",
            vec![adjacent_legal_rs2_2, adjacent_legal_rd1],
        )],
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.set_svinval(true)
        .expect("adjacent legal claims must remain accepted");
    assert!(core.svinval());

    // 4. Enabling Svinval on a live Rva23U64 core preserves live RVV extension state
    //    (does NOT reinitialize ext_states via install_composed_registry).
    let mem_rvv: Arc<Mutex<dyn ruscv_sim::memory::MemoryInterface + Send + Sync>> =
        Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
    let mut rvv_core = RiscvCore::new(mem_rvv.clone(), mem_rvv);
    rvv_core
        .compose_isa(IsaProfile::Rva23U64, Vec::new(), CompositionRoute::Bounded)
        .unwrap();
    rvv_core
        .state_mut()
        .csr
        .write_as_machine(ruscv_sim::csr::machine::MSTATUS, 1 << 9) // VS = Initial
        .unwrap();
    // Write non-zero vstart (0x008) to verify live RVV extension state survives set_svinval(true).
    rvv_core.write_csr_as_machine(0x008, 7).unwrap();
    assert_eq!(rvv_core.read_csr_as_machine(0x008).unwrap(), 7);
    rvv_core.set_svinval(true).unwrap();
    assert!(rvv_core.svinval());
    assert_eq!(
        rvv_core.read_csr_as_machine(0x008).unwrap(),
        7,
        "set_svinval(true) must preserve live RVV extension state"
    );
}
