#![allow(dead_code)]
mod common;

use common::public_elf::{self as elf, addi, ori, sd, slli, BASE, TOHOST};
use ruscv_sim::csr::{hstatus, hypervisor, machine, mstatus, supervisor, virtualization};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::load_and_run_image_with_config_and_rx;
use ruscv_sim::isa::{IsaProfile, MaxPagingMode, PmpEntries};
use ruscv_sim::machine::{MachineConfig, PlatformKind};
use ruscv_sim::{Transport, ZeroDelayRam};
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

fn ld(rd: u8, rs1: u8, imm: i32) -> u32 {
    ((imm as u32 & 0xfff) << 20)
        | (u32::from(rs1) << 15)
        | (0b011 << 12)
        | (u32::from(rd) << 7)
        | 0x03
}

fn lw(rd: u8, rs1: u8, imm: i32) -> u32 {
    ((imm as u32 & 0xfff) << 20)
        | (u32::from(rs1) << 15)
        | (0b010 << 12)
        | (u32::from(rd) << 7)
        | 0x03
}

fn sw(rs2: u8, rs1: u8, imm: i32) -> u32 {
    let imm12 = (imm as u32) & 0xfff;
    ((imm12 >> 5) << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (0b010 << 12)
        | ((imm12 & 0x1f) << 7)
        | 0x23
}

fn beq(rs1: u8, rs2: u8, offset: i32) -> u32 {
    let imm = offset as u32;
    (((imm >> 12) & 1) << 31)
        | (((imm >> 5) & 0x3f) << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (((imm >> 1) & 0xf) << 8)
        | (((imm >> 11) & 1) << 7)
        | 0x63
}

fn bne(rs1: u8, rs2: u8, offset: i32) -> u32 {
    beq(rs1, rs2, offset) | (1 << 12)
}

fn jal(rd: u8, offset: i32) -> u32 {
    let imm = offset as u32;
    (((imm >> 20) & 1) << 31)
        | (((imm >> 1) & 0x3ff) << 21)
        | (((imm >> 11) & 1) << 20)
        | (((imm >> 12) & 0xff) << 12)
        | (u32::from(rd) << 7)
        | 0x6f
}

fn jalr(rd: u8, rs1: u8, imm: i32) -> u32 {
    ((imm as u32 & 0xfff) << 20) | (u32::from(rs1) << 15) | (u32::from(rd) << 7) | 0x67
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

fn hfence_vvma(rs1: u8, rs2: u8) -> u32 {
    0x2200_0073 | (u32::from(rs2) << 20) | (u32::from(rs1) << 15)
}

fn hfence_gvma(rs1: u8, rs2: u8) -> u32 {
    0x6200_0073 | (u32::from(rs2) << 20) | (u32::from(rs1) << 15)
}

fn hinval_vvma(rs1: u8, rs2: u8) -> u32 {
    0x2600_0073 | (u32::from(rs2) << 20) | (u32::from(rs1) << 15)
}

fn hinval_gvma(rs1: u8, rs2: u8) -> u32 {
    0x6600_0073 | (u32::from(rs2) << 20) | (u32::from(rs1) << 15)
}

fn sfence_inval_ir() -> u32 {
    0x1810_0073
}

fn sfence_w_inval() -> u32 {
    0x1800_0073
}

fn hlv(funct7: u32, rs2: u32, rd: u8, rs1: u8) -> u32 {
    (funct7 << 25) | (rs2 << 20) | (u32::from(rs1) << 15) | (4 << 12) | (u32::from(rd) << 7) | 0x73
}

fn hsv(funct7: u32, rs2: u8, rs1: u8) -> u32 {
    (funct7 << 25) | (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | (4 << 12) | 0x73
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
        code.push(elf::lui(rd, hi20));
        if lo12 != 0 {
            code.push(addi(rd, rd, lo12));
        }
        return;
    }
    let hi32 = (val >> 32) as u32;
    let hi20 = (hi32.wrapping_add(0x800) >> 12) & 0xfffff;
    let lo12 = ((hi32 as i32) << 20) >> 20;
    code.push(elf::lui(rd, hi20));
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

fn patch_branch_here(code: &mut [u32], idx: usize, ctor: fn(u8, u8, i32) -> u32) {
    let orig = code[idx];
    let rs1 = ((orig >> 15) & 0x1f) as u8;
    let rs2 = ((orig >> 20) & 0x1f) as u8;
    let off = ((code.len() as isize - idx as isize) * 4) as i32;
    code[idx] = ctor(rs1, rs2, off);
}

fn patch_jal_here(code: &mut [u32], idx: usize, rd: u8) {
    let off = ((code.len() as isize - idx as isize) * 4) as i32;
    code[idx] = jal(rd, off);
}

fn push_write_pte(code: &mut Vec<u32>, addr_reg: u8, val_reg: u8, addr: u64, val: u64) {
    push_li64(code, addr_reg, addr);
    push_li64(code, val_reg, val);
    code.push(sd(val_reg, addr_reg, 0));
}

#[test]
fn public_elf_two_stage_vmid_isolation_gpf_hlv_hsv_hfence_and_tlm_parity() {
    // Physical layout inside 0x8000_0000..+0x40000 (RAM):
    // 0x8000_4000: G-stage VMID=1 root (16KiB, to 0x8000_8000)
    // 0x8000_8000: G-stage VMID=2 root (16KiB, to 0x8000_C000)
    // 0x8000_C000: VS-stage root (4KiB)
    // 0x8000_D000: Host data 1 / VMID1 data at 0x8001_0000, VMID2 data at 0x8001_1000
    // 0x8001_2000: Cross-page data pair for misaligned hlv/hsv
    const G_ROOT_1: u64 = BASE + 0x4000;
    const G_ROOT_2: u64 = BASE + 0x8000;
    const VS_ROOT: u64 = BASE + 0xC000;
    const DATA_1: u64 = BASE + 0x1_0000;
    const DATA_2: u64 = BASE + 0x1_1000;
    const G_L1_1: u64 = BASE + 0x1_2000;
    const G_L0_1: u64 = BASE + 0x1_3000;
    const G_L1_2: u64 = BASE + 0x1_4000;
    const G_L0_2: u64 = BASE + 0x1_5000;
    const VS_L1: u64 = BASE + 0x1_6000;
    const VS_L0: u64 = BASE + 0x1_7000;

    let mut code = Vec::new();
    code.push(jal(0, 0)); // [0] jump to main

    // Shared M-mode trap handler at index 1: records mcause->x20, mtval->x21, mtval2->x22, mtinst->x23, mstatus->x24, skips +4
    let m_trap_idx = code.len();
    code.push(csrr(20, machine::MCAUSE));
    code.push(csrr(21, machine::MTVAL));
    code.push(csrr(22, machine::MTVAL2));
    code.push(csrr(23, machine::MTINST));
    code.push(csrr(24, machine::MSTATUS));
    code.push(csrr(25, machine::MEPC));
    code.push(addi(25, 25, 4));
    code.push(csrw(machine::MEPC, 25));
    code.push(mret());

    // HS-mode trap handler: records scause->x20, stval->x21, htval->x22, htinst->x23, hstatus->x24
    // On ECALL from VS/VU (cause 8 or 10), sets hstatus.SPV=0 and sret? Simpler: delegate GPFs to HS, keep ECALL->M-mode!
    let hs_trap_idx = code.len();
    code.push(csrr(20, supervisor::SCAUSE));
    code.push(csrr(21, supervisor::STVAL));
    code.push(csrr(22, hypervisor::HTVAL));
    code.push(csrr(23, hypervisor::HTINST));
    code.push(csrr(24, hypervisor::HSTATUS));
    code.push(csrr(25, supervisor::SEPC));
    code.push(addi(25, 25, 4));
    code.push(csrw(supervisor::SEPC, 25));
    code.push(sret());

    patch_jal_here(&mut code, 0, 0);

    // Setup PMP all-allow + mtvec + stvec
    push_li64(&mut code, 5, u64::MAX);
    code.push(csrw(machine::PMPADDR0, 5));
    code.push(addi(5, 0, 0x1F));
    code.push(csrw(machine::PMPCFG0, 5));
    push_li64(&mut code, 5, BASE + (m_trap_idx as u64) * 4);
    code.push(csrw(machine::MTVEC, 5));
    push_li64(&mut code, 5, BASE + (hs_trap_idx as u64) * 4);
    code.push(csrw(supervisor::STVEC, 5));

    // Seed sentinels in DATA_1 (0x1111_2222_3333_4444) and DATA_2 (0xAAAA_BBBB_CCCC_DDDD)
    push_write_pte(&mut code, 5, 6, DATA_1, 0x1111_2222_3333_4444);
    push_write_pte(&mut code, 5, 6, DATA_2, 0xAAAA_BBBB_CCCC_DDDD);

    // Populate G-stage VMID 1 (GPA 0x8000_0000 -> BASE 1GiB code, GPA 0.. -> G_L1_1)
    // and GPA 0x1_0000 -> DATA_1, GPA 0xC000 -> VS_ROOT, 0x1_6000 -> VS_L1, 0x1_7000 -> VS_L0
    let pte_rwxu = 0xDF; // V|R|W|X|U|A|D
    let pte_br = 0x01;
    push_write_pte(
        &mut code,
        5,
        6,
        G_ROOT_1 + 2 * 8,
        ((BASE >> 12) << 10) | pte_rwxu,
    );
    push_write_pte(&mut code, 5, 6, G_ROOT_1, ((G_L1_1 >> 12) << 10) | pte_br);
    push_write_pte(&mut code, 5, 6, G_L1_1, ((G_L0_1 >> 12) << 10) | pte_br);
    push_write_pte(
        &mut code,
        5,
        6,
        G_L0_1 + 0x10 * 8,
        ((DATA_1 >> 12) << 10) | pte_rwxu,
    );
    push_write_pte(
        &mut code,
        5,
        6,
        G_L0_1 + 0x0C * 8,
        ((VS_ROOT >> 12) << 10) | pte_rwxu,
    );
    push_write_pte(
        &mut code,
        5,
        6,
        G_L0_1 + 0x16 * 8,
        ((VS_L1 >> 12) << 10) | pte_rwxu,
    );
    push_write_pte(
        &mut code,
        5,
        6,
        G_L0_1 + 0x17 * 8,
        ((VS_L0 >> 12) << 10) | pte_rwxu,
    );
    // GPA 0x1_8000 unmapped in G_L0_1 -> LoadGuestPageFault!

    // Populate G-stage VMID 2 (maps SAME GPA 0x1_0000 -> DATA_2!)
    push_write_pte(
        &mut code,
        5,
        6,
        G_ROOT_2 + 2 * 8,
        ((BASE >> 12) << 10) | pte_rwxu,
    );
    push_write_pte(&mut code, 5, 6, G_ROOT_2, ((G_L1_2 >> 12) << 10) | pte_br);
    push_write_pte(&mut code, 5, 6, G_L1_2, ((G_L0_2 >> 12) << 10) | pte_br);
    push_write_pte(
        &mut code,
        5,
        6,
        G_L0_2 + 0x10 * 8,
        ((DATA_2 >> 12) << 10) | pte_rwxu,
    );
    push_write_pte(
        &mut code,
        5,
        6,
        G_L0_2 + 0x0C * 8,
        ((VS_ROOT >> 12) << 10) | pte_rwxu,
    );
    push_write_pte(
        &mut code,
        5,
        6,
        G_L0_2 + 0x16 * 8,
        ((VS_L1 >> 12) << 10) | pte_rwxu,
    );
    push_write_pte(
        &mut code,
        5,
        6,
        G_L0_2 + 0x17 * 8,
        ((VS_L0 >> 12) << 10) | pte_rwxu,
    );

    // Populate VS-stage (shared GPAs: VA 0x8000_0000 -> BASE, VA 0x1_0000 -> GPA 0x1_0000, VA 0x1_8000 -> GPA 0x1_8000, VA 0x1_9000 -> unmapped GPA 0x1_9000 at VS_L1[1]?)
    let vs_rwx = 0xCF; // V|R|W|X|A|D
    push_write_pte(
        &mut code,
        5,
        6,
        VS_ROOT + 2 * 8,
        ((BASE >> 12) << 10) | vs_rwx,
    );
    push_write_pte(
        &mut code,
        5,
        6,
        VS_ROOT,
        ((0x1_6000u64 >> 12) << 10) | pte_br,
    );
    push_write_pte(&mut code, 5, 6, VS_L1, ((0x1_7000u64 >> 12) << 10) | pte_br);
    push_write_pte(
        &mut code,
        5,
        6,
        VS_L0 + 0x10 * 8,
        ((0x1_0000u64 >> 12) << 10) | vs_rwx,
    );
    push_write_pte(
        &mut code,
        5,
        6,
        VS_L0 + 0x18 * 8,
        ((0x1_8000u64 >> 12) << 10) | vs_rwx,
    );
    // VS PTE walk read fault: VA 0x20_0000 -> VS_L1[1] points to unmapped GPA 0x1_9000
    push_write_pte(
        &mut code,
        5,
        6,
        VS_L1 + 8,
        ((0x1_9000u64 >> 12) << 10) | pte_br,
    );

    // Delegate GuestPageFault (20, 21, 23) to HS-mode
    push_li64(&mut code, 5, (1u64 << 20) | (1u64 << 21) | (1u64 << 23));
    code.push(csrw(machine::MEDELEG, 5));

    // Set vsatp -> GPA 0xC000
    push_li64(&mut code, 5, (8u64 << 60) | (0xC000u64 >> 12));
    code.push(csrw(virtualization::VSATP, 5));

    // Test 1: HS-mode hlv.d / hlvx.wu / hsv.w under VMID=1 then VMID=2 without aliasing!
    push_li64(&mut code, 5, (8u64 << 60) | (1u64 << 44) | (G_ROOT_1 >> 12));
    code.push(csrw(hypervisor::HGATP, 5));
    push_li64(&mut code, 5, hstatus::SPVP | hstatus::HU);
    code.push(csrw(hypervisor::HSTATUS, 5));

    // Drop to HS-mode via MRET (MPP=1, MPV=0)
    push_li64(&mut code, 5, 1 << mstatus::MPP_SHIFT);
    code.push(csrw(machine::MSTATUS, 5));
    let hs_entry = BASE + (code.len() as u64 + 3) * 4;
    push_li64(&mut code, 5, hs_entry); // Actually push_li64 is variable length! Compute pc with auipc instead!
                                       // Replace with auipc-based mret to next!
    code.truncate(code.len() - 2); // undo push_li64 placeholder
    let auipc_idx = code.len();
    code.push(elf::auipc(5, 0));
    code.push(addi(5, 5, 16));
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());
    assert_eq!(code.len(), auipc_idx + 4);

    // HS-mode checks:
    // 1a. hlv.d x10, (x11) at VA 0x1_0000 in VMID=1 -> 0x1111_2222_3333_4444
    push_li64(&mut code, 11, 0x1_0000);
    code.push(hlv(0x36, 0, 10, 11));
    push_li64(&mut code, 12, 0x1111_2222_3333_4444);
    let ok1 = code.len();
    code.push(beq(10, 12, 0));
    push_halt_tohost(&mut code, 3);
    patch_branch_here(&mut code, ok1, beq);

    // 1b. Switch hgatp VMID=2 -> hlv.d at SAME VA 0x1_0000 -> MUST read 0xAAAA_BBBB_CCCC_DDDD (VMID isolation!)
    push_li64(&mut code, 5, (8u64 << 60) | (2u64 << 44) | (G_ROOT_2 >> 12));
    code.push(csrw(hypervisor::HGATP, 5));
    code.push(hlv(0x36, 0, 10, 11));
    push_li64(&mut code, 12, 0xAAAA_BBBB_CCCC_DDDD);
    let ok2 = code.len();
    code.push(beq(10, 12, 0));
    push_halt_tohost(&mut code, 5);
    patch_branch_here(&mut code, ok2, beq);

    // 1c. Svinval hinval.vvma + sfence.inval.ir + hinval.gvma + hsv.w/hlvx.wu in VMID=2
    code.push(sfence_w_inval());
    code.push(hinval_vvma(0, 0));
    code.push(hinval_gvma(0, 0));
    code.push(sfence_inval_ir());
    push_li64(&mut code, 13, 0x5566_7788);
    code.push(hsv(0x35, 13, 11)); // hsv.w
    code.push(hlv(0x34, 3, 14, 11)); // hlvx.wu (requires X=1)
    let ok3 = code.len();
    code.push(beq(13, 14, 0));
    push_halt_tohost(&mut code, 7);
    patch_branch_here(&mut code, ok3, beq);

    // 1d. Misaligned hlv.d (Zicclsm) at 0x1_0002 -> should read unaligned 64-bit value!
    push_li64(&mut code, 15, 0x1_0002);
    code.push(hlv(0x36, 0, 14, 15));
    // Expected after hsv.w 0x5566_7788 wrote low word of 0xAAAA_BBBB_CCCC_DDDD -> full dword 0xAAAA_BBBB_5566_7788,
    // shifted right 16 -> 0x????_AAAA_BBBB_5566 (if next dword at +8 is 0 -> 0x0000_AAAA_BBBB_5566)
    push_li64(&mut code, 13, 0x0000_AAAA_BBBB_5566);
    let ok4 = code.len();
    code.push(beq(13, 14, 0));
    push_halt_tohost(&mut code, 9);
    patch_branch_here(&mut code, ok4, beq);

    // Test 2: Guest Page Fault (21) delegated to HS-mode on hlv.d to VA 0x1_8000 (unmapped GPA 0x1_8000)
    push_li64(&mut code, 5, (8u64 << 60) | (1u64 << 44) | (G_ROOT_1 >> 12));
    code.push(csrw(hypervisor::HGATP, 5));
    code.push(hfence_vvma(0, 0));
    code.push(hfence_gvma(0, 0));
    push_li64(&mut code, 11, 0x1_8000);
    code.push(addi(20, 0, 0));
    code.push(hlv(0x36, 0, 10, 11)); // -> traps to HS handler (scause=21, htval=0x1_8000>>2, htinst=0, GVA=1)
    code.push(addi(12, 0, 21));
    let ok5 = code.len();
    code.push(beq(20, 12, 0));
    push_halt_tohost(&mut code, 11);
    patch_branch_here(&mut code, ok5, beq);
    push_li64(&mut code, 12, 0x1_8000 >> 2);
    let ok6 = code.len();
    code.push(beq(22, 12, 0));
    push_halt_tohost(&mut code, 13);
    patch_branch_here(&mut code, ok6, beq);
    // Check hstatus.GVA (bit 6)
    code.push(addi(12, 0, hstatus::GVA as i32));
    code.push(0x00c2_72b3 | (24 << 15) | (12 << 20) | (5 << 7)); // oops write `and` cleanly:
    code.pop();
    code.push((12u32 << 20) | (24u32 << 15) | (0b111 << 12) | (5 << 7) | 0x33);
    let ok7 = code.len();
    code.push(beq(5, 12, 0));
    push_halt_tohost(&mut code, 15);
    patch_branch_here(&mut code, ok7, beq);

    // Test 3: VS PTE walk read GPF (VA 0x20_0000 -> pte_gpa 0x1_9000, htval=0x1_9000>>2, htinst=0x3000)
    push_li64(&mut code, 11, 0x20_0000);
    code.push(addi(20, 0, 0));
    code.push(hlv(0x36, 0, 10, 11));
    push_li64(&mut code, 12, 0x1_9000 >> 2);
    let ok8 = code.len();
    code.push(beq(22, 12, 0));
    push_halt_tohost(&mut code, 17);
    patch_branch_here(&mut code, ok8, beq);
    push_li64(&mut code, 12, 0x3000);
    let ok9 = code.len();
    code.push(beq(23, 12, 0));
    push_halt_tohost(&mut code, 19);
    patch_branch_here(&mut code, ok9, beq);

    // Success halt!
    push_halt_tohost(&mut code, 1);

    let elf_bytes = elf::elf_with_placement(&code, 0, BASE, Some(TOHOST), 0x2_0000);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());

    let mut fast_cfg = MachineConfig::new(PlatformKind::Native)
        .with_hypervisor(true)
        .with_svinval(true)
        .with_pmp_entries(PmpEntries::Sixteen);
    fast_cfg.isa = IsaProfile::Rva23Scalar;
    let fast_res = load_and_run_image_with_config_and_rx(
        image.clone(),
        fast_cfg,
        Some(100_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(fast_res.exit_code, 0, "native fast path failed");

    let mut step_cfg = MachineConfig::new(PlatformKind::Native)
        .with_hypervisor(true)
        .with_svinval(true)
        .with_pmp_entries(PmpEntries::Sixteen);
    step_cfg.isa = IsaProfile::Rva23Scalar;
    step_cfg.verbose = true;
    let step_res = load_and_run_image_with_config_and_rx(
        image.clone(),
        step_cfg,
        Some(100_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(step_res.exit_code, 0, "native single-step path failed");
    assert_eq!(fast_res.cycles, step_res.cycles);

    // TLM execution with two-stage turn bound
    let mut tlm_cfg = MachineConfig::new(PlatformKind::Native)
        .with_hypervisor(true)
        .with_svinval(true)
        .with_pmp_entries(PmpEntries::Sixteen)
        .with_max_paging_mode(MaxPagingMode::Sv48);
    tlm_cfg.isa = IsaProfile::Rva23Scalar;
    tlm_cfg.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
    let tlm_res = load_and_run_image_with_config_and_rx(
        image,
        tlm_cfg,
        Some(100_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(tlm_res.exit_code, 0, "TLM two-stage route failed");
}

#[test]
fn public_elf_vs_mode_two_stage_sv57x4_instruction_and_store_guest_page_faults() {
    // Physical layout inside 0x8000_0000..+0x40000:
    // G-stage Sv57x4 root (16 KiB): 0x8000_4000 (needs 5 levels: L4, L3, L2, L1, L0)
    //   0x8000_8000: L3_low, 0x8000_9000: L2_low, 0x8000_A000: L1_low, 0x8000_B000: L0_low
    //   0x8000_C000: L3_hi,  0x8000_D000: L2_hi,  0x8000_E000: L1_hi,  0x8000_F000: L0_hi
    //   0x8001_0000: Data page (mapped at GPA 1<<58 = 0x0400_0000_0000_0000)
    //   0x8001_1000: VS-stage guest page at VA 0x1000 -> GPA 0x1_0000 -> HPA 0x8001_1000
    //   0x8001_2000: VS-stage guest code page at VA 0x2000 -> GPA 0x2_0000 -> HPA 0x8001_2000
    //   0x8001_3000..0x8001_6000: VS Sv39 L2/L1/L0
    const G_L4: u64 = BASE + 0x4000;
    const G_L3_LO: u64 = BASE + 0x8000;
    const G_L2_LO: u64 = BASE + 0x9000;
    const G_L1_LO: u64 = BASE + 0xA000;
    const G_L0_LO: u64 = BASE + 0xB000;
    const G_L3_HI: u64 = BASE + 0xC000;
    const G_L2_HI: u64 = BASE + 0xD000;
    const G_L1_HI: u64 = BASE + 0xE000;
    const G_L0_HI: u64 = BASE + 0xF000;
    const DATA_HI: u64 = BASE + 0x1_0000;
    const RO_DATA: u64 = BASE + 0x1_1000;
    const VS_CODE: u64 = BASE + 0x1_2000;
    const VS_L2: u64 = BASE + 0x1_3000;
    const VS_L1: u64 = BASE + 0x1_4000;
    const VS_L0: u64 = BASE + 0x1_5000;

    let mut code = Vec::new();
    code.push(jal(0, 0)); // [0] jump to main

    // Shared M-mode trap handler:
    //   - ECALL from VS (10): switches MPP=M(3), MPV=0, mepc += 4, returns to M-mode
    //   - Any other trap: records mcause->x20, mtval->x21, mtval2->x22, mstatus->x24; clears MPV, sets MPP=M, returns via x26!
    let m_trap_idx = code.len();
    code.push(csrr(20, machine::MCAUSE));
    code.push(csrr(21, machine::MTVAL));
    code.push(csrr(22, machine::MTVAL2));
    code.push(csrr(24, machine::MSTATUS));
    code.push(addi(25, 0, 10));
    let is_ecall = code.len();
    code.push(beq(20, 25, 0));
    // Non-ECALL fault: return to M-mode at continuation PC in x26
    push_li64(&mut code, 25, mstatus::MPV);
    code.push((0x4000_0000) | (25 << 20)); // wait use csrc
    code.pop();
    code.push((u32::from(machine::MSTATUS) << 20) | (25 << 15) | (0b011 << 12) | 0x73);
    push_li64(&mut code, 25, mstatus::MPP);
    code.push(csrs(machine::MSTATUS, 25));
    code.push(csrw(machine::MEPC, 26));
    code.push(mret());

    patch_branch_here(&mut code, is_ecall, beq);
    push_li64(&mut code, 25, mstatus::MPV);
    code.push((u32::from(machine::MSTATUS) << 20) | (25 << 15) | (0b011 << 12) | 0x73);
    push_li64(&mut code, 25, mstatus::MPP);
    code.push(csrs(machine::MSTATUS, 25));
    code.push(csrr(25, machine::MEPC));
    code.push(addi(25, 25, 4));
    code.push(csrw(machine::MEPC, 25));
    code.push(mret());

    // Place small VS guest code snippet at VS_CODE (we copy it dynamically? No, copy from BASE words via lwu/sw or build into code and copy!):
    // Simpler: assemble VS guest snippet in M-mode with push_li64 + sw directly into VS_CODE!
    patch_jal_here(&mut code, 0, 0);

    push_li64(&mut code, 5, u64::MAX);
    code.push(csrw(machine::PMPADDR0, 5));
    code.push(addi(5, 0, 0x1F));
    code.push(csrw(machine::PMPCFG0, 5));
    push_li64(&mut code, 5, BASE + (m_trap_idx as u64) * 4);
    code.push(csrw(machine::MTVEC, 5));

    // Seed DATA_HI and VS_CODE instructions:
    // VS_CODE+0x00: sfence.vma x0, x0 (0x1200_0073)
    // VS_CODE+0x04: sw x0, 0(x10)       -> x10 = 0x1000 (GPA 0x1_0000 is R-only in G-stage -> cause 23 StoreAmoGuestPageFault!)
    // VS_CODE+0x08: jalr x0, 0(x11)     -> x11 = 0x3000 (GPA 0x3_0000 unmapped in G-stage -> cause 20 InstructionGuestPageFault!)
    push_write_pte(&mut code, 5, 6, DATA_HI, 0xFEDC_BA98_7654_3210);
    push_li64(&mut code, 5, VS_CODE);
    push_li64(&mut code, 6, 0x1200_0073);
    code.push(sw(6, 5, 0));
    push_li64(&mut code, 6, sw(0, 10, 0) as u64);
    code.push(sw(6, 5, 4));
    push_li64(&mut code, 6, jalr(0, 11, 0) as u64);
    code.push(sw(6, 5, 8));

    let pte_rwxu = 0xDF;
    let pte_rxu = 0xDB; // R|X|U|A|D (no W -> StoreAmoGuestPageFault!)
    let pte_br = 0x01;
    // G-stage Sv57x4 low branch (GPA 0..): L4[0]->L3_LO->L2_LO->L1_LO->L0_LO
    push_write_pte(&mut code, 5, 6, G_L4, ((G_L3_LO >> 12) << 10) | pte_br);
    push_write_pte(&mut code, 5, 6, G_L3_LO, ((G_L2_LO >> 12) << 10) | pte_br);
    push_write_pte(&mut code, 5, 6, G_L2_LO, ((G_L1_LO >> 12) << 10) | pte_br);
    push_write_pte(&mut code, 5, 6, G_L1_LO, ((G_L0_LO >> 12) << 10) | pte_br);
    push_write_pte(
        &mut code,
        5,
        6,
        G_L0_LO + 0x10 * 8,
        ((RO_DATA >> 12) << 10) | pte_rxu,
    );
    push_write_pte(
        &mut code,
        5,
        6,
        G_L0_LO + 0x12 * 8,
        ((VS_CODE >> 12) << 10) | pte_rwxu,
    );
    push_write_pte(
        &mut code,
        5,
        6,
        G_L0_LO + 0x13 * 8,
        ((VS_L2 >> 12) << 10) | pte_rwxu,
    );
    push_write_pte(
        &mut code,
        5,
        6,
        G_L0_LO + 0x14 * 8,
        ((VS_L1 >> 12) << 10) | pte_rwxu,
    );
    push_write_pte(
        &mut code,
        5,
        6,
        G_L0_LO + 0x15 * 8,
        ((VS_L0 >> 12) << 10) | pte_rwxu,
    );

    // G-stage Sv57x4 high branch: GPA 1<<58 has L4 vpn = 1<<10 = 1024 (uses bit 10 of 11-bit root VPN!), L3..L0[0] -> DATA_HI
    push_write_pte(
        &mut code,
        5,
        6,
        G_L4 + 1024 * 8,
        ((G_L3_HI >> 12) << 10) | pte_br,
    );
    push_write_pte(&mut code, 5, 6, G_L3_HI, ((G_L2_HI >> 12) << 10) | pte_br);
    push_write_pte(&mut code, 5, 6, G_L2_HI, ((G_L1_HI >> 12) << 10) | pte_br);
    push_write_pte(&mut code, 5, 6, G_L1_HI, ((G_L0_HI >> 12) << 10) | pte_br);
    push_write_pte(&mut code, 5, 6, G_L0_HI, ((DATA_HI >> 12) << 10) | pte_rwxu);

    // VS-stage Sv39: L2 at GPA 0x1_3000, L1 at GPA 0x1_4000, L0 at GPA 0x1_5000
    let vs_rwx = 0xCF;
    push_write_pte(&mut code, 5, 6, VS_L2, ((0x1_4000u64 >> 12) << 10) | pte_br);
    push_write_pte(&mut code, 5, 6, VS_L1, ((0x1_5000u64 >> 12) << 10) | pte_br);
    push_write_pte(
        &mut code,
        5,
        6,
        VS_L0 + 8,
        ((0x1_0000u64 >> 12) << 10) | vs_rwx,
    ); // VA 0x1000 -> R-only GPA 0x1_0000
    push_write_pte(
        &mut code,
        5,
        6,
        VS_L0 + 2 * 8,
        ((0x1_2000u64 >> 12) << 10) | vs_rwx,
    ); // VA 0x2000 -> VS_CODE (GPA 0x1_2000)
    push_write_pte(
        &mut code,
        5,
        6,
        VS_L0 + 3 * 8,
        ((0x3_0000u64 >> 12) << 10) | vs_rwx,
    ); // VA 0x3000 -> unmapped GPA 0x3_0000!

    // 1. Test Sv57x4 high GPA 1<<58 via MPRV+MPV load and (1<<59) zero-extension fault!
    push_li64(&mut code, 5, (10u64 << 60) | (1u64 << 44) | (G_L4 >> 12));
    code.push(csrw(hypervisor::HGATP, 5));
    code.push(csrw(virtualization::VSATP, 0));
    push_li64(
        &mut code,
        5,
        mstatus::MPRV | mstatus::MPV | (1 << mstatus::MPP_SHIFT),
    );
    code.push(csrw(machine::MSTATUS, 5));
    push_li64(&mut code, 6, 1u64 << 58);
    code.push(ld(10, 6, 0));
    push_li64(&mut code, 11, 0xFEDC_BA98_7654_3210);
    let sv57_ok = code.len();
    code.push(beq(10, 11, 0));
    push_halt_tohost(&mut code, 3);
    patch_branch_here(&mut code, sv57_ok, beq);

    // Non-zero bit 59 -> LoadGuestPageFault (21)
    let cont1_idx = code.len();
    code.push(elf::auipc(26, 0)); // placeholder for continuation PC
    code.push(addi(26, 26, 20));
    push_li64(&mut code, 6, (1u64 << 59) | (1u64 << 58));
    code.push(ld(10, 6, 0));
    // Notice trap handler jumps to `x26` cleanly? Better: set x26 dynamically right before fault or patch offset!
    // Replace those two instructions with clean jal-computed continuation:
    let base_cont1 = code.len();
    // Wait: let's simply rewrite cont1_idx cleanly with exact offset!
    let skip1_len = (base_cont1 - cont1_idx) as i32 * 4;
    code[cont1_idx + 1] = addi(26, 26, skip1_len);
    let chk59 = code.len();
    code.push(addi(11, 0, 21));
    let ok59 = code.len();
    code.push(beq(20, 11, 0));
    push_halt_tohost(&mut code, 5);
    patch_branch_here(&mut code, ok59, beq);
    let _ = chk59;

    // 2. Enter VS-mode (vsatp=Sv39, hgatp=Sv57x4) and trigger StoreAmoGuestPageFault (23) at VA 0x1000!
    push_li64(&mut code, 5, (8u64 << 60) | (0x1_3000u64 >> 12));
    code.push(csrw(virtualization::VSATP, 5));
    let cont_s_idx = code.len();
    code.push(elf::auipc(26, 0));
    code.push(addi(26, 26, 0));
    push_li64(&mut code, 10, 0x1000);
    push_li64(&mut code, 11, 0x3000);
    push_li64(&mut code, 5, mstatus::MPV | (1 << mstatus::MPP_SHIFT));
    code.push(csrw(machine::MSTATUS, 5));
    push_li64(&mut code, 5, 0x2000); // VS_CODE+0x00 (runs sfence.vma then sw at +4!)
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());
    let after_s = code.len();
    code[cont_s_idx + 1] = addi(26, 26, ((after_s - cont_s_idx) * 4) as i32);

    code.push(addi(12, 0, 23)); // StoreAmoGuestPageFault (23)
    let ok_s = code.len();
    code.push(beq(20, 12, 0));
    push_halt_tohost(&mut code, 7);
    patch_branch_here(&mut code, ok_s, beq);
    push_li64(&mut code, 12, 0x1_0000 >> 2);
    let ok_s2 = code.len();
    code.push(beq(22, 12, 0));
    push_halt_tohost(&mut code, 9);
    patch_branch_here(&mut code, ok_s2, beq);

    // 3. Re-enter VS-mode at VA 0x2008 (`jalr x0, 0(x11)`) -> InstructionGuestPageFault (20) at VA 0x3000 (GPA 0x3_0000)
    let cont_i_idx = code.len();
    code.push(elf::auipc(26, 0));
    code.push(addi(26, 26, 0));
    push_li64(&mut code, 5, mstatus::MPV | (1 << mstatus::MPP_SHIFT));
    code.push(csrw(machine::MSTATUS, 5));
    push_li64(&mut code, 5, 0x2008);
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());
    let after_i = code.len();
    code[cont_i_idx + 1] = addi(26, 26, ((after_i - cont_i_idx) * 4) as i32);

    code.push(addi(12, 0, 20)); // InstructionGuestPageFault (20)
    let ok_i = code.len();
    code.push(beq(20, 12, 0));
    push_halt_tohost(&mut code, 11);
    patch_branch_here(&mut code, ok_i, beq);
    push_li64(&mut code, 12, 0x3_0000 >> 2);
    let ok_i2 = code.len();
    code.push(beq(22, 12, 0));
    push_halt_tohost(&mut code, 13);
    patch_branch_here(&mut code, ok_i2, beq);

    push_halt_tohost(&mut code, 1);

    let elf_bytes = elf::elf_with_placement(&code, 0, BASE, Some(TOHOST), 0x2_0000);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_hypervisor(true)
        .with_max_paging_mode(MaxPagingMode::Sv57)
        .with_pmp_entries(PmpEntries::Sixteen);
    cfg.isa = IsaProfile::Rva23Scalar;
    let res = load_and_run_image_with_config_and_rx(
        image,
        cfg,
        Some(100_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(res.exit_code, 0);
}

#[test]
fn public_elf_hlv_hsv_clint_mmio_and_cbo_zero_gpf_mtval2_native_and_tlm() {
    const G_ROOT: u64 = BASE + 0x1_0000;
    const CLINT_MTIMECMP: u64 = 0x0200_4000;
    const CBO_ZERO_A1: u32 = 0x0045_a00f; // cbo.zero (a1)
    let hlv_d =
        |rd: u32, rs1: u32| -> u32 { (0x36u32 << 25) | (rs1 << 15) | (4 << 12) | (rd << 7) | 0x73 };
    let hlvx_wu = |rd: u32, rs1: u32| -> u32 {
        (0x34u32 << 25) | (3 << 20) | (rs1 << 15) | (4 << 12) | (rd << 7) | 0x73
    };
    let hsv_d = |rs2: u32, rs1: u32| -> u32 {
        (0x37u32 << 25) | (rs2 << 20) | (rs1 << 15) | (4 << 12) | 0x73
    };

    let mut code = Vec::new();
    let j_main_idx = code.len();
    code.push(0);

    // M-mode trap handler: record mcause/mtval/mtval2/mtinst/mstatus into x20..x24,
    // clear MPRV|MPV in mstatus, advance mepc += 4, return via mret.
    let trap_pc = BASE + (code.len() * 4) as u64;
    code.push(csrr(20, machine::MCAUSE));
    code.push(csrr(21, machine::MTVAL));
    code.push(csrr(22, machine::MTVAL2));
    code.push(csrr(23, machine::MTINST));
    code.push(csrr(25, machine::MSTATUS));
    code.push(csrr(24, machine::MEPC));
    code.push(addi(24, 24, 4));
    code.push(csrw(machine::MEPC, 24));
    // Clear MPRV (bit 17), MPV (bit 39), and set MPP = M (3 << 11) so mret returns to M-mode.
    push_li64(&mut code, 24, 3 << mstatus::MPP_SHIFT);
    code.push(csrw(machine::MSTATUS, 24));
    code.push(mret());

    let main_idx = code.len();
    code[j_main_idx] = jal(0, ((main_idx - j_main_idx) * 4) as i32);

    push_li64(&mut code, 5, trap_pc);
    code.push(csrw(machine::MTVEC, 5));
    // Unrestricted PMP0 covering all physical addresses (RWX).
    push_li64(&mut code, 5, u64::MAX);
    code.push(csrw(machine::PMPADDR0, 5));
    push_li64(&mut code, 5, 0x1F);
    code.push(csrw(machine::PMPCFG0, 5));
    // Both translation stages Bare, SPVP=1.
    code.push(csrw(virtualization::VSATP, 0));
    code.push(csrw(hypervisor::HGATP, 0));
    push_li64(&mut code, 5, hstatus::SPVP);
    code.push(csrw(hypervisor::HSTATUS, 5));

    // 1a. HLVX.WU on non-executable CLINT MMIO (0x0200_4000) MUST trap LoadAccessFault (5)
    //     with mtval = 0x0200_4000 and mstatus.GVA = 1.
    push_li64(&mut code, 10, CLINT_MTIMECMP);
    code.push(addi(20, 0, -1));
    code.push(hlvx_wu(5, 10));
    code.push(addi(6, 0, 5));
    let ok_hlvx_cause = code.len();
    code.push(beq(20, 6, 0));
    push_halt_tohost(&mut code, 21);
    patch_branch_here(&mut code, ok_hlvx_cause, beq);
    let ok_hlvx_tval = code.len();
    code.push(beq(21, 10, 0));
    push_halt_tohost(&mut code, 23);
    patch_branch_here(&mut code, ok_hlvx_tval, beq);
    // Check mstatus.GVA (bit 38) is set in captured x25.
    push_li64(&mut code, 6, mstatus::GVA);
    code.push((25u32 << 15) | (6u32 << 20) | (7u32 << 12) | (7u32 << 7) | 0x33); // and x7, x25, x6
    let ok_hlvx_gva = code.len();
    code.push(beq(7, 6, 0));
    push_halt_tohost(&mut code, 25);
    patch_branch_here(&mut code, ok_hlvx_gva, beq);

    // 1b. Aligned HLV.D + HSV.D on CLINT mtimecmp MMIO (0x0200_4000) still succeed.
    code.push(addi(20, 0, -1));
    code.push(hlv_d(5, 10));
    // Verify no trap (x20 == -1) and value == -1 (default mtimecmp).
    code.push(addi(6, 0, -1));
    let ok1 = code.len();
    code.push(beq(20, 6, 0));
    push_halt_tohost(&mut code, 3);
    patch_branch_here(&mut code, ok1, beq);
    let ok2 = code.len();
    code.push(beq(5, 6, 0));
    push_halt_tohost(&mut code, 5);
    patch_branch_here(&mut code, ok2, beq);

    code.push(addi(6, 0, 42));
    code.push(hsv_d(6, 10));
    code.push(addi(7, 0, -1));
    let ok3 = code.len();
    code.push(beq(20, 7, 0));
    push_halt_tohost(&mut code, 7);
    patch_branch_here(&mut code, ok3, beq);

    code.push(ld(8, 10, 0));
    let ok4 = code.len();
    code.push(beq(8, 6, 0));
    push_halt_tohost(&mut code, 9);
    patch_branch_here(&mut code, ok4, beq);

    code.push(hlv_d(9, 10));
    let ok5 = code.len();
    code.push(beq(9, 6, 0));
    push_halt_tohost(&mut code, 11);
    patch_branch_here(&mut code, ok5, beq);

    // 2. cbo.zero (a1) with nonzero cache-block offset 0x3c under vsatp=Bare + hgatp=Sv39x4 (unmapped):
    //    must report mcause=23, mtval=0x1000_203c, mtval2=0x0400_080f, mtinst=0.
    push_li64(&mut code, 5, 1 << 7); // CBZE
    code.push(csrw(machine::MENVCFG, 5));
    code.push(csrw(hypervisor::HENVCFG, 5));
    push_li64(&mut code, 5, (8u64 << 60) | (G_ROOT >> 12));
    code.push(csrw(hypervisor::HGATP, 5));
    code.push(csrw(virtualization::VSATP, 0));
    push_li64(&mut code, 11, 0x1000_203c); // a1
    push_li64(
        &mut code,
        5,
        mstatus::MPRV | mstatus::MPV | (1 << mstatus::MPP_SHIFT),
    );
    code.push(csrw(machine::MSTATUS, 5));
    code.push(CBO_ZERO_A1);

    code.push(addi(12, 0, 23));
    let ok6 = code.len();
    code.push(beq(20, 12, 0));
    push_halt_tohost(&mut code, 13);
    patch_branch_here(&mut code, ok6, beq);

    push_li64(&mut code, 12, 0x1000_203c);
    let ok7 = code.len();
    code.push(beq(21, 12, 0));
    push_halt_tohost(&mut code, 15);
    patch_branch_here(&mut code, ok7, beq);

    push_li64(&mut code, 12, 0x0400_080f);
    let ok8 = code.len();
    code.push(beq(22, 12, 0));
    push_halt_tohost(&mut code, 17);
    patch_branch_here(&mut code, ok8, beq);

    let ok9 = code.len();
    code.push(beq(23, 0, 0));
    push_halt_tohost(&mut code, 19);
    patch_branch_here(&mut code, ok9, beq);

    push_halt_tohost(&mut code, 1);

    let elf_bytes = elf::elf_with_placement(&code, 0, BASE, Some(TOHOST), 0x2_0000);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    for use_tlm in [false, true] {
        let mut cfg = MachineConfig::new(PlatformKind::Native)
            .with_hypervisor(true)
            .with_max_paging_mode(MaxPagingMode::Sv39)
            .with_pmp_entries(PmpEntries::Sixteen);
        cfg.isa = IsaProfile::Rva23Scalar;
        if use_tlm {
            cfg.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
        }
        let res = load_and_run_image_with_config_and_rx(
            Arc::clone(&image),
            cfg,
            Some(100_000),
            None,
            None,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(res.exit_code, 0, "failed with use_tlm={use_tlm}");
    }
}

#[test]
fn public_elf_aliased_vs_and_gstage_leaf_pte_ad_update_succeeds_native_and_tlm() {
    // Regression test: when the VS-stage leaf PTE and G-stage leaf PTE alias the exact
    // same physical address (G_L0[10] maps GPA 0xA000 -> G_L0 itself with V|R|W|U|A, D=0,
    // and VS_L1[0] points to GPA 0xA000 so VS_L0[10] IS G_L0[10]), `hsv.d` must succeed
    // (setting D=1 in the aliased leaf PTE and writing 42 to G_L0 + 0x7F8) instead of
    // falsely reporting concurrent PTE modification.
    const G_ROOT: u64 = BASE + 0x1_0000;
    const G_L1: u64 = BASE + 0x1_4000;
    const G_L0: u64 = BASE + 0x1_5000;
    const VS_ROOT: u64 = BASE + 0x1_6000;
    const VS_L1: u64 = BASE + 0x1_7000;
    let hsv_d = |rs2: u32, rs1: u32| -> u32 {
        (0x37u32 << 25) | (rs2 << 20) | (rs1 << 15) | (4 << 12) | 0x73
    };
    let hfence_vvma = 0x2200_0073u32;
    let hfence_gvma = 0x6200_0073u32;

    let mut code = Vec::new();
    let pte_br = 0x01u64;
    let pte_rwua_no_d = 0x57u64; // V|R|W|U|A (D=0!)
    let pte_rwua_d = 0xD7u64; // V|R|W|U|A|D

    // G-stage Sv39x4:
    // - GPA 0x8000_0000..0xC000_0000 -> BASE (1 GiB identity leaf so final GPA G_L0+0x7F8 -> HPA G_L0+0x7F8)
    // - GPA 0x0000_0000..0x0020_0000 -> G_L0
    // - GPA 0x0000_A000 -> G_L0 itself (V|R|W|U|A, D=0) — aliased leaf PTE!
    // - GPA 0x0000_6000 -> VS_ROOT (V|R|W|U|A|D)
    // - GPA 0x0000_7000 -> VS_L1   (V|R|W|U|A|D)
    push_write_pte(
        &mut code,
        5,
        6,
        G_ROOT + 2 * 8,
        ((BASE >> 12) << 10) | pte_rwua_d,
    );
    push_write_pte(&mut code, 5, 6, G_ROOT, ((G_L1 >> 12) << 10) | pte_br);
    push_write_pte(&mut code, 5, 6, G_L1, ((G_L0 >> 12) << 10) | pte_br);
    push_write_pte(
        &mut code,
        5,
        6,
        G_L0 + 10 * 8,
        ((G_L0 >> 12) << 10) | pte_rwua_no_d,
    );
    push_write_pte(
        &mut code,
        5,
        6,
        G_L0 + 6 * 8,
        ((VS_ROOT >> 12) << 10) | pte_rwua_d,
    );
    push_write_pte(
        &mut code,
        5,
        6,
        G_L0 + 7 * 8,
        ((VS_L1 >> 12) << 10) | pte_rwua_d,
    );

    // VS-stage Sv39:
    // - VS_ROOT[0] -> GPA 0x7000 (VS_L1)
    // - VS_L1[0]   -> GPA 0xA000 (G_L0 itself, so VS_L0[10] IS G_L0[10]!)
    push_write_pte(&mut code, 5, 6, VS_ROOT, ((0x7000u64 >> 12) << 10) | pte_br);
    push_write_pte(&mut code, 5, 6, VS_L1, ((0xA000u64 >> 12) << 10) | pte_br);

    // Configure hgatp = Sv39x4 | G_ROOT, vsatp = Sv39 | 0x6000, hstatus = 0 (SPVP=0 -> VU).
    push_li64(&mut code, 5, (8u64 << 60) | (G_ROOT >> 12));
    code.push(csrw(hypervisor::HGATP, 5));
    push_li64(&mut code, 5, (8u64 << 60) | (0x6000u64 >> 12));
    code.push(csrw(virtualization::VSATP, 5));
    code.push(csrw(hypervisor::HSTATUS, 0));
    code.push(hfence_gvma);
    code.push(hfence_vvma);

    // Execute hsv.d x6(42), (x10=0xA7F8) -> translates VA 0xA7F8 via aliased G_L0[10]/VS_L0[10]!
    push_li64(&mut code, 10, 0x0000_A7F8);
    code.push(addi(6, 0, 42));
    code.push(hsv_d(6, 10));

    // Verify aliased leaf PTE at G_L0 + 10*8 now has D=1.
    push_li64(&mut code, 11, G_L0 + 10 * 8);
    code.push(ld(7, 11, 0));
    push_li64(&mut code, 12, ((G_L0 >> 12) << 10) | pte_rwua_d);
    let ok_pte = code.len();
    code.push(beq(7, 12, 0));
    push_halt_tohost(&mut code, 3);
    patch_branch_here(&mut code, ok_pte, beq);

    // Verify stored data at G_L0 + 0x7F8 equals 42.
    push_li64(&mut code, 11, G_L0 + 0x7F8);
    code.push(ld(8, 11, 0));
    let ok_data = code.len();
    code.push(beq(8, 6, 0));
    push_halt_tohost(&mut code, 5);
    patch_branch_here(&mut code, ok_data, beq);

    push_halt_tohost(&mut code, 1);

    let elf_bytes = elf::elf_with_placement(&code, 0, BASE, Some(TOHOST), 0x2_0000);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    for use_tlm in [false, true] {
        let mut cfg = MachineConfig::new(PlatformKind::Native)
            .with_hypervisor(true)
            .with_max_paging_mode(MaxPagingMode::Sv39);
        cfg.isa = IsaProfile::Rva23Scalar;
        if use_tlm {
            cfg.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
        }
        let res = load_and_run_image_with_config_and_rx(
            Arc::clone(&image),
            cfg,
            Some(100_000),
            None,
            None,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            res.exit_code, 0,
            "aliased PTE failed with use_tlm={use_tlm}"
        );
    }
}

#[test]
fn public_elf_hfence_gvma_2m_superpage_backing_vs_pt_fast_and_step_parity() {
    use ruscv_sim::executor::load_and_run_image_with_config_and_stats;
    use std::path::PathBuf;

    const MEM_SIZE: usize = 0x60_0000; // 6 MiB: 0x8000_0000..0x8060_0000
    const G_ROOT: u64 = BASE + 0x1_0000;
    const G_L1: u64 = BASE + 0x1_4000;
    const DATA_OLD: u64 = BASE + 0x2_0000;
    const DATA_NEW: u64 = BASE + 0x2_1000;
    const DATA_OLD_VAL: u64 = 0x1111_2222_3333_4444;
    const DATA_NEW_VAL: u64 = 0x5555_6666_7777_8888;
    const VS_ROOT: u64 = BASE + 0x20_4000;
    const VS_L1: u64 = BASE + 0x20_5000;
    const VS_L0: u64 = BASE + 0x20_6000;
    const VS_ROOT_ALT: u64 = BASE + 0x40_4000;
    const VS_L1_ALT: u64 = BASE + 0x40_5000;
    const VS_L0_ALT: u64 = BASE + 0x40_6000;

    let build_elf = |fence_gpa: u64, do_remap: bool| -> Arc<LoadImage> {
        let pte_br = 0x01u64;
        let pte_rwxu = 0xDFu64; // V|R|W|X|U|A|D
        let pte_rwu = 0xD7u64; // V|R|W|U|A|D
        let pte_rx = 0xCBu64; // V|R|X|A|D
        let pte_rw = 0xC7u64; // V|R|W|A|D

        let mut code = Vec::new();
        code.push(jal(0, 0)); // [0] jump to main

        // M-mode trap handler (no memory writes until halt).
        // Phase x28 == 0: VS ecall after warming -> mret into HS hs_fence.
        // Phase x28 == 1: VS ecall after post-fence check -> halt success.
        let m_trap_idx = code.len();
        code.push(csrr(20, machine::MCAUSE));
        code.push(addi(21, 0, 10)); // EnvironmentCallFromVSMode
        let is_vs_ecall = code.len();
        code.push(beq(20, 21, 0));
        // Unexpected trap: halt with (mcause << 1) | 1.
        code.push(slli(20, 20, 1));
        code.push(ori(20, 20, 1));
        push_li64(&mut code, 30, TOHOST);
        code.push(sd(20, 30, 0));
        code.push(jal(0, 0));

        patch_branch_here(&mut code, is_vs_ecall, beq);
        let is_phase1 = code.len();
        code.push(bne(28, 0, 0));
        // Phase 0 -> enter HS at hs_fence (MPP=S, MPV=0).
        code.push(addi(28, 0, 1));
        push_li64(&mut code, 5, 1 << 11);
        code.push(csrw(machine::MSTATUS, 5));
        let set_mepc_hs = code.len();
        code.push(addi(0, 0, 0));
        code.push(addi(0, 0, 0));
        code.push(csrw(machine::MEPC, 5));
        code.push(mret());

        // Phase 1 -> all checks passed.
        patch_branch_here(&mut code, is_phase1, bne);
        push_halt_tohost(&mut code, 1);

        // HS fence trampoline (runs in V=0, S-mode with Bare satp).
        let hs_fence_addr = BASE + (code.len() as u64) * 4;
        if do_remap {
            push_write_pte(
                &mut code,
                5,
                6,
                G_L1 + 8,
                (((BASE + 0x40_0000) >> 12) << 10) | pte_rwu,
            );
        }
        code.push(hfence_gvma(27, 29)); // x27 = fence_gpa >> 2, x29 = VMID(1)
        push_li64(&mut code, 5, hstatus::SPV | hstatus::SPVP);
        code.push(csrw(hypervisor::HSTATUS, 5));
        push_li64(&mut code, 5, mstatus::SPP);
        code.push(csrw(supervisor::SSTATUS, 5));
        let set_sepc_check = code.len();
        code.push(addi(0, 0, 0));
        code.push(addi(0, 0, 0));
        code.push(csrw(supervisor::SEPC, 5));
        code.push(sret());

        // VS warm loop: 16 loads from VA 0x1_0000 checking DATA_OLD_VAL.
        let vs_warm_addr = BASE + (code.len() as u64) * 4;
        code.push(addi(12, 0, 16));
        let warm_loop = code.len();
        code.push(ld(11, 10, 0));
        let warm_ok = code.len();
        code.push(beq(11, 13, 0));
        push_halt_tohost(&mut code, 3);
        patch_branch_here(&mut code, warm_ok, beq);
        code.push(addi(12, 12, -1));
        let warm_back = ((warm_loop as isize - code.len() as isize) * 4) as i32;
        code.push(bne(12, 0, warm_back));
        code.push(ecall());

        // VS post-fence loop: 16 loads from VA 0x1_0000 checking x26 (expected value).
        let vs_check_addr = BASE + (code.len() as u64) * 4;
        code.push(addi(12, 0, 16));
        let check_loop = code.len();
        code.push(ld(11, 10, 0));
        let check_ok = code.len();
        code.push(beq(11, 26, 0));
        push_halt_tohost(&mut code, 5);
        patch_branch_here(&mut code, check_ok, beq);
        code.push(addi(12, 12, -1));
        let check_back = ((check_loop as isize - code.len() as isize) * 4) as i32;
        code.push(bne(12, 0, check_back));
        code.push(ecall());

        // Patch the 2-instruction `auipc` + `addi` PC-relative address loads (avoids RV64 sign-extension).
        let patch_pc_rel = |buf: &mut [u32], idx: usize, target_addr: u64| {
            let pc = BASE + (idx as u64) * 4;
            let delta = (target_addr as i64 - pc as i64) as i32;
            buf[idx] = elf::auipc(5, 0);
            buf[idx + 1] = addi(5, 5, delta);
        };
        patch_pc_rel(&mut code, set_mepc_hs, hs_fence_addr);
        patch_pc_rel(&mut code, set_sepc_check, vs_check_addr);

        // Main setup in M-mode.
        patch_jal_here(&mut code, 0, 0);
        push_li64(&mut code, 5, u64::MAX);
        code.push(csrw(machine::PMPADDR0, 5));
        code.push(addi(5, 0, 0x1F));
        code.push(csrw(machine::PMPCFG0, 5));
        push_li64(&mut code, 5, BASE + (m_trap_idx as u64) * 4);
        code.push(csrw(machine::MTVEC, 5));

        push_write_pte(&mut code, 5, 6, DATA_OLD, DATA_OLD_VAL);
        push_write_pte(&mut code, 5, 6, DATA_NEW, DATA_NEW_VAL);

        // G-stage Sv39x4:
        // - G_ROOT[2] -> G_L1
        // - G_L1[0]   -> 2 MiB leaf BASE (code + DATA_OLD + DATA_NEW)
        // - G_L1[1]   -> 2 MiB leaf BASE + 0x20_0000 (primary VS PT pages)
        // - G_L1[2]   -> 2 MiB leaf BASE + 0x40_0000 (alternate VS PT pages / unrelated GPA)
        push_write_pte(
            &mut code,
            5,
            6,
            G_ROOT + 2 * 8,
            ((G_L1 >> 12) << 10) | pte_br,
        );
        push_write_pte(&mut code, 5, 6, G_L1, ((BASE >> 12) << 10) | pte_rwxu);
        push_write_pte(
            &mut code,
            5,
            6,
            G_L1 + 8,
            (((BASE + 0x20_0000) >> 12) << 10) | pte_rwu,
        );
        push_write_pte(
            &mut code,
            5,
            6,
            G_L1 + 2 * 8,
            (((BASE + 0x40_0000) >> 12) << 10) | pte_rwu,
        );

        // Primary VS tree (inside 2 MiB G_L1[1] at 0x8020_4000..0x8020_6000).
        push_write_pte(
            &mut code,
            5,
            6,
            VS_ROOT + 2 * 8,
            ((BASE >> 12) << 10) | pte_rx,
        );
        push_write_pte(&mut code, 5, 6, VS_ROOT, ((VS_L1 >> 12) << 10) | pte_br);
        push_write_pte(&mut code, 5, 6, VS_L1, ((VS_L0 >> 12) << 10) | pte_br);
        push_write_pte(
            &mut code,
            5,
            6,
            VS_L0 + 16 * 8,
            ((DATA_OLD >> 12) << 10) | pte_rw,
        );

        // Alternate VS tree (at HPA 0x8040_4000..0x8040_6000; branch GPAs still 0x8020_5000/6000).
        push_write_pte(
            &mut code,
            5,
            6,
            VS_ROOT_ALT + 2 * 8,
            ((BASE >> 12) << 10) | pte_rx,
        );
        push_write_pte(&mut code, 5, 6, VS_ROOT_ALT, ((VS_L1 >> 12) << 10) | pte_br);
        push_write_pte(&mut code, 5, 6, VS_L1_ALT, ((VS_L0 >> 12) << 10) | pte_br);
        push_write_pte(
            &mut code,
            5,
            6,
            VS_L0_ALT + 16 * 8,
            ((DATA_NEW >> 12) << 10) | pte_rw,
        );

        push_li64(&mut code, 5, (8u64 << 60) | (1u64 << 44) | (G_ROOT >> 12));
        code.push(csrw(hypervisor::HGATP, 5));
        push_li64(&mut code, 5, (8u64 << 60) | (VS_ROOT >> 12));
        code.push(csrw(virtualization::VSATP, 5));
        code.push(hfence_gvma(0, 0));
        code.push(hfence_vvma(0, 0));

        // Seed register-only state so no RAM writes occur during warm -> fence -> check.
        push_li64(&mut code, 10, 0x1_0000);
        push_li64(&mut code, 13, DATA_OLD_VAL);
        push_li64(
            &mut code,
            26,
            if do_remap { DATA_NEW_VAL } else { DATA_OLD_VAL },
        );
        push_li64(&mut code, 27, fence_gpa >> 2);
        code.push(addi(28, 0, 0));
        code.push(addi(29, 0, 1));

        // Enter VS-mode (MPP=S, MPV=1) at vs_warm_addr.
        push_li64(&mut code, 5, mstatus::MPV | (1 << 11));
        code.push(csrw(machine::MSTATUS, 5));
        push_li64(&mut code, 5, vs_warm_addr);
        code.push(csrw(machine::MEPC, 5));
        code.push(mret());

        let elf_bytes = elf::elf_with_placement(&code, 0, BASE, Some(TOHOST), MEM_SIZE);
        Arc::new(LoadImage::parse(&elf_bytes).unwrap())
    };

    let stats_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let run_case =
        |label: &str, image: Arc<LoadImage>, verbose: bool| -> (u64, serde_json::Value) {
            let stats_path = stats_dir.join(format!(
                "pr_b1_hfence_{label}_{}_{}.json",
                if verbose { "step" } else { "fast" },
                std::process::id()
            ));
            let mut cfg = MachineConfig::new(PlatformKind::Native);
            cfg.isa = IsaProfile::Rva23S64;
            cfg.verbose = verbose;
            let res = load_and_run_image_with_config_and_stats(
                image,
                cfg,
                Some(100_000),
                None,
                None,
                verbose,
                None,
                None,
                Some(stats_path.clone()),
            )
            .unwrap();
            assert_eq!(res.exit_code, 0, "{label} verbose={verbose} failed");
            let stats: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&stats_path).unwrap()).unwrap();
            let _ = std::fs::remove_file(&stats_path);
            (res.cycles, stats)
        };

    // 1. No-write comparison: isolates HFENCE.GVMA miss-delta evidence so PT-write snooping
    //    cannot mask a missed invalidation.
    let target_img = build_elf(0x8020_0000, false);
    let unrelated_img = build_elf(0x8040_0000, false);
    let (target_fast_cyc, target_fast_stats) = run_case("target_2m", target_img.clone(), false);
    let (target_step_cyc, target_step_stats) = run_case("target_2m", target_img, true);
    let (unrel_fast_cyc, unrel_fast_stats) = run_case("unrelated_2m", unrelated_img.clone(), false);
    let (unrel_step_cyc, unrel_step_stats) = run_case("unrelated_2m", unrelated_img, true);
    assert_eq!(target_fast_cyc, target_step_cyc);
    assert_eq!(unrel_fast_cyc, unrel_step_cyc);
    assert!(
        target_fast_stats["execution"]["fast_retired_instructions_v1"]
            .as_u64()
            .unwrap()
            > 0,
        "expected V=1 fast-path retirements on rva23s64"
    );
    let target_fast_misses = target_fast_stats["tlb"]["software_tlb_misses"]
        .as_u64()
        .unwrap();
    let unrel_fast_misses = unrel_fast_stats["tlb"]["software_tlb_misses"]
        .as_u64()
        .unwrap();
    let target_step_misses = target_step_stats["tlb"]["software_tlb_misses"]
        .as_u64()
        .unwrap();
    let unrel_step_misses = unrel_step_stats["tlb"]["software_tlb_misses"]
        .as_u64()
        .unwrap();
    assert!(
        target_fast_misses > unrel_fast_misses,
        "fast path: hfence.gvma(0x8020_0000) misses ({target_fast_misses}) must exceed unrelated 0x8040_0000 misses ({unrel_fast_misses})"
    );
    assert!(
        target_step_misses > unrel_step_misses,
        "single-step: hfence.gvma(0x8020_0000) misses ({target_step_misses}) must exceed unrelated 0x8040_0000 misses ({unrel_step_misses})"
    );

    // 2. End-to-end 2 MiB G-stage superpage remap + HFENCE.GVMA(0x8020_0000): proves
    //    post-remap value and cycle parity across fast-path and single-step.
    let remap_img = build_elf(0x8020_0000, true);
    let (remap_fast_cyc, remap_fast_stats) = run_case("remap_2m", remap_img.clone(), false);
    let (remap_step_cyc, _) = run_case("remap_2m", remap_img, true);
    assert_eq!(remap_fast_cyc, remap_step_cyc);
    assert!(
        remap_fast_stats["execution"]["fast_retired_instructions_v1"]
            .as_u64()
            .unwrap()
            > 0
    );
}
