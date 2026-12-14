#![allow(dead_code)]
mod common;

use common::public_elf::{self as elf, addi, auipc, ld, lui, ori, sd, slli, BASE, TOHOST};
use ruscv_sim::blocking::{Femtoseconds, TickPeriod, TurnCompletionBound};
use ruscv_sim::csr::{envcfg, machine, supervisor, CsrFile, MISA_V_BIT};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::load_and_run_image_with_config_and_rx;
use ruscv_sim::ext::oracle::bounded_turn_transaction_limit_for_paging;
use ruscv_sim::ext::{
    rvv_rva23_extension, CompositionRoute, ExtensionConfigError, ExtensionRegistry,
};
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

fn jal(rd: u8, offset: i32) -> u32 {
    let imm = offset as u32;
    let b20 = (imm >> 20) & 1;
    let b10_1 = (imm >> 1) & 0x3ff;
    let b11 = (imm >> 11) & 1;
    let b19_12 = (imm >> 12) & 0xff;
    (b20 << 31) | (b10_1 << 21) | (b11 << 20) | (b19_12 << 12) | (u32::from(rd) << 7) | 0x6f
}

fn jalr(rd: u8, rs1: u8, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (u32::from(rs1) << 15) | (u32::from(rd) << 7) | 0x67
}

fn lw(rd: u8, rs1: u8, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20)
        | (u32::from(rs1) << 15)
        | (2 << 12)
        | (u32::from(rd) << 7)
        | 0x03
}

