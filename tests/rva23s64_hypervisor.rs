#![allow(dead_code)]
mod common;

use common::public_elf::{self as elf, addi, lui, ori, sd, slli, BASE, TOHOST};
use ruscv_sim::csr::{
    hstatus, hypervisor, machine, mstatus, supervisor, unprivileged, virtualization, MISA_H_BIT,
};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::load_and_run_image_with_config_and_rx;
use ruscv_sim::isa::{IsaProfile, MaxPagingMode, PmpEntries};
use ruscv_sim::machine::{MachineConfig, PlatformKind};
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

fn bltu(rs1: u8, rs2: u8, offset: i32) -> u32 {
    let imm = offset as u32;
    let b12 = (imm >> 12) & 1;
    let b11 = (imm >> 11) & 1;
    let b10_5 = (imm >> 5) & 0x3f;
    let b4_1 = (imm >> 1) & 0xf;
    (b12 << 31)
        | (b10_5 << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (0b110 << 12)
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

fn lw(rd: u8, rs1: u8, imm: i32) -> u32 {
    let imm12 = (imm as u32) & 0xfff;
    (imm12 << 20) | (u32::from(rs1) << 15) | (0b010 << 12) | (u32::from(rd) << 7) | 0x03
}

fn mret() -> u32 {
    0x3020_0073
}

fn sret() -> u32 {
    0x1020_0073
}

fn wfi() -> u32 {
    0x1050_0073
}

fn sfence_vma() -> u32 {
    0x1200_0073
}

fn ecall() -> u32 {
    0x0000_0073
}

fn andi(rd: u8, rs1: u8, imm: i32) -> u32 {
    let imm12 = (imm as u32) & 0xfff;
    (imm12 << 20) | (u32::from(rs1) << 15) | (0b111 << 12) | (u32::from(rd) << 7) | 0x13
}

fn auipc(rd: u8, imm20: u32) -> u32 {
    0x17 | ((rd as u32) << 7) | (imm20 << 12)
}

fn and(rd: u8, rs1: u8, rs2: u8) -> u32 {
    (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | (0b111 << 12) | (u32::from(rd) << 7) | 0x33
}

fn sub(rd: u8, rs1: u8, rs2: u8) -> u32 {
    (0b0100000 << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (u32::from(rd) << 7)
        | 0x33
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

fn patch_branch(code: &mut [u32], idx: usize, target_idx: usize, ctor: fn(u8, u8, i32) -> u32) {
    let orig = code[idx];
    let rs1 = ((orig >> 15) & 0x1f) as u8;
    let rs2 = ((orig >> 20) & 0x1f) as u8;
    let off = ((target_idx as isize - idx as isize) * 4) as i32;
    code[idx] = ctor(rs1, rs2, off);
}

fn patch_branch_here(code: &mut [u32], idx: usize, ctor: fn(u8, u8, i32) -> u32) {
    let target_idx = code.len();
    patch_branch(code, idx, target_idx, ctor);
}

fn patch_jal(code: &mut [u32], idx: usize, rd: u8, target_idx: usize) {
    let off = ((target_idx as isize - idx as isize) * 4) as i32;
    code[idx] = jal(rd, off);
}

fn words_to_elf(code: &[u32]) -> Vec<u8> {
    elf::elf_with_placement(code, 0, BASE, Some(TOHOST), 0x4000)
}

#[test]
fn simulator_hypervisor_capability_defaults_and_opt_in() {
    for isa in [
        IsaProfile::Rv64ima,
        IsaProfile::Rv64imac,
        IsaProfile::Rv64imafd,
        IsaProfile::Rv64imafdc,
        IsaProfile::Rva23Scalar,
        IsaProfile::Rva23U64,
    ] {
        assert!(!isa.default_hypervisor());
        let sim = RiscVSimulator::new_with_isa(0x4000, isa);
        assert!(!sim.hypervisor());
    }

    let sim = RiscVSimulator::new_with_all_capabilities(
        0x4000,
        IsaProfile::Rva23Scalar,
        Some(MaxPagingMode::Sv48),
        PmpEntries::Disabled,
        Some(false),
        true,
        true,
        true,
        true,
        true,
        Vec::new(),
    )
    .expect("build simulator with hypervisor");
    assert!(sim.hypervisor());
}

fn build_hypervisor_lifecycle_guest_elf() -> Vec<u8> {
    // Registers preserved across guest checks:
    //   x20 = fail code (0 => pass)
    //   x21 = M-trap count
    //   x22 = HS-trap count
    //   x23 = VS-trap count
    //
    // Flow:
    // 1. M-mode verifies misa.H == 1, mideleg bits 2/6/10 == 1, sets medeleg/mideleg,
    //    sets mcounteren.TM=1, hcounteren.TM=1, htimedelta=100, vsscratch=0x5555, sscratch=0x1111.
    //    Enters VS-mode via MRET (MPP=S, MPV=1).
    // 2. VS-mode (V=1):
    //    - csrr sscratch -> 0x5555 (substituted vsscratch)
    //    - csrr hstatus -> traps VirtualInstruction (22) to M-mode, M-trap sets x10=mcause, x11=MPV, x12=GVA, skips mepc+=4
    //    - unaligned lw at BASE+1 -> delegated by medeleg to HS-mode (not in hedeleg), HS-trap checks scause==4, SPV==1, SPVP==1, GVA==1, stval==BASE+1, steps sepc+=4, sret back to VS!
    //    - wfi with hstatus.VTW=1 (mstatus.TW=0) -> VirtualInstruction (22) to M-mode
    //    - sfence.vma with hstatus.VTVM=1 (mstatus.TVM=1) -> VirtualInstruction (22) to M-mode (mstatus.TVM ignored!)
    //    - ecall in VS-mode -> delegated to M-mode as cause 10 (EcallVs), M-trap switches MPP=M and returns!
    //    - Verify via hstatus.SPV=1 + sstatus.SPP=0 from HS-mode -> sret enters VU-mode (V=1, U);
    //      csrr sstatus in VU-mode -> VirtualInstruction (22) to HS-mode (hedeleg empty);
    //      ecall in VU-mode -> cause 8 (EcallU) to HS-mode (with SPV=1, SPVP=0)!
    let mut code: Vec<u32> = Vec::new();
    code.push(jal(0, 0)); // [0] main

    // === M-mode trap handler ===
    let m_trap_idx = code.len();
    code.push(addi(21, 21, 1));
    code.push(csrr(10, machine::MCAUSE));
    code.push(csrr(11, machine::MSTATUS));
    code.push(csrr(12, machine::MEPC));
    // If mcause == 10 (EcallVs): clear MPV, set MPP=M(3), mepc += 4, mret back as M-mode
    code.push(addi(13, 0, 10));
    let m_not_ecallvs = code.len();
    code.push(bne(10, 13, 0));
    // Switch back to M-mode via mstatus.MPP = 3, clear MPV (bit 39)
    push_li64(&mut code, 14, mstatus::MPV);
    code.push(csrc(machine::MSTATUS, 14));
    push_li64(&mut code, 14, mstatus::MPP);
    code.push(csrs(machine::MSTATUS, 14));
    code.push(addi(12, 12, 4));
    code.push(csrw(machine::MEPC, 12));
    code.push(mret());

    let m_check_vi = code.len();
    patch_branch(&mut code, m_not_ecallvs, m_check_vi, bne);
    // Expect mcause == 22 (VirtualInstruction), mstatus.MPV==1, mstatus.GVA==0
    code.push(addi(13, 0, 22));
    let m_ok_vi = code.len();
    code.push(beq(10, 13, 0));
    push_halt_tohost(&mut code, 3); // fail code 3: unexpected M-mode trap cause
    let m_vi_cont = code.len();
    patch_branch(&mut code, m_ok_vi, m_vi_cont, beq);
    push_li64(&mut code, 14, mstatus::MPV | mstatus::GVA);
    code.push(csrr(15, machine::MSTATUS));
    code.push(and(15, 15, 14));
    push_li64(&mut code, 16, mstatus::MPV);
    let m_mpv_gva_ok = code.len();
    code.push(beq(15, 16, 0));
    push_halt_tohost(&mut code, 4); // fail code 4: expected MPV=1, GVA=0
    let m_mpv_gva_cont = code.len();
    patch_branch(&mut code, m_mpv_gva_ok, m_mpv_gva_cont, beq);
    code.push(addi(12, 12, 4));
    code.push(csrw(machine::MEPC, 12));
    code.push(mret());

    // === HS-mode trap handler ===
    let hs_trap_idx = code.len();
    code.push(addi(22, 22, 1));
    code.push(csrr(24, supervisor::SCAUSE)); // scause
    code.push(csrr(25, hypervisor::HSTATUS)); // hstatus
    code.push(csrr(26, supervisor::SEPC));
    code.push(csrr(27, supervisor::STVAL)); // stval
                                            // If scause == 8 (EcallU from VU): exit VU->HS test into M-mode via ecall (to M-trap? Wait: EcallS in HS goes to M if medeleg[9]==0!)
    code.push(addi(13, 0, 8));
    let hs_not_ecallu = code.len();
    code.push(bne(24, 13, 0));
    // Verify hstatus.SPV == 1 (bit 7) and hstatus.SPVP == 0 (bit 8)
    code.push(andi(14, 25, 0x180));
    code.push(addi(15, 0, 0x80));
    let hs_ecallu_ok = code.len();
    code.push(beq(14, 15, 0));
    push_halt_tohost(&mut code, 5);
    let hs_done = code.len();
    patch_branch(&mut code, hs_ecallu_ok, hs_done, beq);
    // Done! Halt pass!
    push_halt_tohost(&mut code, 1);

    let hs_step = code.len();
    patch_branch(&mut code, hs_not_ecallu, hs_step, bne);
    // Advance sepc by 4 and sret back to VS/VU
    code.push(addi(26, 26, 4));
    code.push(csrw(supervisor::SEPC, 26));
    code.push(sret());

    // === main ===
    let main_idx = code.len();
    patch_jal(&mut code, 0, 0, main_idx);
    code.push(addi(21, 0, 0));
    code.push(addi(22, 0, 0));
    // Hold BASE (0x0000_0000_8000_0000) in x28 so small PC offsets never sign-extend bit 31.
    push_li64(&mut code, 28, BASE);

    // Check misa.H (bit 7) == 1
    code.push(csrr(1, machine::MISA));
    code.push(andi(2, 1, MISA_H_BIT as i32));
    let misa_ok = code.len();
    code.push(bne(2, 0, 0));
    push_halt_tohost(&mut code, 7);
    let after_misa = code.len();
    patch_branch(&mut code, misa_ok, after_misa, bne);

    // Check mideleg bits 2,6,10 (0x444) hardwired 1
    code.push(csrw(machine::MIDELEG, 0));
    code.push(csrr(1, machine::MIDELEG));
    code.push(andi(2, 1, 0x444));
    code.push(addi(3, 0, 0x444));
    let mideleg_ok = code.len();
    code.push(beq(2, 3, 0));
    push_halt_tohost(&mut code, 9);
    let after_mideleg = code.len();
    patch_branch(&mut code, mideleg_ok, after_mideleg, beq);

    // Setup trap vectors and delegation:
    // medeleg: delegate LoadAddressMisaligned (4), EcallU (8), and VirtualInstruction? No, keep VirtualInstruction in M-mode first!
    // Wait: delegate LoadAddressMisaligned (bit 4) and EcallU (bit 8) to HS; keep VirtualInstruction (bit 22) and EcallVs (bit 10) for M-mode!
    push_li64(&mut code, 1, (BASE as usize + m_trap_idx * 4) as u64);
    code.push(csrw(machine::MTVEC, 1));
    push_li64(&mut code, 1, (BASE as usize + hs_trap_idx * 4) as u64);
    code.push(csrw(supervisor::STVEC, 1));
    push_li64(&mut code, 1, (1 << 4) | (1 << 8));
    code.push(csrw(machine::MEDELEG, 1));

    // Setup counteren, htimedelta, sscratch vs vsscratch, hstatus.VTW | VTVM
    code.push(addi(1, 0, 0b10)); // TM bit
    code.push(csrw(machine::MCOUNTEREN, 1));
    code.push(csrw(hypervisor::HCOUNTEREN, 1));
    code.push(addi(1, 0, 100));
    code.push(csrw(hypervisor::HTIMEDELTA, 1));
    push_li64(&mut code, 1, 0x1111);
    code.push(csrw(supervisor::SSCRATCH, 1));
    push_li64(&mut code, 1, 0x5555);
    code.push(csrw(virtualization::VSSCRATCH, 1));
    push_li64(&mut code, 1, (1 << 21) | (1 << 20)); // hstatus.VTW | VTVM
    code.push(csrw(hypervisor::HSTATUS, 1));
    // Also set mstatus.TVM=1 to test sfence.vma traps as VirtualInstruction(22) when V=1, not Illegal(2)
    push_li64(
        &mut code,
        1,
        mstatus::TVM | mstatus::MPV | (1 << mstatus::MPP_SHIFT),
    );
    code.push(csrw(machine::MSTATUS, 1));

    let mepc_slot = code.len();
    code.push(addi(1, 28, 0));
    code.push(csrw(machine::MEPC, 1));
    code.push(mret());

    let actual_vs_entry = code.len();
    code[mepc_slot] = addi(1, 28, (actual_vs_entry * 4) as i32);

    // === Now in VS-mode (V=1)! ===
    // 1. sscratch reads vsscratch (0x5555)
    code.push(csrr(1, supervisor::SSCRATCH));
    push_li64(&mut code, 2, 0x5555);
    let vs_scratch_ok = code.len();
    code.push(beq(1, 2, 0));
    push_halt_tohost(&mut code, 11);
    let after_vs_scratch = code.len();
    patch_branch(&mut code, vs_scratch_ok, after_vs_scratch, beq);

    // 2. csrr time >= 100 (due to htimedelta=100)
    code.push(csrr(1, unprivileged::TIME));
    code.push(addi(2, 0, 100));
    let time_ok = code.len();
    code.push(bltu(1, 2, 0));
    // good: time >= 100
    let jmp_time_ok = code.len();
    code.push(jal(0, 0));
    let fail_time = code.len();
    patch_branch(&mut code, time_ok, fail_time, bltu);
    push_halt_tohost(&mut code, 13);
    let cont_time = code.len();
    patch_jal(&mut code, jmp_time_ok, 0, cont_time);

    // 3. Access hstatus from VS-mode -> VirtualInstruction(22) to M-mode (x21: 0 -> 1)
    code.push(csrr(1, hypervisor::HSTATUS));
    code.push(addi(2, 0, 1));
    let vi1_ok = code.len();
    code.push(beq(21, 2, 0));
    push_halt_tohost(&mut code, 21);
    let after_vi1 = code.len();
    patch_branch(&mut code, vi1_ok, after_vi1, beq);

    // 4. wfi with hstatus.VTW=1 -> VirtualInstruction(22) to M-mode (x21: 1 -> 2)
    code.push(wfi());
    code.push(addi(2, 0, 2));
    let vi2_ok = code.len();
    code.push(beq(21, 2, 0));
    push_halt_tohost(&mut code, 23);
    let after_vi2 = code.len();
    patch_branch(&mut code, vi2_ok, after_vi2, beq);

    // 5. sfence.vma with hstatus.VTVM=1 & mstatus.TVM=1 -> VirtualInstruction(22) to M-mode (x21: 2 -> 3)
    code.push(sfence_vma());
    code.push(addi(2, 0, 3));
    let vi3_ok = code.len();
    code.push(beq(21, 2, 0));
    push_halt_tohost(&mut code, 25);
    let after_vi3 = code.len();
    patch_branch(&mut code, vi3_ok, after_vi3, beq);

    // 6. Unaligned load (BASE+1) -> delegated to HS-mode (scause == 4, stval == BASE+1, hstatus.SPV=1, SPVP=1, GVA=1)
    push_li64(&mut code, 1, BASE + 1);
    code.push(lw(2, 1, 0));
    // Verify HS trap handler ran (x22 == 1), scause (x24) == 4, stval (x27) == BASE + 1,
    // and hstatus (x25) had SPV|SPVP|GVA (0x1C0).
    code.push(addi(2, 0, 1));
    let hs_cnt_ok = code.len();
    code.push(beq(22, 2, 0));
    push_halt_tohost(&mut code, 15);
    let chk_scause = code.len();
    patch_branch(&mut code, hs_cnt_ok, chk_scause, beq);

    code.push(addi(2, 0, 4));
    let scause_ok = code.len();
    code.push(beq(24, 2, 0));
    push_halt_tohost(&mut code, 27);
    let chk_stval = code.len();
    patch_branch(&mut code, scause_ok, chk_stval, beq);

    push_li64(&mut code, 2, BASE + 1);
    let stval_ok = code.len();
    code.push(beq(27, 2, 0));
    push_halt_tohost(&mut code, 29);
    let chk_gva = code.len();
    patch_branch(&mut code, stval_ok, chk_gva, beq);

    code.push(andi(2, 25, 0x1C0));
    code.push(addi(3, 0, 0x1C0));
    let gva_ok = code.len();
    code.push(beq(2, 3, 0));
    push_halt_tohost(&mut code, 17);
    let after_gva = code.len();
    patch_branch(&mut code, gva_ok, after_gva, beq);

    // 7. ecall in VS-mode -> M-mode trap with cause 10, switches us back to M-mode!
    code.push(ecall());
    // Now back in M-mode! Add medeleg bit 22 (VirtualInstruction) so HS-mode catches VU csrr sstatus.
    push_li64(&mut code, 1, (1 << 4) | (1 << 8) | (1 << 22));
    code.push(csrw(machine::MEDELEG, 1));
    // Enter VU-mode via sret from HS? Actually enter HS via mret first, then sret with SPV=1, SPP=0 to VU-mode!
    push_li64(&mut code, 1, hstatus::SPV);
    code.push(csrw(hypervisor::HSTATUS, 1));
    push_li64(&mut code, 1, 0); // SPP=0 -> U (or VU with SPV=1)
    code.push(csrw(supervisor::SSTATUS, 1));
    let vu_mepc_slot = code.len();
    code.push(addi(1, 28, 0));
    code.push(csrw(supervisor::SEPC, 1));
    // First MRET to HS-mode:
    push_li64(&mut code, 1, 1 << mstatus::MPP_SHIFT);
    code.push(csrw(machine::MSTATUS, 1));
    let hs_tramp_slot = code.len();
    code.push(addi(1, 28, 0));
    code.push(csrw(machine::MEPC, 1));
    code.push(mret());

    let hs_tramp_idx = code.len();
    code[hs_tramp_slot] = addi(1, 28, (hs_tramp_idx * 4) as i32);
    // HS executes sret -> enters VU-mode!
    code.push(sret());

    let vu_entry_idx = code.len();
    code[vu_mepc_slot] = addi(1, 28, (vu_entry_idx * 4) as i32);

    // === Now in VU-mode (V=1, U)! ===
    // 1. csrr sstatus -> VirtualInstruction (22) to HS-mode (x24 == 22)
    code.push(csrr(1, supervisor::SSTATUS));
    code.push(addi(2, 0, 22));
    let vu_vi_ok = code.len();
    code.push(beq(24, 2, 0));
    push_halt_tohost(&mut code, 19);
    let cont_vu = code.len();
    patch_branch(&mut code, vu_vi_ok, cont_vu, beq);

    // 2. ecall in VU-mode -> HS-mode trap (cause 8, SPV=1, SPVP=0) which halts tohost=1!
    code.push(ecall());
    push_halt_tohost(&mut code, 21);

    words_to_elf(&code)
}

#[test]
fn public_elf_hypervisor_m_hs_vs_vu_lifecycle_and_csr_substitution() {
    let elf_bytes = build_hypervisor_lifecycle_guest_elf();
    let image = Arc::new(LoadImage::parse(&elf_bytes).expect("valid ELF"));
    let cfg = MachineConfig::new(PlatformKind::Native).with_hypervisor(true);
    let result = load_and_run_image_with_config_and_rx(
        image,
        cfg,
        Some(50_000),
        None,
        None,
        false,
        None,
        None,
    )
    .expect("run hypervisor guest");
    assert_eq!(result.exit_code, 0, "guest failed: {result:?}");
}

#[test]
fn public_elf_hypervisor_cli_flag_and_fast_batch_parity() {
    let mut code = Vec::new();
    // Guest writes tohost = 1 if misa.H != 0 else tohost = 3 (exit code 1)
    code.push(csrr(1, machine::MISA));
    code.push(andi(2, 1, MISA_H_BIT as i32));
    let no_h_idx = code.len();
    code.push(beq(2, 0, 0));
    push_halt_tohost(&mut code, 1);
    let no_h_target = code.len();
    patch_branch(&mut code, no_h_idx, no_h_target, beq);
    push_halt_tohost(&mut code, 3);
    let elf_bytes = words_to_elf(&code);

    let tmp_dir = tempfile::tempdir().unwrap();
    let elf_path = tmp_dir.path().join("h_cli_probe.elf");
    std::fs::write(&elf_path, &elf_bytes).unwrap();

    let bin = env!("CARGO_BIN_EXE_ruscv-sim");
    let with_h = Command::new(bin)
        .args(["run", elf_path.to_str().unwrap(), "--hypervisor"])
        .output()
        .expect("run ruscv-sim --hypervisor");
    assert!(
        with_h.status.success(),
        "expected success with --hypervisor: stdout={} stderr={}",
        String::from_utf8_lossy(&with_h.stdout),
        String::from_utf8_lossy(&with_h.stderr)
    );

    let without_h = Command::new(bin)
        .args(["run", elf_path.to_str().unwrap()])
        .output()
        .expect("run ruscv-sim without --hypervisor");
    assert!(
        !without_h.status.success(),
        "expected non-zero exit when --hypervisor omitted"
    );

    // Fast-batch vs single-step parity on the full lifecycle guest.
    let lifecycle_elf = build_hypervisor_lifecycle_guest_elf();
    let image = Arc::new(LoadImage::parse(&lifecycle_elf).unwrap());
    let fast_res = load_and_run_image_with_config_and_rx(
        image.clone(),
        MachineConfig::new(PlatformKind::Native).with_hypervisor(true),
        Some(50_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    let mut step_cfg = MachineConfig::new(PlatformKind::Native).with_hypervisor(true);
    step_cfg.verbose = true;
    let step_res = load_and_run_image_with_config_and_rx(
        image,
        step_cfg,
        Some(50_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(fast_res.exit_code, 0);
    assert_eq!(step_res.exit_code, 0);
    assert_eq!(fast_res.cycles, step_res.cycles);
}

#[test]
fn public_elf_hs_sip_alias_interrupt_preemption_vstimecmp_and_mprv_mpv() {
    // End-to-end public ELF regression for Round 1 P1-1..P1-4 fixes:
    //  - Fail code 3: HS sie/sip exposes virtual bits or csrc sip clears hvip.VSSIP (P1-1)
    //  - Fail code 5: V=0 non-hideleg VSSI did not trap to HS with scause=(1<<63)|2 (P1-2)
    //  - Fail code 7: V=1 HS LCOFI did not preempt VS VSEI or wrong first-entry sepc (P1-2)
    //  - Fail code 9: explicit HS/VS 0x24D under menvcfg.STCE=0 / mcounteren.TM=0 wrong cause (P1-4)
    //  - Fail code 11: MPRV+MPV lw bypassed vsatp or lost GVA=1/MPV=0 (P1-3)
    //  - Fail code 13: MPRV+MPV misaligned lw lost GVA=1/MPV=0 (P1-3)
    let mut code: Vec<u32> = Vec::new();
    code.push(jal(0, 0)); // [0] main

    // M-trap handler:
    //   x15 = mcause, x18 = mstatus, x12 = mepc.
    //   If mcause == 9 or 10 (EcallS/EcallVs): clear MPV, set MPP=M, mepc+=4, mret.
    //   Else: x9 = mcause, x18 = mstatus, mepc+=4, mret.
    let m_trap_idx = code.len();
    code.push(csrr(15, machine::MCAUSE));
    code.push(addi(14, 0, 9));
    let m_not_ecalls = code.len();
    code.push(bne(15, 14, 0));
    let m_elevate_idx = code.len();
    push_li64(&mut code, 14, mstatus::MPV);
    code.push(csrc(machine::MSTATUS, 14));
    push_li64(&mut code, 14, mstatus::MPP);
    code.push(csrs(machine::MSTATUS, 14));
    let m_step_ret = code.len();
    code.push(csrr(14, machine::MEPC));
    code.push(addi(14, 14, 4));
    code.push(csrw(machine::MEPC, 14));
    code.push(mret());

    let m_check_10 = code.len();
    patch_branch(&mut code, m_not_ecalls, m_check_10, bne);
    code.push(addi(14, 0, 10));
    let m_is_ecallvs = code.len();
    code.push(beq(15, 14, 0));
    code.push(addi(9, 15, 0));
    code.push(csrr(18, machine::MSTATUS));
    let m_to_ret = code.len();
    code.push(jal(0, 0));
    patch_branch(&mut code, m_is_ecallvs, m_elevate_idx, beq);
    patch_jal(&mut code, m_to_ret, 0, m_step_ret);

    // HS-trap handler:
    //   x19 = scause, x20 = sepc (only capture first entry if x25 == 0, then x25 += 1).
    //   Clear LCOFI (sip/mip bit 13), VSSI (hvip bit 2), SPIE (bit 5), sret.
    let hs_trap_idx = code.len();
    let hs_skip_cap = code.len() + 3;
    code.push(bne(
        25,
        0,
        (hs_skip_cap as isize - code.len() as isize) as i32 * 4,
    ));
    code.push(csrr(19, supervisor::SCAUSE));
    code.push(csrr(20, supervisor::SEPC));
    code.push(addi(25, 25, 1));
    code.push(addi(14, 0, 1));
    code.push(slli(14, 14, 13));
    code.push(csrc(supervisor::SIP, 14));
    code.push(addi(14, 0, 4));
    code.push(csrc(hypervisor::HVIP, 14));
    code.push(addi(14, 0, 0x20));
    code.push(csrc(supervisor::SSTATUS, 14));
    code.push(sret());

    // VS-trap handler:
    //   x21 = vs_count += 1; clear vsstatus.SPIE; sret
    let vs_trap_idx = code.len();
    code.push(addi(21, 21, 1));
    code.push(addi(14, 0, 0x20));
    code.push(csrc(supervisor::SSTATUS, 14));
    code.push(sret());

    // === main ===
    let main_idx = code.len();
    patch_jal(&mut code, 0, 0, main_idx);
    push_li64(&mut code, 5, BASE + (m_trap_idx as u64) * 4);
    code.push(csrw(machine::MTVEC, 5));
    push_li64(&mut code, 5, BASE + (hs_trap_idx as u64) * 4);
    code.push(csrw(supervisor::STVEC, 5));
    push_li64(&mut code, 5, BASE + (vs_trap_idx as u64) * 4);
    code.push(csrw(virtualization::VSTVEC, 5));
    code.push(addi(5, 0, -1));
    code.push(csrw(machine::PMPADDR0, 5));
    code.push(addi(5, 0, 0x1F));
    code.push(csrw(machine::PMPCFG0, 5));

    // (1) P1-1: hie=hvip=hideleg=0x444; in HS read sie/sip, csrc sip/sie 0x444 -> hvip/hie stay 0x444
    push_li64(&mut code, 5, 0x444);
    code.push(csrw(hypervisor::HIE, 5));
    code.push(csrw(hypervisor::HVIP, 5));
    code.push(csrw(hypervisor::HIDELEG, 5));
    push_li64(&mut code, 5, 1 << mstatus::MPP_SHIFT);
    code.push(csrw(machine::MSTATUS, 5));
    let push_mret_to_next = |code: &mut Vec<u32>| {
        code.push(auipc(5, 0));
        code.push(addi(5, 5, 16));
        code.push(csrw(machine::MEPC, 5));
        code.push(mret());
    };
    push_mret_to_next(&mut code);

    code.push(csrr(22, supervisor::SIE));
    code.push(csrr(23, supervisor::SIP));
    push_li64(&mut code, 5, 0x444);
    code.push(csrc(supervisor::SIP, 5));
    code.push(csrc(supervisor::SIE, 5));
    code.push(ecall());
    let p1_ok1 = code.len();
    code.push(beq(22, 0, 0));
    push_halt_tohost(&mut code, 3);
    patch_branch_here(&mut code, p1_ok1, beq);
    let p1_ok2 = code.len();
    code.push(beq(23, 0, 0));
    push_halt_tohost(&mut code, 3);
    patch_branch_here(&mut code, p1_ok2, beq);
    code.push(csrr(5, hypervisor::HVIP));
    push_li64(&mut code, 6, 0x444);
    let p1_ok3 = code.len();
    code.push(beq(5, 6, 0));
    push_halt_tohost(&mut code, 3);
    patch_branch_here(&mut code, p1_ok3, beq);
    code.push(csrr(5, hypervisor::HIE));
    let p1_ok4 = code.len();
    code.push(beq(5, 6, 0));
    push_halt_tohost(&mut code, 3);
    patch_branch_here(&mut code, p1_ok4, beq);

    // (2) P1-2(a): V=0, HS SIE=1, hideleg=0, hie=hvip=4 -> HS takes scause=(1<<63)|2
    code.push(csrw(hypervisor::HIDELEG, 0));
    code.push(addi(5, 0, 4));
    code.push(csrw(hypervisor::HIE, 5));
    code.push(csrw(hypervisor::HVIP, 5));
    code.push(addi(25, 0, 0));
    push_li64(&mut code, 5, (1 << mstatus::MPP_SHIFT) | mstatus::SIE);
    code.push(csrw(machine::MSTATUS, 5));
    push_mret_to_next(&mut code);
    code.push(addi(0, 0, 0));
    code.push(ecall());
    push_li64(&mut code, 5, (1u64 << 63) | 2);
    let p2a_ok = code.len();
    code.push(beq(19, 5, 0));
    push_halt_tohost(&mut code, 5);
    patch_branch_here(&mut code, p2a_ok, beq);

    // (3) P1-2(b): V=1, VS.SIE=1, LCOFI (HS) + VSEI (VS) pending -> HS LCOFI fires FIRST with sepc == vs_c
    push_li64(&mut code, 5, (1 << 13) | (1 << 10));
    code.push(csrw(machine::MIDELEG, 5));
    code.push(csrw(machine::MIE, 5));
    push_li64(&mut code, 5, 1 << 13);
    code.push(csrw(machine::MIP, 5));
    push_li64(&mut code, 5, 1 << 10);
    code.push(csrw(hypervisor::HIDELEG, 5));
    code.push(csrw(hypervisor::HVIP, 5));
    code.push(addi(5, 0, mstatus::SIE as i32));
    code.push(csrw(virtualization::VSSTATUS, 5));
    code.push(addi(25, 0, 0));
    code.push(addi(21, 0, 0));
    push_li64(&mut code, 5, mstatus::MPV | (1 << mstatus::MPP_SHIFT));
    code.push(csrw(machine::MSTATUS, 5));
    push_mret_to_next(&mut code);
    let vs_c_addr = BASE + (code.len() as u64) * 4;
    code.push(addi(0, 0, 0));
    code.push(ecall());
    push_li64(&mut code, 5, (1u64 << 63) | 13);
    let p2b_ok1 = code.len();
    code.push(beq(19, 5, 0));
    push_halt_tohost(&mut code, 7);
    patch_branch_here(&mut code, p2b_ok1, beq);
    push_li64(&mut code, 5, vs_c_addr);
    let p2b_ok2 = code.len();
    code.push(beq(20, 5, 0));
    push_halt_tohost(&mut code, 7);
    patch_branch_here(&mut code, p2b_ok2, beq);
    code.push(addi(5, 0, 1));
    let p2b_ok3 = code.len();
    code.push(beq(25, 5, 0));
    push_halt_tohost(&mut code, 7);
    patch_branch_here(&mut code, p2b_ok3, beq);
    let p2b_ok4 = code.len();
    code.push(beq(21, 5, 0));
    push_halt_tohost(&mut code, 7);
    patch_branch_here(&mut code, p2b_ok4, beq);
    code.push(csrw(hypervisor::HVIP, 0));
    code.push(csrw(machine::MIE, 0));

    // (4) P1-4: HS & VS 0x24D under menvcfg.STCE=0 -> cause 2; under mcounteren.TM=0 -> cause 2
    code.push(csrw(machine::MENVCFG, 0));
    code.push(addi(5, 0, 2));
    code.push(csrw(machine::MCOUNTEREN, 5));
    push_li64(&mut code, 5, 1 << mstatus::MPP_SHIFT);
    code.push(csrw(machine::MSTATUS, 5));
    push_mret_to_next(&mut code);
    code.push(csrr(5, virtualization::VSTIMECMP));
    code.push(ecall());
    code.push(addi(5, 0, 2));
    let p4_ok1 = code.len();
    code.push(beq(9, 5, 0));
    push_halt_tohost(&mut code, 9);
    patch_branch_here(&mut code, p4_ok1, beq);

    code.push(addi(9, 0, 0));
    push_li64(&mut code, 5, 1u64 << 63);
    code.push(csrw(machine::MENVCFG, 5));
    code.push(csrw(machine::MCOUNTEREN, 0));
    push_li64(&mut code, 5, mstatus::MPV | (1 << mstatus::MPP_SHIFT));
    code.push(csrw(machine::MSTATUS, 5));
    push_mret_to_next(&mut code);
    code.push(csrr(5, virtualization::VSTIMECMP));
    code.push(ecall());
    code.push(addi(5, 0, 2));
    let p4_ok2 = code.len();
    code.push(beq(9, 5, 0));
    push_halt_tohost(&mut code, 9);
    patch_branch_here(&mut code, p4_ok2, beq);

    // (5) P1-3: MPRV+MPV with satp=Bare, hgatp=Bare, vsatp=Sv39 (empty root at BASE+0x2000)
    code.push(csrw(supervisor::SATP, 0));
    code.push(csrw(hypervisor::HGATP, 0));
    push_li64(&mut code, 5, (8u64 << 60) | ((BASE + 0x2000) >> 12));
    code.push(csrw(virtualization::VSATP, 5));
    push_li64(
        &mut code,
        5,
        mstatus::MPRV | mstatus::MPV | (1 << mstatus::MPP_SHIFT),
    );
    code.push(csrw(machine::MSTATUS, 5));
    push_li64(&mut code, 6, BASE + 0x2000);
    code.push(lw(10, 6, 0)); // LoadPageFault (13) with GVA=1, MPV=0
    code.push(addi(5, 0, 13));
    let p3_ok1 = code.len();
    code.push(beq(9, 5, 0));
    push_halt_tohost(&mut code, 11);
    patch_branch_here(&mut code, p3_ok1, beq);
    // In RV64: (x18 >> 38) & 3 == 1 (GVA=1 at bit 38, MPV=0 at bit 39)
    code.push(0x0269_5713); // srli x14, x18, 38
    code.push(andi(14, 14, 3));
    code.push(addi(5, 0, 1));
    let p3_ok2 = code.len();
    code.push(beq(14, 5, 0));
    push_halt_tohost(&mut code, 11);
    patch_branch_here(&mut code, p3_ok2, beq);

    // Misaligned lw under MPRV+MPV -> cause 4 with GVA=1, MPV=0
    push_li64(
        &mut code,
        5,
        mstatus::MPRV | mstatus::MPV | (1 << mstatus::MPP_SHIFT),
    );
    code.push(csrw(machine::MSTATUS, 5));
    code.push(lw(10, 6, 1)); // LoadAddressMisaligned (4)
    code.push(addi(5, 0, 4));
    let p3_ok3 = code.len();
    code.push(beq(9, 5, 0));
    push_halt_tohost(&mut code, 13);
    patch_branch_here(&mut code, p3_ok3, beq);
    code.push(0x0269_5713); // srli x14, x18, 38
    code.push(andi(14, 14, 3));
    code.push(addi(5, 0, 1));
    let p3_ok4 = code.len();
    code.push(beq(14, 5, 0));
    push_halt_tohost(&mut code, 13);
    patch_branch_here(&mut code, p3_ok4, beq);

    push_halt_tohost(&mut code, 1);

    let elf_bytes = words_to_elf(&code);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    let fast_res = load_and_run_image_with_config_and_rx(
        image.clone(),
        MachineConfig::new(PlatformKind::Native)
            .with_hypervisor(true)
            .with_sscofpmf(true),
        Some(100_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    let mut step_cfg = MachineConfig::new(PlatformKind::Native)
        .with_hypervisor(true)
        .with_sscofpmf(true);
    step_cfg.verbose = true;
    let step_res = load_and_run_image_with_config_and_rx(
        image,
        step_cfg,
        Some(100_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(fast_res.exit_code, 0);
    assert_eq!(step_res.exit_code, 0);
    assert_eq!(fast_res.cycles, step_res.cycles);
}

#[test]
fn public_component_apis_sync_virtualized_mode_for_system_and_trap_handler() {
    use ruscv_sim::core::trap::{ExceptionCause, Trap, TrapHandler};
    use ruscv_sim::core::{CoreState, PrivilegeMode};
    use ruscv_sim::csr::{hypervisor, machine, supervisor, virtualization};
    use ruscv_sim::decode::InstructionDecoder;
    use ruscv_sim::isa::rv64i::system::exec_system;
    use ruscv_sim::memory::SimpleMemory;

    let decoder = InstructionDecoder::new();
    let mut mem = SimpleMemory::new(0x10000);
    let mut state = CoreState::default();
    state.csr.set_hypervisor(true);
    state.csr.write(supervisor::SSCRATCH, 0x111).unwrap();
    state.csr.write(virtualization::VSSCRATCH, 0x222).unwrap();
    state.csr.write(supervisor::SEPC, 0x1000).unwrap();
    state.csr.write(virtualization::VSEPC, 0x2000).unwrap();
    state.csr.write(supervisor::STVEC, 0x1000).unwrap();
    state.csr.write(virtualization::VSTVEC, 0x2000).unwrap();
    state.csr.write(machine::MEDELEG, 1 << 8).unwrap();
    state.csr.write(hypervisor::HEDELEG, 1 << 8).unwrap();

    // Caller mutates public CoreState fields directly without crate-private CSR helpers.
    state.privilege = PrivilegeMode::Supervisor;
    state.virtualized = true;

    // 1. VS `csrr x5, sscratch` must read vsscratch (0x222), not HS sscratch (0x111).
    let csrr_sscratch = decoder.decode(csrr(5, supervisor::SSCRATCH)).unwrap();
    exec_system(&csrr_sscratch, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[5], 0x222);

    // 2. VS `csrr x5, hstatus` must fail with VirtualInstruction (cause 22).
    let csrr_hstatus = decoder.decode(csrr(5, hypervisor::HSTATUS)).unwrap();
    let err = exec_system(&csrr_hstatus, &mut state, &mut mem).unwrap_err();
    assert!(matches!(
        err,
        ruscv_sim::execute::ExecuteError::CsrError(ruscv_sim::csr::CsrError::VirtualInstruction(
            hypervisor::HSTATUS
        ))
    ));

    // 3. VS `sret` must jump to vsepc (0x2000), not HS sepc (0x1000).
    let sret_instr = decoder.decode(sret()).unwrap();
    exec_system(&sret_instr, &mut state, &mut mem).unwrap();
    assert_eq!(state.pc, 0x2000);
    assert!(state.virtualized);

    // 3b. Direct `exec_sret` helper must also synchronize virtualization and use vsepc/vsstatus.
    let mut state_sret = CoreState::default();
    state_sret.csr.set_hypervisor(true);
    state_sret.csr.write(supervisor::SEPC, 0x1000).unwrap();
    state_sret.csr.write(virtualization::VSEPC, 0x2000).unwrap();
    state_sret
        .csr
        .write(virtualization::VSSTATUS, mstatus::SPP | mstatus::SPIE)
        .unwrap();
    state_sret.privilege = PrivilegeMode::Supervisor;
    state_sret.virtualized = true;
    let sret_pc =
        ruscv_sim::isa::rv64i::system::exec_sret(&sret_instr, &mut state_sret, &mut mem).unwrap();
    assert_eq!(sret_pc, 0x2000);
    assert_eq!(state_sret.privilege, PrivilegeMode::Supervisor);
    assert!(state_sret.virtualized);

    // 4. Delegated VU ECALL through TrapHandler::handle_trap_checked must enter vstvec (0x2000).
    let mut state2 = CoreState::default();
    state2.csr.set_hypervisor(true);
    state2.csr.write(supervisor::STVEC, 0x1000).unwrap();
    state2.csr.write(virtualization::VSTVEC, 0x2000).unwrap();
    state2.csr.write(machine::MEDELEG, 1 << 8).unwrap();
    state2.csr.write(hypervisor::HEDELEG, 1 << 8).unwrap();
    state2.privilege = PrivilegeMode::User;
    state2.virtualized = true;
    let mut handler = TrapHandler::new();
    let target = handler
        .handle_trap_checked(
            Trap::Exception(ExceptionCause::EcallU),
            0x800,
            0,
            &mut state2,
        )
        .unwrap();
    assert_eq!(target, 0x2000);
    assert_eq!(state2.privilege, PrivilegeMode::Supervisor);
    assert!(state2.virtualized);

    // 5. Transitioning from VS back to M-mode via public CoreState::privilege must mirror
    //    Machine and clear V across CSR reads, direct exec_sret/exec_mret, and TrapHandler.
    state.csr.write_as_machine(machine::MEPC, 0x3000).unwrap();
    state.privilege = PrivilegeMode::Machine;
    let csrr_sscratch_m = decoder.decode(csrr(6, supervisor::SSCRATCH)).unwrap();
    exec_system(&csrr_sscratch_m, &mut state, &mut mem).unwrap();
    assert_eq!(state.regs[6], 0x111);
    assert!(!state.virtualized);
    let csrr_mstatus_m = decoder.decode(csrr(7, machine::MSTATUS)).unwrap();
    exec_system(&csrr_mstatus_m, &mut state, &mut mem).unwrap();

    // Direct exec_sret from M-mode (after VS) must return to HS sepc (0x1000).
    state.privilege = PrivilegeMode::Supervisor;
    state.virtualized = true;
    state.sync_csr_mode();
    state.privilege = PrivilegeMode::Machine;
    let m_sret_pc =
        ruscv_sim::isa::rv64i::system::exec_sret(&sret_instr, &mut state, &mut mem).unwrap();
    assert_eq!(m_sret_pc, 0x1000);

    // Direct exec_mret from M-mode (after VS) must succeed and return mepc (0x3000).
    state.privilege = PrivilegeMode::Supervisor;
    state.virtualized = true;
    state.sync_csr_mode();
    state.privilege = PrivilegeMode::Machine;
    let mret_instr = decoder.decode(mret()).unwrap();
    let m_mret_pc =
        ruscv_sim::isa::rv64i::system::exec_mret(&mret_instr, &mut state, &mut mem).unwrap();
    assert_eq!(m_mret_pc, 0x3000);

    // M-mode load page fault (MPRV=0) after VS must leave MPV=0 and GVA=0.
    state.privilege = PrivilegeMode::Supervisor;
    state.virtualized = true;
    state.sync_csr_mode();
    state.privilege = PrivilegeMode::Machine;
    let _ = handler
        .handle_trap_checked(
            Trap::Exception(ExceptionCause::LoadPageFault),
            0x4000,
            0x5000,
            &mut state,
        )
        .unwrap();
    let ms_after = state.csr.read_as_machine(machine::MSTATUS).unwrap();
    assert_eq!(ms_after & (mstatus::MPV | mstatus::GVA), 0);

    // 6. Direct rejected exec_mret from VS/VU must still synchronize the CSR mode mirror.
    for priv_mode in [PrivilegeMode::Supervisor, PrivilegeMode::User] {
        let mut st = CoreState::default();
        st.csr.set_hypervisor(true);
        st.csr.write(supervisor::SSCRATCH, 0x1111).unwrap();
        st.csr.write(virtualization::VSSCRATCH, 0x2222).unwrap();
        st.privilege = priv_mode;
        st.virtualized = true;
        let err =
            ruscv_sim::isa::rv64i::system::exec_mret(&mret_instr, &mut st, &mut mem).unwrap_err();
        assert!(matches!(
            err,
            ruscv_sim::execute::ExecuteError::IllegalInstruction
        ));
        assert!(st.csr.read(machine::MSTATUS).is_err());
        if priv_mode == PrivilegeMode::Supervisor {
            assert_eq!(st.csr.read(supervisor::SSCRATCH).unwrap(), 0x2222);
        }
    }
}

#[test]
fn dmi_abstract_vector_csr_write_uses_machine_mode_v0_semantics() {
    use ruscv_sim::core::{PrivilegeMode, RiscvCore};
    use ruscv_sim::csr::{machine, mstatus, virtualization};
    use ruscv_sim::ext::CompositionRoute;
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::{DebugModule, IsaProfile};
    use std::sync::{Arc, Mutex};

    const DATA0: u8 = 0x04;
    const DATA1: u8 = 0x05;
    const DMCONTROL: u8 = 0x10;
    const DMSTATUS: u8 = 0x11;
    const ABSTRACTCS: u8 = 0x16;
    const COMMAND: u8 = 0x17;

    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x10000)));
    let mut core = RiscvCore::new(mem.clone(), mem);
    core.compose_isa(IsaProfile::Rva23U64, Vec::new(), CompositionRoute::Bounded)
        .unwrap();
    core.set_hypervisor(true).unwrap();
    core.reset(0x0, 0x0);

    let mut dm = DebugModule::new();
    // Enable DM and halt the hart in VS-mode.
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    dm.dmi_write(&mut core, DMCONTROL, 1 | (1 << 31));
    let _ = core.step_outcome();
    assert_eq!(dm.dmi_read(&mut core, DMSTATUS) & (1 << 8), 1 << 8);

    for (guest_vs, expected_guest_vs) in [
        (mstatus::VS_INITIAL, mstatus::VS_INITIAL),
        (mstatus::VS_OFF, mstatus::VS_OFF),
    ] {
        let ms = (core.read_csr_as_machine(machine::MSTATUS).unwrap() & !mstatus::VS)
            | mstatus::VS_INITIAL;
        core.write_csr_as_machine(machine::MSTATUS, ms).unwrap();
        let vs =
            (core.read_csr_as_machine(virtualization::VSSTATUS).unwrap() & !mstatus::VS) | guest_vs;
        core.write_csr_as_machine(virtualization::VSSTATUS, vs)
            .unwrap();

        // Issue DMI Access Register abstract write to vxsat (CSR 0x009) = 1:
        // cmdtype=0, aarsize=3 (64-bit), transfer=1, write=1, regno=0x0009 -> 0x0033_0009.
        dm.dmi_write(&mut core, DATA0, 1);
        dm.dmi_write(&mut core, DATA1, 0);
        dm.dmi_write(&mut core, COMMAND, 0x0033_0009);
        let abstractcs = dm.dmi_read(&mut core, ABSTRACTCS);
        assert_eq!(
            (abstractcs >> 8) & 0x7,
            0,
            "DMI abstract write to vxsat must succeed with cmderr=0"
        );

        assert_eq!(
            core.read_csr_as_machine(machine::MSTATUS).unwrap() & mstatus::VS,
            mstatus::VS_DIRTY,
            "M-mode abstract write must dirty mstatus.VS even when guest vsstatus.VS is Off"
        );
        assert_eq!(
            core.read_csr_as_machine(virtualization::VSSTATUS).unwrap() & mstatus::VS,
            expected_guest_vs,
            "M-mode abstract write must not modify halted guest vsstatus.VS"
        );
        assert!(
            core.state().virtualized,
            "halted guest virtualization must stay intact"
        );
    }
}