fn sw(rs2: u8, rs1: u8, imm: i32) -> u32 {
    let imm = (imm as u32) & 0xfff;
    ((imm >> 5) << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (2 << 12)
        | ((imm & 0x1f) << 7)
        | 0x23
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

fn or_reg(rd: u8, rs1: u8, rs2: u8) -> u32 {
    (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | (6 << 12) | (u32::from(rd) << 7) | 0x33
}

fn and_reg(rd: u8, rs1: u8, rs2: u8) -> u32 {
    (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | (7 << 12) | (u32::from(rd) << 7) | 0x33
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
    (0b000_1001_u32 << 25) | (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | 0x73
}

fn amoadd_d(rd: u8, rs2: u8, rs1: u8) -> u32 {
    (0x03u32 << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (3 << 12)
        | (u32::from(rd) << 7)
        | 0x2f
}

fn lr_d(rd: u8, rs1: u8) -> u32 {
    (0x0bu32 << 25) | (u32::from(rs1) << 15) | (3 << 12) | (u32::from(rd) << 7) | 0x2f
}

fn sc_d(rd: u8, rs2: u8, rs1: u8) -> u32 {
    (0x0fu32 << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (3 << 12)
        | (u32::from(rd) << 7)
        | 0x2f
}

fn fld(fd: u8, rs1: u8, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20)
        | (u32::from(rs1) << 15)
        | (3 << 12)
        | (u32::from(fd) << 7)
        | 0x07
}

fn fsd(fs2: u8, rs1: u8, imm: i32) -> u32 {
    let imm = (imm as u32) & 0xfff;
    ((imm >> 5) << 25)
        | (u32::from(fs2) << 20)
        | (u32::from(rs1) << 15)
        | (3 << 12)
        | ((imm & 0x1f) << 7)
        | 0x27
}

fn flh(fd: u8, rs1: u8, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20)
        | (u32::from(rs1) << 15)
        | (1 << 12)
        | (u32::from(fd) << 7)
        | 0x07
}

fn fsh(fs2: u8, rs1: u8, imm: i32) -> u32 {
    let imm = (imm as u32) & 0xfff;
    ((imm >> 5) << 25)
        | (u32::from(fs2) << 20)
        | (u32::from(rs1) << 15)
        | (1 << 12)
        | ((imm & 0x1f) << 7)
        | 0x27
}

fn cbo_inval(rs1: u8) -> u32 {
    (u32::from(rs1) << 15) | (2 << 12) | 0x0f
}

fn cbo_clean(rs1: u8) -> u32 {
    (1 << 20) | (u32::from(rs1) << 15) | (2 << 12) | 0x0f
}

fn cbo_flush(rs1: u8) -> u32 {
    (2 << 20) | (u32::from(rs1) << 15) | (2 << 12) | 0x0f
}

fn cbo_zero(rs1: u8) -> u32 {
    (4 << 20) | (u32::from(rs1) << 15) | (2 << 12) | 0x0f
}

// Pair two 16-bit compressed instructions into one little-endian 32-bit word.
fn c_pair(c0: u16, c1: u16) -> u32 {
    u32::from(c0) | (u32::from(c1) << 16)
}

// c.ld rd', uimm(rs1') where rd' and rs1' are 0..=7 (x8..=x15), uimm multiple of 8.
fn c_ld(rd_p: u8, rs1_p: u8, uimm: u16) -> u16 {
    let b5_3 = (uimm >> 3) & 0x7;
    let b7_6 = (uimm >> 6) & 0x3;
    (0b011 << 13) | (b5_3 << 10) | (u16::from(rs1_p) << 7) | (b7_6 << 5) | (u16::from(rd_p) << 2)
}

// c.sd rs2', uimm(rs1')
fn c_sd(rs2_p: u8, rs1_p: u8, uimm: u16) -> u16 {
    let b5_3 = (uimm >> 3) & 0x7;
    let b7_6 = (uimm >> 6) & 0x3;
    (0b111 << 13) | (b5_3 << 10) | (u16::from(rs1_p) << 7) | (b7_6 << 5) | (u16::from(rs2_p) << 2)
}

fn enc_vsetivli(rd: u8, uimm: u8, vtype: u16) -> u32 {
    (0b11 << 30)
        | (u32::from(vtype & 0x3ff) << 20)
        | (u32::from(uimm & 0x1f) << 15)
        | (0b111 << 12)
        | (u32::from(rd) << 7)
        | 0x57
}

fn enc_opv(funct6: u8, vm: bool, vs2: u8, vs1_or_rs1: u8, funct3: u8, vd: u8) -> u32 {
    (u32::from(funct6 & 0x3f) << 26)
        | ((vm as u32) << 25)
        | (u32::from(vs2) << 20)
        | (u32::from(vs1_or_rs1) << 15)
        | (u32::from(funct3 & 0x7) << 12)
        | (u32::from(vd) << 7)
        | 0x57
}

fn vle64_v(vd: u8, rs1: u8) -> u32 {
    (0x020u32 << 20) | (u32::from(rs1) << 15) | (0b111 << 12) | (u32::from(vd) << 7) | 0x07
}

fn vse64_v(vs3: u8, rs1: u8) -> u32 {
    (0x020u32 << 20) | (u32::from(rs1) << 15) | (0b111 << 12) | (u32::from(vs3) << 7) | 0x27
}

fn vlse64_v(vd: u8, rs1: u8, rs2: u8) -> u32 {
    (0x05u32 << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (0b111 << 12)
        | (u32::from(vd) << 7)
        | 0x07
}

fn vluxei64_v(vd: u8, rs1: u8, vs2: u8) -> u32 {
    (0x03u32 << 25)
        | (u32::from(vs2) << 20)
        | (u32::from(rs1) << 15)
        | (0b111 << 12)
        | (u32::from(vd) << 7)
        | 0x07
}

fn vle8ff_v(vd: u8, rs1: u8) -> u32 {
    (0x030u32 << 20) | (u32::from(rs1) << 15) | (u32::from(vd) << 7) | 0x07
}

fn vl1re64_v(vd: u8, rs1: u8) -> u32 {
    (0x028u32 << 20) | (u32::from(rs1) << 15) | (0b111 << 12) | (u32::from(vd) << 7) | 0x07
}

fn vs1r_v(vs3: u8, rs1: u8) -> u32 {
    (0x028u32 << 20) | (u32::from(rs1) << 15) | (u32::from(vs3) << 7) | 0x27
}

fn push_li64(code: &mut Vec<u32>, rd: u8, val: u64) {
    assert_ne!(rd, 31);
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

fn push_halt_tohost(code: &mut Vec<u32>, val: u64) {
    push_li64(code, 30, TOHOST);
    push_li64(code, 29, val);
    code.push(sd(29, 30, 0));
    code.push(jal(0, 0));
}

#[test]
fn csr_pmm_warl_capability_gate_and_reset() {
    let mut legacy = CsrFile::new(0);
    assert!(!legacy.pointer_masking());
    legacy
        .write_as_machine(machine::MENVCFG, 3u64 << envcfg::PMM_SHIFT)
        .unwrap();
    legacy
        .write_as_machine(supervisor::SENVCFG, 2u64 << envcfg::PMM_SHIFT)
        .unwrap();
    assert_eq!(legacy.read(machine::MENVCFG).unwrap() & envcfg::PMM, 0);
    assert_eq!(legacy.read(supervisor::SENVCFG).unwrap() & envcfg::PMM, 0);

    let mut supm = CsrFile::new(0);
    supm.set_pointer_masking(true);
    assert!(supm.pointer_masking());

    for csr_addr in [machine::MENVCFG, supervisor::SENVCFG] {
        // Start at PMM=0: reserved PMM=1 retains 0.
        supm.write(csr_addr, 1u64 << envcfg::PMM_SHIFT).unwrap();
        assert_eq!(
            (supm.read(csr_addr).unwrap() & envcfg::PMM) >> envcfg::PMM_SHIFT,
            0
        );

        // PMM=2 (PMLEN=7) accepted; reserved PMM=1 retains 2.
        supm.write(csr_addr, 2u64 << envcfg::PMM_SHIFT).unwrap();
        assert_eq!(
            (supm.read(csr_addr).unwrap() & envcfg::PMM) >> envcfg::PMM_SHIFT,
            2
        );
        supm.write(csr_addr, 1u64 << envcfg::PMM_SHIFT).unwrap();
        assert_eq!(
            (supm.read(csr_addr).unwrap() & envcfg::PMM) >> envcfg::PMM_SHIFT,
            2
        );

        // PMM=3 (PMLEN=16) accepted; reserved PMM=1 retains 3.
        supm.write(csr_addr, 3u64 << envcfg::PMM_SHIFT).unwrap();
        assert_eq!(
            (supm.read(csr_addr).unwrap() & envcfg::PMM) >> envcfg::PMM_SHIFT,
            3
        );
        supm.write(csr_addr, 1u64 << envcfg::PMM_SHIFT).unwrap();
        assert_eq!(
            (supm.read(csr_addr).unwrap() & envcfg::PMM) >> envcfg::PMM_SHIFT,
            3
        );
    }

    // Reset clears PMM bits while preserving capability.
    supm.reset();
    assert!(supm.pointer_masking());
    assert_eq!(supm.read(machine::MENVCFG).unwrap() & envcfg::PMM, 0);
    assert_eq!(supm.read(supervisor::SENVCFG).unwrap() & envcfg::PMM, 0);

    // Re-write PMM then turn off capability -> clears PMM.
    supm.write(machine::MENVCFG, 3u64 << envcfg::PMM_SHIFT)
        .unwrap();
    supm.write(supervisor::SENVCFG, 2u64 << envcfg::PMM_SHIFT)
        .unwrap();
    supm.set_pointer_masking(false);
    assert!(!supm.pointer_masking());
    assert_eq!(supm.read(machine::MENVCFG).unwrap() & envcfg::PMM, 0);
    assert_eq!(supm.read(supervisor::SENVCFG).unwrap() & envcfg::PMM, 0);
}

#[test]
fn isa_profile_rva23u64_registry_vlen_override_and_turn_completion_bounds() {
    let isa = IsaProfile::Rva23U64;
    assert_eq!(isa.name(), "rva23u64");
    assert_eq!(IsaProfile::parse("rva23u64"), Some(IsaProfile::Rva23U64));
    assert!(isa.has_rva23_scalar());
    assert!(isa.has_rva23_vector());
    assert!(isa.default_pointer_masking());
    assert_eq!(isa.default_max_paging_mode(), MaxPagingMode::Sv57);
    assert_eq!(isa.misa_value() & MISA_V_BIT, MISA_V_BIT);

    // Built-in extension composition includes RVV (1.0) + 11 RVA23 scalar modules, no duplicate conflicts.
    let reg = ExtensionRegistry::build(isa, CompositionRoute::Bounded, Vec::new()).unwrap();
    assert_eq!(reg.composed_misa() & MISA_V_BIT, MISA_V_BIT);
    assert!(reg
        .extensions()
        .iter()
        .any(|e| e.descriptor().id.name == "rvv"));
    assert_eq!(reg.extensions().len(), 12);

    // Passing custom-VLEN rvv_rva23_extension cleanly overrides built-in RVV without conflict!
    let rvv_256 = rvv_rva23_extension(256).unwrap();
    let reg_256 = ExtensionRegistry::build(isa, CompositionRoute::Bounded, vec![rvv_256]).unwrap();
    let rvv_mods: Vec<_> = reg_256
        .extensions()
        .iter()
        .filter(|e| e.descriptor().id.name == "rvv")
        .collect();
    assert_eq!(rvv_mods.len(), 1);
    assert_eq!(reg_256.composed_misa() & MISA_V_BIT, MISA_V_BIT);

    // Duplicate user-supplied rvv still fails cleanly.
    let dup = ExtensionRegistry::build(
        isa,
        CompositionRoute::Bounded,
        vec![
            rvv_rva23_extension(256).unwrap(),
            rvv_rva23_extension(256).unwrap(),
        ],
    );
    assert!(matches!(
        dup,
        Err(ExtensionConfigError::DuplicateExtensionId { .. })
    ));

    // Turn completion bounds for Rva23U64 match RVV-capable 54/58/62 across Sv39/Sv48/Sv57.
    for (paging, expected) in [
        (MaxPagingMode::Sv39, 54u64),
        (MaxPagingMode::Sv48, 58u64),
        (MaxPagingMode::Sv57, 62u64),
    ] {
        assert_eq!(
            bounded_turn_transaction_limit_for_paging(isa, paging),
            expected
        );
        let bound = TurnCompletionBound::new_for_isa_with_paging(
            Femtoseconds::new(1_000_000),
            TickPeriod::DEFAULT,
            isa,
            paging,
        )
        .unwrap();
        assert_eq!(bound.transactions(), expected);
    }

    // RiscVSimulator capability defaults and explicit override.
    let sim_default = RiscVSimulator::new_with_full_capabilities(
        1024 * 1024,
        IsaProfile::Rva23U64,
        Some(MaxPagingMode::Sv57),
        PmpEntries::Disabled,
        None,
        Vec::new(),
    )
    .unwrap();
    assert!(sim_default.pointer_masking());

    let sim_disabled = RiscVSimulator::new_with_full_capabilities(
        1024 * 1024,
        IsaProfile::Rva23U64,
        Some(MaxPagingMode::Sv57),
        PmpEntries::Disabled,
        Some(false),
        Vec::new(),
    )
    .unwrap();
    assert!(!sim_disabled.pointer_masking());

    let sim_legacy = RiscVSimulator::new_with_full_capabilities(
        1024 * 1024,
        IsaProfile::Rv64imafdc,
        Some(MaxPagingMode::Sv39),
        PmpEntries::Disabled,
        Some(true),
        Vec::new(),
    )
    .unwrap();
    assert!(sim_legacy.pointer_masking());
}

#[test]
fn public_elf_bare_mprv_scalar_fp_c_amo_cbo_rvv_and_unmasked_mmode() {
    let buf_pa = BASE + 0x8000;

    let mut code: Vec<u32> = Vec::new();
    // 1. Enable VS=Initial (1<<9) & FS=Initial (1<<13) and set mtvec = trap_handler.
    push_li64(&mut code, 5, (1 << 9) | (1 << 13));
    code.push(csrs(machine::MSTATUS, 5));
    // Placeholder for la t0, trap_handler (patched after body).
    let trap_handler_idx_placeholder = code.len();
    code.push(0); // auipc t0, 0
    code.push(0); // addi t0, t0, off
    code.push(csrw(machine::MTVEC, 5));

    // Set menvcfg.PMM=2 (PMLEN=7) + CBO enables (0xF0), senvcfg.PMM=3 (PMLEN=16) + 0xF0.
    push_li64(&mut code, 5, (2u64 << envcfg::PMM_SHIFT) | 0xF0);
    code.push(csrw(machine::MENVCFG, 5));
    push_li64(&mut code, 5, (3u64 << envcfg::PMM_SHIFT) | 0xF0);
    code.push(csrw(supervisor::SENVCFG, 5));

    // 2. M-mode with MPRV=0 MUST NOT mask pointer -> load from (0xAA00_0000_0000_0000 | buf_pa)
    // faults with LoadAccessFault and unmasked mtval!
    code.push(csrw(machine::MSCRATCH, 0)); // mscratch holds trap count
    push_li64(&mut code, 10, 0xAA00_0000_0000_0000 | buf_pa);
    code.push(ld(11, 10, 0)); // EXPECTED TRAP #1: LoadAccessFault, mtval == 0xAA00_... | buf_pa
    code.push(csrr(12, machine::MSCRATCH));
    push_li64(&mut code, 13, 1);
    code.push(bne(12, 13, 0)); // rewritten below if != 1? Let's branch cleanly to fail!

    // Check mtval was unmasked
    code.push(csrr(14, machine::MTVAL));
    code.push(bne(14, 10, 0)); // patched later

    // 3. MPRV=1, MPP=S (PMLEN=7, Bare -> zero-extend top 7 bits, bit 56 kept).
    // Test tag 0xFE00_0000_0000_0000 (top 7 bits all 1, bit 56 = 0) across scalar, compressed, FP, Zfhmin, AMO, LR/SC, CBO, RVV.
    push_li64(&mut code, 5, (1u64 << 17) | (1u64 << 11));
    code.push(csrs(machine::MSTATUS, 5));

    push_li64(&mut code, 10, 0xFE00_0000_0000_0000 | buf_pa); // a0 (compressed reg 2)
    push_li64(&mut code, 11, 0x1122_3344_5566_7788);
    code.push(sd(11, 10, 0)); // scalar sd
    code.push(ld(12, 10, 0)); // scalar ld
    code.push(c_pair(c_ld(3, 2, 0), c_sd(3, 2, 8))); // compressed c.ld a3,0(a0); c.sd a3,8(a0)
    code.push(fld(1, 10, 8)); // FP fld
    code.push(fsd(1, 10, 16)); // FP fsd
    push_li64(&mut code, 14, 0x3C00); // f16 1.0
    code.push(sw(14, 10, 24));
    code.push(flh(2, 10, 24)); // Zfhmin flh
    code.push(fsh(2, 10, 28)); // Zfhmin fsh

    // AMO / LR / SC at offset 32
    push_li64(&mut code, 15, 0x0100);
    code.push(addi(16, 10, 32));
    code.push(amoadd_d(17, 15, 16));
    code.push(lr_d(18, 16));
    code.push(addi(18, 18, 7));
    code.push(sc_d(19, 18, 16));

    // CBO at offset 64..128 (zero + clean + flush + inval)
    push_li64(&mut code, 20, 0xDEAD_BEEF_CAFE_BABE);
    code.push(sd(20, 10, 64));
    code.push(addi(21, 10, 64));
    code.push(cbo_clean(21));
    code.push(cbo_flush(21));
    code.push(cbo_zero(21));
    code.push(cbo_inval(21)); // Note: cbo.zero zeroed [64..128) cleanly!

    // RVV unit-stride, strided, indexed, FoF, whole-reg under PMLEN=7 tag at +128..+256
    code.push(enc_vsetivli(0, 2, 0x58)); // e64, m1, tu, mu
    code.push(addi(22, 10, 128));
    code.push(enc_opv(0x17, true, 0, 11, 0b100, 2)); // vmv.v.x v2, x11
    code.push(vse64_v(2, 22)); // store 2 dwords to +128
    code.push(vle64_v(4, 22)); // load unit-stride
    code.push(addi(23, 0, 8));
    code.push(vlse64_v(6, 22, 23)); // strided load
    code.push(enc_opv(0x17, true, 0, 0, 0b100, 8)); // vmv.v.x v8, x0
    code.push(vluxei64_v(10, 22, 8));
    // Note: vluxei64_v writes rd=v10, leaving GPR x10 untouched.
    // Whole register store/load at +160
    code.push(addi(25, 10, 160));
    code.push(vs1r_v(2, 25));
    code.push(vl1re64_v(12, 25));
    // Fault-only-first vle8ff.v at +160
    code.push(enc_vsetivli(0, 4, 0x40)); // e8, m1
    code.push(vle8ff_v(14, 25));
    // Extract v4[0] into a5 (x15) to verify RVV load saw 0x1122_3344_5566_7788!
    code.push(enc_set_sew64());
    code.push(enc_opv(0x10, true, 4, 0, 0b010, 15)); // vmv.x.s x15, v4

    // Clear MPRV before normal verification
    push_li64(&mut code, 5, 1u64 << 17);
    code.push(csrc(machine::MSTATUS, 5));

    // Verify outputs at untagged buf_pa
    push_li64(&mut code, 10, buf_pa);
    code.push(ld(26, 10, 16)); // from fsd
    code.push(bne(26, 11, 0));
    code.push(lw(26, 10, 28)); // from fsh (low 16 bits = 0x3C00)
    push_li64(&mut code, 27, 0x3C00);
    code.push(bne(26, 27, 0));
    code.push(ld(26, 10, 32)); // from AMO + LR/SC (0x107)
    push_li64(&mut code, 27, 0x107);
    code.push(bne(26, 27, 0));
    code.push(ld(26, 10, 64)); // from cbo.zero -> must be 0
    code.push(bne(26, 0, 0));
    code.push(bne(15, 11, 0)); // RVV vle64 value
    code.push(ld(26, 10, 160)); // from vs1r.v
    code.push(bne(26, 11, 0));

    // 4. Verify MPRV=1, MPP=S (PMLEN=7) keeps bit 56 = 1 -> load fault with mtval having bit 56 = 1 & top 7 bits = 0!
    push_li64(&mut code, 5, (1u64 << 17) | (1u64 << 11));
    code.push(csrs(machine::MSTATUS, 5));
    push_li64(&mut code, 10, 0xFF00_0000_0000_0000 | buf_pa); // bit 56 = 1 -> masks to 0x0100_...
    code.push(ld(26, 10, 0)); // EXPECTED TRAP #2
    push_li64(&mut code, 5, 1u64 << 17);
    code.push(csrc(machine::MSTATUS, 5));
    code.push(csrr(26, machine::MTVAL));
    push_li64(&mut code, 27, 0x0100_0000_0000_0000 | buf_pa);
    let fail_branch_placeholder_1 = code.len();
    code.push(bne(26, 27, 0));

    // 5. Verify MPRV=1, MPP=U (PMLEN=16, Bare -> zero-extends top 16 bits) succeeds on 0xFF80_... | buf_pa!
    push_li64(&mut code, 5, 3u64 << 11);
    code.push(csrc(machine::MSTATUS, 5)); // MPP = 0 (User)
    push_li64(&mut code, 5, 1u64 << 17);
    code.push(csrs(machine::MSTATUS, 5)); // MPRV = 1
    push_li64(&mut code, 10, 0xBEEF_0000_0000_0000 | buf_pa);
    code.push(ld(26, 10, 0));
    push_li64(&mut code, 5, 1u64 << 17);
    code.push(csrc(machine::MSTATUS, 5));
    code.push(bne(26, 11, 0));

    // All passed!
    push_halt_tohost(&mut code, 1);

    let fail_pc = code.len();
    push_halt_tohost(&mut code, 3);

    // Trap handler: increment mscratch, advance mepc by +4 (all faulting instructions here are 32-bit), mret.
    let handler_idx = code.len();
    code.push(csrr(28, machine::MSCRATCH));
    code.push(addi(28, 28, 1));
    code.push(csrw(machine::MSCRATCH, 28));
    code.push(csrr(28, machine::MEPC));
    code.push(addi(28, 28, 4));
    code.push(csrw(machine::MEPC, 28));
    code.push(mret());

    // Patch mtvec auipc/addi and bne fail branches cleanly.
    let handler_byte_off = ((handler_idx - trap_handler_idx_placeholder) * 4) as i32;
    code[trap_handler_idx_placeholder] = auipc(5, 0);
    code[trap_handler_idx_placeholder + 1] = addi(5, 5, handler_byte_off);
    for (idx, word) in code.iter_mut().enumerate() {
        // Patch any `bne rs1, rs2, 0` check before halt_tohost(1) to jump to fail_pc!
        if idx < fail_pc
            && (*word & 0x7fff) == 0x1063
            && (*word >> 25) == 0
            && ((*word >> 7) & 0x1f) == 0
        {
            let off = ((fail_pc as isize - idx as isize) * 4) as i32;
            let rs1 = ((*word >> 15) & 0x1f) as u8;
            let rs2 = ((*word >> 20) & 0x1f) as u8;
            *word = bne(rs1, rs2, off);
        }
    }
    let _ = fail_branch_placeholder_1;

    let elf_bytes = elf::elf_with_signature(&code, 0, BASE, Some(TOHOST), None, 0x10000);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rva23U64;
    let res = load_and_run_image_with_config_and_rx(
        image,
        cfg,
        Some(5000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert!(
        res.error.is_none() && !res.timed_out && res.exit_code == 0,
        "Bare MPRV Supm test failed: {res:?}"
    );
}

fn enc_set_sew64() -> u32 {
    enc_vsetivli(0, 2, 0x58)
}

#[test]
fn public_elf_paged_sv39_sv48_sv57_sign_extend_stval_and_unmasked_fetch() {
    // Runs on Sv39, Sv48, and Sv57 identity+high-canonical tables:
    // Verifies S-mode & U-mode sign-extension (bit 63-pmlen), stval/mtval on fault, and unmasked JALR fetch!
    for paging_levels in [3u64, 4, 5] {
        let satp_mode = match paging_levels {
            3 => 8u64,  // Sv39
            4 => 9u64,  // Sv48
            5 => 10u64, // Sv57
            _ => unreachable!(),
        };
        let root_pa = BASE + 0x10000;
        let lo_l3_pa = BASE + 0x11000;
        let lo_l2_pa = BASE + 0x12000;
        let lo_l1_pa = BASE + 0x13000;
        let lo_l0_pa = BASE + 0x14000;
        let hi_l3_pa = BASE + 0x15000;
        let hi_l2_pa = BASE + 0x16000;
        let hi_l1_pa = BASE + 0x17000;
        let hi_l0_pa = BASE + 0x18000;
        let data_lo_pa = BASE + 0x19000;
        let data_hi_pa = BASE + 0x1A000;
        let u_code_pa = BASE + 0x1B000;
        let root_ppn = root_pa >> 12;

        // Canonical negative VA covering leaf PA data_hi_pa:
        // Sv39: 0xFFFF_FFFF_C000_0000 (vpn2=511)
        // Sv48: 0xFFFF_FF80_0000_0000 (vpn3=511)
        // Sv57: 0xFFFF_8000_0000_0000 (vpn4=511)
        let neg_va: u64 = match paging_levels {
            3 => 0xFFFF_FFFF_C000_0000,
            4 => 0xFFFF_FF80_0000_0000,
            5 => 0xFFFF_8000_0000_0000,
            _ => unreachable!(),
        };
        // Tagged negative VA with bit (63 - 16) = bit 47 = 1, upper 16 bits scrambled -> 0x1234_FFFF_...
        let tagged_neg_va = (neg_va & 0x0000_FFFF_FFFF_FFFF) | 0x1234_0000_0000_0000;
        // Tagged positive VA covering identity data_lo_pa with bit 47 = 0, upper 16 bits set -> 0xDEAD_0000_...
        let tagged_pos_va = 0xDEAD_0000_0000_0000 | data_lo_pa;

        let mut code: Vec<u32> = Vec::new();
        // M-mode: enable mstatus.SUM (1<<18), VS, FS.
        push_li64(&mut code, 5, (1 << 18) | (1 << 9) | (1 << 13));
        code.push(csrs(machine::MSTATUS, 5));
        // Delegate StoreAMOAddressMisaligned(6), LoadAccessFault(5), StoreAccessFault(7), LoadPageFault(13), StorePageFault(15) to S-mode.
        // Keep U-ecall(8) and InstPageFault(12) in M-mode.
        push_li64(
            &mut code,
            5,
            (1 << 5) | (1 << 6) | (1 << 7) | (1 << 13) | (1 << 15),
        );
        code.push(csrw(machine::MEDELEG, 5));
        push_li64(&mut code, 5, (3u64 << envcfg::PMM_SHIFT) | 0xF0); // menvcfg.PMM=3 (PMLEN=16)
        code.push(csrw(machine::MENVCFG, 5));
        push_li64(&mut code, 5, (3u64 << envcfg::PMM_SHIFT) | 0xF0); // senvcfg.PMM=3 (PMLEN=16)
        code.push(csrw(supervisor::SENVCFG, 5));

        let mtvec_patch = code.len();
        code.push(0);
        code.push(0);
        code.push(csrw(machine::MTVEC, 5));

        let stvec_patch = code.len();
        code.push(0);
        code.push(0);
        code.push(csrw(supervisor::STVEC, 5));

        // Build low identity 4K page mappings in lo_l* tables (covering BASE -> U=0 S-code, data_lo_pa -> U=1 R/W, u_code_pa -> U=1 R/X):
        let vpn_base_0 = (BASE >> 12) & 0x1ff;
        let vpn_dlo_0 = (data_lo_pa >> 12) & 0x1ff;
        let vpn_ucode_0 = (u_code_pa >> 12) & 0x1ff;
        // Root[0 / vpn_id] -> down to lo_l0_pa
        let vpn2_base = (BASE >> 30) & 0x1ff;
        let vpn1_base = (BASE >> 21) & 0x1ff;
        if paging_levels == 3 {
            push_li64(&mut code, 5, root_pa + vpn2_base * 8);
            push_li64(&mut code, 6, ((lo_l1_pa >> 12) << 10) | 1);
            code.push(sd(6, 5, 0));
        } else if paging_levels == 4 {
            push_li64(&mut code, 5, root_pa); // vpn3=0 for 0x8000_0000
            push_li64(&mut code, 6, ((lo_l2_pa >> 12) << 10) | 1);
            code.push(sd(6, 5, 0));
            push_li64(&mut code, 5, lo_l2_pa + vpn2_base * 8);
            push_li64(&mut code, 6, ((lo_l1_pa >> 12) << 10) | 1);
            code.push(sd(6, 5, 0));
        } else {
            push_li64(&mut code, 5, root_pa); // vpn4=0
            push_li64(&mut code, 6, ((lo_l3_pa >> 12) << 10) | 1);
            code.push(sd(6, 5, 0));
            push_li64(&mut code, 5, lo_l3_pa); // vpn3=0
            push_li64(&mut code, 6, ((lo_l2_pa >> 12) << 10) | 1);
            code.push(sd(6, 5, 0));
            push_li64(&mut code, 5, lo_l2_pa + vpn2_base * 8);
            push_li64(&mut code, 6, ((lo_l1_pa >> 12) << 10) | 1);
            code.push(sd(6, 5, 0));
        }
        push_li64(&mut code, 5, lo_l1_pa + vpn1_base * 8);
        push_li64(&mut code, 6, ((lo_l0_pa >> 12) << 10) | 1);
        code.push(sd(6, 5, 0));
        // Leaf PTEs in lo_l0_pa:
        // BASE -> S-mode code (U=0, R|W|X|A|D|V = 0xCF)
        push_li64(&mut code, 5, lo_l0_pa + vpn_base_0 * 8);
        push_li64(&mut code, 6, ((BASE >> 12) << 10) | 0xCF);
        code.push(sd(6, 5, 0));
        // data_lo_pa -> U=1 R|W|A|D|V (0xD7), accessible by S (via SUM=1) and U!
        push_li64(&mut code, 5, lo_l0_pa + vpn_dlo_0 * 8);
        push_li64(&mut code, 6, ((data_lo_pa >> 12) << 10) | 0xD7);
        code.push(sd(6, 5, 0));
        // u_code_pa -> U=1 R|X|A|D|V (0xDB)
        push_li64(&mut code, 5, lo_l0_pa + vpn_ucode_0 * 8);
        push_li64(&mut code, 6, ((u_code_pa >> 12) << 10) | 0xDB);
        code.push(sd(6, 5, 0));

        // 2. Root[511] -> chain down to hi_l0_pa mapping neg_va -> data_hi_pa (U=1 R|W|A|D|V = 0xD7).
        if paging_levels == 3 {
            push_li64(&mut code, 5, root_pa + 511 * 8);
            push_li64(&mut code, 6, ((hi_l1_pa >> 12) << 10) | 1);
            code.push(sd(6, 5, 0));
            push_li64(&mut code, 5, hi_l1_pa);
            push_li64(&mut code, 6, ((hi_l0_pa >> 12) << 10) | 1);
            code.push(sd(6, 5, 0));
        } else if paging_levels == 4 {
            push_li64(&mut code, 5, root_pa + 511 * 8);
            push_li64(&mut code, 6, ((hi_l2_pa >> 12) << 10) | 1);
            code.push(sd(6, 5, 0));
            push_li64(&mut code, 5, hi_l2_pa);
            push_li64(&mut code, 6, ((hi_l1_pa >> 12) << 10) | 1);
            code.push(sd(6, 5, 0));
            push_li64(&mut code, 5, hi_l1_pa);
            push_li64(&mut code, 6, ((hi_l0_pa >> 12) << 10) | 1);
            code.push(sd(6, 5, 0));
        } else {
            let neg_vpn3 = (neg_va >> 39) & 0x1ff;
            push_li64(&mut code, 5, root_pa + 511 * 8);
            push_li64(&mut code, 6, ((hi_l3_pa >> 12) << 10) | 1);
            code.push(sd(6, 5, 0));
            push_li64(&mut code, 5, hi_l3_pa + neg_vpn3 * 8);
            push_li64(&mut code, 6, ((hi_l2_pa >> 12) << 10) | 1);
            code.push(sd(6, 5, 0));
            push_li64(&mut code, 5, hi_l2_pa);
            push_li64(&mut code, 6, ((hi_l1_pa >> 12) << 10) | 1);
            code.push(sd(6, 5, 0));
            push_li64(&mut code, 5, hi_l1_pa);
            push_li64(&mut code, 6, ((hi_l0_pa >> 12) << 10) | 1);
            code.push(sd(6, 5, 0));
        }
        push_li64(&mut code, 5, hi_l0_pa);
        push_li64(&mut code, 6, ((data_hi_pa >> 12) << 10) | 0xD7); // U=1 R|W|A|D|V
        code.push(sd(6, 5, 0));

        // Build self-contained U-mode snippet (using preloaded constants in x18..x24) and write as packed u64 dwords into u_code_pa!
        // Preloaded by M/S-mode before sret:
        //   x18 = tagged_neg_va
        //   x19 = 0x9999_AAAA_BBBB_CCCC (test pattern)
        //   x20 = 0x3333_FFFF_D000_0000 (unmapped tagged neg fault VA)
        //   x21 = 0xFFFF_FFFF_D000_0000 (expected masked stval)
        //   x22 = 0xDEAD_0000_0000_0003 | data_lo_pa (misaligned AMO tagged VA)
        //   x23 = data_lo_pa + 3 (expected masked stval)
        //   x24 = 0xAA00_0000_0000_0000 | BASE (unmasked JALR target)
        let mut u_code: Vec<u32> = vec![
            sd(19, 18, 8),
            ld(12, 18, 8),
            bne(19, 12, 0),
            ld(13, 20, 0), // fault -> a5 (stval) == x21
            bne(15, 21, 0),
            amoadd_d(13, 0, 22), // misaligned AMO fault -> a5 (stval) == x23
            bne(15, 23, 0),
            auipc(25, 0),
            addi(25, 25, 12),
            jalr(1, 24, 0), // unmasked JALR fetch trap -> a6 (mtval) == x24
            bne(16, 24, 0),
        ];
        push_li64(&mut u_code, 17, 0x5555);
        u_code.push(ecall());
        let u_fail_pc = u_code.len();
        push_li64(&mut u_code, 17, 0xDEAD);
        u_code.push(ecall());
        for (idx, word) in u_code.iter_mut().enumerate() {
            if idx < u_fail_pc
                && (*word & 0x7fff) == 0x1063
                && (*word >> 25) == 0
                && ((*word >> 7) & 0x1f) == 0
            {
                let off = ((u_fail_pc as isize - idx as isize) * 4) as i32;
                let rs1 = ((*word >> 15) & 0x1f) as u8;
                let rs2 = ((*word >> 20) & 0x1f) as u8;
                *word = bne(rs1, rs2, off);
            }
        }
        if !u_code.len().is_multiple_of(2) {
            u_code.push(0x0000_0013);
        }
        push_li64(&mut code, 5, u_code_pa);
        for (pair_idx, pair) in u_code.as_chunks::<2>().0.iter().enumerate() {
            let packed = u64::from(pair[0]) | (u64::from(pair[1]) << 32);
            push_li64(&mut code, 6, packed);
            code.push(sd(6, 5, (pair_idx as i32) * 8));
        }

        // Preload U-mode test parameters into x18..x24:
        push_li64(&mut code, 18, tagged_neg_va);
        push_li64(&mut code, 19, 0x9999_AAAA_BBBB_CCCC);
        push_li64(&mut code, 20, 0x3333_FFFF_D000_0000);
        push_li64(&mut code, 21, 0xFFFF_FFFF_D000_0000);
        push_li64(&mut code, 22, 0xDEAD_0000_0000_0003 | data_lo_pa);
        push_li64(&mut code, 23, data_lo_pa + 3);
        push_li64(&mut code, 24, 0xAA00_0000_0000_0000 | BASE);

        // Initialize data_lo_pa and data_hi_pa
        push_li64(&mut code, 5, data_lo_pa);
        push_li64(&mut code, 6, 0x1111_2222_3333_4444);
        code.push(sd(6, 5, 0));
        push_li64(&mut code, 5, data_hi_pa);
        push_li64(&mut code, 6, 0x5555_6666_7777_8888);
        code.push(sd(6, 5, 0));

        // Write satp and enter S-mode via mret!
        push_li64(&mut code, 5, (satp_mode << 60) | root_ppn);
        code.push(csrw(supervisor::SATP, 5));
        code.push(sfence_vma(0, 0));

        push_li64(&mut code, 5, 3u64 << 11);
        code.push(csrc(machine::MSTATUS, 5));
        push_li64(&mut code, 5, 1u64 << 11);
        code.push(csrs(machine::MSTATUS, 5)); // MPP = S
        let smode_entry_patch = code.len();
        code.push(0);
        code.push(0);
        code.push(csrw(machine::MEPC, 5));
        code.push(mret());

        // --- S-mode execution (at BASE < 0x1000, U=0 page) ---
        let smode_entry = code.len();
        push_li64(&mut code, 10, tagged_pos_va);
        code.push(ld(11, 10, 0));
        push_li64(&mut code, 12, 0x1111_2222_3333_4444);
        code.push(bne(11, 12, 0));
        push_li64(&mut code, 10, tagged_neg_va);
        code.push(ld(11, 10, 0));
        push_li64(&mut code, 12, 0x5555_6666_7777_8888);
        code.push(bne(11, 12, 0));

        // Enter U-mode via sret at u_code_pa (U=1 page)!
        push_li64(&mut code, 5, 1u64 << 8); // SPP = 0 (U)
        code.push(csrc(supervisor::SSTATUS, 5));
        push_li64(&mut code, 5, u_code_pa);
        code.push(csrw(supervisor::SEPC, 5));
        code.push(sret());

        // M-mode resumes here after U-mode ecall!
        let mmode_resume = code.len();
        code.push(csrw(supervisor::SATP, 0));
        code.push(sfence_vma(0, 0));
        // If a7 == 0x5555 pass, else fail!
        push_li64(&mut code, 6, 0x5555);
        code.push(bne(17, 6, 0));
        push_halt_tohost(&mut code, 1);

        let fail_pc = code.len();
        push_halt_tohost(&mut code, 3);

        // S-mode handler: captures stval into a5 (x15), advances sepc by +4, sret!
        let shandler_idx = code.len();
        code.push(csrr(15, supervisor::STVAL));
        code.push(csrr(28, supervisor::SEPC));
        code.push(addi(28, 28, 4));
        code.push(csrw(supervisor::SEPC, 28));
        code.push(sret());

        // M-mode handler: checks mcause == 8 (U-ecall -> MPP=M & jump to mmode_resume), else InstPageFault -> save mtval in a6, mepc = x25!
        let mhandler_idx = code.len();
        code.push(csrr(28, machine::MCAUSE));
        push_li64(&mut code, 29, 8);
        let m_not_ecall_patch = code.len();
        code.push(bne(28, 29, 0));
        push_li64(&mut code, 28, 3u64 << 11);
        code.push(csrs(machine::MSTATUS, 28));
        let mresume_patch = code.len();
        code.push(0);
        code.push(0);
        code.push(csrw(machine::MEPC, 28));
        code.push(mret());

        let m_inst_fault_idx = code.len();
        code.push(csrr(16, machine::MTVAL));
        code.push(csrw(machine::MEPC, 25));
        code.push(mret());

        let mut patch_la = |patch_at: usize, reg: u8, target_idx: usize| {
            let off = ((target_idx as isize - patch_at as isize) * 4) as i32;
            let hi20 = ((off.wrapping_add(0x800) >> 12) as u32) & 0xfffff;
            let lo12 = (off << 20) >> 20;
            code[patch_at] = auipc(reg, hi20);
            code[patch_at + 1] = addi(reg, reg, lo12);
        };
        patch_la(mtvec_patch, 5, mhandler_idx);
        patch_la(stvec_patch, 5, shandler_idx);
        patch_la(smode_entry_patch, 5, smode_entry);
        patch_la(mresume_patch, 28, mmode_resume);
        let m_not_ecall_off = ((m_inst_fault_idx as isize - m_not_ecall_patch as isize) * 4) as i32;
        code[m_not_ecall_patch] = bne(28, 29, m_not_ecall_off);

        for (idx, word) in code.iter_mut().enumerate() {
            if idx < fail_pc
                && (*word & 0x7fff) == 0x1063
                && (*word >> 25) == 0
                && ((*word >> 7) & 0x1f) == 0
            {
                let off = ((fail_pc as isize - idx as isize) * 4) as i32;
                let rs1 = ((*word >> 15) & 0x1f) as u8;
                let rs2 = ((*word >> 20) & 0x1f) as u8;
                *word = bne(rs1, rs2, off);
            }
        }

        let max_paging = match paging_levels {
            3 => MaxPagingMode::Sv39,
            4 => MaxPagingMode::Sv48,
            5 => MaxPagingMode::Sv57,
            _ => unreachable!(),
        };
        let elf_bytes = elf::elf_with_signature(&code, 0, BASE, Some(TOHOST), None, 0x20000);
        let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
        let mut cfg = MachineConfig::new(PlatformKind::Native).with_max_paging_mode(max_paging);
        cfg.isa = IsaProfile::Rva23U64;
        let res = load_and_run_image_with_config_and_rx(
            image,
            cfg,
            Some(5000),
            None,
            None,
            false,
            None,
            None,
        )
        .unwrap();
        assert!(
            res.error.is_none() && !res.timed_out && res.exit_code == 0,
            "Paged Supm test failed for paging_levels={paging_levels}: {res:?}"
        );
    }
}

#[test]
fn pmp_access_fault_reports_masked_tval() {
    let protected_pa = BASE + 0x12000;
    let mut code: Vec<u32> = Vec::new();
    push_li64(&mut code, 5, (3u64 << envcfg::PMM_SHIFT) | 0xF0);
    code.push(csrw(machine::MENVCFG, 5));
    code.push(csrw(supervisor::SENVCFG, 5));

    // PMP0 TOR RWX [0 .. protected_pa), PMP1 TOR NONE [protected_pa .. +4K), PMP2 TOR RWX [.. end).
    push_li64(&mut code, 5, protected_pa >> 2);
    code.push(csrw(0x3B0, 5));
    push_li64(&mut code, 5, (protected_pa + 0x1000) >> 2);
    code.push(csrw(0x3B1, 5));
    push_li64(&mut code, 5, 0xFFFF_FFFF >> 2);
    code.push(csrw(0x3B2, 5));
    push_li64(&mut code, 5, 0x0F_08_0F);
    code.push(csrw(0x3A0, 5));

    let mtvec_patch = code.len();
    code.push(0);
    code.push(0);
    code.push(csrw(machine::MTVEC, 5));

    // Enter U-mode via mret
    push_li64(&mut code, 5, 3u64 << 11);
    code.push(csrc(machine::MSTATUS, 5));
    let u_entry_patch = code.len();
    code.push(0);
    code.push(0);
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());

    let u_entry = code.len();
    push_li64(&mut code, 10, 0xBEEF_0000_0000_0000 | (protected_pa + 0x40));
    code.push(ld(11, 10, 0)); // EXPECTED TRAP: LoadAccessFault, mtval == protected_pa + 0x40
    push_li64(&mut code, 12, protected_pa + 0x40);
    code.push(bne(15, 12, 0));
    push_li64(&mut code, 12, 5);
    code.push(bne(16, 12, 0));
    push_halt_tohost(&mut code, 1);

    let fail_pc = code.len();
    push_halt_tohost(&mut code, 3);

    let mhandler_idx = code.len();
    code.push(csrr(16, machine::MCAUSE));
    code.push(csrr(15, machine::MTVAL));
    code.push(csrr(28, machine::MEPC));
    code.push(addi(28, 28, 4));
    code.push(csrw(machine::MEPC, 28));
    code.push(mret());

    code[mtvec_patch] = auipc(5, 0);
    code[mtvec_patch + 1] = addi(5, 5, ((mhandler_idx - mtvec_patch) * 4) as i32);
    code[u_entry_patch] = auipc(5, 0);
    code[u_entry_patch + 1] = addi(5, 5, ((u_entry - u_entry_patch) * 4) as i32);
    for (idx, word) in code.iter_mut().enumerate() {
        if idx < fail_pc
            && (*word & 0x7fff) == 0x1063
            && (*word >> 25) == 0
            && ((*word >> 7) & 0x1f) == 0
        {
            let off = ((fail_pc as isize - idx as isize) * 4) as i32;
            let rs1 = ((*word >> 15) & 0x1f) as u8;
            let rs2 = ((*word >> 20) & 0x1f) as u8;
            *word = bne(rs1, rs2, off);
        }
    }

    let elf_bytes = elf::elf_with_signature(&code, 0, BASE, Some(TOHOST), None, 0x20000);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native).with_pmp_entries(PmpEntries::Sixteen);
    cfg.isa = IsaProfile::Rva23U64;
    let res = load_and_run_image_with_config_and_rx(
        image,
        cfg,
        Some(5000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert!(
        res.error.is_none() && !res.timed_out && res.exit_code == 0,
        "PMP masked tval failed: {res:?}"
    );
}

#[test]
fn cli_rva23u64_preset_vlen_override_and_pointer_masking_flag() {
    let bin = env!("CARGO_BIN_EXE_ruscv-sim");
    let buf_pa = BASE + 0x8000;

    // ELF A: RVV + Zvbb + Zvfhmin + Supm (menvcfg.PMM=2 + MPRV=1,MPP=S tagged store/load)
    let mut code_rva23: Vec<u32> = Vec::new();
    push_li64(&mut code_rva23, 5, (1 << 9) | (1 << 13));
    code_rva23.push(csrs(machine::MSTATUS, 5));
    push_li64(&mut code_rva23, 5, (2u64 << envcfg::PMM_SHIFT) | 0xF0);
    code_rva23.push(csrw(machine::MENVCFG, 5));
    code_rva23.push(csrr(6, machine::MENVCFG));
    push_li64(&mut code_rva23, 7, 2u64 << envcfg::PMM_SHIFT);
    code_rva23.push(and_reg(6, 6, 7));
    code_rva23.push(bne(6, 7, 0));
    push_li64(&mut code_rva23, 5, (1 << 17) | (1 << 11));
    code_rva23.push(csrs(machine::MSTATUS, 5));
    push_li64(&mut code_rva23, 10, 0xFE00_0000_0000_0000 | buf_pa);
    push_li64(&mut code_rva23, 11, 0x55AA_1234_5678_9ABC);
    code_rva23.push(sd(11, 10, 0));
    code_rva23.push(ld(12, 10, 0));
    push_li64(&mut code_rva23, 5, 1 << 17);
    code_rva23.push(csrc(machine::MSTATUS, 5));
    code_rva23.push(bne(11, 12, 0));
    code_rva23.push(enc_vsetivli(5, 2, 0x48)); // e16, m1
    code_rva23.push(addi(6, 0, 0x010));
    code_rva23.push(enc_opv(0x17, true, 0, 6, 0b100, 2)); // vmv.v.x v2, x6
    code_rva23.push(enc_opv(0x12, true, 2, 8, 0b010, 4)); // vbrev8.v v4, v2 -> 0x0008
    code_rva23.push(enc_opv(0x12, true, 4, 12, 0b001, 6)); // vfwcvt.f.f.v v6, v4
    code_rva23.push(enc_opv(0x12, true, 6, 20, 0b001, 8)); // vfncvt.f.f.w v8, v6
    code_rva23.push(enc_opv(0x10, true, 8, 0, 0b010, 10)); // vmv.x.s a0, v8
    code_rva23.push(addi(11, 0, 0x008));
    code_rva23.push(bne(10, 11, 0));
    push_halt_tohost(&mut code_rva23, 1);
    let fail_rva23 = code_rva23.len();
    push_halt_tohost(&mut code_rva23, 3);
    for (idx, word) in code_rva23.iter_mut().enumerate() {
        if idx < fail_rva23
            && (*word & 0x7fff) == 0x1063
            && (*word >> 25) == 0
            && ((*word >> 7) & 0x1f) == 0
        {
            let off = ((fail_rva23 as isize - idx as isize) * 4) as i32;
            let rs1 = ((*word >> 15) & 0x1f) as u8;
            let rs2 = ((*word >> 20) & 0x1f) as u8;
            *word = bne(rs1, rs2, off);
        }
    }

    // ELF B: checks vlenb == 32 (VLEN=256)
    let mut code_vlen256: Vec<u32> = Vec::new();
    push_li64(&mut code_vlen256, 5, 1 << 9);
    code_vlen256.push(csrs(machine::MSTATUS, 5));
    code_vlen256.push(csrr(6, 0xC22));
    push_li64(&mut code_vlen256, 7, 32);
    code_vlen256.push(bne(6, 7, 0));
    push_halt_tohost(&mut code_vlen256, 1);
    let fail_v256 = code_vlen256.len();
    push_halt_tohost(&mut code_vlen256, 3);
    for (idx, word) in code_vlen256.iter_mut().enumerate() {
        if idx < fail_v256
            && (*word & 0x7fff) == 0x1063
            && (*word >> 25) == 0
            && ((*word >> 7) & 0x1f) == 0
        {
            let off = ((fail_v256 as isize - idx as isize) * 4) as i32;
            let rs1 = ((*word >> 15) & 0x1f) as u8;
            let rs2 = ((*word >> 20) & 0x1f) as u8;
            *word = bne(rs1, rs2, off);
        }
    }

    // ELF C: checks pointer_masking disabled when --pointer-masking=false
    let mut code_pm_off: Vec<u32> = Vec::new();
    push_li64(&mut code_pm_off, 5, 3u64 << envcfg::PMM_SHIFT);
    code_pm_off.push(csrw(machine::MENVCFG, 5));
    code_pm_off.push(csrr(6, machine::MENVCFG));
    code_pm_off.push(and_reg(6, 6, 5));
    code_pm_off.push(bne(6, 0, 0));
    push_halt_tohost(&mut code_pm_off, 1);
    let fail_pm_off = code_pm_off.len();
    push_halt_tohost(&mut code_pm_off, 3);
    for (idx, word) in code_pm_off.iter_mut().enumerate() {
        if idx < fail_pm_off
            && (*word & 0x7fff) == 0x1063
            && (*word >> 25) == 0
            && ((*word >> 7) & 0x1f) == 0
        {
            let off = ((fail_pm_off as isize - idx as isize) * 4) as i32;
            let rs1 = ((*word >> 15) & 0x1f) as u8;
            let rs2 = ((*word >> 20) & 0x1f) as u8;
            *word = bne(rs1, rs2, off);
        }
    }

    // ELF D: checks menvcfg.PMM=2 succeeds on legacy --isa rv64imafdc --pointer-masking
    let mut code_legacy_pm = Vec::new();
    push_li64(&mut code_legacy_pm, 5, 2u64 << envcfg::PMM_SHIFT);
    code_legacy_pm.push(csrw(machine::MENVCFG, 5));
    code_legacy_pm.push(csrr(6, machine::MENVCFG));
    code_legacy_pm.push(and_reg(6, 6, 5));
    code_legacy_pm.push(bne(6, 5, 0));
    push_halt_tohost(&mut code_legacy_pm, 1);
    let fail_legacy = code_legacy_pm.len();
    push_halt_tohost(&mut code_legacy_pm, 3);
    for (idx, word) in code_legacy_pm.iter_mut().enumerate() {
        if idx < fail_legacy
            && (*word & 0x7fff) == 0x1063
            && (*word >> 25) == 0
            && ((*word >> 7) & 0x1f) == 0
        {
            let off = ((fail_legacy as isize - idx as isize) * 4) as i32;
            let rs1 = ((*word >> 15) & 0x1f) as u8;
            let rs2 = ((*word >> 20) & 0x1f) as u8;
            *word = bne(rs1, rs2, off);
        }
    }

    let tmp_dir = tempfile::tempdir().unwrap();
    let elf_a = tmp_dir.path().join("rva23u64_all.elf");
    let elf_b = tmp_dir.path().join("rva23u64_vlen256.elf");
    let elf_c = tmp_dir.path().join("rva23u64_pm_off.elf");
    let elf_d = tmp_dir.path().join("legacy_pm_on.elf");
    for (path, words) in [
        (&elf_a, &code_rva23),
        (&elf_b, &code_vlen256),
        (&elf_c, &code_pm_off),
        (&elf_d, &code_legacy_pm),
    ] {
        std::fs::write(
            path,
            elf::elf_with_signature(words, 0, BASE, Some(TOHOST), None, 0x10000),
        )
        .unwrap();
    }

    let out = Command::new(bin)
        .args(["run", elf_a.to_str().unwrap(), "--isa", "rva23u64"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "--isa rva23u64 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out_idem = Command::new(bin)
        .args([
            "run",
            "--isa",
            "rva23u64",
            "--rvv",
            "--zvbb",
            "--zvfhmin",
            "--pointer-masking",
            elf_a.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out_idem.status.success(),
        "--isa rva23u64 idempotent flags failed: {}",
        String::from_utf8_lossy(&out_idem.stderr)
    );

    let out_256 = Command::new(bin)
        .args([
            "run",
            elf_b.to_str().unwrap(),
            "--isa",
            "rva23u64",
            "--vlen",
            "256",
        ])
        .output()
        .unwrap();
    assert!(
        out_256.status.success(),
        "--isa rva23u64 --vlen 256 failed: {}",
        String::from_utf8_lossy(&out_256.stderr)
    );

    let out_pm_off = Command::new(bin)
        .args([
            "run",
            elf_c.to_str().unwrap(),
            "--isa",
            "rva23u64",
            "--pointer-masking=false",
        ])
        .output()
        .unwrap();
    assert!(
        out_pm_off.status.success(),
        "--pointer-masking=false failed: {}",
        String::from_utf8_lossy(&out_pm_off.stderr)
    );

    let out_legacy = Command::new(bin)
        .args([
            "run",
            elf_d.to_str().unwrap(),
            "--isa",
            "rv64imafdc",
            "--pointer-masking",
        ])
        .output()
        .unwrap();
    assert!(
        out_legacy.status.success(),
        "--isa rv64imafdc --pointer-masking failed: {}",
        String::from_utf8_lossy(&out_legacy.stderr)
    );

    let out_bad = Command::new(bin)
        .args(["run", elf_a.to_str().unwrap(), "--pointer-masking=bogus"])
        .output()
        .unwrap();
    assert_eq!(out_bad.status.code(), Some(2));
}

#[test]
fn rva23u64_rejects_unratified_or_incomplete_rvv_replacement_and_preserves_features_on_vlen_override(
) {
    use ruscv_sim::ext::{
        ContextStatusClass, ExtensionClass, ExtensionConfigError, ExtensionDescriptor,
        ExtensionExecError, ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction,
        ExtensionRegistry, IsaExtension, TransactionBudget,
    };

    #[derive(Debug)]
    struct FakeRvvExt {
        desc: ExtensionDescriptor,
    }
    impl IsaExtension for FakeRvvExt {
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

    // 1. An empty custom extension named "rvv@other" MUST NOT strip Rva23U64's built-in RVV.
    let fake_rvv: Arc<dyn IsaExtension> = Arc::new(FakeRvvExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("rvv", "other"),
            class: ExtensionClass::Custom,
            encodings: Vec::new(),
            csrs: Vec::new(),
            has_state: false,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });
    let fake_res = ExtensionRegistry::build(
        IsaProfile::Rva23U64,
        CompositionRoute::Bounded,
        vec![fake_rvv],
    );
    // Even if custom extension has 0 encodings, built-in RVV MUST remain installed (386 claims + VectorVs).
    let fake_reg = fake_res.expect("non-conflicting custom extension leaves built-in RVV intact");
    assert!(
        fake_reg.has_vector_vs(),
        "fake custom rvv@other must never strip built-in VectorVs owner"
    );
    let rvv_claims: usize = fake_reg
        .extensions()
        .iter()
        .find(|e| e.descriptor().id == ExtensionId::new("rvv", "1.0"))
        .expect("built-in rvv@1.0 must remain present")
        .descriptor()
        .encodings
        .len();
    assert_eq!(rvv_claims, 386);

    // 2. Plain rvv_extension(256) (missing mandatory Zvbb/Zvfhmin) MUST be rejected transactionally!
    let plain_rvv_256 = ruscv_sim::ext::rvv_extension(256).unwrap();
    let plain_err = ExtensionRegistry::build(
        IsaProfile::Rva23U64,
        CompositionRoute::Bounded,
        vec![plain_rvv_256],
    )
    .expect_err("plain RVV without Zvbb/Zvfhmin must not strip Rva23U64 mandatory features");
    assert!(matches!(
        plain_err,
        ExtensionConfigError::DuplicateExtensionId(_)
            | ExtensionConfigError::DuplicateVectorVsExtension { .. }
            | ExtensionConfigError::EncodingConflict { .. }
    ));

    // 3. MachineConfig with isa = Rva23U64 + with_rvv(256) preserves mandatory Zvbb/Zvfhmin (386 claims).
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rva23U64;
    let cfg = cfg.with_rvv(256).unwrap();
    let reg_256 = ExtensionRegistry::build(cfg.isa, CompositionRoute::Bounded, cfg.extensions)
        .expect("Rva23U64 with_rvv(256) must preserve Zvbb/Zvfhmin and replace built-in VLEN=128");
    assert!(reg_256.has_vector_vs());
    let rvv_256_claims: usize = reg_256
        .extensions()
        .iter()
        .filter(|e| e.descriptor().id == ExtensionId::new("rvv", "1.0"))
        .map(|e| e.descriptor().encodings.len())
        .sum();
    assert_eq!(rvv_256_claims, 386);
}
